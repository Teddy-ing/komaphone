//! `WorldGpu` initialization, lazy paged-atlas growth, staging-ring tile uploads,
//! and multi-layer 16-mode GPU compositing pass orchestration.

use eframe::{egui_wgpu::RenderState, wgpu};
use photocraft_engine::scene::shared::LAYER_COUNT;
use photocraft_engine::world_tiles::TileBudget;
use std::collections::{BTreeMap, BTreeSet};

use super::atlas::{
    AllocOutcome, AtlasConfig, AtlasTileUpload, PerLayerTileAtlas, SlotAllocRequest, grow_tile_atlas_texture, initialize_tile_atlas_texture,
    write_tile_to_atlas,
};
use super::brush_shader::GpuBrushCapabilities;
use super::compositor_shader::{
    CompositorPipelines, CompositorTargets, LayerBlendPassParams, LayerOverlayInput, LayerStackSpec, MipDyadicDispatch, OverlayPassParams, TilePassParams,
    choose_accum_format,
};
use super::geometry::{STAGING_TILE_BYTES, TileQuadBatch};
use super::{GpuBrushRuntime, MAX_FALLBACK_COLD_PROBES_PER_FRAME, PendingUpload, Result, Stats, WorldGpu};
use photocraft_engine::world_tiles::WorldTileManager;

impl WorldGpu {
    pub fn new(rs: &RenderState, health: photocraft_gpu::DeviceHealth) -> Result<Self> {
        let info = rs.adapter.get_info();
        let max_layers = rs.device.limits().max_texture_array_layers;
        let budget = if info.device_type == wgpu::DeviceType::Cpu || max_layers < 256 { TileBudget::conservative() } else { TileBudget::desktop() };
        Self::new_with_budget(rs, health, budget)
    }

    pub fn new_with_budget(rs: &RenderState, health: photocraft_gpu::DeviceHealth, budget: TileBudget) -> Result<Self> {
        if let Some(fault) = health.fault() {
            return Err(fault.to_string());
        }
        let info = rs.adapter.get_info();
        let limits = rs.device.limits();
        let conservative = info.device_type == wgpu::DeviceType::Cpu || limits.max_texture_array_layers < 256 || budget.gpu_layers <= 256;
        let mut atlas_cfg = AtlasConfig::for_limits(conservative, limits.max_texture_dimension_2d, limits.max_texture_array_layers);
        atlas_cfg.reserved_fallback_slots = budget.reserved_fallback_slots.min(atlas_cfg.reserved_fallback_slots);
        atlas_cfg.reserved_dynamic_slots = budget.reserved_dynamic_slots.min(atlas_cfg.reserved_dynamic_slots);

        let device = &rs.device;
        let queue = &rs.queue;
        let (tile_array, array_view) = initialize_tile_atlas_texture(device, queue, atlas_cfg.layout, atlas_cfg.initial_pages, "world layer tile atlas");
        let initial_accum_fmt = choose_accum_format(&rs.adapter, conservative, [1024, 1024]);
        let pipelines = CompositorPipelines::new(device, initial_accum_fmt);
        let tile_bind = pipelines.create_tile_array_bind_group(device, &array_view);
        let tile_load_bind = pipelines.create_tile_array_load_bind_group(device, &array_view);
        let brush_caps = GpuBrushCapabilities::detect(device, &info);
        let brush_gpu = brush_caps.supported.then(|| GpuBrushRuntime::new(device, conservative));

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
            conservative,
            tile_array,
            tile_array_view: array_view,
            tile_bind,
            tile_load_bind,
            pipelines,
            brush_gpu,
            staging_ring,
            staging_slots,
            pad_scratch: vec![0u8; STAGING_TILE_BYTES],
            atlas: PerLayerTileAtlas::new(atlas_cfg, 0),
            layer_quads: std::array::from_fn(|_| TileQuadBatch::default()),
            targets: None,
            last_active_is_b: false,
            last_scope_gen: 0,
            last_canvas_scope: None,
            last_lod: None,
            last_zoom_sample: None,
            rapid_zoom_prefetch_frames: 0,
            last_presented_view: None,
            last_density_bits: 0,
            last_patch_assets_gen: 0,
            last_rendered_clean_static: false,
            last_stack: None,
            last_static_baked_total: 0,
            pending_overview_uploads: false,
            fallback_cold_probes_remaining: MAX_FALLBACK_COLD_PROBES_PER_FRAME,
            #[cfg(test)]
            fallback_spatial_queries: 0,
            held_review_frames: 0,
            review_hold_started: None,
            initial_hold_started: None,
            has_presented_canvas: false,
            holding_cold_open: false,
            scope_transition_hold_armed: false,
            #[cfg(test)]
            last_frame_queue_submits: 0,
            last_layer_edit_seqs: [0; LAYER_COUNT],
            last_world_rev: 0,
            last_visible_objects: 0,
            last_total_objects: 0,
            live_blend_handoff: BTreeMap::new(),
            pinned_overview_tiles: BTreeSet::new(),
            frame_counter: 0,
            mip_syntheses_total: 0,
            stats: Stats::default(),
        })
    }

    /// Allocate or reuse an atlas slot, triggering lazy GPU page growth (`4->8->12` desktop /
    /// `2->4` conservative) via `copy_texture_to_texture` + one-time transparent clear when
    /// current pages fill before `max_pages`.
    pub(super) fn allocate_slot(&mut self, req: SlotAllocRequest) -> Result<Option<u32>> {
        match self.atlas.allocate(req, true) {
            AllocOutcome::Ready(slot) => Ok(Some(slot)),
            AllocOutcome::NeedsGrow { target_pages } => {
                let old_pages = self.atlas.current_pages();
                let (new_tex, new_view) =
                    grow_tile_atlas_texture(&self.rs.device, &self.rs.queue, &self.tile_array, self.atlas.layout(), old_pages, target_pages)?;
                self.tile_array = new_tex;
                self.tile_bind = self.pipelines.create_tile_array_bind_group(&self.rs.device, &new_view);
                self.tile_load_bind = self.pipelines.create_tile_array_load_bind_group(&self.rs.device, &new_view);
                self.tile_array_view = new_view;
                self.atlas.commit_growth(target_pages)?;
                match self.atlas.allocate(req, false) {
                    AllocOutcome::Ready(slot) => Ok(Some(slot)),
                    AllocOutcome::NeedsGrow { .. } | AllocOutcome::Full => Ok(None),
                }
            }
            AllocOutcome::Full => Ok(None),
        }
    }

    pub(super) fn ensure_targets(&mut self, size: [u32; 2]) -> Result<()> {
        let resized = match self.targets.as_mut() {
            Some(targets) => targets.ensure_viewport(&self.rs, size, self.conservative)?,
            None => {
                self.targets = Some(CompositorTargets::new(&self.rs, size, self.conservative)?);
                true
            }
        };
        if resized {
            self.last_presented_view = None;
            self.last_density_bits = 0;
            self.last_patch_assets_gen = 0;
            self.last_rendered_clean_static = false;
            self.held_review_frames = 0;
            self.review_hold_started = None;
            self.last_active_is_b = false;
        }
        if let Some(targets) = self.targets.as_ref() {
            self.pipelines.ensure_accum_format(&self.rs.device, targets.accum_format);
        }
        Ok(())
    }

    /// Encode a batch of `<= self.staging_slots` tile uploads directly into `encoder` so tile
    /// uploads, mip synthesis, and layer compositing share a single `queue.submit()` (`GPU-05`).
    pub(super) fn encode_tile_uploads_into(&mut self, encoder: &mut wgpu::CommandEncoder, uploads: &[PendingUpload]) -> Result<()> {
        if uploads.is_empty() {
            return Ok(());
        }
        if uploads.len() > self.staging_slots {
            return Err("Tile upload batch exceeds staging ring capacity".into());
        }
        let layout = self.atlas.layout();
        for (slot_idx, item) in uploads.iter().enumerate() {
            let offset = (slot_idx * STAGING_TILE_BYTES) as u64;
            write_tile_to_atlas(
                encoder,
                &self.rs.queue,
                AtlasTileUpload {
                    staging_ring: &self.staging_ring,
                    staging_offset: offset,
                    pad_scratch: &mut self.pad_scratch,
                    tile_rgba8: &item.rgba8,
                    atlas_texture: &self.tile_array,
                    addr: layout.slot_address(item.slot),
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn upload_pending_tiles(&mut self, uploads: &[PendingUpload]) -> Result<()> {
        if uploads.is_empty() {
            return Ok(());
        }
        for chunk in uploads.chunks(self.staging_slots.max(1)) {
            let mut encoder = self.rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("world layer tile upload") });
            self.encode_tile_uploads_into(&mut encoder, chunk)?;
            self.rs.queue.submit([encoder.finish()]);
            #[cfg(test)]
            {
                self.last_frame_queue_submits = self.last_frame_queue_submits.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Encode queued GPU static tile bakes (`TRL-09-B`) and GPU live brush stamps/composites
    /// (`PERF-09B`) into the frame's shared `CommandEncoder` (after inline static uploads, before
    /// `TRL-09-A` dyadic mip synthesis and layer compositing).
    pub(super) fn encode_gpu_brush_passes_into(&mut self, encoder: &mut wgpu::CommandEncoder, mgr: Option<&mut WorldTileManager>) -> Result<()> {
        let Some(rt) = self.brush_gpu.as_mut() else {
            return Ok(());
        };
        if !rt.enabled || (!rt.baker.has_queued() && !rt.live.has_queued()) {
            return Ok(());
        }
        let layout = self.atlas.layout();
        let assets = rt.assets.get_or_insert_with(|| super::brush_assets::GpuBrushAssetPool::new(&self.rs.device, self.conservative));
        if rt.baker.has_queued()
            && let Some(mgr) = mgr
        {
            rt.baker.encode_queued_into(&self.rs.device, encoder, &rt.pipelines, assets, layout, &self.tile_array, mgr)?;
        }
        if rt.live.has_queued() {
            let scratch = rt.baker.ensure_scratch(&self.rs.device);
            rt.live.encode_queued_into(&self.rs.device, encoder, &rt.pipelines, assets, scratch, layout, &self.tile_array, &self.tile_array_view)?;
        }
        Ok(())
    }

    /// Execute any inline tile uploads (`<= staging_slots`), queued GPU brush compute passes
    /// (`TRL-09-B` + `PERF-09B`), queued `TRL-09-A` dyadic mip dispatches, and all visible layer
    /// compositing passes over opaque white paper in a single command encoder submission (`GPU-05`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_layer_stack(
        &mut self,
        mut mgr: Option<&mut WorldTileManager>,
        size: [u32; 2],
        stack: &LayerStackSpec,
        layer_has_overlap: &[bool; LAYER_COUNT],
        overlay: Option<LayerOverlayInput<'_>>,
        inline_uploads: &[PendingUpload],
        mip_dispatches: &[MipDyadicDispatch],
    ) -> Result<(egui::TextureId, usize)> {
        self.ensure_targets(size)?;

        // Check upfront whether any visible layer needs isolated `layer_scratch` + ping-pong `accum_b`.
        let mut any_needs_blend_surfaces = false;
        for (layer_id, spec) in stack.visible_layers_bottom_to_top() {
            let idx = usize::from(layer_id);
            let has_quads = self.layer_quads.get(idx).is_some_and(|q| !q.is_empty());
            let layer_ov = overlay.filter(|o| o.layer == layer_id);
            if !has_quads && layer_ov.is_none() {
                continue;
            }
            let op = spec.clamped_opacity();
            let has_overlap = layer_has_overlap.get(idx).copied().unwrap_or(false);
            if !spec.blend_mode.is_normal() || has_overlap || layer_ov.is_some_and(|ov| ov.effective_preserve_alpha(spec) || op < 1.0 - 1e-6) {
                any_needs_blend_surfaces = true;
                break;
            }
        }
        {
            let targets = self.targets.as_mut().ok_or("Missing GPU compositor targets")?;
            if any_needs_blend_surfaces {
                targets.ensure_blend_surfaces(&self.rs);
            }
            if !mip_dispatches.is_empty() {
                let _ = targets.ensure_mip_scratch(&self.rs.device, &self.rs.queue, self.conservative);
            }
        }

        let mut encoder = self.rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("world layer composite pass") });

        // 0. Encode inline tile uploads (`<= staging_slots`) before GPU brush / mip / composite
        //    passes so the entire frame executes in a single `queue.submit()` (`GPU-05`).
        if !inline_uploads.is_empty() {
            self.encode_tile_uploads_into(&mut encoder, inline_uploads)?;
        }

        // 0.5. Encode queued GPU static tile bakes (`TRL-09-B`) and GPU live brush stamps (`PERF-09B`)
        //      directly into `self.tile_array` before `TRL-09-A` mips and compositing read them.
        if let Err(err) = self.encode_gpu_brush_passes_into(&mut encoder, mgr.as_deref_mut()) {
            if let Some(rt) = self.brush_gpu.as_mut() {
                rt.baker.abort_unsubmitted_readbacks(mgr);
            }
            return Err(err);
        }

        let encode_post_brush = (|| -> Result<(bool, usize)> {
            let targets = self.targets.as_ref().ok_or("Missing GPU compositor targets")?;

            // 1. Run TRL-09-A dyadic mip synthesis into `mip_scratch` -> copy to `tile_array`.
            if !mip_dispatches.is_empty()
                && let Some(mip_scratch) = targets.mip_scratch.as_ref()
            {
                self.pipelines.encode_mip_dyadic_batch(&self.rs.device, &mut encoder, &self.tile_load_bind, mip_scratch, &self.tile_array, mip_dispatches)?;
            }

            // 2. Composite visible layers bottom-to-top onto opaque white paper.
            let mut cleared_accum_a = false;
            let mut active_is_b = false;
            let mut layer_passes = 0usize;

            for (layer_id, spec) in stack.visible_layers_bottom_to_top() {
                let idx = usize::from(layer_id);
                let Some(quads) = self.layer_quads.get(idx) else {
                    continue;
                };
                let layer_ov = overlay.filter(|o| o.layer == layer_id);
                if quads.is_empty() && layer_ov.is_none() {
                    continue;
                }
                let op = spec.clamped_opacity();
                let has_overlap = layer_has_overlap.get(idx).copied().unwrap_or(false);
                let needs_scratch =
                    !spec.blend_mode.is_normal() || has_overlap || layer_ov.is_some_and(|ov| ov.effective_preserve_alpha(spec) || op < 1.0 - 1e-6);

                if !needs_scratch {
                    let target_view = if active_is_b { &targets.accum_b.as_ref().ok_or("Missing GPU accum_b target")?.view } else { &targets.accum_a.view };
                    let clear_color = if !cleared_accum_a {
                        cleared_accum_a = true;
                        Some(wgpu::Color::WHITE)
                    } else {
                        None
                    };
                    if !quads.is_empty() || clear_color.is_some() {
                        self.pipelines.encode_tile_pass(
                            &self.rs.device,
                            &mut encoder,
                            TilePassParams {
                                tile_bind: &self.tile_bind,
                                target_view,
                                clear_color,
                                vertices: &quads.vertices,
                                indices: &quads.indices,
                                index_count: quads.index_count(),
                                opacity: op,
                                replace: false,
                            },
                        )?;
                        if !quads.is_empty() {
                            layer_passes += 1;
                        }
                    }
                    if let Some(ov) = layer_ov {
                        self.pipelines.encode_overlay_pass(
                            &self.rs.device,
                            &self.rs.queue,
                            &mut encoder,
                            OverlayPassParams { target_view, overlay: &ov, surface_size: size, opacity: 1.0, preserve_alpha: false, target_is_scratch: false },
                        )?;
                        layer_passes += 1;
                    }
                } else {
                    if !cleared_accum_a {
                        cleared_accum_a = true;
                        self.pipelines.encode_tile_pass(
                            &self.rs.device,
                            &mut encoder,
                            TilePassParams {
                                tile_bind: &self.tile_bind,
                                target_view: &targets.accum_a.view,
                                clear_color: Some(wgpu::Color::WHITE),
                                vertices: &[],
                                indices: &[],
                                index_count: 0,
                                opacity: 1.0,
                                replace: false,
                            },
                        )?;
                    }
                    let scratch_view = &targets.layer_scratch.as_ref().ok_or("Missing GPU layer_scratch target")?.view;
                    let accum_b_view = &targets.accum_b.as_ref().ok_or("Missing GPU accum_b target")?.view;
                    self.pipelines.encode_tile_pass(
                        &self.rs.device,
                        &mut encoder,
                        TilePassParams {
                            tile_bind: &self.tile_bind,
                            target_view: scratch_view,
                            clear_color: Some(wgpu::Color::TRANSPARENT),
                            vertices: &quads.vertices,
                            indices: &quads.indices,
                            index_count: quads.index_count(),
                            opacity: 1.0,
                            replace: true,
                        },
                    )?;
                    if let Some(ov) = layer_ov {
                        self.pipelines.encode_overlay_pass(
                            &self.rs.device,
                            &self.rs.queue,
                            &mut encoder,
                            OverlayPassParams {
                                target_view: scratch_view,
                                overlay: &ov,
                                surface_size: size,
                                opacity: 1.0,
                                preserve_alpha: ov.effective_preserve_alpha(spec),
                                target_is_scratch: true,
                            },
                        )?;
                    }
                    let (src_view, dst_view) = if active_is_b { (accum_b_view, &targets.accum_a.view) } else { (&targets.accum_a.view, accum_b_view) };
                    self.pipelines.encode_layer_blend_pass(
                        &self.rs.device,
                        &mut encoder,
                        LayerBlendPassParams {
                            accum_src_view: src_view,
                            layer_scratch_view: scratch_view,
                            accum_dst_view: dst_view,
                            mode: spec.blend_mode,
                            opacity: op,
                        },
                    )?;
                    active_is_b = !active_is_b;
                    layer_passes += 1;
                }
            }

            if !cleared_accum_a {
                self.pipelines.encode_tile_pass(
                    &self.rs.device,
                    &mut encoder,
                    TilePassParams {
                        tile_bind: &self.tile_bind,
                        target_view: &targets.accum_a.view,
                        clear_color: Some(wgpu::Color::WHITE),
                        vertices: &[],
                        indices: &[],
                        index_count: 0,
                        opacity: 1.0,
                        replace: false,
                    },
                )?;
            }

            if let Some(out) = targets.output.as_ref() {
                let final_accum = if active_is_b { &targets.accum_b.as_ref().ok_or("Missing GPU accum_b target")?.view } else { &targets.accum_a.view };
                self.pipelines.encode_output_pass(&self.rs.device, &mut encoder, final_accum, &out.view);
            }

            Ok((active_is_b, layer_passes))
        })();

        let (active_is_b, layer_passes) = match encode_post_brush {
            Ok(v) => v,
            Err(err) => {
                if let Some(rt) = self.brush_gpu.as_mut() {
                    rt.baker.abort_unsubmitted_readbacks(mgr);
                }
                return Err(err);
            }
        };

        self.rs.queue.submit([encoder.finish()]);
        if let Some(rt) = self.brush_gpu.as_mut() {
            rt.baker.arm_submitted_readbacks();
        }
        #[cfg(test)]
        {
            self.last_frame_queue_submits = self.last_frame_queue_submits.saturating_add(1);
        }
        self.last_active_is_b = active_is_b;
        let targets = self.targets.as_ref().ok_or("Missing GPU compositor targets")?;
        let id = targets.present_texture_id(active_is_b).ok_or("Missing GPU present texture ID")?;
        Ok((id, layer_passes))
    }

    #[cfg(test)]
    pub(super) fn present_surface(&self) -> Option<([u32; 2], &wgpu::Texture)> {
        let targets = self.targets.as_ref()?;
        let tex = targets.present_texture(self.last_active_is_b)?;
        Some((targets.size, tex))
    }
}
