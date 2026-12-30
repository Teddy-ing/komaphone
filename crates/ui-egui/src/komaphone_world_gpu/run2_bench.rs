//! Run 2 (`SKIP24-02`/`GPU-06`, `SKIP24-01`, `TRL-CHK`, `REV-01`) `--release` stress benchmark suite.
//!
//! Run with:
//! `cargo test --release --offline -p photocraft-ui-egui --lib -- komaphone_world_gpu::run2_bench --ignored --nocapture`
//!
//! Writes structured JSON receipt to `$KOMAPHONE_RUN2_BENCH_JSON` (fallback `$KOMAPHONE_RUN2_BENCH_OUT`,
//! default `log/k7/run2-checkpoints-review/run2-15k-release-bench.json`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::too_many_arguments)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use photocraft_engine::{
    paint::{BrushSettings, StrokePoint, presets},
    scene::{
        CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, Wide,
        brush::{BrushSmoothing, StrokeSample},
        coordinates,
        shared::{AcceptedOp, DeviceId, Edit, LAYER_COUNT, LayerBlendMode, OpId, ReviewState, SharedStroke, WorldOp, WorldState, media::MediaFrame},
        spatial::{TileKey, stroke_world_rect},
    },
    world_brush::{
        LiveTileBrush, MAX_BRUSH_WORK_SAMPLES, clear_stroke_dab_cache, composite_brush_onto_layer, pack_world_layer_tile_rgba8,
        rasterize_world_stroke_in_tile_with_dab_cache, stroke_dab_cache_stats, to_stroke_brush,
    },
    world_media::WorldRenderer,
    world_tiles::{
        LayerTileComposeParams, LayerTileKey, RgbaFrame, ScopeKey, TileBudget, WorldSceneIndex, WorldTileManager, compose_world_layer_tile,
        compose_world_layer_tile_with_query,
    },
};
use photocraft_testkit::perf::RssSampler;
use serde::Serialize;

use super::compositor_shader::LayerStackSpec;
use super::tests::readback;
use super::{InteractivePresentParams, WorldGpu};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(0x11_0000 + n)).unwrap()
}

fn device(n: u128) -> DeviceId {
    DeviceId::new(&hex(0x21_0000 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(0x31_0000 + n)).unwrap()
}

fn preset_brush(name: &str) -> BrushSettings {
    presets::builtin().into_iter().find(|p| p.name == name).unwrap_or_else(|| panic!("missing builtin preset {name}")).brush
}

fn view_at(c: CanvasId, w: u32, h: u32, depth: u8, center_local: [f64; 2], zoom: f64) -> Viewport {
    let p = coordinates::point(&RegionKey { depth, ..Default::default() }, center_local).unwrap();
    Viewport { camera: coordinates::target(c, p, depth, zoom).unwrap(), width: w, height: h }
}

fn apply_op(world: &mut WorldState, author_idx: u128, action: Edit) -> AcceptedOp {
    let rev = world.revision + 1;
    let dev = device(author_idx);
    let seq = world.next_sequence(dev).unwrap();
    let event = AcceptedOp {
        revision: rev,
        op: WorldOp {
            id: OpId::new(&hex(0x4100_0000 + u128::from(rev))).unwrap(),
            canvas: world.canvas,
            author: owner(author_idx),
            device: dev,
            sequence: seq,
            authority_epoch: 1,
            action,
        },
    };
    world.apply(&event).unwrap();
    event
}

fn make_op_for(world: &WorldState, author_idx: u128, action: Edit) -> AcceptedOp {
    let rev = world.revision + 1;
    let dev = device(author_idx);
    let seq = world.next_sequence(dev).unwrap();
    AcceptedOp {
        revision: rev,
        op: WorldOp {
            id: OpId::new(&hex(0x4200_0000 + u128::from(rev))).unwrap(),
            canvas: world.canvas,
            author: owner(author_idx),
            device: dev,
            sequence: seq,
            authority_epoch: 1,
            action,
        },
    }
}

fn update_layer(world: &mut WorldState, layer: u8, name: &str, opacity: f32, blend_mode: LayerBlendMode, lock_alpha: bool) {
    let exp = world.layers_revision;
    let _ = apply_op(world, 1, Edit::UpdateLayer { layer, name: name.into(), opacity, locked: false, blend_mode, lock_alpha, expected_revision: exp });
}

fn make_brush_stroke(
    c: CanvasId,
    seq: u128,
    author_idx: u128,
    layer: u8,
    pts: &[StrokePoint],
    brush: &BrushSettings,
    depth: u8,
    preserve_alpha: bool,
) -> Stroke {
    let mut b = brush.clone();
    b.seed = (seq as u64).max(1);
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let local_pts: Vec<[f64; 2]> = pts.iter().map(|p| [p.x, p.y]).collect();
    let samples: Vec<StrokeSample> = pts
        .iter()
        .map(|p| StrokeSample { pressure: p.pressure, tilt_x: p.tilt_x, tilt_y: p.tilt_y, rotation: p.rotation, wheel: p.wheel, time_ms: p.time })
        .collect();
    let need_samples = sb.build_up || !sb.spacing_enabled || sb.smoothing.is_some();
    Stroke {
        id: StrokeId::new(&hex(0x5100_0000 + seq)).unwrap(),
        canvas: c,
        owner: owner(author_idx),
        revision: 0,
        anchor: RegionKey { depth, x: Wide(0), y: Wide(0) },
        points: local_pts,
        width: f64::from(b.size),
        color: Srgba { rgba: [b.color[0], b.color[1], b.color[2], b.opacity] },
        erase: b.erase,
        preserve_alpha,
        brush: Some(Box::new(sb)),
        samples: need_samples.then_some(samples),
        layer,
    }
}

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn f64_01(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }

    fn f32_01(&mut self) -> f32 {
        self.f64_01() as f32
    }
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Clone, Debug, Serialize)]
struct TimingSummary {
    samples: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    total_ms: f64,
}

fn summarize_ms(mut samples: Vec<f64>) -> TimingSummary {
    let total_ms: f64 = samples.iter().sum();
    samples.sort_by(|a, b| a.total_cmp(b));
    TimingSummary {
        samples: samples.len(),
        p50_ms: pct(&samples, 0.50),
        p95_ms: pct(&samples, 0.95),
        p99_ms: pct(&samples, 0.99),
        max_ms: samples.last().copied().unwrap_or(0.0),
        total_ms,
    }
}

#[derive(Clone, Copy, Debug)]
struct PresentSample {
    cpu_ms: f64,
    gpu_wait_ms: f64,
    total_ms: f64,
}

#[derive(Clone, Debug, Serialize)]
struct PresentTimingSummary {
    samples: usize,
    cpu_p50_ms: f64,
    cpu_p95_ms: f64,
    cpu_p99_ms: f64,
    cpu_max_ms: f64,
    cpu_total_ms: f64,
    gpu_wait_p50_ms: f64,
    gpu_wait_p95_ms: f64,
    synced_p50_ms: f64,
    synced_p95_ms: f64,
    synced_p99_ms: f64,
    synced_max_ms: f64,
    synced_total_ms: f64,
}

fn summarize_present(samples: &[PresentSample]) -> PresentTimingSummary {
    let cpu = summarize_ms(samples.iter().map(|s| s.cpu_ms).collect());
    let gpu = summarize_ms(samples.iter().map(|s| s.gpu_wait_ms).collect());
    let tot = summarize_ms(samples.iter().map(|s| s.total_ms).collect());
    PresentTimingSummary {
        samples: samples.len(),
        cpu_p50_ms: cpu.p50_ms,
        cpu_p95_ms: cpu.p95_ms,
        cpu_p99_ms: cpu.p99_ms,
        cpu_max_ms: cpu.max_ms,
        cpu_total_ms: cpu.total_ms,
        gpu_wait_p50_ms: gpu.p50_ms,
        gpu_wait_p95_ms: gpu.p95_ms,
        synced_p50_ms: tot.p50_ms,
        synced_p95_ms: tot.p95_ms,
        synced_p99_ms: tot.p99_ms,
        synced_max_ms: tot.max_ms,
        synced_total_ms: tot.total_ms,
    }
}

fn present_synced(
    gpu: &mut WorldGpu,
    mgr: &mut WorldTileManager,
    view: &Viewport,
    stack: &LayerStackSpec,
    active_layer: u8,
    retain_stale_for_review: bool,
) -> PresentSample {
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let t0 = Instant::now();
    gpu.present_interactive_layers(
        mgr,
        InteractivePresentParams {
            view,
            density: 1.0,
            elapsed_ms: 0,
            stack,
            active_layer,
            previews: &[],
            live_tile_brush: None,
            live_blend: None,
            overlay: None,
            retain_stale_for_review,
        },
        &mut resolve,
    )
    .unwrap();
    let cpu_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let tg = Instant::now();
    assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
    let gpu_wait_ms = tg.elapsed().as_secs_f64() * 1000.0;
    PresentSample { cpu_ms, gpu_wait_ms, total_ms: t0.elapsed().as_secs_f64() * 1000.0 }
}

fn settle_view(gpu: &mut WorldGpu, mgr: &mut WorldTileManager, view: &Viewport, stack: &LayerStackSpec, active_layer: u8, retain_stale_for_review: bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let _ = present_synced(gpu, mgr, view, stack, active_layer, retain_stale_for_review);
        if !gpu.stats.is_refining && gpu.stats.anim_pending_tiles == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "bench settle timed out (pending={}, anim_pending={})", gpu.stats.pending_tiles, gpu.stats.anim_pending_tiles);
        std::thread::sleep(Duration::from_micros(250));
    }
}

/// Build a deterministic 15,000-stroke 8-layer mural where Layer 1 concentrates 1,200 strokes
/// onto hot tile `(94, 1, 1)` (`[256..512]^2`) so `TRL-CHK` checkpointing and `SKIP24-02` COW
/// benchmarks both run on a realistic 15k-stroke canvas.
fn build_15k_mural(c: CanvasId) -> (WorldState, Vec<StrokeId>) {
    let mut world = WorldState::new(c, owner(1), "Run2 15k 8-Layer Mural".into()).unwrap();
    let mut rng = Rng(0xC0DE_5EED_2500_0002);

    update_layer(&mut world, 0, "L0 Backdrop", 1.0, LayerBlendMode::Normal, false);
    update_layer(&mut world, 1, "L1 Active Ink", 1.0, LayerBlendMode::Normal, false);
    update_layer(&mut world, 2, "L2 Flat Color", 0.95, LayerBlendMode::Normal, false);
    update_layer(&mut world, 3, "L3 Detail", 0.90, LayerBlendMode::Normal, false);
    update_layer(&mut world, 4, "L4 Multiply", 0.85, LayerBlendMode::Multiply, false);
    update_layer(&mut world, 5, "L5 Screen", 0.75, LayerBlendMode::Screen, false);
    update_layer(&mut world, 6, "L6 Overlay", 0.80, LayerBlendMode::Overlay, false);
    update_layer(&mut world, 7, "L7 SoftLight", 0.70, LayerBlendMode::SoftLight, false);

    let mut b_hard = preset_brush("Hard Round");
    let mut b_soft = preset_brush("Soft Round");
    let mut b_ink = preset_brush("G-Pen");
    b_hard.size = 10.0;
    b_hard.smoothing.enabled = false;
    b_soft.size = 14.0;
    b_soft.smoothing.enabled = false;
    b_ink.size = 8.0;
    b_ink.smoothing.enabled = false;

    let layer_counts: [(u8, usize); LAYER_COUNT] = [(0, 1500), (1, 2000), (2, 2000), (3, 2000), (4, 2000), (5, 2000), (6, 1750), (7, 1750)];
    let mut seq = 1u128;
    let mut hot_tile_l1_ids: Vec<StrokeId> = Vec::with_capacity(1200);

    for (layer, count) in layer_counts {
        for i in 0..count {
            let author_idx = 1 + (i as u128 % 4);
            // Put the first 1,200 strokes of Layer 1 inside hot tile (94, 1, 1) [272..496]^2
            // so `TRL-CHK` builds dense multi-rung history on a single tile.
            let (cx, cy, span) = if layer == 1 && i < 1200 {
                (276.0 + rng.f64_01() * 212.0, 276.0 + rng.f64_01() * 212.0, 36.0)
            } else {
                (64.0 + rng.f64_01() * 896.0, 64.0 + rng.f64_01() * 896.0, 48.0)
            };
            let dx = (rng.f64_01() - 0.5) * span;
            let dy = (rng.f64_01() - 0.5) * span;
            let pts = [StrokePoint::new(cx, cy, 0.75), StrokePoint::new(cx + dx * 0.5, cy + dy * 0.5 + 2.0, 1.0), StrokePoint::new(cx + dx, cy + dy, 0.8)];
            let mut b = match (i + usize::from(layer)) % 3 {
                0 => b_hard.clone(),
                1 => b_soft.clone(),
                _ => b_ink.clone(),
            };
            b.color = [0.15 + rng.f32_01() * 0.80, 0.15 + rng.f32_01() * 0.80, 0.15 + rng.f32_01() * 0.80, 1.0];
            b.opacity = 0.60 + rng.f32_01() * 0.40;
            let stroke = make_brush_stroke(c, seq, author_idx, layer, &pts, &b, 0, false);
            let sid = stroke.id;
            let _ = apply_op(&mut world, author_idx, Edit::AddStroke { stroke });
            if layer == 1 && i < 1200 {
                hot_tile_l1_ids.push(sid);
            }
            seq += 1;
        }
    }
    assert_eq!(world.strokes.len(), 15_000);
    (world, hot_tile_l1_ids)
}

fn make_spiral_points(center: [f64; 2], r_start: f64, r_end: f64, turns: f64, count: usize) -> Vec<[f64; 2]> {
    (0..count)
        .map(|i| {
            let t = i as f64 / (count.saturating_sub(1).max(1)) as f64;
            let angle = t * turns * std::f64::consts::TAU;
            let radius = r_start + (r_end - r_start) * t;
            [center[0] + angle.cos() * radius, center[1] + angle.sin() * radius]
        })
        .collect()
}

fn make_spiral_samples(count: usize) -> Vec<StrokeSample> {
    (0..count).map(|i| StrokeSample { time_ms: i as f64 * 8.0, pressure: 0.6 + 0.4 * ((i as f32 * 0.05).sin() * 0.5 + 0.5), ..Default::default() }).collect()
}

fn compose_unchunked_uncached_tile_baseline(world: &WorldState, layer_id: u8, tile: TileKey) -> Option<Vec<u8>> {
    let tile_rect = tile.physical_rect();
    let side = photocraft_engine::scene::spatial::TILE_PHYSICAL as usize;
    let mut layer = vec![[0.0f32; 4]; side * side];
    let mut any = false;
    for shared in world.strokes.values() {
        if !shared.visible || shared.stroke.layer != layer_id {
            continue;
        }
        let Ok(srect) = stroke_world_rect(&shared.stroke) else {
            continue;
        };
        if !srect.intersects(&tile_rect) {
            continue;
        }
        let mut work = 0u64;
        if let Some(raster) = rasterize_world_stroke_in_tile_with_dab_cache(&shared.stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None, None).unwrap()
        {
            composite_brush_onto_layer(&raster, &mut layer, photocraft_engine::scene::spatial::TILE_PHYSICAL, shared.stroke.preserve_alpha, |_| {});
            any = true;
        }
    }
    any.then(|| pack_world_layer_tile_rgba8(tile, layer_id, &layer, false)).flatten()
}

fn max_slice_diff(a: Option<&[u8]>, b: Option<&[u8]>) -> u8 {
    match (a, b) {
        (None, None) => 0,
        (Some(x), Some(y)) => x.iter().zip(y.iter()).map(|(p, q)| p.abs_diff(*q)).max().unwrap_or(0),
        (Some(x), None) | (None, Some(x)) => x.iter().copied().max().unwrap_or(0),
    }
}

#[derive(Clone, Debug, Serialize)]
struct ReviewSpeedReport {
    speed: f64,
    frames: usize,
    frame_timing: PresentTimingSummary,
    max_revs_jumped_per_frame: u64,
    review_head_hits: u64,
    milestone_hits: u64,
    prefix_items_skipped: u64,
    tail_items_replayed: u64,
    incremental_hit_ratio: f64,
    review_disk_writes_skipped: u64,
    disk_writes: u64,
    ktile_files_on_disk: usize,
    whiteouts: usize,
    vram_peak_mib: f64,
    vram_cap_mib: f64,
    avg_step_cpu_bake_ms: f64,
    uncheckpointed_avg_step_bake_ms: f64,
    speedup_vs_uncheckpointed_review: f64,
}

#[test]
#[ignore = "Run 2 (SKIP24-02/GPU-06, SKIP24-01, TRL-CHK, REV-01) --release acceptance stress benchmark"]
#[allow(clippy::cognitive_complexity)]
fn run2_15k_checkpoints_spiral_cow_review_acceptance() {
    let _lock = photocraft_testkit::gpu_lock();
    let rss = RssSampler::start(Duration::from_millis(5));
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let adapter = rs.adapter.get_info();
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let desktop_cap_bytes = u64::from(gpu.atlas.layout().page_side) * u64::from(gpu.atlas.layout().page_side) * 4 * u64::from(super::atlas::DESKTOP_MAX_PAGES);

    let cid_a = canvas(1);
    let t_build = Instant::now();
    let (mural_world, hot_l1_ids) = build_15k_mural(cid_a);
    let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;

    // =========================================================================
    // Track (e): SKIP24-02 / GPU-06 — 15k-Stroke COW WorldState & WorldSceneIndex
    //            (30 commits + 50 rapid Undos) + Multi-Slot LiveTileBrushRing
    // =========================================================================
    let mut world_arc = Arc::new(mural_world.clone());
    let mut idx_arc = Arc::new(WorldSceneIndex::new(&world_arc).unwrap());

    let mut b_cow = preset_brush("Hard Round");
    b_cow.size = 14.0;
    b_cow.smoothing.enabled = false;
    b_cow.color = [0.92, 0.24, 0.36, 1.0];

    let mut commit_world_ms = Vec::with_capacity(30);
    let mut commit_index_ms = Vec::with_capacity(30);
    let mut commit_untouched_layer_clones = 0usize;
    let mut committed_ids = Vec::with_capacity(30);

    for i in 0..30usize {
        let x = 290.0 + ((i % 6) as f64) * 32.0;
        let y = 290.0 + ((i / 6) as f64) * 32.0;
        let s =
            make_brush_stroke(cid_a, 700_000 + i as u128, 1, 1, &[StrokePoint::new(x, y, 0.8), StrokePoint::new(x + 28.0, y + 18.0, 1.0)], &b_cow, 0, false);
        let sid = s.id;
        committed_ids.push(sid);
        let ev = make_op_for(&world_arc, 1, Edit::AddStroke { stroke: s });

        // Hold shared clones so `Arc::make_mut` genuinely executes COW path-copying on every op!
        let _held_world = Arc::clone(&world_arc);
        let held_idx = Arc::clone(&idx_arc);

        let tw = Instant::now();
        Arc::make_mut(&mut world_arc).apply(&ev).unwrap();
        commit_world_ms.push(tw.elapsed().as_secs_f64() * 1000.0);

        let ti = Instant::now();
        let _ = Arc::make_mut(&mut idx_arc).apply_accepted(&ev).unwrap();
        commit_index_ms.push(ti.elapsed().as_secs_f64() * 1000.0);

        for l in 0..LAYER_COUNT as u8 {
            if l != 1 && !held_idx.layers_ptr_eq(&idx_arc, l) {
                commit_untouched_layer_clones += 1;
            }
        }
    }
    assert_eq!(commit_untouched_layer_clones, 0, "Track (e) commits must clone 0 untouched layers");

    // 50 rapid Undos on Layer 1 (30 newly committed + 20 existing L1 strokes).
    let mut undo_targets: Vec<StrokeId> = committed_ids.into_iter().rev().collect();
    for &sid in hot_l1_ids.iter().rev() {
        if undo_targets.len() >= 50 {
            break;
        }
        if world_arc.strokes.get(&sid).is_some_and(|s| s.stroke.owner == owner(1) && s.visible) {
            undo_targets.push(sid);
        }
    }
    assert_eq!(undo_targets.len(), 50);

    let mut undo_world_ms = Vec::with_capacity(50);
    let mut undo_index_ms = Vec::with_capacity(50);
    let mut undo_untouched_layer_clones = 0usize;
    for sid in undo_targets {
        let ev = make_op_for(&world_arc, 1, Edit::SetStrokeVisible { stroke: sid, visible: false });
        let _held_world = Arc::clone(&world_arc);
        let held_idx = Arc::clone(&idx_arc);

        let tw = Instant::now();
        Arc::make_mut(&mut world_arc).apply(&ev).unwrap();
        undo_world_ms.push(tw.elapsed().as_secs_f64() * 1000.0);

        let ti = Instant::now();
        let _ = Arc::make_mut(&mut idx_arc).apply_accepted(&ev).unwrap();
        undo_index_ms.push(ti.elapsed().as_secs_f64() * 1000.0);

        for l in 0..LAYER_COUNT as u8 {
            if l != 1 && !held_idx.layers_ptr_eq(&idx_arc, l) {
                undo_untouched_layer_clones += 1;
            }
        }
    }
    assert_eq!(undo_untouched_layer_clones, 0, "Track (e) rapid Undos must clone 0 untouched layers");

    // Track (e) GPU LiveTileBrushRing rapid 6-stroke overlapping handoff benchmark.
    let mut mgr_ring = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_ring.set_scope(ScopeKey::new(1, "https://run2-e-ring.invalid", owner(1).as_str(), device(1).as_str(), cid_a, None), Arc::clone(&idx_arc));
    let view_e = view_at(cid_a, 1280, 720, 0, [384.0, 384.0], 1.0);
    let stack_e = LayerStackSpec::from_world(&world_arc, 0, None, None);
    settle_view(&mut gpu, &mut mgr_ring, &view_e, &stack_e, 1, false);
    let lod_e = gpu.stats.target_lod;

    let mut ring_strokes = Vec::with_capacity(6);
    let mut ring_previews = Vec::with_capacity(6);
    let mut ring_brushes = Vec::with_capacity(6);
    for k in 0..6usize {
        let pts = [
            StrokePoint::new(320.0 + (k as f64) * 18.0, 320.0, 0.9),
            StrokePoint::new(380.0 + (k as f64) * 14.0, 390.0 + (k as f64) * 8.0, 1.0),
            StrokePoint::new(450.0, 350.0 + (k as f64) * 14.0, 0.8),
        ];
        let mut bk = b_cow.clone();
        bk.size = 22.0;
        bk.opacity = 0.65;
        bk.color = [0.2 + (k as f32) * 0.14, 0.8 - (k as f32) * 0.10, 0.9 - (k as f32) * 0.12, 1.0];
        let s = make_brush_stroke(cid_a, 750_000 + k as u128, 1, 1, &pts, &bk, 0, false);
        let ltb = LiveTileBrush::new(&s, lod_e).unwrap();
        ring_previews.push(SharedStroke {
            stroke: s.clone(),
            device: device(1),
            provenance: None,
            visible: true,
            created_revision: 900_000 + k as u64,
            changed_revision: 900_000 + k as u64,
        });
        ring_strokes.push(s);
        ring_brushes.push(ltb);
    }
    let mut ring_present_ms = Vec::with_capacity(24);
    let mut ring_async_drops = 0usize;
    let mut resolve_none = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    for f in 0..24usize {
        let pan_view = view_at(cid_a, 1280, 720, 0, [384.0 + (f as f64) * 3.0, 384.0 + ((f % 4) as f64) * 2.0], 1.0);
        let mut refs: Vec<&mut LiveTileBrush> = ring_brushes.iter_mut().rev().collect();
        let t0 = Instant::now();
        gpu.present_interactive_layers_with_ring(
            &mut mgr_ring,
            InteractivePresentParams {
                view: &pan_view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack_e,
                active_layer: 1,
                previews: &ring_previews,
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut refs,
            &mut resolve_none,
        )
        .unwrap();
        let cpu_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let tg = Instant::now();
        assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
        let gpu_wait_ms = tg.elapsed().as_secs_f64() * 1000.0;
        ring_async_drops += gpu.stats.anim_pending_tiles;
        ring_present_ms.push(PresentSample { cpu_ms, gpu_wait_ms, total_ms: t0.elapsed().as_secs_f64() * 1000.0 });
    }
    assert_eq!(ring_async_drops, 0, "Track (e) multi-slot LiveTileBrushRing must drop 0 tiles to async dynamic rebuilds");

    let track_e_commit_world = summarize_ms(commit_world_ms);
    let track_e_commit_index = summarize_ms(commit_index_ms);
    let track_e_undo_world = summarize_ms(undo_world_ms);
    let track_e_undo_index = summarize_ms(undo_index_ms);
    let track_e_ring = summarize_present(&ring_present_ms);

    // =========================================================================
    // Track (f): SKIP24-01 Deep-Spiral (12-level enclosing outer spirals,
    //            2.5k-3k pts unsmoothed & smoothed, inner-tile CPU bake vs baseline)
    // =========================================================================
    let cid_sp = canvas(2);
    let mut spiral_world_unsmoothed = WorldState::new(cid_sp, owner(1), "Spiral12-Unsmoothed".into()).unwrap();
    let mut spiral_world_smoothed = WorldState::new(cid_sp, owner(1), "Spiral12-Smoothed".into()).unwrap();

    // Giant 3,000-pt enclosing outer spiral around [512, 512] with hollow interior covering
    // tiles (94, 1, 1), (94, 2, 1), (94, 1, 2), (94, 2, 2) ([256..768]^2)!
    let giant_pts = make_spiral_points([512.0, 512.0], 430.0, 1020.0, 4.0, 3000);
    let giant_samples = make_spiral_samples(giant_pts.len());

    let mut b_outer_un = BrushSettings { size: 28.0, hardness: 0.25, spacing: 0.08, opacity: 0.82, flow: 0.55, seed: 901, ..Default::default() };
    b_outer_un.smoothing.enabled = false;
    let sb_outer_un = to_stroke_brush(&b_outer_un, 1.0, false).unwrap();
    let outer_un_stroke = Stroke {
        id: StrokeId::new(&hex(0x9100_0001)).unwrap(),
        canvas: cid_sp,
        owner: owner(1),
        revision: 0,
        anchor: RegionKey::default(),
        points: giant_pts.clone(),
        width: 28.0,
        color: Srgba { rgba: [0.16, 0.42, 0.88, 0.85] },
        erase: false,
        preserve_alpha: false,
        brush: Some(Box::new(sb_outer_un)),
        samples: None,
        layer: 0,
    };
    apply_op(&mut spiral_world_unsmoothed, 1, Edit::AddStroke { stroke: outer_un_stroke });

    let mut b_outer_sm = BrushSettings { size: 28.0, hardness: 0.25, spacing: 0.08, opacity: 0.82, flow: 0.55, seed: 902, ..Default::default() };
    b_outer_sm.smoothing.enabled = true;
    b_outer_sm.smoothing.amount = 0.82;
    b_outer_sm.smoothing.pulled_string = true;
    b_outer_sm.smoothing.catch_up_on_end = true;
    let mut sb_outer_sm = to_stroke_brush(&b_outer_sm, 1.0, false).unwrap();
    sb_outer_sm.smoothing =
        Some(BrushSmoothing { amount: 0.82, pulled_string: true, catch_up: true, catch_up_on_end: true, adjust_for_zoom: false, zoom: 1.0 });
    let outer_sm_stroke = Stroke {
        id: StrokeId::new(&hex(0x9100_0002)).unwrap(),
        canvas: cid_sp,
        owner: owner(1),
        revision: 0,
        anchor: RegionKey::default(),
        points: giant_pts,
        width: 28.0,
        color: Srgba { rgba: [0.92, 0.54, 0.14, 0.85] },
        erase: false,
        preserve_alpha: false,
        brush: Some(Box::new(sb_outer_sm)),
        samples: Some(giant_samples),
        layer: 0,
    };
    apply_op(&mut spiral_world_smoothed, 1, Edit::AddStroke { stroke: outer_sm_stroke });

    // Add 12 nested inner spirals across depths 0..12 + 12 crisp inner strokes across hollow center tiles.
    let mut b_inner = preset_brush("Hard Round");
    b_inner.size = 10.0;
    b_inner.smoothing.enabled = false;
    b_inner.color = [0.85, 0.22, 0.45, 0.90];
    let sb_inner = to_stroke_brush(&b_inner, 1.0, false).unwrap();
    for lvl in 0..12u8 {
        let center_local = if lvl == 0 { [512.0, 512.0] } else { [0.0, 0.0] };
        let r0 = if lvl == 0 { 30.0 } else { 40.0 };
        let r1 = if lvl == 0 { 160.0 } else { 220.0 };
        let pts = make_spiral_points(center_local, r0, r1, 2.0, 96);
        let mk_nested = |id_base: u128| Stroke {
            id: StrokeId::new(&hex(id_base + u128::from(lvl))).unwrap(),
            canvas: cid_sp,
            owner: owner(1),
            revision: 0,
            anchor: RegionKey { depth: lvl, x: Wide(0), y: Wide(0) },
            points: pts.clone(),
            width: 10.0,
            color: Srgba { rgba: [0.2 + f32::from(lvl) * 0.06, 0.7 - f32::from(lvl) * 0.04, 0.85, 0.9] },
            erase: false,
            preserve_alpha: false,
            brush: Some(Box::new(sb_inner.clone())),
            samples: None,
            layer: 0,
        };
        apply_op(&mut spiral_world_unsmoothed, 1, Edit::AddStroke { stroke: mk_nested(0x9200_0000) });
        apply_op(&mut spiral_world_smoothed, 1, Edit::AddStroke { stroke: mk_nested(0x9300_0000) });
    }

    // 16 inner tiles inside the hollow interior of the giant outer spirals: 4 depth-0 LOD 94 tiles
    // plus 12 zoomed-in LOD 92/93 tiles inside [320..704]^2!
    let mut inner_tiles: Vec<TileKey> = Vec::with_capacity(16);
    for ty in 1..=2i128 {
        for tx in 1..=2i128 {
            inner_tiles.push(TileKey::new(94, tx, ty).unwrap());
        }
    }
    for ty in 3..=4i128 {
        for tx in 2..=5i128 {
            inner_tiles.push(TileKey::new(93, tx, ty).unwrap());
        }
    }
    for tx in 6..=9i128 {
        inner_tiles.push(TileKey::new(92, tx, 7).unwrap());
    }

    let bench_spiral = |world: &WorldState| -> (TimingSummary, TimingSummary, f64, u8) {
        let idx = WorldSceneIndex::new(world).unwrap();
        clear_stroke_dab_cache();
        // Warm 1 tile once (simulating cold stroke dab-cache insert on first tile), then time all 16 inner tiles!
        let mut fast_ms = Vec::with_capacity(inner_tiles.len());
        let mut base_ms = Vec::with_capacity(inner_tiles.len());
        let mut worst_diff = 0u8;
        let _ = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &idx,
                key: LayerTileKey::new(inner_tiles[0], 0),
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |_| Ok(None),
        )
        .unwrap();

        for &tile in &inner_tiles {
            let t0 = Instant::now();
            let fast = compose_world_layer_tile(
                &LayerTileComposeParams {
                    index: &idx,
                    key: LayerTileKey::new(tile, 0),
                    scope_gen: 1,
                    validated_seq: 1,
                    elapsed_ms: 0,
                    previews: &[],
                    live_brush: None,
                    live_blend: None,
                    patch_assets: None,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                &mut |_| Ok(None),
            )
            .unwrap()
            .rgba8;
            fast_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            let t1 = Instant::now();
            let base = compose_unchunked_uncached_tile_baseline(world, 0, tile);
            base_ms.push(t1.elapsed().as_secs_f64() * 1000.0);

            worst_diff = worst_diff.max(max_slice_diff(fast.as_deref(), base.as_deref()));
        }
        let s_fast = summarize_ms(fast_ms);
        let s_base = summarize_ms(base_ms);
        let speedup = if s_fast.total_ms > 0.0 { s_base.total_ms / s_fast.total_ms } else { 0.0 };
        (s_fast, s_base, speedup, worst_diff)
    };

    let (sp_un_fast, sp_un_base, sp_un_speedup, sp_un_diff) = bench_spiral(&spiral_world_unsmoothed);
    let (sp_sm_fast, sp_sm_base, sp_sm_speedup, sp_sm_diff) = bench_spiral(&spiral_world_smoothed);
    let sp_dab_hits = stroke_dab_cache_stats().hits;
    assert_eq!(sp_un_diff, 0, "Track (f) unsmoothed spiral must maintain 0-LSB parity");
    assert_eq!(sp_sm_diff, 0, "Track (f) smoothed spiral must maintain 0-LSB parity");
    clear_stroke_dab_cache();

    // =========================================================================
    // Track (g): TRL-CHK — 15k-Stroke Single-Tile L1 Append + Post-Checkpoint
    //            Undo vs Uncheckpointed Full Replay + Pre-Checkpoint Undo Fallback
    // =========================================================================
    let mut chk_world = mural_world.clone();
    let mut chk_renderer = WorldRenderer::new(&chk_world).unwrap();
    let mut chk_mgr = WorldTileManager::new(TileBudget::desktop(), None);
    chk_mgr.set_scope(ScopeKey::new(20, "https://run2-g-trlchk.invalid", owner(1).as_str(), device(1).as_str(), cid_a, None), Arc::clone(chk_renderer.index()));
    let hot_tile = TileKey::new(94, 1, 1).unwrap();
    let hot_key = LayerTileKey::new(hot_tile, 1);

    // Cold bake populates milestone rungs on hot tile (1,200 strokes on L1 -> 3 rungs!).
    let t_cold_chk = Instant::now();
    let _ = chk_mgr.render_static_layer_tile_blocking(hot_key, 0, &mut |_| Ok(None)).unwrap();
    let cold_hot_tile_ms = t_cold_chk.elapsed().as_secs_f64() * 1000.0;
    let st_after_cold = chk_mgr.checkpoint_stats();
    assert!(st_after_cold.resident_rungs >= 1, "hot 1,200-stroke tile must populate milestone rungs: {st_after_cold:?}");

    // Time uncheckpointed full replay baseline on hot tile (10 iterations).
    let mut unchk_replay_ms = Vec::with_capacity(10);
    for _ in 0..10 {
        let q = chk_renderer.index().query_tile_layer(hot_tile, 1);
        let t0 = Instant::now();
        let _ = compose_world_layer_tile_with_query(
            &LayerTileComposeParams {
                index: chk_renderer.index(),
                key: hot_key,
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &q,
            &mut |_| Ok(None),
        )
        .unwrap();
        unchk_replay_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let track_g_unchk = summarize_ms(unchk_replay_ms);

    // 30 single-tile L1 appends hitting milestone checkpoint!
    let mut append_chk_ms = Vec::with_capacity(30);
    let mut appended_ids = Vec::with_capacity(30);
    let hits_before_appends = chk_mgr.checkpoint_stats().milestone_hits;
    for i in 0..30usize {
        let x = 290.0 + ((i * 17) % 180) as f64;
        let y = 290.0 + ((i * 23) % 180) as f64;
        let s =
            make_brush_stroke(cid_a, 810_000 + i as u128, 1, 1, &[StrokePoint::new(x, y, 0.85), StrokePoint::new(x + 24.0, y + 16.0, 1.0)], &b_cow, 0, false);
        appended_ids.push(s.id);
        let ev = apply_op(&mut chk_world, 1, Edit::AddStroke { stroke: s });
        let d = chk_renderer.apply_accepted(&ev).unwrap();
        chk_mgr.update_scene(Arc::clone(chk_renderer.index()), &d);

        let t0 = Instant::now();
        let _ = chk_mgr.render_static_layer_tile_blocking(hot_key, 0, &mut |_| Ok(None)).unwrap();
        append_chk_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let hits_after_appends = chk_mgr.checkpoint_stats().milestone_hits;
    assert!(hits_after_appends >= hits_before_appends + 25, "Track (g) appends must hit milestone rungs");

    // 20 post-checkpoint Undos (undoing the newest 20 appended strokes after latest rung cutoff).
    let mut post_undo_chk_ms = Vec::with_capacity(20);
    let hits_before_post_undo = chk_mgr.checkpoint_stats().milestone_hits;
    for sid in appended_ids.iter().rev().take(20) {
        let ev = apply_op(&mut chk_world, 1, Edit::SetStrokeVisible { stroke: *sid, visible: false });
        let d = chk_renderer.apply_accepted(&ev).unwrap();
        chk_mgr.update_scene(Arc::clone(chk_renderer.index()), &d);

        let t0 = Instant::now();
        let _ = chk_mgr.render_static_layer_tile_blocking(hot_key, 0, &mut |_| Ok(None)).unwrap();
        post_undo_chk_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let hits_after_post_undo = chk_mgr.checkpoint_stats().milestone_hits;
    assert!(hits_after_post_undo > hits_before_post_undo, "Track (g) post-checkpoint Undos must hit milestone rungs");

    // 5 pre-checkpoint Undos (targeting early strokes before the earliest rung -> clean fallback + parity!).
    let mut pre_undo_fallback_ms = Vec::with_capacity(5);
    let mut pre_undo_max_diff = 0u8;
    let early_owner1: Vec<StrokeId> =
        hot_l1_ids.iter().copied().filter(|sid| chk_world.strokes.get(sid).is_some_and(|s| s.stroke.owner == owner(1) && s.visible)).take(5).collect();
    for sid in early_owner1 {
        let ev = apply_op(&mut chk_world, 1, Edit::SetStrokeVisible { stroke: sid, visible: false });
        let d = chk_renderer.apply_accepted(&ev).unwrap();
        chk_mgr.update_scene(Arc::clone(chk_renderer.index()), &d);

        let t0 = Instant::now();
        let got = chk_mgr.render_static_layer_tile_blocking(hot_key, 0, &mut |_| Ok(None)).unwrap();
        pre_undo_fallback_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

        let q = chk_renderer.index().query_tile_layer(hot_tile, 1);
        let oracle = compose_world_layer_tile_with_query(
            &LayerTileComposeParams {
                index: chk_renderer.index(),
                key: hot_key,
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &q,
            &mut |_| Ok(None),
        )
        .unwrap();
        pre_undo_max_diff = pre_undo_max_diff.max(max_slice_diff(got.rgba8.as_deref().map(Vec::as_slice), oracle.rgba8.as_deref()));
    }
    assert!(pre_undo_max_diff <= 1, "Track (g) pre-checkpoint Undo fallback parity failed: {pre_undo_max_diff} LSB");

    let track_g_append = summarize_ms(append_chk_ms);
    let track_g_post_undo = summarize_ms(post_undo_chk_ms);
    let track_g_pre_undo = summarize_ms(pre_undo_fallback_ms);
    let track_g_append_speedup = if track_g_append.p50_ms > 0.0 { track_g_unchk.p50_ms / track_g_append.p50_ms } else { 0.0 };
    let track_g_undo_speedup = if track_g_post_undo.p50_ms > 0.0 { track_g_unchk.p50_ms / track_g_post_undo.p50_ms } else { 0.0 };

    // =========================================================================
    // Track (h): REV-01 Review `40x, 128x, 256x, 512x` on 15k Mural + 2k Hair-Stroke Burst
    // =========================================================================
    let mut rev_canonical = mural_world;
    let rev_start = rev_canonical.revision;
    let mut hair_brush = preset_brush("G-Pen");
    hair_brush.size = 4.0;
    hair_brush.smoothing.enabled = false;
    let mut rng_h = Rng(0xBEEF_0040_0512_2000);
    for k in 0..2_000usize {
        // Rapid hair-stroke burst concentrated inside the visible 720p viewport [260..760]^2 on L1..L3.
        let layer = 1 + (k % 3) as u8;
        let x = 272.0 + rng_h.f64_01() * 480.0;
        let y = 272.0 + rng_h.f64_01() * 360.0;
        let dx = (rng_h.f64_01() - 0.5) * 44.0;
        let dy = (rng_h.f64_01() - 0.5) * 32.0;
        hair_brush.color = [0.12 + rng_h.f32_01() * 0.80, 0.12 + rng_h.f32_01() * 0.80, 0.12 + rng_h.f32_01() * 0.80, 1.0];
        hair_brush.opacity = 0.85;
        let s = make_brush_stroke(
            cid_a,
            900_000 + k as u128,
            1,
            layer,
            &[StrokePoint::new(x, y, 0.8), StrokePoint::new(x + dx, y + dy, 0.9)],
            &hair_brush,
            0,
            false,
        );
        let _ = apply_op(&mut rev_canonical, 1, Edit::AddStroke { stroke: s });
    }
    let rev_end = rev_canonical.revision;
    assert_eq!(rev_end - rev_start, 2_000);

    let rev_view = view_at(cid_a, 1280, 720, 0, [512.0, 460.0], 1.0);
    let rev_base_world = rev_canonical.replay_to(rev_start).unwrap();
    let rev_base_idx = WorldSceneIndex::new(&rev_base_world).unwrap();

    // Measure uncheckpointed Review baseline: cost of re-baking the dirty visible L1..L3 tiles from stroke #1
    // (sampled across 6 steps at the midpoint of the burst so the speedup ratio is measured directly).
    let vis_rev = photocraft_engine::scene::spatial::visible_tiles(&rev_view, 94, 144).unwrap();
    let unchk_rev_sample_ms = {
        let mut mid_idx = rev_base_idx.clone();
        let _ = mid_idx.step_review_to(&rev_canonical, rev_start + 1000).unwrap();
        let mut step_times = Vec::with_capacity(6);
        for s_i in 0..6u64 {
            let delta = mid_idx.step_review_to(&rev_canonical, rev_start + 1000 + (s_i + 1) * 16).unwrap();
            let t0 = Instant::now();
            for l in 1..=3u8 {
                if let Some(rects) = delta.layer_rects(l) {
                    for &tile in &vis_rev {
                        if rects.iter().any(|r| r.intersects(&tile.physical_rect())) {
                            let q = mid_idx.query_tile_layer(tile, l);
                            let _ = compose_world_layer_tile_with_query(
                                &LayerTileComposeParams {
                                    index: &mid_idx,
                                    key: LayerTileKey::new(tile, l),
                                    scope_gen: 1,
                                    validated_seq: 1,
                                    elapsed_ms: 0,
                                    previews: &[],
                                    live_brush: None,
                                    live_blend: None,
                                    patch_assets: None,
                                    allow_parallel_brush: false,
                                    cancel: None,
                                },
                                &q,
                                &mut |_| Ok(None),
                            )
                            .unwrap();
                        }
                    }
                }
            }
            step_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        step_times.iter().sum::<f64>() / (step_times.len() as f64)
    };

    let mut review_reports: Vec<ReviewSpeedReport> = Vec::with_capacity(4);
    for (sp_idx, &speed) in [40.0_f64, 128.0, 256.0, 512.0].iter().enumerate() {
        let tmp_disk = tempfile::tempdir().unwrap();
        let mut mgr_rev = WorldTileManager::new(TileBudget::desktop(), Some(tmp_disk.path().to_path_buf()));
        let mut rev_renderer = WorldRenderer::from_index(Arc::new(rev_base_idx.clone()));
        let scope = ScopeKey::new(200 + sp_idx as u64, "https://run2-h-rev.invalid", owner(1).as_str(), device(1).as_str(), cid_a, Some(rev_end));
        mgr_rev.set_scope(scope, Arc::clone(rev_renderer.index()));

        let stack_rev = LayerStackSpec::from_world(rev_renderer.world(), 0, None, None);
        // Settle the starting 15k base frame once (populates review_head on all visible tiles!).
        settle_view(&mut gpu, &mut mgr_rev, &rev_view, &stack_rev, 1, true);
        let st_before = mgr_rev.checkpoint_stats();

        let mut review_state = ReviewState::first_visit(cid_a, owner(1), rev_start).unwrap();
        review_state.begin(rev_end).unwrap();
        review_state.interval.as_mut().unwrap().playing = true;
        review_state.interval.as_mut().unwrap().speed = speed;

        let mut ui = crate::komaphone_world::WorldUi::default();
        // Anchor the Review clock cleanly on frame 0.
        let _ = ui.tick_review_clock(Some((cid_a, rev_end, rev_start, true)), 16, true);

        let mut frame_samples = Vec::new();
        let mut step_bake_ms = Vec::new();
        let mut max_revs_jumped = 0u64;
        let mut whiteouts = 0usize;
        let mut vram_peak = gpu.stats.tile_array_bytes;
        let mut frame_idx = 0usize;
        let mut last_wall_ms = 16u64;

        while review_state.interval.as_ref().is_some_and(|i| i.playing) {
            let prev_pos = review_state.interval.as_ref().unwrap().position;
            let step_ms = ui.tick_review_clock(Some((cid_a, rev_end, rev_start, true)), last_wall_ms.max(16), true);
            assert!(step_ms <= crate::komaphone_world::MAX_REVIEW_STEP_MS, "Review clock exceeded MAX_REVIEW_STEP_MS ({step_ms}) at {speed}x");
            review_state.advance(step_ms, rev_end).unwrap();
            let next_pos = review_state.interval.as_ref().unwrap().position;
            if next_pos == prev_pos {
                last_wall_ms = 16;
                continue;
            }
            max_revs_jumped = max_revs_jumped.max(next_pos.saturating_sub(prev_pos));

            let t_step = Instant::now();
            let delta = rev_renderer.step_review_to(&rev_canonical, next_pos).unwrap();
            mgr_rev.update_scene(Arc::clone(rev_renderer.index()), &delta);
            // Settle updated tiles on GPU (measuring the full interactive Review frame + settle time).
            let deadline = Instant::now() + Duration::from_secs(30);
            let last_gpu_wait_ms = loop {
                let sample = present_synced(&mut gpu, &mut mgr_rev, &rev_view, &stack_rev, 1, true);
                if !gpu.stats.is_refining && gpu.stats.anim_pending_tiles == 0 {
                    break sample.gpu_wait_ms;
                }
                assert!(Instant::now() < deadline, "Review {speed}x frame timed out at rev {next_pos}");
                std::thread::sleep(Duration::from_micros(200));
            };
            let wall_ms = t_step.elapsed().as_secs_f64() * 1000.0;
            step_bake_ms.push(wall_ms);
            frame_samples.push(PresentSample { cpu_ms: wall_ms, gpu_wait_ms: last_gpu_wait_ms, total_ms: wall_ms });
            last_wall_ms = wall_ms.ceil().max(16.0) as u64;
            vram_peak = vram_peak.max(gpu.stats.tile_array_bytes);
            assert!(gpu.stats.tile_array_bytes <= desktop_cap_bytes, "Review {speed}x VRAM cap exceeded");

            // Sample readback periodically & on final frame to assert 0 whiteouts.
            if frame_idx.is_multiple_of(20) || next_pos == rev_end {
                let px = readback(&gpu);
                let non_white = px.iter().step_by(31).filter(|p| **p != [255, 255, 255, 255]).count();
                if non_white == 0 {
                    whiteouts += 1;
                }
            }
            frame_idx += 1;
        }

        let st_after = mgr_rev.checkpoint_stats();
        let review_head_hits = st_after.review_head_hits.saturating_sub(st_before.review_head_hits);
        let milestone_hits = st_after.milestone_hits.saturating_sub(st_before.milestone_hits);
        let misses = st_after.misses.saturating_sub(st_before.misses);
        let total_lookups = review_head_hits + milestone_hits + misses;
        let incremental_hit_ratio = if total_lookups > 0 { (review_head_hits + milestone_hits) as f64 / (total_lookups as f64) } else { 0.0 };
        let review_disk_writes_skipped = st_after.review_disk_writes_skipped.saturating_sub(st_before.review_disk_writes_skipped);
        let disk_writes = mgr_rev.stats().disk_writes;
        let ktile_files_on_disk =
            std::fs::read_dir(tmp_disk.path()).unwrap().flatten().filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("ktile")).count();

        assert!(review_head_hits > 0, "Review {speed}x must hit review_head");
        assert_eq!(disk_writes, 0, "Review {speed}x must execute 0 disk writes");
        assert_eq!(ktile_files_on_disk, 0, "Review {speed}x must leave 0 .ktile files on disk");
        assert_eq!(whiteouts, 0, "Review {speed}x detected whiteouts");

        let avg_step = step_bake_ms.iter().sum::<f64>() / (step_bake_ms.len().max(1) as f64);
        let speedup = if avg_step > 0.0 { unchk_rev_sample_ms / avg_step } else { 0.0 };

        review_reports.push(ReviewSpeedReport {
            speed,
            frames: frame_samples.len(),
            frame_timing: summarize_present(&frame_samples),
            max_revs_jumped_per_frame: max_revs_jumped,
            review_head_hits,
            milestone_hits,
            prefix_items_skipped: st_after.prefix_items_skipped.saturating_sub(st_before.prefix_items_skipped),
            tail_items_replayed: st_after.tail_items_replayed.saturating_sub(st_before.tail_items_replayed),
            incremental_hit_ratio,
            review_disk_writes_skipped,
            disk_writes,
            ktile_files_on_disk,
            whiteouts,
            vram_peak_mib: vram_peak as f64 / (1024.0 * 1024.0),
            vram_cap_mib: desktop_cap_bytes as f64 / (1024.0 * 1024.0),
            avg_step_cpu_bake_ms: avg_step,
            uncheckpointed_avg_step_bake_ms: unchk_rev_sample_ms,
            speedup_vs_uncheckpointed_review: speedup,
        });
    }

    gpu.purge_slots();
    mgr_ring.purge_scope();
    chk_mgr.purge_scope();
    clear_stroke_dab_cache();
    assert_eq!(gpu.atlas.resident_count(), 0);
    assert_eq!(chk_mgr.checkpoint_stats().used_bytes, 0);
    assert_eq!(stroke_dab_cache_stats().used_bytes, 0);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());

    let peak_rss_mib = rss.peak().unwrap_or(0) as f64 / (1024.0 * 1024.0);

    let report = serde_json::json!({
        "suite": "run2_15k_checkpoints_spiral_cow_review_acceptance",
        "profile": "release",
        "adapter": format!("{} ({:?}, {:?})", adapter.name, adapter.device_type, adapter.backend),
        "fixture": {
            "base_mural_strokes": 15_000,
            "hot_tile_l1_strokes": hot_l1_ids.len(),
            "review_hair_burst_revs": 2_000,
            "layers": LAYER_COUNT,
            "build_ms": build_ms,
        },
        "track_e_skip24_02_cow_and_live_ring": {
            "commits_30_world_state_ms": track_e_commit_world,
            "commits_30_scene_index_ms": track_e_commit_index,
            "commits_untouched_layer_clones": commit_untouched_layer_clones,
            "undos_50_world_state_ms": track_e_undo_world,
            "undos_50_scene_index_ms": track_e_undo_index,
            "undos_untouched_layer_clones": undo_untouched_layer_clones,
            "live_ring_6_strokes_gpu_frame_ms": track_e_ring,
            "live_ring_async_drops": ring_async_drops,
        },
        "track_f_skip24_01_deep_spiral_12_level": {
            "outer_spiral_points": 3_000,
            "nested_levels": 12,
            "inner_tiles_measured": inner_tiles.len(),
            "unsmoothed_cached_chunked_ms": sp_un_fast,
            "unsmoothed_uncached_baseline_ms": sp_un_base,
            "unsmoothed_speedup_factor": sp_un_speedup,
            "unsmoothed_max_abs_diff": sp_un_diff,
            "smoothed_pulled_string_cached_ms": sp_sm_fast,
            "smoothed_pulled_string_uncached_baseline_ms": sp_sm_base,
            "smoothed_pulled_string_speedup_factor": sp_sm_speedup,
            "smoothed_pulled_string_max_abs_diff": sp_sm_diff,
            "dab_cache_hits": sp_dab_hits,
        },
        "track_g_trl_chk_15k_single_tile_checkpoints": {
            "cold_hot_tile_bake_ms": cold_hot_tile_ms,
            "resident_rungs_after_cold": st_after_cold.resident_rungs,
            "uncheckpointed_full_replay_ms": track_g_unchk,
            "checkpointed_append_30_ms": track_g_append,
            "append_speedup_factor": track_g_append_speedup,
            "checkpointed_post_undo_20_ms": track_g_post_undo,
            "post_undo_speedup_factor": track_g_undo_speedup,
            "pre_checkpoint_undo_fallback_5_ms": track_g_pre_undo,
            "pre_checkpoint_undo_max_diff_lsb": pre_undo_max_diff,
            "milestone_hits_appends": hits_after_appends - hits_before_appends,
            "milestone_hits_post_undos": hits_after_post_undo - hits_before_post_undo,
        },
        "track_h_rev01_review_40x_to_512x": {
            "speeds": review_reports,
        },
        "resources": {
            "peak_rss_mib": peak_rss_mib,
            "desktop_vram_cap_mib": desktop_cap_bytes as f64 / (1024.0 * 1024.0),
            "resident_tiles_after_purge": gpu.atlas.resident_count(),
            "device_healthy": gpu.health.is_ok(),
        },
    });

    let out_path = std::env::var("KOMAPHONE_RUN2_BENCH_JSON")
        .or_else(|_| std::env::var("KOMAPHONE_RUN2_BENCH_OUT"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../log/k7/run2-checkpoints-review/run2-15k-release-bench.json"));
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let json = serde_json::to_string_pretty(&report).unwrap();
    std::fs::write(&out_path, &json).unwrap();
    eprintln!("=== RUN 2 15K-STROKE BENCH WRITTEN TO {} ===\n{}", out_path.display(), json);
}
