use super::convert::{blend_mode_to_paint, to_generator_settings};
use super::gpu_pack::{
    GpuDabRecord, GpuLiveDeltaOutcome, GpuLiveTileDelta, PackDabResult, build_gpu_stroke_template, check_transform_gpu_eligible, pack_dab_for_gpu,
};
use super::rasterize::{
    AccumTile, Accumulator, BrushTile, BrushTransform, PreparedAssets, RasterizedBrushStroke, accumulate_dab_on_tile, dab_reach_brush_params,
    finalize_single_tile, prepare_assets,
};
use super::{MAX_BRUSH_WORK_SAMPLES, MAX_STROKE_DABS, WORLD_BRUSH_TILE, err};
use crate::Result;
use photocraft_paint::{Dab, StrokePoint, dynamics::DabGenerator};
use photocraft_scene::brush::{StrokeBrush, StrokeSample};
use photocraft_scene::{Stroke, Viewport};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Incremental live brush renderer for the active local shared-canvas draft stroke.
/// Feeds only newly appended pointer samples or stationary hold ticks on each frame,
/// re-finalizing only dirty 64×64 tiles touched by the newest dabs.
pub struct LiveWorldBrush {
    view: Viewport,
    density: f32,
    p0: [f64; 2],
    brush_per_local: f64,
    generator: DabGenerator,
    accum: Accumulator,
    finalized_cache: BTreeMap<(u32, u32), BrushTile>,
    last_dirty: Vec<(u32, u32)>,
    fed_points: usize,
    work: u64,
}

impl LiveWorldBrush {
    pub fn new(stroke: &Stroke, view: &Viewport, density: f32) -> Result<Self> {
        let brush = stroke.brush.as_deref().ok_or_else(|| err("LiveWorldBrush requires StrokeBrush"))?;
        let p0 = *stroke.points.first().ok_or_else(|| err("LiveWorldBrush requires at least one point"))?;
        let xf = BrushTransform::new(stroke, brush, view, density)?;
        let assets = prepare_assets(brush)?;
        let settings = to_generator_settings(stroke, brush);
        let smoothing_zoom = brush.smoothing.as_ref().map_or(1.0, |sm| sm.zoom);
        let generator = DabGenerator::new(&settings, smoothing_zoom);
        let accum = Accumulator::new(stroke, brush, assets, xf);
        let mut live = Self {
            view: view.clone(),
            density,
            p0,
            brush_per_local: f64::from(brush.authored_size) / stroke.width,
            generator,
            accum,
            finalized_cache: BTreeMap::new(),
            last_dirty: Vec::new(),
            fed_points: 0,
            work: 0,
        };
        live.sync_points(&stroke.points, stroke.samples.as_deref())?;
        Ok(live)
    }

    pub fn matches_view(&self, view: &Viewport, density: f32) -> bool {
        self.view == *view && self.density.to_bits() == density.to_bits()
    }

    pub fn wants_time(&self) -> bool {
        self.generator.wants_time()
    }

    /// Logical screen coordinates `(brush_pos, pointer_pos)` of the smoothing string while lagging.
    pub fn smoothing_string(&self) -> Option<([f64; 2], [f64; 2])> {
        let (a, b) = self.generator.smoothing_string()?;
        Some((self.accum.ctx.xf.brush_to_logical(a[0], a[1], &self.view), self.accum.ctx.xf.brush_to_logical(b[0], b[1], &self.view)))
    }

    /// 64×64 tile coordinates modified during the most recent `sync_points` call.
    pub fn last_dirty_tiles(&self) -> &[(u32, u32)] {
        &self.last_dirty
    }

    pub fn sync_points(&mut self, points: &[[f64; 2]], samples: Option<&[StrokeSample]>) -> Result<()> {
        self.last_dirty.clear();
        if points.len() <= self.fed_points {
            return Ok(());
        }
        let mut new_pts = Vec::with_capacity(points.len() - self.fed_points);
        for idx in self.fed_points..points.len() {
            let Some(&p) = points.get(idx) else { break };
            let sample = samples.and_then(|s| s.get(idx)).copied().unwrap_or_default();
            new_pts.push(StrokePoint {
                x: (p[0] - self.p0[0]) * self.brush_per_local,
                y: (p[1] - self.p0[1]) * self.brush_per_local,
                pressure: sample.pressure,
                tilt_x: sample.tilt_x,
                tilt_y: sample.tilt_y,
                rotation: sample.rotation,
                wheel: sample.wheel,
                time: sample.time_ms,
            });
        }
        self.fed_points = points.len();
        let mut dabs = Vec::new();
        let mut duals = Vec::new();
        self.generator.push(&new_pts, &mut dabs, &mut duals);
        let mut dirty = BTreeSet::new();
        for d in &dabs {
            self.accum.accumulate_dab(d, false, &mut self.work, MAX_BRUSH_WORK_SAMPLES, Some(&mut dirty))?;
        }
        for d in &duals {
            self.accum.accumulate_dab(d, true, &mut self.work, MAX_BRUSH_WORK_SAMPLES, Some(&mut dirty))?;
        }
        for &(tx, ty) in &dirty {
            if let Some(tile) = self.accum.tiles.get(&(tx, ty)) {
                match finalize_single_tile(&self.accum.ctx, tx, ty, tile) {
                    Some(finalized) => {
                        self.finalized_cache.insert((tx, ty), finalized);
                    }
                    None => {
                        self.finalized_cache.remove(&(tx, ty));
                    }
                }
            }
        }
        self.last_dirty.extend(dirty);
        Ok(())
    }

    /// Produce the finalized live preview, including any pending first dab or smoothing catch-up tail,
    /// without mutating the live generator state or re-finalizing untouched tiles.
    pub fn preview_raster(&self) -> Result<Option<RasterizedBrushStroke>> {
        let mut tail_gen = self.generator.clone();
        let mut tail_dabs = Vec::new();
        let mut tail_duals = Vec::new();
        tail_gen.finish(&mut tail_dabs, &mut tail_duals);
        let ctx = &self.accum.ctx;
        let tiles = if tail_dabs.is_empty() && tail_duals.is_empty() {
            self.finalized_cache.values().cloned().collect::<Vec<_>>()
        } else {
            // Clone ONLY the small subset of tiles touched by the smoothing tail (never the full stroke).
            let mut work = self.work;
            let remaining = MAX_STROKE_DABS.saturating_sub(self.accum.dabs_done);
            let mut overrides: BTreeMap<(u32, u32), AccumTile> = BTreeMap::new();
            for (d, dual) in tail_dabs.iter().map(|d| (d, false)).chain(tail_duals.iter().map(|d| (d, true))).take(remaining) {
                let Some(pd) = ctx.prepare_dab(d, dual) else {
                    continue;
                };
                work = work.saturating_add(pd.samples());
                if work > MAX_BRUSH_WORK_SAMPLES {
                    return Err(err("World brush render budget reached; choose a closer view or smaller output"));
                }
                let t0x = pd.x0 / WORLD_BRUSH_TILE;
                let t1x = (pd.x1 - 1) / WORLD_BRUSH_TILE;
                let t0y = pd.y0 / WORLD_BRUSH_TILE;
                let t1y = (pd.y1 - 1) / WORLD_BRUSH_TILE;
                for ty in t0y..=t1y {
                    for tx in t0x..=t1x {
                        let tile = overrides.entry((tx, ty)).or_insert_with(|| {
                            self.accum.tiles.get(&(tx, ty)).cloned().unwrap_or_else(|| AccumTile::new(ctx.wet, ctx.per_dab_color, ctx.has_dual))
                        });
                        accumulate_dab_on_tile(tile, ctx, tx, ty, &pd);
                    }
                }
            }
            let mut merged = self.finalized_cache.clone();
            for ((tx, ty), tile) in overrides {
                match finalize_single_tile(ctx, tx, ty, &tile) {
                    Some(finalized) => {
                        merged.insert((tx, ty), finalized);
                    }
                    None => {
                        merged.remove(&(tx, ty));
                    }
                }
            }
            merged.into_values().collect()
        };
        if tiles.is_empty() {
            return Ok(None);
        }
        Ok(Some(RasterizedBrushStroke {
            mode: blend_mode_to_paint(ctx.brush.mode),
            behind: ctx.brush.behind && !ctx.erase,
            erase: ctx.erase,
            aliased: ctx.brush.aliased,
            phys_w: ctx.xf.phys_w,
            phys_h: ctx.xf.phys_h,
            tiles,
        }))
    }
}

struct LiveTileAccum {
    accum: Accumulator,
    slot_index: BTreeMap<(u32, u32), usize>,
    base_raster: RasterizedBrushStroke,
    tail_raster: Option<RasterizedBrushStroke>,
    applied_dabs: usize,
    applied_tail_rev: u64,
    had_tail: bool,
    tile_rev: u64,
    work: u64,
}

impl LiveTileAccum {
    fn new(stroke: &Stroke, brush: &StrokeBrush, assets: Arc<PreparedAssets>, xf: BrushTransform) -> Self {
        let base_raster = RasterizedBrushStroke {
            mode: blend_mode_to_paint(brush.mode),
            behind: brush.behind && !stroke.erase,
            erase: stroke.erase,
            aliased: brush.aliased,
            phys_w: xf.phys_w,
            phys_h: xf.phys_h,
            tiles: Vec::new(),
        };
        Self {
            accum: Accumulator::new(stroke, brush, assets, xf),
            slot_index: BTreeMap::new(),
            base_raster,
            tail_raster: None,
            applied_dabs: 0,
            applied_tail_rev: 0,
            had_tail: false,
            tile_rev: 0,
            work: 0,
        }
    }

    fn update_base_slot(&mut self, key: (u32, u32), tile: Option<BrushTile>) {
        match (self.slot_index.get(&key).copied(), tile) {
            (Some(idx), Some(t)) => {
                if let Some(slot) = self.base_raster.tiles.get_mut(idx) {
                    *slot = t;
                }
            }
            (None, Some(t)) => {
                let idx = self.base_raster.tiles.len();
                self.base_raster.tiles.push(t);
                self.slot_index.insert(key, idx);
            }
            (Some(idx), None) => {
                self.slot_index.remove(&key);
                let last_idx = self.base_raster.tiles.len().saturating_sub(1);
                self.base_raster.tiles.swap_remove(idx);
                if idx < last_idx
                    && let Some(moved) = self.base_raster.tiles.get(idx)
                {
                    self.slot_index.insert((moved.x0 / WORLD_BRUSH_TILE, moved.y0 / WORLD_BRUSH_TILE), idx);
                }
            }
            (None, None) => {}
        }
    }

    fn update_for_dabs(&mut self, committed_dabs: &[(Dab, bool)], tail_dabs: &[(Dab, bool)], tail_rev: u64) -> Result<()> {
        let mut changed = false;
        if self.applied_dabs < committed_dabs.len() {
            let mut dirty = BTreeSet::new();
            for (d, dual) in committed_dabs.get(self.applied_dabs..).unwrap_or_default() {
                self.accum.accumulate_dab(d, *dual, &mut self.work, MAX_BRUSH_WORK_SAMPLES, Some(&mut dirty))?;
            }
            self.applied_dabs = committed_dabs.len();
            if !dirty.is_empty() {
                changed = true;
                for &(tx, ty) in &dirty {
                    let finalized = self.accum.tiles.get(&(tx, ty)).and_then(|sub| finalize_single_tile(&self.accum.ctx, tx, ty, sub));
                    self.update_base_slot((tx, ty), finalized);
                }
            }
        }
        let tail_dirty = self.applied_tail_rev != tail_rev && (!tail_dabs.is_empty() || self.had_tail);
        if changed || tail_dirty {
            self.applied_tail_rev = tail_rev;
            let ctx = &self.accum.ctx;
            if tail_dabs.is_empty() {
                let prev_had = self.had_tail;
                self.had_tail = false;
                self.tail_raster = None;
                if changed || prev_had {
                    self.tile_rev = self.tile_rev.saturating_add(1);
                }
            } else {
                let mut work = self.work;
                let remaining = MAX_STROKE_DABS.saturating_sub(self.accum.dabs_done);
                let mut overrides: BTreeMap<(u32, u32), AccumTile> = BTreeMap::new();
                for (d, dual) in tail_dabs.iter().take(remaining) {
                    let Some(pd) = ctx.prepare_dab(d, *dual) else {
                        continue;
                    };
                    work = work.saturating_add(pd.samples());
                    if work > MAX_BRUSH_WORK_SAMPLES {
                        return Err(err("World brush render budget reached; choose a closer view or smaller output"));
                    }
                    let t0x = pd.x0 / WORLD_BRUSH_TILE;
                    let t1x = (pd.x1 - 1) / WORLD_BRUSH_TILE;
                    let t0y = pd.y0 / WORLD_BRUSH_TILE;
                    let t1y = (pd.y1 - 1) / WORLD_BRUSH_TILE;
                    for ty in t0y..=t1y {
                        for tx in t0x..=t1x {
                            let sub = overrides.entry((tx, ty)).or_insert_with(|| {
                                self.accum.tiles.get(&(tx, ty)).cloned().unwrap_or_else(|| AccumTile::new(ctx.wet, ctx.per_dab_color, ctx.has_dual))
                            });
                            accumulate_dab_on_tile(sub, ctx, tx, ty, &pd);
                        }
                    }
                }
                if overrides.is_empty() {
                    let prev_had = self.had_tail;
                    self.had_tail = false;
                    self.tail_raster = None;
                    if changed || prev_had {
                        self.tile_rev = self.tile_rev.saturating_add(1);
                    }
                } else {
                    self.had_tail = true;
                    let mut merged = self.base_raster.tiles.clone();
                    let mut merged_idx = self.slot_index.clone();
                    for ((tx, ty), sub) in overrides {
                        match (merged_idx.get(&(tx, ty)).copied(), finalize_single_tile(ctx, tx, ty, &sub)) {
                            (Some(idx), Some(f)) => {
                                if let Some(slot) = merged.get_mut(idx) {
                                    *slot = f;
                                }
                            }
                            (None, Some(f)) => {
                                let idx = merged.len();
                                merged.push(f);
                                merged_idx.insert((tx, ty), idx);
                            }
                            (Some(idx), None) => {
                                merged_idx.remove(&(tx, ty));
                                let last = merged.len().saturating_sub(1);
                                merged.swap_remove(idx);
                                if idx < last
                                    && let Some(moved) = merged.get(idx)
                                {
                                    merged_idx.insert((moved.x0 / WORLD_BRUSH_TILE, moved.y0 / WORLD_BRUSH_TILE), idx);
                                }
                            }
                            (None, None) => {}
                        }
                    }
                    self.tail_raster = (!merged.is_empty()).then_some(RasterizedBrushStroke {
                        mode: self.base_raster.mode,
                        behind: self.base_raster.behind,
                        erase: self.base_raster.erase,
                        aliased: self.base_raster.aliased,
                        phys_w: self.base_raster.phys_w,
                        phys_h: self.base_raster.phys_h,
                        tiles: merged,
                    });
                    self.tile_rev = self.tile_rev.saturating_add(1);
                }
            }
        }
        Ok(())
    }

    fn current_raster(&self) -> Option<(u64, &RasterizedBrushStroke)> {
        if self.had_tail {
            self.tail_raster.as_ref().map(|r| (self.tile_rev, r))
        } else if !self.base_raster.tiles.is_empty() {
            Some((self.tile_rev, &self.base_raster))
        } else {
            None
        }
    }
}

fn union_aabb(acc: Option<[f64; 4]>, next: [f64; 4]) -> Option<[f64; 4]> {
    match acc {
        Some(a) => Some([a[0].min(next[0]), a[1].min(next[1]), a[2].max(next[2]), a[3].max(next[3])]),
        None => Some(next),
    }
}

fn aabbs_intersect(a: [f64; 4], b: [f64; 4]) -> bool {
    if !a.iter().chain(b.iter()).all(|v| v.is_finite()) {
        return true;
    }
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

fn dab_aabb(brush: &StrokeBrush, assets: &PreparedAssets, d: &Dab, dual: bool, phys_per_brush: f32, brush_per_phys: f64) -> Option<[f64; 4]> {
    if !d.center.x.is_finite() || !d.center.y.is_finite() || !d.radius.is_finite() || d.radius <= 0.0 {
        return None;
    }
    let reach = dab_reach_brush_params(brush, assets, d, dual, phys_per_brush, brush_per_phys) + 2.0 * brush_per_phys + 2.0;
    Some([d.center.x - reach, d.center.y - reach, d.center.x + reach, d.center.y + reach])
}

/// Incremental world-space LOD tile live brush renderer (`260×260` physical tiles).
/// Runs `DabGenerator` once per pointer sample and incrementally updates only the
/// `1–4` world tiles touched by the newest dabs (plus smoothing tail when enabled).
pub struct LiveTileBrush {
    stroke: Stroke,
    lod: u8,
    lod_epoch: u64,
    p0: [f64; 2],
    brush_per_local: f64,
    assets: Arc<PreparedAssets>,
    generator: DabGenerator,
    committed_dabs: Vec<(Dab, bool)>,
    committed_bounds: Vec<Option<[f64; 4]>>,
    all_committed_aabb: Option<[f64; 4]>,
    last_batch_start: usize,
    last_batch_aabb: Option<[f64; 4]>,
    tail_dabs: Vec<(Dab, bool)>,
    tail_aabb: Option<[f64; 4]>,
    tail_rev: u64,
    lod_scale_cache: Option<(f32, f64)>,
    tile_states: BTreeMap<photocraft_scene::spatial::TileKey, LiveTileAccum>,
    fed_points: usize,
    #[cfg(test)]
    last_prepared_tile_count: usize,
}

impl LiveTileBrush {
    pub fn new(stroke: &Stroke, lod: u8) -> Result<Self> {
        let brush = stroke.brush.as_deref().ok_or_else(|| err("LiveTileBrush requires StrokeBrush"))?;
        let p0 = *stroke.points.first().ok_or_else(|| err("LiveTileBrush requires at least one point"))?;
        let assets = prepare_assets(brush)?;
        let settings = to_generator_settings(stroke, brush);
        let smoothing_zoom = brush.smoothing.as_ref().map_or(1.0, |sm| sm.zoom);
        let generator = DabGenerator::new(&settings, smoothing_zoom);
        let mut live = Self {
            stroke: stroke.clone(),
            lod,
            lod_epoch: 0,
            p0,
            brush_per_local: f64::from(brush.authored_size) / stroke.width,
            assets,
            generator,
            committed_dabs: Vec::new(),
            committed_bounds: Vec::new(),
            all_committed_aabb: None,
            last_batch_start: 0,
            last_batch_aabb: None,
            tail_dabs: Vec::new(),
            tail_aabb: None,
            tail_rev: 0,
            lod_scale_cache: None,
            tile_states: BTreeMap::new(),
            fed_points: 0,
            #[cfg(test)]
            last_prepared_tile_count: 0,
        };
        live.sync_points(&stroke.points, stroke.samples.as_deref())?;
        Ok(live)
    }

    pub fn stroke_id(&self) -> photocraft_scene::StrokeId {
        self.stroke.id
    }

    pub fn lod(&self) -> u8 {
        self.lod
    }

    /// Monotonic counter incremented whenever `lod` changes via [`Self::ensure_lod`] or
    /// [`Self::ensure_lod_gpu`], allowing GPU live-brush pools to reset per-tile accum state cleanly.
    pub fn lod_epoch(&self) -> u64 {
        self.lod_epoch
    }

    /// Monotonic counter incremented whenever ephemeral smoothing/tail dabs change.
    pub fn tail_rev(&self) -> u64 {
        self.tail_rev
    }

    /// Total `(committed_primary_dabs, committed_dual_dabs)` currently emitted by `DabGenerator`.
    pub fn committed_dab_counts(&self) -> (usize, usize) {
        let duals = self.committed_dabs.iter().filter(|(_, dual)| *dual).count();
        (self.committed_dabs.len().saturating_sub(duals), duals)
    }

    /// Re-target this live brush to `lod` (e.g. across LOD hysteresis transitions) while
    /// keeping `committed_dabs` and `generator` intact so dabs are never re-generated.
    pub fn ensure_lod(&mut self, lod: u8) {
        if self.lod != lod {
            self.lod = lod;
            self.lod_epoch = self.lod_epoch.saturating_add(1);
            self.tile_states.clear();
            self.lod_scale_cache = None;
            self.committed_bounds.clear();
            self.all_committed_aabb = None;
            self.last_batch_aabb = None;
            self.tail_aabb = None;
        }
    }

    /// GPU-mode LOD retarget (`PERF-09B`): updates `lod` and bumps `lod_epoch` without
    /// allocating or rebuilding CPU [`AccumTile`] buffers so `GpuLiveBrushEngine` can
    /// re-stamp all `committed_dabs` on the GPU in `< 2 ms`.
    pub fn ensure_lod_gpu(&mut self, lod: u8) {
        if self.lod != lod {
            self.lod = lod;
            self.lod_epoch = self.lod_epoch.saturating_add(1);
            self.tile_states.clear();
            self.lod_scale_cache = None;
            self.committed_bounds.clear();
            self.all_committed_aabb = None;
            self.last_batch_aabb = None;
            self.tail_aabb = None;
        }
    }

    /// Return all visible tiles at `self.lod` intersecting either committed or ephemeral tail dabs,
    /// without allocating CPU `AccumTile`s or running CPU pixel loops (`PERF-09B`).
    pub fn intersecting_tiles_gpu(&mut self, tiles: &[photocraft_scene::spatial::TileKey]) -> Result<Vec<photocraft_scene::spatial::TileKey>> {
        let Some(brush) = self.stroke.brush.clone() else {
            return Ok(Vec::new());
        };
        if self.lod_scale_cache.is_none()
            && let Some(sample_tile) = tiles.iter().copied().find(|t| t.lod == self.lod)
            && let Some(xf) = BrushTransform::for_world_tile(&self.stroke, &brush, sample_tile)?
        {
            self.ensure_bounds_for_scale(xf.phys_per_brush, xf.brush_per_phys_x.max(xf.brush_per_phys_y));
        }
        let all_committed_aabb = self.all_committed_aabb;
        let tail_aabb = self.tail_aabb;
        let mut out = Vec::new();
        for &tile in tiles {
            if tile.lod != self.lod {
                continue;
            }
            let Some(xf) = BrushTransform::for_world_tile(&self.stroke, &brush, tile)? else {
                continue;
            };
            if self.lod_scale_cache.is_some() {
                let tile_aabb = xf.brush_bounds();
                let any_hit = all_committed_aabb.is_some_and(|b| aabbs_intersect(tile_aabb, b)) || tail_aabb.is_some_and(|b| aabbs_intersect(tile_aabb, b));
                if !any_hit {
                    continue;
                }
            }
            out.push(tile);
        }
        Ok(out)
    }

    /// Fast O(delta) check whether `tile` has any new committed dabs or tail changes since
    /// `(applied_committed, applied_duals, applied_tail_rev, had_tail)` (`PERF-09B`).
    pub fn tile_has_gpu_updates(
        &mut self,
        tile: photocraft_scene::spatial::TileKey,
        applied_committed: usize,
        applied_duals: usize,
        applied_tail_rev: u64,
        had_tail: bool,
    ) -> Result<bool> {
        if tile.lod != self.lod {
            return Ok(false);
        }
        let Some(brush) = self.stroke.brush.clone() else {
            return Ok(false);
        };
        let Some(xf) = BrushTransform::for_world_tile(&self.stroke, &brush, tile)? else {
            return Ok(false);
        };
        if self.lod_scale_cache.is_none() {
            self.ensure_bounds_for_scale(xf.phys_per_brush, xf.brush_per_phys_x.max(xf.brush_per_phys_y));
        }
        let start = applied_committed.saturating_add(applied_duals);
        let dabs_behind = start < self.committed_dabs.len();
        let tail_behind = applied_tail_rev != self.tail_rev;
        if !dabs_behind && !tail_behind {
            return Ok(false);
        }
        let tile_aabb = xf.brush_bounds();
        let new_dabs_hit = dabs_behind && self.committed_range_intersects(start, tile_aabb);
        let tail_hit = tail_behind && (had_tail || self.tail_aabb.is_some_and(|b| aabbs_intersect(tile_aabb, b)));
        Ok(new_dabs_hit || tail_hit)
    }

    /// Pack only the newly committed dabs (`(applied_committed + applied_duals)..`) plus
    /// current ephemeral `tail_dabs` intersecting `tile` for `GpuLiveBrushEngine` (`PERF-09B`).
    ///
    /// Returns [`GpuLiveDeltaOutcome::Empty`] ONLY when `applied_committed == 0 && applied_duals == 0`
    /// and zero committed or tail dabs intersect `tile`. When the GPU slot already holds prior
    /// committed coverage (`applied > 0`), returns [`GpuLiveDeltaOutcome::Ready`] even if zero
    /// new delta dabs were added so Pass L2 can still re-finalize or drop an expired tail.
    pub fn extract_gpu_delta_for_tile(
        &self,
        tile: photocraft_scene::spatial::TileKey,
        applied_committed: usize,
        applied_duals: usize,
        max_dabs: usize,
    ) -> Result<GpuLiveDeltaOutcome> {
        if tile.lod != self.lod {
            return Ok(GpuLiveDeltaOutcome::Empty);
        }
        let Some(brush) = self.stroke.brush.as_deref() else {
            return Ok(GpuLiveDeltaOutcome::Empty);
        };
        let Some(xf) = BrushTransform::for_world_tile(&self.stroke, brush, tile)? else {
            return Ok(GpuLiveDeltaOutcome::Empty);
        };
        if !check_transform_gpu_eligible(&xf) {
            return Ok(GpuLiveDeltaOutcome::FallbackCpu);
        }
        let Some(mut stroke_params) = build_gpu_stroke_template(&self.stroke, brush, &self.assets, &xf) else {
            return Ok(GpuLiveDeltaOutcome::FallbackCpu);
        };

        let start = applied_committed.saturating_add(applied_duals).min(self.committed_dabs.len());
        let mut next_committed = applied_committed;
        let mut next_duals = applied_duals;
        for (d, dual) in self.committed_dabs.get(start..).unwrap_or_default() {
            if *dual {
                next_duals = next_duals.saturating_add(1);
            } else {
                next_committed = next_committed.saturating_add(1);
            }
            match pack_dab_for_gpu(brush, &self.assets, &xf, d, *dual) {
                PackDabResult::Skip => {}
                PackDabResult::FallbackCpu => return Ok(GpuLiveDeltaOutcome::FallbackCpu),
                PackDabResult::Packed(rec) => {
                    if stroke_params.dabs.len() >= max_dabs {
                        return Ok(GpuLiveDeltaOutcome::FallbackCpu);
                    }
                    stroke_params.dabs.push(rec);
                }
            }
        }

        let remaining_for_tail = MAX_STROKE_DABS.saturating_sub(self.committed_dabs.len());
        let mut tail_dabs: Vec<GpuDabRecord> = Vec::new();
        for (d, dual) in self.tail_dabs.iter().take(remaining_for_tail) {
            match pack_dab_for_gpu(brush, &self.assets, &xf, d, *dual) {
                PackDabResult::Skip => {}
                PackDabResult::FallbackCpu => return Ok(GpuLiveDeltaOutcome::FallbackCpu),
                PackDabResult::Packed(rec) => {
                    if stroke_params.dabs.len().saturating_add(tail_dabs.len()) >= max_dabs {
                        return Ok(GpuLiveDeltaOutcome::FallbackCpu);
                    }
                    tail_dabs.push(rec);
                }
            }
        }

        if applied_committed == 0 && applied_duals == 0 && stroke_params.dabs.is_empty() && tail_dabs.is_empty() {
            return Ok(GpuLiveDeltaOutcome::Empty);
        }

        Ok(GpuLiveDeltaOutcome::Ready(Box::new(GpuLiveTileDelta {
            stroke_params,
            tail_dabs,
            next_applied_committed: next_committed,
            next_applied_duals: next_duals,
            lod_epoch: self.lod_epoch,
            tail_rev: self.tail_rev,
        })))
    }

    pub fn wants_time(&self) -> bool {
        self.generator.wants_time()
    }

    pub fn smoothing_string(&self, view: &Viewport) -> Option<([f64; 2], [f64; 2])> {
        let (a, b) = self.generator.smoothing_string()?;
        let brush = self.stroke.brush.as_deref()?;
        let xf = BrushTransform::new(&self.stroke, brush, view, 1.0).ok()?;
        Some((xf.brush_to_logical(a[0], a[1], view), xf.brush_to_logical(b[0], b[1], view)))
    }

    pub fn sync_points(&mut self, points: &[[f64; 2]], samples: Option<&[StrokeSample]>) -> Result<()> {
        if points.len() <= self.fed_points {
            return Ok(());
        }
        let mut new_pts = Vec::with_capacity(points.len() - self.fed_points);
        for idx in self.fed_points..points.len() {
            let Some(&p) = points.get(idx) else { break };
            let sample = samples.and_then(|s| s.get(idx)).copied().unwrap_or_default();
            new_pts.push(StrokePoint {
                x: (p[0] - self.p0[0]) * self.brush_per_local,
                y: (p[1] - self.p0[1]) * self.brush_per_local,
                pressure: sample.pressure,
                tilt_x: sample.tilt_x,
                tilt_y: sample.tilt_y,
                rotation: sample.rotation,
                wheel: sample.wheel,
                time: sample.time_ms,
            });
        }
        self.fed_points = points.len();
        let mut dabs = Vec::new();
        let mut duals = Vec::new();
        self.generator.push(&new_pts, &mut dabs, &mut duals);
        let batch_start = self.committed_dabs.len();
        self.last_batch_start = batch_start;
        self.last_batch_aabb = None;
        for d in dabs {
            if self.committed_dabs.len() >= MAX_STROKE_DABS {
                break;
            }
            self.committed_dabs.push((d, false));
        }
        for d in duals {
            if self.committed_dabs.len() >= MAX_STROKE_DABS {
                break;
            }
            self.committed_dabs.push((d, true));
        }
        if let (Some((ppb, bpp)), Some(brush)) = (self.lod_scale_cache, self.stroke.brush.as_deref()) {
            for (d, dual) in self.committed_dabs.get(batch_start..).unwrap_or_default() {
                let b = dab_aabb(brush, &self.assets, d, *dual, ppb, bpp);
                if let Some(bb) = b {
                    self.all_committed_aabb = union_aabb(self.all_committed_aabb, bb);
                    self.last_batch_aabb = union_aabb(self.last_batch_aabb, bb);
                }
                self.committed_bounds.push(b);
            }
        }
        // Precompute any pending smoothing tail ONCE per pointer update instead of per tile.
        let mut tail_gen = self.generator.clone();
        let mut tail_dabs = Vec::new();
        let mut tail_duals = Vec::new();
        tail_gen.finish(&mut tail_dabs, &mut tail_duals);
        let had_any_tail = !self.tail_dabs.is_empty() || !tail_dabs.is_empty() || !tail_duals.is_empty();
        self.tail_dabs.clear();
        self.tail_aabb = None;
        for d in tail_dabs {
            self.tail_dabs.push((d, false));
        }
        for d in tail_duals {
            self.tail_dabs.push((d, true));
        }
        if let (Some((ppb, bpp)), Some(brush)) = (self.lod_scale_cache, self.stroke.brush.as_deref()) {
            for (d, dual) in &self.tail_dabs {
                if let Some(bb) = dab_aabb(brush, &self.assets, d, *dual, ppb, bpp) {
                    self.tail_aabb = union_aabb(self.tail_aabb, bb);
                }
            }
        }
        if had_any_tail {
            self.tail_rev = self.tail_rev.saturating_add(1);
        }
        Ok(())
    }

    fn ensure_bounds_for_scale(&mut self, ppb: f32, bpp: f64) {
        let Some(brush) = self.stroke.brush.as_deref() else {
            return;
        };
        if self.lod_scale_cache == Some((ppb, bpp)) && self.committed_bounds.len() == self.committed_dabs.len() {
            return;
        }
        self.lod_scale_cache = Some((ppb, bpp));
        self.committed_bounds.clear();
        self.committed_bounds.reserve(self.committed_dabs.len());
        self.all_committed_aabb = None;
        self.last_batch_aabb = None;
        for (idx, (d, dual)) in self.committed_dabs.iter().enumerate() {
            let b = dab_aabb(brush, &self.assets, d, *dual, ppb, bpp);
            if let Some(bb) = b {
                self.all_committed_aabb = union_aabb(self.all_committed_aabb, bb);
                if idx >= self.last_batch_start {
                    self.last_batch_aabb = union_aabb(self.last_batch_aabb, bb);
                }
            }
            self.committed_bounds.push(b);
        }
        self.tail_aabb = None;
        for (d, dual) in &self.tail_dabs {
            if let Some(bb) = dab_aabb(brush, &self.assets, d, *dual, ppb, bpp) {
                self.tail_aabb = union_aabb(self.tail_aabb, bb);
            }
        }
    }

    fn committed_range_intersects(&self, start: usize, tile_aabb: [f64; 4]) -> bool {
        if start >= self.committed_dabs.len() {
            return false;
        }
        if start == self.last_batch_start {
            return self.last_batch_aabb.is_some_and(|b| aabbs_intersect(tile_aabb, b));
        }
        if !self.all_committed_aabb.is_some_and(|b| aabbs_intersect(tile_aabb, b)) {
            return false;
        }
        if self.committed_bounds.len() != self.committed_dabs.len() {
            return true;
        }
        self.committed_bounds.get(start..).unwrap_or_default().iter().flatten().any(|&b| aabbs_intersect(tile_aabb, b))
    }

    /// Incrementally update a batch of world tiles (in parallel across cores on native when
    /// `tiles.len() >= 2`), filtering out tiles untouched by new committed or tail dabs.
    pub fn prepare_tiles(&mut self, tiles: &[photocraft_scene::spatial::TileKey]) -> Result<()> {
        let Some(brush) = self.stroke.brush.clone() else {
            return Ok(());
        };
        if self.lod_scale_cache.is_none()
            && let Some(sample_tile) = tiles.iter().copied().find(|t| t.lod == self.lod)
            && let Some(xf) = BrushTransform::for_world_tile(&self.stroke, &brush, sample_tile)?
        {
            self.ensure_bounds_for_scale(xf.phys_per_brush, xf.brush_per_phys_x.max(xf.brush_per_phys_y));
        }
        let committed_len = self.committed_dabs.len();
        let tail_rev = self.tail_rev;
        let all_committed_aabb = self.all_committed_aabb;
        let tail_aabb = self.tail_aabb;
        let mut target_keys = Vec::with_capacity(tiles.len());
        for &tile in tiles {
            if tile.lod != self.lod {
                continue;
            }
            if let Some(st) = self.tile_states.get(&tile) {
                let dabs_behind = st.applied_dabs < committed_len;
                let tail_behind = st.applied_tail_rev != tail_rev;
                if !dabs_behind && !tail_behind {
                    continue;
                }
                let tile_aabb = st.accum.ctx.xf.brush_bounds();
                let new_dabs_hit = dabs_behind && self.committed_range_intersects(st.applied_dabs, tile_aabb);
                let tail_hit = tail_behind && (st.had_tail || tail_aabb.is_some_and(|b| aabbs_intersect(tile_aabb, b)));
                if !new_dabs_hit && !tail_hit {
                    if let Some(st_mut) = self.tile_states.get_mut(&tile) {
                        st_mut.applied_dabs = committed_len;
                        st_mut.applied_tail_rev = tail_rev;
                    }
                    continue;
                }
                target_keys.push(tile);
            } else {
                let Some(xf) = BrushTransform::for_world_tile(&self.stroke, &brush, tile)? else {
                    continue;
                };
                if self.lod_scale_cache.is_some() {
                    let tile_aabb = xf.brush_bounds();
                    let any_hit = all_committed_aabb.is_some_and(|b| aabbs_intersect(tile_aabb, b)) || tail_aabb.is_some_and(|b| aabbs_intersect(tile_aabb, b));
                    if !any_hit {
                        continue;
                    }
                }
                self.tile_states.insert(tile, LiveTileAccum::new(&self.stroke, &brush, Arc::clone(&self.assets), xf));
                target_keys.push(tile);
            }
        }
        #[cfg(test)]
        {
            self.last_prepared_tile_count = target_keys.len();
        }
        #[cfg(not(target_arch = "wasm32"))]
        if target_keys.len() >= 2 {
            let committed = &self.committed_dabs;
            let tail = &self.tail_dabs;
            let tail_rev = self.tail_rev;
            let mut work_states: Vec<(photocraft_scene::spatial::TileKey, LiveTileAccum)> = Vec::with_capacity(target_keys.len());
            for k in target_keys {
                if let Some(st) = self.tile_states.remove(&k) {
                    work_states.push((k, st));
                }
            }
            let results: Vec<Result<(photocraft_scene::spatial::TileKey, LiveTileAccum)>> = work_states
                .into_par_iter()
                .map(|(k, mut st)| {
                    st.update_for_dabs(committed, tail, tail_rev)?;
                    Ok((k, st))
                })
                .collect();
            let mut first_err = None;
            for res in results {
                match res {
                    Ok((k, st)) => {
                        self.tile_states.insert(k, st);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            if let Some(e) = first_err {
                return Err(e);
            }
            return Ok(());
        }
        for k in target_keys {
            if let Some(st) = self.tile_states.get_mut(&k) {
                st.update_for_dabs(&self.committed_dabs, &self.tail_dabs, self.tail_rev)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn last_prepared_tile_count(&self) -> usize {
        self.last_prepared_tile_count
    }

    #[cfg(test)]
    pub(super) fn tile_state_count(&self) -> usize {
        self.tile_states.len()
    }

    /// Read-only lookup of a tile already updated by `prepare_tiles`.
    pub fn get_prepared_tile(&self, tile: photocraft_scene::spatial::TileKey) -> Option<(u64, &RasterizedBrushStroke)> {
        if tile.lod != self.lod {
            return None;
        }
        self.tile_states.get(&tile).and_then(LiveTileAccum::current_raster)
    }

    /// Incrementally update and borrow the `260×260` `RasterizedBrushStroke` and monotonic
    /// per-tile revision for `tile`. Zero allocation / zero clone when `tile` is untouched.
    pub fn raster_for_tile(&mut self, tile: photocraft_scene::spatial::TileKey) -> Result<Option<(u64, &RasterizedBrushStroke)>> {
        if tile.lod != self.lod {
            return Ok(None);
        }
        let Some(brush) = self.stroke.brush.as_deref() else {
            return Ok(None);
        };
        if !self.tile_states.contains_key(&tile) {
            let Some(xf) = BrushTransform::for_world_tile(&self.stroke, brush, tile)? else {
                return Ok(None);
            };
            self.tile_states.insert(tile, LiveTileAccum::new(&self.stroke, brush, Arc::clone(&self.assets), xf));
        }
        let Some(state) = self.tile_states.get_mut(&tile) else {
            return Ok(None);
        };
        state.update_for_dabs(&self.committed_dabs, &self.tail_dabs, self.tail_rev)?;
        Ok(state.current_raster())
    }
}
