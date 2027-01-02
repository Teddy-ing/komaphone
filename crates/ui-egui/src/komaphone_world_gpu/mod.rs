//! Per-layer GPU tile compositor (`TRL-07`) and dyadic zoom-out mip pyramid (`TRL-09-A`).
//!
//! Stores isolated transparent premultiplied `260×260` per-layer RGBA8 tiles inside a
//! lazily grown paged `Texture2DArray` (`PerLayerTileAtlas`), synthesizes exact `2:1`
//! dyadic coarse mip tiles on the GPU, composites visible layers bottom-to-top over
//! opaque white paper with all 16 W3C premultiplied `LayerBlendMode`s plus active-layer
//! `LineDraft`/`ShapeDraft` overlays (`PREMULTIPLIED_ALPHA_BLENDING` / `SOURCE_ATOP_BLENDING`),
//! and falls back to per-layer `CpuTilePresenter` when `gpu_render_state` is unavailable.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use eframe::{egui_wgpu::RenderState, wgpu};
#[cfg(test)]
use photocraft_engine::scene::spatial::{TILE_PHYSICAL, fallback_quads};
#[cfg(test)]
use photocraft_engine::{
    scene::shared::media::AssetHash,
    world_brush::RasterizedBrushStroke,
    world_media::WorldRenderer,
    world_tiles::{LayerTileComposeParams, compose_world_layer_tile},
};
use photocraft_engine::{
    scene::{
        StrokeId, Viewport,
        shared::{DeviceId, LAYER_COUNT, SharedStroke, media::MediaFrame},
        spatial::{MAX_TILE_LOD, TileKey, WorldRect, select_target_lod, stroke_world_rect, viewport_world_rect, visible_tiles},
    },
    world_brush::LiveTileBrush,
    world_tiles::{LayerTileGpuPlan, LayerTileKey, LiveBlendPreview, RgbaFrame, ScheduleViewRequest, TileBudget, WorldTileManager},
};

#[derive(Clone, Copy)]
pub(crate) struct LiveBlendInput<'a> {
    pub(crate) blend_id: u64,
    pub(crate) preview: LiveBlendPreview<'a>,
    pub(crate) total_dirty: WorldRect,
    pub(crate) dirty_stamps: &'a [(WorldRect, u64)],
}

pub(crate) mod atlas;
pub(crate) mod brush_assets;
pub(crate) mod brush_baker;
pub(crate) mod brush_live;
pub(crate) mod brush_shader;
pub(crate) mod compositor_shader;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod cp6_bench;
mod fallback;
mod geometry;
pub(crate) mod mip;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod run1_bench;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod run1_mip_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod run1_parity_tests;
#[cfg(test)]
mod run1_shader_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod run2_bench;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod run2_parity_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod run3_bench;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod run3_parity_tests;
mod shader;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod w1_m4_tests;

use atlas::{LayerSlotKind, LayerTileSlotKey, PerLayerTileAtlas, SlotAllocRequest, SlotOrigin};
use brush_assets::GpuBrushAssetPool;
use brush_baker::GpuTileBaker;
use brush_live::{GpuLiveBase, GpuLiveBrushEngine, GpuLiveTileStage};
use brush_shader::GpuBrushPipelines;
use compositor_shader::{CompositorPipelines, CompositorTargets, MipDyadicDispatch};
pub(crate) use compositor_shader::{LayerOverlayInput, LayerStackSpec, OwnedLayerOverlay};
use fallback::{
    FallbackResult, LayerFallbackCtx, enqueue_rapid_zoom_parents, has_fresher_finer_layer_fallback, has_fresher_layer_fallback, is_undo_or_visibility_edit,
    preregister_visible_anim_frames,
};
pub use geometry::CpuTilePresenter;
use geometry::TileQuadBatch;
pub(crate) use geometry::{CpuLayerQuad, CpuPresentParams, CpuSettledKey};
use mip::{
    MAX_AUTHORITATIVE_MIP_DEPTH, MAX_MIP_SYNTH_PER_FRAME, MipPlanOutcome, MipQuadrantSource, MipSynthJob, collect_upward_propagation_targets, is_gpu_satisfied,
    job_to_dispatch, plan_parent_mip,
};

const MAX_PIXELS: u64 = 8_388_608;
const MAX_LIVE_BLEND_HANDOFF_TILES: usize = 64;
const MAX_MIP_SYNTH_PER_FRAME_DESKTOP: usize = 48;
const MAX_FALLBACK_CHILD_QUADS_PER_FRAME_DESKTOP: usize = 384;
const MAX_FALLBACK_CHILD_QUADS_PER_FRAME_CONSERVATIVE: usize = 256;
pub(super) const MAX_FALLBACK_COLD_PROBES_PER_FRAME: usize = 256;
pub(super) const RAPID_ZOOM_PARENT_PREFETCH_CAP: usize = 16;
pub(super) const REVIEW_HOLD_MAX: std::time::Duration = std::time::Duration::from_millis(2000);
pub(super) const GPU_INITIAL_HOLD_MAX: std::time::Duration = std::time::Duration::from_millis(450);
pub(super) type Result<T> = std::result::Result<T, String>;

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
    pub gpu_pages: u32,
    pub mip_syntheses_this_frame: usize,
    pub mip_syntheses_total: u64,
    pub layer_passes: usize,
    pub gpu_brush_active: bool,
    pub gpu_baked_tiles: u64,
    pub gpu_baked_dabs: u64,
    pub gpu_fallback_cpu_tiles: u64,
    pub gpu_readback_completed: u64,
    pub gpu_checkpoints_ingested: u64,
    pub gpu_live_stamped_tiles: u64,
    pub gpu_live_stamped_dabs: u64,
    pub gpu_brush_vram_bytes: u64,
}

/// Lazily backed Run 3 GPU brush compute runtime (`TRL-09-B` static baker + `PERF-09B` live engine).
pub(super) struct GpuBrushRuntime {
    pub(super) enabled: bool,
    pub(super) pipelines: GpuBrushPipelines,
    pub(super) assets: Option<GpuBrushAssetPool>,
    pub(super) baker: GpuTileBaker,
    pub(super) live: GpuLiveBrushEngine,
    /// Last static-base signature composited into each GPU live `Dynamic` tile (`PERF-09B`).
    pub(super) live_base_sigs: BTreeMap<LayerTileKey, u64>,
    /// Defers `allow_prefetch` across the readback-draining frame immediately following a
    /// GPU static bake + upward mip dispatch frame so `settle_view` does not launch spurious
    /// background CPU overview bakes before exiting (`EW-06` / `TRL-09-A`).
    pub(super) defer_prefetch_after_mip_bake: bool,
}

impl GpuBrushRuntime {
    pub(super) fn new(device: &wgpu::Device, conservative: bool) -> Self {
        Self {
            enabled: true,
            pipelines: GpuBrushPipelines::new(device),
            assets: None,
            baker: GpuTileBaker::new(conservative),
            live: GpuLiveBrushEngine::new(conservative),
            live_base_sigs: BTreeMap::new(),
            defer_prefetch_after_mip_bake: false,
        }
    }

    pub(super) fn vram_bytes(&self) -> u64 {
        let a = self.assets.as_ref().map_or(0, GpuBrushAssetPool::vram_bytes);
        a.saturating_add(self.baker.vram_bytes()).saturating_add(self.live.vram_bytes())
    }

    pub(super) fn reset_scope(&mut self, same_canvas_scope: bool) {
        self.baker.reset_scope();
        self.live.reset_scope();
        self.live_base_sigs.clear();
        self.defer_prefetch_after_mip_bake = false;
        if !same_canvas_scope && let Some(assets) = self.assets.as_mut() {
            assets.clear();
        }
    }

    pub(super) fn purge_pools(&mut self) {
        self.assets = None;
        self.baker.purge_pools();
        self.live.release_gpu_pools();
        self.live_base_sigs.clear();
        self.defer_prefetch_after_mip_bake = false;
    }
}

pub(super) struct PendingUpload {
    pub(super) slot: u32,
    pub(super) rgba8: Arc<Vec<u8>>,
}

/// Inputs for one non-blocking interactive multi-layer GPU presentation frame.
pub(crate) struct InteractivePresentParams<'a> {
    pub view: &'a Viewport,
    pub density: f32,
    pub elapsed_ms: u64,
    pub stack: &'a LayerStackSpec,
    pub active_layer: u8,
    pub previews: &'a [SharedStroke],
    pub live_tile_brush: Option<&'a mut LiveTileBrush>,
    pub live_blend: Option<LiveBlendInput<'a>>,
    pub overlay: Option<LayerOverlayInput<'a>>,
    pub retain_stale_for_review: bool,
}

struct TileLayerPassCtx<'a> {
    layer_id: u8,
    view: &'a Viewport,
    scope_gen: u64,
    frame: u64,
    elapsed_ms: u64,
    hidden_layers_mask: u8,
    patch_assets_gen: u64,
    retain_stale_for_review: bool,
    dynamic_items: &'a DynamicItems,
}

struct FrameLocalBrush<'a> {
    id: StrokeId,
    layer: u8,
    is_erase: bool,
    brush: Option<&'a LiveTileBrush>,
}

struct OverlayPhaseCtx<'a> {
    view: &'a Viewport,
    stack: &'a LayerStackSpec,
    scope_gen: u64,
    frame: u64,
    elapsed_ms: u64,
    hidden_layers_mask: u8,
    patch_assets_gen: u64,
    active_layer: u8,
    retain_stale_for_review: bool,
    local_meta: &'a [LocalBrushMeta],
    live_blend_layer: Option<u8>,
    live_blend: Option<LiveBlendInput<'a>>,
    previews: &'a [SharedStroke],
    dynamic_items: &'a DynamicItems,
    use_gpu_live: bool,
}

impl OverlayPhaseCtx<'_> {
    fn has_local_brush_on_layer(&self, layer_id: u8) -> bool {
        self.local_meta.iter().any(|b| b.layer == layer_id)
    }

    fn is_local_brush_id(&self, sid: StrokeId) -> bool {
        self.local_meta.iter().any(|b| b.id == sid)
    }
}

struct InteractiveFrameCtx<'a> {
    view: &'a Viewport,
    scope_gen: u64,
    frame: u64,
    elapsed_ms: u64,
    hidden_layers_mask: u8,
    patch_assets_gen: u64,
    retain_stale_for_review: bool,
    local_brushes: &'a [FrameLocalBrush<'a>],
    dynamic_items: &'a DynamicItems,
}

impl InteractiveFrameCtx<'_> {
    fn is_local_brush_id(&self, sid: StrokeId) -> bool {
        self.local_brushes.iter().any(|b| b.id == sid)
    }
}

struct ClassifiedLayerTiles {
    layer_seqs: [u64; LAYER_COUNT],
    tile_static_mask: Vec<u8>,
    tile_async_mask: Vec<u8>,
    fair_layers: Vec<u8>,
}

struct InteractiveFrameState {
    uploads: Vec<PendingUpload>,
    mip_dispatches: Vec<MipDyadicDispatch>,
    mip_dispatched_keys: BTreeSet<LayerTileKey>,
    gpu_satisfied: BTreeSet<LayerTileKey>,
    gpu_deferred: BTreeSet<LayerTileKey>,
    gpu_baked_this_frame: bool,
    missing_no_fallback: Vec<LayerTileKey>,
    active_async_set: BTreeSet<LayerTileKey>,
    async_jobs_to_schedule: Vec<(LayerTileKey, u64, u64)>,
    uploaded_static_for_mip: Vec<(u8, TileKey)>,
    layer_has_overlap: [bool; LAYER_COUNT],
    static_uploads_used: usize,
    async_dyn_uploads_used: usize,
    fallback_tiles: usize,
    pending_tiles: usize,
    anim_pending_tiles: usize,
    pending_assets: usize,
    fallback_child_quads_remaining: usize,
    any_live_blend_tiles: bool,
    any_local_brush_tiles: bool,
}

pub struct WorldGpu {
    pub(super) rs: RenderState,
    pub(super) health: photocraft_gpu::DeviceHealth,
    pub(super) budget: TileBudget,
    pub(super) conservative: bool,
    pub(super) tile_array: wgpu::Texture,
    pub(super) tile_array_view: wgpu::TextureView,
    pub(super) tile_bind: wgpu::BindGroup,
    pub(super) tile_load_bind: wgpu::BindGroup,
    pub(super) pipelines: CompositorPipelines,
    pub(super) brush_gpu: Option<GpuBrushRuntime>,
    pub(super) staging_ring: wgpu::Buffer,
    pub(super) staging_slots: usize,
    pub(super) pad_scratch: Vec<u8>,
    pub(super) atlas: PerLayerTileAtlas,
    layer_quads: [TileQuadBatch; LAYER_COUNT],
    pub(super) targets: Option<CompositorTargets>,
    pub(super) last_active_is_b: bool,
    pub(super) last_scope_gen: u64,
    pub(super) last_canvas_scope: Option<(u64, [u8; 32], photocraft_engine::scene::CanvasId)>,
    pub(super) last_lod: Option<u8>,
    pub(super) last_zoom_sample: Option<(u8, f64)>,
    pub(super) rapid_zoom_prefetch_frames: u8,
    pub(super) last_presented_view: Option<Viewport>,
    pub(super) last_density_bits: u32,
    pub(super) last_patch_assets_gen: u64,
    pub(super) last_rendered_clean_static: bool,
    pub(super) last_stack: Option<LayerStackSpec>,
    pub(super) last_static_baked_total: u64,
    pub(super) pending_overview_uploads: bool,
    pub(super) fallback_cold_probes_remaining: usize,
    #[cfg(test)]
    pub(super) fallback_spatial_queries: usize,
    pub(super) held_review_frames: u32,
    pub(super) review_hold_started: Option<web_time::Instant>,
    pub(super) initial_hold_started: Option<web_time::Instant>,
    pub(super) has_presented_canvas: bool,
    pub(super) holding_cold_open: bool,
    pub(super) scope_transition_hold_armed: bool,
    #[cfg(test)]
    pub(super) last_frame_queue_submits: usize,
    pub(super) last_layer_edit_seqs: [u64; LAYER_COUNT],
    pub(super) last_world_rev: u64,
    pub(super) last_visible_objects: usize,
    pub(super) last_total_objects: usize,
    pub(super) live_blend_handoff: BTreeMap<LayerTileKey, u64>,
    pub(super) pinned_overview_tiles: BTreeSet<LayerTileKey>,
    pub(super) frame_counter: u64,
    pub(super) mip_syntheses_total: u64,
    pub stats: Stats,
}

impl Drop for WorldGpu {
    fn drop(&mut self) {
        if let Some(mut targets) = self.targets.take() {
            targets.free_all(&self.rs);
        }
    }
}

impl WorldGpu {
    pub fn budget(&self) -> TileBudget {
        self.budget
    }

    /// True when the Run 3 WGSL GPU brush compute pipeline (`TRL-09-B` + `PERF-09B`) is active
    /// and the underlying GPU device is healthy.
    pub fn gpu_brush_active(&self) -> bool {
        self.brush_gpu.as_ref().is_some_and(|rt| rt.enabled) && self.health.is_ok()
    }

    /// Handle mid-session `Fault::Lost` / device error by dropping all GPU brush pools,
    /// releasing any `WorldTileManager` GPU-in-flight tile marks so CPU workers immediately
    /// recover, and clearing live GPU brush telemetry.
    pub(crate) fn on_device_fault(&mut self, mgr: &mut WorldTileManager) {
        self.brush_gpu = None;
        self.purge_slots();
        mgr.set_gpu_brush_active(false);
        mgr.clear_gpu_tiles_inflight();
        self.stats.gpu_brush_active = false;
        self.stats.gpu_brush_vram_bytes = 0;
    }

    pub(crate) fn has_pending_gpu_readbacks(&self) -> bool {
        self.brush_gpu.as_ref().is_some_and(|rt| rt.enabled && rt.baker.has_pending_readbacks(self.last_scope_gen))
    }

    fn has_queued_gpu_brush_work(&self) -> bool {
        self.brush_gpu.as_ref().is_some_and(|rt| rt.enabled && (rt.baker.has_queued() || rt.live.has_queued()))
    }

    fn fill_gpu_brush_stats(&self, stats: &mut Stats) {
        Self::write_gpu_brush_stats(self.gpu_brush_active(), self.brush_gpu.as_ref(), stats);
    }

    fn write_gpu_brush_stats(active: bool, brush_gpu: Option<&GpuBrushRuntime>, stats: &mut Stats) {
        stats.gpu_brush_active = active;
        if let Some(rt) = brush_gpu {
            stats.gpu_baked_tiles = rt.baker.baked_tiles_total;
            stats.gpu_baked_dabs = rt.baker.baked_dabs_total;
            stats.gpu_fallback_cpu_tiles = rt.baker.fallback_cpu_tiles_total;
            stats.gpu_readback_completed = rt.baker.readback_completed_total;
            stats.gpu_checkpoints_ingested = rt.baker.checkpoints_ingested_total;
            stats.gpu_live_stamped_tiles = rt.live.stamped_tiles_total;
            stats.gpu_live_stamped_dabs = rt.live.stamped_dabs_total;
            stats.gpu_brush_vram_bytes = rt.vram_bytes();
        } else {
            stats.gpu_baked_tiles = 0;
            stats.gpu_baked_dabs = 0;
            stats.gpu_fallback_cpu_tiles = 0;
            stats.gpu_readback_completed = 0;
            stats.gpu_checkpoints_ingested = 0;
            stats.gpu_live_stamped_tiles = 0;
            stats.gpu_live_stamped_dabs = 0;
            stats.gpu_brush_vram_bytes = 0;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_gpu_brush_enabled_for_test(&mut self, enabled: bool) {
        if let Some(rt) = self.brush_gpu.as_mut() {
            rt.enabled = enabled;
            if !enabled {
                rt.purge_pools();
            }
        }
        Self::write_gpu_brush_stats(self.gpu_brush_active(), self.brush_gpu.as_ref(), &mut self.stats);
    }

    #[cfg(test)]
    pub(crate) fn drain_gpu_readbacks_for_test(&mut self, mgr: &mut WorldTileManager) -> (u64, u64) {
        let sg = self.last_scope_gen;
        let Some(rt) = self.brush_gpu.as_mut() else {
            return (0, 0);
        };
        let out = rt.baker.drain_readbacks_blocking(&self.rs.device, mgr, &mut self.atlas, sg);
        let active = self.gpu_brush_active();
        Self::write_gpu_brush_stats(active, self.brush_gpu.as_ref(), &mut self.stats);
        out
    }

    #[cfg(test)]
    pub(crate) fn gpu_brush_vram_bytes(&self) -> u64 {
        self.brush_gpu.as_ref().map_or(0, GpuBrushRuntime::vram_bytes)
    }

    #[cfg(test)]
    pub(crate) fn held_review_frames(&self) -> u32 {
        self.held_review_frames
    }

    pub(crate) fn clear_live_blend_handoff(&mut self) {
        self.live_blend_handoff.clear();
    }

    pub(crate) fn clear_live_blend_handoff_for_layers(&mut self, layer_mask: u8) {
        if layer_mask == 0 {
            return;
        }
        self.live_blend_handoff.retain(|k, _| 1u8.checked_shl(u32::from(k.layer)).is_none_or(|bit| (layer_mask & bit) == 0));
    }

    #[cfg(test)]
    pub(crate) fn clear_provisional_dynamic_slots(&mut self) {
        self.atlas.clear_provisional_dynamic_slots();
    }

    #[cfg(test)]
    pub(crate) fn clear_all_dynamic_slots(&mut self) {
        self.atlas.clear_all_dynamic_slots();
    }

    pub(crate) fn clear_dynamic_slots_for_layers(&mut self, layer_mask: u8) {
        self.atlas.clear_dynamic_slots_for_layers(layer_mask);
    }

    #[inline]
    const fn max_mip_synth_per_frame(&self) -> usize {
        if self.conservative { MAX_MIP_SYNTH_PER_FRAME } else { MAX_MIP_SYNTH_PER_FRAME_DESKTOP }
    }

    /// Return `true` when per-frame GPU upload/mip/brush-bake budgets were saturated, GPU async
    /// readbacks are awaiting poll drain, or overview uploads remain pending (`EW24-04`).
    pub(crate) fn has_throttled_gpu_work(&self) -> bool {
        let gpu_brush_throttled = self
            .brush_gpu
            .as_ref()
            .is_some_and(|rt| rt.enabled && (rt.baker.was_throttled_this_frame() || rt.baker.has_pending_readbacks(self.last_scope_gen)));
        self.stats.uploads_this_frame >= self.budget.max_uploads_per_frame
            || self.stats.mip_syntheses_this_frame >= self.max_mip_synth_per_frame()
            || self.pending_overview_uploads
            || gpu_brush_throttled
    }

    /// Remaining wall-clock duration on an active review-hold window, if any (`EW24-04`).
    pub(crate) fn review_hold_remaining(&self) -> Option<std::time::Duration> {
        self.review_hold_started.map(|started| REVIEW_HOLD_MAX.saturating_sub(started.elapsed()).max(std::time::Duration::from_millis(16)))
    }

    /// True while `WorldGpu` is within its bounded cold-open initial hold window (`GPU-02`).
    pub(crate) fn is_holding_cold_open(&self) -> bool {
        self.holding_cold_open
    }

    /// Remaining wall-clock duration on an active cold-open initial hold window, if any (`GPU-02`).
    pub(crate) fn initial_hold_remaining(&self) -> Option<std::time::Duration> {
        self.initial_hold_started
            .filter(|_| self.holding_cold_open)
            .map(|started| GPU_INITIAL_HOLD_MAX.saturating_sub(started.elapsed()).max(std::time::Duration::from_millis(16)))
    }

    #[cfg(test)]
    pub(crate) fn expire_initial_hold_for_test(&mut self) {
        self.initial_hold_started = Some(web_time::Instant::now() - GPU_INITIAL_HOLD_MAX - std::time::Duration::from_millis(10));
    }

    #[cfg(test)]
    pub(crate) fn last_frame_queue_submits(&self) -> usize {
        self.last_frame_queue_submits
    }

    #[inline]
    const fn max_fallback_child_quads_per_frame(&self) -> usize {
        if self.conservative { MAX_FALLBACK_CHILD_QUADS_PER_FRAME_CONSERVATIVE } else { MAX_FALLBACK_CHILD_QUADS_PER_FRAME_DESKTOP }
    }

    /// Resolve the active target LOD using the presenter's hysteresis state so
    /// `LiveTileBrush` and `present_interactive_layers` always target the exact same LOD.
    pub fn target_lod(&self, view: &Viewport, density: f32) -> Result<u8> {
        let max_vis = self.atlas.effective_max_visible_tiles(self.budget.max_visible_tiles, self.budget.cpu_cache_bytes, self.atlas.active_populated_layers());
        select_target_lod(view, density, max_vis, self.last_lod).map_err(|e| e.to_string())
    }

    pub fn purge_slots(&mut self) {
        let sg = self.last_scope_gen;
        self.atlas.reset_scope(sg);
        if let Some(rt) = self.brush_gpu.as_mut() {
            rt.purge_pools();
        }
        self.last_canvas_scope = None;
        self.last_lod = None;
        self.last_zoom_sample = None;
        self.rapid_zoom_prefetch_frames = 0;
        self.last_presented_view = None;
        self.last_density_bits = 0;
        self.last_patch_assets_gen = 0;
        self.last_rendered_clean_static = false;
        self.last_stack = None;
        self.last_static_baked_total = 0;
        self.pending_overview_uploads = false;
        self.held_review_frames = 0;
        self.review_hold_started = None;
        self.initial_hold_started = None;
        self.has_presented_canvas = false;
        self.holding_cold_open = false;
        self.scope_transition_hold_armed = false;
        self.last_layer_edit_seqs = [0; LAYER_COUNT];
        self.last_world_rev = 0;
        self.last_visible_objects = 0;
        self.last_total_objects = 0;
        self.live_blend_handoff.clear();
        self.pinned_overview_tiles.clear();
    }

    fn record_live_blend_handoff(&mut self, key: LayerTileKey, edit_seq: u64) {
        if !self.live_blend_handoff.contains_key(&key)
            && self.live_blend_handoff.len() >= MAX_LIVE_BLEND_HANDOFF_TILES
            && let Some(evict) = self.live_blend_handoff.iter().min_by_key(|&(&k, &seq)| (seq, k)).map(|(&k, _)| k)
        {
            self.live_blend_handoff.remove(&evict);
        }
        self.live_blend_handoff.insert(key, edit_seq);
    }

    fn reset_scope_if_changed(&mut self, scope_gen: u64, canvas_scope: Option<(u64, [u8; 32], photocraft_engine::scene::CanvasId)>) {
        if self.last_scope_gen == scope_gen {
            return;
        }
        let same_canvas_scope = self.last_canvas_scope.is_some() && self.last_canvas_scope == canvas_scope;
        self.atlas.reset_scope(scope_gen);
        if let Some(rt) = self.brush_gpu.as_mut() {
            rt.reset_scope(same_canvas_scope);
        }
        self.last_scope_gen = scope_gen;
        self.last_canvas_scope = canvas_scope;
        self.last_lod = None;
        self.last_zoom_sample = None;
        self.rapid_zoom_prefetch_frames = 0;
        if same_canvas_scope {
            // GPU-AUD-01: arm bounded post-scope framebuffer hold for same-canvas transitions
            // (e.g. Exit review: Review -> Live) so Frame 0 does not clear accum_a to solid white.
            self.scope_transition_hold_armed = self.has_presented_canvas;
            self.initial_hold_started = None;
            self.holding_cold_open = false;
        } else {
            self.last_presented_view = None;
            self.initial_hold_started = None;
            self.has_presented_canvas = false;
            self.holding_cold_open = false;
            self.scope_transition_hold_armed = false;
        }
        self.last_density_bits = 0;
        self.last_patch_assets_gen = 0;
        self.last_rendered_clean_static = false;
        self.last_stack = None;
        self.last_static_baked_total = 0;
        self.pending_overview_uploads = false;
        self.held_review_frames = 0;
        self.review_hold_started = None;
        self.last_layer_edit_seqs = [0; LAYER_COUNT];
        self.last_world_rev = 0;
        self.last_visible_objects = 0;
        self.last_total_objects = 0;
        self.live_blend_handoff.clear();
        self.pinned_overview_tiles.clear();
    }

    fn update_rapid_zoom_prefetch(&mut self, view: &Viewport, prev_lod: Option<u8>, target_lod: u8) -> bool {
        let rapid_zoom = self.last_zoom_sample.is_some_and(|(prev_depth, prev_zoom)| {
            prev_depth != view.camera.region.depth
                || (prev_zoom > 0.0 && (view.camera.zoom / prev_zoom >= 1.25 || prev_zoom / view.camera.zoom >= 1.25))
                || prev_lod.is_some_and(|p| p != target_lod)
        });
        self.rapid_zoom_prefetch_frames = if rapid_zoom { 4 } else { self.rapid_zoom_prefetch_frames.saturating_sub(1) };
        self.last_zoom_sample = Some((view.camera.region.depth, view.camera.zoom));
        rapid_zoom || self.rapid_zoom_prefetch_frames > 0
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn sync_overview_pins(
        &mut self,
        mgr: &mut WorldTileManager,
        visible_layer_mask: u8,
        hidden_layers_mask: u8,
        scope_gen: u64,
        patch_assets_gen: u64,
        frame: u64,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
    ) -> Result<()> {
        let _ = self.sync_overview_pins_with_uploads(
            mgr,
            visible_layer_mask,
            hidden_layers_mask,
            scope_gen,
            patch_assets_gen,
            frame,
            true,
            uploads,
            static_uploads_used,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_overview_pins_with_uploads(
        &mut self,
        mgr: &mut WorldTileManager,
        visible_layer_mask: u8,
        hidden_layers_mask: u8,
        scope_gen: u64,
        patch_assets_gen: u64,
        frame: u64,
        allow_uploads: bool,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
    ) -> Result<bool> {
        self.atlas.set_overview_pin_cap(mgr.overview_pin_cap());
        let desired_overview = mgr.overview_tiles_for_layers_cached(visible_layer_mask);
        let unpin: Vec<LayerTileKey> = self.pinned_overview_tiles.difference(&desired_overview).copied().collect();
        for okey in unpin {
            self.atlas.mark_overview_pinned(okey.layer, okey.tile, scope_gen, false);
            self.pinned_overview_tiles.remove(&okey);
        }
        let mut still_pending = false;
        for &okey in &desired_overview {
            let allow_stale_root = okey.tile.lod == MAX_TILE_LOD;
            let mut has_resident_stale_root = false;
            if let Some((_, meta)) = self.atlas.peek_slot(LayerTileSlotKey { layer_id: okey.layer, tile: okey.tile, dynamic: false })
                && meta.scope_gen == scope_gen
                && is_gpu_satisfied(meta.origin, meta.pending_assets)
            {
                let valid = mgr.is_layer_tile_valid_at(okey, meta.validated_seq);
                if valid || allow_stale_root {
                    if self.atlas.mark_overview_pinned(okey.layer, okey.tile, scope_gen, true) {
                        self.pinned_overview_tiles.insert(okey);
                    }
                    if valid {
                        continue;
                    }
                    has_resident_stale_root = true;
                }
            }
            if !allow_uploads {
                continue;
            }
            if let Some(cpu_tile) =
                mgr.get_valid_layer_tile(okey).or_else(|| (allow_stale_root && !has_resident_stale_root).then(|| mgr.get_any_layer_tile(okey)).flatten())
                && cpu_tile.pending_assets == 0
                && let Some(rgba8) = cpu_tile.rgba8
            {
                if *static_uploads_used >= self.budget.max_uploads_per_frame {
                    still_pending = true;
                    continue;
                }
                if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                    key: LayerTileSlotKey { layer_id: okey.layer, tile: okey.tile, dynamic: false },
                    kind: LayerSlotKind::CoarseFallback,
                    origin: SlotOrigin::CpuStatic,
                    validated_seq: cpu_tile.validated_seq,
                    scope_gen,
                    frame,
                    hidden_layers_mask,
                })? {
                    self.atlas.set_pending_assets(slot, cpu_tile.pending_assets, patch_assets_gen);
                    uploads.push(PendingUpload { slot, rgba8 });
                    *static_uploads_used += 1;
                    if self.atlas.mark_overview_pinned(okey.layer, okey.tile, scope_gen, true) {
                        self.pinned_overview_tiles.insert(okey);
                    }
                }
            }
        }
        Ok(still_pending)
    }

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

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn present_interactive_with_blend(
        &mut self,
        mgr: &mut WorldTileManager,
        view: &Viewport,
        density: f32,
        elapsed_ms: u64,
        previews: &[SharedStroke],
        live_tile_brush: Option<&mut LiveTileBrush>,
        live_blend: Option<LiveBlendInput<'_>>,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        retain_stale_for_review: bool,
    ) -> Result<egui::TextureId> {
        let hidden = if retain_stale_for_review { 0 } else { mgr.hidden_layers() };
        let stack = mgr.scene().map_or_else(LayerStackSpec::default, |s| LayerStackSpec::from_world(s.world(), hidden, None, None));
        let active_layer = live_blend.map(|lb| lb.preview.layer).or_else(|| previews.first().map(|p| p.stroke.layer)).unwrap_or(0);
        self.present_interactive_layers(
            mgr,
            InteractivePresentParams {
                view,
                density,
                elapsed_ms,
                stack: &stack,
                active_layer,
                previews,
                live_tile_brush,
                live_blend,
                overlay: None,
                retain_stale_for_review,
            },
            resolve_media,
        )
    }

    /// Non-blocking multi-layer interactive presentation (`TRL-07` + `TRL-09-A`):
    /// - Resolves each visible layer independently against `PerLayerTileAtlas` (skipping hidden
    ///   and empty layers in 0 ms with zero CPU bakes).
    /// - Synthesizes exact `2:1` dyadic coarse tiles on GPU (`CompleteMip` authoritative up to
    ///   depth 3; `PartialMip` queues single-parent CPU backfill; `1.5625×` boundaries skip mip).
    /// - Runs `O(depth)` ascending-LOD upward mip propagation on newly uploaded tiles.
    /// - Composites visible layers bottom-to-top over white paper with all 16 W3C blend modes
    ///   and active-layer `LayerOverlayInput` (`PREMULTIPLIED_ALPHA_BLENDING` / `SOURCE_ATOP_BLENDING`).
    #[cfg(test)]
    pub(crate) fn present_interactive_layers(
        &mut self,
        mgr: &mut WorldTileManager,
        params: InteractivePresentParams<'_>,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<egui::TextureId> {
        self.present_interactive_layers_with_ring(mgr, params, &mut [], resolve_media)
    }

    /// Multi-slot `LiveTileBrushRing` variant of `present_interactive_layers` (`SKIP24-02` / `GPU-06`).
    /// Combines `params.live_tile_brush` (if any) with all active + retained ring brushes in
    /// `extra_live_brushes` so back-to-back strokes on overlapping or separate tiles/layers reuse
    /// pre-computed dabs and tile rasters without dropping to async dynamic rebuilds.
    pub(crate) fn present_interactive_layers_with_ring(
        &mut self,
        mgr: &mut WorldTileManager,
        mut params: InteractivePresentParams<'_>,
        extra_live_brushes: &mut [&mut LiveTileBrush],
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<egui::TextureId> {
        let view = params.view;
        let density = params.density;
        let elapsed_ms = params.elapsed_ms;
        let stack = params.stack;
        let previews = params.previews;
        let live_blend = params.live_blend;
        let retain_stale_for_review = params.retain_stale_for_review;

        let size = match self.validate_frame_inputs(view, density, previews) {
            Ok(s) => s,
            Err(e) => {
                if !self.health.is_ok() {
                    self.on_device_fault(mgr);
                }
                return Err(e);
            }
        };
        let scope_gen = mgr.scope_gen();
        self.reset_scope_if_changed(scope_gen, mgr.canvas_scope_id());
        self.frame_counter = self.frame_counter.saturating_add(1);
        let frame = self.frame_counter;
        self.atlas.begin_frame(frame);
        self.fallback_cold_probes_remaining = MAX_FALLBACK_COLD_PROBES_PER_FRAME;
        #[cfg(test)]
        {
            self.fallback_spatial_queries = 0;
            self.last_frame_queue_submits = 0;
        }
        let hidden_layers_mask = stack.hidden_mask();
        let visible_layer_mask = stack.visible_mask();
        let patch_assets_gen = mgr.patch_assets_gen();

        // Drain completed worker static AND async dynamic tiles into per-layer CPU caches.
        let completed_static = mgr.poll_completed();
        let mut uploaded_static_for_mip: Vec<(u8, TileKey)> = Vec::new();
        for (lkey, cached) in &completed_static {
            if cached.rgba8.is_none() && cached.pending_assets == 0 {
                self.atlas.mark_empty(lkey.layer, lkey.tile, cached.validated_seq);
                uploaded_static_for_mip.push((lkey.layer, lkey.tile));
            }
        }

        // Poll non-blocking async GPU brush readbacks (`TRL-09-B` / `TRL-CHK` / `REV-01`)
        // BEFORE per-frame planning so newly ingested CPU cache tiles & checkpoints are visible.
        let mut gpu_readbacks_drained = 0u64;
        if let Some(rt) = self.brush_gpu.as_mut() {
            let (rb8, rb16) = rt.baker.poll_readbacks(&self.rs.device, mgr, &mut self.atlas, scope_gen, &mut uploaded_static_for_mip);
            gpu_readbacks_drained = rb8.saturating_add(rb16);
            rt.baker.begin_frame();
            if let Some(assets) = rt.assets.as_mut() {
                assets.begin_batch();
            }
        }

        let any_layer_seq_changed = self.sync_layer_edit_seqs_and_undo(mgr, retain_stale_for_review);
        if any_layer_seq_changed {
            self.review_hold_started = None;
            self.held_review_frames = 0;
        }

        let populated_visible_layers =
            mgr.scene().map_or(1, |s| (0..LAYER_COUNT).filter(|&l| (visible_layer_mask & (1u8 << l)) != 0 && s.layer_object_count(l as u8) > 0).count().max(1));
        self.atlas.set_active_populated_layers(populated_visible_layers);
        let effective_max_visible =
            self.atlas.effective_max_visible_tiles(self.budget.max_visible_tiles, self.budget.cpu_cache_bytes, populated_visible_layers);

        let prev_lod = self.last_lod;
        let target_lod = select_target_lod(view, density, effective_max_visible, prev_lod).map_err(|e| e.to_string())?;
        self.last_lod = Some(target_lod);
        let prefetch_parents = self.update_rapid_zoom_prefetch(view, prev_lod, target_lod);
        let visible = visible_tiles(view, target_lod, effective_max_visible).map_err(|e| e.to_string())?;

        let use_gpu_brush = self.gpu_brush_active();
        mgr.set_gpu_brush_active(use_gpu_brush);
        let mut live_brushes: Vec<&mut LiveTileBrush> = Vec::with_capacity(extra_live_brushes.len().saturating_add(1));
        if let Some(primary) = params.live_tile_brush.take() {
            live_brushes.push(primary);
        }
        for lb in extra_live_brushes.iter_mut() {
            let sid = lb.stroke_id();
            if !live_brushes.iter().any(|existing| existing.stroke_id() == sid) {
                live_brushes.push(&mut **lb);
            }
        }
        let has_any_live_brushes = !live_brushes.is_empty();
        let local_brush_meta = self.sync_live_brushes_for_frame(use_gpu_brush, target_lod, previews, stack, &mut live_brushes);
        let live_blend_layer = live_blend.map(|lb| lb.preview.layer);

        preregister_visible_anim_frames(mgr, view, elapsed_ms, resolve_media)?;
        let dynamic_items = collect_dynamic_items(mgr, view, previews, elapsed_ms)?;

        // When GPU live brush engine (`PERF-09B`) is inactive (WebGL2/compute-less/test toggle),
        // prepare CPU live brush tiles up front across all active + retained ring slots.
        if !use_gpu_brush {
            prepare_local_brush_tiles(
                mgr,
                &visible,
                visible_layer_mask,
                LocalBrushPrep { meta: &local_brush_meta, live_blend, dynamic_items: &dynamic_items },
                &mut live_brushes,
            )?;
        }

        for q in &mut self.layer_quads {
            q.clear();
        }
        let mut state = InteractiveFrameState {
            uploads: Vec::new(),
            mip_dispatches: Vec::new(),
            mip_dispatched_keys: BTreeSet::new(),
            gpu_satisfied: BTreeSet::new(),
            gpu_deferred: BTreeSet::new(),
            gpu_baked_this_frame: false,
            missing_no_fallback: Vec::new(),
            active_async_set: BTreeSet::new(),
            async_jobs_to_schedule: Vec::new(),
            uploaded_static_for_mip,
            layer_has_overlap: [false; LAYER_COUNT],
            static_uploads_used: 0,
            async_dyn_uploads_used: 0,
            fallback_tiles: 0,
            pending_tiles: 0,
            anim_pending_tiles: 0,
            pending_assets: 0,
            fallback_child_quads_remaining: self.max_fallback_child_quads_per_frame(),
            any_live_blend_tiles: false,
            any_local_brush_tiles: false,
        };

        // Phase 1: purge empty layers, classify per-layer dynamic vs static tiles, and run
        // GPU live-brush (`PERF-09B`) or CPU fallback live-blend / local-brush overlays immediately.
        let mut classified = self.classify_and_present_layer_overlays(
            mgr,
            OverlayPhaseCtx {
                view,
                stack,
                scope_gen,
                frame,
                elapsed_ms,
                hidden_layers_mask,
                patch_assets_gen,
                active_layer: params.active_layer,
                retain_stale_for_review,
                local_meta: &local_brush_meta,
                live_blend_layer,
                live_blend,
                previews,
                dynamic_items: &dynamic_items,
                use_gpu_live: use_gpu_brush,
            },
            &mut live_brushes,
            &visible,
            resolve_media,
            &mut state,
        )?;

        let frame_local_brushes: Vec<FrameLocalBrush<'_>> = local_brush_meta
            .iter()
            .filter_map(|m| live_brushes.get(m.idx).map(|lb| FrameLocalBrush { id: m.id, layer: m.layer, is_erase: m.is_erase, brush: Some(&**lb) }))
            .collect();
        let fctx = InteractiveFrameCtx {
            view,
            scope_gen,
            frame,
            elapsed_ms,
            hidden_layers_mask,
            patch_assets_gen,
            retain_stale_for_review,
            local_brushes: &frame_local_brushes,
            dynamic_items: &dynamic_items,
        };

        // Phase 2a + 2b: zero-alloc resident pin pass followed by tile-major (center-out) fair
        // allocation & GPU static baking (`TRL-09-B`) across all visible layers (`SKIP-02`).
        self.present_fair_visible_tiles(mgr, &fctx, &visible, &mut classified, resolve_media, &mut state)?;

        // 5. TRL-09-A O(depth) upward mip propagation for newly uploaded/baked/cleared fine tiles.
        self.propagate_upward_mips(mgr, scope_gen, frame, hidden_layers_mask, patch_assets_gen, &visible, &mut state)?;

        // 6. Fast path for settled unchanged static frames (`IRFP-03`): skip dynamic/static
        //    scheduling, overview scans, and GPU passes, returning the already-rendered target.
        let cur_baked_total = mgr.stats().static_tiles_baked_total;
        let gpu_pending_readbacks_pre = self.has_pending_gpu_readbacks();
        let settled_unchanged_frame = self.last_rendered_clean_static
            && self.targets.as_ref().is_some_and(|t| t.size == size)
            && self.last_presented_view.as_ref() == Some(view)
            && self.last_density_bits == density.to_bits()
            && self.last_patch_assets_gen == patch_assets_gen
            && self.last_stack.as_ref() == Some(stack)
            && !any_layer_seq_changed
            && !retain_stale_for_review
            && params.overlay.is_none()
            && previews.is_empty()
            && live_blend.is_none()
            && !has_any_live_brushes
            && dynamic_items.previews.is_empty()
            && dynamic_items.anim_media.is_empty()
            && state.pending_tiles == 0
            && state.fallback_tiles == 0
            && state.missing_no_fallback.is_empty()
            && state.anim_pending_tiles == 0
            && state.pending_assets == 0
            && state.async_jobs_to_schedule.is_empty()
            && state.active_async_set.is_empty()
            && !state.any_local_brush_tiles
            && !state.any_live_blend_tiles
            && state.mip_dispatches.is_empty()
            && completed_static.is_empty()
            && state.uploads.is_empty()
            && !prefetch_parents
            && !self.pending_overview_uploads
            && cur_baked_total == self.last_static_baked_total
            && gpu_readbacks_drained == 0
            && !gpu_pending_readbacks_pre
            && !self.has_queued_gpu_brush_work();

        if settled_unchanged_frame {
            self.held_review_frames = 0;
            self.review_hold_started = None;
            self.holding_cold_open = false;
            self.scope_transition_hold_armed = false;
            self.initial_hold_started = None;
            self.has_presented_canvas = true;
            let id = self.targets.as_ref().and_then(|t| t.present_texture_id(self.last_active_is_b)).ok_or("Missing GPU output target")?;
            let total_vertices: usize = self.layer_quads.iter().map(TileQuadBatch::vertex_count).sum();
            let total_indices: usize = self.layer_quads.iter().map(|q| q.index_count() as usize).sum();
            let mut st = Stats {
                vertices: total_vertices,
                indices: total_indices,
                layers: 0,
                texture_bytes: u64::from(size[0]) * u64::from(size[1]) * 4,
                uploaded_asset_bytes: 0,
                pending_assets: 0,
                tile_array_bytes: self.atlas.vram_bytes(),
                visible_tiles: visible.len(),
                resident_tiles: self.atlas.resident_count(),
                fallback_tiles: 0,
                pending_tiles: 0,
                anim_pending_tiles: 0,
                uploads_this_frame: 0,
                target_lod,
                is_refining: false,
                gpu_pages: self.atlas.current_pages(),
                mip_syntheses_this_frame: 0,
                mip_syntheses_total: self.mip_syntheses_total,
                layer_passes: 0,
                ..Default::default()
            };
            self.fill_gpu_brush_stats(&mut st);
            self.stats = st;
            if let Some(fault) = self.health.fault() {
                self.on_device_fault(mgr);
                return Err(fault.to_string());
            }
            return Ok(id);
        }

        // Schedule async dynamic per-layer jobs (animated media / peer previews).
        if !state.async_jobs_to_schedule.is_empty() || !state.active_async_set.is_empty() {
            if !fctx.local_brushes.is_empty() {
                let peer_only: Vec<SharedStroke> = previews.iter().filter(|p| !fctx.is_local_brush_id(p.stroke.id)).cloned().collect();
                mgr.schedule_dynamic_layer_tiles(state.active_async_set, &state.async_jobs_to_schedule, &peer_only);
            } else {
                mgr.schedule_dynamic_layer_tiles(state.active_async_set, &state.async_jobs_to_schedule, previews);
            }
        } else {
            mgr.schedule_dynamic_layer_tiles(state.active_async_set, &state.async_jobs_to_schedule, &[]);
        }

        let pure_metadata_frame =
            self.last_presented_view.as_ref() == Some(view) && !any_layer_seq_changed && self.last_stack.as_ref().is_some_and(|prev| prev != stack);
        let settled_pure_metadata_frame = pure_metadata_frame
            && state.pending_tiles == 0
            && state.missing_no_fallback.is_empty()
            && state.anim_pending_tiles == 0
            && state.async_jobs_to_schedule.is_empty()
            && !state.any_local_brush_tiles
            && !state.any_live_blend_tiles
            && previews.is_empty()
            && live_blend.is_none()
            && !has_any_live_brushes
            && state.mip_dispatches.is_empty()
            && completed_static.is_empty()
            && state.uploads.is_empty()
            && gpu_readbacks_drained == 0
            && !prefetch_parents;
        let defer_prefetch_for_mip = self.brush_gpu.as_ref().is_some_and(|rt| rt.defer_prefetch_after_mip_bake);
        let allow_prefetch = !pure_metadata_frame
            && !state.any_local_brush_tiles
            && !state.any_live_blend_tiles
            && state.mip_dispatches.is_empty()
            && !defer_prefetch_for_mip
            && !prev_lod.is_some_and(|p| target_lod > p);

        if !settled_pure_metadata_frame {
            // 7. Mark resident or fully fine-covered dyadic ancestors (`1..=MAX_AUTHORITATIVE_MIP_DEPTH`)
            //    as `gpu_satisfied` so editing a fine tile or settling fine quadrants cancels/skips
            //    redundant CPU coarse/overview bakes and lets O(depth) GPU mip synthesis own them.
            self.mark_gpu_mip_covered_ancestors(mgr, scope_gen, visible_layer_mask, target_lod, &visible, &mut state.gpu_satisfied);

            // Exclude tiles deferred purely due to the per-frame GPU bake budget so CPU workers
            // do NOT spin at 100% CPU baking tiles GPU will finish in the next 1-3 frames (`TRL-09-B`).
            let mut schedule_gpu_satisfied = std::mem::take(&mut state.gpu_satisfied);
            schedule_gpu_satisfied.extend(state.gpu_deferred.iter().copied());

            // Schedule static per-layer jobs (skipping hidden layers, empty tiles, and `gpu_satisfied`).
            let mut static_schedule = visible.clone();
            if prefetch_parents
                && !state.any_local_brush_tiles
                && !state.any_live_blend_tiles
                && !state.gpu_baked_this_frame
                && state.gpu_deferred.is_empty()
                && let Ok(vrect) = viewport_world_rect(view)
            {
                enqueue_rapid_zoom_parents(
                    mgr,
                    &self.atlas,
                    scope_gen,
                    visible_layer_mask,
                    target_lod,
                    &visible,
                    &schedule_gpu_satisfied,
                    vrect,
                    &mut static_schedule,
                );
            }
            let stale_same_lod: BTreeSet<LayerTileKey> = state
                .missing_no_fallback
                .iter()
                .copied()
                .filter(|&lkey| {
                    self.atlas
                        .peek_slot(LayerTileSlotKey { layer_id: lkey.layer, tile: lkey.tile, dynamic: false })
                        .is_some_and(|(_, m)| m.scope_gen == scope_gen)
                        || self.atlas.peek_slot(LayerTileSlotKey { layer_id: lkey.layer, tile: lkey.tile, dynamic: true }).is_some_and(|(_, m)| {
                            m.scope_gen == scope_gen
                                && !m.erase_provisional
                                && !self.atlas.is_superseded_by_empty(lkey.layer, lkey.tile, scope_gen, m.validated_seq)
                        })
                })
                .collect();
            mgr.schedule_view_layers(&ScheduleViewRequest {
                view,
                target_lod,
                active_layer: params.active_layer,
                visible_layer_mask,
                visible_tiles: &static_schedule,
                gpu_satisfied: &schedule_gpu_satisfied,
                missing_no_fallback: &state.missing_no_fallback,
                stale_same_lod: &stale_same_lod,
                allow_prefetch,
            });

            // 8. Pin & upload available overview tiles for fast zoom-out backdrop coverage.
            //    Pure layer-metadata mutations (hide/unhide, opacity, blend mode, reorder) on a
            //    settled view update pin flags on resident slots only and perform 0 CPU->GPU uploads.
            let allow_overview_uploads = !pure_metadata_frame
                && (self.last_presented_view.as_ref() != Some(view)
                    || any_layer_seq_changed
                    || !completed_static.is_empty()
                    || cur_baked_total != self.last_static_baked_total
                    || self.pending_overview_uploads);
            let still_pending_overview = self.sync_overview_pins_with_uploads(
                mgr,
                visible_layer_mask,
                hidden_layers_mask,
                scope_gen,
                patch_assets_gen,
                frame,
                allow_overview_uploads,
                &mut state.uploads,
                &mut state.static_uploads_used,
            )?;
            if allow_overview_uploads {
                self.pending_overview_uploads = still_pending_overview;
                self.last_static_baked_total = cur_baked_total;
            }
        }
        if pure_metadata_frame && self.last_stack.is_some_and(|prev| (visible_layer_mask & !prev.visible_mask()) != 0) {
            self.pending_overview_uploads = true;
        }
        self.last_stack = Some(*stack);

        // 9. Submit uploads + mip dispatches + multi-layer GPU compositor passes.
        //    When `uploads.len() <= staging_slots` (`GPU-05`), encode uploads inline into the same
        //    `CommandEncoder` as `render_layer_stack` / review mip pass for a single `queue.submit()`.
        let uploads_count = state.uploads.len();
        let inline_uploads: &[PendingUpload] = if uploads_count <= self.staging_slots {
            &state.uploads
        } else {
            self.upload_pending_tiles(&state.uploads)?;
            &[]
        };

        let mip_count = state.mip_dispatches.len();
        self.mip_syntheses_total = self.mip_syntheses_total.saturating_add(mip_count as u64);

        let incomplete = state.pending_tiles > 0 || state.fallback_tiles > 0 || (state.anim_pending_tiles > 0 && state.pending_assets == 0);
        let view_and_target_match = self.targets.as_ref().is_some_and(|t| t.size == size) && self.last_presented_view.as_ref() == Some(view);
        let can_hold_review = if retain_stale_for_review && incomplete && view_and_target_match {
            let started = *self.review_hold_started.get_or_insert_with(web_time::Instant::now);
            started.elapsed() < REVIEW_HOLD_MAX
        } else {
            if !retain_stale_for_review || !incomplete || !view_and_target_match {
                self.review_hold_started = None;
            }
            false
        };
        let can_hold_post_scope = if self.scope_transition_hold_armed && !retain_stale_for_review && incomplete && view_and_target_match {
            let started = *self.initial_hold_started.get_or_insert_with(web_time::Instant::now);
            started.elapsed() < GPU_INITIAL_HOLD_MAX
        } else {
            false
        };
        let cold_initial_open = !self.has_presented_canvas && !retain_stale_for_review;
        let can_hold_cold_open = if cold_initial_open && incomplete {
            let started = *self.initial_hold_started.get_or_insert_with(web_time::Instant::now);
            started.elapsed() < GPU_INITIAL_HOLD_MAX
        } else {
            false
        };

        let (id, layer_passes) = if can_hold_review {
            self.last_rendered_clean_static = false;
            self.holding_cold_open = false;
            self.scope_transition_hold_armed = false;
            self.hold_review_frame_and_run_mips(mgr, inline_uploads, &state.mip_dispatches)?
        } else if can_hold_post_scope {
            // GPU-AUD-01: keep the retained same-canvas framebuffer intact while post-scope Live
            // tiles upload (bounded by GPU_INITIAL_HOLD_MAX) instead of clearing accum_a to white.
            self.last_rendered_clean_static = false;
            self.holding_cold_open = true;
            self.hold_review_frame_and_run_mips(mgr, inline_uploads, &state.mip_dispatches)?
        } else {
            self.held_review_frames = 0;
            if !retain_stale_for_review || !incomplete || !view_and_target_match {
                self.review_hold_started = None;
            }
            self.scope_transition_hold_armed = false;
            self.holding_cold_open = can_hold_cold_open;
            if !can_hold_cold_open {
                self.has_presented_canvas = true;
                self.initial_hold_started = None;
            }
            let has_overlay = params.overlay.is_some();
            let res = self.render_layer_stack(Some(mgr), size, stack, &state.layer_has_overlap, params.overlay, inline_uploads, &state.mip_dispatches)?;
            let gpu_pending_after = self.has_pending_gpu_readbacks();
            self.last_presented_view = Some(view.clone());
            self.last_density_bits = density.to_bits();
            self.last_patch_assets_gen = patch_assets_gen;
            self.last_rendered_clean_static = !has_overlay
                && !can_hold_cold_open
                && allow_prefetch
                && previews.is_empty()
                && live_blend.is_none()
                && !has_any_live_brushes
                && dynamic_items.previews.is_empty()
                && dynamic_items.anim_media.is_empty()
                && !retain_stale_for_review
                && state.pending_tiles == 0
                && state.fallback_tiles == 0
                && state.missing_no_fallback.is_empty()
                && state.anim_pending_tiles == 0
                && state.pending_assets == 0
                && state.async_jobs_to_schedule.is_empty()
                && !prefetch_parents
                && !gpu_pending_after
                && !state.gpu_baked_this_frame
                && state.gpu_deferred.is_empty();
            res
        };

        let gpu_pending_readbacks = self.has_pending_gpu_readbacks();
        if let Some(rt) = self.brush_gpu.as_mut() {
            if !state.mip_dispatches.is_empty() && gpu_pending_readbacks {
                rt.defer_prefetch_after_mip_bake = true;
            } else if !gpu_pending_readbacks {
                rt.defer_prefetch_after_mip_bake = false;
            }
        }
        let total_vertices: usize = self.layer_quads.iter().map(TileQuadBatch::vertex_count).sum();
        let total_indices: usize = self.layer_quads.iter().map(|q| q.index_count() as usize).sum();
        let mut st = Stats {
            vertices: total_vertices,
            indices: total_indices,
            layers: layer_passes,
            texture_bytes: u64::from(size[0]) * u64::from(size[1]) * 4,
            uploaded_asset_bytes: 0,
            pending_assets: state.pending_assets,
            tile_array_bytes: self.atlas.vram_bytes(),
            visible_tiles: visible.len(),
            resident_tiles: self.atlas.resident_count(),
            fallback_tiles: state.fallback_tiles,
            pending_tiles: state.pending_tiles,
            anim_pending_tiles: state.anim_pending_tiles,
            uploads_this_frame: uploads_count,
            target_lod,
            is_refining: state.pending_tiles > 0 || gpu_pending_readbacks || ((retain_stale_for_review || self.holding_cold_open) && incomplete),
            gpu_pages: self.atlas.current_pages(),
            mip_syntheses_this_frame: mip_count,
            mip_syntheses_total: self.mip_syntheses_total,
            layer_passes,
            ..Default::default()
        };
        self.fill_gpu_brush_stats(&mut st);
        self.stats = st;
        if let Some(fault) = self.health.fault() {
            self.on_device_fault(mgr);
            return Err(fault.to_string());
        }
        Ok(id)
    }

    fn classify_dynamic_layer_tiles(
        mgr: &WorldTileManager,
        octx: &OverlayPhaseCtx<'_>,
        layer_id: u8,
        visible: &[TileKey],
        tile_static_mask: &mut [u8],
        tile_async_mask: &mut [u8],
        active_async_set: &mut BTreeSet<LayerTileKey>,
    ) -> (Vec<TileKey>, Vec<TileKey>, bool) {
        let bit = 1u8 << layer_id;
        let mut layer_blend_tiles: Vec<TileKey> = Vec::new();
        let mut layer_brush_tiles: Vec<TileKey> = Vec::new();
        let mut any_static_or_async = false;
        let has_layer_local = octx.has_local_brush_on_layer(layer_id);
        for (idx, &tile) in visible.iter().enumerate() {
            let phys = tile.physical_rect();
            if octx.live_blend.is_some_and(|lb| lb.preview.layer == layer_id && lb.total_dirty.intersects(&phys)) {
                layer_blend_tiles.push(tile);
                continue;
            }
            let has_peer_or_anim =
                octx.dynamic_items.previews.iter().any(|(l, r, (sid, _))| *l == layer_id && !octx.is_local_brush_id(*sid) && r.intersects(&phys))
                    || octx.dynamic_items.anim_media.iter().any(|(l, r, _)| *l == layer_id && r.intersects(&phys));
            if has_layer_local {
                let mut any_local_hit = false;
                let mut all_noop_on_empty = true;
                for lb in octx.local_meta {
                    if lb.layer == layer_id && octx.dynamic_items.previews.iter().any(|(l, r, (sid, _))| *l == layer_id && *sid == lb.id && r.intersects(&phys))
                    {
                        any_local_hit = true;
                        if !lb.noop_on_empty {
                            all_noop_on_empty = false;
                        }
                    }
                }
                if any_local_hit {
                    let lkey = LayerTileKey::new(tile, layer_id);
                    if !(all_noop_on_empty && !has_peer_or_anim && mgr.is_layer_tile_empty(lkey) && mgr.get_live_blend_layer_handoff(lkey).is_none()) {
                        layer_brush_tiles.push(tile);
                        continue;
                    }
                }
            }
            if has_peer_or_anim {
                if let Some(m) = tile_async_mask.get_mut(idx) {
                    *m |= bit;
                }
                active_async_set.insert(LayerTileKey::new(tile, layer_id));
            } else if let Some(m) = tile_static_mask.get_mut(idx) {
                *m |= bit;
            }
            any_static_or_async = true;
        }
        (layer_blend_tiles, layer_brush_tiles, any_static_or_async)
    }

    #[allow(clippy::too_many_arguments)]
    fn classify_and_present_layer_overlays(
        &mut self,
        mgr: &mut WorldTileManager,
        octx: OverlayPhaseCtx<'_>,
        live_brushes: &mut [&mut LiveTileBrush],
        visible: &[TileKey],
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        state: &mut InteractiveFrameState,
    ) -> Result<ClassifiedLayerTiles> {
        let visible_layers: Vec<u8> = octx.stack.visible_layers_bottom_to_top().map(|(id, _)| id).collect();
        let mut layer_seqs = [0u64; LAYER_COUNT];
        let mut tile_static_mask: Vec<u8> = vec![0u8; visible.len()];
        let mut tile_async_mask: Vec<u8> = vec![0u8; visible.len()];
        let mut active_layers: Vec<u8> = Vec::with_capacity(visible_layers.len());

        for &layer_id in &visible_layers {
            let layer_seq = mgr.layer_edit_seq(layer_id);
            if let Some(slot) = layer_seqs.get_mut(usize::from(layer_id)) {
                *slot = layer_seq;
            }
            let scene_has_layer = mgr.scene().is_some_and(|s| s.layer_object_count(layer_id) > 0);
            let has_layer_dynamic = octx.live_blend_layer == Some(layer_id)
                || octx.has_local_brush_on_layer(layer_id)
                || octx.dynamic_items.previews.iter().any(|(l, _, _)| *l == layer_id)
                || octx.dynamic_items.anim_media.iter().any(|(l, _, _)| *l == layer_id);
            if !scene_has_layer
                && !has_layer_dynamic
                && !visible.iter().any(|&t| {
                    let lk = LayerTileKey::new(t, layer_id);
                    mgr.get_live_blend_layer_handoff(lk).is_some() || self.live_blend_handoff.contains_key(&lk)
                })
            {
                self.atlas.purge_layer_slots(layer_id);
                self.pinned_overview_tiles.retain(|k| k.layer != layer_id);
                self.live_blend_handoff.retain(|k, _| k.layer != layer_id);
                continue;
            }
            if !has_layer_dynamic {
                let bit = 1u8 << layer_id;
                for mask in &mut tile_static_mask {
                    *mask |= bit;
                }
                active_layers.push(layer_id);
                continue;
            }

            let (layer_blend_tiles, layer_brush_tiles, any_static_or_async) =
                Self::classify_dynamic_layer_tiles(mgr, &octx, layer_id, visible, &mut tile_static_mask, &mut tile_async_mask, &mut state.active_async_set);
            if any_static_or_async {
                active_layers.push(layer_id);
            }

            if let Some(lb) = octx.live_blend
                && !layer_blend_tiles.is_empty()
            {
                state.any_live_blend_tiles = true;
                let bp = self.present_live_blend_layer_tiles(
                    mgr,
                    LayerLiveBlendCtx {
                        layer_id,
                        view: octx.view,
                        scope_gen: octx.scope_gen,
                        layer_seq,
                        frame: octx.frame,
                        elapsed_ms: octx.elapsed_ms,
                        hidden_layers_mask: octx.hidden_layers_mask,
                        tiles: &layer_blend_tiles,
                        dynamic_items: octx.dynamic_items,
                        live_blend: lb,
                        previews: octx.previews,
                    },
                    resolve_media,
                    &mut state.uploads,
                )?;
                state.pending_assets = state.pending_assets.saturating_add(bp);
            }

            if !layer_brush_tiles.is_empty() && octx.has_local_brush_on_layer(layer_id) {
                state.any_local_brush_tiles = true;
                let lc = self.present_local_brush_ring_layer_tiles_gpu_or_cpu(
                    mgr,
                    &octx,
                    layer_id,
                    layer_seq,
                    &layer_brush_tiles,
                    live_brushes,
                    resolve_media,
                    state,
                )?;
                state.pending_assets = state.pending_assets.saturating_add(lc.pending_assets);
                state.anim_pending_tiles = state.anim_pending_tiles.saturating_add(lc.anim_pending_tiles);
                state.pending_tiles = state.pending_tiles.saturating_add(lc.pending_tiles);
            }
        }

        // Order visible layers fairly for tile-major allocation (active layer first, then top-to-bottom).
        let mut fair_layers: Vec<u8> = Vec::with_capacity(active_layers.len());
        if active_layers.contains(&octx.active_layer) {
            fair_layers.push(octx.active_layer);
        }
        for &layer_id in active_layers.iter().rev() {
            if layer_id != octx.active_layer {
                fair_layers.push(layer_id);
            }
        }

        Ok(ClassifiedLayerTiles { layer_seqs, tile_static_mask, tile_async_mask, fair_layers })
    }

    #[allow(clippy::too_many_arguments)]
    fn present_fair_visible_tiles(
        &mut self,
        mgr: &mut WorldTileManager,
        fctx: &InteractiveFrameCtx<'_>,
        visible: &[TileKey],
        classified: &mut ClassifiedLayerTiles,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        state: &mut InteractiveFrameState,
    ) -> Result<()> {
        // Phase 2a: zero-allocation resident/empty pin pass across all visible tiles & layers so
        // every already-resident visible slot stamps `last_frame = frame` BEFORE Phase 2b allocates
        // any new slot (preventing same-frame mutual eviction across visible tiles).
        for (idx, &tile) in visible.iter().enumerate() {
            let smask = classified.tile_static_mask.get(idx).copied().unwrap_or(0);
            let amask = classified.tile_async_mask.get(idx).copied().unwrap_or(0);
            if smask == 0 && amask == 0 {
                continue;
            }
            for &layer_id in &classified.fair_layers {
                let bit = 1u8 << layer_id;
                let layer_seq = classified.layer_seqs.get(usize::from(layer_id)).copied().unwrap_or(0);
                let pass_ctx = TileLayerPassCtx {
                    layer_id,
                    view: fctx.view,
                    scope_gen: fctx.scope_gen,
                    frame: fctx.frame,
                    elapsed_ms: fctx.elapsed_ms,
                    hidden_layers_mask: fctx.hidden_layers_mask,
                    patch_assets_gen: fctx.patch_assets_gen,
                    retain_stale_for_review: fctx.retain_stale_for_review,
                    dynamic_items: fctx.dynamic_items,
                };
                if (smask & bit) != 0 && self.try_present_static_resident_no_alloc(mgr, &pass_ctx, layer_seq, tile, state)? {
                    if let Some(m) = classified.tile_static_mask.get_mut(idx) {
                        *m &= !bit;
                    }
                } else if (amask & bit) != 0
                    && self.try_present_async_dynamic_resident_no_alloc(mgr, &pass_ctx, layer_seq, tile)?
                    && let Some(m) = classified.tile_async_mask.get_mut(idx)
                {
                    *m &= !bit;
                }
            }
        }

        // Phase 2b: tile-major (center-out) fair allocation across all visible layers so uploads,
        // GPU mip syntheses, and fallback child quads are distributed evenly across layers instead
        // of starving upper layers behind bottom layers (`SKIP-02`).
        for (idx, &tile) in visible.iter().enumerate() {
            let smask = classified.tile_static_mask.get(idx).copied().unwrap_or(0);
            let amask = classified.tile_async_mask.get(idx).copied().unwrap_or(0);
            if smask == 0 && amask == 0 {
                continue;
            }
            for &layer_id in &classified.fair_layers {
                let bit = 1u8 << layer_id;
                let layer_seq = classified.layer_seqs.get(usize::from(layer_id)).copied().unwrap_or(0);
                let pass_ctx = TileLayerPassCtx {
                    layer_id,
                    view: fctx.view,
                    scope_gen: fctx.scope_gen,
                    frame: fctx.frame,
                    elapsed_ms: fctx.elapsed_ms,
                    hidden_layers_mask: fctx.hidden_layers_mask,
                    patch_assets_gen: fctx.patch_assets_gen,
                    retain_stale_for_review: fctx.retain_stale_for_review,
                    dynamic_items: fctx.dynamic_items,
                };
                if (smask & bit) != 0 {
                    self.present_single_static_tile_alloc_or_fallback(mgr, &pass_ctx, layer_seq, tile, resolve_media, state)?;
                } else if (amask & bit) != 0 {
                    self.present_single_async_dynamic_tile_alloc_or_fallback(mgr, &pass_ctx, layer_seq, tile, state)?;
                }
            }
        }
        Ok(())
    }

    fn sync_layer_edit_seqs_and_undo(&mut self, mgr: &WorldTileManager, retain_stale_for_review: bool) -> bool {
        let mut cur_layer_seqs = [0u64; LAYER_COUNT];
        let mut changed_layer_mask = 0u8;
        let uninitialized = self.last_layer_edit_seqs == [0; LAYER_COUNT];
        for (l, slot) in cur_layer_seqs.iter_mut().enumerate() {
            let seq = mgr.layer_edit_seq(l as u8);
            *slot = seq;
            if self.last_layer_edit_seqs.get(l).is_some_and(|&prev| prev != 0 && prev != seq) {
                changed_layer_mask |= 1u8 << l;
            }
        }
        let any_layer_seq_changed = changed_layer_mask != 0;
        if let Some(scene) = mgr.scene() {
            let world = scene.world();
            if any_layer_seq_changed || uninitialized || world.revision != self.last_world_rev {
                let vis_count = (0..LAYER_COUNT).map(|l| scene.layer_object_count(l as u8)).fold(0usize, usize::saturating_add);
                let total_count = world.strokes.len().saturating_add(world.media.len()).saturating_add(world.patches.len());
                if !retain_stale_for_review
                    && any_layer_seq_changed
                    && is_undo_or_visibility_edit(world, self.last_world_rev, self.last_visible_objects, self.last_total_objects, vis_count, total_count)
                {
                    // PERF-10: scope Undo/hide dynamic-slot clearing to affected layers only.
                    self.clear_live_blend_handoff_for_layers(changed_layer_mask);
                    self.clear_dynamic_slots_for_layers(changed_layer_mask);
                }
                self.last_world_rev = world.revision;
                self.last_visible_objects = vis_count;
                self.last_total_objects = total_count;
            }
        }
        self.last_layer_edit_seqs = cur_layer_seqs;
        any_layer_seq_changed
    }

    fn mark_gpu_mip_covered_ancestors(
        &self,
        mgr: &WorldTileManager,
        scope_gen: u64,
        visible_layer_mask: u8,
        target_lod: u8,
        visible: &[TileKey],
        gpu_satisfied: &mut BTreeSet<LayerTileKey>,
    ) {
        let visible_set: BTreeSet<TileKey> = visible.iter().copied().collect();
        let mut candidate_ancestors: BTreeSet<TileKey> = BTreeSet::new();
        for &tile in visible {
            if tile.lod != target_lod {
                continue;
            }
            let mut cur = tile;
            for _ in 0..MAX_AUTHORITATIVE_MIP_DEPTH {
                let Some(anc) = cur.dyadic_parent() else {
                    break;
                };
                if !visible_set.contains(&anc) {
                    candidate_ancestors.insert(anc);
                }
                cur = anc;
            }
        }
        for &otile in mgr.overview_tiles() {
            if otile.lod > target_lod && otile.lod <= target_lod.saturating_add(MAX_AUTHORITATIVE_MIP_DEPTH) && !visible_set.contains(&otile) {
                candidate_ancestors.insert(otile);
            }
        }
        if candidate_ancestors.is_empty() {
            return;
        }
        for layer_idx in 0..LAYER_COUNT {
            let layer_id = layer_idx as u8;
            if (visible_layer_mask & (1u8 << layer_id)) == 0 || mgr.scene().is_none_or(|s| s.layer_object_count(layer_id) == 0) {
                continue;
            }
            for &anc in &candidate_ancestors {
                let anc_key = LayerTileKey::new(anc, layer_id);
                if gpu_satisfied.contains(&anc_key) {
                    continue;
                }
                if self.atlas.scope_gen() == scope_gen && self.atlas.empty_seq(layer_id, anc).is_some_and(|seq| mgr.is_layer_tile_valid_at(anc_key, seq)) {
                    continue;
                }
                // Already resident in `atlas` with a satisfied complete origin: upward O(depth) GPU
                // mip propagation updates it automatically when its edited fine child uploads (0
                // coarse CPU bakes). PartialMip / pending-asset slots are never marked satisfied.
                if self
                    .atlas
                    .peek_slot(LayerTileSlotKey { layer_id, tile: anc, dynamic: false })
                    .is_some_and(|(_, m)| m.scope_gen == scope_gen && is_gpu_satisfied(m.origin, m.pending_assets))
                {
                    gpu_satisfied.insert(anc_key);
                    continue;
                }
                if mgr.is_layer_tile_empty(anc_key) {
                    continue;
                }
                // All populated `target_lod` dyadic descendants are already visible or valid in `atlas`:
                // GPU mip pyramid will synthesize this ancestor cleanly on zoom-out (0 coarse CPU bakes).
                if fallback::dyadic_ancestor_fully_covered_in_atlas(mgr, &self.atlas, scope_gen, layer_id, anc, target_lod, &visible_set) {
                    gpu_satisfied.insert(anc_key);
                }
            }
        }
    }

    fn hold_review_frame_and_run_mips(
        &mut self,
        mgr: &mut WorldTileManager,
        inline_uploads: &[PendingUpload],
        mip_dispatches: &[MipDyadicDispatch],
    ) -> Result<(egui::TextureId, usize)> {
        self.held_review_frames = self.held_review_frames.saturating_add(1);
        let has_gpu_brush = self.has_queued_gpu_brush_work();
        if !inline_uploads.is_empty() || !mip_dispatches.is_empty() || has_gpu_brush {
            if !mip_dispatches.is_empty()
                && let Some(targets) = self.targets.as_mut()
            {
                let _ = targets.ensure_mip_scratch(&self.rs.device, &self.rs.queue, self.conservative);
            }
            let mut encoder = self.rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("world review mip pass") });
            if !inline_uploads.is_empty() {
                self.encode_tile_uploads_into(&mut encoder, inline_uploads)?;
            }
            if has_gpu_brush && let Err(err) = self.encode_gpu_brush_passes_into(&mut encoder, Some(mgr)) {
                if let Some(rt) = self.brush_gpu.as_mut() {
                    rt.baker.abort_unsubmitted_readbacks(Some(mgr));
                }
                return Err(err);
            }
            if !mip_dispatches.is_empty()
                && let Some(mip_scratch) = self.targets.as_ref().and_then(|t| t.mip_scratch.as_ref())
                && let Err(err) =
                    self.pipelines.encode_mip_dyadic_batch(&self.rs.device, &mut encoder, &self.tile_load_bind, mip_scratch, &self.tile_array, mip_dispatches)
            {
                if let Some(rt) = self.brush_gpu.as_mut() {
                    rt.baker.abort_unsubmitted_readbacks(Some(mgr));
                }
                return Err(err);
            }
            self.rs.queue.submit([encoder.finish()]);
            if let Some(rt) = self.brush_gpu.as_mut() {
                rt.baker.arm_submitted_readbacks();
            }
            #[cfg(test)]
            {
                self.last_frame_queue_submits = self.last_frame_queue_submits.saturating_add(1);
            }
        }
        let held_id = self.targets.as_ref().and_then(|t| t.present_texture_id(self.last_active_is_b)).ok_or("Missing GPU output target")?;
        Ok((held_id, 0))
    }

    fn touch_resident_static_slot(&mut self, layer_id: u8, tile: TileKey, scope_gen: u64, frame: u64) {
        let skey = LayerTileSlotKey { layer_id, tile, dynamic: false };
        if self.atlas.peek_slot(skey).is_some_and(|(_, m)| m.scope_gen == scope_gen) {
            let _ = self.atlas.get_slot(skey, frame);
        }
    }

    /// Returns `true` when `tile` has a continuously-held (`last_frame + 1 >= frame`) non-provisional
    /// local-brush dynamic slot that is at least as fresh as any resident static slot and has no
    /// strictly fresher valid finer-LOD (`child_lod < tile.lod`) fallback (`LS-03`).
    fn has_recent_brush_dkey_candidate(&self, mgr: &WorldTileManager, layer_id: u8, tile: TileKey, scope_gen: u64, frame: u64) -> bool {
        let skey = LayerTileSlotKey { layer_id, tile, dynamic: false };
        let dkey = LayerTileSlotKey { layer_id, tile, dynamic: true };
        let stat_peek = self.atlas.peek_slot(skey).filter(|(_, m)| m.scope_gen == scope_gen);
        self.atlas.peek_slot(dkey).is_some_and(|(_, dmeta)| {
            dmeta.scope_gen == scope_gen
                && !dmeta.provisional
                && !dmeta.erase_provisional
                && dmeta.last_frame.saturating_add(1) >= frame
                && !self.atlas.is_superseded_by_empty(layer_id, tile, scope_gen, dmeta.validated_seq)
                && stat_peek.is_none_or(|(_, smeta)| dmeta.validated_seq >= smeta.validated_seq)
                && !has_fresher_finer_layer_fallback(mgr, &self.atlas, layer_id, tile, scope_gen, dmeta.validated_seq)
        })
    }

    fn try_present_static_resident_no_alloc(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &TileLayerPassCtx<'_>,
        layer_seq: u64,
        tile: TileKey,
        state: &mut InteractiveFrameState,
    ) -> Result<bool> {
        let layer_id = ctx.layer_id;
        let scope_gen = ctx.scope_gen;
        let frame = ctx.frame;
        let layout = self.atlas.layout();
        let lkey = LayerTileKey::new(tile, layer_id);
        let skey = LayerTileSlotKey { layer_id, tile, dynamic: false };

        if let Some(handoff_rgba) = mgr.get_live_blend_layer_handoff(lkey) {
            let hkey = LayerTileSlotKey { layer_id, tile, dynamic: true };
            let hsig = (Arc::as_ptr(handoff_rgba) as usize as u64) ^ layer_seq.rotate_left(17);
            let reuse = self.atlas.peek_slot(hkey).is_some_and(|(_, m)| {
                m.scope_gen == scope_gen && m.origin == SlotOrigin::PostCommitHandoff && m.dynamic_sig == hsig && m.validated_seq == layer_seq
            });
            if reuse && let Some((slot, _)) = self.atlas.get_slot(hkey, frame) {
                self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                if !mgr.is_layer_tile_exhausted(lkey) {
                    state.pending_tiles += 1;
                }
                return Ok(true);
            }
            return Ok(false);
        }
        if let Some(&rec_seq) = self.live_blend_handoff.get(&lkey)
            && rec_seq == layer_seq
            && let Some((_, dmeta)) = self.atlas.peek_slot(LayerTileSlotKey { layer_id, tile, dynamic: true })
            && dmeta.scope_gen == scope_gen
            && !self.atlas.is_superseded_by_empty(layer_id, tile, scope_gen, dmeta.validated_seq)
            && let Some((slot, _)) = self.atlas.get_slot(LayerTileSlotKey { layer_id, tile, dynamic: true }, frame)
        {
            self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
            if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                batch.push_slot_tile(tile, slot, layout, ctx.view)?;
            }
            if !mgr.is_layer_tile_exhausted(lkey) {
                state.pending_tiles += 1;
            }
            return Ok(true);
        }

        if self.atlas.scope_gen() == scope_gen
            && let Some(eseq) = self.atlas.empty_seq(layer_id, tile)
            && mgr.is_layer_tile_valid_at(lkey, eseq)
        {
            if eseq < layer_seq {
                self.atlas.mark_empty(layer_id, tile, layer_seq);
            }
            state.gpu_satisfied.insert(lkey);
            return Ok(true);
        }

        if let Some((_, meta)) = self.atlas.peek_slot(skey)
            && meta.scope_gen == scope_gen
            && mgr.is_layer_tile_valid_at(lkey, meta.validated_seq)
        {
            if meta.kind == LayerSlotKind::CoarseFallback
                && meta.origin.is_direct_static()
                && let MipPlanOutcome::Synthesize(job) =
                    plan_parent_mip(&self.atlas, layer_id, tile, scope_gen, layer_seq, |lid, t, seq| mgr.is_layer_tile_valid_at(LayerTileKey::new(t, lid), seq))
                && job.authoritative
            {
                // Pin mip input children now and let Phase 2b upgrade via GPU mip if mip budget allows.
                self.pin_mip_job_inputs(&job, frame);
                let _ = self.atlas.get_slot(skey, frame);
                return Ok(false);
            }
            if is_gpu_satisfied(meta.origin, meta.pending_assets)
                && let Some((slot, _)) = self.atlas.get_slot(skey, frame)
            {
                self.live_blend_handoff.remove(&lkey);
                if meta.validated_seq < layer_seq {
                    self.atlas.update_validated_seq(slot, layer_seq);
                }
                state.gpu_satisfied.insert(lkey);
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                return Ok(true);
            }
            if matches!(meta.origin, SlotOrigin::CompleteMip { .. }) && meta.pending_assets == 0 && !mgr.has_valid_layer_tile(lkey) {
                if let Some((slot, _)) = self.atlas.get_slot(skey, frame)
                    && let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id))
                {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                if !mgr.is_layer_tile_exhausted(lkey) {
                    state.pending_tiles += 1;
                }
                return Ok(true);
            }
        }

        if mgr.is_layer_tile_empty(lkey) {
            let transitioned_empty = self.atlas.peek_slot(skey).is_some()
                || self.atlas.scope_gen() != scope_gen
                || self.atlas.empty_seq(layer_id, tile).is_none_or(|seq| !mgr.is_layer_tile_valid_at(lkey, seq));
            self.atlas.mark_empty(layer_id, tile, layer_seq);
            if transitioned_empty {
                state.uploaded_static_for_mip.push((layer_id, tile));
            }
            state.gpu_satisfied.insert(lkey);
            return Ok(true);
        }

        // Pin candidate post-commit local-brush dynamic slot (and resident static slot) in Phase 2a
        // so Phase 2b allocations for other tiles cannot evict them before LS-03 presents them.
        // Gate on recency (`last_frame + 1 >= frame`) and `!has_fresher_finer_layer_fallback` so
        // an ancient pre-zoom `dkey` surviving in Tier 4 never stamps itself or `skey` to `frame`
        // (preserving EW24-02 ancient-slot eviction) and never pins stale art over fresher children.
        if self.has_recent_brush_dkey_candidate(mgr, layer_id, tile, scope_gen, frame) {
            let dkey = LayerTileSlotKey { layer_id, tile, dynamic: true };
            let _ = self.atlas.get_slot(dkey, frame);
            self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
        }
        Ok(false)
    }
    fn present_single_static_tile_alloc_or_fallback(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &TileLayerPassCtx<'_>,
        layer_seq: u64,
        tile: TileKey,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        state: &mut InteractiveFrameState,
    ) -> Result<()> {
        if self.try_present_static_handoff_or_resident(mgr, ctx, layer_seq, tile, state)? {
            return Ok(());
        }
        if self.try_present_static_cpu_or_mip(mgr, ctx, layer_seq, tile, resolve_media, state)? {
            return Ok(());
        }
        let lkey = LayerTileKey::new(tile, ctx.layer_id);
        let exhausted = mgr.is_layer_tile_exhausted(lkey);
        if !exhausted {
            state.pending_tiles += 1;
        }
        let fb = self.present_cold_or_stale_layer_tile(
            mgr,
            &LayerFallbackCtx {
                layer_id: ctx.layer_id,
                target: tile,
                view: ctx.view,
                scope_gen: ctx.scope_gen,
                frame: ctx.frame,
                hidden_layers_mask: ctx.hidden_layers_mask,
            },
            ctx.retain_stale_for_review,
            &mut state.uploads,
            &mut state.static_uploads_used,
            &mut state.fallback_child_quads_remaining,
        )?;
        if fb.drew_any {
            state.fallback_tiles += 1;
        }
        if fb.had_overlap
            && let Some(slot) = state.layer_has_overlap.get_mut(usize::from(ctx.layer_id))
        {
            *slot = true;
        }
        if !fb.fully_covered && !exhausted {
            state.missing_no_fallback.push(lkey);
        }
        Ok(())
    }

    fn try_present_static_handoff_or_resident(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &TileLayerPassCtx<'_>,
        layer_seq: u64,
        tile: TileKey,
        state: &mut InteractiveFrameState,
    ) -> Result<bool> {
        let layer_id = ctx.layer_id;
        let scope_gen = ctx.scope_gen;
        let frame = ctx.frame;
        let layout = self.atlas.layout();
        let lkey = LayerTileKey::new(tile, layer_id);
        let skey = LayerTileSlotKey { layer_id, tile, dynamic: false };

        if let Some(handoff_rgba) = mgr.get_live_blend_layer_handoff(lkey).cloned() {
            let hkey = LayerTileSlotKey { layer_id, tile, dynamic: true };
            let hsig = (Arc::as_ptr(&handoff_rgba) as usize as u64) ^ layer_seq.rotate_left(17);
            let reuse = self.atlas.peek_slot(hkey).is_some_and(|(_, m)| {
                m.scope_gen == scope_gen && m.origin == SlotOrigin::PostCommitHandoff && m.dynamic_sig == hsig && m.validated_seq == layer_seq
            });
            if reuse && let Some((slot, _)) = self.atlas.get_slot(hkey, frame) {
                self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                if !mgr.is_layer_tile_exhausted(lkey) {
                    state.pending_tiles += 1;
                }
                return Ok(true);
            }
            if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                key: hkey,
                kind: LayerSlotKind::Dynamic,
                origin: SlotOrigin::PostCommitHandoff,
                validated_seq: layer_seq,
                scope_gen,
                frame,
                hidden_layers_mask: ctx.hidden_layers_mask,
            })? {
                self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
                self.atlas.set_dynamic_sig(slot, hsig);
                state.uploads.push(PendingUpload { slot, rgba8: handoff_rgba });
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                if !mgr.is_layer_tile_exhausted(lkey) {
                    state.pending_tiles += 1;
                }
                return Ok(true);
            }
        }
        if let Some(&rec_seq) = self.live_blend_handoff.get(&lkey)
            && rec_seq == layer_seq
            && let Some((_, dmeta)) = self.atlas.peek_slot(LayerTileSlotKey { layer_id, tile, dynamic: true })
            && dmeta.scope_gen == scope_gen
            && !self.atlas.is_superseded_by_empty(layer_id, tile, scope_gen, dmeta.validated_seq)
            && let Some((slot, _)) = self.atlas.get_slot(LayerTileSlotKey { layer_id, tile, dynamic: true }, frame)
        {
            self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
            if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                batch.push_slot_tile(tile, slot, layout, ctx.view)?;
            }
            if !mgr.is_layer_tile_exhausted(lkey) {
                state.pending_tiles += 1;
            }
            return Ok(true);
        }

        if self.atlas.scope_gen() == scope_gen
            && let Some(eseq) = self.atlas.empty_seq(layer_id, tile)
            && mgr.is_layer_tile_valid_at(lkey, eseq)
        {
            if eseq < layer_seq {
                self.atlas.mark_empty(layer_id, tile, layer_seq);
            }
            state.gpu_satisfied.insert(lkey);
            return Ok(true);
        }

        if let Some((_, meta)) = self.atlas.peek_slot(skey)
            && meta.scope_gen == scope_gen
            && mgr.is_layer_tile_valid_at(lkey, meta.validated_seq)
        {
            // When a coarse tile is only resident as a speculative `CoarseFallback` overview pin
            // (not a directly-viewed `LayerSlotKind::Static` slot) and valid live fine children can
            // synthesize an authoritative `CompleteMip`, let `try_present_static_cpu_or_mip`
            // upgrade it via `TRL-09-A` GPU mip synthesis so the mip pyramid stays active.
            let upgrade_speculative_overview_via_mip = meta.kind == LayerSlotKind::CoarseFallback
                && meta.origin.is_direct_static()
                && state.mip_dispatches.len() < self.max_mip_synth_per_frame()
                && matches!(
                    plan_parent_mip(&self.atlas, layer_id, tile, scope_gen, layer_seq, |lid, t, seq| {
                        mgr.is_layer_tile_valid_at(LayerTileKey::new(t, lid), seq)
                    }),
                    MipPlanOutcome::Synthesize(job) if job.authoritative
                );
            if !upgrade_speculative_overview_via_mip
                && is_gpu_satisfied(meta.origin, meta.pending_assets)
                && let Some((slot, _)) = self.atlas.get_slot(skey, frame)
            {
                self.live_blend_handoff.remove(&lkey);
                if meta.validated_seq < layer_seq {
                    self.atlas.update_validated_seq(slot, layer_seq);
                }
                state.gpu_satisfied.insert(lkey);
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                return Ok(true);
            }
            if matches!(meta.origin, SlotOrigin::CompleteMip { .. }) && meta.pending_assets == 0 && !mgr.has_valid_layer_tile(lkey) {
                if let Some((slot, _)) = self.atlas.get_slot(skey, frame)
                    && let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id))
                {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                if !mgr.is_layer_tile_exhausted(lkey) {
                    state.pending_tiles += 1;
                }
                return Ok(true);
            }
        }

        if mgr.is_layer_tile_empty(lkey) {
            let transitioned_empty = self.atlas.peek_slot(skey).is_some()
                || self.atlas.scope_gen() != scope_gen
                || self.atlas.empty_seq(layer_id, tile).is_none_or(|seq| !mgr.is_layer_tile_valid_at(lkey, seq));
            self.atlas.mark_empty(layer_id, tile, layer_seq);
            if transitioned_empty {
                state.uploaded_static_for_mip.push((layer_id, tile));
            }
            state.gpu_satisfied.insert(lkey);
            return Ok(true);
        }
        Ok(false)
    }
    fn try_present_static_cpu_or_mip(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &TileLayerPassCtx<'_>,
        layer_seq: u64,
        tile: TileKey,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        state: &mut InteractiveFrameState,
    ) -> Result<bool> {
        let layer_id = ctx.layer_id;
        let scope_gen = ctx.scope_gen;
        let frame = ctx.frame;
        let layout = self.atlas.layout();
        let lkey = LayerTileKey::new(tile, layer_id);
        let skey = LayerTileSlotKey { layer_id, tile, dynamic: false };

        // TRL-09-A: prefer authoritative `CompleteMip` (`mip_depth <= 3`) or `AllEmpty` from valid
        // live fine children over speculative coarse `CpuStatic` cache entries; retain non-authoritative
        // `PartialMip` / `mip_depth > 3` so completed CPU backfill upgrades them cleanly.
        let mut fallback_mip_job: Option<MipSynthJob> = None;
        if state.mip_dispatches.len() < self.max_mip_synth_per_frame() {
            match plan_parent_mip(&self.atlas, layer_id, tile, scope_gen, layer_seq, |lid, t, seq| mgr.is_layer_tile_valid_at(LayerTileKey::new(t, lid), seq)) {
                MipPlanOutcome::AllEmpty => {
                    self.atlas.mark_empty(layer_id, tile, layer_seq);
                    state.gpu_satisfied.insert(lkey);
                    return Ok(true);
                }
                MipPlanOutcome::Synthesize(job) if job.authoritative => {
                    self.pin_mip_job_inputs(&job, frame);
                    if let Some(dst_slot) = self.allocate_slot(SlotAllocRequest {
                        key: skey,
                        kind: LayerSlotKind::Static,
                        origin: job.result_origin,
                        validated_seq: job.target_seq,
                        scope_gen,
                        frame,
                        hidden_layers_mask: ctx.hidden_layers_mask,
                    })? {
                        self.atlas.set_pending_assets(dst_slot, 0, ctx.patch_assets_gen);
                        state.mip_dispatches.push(job_to_dispatch(&self.atlas, &job, dst_slot));
                        state.mip_dispatched_keys.insert(lkey);
                        if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                            batch.push_slot_tile(tile, dst_slot, self.atlas.layout(), ctx.view)?;
                        }
                        state.gpu_satisfied.insert(lkey);
                        return Ok(true);
                    }
                }
                MipPlanOutcome::Synthesize(job) => {
                    fallback_mip_job = Some(job);
                }
                MipPlanOutcome::NotDyadic | MipPlanOutcome::NoCoverage => {}
            }
        }

        let mut cpu_tile_cached = false;
        if let Some(cpu_tile) = mgr.get_valid_layer_tile(lkey) {
            cpu_tile_cached = true;
            state.pending_assets = state.pending_assets.saturating_add(cpu_tile.pending_assets);
            if cpu_tile.rgba8.is_none() {
                if cpu_tile.pending_assets == 0 {
                    self.atlas.mark_empty(layer_id, tile, cpu_tile.validated_seq);
                    self.live_blend_handoff.remove(&lkey);
                    state.uploaded_static_for_mip.push((layer_id, tile));
                    state.gpu_satisfied.insert(lkey);
                }
                return Ok(true);
            }
            if cpu_tile.pending_assets > 0
                && let Some((_, meta)) = self.atlas.peek_slot(skey)
                && meta.scope_gen == scope_gen
                && (meta.pending_assets == 0
                    || (meta.validated_seq == cpu_tile.validated_seq
                        && meta.pending_assets == cpu_tile.pending_assets
                        && meta.assets_gen == ctx.patch_assets_gen))
                && let Some((slot, _)) = self.atlas.get_slot(skey, frame)
            {
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                return Ok(true);
            }
            if state.static_uploads_used < self.budget.max_uploads_per_frame
                && let Some(rgba8) = cpu_tile.rgba8
                && let Some(slot) = self.allocate_slot(SlotAllocRequest {
                    key: skey,
                    kind: LayerSlotKind::Static,
                    origin: SlotOrigin::CpuStatic,
                    validated_seq: cpu_tile.validated_seq,
                    scope_gen,
                    frame,
                    hidden_layers_mask: ctx.hidden_layers_mask,
                })?
            {
                if cpu_tile.pending_assets == 0 {
                    self.live_blend_handoff.remove(&lkey);
                    state.uploaded_static_for_mip.push((layer_id, tile));
                    state.gpu_satisfied.insert(lkey);
                }
                self.atlas.set_pending_assets(slot, cpu_tile.pending_assets, ctx.patch_assets_gen);
                state.uploads.push(PendingUpload { slot, rgba8 });
                state.static_uploads_used += 1;
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                return Ok(true);
            }
        }

        // TRL-09-B: GPU static tile baking (before CPU fallback or PartialMip!) so deep-zoom
        // `50x–120x` multi-bristle tiles bake directly into `SlotOrigin::GpuStatic` on Frame 0
        // without spawning CPU workers. Skip when the tile is already valid in CPU cache waiting
        // only on `max_uploads_per_frame`.
        if !cpu_tile_cached && self.try_gpu_bake_static_tile(mgr, ctx, tile, resolve_media, state)? {
            return Ok(true);
        }

        // LS-03: promote a fresh non-provisional local-brush `dkey` (or causally exact
        // `mgr.get_exact_live_layer_handoff`) AHEAD of non-authoritative `PartialMip` so Frame N+1
        // after stroke commit presents the committed stroke seamlessly while `CpuStatic(S1)` bakes.
        // Gate on recency (`last_frame + 1 >= frame`) and `!has_fresher_finer_layer_fallback` so
        // an ancient pre-zoom `dkey` never resurrects stale art over fresher `LOD - 2` children
        // and never bypasses EW24-02 eviction; delayed >1-frame commits are still bridged by
        // `mgr.get_exact_live_layer_handoff(lkey)` immediately below.
        let dkey = LayerTileSlotKey { layer_id, tile, dynamic: true };
        let resident_brush_dkey = self.has_recent_brush_dkey_candidate(mgr, layer_id, tile, scope_gen, frame);
        if resident_brush_dkey && let Some((slot, _)) = self.atlas.get_slot(dkey, frame) {
            self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
            if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                batch.push_slot_tile(tile, slot, layout, ctx.view)?;
            }
            if !mgr.is_layer_tile_exhausted(lkey) {
                state.pending_tiles += 1;
            }
            return Ok(true);
        }
        if let Some(handoff_rgba) = mgr.get_exact_live_layer_handoff(lkey) {
            let hsig = (Arc::as_ptr(&handoff_rgba) as usize as u64) ^ layer_seq.rotate_left(17);
            if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                key: dkey,
                kind: LayerSlotKind::Dynamic,
                origin: SlotOrigin::PostCommitHandoff,
                validated_seq: layer_seq,
                scope_gen,
                frame,
                hidden_layers_mask: ctx.hidden_layers_mask,
            })? {
                self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
                self.atlas.set_dynamic_sig(slot, hsig);
                state.uploads.push(PendingUpload { slot, rgba8: handoff_rgba });
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                if !mgr.is_layer_tile_exhausted(lkey) {
                    state.pending_tiles += 1;
                }
                return Ok(true);
            }
        }

        if let Some(job) = fallback_mip_job {
            // Never allocate or present unseeded PartialMip slots: their missing quadrants emit
            // transparent [0,0,0,0], punching holes through upper layers instead of falling back
            // to Layer-A coarse backdrop + Layer-B resident fine children.
            if matches!(job.result_origin, SlotOrigin::PartialMip { .. }) && job.seed_slot.is_none() {
                return Ok(false);
            }
            // LS-04: never overwrite an existing same-LOD direct-static (`CpuStatic`/`GpuStatic`)
            // slot with a non-authoritative `PartialMip` (2x2 box-filter mip of untouched children
            // + stale KeepSeed) during a live-edit rebuild window — holding resident `dkey`/`skey`
            // eliminates the 50–67 ms line-thickness/contrast strobe before S1 uploads.
            if matches!(job.result_origin, SlotOrigin::PartialMip { .. })
                && self.atlas.peek_slot(skey).is_some_and(|(_, m)| m.scope_gen == scope_gen && m.origin.is_direct_static())
            {
                return Ok(false);
            }
            let exhausted = mgr.is_layer_tile_exhausted(lkey);
            let already_exact_partial =
                self.atlas.peek_slot(skey).is_some_and(|(_, m)| m.scope_gen == scope_gen && m.validated_seq == job.target_seq && m.origin == job.result_origin);
            if already_exact_partial && let Some((slot, _)) = self.atlas.get_slot(skey, frame) {
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                if !exhausted {
                    state.pending_tiles += 1;
                }
                state.fallback_tiles += 1;
                return Ok(true);
            }
            self.pin_mip_job_inputs(&job, frame);
            if let Some(dst_slot) = self.allocate_slot(SlotAllocRequest {
                key: skey,
                kind: LayerSlotKind::CoarseFallback,
                origin: job.result_origin,
                validated_seq: job.target_seq,
                scope_gen,
                frame,
                hidden_layers_mask: ctx.hidden_layers_mask,
            })? {
                self.atlas.set_pending_assets(dst_slot, 0, ctx.patch_assets_gen);
                state.mip_dispatches.push(job_to_dispatch(&self.atlas, &job, dst_slot));
                state.mip_dispatched_keys.insert(lkey);
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, dst_slot, self.atlas.layout(), ctx.view)?;
                }
                if !exhausted {
                    state.pending_tiles += 1;
                }
                state.fallback_tiles += 1;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Attempt to bake a cold/dirty static per-layer tile directly on the GPU compute pipeline
    /// (`TRL-09-B`) into `SlotOrigin::GpuStatic`.
    ///
    /// Returns `Ok(true)` if the tile was marked empty or queued for Frame-0 GPU display, or
    /// `Ok(false)` if the tile was deferred (budget full -> `state.gpu_deferred` suppresses CPU
    /// workers) or explicitly fell back to CPU (`LayerTileGpuPlan::FallbackCpu`).
    fn try_gpu_bake_static_tile(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &TileLayerPassCtx<'_>,
        tile: TileKey,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        state: &mut InteractiveFrameState,
    ) -> Result<bool> {
        if !self.gpu_brush_active() {
            return Ok(false);
        }
        let layer_id = ctx.layer_id;
        let lkey = LayerTileKey::new(tile, layer_id);
        if mgr.is_layer_tile_exhausted(lkey) {
            return Ok(false);
        }
        if state.static_uploads_used >= self.budget.max_uploads_per_frame {
            if let Some(rt) = self.brush_gpu.as_mut() {
                rt.baker.mark_throttled();
            }
            state.gpu_deferred.insert(lkey);
            return Ok(false);
        }
        let (can_accept, max_dabs) = match self.brush_gpu.as_ref() {
            Some(rt) => (rt.baker.can_accept_more(), rt.baker.max_dabs_per_tile()),
            None => return Ok(false),
        };
        if !can_accept {
            if let Some(rt) = self.brush_gpu.as_mut() {
                rt.baker.mark_throttled();
            }
            state.gpu_deferred.insert(lkey);
            return Ok(false);
        }

        let plan = match mgr.extract_layer_tile_gpu_plan(lkey, ctx.elapsed_ms, ctx.retain_stale_for_review, max_dabs, resolve_media) {
            Ok(p) => p,
            Err(_) => LayerTileGpuPlan::FallbackCpu,
        };
        match plan {
            LayerTileGpuPlan::Empty { validated_seq } => {
                self.atlas.mark_empty(layer_id, tile, validated_seq);
                self.live_blend_handoff.remove(&lkey);
                state.uploaded_static_for_mip.push((layer_id, tile));
                state.gpu_satisfied.insert(lkey);
                Ok(true)
            }
            LayerTileGpuPlan::FallbackCpu => {
                if let Some(rt) = self.brush_gpu.as_mut() {
                    rt.baker.record_fallback_cpu();
                }
                Ok(false)
            }
            LayerTileGpuPlan::Ready(job) => {
                let skey = LayerTileSlotKey { layer_id, tile, dynamic: false };
                let validated_seq = job.validated_seq;
                let Some(slot) = self.allocate_slot(SlotAllocRequest {
                    key: skey,
                    kind: LayerSlotKind::Static,
                    origin: SlotOrigin::GpuStatic,
                    validated_seq,
                    scope_gen: ctx.scope_gen,
                    frame: ctx.frame,
                    hidden_layers_mask: ctx.hidden_layers_mask,
                })?
                else {
                    if let Some(rt) = self.brush_gpu.as_mut() {
                        rt.baker.mark_throttled();
                    }
                    state.gpu_deferred.insert(lkey);
                    return Ok(false);
                };
                let enqueued = if let Some(rt) = self.brush_gpu.as_mut() {
                    let assets = rt.assets.get_or_insert_with(|| GpuBrushAssetPool::new(&self.rs.device, self.conservative));
                    rt.baker.enqueue_job(&self.rs.device, &self.rs.queue, assets, slot, job)?
                } else {
                    false
                };
                if !enqueued {
                    self.atlas.remove_slot(skey);
                    if let Some(rt) = self.brush_gpu.as_mut() {
                        rt.baker.mark_throttled();
                    }
                    state.gpu_deferred.insert(lkey);
                    return Ok(false);
                }
                self.live_blend_handoff.remove(&lkey);
                self.atlas.set_pending_assets(slot, 0, ctx.patch_assets_gen);
                state.uploaded_static_for_mip.push((layer_id, tile));
                state.gpu_satisfied.insert(lkey);
                state.gpu_baked_this_frame = true;
                let layout = self.atlas.layout();
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                Ok(true)
            }
        }
    }

    /// Resolve the best static or coarse-ancestor base in `PerLayerTileAtlas` for GPU live brush
    /// compositing (`PERF-09B`). Pins any referenced atlas slot to `octx.frame` BEFORE the caller
    /// allocates `Dynamic` so LRU eviction can never displace the base within the same frame.
    #[allow(clippy::too_many_arguments)]
    fn resolve_live_static_base_gpu(
        &mut self,
        mgr: &mut WorldTileManager,
        octx: &OverlayPhaseCtx<'_>,
        layer_id: u8,
        layer_seq: u64,
        tile: TileKey,
        all_aliased: bool,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        state: &mut InteractiveFrameState,
    ) -> Result<(GpuLiveBase, u64, bool)> {
        let lkey = LayerTileKey::new(tile, layer_id);
        let skey = LayerTileSlotKey { layer_id, tile, dynamic: false };
        let scope_gen = octx.scope_gen;
        let frame = octx.frame;

        // 1. Valid resident static slot in `PerLayerTileAtlas`.
        if let Some((_, meta)) = self.atlas.peek_slot(skey)
            && meta.scope_gen == scope_gen
            && is_gpu_satisfied(meta.origin, meta.pending_assets)
            && mgr.is_layer_tile_valid_at(lkey, meta.validated_seq)
            && let Some((slot, _)) = self.atlas.get_slot(skey, frame)
        {
            if meta.validated_seq < layer_seq {
                self.atlas.update_validated_seq(slot, layer_seq);
            }
            state.gpu_satisfied.insert(lkey);
            let sig = fnv_u64(fnv_u64(1, u64::from(slot)), layer_seq);
            return Ok((GpuLiveBase::ExactSlot(slot), sig, false));
        }

        // 2. Verified empty tile (never call `atlas.mark_empty` here while live `dkey` is active!).
        if mgr.is_layer_tile_empty(lkey)
            || (self.atlas.scope_gen() == scope_gen && self.atlas.empty_seq(layer_id, tile).is_some_and(|seq| mgr.is_layer_tile_valid_at(lkey, seq)))
        {
            state.gpu_satisfied.insert(lkey);
            return Ok((GpuLiveBase::Empty, fnv_u64(2, layer_seq), false));
        }

        // 3. Valid CPU-cached static tile ready for inline upload BEFORE live Pass L2 in the same encoder.
        if let Some(cpu_tile) = mgr.get_valid_layer_tile(lkey)
            && cpu_tile.pending_assets == 0
        {
            let Some(rgba8) = cpu_tile.rgba8 else {
                state.gpu_satisfied.insert(lkey);
                return Ok((GpuLiveBase::Empty, fnv_u64(3, cpu_tile.validated_seq), false));
            };
            if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                key: skey,
                kind: LayerSlotKind::Static,
                origin: SlotOrigin::CpuStatic,
                validated_seq: cpu_tile.validated_seq,
                scope_gen,
                frame,
                hidden_layers_mask: octx.hidden_layers_mask,
            })? {
                self.atlas.set_pending_assets(slot, 0, octx.patch_assets_gen);
                state.uploads.push(PendingUpload { slot, rgba8 });
                state.static_uploads_used += 1;
                state.uploaded_static_for_mip.push((layer_id, tile));
                state.gpu_satisfied.insert(lkey);
                let sig = fnv_u64(fnv_u64(4, u64::from(slot)), cpu_tile.validated_seq);
                return Ok((GpuLiveBase::ExactSlot(slot), sig, false));
            }
        }

        // 4. Cold/dirty static base: bake directly into `SlotOrigin::GpuStatic` inside the SAME
        //    CommandEncoder (runs BEFORE `GpuLiveBrushEngine`) for exact Frame-0 live compositing!
        let (can_accept, max_dabs) = match self.brush_gpu.as_ref() {
            Some(rt) if rt.enabled => (rt.baker.can_accept_more(), rt.baker.max_dabs_per_tile()),
            _ => (false, 0),
        };
        if can_accept {
            let plan = match mgr.extract_layer_tile_gpu_plan(lkey, octx.elapsed_ms, octx.retain_stale_for_review, max_dabs, resolve_media) {
                Ok(p) => p,
                Err(_) => LayerTileGpuPlan::FallbackCpu,
            };
            match plan {
                LayerTileGpuPlan::Empty { validated_seq } => {
                    state.gpu_satisfied.insert(lkey);
                    return Ok((GpuLiveBase::Empty, fnv_u64(5, validated_seq), false));
                }
                LayerTileGpuPlan::FallbackCpu => {
                    if let Some(rt) = self.brush_gpu.as_mut() {
                        rt.baker.record_fallback_cpu();
                    }
                }
                LayerTileGpuPlan::Ready(job) => {
                    let validated_seq = job.validated_seq;
                    if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                        key: skey,
                        kind: LayerSlotKind::Static,
                        origin: SlotOrigin::GpuStatic,
                        validated_seq,
                        scope_gen,
                        frame,
                        hidden_layers_mask: octx.hidden_layers_mask,
                    })? {
                        let enqueued = if let Some(rt) = self.brush_gpu.as_mut() {
                            let assets = rt.assets.get_or_insert_with(|| GpuBrushAssetPool::new(&self.rs.device, self.conservative));
                            rt.baker.enqueue_job(&self.rs.device, &self.rs.queue, assets, slot, job)?
                        } else {
                            false
                        };
                        if enqueued {
                            self.atlas.set_pending_assets(slot, 0, octx.patch_assets_gen);
                            state.uploaded_static_for_mip.push((layer_id, tile));
                            state.gpu_satisfied.insert(lkey);
                            state.gpu_baked_this_frame = true;
                            let sig = fnv_u64(fnv_u64(6, u64::from(slot)), validated_seq);
                            return Ok((GpuLiveBase::ExactSlot(slot), sig, false));
                        }
                        self.atlas.remove_slot(skey);
                    }
                }
            }
        } else {
            state.gpu_deferred.insert(lkey);
        }

        // 5. Provisional fallback base (`EW24-03`): stale same-LOD static slot -> coarse ancestor -> empty.
        if let Some((_, meta)) = self.atlas.peek_slot(skey)
            && meta.scope_gen == scope_gen
            && let Some((slot, _)) = self.atlas.get_slot(skey, frame)
        {
            let sig = fnv_u64(fnv_u64(7, u64::from(slot)), meta.validated_seq);
            return Ok((GpuLiveBase::ExactSlot(slot), sig, true));
        }

        let max_anc_lod = tile.lod.saturating_add(4).min(MAX_TILE_LOD);
        let t_rect = tile.logical_rect();
        let inclusive = WorldRect {
            min_x: t_rect.min_x,
            min_y: t_rect.min_y,
            max_x: t_rect.max_x.saturating_sub(1).max(t_rect.min_x),
            max_y: t_rect.max_y.saturating_sub(1).max(t_rect.min_y),
        };
        for f_lod in tile.lod.saturating_add(1)..=max_anc_lod {
            if !self.atlas.has_resident_layer_lod(scope_gen, layer_id, f_lod) {
                continue;
            }
            let (tx0, tx1, ty0, ty1) = photocraft_engine::scene::spatial::tile_bounds_for_rect(inclusive, f_lod);
            if tx0 == tx1 && ty0 == ty1 {
                let anc = TileKey { lod: f_lod, tx: tx0, ty: ty0 };
                let akey = LayerTileSlotKey { layer_id, tile: anc, dynamic: false };
                if let Some((_, ameta)) = self.atlas.peek_slot(akey)
                    && ameta.scope_gen == scope_gen
                    && !matches!(ameta.origin, SlotOrigin::PartialMip { .. })
                    && let Some(sub_px) = GpuLiveBase::coarse_sub_px(tile, anc)
                    && let Some((aslot, _)) = self.atlas.get_slot(akey, frame)
                {
                    let sig = fnv_u64(fnv_u64(8, u64::from(aslot)), ameta.validated_seq);
                    return Ok((GpuLiveBase::CoarseAncestor { slot: aslot, sub_px, nearest: all_aliased }, sig, true));
                }
            }
        }

        Ok((GpuLiveBase::Empty, fnv_u64(9, layer_seq), true))
    }

    /// GPU-first `PERF-09B` live brush ring presentation with seamless per-tile CPU fallback
    /// whenever a tile overlaps animated media, non-local peer previews, blend handoffs, or
    /// hits a GPU precision/pool boundary.
    #[allow(clippy::too_many_arguments)]
    fn present_local_brush_ring_layer_tiles_gpu_or_cpu(
        &mut self,
        mgr: &mut WorldTileManager,
        octx: &OverlayPhaseCtx<'_>,
        layer_id: u8,
        layer_seq: u64,
        tiles: &[TileKey],
        live_brushes: &mut [&mut LiveTileBrush],
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        state: &mut InteractiveFrameState,
    ) -> Result<AsyncDynCounts> {
        if !octx.use_gpu_live {
            let frame_local_brushes: Vec<FrameLocalBrush<'_>> = octx
                .local_meta
                .iter()
                .filter_map(|m| live_brushes.get(m.idx).map(|lb| FrameLocalBrush { id: m.id, layer: m.layer, is_erase: m.is_erase, brush: Some(&**lb) }))
                .collect();
            return self.present_local_brush_ring_layer_tiles(
                mgr,
                LayerLocalBrushRingCtx {
                    layer_id,
                    view: octx.view,
                    scope_gen: octx.scope_gen,
                    layer_seq,
                    frame: octx.frame,
                    elapsed_ms: octx.elapsed_ms,
                    hidden_layers_mask: octx.hidden_layers_mask,
                    tiles,
                    dynamic_items: octx.dynamic_items,
                    local_brushes: &frame_local_brushes,
                    previews: octx.previews,
                },
                resolve_media,
                &mut state.uploads,
                &mut state.active_async_set,
                &mut state.async_jobs_to_schedule,
            );
        }

        let mut counts = AsyncDynCounts::default();
        let mut cpu_fallback_tiles: Vec<TileKey> = Vec::new();
        let scope_gen = octx.scope_gen;
        let frame = octx.frame;

        for &tile in tiles {
            let phys = tile.physical_rect();
            let lkey = LayerTileKey::new(tile, layer_id);
            let has_anim = octx.dynamic_items.anim_media.iter().any(|(l, r, _)| *l == layer_id && r.intersects(&phys));
            let has_blend_handoff = mgr.get_live_blend_layer_handoff(lkey).is_some() || self.live_blend_handoff.contains_key(&lkey);
            if has_anim || has_blend_handoff {
                cpu_fallback_tiles.push(tile);
                continue;
            }

            let mut active_previews: Vec<&SharedStroke> = octx
                .previews
                .iter()
                .filter(|p| {
                    p.visible
                        && p.stroke.layer == layer_id
                        && !mgr.scene().is_some_and(|s| s.world().strokes.contains_key(&p.stroke.id))
                        && stroke_world_rect(&p.stroke).is_ok_and(|r| r.intersects(&phys))
                })
                .collect();
            active_previews.sort_unstable_by_key(|p| (p.created_revision, p.device, p.stroke.id));
            if active_previews.is_empty() {
                continue;
            }

            // Ensure every uncommitted preview intersecting this tile is a brush stroke owned by `live_brushes`.
            let mut matched_meta_indices: Vec<usize> = Vec::with_capacity(active_previews.len());
            let mut all_local_brush = true;
            let mut any_erase = false;
            let mut all_noop_on_empty = true;
            for p in &active_previews {
                if p.stroke.brush.is_none() {
                    all_local_brush = false;
                    break;
                }
                if let Some(m) = octx.local_meta.iter().find(|m| m.layer == layer_id && m.id == p.stroke.id) {
                    matched_meta_indices.push(m.idx);
                    any_erase |= m.is_erase;
                    if !m.noop_on_empty {
                        all_noop_on_empty = false;
                    }
                } else {
                    all_local_brush = false;
                    break;
                }
            }
            if !all_local_brush || matched_meta_indices.is_empty() {
                cpu_fallback_tiles.push(tile);
                continue;
            }
            let all_aliased = are_preview_refs_aliased(&active_previews);

            let (static_base, base_sig, is_provisional) =
                self.resolve_live_static_base_gpu(mgr, octx, layer_id, layer_seq, tile, all_aliased, resolve_media, state)?;

            let dkey = LayerTileSlotKey { layer_id, tile, dynamic: true };
            if all_noop_on_empty && matches!(static_base, GpuLiveBase::Empty) && !is_provisional {
                self.atlas.remove_slot(dkey);
                continue;
            }

            // Compute exact GPU live dynamic signature from `(scope_gen, layer_seq, base_sig, stroke epochs/counts)`.
            let mut gpu_dyn_sig = 0xCBF2_9CE4_8422_2325_u64;
            gpu_dyn_sig = fnv_u64(gpu_dyn_sig, scope_gen);
            gpu_dyn_sig = fnv_u64(gpu_dyn_sig, layer_seq);
            gpu_dyn_sig = fnv_u64(gpu_dyn_sig, u64::from(layer_id));
            gpu_dyn_sig = fnv_u64(gpu_dyn_sig, base_sig);
            gpu_dyn_sig = fnv_u64(gpu_dyn_sig, u64::from(all_aliased));
            for &bidx in &matched_meta_indices {
                if let Some(lb) = live_brushes.get(bidx) {
                    let (cc, cd) = lb.committed_dab_counts();
                    gpu_dyn_sig = fnv_bytes(gpu_dyn_sig, lb.stroke_id().as_str().as_bytes());
                    gpu_dyn_sig = fnv_u64(gpu_dyn_sig, lb.lod_epoch());
                    gpu_dyn_sig = fnv_u64(gpu_dyn_sig, cc as u64);
                    gpu_dyn_sig = fnv_u64(gpu_dyn_sig, cd as u64);
                    gpu_dyn_sig = fnv_u64(gpu_dyn_sig, lb.tail_rev());
                }
            }
            if gpu_dyn_sig == 0 {
                gpu_dyn_sig = 1;
            }

            // Fast O(1) reuse when `dkey` already holds identical base + stroke state, OR when
            // `base_sig` is unchanged and none of the ring strokes added new dabs touching `tile`!
            if !is_provisional
                && self.try_reuse_resident_gpu_live_tile(mgr, octx, layer_id, tile, base_sig, gpu_dyn_sig, &matched_meta_indices, live_brushes)?
            {
                continue;
            }

            // Re-pin static/coarse base slot to `frame` right before allocating `dkey`.
            if let GpuLiveBase::ExactSlot(bslot) | GpuLiveBase::CoarseAncestor { slot: bslot, .. } = static_base
                && let Some(bmeta) = self.atlas.slot_meta(bslot)
            {
                let _ = self.atlas.get_slot(bmeta.key, frame);
            }
            let Some(dslot) = self.allocate_slot(SlotAllocRequest {
                key: dkey,
                kind: LayerSlotKind::Dynamic,
                origin: SlotOrigin::Dynamic,
                validated_seq: layer_seq,
                scope_gen,
                frame,
                hidden_layers_mask: octx.hidden_layers_mask,
            })?
            else {
                cpu_fallback_tiles.push(tile);
                continue;
            };

            let chrono_refs: Vec<&LiveTileBrush> = matched_meta_indices.iter().filter_map(|&idx| live_brushes.get(idx).map(|lb| &**lb)).collect();
            let stage_res = if let Some(rt) = self.brush_gpu.as_mut() {
                let assets = rt.assets.get_or_insert_with(|| GpuBrushAssetPool::new(&self.rs.device, self.conservative));
                rt.live.stage_tile_chain(&self.rs.device, &self.rs.queue, assets, layer_id, tile, frame, all_aliased, static_base, dslot, &chrono_refs)?
            } else {
                GpuLiveTileStage::FallbackCpu
            };

            match stage_res {
                GpuLiveTileStage::Staged => {
                    self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
                    self.atlas.set_dynamic_sig(dslot, if !is_provisional { gpu_dyn_sig } else { 0 });
                    self.atlas.set_provisional(dslot, is_provisional);
                    self.atlas.set_erase_provisional(dslot, is_provisional && any_erase);
                    if let Some(rt) = self.brush_gpu.as_mut() {
                        rt.live_base_sigs.insert(lkey, base_sig);
                    }
                    if is_provisional {
                        counts.pending_tiles += 1;
                    }
                    if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                        batch.push_slot_tile(tile, dslot, self.atlas.layout(), octx.view)?;
                    }
                }
                GpuLiveTileStage::NoOp => {
                    self.atlas.remove_slot(dkey);
                    if let GpuLiveBase::ExactSlot(bslot) = static_base
                        && let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id))
                    {
                        batch.push_slot_tile(tile, bslot, self.atlas.layout(), octx.view)?;
                    }
                }
                GpuLiveTileStage::FallbackCpu => {
                    self.atlas.remove_slot(dkey);
                    cpu_fallback_tiles.push(tile);
                }
            }
        }

        if !cpu_fallback_tiles.is_empty() {
            prepare_local_brush_tiles(
                mgr,
                &cpu_fallback_tiles,
                1u8 << layer_id,
                LocalBrushPrep { meta: octx.local_meta, live_blend: octx.live_blend, dynamic_items: octx.dynamic_items },
                live_brushes,
            )?;
            let frame_local_brushes: Vec<FrameLocalBrush<'_>> = octx
                .local_meta
                .iter()
                .filter_map(|m| live_brushes.get(m.idx).map(|lb| FrameLocalBrush { id: m.id, layer: m.layer, is_erase: m.is_erase, brush: Some(&**lb) }))
                .collect();
            let cpu_counts = self.present_local_brush_ring_layer_tiles(
                mgr,
                LayerLocalBrushRingCtx {
                    layer_id,
                    view: octx.view,
                    scope_gen: octx.scope_gen,
                    layer_seq,
                    frame: octx.frame,
                    elapsed_ms: octx.elapsed_ms,
                    hidden_layers_mask: octx.hidden_layers_mask,
                    tiles: &cpu_fallback_tiles,
                    dynamic_items: octx.dynamic_items,
                    local_brushes: &frame_local_brushes,
                    previews: octx.previews,
                },
                resolve_media,
                &mut state.uploads,
                &mut state.active_async_set,
                &mut state.async_jobs_to_schedule,
            )?;
            counts.pending_assets = counts.pending_assets.saturating_add(cpu_counts.pending_assets);
            counts.anim_pending_tiles = counts.anim_pending_tiles.saturating_add(cpu_counts.anim_pending_tiles);
            counts.pending_tiles = counts.pending_tiles.saturating_add(cpu_counts.pending_tiles);
        }

        Ok(counts)
    }

    fn sync_live_brushes_for_frame(
        &mut self,
        use_gpu_brush: bool,
        target_lod: u8,
        previews: &[SharedStroke],
        stack: &LayerStackSpec,
        live_brushes: &mut [&mut LiveTileBrush],
    ) -> Vec<LocalBrushMeta> {
        let mut local_brush_meta = Vec::with_capacity(live_brushes.len());
        let mut active_live_ids = Vec::with_capacity(live_brushes.len());
        for (idx, lb) in live_brushes.iter_mut().enumerate() {
            if use_gpu_brush {
                lb.ensure_lod_gpu(target_lod);
            } else {
                lb.ensure_lod(target_lod);
            }
            let sid = lb.stroke_id();
            active_live_ids.push(sid);
            if let Some(preview) = previews.iter().find(|p| p.visible && p.stroke.id == sid) {
                let lbl = preview.stroke.layer;
                let noop_on_empty = preview.stroke.erase || preview.stroke.preserve_alpha || stack.layers.get(usize::from(lbl)).is_some_and(|l| l.lock_alpha);
                local_brush_meta.push(LocalBrushMeta { idx, id: sid, layer: lbl, noop_on_empty, is_erase: preview.stroke.erase });
            }
        }
        if let Some(rt) = self.brush_gpu.as_mut() {
            rt.live.begin_frame(!live_brushes.is_empty());
            rt.live.retain_active_strokes(&active_live_ids);
        }
        local_brush_meta
    }

    #[allow(clippy::too_many_arguments)]
    fn try_reuse_resident_gpu_live_tile(
        &mut self,
        mgr: &WorldTileManager,
        octx: &OverlayPhaseCtx<'_>,
        layer_id: u8,
        tile: TileKey,
        base_sig: u64,
        gpu_dyn_sig: u64,
        matched_meta_indices: &[usize],
        live_brushes: &mut [&mut LiveTileBrush],
    ) -> Result<bool> {
        let lkey = LayerTileKey::new(tile, layer_id);
        let dkey = LayerTileSlotKey { layer_id, tile, dynamic: true };
        let scope_gen = octx.scope_gen;
        let resident_clean = self.atlas.peek_slot(dkey).is_some_and(|(_, m)| {
            m.scope_gen == scope_gen
                && !m.provisional
                && !self.atlas.is_superseded_by_empty(layer_id, tile, scope_gen, m.validated_seq)
                && mgr.is_layer_tile_valid_at(lkey, m.validated_seq)
        });
        if !resident_clean {
            return Ok(false);
        }
        let exact_sig_hit = self.atlas.peek_slot(dkey).is_some_and(|(_, m)| m.dynamic_sig == gpu_dyn_sig);
        let base_unchanged = self.brush_gpu.as_ref().is_some_and(|rt| rt.live_base_sigs.get(&lkey).copied() == Some(base_sig));
        let delta_skip = if exact_sig_hit {
            true
        } else if base_unchanged {
            let mut restamp_needed = true;
            if let Some(rt) = self.brush_gpu.as_mut() {
                let mut any_needs = false;
                for &bidx in matched_meta_indices {
                    if let Some(lb) = live_brushes.get_mut(bidx) {
                        let mut single: [&mut LiveTileBrush; 1] = [lb];
                        if rt.live.tile_needs_restamp(tile, &mut single)? {
                            any_needs = true;
                            break;
                        }
                    }
                }
                restamp_needed = any_needs;
            }
            !restamp_needed
        } else {
            false
        };
        if delta_skip && let Some((slot, _)) = self.atlas.get_slot(dkey, octx.frame) {
            self.atlas.set_dynamic_sig(slot, gpu_dyn_sig);
            self.touch_resident_static_slot(layer_id, tile, scope_gen, octx.frame);
            if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                batch.push_slot_tile(tile, slot, self.atlas.layout(), octx.view)?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn propagate_upward_mips(
        &mut self,
        mgr: &WorldTileManager,
        scope_gen: u64,
        frame: u64,
        hidden_layers_mask: u8,
        patch_assets_gen: u64,
        visible: &[TileKey],
        state: &mut InteractiveFrameState,
    ) -> Result<()> {
        let max_mips = self.max_mip_synth_per_frame();
        let remaining_mip_budget = max_mips.saturating_sub(state.mip_dispatches.len());
        if remaining_mip_budget > 0 && !state.uploaded_static_for_mip.is_empty() {
            let prop_targets = collect_upward_propagation_targets(&self.atlas, &state.uploaded_static_for_mip, scope_gen, remaining_mip_budget);
            for (lid, parent_tile) in prop_targets {
                if state.mip_dispatches.len() >= max_mips {
                    break;
                }
                let plkey = LayerTileKey::new(parent_tile, lid);
                if state.mip_dispatched_keys.contains(&plkey) {
                    continue;
                }
                let pseq = mgr.layer_edit_seq(lid);
                let skey = LayerTileSlotKey { layer_id: lid, tile: parent_tile, dynamic: false };
                if let Some((existing_slot, meta)) = self.atlas.peek_slot(skey)
                    && meta.scope_gen == scope_gen
                    && is_gpu_satisfied(meta.origin, meta.pending_assets)
                    && mgr.is_layer_tile_valid_at(plkey, meta.validated_seq)
                {
                    self.atlas.update_validated_seq(existing_slot, pseq);
                    if visible.contains(&parent_tile) {
                        state.gpu_satisfied.insert(plkey);
                    }
                    continue;
                }
                match plan_parent_mip(&self.atlas, lid, parent_tile, scope_gen, pseq, |l, t, seq| mgr.is_layer_tile_valid_at(LayerTileKey::new(t, l), seq)) {
                    MipPlanOutcome::AllEmpty => {
                        self.atlas.mark_empty(lid, parent_tile, pseq);
                        if visible.contains(&parent_tile) {
                            state.gpu_satisfied.insert(plkey);
                        }
                    }
                    MipPlanOutcome::Synthesize(job) => {
                        if matches!(job.result_origin, SlotOrigin::PartialMip { .. }) && job.seed_slot.is_none() {
                            continue;
                        }
                        let already_exact_partial = !job.authoritative
                            && self
                                .atlas
                                .peek_slot(skey)
                                .is_some_and(|(_, m)| m.scope_gen == scope_gen && m.validated_seq == job.target_seq && m.origin == job.result_origin);
                        if already_exact_partial {
                            continue;
                        }
                        self.pin_mip_job_inputs(&job, frame);
                        let kind = if job.authoritative { LayerSlotKind::Static } else { LayerSlotKind::CoarseFallback };
                        if let Some(dst_slot) = self.allocate_slot(SlotAllocRequest {
                            key: skey,
                            kind,
                            origin: job.result_origin,
                            validated_seq: job.target_seq,
                            scope_gen,
                            frame,
                            hidden_layers_mask,
                        })? {
                            self.atlas.set_pending_assets(dst_slot, 0, patch_assets_gen);
                            state.mip_dispatches.push(job_to_dispatch(&self.atlas, &job, dst_slot));
                            state.mip_dispatched_keys.insert(plkey);
                            if job.authoritative {
                                state.gpu_satisfied.insert(plkey);
                            }
                        }
                    }
                    MipPlanOutcome::NotDyadic | MipPlanOutcome::NoCoverage => {}
                }
            }
        }
        state.mip_dispatches.sort_by_key(|j| j.lod);
        Ok(())
    }

    /// Touch all atlas input slots referenced by a planned dyadic mip dispatch with `frame`
    /// BEFORE allocating `dst_slot` or any subsequent slots this frame so LRU eviction's
    /// `last_frame == frame` guard pins every input slot through GPU submission.
    fn pin_mip_job_inputs(&mut self, job: &MipSynthJob, frame: u64) {
        for q in job.quadrants {
            if let MipQuadrantSource::ChildSlot(slot) = q
                && let Some(meta) = self.atlas.slot_meta(slot)
            {
                let _ = self.atlas.get_slot(meta.key, frame);
            }
        }
        if let Some(seed_slot) = job.seed_slot
            && let Some(meta) = self.atlas.slot_meta(seed_slot)
        {
            let _ = self.atlas.get_slot(meta.key, frame);
        }
    }

    fn present_live_blend_layer_tiles(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: LayerLiveBlendCtx<'_>,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        uploads: &mut Vec<PendingUpload>,
    ) -> Result<usize> {
        let mut pending_assets = 0usize;
        let mut dirty_tiles: Vec<(TileKey, u64)> = Vec::new();
        let layout = self.atlas.layout();

        for &tile in ctx.tiles {
            let phys = tile.physical_rect();
            let lkey = LayerTileKey::new(tile, ctx.layer_id);
            let dkey = LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: true };
            let tile_rev = ctx.live_blend.dirty_stamps.iter().filter(|(r, _)| r.intersects(&phys)).map(|(_, v)| *v).max().unwrap_or(1);
            let dyn_sig =
                compute_live_blend_layer_tile_sig(ctx.scope_gen, ctx.layer_seq, ctx.layer_id, ctx.live_blend.blend_id, tile_rev, phys, ctx.dynamic_items);
            if dyn_sig != 0
                && let Some((slot, meta)) = self.atlas.get_slot(dkey, ctx.frame)
                && meta.scope_gen == ctx.scope_gen
                && meta.dynamic_sig == dyn_sig
                && !self.atlas.is_superseded_by_empty(ctx.layer_id, tile, ctx.scope_gen, meta.validated_seq)
                && mgr.is_layer_tile_valid_at(lkey, meta.validated_seq)
            {
                self.record_live_blend_handoff(lkey, ctx.layer_seq);
                self.touch_resident_static_slot(ctx.layer_id, tile, ctx.scope_gen, ctx.frame);
                if let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
            } else {
                dirty_tiles.push((tile, dyn_sig));
            }
        }

        if !dirty_tiles.is_empty() {
            let keys: Vec<TileKey> = dirty_tiles.iter().map(|&(k, _)| k).collect();
            let composed_batch =
                mgr.render_live_blend_layer_tiles(&keys, ctx.elapsed_ms, ctx.previews, ctx.live_blend.preview, resolve_media).map_err(|e| e.to_string())?;
            for ((tile, dyn_sig), (_, composed)) in dirty_tiles.into_iter().zip(composed_batch) {
                let lkey = LayerTileKey::new(tile, ctx.layer_id);
                pending_assets = pending_assets.saturating_add(composed.pending_assets.len());
                let Some(rgba_vec) = composed.rgba8 else {
                    self.atlas.remove_slot(LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: true });
                    continue;
                };
                let rgba8 = Arc::new(rgba_vec);
                let is_provisional = composed.used_stale_base;
                let cached_sig = if composed.pending_assets.is_empty() && !is_provisional { dyn_sig } else { 0 };
                self.record_live_blend_handoff(lkey, ctx.layer_seq);
                if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                    key: LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: true },
                    kind: LayerSlotKind::Dynamic,
                    origin: SlotOrigin::Dynamic,
                    validated_seq: ctx.layer_seq,
                    scope_gen: ctx.scope_gen,
                    frame: ctx.frame,
                    hidden_layers_mask: ctx.hidden_layers_mask,
                })? {
                    self.touch_resident_static_slot(ctx.layer_id, tile, ctx.scope_gen, ctx.frame);
                    self.atlas.set_dynamic_sig(slot, cached_sig);
                    self.atlas.set_provisional(slot, is_provisional);
                    self.atlas.set_erase_provisional(slot, false);
                    uploads.push(PendingUpload { slot, rgba8 });
                    if let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) {
                        batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
                    }
                }
            }
        }
        Ok(pending_assets)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_local_brush_tile(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &LayerLocalBrushRingCtx<'_>,
        tile: TileKey,
        dyn_sig: u64,
        bg_sig: u64,
        has_anim: bool,
        local_is_erase: bool,
        handoff_stroke_id: Option<StrokeId>,
        composed: photocraft_engine::world_tiles::compose::LayerTileComposeResult,
        uploads: &mut Vec<PendingUpload>,
        active_async_set: &mut BTreeSet<LayerTileKey>,
        async_jobs_to_schedule: &mut Vec<(LayerTileKey, u64, u64)>,
        counts: &mut AsyncDynCounts,
    ) -> Result<()> {
        let lkey = LayerTileKey::new(tile, ctx.layer_id);
        counts.pending_assets = counts.pending_assets.saturating_add(composed.pending_assets.len());
        let is_provisional = composed.used_stale_base;
        if is_provisional {
            counts.pending_tiles += 1;
        }
        if has_anim && bg_sig != 0 && mgr.get_valid_dynamic_layer_tile(lkey, bg_sig).is_none() {
            active_async_set.insert(lkey);
            async_jobs_to_schedule.push((lkey, bg_sig, ctx.elapsed_ms));
            counts.anim_pending_tiles += 1;
        }
        let Some(rgba_vec) = composed.rgba8 else {
            // Live eraser cleared this layer tile to fully transparent: evict stale dynamic slot
            // and omit quad so lower layers show without resurrecting old artwork.
            self.atlas.remove_slot(LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: true });
            return Ok(());
        };
        let rgba8 = Arc::new(rgba_vec);
        let cached_sig = if composed.pending_assets.is_empty() && !is_provisional { dyn_sig } else { 0 };
        if !is_provisional
            && composed.pending_assets.is_empty()
            && let Some(handoff_sid) = handoff_stroke_id
        {
            mgr.record_live_layer_handoff(lkey, handoff_sid, ctx.layer_seq, Arc::clone(&rgba8));
        }
        // Avoid overwriting a resident non-blank GPU slot with a missing-base provisional tile
        // while static workers reload the cold CPU base.
        if mgr.is_live_layer_tile_provisional(lkey) {
            let resident_dyn = self.atlas.peek_slot(LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: true }).filter(|(_, m)| {
                m.scope_gen == ctx.scope_gen && !m.provisional && !self.atlas.is_superseded_by_empty(ctx.layer_id, tile, ctx.scope_gen, m.validated_seq)
            });
            let resident_stat =
                self.atlas.peek_slot(LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: false }).filter(|(_, m)| m.scope_gen == ctx.scope_gen);
            if let Some((_, meta)) = resident_dyn.or(resident_stat)
                && let Some((slot, _)) = self.atlas.get_slot(meta.key, ctx.frame)
            {
                if let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) {
                    batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
                }
                return Ok(());
            }
        }
        if let Some(slot) = self.allocate_slot(SlotAllocRequest {
            key: LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: true },
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: ctx.layer_seq,
            scope_gen: ctx.scope_gen,
            frame: ctx.frame,
            hidden_layers_mask: ctx.hidden_layers_mask,
        })? {
            self.touch_resident_static_slot(ctx.layer_id, tile, ctx.scope_gen, ctx.frame);
            self.atlas.set_dynamic_sig(slot, cached_sig);
            self.atlas.set_provisional(slot, is_provisional);
            self.atlas.set_erase_provisional(slot, is_provisional && local_is_erase);
            uploads.push(PendingUpload { slot, rgba8 });
            if let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) {
                batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn present_local_brush_layer_tiles(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: LayerLocalBrushCtx<'_>,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        uploads: &mut Vec<PendingUpload>,
        active_async_set: &mut BTreeSet<LayerTileKey>,
        async_jobs_to_schedule: &mut Vec<(LayerTileKey, u64, u64)>,
    ) -> Result<AsyncDynCounts> {
        let is_erase = ctx.previews.iter().find(|p| p.visible && p.stroke.id == ctx.live_stroke_id).is_some_and(|p| p.stroke.erase);
        let single = [FrameLocalBrush { id: ctx.live_stroke_id, layer: ctx.layer_id, is_erase, brush: ctx.live_tile_brush }];
        self.present_local_brush_ring_layer_tiles(
            mgr,
            LayerLocalBrushRingCtx {
                layer_id: ctx.layer_id,
                view: ctx.view,
                scope_gen: ctx.scope_gen,
                layer_seq: ctx.layer_seq,
                frame: ctx.frame,
                elapsed_ms: ctx.elapsed_ms,
                hidden_layers_mask: ctx.hidden_layers_mask,
                tiles: ctx.tiles,
                dynamic_items: ctx.dynamic_items,
                local_brushes: &single,
                previews: ctx.previews,
            },
            resolve_media,
            uploads,
            active_async_set,
            async_jobs_to_schedule,
        )
    }

    fn present_local_brush_ring_layer_tiles(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: LayerLocalBrushRingCtx<'_>,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
        uploads: &mut Vec<PendingUpload>,
        active_async_set: &mut BTreeSet<LayerTileKey>,
        async_jobs_to_schedule: &mut Vec<(LayerTileKey, u64, u64)>,
    ) -> Result<AsyncDynCounts> {
        struct DirtyLocalTile {
            tile: TileKey,
            dyn_sig: u64,
            bg_sig: u64,
            has_anim: bool,
        }
        let mut counts = AsyncDynCounts::default();
        let mut single_groups: Vec<(usize, Vec<DirtyLocalTile>)> = Vec::new();
        let mut multi_tiles: Vec<(DirtyLocalTile, Vec<usize>)> = Vec::new();
        let layout = self.atlas.layout();
        let layer_brush_ids: Vec<StrokeId> = ctx.local_brushes.iter().filter(|b| b.layer == ctx.layer_id).map(|b| b.id).collect();

        for &tile in ctx.tiles {
            let phys = tile.physical_rect();
            let lkey = LayerTileKey::new(tile, ctx.layer_id);
            let dkey = LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: true };
            let dyn_sig =
                compute_dynamic_layer_tile_sig_with_ring(ctx.scope_gen, ctx.layer_seq, ctx.layer_id, ctx.local_brushes, tile, phys, ctx.dynamic_items);
            if dyn_sig != 0
                && let Some((slot, meta)) = self.atlas.get_slot(dkey, ctx.frame)
                && meta.scope_gen == ctx.scope_gen
                && meta.dynamic_sig == dyn_sig
                && !self.atlas.is_superseded_by_empty(ctx.layer_id, tile, ctx.scope_gen, meta.validated_seq)
                && mgr.is_layer_tile_valid_at(lkey, meta.validated_seq)
            {
                self.touch_resident_static_slot(ctx.layer_id, tile, ctx.scope_gen, ctx.frame);
                if let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, ctx.view)?;
                }
                continue;
            }
            let has_anim = ctx.dynamic_items.anim_media.iter().any(|(l, r, _)| *l == ctx.layer_id && r.intersects(&phys));
            let bg_sig = if has_anim {
                compute_bg_anim_layer_tile_sig_excluding(ctx.scope_gen, ctx.layer_seq, ctx.layer_id, &layer_brush_ids, phys, ctx.dynamic_items)
            } else {
                0
            };
            let matching: Vec<usize> = ctx
                .local_brushes
                .iter()
                .enumerate()
                .filter(|(_, lb)| {
                    lb.layer == ctx.layer_id
                        && ctx.dynamic_items.previews.iter().any(|(l, r, (sid, _))| *l == ctx.layer_id && *sid == lb.id && r.intersects(&phys))
                })
                .map(|(i, _)| i)
                .collect();
            let entry = DirtyLocalTile { tile, dyn_sig, bg_sig, has_anim };
            if matching.len() == 1
                && let Some(&owner_idx) = matching.first()
            {
                if let Some((_, group)) = single_groups.iter_mut().find(|(idx, _)| *idx == owner_idx) {
                    group.push(entry);
                } else {
                    single_groups.push((owner_idx, vec![entry]));
                }
            } else if !matching.is_empty() {
                multi_tiles.push((entry, matching));
            }
        }

        // Single-ring-brush tiles: group by owner stroke so Rayon batches multi-tile strokes cleanly.
        for (owner_idx, group) in single_groups {
            let Some(owner) = ctx.local_brushes.get(owner_idx) else {
                continue;
            };
            let batch_inputs: Vec<_> = group
                .iter()
                .map(|d| {
                    let arg = owner.brush.and_then(|lb| lb.get_prepared_tile(d.tile)).map(|(_, r)| (owner.id, r));
                    (d.tile, d.bg_sig, d.has_anim, arg)
                })
                .collect();
            let composed_batch = mgr
                .render_live_layer_tiles_nonblocking(ctx.layer_id, &batch_inputs, owner.id, ctx.elapsed_ms, ctx.previews, resolve_media)
                .map_err(|e| e.to_string())?;
            for (d, (_, composed)) in group.into_iter().zip(composed_batch) {
                self.finish_local_brush_tile(
                    mgr,
                    &ctx,
                    d.tile,
                    d.dyn_sig,
                    d.bg_sig,
                    d.has_anim,
                    owner.is_erase,
                    Some(owner.id),
                    composed,
                    uploads,
                    active_async_set,
                    async_jobs_to_schedule,
                    &mut counts,
                )?;
            }
        }

        // Multi-ring-brush overlapping tiles (`PERF-09A`): group by per-tile earliest `tile_sid`
        // (matching `single_groups` above) so each `render_live_layer_tiles_nonblocking` batch
        // preserves exact per-tile `live_handoff` exclusion while staying batched in the common
        // 2-stroke overlap case, then collect all `(PreparedMultiTile, LayerTileComposeResult)`
        // work items across groups and run one Rayon `into_par_iter()` across all tiles on native.
        if !multi_tiles.is_empty() {
            type LiveStrokeRaster<'a> = (StrokeId, &'a photocraft_engine::world_brush::RasterizedBrushStroke);
            type LiveBaseTileRequest<'a> = (TileKey, u64, bool, Option<LiveStrokeRaster<'a>>);
            struct PreparedMultiTile<'a> {
                desc: DirtyLocalTile,
                any_erase: bool,
                all_aliased: bool,
                previews_and_rasters: Vec<(&'a SharedStroke, Option<LiveStrokeRaster<'a>>)>,
            }
            let mut multi_groups: Vec<(StrokeId, Vec<LiveBaseTileRequest<'_>>, Vec<PreparedMultiTile<'_>>)> = Vec::new();

            for (d, matching) in multi_tiles {
                let tile = d.tile;
                let phys = tile.physical_rect();
                let mut active_previews: Vec<&SharedStroke> = ctx
                    .previews
                    .iter()
                    .filter(|p| {
                        p.visible
                            && p.stroke.layer == ctx.layer_id
                            && !mgr.scene().is_some_and(|s| s.world().strokes.contains_key(&p.stroke.id))
                            && stroke_world_rect(&p.stroke).is_ok_and(|r| r.intersects(&phys))
                    })
                    .collect();
                active_previews.sort_unstable_by_key(|p| (p.created_revision, p.device, p.stroke.id));
                let tile_sid = active_previews
                    .iter()
                    .find_map(|p| ctx.local_brushes.iter().find(|lb| lb.id == p.stroke.id).map(|lb| lb.id))
                    .or_else(|| matching.first().and_then(|&i| ctx.local_brushes.get(i)).map(|lb| lb.id));
                let Some(sid) = tile_sid else {
                    continue;
                };
                let all_aliased = are_preview_refs_aliased(&active_previews);
                let any_erase = matching.iter().filter_map(|&i| ctx.local_brushes.get(i)).any(|b| b.is_erase);
                let previews_and_rasters = active_previews
                    .into_iter()
                    .map(|shared| {
                        let live_raster = ctx
                            .local_brushes
                            .iter()
                            .find(|lb| lb.id == shared.stroke.id)
                            .and_then(|lb| lb.brush)
                            .and_then(|lb| lb.get_prepared_tile(tile))
                            .map(|(_, r)| (shared.stroke.id, r));
                        (shared, live_raster)
                    })
                    .collect();
                let base_req = (tile, d.bg_sig, d.has_anim, None);
                let prepared = PreparedMultiTile { desc: d, any_erase, all_aliased, previews_and_rasters };
                if let Some((_, base_reqs, items)) = multi_groups.iter_mut().find(|(group_sid, _, _)| *group_sid == sid) {
                    base_reqs.push(base_req);
                    items.push(prepared);
                } else {
                    multi_groups.push((sid, vec![base_req], vec![prepared]));
                }
            }

            let total_multi: usize = multi_groups.iter().map(|(_, _, items)| items.len()).sum();
            let mut work_items: Vec<(PreparedMultiTile<'_>, photocraft_engine::world_tiles::LayerTileComposeResult)> = Vec::with_capacity(total_multi);
            for (group_sid, base_requests, prepared_items) in multi_groups {
                if base_requests.is_empty() {
                    continue;
                }
                let base_batch = mgr
                    .render_live_layer_tiles_nonblocking(ctx.layer_id, &base_requests, group_sid, ctx.elapsed_ms, &[], resolve_media)
                    .map_err(|e| e.to_string())?;
                work_items.extend(prepared_items.into_iter().zip(base_batch.into_iter().map(|(_, composed)| composed)));
            }

            if !work_items.is_empty() {
                let layer_id = ctx.layer_id;
                let composite_item =
                    |(item, mut composed): (PreparedMultiTile<'_>, photocraft_engine::world_tiles::LayerTileComposeResult)| -> Result<(DirtyLocalTile, bool, photocraft_engine::world_tiles::LayerTileComposeResult)> {
                        let lkey = LayerTileKey::new(item.desc.tile, layer_id);
                        let mut current = composed.rgba8;
                        let mut rendered = 0usize;
                        for &(shared, live_raster) in &item.previews_and_rasters {
                            current = photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
                                lkey,
                                &shared.stroke,
                                live_raster,
                                current.as_deref(),
                                item.all_aliased,
                            )
                            .map_err(|e| e.to_string())?;
                            rendered = rendered.saturating_add(1);
                        }
                        composed.rgba8 = current;
                        composed.rendered_objects = rendered;
                        Ok((item.desc, item.any_erase, composed))
                    };
                #[cfg(not(target_arch = "wasm32"))]
                let composited: Vec<Result<(DirtyLocalTile, bool, photocraft_engine::world_tiles::LayerTileComposeResult)>> = if work_items.len() >= 2 {
                    use rayon::prelude::*;
                    work_items.into_par_iter().map(composite_item).collect()
                } else {
                    work_items.into_iter().map(composite_item).collect()
                };
                #[cfg(target_arch = "wasm32")]
                let composited: Vec<Result<(DirtyLocalTile, bool, photocraft_engine::world_tiles::LayerTileComposeResult)>> =
                    work_items.into_iter().map(composite_item).collect();

                for res in composited {
                    let (d, any_erase, composed) = res?;
                    // Do not record a single-stroke `live_handoff` entry for a multi-stroke composite:
                    // `live_handoff` tracks per-stroke causal ownership, so recording `A + B` under one ID
                    // would corrupt `get_exact_live_layer_handoff` and double-composite after a `layer_seq`
                    // bump while earlier strokes remain unabsorbed previews.
                    self.finish_local_brush_tile(
                        mgr,
                        &ctx,
                        d.tile,
                        d.dyn_sig,
                        d.bg_sig,
                        d.has_anim,
                        any_erase,
                        None,
                        composed,
                        uploads,
                        active_async_set,
                        async_jobs_to_schedule,
                        &mut counts,
                    )?;
                }
            }
        }
        Ok(counts)
    }

    fn try_present_async_dynamic_resident_no_alloc(
        &mut self,
        mgr: &WorldTileManager,
        ctx: &TileLayerPassCtx<'_>,
        layer_seq: u64,
        tile: TileKey,
    ) -> Result<bool> {
        let phys = tile.physical_rect();
        let lkey = LayerTileKey::new(tile, ctx.layer_id);
        let dkey = LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: true };
        let dyn_sig = compute_dynamic_layer_tile_sig(ctx.scope_gen, layer_seq, ctx.layer_id, None, 0, phys, ctx.dynamic_items);
        if dyn_sig != 0
            && self.atlas.peek_slot(dkey).is_some_and(|(_, meta)| {
                meta.scope_gen == ctx.scope_gen
                    && meta.pending_assets == 0
                    && meta.dynamic_sig == dyn_sig
                    && !self.atlas.is_superseded_by_empty(ctx.layer_id, tile, ctx.scope_gen, meta.validated_seq)
                    && mgr.is_layer_tile_valid_at(lkey, meta.validated_seq)
            })
            && let Some((slot, _)) = self.atlas.get_slot(dkey, ctx.frame)
        {
            self.atlas.update_validated_seq(slot, layer_seq);
            if let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) {
                batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
            }
            return Ok(true);
        }
        Ok(false)
    }
    fn present_single_async_dynamic_tile_alloc_or_fallback(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &TileLayerPassCtx<'_>,
        layer_seq: u64,
        tile: TileKey,
        state: &mut InteractiveFrameState,
    ) -> Result<()> {
        let phys = tile.physical_rect();
        let lkey = LayerTileKey::new(tile, ctx.layer_id);
        let dkey = LayerTileSlotKey { layer_id: ctx.layer_id, tile, dynamic: true };
        let dyn_sig = compute_dynamic_layer_tile_sig(ctx.scope_gen, layer_seq, ctx.layer_id, None, 0, phys, ctx.dynamic_items);

        // Completed async dynamic layer tile ready in CPU cache.
        if state.async_dyn_uploads_used < self.budget.max_uploads_per_frame
            && let Some(dyn_cpu) = mgr.get_valid_dynamic_layer_tile(lkey, dyn_sig)
        {
            state.pending_assets = state.pending_assets.saturating_add(dyn_cpu.pending_assets);
            let Some(rgba8) = dyn_cpu.rgba8 else {
                self.atlas.remove_slot(dkey);
                return Ok(());
            };
            if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                key: dkey,
                kind: LayerSlotKind::Dynamic,
                origin: SlotOrigin::Dynamic,
                validated_seq: dyn_cpu.validated_seq,
                scope_gen: ctx.scope_gen,
                frame: ctx.frame,
                hidden_layers_mask: ctx.hidden_layers_mask,
            })? {
                let cached_sig = if dyn_cpu.pending_assets == 0 { dyn_sig } else { 0 };
                self.atlas.set_dynamic_sig(slot, cached_sig);
                self.atlas.set_pending_assets(slot, dyn_cpu.pending_assets, ctx.patch_assets_gen);
                state.uploads.push(PendingUpload { slot, rgba8 });
                state.async_dyn_uploads_used += 1;
                if let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) {
                    batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
                }
                return Ok(());
            }
        }

        // Schedule async recomposition and hold last valid presentation seamlessly.
        state.async_jobs_to_schedule.push((lkey, dyn_sig, ctx.elapsed_ms));
        state.anim_pending_tiles = state.anim_pending_tiles.saturating_add(1);

        if let Some((slot, meta)) = self.atlas.get_slot(dkey, ctx.frame)
            && meta.scope_gen == ctx.scope_gen
            && !meta.provisional
            && !self.atlas.is_superseded_by_empty(ctx.layer_id, tile, ctx.scope_gen, meta.validated_seq)
            && mgr.is_layer_tile_valid_at(lkey, meta.validated_seq)
        {
            if let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) {
                batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
            }
            return Ok(());
        }
        if state.async_dyn_uploads_used < self.budget.max_uploads_per_frame
            && let Some(prev_dyn) = mgr.get_any_valid_dynamic_layer_tile(lkey)
        {
            let Some(rgba8) = prev_dyn.rgba8 else {
                return Ok(());
            };
            if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                key: dkey,
                kind: LayerSlotKind::Dynamic,
                origin: SlotOrigin::Dynamic,
                validated_seq: prev_dyn.validated_seq,
                scope_gen: ctx.scope_gen,
                frame: ctx.frame,
                hidden_layers_mask: ctx.hidden_layers_mask,
            })? {
                self.atlas.set_dynamic_sig(slot, prev_dyn.dynamic_sig);
                self.atlas.set_pending_assets(slot, prev_dyn.pending_assets, ctx.patch_assets_gen);
                state.uploads.push(PendingUpload { slot, rgba8 });
                state.async_dyn_uploads_used += 1;
                if let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) {
                    batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
                }
                return Ok(());
            }
        }

        state.pending_tiles = state.pending_tiles.saturating_add(1);
        let fb = self.present_cold_or_stale_layer_tile(
            mgr,
            &LayerFallbackCtx {
                layer_id: ctx.layer_id,
                target: tile,
                view: ctx.view,
                scope_gen: ctx.scope_gen,
                frame: ctx.frame,
                hidden_layers_mask: ctx.hidden_layers_mask,
            },
            ctx.retain_stale_for_review,
            &mut state.uploads,
            &mut state.static_uploads_used,
            &mut state.fallback_child_quads_remaining,
        )?;
        if fb.drew_any {
            state.fallback_tiles = state.fallback_tiles.saturating_add(1);
        }
        if fb.had_overlap
            && let Some(slot) = state.layer_has_overlap.get_mut(usize::from(ctx.layer_id))
        {
            *slot = true;
        }
        if !fb.fully_covered {
            state.missing_no_fallback.push(lkey);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn present_cold_or_stale_layer_tile(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &LayerFallbackCtx<'_>,
        retain_stale_for_review: bool,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        fallback_child_quads_remaining: &mut usize,
    ) -> Result<FallbackResult> {
        let layer_id = ctx.layer_id;
        let tile = ctx.target;
        let scope_gen = ctx.scope_gen;
        let frame = ctx.frame;
        let lkey = LayerTileKey::new(tile, layer_id);
        let skey = LayerTileSlotKey { layer_id, tile, dynamic: false };
        let dkey = LayerTileSlotKey { layer_id, tile, dynamic: true };
        let stat_peek = self.atlas.peek_slot(skey).filter(|(_, m)| m.scope_gen == scope_gen);
        let mut dyn_peek = self
            .atlas
            .peek_slot(dkey)
            .filter(|(_, m)| m.scope_gen == scope_gen && !self.atlas.is_superseded_by_empty(layer_id, tile, scope_gen, m.validated_seq));
        // EW24-02 parity for non-provisional dynamic slots: an ancient stale pre-zoom `dkey`
        // surviving in Tier 4 (`last_frame + 1 < frame`) must be evicted rather than resurrected
        // or keeping an ancient `skey` alive across zoom cycles.
        if let Some((_, dmeta)) = dyn_peek
            && !dmeta.provisional
            && !mgr.is_layer_tile_valid_at(lkey, dmeta.validated_seq)
            && !retain_stale_for_review
            && !self.live_blend_handoff.contains_key(&lkey)
            && dmeta.last_frame.saturating_add(1) < frame
        {
            self.atlas.remove_slot(dkey);
            dyn_peek = None;
        }

        if let Some(&handoff_seq) = self.live_blend_handoff.get(&lkey)
            && let Some((_, dmeta)) = dyn_peek
            && dmeta.validated_seq >= handoff_seq
            && stat_peek.is_none_or(|(_, smeta)| dmeta.validated_seq >= smeta.validated_seq)
            && !has_fresher_finer_layer_fallback(mgr, &self.atlas, layer_id, tile, scope_gen, dmeta.validated_seq)
            && let Some((slot, _)) = self.atlas.get_slot(dkey, frame)
        {
            if !dmeta.provisional {
                self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
            }
            if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
            }
            return Ok(FallbackResult { drew_any: true, fully_covered: true, had_overlap: false });
        }

        let dyn_fresher_than_stat = dyn_peek.is_some_and(|(_, dmeta)| {
            if !dmeta.provisional {
                stat_peek.is_none_or(|(_, smeta)| dmeta.validated_seq >= smeta.validated_seq)
            } else if !dmeta.erase_provisional {
                stat_peek.is_none_or(|(_, smeta)| {
                    dmeta.validated_seq > smeta.validated_seq
                        || (dmeta.validated_seq == smeta.validated_seq && !mgr.is_layer_tile_valid_at(lkey, smeta.validated_seq))
                })
            } else {
                false
            }
        });
        if dyn_fresher_than_stat
            && let Some((_, dmeta)) = dyn_peek
            && (mgr.is_layer_tile_valid_at(lkey, dmeta.validated_seq)
                || if !dmeta.provisional {
                    !has_fresher_finer_layer_fallback(mgr, &self.atlas, layer_id, tile, scope_gen, dmeta.validated_seq)
                } else {
                    !has_fresher_layer_fallback(mgr, &self.atlas, layer_id, tile, scope_gen, dmeta.validated_seq)
                })
            && let Some((slot, _)) = self.atlas.get_slot(dkey, frame)
        {
            if !dmeta.provisional {
                self.touch_resident_static_slot(layer_id, tile, scope_gen, frame);
            }
            if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
            }
            return Ok(FallbackResult { drew_any: true, fully_covered: !dmeta.provisional, had_overlap: false });
        }

        if let Some((_, smeta)) = stat_peek {
            let is_valid = mgr.is_layer_tile_valid_at(lkey, smeta.validated_seq);
            let eff_last_frame = dyn_peek.map_or(smeta.last_frame, |(_, dm)| smeta.last_frame.max(dm.last_frame));
            if !is_valid && !retain_stale_for_review && eff_last_frame.saturating_add(1) < frame {
                self.atlas.remove_slot(skey);
                self.pinned_overview_tiles.remove(&lkey);
            } else if (is_valid || !has_fresher_finer_layer_fallback(mgr, &self.atlas, layer_id, tile, scope_gen, smeta.validated_seq))
                && let Some((slot, _)) = self.atlas.get_slot(skey, frame)
            {
                let mut drew_backdrop = false;
                let child_quads = if !is_valid {
                    let (children, children_full, _) = self.collect_layer_b_children(
                        mgr,
                        ctx,
                        false,
                        false,
                        smeta.validated_seq,
                        uploads,
                        static_uploads_used,
                        fallback_child_quads_remaining,
                    )?;
                    if !children_full {
                        if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                            batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
                        }
                        drew_backdrop = true;
                    }
                    children
                } else {
                    if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                        batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
                    }
                    drew_backdrop = true;
                    Vec::new()
                };
                let layout = self.atlas.layout();
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    for &(rect, local_uv, cslot) in &child_quads {
                        batch.push_slot_rect(rect, local_uv, cslot, layout, ctx.view)?;
                    }
                }
                return Ok(FallbackResult { drew_any: true, fully_covered: is_valid, had_overlap: drew_backdrop && !child_quads.is_empty() });
            }
        }

        let fb = self.try_draw_layer_fallback(mgr, ctx, uploads, static_uploads_used, fallback_child_quads_remaining)?;
        if fb.drew_any {
            return Ok(fb);
        }
        if let Some((_, smeta)) = self.atlas.peek_slot(skey).filter(|(_, m)| m.scope_gen == scope_gen)
            && let Some((slot, _)) = self.atlas.get_slot(skey, frame)
        {
            let is_valid = mgr.is_layer_tile_valid_at(lkey, smeta.validated_seq);
            if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
            }
            return Ok(FallbackResult { drew_any: true, fully_covered: is_valid, had_overlap: false });
        }
        if dyn_peek.is_some()
            && let Some((slot, _)) = self.atlas.get_slot(dkey, frame)
        {
            if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                batch.push_slot_tile(tile, slot, self.atlas.layout(), ctx.view)?;
            }
            return Ok(FallbackResult { drew_any: true, fully_covered: false, had_overlap: false });
        }
        Ok(fb)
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
    /// and headless verification). Composes visible per-layer tiles and runs the real
    /// multi-layer 16-mode GPU compositor.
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
        self.atlas.begin_frame(frame);
        self.last_rendered_clean_static = false;
        for q in &mut self.layer_quads {
            q.clear();
        }

        let mut decoded_cache: BTreeMap<AssetHash, Arc<RgbaFrame>> = BTreeMap::new();
        let mut pending_assets: BTreeSet<AssetHash> = BTreeSet::new();
        let mut devices_seen: BTreeSet<DeviceId> = BTreeSet::new();
        let mut has_summary = false;
        let mut uploads: Vec<PendingUpload> = Vec::new();
        let index = renderer.index();
        let stack = LayerStackSpec::from_world(index.world(), 0, None, None);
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
            for (layer_id, _) in stack.visible_layers_bottom_to_top() {
                let lkey = LayerTileKey::new(tile, layer_id);
                let has_preview = previews.iter().any(|p| p.visible && p.stroke.layer == layer_id);
                if !index.layer_tile_has_content(lkey) && !has_preview {
                    continue;
                }
                let params = LayerTileComposeParams {
                    index,
                    key: lkey,
                    scope_gen: frame,
                    validated_seq: frame,
                    elapsed_ms,
                    previews,
                    live_brush: live_tile_arg,
                    live_blend: None,
                    patch_assets: None,
                    allow_parallel_brush: true,
                    cancel: None,
                };
                let composed = compose_world_layer_tile(&params, &mut |mf| {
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
                let Some(rgba8) = composed.rgba8 else {
                    continue;
                };
                let slot = self
                    .allocate_slot(SlotAllocRequest {
                        key: LayerTileSlotKey { layer_id, tile, dynamic: false },
                        kind: LayerSlotKind::Static,
                        origin: SlotOrigin::CpuStatic,
                        validated_seq: frame,
                        scope_gen: frame,
                        frame,
                        hidden_layers_mask: 0,
                    })?
                    .ok_or("GPU tile atlas exhausted for visible viewport")?;
                uploads.push(PendingUpload { slot, rgba8: Arc::new(rgba8) });
                let layout = self.atlas.layout();
                if let Some(batch) = self.layer_quads.get_mut(usize::from(layer_id)) {
                    batch.push_slot_tile(tile, slot, layout, view)?;
                }
            }
        }

        let uploads_count = uploads.len();
        let inline_uploads: &[PendingUpload] = if uploads_count <= self.staging_slots {
            &uploads
        } else {
            self.upload_pending_tiles(&uploads)?;
            &[]
        };
        let (id, layer_passes) = self.render_layer_stack(None, size, &stack, &[false; LAYER_COUNT], None, inline_uploads, &[])?;
        let uploaded_asset_bytes: u64 = decoded_cache.values().map(|f| f.rgba.len() as u64).sum();
        let total_vertices: usize = self.layer_quads.iter().map(TileQuadBatch::vertex_count).sum();
        let total_indices: usize = self.layer_quads.iter().map(|q| q.index_count() as usize).sum();
        let mut st = Stats {
            vertices: total_vertices,
            indices: total_indices,
            layers: devices_seen.len().max(usize::from(has_summary)),
            texture_bytes: u64::from(size[0]) * u64::from(size[1]) * 4,
            uploaded_asset_bytes,
            pending_assets: pending_assets.len(),
            tile_array_bytes: self.atlas.vram_bytes(),
            visible_tiles: visible.len(),
            resident_tiles: self.atlas.resident_count(),
            fallback_tiles: 0,
            pending_tiles: 0,
            anim_pending_tiles: 0,
            uploads_this_frame: uploads_count,
            target_lod,
            is_refining: false,
            gpu_pages: self.atlas.current_pages(),
            mip_syntheses_this_frame: 0,
            mip_syntheses_total: self.mip_syntheses_total,
            layer_passes,
            ..Default::default()
        };
        self.fill_gpu_brush_stats(&mut st);
        self.stats = st;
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
}

struct LocalBrushMeta {
    idx: usize,
    id: StrokeId,
    layer: u8,
    noop_on_empty: bool,
    is_erase: bool,
}

struct LocalBrushPrep<'a> {
    meta: &'a [LocalBrushMeta],
    live_blend: Option<LiveBlendInput<'a>>,
    dynamic_items: &'a DynamicItems,
}

fn prepare_local_brush_tiles(
    mgr: &WorldTileManager,
    visible: &[TileKey],
    visible_layer_mask: u8,
    prep: LocalBrushPrep<'_>,
    live_brushes: &mut [&mut LiveTileBrush],
) -> Result<()> {
    for m in prep.meta {
        let lbl = m.layer;
        if (visible_layer_mask & (1u8 << lbl)) == 0 {
            continue;
        }
        let mut tiles_for_brush: Vec<TileKey> = Vec::new();
        for &tile in visible {
            let phys = tile.physical_rect();
            if prep.live_blend.is_some_and(|lb| lb.preview.layer == lbl && lb.total_dirty.intersects(&phys)) {
                continue;
            }
            if prep.dynamic_items.previews.iter().any(|(l, r, (sid, _))| *l == lbl && *sid == m.id && r.intersects(&phys)) {
                if m.noop_on_empty {
                    let lkey = LayerTileKey::new(tile, lbl);
                    let has_other_preview_or_anim = prep.dynamic_items.previews.iter().any(|(l, r, (sid, _))| *l == lbl && *sid != m.id && r.intersects(&phys))
                        || prep.dynamic_items.anim_media.iter().any(|(l, r, _)| *l == lbl && r.intersects(&phys));
                    if !has_other_preview_or_anim && mgr.is_layer_tile_empty(lkey) && mgr.get_live_blend_layer_handoff(lkey).is_none() {
                        continue;
                    }
                }
                tiles_for_brush.push(tile);
            }
        }
        if !tiles_for_brush.is_empty()
            && let Some(lb) = live_brushes.get_mut(m.idx)
        {
            lb.prepare_tiles(&tiles_for_brush).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn are_preview_refs_aliased(previews: &[&SharedStroke]) -> bool {
    let mut any = false;
    for p in previews {
        if let Some(b) = p.stroke.brush.as_deref() {
            any = true;
            if !b.aliased {
                return false;
            }
        }
    }
    any
}

struct LayerLiveBlendCtx<'a> {
    layer_id: u8,
    view: &'a Viewport,
    scope_gen: u64,
    layer_seq: u64,
    frame: u64,
    elapsed_ms: u64,
    hidden_layers_mask: u8,
    tiles: &'a [TileKey],
    dynamic_items: &'a DynamicItems,
    live_blend: LiveBlendInput<'a>,
    previews: &'a [SharedStroke],
}

#[cfg(test)]
struct LayerLocalBrushCtx<'a> {
    layer_id: u8,
    view: &'a Viewport,
    scope_gen: u64,
    layer_seq: u64,
    frame: u64,
    elapsed_ms: u64,
    hidden_layers_mask: u8,
    tiles: &'a [TileKey],
    dynamic_items: &'a DynamicItems,
    live_stroke_id: StrokeId,
    live_tile_brush: Option<&'a LiveTileBrush>,
    previews: &'a [SharedStroke],
}

struct LayerLocalBrushRingCtx<'a> {
    layer_id: u8,
    view: &'a Viewport,
    scope_gen: u64,
    layer_seq: u64,
    frame: u64,
    elapsed_ms: u64,
    hidden_layers_mask: u8,
    tiles: &'a [TileKey],
    dynamic_items: &'a DynamicItems,
    local_brushes: &'a [FrameLocalBrush<'a>],
    previews: &'a [SharedStroke],
}

/// Per-layer active preview strokes and animated media items intersecting the viewport.
pub(crate) struct DynamicItems {
    pub(crate) previews: Vec<(u8, WorldRect, (StrokeId, u64))>,
    pub(crate) anim_media: Vec<(u8, WorldRect, u64)>,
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
    let mut ordered_previews: Vec<(u64, DeviceId, StrokeId, u8, WorldRect, u64)> = Vec::new();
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
            ordered_previews.push((p.created_revision, p.device, p.stroke.id, p.stroke.layer, rect, sig));
        }
    }
    ordered_previews.sort_unstable_by_key(|&(rev, dev, sid, _, _, _)| (rev, dev, sid));
    let prev_list = ordered_previews.into_iter().map(|(_, _, sid, layer, rect, sig)| (layer, rect, (sid, sig))).collect();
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
                    sig = fnv_u64(sig, u64::from(mgr.has_media_frame(&f_desc.hash)));
                }
                anim_list.push((shared.media.layer, entry.rect, sig));
            }
        }
    }
    Ok(DynamicItems { previews: prev_list, anim_media: anim_list })
}

fn compute_dynamic_layer_tile_sig_with_ring(
    scope_gen: u64,
    layer_seq: u64,
    layer_id: u8,
    local_brushes: &[FrameLocalBrush<'_>],
    tile: TileKey,
    phys: WorldRect,
    items: &DynamicItems,
) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325_u64;
    h = fnv_u64(h, scope_gen);
    h = fnv_u64(h, layer_seq);
    h = fnv_u64(h, u64::from(layer_id));
    for (l, r, (sid, psig)) in &items.previews {
        if *l == layer_id && r.intersects(&phys) {
            if let Some(lb) = local_brushes.iter().find(|b| b.id == *sid) {
                let live_rev = lb.brush.and_then(|b| b.get_prepared_tile(tile)).map_or(0, |(rev, _)| rev);
                h = fnv_bytes(h, sid.as_str().as_bytes());
                h = fnv_u64(h, live_rev ^ 0xA5A5_5A5A_F0F0_0F0F);
            } else {
                h = fnv_u64(h, *psig);
            }
        }
    }
    for (l, r, msig) in &items.anim_media {
        if *l == layer_id && r.intersects(&phys) {
            h = fnv_u64(h, *msig);
        }
    }
    if h == 0 { 1 } else { h }
}

pub(crate) fn compute_dynamic_layer_tile_sig(
    scope_gen: u64,
    layer_seq: u64,
    layer_id: u8,
    live_stroke_id: Option<StrokeId>,
    live_rev: u64,
    phys: WorldRect,
    items: &DynamicItems,
) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325_u64;
    h = fnv_u64(h, scope_gen);
    h = fnv_u64(h, layer_seq);
    h = fnv_u64(h, u64::from(layer_id));
    h = fnv_u64(h, live_rev);
    for (l, r, (sid, psig)) in &items.previews {
        if *l == layer_id && r.intersects(&phys) {
            if live_stroke_id == Some(*sid) {
                h = fnv_bytes(h, sid.as_str().as_bytes());
                h = fnv_u64(h, live_rev ^ 0xA5A5_5A5A_F0F0_0F0F);
            } else {
                h = fnv_u64(h, *psig);
            }
        }
    }
    for (l, r, msig) in &items.anim_media {
        if *l == layer_id && r.intersects(&phys) {
            h = fnv_u64(h, *msig);
        }
    }
    if h == 0 { 1 } else { h }
}

pub(crate) fn compute_live_blend_layer_tile_sig(
    scope_gen: u64,
    layer_seq: u64,
    layer_id: u8,
    blend_id: u64,
    tile_rev: u64,
    phys: WorldRect,
    items: &DynamicItems,
) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325_u64;
    h = fnv_u64(h, scope_gen);
    h = fnv_u64(h, layer_seq);
    h = fnv_u64(h, u64::from(layer_id));
    h = fnv_u64(h, blend_id ^ 0x5B5B_5B5B_A3A3_A3A3);
    h = fnv_u64(h, tile_rev);
    for (l, r, (_, psig)) in &items.previews {
        if *l == layer_id && r.intersects(&phys) {
            h = fnv_u64(h, *psig);
        }
    }
    for (l, r, msig) in &items.anim_media {
        if *l == layer_id && r.intersects(&phys) {
            h = fnv_u64(h, *msig);
        }
    }
    if h == 0 { 1 } else { h }
}

pub(crate) fn compute_bg_anim_layer_tile_sig_excluding(
    scope_gen: u64,
    layer_seq: u64,
    layer_id: u8,
    exclude_stroke_ids: &[StrokeId],
    phys: WorldRect,
    items: &DynamicItems,
) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325_u64;
    h = fnv_u64(h, scope_gen);
    h = fnv_u64(h, layer_seq);
    h = fnv_u64(h, u64::from(layer_id));
    for (l, r, (sid, psig)) in &items.previews {
        if *l == layer_id && !exclude_stroke_ids.contains(sid) && r.intersects(&phys) {
            h = fnv_u64(h, *psig);
        }
    }
    for (l, r, msig) in &items.anim_media {
        if *l == layer_id && r.intersects(&phys) {
            h = fnv_u64(h, *msig);
        }
    }
    if h == 0 { 1 } else { h }
}

#[derive(Default)]
struct AsyncDynCounts {
    pending_assets: usize,
    anim_pending_tiles: usize,
    pending_tiles: usize,
}
