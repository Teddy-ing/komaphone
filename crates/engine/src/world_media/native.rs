use std::io::Cursor;
use std::sync::Arc;

use image::{ImageDecoder, ImageEncoder, ImageReader};
use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::patch::{PatchAssetRole, PatchKind};
use photocraft_scene::shared::{AcceptedOp, LAYER_COUNT, LayerBlendMode, MediaId, PatchId, WorldState};
use photocraft_scene::spatial::{WorldRect, viewport_world_rect, viewport_world_rect_overview, world_rect_to_screen, world_rect_to_screen_overview};
use photocraft_scene::{StrokeId, Viewport, coordinates, render, round};
use sha2::{Digest, Sha256};

use super::{RenderStats, WorldImage};
use crate::world_tiles::{ChronologicalKey, SceneDirtyDelta, SceneObject, SummaryEpoch, SummaryKey, WorldSceneIndex};
use crate::{EngineError, Result};

mod exports;
pub use exports::*;

pub const MAX_RENDER_SIDE: u32 = 2048;
const MAX_STROKE_RASTER_SAMPLES: u64 = 268_435_456;

fn error(message: impl Into<String>) -> EngineError {
    EngineError::Other(message.into())
}
fn other(message: impl std::fmt::Display) -> EngineError {
    error(message.to_string())
}

enum ExportItem {
    Stroke(StrokeId),
    Media(MediaId),
    Patch(PatchId),
    Summary(SummaryKey, SummaryEpoch),
}

/// Build a canonical `MediaFrame` descriptor for fetching or validating a patch PNG blob.
pub fn patch_asset_frame(hash: AssetHash, byte_len: u64, width: u32, height: u32) -> MediaFrame {
    MediaFrame { hash, byte_len, width, height, duration_ms: 100 }
}

/// A pinned scene and octave-bucketed `WorldSceneIndex`, reused across camera,
/// incremental review/edit updates, tiled GPU presentation, and CPU exports.
/// Lifts the legacy `MAX_VISIBLE_STROKES = 4,096` overview ceiling via bounded
/// sparse per-layer micro-summaries while preserving 8-layer stacking order and
/// chronological shared-paper compositing within each layer.
#[derive(Clone)]
pub struct WorldRenderer {
    index: Arc<WorldSceneIndex>,
    decoded: Option<(MediaFrame, image::RgbaImage)>,
    decoded_gray: Option<(MediaFrame, image::GrayImage)>,
    pub stats: RenderStats,
}

#[derive(Clone, Debug)]
pub enum VisibleObject {
    Stroke(Box<photocraft_scene::shared::SharedStroke>),
    Media(Box<photocraft_scene::shared::SharedMedia>),
    Patch(Box<photocraft_scene::shared::SharedPatch>),
}

impl WorldRenderer {
    pub fn new(world: &WorldState) -> Result<Self> {
        let index = Arc::new(WorldSceneIndex::new(world)?);
        Ok(Self { index, decoded: None, decoded_gray: None, stats: RenderStats::default() })
    }

    pub fn from_index(index: Arc<WorldSceneIndex>) -> Self {
        Self { index, decoded: None, decoded_gray: None, stats: RenderStats::default() }
    }

    pub fn world(&self) -> &WorldState {
        self.index.world()
    }

    /// Lock-free shared reference to the underlying octave-bucketed spatial index.
    pub fn index(&self) -> &Arc<WorldSceneIndex> {
        &self.index
    }

    /// Incrementally apply one accepted event in O(1), returning its per-layer dirty delta.
    pub fn apply_accepted(&mut self, event: &AcceptedOp) -> Result<SceneDirtyDelta> {
        Arc::make_mut(&mut self.index).apply_accepted(event)
    }

    /// Incrementally advance or rewind this renderer to `target_rev` relative to `canonical`.
    pub fn step_review_to(&mut self, canonical: &WorldState, target_rev: u64) -> Result<SceneDirtyDelta> {
        if canonical.canvas != self.index.world().canvas || target_rev > canonical.revision {
            return Err(error("Invalid incremental review target"));
        }
        if target_rev == self.index.world().revision {
            return Ok(SceneDirtyDelta::default());
        }
        Arc::make_mut(&mut self.index).step_review_to(canonical, target_rev)
    }

    /// Incrementally reconcile a diverged history (e.g. peer-interleaved optimistic shift)
    /// without rebuilding unaffected spatial buckets or summary pyramid nodes.
    /// Runs the fallible read-only pre-pass before cloning `Arc<WorldSceneIndex>` so
    /// `Ok(None)` fallback and `Err(_)` avoid cloning or partial mutation (`HIC-14`).
    pub fn reconcile_diverged(&mut self, target: &WorldState) -> Result<Option<SceneDirtyDelta>> {
        let Some(plan) = self.index.plan_reconcile_diverged(target)? else {
            return Ok(None);
        };
        Ok(Some(Arc::make_mut(&mut self.index).apply_reconcile_plan(plan, target)))
    }

    /// Prefetch current image descriptors without copying retained strokes or
    /// hitting the legacy 4,096-stroke overview cap.
    pub fn media_frames(&mut self, view: &Viewport, elapsed_ms: u64) -> Result<(Vec<MediaFrame>, bool)> {
        coordinates::validate_view(view).map_err(other)?;
        if view.camera.canvas != self.world().canvas {
            return Err(error("Viewport belongs to another canvas"));
        }
        let rect = viewport_world_rect(view).map_err(other)?;
        let ids = self.index.query_world_rect_media(rect);
        let mut frames = Vec::new();
        let mut animated = false;
        for id in ids {
            let Some(shared) = self.world().media.get(&id) else {
                continue;
            };
            if self.world().layers.get(usize::from(shared.media.layer)).is_none_or(|l| l.opacity <= 0.0) {
                continue;
            }
            let media = &shared.media;
            let start = coordinates::point_to_screen(view, coordinates::point(&media.anchor, media.offset).map_err(other)?).map_err(other)?;
            let end = coordinates::point_to_screen(
                view,
                coordinates::point(&media.anchor, [media.offset[0] + media.width, media.offset[1] + media.height]).map_err(other)?,
            )
            .map_err(other)?;
            if end[0] <= 0.0 || end[1] <= 0.0 || start[0] >= f64::from(view.width) || start[1] >= f64::from(view.height) {
                continue;
            }
            animated |= media.frames.len() > 1;
            frames.push(media.frame_at(elapsed_ms).map_err(other)?.1.clone());
        }
        Ok((frames, animated))
    }

    /// Indexed, ordered direct display derivatives intersecting `view`.
    /// Never fails on > 4,096 overview strokes.
    pub fn visible_content(&mut self, view: &Viewport) -> Result<Vec<VisibleObject>> {
        coordinates::validate_view(view).map_err(other)?;
        if view.camera.canvas != self.world().canvas {
            return Err(error("Viewport belongs to another canvas"));
        }
        let rect = viewport_world_rect(view).map_err(other)?;
        let tpp = view_pixel_pitch(view)?;
        let query = self.index.query_rect_at_pitch(rect, tpp);
        self.stats = RenderStats {
            indexed_references: self.index.indexed_references(),
            queried_cells: 1 + query.summary_nodes_visited,
            candidates: query.direct.len(),
            ..Default::default()
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut ordered = Vec::with_capacity(query.direct.len());
        for obj in query.direct {
            if !seen.insert(obj) {
                continue;
            }
            let Some(entry) = self.index.entry(obj) else { continue };
            if self.world().layers.get(usize::from(entry.layer)).is_none_or(|l| l.opacity <= 0.0) {
                continue;
            }
            if !object_intersects_screen(self.world(), obj, view)? {
                continue;
            }
            ordered.push((ChronologicalKey::entry(entry), obj));
        }
        if !query.summaries.is_empty() && ordered.len() < 4096 {
            for obj in self.index.query_rect_any(rect, 4096) {
                if ordered.len() >= 4096 {
                    break;
                }
                if !seen.insert(obj) {
                    continue;
                }
                let Some(entry) = self.index.entry(obj) else { continue };
                if self.world().layers.get(usize::from(entry.layer)).is_none_or(|l| l.opacity <= 0.0) {
                    continue;
                }
                if !object_intersects_screen(self.world(), obj, view)? {
                    continue;
                }
                ordered.push((ChronologicalKey::entry(entry), obj));
            }
        }
        ordered.sort_unstable_by_key(|(k, _)| *k);
        let mut result = Vec::with_capacity(ordered.len());
        for (_, obj) in ordered {
            match obj {
                SceneObject::Stroke(id) => {
                    let mut shared = self.world().strokes.get(&id).ok_or_else(|| error("Missing visible stroke"))?.clone();
                    if stroke_extent(&shared.stroke) * coordinates::scale_ratio(shared.stroke.anchor.depth, &view.camera).map_err(other)? <= 2.0 {
                        shared.stroke = render::decimate(&shared.stroke, photocraft_scene::MAX_SUMMARY_POINTS).map_err(other)?;
                    }
                    self.stats.source_points += shared.stroke.points.len();
                    result.push(VisibleObject::Stroke(Box::new(shared)));
                }
                SceneObject::Media(id) => {
                    result.push(VisibleObject::Media(Box::new(self.world().media.get(&id).ok_or_else(|| error("Missing visible media"))?.clone())));
                }
                SceneObject::Patch(id) => {
                    result.push(VisibleObject::Patch(Box::new(self.world().patches.get(&id).ok_or_else(|| error("Missing visible patch"))?.clone())));
                }
            }
        }
        Ok(result)
    }

    /// Always renders using canonical shared layer order and opacities (`hidden_layers = 0`),
    /// ignoring any local personal hide flags.
    pub fn render(&mut self, view: &Viewport, elapsed_ms: u64, resolve: &mut dyn FnMut(&MediaFrame) -> Result<Vec<u8>>) -> Result<WorldImage> {
        self.render_with(view, elapsed_ms, resolve, &mut || true)
    }

    /// Always renders using canonical shared layer order and opacities (`hidden_layers = 0`),
    /// ignoring any local personal hide flags.
    pub fn render_with(
        &mut self,
        view: &Viewport,
        elapsed_ms: u64,
        resolve: &mut dyn FnMut(&MediaFrame) -> Result<Vec<u8>>,
        progress: &mut dyn FnMut() -> bool,
    ) -> Result<WorldImage> {
        let pixels = self.render_layers_internal(view, elapsed_ms, u8::MAX, true, true, false, resolve, progress)?;
        Ok(WorldImage { width: view.width, height: view.height, pixels })
    }

    /// Thumbnail/overview-only variant of [`Self::render_with`] allowing depth-0 zoom below
    /// `MIN_ROOT_ZOOM` so wide canvases fit completely inside their thumbnail.
    /// Never use for interactive or wire-validated viewports.
    pub fn render_overview_with(
        &mut self,
        view: &Viewport,
        elapsed_ms: u64,
        resolve: &mut dyn FnMut(&MediaFrame) -> Result<Vec<u8>>,
        progress: &mut dyn FnMut() -> bool,
    ) -> Result<WorldImage> {
        let pixels = self.render_layers_internal(view, elapsed_ms, u8::MAX, true, true, true, resolve, progress)?;
        Ok(WorldImage { width: view.width, height: view.height, pixels })
    }

    /// Render a bounded viewport capture in premultiplied `[f32; 4]` sRGBA for Blender,
    /// Paint Bucket, or Eyedropper.
    ///
    /// - Single active layer: pass `layer_mask = 1 << L`, `opaque_paper = false`, `apply_layer_opacity = false`.
    /// - Sample All Layers: pass `layer_mask = !hidden_layers`, `opaque_paper = true`, `apply_layer_opacity = true`.
    pub fn render_capture_premul(
        &mut self,
        view: &Viewport,
        elapsed_ms: u64,
        layer_mask: u8,
        opaque_paper: bool,
        apply_layer_opacity: bool,
        resolve: &mut dyn FnMut(&MediaFrame) -> Result<Vec<u8>>,
    ) -> Result<Vec<[f32; 4]>> {
        self.render_layers_internal(view, elapsed_ms, layer_mask, opaque_paper, apply_layer_opacity, false, resolve, &mut || true)
    }

    /// Render a bounded viewport capture as straight RGBA8 bytes (suitable for
    /// flood fill tolerance matching and Eyedropper sampling).
    pub fn render_capture_rgba(
        &mut self,
        view: &Viewport,
        elapsed_ms: u64,
        layer_mask: u8,
        opaque_paper: bool,
        apply_layer_opacity: bool,
        resolve: &mut dyn FnMut(&MediaFrame) -> Result<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let premul = self.render_capture_premul(view, elapsed_ms, layer_mask, opaque_paper, apply_layer_opacity, resolve)?;
        let mut out = Vec::with_capacity(premul.len().saturating_mul(4));
        for px in premul {
            let a = px[3].clamp(0.0, 1.0);
            if opaque_paper {
                out.push((px[0].clamp(0.0, 1.0) * 255.0).round() as u8);
                out.push((px[1].clamp(0.0, 1.0) * 255.0).round() as u8);
                out.push((px[2].clamp(0.0, 1.0) * 255.0).round() as u8);
                out.push((a * 255.0).round() as u8);
            } else if a <= 1e-6 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                out.push(((px[0] / a).clamp(0.0, 1.0) * 255.0).round() as u8);
                out.push(((px[1] / a).clamp(0.0, 1.0) * 255.0).round() as u8);
                out.push(((px[2] / a).clamp(0.0, 1.0) * 255.0).round() as u8);
                out.push((a * 255.0).round() as u8);
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_layers_internal(
        &mut self,
        view: &Viewport,
        elapsed_ms: u64,
        layer_mask: u8,
        opaque_paper: bool,
        apply_layer_opacity: bool,
        allow_overview: bool,
        resolve: &mut dyn FnMut(&MediaFrame) -> Result<Vec<u8>>,
        progress: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<[f32; 4]>> {
        if allow_overview {
            coordinates::validate_view_overview(view).map_err(other)?;
        } else {
            coordinates::validate_view(view).map_err(other)?;
        }
        if view.camera.canvas != self.world().canvas || view.width > MAX_RENDER_SIDE || view.height > MAX_RENDER_SIDE {
            return Err(error("Choose a same-canvas output no larger than 2048 × 2048"));
        }
        let rect = if allow_overview { viewport_world_rect_overview(view).map_err(other)? } else { viewport_world_rect(view).map_err(other)? };
        let tpp = view_pixel_pitch(view)?;
        let query = self.index.query_rect_at_pitch(rect, tpp);
        let plans = build_export_plans_by_layer(&self.index, &query, view, layer_mask, allow_overview)?;

        self.stats = RenderStats {
            indexed_references: self.index.indexed_references(),
            queried_cells: 1 + query.summary_nodes_visited,
            candidates: query.direct.len() + query.summaries.len(),
            ..Default::default()
        };

        let count = usize::try_from(u64::from(view.width) * u64::from(view.height)).map_err(other)?;
        let mut output = vec![if opaque_paper { [1.0; 4] } else { [0.0; 4] }; count];
        let mut layer_buf = LayerBuffer::new(count);

        let layer_order = self.index.world().layer_order;
        let layer_opacities: [f32; LAYER_COUNT] = std::array::from_fn(|i| self.index.world().layers[i].opacity.clamp(0.0, 1.0));
        let layer_blend_modes: [LayerBlendMode; LAYER_COUNT] = std::array::from_fn(|i| self.index.world().layers[i].blend_mode);

        for layer_idx in layer_order {
            if (layer_mask & (1u8 << layer_idx)) == 0 {
                continue;
            }
            let li = usize::from(layer_idx);
            let Some(plan) = plans.get(li) else { continue };
            if plan.is_empty() {
                continue;
            }
            let (layer_mode, layer_opacity) = if apply_layer_opacity { (layer_blend_modes[li], layer_opacities[li]) } else { (LayerBlendMode::Normal, 1.0) };
            if layer_opacity <= 0.0 {
                continue;
            }

            for (_, item) in plan {
                if !progress() {
                    return Err(error("Export cancelled; saved artwork is unchanged"));
                }
                match item {
                    ExportItem::Stroke(id) => {
                        let source = &self.index.world().strokes.get(id).ok_or_else(|| error("Missing stroke"))?.stroke;
                        let extent = stroke_extent(source);
                        let scale = if allow_overview {
                            coordinates::scale_ratio_overview(source.anchor.depth, &view.camera).map_err(other)?
                        } else {
                            coordinates::scale_ratio(source.anchor.depth, &view.camera).map_err(other)?
                        };
                        let summary;
                        let stroke = if extent * scale <= 2.0 {
                            summary = render::decimate(source, photocraft_scene::MAX_SUMMARY_POINTS).map_err(other)?;
                            &summary
                        } else {
                            source
                        };
                        self.stats.source_points += stroke.points.len();
                        let mut stroke_work = 0u64;
                        if stroke.brush.is_some() {
                            let raster = if allow_overview {
                                crate::world_brush::rasterize_world_stroke_overview(stroke, view, 1.0, &mut stroke_work, MAX_STROKE_RASTER_SAMPLES)?
                            } else {
                                crate::world_brush::rasterize_world_stroke(stroke, view, 1.0, &mut stroke_work, MAX_STROKE_RASTER_SAMPLES)?
                            };
                            if let Some(raster) = raster {
                                self.stats.raster_samples = self.stats.raster_samples.saturating_add(stroke_work);
                                layer_buf.composite_brush(&raster, view.width, stroke.preserve_alpha);
                                self.stats.rendered_objects += 1;
                            }
                        } else if let Some(projected) =
                            (if allow_overview { render::project_overview(stroke, view) } else { render::project(stroke, view) }).map_err(other)?
                        {
                            let mesh =
                                round::mesh(&projected.paths, projected.width, [view.width, view.height], 1.0, round::MAX_MESH_VERTICES).map_err(other)?;
                            for triangle in mesh.indices.as_chunks::<3>().0 {
                                let a = mesh.vertices.get(triangle[0] as usize).ok_or_else(|| error("Invalid stroke triangle"))?;
                                let b = mesh.vertices.get(triangle[1] as usize).ok_or_else(|| error("Invalid stroke triangle"))?;
                                let c = mesh.vertices.get(triangle[2] as usize).ok_or_else(|| error("Invalid stroke triangle"))?;
                                layer_buf.triangle([a.position, b.position, c.position], [a.coverage, b.coverage, c.coverage], view, &mut stroke_work)?;
                            }
                            for polygon in &projected.fills {
                                if let Some(&first) = polygon.first() {
                                    for edge in polygon.get(1..).unwrap_or_default().windows(2) {
                                        layer_buf.triangle([first, edge[0], edge[1]], [1.0; 3], view, &mut stroke_work)?;
                                    }
                                }
                            }
                            self.stats.raster_samples = self.stats.raster_samples.saturating_add(stroke_work);
                            layer_buf.apply_coverage(projected.color.rgba, projected.erase, stroke.preserve_alpha);
                            self.stats.rendered_objects += 1;
                        }
                    }
                    ExportItem::Media(id) => {
                        let media = self.world().media.get(id).ok_or_else(|| error("Missing media"))?.media.clone();
                        let (_, descriptor) = media.frame_at(elapsed_ms).map_err(other)?;
                        if self.decoded.as_ref().is_none_or(|(cached, _)| cached != descriptor) {
                            self.decoded = Some((descriptor.clone(), decode_frame(descriptor, &resolve(descriptor)?)?));
                        }
                        let image = &self.decoded.as_ref().ok_or_else(|| error("Missing decoded frame"))?.1;
                        self.stats.decoded_asset_bytes = image.as_raw().len();
                        let start = project_point(view, coordinates::point(&media.anchor, media.offset).map_err(other)?, allow_overview)?;
                        let end = project_point(
                            view,
                            coordinates::point(&media.anchor, [media.offset[0] + media.width, media.offset[1] + media.height]).map_err(other)?,
                            allow_overview,
                        )?;
                        let mut media_work = 0u64;
                        layer_buf.image(image, start, end, view, media.preserve_alpha, &mut media_work)?;
                        self.stats.raster_samples = self.stats.raster_samples.saturating_add(media_work);
                        self.stats.rendered_objects += 1;
                    }
                    ExportItem::Patch(id) => {
                        let patch = self.world().patches.get(id).ok_or_else(|| error("Missing raster patch"))?.patch.clone();
                        let start = project_point(view, coordinates::point(&patch.anchor, patch.offset).map_err(other)?, allow_overview)?;
                        let end = project_point(
                            view,
                            coordinates::point(&patch.anchor, [patch.offset[0] + patch.width, patch.offset[1] + patch.height]).map_err(other)?,
                            allow_overview,
                        )?;
                        let mut patch_work = 0u64;
                        match &patch.kind {
                            PatchKind::Blend { asset, byte_len, mask_asset, mask_byte_len } => {
                                let rgba_desc = patch_asset_frame(*asset, *byte_len, patch.pixel_w, patch.pixel_h);
                                let mask_desc = patch_asset_frame(*mask_asset, *mask_byte_len, patch.pixel_w, patch.pixel_h);
                                if self.decoded.as_ref().is_none_or(|(cached, _)| cached != &rgba_desc) {
                                    self.decoded = Some((rgba_desc.clone(), decode_frame(&rgba_desc, &resolve(&rgba_desc)?)?));
                                }
                                if self.decoded_gray.as_ref().is_none_or(|(cached, _)| cached != &mask_desc) {
                                    self.decoded_gray = Some((mask_desc.clone(), decode_gray_frame(&mask_desc, &resolve(&mask_desc)?)?));
                                }
                                let rgba_img = &self.decoded.as_ref().ok_or_else(|| error("Missing decoded blend RGBA"))?.1;
                                let mask_img = &self.decoded_gray.as_ref().ok_or_else(|| error("Missing decoded blend mask"))?.1;
                                self.stats.decoded_asset_bytes = rgba_img.as_raw().len().saturating_add(mask_img.as_raw().len());
                                layer_buf.blend_patch(rgba_img, mask_img, start, end, view, patch.preserve_alpha, &mut patch_work)?;
                            }
                            PatchKind::Fill { color, mask_asset, mask_byte_len } => {
                                let mask_desc = patch_asset_frame(*mask_asset, *mask_byte_len, patch.pixel_w, patch.pixel_h);
                                if self.decoded_gray.as_ref().is_none_or(|(cached, _)| cached != &mask_desc) {
                                    self.decoded_gray = Some((mask_desc.clone(), decode_gray_frame(&mask_desc, &resolve(&mask_desc)?)?));
                                }
                                let mask_img = &self.decoded_gray.as_ref().ok_or_else(|| error("Missing decoded fill mask"))?.1;
                                self.stats.decoded_asset_bytes = mask_img.as_raw().len();
                                layer_buf.fill_patch(color.rgba, mask_img, start, end, view, patch.preserve_alpha, &mut patch_work)?;
                            }
                        }
                        self.stats.raster_samples = self.stats.raster_samples.saturating_add(patch_work);
                        self.stats.rendered_objects += 1;
                    }
                    ExportItem::Summary(skey, epoch) => {
                        layer_buf.summary(*skey, epoch, view, allow_overview)?;
                        self.stats.rendered_objects += 1;
                    }
                }
            }
            layer_buf.composite_with_blend(&mut output, layer_mode, layer_opacity);
        }
        Ok(output)
    }
}

fn view_pixel_pitch(view: &Viewport) -> Result<i128> {
    let unit = coordinates::local_unit(view.camera.region.depth).map_err(other)? as f64;
    let tpp = (unit / view.camera.zoom).max(1.0);
    if !tpp.is_finite() {
        return Err(error("Invalid viewport pixel pitch"));
    }
    Ok(tpp.floor() as i128)
}

fn project_point(view: &Viewport, pt: photocraft_scene::Point, allow_overview: bool) -> Result<[f64; 2]> {
    if allow_overview { coordinates::point_to_screen_overview(view, pt).map_err(other) } else { coordinates::point_to_screen(view, pt).map_err(other) }
}

fn object_intersects_screen(world: &WorldState, obj: SceneObject, view: &Viewport) -> Result<bool> {
    match obj {
        SceneObject::Stroke(_) => Ok(true),
        SceneObject::Media(id) => media_intersects_screen(world, id, view, false),
        SceneObject::Patch(id) => patch_intersects_screen(world, id, view, false),
    }
}

fn media_intersects_screen(world: &WorldState, id: MediaId, view: &Viewport, allow_overview: bool) -> Result<bool> {
    let Some(shared) = world.media.get(&id) else {
        return Ok(false);
    };
    let media = &shared.media;
    let start = project_point(view, coordinates::point(&media.anchor, media.offset).map_err(other)?, allow_overview)?;
    let end = project_point(
        view,
        coordinates::point(&media.anchor, [media.offset[0] + media.width, media.offset[1] + media.height]).map_err(other)?,
        allow_overview,
    )?;
    Ok(!(end[0] <= 0.0 || end[1] <= 0.0 || start[0] >= f64::from(view.width) || start[1] >= f64::from(view.height)))
}

fn patch_intersects_screen(world: &WorldState, id: PatchId, view: &Viewport, allow_overview: bool) -> Result<bool> {
    let Some(shared) = world.patches.get(&id) else {
        return Ok(false);
    };
    let patch = &shared.patch;
    let start = project_point(view, coordinates::point(&patch.anchor, patch.offset).map_err(other)?, allow_overview)?;
    let end = project_point(
        view,
        coordinates::point(&patch.anchor, [patch.offset[0] + patch.width, patch.offset[1] + patch.height]).map_err(other)?,
        allow_overview,
    )?;
    Ok(!(end[0] <= 0.0 || end[1] <= 0.0 || start[0] >= f64::from(view.width) || start[1] >= f64::from(view.height)))
}

fn build_export_plans_by_layer(
    index: &WorldSceneIndex,
    query: &crate::world_tiles::TileQuery,
    view: &Viewport,
    layer_mask: u8,
    allow_overview: bool,
) -> Result<[Vec<(ChronologicalKey, ExportItem)>; LAYER_COUNT]> {
    let mut plans: [Vec<(ChronologicalKey, ExportItem)>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());
    let mut direct_revs: [Vec<(u64, WorldRect)>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());

    for &obj in &query.direct {
        let Some(entry) = index.entry(obj) else { continue };
        let li = usize::from(entry.layer);
        if li >= LAYER_COUNT || (layer_mask & (1u8 << entry.layer)) == 0 {
            continue;
        }
        match obj {
            SceneObject::Stroke(id) => {
                plans[li].push((ChronologicalKey::stroke(entry.created_rev, entry.device, id), ExportItem::Stroke(id)));
                direct_revs[li].push((entry.created_rev, entry.rect));
            }
            SceneObject::Media(id) => {
                if !media_intersects_screen(index.world(), id, view, allow_overview)? {
                    continue;
                }
                plans[li].push((ChronologicalKey::media(entry.created_rev, entry.device, id), ExportItem::Media(id)));
                direct_revs[li].push((entry.created_rev, entry.rect));
            }
            SceneObject::Patch(id) => {
                if !patch_intersects_screen(index.world(), id, view, allow_overview)? {
                    continue;
                }
                plans[li].push((ChronologicalKey::patch(entry.created_rev, entry.device, id), ExportItem::Patch(id)));
                direct_revs[li].push((entry.created_rev, entry.rect));
            }
        }
    }

    for (skey, epoch) in &query.summaries {
        let li = usize::from(epoch.layer);
        if li >= LAYER_COUNT || (layer_mask & (1u8 << epoch.layer)) == 0 {
            continue;
        }
        let srect = skey.world_rect();
        let mut splits = Vec::new();
        for &(rev, drect) in &direct_revs[li] {
            if rev > epoch.min_rev && rev < epoch.max_rev && drect.intersects(&srect) {
                splits.push(rev);
            }
        }
        if splits.is_empty() {
            plans[li].push((ChronologicalKey::summary(epoch.min_rev, *skey), ExportItem::Summary(*skey, epoch.clone())));
        } else {
            splits.sort_unstable();
            splits.dedup();
            for sub in index.split_summary_epochs_for_layer(*skey, epoch.layer, &splits) {
                plans[li].push((ChronologicalKey::summary(sub.min_rev, *skey), ExportItem::Summary(*skey, sub)));
            }
        }
    }

    for plan in &mut plans {
        plan.sort_by_key(|(k, _)| *k);
    }
    Ok(plans)
}

fn stroke_extent(stroke: &photocraft_scene::Stroke) -> f64 {
    let mut min = [f64::INFINITY; 2];
    let mut max = [f64::NEG_INFINITY; 2];
    for point in &stroke.points {
        for axis in 0..2 {
            min[axis] = min[axis].min(point[axis]);
            max[axis] = max[axis].max(point[axis]);
        }
    }
    let reach = stroke.brush.as_ref().map_or(1.0, |brush| brush.reach_factor());
    (max[0] - min[0]).max(max[1] - min[1]) + stroke.width * reach
}

fn sample_bilinear_rgba_img(image: &image::RgbaImage, fx: f64, fy: f64) -> [f32; 4] {
    let w = i64::from(image.width());
    let h = i64::from(image.height());
    if w <= 0 || h <= 0 {
        return [0.0; 4];
    }
    let x0 = fx.floor() as i64;
    let y0 = fy.floor() as i64;
    let tx = (fx - x0 as f64).clamp(0.0, 1.0) as f32;
    let ty = (fy - y0 as f64).clamp(0.0, 1.0) as f32;
    let cx0 = x0.clamp(0, w - 1) as u32;
    let cy0 = y0.clamp(0, h - 1) as u32;
    let cx1 = (x0 + 1).clamp(0, w - 1) as u32;
    let cy1 = (y0 + 1).clamp(0, h - 1) as u32;
    let fetch = |x: u32, y: u32| -> [f32; 4] {
        let p = image.get_pixel_checked(x, y).map_or([0; 4], |px| px.0);
        [f32::from(p[0]) / 255.0, f32::from(p[1]) / 255.0, f32::from(p[2]) / 255.0, f32::from(p[3]) / 255.0]
    };
    let p00 = fetch(cx0, cy0);
    let p10 = fetch(cx1, cy0);
    let p01 = fetch(cx0, cy1);
    let p11 = fetch(cx1, cy1);
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    [
        p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11,
        p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11,
        p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11,
        p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11,
    ]
}

fn sample_bilinear_gray_img(image: &image::GrayImage, fx: f64, fy: f64) -> f32 {
    let w = i64::from(image.width());
    let h = i64::from(image.height());
    if w <= 0 || h <= 0 {
        return 0.0;
    }
    let x0 = fx.floor() as i64;
    let y0 = fy.floor() as i64;
    let tx = (fx - x0 as f64).clamp(0.0, 1.0) as f32;
    let ty = (fy - y0 as f64).clamp(0.0, 1.0) as f32;
    let cx0 = x0.clamp(0, w - 1) as u32;
    let cy0 = y0.clamp(0, h - 1) as u32;
    let cx1 = (x0 + 1).clamp(0, w - 1) as u32;
    let cy1 = (y0 + 1).clamp(0, h - 1) as u32;
    let fetch = |x: u32, y: u32| -> f32 { f32::from(image.get_pixel_checked(x, y).map_or(0, |px| px.0[0])) / 255.0 };
    let v00 = fetch(cx0, cy0);
    let v10 = fetch(cx1, cy0);
    let v01 = fetch(cx0, cy1);
    let v11 = fetch(cx1, cy1);
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    v00 * w00 + v10 * w10 + v01 * w01 + v11 * w11
}

struct LayerBuffer {
    pixels: Vec<[f32; 4]>,
    coverage: Vec<f32>,
    covered: Vec<usize>,
    dirty: Vec<usize>,
    marked: Vec<bool>,
}
impl LayerBuffer {
    fn new(count: usize) -> Self {
        Self { pixels: vec![[0.0; 4]; count], coverage: vec![0.0; count], covered: Vec::new(), dirty: Vec::new(), marked: vec![false; count] }
    }
    fn touch(&mut self, index: usize) {
        if let Some(marked) = self.marked.get_mut(index)
            && !*marked
        {
            *marked = true;
            self.dirty.push(index);
        }
    }
    fn composite_brush(&mut self, raster: &crate::world_brush::RasterizedBrushStroke, width: u32, preserve_alpha: bool) {
        let Self { pixels, dirty, marked, .. } = self;
        crate::world_brush::composite_brush_onto_layer(raster, pixels, width, preserve_alpha, |index| {
            if let Some(flag) = marked.get_mut(index)
                && !*flag
            {
                *flag = true;
                dirty.push(index);
            }
        });
    }
    fn summary(&mut self, skey: SummaryKey, epoch: &SummaryEpoch, view: &Viewport, allow_overview: bool) -> Result<()> {
        let w = view.width as usize;
        let h = view.height as usize;
        for &(sub_idx, px) in &epoch.cells {
            if px[3] <= 0.0 {
                continue;
            }
            let [x0, y0, x1, y1] = if allow_overview {
                world_rect_to_screen_overview(skey.subcell_rect(sub_idx), view).map_err(other)?
            } else {
                world_rect_to_screen(skey.subcell_rect(sub_idx), view).map_err(other)?
            };
            let sx0 = f64::from(x0).clamp(0.0, f64::from(view.width));
            let sy0 = f64::from(y0).clamp(0.0, f64::from(view.height));
            let sx1 = f64::from(x1).clamp(0.0, f64::from(view.width));
            let sy1 = f64::from(y1).clamp(0.0, f64::from(view.height));
            if sx0 >= sx1 || sy0 >= sy1 {
                continue;
            }
            let ix0 = sx0.floor() as usize;
            let ix1 = (sx1.ceil() as usize).min(w);
            let iy0 = sy0.floor() as usize;
            let iy1 = (sy1.ceil() as usize).min(h);
            for py in iy0..iy1 {
                let oy_frac = (sy1.min((py + 1) as f64) - sy0.max(py as f64)).clamp(0.0, 1.0) as f32;
                let row = py * w;
                for pxx in ix0..ix1 {
                    let ox_frac = (sx1.min((pxx + 1) as f64) - sx0.max(pxx as f64)).clamp(0.0, 1.0) as f32;
                    let weight = ox_frac * oy_frac;
                    if weight <= 0.0 {
                        continue;
                    }
                    let idx = row + pxx;
                    self.touch(idx);
                    if let Some(dst) = self.pixels.get_mut(idx) {
                        let sa = (px[3] * weight).clamp(0.0, 1.0);
                        let inv = 1.0 - sa;
                        dst[0] = (px[0] * weight + dst[0] * inv).clamp(0.0, 1.0);
                        dst[1] = (px[1] * weight + dst[1] * inv).clamp(0.0, 1.0);
                        dst[2] = (px[2] * weight + dst[2] * inv).clamp(0.0, 1.0);
                        dst[3] = (sa + dst[3] * inv).clamp(0.0, 1.0);
                    }
                }
            }
        }
        Ok(())
    }
    fn triangle(&mut self, points: [[f32; 2]; 3], alpha: [f32; 3], view: &Viewport, work: &mut u64) -> Result<()> {
        let [a, b, c] = points.map(|point| [f64::from(point[0]), f64::from(point[1])]);
        let edge = |p: [f64; 2], q: [f64; 2], r: [f64; 2]| (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0]);
        let area = edge(a, b, c);
        if !area.is_finite() || area.abs() < 1e-12 {
            return Ok(());
        }
        let min_x = a[0].min(b[0]).min(c[0]).floor().clamp(0.0, f64::from(view.width)) as u32;
        let max_x = a[0].max(b[0]).max(c[0]).ceil().clamp(0.0, f64::from(view.width)) as u32;
        let min_y = a[1].min(b[1]).min(c[1]).floor().clamp(0.0, f64::from(view.height)) as u32;
        let max_y = a[1].max(b[1]).max(c[1]).ceil().clamp(0.0, f64::from(view.height)) as u32;
        spend(work, u64::from(max_x - min_x) * u64::from(max_y - min_y))?;
        for y in min_y..max_y {
            for x in min_x..max_x {
                let sample = [f64::from(x) + 0.5, f64::from(y) + 0.5];
                let u = edge(b, c, sample) / area;
                let v = edge(c, a, sample) / area;
                let w = 1.0 - u - v;
                if u >= -1e-8 && v >= -1e-8 && w >= -1e-8 {
                    let coverage = (u * f64::from(alpha[0]) + v * f64::from(alpha[1]) + w * f64::from(alpha[2])).clamp(0.0, 1.0) as f32;
                    let index = y as usize * view.width as usize + x as usize;
                    let current = self.coverage.get_mut(index).ok_or_else(|| error("Raster index overflow"))?;
                    if coverage > *current {
                        if *current == 0.0 {
                            self.covered.push(index);
                        }
                        *current = coverage;
                    }
                }
            }
        }
        Ok(())
    }
    fn apply_coverage(&mut self, color: [f32; 4], erase: bool, preserve_alpha: bool) {
        let covered = std::mem::take(&mut self.covered);
        for &index in &covered {
            let coverage = self.coverage.get(index).copied().unwrap_or(0.0);
            if let Some(value) = self.coverage.get_mut(index) {
                *value = 0.0;
            }
            if coverage <= 0.0 {
                continue;
            }
            if preserve_alpha && (erase || self.pixels.get(index).is_none_or(|p| p[3] <= 1e-6)) {
                continue;
            }
            self.touch(index);
            if let Some(pixel) = self.pixels.get_mut(index) {
                if erase {
                    for value in pixel {
                        *value *= 1.0 - coverage;
                    }
                } else if preserve_alpha {
                    let dst_a = pixel[3].clamp(0.0, 1.0);
                    let alpha = (coverage * color[3]).clamp(0.0, 1.0);
                    let inv = 1.0 - alpha;
                    for axis in 0..3 {
                        pixel[axis] = ((color[axis] * dst_a) * alpha + pixel[axis] * inv).clamp(0.0, dst_a);
                    }
                } else {
                    let alpha = (coverage * color[3]).clamp(0.0, 1.0);
                    let inv = 1.0 - alpha;
                    for axis in 0..3 {
                        pixel[axis] = color[axis] * alpha + pixel[axis] * inv;
                    }
                    pixel[3] = alpha + pixel[3] * inv;
                }
            }
        }
        self.covered = covered;
        self.covered.clear();
    }
    fn composite_with_blend(&mut self, output: &mut [[f32; 4]], mode: LayerBlendMode, opacity: f32) {
        let op = opacity.clamp(0.0, 1.0);
        if mode.is_normal() {
            for index in self.dirty.drain(..) {
                if let (Some(source), Some(target)) = (self.pixels.get_mut(index), output.get_mut(index)) {
                    let sa = (source[3] * op).clamp(0.0, 1.0);
                    if sa > 0.0 {
                        let inv = 1.0 - sa;
                        let out_a = (sa + target[3] * inv).clamp(0.0, 1.0);
                        for axis in 0..3 {
                            target[axis] = (source[axis] * op + target[axis] * inv).clamp(0.0, out_a);
                        }
                        target[3] = out_a;
                    }
                    *source = [0.0; 4];
                }
                if let Some(marked) = self.marked.get_mut(index) {
                    *marked = false;
                }
            }
        } else {
            let color_mode = crate::world_brush::to_color_blend_mode(mode);
            for index in self.dirty.drain(..) {
                if let (Some(source), Some(target)) = (self.pixels.get_mut(index), output.get_mut(index)) {
                    crate::world_tiles::compose::blend_layer_pixel_over(target, *source, color_mode, op);
                    *source = [0.0; 4];
                }
                if let Some(marked) = self.marked.get_mut(index) {
                    *marked = false;
                }
            }
        }
    }
    fn image(&mut self, image: &image::RgbaImage, start: [f64; 2], end: [f64; 2], view: &Viewport, preserve_alpha: bool, work: &mut u64) -> Result<()> {
        if start.iter().chain(end.iter()).any(|n| !n.is_finite()) {
            return Err(error("Invalid projected media bounds"));
        }
        let size = [end[0] - start[0], end[1] - start[1]];
        if size[0] <= 0.0 || size[1] <= 0.0 {
            return Ok(());
        }
        let x0 = start[0].floor().clamp(0.0, f64::from(view.width)) as u32;
        let x1 = end[0].ceil().clamp(0.0, f64::from(view.width)) as u32;
        let y0 = start[1].floor().clamp(0.0, f64::from(view.height)) as u32;
        let y1 = end[1].ceil().clamp(0.0, f64::from(view.height)) as u32;
        spend(work, u64::from(x1 - x0) * u64::from(y1 - y0))?;
        for y in y0..y1 {
            for x in x0..x1 {
                let u = (f64::from(x) + 0.5 - start[0]) / size[0];
                let v = (f64::from(y) + 0.5 - start[1]) / size[1];
                if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                    continue;
                }
                let sx = ((u * f64::from(image.width())).floor() as u32).min(image.width().saturating_sub(1));
                let sy = ((v * f64::from(image.height())).floor() as u32).min(image.height().saturating_sub(1));
                let source = image.get_pixel_checked(sx, sy).ok_or_else(|| error("Invalid media pixel"))?.0;
                let alpha = f32::from(source[3]) / 255.0;
                if alpha <= 0.0 {
                    continue;
                }
                let index = y as usize * view.width as usize + x as usize;
                if preserve_alpha && self.pixels.get(index).is_none_or(|p| p[3] <= 1e-6) {
                    continue;
                }
                self.touch(index);
                let target = self.pixels.get_mut(index).ok_or_else(|| error("Invalid output pixel"))?;
                let inv = 1.0 - alpha;
                if preserve_alpha {
                    let dst_a = target[3].clamp(0.0, 1.0);
                    for axis in 0..3 {
                        target[axis] = ((f32::from(source[axis]) / 255.0 * dst_a) * alpha + target[axis] * inv).clamp(0.0, dst_a);
                    }
                } else {
                    for axis in 0..3 {
                        target[axis] = f32::from(source[axis]) / 255.0 * alpha + target[axis] * inv;
                    }
                    target[3] = alpha + target[3] * inv;
                }
            }
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn blend_patch(
        &mut self,
        rgba: &image::RgbaImage,
        mask: &image::GrayImage,
        start: [f64; 2],
        end: [f64; 2],
        view: &Viewport,
        preserve_alpha: bool,
        work: &mut u64,
    ) -> Result<()> {
        if start.iter().chain(end.iter()).any(|n| !n.is_finite()) {
            return Err(error("Invalid projected blend patch bounds"));
        }
        let size = [end[0] - start[0], end[1] - start[1]];
        if size[0] <= 0.0 || size[1] <= 0.0 || rgba.width() == 0 || rgba.height() == 0 || mask.width() != rgba.width() || mask.height() != rgba.height() {
            return Ok(());
        }
        let x0 = start[0].floor().clamp(0.0, f64::from(view.width)) as u32;
        let x1 = end[0].ceil().clamp(0.0, f64::from(view.width)) as u32;
        let y0 = start[1].floor().clamp(0.0, f64::from(view.height)) as u32;
        let y1 = end[1].ceil().clamp(0.0, f64::from(view.height)) as u32;
        spend(work, u64::from(x1 - x0) * u64::from(y1 - y0))?;
        let pw = f64::from(rgba.width());
        let ph = f64::from(rgba.height());
        for y in y0..y1 {
            for x in x0..x1 {
                let u = (f64::from(x) + 0.5 - start[0]) / size[0];
                let v = (f64::from(y) + 0.5 - start[1]) / size[1];
                if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                    continue;
                }
                let fx = u * pw - 0.5;
                let fy = v * ph - 0.5;
                let m = sample_bilinear_gray_img(mask, fx, fy).clamp(0.0, 1.0);
                if m <= 0.0 {
                    continue;
                }
                let src = sample_bilinear_rgba_img(rgba, fx, fy);
                let sa = src[3].clamp(0.0, 1.0);
                let inv = 1.0 - m;
                let index = y as usize * view.width as usize + x as usize;
                if preserve_alpha && (sa <= 1e-6 || self.pixels.get(index).is_none_or(|p| p[3] <= 1e-6)) {
                    continue;
                }
                self.touch(index);
                let dst = self.pixels.get_mut(index).ok_or_else(|| error("Invalid output pixel"))?;
                if preserve_alpha {
                    let dst_a = dst[3].clamp(0.0, 1.0);
                    let inv_sa = 1.0 / sa;
                    let sr = (src[0].clamp(0.0, sa) * inv_sa).clamp(0.0, 1.0);
                    let sg = (src[1].clamp(0.0, sa) * inv_sa).clamp(0.0, 1.0);
                    let sb = (src[2].clamp(0.0, sa) * inv_sa).clamp(0.0, 1.0);
                    dst[0] = (dst[0] * inv + (sr * dst_a) * m).clamp(0.0, dst_a);
                    dst[1] = (dst[1] * inv + (sg * dst_a) * m).clamp(0.0, dst_a);
                    dst[2] = (dst[2] * inv + (sb * dst_a) * m).clamp(0.0, dst_a);
                    dst[3] = dst_a;
                } else {
                    let out_a = (dst[3] * inv + sa * m).clamp(0.0, 1.0);
                    dst[0] = (dst[0] * inv + src[0].clamp(0.0, sa) * m).clamp(0.0, out_a);
                    dst[1] = (dst[1] * inv + src[1].clamp(0.0, sa) * m).clamp(0.0, out_a);
                    dst[2] = (dst[2] * inv + src[2].clamp(0.0, sa) * m).clamp(0.0, out_a);
                    dst[3] = out_a;
                }
            }
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn fill_patch(
        &mut self,
        color: [f32; 4],
        mask: &image::GrayImage,
        start: [f64; 2],
        end: [f64; 2],
        view: &Viewport,
        preserve_alpha: bool,
        work: &mut u64,
    ) -> Result<()> {
        if start.iter().chain(end.iter()).any(|n| !n.is_finite()) {
            return Err(error("Invalid projected fill patch bounds"));
        }
        let size = [end[0] - start[0], end[1] - start[1]];
        if size[0] <= 0.0 || size[1] <= 0.0 || mask.width() == 0 || mask.height() == 0 {
            return Ok(());
        }
        let x0 = start[0].floor().clamp(0.0, f64::from(view.width)) as u32;
        let x1 = end[0].ceil().clamp(0.0, f64::from(view.width)) as u32;
        let y0 = start[1].floor().clamp(0.0, f64::from(view.height)) as u32;
        let y1 = end[1].ceil().clamp(0.0, f64::from(view.height)) as u32;
        spend(work, u64::from(x1 - x0) * u64::from(y1 - y0))?;
        let pw = f64::from(mask.width());
        let ph = f64::from(mask.height());
        let cr = color[0].clamp(0.0, 1.0);
        let cg = color[1].clamp(0.0, 1.0);
        let cb = color[2].clamp(0.0, 1.0);
        let ca = color[3].clamp(0.0, 1.0);
        for y in y0..y1 {
            for x in x0..x1 {
                let u = (f64::from(x) + 0.5 - start[0]) / size[0];
                let v = (f64::from(y) + 0.5 - start[1]) / size[1];
                if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                    continue;
                }
                let fx = u * pw - 0.5;
                let fy = v * ph - 0.5;
                let m = sample_bilinear_gray_img(mask, fx, fy).clamp(0.0, 1.0);
                let sa = (ca * m).clamp(0.0, 1.0);
                if sa <= 0.0 {
                    continue;
                }
                let inv = 1.0 - sa;
                let index = y as usize * view.width as usize + x as usize;
                if preserve_alpha && self.pixels.get(index).is_none_or(|p| p[3] <= 1e-6) {
                    continue;
                }
                self.touch(index);
                let dst = self.pixels.get_mut(index).ok_or_else(|| error("Invalid output pixel"))?;
                if preserve_alpha {
                    let dst_a = dst[3].clamp(0.0, 1.0);
                    dst[0] = ((cr * dst_a) * sa + dst[0] * inv).clamp(0.0, dst_a);
                    dst[1] = ((cg * dst_a) * sa + dst[1] * inv).clamp(0.0, dst_a);
                    dst[2] = ((cb * dst_a) * sa + dst[2] * inv).clamp(0.0, dst_a);
                } else {
                    let out_a = (sa + dst[3] * inv).clamp(0.0, 1.0);
                    dst[0] = (cr * sa + dst[0] * inv).clamp(0.0, out_a);
                    dst[1] = (cg * sa + dst[1] * inv).clamp(0.0, out_a);
                    dst[2] = (cb * sa + dst[2] * inv).clamp(0.0, out_a);
                    dst[3] = out_a;
                }
            }
        }
        Ok(())
    }
}

fn spend(work: &mut u64, samples: u64) -> Result<()> {
    *work = work.saturating_add(samples);
    if *work > MAX_STROKE_RASTER_SAMPLES {
        return Err(error("World export work budget reached; choose a closer view or smaller output"));
    }
    Ok(())
}

pub fn decode_frame(descriptor: &MediaFrame, bytes: &[u8]) -> Result<image::RgbaImage> {
    descriptor.validate().map_err(other)?;
    if bytes.len() as u64 != descriptor.byte_len || format!("{:x}", Sha256::digest(bytes)) != descriptor.hash.as_str() {
        return Err(error("Media frame checksum or length does not match its accepted reference"));
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(descriptor.width);
    limits.max_image_height = Some(descriptor.height);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(other)?;
    if decoder.dimensions() != (descriptor.width, descriptor.height) || decoder.color_type() != image::ColorType::Rgba8 {
        return Err(error("Media frame is not the canonical RGBA8 PNG described by its reference"));
    }
    Ok(image::DynamicImage::from_decoder(decoder).map_err(other)?.into_rgba8())
}

pub fn decode_gray_frame(descriptor: &MediaFrame, bytes: &[u8]) -> Result<image::GrayImage> {
    descriptor.validate().map_err(other)?;
    if bytes.len() as u64 != descriptor.byte_len || format!("{:x}", Sha256::digest(bytes)) != descriptor.hash.as_str() {
        return Err(error("Patch mask checksum or length does not match its accepted reference"));
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(descriptor.width);
    limits.max_image_height = Some(descriptor.height);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(other)?;
    if decoder.dimensions() != (descriptor.width, descriptor.height) || decoder.color_type() != image::ColorType::L8 {
        return Err(error("Patch mask is not the canonical Gray8 PNG described by its reference"));
    }
    Ok(image::DynamicImage::from_decoder(decoder).map_err(other)?.into_luma8())
}

pub fn decode_asset_png(descriptor: &MediaFrame, bytes: &[u8], role: PatchAssetRole) -> Result<()> {
    match role {
        PatchAssetRole::Rgba8 => {
            decode_frame(descriptor, bytes)?;
            Ok(())
        }
        PatchAssetRole::Gray8 => {
            decode_gray_frame(descriptor, bytes)?;
            Ok(())
        }
    }
}

pub fn render_view(world: &WorldState, view: &Viewport, elapsed_ms: u64, resolve: &mut dyn FnMut(&MediaFrame) -> Result<Vec<u8>>) -> Result<WorldImage> {
    WorldRenderer::new(world)?.render(view, elapsed_ms, resolve)
}
pub fn rgba8(image: &WorldImage) -> Result<Vec<u8>> {
    if image.width == 0
        || image.height == 0
        || image.width > MAX_RENDER_SIDE
        || image.height > MAX_RENDER_SIDE
        || u64::from(image.width) * u64::from(image.height) != image.pixels.len() as u64
    {
        return Err(error("Invalid world output image"));
    }
    if image.pixels.iter().flatten().any(|n| !n.is_finite() || !(0.0..=1.0).contains(n)) {
        return Err(error("Invalid world output samples"));
    }
    Ok(image.pixels.iter().flatten().map(|n| (n * 255.0).round() as u8).collect())
}
pub fn encode_png(image: &WorldImage) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes).write_image(&rgba8(image)?, image.width, image.height, image::ExtendedColorType::Rgba8).map_err(other)?;
    Ok(bytes)
}

pub fn media_asset_hash(bytes: &[u8]) -> Result<AssetHash> {
    AssetHash::new(&format!("{:x}", Sha256::digest(bytes))).map_err(other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_color::BlendMode;
    use photocraft_paint::presets;
    use photocraft_scene::shared::{DeviceId, Edit, OpId, WorldOp};
    use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke};

    use crate::world_brush::to_stroke_brush;
    use crate::world_tiles::{TileComposeParams, WorldSceneIndex, compose_world_tile};

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }
    fn cid() -> CanvasId {
        CanvasId::new(&hex(1)).unwrap()
    }
    fn owner(n: u128) -> OwnerId {
        OwnerId::new(&hex(10 + n)).unwrap()
    }
    fn dev(n: u128) -> DeviceId {
        DeviceId::new(&hex(100 + n)).unwrap()
    }
    fn append(world: &mut WorldState, writer: u128, action: Edit) {
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(writer)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(30_000 + u128::from(rev))).unwrap(),
                    canvas: world.canvas,
                    author: owner(writer),
                    device: dev(writer),
                    sequence: seq,
                    authority_epoch: 1,
                    action,
                },
            })
            .unwrap();
    }
    fn brush_stroke(id: u128, writer: u128, color: [f32; 4], opacity: f32, erase: bool, pts: Vec<[f64; 2]>, width: f32) -> Stroke {
        let all = presets::builtin();
        let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
        b.size = width;
        b.color = color;
        b.opacity = opacity;
        b.erase = erase;
        b.mode = BlendMode::Normal;
        let sb = to_stroke_brush(&b, 1.0, false).unwrap();
        Stroke {
            id: StrokeId::new(&hex(id)).unwrap(),
            canvas: cid(),
            owner: owner(writer),
            revision: 0,
            anchor: RegionKey::default(),
            points: pts,
            width: f64::from(b.size),
            color: Srgba { rgba: b.color },
            erase: b.erase,
            brush: Some(Box::new(sb)),
            samples: None,
            layer: 0,
            preserve_alpha: false,
        }
    }

    #[test]
    fn world_renderer_matches_shared_paper_tile_compose_across_authors_and_eraser_undo() {
        for (a, b) in [(1u128, 8u128), (8u128, 1u128)] {
            let mut world = WorldState::new(cid(), owner(0), "Export Parity".into()).unwrap();
            append(&mut world, a, Edit::AddStroke { stroke: brush_stroke(1, a, [1.0, 0.0, 0.0, 1.0], 0.6, false, vec![[30.0, 50.0], [90.0, 50.0]], 20.0) });
            append(&mut world, b, Edit::AddStroke { stroke: brush_stroke(2, b, [0.0, 0.0, 1.0, 1.0], 0.6, false, vec![[60.0, 20.0], [60.0, 80.0]], 20.0) });
            let erase_id = StrokeId::new(&hex(3)).unwrap();
            append(&mut world, a, Edit::AddStroke { stroke: brush_stroke(3, a, [0.0; 4], 1.0, true, vec![[60.0, 50.0]], 16.0) });

            let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
            let mut no_media = |_: &MediaFrame| Err(error("unexpected media"));
            let exported = rgba8(&render_view(&world, &view, 0, &mut no_media).unwrap()).unwrap();

            let index = WorldSceneIndex::new(&world).unwrap();
            let lod = photocraft_scene::spatial::select_target_lod(&view, 1.0, 144, None).unwrap();
            let tile = photocraft_scene::spatial::TileKey::new(lod, 0, 0).unwrap();
            let tiled = compose_world_tile(
                &TileComposeParams {
                    index: &index,
                    tile,
                    scope_gen: 1,
                    validated_seq: 1,
                    elapsed_ms: 0,
                    previews: &[],
                    live_brush: None,
                    live_blend: None,
                    hidden_layers: 0,
                    patch_assets: None,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                &mut |_| Ok(None),
            )
            .unwrap();
            for (x, y) in [(60usize, 50usize), (40, 50), (60, 30)] {
                let exp_off = ((128 + y) * 256 + (128 + x)) * 4;
                let tile_off = ((y + 2) * 260 + (x + 2)) * 4;
                for c in 0..4 {
                    assert!(exported[exp_off + c].abs_diff(tiled.rgba8[tile_off + c]) <= 1, "mismatch at ({x},{y}) ch {c}");
                }
            }
            let erased_off = ((128 + 50) * 256 + (128 + 60)) * 4;
            assert_eq!(&exported[erased_off..erased_off + 4], &[255, 255, 255, 255]);

            append(&mut world, a, Edit::SetStrokeVisible { stroke: erase_id, visible: false });
            let restored = rgba8(&render_view(&world, &view, 0, &mut no_media).unwrap()).unwrap();
            assert!(restored[erased_off + 2] > restored[erased_off], "blue (rev 2) should be over red (rev 1) at (60,50)");
        }
    }
}
