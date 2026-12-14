//! Single-pass `260×260×N` `Texture2DArray` shared-canvas GPU tile presenter.
//!
//! Replaces per-stroke GPU render passes and screen-space cache wipes with
//! world-space LOD tiles (`256` interior + `2 px` directly rasterized apron),
//! a reusable staging ring, reconciled desktop (`256`-layer, `66.02 MiB`) and
//! Safe-GPU/WARP (`128`-layer, `33.01 MiB`) budgets, non-blocking progressive
//! refinement with temporary coarse/fine fallback, and a pure-CPU fallback when
//! `gpu_render_state` is unavailable.
#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use eframe::{egui_wgpu::RenderState, wgpu};
#[cfg(test)]
use photocraft_engine::{
    scene::shared::media::AssetHash,
    world_brush::RasterizedBrushStroke,
    world_media::WorldRenderer,
    world_tiles::{TileComposeParams, compose_world_tile},
};
use photocraft_engine::{
    scene::{
        StrokeId, Viewport,
        shared::{DeviceId, Edit, SharedStroke, WorldState, media::MediaFrame},
        spatial::{
            MAX_TILE_LOD, TILE_PHYSICAL, TileKey, WorldRect, fallback_quads, select_target_lod, stroke_world_rect, tile_bounds_for_rect, viewport_world_rect,
            visible_tiles,
        },
    },
    world_brush::LiveTileBrush,
    world_tiles::{LiveBlendPreview, RgbaFrame, SplitWarmJob, TileBudget, WorldTileManager},
};

#[derive(Clone, Copy)]
pub(crate) struct LiveBlendInput<'a> {
    pub(crate) blend_id: u64,
    pub(crate) preview: LiveBlendPreview<'a>,
    pub(crate) total_dirty: WorldRect,
    pub(crate) dirty_stamps: &'a [(WorldRect, u64)],
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod cp6_bench;
mod geometry;
#[cfg(test)]
pub(crate) mod tests;

pub use geometry::CpuTilePresenter;
use geometry::{ALIGNED_ROW_BYTES, STAGING_TILE_BYTES, SlotKind, SlotMeta, TileAtlas, TileQuadBatch, pad_tile_rows};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const MAX_PIXELS: u64 = 8_388_608;
const MAX_HELD_UNDO_FRAMES: u32 = 15;
const MAX_FALLBACK_CHILD_QUADS_PER_FRAME: usize = 256;
const RAPID_ZOOM_PARENT_PREFETCH_CAP: usize = 16;
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Stats {
    pub vertices: usize,
    pub indices: usize,
    pub layers: usize,
    pub texture_bytes: u64,
    pub uploaded_asset_bytes: u64,
    pub pending_assets: usize,
    pub tile_array_bytes: u64,
    pub visible_tiles: usize,
    pub resident_tiles: usize,
    pub fallback_tiles: usize,
    pub pending_tiles: usize,
    pub anim_pending_tiles: usize,
    pub uploads_this_frame: usize,
    pub target_lod: u8,
    pub is_refining: bool,
}

struct OutputSurface {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}

struct Targets {
    size: [u32; 2],
    output: OutputSurface,
    id: egui::TextureId,
}

struct PendingUpload {
    layer: u32,
    rgba8: Arc<Vec<u8>>,
}

pub struct WorldGpu {
    rs: RenderState,
    health: photocraft_gpu::DeviceHealth,
    budget: TileBudget,
    tile_array: wgpu::Texture,
    tile_bind: wgpu::BindGroup,
    tile_pipeline: wgpu::RenderPipeline,
    staging_ring: wgpu::Buffer,
    staging_slots: usize,
    pad_scratch: Vec<u8>,
    atlas: TileAtlas,
    quads: TileQuadBatch,
    targets: Option<Targets>,
    last_scope_gen: u64,
    last_lod: Option<u8>,
    last_zoom_sample: Option<(u8, f64)>,
    rapid_zoom_prefetch_frames: u8,
    last_presented_view: Option<Viewport>,
    held_review_frames: u32,
    last_edit_seq: u64,
    last_world_rev: u64,
    last_visible_objects: usize,
    last_total_objects: usize,
    undo_barrier_target_seq: Option<u64>,
    held_undo_frames: u32,
    frame_counter: u64,
    pub stats: Stats,
}

impl Drop for WorldGpu {
    fn drop(&mut self) {
        if let Some(targets) = self.targets.take() {
            self.rs.renderer.write().free_texture(&targets.id);
        }
    }
}

impl WorldGpu {
    pub fn new(rs: &RenderState, health: photocraft_gpu::DeviceHealth) -> Result<Self> {
        let info = rs.adapter.get_info();
        let max_layers = rs.device.limits().max_texture_array_layers;
        let budget = if info.device_type == wgpu::DeviceType::Cpu || max_layers < 256 { TileBudget::conservative() } else { TileBudget::desktop() };
        Self::new_with_budget(rs, health, budget)
    }

    pub fn new_with_budget(rs: &RenderState, health: photocraft_gpu::DeviceHealth, mut budget: TileBudget) -> Result<Self> {
        if let Some(fault) = health.fault() {
            return Err(fault.to_string());
        }
        let max_layers = rs.device.limits().max_texture_array_layers;
        if budget.gpu_layers > max_layers {
            budget = TileBudget::conservative();
            budget.gpu_layers = budget.gpu_layers.min(max_layers).max(16);
        }
        let device = &rs.device;
        let tile_array = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("world tile array"),
            size: wgpu::Extent3d { width: TILE_PHYSICAL, height: TILE_PHYSICAL, depth_or_array_layers: budget.gpu_layers },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let array_view = tile_array.create_view(&wgpu::TextureViewDescriptor { dimension: Some(wgpu::TextureViewDimension::D2Array), ..Default::default() });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("world tile linear"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world tile array layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let tile_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world tile array bind"),
            layout: &bind_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&array_view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("world tile array shader"),
            source: wgpu::ShaderSource::Wgsl(TILE_SHADER.into()),
        });
        let pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("world tile array pipeline layout"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let attrs = wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Uint32];
        let vbufs = [Some(wgpu::VertexBufferLayout { array_stride: 20, step_mode: wgpu::VertexStepMode::Vertex, attributes: &attrs })];
        let tile_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("world tile array pipeline"),
            layout: Some(&pipe_layout),
            vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs"), buffers: &vbufs, compilation_options: Default::default() },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: FORMAT,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });

        let staging_slots = (budget.staging_ring_bytes as usize / STAGING_TILE_BYTES).max(4);
        let staging_bytes = (staging_slots * STAGING_TILE_BYTES) as u64;
        let staging_ring = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("world tile staging ring"),
            size: staging_bytes,
            usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        if let Some(fault) = health.fault() {
            return Err(fault.to_string());
        }
        Ok(Self {
            rs: rs.clone(),
            health,
            budget,
            tile_array,
            tile_bind,
            tile_pipeline,
            staging_ring,
            staging_slots,
            pad_scratch: vec![0u8; STAGING_TILE_BYTES],
            atlas: TileAtlas::new(budget),
            quads: TileQuadBatch::default(),
            targets: None,
            last_scope_gen: 0,
            last_lod: None,
            last_zoom_sample: None,
            rapid_zoom_prefetch_frames: 0,
            last_presented_view: None,
            held_review_frames: 0,
            last_edit_seq: 0,
            last_world_rev: 0,
            last_visible_objects: 0,
            last_total_objects: 0,
            undo_barrier_target_seq: None,
            held_undo_frames: 0,
            frame_counter: 0,
            stats: Stats::default(),
        })
    }

    pub fn budget(&self) -> TileBudget {
        self.budget
    }

    #[cfg(test)]
    pub(crate) fn held_review_frames(&self) -> u32 {
        self.held_review_frames
    }

    #[cfg(test)]
    pub(crate) fn held_undo_frames(&self) -> u32 {
        self.held_undo_frames
    }

    pub(crate) fn begin_undo_barrier(&mut self, target_seq: u64) {
        if self.undo_barrier_target_seq != Some(target_seq) {
            self.undo_barrier_target_seq = Some(target_seq);
            self.held_undo_frames = 0;
        }
    }

    /// Resolve the active target LOD using the presenter's hysteresis state so
    /// `LiveTileBrush` and `present_interactive` always target the exact same LOD.
    pub fn target_lod(&self, view: &Viewport, density: f32) -> Result<u8> {
        select_target_lod(view, density, self.budget.max_visible_tiles, self.last_lod).map_err(|e| e.to_string())
    }

    pub fn purge_slots(&mut self) {
        self.atlas.clear();
        self.last_lod = None;
        self.last_zoom_sample = None;
        self.rapid_zoom_prefetch_frames = 0;
        self.last_presented_view = None;
        self.held_review_frames = 0;
        self.last_edit_seq = 0;
        self.last_world_rev = 0;
        self.last_visible_objects = 0;
        self.last_total_objects = 0;
        self.undo_barrier_target_seq = None;
        self.held_undo_frames = 0;
    }

    /// Non-blocking interactive tile presentation: never rasterizes static committed
    /// tiles, animated-media tiles, or peer-preview tiles on the UI thread; uploads
    /// within per-frame caps, keeps the last valid presentation while async work
    /// completes, and executes 1 single GPU quad pass.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn present_interactive(
        &mut self,
        mgr: &mut WorldTileManager,
        view: &Viewport,
        density: f32,
        elapsed_ms: u64,
        previews: &[SharedStroke],
        live_tile_brush: Option<&mut LiveTileBrush>,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        retain_stale_for_review: bool,
    ) -> Result<egui::TextureId> {
        self.present_interactive_with_blend(mgr, view, density, elapsed_ms, previews, live_tile_brush, None, resolve_media, retain_stale_for_review)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn present_interactive_with_blend(
        &mut self,
        mgr: &mut WorldTileManager,
        view: &Viewport,
        density: f32,
        elapsed_ms: u64,
        previews: &[SharedStroke],
        mut live_tile_brush: Option<&mut LiveTileBrush>,
        live_blend: Option<LiveBlendInput<'_>>,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        retain_stale_for_review: bool,
    ) -> Result<egui::TextureId> {
        let size = self.validate_frame_inputs(view, density, previews)?;
        let scope_gen = mgr.scope_gen();
        if self.last_scope_gen != scope_gen {
            self.atlas.clear();
            self.last_scope_gen = scope_gen;
            self.last_lod = None;
            self.last_zoom_sample = None;
            self.rapid_zoom_prefetch_frames = 0;
            self.last_presented_view = None;
            self.held_review_frames = 0;
            self.last_edit_seq = 0;
            self.last_world_rev = 0;
            self.last_visible_objects = 0;
            self.last_total_objects = 0;
            self.undo_barrier_target_seq = None;
            self.held_undo_frames = 0;
        }
        self.frame_counter = self.frame_counter.saturating_add(1);
        let frame = self.frame_counter;

        // Drain completed worker static AND async dynamic tiles into CPU caches.
        let _completed = mgr.poll_completed();

        let prev_lod = self.last_lod;
        let target_lod = select_target_lod(view, density, self.budget.max_visible_tiles, prev_lod).map_err(|e| e.to_string())?;
        self.last_lod = Some(target_lod);
        let rapid_zoom = self.last_zoom_sample.is_some_and(|(prev_depth, prev_zoom)| {
            prev_depth != view.camera.region.depth
                || (prev_zoom > 0.0 && (view.camera.zoom / prev_zoom >= 1.25 || prev_zoom / view.camera.zoom >= 1.25))
                || prev_lod.is_some_and(|p| p != target_lod)
        });
        if rapid_zoom {
            self.rapid_zoom_prefetch_frames = 4;
        } else {
            self.rapid_zoom_prefetch_frames = self.rapid_zoom_prefetch_frames.saturating_sub(1);
        }
        let prefetch_parents = rapid_zoom || self.rapid_zoom_prefetch_frames > 0;
        self.last_zoom_sample = Some((view.camera.region.depth, view.camera.zoom));
        let visible = visible_tiles(view, target_lod, self.budget.max_visible_tiles).map_err(|e| e.to_string())?;
        if let Some(lb) = live_tile_brush.as_deref_mut() {
            lb.ensure_lod(target_lod);
        }
        let live_stroke_id = live_tile_brush.as_deref().map(LiveTileBrush::stroke_id);

        // Pre-register any already-available decoded frames for visible animated media BEFORE
        // computing dynamic signatures so `has_media_frame` is stable from the first frame.
        preregister_visible_anim_frames(mgr, view, elapsed_ms, resolve_media)?;

        // Partition visible tiles into:
        // 0. Live Color Smudge / Blender tiles (incremental per-tile dirty blend preview).
        // 1. Local active-brush tiles (incremental LiveTileBrush path).
        // 2. Async dynamic tiles (animated media and/or peer previews — NEVER recomposed on UI thread).
        // 3. Static tiles (async static worker pool).
        let dynamic_items = collect_dynamic_items(mgr, view, previews, elapsed_ms)?;
        let mut live_blend_tiles: Vec<TileKey> = Vec::new();
        let mut local_brush_tiles: Vec<TileKey> = Vec::new();
        let mut async_dynamic_tiles: Vec<TileKey> = Vec::new();
        let mut static_visible: Vec<TileKey> = Vec::with_capacity(visible.len());
        let mut active_async_set: BTreeSet<TileKey> = BTreeSet::new();
        for &tile in &visible {
            let phys = tile.physical_rect();
            if live_blend.is_some_and(|lb| lb.total_dirty.intersects(&phys)) {
                live_blend_tiles.push(tile);
                continue;
            }
            let has_local_brush = live_stroke_id.is_some_and(|lsid| dynamic_items.previews.iter().any(|(r, (sid, _))| *sid == lsid && r.intersects(&phys)));
            if has_local_brush {
                local_brush_tiles.push(tile);
                continue;
            }
            let has_peer_or_anim =
                dynamic_items.previews.iter().any(|(r, _)| r.intersects(&phys)) || dynamic_items.anim_media.iter().any(|(r, _)| r.intersects(&phys));
            if has_peer_or_anim {
                async_dynamic_tiles.push(tile);
                active_async_set.insert(tile);
            } else {
                static_visible.push(tile);
            }
        }
        if !local_brush_tiles.is_empty()
            && let Some(lb) = live_tile_brush.as_deref_mut()
        {
            lb.prepare_tiles(&local_brush_tiles).map_err(|e| e.to_string())?;
        }

        self.quads.clear();
        let mut uploads: Vec<PendingUpload> = Vec::new();
        let mut static_uploads_used = 0usize;
        let mut async_dyn_uploads_used = 0usize;
        let mut fallback_tiles = 0usize;
        let mut pending_tiles = 0usize;
        let mut anim_pending_tiles = 0usize;
        let mut pending_assets = 0usize;
        let mut missing_no_fallback = Vec::new();
        let mut async_jobs_to_schedule: Vec<(TileKey, u64, u64)> = Vec::new();
        let edit_seq = mgr.edit_seq();
        if let Some(scene) = mgr.scene() {
            let world = scene.world();
            let vis_count = visible_object_count(world);
            let total_count = world.strokes.len().saturating_add(world.media.len()).saturating_add(world.patches.len());
            if !retain_stale_for_review
                && self.last_edit_seq != 0
                && edit_seq != self.last_edit_seq
                && is_undo_or_visibility_edit(world, self.last_world_rev, self.last_visible_objects, self.last_total_objects, vis_count, total_count)
            {
                self.begin_undo_barrier(edit_seq);
            }
            self.last_edit_seq = edit_seq;
            self.last_world_rev = world.revision;
            self.last_visible_objects = vis_count;
            self.last_total_objects = total_count;
        }
        if retain_stale_for_review {
            self.undo_barrier_target_seq = None;
            self.held_undo_frames = 0;
        }
        let undo_barrier_active = !retain_stale_for_review && self.undo_barrier_target_seq == Some(edit_seq);
        let mut fallback_child_quads_remaining = MAX_FALLBACK_CHILD_QUADS_PER_FRAME;

        if let Some(lb) = live_blend
            && !live_blend_tiles.is_empty()
        {
            let blend_pending = self.present_live_blend_tiles(
                mgr,
                view,
                scope_gen,
                edit_seq,
                frame,
                elapsed_ms,
                &live_blend_tiles,
                &dynamic_items,
                lb,
                previews,
                resolve_media,
                &mut uploads,
            )?;
            pending_assets = pending_assets.saturating_add(blend_pending);
        }

        let local_counts = self.present_local_brush_tiles(
            mgr,
            view,
            scope_gen,
            edit_seq,
            frame,
            elapsed_ms,
            &visible,
            &local_brush_tiles,
            &dynamic_items,
            live_stroke_id,
            live_tile_brush.as_deref(),
            previews,
            resolve_media,
            &mut uploads,
            &mut active_async_set,
            &mut async_jobs_to_schedule,
        )?;
        pending_assets = pending_assets.saturating_add(local_counts.pending_assets);
        anim_pending_tiles = anim_pending_tiles.saturating_add(local_counts.anim_pending_tiles);
        pending_tiles = pending_tiles.saturating_add(local_counts.pending_tiles);

        // 2. Async dynamic tiles (animated media & peer previews): NEVER block the UI thread!
        // Present exact match if ready, otherwise keep the last valid presentation while
        // bounded background workers prepare the next frame off-thread.
        let dyn_counts = self.present_async_dynamic_tiles(
            mgr,
            view,
            scope_gen,
            edit_seq,
            frame,
            elapsed_ms,
            &async_dynamic_tiles,
            &dynamic_items,
            &mut uploads,
            &mut static_uploads_used,
            &mut async_dyn_uploads_used,
            &mut missing_no_fallback,
            &mut async_jobs_to_schedule,
            undo_barrier_active,
            &mut fallback_child_quads_remaining,
        )?;
        pending_assets = pending_assets.saturating_add(dyn_counts.pending_assets);
        anim_pending_tiles = anim_pending_tiles.saturating_add(dyn_counts.anim_pending_tiles);
        pending_tiles = pending_tiles.saturating_add(dyn_counts.pending_tiles);
        fallback_tiles = fallback_tiles.saturating_add(dyn_counts.fallback_tiles);

        if !async_jobs_to_schedule.is_empty() || !active_async_set.is_empty() {
            if let Some(lsid) = live_stroke_id {
                let peer_only: Vec<SharedStroke> = previews.iter().filter(|p| p.stroke.id != lsid).cloned().collect();
                mgr.schedule_dynamic_tiles(active_async_set, &async_jobs_to_schedule, &peer_only);
            } else {
                mgr.schedule_dynamic_tiles(active_async_set, &async_jobs_to_schedule, previews);
            }
        } else {
            mgr.schedule_dynamic_tiles(active_async_set, &async_jobs_to_schedule, &[]);
        }

        // 3. Static tiles (non-dynamic visible tiles).
        for &tile in &static_visible {
            // 3a. Check resident GPU static slot.
            if let Some((layer, meta)) = self.atlas.get_slot(tile, false, frame)
                && meta.scope_gen == scope_gen
                && mgr.is_tile_valid_at(tile, meta.validated_seq)
            {
                self.atlas.update_validated_seq(layer, mgr.edit_seq());
                self.quads.push_tile(tile, layer, view)?;
                continue;
            }

            // 3b. Check ready CPU cache (respecting per-frame upload cap).
            if static_uploads_used < self.budget.max_uploads_per_frame
                && let Some(cpu_tile) = mgr.get_valid_cpu_tile(tile)
            {
                pending_assets = pending_assets.saturating_add(cpu_tile.pending_assets);
                if let Some(layer) = self.atlas.allocate(tile, false, SlotKind::Static, cpu_tile.validated_seq, scope_gen, frame) {
                    uploads.push(PendingUpload { layer, rgba8: cpu_tile.rgba8 });
                    static_uploads_used += 1;
                    self.quads.push_tile(tile, layer, view)?;
                    continue;
                }
            }

            // 3c. Target tile is not yet uploaded: hold fresher same-tile resident GPU pixels
            // (inside active undo barrier, or when no fresher ancestor/descendant exists) or
            // draw layered fallback (preferring fresher `lod - 1` / `lod - 2` children or `lod + 1` ancestor).
            pending_tiles += 1;
            let fb = self.present_cold_or_stale_tile(
                mgr,
                tile,
                view,
                scope_gen,
                frame,
                undo_barrier_active,
                &mut uploads,
                &mut static_uploads_used,
                &mut fallback_child_quads_remaining,
            )?;
            if fb.drew_any {
                fallback_tiles += 1;
            }
            if !fb.fully_covered {
                missing_no_fallback.push(tile);
            }
        }

        // Keep static workers alive for non-animated `local_brush_tiles` missing a valid committed base
        // so rapid consecutive strokes never cancel the previous stroke's static tile render!
        let mut static_schedule = static_visible;
        for &tile in &local_brush_tiles {
            let phys = tile.physical_rect();
            let has_anim = dynamic_items.anim_media.iter().any(|(r, _)| r.intersects(&phys));
            if !has_anim && !mgr.has_valid_cpu_tile(tile) {
                static_schedule.push(tile);
            }
        }
        // Eagerly enqueue zoom-out parent LOD tiles (`lod + 1`, `lod + 2`) when camera zoom changes rapidly.
        if prefetch_parents
            && local_brush_tiles.is_empty()
            && live_blend_tiles.is_empty()
            && let Ok(vrect) = viewport_world_rect(view)
        {
            enqueue_rapid_zoom_parents(mgr, target_lod, vrect, &mut static_schedule);
        }
        // Schedule missing static tiles, cold `lod + 2` preview tiles, and (when idle) zoom-out parents + pan ring.
        mgr.schedule_view_interactive(view, target_lod, &static_schedule, &missing_no_fallback, local_brush_tiles.is_empty() && live_blend_tiles.is_empty());

        let uploads_count = uploads.len();
        self.upload_pending_tiles(&uploads)?;
        let incomplete = pending_tiles > 0 || fallback_tiles > 0 || (anim_pending_tiles > 0 && pending_assets == 0);
        let can_hold_review = retain_stale_for_review
            && incomplete
            && self.held_review_frames < 20
            && self.targets.as_ref().is_some_and(|t| t.size == size)
            && self.last_presented_view.as_ref() == Some(view);
        let can_hold_undo = undo_barrier_active
            && incomplete
            && self.held_undo_frames < MAX_HELD_UNDO_FRAMES
            && self.targets.as_ref().is_some_and(|t| t.size == size)
            && self.last_presented_view.as_ref() == Some(view);

        let id = if can_hold_review {
            self.held_review_frames = self.held_review_frames.saturating_add(1);
            self.targets.as_ref().ok_or("Missing GPU output target")?.id
        } else if can_hold_undo {
            self.held_undo_frames = self.held_undo_frames.saturating_add(1);
            self.targets.as_ref().ok_or("Missing GPU output target")?.id
        } else {
            self.held_review_frames = 0;
            self.undo_barrier_target_seq = None;
            self.held_undo_frames = 0;
            let id = self.render_quads(size)?;
            self.last_presented_view = Some(view.clone());
            id
        };

        let tile_array_bytes = u64::from(TILE_PHYSICAL) * u64::from(TILE_PHYSICAL) * 4 * u64::from(self.budget.gpu_layers);
        self.stats = Stats {
            vertices: self.quads.vertex_count(),
            indices: self.quads.index_count() as usize,
            layers: 0,
            texture_bytes: u64::from(size[0]) * u64::from(size[1]) * 4,
            uploaded_asset_bytes: 0,
            pending_assets,
            tile_array_bytes,
            visible_tiles: visible.len(),
            resident_tiles: self.atlas.resident_count(),
            fallback_tiles,
            pending_tiles,
            anim_pending_tiles,
            uploads_this_frame: uploads_count,
            target_lod,
            is_refining: pending_tiles > 0 || ((retain_stale_for_review || can_hold_undo) && incomplete),
        };
        if let Some(fault) = self.health.fault() {
            return Err(fault.to_string());
        }
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    fn present_live_blend_tiles(
        &mut self,
        mgr: &mut WorldTileManager,
        view: &Viewport,
        scope_gen: u64,
        edit_seq: u64,
        frame: u64,
        elapsed_ms: u64,
        live_blend_tiles: &[TileKey],
        dynamic_items: &DynamicItems,
        live_blend: LiveBlendInput<'_>,
        previews: &[SharedStroke],
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        uploads: &mut Vec<PendingUpload>,
    ) -> Result<usize> {
        let mut pending_assets = 0usize;
        let mut dirty_tiles: Vec<(TileKey, u64)> = Vec::new();
        for &tile in live_blend_tiles {
            let phys = tile.physical_rect();
            let tile_rev = live_blend.dirty_stamps.iter().filter(|(r, _)| r.intersects(&phys)).map(|(_, v)| *v).max().unwrap_or(1);
            let dyn_sig = compute_live_blend_tile_sig(scope_gen, edit_seq, live_blend.blend_id, tile_rev, phys, dynamic_items);
            if dyn_sig != 0
                && let Some((layer, meta)) = self.atlas.get_slot(tile, true, frame)
                && meta.scope_gen == scope_gen
                && meta.dynamic_sig == dyn_sig
                && mgr.is_tile_valid_at(tile, meta.validated_seq)
            {
                self.quads.push_tile(tile, layer, view)?;
            } else {
                dirty_tiles.push((tile, dyn_sig));
            }
        }
        if !dirty_tiles.is_empty() {
            let keys: Vec<TileKey> = dirty_tiles.iter().map(|&(k, _)| k).collect();
            let composed_batch = mgr.render_live_blend_tiles(&keys, elapsed_ms, previews, live_blend.preview, resolve_media).map_err(|e| e.to_string())?;
            for ((tile, dyn_sig), (_, composed)) in dirty_tiles.into_iter().zip(composed_batch) {
                pending_assets = pending_assets.saturating_add(composed.pending_assets.len());
                let rgba8 = Arc::new(composed.rgba8);
                let cached_sig = if composed.pending_assets.is_empty() { dyn_sig } else { 0 };
                if let Some(layer) = self.atlas.allocate(tile, true, SlotKind::Dynamic, edit_seq, scope_gen, frame) {
                    self.atlas.set_dynamic_sig(layer, cached_sig);
                    self.atlas.set_provisional(layer, false);
                    uploads.push(PendingUpload { layer, rgba8 });
                    self.quads.push_tile(tile, layer, view)?;
                }
            }
        }
        Ok(pending_assets)
    }

    #[allow(clippy::too_many_arguments)]
    fn present_local_brush_tiles(
        &mut self,
        mgr: &mut WorldTileManager,
        view: &Viewport,
        scope_gen: u64,
        edit_seq: u64,
        frame: u64,
        elapsed_ms: u64,
        visible: &[TileKey],
        local_brush_tiles: &[TileKey],
        dynamic_items: &DynamicItems,
        live_stroke_id: Option<StrokeId>,
        live_tile_brush: Option<&LiveTileBrush>,
        previews: &[SharedStroke],
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        uploads: &mut Vec<PendingUpload>,
        active_async_set: &mut BTreeSet<TileKey>,
        async_jobs_to_schedule: &mut Vec<(TileKey, u64, u64)>,
    ) -> Result<AsyncDynCounts> {
        let mut counts = AsyncDynCounts::default();
        if local_brush_tiles.is_empty() {
            mgr.schedule_split_warm_tiles(BTreeSet::new(), &[], &[]);
            return Ok(counts);
        }
        let Some(lsid) = live_stroke_id else {
            mgr.schedule_split_warm_tiles(BTreeSet::new(), &[], &[]);
            return Ok(counts);
        };
        let mut dirty_local: Vec<(TileKey, u64, u64, bool)> = Vec::new();
        for &tile in local_brush_tiles {
            let phys = tile.physical_rect();
            let live_rev = live_tile_brush.and_then(|lb| lb.get_prepared_tile(tile)).map_or(0, |(rev, _)| rev);
            let dyn_sig = compute_dynamic_tile_sig(scope_gen, edit_seq, Some(lsid), live_rev, phys, dynamic_items);
            if dyn_sig != 0
                && let Some((layer, meta)) = self.atlas.get_slot(tile, true, frame)
                && meta.scope_gen == scope_gen
                && meta.dynamic_sig == dyn_sig
                && mgr.is_tile_valid_at(tile, meta.validated_seq)
            {
                self.quads.push_tile(tile, layer, view)?;
            } else {
                let has_anim = dynamic_items.anim_media.iter().any(|(r, _)| r.intersects(&phys));
                let bg_sig = if has_anim { compute_bg_anim_tile_sig(scope_gen, edit_seq, Some(lsid), phys, dynamic_items) } else { 0 };
                dirty_local.push((tile, dyn_sig, bg_sig, has_anim));
            }
        }
        let preview_rects = collect_preview_device_rects(mgr, previews)?;
        let local_dev = previews.iter().find(|p| p.visible && p.stroke.id == lsid).map(|p| p.device);
        let mut active_warm_set = BTreeSet::new();
        let mut urgent_warm: Vec<SplitWarmJob> = Vec::new();
        let mut prefetch_warm: Vec<SplitWarmJob> = Vec::new();
        let mut any_needs_split = false;
        if !dirty_local.is_empty() {
            let batch_inputs: Vec<_> = dirty_local
                .iter()
                .map(|&(tile, _, bg_sig, has_anim)| {
                    let arg = live_tile_brush.and_then(|lb| lb.get_prepared_tile(tile)).map(|(_, r)| (lsid, r));
                    (tile, bg_sig, has_anim, arg)
                })
                .collect();
            let composed_batch = mgr.render_live_tiles_nonblocking(&batch_inputs, lsid, elapsed_ms, previews, resolve_media).map_err(|e| e.to_string())?;
            for ((tile, dyn_sig, bg_sig, _), (_, composed)) in dirty_local.into_iter().zip(composed_batch) {
                counts.pending_assets = counts.pending_assets.saturating_add(composed.pending_assets.len());
                let rgba8 = Arc::new(composed.rgba8);
                let is_provisional = composed.used_stale_base || composed.used_cold_split_fallback;
                let cached_sig = if composed.pending_assets.is_empty() && !composed.used_stale_anim_cache && !is_provisional { dyn_sig } else { 0 };
                if composed.used_stale_anim_cache {
                    active_async_set.insert(tile);
                    async_jobs_to_schedule.push((tile, bg_sig, elapsed_ms));
                    counts.anim_pending_tiles += 1;
                }
                if composed.used_stale_base {
                    counts.pending_tiles += 1;
                }
                if composed.used_cold_split_fallback {
                    any_needs_split = true;
                    let devs = tile_split_devices_for(tile.physical_rect(), &preview_rects, None);
                    if !devs.is_empty() {
                        active_warm_set.insert(tile);
                        let wsig = compute_warm_sig(scope_gen, edit_seq, tile, bg_sig, &devs);
                        urgent_warm.push((tile, wsig, elapsed_ms, devs));
                        counts.anim_pending_tiles += 1;
                    }
                }
                if !is_provisional && composed.pending_assets.is_empty() && !composed.used_stale_anim_cache {
                    mgr.record_live_handoff(tile, lsid, edit_seq, Arc::clone(&rgba8));
                }
                if let Some(layer) = self.atlas.allocate(tile, true, SlotKind::Dynamic, edit_seq, scope_gen, frame) {
                    self.atlas.set_dynamic_sig(layer, cached_sig);
                    self.atlas.set_provisional(layer, is_provisional);
                    uploads.push(PendingUpload { layer, rgba8 });
                    self.quads.push_tile(tile, layer, view)?;
                }
            }
        }
        // Proactively warm up to 4 immediate cardinal neighbors ONLY when no urgent cold tiles are
        // pending, so prefetch never evicts active live-brush tiles from `DynamicSplitCache`.
        let local_needs_split_prefetch = any_needs_split
            || previews.iter().any(|p| {
                p.visible
                    && (p.stroke.id != lsid
                        || p.stroke.erase
                        || p.stroke.brush.as_deref().is_some_and(|b| {
                            b.behind
                                || !matches!(
                                    b.mode,
                                    photocraft_engine::scene::brush::BrushBlendMode::Normal | photocraft_engine::scene::brush::BrushBlendMode::Dissolve
                                )
                        }))
            });
        if urgent_warm.is_empty() && local_needs_split_prefetch && local_dev.is_some() {
            let visible_set: BTreeSet<TileKey> = visible.iter().copied().collect();
            let active_local_set: BTreeSet<TileKey> = local_brush_tiles.iter().copied().collect();
            for &tile in local_brush_tiles.iter().rev() {
                if prefetch_warm.len() >= 4 {
                    break;
                }
                for &(dx, dy) in &[(-1_i128, 0_i128), (1, 0), (0, -1), (0, 1)] {
                    if prefetch_warm.len() >= 4 {
                        break;
                    }
                    let nb = TileKey { lod: tile.lod, tx: tile.tx.saturating_add(dx), ty: tile.ty.saturating_add(dy) };
                    if visible_set.contains(&nb) && !active_local_set.contains(&nb) && active_warm_set.insert(nb) {
                        let nb_phys = nb.physical_rect();
                        let devs = tile_split_devices_for(nb_phys, &preview_rects, local_dev);
                        let nb_bg = if dynamic_items.anim_media.iter().any(|(r, _)| r.intersects(&nb_phys)) {
                            compute_bg_anim_tile_sig(scope_gen, edit_seq, Some(lsid), nb_phys, dynamic_items)
                        } else {
                            0
                        };
                        let wsig = compute_warm_sig(scope_gen, edit_seq, nb, nb_bg, &devs);
                        prefetch_warm.push((nb, wsig, elapsed_ms, devs));
                    }
                }
            }
        }
        let local_layer = previews.iter().find(|p| p.visible && p.stroke.id == lsid).map_or(0, |p| p.stroke.layer);
        mgr.schedule_split_warm_tiles_for_layer(active_warm_set, &urgent_warm, &prefetch_warm, local_layer);
        Ok(counts)
    }

    #[allow(clippy::too_many_arguments)]
    fn present_cold_or_stale_tile(
        &mut self,
        mgr: &mut WorldTileManager,
        tile: TileKey,
        view: &Viewport,
        scope_gen: u64,
        frame: u64,
        undo_barrier_active: bool,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        fallback_child_quads_remaining: &mut usize,
    ) -> Result<FallbackResult> {
        let stat_peek = self.atlas.peek_slot(tile, false).filter(|(_, m)| m.scope_gen == scope_gen);
        let dyn_peek = self.atlas.peek_slot(tile, true).filter(|(_, m)| m.scope_gen == scope_gen);
        let dyn_fresher_than_stat =
            dyn_peek.is_some_and(|(_, dmeta)| !dmeta.provisional && stat_peek.is_none_or(|(_, smeta)| dmeta.validated_seq >= smeta.validated_seq));
        if dyn_fresher_than_stat
            && let Some((_, dmeta)) = dyn_peek
            && (undo_barrier_active
                || mgr.is_tile_valid_at(tile, dmeta.validated_seq)
                || !has_fresher_fallback(mgr, &self.atlas, tile, scope_gen, dmeta.validated_seq))
            && let Some((layer, _)) = self.atlas.get_slot(tile, true, frame)
        {
            self.quads.push_tile(tile, layer, view)?;
            return Ok(FallbackResult { drew_any: true, fully_covered: true });
        }
        if let Some((_, smeta)) = stat_peek
            && (undo_barrier_active
                || mgr.is_tile_valid_at(tile, smeta.validated_seq)
                || !has_fresher_fallback(mgr, &self.atlas, tile, scope_gen, smeta.validated_seq))
            && let Some((layer, _)) = self.atlas.get_slot(tile, false, frame)
        {
            // Hold the tile's own previous resident VRAM pixels instead of flashing white!
            self.quads.push_tile(tile, layer, view)?;
            return Ok(FallbackResult { drew_any: true, fully_covered: true });
        }
        let fb = self.try_draw_fallback(mgr, tile, view, scope_gen, frame, uploads, static_uploads_used, fallback_child_quads_remaining)?;
        if fb.drew_any {
            return Ok(fb);
        }
        if stat_peek.is_some()
            && let Some((layer, _)) = self.atlas.get_slot(tile, false, frame)
        {
            self.quads.push_tile(tile, layer, view)?;
            return Ok(FallbackResult { drew_any: true, fully_covered: true });
        }
        if dyn_peek.is_some()
            && let Some((layer, _)) = self.atlas.get_slot(tile, true, frame)
        {
            self.quads.push_tile(tile, layer, view)?;
            return Ok(FallbackResult { drew_any: true, fully_covered: false });
        }
        Ok(fb)
    }

    #[allow(clippy::too_many_arguments)]
    fn present_async_dynamic_tiles(
        &mut self,
        mgr: &mut WorldTileManager,
        view: &Viewport,
        scope_gen: u64,
        edit_seq: u64,
        frame: u64,
        elapsed_ms: u64,
        async_dynamic_tiles: &[TileKey],
        dynamic_items: &DynamicItems,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        async_dyn_uploads_used: &mut usize,
        missing_no_fallback: &mut Vec<TileKey>,
        async_jobs_to_schedule: &mut Vec<(TileKey, u64, u64)>,
        undo_barrier_active: bool,
        fallback_child_quads_remaining: &mut usize,
    ) -> Result<AsyncDynCounts> {
        let mut counts = AsyncDynCounts::default();
        for &tile in async_dynamic_tiles {
            let phys = tile.physical_rect();
            let dyn_sig = compute_dynamic_tile_sig(scope_gen, edit_seq, None, 0, phys, dynamic_items);

            // 2a. Resident GPU dynamic slot with exact up-to-date signature.
            if dyn_sig != 0
                && let Some((layer, meta)) = self.atlas.get_slot(tile, true, frame)
                && meta.scope_gen == scope_gen
                && meta.dynamic_sig == dyn_sig
                && mgr.is_tile_valid_at(tile, meta.validated_seq)
            {
                self.atlas.update_validated_seq(layer, edit_seq);
                self.quads.push_tile(tile, layer, view)?;
                continue;
            }

            // 2b. Completed async dynamic tile ready in CPU cache (within per-frame upload cap).
            if *async_dyn_uploads_used < self.budget.max_uploads_per_frame
                && let Some(dyn_cpu) = mgr.get_valid_dynamic_tile(tile, dyn_sig)
            {
                counts.pending_assets = counts.pending_assets.saturating_add(dyn_cpu.pending_assets);
                if let Some(layer) = self.atlas.allocate(tile, true, SlotKind::Dynamic, dyn_cpu.validated_seq, scope_gen, frame) {
                    let cached_sig = if dyn_cpu.pending_assets == 0 { dyn_sig } else { 0 };
                    self.atlas.set_dynamic_sig(layer, cached_sig);
                    uploads.push(PendingUpload { layer, rgba8: dyn_cpu.rgba8 });
                    *async_dyn_uploads_used += 1;
                    self.quads.push_tile(tile, layer, view)?;
                    continue;
                }
            }

            // 2c. Not ready yet: schedule async recomposition and keep the last valid presentation!
            async_jobs_to_schedule.push((tile, dyn_sig, elapsed_ms));
            counts.anim_pending_tiles += 1;

            // Prefer the last valid GPU dynamic slot for this scope & edit_seq (seamless animation tick).
            if let Some((layer, meta)) = self.atlas.get_slot(tile, true, frame)
                && meta.scope_gen == scope_gen
                && !meta.provisional
                && mgr.is_tile_valid_at(tile, meta.validated_seq)
            {
                self.quads.push_tile(tile, layer, view)?;
                continue;
            }
            // Next prefer any valid-edit_seq previous dynamic frame still in CPU cache.
            if *async_dyn_uploads_used < self.budget.max_uploads_per_frame
                && let Some(prev_dyn) = mgr.get_any_valid_dynamic_tile(tile)
                && let Some(layer) = self.atlas.allocate(tile, true, SlotKind::Dynamic, prev_dyn.validated_seq, scope_gen, frame)
            {
                self.atlas.set_dynamic_sig(layer, prev_dyn.dynamic_sig);
                uploads.push(PendingUpload { layer, rgba8: prev_dyn.rgba8 });
                *async_dyn_uploads_used += 1;
                self.quads.push_tile(tile, layer, view)?;
                continue;
            }
            // Cold/post-edit tile with no valid dynamic presentation yet: hold previous GPU slot
            // (during live edits or undo/review swaps) or layered coarse/fine fallback while first frame builds.
            counts.pending_tiles += 1;
            let fb = self.present_cold_or_stale_tile(
                mgr,
                tile,
                view,
                scope_gen,
                frame,
                undo_barrier_active,
                uploads,
                static_uploads_used,
                fallback_child_quads_remaining,
            )?;
            if fb.drew_any {
                counts.fallback_tiles += 1;
            }
            if !fb.fully_covered {
                missing_no_fallback.push(tile);
            }
        }
        Ok(counts)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_draw_fallback(
        &mut self,
        mgr: &mut WorldTileManager,
        target: TileKey,
        view: &Viewport,
        scope_gen: u64,
        frame: u64,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        child_quad_budget: &mut usize,
    ) -> Result<FallbackResult> {
        let (backdrop_quads, backdrop_all_valid, backdrop_min_seq) = self.collect_layer_a_backdrop(mgr, target, scope_gen, frame, uploads, static_uploads_used);
        let (child_quads, children_full, children_all_valid) = self.collect_layer_b_children(
            mgr,
            target,
            scope_gen,
            frame,
            backdrop_quads.is_empty(),
            backdrop_all_valid,
            backdrop_min_seq,
            uploads,
            static_uploads_used,
            child_quad_budget,
        );

        // Emit Layer A backdrop (unless children already cover 100% of `target`), then Layer B on top.
        if !children_full {
            for (rect, uv, layer) in &backdrop_quads {
                self.quads.push_rect(*rect, *uv, *layer, view)?;
            }
        }
        for (rect, uv, layer) in &child_quads {
            self.quads.push_rect(*rect, *uv, *layer, view)?;
        }
        Ok(FallbackResult { drew_any: !backdrop_quads.is_empty() || !child_quads.is_empty(), fully_covered: backdrop_all_valid || children_all_valid })
    }

    #[allow(clippy::type_complexity)]
    fn collect_layer_a_backdrop(
        &mut self,
        mgr: &mut WorldTileManager,
        target: TileKey,
        scope_gen: u64,
        frame: u64,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
    ) -> (Vec<(WorldRect, [f32; 4], u32)>, bool, u64) {
        let cur_seq = mgr.edit_seq();
        // Layer A: pick the best coarse ancestor level (`lod + 1 ..= lod + 8`) without mutating
        // `atlas` during candidate search, strictly ranking valid ancestors above stale ones so
        // an ancient rev-0 white tile can never mask newer artwork.
        struct BackdropCandidate {
            valid_full: bool,
            full: bool,
            all_valid: bool,
            min_seq: u64,
            lod: u8,
            quads: Vec<(TileKey, WorldRect, [f32; 4])>,
        }

        let max_up = target.lod.saturating_add(8).min(MAX_TILE_LOD);
        let remaining_uploads = self.budget.max_uploads_per_frame.saturating_sub(*static_uploads_used);
        let mut best_backdrop: Option<BackdropCandidate> = None;
        for f_lod in (target.lod + 1)..=max_up {
            let quads = fallback_quads(target, f_lod, 4);
            if quads.is_empty() {
                continue;
            }
            let mut resolved_count = 0usize;
            let mut all_valid = true;
            let mut min_seq = u64::MAX;
            let mut uploads_needed = 0usize;
            for &(fkey, _, _) in &quads {
                let stat = self.atlas.peek_slot(fkey, false).filter(|(_, m)| m.scope_gen == scope_gen);
                let dynm = self.atlas.peek_slot(fkey, true).filter(|(_, m)| m.scope_gen == scope_gen && !m.provisional);
                let stat_valid = stat.is_some_and(|(_, m)| mgr.is_tile_valid_at(fkey, m.validated_seq));
                let dyn_valid = dynm.is_some_and(|(_, m)| mgr.is_tile_valid_at(fkey, m.validated_seq));
                let gpu_stale = best_resident_meta(stat, dynm);
                let cpu_any = mgr.get_any_cpu_tile(fkey);
                if stat_valid || dyn_valid {
                    resolved_count += 1;
                    min_seq = min_seq.min(cur_seq);
                } else if uploads_needed < remaining_uploads && mgr.has_valid_cpu_tile(fkey) {
                    resolved_count += 1;
                    uploads_needed += 1;
                    min_seq = min_seq.min(cur_seq);
                } else if let Some((_, m)) = gpu_stale
                    && cpu_any.as_ref().is_none_or(|c| m.validated_seq >= c.validated_seq)
                {
                    resolved_count += 1;
                    all_valid = false;
                    min_seq = min_seq.min(m.validated_seq);
                } else if uploads_needed < remaining_uploads
                    && let Some(cpu) = cpu_any
                {
                    resolved_count += 1;
                    uploads_needed += 1;
                    all_valid = false;
                    min_seq = min_seq.min(cpu.validated_seq);
                } else if let Some((_, m)) = gpu_stale {
                    resolved_count += 1;
                    all_valid = false;
                    min_seq = min_seq.min(m.validated_seq);
                } else {
                    all_valid = false;
                }
            }
            if resolved_count == 0 {
                continue;
            }
            let full = resolved_count == quads.len();
            let valid_full = full && all_valid;
            let rank = (valid_full, full, all_valid, min_seq, std::cmp::Reverse(f_lod));
            let better = best_backdrop.as_ref().is_none_or(|b| rank > (b.valid_full, b.full, b.all_valid, b.min_seq, std::cmp::Reverse(b.lod)));
            if better {
                best_backdrop = Some(BackdropCandidate { valid_full, full, all_valid, min_seq, lod: f_lod, quads });
                if valid_full {
                    break;
                }
            }
        }

        let mut backdrop_quads: Vec<(WorldRect, [f32; 4], u32)> = Vec::new();
        let mut backdrop_all_valid = false;
        let mut backdrop_min_seq = 0u64;
        if let Some(BackdropCandidate { quads, .. }) = best_backdrop {
            let expected = quads.len();
            let mut all_valid = true;
            let mut min_seq = u64::MAX;
            for (fkey, rect, uv) in quads {
                let stat = self.atlas.peek_slot(fkey, false).filter(|(_, m)| m.scope_gen == scope_gen);
                let dynm = self.atlas.peek_slot(fkey, true).filter(|(_, m)| m.scope_gen == scope_gen && !m.provisional);
                let gpu_stale = best_resident_meta(stat, dynm);
                let cpu_any = mgr.get_any_cpu_tile(fkey);
                if let Some((_, m)) = stat
                    && mgr.is_tile_valid_at(fkey, m.validated_seq)
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, false, frame)
                {
                    backdrop_quads.push((rect, uv, layer));
                    min_seq = min_seq.min(cur_seq);
                } else if let Some((_, m)) = dynm
                    && mgr.is_tile_valid_at(fkey, m.validated_seq)
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, true, frame)
                {
                    backdrop_quads.push((rect, uv, layer));
                    min_seq = min_seq.min(cur_seq);
                } else if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = mgr.get_valid_cpu_tile(fkey)
                    && let Some(layer) = self.atlas.allocate(fkey, false, SlotKind::CoarseFallback, cpu.validated_seq, scope_gen, frame)
                {
                    uploads.push(PendingUpload { layer, rgba8: cpu.rgba8 });
                    *static_uploads_used += 1;
                    backdrop_quads.push((rect, uv, layer));
                    min_seq = min_seq.min(cpu.validated_seq);
                } else if let Some((_, meta)) = gpu_stale
                    && cpu_any.as_ref().is_none_or(|c| meta.validated_seq >= c.validated_seq)
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, meta.dynamic, frame)
                {
                    backdrop_quads.push((rect, uv, layer));
                    all_valid = false;
                    min_seq = min_seq.min(meta.validated_seq);
                } else if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = cpu_any
                    && let Some(layer) = self.atlas.allocate(fkey, false, SlotKind::CoarseFallback, cpu.validated_seq, scope_gen, frame)
                {
                    uploads.push(PendingUpload { layer, rgba8: cpu.rgba8 });
                    *static_uploads_used += 1;
                    backdrop_quads.push((rect, uv, layer));
                    all_valid = false;
                    min_seq = min_seq.min(cpu.validated_seq);
                } else if let Some((_, meta)) = gpu_stale
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, meta.dynamic, frame)
                {
                    backdrop_quads.push((rect, uv, layer));
                    all_valid = false;
                    min_seq = min_seq.min(meta.validated_seq);
                } else {
                    all_valid = false;
                }
            }
            let backdrop_full = backdrop_quads.len() == expected && expected > 0;
            backdrop_all_valid = backdrop_full && all_valid;
            backdrop_min_seq = if backdrop_quads.is_empty() { 0 } else { min_seq };
        }
        (backdrop_quads, backdrop_all_valid, backdrop_min_seq)
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn collect_layer_b_children(
        &mut self,
        mgr: &mut WorldTileManager,
        target: TileKey,
        scope_gen: u64,
        frame: u64,
        backdrop_empty: bool,
        backdrop_all_valid: bool,
        backdrop_min_seq: u64,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        child_quad_budget: &mut usize,
    ) -> (Vec<(WorldRect, [f32; 4], u32)>, bool, bool) {
        // Layer B: paint sharper/fresher finer children (`lod - 1 ..= lod - 4`) ON TOP of the coarse
        // backdrop, bounded by `child_quad_budget` (`<= 256` sub-quads per frame across viewport).
        let mut child_quads: Vec<(WorldRect, [f32; 4], u32)> = Vec::new();
        let mut children_full = false;
        let mut children_all_valid = false;
        if *child_quad_budget == 0 {
            return (child_quads, children_full, children_all_valid);
        }
        for step in 1u8..=4u8 {
            let Some(child_lod) = target.lod.checked_sub(step) else {
                break;
            };
            let quads = fallback_quads(target, child_lod, 256);
            if quads.is_empty() {
                continue;
            }
            let expected = quads.len();
            let mut all_valid = true;
            for (fkey, rect, uv) in quads {
                if child_quads.len() >= *child_quad_budget {
                    all_valid = false;
                    break;
                }
                let stat = self.atlas.peek_slot(fkey, false).filter(|(_, m)| m.scope_gen == scope_gen);
                let dynm = self.atlas.peek_slot(fkey, true).filter(|(_, m)| m.scope_gen == scope_gen && !m.provisional);
                let stat_valid = stat.is_some_and(|(_, m)| mgr.is_tile_valid_at(fkey, m.validated_seq));
                let dyn_valid = dynm.is_some_and(|(_, m)| mgr.is_tile_valid_at(fkey, m.validated_seq));
                if stat_valid && let Some((layer, _)) = self.atlas.get_slot(fkey, false, frame) {
                    child_quads.push((rect, uv, layer));
                } else if dyn_valid && let Some((layer, _)) = self.atlas.get_slot(fkey, true, frame) {
                    child_quads.push((rect, uv, layer));
                } else if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = mgr.get_valid_cpu_tile(fkey)
                    && let Some(layer) = self.atlas.allocate(fkey, false, SlotKind::Static, cpu.validated_seq, scope_gen, frame)
                {
                    uploads.push(PendingUpload { layer, rgba8: cpu.rgba8 });
                    *static_uploads_used += 1;
                    child_quads.push((rect, uv, layer));
                } else if let Some((_, meta)) = best_resident_meta(stat, dynm)
                    && (backdrop_empty || (!backdrop_all_valid && meta.validated_seq > backdrop_min_seq))
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, meta.dynamic, frame)
                {
                    child_quads.push((rect, uv, layer));
                    all_valid = false;
                } else if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = mgr.get_any_cpu_tile(fkey)
                    && (backdrop_empty || (!backdrop_all_valid && cpu.validated_seq > backdrop_min_seq))
                    && let Some(layer) = self.atlas.allocate(fkey, false, SlotKind::Static, cpu.validated_seq, scope_gen, frame)
                {
                    uploads.push(PendingUpload { layer, rgba8: cpu.rgba8 });
                    *static_uploads_used += 1;
                    child_quads.push((rect, uv, layer));
                    all_valid = false;
                } else {
                    all_valid = false;
                }
            }
            if !child_quads.is_empty() {
                children_full = child_quads.len() == expected;
                children_all_valid = children_full && all_valid;
                *child_quad_budget = child_quad_budget.saturating_sub(child_quads.len());
                break;
            }
        }
        (child_quads, children_full, children_all_valid)
    }

    #[cfg(test)]
    pub fn render(
        &mut self,
        renderer: &mut WorldRenderer,
        view: &Viewport,
        density: f32,
        elapsed_ms: u64,
        resolve: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Vec<u8>>,
    ) -> Result<egui::TextureId> {
        self.render_with_previews(renderer, view, density, elapsed_ms, resolve, &[])
    }

    #[cfg(test)]
    pub fn render_with_previews(
        &mut self,
        renderer: &mut WorldRenderer,
        view: &Viewport,
        density: f32,
        elapsed_ms: u64,
        resolve: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Vec<u8>>,
        previews: &[SharedStroke],
    ) -> Result<egui::TextureId> {
        self.render_available(renderer, view, density, elapsed_ms, &mut |frame| resolve(frame).map(Some), previews)
    }

    #[cfg(test)]
    pub fn render_available(
        &mut self,
        renderer: &mut WorldRenderer,
        view: &Viewport,
        density: f32,
        elapsed_ms: u64,
        resolve: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Vec<u8>>>,
        previews: &[SharedStroke],
    ) -> Result<egui::TextureId> {
        self.render_with_live(renderer, view, density, elapsed_ms, resolve, previews, None)
    }

    /// Deterministic blocking render path (used by GPU readback tests, parity benchmarks,
    /// and headless verification). Directly rasterizes all visible target-LOD tiles and
    /// presents them in a single `Texture2DArray` quad pass.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_live(
        &mut self,
        renderer: &mut WorldRenderer,
        view: &Viewport,
        density: f32,
        elapsed_ms: u64,
        resolve: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Vec<u8>>>,
        previews: &[SharedStroke],
        live: Option<(StrokeId, &RasterizedBrushStroke)>,
    ) -> Result<egui::TextureId> {
        let size = self.validate_frame_inputs(view, density, previews)?;
        if view.camera.canvas != renderer.world().canvas {
            return Err("Viewport belongs to another canvas".into());
        }
        let target_lod = select_target_lod(view, density, self.budget.max_visible_tiles, None).map_err(|e| e.to_string())?;
        let visible = visible_tiles(view, target_lod, self.budget.max_visible_tiles).map_err(|e| e.to_string())?;

        self.frame_counter = self.frame_counter.saturating_add(1);
        let frame = self.frame_counter;
        self.quads.clear();

        let mut decoded_cache: BTreeMap<AssetHash, Arc<RgbaFrame>> = BTreeMap::new();
        let mut pending_assets: BTreeSet<AssetHash> = BTreeSet::new();
        let mut devices_seen: BTreeSet<DeviceId> = BTreeSet::new();
        let mut has_summary = false;
        let mut uploads: Vec<PendingUpload> = Vec::new();
        let index = renderer.index();
        let live_tile_arg = live.filter(|(_, r)| r.phys_w == TILE_PHYSICAL && r.phys_h == TILE_PHYSICAL);

        for &tile in &visible {
            let query = index.query_tile(tile);
            for &obj in &query.direct {
                if let Some(e) = index.entry(obj) {
                    devices_seen.insert(e.device);
                }
            }
            if !query.summaries.is_empty() {
                has_summary = true;
            }
            for p in previews {
                if p.visible && !index.world().strokes.contains_key(&p.stroke.id) {
                    devices_seen.insert(p.device);
                }
            }
            let params = TileComposeParams {
                index,
                tile,
                scope_gen: frame,
                validated_seq: frame,
                elapsed_ms,
                previews,
                live_brush: live_tile_arg,
                live_blend: None,
                hidden_layers: 0,
                patch_assets: None,
                allow_parallel_brush: true,
                cancel: None,
            };
            let composed = compose_world_tile(&params, None, &mut |mf| {
                if let Some(hit) = decoded_cache.get(&mf.hash) {
                    return Ok(Some(Arc::clone(hit)));
                }
                let Some(encoded) = resolve(mf)? else {
                    return Ok(None);
                };
                let decoded = photocraft_engine::world_media::decode_frame(mf, &encoded)?;
                let arc = Arc::new(RgbaFrame::from(decoded));
                decoded_cache.insert(mf.hash, Arc::clone(&arc));
                Ok(Some(arc))
            })
            .map_err(|e| e.to_string())?;
            pending_assets.extend(composed.pending_assets);
            let layer = self.atlas.allocate(tile, false, SlotKind::Static, frame, frame, frame).ok_or("GPU tile array exhausted for visible viewport")?;
            uploads.push(PendingUpload { layer, rgba8: Arc::new(composed.rgba8) });
            self.quads.push_tile(tile, layer, view)?;
        }

        let uploads_count = uploads.len();
        let id = self.submit_uploads_and_quads(size, &uploads)?;
        let tile_array_bytes = u64::from(TILE_PHYSICAL) * u64::from(TILE_PHYSICAL) * 4 * u64::from(self.budget.gpu_layers);
        let uploaded_asset_bytes: u64 = decoded_cache.values().map(|f| f.rgba.len() as u64).sum();
        self.stats = Stats {
            vertices: self.quads.vertex_count(),
            indices: self.quads.index_count() as usize,
            layers: devices_seen.len().max(usize::from(has_summary)),
            texture_bytes: u64::from(size[0]) * u64::from(size[1]) * 4,
            uploaded_asset_bytes,
            pending_assets: pending_assets.len(),
            tile_array_bytes,
            visible_tiles: visible.len(),
            resident_tiles: self.atlas.resident_count(),
            fallback_tiles: 0,
            pending_tiles: 0,
            anim_pending_tiles: 0,
            uploads_this_frame: uploads_count,
            target_lod,
            is_refining: false,
        };
        if let Some(fault) = self.health.fault() {
            return Err(fault.to_string());
        }
        Ok(id)
    }

    fn validate_frame_inputs(&self, view: &Viewport, density: f32, previews: &[SharedStroke]) -> Result<[u32; 2]> {
        if let Some(fault) = self.health.fault() {
            return Err(fault.to_string());
        }
        if !density.is_finite() || !(0.5..=4.0).contains(&density) {
            return Err("Invalid world display density".into());
        }
        let size = [(f64::from(view.width) * f64::from(density)).ceil() as u32, (f64::from(view.height) * f64::from(density)).ceil() as u32];
        let max_side = self.rs.device.limits().max_texture_dimension_2d.min(4096);
        if size.contains(&0) || size.iter().any(|n| *n > max_side) || u64::from(size[0]) * u64::from(size[1]) > MAX_PIXELS {
            return Err("Shared canvas GPU view exceeds its 4096-side / 8-megapixel surface budget".into());
        }
        if previews.len() > 257
            || previews.iter().map(|s| s.stroke.points.len()).fold(0usize, usize::saturating_add) > 256 * 128 + photocraft_engine::scene::MAX_POINTS
        {
            return Err("Shared drawing previews exceed their bounded sample budget".into());
        }
        let mut ids = BTreeSet::new();
        for shared in previews {
            shared.stroke.validate().map_err(|e| e.to_string())?;
            if shared.stroke.canvas != view.camera.canvas || !shared.visible || !ids.insert(shared.stroke.id) {
                return Err("Invalid or duplicate shared drawing preview".into());
            }
        }
        Ok(size)
    }

    fn ensure_output(&mut self, size: [u32; 2]) -> Result<egui::TextureId> {
        if self.targets.as_ref().is_none_or(|t| t.size != size) {
            if let Some(old) = self.targets.take() {
                self.rs.renderer.write().free_texture(&old.id);
            }
            let texture = self.rs.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("world tile output"),
                size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&Default::default());
            let id = self.rs.renderer.write().register_native_texture(&self.rs.device, &view, wgpu::FilterMode::Nearest);
            self.targets = Some(Targets { size, output: OutputSurface { _texture: texture, view }, id });
            self.last_presented_view = None;
            self.held_review_frames = 0;
            self.held_undo_frames = 0;
        }
        self.targets.as_ref().map(|t| t.id).ok_or_else(|| "Missing GPU world output surface".into())
    }

    fn upload_pending_tiles(&mut self, uploads: &[PendingUpload]) -> Result<()> {
        // Upload in staging-ring chunks so even a blocking multi-tile upload never allocates unbounded staging memory.
        for chunk in uploads.chunks(self.staging_slots.max(1)) {
            let mut encoder = self.rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("world tile upload") });
            for (slot_idx, item) in chunk.iter().enumerate() {
                pad_tile_rows(&item.rgba8, &mut self.pad_scratch)?;
                let offset = (slot_idx * STAGING_TILE_BYTES) as u64;
                self.rs.queue.write_buffer(&self.staging_ring, offset, &self.pad_scratch);
                encoder.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer: &self.staging_ring,
                        layout: wgpu::TexelCopyBufferLayout { offset, bytes_per_row: Some(ALIGNED_ROW_BYTES), rows_per_image: Some(TILE_PHYSICAL) },
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.tile_array,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x: 0, y: 0, z: item.layer },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d { width: TILE_PHYSICAL, height: TILE_PHYSICAL, depth_or_array_layers: 1 },
                );
            }
            self.rs.queue.submit([encoder.finish()]);
        }
        Ok(())
    }

    fn render_quads(&mut self, size: [u32; 2]) -> Result<egui::TextureId> {
        let id = self.ensure_output(size)?;
        let targets = self.targets.as_ref().ok_or("Missing GPU output target")?;
        let index_count = self.quads.index_count();
        let mut encoder = self.rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("world tile quad pass") });
        if index_count == 0 {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("world clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &targets.output.view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::WHITE), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        } else {
            let vbuf = upload_buffer(&self.rs.device, "world tile verts", &self.quads.vertices, wgpu::BufferUsages::VERTEX)?;
            let ibuf = upload_buffer(&self.rs.device, "world tile indices", &self.quads.indices, wgpu::BufferUsages::INDEX)?;
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("world tile quad draw"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &targets.output.view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::WHITE), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.tile_pipeline);
            pass.set_bind_group(0, &self.tile_bind, &[]);
            pass.set_vertex_buffer(0, vbuf.slice(..));
            pass.set_index_buffer(ibuf.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..index_count, 0, 0..1);
        }
        self.rs.queue.submit([encoder.finish()]);
        Ok(id)
    }

    #[cfg(test)]
    fn submit_uploads_and_quads(&mut self, size: [u32; 2], uploads: &[PendingUpload]) -> Result<egui::TextureId> {
        self.upload_pending_tiles(uploads)?;
        self.render_quads(size)
    }
}

pub(crate) struct DynamicItems {
    pub(crate) previews: Vec<(WorldRect, (StrokeId, u64))>,
    pub(crate) anim_media: Vec<(WorldRect, u64)>,
}

#[inline]
fn fnv_u64(mut h: u64, val: u64) -> u64 {
    h ^= val;
    h.wrapping_mul(0x0000_0100_0000_01B3)
}

#[inline]
fn fnv_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

pub(crate) fn collect_dynamic_items(mgr: &WorldTileManager, view: &Viewport, previews: &[SharedStroke], elapsed_ms: u64) -> Result<DynamicItems> {
    let mut ordered_previews: Vec<(u64, DeviceId, StrokeId, WorldRect, u64)> = Vec::new();
    for p in previews {
        if p.visible {
            let rect = stroke_world_rect(&p.stroke).map_err(|e| e.to_string())?;
            let mut sig = 0xCBF2_9CE4_8422_2325_u64;
            sig = fnv_bytes(sig, p.stroke.id.as_str().as_bytes());
            sig = fnv_u64(sig, p.changed_revision);
            sig = fnv_u64(sig, p.stroke.points.len() as u64);
            if let Some(last) = p.stroke.points.last() {
                sig = fnv_u64(sig, last[0].to_bits());
                sig = fnv_u64(sig, last[1].to_bits());
            }
            if let Some(last_s) = p.stroke.samples.as_ref().and_then(|s| s.last()) {
                sig = fnv_u64(sig, last_s.time_ms.to_bits());
            }
            ordered_previews.push((p.created_revision, p.device, p.stroke.id, rect, sig));
        }
    }
    ordered_previews.sort_unstable_by_key(|&(rev, dev, sid, _, _)| (rev, dev, sid));
    let prev_list = ordered_previews.into_iter().map(|(_, _, sid, rect, sig)| (rect, (sid, sig))).collect();
    let mut anim_list = Vec::new();
    if let Some(scene) = mgr.scene()
        && let Ok(vrect) = photocraft_engine::scene::spatial::viewport_world_rect(view)
    {
        for id in scene.query_world_rect_media(vrect) {
            if let Some(shared) = scene.world().media.get(&id)
                && shared.media.frames.len() > 1
                && let Some(entry) = scene.entry(photocraft_engine::world_tiles::SceneObject::Media(id))
            {
                let mut sig = 0xCBF2_9CE4_8422_2325_u64;
                sig = fnv_bytes(sig, id.as_str().as_bytes());
                if let Ok((f_idx, f_desc)) = shared.media.frame_at(elapsed_ms) {
                    sig = fnv_u64(sig, f_idx as u64);
                    sig = fnv_bytes(sig, f_desc.hash.as_str().as_bytes());
                    // Include media-availability bit so newly downloaded frames immediately re-trigger recomposition.
                    sig = fnv_u64(sig, u64::from(mgr.has_media_frame(&f_desc.hash)));
                }
                anim_list.push((entry.rect, sig));
            }
        }
    }
    Ok(DynamicItems { previews: prev_list, anim_media: anim_list })
}

pub(crate) fn compute_dynamic_tile_sig(
    scope_gen: u64,
    edit_seq: u64,
    live_stroke_id: Option<StrokeId>,
    live_rev: u64,
    phys: WorldRect,
    items: &DynamicItems,
) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325_u64;
    h = fnv_u64(h, scope_gen);
    h = fnv_u64(h, edit_seq);
    h = fnv_u64(h, live_rev);
    for (r, (sid, psig)) in &items.previews {
        if r.intersects(&phys) {
            if live_stroke_id == Some(*sid) {
                h = fnv_bytes(h, sid.as_str().as_bytes());
                h = fnv_u64(h, live_rev ^ 0xA5A5_5A5A_F0F0_0F0F);
            } else {
                h = fnv_u64(h, *psig);
            }
        }
    }
    for (r, msig) in &items.anim_media {
        if r.intersects(&phys) {
            h = fnv_u64(h, *msig);
        }
    }
    if h == 0 { 1 } else { h }
}

pub(crate) fn compute_live_blend_tile_sig(scope_gen: u64, edit_seq: u64, blend_id: u64, tile_rev: u64, phys: WorldRect, items: &DynamicItems) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325_u64;
    h = fnv_u64(h, scope_gen);
    h = fnv_u64(h, edit_seq);
    h = fnv_u64(h, blend_id ^ 0x5B5B_5B5B_A3A3_A3A3);
    h = fnv_u64(h, tile_rev);
    for (r, (_, psig)) in &items.previews {
        if r.intersects(&phys) {
            h = fnv_u64(h, *psig);
        }
    }
    for (r, msig) in &items.anim_media {
        if r.intersects(&phys) {
            h = fnv_u64(h, *msig);
        }
    }
    if h == 0 { 1 } else { h }
}

pub(crate) fn compute_bg_anim_tile_sig(scope_gen: u64, edit_seq: u64, exclude_stroke_id: Option<StrokeId>, phys: WorldRect, items: &DynamicItems) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325_u64;
    h = fnv_u64(h, scope_gen);
    h = fnv_u64(h, edit_seq);
    h = fnv_u64(h, 0);
    for (r, (sid, psig)) in &items.previews {
        if exclude_stroke_id != Some(*sid) && r.intersects(&phys) {
            h = fnv_u64(h, *psig);
        }
    }
    for (r, msig) in &items.anim_media {
        if r.intersects(&phys) {
            h = fnv_u64(h, *msig);
        }
    }
    if h == 0 { 1 } else { h }
}

pub(crate) fn collect_preview_device_rects(mgr: &WorldTileManager, previews: &[SharedStroke]) -> Result<Vec<(WorldRect, DeviceId)>> {
    let scene = mgr.scene();
    let mut out = Vec::with_capacity(previews.len());
    for shared in previews {
        if !shared.visible {
            continue;
        }
        if scene.is_some_and(|s| s.world().strokes.contains_key(&shared.stroke.id)) {
            continue;
        }
        let rect = stroke_world_rect(&shared.stroke).map_err(|e| e.to_string())?;
        out.push((rect, shared.device));
    }
    Ok(out)
}

pub(crate) fn tile_split_devices_for(phys: WorldRect, preview_rects: &[(WorldRect, DeviceId)], force_dev: Option<DeviceId>) -> Arc<[DeviceId]> {
    let mut devs = Vec::new();
    if let Some(d) = force_dev {
        devs.push(d);
    }
    for &(r, d) in preview_rects {
        if r.intersects(&phys) && !devs.contains(&d) {
            devs.push(d);
        }
    }
    devs.sort_unstable();
    Arc::from(devs)
}

pub(crate) fn compute_warm_sig(scope_gen: u64, edit_seq: u64, tile: TileKey, bg_sig: u64, split_devices: &[DeviceId]) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325_u64;
    h = fnv_u64(h, scope_gen);
    h = fnv_u64(h, edit_seq);
    h = fnv_u64(h, u64::from(tile.lod));
    h = fnv_u64(h, tile.tx as u64);
    h = fnv_u64(h, (tile.tx >> 64) as u64);
    h = fnv_u64(h, tile.ty as u64);
    h = fnv_u64(h, (tile.ty >> 64) as u64);
    h = fnv_u64(h, bg_sig);
    for d in split_devices {
        h = fnv_bytes(h, d.as_str().as_bytes());
    }
    if h == 0 { 1 } else { h }
}

#[derive(Default)]
struct AsyncDynCounts {
    pending_assets: usize,
    anim_pending_tiles: usize,
    pending_tiles: usize,
    fallback_tiles: usize,
}

#[derive(Clone, Copy, Default)]
struct FallbackResult {
    drew_any: bool,
    fully_covered: bool,
}

fn best_resident_meta(stat: Option<(u32, SlotMeta)>, dynm: Option<(u32, SlotMeta)>) -> Option<(u32, SlotMeta)> {
    match (stat, dynm) {
        (Some(s), Some(d)) => {
            if d.1.validated_seq >= s.1.validated_seq {
                Some(d)
            } else {
                Some(s)
            }
        }
        (Some(s), None) => Some(s),
        (None, Some(d)) => Some(d),
        (None, None) => None,
    }
}

fn tile_fallback_seq(mgr: &WorldTileManager, atlas: &TileAtlas, fkey: TileKey, scope_gen: u64) -> Option<(bool, u64)> {
    let stat = atlas.peek_slot(fkey, false).filter(|(_, m)| m.scope_gen == scope_gen);
    let dynm = atlas.peek_slot(fkey, true).filter(|(_, m)| m.scope_gen == scope_gen && !m.provisional);
    let gpu = best_resident_meta(stat, dynm).map(|(_, m)| (mgr.is_tile_valid_at(fkey, m.validated_seq), m.validated_seq));
    let cpu = mgr.get_any_cpu_tile(fkey).map(|c| (mgr.is_tile_valid_at(fkey, c.validated_seq), c.validated_seq));
    match (gpu, cpu) {
        (Some(g), Some(c)) => {
            if c.0 && !g.0 {
                Some(c)
            } else if g.0 && !c.0 {
                Some(g)
            } else if c.1 > g.1 {
                Some(c)
            } else {
                Some(g)
            }
        }
        (Some(g), None) => Some(g),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

fn has_fresher_fallback(mgr: &WorldTileManager, atlas: &TileAtlas, target: TileKey, scope_gen: u64, stale_seq: u64) -> bool {
    for step in [1u8, 2u8] {
        let Some(child_lod) = target.lod.checked_sub(step) else {
            continue;
        };
        let quads = fallback_quads(target, child_lod, 16);
        if quads.is_empty() {
            continue;
        }
        let mut any_strictly_fresher = false;
        let mut all_covered = true;
        for &(fkey, _, _) in &quads {
            match tile_fallback_seq(mgr, atlas, fkey, scope_gen) {
                Some((valid, seq)) if valid || seq > stale_seq => {
                    if seq > stale_seq {
                        any_strictly_fresher = true;
                    }
                }
                _ => {
                    all_covered = false;
                    break;
                }
            }
        }
        if all_covered && any_strictly_fresher {
            return true;
        }
    }
    if let Some(parent_lod) = target.lod.checked_add(1).filter(|&l| l <= MAX_TILE_LOD) {
        let quads = fallback_quads(target, parent_lod, 4);
        if !quads.is_empty() {
            let mut any_strictly_fresher = false;
            let mut all_covered = true;
            for &(fkey, _, _) in &quads {
                match tile_fallback_seq(mgr, atlas, fkey, scope_gen) {
                    Some((valid, seq)) if valid || seq > stale_seq => {
                        if seq > stale_seq {
                            any_strictly_fresher = true;
                        }
                    }
                    _ => {
                        all_covered = false;
                        break;
                    }
                }
            }
            if all_covered && any_strictly_fresher {
                return true;
            }
        }
    }
    false
}

fn enqueue_rapid_zoom_parents(mgr: &WorldTileManager, target_lod: u8, vrect: WorldRect, static_schedule: &mut Vec<TileKey>) {
    let mut added = 0usize;
    for delta in [1u8, 2u8] {
        let Some(p_lod) = target_lod.checked_add(delta).filter(|&l| l <= MAX_TILE_LOD) else {
            continue;
        };
        let (tx0, tx1, ty0, ty1) = tile_bounds_for_rect(vrect, p_lod);
        let nx = tx1.saturating_sub(tx0).saturating_add(1);
        let ny = ty1.saturating_sub(ty0).saturating_add(1);
        if nx <= 0 || ny <= 0 || nx.saturating_mul(ny) > RAPID_ZOOM_PARENT_PREFETCH_CAP as i128 {
            continue;
        }
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                if added >= RAPID_ZOOM_PARENT_PREFETCH_CAP {
                    return;
                }
                let pkey = TileKey { lod: p_lod, tx, ty };
                if !mgr.has_valid_cpu_tile(pkey) && !static_schedule.contains(&pkey) {
                    static_schedule.push(pkey);
                    added += 1;
                }
            }
        }
    }
}

fn visible_object_count(world: &WorldState) -> usize {
    let s = world.strokes.values().filter(|s| s.visible).count();
    let m = world.media.values().filter(|m| m.visible).count();
    let p = world.patches.values().filter(|p| p.visible).count();
    s.saturating_add(m).saturating_add(p)
}

fn is_undo_or_visibility_edit(
    world: &WorldState,
    prev_world_rev: u64,
    prev_visible_objects: usize,
    prev_total_objects: usize,
    cur_visible_objects: usize,
    cur_total_objects: usize,
) -> bool {
    if world.revision < prev_world_rev {
        return true;
    }
    let delta = world.revision.saturating_sub(prev_world_rev);
    if delta > 0
        && delta <= 64
        && prev_world_rev >= world.base_revision()
        && let Ok(events) = world.events_after(prev_world_rev, delta as usize)
    {
        return events.iter().any(|ev| matches!(ev.op.action, Edit::SetStrokeVisible { .. } | Edit::SetMediaVisible { .. } | Edit::SetPatchVisible { .. }));
    }
    cur_visible_objects < prev_visible_objects || (cur_total_objects == prev_total_objects && cur_visible_objects != prev_visible_objects)
}

fn preregister_visible_anim_frames(
    mgr: &mut WorldTileManager,
    view: &Viewport,
    elapsed_ms: u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
) -> Result<()> {
    if let Some(scene) = mgr.scene().cloned()
        && let Ok(vrect) = photocraft_engine::scene::spatial::viewport_world_rect(view)
    {
        let mut frames_to_register: Vec<MediaFrame> = Vec::new();
        for id in scene.query_world_rect_media(vrect) {
            if let Some(shared) = scene.world().media.get(&id)
                && shared.media.frames.len() > 1
                && let Ok((_, mf)) = shared.media.frame_at(elapsed_ms)
                && !mgr.has_media_frame(&mf.hash)
                && !frames_to_register.iter().any(|f| f.hash == mf.hash)
            {
                frames_to_register.push(mf.clone());
            }
        }
        for mf in frames_to_register {
            if let Some(decoded) = resolve_media(&mf).map_err(|e| e.to_string())? {
                mgr.register_media_frame(mf.hash, decoded);
            }
        }
    }
    Ok(())
}

fn upload_buffer(device: &wgpu::Device, label: &str, bytes: &[u8], usage: wgpu::BufferUsages) -> Result<wgpu::Buffer> {
    let size = (bytes.len() as u64).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT).max(wgpu::COPY_BUFFER_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size, usage, mapped_at_creation: true });
    let copied = match buffer.slice(..).get_mapped_range_mut() {
        Ok(mut view) if view.len() >= bytes.len() => {
            view.slice(..bytes.len()).copy_from_slice(bytes);
            Ok(())
        }
        _ => Err("Shared canvas GPU buffer upload failed; retained drawing was not changed".to_string()),
    };
    buffer.unmap();
    copied?;
    Ok(buffer)
}

const TILE_SHADER: &str = r#"
struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) layer: u32,
};

@vertex
fn vs(@location(0) pos: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) layer: u32) -> VOut {
    return VOut(vec4<f32>(pos, 0.0, 1.0), uv, layer);
}

@group(0) @binding(0) var tiles: texture_2d_array<f32>;
@group(0) @binding(1) var tile_sampler: sampler;

@fragment
fn fs(v: VOut) -> @location(0) vec4<f32> {
    return textureSample(tiles, tile_sampler, v.uv, i32(v.layer));
}
"#;

#[cfg(test)]
mod w1_m4_tests {
    use super::tests::readback;
    use super::*;
    use photocraft_engine::paint::presets;
    use photocraft_engine::scene::{
        CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
        shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState},
    };
    use photocraft_engine::world_brush::to_stroke_brush;
    use photocraft_engine::world_media::WorldRenderer;
    use photocraft_engine::world_tiles::ScopeKey;

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }

    fn make_brush_stroke(canvas: CanvasId, owner: OwnerId, id: u128, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]) -> Stroke {
        let all = presets::builtin();
        let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
        b.size = size;
        b.color = color;
        let sb = to_stroke_brush(&b, 1.0, false).unwrap();
        Stroke {
            id: StrokeId::new(&hex(id)).unwrap(),
            canvas,
            owner,
            revision: 0,
            anchor: RegionKey::default(),
            points: pts,
            width: f64::from(size),
            color: Srgba { rgba: color },
            erase: false,
            brush: Some(Box::new(sb)),
            samples: None,
            layer: 0,
        }
    }

    fn apply_op(world: &mut WorldState, author: OwnerId, device: DeviceId, op_id: u128, action: Edit) -> AcceptedOp {
        let rev = world.revision + 1;
        let seq = world.next_sequence(device).unwrap();
        let ev = AcceptedOp {
            revision: rev,
            op: WorldOp { id: OpId::new(&hex(op_id)).unwrap(), canvas: world.canvas, author, device, sequence: seq, authority_epoch: 1, action },
        };
        world.apply(&ev).unwrap();
        ev
    }

    #[test]
    fn step_3c_prefers_fresher_lod_minus_1_children_over_stale_stat_peek() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

        let canvas = CanvasId::new(&hex(301)).unwrap();
        let author = OwnerId::new(&hex(302)).unwrap();
        let device = DeviceId::new(&hex(303)).unwrap();
        let world0 = WorldState::new(canvas, author, "Step 3c Freshness".into()).unwrap();
        let mut renderer = WorldRenderer::new(&world0).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        mgr.set_scope(ScopeKey::new(1, "https://step3c.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

        // 1. Settle rev-0 blank white at lod 94 (`zoom: 1.0`, `256x256`) so `stat_peek` at lod 94 is white at seq=1.
        let view94 = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
        for _ in 0..80 {
            gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!gpu.stats.is_refining);

        // 2. Apply rev-1 solid red stroke covering the entire viewport and invalidate via `update_scene`.
        let mut world1 = world0;
        let red = make_brush_stroke(canvas, author, 310, vec![[-220.0, 0.0], [220.0, 0.0]], 500.0, [0.95, 0.05, 0.05, 1.0]);
        let ev = apply_op(&mut world1, author, device, 311, Edit::AddStroke { stroke: red });
        let dirty: Vec<_> = renderer.apply_accepted(&ev).unwrap().into_iter().collect();
        mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty));

        // Pre-populate ONLY the `lod - 1` (`lod 93`) child tiles at seq=2 into CPU cache (not `lod 94`!).
        let lod94 = gpu.target_lod(&view94, 1.0).unwrap();
        let vis94 = visible_tiles(&view94, lod94, gpu.budget().max_visible_tiles).unwrap();
        for &t94 in &vis94 {
            for (c93, _, _) in fallback_quads(t94, lod94 - 1, 16) {
                mgr.render_static_tile_blocking(c93, 0, &mut resolve).unwrap();
            }
        }

        // 3. Present Frame 1 at lod 94: `stat_peek` at lod 94 is stale white (seq=1), while all `lod - 1`
        //    children are fresh red (seq=2). Step 3c MUST prefer the fresher `lod - 1` children!
        gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        let center = readback(&gpu)[128 * 256 + 128];
        assert!(center[0] > 200 && center[1] < 50 && center[2] < 50, "Step 3c held stale white stat_peek {center:?} over fresh lod-1 red children");
        assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    }

    #[test]
    fn layer_a_uses_cached_cpu_tile_and_layer_b_supports_lod_minus_4_and_rapid_zoom_prefetch() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

        let canvas = CanvasId::new(&hex(401)).unwrap();
        let author = OwnerId::new(&hex(402)).unwrap();
        let device = DeviceId::new(&hex(403)).unwrap();
        let mut world = WorldState::new(canvas, author, "Layer A & B".into()).unwrap();
        let red = make_brush_stroke(canvas, author, 410, vec![[-220.0, 0.0], [220.0, 0.0]], 500.0, [0.95, 0.05, 0.05, 1.0]);
        let _ = apply_op(&mut world, author, device, 411, Edit::AddStroke { stroke: red });
        let mut renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        mgr.set_scope(ScopeKey::new(1, "https://layerab.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

        // Part A: Layer A uploads stale cached CPU ancestor tile via `get_any_cpu_tile` rather than leaving white void.
        let view95 = Viewport { camera: coordinates::target(canvas, Default::default(), 0, 0.5).unwrap(), width: 256, height: 256 };
        let lod95 = gpu.target_lod(&view95, 1.0).unwrap();
        for t95 in visible_tiles(&view95, lod95, gpu.budget().max_visible_tiles).unwrap() {
            mgr.render_static_tile_blocking(t95, 0, &mut resolve).unwrap();
        }
        // Invalidate scene at rev 2 far off-center so `lod 95` is stale in CPU cache (`get_valid_cpu_tile` is None,
        // `get_any_cpu_tile` is Some) and GPU atlas is empty.
        let far = make_brush_stroke(canvas, author, 412, vec![[0.0, 0.0], [10.0, 0.0]], 4.0, [0.05, 0.05, 0.95, 1.0]);
        let ev2 = apply_op(&mut world, author, device, 413, Edit::AddStroke { stroke: far });
        let dirty2: Vec<_> = renderer.apply_accepted(&ev2).unwrap().into_iter().collect();
        mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty2));
        gpu.purge_slots();

        let view94 = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
        gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        let px_a = readback(&gpu)[20 * 256 + 20];
        assert!(px_a[0] > 200 && px_a[1] < 50 && px_a[2] < 50, "Layer A must use cached CPU tile via get_any_cpu_tile instead of white void: {px_a:?}");

        // Part B: Fresh manager with ONLY `lod - 4` (`lod 90`) tiles cached -> zoom out to `lod 94` renders `lod - 4` fallback + rapid-zoom prefetches `lod + 1 / lod + 2`.
        let mut mgr_b = WorldTileManager::new(TileBudget::conservative(), None);
        mgr_b.set_scope(ScopeKey::new(2, "https://layerb.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
        gpu.purge_slots();

        let view90 = Viewport { camera: coordinates::target(canvas, Default::default(), 0, 16.0).unwrap(), width: 256, height: 256 };
        let lod90 = select_target_lod(&view90, 1.0, gpu.budget().max_visible_tiles, None).unwrap();
        assert_eq!(lod90, 90);
        for t90 in visible_tiles(&view90, lod90, gpu.budget().max_visible_tiles).unwrap() {
            mgr_b.render_static_tile_blocking(t90, 0, &mut resolve).unwrap();
        }
        // Prime `last_zoom_sample` at zoom=16.0 (lod 90) without rendering `lod 94`, then jump rapidly to zoom=1.0 (`lod 94`, step = 4).
        gpu.present_interactive(&mut mgr_b, &view90, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        gpu.present_interactive(&mut mgr_b, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        let center_b = readback(&gpu)[128 * 256 + 128];
        assert!(center_b[0] > 200 || center_b[2] > 200, "Layer B must paint lod-4 fallback instead of white void: {center_b:?}");
        assert!(gpu.stats.fallback_tiles > 0);

        // Drive until rapid-zoom parent prefetch (`lod + 1` = 95, `lod + 2` = 96) finishes.
        let lod95_tiles = visible_tiles(&view94, 95, gpu.budget().max_visible_tiles).unwrap();
        for _ in 0..150 {
            gpu.present_interactive(&mut mgr_b, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            let _ = mgr_b.poll_completed();
            if !gpu.stats.is_refining && lod95_tiles.iter().all(|&t| mgr_b.has_valid_cpu_tile(t)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(lod95_tiles.iter().all(|&t| mgr_b.has_valid_cpu_tile(t)), "rapid zoom must eagerly enqueue and populate lod+1 parent tiles");
        assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    }

    #[test]
    fn live_atomic_undo_swap_barrier_holds_up_to_15_frames_and_swaps_atomically() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        // Use `max_uploads_per_frame = 1` on a 4-tile (`512x512`) viewport so atomic multi-frame barrier is 100% deterministic.
        let mut budget = TileBudget::conservative();
        budget.max_uploads_per_frame = 1;
        let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), budget).unwrap();

        let canvas = CanvasId::new(&hex(501)).unwrap();
        let author = OwnerId::new(&hex(502)).unwrap();
        let device = DeviceId::new(&hex(503)).unwrap();
        let mut world = WorldState::new(canvas, author, "Live Undo Barrier".into()).unwrap();
        let red = make_brush_stroke(canvas, author, 510, vec![[-240.0, 0.0], [240.0, 0.0]], 600.0, [0.95, 0.05, 0.05, 1.0]);
        let blue = make_brush_stroke(canvas, author, 511, vec![[-240.0, 0.0], [240.0, 0.0]], 600.0, [0.05, 0.1, 0.95, 1.0]);
        let blue_id = blue.id;
        let _ = apply_op(&mut world, author, device, 520, Edit::AddStroke { stroke: red });
        let _ = apply_op(&mut world, author, device, 521, Edit::AddStroke { stroke: blue });
        let mut renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(budget, None);
        mgr.set_scope(ScopeKey::new(1, "https://undobarrier.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
        let view = Viewport { camera: coordinates::home(canvas), width: 512, height: 512 };
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

        for _ in 0..120 {
            gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!gpu.stats.is_refining);
        let pre_undo = readback(&gpu);
        assert!(pre_undo[256 * 512 + 256][2] > 200, "pre-undo canvas must be blue");

        // Undo blue stroke: all visible tiles become dirty!
        let ev_undo = apply_op(&mut world, author, device, 522, Edit::SetStrokeVisible { stroke: blue_id, visible: false });
        let dirty: Vec<_> = renderer.apply_accepted(&ev_undo).unwrap().into_iter().collect();
        mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty));

        // Drive until all background static tiles finish; while incomplete (with 1 upload/frame across >=4 tiles),
        // the undo barrier MUST hold the exact pre-undo image with ZERO partial-tile tears, then swap all tiles atomically!
        let mut saw_held = false;
        let mut swapped = false;
        for _ in 0..40 {
            gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            let px = readback(&gpu);
            if gpu.held_undo_frames() > 0 {
                saw_held = true;
                assert!(gpu.held_undo_frames() <= MAX_HELD_UNDO_FRAMES);
                assert_eq!(px, pre_undo, "held undo frame must keep exact pre-undo presentation without partial tile tears");
            } else if !gpu.stats.is_refining {
                // Atomic swap landed: ALL 4 quadrants must now be pure red!
                for (qx, qy) in [(64, 64), (448, 64), (64, 448), (448, 448)] {
                    let q = px[qy * 512 + qx];
                    assert!(q[0] > 200 && q[2] < 50, "post-undo quadrant ({qx},{qy}) not atomically swapped: {q:?}");
                }
                swapped = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(saw_held, "multi-tile undo with bounded uploads must hold pre-undo frames");
        assert!(swapped, "atomic undo swap must complete once dirty visible tiles finish");

        // Verify the hard 15-frame timeout cap on a 25-tile viewport (`1024x1024` with `max_uploads_per_frame = 1`).
        let big_view = Viewport { camera: coordinates::home(canvas), width: 1024, height: 1024 };
        for _ in 0..150 {
            gpu.present_interactive(&mut mgr, &big_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!gpu.stats.is_refining);
        let ev_redo = apply_op(&mut world, author, device, 523, Edit::SetStrokeVisible { stroke: blue_id, visible: true });
        let dirty_redo: Vec<_> = renderer.apply_accepted(&ev_redo).unwrap().into_iter().collect();
        mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty_redo));
        for frame_idx in 1..=16 {
            gpu.present_interactive(&mut mgr, &big_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            if frame_idx <= MAX_HELD_UNDO_FRAMES {
                assert_eq!(gpu.held_undo_frames(), frame_idx, "expected undo barrier to hold on frame {frame_idx}");
            } else {
                assert_eq!(gpu.held_undo_frames(), 0, "undo barrier MUST release at frame 16 after 15-frame timeout");
            }
        }
        assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    }
}
