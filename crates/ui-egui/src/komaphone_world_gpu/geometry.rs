//! Paged-atlas tile quad vertex/index batcher, row-aligned staging helper, and
//! per-layer Safe-GPU / software fallback presenter (`CpuTilePresenter`).

use photocraft_engine::scene::Viewport;
use photocraft_engine::scene::shared::LAYER_COUNT;
use photocraft_engine::scene::spatial::{TILE_PHYSICAL, TileKey, WorldRect, world_rect_to_screen};
use photocraft_engine::world_tiles::compose::blend_layer_pixel_over;

use super::Result;
use super::atlas::PageLayout;
use super::compositor_shader::{LayerOverlayInput, LayerStackSpec, to_color_blend_mode};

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
    accum: Vec<[f32; 4]>,
    layer_scratch: Vec<[f32; 4]>,
    last_scope_gen: u64,
    last_size: Option<[usize; 2]>,
    last_presented_view: Option<Viewport>,
    held_review_frames: u32,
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

    pub fn reset(&mut self) {
        self.texture = None;
        self.last_scope_gen = 0;
        self.last_size = None;
        self.last_presented_view = None;
        self.held_review_frames = 0;
    }

    /// Composite isolated per-layer premultiplied RGBA8 tiles bottom-to-top over opaque white paper
    /// with full 16-mode W3C blend modes, per-layer opacity, and active-layer overlay clipping.
    pub(crate) fn present_layers_for_review(&mut self, ctx: &egui::Context, params: CpuPresentParams<'_>) -> Result<egui::TextureId> {
        let view = params.view;
        if self.last_scope_gen != params.scope_gen {
            self.last_scope_gen = params.scope_gen;
            self.last_size = None;
            self.last_presented_view = None;
            self.held_review_frames = 0;
        }
        let w = ((f64::from(view.width) * f64::from(params.density)).ceil() as usize).clamp(1, 2048);
        let h = ((f64::from(view.height) * f64::from(params.density)).ceil() as usize).clamp(1, 2048);
        if params.retain_stale_for_review
            && params.incomplete
            && self.held_review_frames < 20
            && self.last_size == Some([w, h])
            && self.last_presented_view.as_ref() == Some(view)
            && let Some(tex) = self.texture.as_ref()
        {
            self.held_review_frames = self.held_review_frames.saturating_add(1);
            return Ok(tex.id());
        }
        self.held_review_frames = 0;
        self.last_size = Some([w, h]);
        self.last_presented_view = Some(view.clone());

        let total = w.saturating_mul(h);
        self.accum.resize(total, [1.0; 4]);
        self.accum.fill([1.0, 1.0, 1.0, 1.0]);
        self.layer_scratch.resize(total, [0.0; 4]);

        let sx_scale = w as f64 / f64::from(view.width.max(1));
        let sy_scale = h as f64 / f64::from(view.height.max(1));
        let side = TILE_PHYSICAL as usize;

        for (layer_id, spec) in params.stack.visible_layers_bottom_to_top() {
            let quads = params.layer_quads.get(usize::from(layer_id)).map_or(&[][..], Vec::as_slice);
            let layer_overlay = params.overlay.filter(|ov| ov.layer == layer_id);
            if quads.is_empty() && layer_overlay.is_none() {
                continue;
            }
            self.layer_scratch.fill([0.0; 4]);
            let mut min_x = w;
            let mut min_y = h;
            let mut max_x = 0usize;
            let mut max_y = 0usize;

            for &(rect, uv, rgba) in quads {
                let [x0, y0, x1, y1] = world_rect_to_screen(rect, view).map_err(|e| e.to_string())?;
                let px0 = (f64::from(x0) * sx_scale).floor().clamp(0.0, w as f64) as usize;
                let px1 = (f64::from(x1) * sx_scale).ceil().clamp(0.0, w as f64) as usize;
                let py0 = (f64::from(y0) * sy_scale).floor().clamp(0.0, h as f64) as usize;
                let py1 = (f64::from(y1) * sy_scale).ceil().clamp(0.0, h as f64) as usize;
                let span_x = (f64::from(x1) - f64::from(x0)) * sx_scale;
                let span_y = (f64::from(y1) - f64::from(y0)) * sy_scale;
                if px0 >= px1 || py0 >= py1 || span_x <= 0.0 || span_y <= 0.0 {
                    continue;
                }
                min_x = min_x.min(px0);
                min_y = min_y.min(py0);
                max_x = max_x.max(px1);
                max_y = max_y.max(py1);
                for py in py0..py1 {
                    let fy = ((py as f64 + 0.5 - f64::from(y0) * sy_scale) / span_y).clamp(0.0, 1.0);
                    let v = f64::from(uv[1]) + fy * f64::from(uv[3] - uv[1]);
                    let ty = ((v * side as f64).floor() as usize).min(side.saturating_sub(1));
                    let row = py * w;
                    for px in px0..px1 {
                        let fx = ((px as f64 + 0.5 - f64::from(x0) * sx_scale) / span_x).clamp(0.0, 1.0);
                        let u = f64::from(uv[0]) + fx * f64::from(uv[2] - uv[0]);
                        let tx = ((u * side as f64).floor() as usize).min(side.saturating_sub(1));
                        let off = (ty * side + tx) * 4;
                        if let (Some(src), Some(dst)) = (rgba.get(off..off + 4), self.layer_scratch.get_mut(row + px)) {
                            *dst = [f32::from(src[0]) / 255.0, f32::from(src[1]) / 255.0, f32::from(src[2]) / 255.0, f32::from(src[3]) / 255.0];
                        }
                    }
                }
            }

            if let Some(ov) = layer_overlay {
                let preserve_alpha = ov.effective_preserve_alpha(spec);
                let [ox0, oy0, ox1, oy1] = ov.screen_rect;
                let ow = ov.pixel_w as usize;
                let oh = ov.pixel_h as usize;
                let span_x = f64::from(ox1 - ox0);
                let span_y = f64::from(oy1 - oy0);
                if ow > 0 && oh > 0 && ox0.is_finite() && oy0.is_finite() && ox1.is_finite() && oy1.is_finite() && span_x > 0.0 && span_y > 0.0 {
                    let px0 = f64::from(ox0).floor().clamp(0.0, w as f64) as usize;
                    let px1 = f64::from(ox1).ceil().clamp(0.0, w as f64) as usize;
                    let py0 = f64::from(oy0).floor().clamp(0.0, h as f64) as usize;
                    let py1 = f64::from(oy1).ceil().clamp(0.0, h as f64) as usize;
                    if px0 < px1 && py0 < py1 {
                        min_x = min_x.min(px0);
                        min_y = min_y.min(py0);
                        max_x = max_x.max(px1);
                        max_y = max_y.max(py1);
                        for py in py0..py1 {
                            let fy = ((py as f64 + 0.5 - f64::from(oy0)) / span_y).clamp(0.0, 1.0);
                            let sy = ((fy * oh as f64).floor() as usize).min(oh.saturating_sub(1));
                            let row = py * w;
                            for px in px0..px1 {
                                let fx = ((px as f64 + 0.5 - f64::from(ox0)) / span_x).clamp(0.0, 1.0);
                                let sx = ((fx * ow as f64).floor() as usize).min(ow.saturating_sub(1));
                                let off = (sy * ow + sx) * 4;
                                let (Some(src), Some(dst)) = (ov.premul_rgba.get(off..off + 4), self.layer_scratch.get_mut(row + px)) else {
                                    continue;
                                };
                                let sa = f32::from(src[3]) / 255.0;
                                if sa <= 0.0 {
                                    continue;
                                }
                                let sr = f32::from(src[0]) / 255.0;
                                let sg = f32::from(src[1]) / 255.0;
                                let sb = f32::from(src[2]) / 255.0;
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
                }
            }

            if min_x >= max_x || min_y >= max_y {
                continue;
            }
            let op = spec.clamped_opacity();
            if spec.blend_mode.is_normal() {
                for py in min_y..max_y {
                    let row = py * w;
                    for px in min_x..max_x {
                        let idx = row + px;
                        let (Some(&s), Some(d)) = (self.layer_scratch.get(idx), self.accum.get_mut(idx)) else {
                            continue;
                        };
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
                let color_mode = to_color_blend_mode(spec.blend_mode);
                for py in min_y..max_y {
                    let row = py * w;
                    for px in min_x..max_x {
                        let idx = row + px;
                        let (Some(&s), Some(d)) = (self.layer_scratch.get(idx), self.accum.get_mut(idx)) else {
                            continue;
                        };
                        if s[3] <= 0.0 {
                            continue;
                        }
                        blend_layer_pixel_over(d, s, color_mode, op);
                    }
                }
            }
        }

        let mut pixels = Vec::with_capacity(total);
        for c in &self.accum {
            let a = c[3].clamp(0.0, 1.0);
            pixels.push(egui::Color32::from_rgba_premultiplied(
                (c[0].clamp(0.0, a) * 255.0).round() as u8,
                (c[1].clamp(0.0, a) * 255.0).round() as u8,
                (c[2].clamp(0.0, a) * 255.0).round() as u8,
                (a * 255.0).round() as u8,
            ));
        }
        let image = egui::ColorImage { size: [w, h], source_size: egui::vec2(view.width as f32, view.height as f32), pixels };
        let handle = match self.texture.as_mut() {
            Some(tex) => {
                tex.set(image, egui::TextureOptions::LINEAR);
                tex
            }
            None => {
                let tex = ctx.load_texture("komaphone-world-cpu-fallback", image, egui::TextureOptions::LINEAR);
                self.texture.insert(tex)
            }
        };
        Ok(handle.id())
    }
}
