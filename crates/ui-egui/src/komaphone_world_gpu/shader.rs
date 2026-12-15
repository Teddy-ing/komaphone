use super::geometry::{ALIGNED_ROW_BYTES, STAGING_TILE_BYTES, TileAtlas, TileQuadBatch, pad_tile_rows};
use super::{FORMAT, OutputSurface, PendingUpload, Result, Stats, Targets, WorldGpu};
use eframe::{egui_wgpu::RenderState, wgpu};
use photocraft_engine::scene::spatial::TILE_PHYSICAL;
use photocraft_engine::world_tiles::TileBudget;
use std::collections::{BTreeMap, BTreeSet};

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
            last_layers_vis_gen: 0,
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
            undo_barrier_started_at: None,
            #[cfg(test)]
            undo_hold_elapsed_override: None,
            held_undo_frames: 0,
            live_blend_handoff: BTreeMap::new(),
            pinned_overview_tiles: BTreeSet::new(),
            frame_counter: 0,
            stats: Stats::default(),
        })
    }
    pub(super) fn ensure_output(&mut self, size: [u32; 2]) -> Result<egui::TextureId> {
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

    pub(super) fn upload_pending_tiles(&mut self, uploads: &[PendingUpload]) -> Result<()> {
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

    pub(super) fn render_quads(&mut self, size: [u32; 2]) -> Result<egui::TextureId> {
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
    pub(super) fn submit_uploads_and_quads(&mut self, size: [u32; 2], uploads: &[PendingUpload]) -> Result<egui::TextureId> {
        self.upload_pending_tiles(uploads)?;
        self.render_quads(size)
    }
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
