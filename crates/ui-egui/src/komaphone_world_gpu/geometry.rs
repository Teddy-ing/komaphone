//! Paged-atlas tile quad vertex/index batcher, row-aligned staging helper, and
//! per-layer Safe-GPU / software fallback presenter (`CpuTilePresenter`).

use std::sync::Arc;

use photocraft_engine::scene::shared::{LAYER_COUNT, LayerBlendMode};
use photocraft_engine::scene::spatial::{TILE_PHYSICAL, TileKey, WorldRect, world_rect_to_screen};
use photocraft_engine::scene::{CanvasId, Viewport};
use photocraft_engine::world_tiles::compose::blend_layer_pixel_over;

use super::atlas::PageLayout;
use super::compositor_shader::{LayerOverlayInput, LayerStackSpec, to_color_blend_mode};
use super::{REVIEW_HOLD_MAX, Result};

const CPU_INITIAL_HOLD_MAX: std::time::Duration = std::time::Duration::from_millis(600);

/// Key identifying a settled, clean static CPU presentation frame that can be reused
/// without re-collecting tiles, re-compositing layers, or re-uploading the texture (`EW23-06`).
#[derive(Clone, PartialEq)]
pub(crate) struct CpuSettledKey {
    pub scope_gen: u64,
    pub size: [usize; 2],
    pub view: Viewport,
    pub density_bits: u32,
    pub patch_assets_gen: u64,
    pub stack: LayerStackSpec,
    pub layer_edit_seqs: [u64; LAYER_COUNT],
}

struct ProjectedCpuQuad<'a> {
    px0: usize,
    py0: usize,
    px1: usize,
    py1: usize,
    sx0: f64,
    sy0: f64,
    inv_span_x: f64,
    inv_span_y: f64,
    uv: [f32; 4],
    rgba: &'a [u8],
}

struct OverlayBounds<'a> {
    ov: LayerOverlayInput<'a>,
    px0: usize,
    py0: usize,
    px1: usize,
    py1: usize,
    ox0: f32,
    oy0: f32,
    ow: usize,
    oh: usize,
    inv_span_x: f64,
    inv_span_y: f64,
}

fn project_cpu_quads<'a>(
    quads: &[(WorldRect, [f32; 4], &'a [u8])],
    view: &Viewport,
    w: usize,
    h: usize,
    sx_scale: f64,
    sy_scale: f64,
) -> Result<Vec<ProjectedCpuQuad<'a>>> {
    let mut projected = Vec::with_capacity(quads.len());
    for &(rect, uv, rgba) in quads {
        let [x0, y0, x1, y1] = world_rect_to_screen(rect, view).map_err(|e| e.to_string())?;
        let sx0 = f64::from(x0) * sx_scale;
        let sy0 = f64::from(y0) * sy_scale;
        let sx1 = f64::from(x1) * sx_scale;
        let sy1 = f64::from(y1) * sy_scale;
        let span_x = sx1 - sx0;
        let span_y = sy1 - sy0;
        if span_x <= 0.0 || span_y <= 0.0 {
            continue;
        }
        // Half-open pixel-center bounds `(edge - 0.5).ceil()` partition adjacent fractional-zoom
        // tiles with zero 1-px double-blend overlap and zero gaps (`EW23-06`).
        let px0 = (sx0 - 0.5).ceil().clamp(0.0, w as f64) as usize;
        let px1 = (sx1 - 0.5).ceil().clamp(0.0, w as f64) as usize;
        let py0 = (sy0 - 0.5).ceil().clamp(0.0, h as f64) as usize;
        let py1 = (sy1 - 0.5).ceil().clamp(0.0, h as f64) as usize;
        if px0 >= px1 || py0 >= py1 {
            continue;
        }
        projected.push(ProjectedCpuQuad { px0, py0, px1, py1, sx0, sy0, inv_span_x: 1.0 / span_x, inv_span_y: 1.0 / span_y, uv, rgba });
    }
    Ok(projected)
}

fn overlay_screen_bounds<'a>(ov: LayerOverlayInput<'a>, w: usize, h: usize) -> Option<OverlayBounds<'a>> {
    let [ox0, oy0, ox1, oy1] = ov.screen_rect;
    let ow = ov.pixel_w as usize;
    let oh = ov.pixel_h as usize;
    let span_x = f64::from(ox1 - ox0);
    let span_y = f64::from(oy1 - oy0);
    if ow == 0 || oh == 0 || !ox0.is_finite() || !oy0.is_finite() || !ox1.is_finite() || !oy1.is_finite() || span_x <= 0.0 || span_y <= 0.0 {
        return None;
    }
    let px0 = f64::from(ox0).floor().clamp(0.0, w as f64) as usize;
    let px1 = f64::from(ox1).ceil().clamp(0.0, w as f64) as usize;
    let py0 = f64::from(oy0).floor().clamp(0.0, h as f64) as usize;
    let py1 = f64::from(oy1).ceil().clamp(0.0, h as f64) as usize;
    (px0 < px1 && py0 < py1).then_some(OverlayBounds { ov, px0, py0, px1, py1, ox0, oy0, ow, oh, inv_span_x: 1.0 / span_x, inv_span_y: 1.0 / span_y })
}

fn projected_quads_overlap(quads: &[ProjectedCpuQuad<'_>]) -> bool {
    for (i, a) in quads.iter().enumerate() {
        for b in quads.get(i + 1..).unwrap_or_default() {
            if a.px0 < b.px1 && b.px0 < a.px1 && a.py0 < b.py1 && b.py0 < a.py1 {
                return true;
            }
        }
    }
    false
}

pub(super) const ALIGNED_ROW_BYTES: u32 = (TILE_PHYSICAL * 4).next_multiple_of(256);
pub(super) const STAGING_TILE_BYTES: usize = (ALIGNED_ROW_BYTES * TILE_PHYSICAL) as usize;

/// Compact vertex/index buffer for one layer's `Texture2DArray` tile quad pass.
/// Vertex layout: `pos: [f32; 2]` + `uv: [f32; 2]` + `slice: u32` = `20` bytes/vertex.
#[derive(Default)]
pub(super) struct TileQuadBatch {
    pub vertices: Vec<u8>,
    pub indices: Vec<u8>,
}

impl TileQuadBatch {
    pub fn clear(&mut self) {
        self.vertices.clear();
        self.indices.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    pub fn vertex_count(&self) -> usize {
        self.vertices.len() / 20
    }

    pub fn index_count(&self) -> u32 {
        (self.indices.len() / 4) as u32
    }

    /// Push one textured quad covering world `rect` inside `view`, sampling pre-mapped `atlas_uv`
    /// from `slice` of the paged `Texture2DArray`.
    pub fn push_rect(&mut self, rect: WorldRect, atlas_uv: [f32; 4], slice: u32, view: &Viewport) -> Result<()> {
        let [x0, y0, x1, y1] = world_rect_to_screen(rect, view).map_err(|e| e.to_string())?;
        if x1 <= 0.0 || y1 <= 0.0 || x0 >= view.width as f32 || y0 >= view.height as f32 {
            return Ok(());
        }
        let base = self.vertex_count() as u32;
        let vw = view.width as f32;
        let vh = view.height as f32;
        let nx0 = x0 * 2.0 / vw - 1.0;
        let nx1 = x1 * 2.0 / vw - 1.0;
        let ny0 = 1.0 - y0 * 2.0 / vh;
        let ny1 = 1.0 - y1 * 2.0 / vh;
        for (px, py, u, v) in [
            (nx0, ny0, atlas_uv[0], atlas_uv[1]),
            (nx1, ny0, atlas_uv[2], atlas_uv[1]),
            (nx0, ny1, atlas_uv[0], atlas_uv[3]),
            (nx1, ny1, atlas_uv[2], atlas_uv[3]),
        ] {
            self.vertices.extend_from_slice(&px.to_le_bytes());
            self.vertices.extend_from_slice(&py.to_le_bytes());
            self.vertices.extend_from_slice(&u.to_le_bytes());
            self.vertices.extend_from_slice(&v.to_le_bytes());
            self.vertices.extend_from_slice(&slice.to_le_bytes());
        }
        for i in [0u32, 1, 2, 2, 1, 3] {
            self.indices.extend_from_slice(&(base + i).to_le_bytes());
        }
        Ok(())
    }

    /// Push one full target-LOD logical tile quad (`UV = [2/260, 258/260]`) mapped into `slot`.
    pub fn push_slot_tile(&mut self, tile: TileKey, slot: u32, layout: PageLayout, view: &Viewport) -> Result<()> {
        let slice = layout.slot_address(slot).slice;
        let uv = layout.full_logical_atlas_uv(slot);
        self.push_rect(tile.logical_rect(), uv, slice, view)
    }

    /// Push one world sub-rectangle sampling tile-local `local_uv` mapped into `slot`.
    pub fn push_slot_rect(&mut self, rect: WorldRect, local_uv: [f32; 4], slot: u32, layout: PageLayout, view: &Viewport) -> Result<()> {
        let slice = layout.slot_address(slot).slice;
        let uv = layout.atlas_uv(slot, local_uv);
        self.push_rect(rect, uv, slice, view)
    }
}

/// Copy tightly packed `260×260×4` premultiplied RGBA8 bytes into a 256-byte-row-aligned
/// staging slice (`1280 * 260 = 332,800` B).
pub(super) fn pad_tile_rows(src: &[u8], dst: &mut [u8]) -> Result<()> {
    let src_row = (TILE_PHYSICAL * 4) as usize;
    let dst_row = ALIGNED_ROW_BYTES as usize;
    let rows = TILE_PHYSICAL as usize;
    if src.len() < src_row * rows || dst.len() < dst_row * rows {
        return Err("Invalid tile staging buffer dimensions".into());
    }
    for y in 0..rows {
        let s0 = y * src_row;
        let d0 = y * dst_row;
        if let (Some(s), Some(d)) = (src.get(s0..s0 + src_row), dst.get_mut(d0..d0 + src_row)) {
            d.copy_from_slice(s);
        }
    }
    Ok(())
}

/// Pure-CPU per-layer egui texture fallback used ONLY when `app.gpu_render_state` is `None`
/// (Safe-GPU / software path). Composites visible layers bottom-to-top over white paper using
/// all 16 W3C premultiplied [`photocraft_engine::scene::shared::LayerBlendMode`]s plus active
/// `LineDraft` / `ShapeDraft` overlays with `preserve_alpha` / `lock_alpha`.
#[derive(Default)]
pub struct CpuTilePresenter {
    texture: Option<egui::TextureHandle>,
    upload_image: Option<Arc<egui::ColorImage>>,
    accum: Vec<[f32; 4]>,
    layer_scratch: Vec<[f32; 4]>,
    tx_lut: Vec<usize>,
    last_scope_gen: u64,
    last_canvas_scope: Option<(u64, [u8; 32], CanvasId)>,
    last_lod: Option<u8>,
    last_size: Option<[usize; 2]>,
    last_presented_view: Option<Viewport>,
    settled_key: Option<CpuSettledKey>,
    last_review_seqs: [u64; LAYER_COUNT],
    review_hold_started: Option<web_time::Instant>,
    held_review_frames: u32,
    initial_hold_started: Option<web_time::Instant>,
    has_presented_canvas: bool,
    scope_transition_hold_armed: bool,
    holding_post_scope: bool,
    #[cfg(test)]
    composite_count: u64,
    #[cfg(test)]
    upload_count: u64,
}

/// One tile quad drawn on a layer in [`CpuTilePresenter::present_layers_for_review`].
pub(crate) type CpuLayerQuad<'a> = (WorldRect, [f32; 4], &'a [u8]);

/// Parameters for [`CpuTilePresenter::present_layers_for_review`].
pub(crate) struct CpuPresentParams<'a> {
    pub view: &'a Viewport,
    pub density: f32,
    pub scope_gen: u64,
    pub incomplete: bool,
    pub retain_stale_for_review: bool,
    pub stack: &'a LayerStackSpec,
    pub layer_quads: &'a [Vec<CpuLayerQuad<'a>>; LAYER_COUNT],
    pub overlay: Option<LayerOverlayInput<'a>>,
}

impl CpuTilePresenter {
    #[cfg(test)]
    pub(crate) fn last_rgba8_for_test(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.accum.len().saturating_mul(4));
        for c in &self.accum {
            let a = c[3].clamp(0.0, 1.0);
            out.push((c[0].clamp(0.0, a) * 255.0).round() as u8);
            out.push((c[1].clamp(0.0, a) * 255.0).round() as u8);
            out.push((c[2].clamp(0.0, a) * 255.0).round() as u8);
            out.push((a * 255.0).round() as u8);
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn composite_count(&self) -> u64 {
        self.composite_count
    }

    #[cfg(test)]
    pub(crate) fn upload_count(&self) -> u64 {
        self.upload_count
    }

    #[cfg(test)]
    pub(crate) fn held_review_frames(&self) -> u32 {
        self.held_review_frames
    }

    #[cfg(test)]
    pub(crate) fn expire_review_hold_for_test(&mut self) {
        self.review_hold_started = Some(web_time::Instant::now() - REVIEW_HOLD_MAX - std::time::Duration::from_millis(10));
    }

    #[cfg(test)]
    pub(crate) fn expire_initial_hold_for_test(&mut self) {
        self.initial_hold_started = Some(web_time::Instant::now() - CPU_INITIAL_HOLD_MAX - std::time::Duration::from_millis(10));
    }

    pub fn last_lod(&self) -> Option<u8> {
        self.last_lod
    }

    pub fn set_last_lod(&mut self, lod: u8) {
        self.last_lod = Some(lod);
    }

    pub(crate) fn sync_scope(&mut self, scope_gen: u64, canvas_scope: Option<(u64, [u8; 32], CanvasId)>) {
        if self.last_scope_gen == scope_gen {
            return;
        }
        let same_canvas_scope = self.last_canvas_scope.is_some() && self.last_canvas_scope == canvas_scope;
        self.last_scope_gen = scope_gen;
        self.last_canvas_scope = canvas_scope;
        self.last_lod = None;
        self.settled_key = None;
        self.review_hold_started = None;
        self.held_review_frames = 0;
        self.last_review_seqs = [0; LAYER_COUNT];
        if same_canvas_scope {
            self.scope_transition_hold_armed = self.has_presented_canvas && self.texture.is_some();
            self.initial_hold_started = None;
            self.holding_post_scope = false;
        } else {
            self.last_size = None;
            self.last_presented_view = None;
            self.initial_hold_started = None;
            self.has_presented_canvas = false;
            self.scope_transition_hold_armed = false;
            self.holding_post_scope = false;
        }
    }

    pub(crate) fn notify_layer_seqs(&mut self, seqs: &[u64; LAYER_COUNT]) {
        if self.last_review_seqs != *seqs {
            self.last_review_seqs = *seqs;
            self.review_hold_started = None;
            self.held_review_frames = 0;
        }
    }

    pub(crate) fn try_reuse_settled(&self, key: &CpuSettledKey) -> Option<egui::TextureId> {
        if self.settled_key.as_ref() == Some(key) { self.texture.as_ref().map(egui::TextureHandle::id) } else { None }
    }

    pub(crate) fn record_settled(&mut self, key: Option<CpuSettledKey>) {
        self.settled_key = key;
    }

    pub(crate) fn has_presented_for_canvas(&self, canvas_scope: Option<(u64, [u8; 32], CanvasId)>) -> bool {
        self.has_presented_canvas && self.last_canvas_scope == canvas_scope
    }

    pub(crate) fn within_initial_hold_window(&self) -> bool {
        self.initial_hold_started.is_none_or(|started| started.elapsed() < CPU_INITIAL_HOLD_MAX)
    }

    pub(crate) fn begin_or_continue_initial_hold(&mut self) -> bool {
        let started = *self.initial_hold_started.get_or_insert_with(web_time::Instant::now);
        started.elapsed() < CPU_INITIAL_HOLD_MAX
    }

    pub(crate) fn finish_initial_hold(&mut self) {
        self.has_presented_canvas = true;
        if !self.holding_post_scope {
            self.initial_hold_started = None;
        }
    }

    pub(crate) fn is_holding_post_scope(&self) -> bool {
        self.holding_post_scope
    }

    /// Remaining wall-clock duration on an active review-hold window, if any (`EW24-04`).
    pub(crate) fn review_hold_remaining(&self) -> Option<std::time::Duration> {
        self.review_hold_started.map(|started| REVIEW_HOLD_MAX.saturating_sub(started.elapsed()).max(std::time::Duration::from_millis(16)))
    }

    /// Remaining wall-clock duration on an active Frame-0 Safe-GPU initial hold window, if any (`EW24-04`).
    pub(crate) fn initial_hold_remaining(&self) -> Option<std::time::Duration> {
        self.initial_hold_started.map(|started| CPU_INITIAL_HOLD_MAX.saturating_sub(started.elapsed()).max(std::time::Duration::from_millis(16)))
    }

    pub fn reset(&mut self) {
        self.texture = None;
        self.upload_image = None;
        self.last_scope_gen = 0;
        self.last_canvas_scope = None;
        self.last_lod = None;
        self.last_size = None;
        self.last_presented_view = None;
        self.settled_key = None;
        self.last_review_seqs = [0; LAYER_COUNT];
        self.review_hold_started = None;
        self.held_review_frames = 0;
        self.initial_hold_started = None;
        self.has_presented_canvas = false;
        self.scope_transition_hold_armed = false;
        self.holding_post_scope = false;
    }

    fn fill_tx_lut(&mut self, q: &ProjectedCpuQuad<'_>) {
        let side = TILE_PHYSICAL as usize;
        let side_f = side as f64;
        let max_tile_idx = side.saturating_sub(1);
        let u0 = f64::from(q.uv[0]);
        let du = f64::from(q.uv[2] - q.uv[0]);
        self.tx_lut.clear();
        self.tx_lut.reserve(q.px1 - q.px0);
        for px in q.px0..q.px1 {
            let fx = ((px as f64 + 0.5 - q.sx0) * q.inv_span_x).clamp(0.0, 1.0);
            let tx = (((u0 + fx * du) * side_f).floor() as usize).min(max_tile_idx);
            self.tx_lut.push(tx * 4);
        }
    }

    fn composite_disjoint_normal(&mut self, projected: &[ProjectedCpuQuad<'_>], w: usize, op: f32) {
        const INV_255: f32 = 1.0 / 255.0;
        let side = TILE_PHYSICAL as usize;
        let side_f = side as f64;
        let max_tile_idx = side.saturating_sub(1);
        let row_bytes = side * 4;
        let op_inv_255 = op * INV_255;
        let full_opacity = op >= 1.0;

        for q in projected {
            let v0 = f64::from(q.uv[1]);
            let dv = f64::from(q.uv[3] - q.uv[1]);
            self.fill_tx_lut(q);
            for py in q.py0..q.py1 {
                let fy = ((py as f64 + 0.5 - q.sy0) * q.inv_span_y).clamp(0.0, 1.0);
                let ty = (((v0 + fy * dv) * side_f).floor() as usize).min(max_tile_idx);
                let src_row_off = ty * row_bytes;
                let Some(src_row) = q.rgba.get(src_row_off..src_row_off + row_bytes) else {
                    continue;
                };
                let dst_start = py * w + q.px0;
                let Some(dst_row) = self.accum.get_mut(dst_start..dst_start + (q.px1 - q.px0)) else {
                    continue;
                };
                for (dst, &tx_off) in dst_row.iter_mut().zip(&self.tx_lut) {
                    let Some(src) = src_row.get(tx_off..tx_off + 4) else {
                        continue;
                    };
                    let src_a = src[3];
                    if src_a == 0 {
                        continue;
                    }
                    if full_opacity && src_a == 255 {
                        *dst = [f32::from(src[0]) * INV_255, f32::from(src[1]) * INV_255, f32::from(src[2]) * INV_255, 1.0];
                        continue;
                    }
                    let sa = (f32::from(src_a) * op_inv_255).clamp(0.0, 1.0);
                    let inv = 1.0 - sa;
                    let out_a = (sa + dst[3] * inv).clamp(0.0, 1.0);
                    dst[0] = (f32::from(src[0]) * op_inv_255 + dst[0] * inv).clamp(0.0, out_a);
                    dst[1] = (f32::from(src[1]) * op_inv_255 + dst[1] * inv).clamp(0.0, out_a);
                    dst[2] = (f32::from(src[2]) * op_inv_255 + dst[2] * inv).clamp(0.0, out_a);
                    dst[3] = out_a;
                }
            }
        }
    }

    fn raster_quads_to_scratch(&mut self, projected: &[ProjectedCpuQuad<'_>], w: usize, has_overlap: bool) {
        const INV_255: f32 = 1.0 / 255.0;
        let side = TILE_PHYSICAL as usize;
        let side_f = side as f64;
        let max_tile_idx = side.saturating_sub(1);
        let row_bytes = side * 4;

        for q in projected {
            let v0 = f64::from(q.uv[1]);
            let dv = f64::from(q.uv[3] - q.uv[1]);
            self.fill_tx_lut(q);
            for py in q.py0..q.py1 {
                let fy = ((py as f64 + 0.5 - q.sy0) * q.inv_span_y).clamp(0.0, 1.0);
                let ty = (((v0 + fy * dv) * side_f).floor() as usize).min(max_tile_idx);
                let src_row_off = ty * row_bytes;
                let Some(src_row) = q.rgba.get(src_row_off..src_row_off + row_bytes) else {
                    continue;
                };
                let dst_start = py * w + q.px0;
                let Some(dst_row) = self.layer_scratch.get_mut(dst_start..dst_start + (q.px1 - q.px0)) else {
                    continue;
                };
                for (dst, &tx_off) in dst_row.iter_mut().zip(&self.tx_lut) {
                    let Some(src) = src_row.get(tx_off..tx_off + 4) else {
                        continue;
                    };
                    if !has_overlap && src[3] == 0 {
                        continue;
                    }
                    *dst = [f32::from(src[0]) * INV_255, f32::from(src[1]) * INV_255, f32::from(src[2]) * INV_255, f32::from(src[3]) * INV_255];
                }
            }
        }
    }

    fn composite_overlay_to_scratch(&mut self, ob: &OverlayBounds<'_>, preserve_alpha: bool, w: usize) {
        const INV_255: f32 = 1.0 / 255.0;
        let ow_f = ob.ow as f64;
        let oh_f = ob.oh as f64;
        let max_sx = ob.ow.saturating_sub(1);
        let max_sy = ob.oh.saturating_sub(1);
        for py in ob.py0..ob.py1 {
            let fy = ((py as f64 + 0.5 - f64::from(ob.oy0)) * ob.inv_span_y).clamp(0.0, 1.0);
            let sy = ((fy * oh_f).floor() as usize).min(max_sy);
            let row = py * w;
            for px in ob.px0..ob.px1 {
                let fx = ((px as f64 + 0.5 - f64::from(ob.ox0)) * ob.inv_span_x).clamp(0.0, 1.0);
                let sx = ((fx * ow_f).floor() as usize).min(max_sx);
                let off = (sy * ob.ow + sx) * 4;
                let (Some(src), Some(dst)) = (ob.ov.premul_rgba.get(off..off + 4), self.layer_scratch.get_mut(row + px)) else {
                    continue;
                };
                if src[3] == 0 {
                    continue;
                }
                let sa = f32::from(src[3]) * INV_255;
                let sr = f32::from(src[0]) * INV_255;
                let sg = f32::from(src[1]) * INV_255;
                let sb = f32::from(src[2]) * INV_255;
                let inv_sa = 1.0 - sa;
                if preserve_alpha {
                    let da = dst[3];
                    if da <= 0.0 {
                        continue;
                    }
                    dst[0] = (sr * da + dst[0] * inv_sa).clamp(0.0, da);
                    dst[1] = (sg * da + dst[1] * inv_sa).clamp(0.0, da);
                    dst[2] = (sb * da + dst[2] * inv_sa).clamp(0.0, da);
                } else {
                    let out_a = (sa + dst[3] * inv_sa).clamp(0.0, 1.0);
                    dst[0] = (sr + dst[0] * inv_sa).clamp(0.0, out_a);
                    dst[1] = (sg + dst[1] * inv_sa).clamp(0.0, out_a);
                    dst[2] = (sb + dst[2] * inv_sa).clamp(0.0, out_a);
                    dst[3] = out_a;
                }
            }
        }
    }

    fn blend_scratch_to_accum(&mut self, blend_mode: LayerBlendMode, op: f32, w: usize, bounds: [usize; 4]) {
        let [min_x, min_y, max_x, max_y] = bounds;
        let len = max_x - min_x;
        if blend_mode.is_normal() {
            for py in min_y..max_y {
                let start = py * w + min_x;
                let (Some(src_row), Some(dst_row)) = (self.layer_scratch.get(start..start + len), self.accum.get_mut(start..start + len)) else {
                    continue;
                };
                for (&s, d) in src_row.iter().zip(dst_row.iter_mut()) {
                    let sa = (s[3] * op).clamp(0.0, 1.0);
                    if sa <= 0.0 {
                        continue;
                    }
                    let inv = 1.0 - sa;
                    let out_a = (sa + d[3] * inv).clamp(0.0, 1.0);
                    d[0] = (s[0] * op + d[0] * inv).clamp(0.0, out_a);
                    d[1] = (s[1] * op + d[1] * inv).clamp(0.0, out_a);
                    d[2] = (s[2] * op + d[2] * inv).clamp(0.0, out_a);
                    d[3] = out_a;
                }
            }
        } else {
            let color_mode = to_color_blend_mode(blend_mode);
            for py in min_y..max_y {
                let start = py * w + min_x;
                let (Some(src_row), Some(dst_row)) = (self.layer_scratch.get(start..start + len), self.accum.get_mut(start..start + len)) else {
                    continue;
                };
                for (&s, d) in src_row.iter().zip(dst_row.iter_mut()) {
                    if s[3] <= 0.0 {
                        continue;
                    }
                    blend_layer_pixel_over(d, s, color_mode, op);
                }
            }
        }
    }

    fn upload_accum_texture(&mut self, ctx: &egui::Context, w: usize, h: usize, view: &Viewport) -> egui::TextureId {
        let total = w.saturating_mul(h);
        let img_arc = self.upload_image.get_or_insert_with(|| {
            Arc::new(egui::ColorImage { size: [w, h], source_size: egui::vec2(view.width as f32, view.height as f32), pixels: Vec::with_capacity(total) })
        });
        let img = Arc::make_mut(img_arc);
        img.size = [w, h];
        img.source_size = egui::vec2(view.width as f32, view.height as f32);
        img.pixels.clear();
        if img.pixels.capacity() < total {
            img.pixels.reserve(total - img.pixels.capacity());
        }
        for c in &self.accum {
            let a = c[3].clamp(0.0, 1.0);
            img.pixels.push(egui::Color32::from_rgba_premultiplied(
                (c[0].clamp(0.0, a) * 255.0).round() as u8,
                (c[1].clamp(0.0, a) * 255.0).round() as u8,
                (c[2].clamp(0.0, a) * 255.0).round() as u8,
                (a * 255.0).round() as u8,
            ));
        }
        let data = egui::ImageData::Color(Arc::clone(img_arc));
        let handle = match self.texture.as_mut() {
            Some(tex) => {
                tex.set(data, egui::TextureOptions::LINEAR);
                tex
            }
            None => {
                let tex = ctx.load_texture("komaphone-world-cpu-fallback", data, egui::TextureOptions::LINEAR);
                self.texture.insert(tex)
            }
        };
        #[cfg(test)]
        {
            self.upload_count = self.upload_count.saturating_add(1);
        }
        handle.id()
    }

    /// Composite isolated per-layer premultiplied RGBA8 tiles bottom-to-top over opaque white paper
    /// with full 16-mode W3C blend modes, per-layer opacity, and active-layer overlay clipping.
    pub(crate) fn present_layers_for_review(&mut self, ctx: &egui::Context, params: CpuPresentParams<'_>) -> Result<egui::TextureId> {
        let view = params.view;
        if self.last_scope_gen != params.scope_gen {
            self.sync_scope(params.scope_gen, None);
        }
        let w = ((f64::from(view.width) * f64::from(params.density)).ceil() as usize).clamp(1, 2048);
        let h = ((f64::from(view.height) * f64::from(params.density)).ceil() as usize).clamp(1, 2048);
        let view_and_size_match = self.last_size == Some([w, h]) && self.last_presented_view.as_ref() == Some(view);
        if params.retain_stale_for_review && params.incomplete && view_and_size_match && self.texture.is_some() {
            self.scope_transition_hold_armed = false;
            self.holding_post_scope = false;
            let started = *self.review_hold_started.get_or_insert_with(web_time::Instant::now);
            if started.elapsed() < REVIEW_HOLD_MAX {
                self.held_review_frames = self.held_review_frames.saturating_add(1);
                if let Some(tex) = self.texture.as_ref() {
                    return Ok(tex.id());
                }
            }
        } else if !params.retain_stale_for_review && self.scope_transition_hold_armed && params.incomplete && view_and_size_match && self.texture.is_some() {
            // GPU-AUD-01: hold the retained same-canvas framebuffer on Review -> Live scope
            // transitions instead of clearing `accum` to solid white with 0 quads on Frame 0.
            let started = *self.initial_hold_started.get_or_insert_with(web_time::Instant::now);
            if started.elapsed() < CPU_INITIAL_HOLD_MAX {
                self.holding_post_scope = true;
                self.held_review_frames = self.held_review_frames.saturating_add(1);
                if let Some(tex) = self.texture.as_ref() {
                    return Ok(tex.id());
                }
            }
            self.scope_transition_hold_armed = false;
            self.holding_post_scope = false;
            self.initial_hold_started = None;
        } else {
            if !params.retain_stale_for_review || !params.incomplete || !view_and_size_match {
                self.review_hold_started = None;
            }
            self.scope_transition_hold_armed = false;
            self.holding_post_scope = false;
            self.initial_hold_started = None;
        }
        self.held_review_frames = 0;
        self.holding_post_scope = false;
        self.has_presented_canvas = true;
        self.settled_key = None;
        self.last_size = Some([w, h]);
        self.last_presented_view = Some(view.clone());

        let total = w.saturating_mul(h);
        self.accum.resize(total, [1.0; 4]);
        self.accum.fill([1.0, 1.0, 1.0, 1.0]);

        let sx_scale = w as f64 / f64::from(view.width.max(1));
        let sy_scale = h as f64 / f64::from(view.height.max(1));

        for (layer_id, spec) in params.stack.visible_layers_bottom_to_top() {
            let quads = params.layer_quads.get(usize::from(layer_id)).map_or(&[][..], Vec::as_slice);
            let layer_overlay = params.overlay.filter(|ov| ov.layer == layer_id);
            let op = spec.clamped_opacity();
            if (quads.is_empty() && layer_overlay.is_none()) || op <= 0.0 {
                continue;
            }

            let projected = project_cpu_quads(quads, view, w, h, sx_scale, sy_scale)?;
            if projected.is_empty() && layer_overlay.is_none() {
                continue;
            }

            let has_overlap = projected_quads_overlap(&projected);
            if spec.blend_mode.is_normal() && layer_overlay.is_none() && !has_overlap {
                self.composite_disjoint_normal(&projected, w, op);
                continue;
            }

            let overlay_bounds = layer_overlay.and_then(|ov| overlay_screen_bounds(ov, w, h));
            let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, 0usize, 0usize);
            for q in &projected {
                min_x = min_x.min(q.px0);
                min_y = min_y.min(q.py0);
                max_x = max_x.max(q.px1);
                max_y = max_y.max(q.py1);
            }
            if let Some(ref ob) = overlay_bounds {
                min_x = min_x.min(ob.px0);
                min_y = min_y.min(ob.py0);
                max_x = max_x.max(ob.px1);
                max_y = max_y.max(ob.py1);
            }
            if min_x >= max_x || min_y >= max_y {
                continue;
            }

            if self.layer_scratch.len() != total {
                self.layer_scratch.resize(total, [0.0; 4]);
            }
            for py in min_y..max_y {
                let row_start = py * w + min_x;
                if let Some(slice) = self.layer_scratch.get_mut(row_start..row_start + (max_x - min_x)) {
                    slice.fill([0.0; 4]);
                }
            }

            self.raster_quads_to_scratch(&projected, w, has_overlap);
            if let Some(ref ob) = overlay_bounds {
                self.composite_overlay_to_scratch(ob, ob.ov.effective_preserve_alpha(spec), w);
            }
            self.blend_scratch_to_accum(spec.blend_mode, op, w, [min_x, min_y, max_x, max_y]);
        }

        #[cfg(test)]
        {
            self.composite_count = self.composite_count.saturating_add(1);
        }

        Ok(self.upload_accum_texture(ctx, w, h, view))
    }
}

#[cfg(test)]
mod ew23_geometry_tests {
    use super::*;
    use photocraft_engine::scene::shared::LayerBlendMode;
    use photocraft_engine::scene::spatial::{TILE_APRON, TILE_LOGICAL};
    use photocraft_engine::scene::{RegionKey, coordinates};

    fn make_solid_tile(r: u8, g: u8, b: u8, a: u8) -> Vec<u8> {
        let count = (TILE_PHYSICAL * TILE_PHYSICAL) as usize;
        let mut buf = Vec::with_capacity(count * 4);
        for _ in 0..count {
            buf.extend_from_slice(&[r, g, b, a]);
        }
        buf
    }

    #[test]
    fn ew23_06_and_02_cpu_settled_fast_path_half_open_no_seams_and_review_hold() {
        let ctx = egui::Context::default();
        let canvas_a = CanvasId::new(&"1".repeat(32)).unwrap();
        let canvas_b = CanvasId::new(&"2".repeat(32)).unwrap();
        let u0 = TILE_APRON as f32 / TILE_PHYSICAL as f32;
        let u1 = (TILE_APRON + TILE_LOGICAL) as f32 / TILE_PHYSICAL as f32;
        let uv = [u0, u0, u1, u1];

        // 1. Adjacent semi-transparent tiles at fractional zooms (0.50x, 0.61x, 0.75x) show ZERO 1-px double-blend seam.
        let semi_red = make_solid_tile(128, 0, 0, 128); // premul red @ ~50% alpha
        let tile_left = TileKey::new(94, -1, 0).unwrap();
        let tile_right = TileKey::new(94, 0, 0).unwrap();
        let mut stack_normal = LayerStackSpec::default();
        stack_normal.layers[0].opacity = 1.0;
        stack_normal.layers[0].blend_mode = LayerBlendMode::Normal;

        for zoom in [0.50_f64, 0.61_f64, 0.75_f64] {
            let pt = coordinates::point(&RegionKey::default(), [0.0, 64.0]).unwrap();
            let view = Viewport { camera: coordinates::target(canvas_a, pt, 0, zoom).unwrap(), width: 200, height: 120 };
            let mut pres = CpuTilePresenter::default();
            let mut quads: [Vec<CpuLayerQuad<'_>>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());
            quads[0].push((tile_left.logical_rect(), uv, semi_red.as_slice()));
            quads[0].push((tile_right.logical_rect(), uv, semi_red.as_slice()));
            pres.sync_scope(1, Some((1, [42u8; 32], canvas_a)));
            pres.present_layers_for_review(
                &ctx,
                CpuPresentParams {
                    view: &view,
                    density: 1.0,
                    scope_gen: 1,
                    incomplete: false,
                    retain_stale_for_review: false,
                    stack: &stack_normal,
                    layer_quads: &quads,
                    overlay: None,
                },
            )
            .unwrap();
            let rgba = pres.last_rgba8_for_test();
            // Sample horizontal row y = 60 across the x=0 tile seam (center ~x=100): every pixel from x=60..140
            // must equal the single-blended semi_red over white: r=255, g=127, b=127 (zero double-blended dark seam!).
            let row = 60usize * 200;
            for x in 60..140usize {
                let off = (row + x) * 4;
                let px = [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]];
                assert!(
                    px[0] >= 253 && px[1].abs_diff(127) <= 1 && px[2].abs_diff(127) <= 1 && px[3] == 255,
                    "zoom={zoom} x={x} showed fractional-zoom seam pixel {px:?} (expected single-blended [255, 127, 127, 255])"
                );
            }
        }

        // 2. Normal (direct path) AND Multiply (layer_scratch path) keep `last_rgba8_for_test` exact.
        let pt = coordinates::point(&RegionKey::default(), [64.0, 64.0]).unwrap();
        let view = Viewport { camera: coordinates::target(canvas_a, pt, 0, 1.0).unwrap(), width: 128, height: 128 };
        let cyan = make_solid_tile(0, 200, 200, 255);
        let magenta = make_solid_tile(200, 0, 200, 255);
        let mut stack_mul = LayerStackSpec::default();
        stack_mul.layers[0].blend_mode = LayerBlendMode::Normal;
        stack_mul.layers[1].blend_mode = LayerBlendMode::Multiply;
        let mut quads_mul: [Vec<CpuLayerQuad<'_>>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());
        quads_mul[0].push((tile_right.logical_rect(), uv, cyan.as_slice()));
        quads_mul[1].push((tile_right.logical_rect(), uv, magenta.as_slice()));

        let mut pres = CpuTilePresenter::default();
        pres.sync_scope(1, Some((1, [42u8; 32], canvas_a)));
        let tex1 = pres
            .present_layers_for_review(
                &ctx,
                CpuPresentParams {
                    view: &view,
                    density: 1.0,
                    scope_gen: 1,
                    incomplete: false,
                    retain_stale_for_review: false,
                    stack: &stack_mul,
                    layer_quads: &quads_mul,
                    overlay: None,
                },
            )
            .unwrap();
        let rgba_mul = pres.last_rgba8_for_test();
        let c_off = (64 * 128 + 64) * 4;
        // Multiply of [0, 200/255, 200/255] and [200/255, 0, 200/255] = [0, 0, (200/255)^2 * 255 = 157].
        assert_eq!(rgba_mul[c_off], 0);
        assert_eq!(rgba_mul[c_off + 1], 0);
        assert!(rgba_mul[c_off + 2].abs_diff(157) <= 1, "expected Multiply blue ~157, got {}", rgba_mul[c_off + 2]);
        assert_eq!(rgba_mul[c_off + 3], 255);

        // 3. Settled idle fast path reuses cached texture with ZERO extra composites/uploads.
        let key = CpuSettledKey {
            scope_gen: 1,
            size: [128, 128],
            view: view.clone(),
            density_bits: 1.0_f32.to_bits(),
            patch_assets_gen: 1,
            stack: stack_mul,
            layer_edit_seqs: [1; LAYER_COUNT],
        };
        pres.record_settled(Some(key.clone()));
        assert_eq!(pres.try_reuse_settled(&key), Some(tex1));
        assert_eq!(pres.composite_count(), 1);
        assert_eq!(pres.upload_count(), 1);
        let mut changed_key = key.clone();
        changed_key.layer_edit_seqs[0] = 2;
        assert!(pres.try_reuse_settled(&changed_key).is_none(), "edited layer seq must invalidate settled fast path");

        // 4. EW23-02: same-canvas scope_gen toggle (Live -> Review) preserves last_presented_view & last_size
        //    and holds >20 frames within 2000 ms; switching canvas clears them (HIC-07).
        pres.sync_scope(2, Some((1, [42u8; 32], canvas_a)));
        let empty_quads: [Vec<CpuLayerQuad<'_>>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());
        for frame_idx in 1..=25u32 {
            let held_tex = pres
                .present_layers_for_review(
                    &ctx,
                    CpuPresentParams {
                        view: &view,
                        density: 1.0,
                        scope_gen: 2,
                        incomplete: true,
                        retain_stale_for_review: true,
                        stack: &stack_mul,
                        layer_quads: &empty_quads,
                        overlay: None,
                    },
                )
                .unwrap();
            assert_eq!(held_tex, tex1, "frame {frame_idx} must hold previous complete frame past 20 frames within 2000 ms");
        }
        assert_eq!(pres.held_review_frames(), 25);
        assert_eq!(pres.composite_count(), 1, "holding review frames must not overwrite complete texture with blank white");

        // Expiring the 2000 ms wall-clock cap releases the hold cleanly.
        pres.expire_review_hold_for_test();
        let _ = pres
            .present_layers_for_review(
                &ctx,
                CpuPresentParams {
                    view: &view,
                    density: 1.0,
                    scope_gen: 2,
                    incomplete: true,
                    retain_stale_for_review: true,
                    stack: &stack_mul,
                    layer_quads: &empty_quads,
                    overlay: None,
                },
            )
            .unwrap();
        assert_eq!(pres.composite_count(), 2, "expiring 2000 ms hold must release and composite");

        // Switching to canvas B clears last_presented_view / last_size (HIC-07 isolation).
        pres.sync_scope(3, Some((1, [42u8; 32], canvas_b)));
        assert!(pres.last_presented_view.is_none());
        assert!(pres.last_size.is_none());
        assert!(!pres.has_presented_for_canvas(Some((1, [42u8; 32], canvas_b))));
    }
}
