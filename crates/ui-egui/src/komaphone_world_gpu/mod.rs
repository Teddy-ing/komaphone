//! Single-pass `260×260×N` `Texture2DArray` shared-canvas GPU tile presenter.
//!
//! Replaces per-stroke GPU render passes and screen-space cache wipes with
//! world-space LOD tiles (`256` interior + `2 px` directly rasterized apron),
//! a reusable staging ring, reconciled desktop (`256`-layer, `66.02 MiB`) and
//! Safe-GPU/WARP (`128`-layer, `33.01 MiB`) budgets, non-blocking progressive
//! refinement with temporary coarse/fine fallback, and a pure-CPU fallback when
//! `gpu_render_state` is unavailable.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use eframe::{egui_wgpu::RenderState, wgpu};
#[cfg(test)]
use photocraft_engine::scene::spatial::fallback_quads;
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
        shared::{DeviceId, SharedStroke, media::MediaFrame},
        spatial::{MAX_TILE_LOD, TILE_PHYSICAL, TileKey, WorldRect, select_target_lod, stroke_world_rect, viewport_world_rect, visible_tiles},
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

mod fallback;
mod shader;
#[cfg(test)]
mod w1_m4_tests;

pub(crate) mod atlas;
pub(crate) mod compositor_shader;
pub(crate) mod mip;
#[cfg(test)]
mod run1_shader_tests;

use fallback::{
    FallbackResult, enqueue_rapid_zoom_parents, has_fresher_fallback, is_undo_or_visibility_edit, preregister_visible_anim_frames, visible_object_count,
};

pub use geometry::CpuTilePresenter;
use geometry::{SlotKind, TileAtlas, TileQuadBatch};

pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const MAX_PIXELS: u64 = 8_388_608;
const MAX_LIVE_BLEND_HANDOFF_TILES: usize = 64;
const MAX_FALLBACK_CHILD_QUADS_PER_FRAME: usize = 256;
pub(super) const RAPID_ZOOM_PARENT_PREFETCH_CAP: usize = 16;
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
}

pub(super) struct OutputSurface {
    pub(super) _texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
}

pub(super) struct Targets {
    pub(super) size: [u32; 2],
    pub(super) output: OutputSurface,
    pub(super) id: egui::TextureId,
}

pub(super) struct PendingUpload {
    pub(super) layer: u32,
    pub(super) rgba8: Arc<Vec<u8>>,
}

pub struct WorldGpu {
    pub(super) rs: RenderState,
    pub(super) health: photocraft_gpu::DeviceHealth,
    pub(super) budget: TileBudget,
    pub(super) tile_array: wgpu::Texture,
    pub(super) tile_bind: wgpu::BindGroup,
    pub(super) tile_pipeline: wgpu::RenderPipeline,
    pub(super) staging_ring: wgpu::Buffer,
    pub(super) staging_slots: usize,
    pub(super) pad_scratch: Vec<u8>,
    atlas: TileAtlas,
    quads: TileQuadBatch,
    pub(super) targets: Option<Targets>,
    pub(super) last_scope_gen: u64,
    pub(super) last_layers_vis_gen: u64,
    pub(super) last_lod: Option<u8>,
    pub(super) last_zoom_sample: Option<(u8, f64)>,
    pub(super) rapid_zoom_prefetch_frames: u8,
    pub(super) last_presented_view: Option<Viewport>,
    pub(super) held_review_frames: u32,
    pub(super) last_edit_seq: u64,
    pub(super) last_world_rev: u64,
    pub(super) last_visible_objects: usize,
    pub(super) last_total_objects: usize,
    pub(super) stationary_vis_view: Option<(u64, Viewport)>,
    pub(super) live_blend_handoff: BTreeMap<TileKey, u64>,
    pub(super) pinned_overview_tiles: BTreeSet<TileKey>,
    pub(super) frame_counter: u64,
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
    pub fn budget(&self) -> TileBudget {
        self.budget
    }

    #[cfg(test)]
    pub(crate) fn held_review_frames(&self) -> u32 {
        self.held_review_frames
    }

    pub(crate) fn clear_live_blend_handoff(&mut self) {
        self.live_blend_handoff.clear();
    }

    pub(crate) fn clear_provisional_dynamic_slots(&mut self) {
        self.atlas.clear_provisional_dynamic_slots();
    }

    /// Resolve the active target LOD using the presenter's hysteresis state so
    /// `LiveTileBrush` and `present_interactive` always target the exact same LOD.
    pub fn target_lod(&self, view: &Viewport, density: f32) -> Result<u8> {
        select_target_lod(view, density, self.budget.max_visible_tiles, self.last_lod).map_err(|e| e.to_string())
    }

    pub fn purge_slots(&mut self) {
        self.atlas.clear();
        self.last_layers_vis_gen = 0;
        self.last_lod = None;
        self.last_zoom_sample = None;
        self.rapid_zoom_prefetch_frames = 0;
        self.last_presented_view = None;
        self.held_review_frames = 0;
        self.last_edit_seq = 0;
        self.last_world_rev = 0;
        self.last_visible_objects = 0;
        self.last_total_objects = 0;
        self.stationary_vis_view = None;
        self.live_blend_handoff.clear();
        self.pinned_overview_tiles.clear();
    }

    fn record_live_blend_handoff(&mut self, tile: TileKey, edit_seq: u64) {
        if !self.live_blend_handoff.contains_key(&tile)
            && self.live_blend_handoff.len() >= MAX_LIVE_BLEND_HANDOFF_TILES
            && let Some(evict) = self.live_blend_handoff.iter().min_by_key(|&(&k, &seq)| (seq, k)).map(|(&k, _)| k)
        {
            self.live_blend_handoff.remove(&evict);
        }
        self.live_blend_handoff.insert(tile, edit_seq);
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_overview_pins(
        &mut self,
        mgr: &mut WorldTileManager,
        scope_gen: u64,
        layers_vis_gen: u64,
        patch_assets_gen: u64,
        frame: u64,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
    ) {
        self.atlas.set_overview_pin_cap(mgr.overview_pin_cap());
        let desired_overview = mgr.overview_tiles().clone();
        let unpin: Vec<TileKey> = self.pinned_overview_tiles.difference(&desired_overview).copied().collect();
        for tile in unpin {
            self.atlas.mark_overview_pinned(tile, scope_gen, false);
            self.pinned_overview_tiles.remove(&tile);
        }
        for &okey in &desired_overview {
            let allow_stale_root = okey.lod == MAX_TILE_LOD;
            if let Some((_, meta)) = self.atlas.peek_slot(okey, false)
                && meta.scope_gen == scope_gen
                && meta.layers_vis_gen == layers_vis_gen
                && meta.pending_assets == 0
                && (allow_stale_root || mgr.is_tile_valid_at(okey, meta.validated_seq))
            {
                if self.atlas.mark_overview_pinned(okey, scope_gen, true) {
                    self.pinned_overview_tiles.insert(okey);
                }
                continue;
            }
            if *static_uploads_used < self.budget.max_uploads_per_frame
                && let Some(cpu_tile) = mgr
                    .get_valid_cpu_tile(okey)
                    .or_else(|| allow_stale_root.then(|| mgr.get_any_cpu_tile(okey)).flatten().filter(|c| c.layers_vis_gen == layers_vis_gen))
                && cpu_tile.pending_assets == 0
                && let Some(layer) =
                    self.atlas.allocate(okey, false, SlotKind::CoarseFallback, cpu_tile.validated_seq, scope_gen, cpu_tile.layers_vis_gen, frame)
            {
                self.atlas.set_pending_assets(layer, cpu_tile.pending_assets, patch_assets_gen);
                uploads.push(PendingUpload { layer, rgba8: cpu_tile.rgba8 });
                *static_uploads_used += 1;
                if self.atlas.mark_overview_pinned(okey, scope_gen, true) {
                    self.pinned_overview_tiles.insert(okey);
                }
            }
        }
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

    fn reset_scope_if_changed(&mut self, scope_gen: u64) {
        if self.last_scope_gen == scope_gen {
            return;
        }
        self.atlas.clear();
        self.last_scope_gen = scope_gen;
        self.last_layers_vis_gen = 0;
        self.last_lod = None;
        self.last_zoom_sample = None;
        self.rapid_zoom_prefetch_frames = 0;
        self.last_presented_view = None;
        self.held_review_frames = 0;
        self.last_edit_seq = 0;
        self.last_world_rev = 0;
        self.last_visible_objects = 0;
        self.last_total_objects = 0;
        self.stationary_vis_view = None;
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
        self.reset_scope_if_changed(scope_gen);
        self.frame_counter = self.frame_counter.saturating_add(1);
        let frame = self.frame_counter;

        // Drain completed worker static AND async dynamic tiles into CPU caches.
        let _completed = mgr.poll_completed();

        let prev_lod = self.last_lod;
        let target_lod = select_target_lod(view, density, self.budget.max_visible_tiles, prev_lod).map_err(|e| e.to_string())?;
        self.last_lod = Some(target_lod);
        let prefetch_parents = self.update_rapid_zoom_prefetch(view, prev_lod, target_lod);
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
        let layers_vis_gen = mgr.layers_vis_gen();
        let patch_assets_gen = mgr.patch_assets_gen();
        let layers_vis_changed = self.last_layers_vis_gen != 0 && self.last_layers_vis_gen != layers_vis_gen;
        if let Some(scene) = mgr.scene() {
            let world = scene.world();
            let vis_count = visible_object_count(world);
            let total_count = world.strokes.len().saturating_add(world.media.len()).saturating_add(world.patches.len());
            if !retain_stale_for_review
                && (layers_vis_changed
                    || (self.last_edit_seq != 0
                        && edit_seq != self.last_edit_seq
                        && is_undo_or_visibility_edit(world, self.last_world_rev, self.last_visible_objects, self.last_total_objects, vis_count, total_count)))
            {
                self.clear_live_blend_handoff();
                self.clear_provisional_dynamic_slots();
            }
            self.last_edit_seq = edit_seq;
            self.last_world_rev = world.revision;
            self.last_visible_objects = vis_count;
            self.last_total_objects = total_count;
        } else if !retain_stale_for_review && layers_vis_changed {
            self.clear_live_blend_handoff();
            self.clear_provisional_dynamic_slots();
        }
        self.last_layers_vis_gen = layers_vis_gen;
        if layers_vis_changed && !retain_stale_for_review && self.last_presented_view.as_ref() == Some(view) {
            self.stationary_vis_view = Some((layers_vis_gen, view.clone()));
        } else if retain_stale_for_review || self.stationary_vis_view.as_ref().is_some_and(|(vg, v)| *vg != layers_vis_gen || v != view) {
            self.stationary_vis_view = None;
        }
        if layers_vis_changed {
            self.live_blend_handoff.clear();
        }
        let allow_stale_vis_placeholder = self.stationary_vis_view.as_ref().is_some_and(|(vg, v)| *vg == layers_vis_gen && v == view);
        let mut fallback_child_quads_remaining = MAX_FALLBACK_CHILD_QUADS_PER_FRAME;

        let has_live_blend = live_blend.is_some() && !live_blend_tiles.is_empty();
        if let Some(lb) = live_blend
            && !live_blend_tiles.is_empty()
        {
            let blend_pending = self.present_live_blend_tiles(
                mgr,
                view,
                scope_gen,
                layers_vis_gen,
                edit_seq,
                frame,
                elapsed_ms,
                &visible,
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
            layers_vis_gen,
            edit_seq,
            frame,
            elapsed_ms,
            &visible,
            &local_brush_tiles,
            has_live_blend,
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
            layers_vis_gen,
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
            allow_stale_vis_placeholder,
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
            // 3a. Check resident GPU static slot (refuse incomplete pending_assets > 0 or mismatched layers_vis_gen).
            if let Some((layer, meta)) = self.atlas.get_slot(tile, false, frame)
                && meta.scope_gen == scope_gen
                && meta.layers_vis_gen == layers_vis_gen
                && meta.pending_assets == 0
                && mgr.is_tile_valid_at(tile, meta.validated_seq)
            {
                self.live_blend_handoff.remove(&tile);
                self.atlas.update_validated_seq(layer, mgr.edit_seq());
                self.quads.push_tile(tile, layer, view)?;
                continue;
            }

            // 3b. Check ready CPU cache (respecting per-frame upload cap).
            if let Some(cpu_tile) = mgr.get_valid_cpu_tile(tile) {
                pending_assets = pending_assets.saturating_add(cpu_tile.pending_assets);
                if cpu_tile.pending_assets > 0
                    && let Some((_, meta)) = self.atlas.peek_slot(tile, false)
                    && meta.scope_gen == scope_gen
                    && meta.layers_vis_gen == layers_vis_gen
                    && (meta.pending_assets == 0
                        || (meta.validated_seq == cpu_tile.validated_seq
                            && meta.pending_assets == cpu_tile.pending_assets
                            && meta.assets_gen == patch_assets_gen))
                    && let Some((layer, _)) = self.atlas.get_slot(tile, false, frame)
                {
                    self.quads.push_tile(tile, layer, view)?;
                    continue;
                }
                if static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(layer) = self.atlas.allocate(tile, false, SlotKind::Static, cpu_tile.validated_seq, scope_gen, layers_vis_gen, frame)
                {
                    if cpu_tile.pending_assets == 0 {
                        self.live_blend_handoff.remove(&tile);
                    }
                    self.atlas.set_pending_assets(layer, cpu_tile.pending_assets, patch_assets_gen);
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
                layers_vis_gen,
                frame,
                allow_stale_vis_placeholder,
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
        let stale_same_lod: BTreeSet<TileKey> = missing_no_fallback
            .iter()
            .copied()
            .filter(|&tile| {
                self.atlas.peek_slot(tile, false).is_some_and(|(_, m)| m.scope_gen == scope_gen)
                    || self.atlas.peek_slot(tile, true).is_some_and(|(_, m)| m.scope_gen == scope_gen && !m.erase_provisional)
            })
            .collect();
        // Schedule missing static tiles, cold `lod + 2` preview tiles (demoted when stale same-LOD is resident),
        // overview pyramid, and (when idle) zoom-out parents + pan ring.
        mgr.schedule_view_with_resident(
            view,
            target_lod,
            &static_schedule,
            &missing_no_fallback,
            &stale_same_lod,
            local_brush_tiles.is_empty() && live_blend_tiles.is_empty(),
        );

        // Pin & upload available overview pyramid tiles in `TileAtlas` so fast zoom-out avoids solid-white voids.
        self.sync_overview_pins(mgr, scope_gen, layers_vis_gen, patch_assets_gen, frame, &mut uploads, &mut static_uploads_used);

        let uploads_count = uploads.len();
        self.upload_pending_tiles(&uploads)?;
        let incomplete = pending_tiles > 0 || fallback_tiles > 0 || (anim_pending_tiles > 0 && pending_assets == 0);
        let can_hold_review = retain_stale_for_review
            && incomplete
            && self.held_review_frames < 20
            && self.targets.as_ref().is_some_and(|t| t.size == size)
            && self.last_presented_view.as_ref() == Some(view);
        let id = if can_hold_review {
            self.held_review_frames = self.held_review_frames.saturating_add(1);
            self.targets.as_ref().ok_or("Missing GPU output target")?.id
        } else {
            self.held_review_frames = 0;
            if !incomplete {
                self.stationary_vis_view = None;
            }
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
            is_refining: pending_tiles > 0 || (retain_stale_for_review && incomplete),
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
        layers_vis_gen: u64,
        edit_seq: u64,
        frame: u64,
        elapsed_ms: u64,
        visible: &[TileKey],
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
                && meta.layers_vis_gen == layers_vis_gen
                && meta.dynamic_sig == dyn_sig
                && mgr.is_tile_valid_at(tile, meta.validated_seq)
            {
                self.record_live_blend_handoff(tile, edit_seq);
                self.quads.push_tile(tile, layer, view)?;
            } else {
                dirty_tiles.push((tile, dyn_sig));
            }
        }
        let preview_rects = collect_preview_device_rects(mgr, previews)?;
        let blend_warm_dev = mgr.scene().and_then(|s| DeviceId::new(s.world().owner.as_str()).ok());
        let mut active_warm_set = BTreeSet::new();
        let mut urgent_warm: Vec<SplitWarmJob> = Vec::new();
        let mut prefetch_warm: Vec<SplitWarmJob> = Vec::new();
        if !dirty_tiles.is_empty() {
            let keys: Vec<TileKey> = dirty_tiles.iter().map(|&(k, _)| k).collect();
            let composed_batch =
                mgr.render_live_blend_tiles_nonblocking(&keys, elapsed_ms, previews, live_blend.preview, resolve_media).map_err(|e| e.to_string())?;
            for ((tile, dyn_sig), (_, composed)) in dirty_tiles.into_iter().zip(composed_batch) {
                pending_assets = pending_assets.saturating_add(composed.pending_assets.len());
                let rgba8 = Arc::new(composed.rgba8);
                let is_provisional = composed.used_stale_base || composed.used_cold_split_fallback;
                let cached_sig = if composed.pending_assets.is_empty() && !is_provisional { dyn_sig } else { 0 };
                if composed.used_cold_split_fallback {
                    let devs = tile_split_devices_for(tile.physical_rect(), &preview_rects, blend_warm_dev);
                    if !devs.is_empty() {
                        active_warm_set.insert(tile);
                        let wsig = compute_warm_sig(scope_gen, edit_seq, tile, 0, &devs);
                        urgent_warm.push((tile, wsig, elapsed_ms, devs));
                    }
                }
                if !is_provisional && composed.pending_assets.is_empty() {
                    mgr.record_live_blend_handoff(tile, edit_seq, Arc::clone(&rgba8));
                }
                self.record_live_blend_handoff(tile, edit_seq);
                if let Some(layer) = self.atlas.allocate(tile, true, SlotKind::Dynamic, edit_seq, scope_gen, layers_vis_gen, frame) {
                    self.atlas.set_dynamic_sig(layer, cached_sig);
                    self.atlas.set_provisional(layer, is_provisional);
                    self.atlas.set_erase_provisional(layer, false);
                    uploads.push(PendingUpload { layer, rgba8 });
                    self.quads.push_tile(tile, layer, view)?;
                }
            }
        }
        if urgent_warm.is_empty() && (!preview_rects.is_empty() || blend_warm_dev.is_some()) {
            let visible_set: BTreeSet<TileKey> = visible.iter().copied().collect();
            let active_blend_set: BTreeSet<TileKey> = live_blend_tiles.iter().copied().collect();
            for &tile in live_blend_tiles.iter().rev() {
                if prefetch_warm.len() >= 4 {
                    break;
                }
                for &(dx, dy) in &[(-1_i128, 0_i128), (1, 0), (0, -1), (0, 1)] {
                    if prefetch_warm.len() >= 4 {
                        break;
                    }
                    let nb = TileKey { lod: tile.lod, tx: tile.tx.saturating_add(dx), ty: tile.ty.saturating_add(dy) };
                    if visible_set.contains(&nb) && !active_blend_set.contains(&nb) && active_warm_set.insert(nb) {
                        let devs = tile_split_devices_for(nb.physical_rect(), &preview_rects, blend_warm_dev);
                        if !devs.is_empty() {
                            let wsig = compute_warm_sig(scope_gen, edit_seq, nb, 0, &devs);
                            prefetch_warm.push((nb, wsig, elapsed_ms, devs));
                        }
                    }
                }
            }
        }
        mgr.schedule_split_warm_tiles_for_layer(active_warm_set, &urgent_warm, &prefetch_warm, live_blend.preview.layer);
        Ok(pending_assets)
    }

    #[allow(clippy::too_many_arguments)]
    fn present_local_brush_tiles(
        &mut self,
        mgr: &mut WorldTileManager,
        view: &Viewport,
        scope_gen: u64,
        layers_vis_gen: u64,
        edit_seq: u64,
        frame: u64,
        elapsed_ms: u64,
        visible: &[TileKey],
        local_brush_tiles: &[TileKey],
        has_live_blend: bool,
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
            if !has_live_blend {
                // TRL-08: preserve queued on-screen `WarmSplitBands` jobs across pointer mouse-up
                // while still pruning off-screen warm jobs if the viewport pans away.
                mgr.schedule_split_warm_tiles(visible.iter().copied().collect(), &[], &[]);
            }
            return Ok(counts);
        }
        let Some(lsid) = live_stroke_id else {
            mgr.schedule_split_warm_tiles(visible.iter().copied().collect(), &[], &[]);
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
                && meta.layers_vis_gen == layers_vis_gen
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
        let local_is_erase = previews.iter().find(|p| p.visible && p.stroke.id == lsid).is_some_and(|p| p.stroke.erase);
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
                // Avoid overwriting a resident non-blank GPU slot with a missing-base white
                // dynamic tile while static workers reload the cold CPU base.
                if mgr.is_live_tile_provisional(tile) {
                    let resident_dyn =
                        self.atlas.peek_slot(tile, true).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen && !m.provisional);
                    let resident_stat = self.atlas.peek_slot(tile, false).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen);
                    if let Some((_, meta)) = resident_dyn.or(resident_stat)
                        && let Some((layer, _)) = self.atlas.get_slot(tile, meta.dynamic, frame)
                    {
                        self.quads.push_tile(tile, layer, view)?;
                        continue;
                    }
                }
                if let Some(layer) = self.atlas.allocate(tile, true, SlotKind::Dynamic, edit_seq, scope_gen, layers_vis_gen, frame) {
                    self.atlas.set_dynamic_sig(layer, cached_sig);
                    self.atlas.set_provisional(layer, is_provisional);
                    self.atlas.set_erase_provisional(layer, is_provisional && local_is_erase);
                    uploads.push(PendingUpload { layer, rgba8 });
                    self.quads.push_tile(tile, layer, view)?;
                }
            }
        }
        // Proactively warm up to 4 immediate cardinal neighbors ONLY when no urgent cold tiles are
        // pending, so prefetch never evicts active live-brush tiles from `DynamicSplitCache`.
        let local_preview = previews.iter().find(|p| p.visible && p.stroke.id == lsid);
        let local_layer = local_preview.map_or(0, |p| p.stroke.layer);
        let local_preserve_alpha = local_preview.is_some_and(|p| p.stroke.preserve_alpha);
        let visible_set: BTreeSet<TileKey> = visible.iter().copied().collect();
        let (has_layers_above, local_opacity, local_blend_mode) =
            mgr.scene().map_or((false, 1.0, photocraft_engine::scene::shared::LayerBlendMode::Normal), |scene| {
                let world = scene.world();
                let hidden = mgr.hidden_layers();
                let layer_meta = world.layers.get(usize::from(local_layer));
                let op = layer_meta.map_or(1.0, |l| l.opacity);
                let blend = layer_meta.map_or(photocraft_engine::scene::shared::LayerBlendMode::Normal, |l| l.blend_mode);
                let mut above_mask = 0u8;
                if let Some(pos) = world.layer_order.iter().position(|&l| l == local_layer) {
                    for &l in world.layer_order.get(pos + 1..).unwrap_or(&[]) {
                        if (hidden & (1u8 << l)) == 0 && world.layers.get(usize::from(l)).is_some_and(|layer| layer.opacity > 0.0) {
                            above_mask |= 1u8 << l;
                        }
                    }
                }
                let above = above_mask != 0
                    && local_brush_tiles.iter().any(|&t| {
                        scene.tile_intersects_layer_mask(t, above_mask)
                            || [(-1_i128, 0_i128), (1, 0), (0, -1), (0, 1)].iter().any(|&(dx, dy)| {
                                let nb = TileKey { lod: t.lod, tx: t.tx.saturating_add(dx), ty: t.ty.saturating_add(dy) };
                                visible_set.contains(&nb) && scene.tile_intersects_layer_mask(nb, above_mask)
                            })
                    });
                (above, op, blend)
            });
        let local_needs_split_prefetch = any_needs_split
            || has_layers_above
            || local_opacity < 1.0 - 1e-6
            || !local_blend_mode.is_normal()
            || local_preserve_alpha
            || previews.iter().any(|p| {
                p.visible
                    && (p.stroke.id != lsid
                        || p.stroke.erase
                        || p.stroke.preserve_alpha
                        || p.stroke.brush.as_deref().is_some_and(|b| {
                            b.behind
                                || !matches!(
                                    b.mode,
                                    photocraft_engine::scene::brush::BrushBlendMode::Normal | photocraft_engine::scene::brush::BrushBlendMode::Dissolve
                                )
                        }))
            });
        if urgent_warm.is_empty() && local_needs_split_prefetch && local_dev.is_some() {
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
        layers_vis_gen: u64,
        frame: u64,
        allow_stale_vis_placeholder: bool,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        fallback_child_quads_remaining: &mut usize,
    ) -> Result<FallbackResult> {
        let stat_peek = self.atlas.peek_slot(tile, false).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen);
        let dyn_peek = self.atlas.peek_slot(tile, true).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen);
        if let Some(&handoff_seq) = self.live_blend_handoff.get(&tile)
            && let Some((_, dmeta)) = dyn_peek
            && dmeta.validated_seq >= handoff_seq
            && stat_peek.is_none_or(|(_, smeta)| dmeta.validated_seq >= smeta.validated_seq)
            && !has_fresher_fallback(mgr, &self.atlas, tile, scope_gen, layers_vis_gen, dmeta.validated_seq)
            && let Some((layer, _)) = self.atlas.get_slot(tile, true, frame)
        {
            self.quads.push_tile(tile, layer, view)?;
            return Ok(FallbackResult { drew_any: true, fully_covered: true });
        }
        let dyn_fresher_than_stat = dyn_peek.is_some_and(|(_, dmeta)| {
            if !dmeta.provisional {
                stat_peek.is_none_or(|(_, smeta)| dmeta.validated_seq >= smeta.validated_seq)
            } else if !dmeta.erase_provisional {
                // EW-04 / TRL-04-EW: prefer non-erase/additive provisional `dyn_peek` when
                // `stat_peek` is absent, strictly older, or stale at equal `validated_seq`
                // (e.g. lower-layer Synced handoff before static catch-up).
                stat_peek.is_none_or(|(_, smeta)| {
                    dmeta.validated_seq > smeta.validated_seq
                        || (dmeta.validated_seq == smeta.validated_seq && !mgr.is_tile_valid_at(tile, smeta.validated_seq))
                })
            } else {
                false
            }
        });
        if dyn_fresher_than_stat
            && let Some((_, dmeta)) = dyn_peek
            && (mgr.is_tile_valid_at(tile, dmeta.validated_seq)
                || !has_fresher_fallback(mgr, &self.atlas, tile, scope_gen, layers_vis_gen, dmeta.validated_seq))
            && let Some((layer, _)) = self.atlas.get_slot(tile, true, frame)
        {
            self.quads.push_tile(tile, layer, view)?;
            return Ok(FallbackResult { drew_any: true, fully_covered: !dmeta.provisional });
        }
        if let Some((_, smeta)) = stat_peek
            && (mgr.is_tile_valid_at(tile, smeta.validated_seq)
                || !has_fresher_fallback(mgr, &self.atlas, tile, scope_gen, layers_vis_gen, smeta.validated_seq))
            && let Some((layer, _)) = self.atlas.get_slot(tile, false, frame)
        {
            // TRL-02: hold stale `stat_peek` as Layer-A backdrop and overlay any strictly fresher
            // finer child quads instead of holding the stale coarse parent alone until 100% of
            // children finish.
            let child_quads = if !mgr.is_tile_valid_at(tile, smeta.validated_seq) {
                let (children, children_full, _) = self.collect_layer_b_children(
                    mgr,
                    tile,
                    scope_gen,
                    layers_vis_gen,
                    frame,
                    false,
                    false,
                    smeta.validated_seq,
                    uploads,
                    static_uploads_used,
                    fallback_child_quads_remaining,
                );
                if !children_full {
                    self.quads.push_tile(tile, layer, view)?;
                }
                children
            } else {
                self.quads.push_tile(tile, layer, view)?;
                Vec::new()
            };
            for (rect, uv, clayer) in &child_quads {
                self.quads.push_rect(*rect, *uv, *clayer, view)?;
            }
            return Ok(FallbackResult { drew_any: true, fully_covered: true });
        }
        let fb = self.try_draw_fallback(mgr, tile, view, scope_gen, layers_vis_gen, frame, uploads, static_uploads_used, fallback_child_quads_remaining)?;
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
        // EW-03 / TRL-06: On a stationary layer-visibility toggle, hold only `prev_vis_gen`
        // (`layers_vis_gen - 1`) same-scope pixels (without re-tagging `layers_vis_gen`), falling
        // back to a `prev_vis_gen` coarse/fine tile when the same-LOD slot is older (`G1 < G2`) so
        // already-hidden layers never resurrect on subsequent visibility toggles (`G2 -> G3`).
        if allow_stale_vis_placeholder && let Some(prev_vis_gen) = layers_vis_gen.checked_sub(1).filter(|&g| g > 0) {
            if self.atlas.peek_slot(tile, false).is_some_and(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == prev_vis_gen)
                && let Some((layer, _)) = self.atlas.get_slot(tile, false, frame)
            {
                self.quads.push_tile(tile, layer, view)?;
                return Ok(FallbackResult { drew_any: true, fully_covered: false });
            }
            if *static_uploads_used < self.budget.max_uploads_per_frame
                && let Some(cpu) = mgr.get_any_cpu_tile(tile)
                && cpu.layers_vis_gen == prev_vis_gen
                && let Some(layer) = self.atlas.allocate(tile, false, SlotKind::Static, cpu.validated_seq, scope_gen, cpu.layers_vis_gen, frame)
            {
                self.atlas.set_pending_assets(layer, cpu.pending_assets, mgr.patch_assets_gen());
                uploads.push(PendingUpload { layer, rgba8: cpu.rgba8 });
                *static_uploads_used += 1;
                self.quads.push_tile(tile, layer, view)?;
                return Ok(FallbackResult { drew_any: true, fully_covered: false });
            }
            let prev_fb =
                self.try_draw_fallback(mgr, tile, view, scope_gen, prev_vis_gen, frame, uploads, static_uploads_used, fallback_child_quads_remaining)?;
            if prev_fb.drew_any {
                return Ok(FallbackResult { drew_any: true, fully_covered: false });
            }
        }
        Ok(fb)
    }

    #[allow(clippy::too_many_arguments)]
    fn present_async_dynamic_tiles(
        &mut self,
        mgr: &mut WorldTileManager,
        view: &Viewport,
        scope_gen: u64,
        layers_vis_gen: u64,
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
        allow_stale_vis_placeholder: bool,
        fallback_child_quads_remaining: &mut usize,
    ) -> Result<AsyncDynCounts> {
        let mut counts = AsyncDynCounts::default();
        let patch_assets_gen = mgr.patch_assets_gen();
        for &tile in async_dynamic_tiles {
            let phys = tile.physical_rect();
            let dyn_sig = compute_dynamic_tile_sig(scope_gen, edit_seq, None, 0, phys, dynamic_items);

            // 2a. Resident GPU dynamic slot with exact up-to-date signature.
            if dyn_sig != 0
                && let Some((layer, meta)) = self.atlas.get_slot(tile, true, frame)
                && meta.scope_gen == scope_gen
                && meta.layers_vis_gen == layers_vis_gen
                && meta.pending_assets == 0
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
                if let Some(layer) = self.atlas.allocate(tile, true, SlotKind::Dynamic, dyn_cpu.validated_seq, scope_gen, layers_vis_gen, frame) {
                    let cached_sig = if dyn_cpu.pending_assets == 0 { dyn_sig } else { 0 };
                    self.atlas.set_dynamic_sig(layer, cached_sig);
                    self.atlas.set_pending_assets(layer, dyn_cpu.pending_assets, patch_assets_gen);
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
                && meta.layers_vis_gen == layers_vis_gen
                && !meta.provisional
                && mgr.is_tile_valid_at(tile, meta.validated_seq)
            {
                self.quads.push_tile(tile, layer, view)?;
                continue;
            }
            // Next prefer any valid-edit_seq previous dynamic frame still in CPU cache.
            if *async_dyn_uploads_used < self.budget.max_uploads_per_frame
                && let Some(prev_dyn) = mgr.get_any_valid_dynamic_tile(tile)
                && let Some(layer) = self.atlas.allocate(tile, true, SlotKind::Dynamic, prev_dyn.validated_seq, scope_gen, layers_vis_gen, frame)
            {
                self.atlas.set_dynamic_sig(layer, prev_dyn.dynamic_sig);
                self.atlas.set_pending_assets(layer, prev_dyn.pending_assets, patch_assets_gen);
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
                layers_vis_gen,
                frame,
                allow_stale_vis_placeholder,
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
            let layer = self.atlas.allocate(tile, false, SlotKind::Static, frame, frame, 0, frame).ok_or("GPU tile array exhausted for visible viewport")?;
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
