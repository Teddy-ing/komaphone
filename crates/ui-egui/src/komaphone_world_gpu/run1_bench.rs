//! Run 1 (`TRL-07` + `TRL-09-A`) 15,000-stroke 8-layer `--release` acceptance stress benchmark.
//!
//! Run with:
//! `cargo test --release -p photocraft-ui-egui --lib --offline -- komaphone_world_gpu::run1_bench::run_15k_stroke_trl07_trl09a_acceptance --ignored --nocapture`
//!
//! Writes raw JSON receipt to `$KOMAPHONE_RUN1_BENCH_OUT` (default
//! `log/k7/run1-gpu-layers-mip/run1-15k-release-bench.json`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::too_many_arguments)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use photocraft_engine::{
    paint::{BrushSettings, StrokePoint, presets},
    scene::{
        CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, Wide,
        brush::StrokeSample,
        coordinates,
        shared::{
            AcceptedOp, DeviceId, Edit, LAYER_COUNT, LayerBlendMode, MediaId, MediaPlacement, OpId, SharedStroke, SourceId, WorldOp, WorldState,
            media::{AssetHash, Credit, MediaFrame, MediaSource, Provenance},
        },
        spatial::visible_tiles,
    },
    world_brush::{LiveTileBrush, to_stroke_brush},
    world_media::{WorldImage, WorldRenderer, encode_png, media_asset_hash},
    world_tiles::{LayerTileKey, RgbaFrame, ScopeKey, TileBudget, WorldSceneIndex, WorldTileManager},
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
    OwnerId::new(&hex(0x10_0000 + n)).unwrap()
}

fn device(n: u128) -> DeviceId {
    DeviceId::new(&hex(0x20_0000 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(0x30_0000 + n)).unwrap()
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
            id: OpId::new(&hex(0x4000_0000 + u128::from(rev))).unwrap(),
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
        id: StrokeId::new(&hex(0x5000_0000 + seq)).unwrap(),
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

#[derive(Clone, Default)]
struct MediaBank {
    frames: BTreeMap<AssetHash, Arc<RgbaFrame>>,
}

impl MediaBank {
    fn register_in(&self, mgr: &mut WorldTileManager) {
        for (h, f) in &self.frames {
            mgr.register_media_frame(*h, Arc::clone(f));
        }
    }

    fn make_frame(&mut self, width: u32, height: u32, rgba: Vec<u8>, duration_ms: u32) -> MediaFrame {
        let img = WorldImage {
            width,
            height,
            pixels: rgba.chunks_exact(4).map(|p| [p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0, p[3] as f32 / 255.0]).collect(),
        };
        let png = encode_png(&img).unwrap();
        let hash = media_asset_hash(&png).unwrap();
        let byte_len = png.len() as u64;
        self.frames.insert(hash, Arc::new(RgbaFrame { width, height, rgba }));
        MediaFrame { hash, byte_len, width, height, duration_ms }
    }
}

/// Deterministic xorshift64 PRNG so the 15k-stroke mural is 100% reproducible.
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

#[derive(Clone, Copy, Debug)]
struct PresentSample {
    cpu_ms: f64,
    gpu_wait_ms: f64,
    total_ms: f64,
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
    synced_total_ms: f64,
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
        synced_total_ms: tot.total_ms,
    }
}

fn present_synced(
    gpu: &mut WorldGpu,
    mgr: &mut WorldTileManager,
    view: &Viewport,
    density: f32,
    elapsed_ms: u64,
    stack: &LayerStackSpec,
    active_layer: u8,
    previews: &[SharedStroke],
    live_brush: Option<&mut LiveTileBrush>,
    media: &MediaBank,
) -> PresentSample {
    let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
    let t0 = Instant::now();
    gpu.present_interactive_layers(
        mgr,
        InteractivePresentParams {
            view,
            density,
            elapsed_ms,
            stack,
            active_layer,
            previews,
            live_tile_brush: live_brush,
            live_blend: None,
            overlay: None,
            retain_stale_for_review: false,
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

fn settle_view(gpu: &mut WorldGpu, mgr: &mut WorldTileManager, view: &Viewport, density: f32, stack: &LayerStackSpec, active_layer: u8, media: &MediaBank) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let _ = present_synced(gpu, mgr, view, density, 0, stack, active_layer, &[], None, media);
        if !gpu.stats.is_refining && gpu.stats.anim_pending_tiles == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "bench settle timed out (pending={}, anim_pending={})", gpu.stats.pending_tiles, gpu.stats.anim_pending_tiles);
        std::thread::sleep(Duration::from_micros(250));
    }
}

fn drain_background_jobs(mgr: &mut WorldTileManager) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while mgr.stats().pending_jobs > 0 && Instant::now() < deadline {
        let _ = mgr.poll_completed();
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = mgr.poll_completed();
}

/// Build a deterministic 15,000-stroke 8-layer mural spanning a `4×4` `LOD 94` tile grid
/// (`[0..1024, 0..1024]`, inside `LOD 97` root `(0,0)`) plus a `LOD 88` detail pocket,
/// 6 media items (2 animated), non-Normal blends on `L4..L7`, Alpha Lock on `L1`/`L4`, and 10% Undo ops.
fn build_15k_mural(c: CanvasId) -> (WorldState, MediaBank) {
    let mut world = WorldState::new(c, owner(1), "Run1 15k 8-Layer Mural".into()).unwrap();
    let mut media = MediaBank::default();
    let mut rng = Rng(0xC0DE_5EED_1500_0001);

    update_layer(&mut world, 0, "L0 Backdrop", 1.0, LayerBlendMode::Normal, false);
    update_layer(&mut world, 1, "L1 Active Ink", 1.0, LayerBlendMode::Normal, false);
    update_layer(&mut world, 2, "L2 Flat Color", 0.95, LayerBlendMode::Normal, false);
    update_layer(&mut world, 3, "L3 Detail", 0.90, LayerBlendMode::Normal, false);
    update_layer(&mut world, 4, "L4 Multiply Shade", 0.85, LayerBlendMode::Multiply, false);
    update_layer(&mut world, 5, "L5 Screen Glow", 0.75, LayerBlendMode::Screen, false);
    update_layer(&mut world, 6, "L6 Overlay Tint", 0.80, LayerBlendMode::Overlay, false);
    update_layer(&mut world, 7, "L7 SoftLight Finish", 0.70, LayerBlendMode::SoftLight, false);

    // Prepare 4 presets matching real painting workloads.
    let mut b_hard = preset_brush("Hard Round");
    let mut b_soft = preset_brush("Soft Round");
    let mut b_air = preset_brush("Airbrush Soft");
    let mut b_ink = preset_brush("G-Pen");
    b_hard.size = 10.0;
    b_soft.size = 14.0;
    b_air.size = 18.0;
    b_ink.size = 8.0;

    // Layer distribution totaling exactly 15,000 strokes:
    // L0: 1,500 | L1: 2,000 | L2: 2,000 | L3: 2,000 | L4: 2,000 | L5: 2,000 | L6: 1,750 | L7: 1,750.
    let layer_counts: [(u8, usize); LAYER_COUNT] = [(0, 1500), (1, 2000), (2, 2000), (3, 2000), (4, 2000), (5, 2000), (6, 1750), (7, 1750)];
    let mut seq = 1u128;
    let mut undo_candidates: Vec<(StrokeId, u128)> = Vec::with_capacity(1500);

    for (layer, count) in layer_counts {
        for i in 0..count {
            let author_idx = 1 + (i as u128 % 4);
            // Concentrate 96% across the 4×4 LOD 94 tile grid [48..976, 48..976], 4% inside a fine pocket near [512, 512].
            let in_pocket = i % 25 == 0;
            let (cx, cy, span, size_scale) = if in_pocket {
                (496.0 + rng.f64_01() * 32.0, 496.0 + rng.f64_01() * 32.0, 14.0, 0.35_f32)
            } else {
                (64.0 + rng.f64_01() * 896.0, 64.0 + rng.f64_01() * 896.0, 48.0, 1.0_f32)
            };
            let dx = (rng.f64_01() - 0.5) * span;
            let dy = (rng.f64_01() - 0.5) * span;
            let pts = [StrokePoint::new(cx, cy, 0.7), StrokePoint::new(cx + dx * 0.5, cy + dy * 0.5 + 3.0, 1.0), StrokePoint::new(cx + dx, cy + dy, 0.8)];
            let mut b = match (i + usize::from(layer)) % 4 {
                0 => b_hard.clone(),
                1 => b_soft.clone(),
                2 => b_air.clone(),
                _ => b_ink.clone(),
            };
            b.size = (b.size * size_scale).max(2.0);
            b.color = [0.15 + rng.f32_01() * 0.80, 0.15 + rng.f32_01() * 0.80, 0.15 + rng.f32_01() * 0.80, 1.0];
            b.opacity = 0.55 + rng.f32_01() * 0.45;
            // Keep strokes non-preserve-alpha on initial mural build so L1/L4 have rich opaque coverage for Alpha Lock.
            let stroke = make_brush_stroke(c, seq, author_idx, layer, &pts, &b, 0, false);
            let sid = stroke.id;
            let _ = apply_op(&mut world, author_idx, Edit::AddStroke { stroke });
            if i % 10 == 9 {
                undo_candidates.push((sid, author_idx));
            }
            seq += 1;
        }
    }

    // Apply 10% author-local Undo ops (1,500 SetStrokeVisible { visible: false }).
    for (sid, author_idx) in undo_candidates {
        let _ = apply_op(&mut world, author_idx, Edit::SetStrokeVisible { stroke: sid, visible: false });
    }

    // 6 media placements (4 static + 2 animated 2-frame items) across L0, L2, L3, L5, L6, L7.
    let make_swatch = |r: u8, g: u8, b: u8| -> Vec<u8> {
        let mut out = Vec::with_capacity(32 * 32 * 4);
        for y in 0..32u32 {
            for x in 0..32u32 {
                out.extend_from_slice(&[r.saturating_add((x * 2) as u8), g.saturating_add((y * 2) as u8), b, 235]);
            }
        }
        out
    };
    let f_a = media.make_frame(32, 32, make_swatch(40, 120, 210), 250);
    let f_b = media.make_frame(32, 32, make_swatch(210, 80, 50), 250);
    let media_specs: [(u8, [f64; 2], bool); 6] = [
        (0, [140.0, 140.0], false),
        (2, [340.0, 240.0], false),
        (3, [580.0, 320.0], false),
        (5, [720.0, 520.0], false),
        (6, [240.0, 620.0], true),
        (7, [620.0, 680.0], true),
    ];
    for (idx_m, (layer, offset, animated)) in media_specs.into_iter().enumerate() {
        let frames = if animated { vec![f_a.clone(), f_b.clone()] } else { vec![f_a.clone()] };
        let placement = MediaPlacement {
            id: MediaId::new(&hex(0x7000_0000 + idx_m as u128)).unwrap(),
            canvas: c,
            owner: owner(1),
            anchor: RegionKey::default(),
            offset,
            width: 80.0,
            height: 80.0,
            looping: animated,
            layer,
            preserve_alpha: false,
            frames: frames.clone(),
            provenance: Provenance {
                source: MediaSource::Gallery {
                    entry: SourceId::new(&hex(0x7100_0000 + idx_m as u128)).unwrap(),
                    room: None,
                    game: None,
                    chain: 0,
                    frame: None,
                },
                source_revision: 1,
                artifact_hash: frames[0].hash,
                authors: vec![Credit { profile: owner(1), label: "Bench".into() }],
            },
        };
        let _ = apply_op(&mut world, 1, Edit::PlaceMedia { media: Box::new(placement) });
    }

    // Enable Alpha Lock on L1 and L4 AFTER initial strokes are populated!
    update_layer(&mut world, 1, "L1 Active Ink", 1.0, LayerBlendMode::Normal, true);
    update_layer(&mut world, 4, "L4 Multiply Shade", 0.85, LayerBlendMode::Multiply, true);

    assert_eq!(world.strokes.len(), 15_000, "fixture must contain exact 15,000 strokes");
    assert_eq!(world.media.len(), 6, "fixture must contain 6 media items");
    (world, media)
}

fn build_canvas_b(c: CanvasId) -> (WorldState, MediaBank) {
    let mut world = WorldState::new(c, owner(2), "Run1 Canvas B".into()).unwrap();
    let media = MediaBank::default();
    let mut b = preset_brush("Hard Round");
    b.size = 18.0;
    for l in 0..8u8 {
        for i in 0..40u128 {
            let x = 80.0 + (i as f64) * 20.0;
            let y = 120.0 + f64::from(l) * 80.0;
            b.color = [0.2 + f32::from(l) * 0.1, 0.5, 0.85, 1.0];
            let s = make_brush_stroke(
                c,
                900_000 + u128::from(l) * 100 + i,
                2,
                l,
                &[StrokePoint::new(x, y, 1.0), StrokePoint::new(x + 30.0, y + 20.0, 1.0)],
                &b,
                0,
                false,
            );
            let _ = apply_op(&mut world, 2, Edit::AddStroke { stroke: s });
        }
    }
    (world, media)
}

#[test]
#[ignore = "Run 1 15k-stroke TRL-07 + TRL-09-A --release acceptance benchmark"]
#[allow(clippy::cognitive_complexity)]
fn run_15k_stroke_trl07_trl09a_acceptance() {
    let _lock = photocraft_testkit::gpu_lock();
    let rss = RssSampler::start(Duration::from_millis(5));
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let adapter = rs.adapter.get_info();
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid_a = canvas(1);
    let t_build = Instant::now();
    let (mut world, media) = build_15k_mural(cid_a);
    let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;
    let visible_strokes = world.strokes.values().filter(|s| s.visible).count();

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://run1-bench.invalid", owner(1).as_str(), device(1).as_str(), cid_a, None), Arc::clone(renderer.index()));
    media.register_in(&mut mgr);

    let view_720 = view_at(cid_a, 1280, 720, 0, [512.0, 512.0], 1.0);
    let view_1080 = view_at(cid_a, 1920, 1080, 0, [512.0, 512.0], 1.0);
    let base_stack = LayerStackSpec::from_world(&world, 0, None, None);

    // Initial settle at 720p LOD 94 + drain any background overview/prefetch before Track (a).
    let t_initial_settle = Instant::now();
    settle_view(&mut gpu, &mut mgr, &view_720, 1.0, &base_stack, 1, &media);
    let initial_settle_ms = t_initial_settle.elapsed().as_secs_f64() * 1000.0;
    drain_background_jobs(&mut mgr);
    settle_view(&mut gpu, &mut mgr, &view_720, 1.0, &base_stack, 1, &media);

    // =========================================================================
    // Track (a): Layer Hide/Unhide, Opacity Scrub, 16-Blend Cycle & Reorder
    // =========================================================================
    let bakes_a0 = mgr.stats().static_tiles_baked_total;
    let mut max_uploads_a = 0usize;

    // a1: Hide/unhide toggles (60 frames)
    let mut hide_ms = Vec::with_capacity(60);
    for f in 0..60usize {
        let mask = if f % 2 == 0 { 1u8 << (f % LAYER_COUNT) } else { 0u8 };
        let s = LayerStackSpec::from_world(&world, mask, None, None);
        mgr.set_hidden_layers(mask);
        let dt = present_synced(&mut gpu, &mut mgr, &view_720, 1.0, 0, &s, 1, &[], None, &media);
        max_uploads_a = max_uploads_a.max(gpu.stats.uploads_this_frame);
        hide_ms.push(dt);
    }
    mgr.set_hidden_layers(0);

    // a2: Opacity scrub 0.05..1.0 on L4 (60 frames)
    let mut opacity_ms = Vec::with_capacity(60);
    for f in 0..60usize {
        let op = 0.05 + (f as f32 / 59.0) * 0.95;
        let s = LayerStackSpec::from_world(&world, 0, Some((4, op)), None);
        let dt = present_synced(&mut gpu, &mut mgr, &view_720, 1.0, 0, &s, 1, &[], None, &media);
        max_uploads_a = max_uploads_a.max(gpu.stats.uploads_this_frame);
        opacity_ms.push(dt);
    }

    // a3: Cycle all 16 LayerBlendMode::ALL on L5 (60 frames)
    let mut blend_ms = Vec::with_capacity(60);
    for f in 0..60usize {
        let mut s = base_stack;
        s.layers[5].blend_mode = LayerBlendMode::ALL[f % LayerBlendMode::ALL.len()];
        let dt = present_synced(&mut gpu, &mut mgr, &view_720, 1.0, 0, &s, 1, &[], None, &media);
        max_uploads_a = max_uploads_a.max(gpu.stats.uploads_this_frame);
        blend_ms.push(dt);
    }

    // a4: Reorder layers (60 frames)
    let mut reorder_ms = Vec::with_capacity(60);
    for f in 0..60usize {
        let shift = f % LAYER_COUNT;
        let order: [u8; LAYER_COUNT] = std::array::from_fn(|i| ((i + shift) % LAYER_COUNT) as u8);
        let s = LayerStackSpec::from_world(&world, 0, None, Some(order));
        let dt = present_synced(&mut gpu, &mut mgr, &view_720, 1.0, 0, &s, 1, &[], None, &media);
        max_uploads_a = max_uploads_a.max(gpu.stats.uploads_this_frame);
        reorder_ms.push(dt);
    }

    let bakes_a_delta = mgr.stats().static_tiles_baked_total.saturating_sub(bakes_a0);
    let track_a_hide = summarize_present(&hide_ms);
    let track_a_opacity = summarize_present(&opacity_ms);
    let track_a_blend = summarize_present(&blend_ms);
    let track_a_reorder = summarize_present(&reorder_ms);
    assert_eq!(bakes_a_delta, 0, "Track (a) metadata mutations must cause 0 CPU tile bakes");
    assert_eq!(max_uploads_a, 0, "Track (a) metadata mutations must cause 0 GPU tile uploads");
    assert!(track_a_hide.cpu_p95_ms <= 2.0, "Track (a) hide cpu_p95 {:.3} ms > 2.0 ms", track_a_hide.cpu_p95_ms);
    assert!(track_a_opacity.cpu_p95_ms <= 2.0, "Track (a) opacity cpu_p95 {:.3} ms > 2.0 ms", track_a_opacity.cpu_p95_ms);
    assert!(track_a_blend.cpu_p95_ms <= 2.0, "Track (a) blend cpu_p95 {:.3} ms > 2.0 ms", track_a_blend.cpu_p95_ms);
    assert!(track_a_reorder.cpu_p95_ms <= 2.0, "Track (a) reorder cpu_p95 {:.3} ms > 2.0 ms", track_a_reorder.cpu_p95_ms);
    assert!(track_a_hide.gpu_wait_p95_ms <= 20.0, "Track (a) hide gpu_wait_p95 {:.3} ms > 20.0 ms", track_a_hide.gpu_wait_p95_ms);

    // =========================================================================
    // Track (b): 30 Live Strokes (Drag + Commit + Every 3rd Undo) on L1
    // =========================================================================
    drain_background_jobs(&mut mgr);
    settle_view(&mut gpu, &mut mgr, &view_720, 1.0, &base_stack, 1, &media);
    let bakes_b0 = mgr.stats().static_tiles_baked_by_layer;
    let target_lod_b = gpu.stats.target_lod;
    let mut b_live = preset_brush("Hard Round");
    b_live.size = 18.0;
    b_live.color = [0.95, 0.25, 0.40, 1.0];

    let mut drag_ms = Vec::with_capacity(30 * 16);
    let mut commit_settle_ms = Vec::with_capacity(30);
    let mut white_dropouts = 0usize;

    for s_idx in 0..30usize {
        let base_x = 340.0 + ((s_idx % 6) as f64) * 58.0;
        let base_y = 340.0 + ((s_idx / 6) as f64) * 58.0;
        let all_pts: Vec<StrokePoint> = (0..16)
            .map(|k| {
                let mut p = StrokePoint::new(base_x + (k as f64) * 6.5, base_y + ((k as f64) * 0.4).sin() * 14.0, 0.9);
                p.time = (k as f64) * 16.0;
                p
            })
            .collect();
        let mut live_stroke = make_brush_stroke(cid_a, 800_000 + s_idx as u128, 1, 1, &all_pts[..1], &b_live, 0, true);
        let mut live_brush = LiveTileBrush::new(&live_stroke, target_lod_b).unwrap();

        for frame in 0..16usize {
            live_stroke.points = all_pts[..=frame].iter().map(|p| [p.x, p.y]).collect();
            live_brush.sync_points(&live_stroke.points, None).unwrap();
            let preview = [SharedStroke {
                stroke: live_stroke.clone(),
                provenance: None,
                device: device(1),
                visible: true,
                created_revision: 999_000 + s_idx as u64,
                changed_revision: 999_000 + s_idx as u64,
            }];
            let dt = present_synced(&mut gpu, &mut mgr, &view_720, 1.0, 0, &base_stack, 1, &preview, Some(&mut live_brush), &media);
            drag_ms.push(dt);
        }

        // Commit stroke to L1 via incremental SceneDirtyDelta.
        let sid = live_stroke.id;
        let ev = apply_op(&mut world, 1, Edit::AddStroke { stroke: live_stroke });
        let delta = renderer.apply_accepted(&ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &delta);
        let t_c0 = Instant::now();
        settle_view(&mut gpu, &mut mgr, &view_720, 1.0, &base_stack, 1, &media);
        commit_settle_ms.push(t_c0.elapsed().as_secs_f64() * 1000.0);

        // Sample center pixels on every 5th commit to verify zero white dropouts.
        if s_idx % 5 == 0 {
            let px = readback(&gpu);
            let non_white = px.iter().step_by(17).filter(|p| **p != [255, 255, 255, 255]).count();
            if non_white == 0 {
                white_dropouts += 1;
            }
        }

        // Undo every 3rd stroke on L1.
        if s_idx % 3 == 2 {
            let ev_u = apply_op(&mut world, 1, Edit::SetStrokeVisible { stroke: sid, visible: false });
            let du = renderer.apply_accepted(&ev_u).unwrap();
            mgr.update_scene(Arc::clone(renderer.index()), &du);
            settle_view(&mut gpu, &mut mgr, &view_720, 1.0, &base_stack, 1, &media);
        }
    }
    drain_background_jobs(&mut mgr);
    let bakes_b_after = mgr.stats().static_tiles_baked_by_layer;
    let bakes_b_delta: [u64; LAYER_COUNT] = std::array::from_fn(|l| bakes_b_after[l].saturating_sub(bakes_b0[l]));
    let untouched_bakes: u64 = bakes_b_delta.iter().enumerate().filter(|&(l, _)| l != 1).map(|(_, &v)| v).sum();
    let track_b_drag = summarize_present(&drag_ms);
    let track_b_commit = summarize_ms(commit_settle_ms);
    assert_eq!(untouched_bakes, 0, "Track (b) L1 drawing must cause 0 CPU bakes on L0 & L2..L7, got {bakes_b_delta:?}");
    assert_eq!(white_dropouts, 0, "Track (b) detected white dropouts");
    assert!(track_b_drag.cpu_p95_ms <= 8.0, "Track (b) live drag cpu_p95 {:.3} ms > 8.0 ms", track_b_drag.cpu_p95_ms);
    assert!(track_b_drag.gpu_wait_p95_ms <= 20.0, "Track (b) live drag gpu_wait_p95 {:.3} ms > 20.0 ms", track_b_drag.gpu_wait_p95_ms);

    // =========================================================================
    // Track (c): Zoom-Out Sweep LOD 92 -> 95 (3 Dyadic Hops) GPU Mip vs CPU Baseline
    // =========================================================================
    // Depth-0 interactive `target()` clamps to `MIN_ROOT_ZOOM = 0.5` (`LOD 95`), so populate all
    // 64 `LOD 92` tiles covering `(95, 0, 0)` `[0..512, 0..512]` (inside the 15k-stroke mural)
    // and sweep 3 full dyadic hops `LOD 92 -> 93 -> 94 -> 95` (`zoom = 4.0 -> 1.8 -> 0.9 -> 0.5`)!
    let mut gpu_mip = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let mut mgr_mip = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_mip.set_scope(ScopeKey::new(2, "https://run1-mip-bench.invalid", owner(1).as_str(), device(1).as_str(), cid_a, None), Arc::clone(renderer.index()));
    media.register_in(&mut mgr_mip);
    let stack_c = LayerStackSpec::from_world(&world, 0, None, None);
    {
        let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
        for (cx, cy) in [(128.0, 128.0), (384.0, 128.0), (128.0, 384.0), (384.0, 384.0)] {
            // 1020 / 4.0 = 255.0 world px -> strictly covers exact 4×4 = 16 LOD 92 tiles per quadrant without border bleed.
            let v92 = view_at(cid_a, 1020, 1020, 0, [cx, cy], 4.0);
            let vis92 = visible_tiles(&v92, 92, 144).unwrap();
            for l in 0..LAYER_COUNT as u8 {
                for &t in &vis92 {
                    let lk = LayerTileKey::new(t, l);
                    if mgr_mip.scene().is_some_and(|s| s.layer_tile_has_content(lk)) {
                        let _ = mgr_mip.render_static_layer_tile_blocking(lk, 0, &mut resolve).unwrap();
                    }
                }
            }
            settle_view(&mut gpu_mip, &mut mgr_mip, &v92, 1.0, &stack_c, 1, &media);
        }
    }
    drain_background_jobs(&mut mgr_mip);

    // Every hop stays strictly inside `[0..512, 0..512]` and fits comfortably within the desktop per-frame mip cap
    // (`MAX_MIP_SYNTH_PER_FRAME_DESKTOP = 48`: 4 quadrants of 2×2 LOD 93 = 4×32, 2×2 LOD 94 = 32, 1×1 LOD 95 = 8; total 168 mips).
    let zoom_stops: [(Viewport, u8); 6] = [
        (view_at(cid_a, 456, 456, 0, [128.0, 128.0], 1.80), 93), // LOD 93 Q00 (4×8 = 32 CompleteMip 1)
        (view_at(cid_a, 456, 456, 0, [384.0, 128.0], 1.80), 93), // LOD 93 Q10 (4×8 = 32 CompleteMip 1)
        (view_at(cid_a, 456, 456, 0, [128.0, 384.0], 1.80), 93), // LOD 93 Q01 (4×8 = 32 CompleteMip 1)
        (view_at(cid_a, 456, 456, 0, [384.0, 384.0], 1.80), 93), // LOD 93 Q11 (4×8 = 32 CompleteMip 1)
        (view_at(cid_a, 456, 456, 0, [256.0, 256.0], 0.90), 94), // LOD 94     (4×8 = 32 CompleteMip 2)
        (view_at(cid_a, 252, 252, 0, [256.0, 256.0], 0.50), 95), // LOD 95     (1×8 =  8 CompleteMip 3)
    ];
    let mut had_cpu_before_c = std::collections::BTreeSet::new();
    for (hop, expected_lod) in &zoom_stops {
        let vis = visible_tiles(hop, *expected_lod, 144).unwrap();
        for l in 0..LAYER_COUNT as u8 {
            for &t in &vis {
                let lk = LayerTileKey::new(t, l);
                if mgr_mip.has_valid_layer_tile(lk) {
                    had_cpu_before_c.insert(lk);
                }
            }
        }
    }

    let bakes_c0 = mgr_mip.stats().static_tiles_baked_total;
    let synths_c0 = gpu_mip.stats.mip_syntheses_total;
    let mut mip_sweep_ms = Vec::with_capacity(120);
    let mut first_sweep_gpu_ms = 0.0_f64;
    let mut mip_whiteouts = 0usize;
    let mut mip_refining_frames = 0usize;

    // Cold zoom-out sweep (rep == 0 across all 6 stops): synthesizes all 168 LOD 93/94/95 tiles
    // on GPU as authoritative `CompleteMip(1..=3)` with 0 new CPU coarse bakes!
    for (hop, _) in &zoom_stops {
        let dt = present_synced(&mut gpu_mip, &mut mgr_mip, hop, 1.0, 0, &stack_c, 1, &[], None, &media);
        mip_sweep_ms.push(dt);
        first_sweep_gpu_ms += dt.total_ms;
        if gpu_mip.stats.is_refining {
            mip_refining_frames += 1;
        }
        let px = readback(&gpu_mip);
        if !px.iter().any(|p| *p != [255, 255, 255, 255]) {
            mip_whiteouts += 1;
        }
    }
    std::thread::sleep(Duration::from_millis(15));
    let _ = mgr_mip.poll_completed();
    let cpu_background_bakes_c = mgr_mip.stats().static_tiles_baked_total.saturating_sub(bakes_c0);
    let mut cpu_coarse_bakes_c = 0usize;
    let mut complete_mip_slots_c = 0usize;
    for (hop, expected_lod) in &zoom_stops {
        let vis = visible_tiles(hop, *expected_lod, 144).unwrap();
        let want_depth = expected_lod - 92;
        for l in 0..LAYER_COUNT as u8 {
            for &t in &vis {
                let lk = LayerTileKey::new(t, l);
                if !had_cpu_before_c.contains(&lk) && mgr_mip.has_valid_layer_tile(lk) {
                    cpu_coarse_bakes_c += 1;
                }
                let sk = super::atlas::LayerTileSlotKey { layer_id: l, tile: t, dynamic: false };
                if gpu_mip.atlas.peek_slot(sk).is_some_and(|(_, m)| m.origin == super::atlas::SlotOrigin::CompleteMip { mip_depth: want_depth }) {
                    complete_mip_slots_c += 1;
                }
            }
        }
    }
    let mip_synths_c = gpu_mip.stats.mip_syntheses_total.saturating_sub(synths_c0);

    // Steady-state replays across the 6 mip-covered zoom stops (19 more sweeps -> 120 samples total).
    for _rep in 1..20usize {
        for (hop, _) in &zoom_stops {
            let dt = present_synced(&mut gpu_mip, &mut mgr_mip, hop, 1.0, 0, &stack_c, 1, &[], None, &media);
            mip_sweep_ms.push(dt);
            if gpu_mip.stats.is_refining {
                mip_refining_frames += 1;
            }
        }
    }
    let track_c_gpu_mip = summarize_present(&mip_sweep_ms);

    // Blocking CPU baseline: rasterize the exact same 168 LOD 93, 94, 95 visible layer tiles on CPU.
    let mut mgr_cpu_base = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_cpu_base
        .set_scope(ScopeKey::new(3, "https://run1-cpu-baseline.invalid", owner(1).as_str(), device(1).as_str(), cid_a, None), Arc::clone(renderer.index()));
    media.register_in(&mut mgr_cpu_base);
    let t_cpu_base = Instant::now();
    let mut cpu_baseline_tiles = 0usize;
    {
        let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
        for (hop, expected_lod) in &zoom_stops {
            let vis = visible_tiles(hop, *expected_lod, 144).unwrap();
            for l in 0..LAYER_COUNT as u8 {
                for &t in &vis {
                    let lk = LayerTileKey::new(t, l);
                    if mgr_cpu_base.scene().is_some_and(|s| s.layer_tile_has_content(lk)) {
                        let _ = mgr_cpu_base.render_static_layer_tile_blocking(lk, 0, &mut resolve).unwrap();
                        cpu_baseline_tiles += 1;
                    }
                }
            }
        }
    }
    let cpu_baseline_total_ms = t_cpu_base.elapsed().as_secs_f64() * 1000.0;
    let speedup_ratio = if first_sweep_gpu_ms > 0.0 { cpu_baseline_total_ms / first_sweep_gpu_ms } else { 0.0 };

    assert_eq!(
        cpu_coarse_bakes_c, 0,
        "Track (c) cold GPU mip sweep must cause 0 CPU coarse bakes for covered LOD 93/94/95 tiles (background={cpu_background_bakes_c})"
    );
    assert_eq!(complete_mip_slots_c, 168, "Track (c) all 168 LOD 93/94/95 slots must be authoritative CompleteMip(1..=3)");
    assert!(mip_synths_c >= 168, "Track (c) must execute >= 168 GPU mip syntheses across 8 layers, got {mip_synths_c}");
    assert_eq!(mip_whiteouts, 0, "Track (c) detected whiteouts during zoom-out");
    assert_eq!(mip_refining_frames, 0, "Track (c) covered zoom-out hops must settle immediately via CompleteMip");
    assert!(track_c_gpu_mip.cpu_p95_ms <= 4.0, "Track (c) GPU mip zoom-out cpu_p95 {:.3} ms > 4.0 ms", track_c_gpu_mip.cpu_p95_ms);
    assert!(track_c_gpu_mip.gpu_wait_p95_ms <= 20.0, "Track (c) GPU mip zoom-out gpu_wait_p95 {:.3} ms > 20.0 ms", track_c_gpu_mip.gpu_wait_p95_ms);

    // =========================================================================
    // Track (d): Steady-State Pan/Zoom (720p, 1080p, Conservative) + VRAM Cap + 10 Canvas Switches
    // =========================================================================
    let mut pan_720_ms = Vec::with_capacity(360);
    let mut pan_1080_ms = Vec::with_capacity(360);
    let mut max_vram_desktop = 0u64;
    let desktop_cap_bytes = u64::from(gpu.atlas.layout().page_side) * u64::from(gpu.atlas.layout().page_side) * 4 * u64::from(super::atlas::DESKTOP_MAX_PAGES);

    settle_view(&mut gpu, &mut mgr, &view_720, 1.0, &stack_c, 1, &media);
    for trial in 0..3usize {
        for f in 0..120usize {
            let phase = (f as f64) * 0.08 + (trial as f64);
            let cx = 512.0 + phase.cos() * 140.0;
            let cy = 512.0 + phase.sin() * 110.0;
            let zoom = 1.0 + 0.12 * (phase * 0.5).sin();
            let v = view_at(cid_a, 1280, 720, 0, [cx, cy], zoom);
            let dt = present_synced(&mut gpu, &mut mgr, &v, 1.0, (f as u64) * 16, &stack_c, 1, &[], None, &media);
            max_vram_desktop = max_vram_desktop.max(gpu.stats.tile_array_bytes);
            assert!(gpu.stats.tile_array_bytes <= desktop_cap_bytes, "desktop VRAM cap exceeded");
            pan_720_ms.push(dt);
        }
    }

    settle_view(&mut gpu, &mut mgr, &view_1080, 1.0, &stack_c, 1, &media);
    for trial in 0..3usize {
        for f in 0..120usize {
            let phase = (f as f64) * 0.08 + (trial as f64);
            let cx = 512.0 + phase.cos() * 120.0;
            let cy = 512.0 + phase.sin() * 90.0;
            let zoom = 1.0 + 0.10 * (phase * 0.5).sin();
            let v = view_at(cid_a, 1920, 1080, 0, [cx, cy], zoom);
            let dt = present_synced(&mut gpu, &mut mgr, &v, 1.0, (f as u64) * 16, &stack_c, 1, &[], None, &media);
            max_vram_desktop = max_vram_desktop.max(gpu.stats.tile_array_bytes);
            assert!(gpu.stats.tile_array_bytes <= desktop_cap_bytes, "desktop VRAM cap exceeded at 1080p");
            pan_1080_ms.push(dt);
        }
    }

    // Conservative budget steady-state pan/zoom + VRAM cap check.
    let mut gpu_cons = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
    let mut mgr_cons = WorldTileManager::new(TileBudget::conservative(), None);
    mgr_cons.set_scope(ScopeKey::new(4, "https://run1-cons.invalid", owner(1).as_str(), device(1).as_str(), cid_a, None), Arc::clone(renderer.index()));
    media.register_in(&mut mgr_cons);
    let cons_cap_bytes = u64::from(gpu_cons.atlas.layout().page_side) * u64::from(gpu_cons.atlas.layout().page_side) * 4 * 4;
    let mut max_vram_cons = 0u64;
    let mut pan_cons_ms = Vec::with_capacity(120);
    settle_view(&mut gpu_cons, &mut mgr_cons, &view_720, 1.0, &stack_c, 1, &media);
    for f in 0..120usize {
        let phase = (f as f64) * 0.09;
        let v = view_at(cid_a, 1280, 720, 0, [512.0 + phase.cos() * 100.0, 512.0 + phase.sin() * 80.0], 1.0);
        let dt = present_synced(&mut gpu_cons, &mut mgr_cons, &v, 1.0, (f as u64) * 16, &stack_c, 1, &[], None, &media);
        max_vram_cons = max_vram_cons.max(gpu_cons.stats.tile_array_bytes);
        assert!(gpu_cons.stats.tile_array_bytes <= cons_cap_bytes, "conservative VRAM cap exceeded");
        assert!(gpu_cons.stats.gpu_pages <= 4, "conservative gpu_pages > 4");
        pan_cons_ms.push(dt);
    }

    // 10 Canvas A <-> B switches (`HIC-07` zero-leak verification).
    let cid_b = canvas(2);
    let (world_b, media_b) = build_canvas_b(cid_b);
    let idx_b = Arc::new(WorldSceneIndex::new(&world_b).unwrap());
    let stack_b = LayerStackSpec::from_world(&world_b, 0, None, None);
    let view_b = view_at(cid_b, 1280, 720, 0, [512.0, 512.0], 1.0);
    let mut switch_vram_after_warmup: Option<u64> = None;
    for sw in 0..10u64 {
        let is_a = sw % 2 == 0;
        let (cid, idx, stack, view, mb) =
            if is_a { (cid_a, renderer.index(), &stack_c, &view_720, &media) } else { (cid_b, &idx_b, &stack_b, &view_b, &media_b) };
        mgr.set_scope(ScopeKey::new(100 + sw, "https://run1-switch.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(idx));
        mb.register_in(&mut mgr);
        settle_view(&mut gpu, &mut mgr, view, 1.0, stack, 1, mb);
        if sw == 2 {
            switch_vram_after_warmup = Some(gpu.stats.tile_array_bytes);
        } else if let Some(base_vram) = switch_vram_after_warmup {
            assert!(gpu.stats.tile_array_bytes <= base_vram.max(desktop_cap_bytes), "VRAM grew past cap on switch {sw}");
        }
        assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    }
    gpu.purge_slots();
    assert_eq!(gpu.atlas.resident_count(), 0, "purge_slots must zero resident_tiles");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    assert!(gpu_mip.health.is_ok(), "{:?}", gpu_mip.health.fault());
    assert!(gpu_cons.health.is_ok(), "{:?}", gpu_cons.health.fault());

    let peak_rss_mib = rss.peak().unwrap_or(0) as f64 / (1024.0 * 1024.0);
    let track_d_720 = summarize_present(&pan_720_ms);
    let track_d_1080 = summarize_present(&pan_1080_ms);
    let track_d_cons = summarize_present(&pan_cons_ms);

    let report = serde_json::json!({
        "suite": "run1_15k_stroke_trl07_trl09a_acceptance",
        "profile": "release",
        "adapter": format!("{} ({:?}, {:?})", adapter.name, adapter.device_type, adapter.backend),
        "fixture": {
            "total_strokes": world.strokes.len(),
            "visible_strokes": visible_strokes,
            "layers": LAYER_COUNT,
            "media_items": world.media.len(),
            "build_ms": build_ms,
            "initial_720p_settle_ms": initial_settle_ms,
        },
        "track_a_layer_metadata_zero_rebake": {
            "cpu_bakes_delta": bakes_a_delta,
            "max_gpu_uploads_per_frame": max_uploads_a,
            "hide_unhide": track_a_hide,
            "opacity_scrub": track_a_opacity,
            "blend_mode_16_cycle": track_a_blend,
            "reorder_layers": track_a_reorder,
        },
        "track_b_active_layer_drawing_isolation": {
            "strokes_drawn": 30,
            "cpu_bakes_by_layer_delta": bakes_b_delta,
            "untouched_layers_cpu_bakes": untouched_bakes,
            "white_dropouts": white_dropouts,
            "live_drag_frame_ms": track_b_drag,
            "commit_settle_ms": track_b_commit,
        },
        "track_c_gpu_mip_pyramid_vs_cpu_baseline": {
            "gpu_mip_syntheses": mip_synths_c,
            "complete_mip_slots_lod93_95": complete_mip_slots_c,
            "cpu_coarse_bakes_covered_lod93_95": cpu_coarse_bakes_c,
            "cpu_background_offscreen_overview_bakes": cpu_background_bakes_c,
            "whiteouts": mip_whiteouts,
            "refining_frames": mip_refining_frames,
            "first_cold_sweep_gpu_ms": first_sweep_gpu_ms,
            "gpu_mip_sweep_frame_ms": track_c_gpu_mip,
            "cpu_baseline_tiles_baked": cpu_baseline_tiles,
            "cpu_baseline_total_ms": cpu_baseline_total_ms,
            "cold_mip_vs_cpu_speedup_ratio": speedup_ratio,
        },
        "track_d_steady_state_vram_and_switches": {
            "pan_zoom_720p_desktop": track_d_720,
            "pan_zoom_1080p_desktop": track_d_1080,
            "pan_zoom_720p_conservative": track_d_cons,
            "desktop_vram_peak_mib": max_vram_desktop as f64 / (1024.0 * 1024.0),
            "desktop_vram_cap_mib": desktop_cap_bytes as f64 / (1024.0 * 1024.0),
            "conservative_vram_peak_mib": max_vram_cons as f64 / (1024.0 * 1024.0),
            "conservative_vram_cap_mib": cons_cap_bytes as f64 / (1024.0 * 1024.0),
            "canvas_switches": 10,
            "resident_tiles_after_purge": gpu.atlas.resident_count(),
            "peak_rss_mib": peak_rss_mib,
            "device_healthy": gpu.health.is_ok(),
        },
    });

    let out_path = std::env::var("KOMAPHONE_RUN1_BENCH_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../log/k7/run1-gpu-layers-mip/run1-15k-release-bench.json"));
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let json = serde_json::to_string_pretty(&report).unwrap();
    std::fs::write(&out_path, &json).unwrap();
    eprintln!("=== RUN 1 15K-STROKE BENCH WRITTEN TO {} ===\n{}", out_path.display(), json);
}
