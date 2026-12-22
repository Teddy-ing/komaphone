//! WebGPU-clean multi-layer compositor shaders, offscreen targets, and dyadic mip
//! downsampling pipeline for Shared Canvas Run 1 (`TRL-07` + `TRL-09-A`).
//!
//! All WGSL is strictly WebGPU-clean (no `3.40282347e38` literals, no storage
//! textures, non-filterable `textureLoad` for `Rgba16Float` / mip reads).

use std::sync::Arc;

use eframe::{egui_wgpu::RenderState, wgpu};
use photocraft_engine::scene::shared::{LAYER_COUNT, LayerBlendMode, WorldState};
use photocraft_engine::scene::spatial::TILE_PHYSICAL;

use super::Result;
use super::atlas::SlotAddress;

/// Above `2048×2048` (`4_194_304` px) or on conservative/Safe-GPU adapters, fall back to
/// `Rgba8Unorm` zero-copy ping-pong accumulators instead of `Rgba16Float`.
pub(crate) const MAX_FP16_ACCUM_PIXELS: u64 = 4_194_304;

/// Reusable dyadic mip scratch texture grid: `4×4` (`1040×1040`) desktop, `2×2` (`520×520`) conservative.
pub(crate) const MIP_SCRATCH_GRID_DESKTOP: u32 = 4;
pub(crate) const MIP_SCRATCH_GRID_CONSERVATIVE: u32 = 2;

/// Hardware Porter-Duff `SRC_ATOP` blend state for `preserve_alpha` / `lock_alpha` overlays:
/// `out.rgb = src.rgb * dst.a + dst.rgb * (1 - src.a)`, `out.a = dst.a`.
pub(crate) const SOURCE_ATOP_BLENDING: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::DstAlpha,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::Zero, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
};

/// Per-layer compositing descriptor for GPU layer stacking.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LayerSpec {
    pub visible: bool,
    pub opacity: f32,
    pub blend_mode: LayerBlendMode,
    pub lock_alpha: bool,
}

impl Default for LayerSpec {
    fn default() -> Self {
        Self { visible: true, opacity: 1.0, blend_mode: LayerBlendMode::Normal, lock_alpha: false }
    }
}

impl LayerSpec {
    #[inline]
    pub fn clamped_opacity(self) -> f32 {
        if self.opacity.is_finite() { self.opacity.clamp(0.0, 1.0) } else { 0.0 }
    }

    #[inline]
    pub fn is_effectively_visible(self) -> bool {
        self.visible && self.clamped_opacity() > 0.0
    }
}

/// Compact (`<= 256 B`, `HIC-10`) layer-stack snapshot passed to the GPU compositor each frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LayerStackSpec {
    /// Bottom-to-top layer IDs (`0..LAYER_COUNT`).
    pub order: [u8; LAYER_COUNT],
    /// Per-layer compositing settings indexed by `layer_id`.
    pub layers: [LayerSpec; LAYER_COUNT],
}

impl Default for LayerStackSpec {
    fn default() -> Self {
        let mut order = [0u8; LAYER_COUNT];
        for (idx, slot) in order.iter_mut().enumerate() {
            *slot = idx as u8;
        }
        Self { order, layers: [LayerSpec::default(); LAYER_COUNT] }
    }
}

impl LayerStackSpec {
    /// Build a live layer-stack snapshot from `world`, local `hidden_layers`, and optional
    /// un-committed UI drag/debounce overrides (`layer_opacity_drag` / `pending_layer_opacity` /
    /// `pending_layer_order`) for 0 ms GPU live scrubbing and reordering.
    pub fn from_world(world: &WorldState, hidden_layers: u8, opacity_override: Option<(u8, f32)>, order_override: Option<[u8; LAYER_COUNT]>) -> Self {
        let order = order_override.unwrap_or(world.layer_order);
        let mut layers = [LayerSpec::default(); LAYER_COUNT];
        for (idx, slot) in layers.iter_mut().enumerate() {
            let bit = 1u8.checked_shl(idx as u32).unwrap_or(0);
            let visible = (hidden_layers & bit) == 0;
            let wl = world.layers.get(idx);
            let base_opacity = wl.map_or(1.0, |l| l.opacity);
            let opacity = opacity_override.filter(|&(ol, _)| usize::from(ol) == idx).map_or(base_opacity, |(_, v)| v);
            let blend_mode = wl.map_or(LayerBlendMode::Normal, |l| l.blend_mode);
            let lock_alpha = wl.is_some_and(|l| l.lock_alpha);
            *slot = LayerSpec { visible, opacity, blend_mode, lock_alpha };
        }
        Self { order, layers }
    }

    /// Bitmask where bit `layer_id` is `1` when that layer is hidden or has zero opacity.
    pub fn hidden_mask(&self) -> u8 {
        let mut mask = 0u8;
        for (idx, spec) in self.layers.iter().enumerate() {
            if !spec.is_effectively_visible()
                && let Some(bit) = 1u8.checked_shl(idx as u32)
            {
                mask |= bit;
            }
        }
        mask
    }

    /// Bitmask where bit `layer_id` is `1` when that layer is visible and has `opacity > 0`.
    pub fn visible_mask(&self) -> u8 {
        !self.hidden_mask()
    }

    /// Iterate visible layers in bottom-to-top stacking order without duplicating invalid IDs.
    pub fn visible_layers_bottom_to_top(&self) -> impl Iterator<Item = (u8, LayerSpec)> + '_ {
        let mut seen = 0u8;
        self.order.into_iter().filter_map(move |layer_id| {
            let idx = usize::from(layer_id);
            let spec = *self.layers.get(idx)?;
            let bit = 1u8.checked_shl(u32::from(layer_id))?;
            if (seen & bit) != 0 {
                return None;
            }
            seen |= bit;
            spec.is_effectively_visible().then_some((layer_id, spec))
        })
    }
}

/// Screen-space premultiplied RGBA8 overlay (e.g. `LineDraft` / `ShapeDraft`) composited at
/// its target layer's exact z-index, honoring `preserve_alpha || layer.lock_alpha`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LayerOverlayInput<'a> {
    pub layer: u8,
    /// Destination rectangle `[x0, y0, x1, y1]` in physical surface pixels.
    pub screen_rect: [f32; 4],
    pub pixel_w: u32,
    pub pixel_h: u32,
    /// Tightly packed `pixel_w * pixel_h * 4` premultiplied RGBA8 bytes.
    pub premul_rgba: &'a [u8],
    pub preserve_alpha: bool,
}

impl LayerOverlayInput<'_> {
    #[inline]
    pub fn effective_preserve_alpha(&self, layer_spec: LayerSpec) -> bool {
        self.preserve_alpha || layer_spec.lock_alpha
    }
}

/// Owned premultiplied RGBA8 screen-space overlay produced by `LineDraft` / `ShapeDraft` preview
/// caches and passed into `WorldGpu` or `CpuTilePresenter` without copying pixel data.
#[derive(Clone, Debug)]
pub(crate) struct OwnedLayerOverlay {
    pub layer: u8,
    /// Destination rectangle `[x0, y0, x1, y1]` in physical surface pixels.
    pub screen_rect: [f32; 4],
    pub pixel_w: u32,
    pub pixel_h: u32,
    /// Tightly packed `pixel_w * pixel_h * 4` premultiplied RGBA8 bytes.
    pub premul_rgba: Arc<Vec<u8>>,
    pub preserve_alpha: bool,
}

impl OwnedLayerOverlay {
    pub fn as_input(&self) -> LayerOverlayInput<'_> {
        LayerOverlayInput {
            layer: self.layer,
            screen_rect: self.screen_rect,
            pixel_w: self.pixel_w,
            pixel_h: self.pixel_h,
            premul_rgba: self.premul_rgba.as_slice(),
            preserve_alpha: self.preserve_alpha,
        }
    }
}

/// Map a shared-canvas [`LayerBlendMode`] (`0..=15`) to [`photocraft_color::BlendMode`].
#[inline]
pub(crate) const fn to_color_blend_mode(mode: LayerBlendMode) -> photocraft_color::BlendMode {
    match mode {
        LayerBlendMode::Normal => photocraft_color::BlendMode::Normal,
        LayerBlendMode::Darken => photocraft_color::BlendMode::Darken,
        LayerBlendMode::Multiply => photocraft_color::BlendMode::Multiply,
        LayerBlendMode::ColorBurn => photocraft_color::BlendMode::ColorBurn,
        LayerBlendMode::Lighten => photocraft_color::BlendMode::Lighten,
        LayerBlendMode::Screen => photocraft_color::BlendMode::Screen,
        LayerBlendMode::ColorDodge => photocraft_color::BlendMode::ColorDodge,
        LayerBlendMode::Overlay => photocraft_color::BlendMode::Overlay,
        LayerBlendMode::SoftLight => photocraft_color::BlendMode::SoftLight,
        LayerBlendMode::HardLight => photocraft_color::BlendMode::HardLight,
        LayerBlendMode::Difference => photocraft_color::BlendMode::Difference,
        LayerBlendMode::Exclusion => photocraft_color::BlendMode::Exclusion,
        LayerBlendMode::Hue => photocraft_color::BlendMode::Hue,
        LayerBlendMode::Saturation => photocraft_color::BlendMode::Saturation,
        LayerBlendMode::Color => photocraft_color::BlendMode::Color,
        LayerBlendMode::Luminosity => photocraft_color::BlendMode::Luminosity,
    }
}

/// Select `Rgba16Float` when supported for `RENDER_ATTACHMENT | TEXTURE_BINDING`, not on a
/// conservative/Safe-GPU adapter, and `w * h <= 4_194_304`; otherwise `Rgba8Unorm`.
pub(crate) fn choose_accum_format(adapter: &wgpu::Adapter, conservative: bool, size: [u32; 2]) -> wgpu::TextureFormat {
    if conservative {
        return wgpu::TextureFormat::Rgba8Unorm;
    }
    let pixels = u64::from(size[0]).saturating_mul(u64::from(size[1]));
    if pixels == 0 || pixels > MAX_FP16_ACCUM_PIXELS {
        return wgpu::TextureFormat::Rgba8Unorm;
    }
    let features = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba16Float);
    let required = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
    if features.allowed_usages.contains(required) { wgpu::TextureFormat::Rgba16Float } else { wgpu::TextureFormat::Rgba8Unorm }
}

/// Owned 2D GPU texture, view, and optional registered `egui::TextureId`.
pub(crate) struct SurfaceSlot {
    pub _texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub egui_id: Option<egui::TextureId>,
}

/// Reusable `Rgba8Unorm` render target for batched `260×260` dyadic mip synthesis.
pub(crate) struct MipScratch {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub grid: u32,
    pub capacity: usize,
}

impl MipScratch {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, conservative: bool) -> Self {
        let grid = if conservative { MIP_SCRATCH_GRID_CONSERVATIVE } else { MIP_SCRATCH_GRID_DESKTOP };
        let side = grid * TILE_PHYSICAL;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("world mip dyadic scratch"),
            size: wgpu::Extent3d { width: side, height: side, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        // Clear once on creation to guard Intel Iris Xe DX12 uninitialized VRAM (#3552).
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("world mip scratch init clear") });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("world mip scratch clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        queue.submit([encoder.finish()]);
        Self { texture, view, grid, capacity: (grid * grid) as usize }
    }

    #[inline]
    pub const fn cell_origin(&self, index: usize) -> [u32; 2] {
        let i = index as u32;
        let col = i % self.grid;
        let row = i / self.grid;
        [col * TILE_PHYSICAL, row * TILE_PHYSICAL]
    }
}

/// Lazy offscreen compositor targets:
/// - `Rgba16Float` path: `accum_a`, lazy `accum_b` & `layer_scratch` in `Rgba16Float`, plus
///   `Rgba8Unorm` `output` registered with egui.
/// - `Rgba8Unorm` path: `accum_a` and lazy `accum_b` directly registered with egui for
///   zero-copy ping-pong presentation, plus lazy `layer_scratch`.
/// - Independent reusable `mip_scratch` (`1040×1040` desktop / `520×520` conservative).
pub(crate) struct CompositorTargets {
    pub size: [u32; 2],
    pub accum_format: wgpu::TextureFormat,
    pub accum_a: SurfaceSlot,
    pub accum_b: Option<SurfaceSlot>,
    pub layer_scratch: Option<SurfaceSlot>,
    pub output: Option<SurfaceSlot>,
    pub mip_scratch: Option<MipScratch>,
}

impl CompositorTargets {
    pub fn new(rs: &RenderState, size: [u32; 2], conservative: bool) -> Result<Self> {
        if size[0] == 0 || size[1] == 0 {
            return Err("Invalid zero-sized GPU compositor viewport".into());
        }
        let accum_format = choose_accum_format(&rs.adapter, conservative, size);
        let direct_present = accum_format == wgpu::TextureFormat::Rgba8Unorm;
        let accum_a = create_surface_slot(rs, size, accum_format, "world accum A", direct_present);
        let output = if direct_present { None } else { Some(create_surface_slot(rs, size, wgpu::TextureFormat::Rgba8Unorm, "world compositor output", true)) };
        Ok(Self { size, accum_format, accum_a, accum_b: None, layer_scratch: None, output, mip_scratch: None })
    }

    /// Resize viewport targets if dimensions or chosen accumulator format changed, freeing stale
    /// `egui::TextureId`s and preserving the viewport-independent `mip_scratch`.
    pub fn ensure_viewport(&mut self, rs: &RenderState, size: [u32; 2], conservative: bool) -> Result<bool> {
        if size[0] == 0 || size[1] == 0 {
            return Err("Invalid zero-sized GPU compositor viewport".into());
        }
        let desired_format = choose_accum_format(&rs.adapter, conservative, size);
        if self.size == size && self.accum_format == desired_format {
            return Ok(false);
        }
        let mip_scratch = self.mip_scratch.take();
        self.free_viewport_ids(rs);
        let mut fresh = Self::new(rs, size, conservative)?;
        fresh.mip_scratch = mip_scratch;
        *self = fresh;
        Ok(true)
    }

    /// Lazily allocate `layer_scratch` (needed for non-Normal blend modes or `preserve_alpha` overlays).
    /// Always uses `Rgba8Unorm` so `Rgba8Unorm` layer tiles and overlays arrive at `fs_blend_layer`
    /// bit-exact (`k / 255.0`) without `f16` RTZ rounding error on high-slope modes (`ColorDodge` / `ColorBurn`).
    pub fn ensure_layer_scratch(&mut self, rs: &RenderState) {
        if self.layer_scratch.is_none() {
            self.layer_scratch = Some(create_surface_slot(rs, self.size, wgpu::TextureFormat::Rgba8Unorm, "world layer scratch", false));
        }
    }

    /// Lazily allocate both `accum_b` and `layer_scratch` (needed for non-Normal blend passes).
    pub fn ensure_blend_surfaces(&mut self, rs: &RenderState) {
        self.ensure_layer_scratch(rs);
        if self.accum_b.is_none() {
            let direct_present = self.accum_format == wgpu::TextureFormat::Rgba8Unorm;
            self.accum_b = Some(create_surface_slot(rs, self.size, self.accum_format, "world accum B", direct_present));
        }
    }

    /// Lazily allocate the reusable `1040×1040` / `520×520` `mip_scratch` surface.
    pub fn ensure_mip_scratch(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, conservative: bool) -> &MipScratch {
        self.mip_scratch.get_or_insert_with(|| MipScratch::new(device, queue, conservative))
    }

    /// Presentable `egui::TextureId` for the final frame (`output` for FP16, `accum_a`/`accum_b` for RGBA8).
    pub fn present_texture_id(&self, active_is_b: bool) -> Option<egui::TextureId> {
        if let Some(out) = self.output.as_ref() {
            out.egui_id
        } else if active_is_b {
            self.accum_b.as_ref().and_then(|s| s.egui_id)
        } else {
            self.accum_a.egui_id
        }
    }

    /// Presentable `Rgba8Unorm` texture (for readback/testing and copy operations).
    #[cfg(test)]
    pub fn present_texture(&self, active_is_b: bool) -> Option<&wgpu::Texture> {
        if let Some(out) = self.output.as_ref() {
            Some(&out._texture)
        } else if active_is_b {
            self.accum_b.as_ref().map(|s| &s._texture)
        } else {
            Some(&self.accum_a._texture)
        }
    }

    /// Free all egui-registered textures cleanly before dropping or resizing.
    pub fn free_all(&mut self, rs: &RenderState) {
        self.free_viewport_ids(rs);
        self.mip_scratch = None;
    }

    fn free_viewport_ids(&mut self, rs: &RenderState) {
        let mut renderer = rs.renderer.write();
        for id in [
            self.accum_a.egui_id.take(),
            self.accum_b.as_mut().and_then(|s| s.egui_id.take()),
            self.layer_scratch.as_mut().and_then(|s| s.egui_id.take()),
            self.output.as_mut().and_then(|s| s.egui_id.take()),
        ]
        .into_iter()
        .flatten()
        {
            renderer.free_texture(&id);
        }
    }
}

fn create_surface_slot(rs: &RenderState, size: [u32; 2], format: wgpu::TextureFormat, label: &str, register_egui: bool) -> SurfaceSlot {
    let texture = rs.device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    let egui_id = if register_egui { Some(rs.renderer.write().register_native_texture(&rs.device, &view, wgpu::FilterMode::Nearest)) } else { None };
    SurfaceSlot { _texture: texture, view, egui_id }
}

/// Source descriptor for one quadrant (`c00`, `c10`, `c01`, `c11`) of a dyadic mip dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MipQuadrantInput {
    /// Known empty quadrant -> outputs transparent `[0, 0, 0, 0]`.
    Empty,
    /// Downsample `2×2` premul box filter from this child slot in the atlas.
    Child(SlotAddress),
    /// Preserve exact texels from the existing parent `seed` slot (untouched sibling or partial fallback).
    KeepSeed,
}

/// Parameters for [`CompositorPipelines::encode_tile_pass`].
pub(crate) struct TilePassParams<'a> {
    pub tile_bind: &'a wgpu::BindGroup,
    pub target_view: &'a wgpu::TextureView,
    pub clear_color: Option<wgpu::Color>,
    pub vertices: &'a [u8],
    pub indices: &'a [u8],
    pub index_count: u32,
    pub opacity: f32,
    pub replace: bool,
}

/// Parameters for [`CompositorPipelines::encode_overlay_pass`].
pub(crate) struct OverlayPassParams<'a> {
    pub target_view: &'a wgpu::TextureView,
    pub overlay: &'a LayerOverlayInput<'a>,
    pub surface_size: [u32; 2],
    pub opacity: f32,
    pub preserve_alpha: bool,
    pub target_is_scratch: bool,
}

/// Parameters for [`CompositorPipelines::encode_layer_blend_pass`].
pub(crate) struct LayerBlendPassParams<'a> {
    pub accum_src_view: &'a wgpu::TextureView,
    pub layer_scratch_view: &'a wgpu::TextureView,
    pub accum_dst_view: &'a wgpu::TextureView,
    pub mode: LayerBlendMode,
    pub opacity: f32,
}

/// One GPU dyadic `2:1` mip synthesis dispatch into `dst` of the paged atlas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MipDyadicDispatch {
    /// Target parent LOD (batches are split across ascending LOD levels to guarantee copy barriers).
    pub lod: u8,
    /// Quadrant inputs in `[c00, c10, c01, c11]` order.
    pub quadrants: [MipQuadrantInput; 4],
    /// Existing parent atlas slot read when any quadrant uses [`MipQuadrantInput::KeepSeed`].
    pub seed: Option<SlotAddress>,
    /// Destination slot in the paged atlas.
    pub dst: SlotAddress,
}

/// Complete set of WebGPU-clean compositor and dyadic mip pipelines.
pub(crate) struct CompositorPipelines {
    accum_format: wgpu::TextureFormat,
    uniform_align: u32,
    tile_sampler: wgpu::Sampler,
    overlay_sampler: wgpu::Sampler,
    tile_array_layout: wgpu::BindGroupLayout,
    tile_array_load_layout: wgpu::BindGroupLayout,
    opacity_layout: wgpu::BindGroupLayout,
    overlay_layout: wgpu::BindGroupLayout,
    layer_blend_layout: wgpu::BindGroupLayout,
    encode_output_layout: wgpu::BindGroupLayout,
    mip_params_layout: wgpu::BindGroupLayout,
    tile_shader: wgpu::ShaderModule,
    overlay_shader: wgpu::ShaderModule,
    blend_shader: wgpu::ShaderModule,
    pub tile_normal_pipeline: wgpu::RenderPipeline,
    pub tile_replace_pipeline: wgpu::RenderPipeline,
    pub overlay_premul_pipeline: wgpu::RenderPipeline,
    pub overlay_scratch_premul_pipeline: wgpu::RenderPipeline,
    pub overlay_atop_pipeline: wgpu::RenderPipeline,
    pub layer_blend_pipeline: wgpu::RenderPipeline,
    pub encode_output_pipeline: wgpu::RenderPipeline,
    pub mip_dyadic_pipeline: wgpu::RenderPipeline,
}

impl CompositorPipelines {
    pub fn new(device: &wgpu::Device, accum_format: wgpu::TextureFormat) -> Self {
        let uniform_align = device.limits().min_uniform_buffer_offset_alignment.max(256);
        let tile_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("world compositor tile linear"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let overlay_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("world compositor overlay linear"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let tile_array_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world compositor tile array layout"),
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
        let tile_array_load_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world compositor tile load layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let opacity_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world compositor opacity layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                count: None,
            }],
        });
        let overlay_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world compositor overlay layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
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
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let layer_blend_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world compositor layer blend layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let encode_output_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world compositor encode output layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let mip_params_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world mip dyadic params layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: true, min_binding_size: None },
                count: None,
            }],
        });

        let tile_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("world compositor tile shader"),
            source: wgpu::ShaderSource::Wgsl(TILE_PASS_WGSL.into()),
        });
        let overlay_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("world compositor overlay shader"),
            source: wgpu::ShaderSource::Wgsl(OVERLAY_PASS_WGSL.into()),
        });
        let blend_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("world compositor layer blend shader"),
            source: wgpu::ShaderSource::Wgsl(LAYER_BLEND_WGSL.into()),
        });
        let encode_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("world compositor encode output shader"),
            source: wgpu::ShaderSource::Wgsl(ENCODE_OUTPUT_WGSL.into()),
        });
        let mip_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("world mip dyadic shader"),
            source: wgpu::ShaderSource::Wgsl(MIP_DYADIC_WGSL.into()),
        });

        let tile_normal_pipeline = build_tile_pipeline(
            device,
            &tile_array_layout,
            &opacity_layout,
            &tile_shader,
            accum_format,
            Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            "world tile normal pipeline",
        );
        let tile_replace_pipeline = build_tile_pipeline(
            device,
            &tile_array_layout,
            &opacity_layout,
            &tile_shader,
            wgpu::TextureFormat::Rgba8Unorm,
            None,
            "world tile replace pipeline",
        );
        let overlay_premul_pipeline = build_overlay_pipeline(
            device,
            &overlay_layout,
            &overlay_shader,
            accum_format,
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            "world overlay premul pipeline",
        );
        let overlay_scratch_premul_pipeline = build_overlay_pipeline(
            device,
            &overlay_layout,
            &overlay_shader,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            "world overlay scratch premul pipeline",
        );
        let overlay_atop_pipeline = build_overlay_pipeline(
            device,
            &overlay_layout,
            &overlay_shader,
            wgpu::TextureFormat::Rgba8Unorm,
            SOURCE_ATOP_BLENDING,
            "world overlay atop pipeline",
        );
        let layer_blend_pipeline = build_layer_blend_pipeline(device, &layer_blend_layout, &blend_shader, accum_format);
        let encode_output_pipeline = build_encode_output_pipeline(device, &encode_output_layout, &encode_shader);
        let mip_dyadic_pipeline = build_mip_dyadic_pipeline(device, &tile_array_load_layout, &mip_params_layout, &mip_shader);

        Self {
            accum_format,
            uniform_align,
            tile_sampler,
            overlay_sampler,
            tile_array_layout,
            tile_array_load_layout,
            opacity_layout,
            overlay_layout,
            layer_blend_layout,
            encode_output_layout,
            mip_params_layout,
            tile_shader,
            overlay_shader,
            blend_shader,
            tile_normal_pipeline,
            tile_replace_pipeline,
            overlay_premul_pipeline,
            overlay_scratch_premul_pipeline,
            overlay_atop_pipeline,
            layer_blend_pipeline,
            encode_output_pipeline,
            mip_dyadic_pipeline,
        }
    }

    /// Rebuild format-dependent pipelines if the viewport accumulator format changed (e.g.
    /// resizing across the `4_194_304` pixel FP16 threshold).
    pub fn ensure_accum_format(&mut self, device: &wgpu::Device, accum_format: wgpu::TextureFormat) {
        if self.accum_format == accum_format {
            return;
        }
        self.accum_format = accum_format;
        self.tile_normal_pipeline = build_tile_pipeline(
            device,
            &self.tile_array_layout,
            &self.opacity_layout,
            &self.tile_shader,
            accum_format,
            Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            "world tile normal pipeline",
        );
        self.overlay_premul_pipeline = build_overlay_pipeline(
            device,
            &self.overlay_layout,
            &self.overlay_shader,
            accum_format,
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            "world overlay premul pipeline",
        );
        self.layer_blend_pipeline = build_layer_blend_pipeline(device, &self.layer_blend_layout, &self.blend_shader, accum_format);
    }

    pub fn create_tile_array_bind_group(&self, device: &wgpu::Device, array_view: &wgpu::TextureView) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world compositor tile array bind"),
            layout: &self.tile_array_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(array_view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.tile_sampler) },
            ],
        })
    }

    pub fn create_tile_array_load_bind_group(&self, device: &wgpu::Device, array_view: &wgpu::TextureView) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world compositor tile load bind"),
            layout: &self.tile_array_load_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(array_view) }],
        })
    }

    /// Encode a tile quad pass into `params.target_view` using either `tile_replace_pipeline`
    /// (`params.replace == true`) or `tile_normal_pipeline` (`params.replace == false`, premul
    /// src-over scaled by `params.opacity`).
    pub fn encode_tile_pass(&self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder, params: TilePassParams<'_>) -> Result<()> {
        let load = match params.clear_color {
            Some(c) => wgpu::LoadOp::Clear(c),
            None => wgpu::LoadOp::Load,
        };
        if params.index_count == 0 {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("world tile empty pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: params.target_view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations { load, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            return Ok(());
        }
        let round_fp16 = !params.replace && self.accum_format == wgpu::TextureFormat::Rgba16Float;
        let op_bytes = pack_opacity_uniform(if params.replace { 1.0 } else { params.opacity }, round_fp16);
        let op_buf = upload_buffer(device, "world tile opacity uniform", &op_bytes, wgpu::BufferUsages::UNIFORM)?;
        let op_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world tile opacity bind"),
            layout: &self.opacity_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: op_buf.as_entire_binding() }],
        });
        let vbuf = upload_buffer(device, "world compositor tile verts", params.vertices, wgpu::BufferUsages::VERTEX)?;
        let ibuf = upload_buffer(device, "world compositor tile indices", params.indices, wgpu::BufferUsages::INDEX)?;
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(if params.replace { "world tile replace pass" } else { "world tile normal pass" }),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: params.target_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations { load, store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(if params.replace { &self.tile_replace_pipeline } else { &self.tile_normal_pipeline });
        pass.set_bind_group(0, params.tile_bind, &[]);
        pass.set_bind_group(1, &op_bind, &[]);
        pass.set_vertex_buffer(0, vbuf.slice(..));
        pass.set_index_buffer(ibuf.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..params.index_count, 0, 0..1);
        Ok(())
    }

    /// Encode a screen-space premultiplied overlay (`LineDraft` / `ShapeDraft`) onto
    /// `params.target_view`, using `overlay_atop_pipeline` when `params.preserve_alpha` is true
    /// or `overlay_premul_pipeline` otherwise.
    pub fn encode_overlay_pass(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        params: OverlayPassParams<'_>,
    ) -> Result<()> {
        let overlay = params.overlay;
        let surface_size = params.surface_size;
        if overlay.pixel_w == 0 || overlay.pixel_h == 0 || surface_size[0] == 0 || surface_size[1] == 0 {
            return Ok(());
        }
        let expected_bytes = (overlay.pixel_w as usize).saturating_mul(overlay.pixel_h as usize).saturating_mul(4);
        if overlay.premul_rgba.len() < expected_bytes {
            return Err("Overlay pixel buffer smaller than declared dimensions".into());
        }
        let [x0, y0, x1, y1] = overlay.screen_rect;
        if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() || x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("world layer overlay tex"),
            size: wgpu::Extent3d { width: overlay.pixel_w, height: overlay.pixel_h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo { texture: &tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            &overlay.premul_rgba[..expected_bytes],
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(overlay.pixel_w * 4), rows_per_image: Some(overlay.pixel_h) },
            wgpu::Extent3d { width: overlay.pixel_w, height: overlay.pixel_h, depth_or_array_layers: 1 },
        );
        let tex_view = tex.create_view(&Default::default());
        let round_fp16 = !params.preserve_alpha && !params.target_is_scratch && self.accum_format == wgpu::TextureFormat::Rgba16Float;
        let op_bytes = pack_opacity_uniform(params.opacity, round_fp16);
        let op_buf = upload_buffer(device, "world overlay opacity uniform", &op_bytes, wgpu::BufferUsages::UNIFORM)?;
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world overlay bind"),
            layout: &self.overlay_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&tex_view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.overlay_sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: op_buf.as_entire_binding() },
            ],
        });

        let vw = surface_size[0] as f32;
        let vh = surface_size[1] as f32;
        let nx0 = x0 * 2.0 / vw - 1.0;
        let nx1 = x1 * 2.0 / vw - 1.0;
        let ny0 = 1.0 - y0 * 2.0 / vh;
        let ny1 = 1.0 - y1 * 2.0 / vh;
        let mut verts = Vec::with_capacity(6 * 16);
        for (px, py, u, v) in
            [(nx0, ny0, 0.0f32, 0.0f32), (nx1, ny0, 1.0, 0.0), (nx0, ny1, 0.0, 1.0), (nx0, ny1, 0.0, 1.0), (nx1, ny0, 1.0, 0.0), (nx1, ny1, 1.0, 1.0)]
        {
            verts.extend_from_slice(&px.to_le_bytes());
            verts.extend_from_slice(&py.to_le_bytes());
            verts.extend_from_slice(&u.to_le_bytes());
            verts.extend_from_slice(&v.to_le_bytes());
        }
        let vbuf = upload_buffer(device, "world overlay quad verts", &verts, wgpu::BufferUsages::VERTEX)?;

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(if params.preserve_alpha { "world overlay atop pass" } else { "world overlay premul pass" }),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: params.target_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(if params.preserve_alpha {
            &self.overlay_atop_pipeline
        } else if params.target_is_scratch {
            &self.overlay_scratch_premul_pipeline
        } else {
            &self.overlay_premul_pipeline
        });
        pass.set_bind_group(0, &bind, &[]);
        pass.set_vertex_buffer(0, vbuf.slice(..));
        pass.draw(0..6, 0..1);
        Ok(())
    }

    /// Encode a fullscreen ping-pong blend pass combining `params.layer_scratch_view` over
    /// `params.accum_src_view` into `params.accum_dst_view` using any of the 16 W3C premul
    /// [`LayerBlendMode`]s and `params.opacity`.
    pub fn encode_layer_blend_pass(&self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder, params: LayerBlendPassParams<'_>) -> Result<()> {
        let round_fp16 = self.accum_format == wgpu::TextureFormat::Rgba16Float;
        let uniform_bytes = pack_layer_blend_uniform(params.mode, params.opacity, round_fp16);
        let ubuf = upload_buffer(device, "world layer blend uniform", &uniform_bytes, wgpu::BufferUsages::UNIFORM)?;
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world layer blend bind"),
            layout: &self.layer_blend_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(params.accum_src_view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(params.layer_scratch_view) },
                wgpu::BindGroupEntry { binding: 2, resource: ubuf.as_entire_binding() },
            ],
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("world layer blend pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: params.accum_dst_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.layer_blend_pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }

    /// Encode the `Rgba16Float -> Rgba8Unorm` presentation pass into `output_view`.
    pub fn encode_output_pass(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        accum_view: &wgpu::TextureView,
        output_view: &wgpu::TextureView,
    ) {
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world encode output bind"),
            layout: &self.encode_output_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(accum_view) }],
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("world encode output pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: output_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.encode_output_pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..3, 0..1);
    }

    /// Encode a batch of dyadic `2:1` mip synthesis jobs into `mip_scratch` and copy each
    /// synthesized `260×260` tile into its destination slot in `atlas_texture`.
    ///
    /// Automatically chunks jobs by `(same lod, <= mip_scratch.capacity)` so ascending-LOD
    /// chains (`L -> L+1 -> L+2`) execute with exact `copy_texture_to_texture` barriers
    /// between levels inside a single `CommandEncoder`.
    pub fn encode_mip_dyadic_batch(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        tile_load_bind: &wgpu::BindGroup,
        mip_scratch: &MipScratch,
        atlas_texture: &wgpu::Texture,
        jobs: &[MipDyadicDispatch],
    ) -> Result<()> {
        if jobs.is_empty() || mip_scratch.capacity == 0 {
            return Ok(());
        }
        let stride = self.uniform_align as usize;
        let mut start = 0usize;
        while start < jobs.len() {
            let Some(first) = jobs.get(start) else { break };
            let batch_lod = first.lod;
            let mut end = start + 1;
            while end < jobs.len() && (end - start) < mip_scratch.capacity {
                if jobs.get(end).is_some_and(|j| j.lod == batch_lod) {
                    end += 1;
                } else {
                    break;
                }
            }
            let Some(chunk) = jobs.get(start..end) else { break };
            let mut uniform_data = vec![0u8; chunk.len().saturating_mul(stride)];
            for (idx, job) in chunk.iter().enumerate() {
                let dst_origin = mip_scratch.cell_origin(idx);
                let packed = pack_mip_dyadic_uniform(job, dst_origin);
                let off = idx * stride;
                if let Some(slice) = uniform_data.get_mut(off..off + packed.len()) {
                    slice.copy_from_slice(&packed);
                }
            }
            let ubuf = upload_buffer(device, "world mip dyadic uniforms", &uniform_data, wgpu::BufferUsages::UNIFORM)?;
            let params_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("world mip dyadic params bind"),
                layout: &self.mip_params_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &ubuf,
                        offset: 0,
                        size: wgpu::BufferSize::new(MIP_UNIFORM_BYTES as u64),
                    }),
                }],
            });
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("world mip dyadic pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &mip_scratch.view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.mip_dyadic_pipeline);
                pass.set_bind_group(0, tile_load_bind, &[]);
                for idx in 0..chunk.len() {
                    let [ox, oy] = mip_scratch.cell_origin(idx);
                    pass.set_viewport(ox as f32, oy as f32, TILE_PHYSICAL as f32, TILE_PHYSICAL as f32, 0.0, 1.0);
                    pass.set_scissor_rect(ox, oy, TILE_PHYSICAL, TILE_PHYSICAL);
                    pass.set_bind_group(1, &params_bind, &[(idx as u32) * self.uniform_align]);
                    pass.draw(0..3, 0..1);
                }
            }
            for (idx, job) in chunk.iter().enumerate() {
                let [sx, sy] = mip_scratch.cell_origin(idx);
                encoder.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &mip_scratch.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x: sx, y: sy, z: 0 },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: atlas_texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x: job.dst.origin_x, y: job.dst.origin_y, z: job.dst.slice },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d { width: TILE_PHYSICAL, height: TILE_PHYSICAL, depth_or_array_layers: 1 },
                );
            }
            start = end;
        }
        Ok(())
    }
}

fn build_tile_pipeline(
    device: &wgpu::Device,
    tile_layout: &wgpu::BindGroupLayout,
    opacity_layout: &wgpu::BindGroupLayout,
    shader: &wgpu::ShaderModule,
    target_format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    label: &str,
) -> wgpu::RenderPipeline {
    let pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(tile_layout), Some(opacity_layout)],
        immediate_size: 0,
    });
    let attrs = wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Uint32];
    let vbufs = [Some(wgpu::VertexBufferLayout { array_stride: 20, step_mode: wgpu::VertexStepMode::Vertex, attributes: &attrs })];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipe_layout),
        vertex: wgpu::VertexState { module: shader, entry_point: Some("vs_tile"), buffers: &vbufs, compilation_options: Default::default() },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_tile"),
            targets: &[Some(wgpu::ColorTargetState { format: target_format, blend, write_mask: wgpu::ColorWrites::ALL })],
            compilation_options: Default::default(),
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn build_overlay_pipeline(
    device: &wgpu::Device,
    overlay_layout: &wgpu::BindGroupLayout,
    shader: &wgpu::ShaderModule,
    target_format: wgpu::TextureFormat,
    blend: wgpu::BlendState,
    label: &str,
) -> wgpu::RenderPipeline {
    let pipe_layout =
        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some(label), bind_group_layouts: &[Some(overlay_layout)], immediate_size: 0 });
    let attrs = wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2];
    let vbufs = [Some(wgpu::VertexBufferLayout { array_stride: 16, step_mode: wgpu::VertexStepMode::Vertex, attributes: &attrs })];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipe_layout),
        vertex: wgpu::VertexState { module: shader, entry_point: Some("vs_overlay"), buffers: &vbufs, compilation_options: Default::default() },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_overlay"),
            targets: &[Some(wgpu::ColorTargetState { format: target_format, blend: Some(blend), write_mask: wgpu::ColorWrites::ALL })],
            compilation_options: Default::default(),
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn build_layer_blend_pipeline(
    device: &wgpu::Device,
    blend_layout: &wgpu::BindGroupLayout,
    shader: &wgpu::ShaderModule,
    target_format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("world layer blend pipeline layout"),
        bind_group_layouts: &[Some(blend_layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("world layer blend pipeline"),
        layout: Some(&pipe_layout),
        vertex: wgpu::VertexState { module: shader, entry_point: Some("vs_fullscreen"), buffers: &[], compilation_options: Default::default() },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_blend_layer"),
            targets: &[Some(wgpu::ColorTargetState { format: target_format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            compilation_options: Default::default(),
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn build_encode_output_pipeline(device: &wgpu::Device, encode_layout: &wgpu::BindGroupLayout, shader: &wgpu::ShaderModule) -> wgpu::RenderPipeline {
    let pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("world encode output pipeline layout"),
        bind_group_layouts: &[Some(encode_layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("world encode output pipeline"),
        layout: Some(&pipe_layout),
        vertex: wgpu::VertexState { module: shader, entry_point: Some("vs_fullscreen"), buffers: &[], compilation_options: Default::default() },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_encode_output"),
            targets: &[Some(wgpu::ColorTargetState { format: wgpu::TextureFormat::Rgba8Unorm, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            compilation_options: Default::default(),
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn build_mip_dyadic_pipeline(
    device: &wgpu::Device,
    tile_load_layout: &wgpu::BindGroupLayout,
    params_layout: &wgpu::BindGroupLayout,
    shader: &wgpu::ShaderModule,
) -> wgpu::RenderPipeline {
    let pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("world mip dyadic pipeline layout"),
        bind_group_layouts: &[Some(tile_load_layout), Some(params_layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("world mip dyadic pipeline"),
        layout: Some(&pipe_layout),
        vertex: wgpu::VertexState { module: shader, entry_point: Some("vs_fullscreen"), buffers: &[], compilation_options: Default::default() },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("world_mip_dyadic_fs"),
            targets: &[Some(wgpu::ColorTargetState { format: wgpu::TextureFormat::Rgba8Unorm, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            compilation_options: Default::default(),
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn pack_opacity_uniform(opacity: f32, round_fp16: bool) -> [u8; 16] {
    let op = if opacity.is_finite() { opacity.clamp(0.0, 1.0) } else { 0.0 };
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&op.to_le_bytes());
    out[4..8].copy_from_slice(&u32::from(round_fp16).to_le_bytes());
    out
}

fn pack_layer_blend_uniform(mode: LayerBlendMode, opacity: f32, round_fp16: bool) -> [u8; 16] {
    let op = if opacity.is_finite() { opacity.clamp(0.0, 1.0) } else { 0.0 };
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&u32::from(mode.as_u8()).to_le_bytes());
    out[4..8].copy_from_slice(&op.to_le_bytes());
    out[8..12].copy_from_slice(&u32::from(round_fp16).to_le_bytes());
    out
}

const MIP_UNIFORM_BYTES: usize = 96;

fn pack_mip_dyadic_uniform(job: &MipDyadicDispatch, dst_origin: [u32; 2]) -> [u8; MIP_UNIFORM_BYTES] {
    let mut out = [0u8; MIP_UNIFORM_BYTES];
    let mut write_u32 = |offset: usize, val: u32| {
        if let Some(slot) = out.get_mut(offset..offset + 4) {
            slot.copy_from_slice(&val.to_le_bytes());
        }
    };
    for (i, q) in job.quadrants.iter().enumerate() {
        let base = i * 16;
        match *q {
            MipQuadrantInput::Empty => {
                write_u32(base + 12, 0);
            }
            MipQuadrantInput::Child(addr) => {
                write_u32(base, addr.slice);
                write_u32(base + 4, addr.origin_x);
                write_u32(base + 8, addr.origin_y);
                write_u32(base + 12, 1);
            }
            MipQuadrantInput::KeepSeed => {
                write_u32(base + 12, 2);
            }
        }
    }
    if let Some(seed) = job.seed {
        write_u32(64, seed.slice);
        write_u32(68, seed.origin_x);
        write_u32(72, seed.origin_y);
        write_u32(76, 1);
    }
    write_u32(80, dst_origin[0]);
    write_u32(84, dst_origin[1]);
    out
}

fn upload_buffer(device: &wgpu::Device, label: &str, bytes: &[u8], usage: wgpu::BufferUsages) -> Result<wgpu::Buffer> {
    let size = (bytes.len() as u64).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT).max(wgpu::COPY_BUFFER_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size, usage, mapped_at_creation: true });
    let copied = match buffer.slice(..).get_mapped_range_mut() {
        Ok(mut view) if view.len() >= bytes.len() => {
            view.slice(..bytes.len()).copy_from_slice(bytes);
            Ok(())
        }
        _ => Err("Shared canvas GPU compositor buffer upload failed; retained drawing was not changed".to_string()),
    };
    buffer.unmap();
    copied?;
    Ok(buffer)
}

const TILE_PASS_WGSL: &str = r#"
struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) layer: u32,
};

struct OpacityUniform {
    opacity: f32,
    round_fp16: u32,
    _pad1: u32,
    _pad2: u32,
};

@vertex
fn vs_tile(@location(0) pos: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) layer: u32) -> VOut {
    return VOut(vec4<f32>(pos, 0.0, 1.0), uv, layer);
}

fn round_f16_rne(v: vec4<f32>) -> vec4<f32> {
    let hi = round(v * 2048.0) / 2048.0;
    let mid = round(v * 4096.0) / 4096.0;
    let r1 = select(v, mid, v >= vec4<f32>(0.25));
    return select(r1, hi, v >= vec4<f32>(0.5));
}

@group(0) @binding(0) var tiles: texture_2d_array<f32>;
@group(0) @binding(1) var tile_sampler: sampler;
@group(1) @binding(0) var<uniform> u: OpacityUniform;

@fragment
fn fs_tile(v: VOut) -> @location(0) vec4<f32> {
    let c = textureSample(tiles, tile_sampler, v.uv, i32(v.layer));
    let op = clamp(u.opacity, 0.0, 1.0);
    let out = c * op;
    if (u.round_fp16 != 0u) {
        return round_f16_rne(out);
    }
    return out;
}
"#;

const OVERLAY_PASS_WGSL: &str = r#"
struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

struct OpacityUniform {
    opacity: f32,
    round_fp16: u32,
    _pad1: u32,
    _pad2: u32,
};

@vertex
fn vs_overlay(@location(0) pos: vec2<f32>, @location(1) uv: vec2<f32>) -> VOut {
    return VOut(vec4<f32>(pos, 0.0, 1.0), uv);
}

fn round_f16_rne(v: vec4<f32>) -> vec4<f32> {
    let hi = round(v * 2048.0) / 2048.0;
    let mid = round(v * 4096.0) / 4096.0;
    let r1 = select(v, mid, v >= vec4<f32>(0.25));
    return select(r1, hi, v >= vec4<f32>(0.5));
}

@group(0) @binding(0) var overlay_tex: texture_2d<f32>;
@group(0) @binding(1) var overlay_sampler: sampler;
@group(0) @binding(2) var<uniform> u: OpacityUniform;

@fragment
fn fs_overlay(v: VOut) -> @location(0) vec4<f32> {
    let c = textureSample(overlay_tex, overlay_sampler, v.uv);
    let op = clamp(u.opacity, 0.0, 1.0);
    let out = c * op;
    if (u.round_fp16 != 0u) {
        return round_f16_rne(out);
    }
    return out;
}
"#;

const LAYER_BLEND_WGSL: &str = r#"
struct BlendUniform {
    mode: u32,
    opacity: f32,
    round_fp16: u32,
    _pad1: u32,
};

@group(0) @binding(0) var accum_src: texture_2d<f32>;
@group(0) @binding(1) var layer_src: texture_2d<f32>;
@group(0) @binding(2) var<uniform> u: BlendUniform;

@vertex
fn vs_fullscreen(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    let x = f32(i32(vid & 1u) * 4 - 1);
    let y = f32(i32((vid >> 1u) & 1u) * 4 - 1);
    return vec4<f32>(x, y, 0.0, 1.0);
}

// Exact f16 round-to-nearest boundary (1 / 4096) between 2047/2048 and 1.0; matches CPU `blend_layer_pixel_over`.
const EDGE_BURN: f32 = 0.000244140625;
const EDGE_DODGE: f32 = 1e-4;

fn round_f16_rne(v: vec4<f32>) -> vec4<f32> {
    let hi = round(v * 2048.0) / 2048.0;
    let mid = round(v * 4096.0) / 4096.0;
    let r1 = select(v, mid, v >= vec4<f32>(0.25));
    return select(r1, hi, v >= vec4<f32>(0.5));
}

fn color_burn(cb: f32, cs: f32) -> f32 {
    if (cb >= 1.0 - EDGE_BURN) { return 1.0; }
    if (cs <= 0.0) { return 0.0; }
    return 1.0 - min((1.0 - cb) / cs, 1.0);
}

fn color_dodge(cb: f32, cs: f32) -> f32 {
    if (cb <= EDGE_DODGE) { return 0.0; }
    if (cs >= 1.0) { return 1.0; }
    return min(cb / (1.0 - cs), 1.0);
}

fn hard_light(cb: f32, cs: f32) -> f32 {
    if (cs <= 0.5) { return cb * 2.0 * cs; }
    let s = 2.0 * cs - 1.0;
    return 1.0 - (1.0 - cb) * (1.0 - s);
}

fn soft_light_ps(cb: f32, cs: f32) -> f32 {
    if (cs <= 0.5) {
        return 2.0 * cb * cs + cb * cb * (1.0 - 2.0 * cs);
    }
    let b = max(cb, 0.0);
    var d = sqrt(b);
    if (b <= 0.25) {
        d = ((16.0 * b - 12.0) * b + 4.0) * b;
    }
    return 2.0 * cb * (1.0 - cs) + d * (2.0 * cs - 1.0);
}

fn lum(c: vec3<f32>) -> f32 {
    return 0.3 * c.r + 0.59 * c.g + 0.11 * c.b;
}

fn clip_color(c: vec3<f32>) -> vec3<f32> {
    let l = lum(c);
    let n = min(min(c.r, c.g), c.b);
    let x = max(max(c.r, c.g), c.b);
    var out = c;
    if (n < 0.0) {
        let d = l - n;
        if (l > 0.0 && d > 0.0) { out = l + (out - l) * l / d; } else { out = vec3<f32>(l); }
    }
    if (x > 1.0) {
        let d = x - l;
        if (l < 1.0 && d > 0.0) { out = l + (out - l) * (1.0 - l) / d; } else { out = vec3<f32>(l); }
    }
    return out;
}

fn set_lum(c: vec3<f32>, l: f32) -> vec3<f32> {
    return clip_color(c + (l - lum(c)));
}

fn sat(c: vec3<f32>) -> f32 {
    return max(max(c.r, c.g), c.b) - min(min(c.r, c.g), c.b);
}

fn set_sat(c: vec3<f32>, s: f32) -> vec3<f32> {
    let mx = max(max(c.r, c.g), c.b);
    let mn = min(min(c.r, c.g), c.b);
    if (mx > mn) { return (c - mn) * s / (mx - mn); }
    return vec3<f32>(0.0);
}

fn blend_channel(mode: u32, cb: f32, cs: f32) -> f32 {
    switch mode {
        case 1u: { return min(cb, cs); }                   // Darken
        case 2u: { return cb * cs; }                       // Multiply
        case 3u: { return color_burn(cb, cs); }            // ColorBurn
        case 4u: { return max(cb, cs); }                   // Lighten
        case 5u: { return 1.0 - (1.0 - cb) * (1.0 - cs); } // Screen
        case 6u: { return color_dodge(cb, cs); }           // ColorDodge
        case 7u: { return hard_light(cs, cb); }            // Overlay
        case 8u: { return soft_light_ps(cb, cs); }         // SoftLight
        case 9u: { return hard_light(cb, cs); }            // HardLight
        case 10u: { return abs(cb - cs); }                 // Difference
        case 11u: { return cb + cs - 2.0 * cb * cs; }      // Exclusion
        default: { return cs; }                            // Normal
    }
}

fn blend_rgb(mode: u32, cb: vec3<f32>, cs: vec3<f32>) -> vec3<f32> {
    switch mode {
        case 12u: { return set_lum(set_sat(cs, sat(cb)), lum(cb)); } // Hue
        case 13u: { return set_lum(set_sat(cb, sat(cs)), lum(cb)); } // Saturation
        case 14u: { return set_lum(cs, lum(cb)); }                   // Color
        case 15u: { return set_lum(cb, lum(cs)); }                   // Luminosity
        default: {
            return vec3<f32>(
                blend_channel(mode, cb.r, cs.r),
                blend_channel(mode, cb.g, cs.g),
                blend_channel(mode, cb.b, cs.b),
            );
        }
    }
}

@fragment
fn fs_blend_layer(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let coord = vec2<i32>(floor(pos.xy));
    let dst = textureLoad(accum_src, coord, 0);
    let src = textureLoad(layer_src, coord, 0);
    let op = clamp(u.opacity, 0.0, 1.0);
    let eff_a = clamp(src.a * op, 0.0, 1.0);
    if (eff_a <= 0.0 || src.a <= 1e-6) {
        return dst;
    }
    let dst_a = clamp(dst.a, 0.0, 1.0);
    if (dst_a <= 1e-6) {
        let out_rgb = clamp(src.rgb * op, vec3<f32>(0.0), vec3<f32>(eff_a));
        let res = vec4<f32>(out_rgb, eff_a);
        return select(res, round_f16_rne(res), u.round_fp16 != 0u);
    }
    if (u.mode == 0u) {
        let inv_eff = 1.0 - eff_a;
        let out_a = clamp(eff_a + dst_a * inv_eff, 0.0, 1.0);
        let out_rgb = clamp(src.rgb * op + dst.rgb * inv_eff, vec3<f32>(0.0), vec3<f32>(out_a));
        let res = vec4<f32>(out_rgb, out_a);
        return select(res, round_f16_rne(res), u.round_fp16 != 0u);
    }
    let src_rgb = clamp(src.rgb / src.a, vec3<f32>(0.0), vec3<f32>(1.0));
    let dst_rgb = clamp(dst.rgb / dst_a, vec3<f32>(0.0), vec3<f32>(1.0));
    let b = blend_rgb(u.mode, dst_rgb, src_rgb);
    let out_a = clamp(eff_a + dst_a * (1.0 - eff_a), 0.0, 1.0);
    let inv_eff = 1.0 - eff_a;
    let inv_dst = 1.0 - dst_a;
    let ea_da = eff_a * dst_a;
    let out_rgb = clamp(
        inv_eff * dst.rgb + inv_dst * (src_rgb * eff_a) + ea_da * b,
        vec3<f32>(0.0),
        vec3<f32>(out_a),
    );
    let res = vec4<f32>(out_rgb, out_a);
    return select(res, round_f16_rne(res), u.round_fp16 != 0u);
}
"#;

const ENCODE_OUTPUT_WGSL: &str = r#"
@group(0) @binding(0) var accum_src: texture_2d<f32>;

@vertex
fn vs_fullscreen(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    let x = f32(i32(vid & 1u) * 4 - 1);
    let y = f32(i32((vid >> 1u) & 1u) * 4 - 1);
    return vec4<f32>(x, y, 0.0, 1.0);
}

@fragment
fn fs_encode_output(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let coord = vec2<i32>(floor(pos.xy));
    let c = textureLoad(accum_src, coord, 0);
    let a = clamp(c.a, 0.0, 1.0);
    let rgb = clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(a));
    return vec4<f32>(rgb, a);
}
"#;

const MIP_DYADIC_WGSL: &str = r#"
struct MipChild {
    slice: u32,
    origin_x: u32,
    origin_y: u32,
    mode: u32,
};

struct MipDyadicParams {
    children: array<MipChild, 4>,
    seed_slice: u32,
    seed_origin_x: u32,
    seed_origin_y: u32,
    has_seed: u32,
    dst_origin_x: u32,
    dst_origin_y: u32,
    _pad0: u32,
    _pad1: u32,
};

@group(0) @binding(0) var tiles: texture_2d_array<f32>;
@group(1) @binding(0) var<uniform> u: MipDyadicParams;

@vertex
fn vs_fullscreen(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    let x = f32(i32(vid & 1u) * 4 - 1);
    let y = f32(i32((vid >> 1u) & 1u) * 4 - 1);
    return vec4<f32>(x, y, 0.0, 1.0);
}

@fragment
fn world_mip_dyadic_fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = vec2<i32>(floor(pos.xy)) - vec2<i32>(i32(u.dst_origin_x), i32(u.dst_origin_y));
    let pc = clamp(p, vec2<i32>(1, 1), vec2<i32>(258, 258));
    let qx = select(0u, 1u, pc.x >= 130);
    let qy = select(0u, 1u, pc.y >= 130);
    let ci = qy * 2u + qx;
    let child = u.children[ci];

    if (child.mode == 0u) {
        return vec4<f32>(0.0);
    }
    if (child.mode == 2u) {
        if (u.has_seed == 0u) {
            return vec4<f32>(0.0);
        }
        let sp = clamp(p, vec2<i32>(0, 0), vec2<i32>(259, 259));
        let sc = vec2<i32>(i32(u.seed_origin_x) + sp.x, i32(u.seed_origin_y) + sp.y);
        return textureLoad(tiles, sc, i32(u.seed_slice), 0);
    }

    // Exact 2x2 premultiplied box filter mapping parent [1..=258] across child aprons [0..=259]:
    // q == 0: pc in [1..=129] -> cx = (pc - 1) * 2         in [0..=256] (reads 0..=257)
    // q == 1: pc in [130..=258] -> cx = (pc - 130) * 2 + 2 in [2..=258] (reads 2..=259)
    let cx = select((pc.x - 1) * 2, (pc.x - 130) * 2 + 2, qx == 1u);
    let cy = select((pc.y - 1) * 2, (pc.y - 130) * 2 + 2, qy == 1u);
    let base = vec2<i32>(i32(child.origin_x) + cx, i32(child.origin_y) + cy);
    let sl = i32(child.slice);
    let t00 = textureLoad(tiles, base + vec2<i32>(0, 0), sl, 0);
    let t10 = textureLoad(tiles, base + vec2<i32>(1, 0), sl, 0);
    let t01 = textureLoad(tiles, base + vec2<i32>(0, 1), sl, 0);
    let t11 = textureLoad(tiles, base + vec2<i32>(1, 1), sl, 0);
    let avg = (t00 + t10 + t01 + t11) * 0.25;
    let a = clamp(avg.a, 0.0, 1.0);
    return vec4<f32>(clamp(avg.rgb, vec3<f32>(0.0), vec3<f32>(a)), a);
}
"#;
