//! Run 3 (`TRL-09-B` GPU Brush Rasterization Shaders + `PERF-09B` Giant Live Brush Engine)
//! `--release` 15,000-stroke deep-zoom & giant live-brush stress benchmark + headless `wgpu`
//! `1280x720` Visual QA capture suite.
//!
//! Run with:
//! `cargo test --release --offline -p photocraft-ui-egui --lib -- komaphone_world_gpu::run3_bench --ignored --nocapture --test-threads=1`
//!
//! Optional env vars:
//! - `KOMAPHONE_RUN3_BENCH_JSON`: structured JSON report output path
//! - `KOMAPHONE_RUN3_SCREENSHOT_DIR`: directory for the 3 `1280x720` visual QA PNG captures

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::too_many_arguments, clippy::cognitive_complexity)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use photocraft_engine::{
    paint::{BrushSettings, StrokePoint, presets},
    scene::{
        CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, Wide,
        brush::StrokeSample,
        coordinates,
        shared::{AcceptedOp, DeviceId, Edit, LAYER_COUNT, LayerBlendMode, OpId, SharedStroke, WorldOp, WorldState, media::MediaFrame},
        spatial::visible_tiles,
    },
    world_brush::{LiveTileBrush, clear_stroke_dab_cache, stroke_dab_cache_stats, to_stroke_brush},
    world_media::{WorldImage, WorldRenderer, encode_png},
    world_tiles::{RgbaFrame, ScopeKey, TileBudget, WorldSceneIndex, WorldTileManager},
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
    OwnerId::new(&hex(0x61_0000 + n)).unwrap()
}

fn device(n: u128) -> DeviceId {
    DeviceId::new(&hex(0x62_0000 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(0x63_0000 + n)).unwrap()
}

fn preset_brush(name: &str) -> BrushSettings {
    presets::builtin().into_iter().find(|p| p.name == name).unwrap_or_else(|| panic!("missing preset {name}")).brush
}

fn rake2_brush(size: f32) -> BrushSettings {
    let mut b = preset_brush("Rake");
    b.size = size;
    b.spacing = 0.08;
    b.scattering.enabled = true;
    b.scattering.scatter.jitter = 0.14;
    b.scattering.count = 2;
    b.shape_dynamics.angle.jitter = 0.12;
    b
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
            id: OpId::new(&hex(0x6400_0000 + u128::from(rev))).unwrap(),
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

fn make_stroke(
    c: CanvasId,
    seq: u128,
    author_idx: u128,
    layer: u8,
    pts: &[StrokePoint],
    brush: &BrushSettings,
    color: [f32; 4],
    preserve_alpha: bool,
) -> Stroke {
    let mut b = brush.clone();
    b.color = color;
    b.opacity = color[3];
    b.seed = (seq as u64).max(1);
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let local_pts: Vec<[f64; 2]> = pts.iter().map(|p| [p.x, p.y]).collect();
    let samples: Vec<StrokeSample> = pts
        .iter()
        .map(|p| StrokeSample { pressure: p.pressure, tilt_x: p.tilt_x, tilt_y: p.tilt_y, rotation: p.rotation, wheel: p.wheel, time_ms: p.time })
        .collect();
    let need_samples = sb.build_up || !sb.spacing_enabled || sb.smoothing.is_some();
    Stroke {
        id: StrokeId::new(&hex(0x6500_0000 + seq)).unwrap(),
        canvas: c,
        owner: owner(author_idx),
        revision: 0,
        anchor: RegionKey { depth: 0, x: Wide(0), y: Wide(0) },
        points: local_pts,
        width: f64::from(b.size),
        color: Srgba { rgba: color },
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
    max_ms: f64,
    total_ms: f64,
}

fn summarize_ms(mut samples: Vec<f64>) -> TimingSummary {
    let total_ms: f64 = samples.iter().sum();
    samples.sort_by(|a, b| a.total_cmp(b));
    TimingSummary { samples: samples.len(), p50_ms: pct(&samples, 0.50), p95_ms: pct(&samples, 0.95), max_ms: samples.last().copied().unwrap_or(0.0), total_ms }
}

#[derive(Clone, Debug, Serialize)]
struct DeepZoomTrackEntry {
    zoom: f64,
    target_lod: u8,
    visible_tiles: usize,
    gpu_visual_converge_ms: f64,
    gpu_full_settle_ms: f64,
    gpu_frames: usize,
    gpu_frame_cpu_timing: TimingSummary,
    gpu_frame_synced_timing: TimingSummary,
    gpu_baked_tiles: u64,
    gpu_baked_dabs: u64,
    gpu_fallback_cpu_tiles: u64,
    cpu_duplicate_bakes: u64,
    cpu_baseline_converge_ms: f64,
    cpu_baseline_frames: usize,
    speedup_visual: f64,
    speedup_full: f64,
}

#[derive(Clone, Debug, Serialize)]
struct LiveBrushTrackEntry {
    preset: String,
    size_px: f32,
    tiles_touched: usize,
    steps: usize,
    gpu_cpu_frame_timing: TimingSummary,
    gpu_synced_frame_timing: TimingSummary,
    cpu_frame_timing: TimingSummary,
    live_speedup_p95: f64,
    ensure_lod_gpu_cpu_ms: f64,
    ensure_lod_gpu_synced_ms: f64,
    ensure_lod_cpu_ms: f64,
    ensure_lod_speedup: f64,
}

fn save_rgba_png(path: &std::path::Path, width: u32, height: u32, px: &[[u8; 4]]) {
    let pixels: Vec<[f32; 4]> = px.iter().map(|p| [p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0, 1.0]).collect();
    let png = encode_png(&WorldImage { width, height, pixels }).unwrap();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, png).unwrap();
}

/// Build a deterministic 15,000-stroke 8-layer mural with dense overlapping multi-bristle
/// artwork (`Rake`, `Rake 2`, `Oil Bristle`, `Filbert Paint`, `Canvas Texture`, `Watercolor Wet Edges`,
/// `Dual Grain`) focused around `[0.0, 0.0]` for cold straight-in `50x/85x/120x` zoom-in benchmarks.
fn build_15k_multibristle_mural(c: CanvasId) -> (WorldState, Vec<(StrokeId, u128)>) {
    let mut world = WorldState::new(c, owner(1), "Run3 15k Multi-Bristle Mural".into()).unwrap();
    let mut rng = Rng(0xC0DE_5EED_3000_0003);

    update_layer(&mut world, 0, "L0 Backdrop", 1.0, LayerBlendMode::Normal, false);
    update_layer(&mut world, 1, "L1 Multi-Bristle Hero", 1.0, LayerBlendMode::Normal, false);
    update_layer(&mut world, 2, "L2 Texture Wash", 0.92, LayerBlendMode::Normal, false);
    update_layer(&mut world, 3, "L3 Detail", 0.90, LayerBlendMode::Normal, false);
    update_layer(&mut world, 4, "L4 Multiply", 0.85, LayerBlendMode::Multiply, false);
    update_layer(&mut world, 5, "L5 Screen", 0.78, LayerBlendMode::Screen, false);
    update_layer(&mut world, 6, "L6 Overlay", 0.82, LayerBlendMode::Overlay, false);
    update_layer(&mut world, 7, "L7 SoftLight", 0.75, LayerBlendMode::SoftLight, false);

    let mut b_hard = preset_brush("Hard Round");
    b_hard.size = 12.0;
    b_hard.smoothing.enabled = false;
    let mut b_soft = preset_brush("Soft Round");
    b_soft.size = 16.0;
    b_soft.smoothing.enabled = false;

    let multi_brushes: Vec<BrushSettings> = vec![
        {
            let mut b = preset_brush("Rake");
            b.size = 24.0;
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = rake2_brush(28.0);
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = preset_brush("Oil Bristle");
            b.size = 26.0;
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = preset_brush("Filbert Paint");
            b.size = 30.0;
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = preset_brush("Canvas Texture");
            b.size = 34.0;
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = preset_brush("Watercolor Wet Edges");
            b.size = 26.0;
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = preset_brush("Dual Grain");
            b.size = 26.0;
            b.smoothing.enabled = false;
            b
        },
    ];

    let mut seq = 1u128;
    let mut focus_l1_ids: Vec<(StrokeId, u128)> = Vec::with_capacity(180);

    // 1. Place 160 dense overlapping multi-bristle hero strokes directly over the `[ -24 .. +24 ]`
    //    deep-zoom focus across L0..L7 (120 on L1 to cross 2 TRL-CHK rungs!) — mixing broad washes
    //    (`18–26 u`, magnified to ~2,000 px at 85x) AND crisp fine deep-zoom detail strokes
    //    (`0.35–2.0 u`, rendering as razor-sharp 30–170 px multi-bristle ribbons across 85x tile seams!).
    let detail_brushes: Vec<BrushSettings> = vec![
        {
            let mut b = preset_brush("Rake");
            b.size = 1.4;
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = rake2_brush(1.8);
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = preset_brush("Oil Bristle");
            b.size = 1.2;
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = preset_brush("Filbert Paint");
            b.size = 1.6;
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = preset_brush("Watercolor Wet Edges");
            b.size = 1.4;
            b.smoothing.enabled = false;
            b
        },
        {
            let mut b = preset_brush("Dual Grain");
            b.size = 1.1;
            b.smoothing.enabled = false;
            b
        },
    ];
    for i in 0..160usize {
        let layer = if i < 120 { 1u8 } else { ((i - 120) % LAYER_COUNT) as u8 };
        let is_fine_detail = i >= 96;
        let b = if is_fine_detail { &detail_brushes[i % detail_brushes.len()] } else { &multi_brushes[i % multi_brushes.len()] };
        let ang = (i as f64) * 0.37;
        let (cx, cy, dx, dy) = if is_fine_detail {
            let cx = (rng.f64_01() - 0.5) * 12.0;
            let cy = (rng.f64_01() - 0.5) * 6.5;
            (cx, cy, ang.cos() * 4.5, ang.sin() * 2.8)
        } else {
            let cx = (rng.f64_01() - 0.5) * 30.0;
            let cy = (rng.f64_01() - 0.5) * 20.0;
            (cx, cy, ang.cos() * 14.0, ang.sin() * 10.0)
        };
        let pts = [
            StrokePoint { x: cx - dx, y: cy - dy, pressure: 0.75, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 0.0 },
            StrokePoint {
                x: cx,
                y: cy + if is_fine_detail { 0.4 } else { 1.5 },
                pressure: 0.90,
                tilt_x: 0.0,
                tilt_y: 0.0,
                rotation: 0.0,
                wheel: 1.0,
                time: 16.0,
            },
            StrokePoint { x: cx + dx, y: cy + dy, pressure: 0.70, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 32.0 },
        ];
        let alpha = if is_fine_detail { 0.92 } else { 0.48 };
        let col = [0.14 + rng.f32_01() * 0.80, 0.14 + rng.f32_01() * 0.76, 0.16 + rng.f32_01() * 0.76, alpha];
        let author_idx = 1 + (i as u128 % 4);
        let s = make_stroke(c, seq, author_idx, layer, &pts, b, col, false);
        if layer == 1 {
            focus_l1_ids.push((s.id, author_idx));
        }
        let _ = apply_op(&mut world, author_idx, Edit::AddStroke { stroke: s });
        seq += 1;
    }

    // 2. Distribute remaining 14,840 strokes across all 8 layers over `[-1024..1024]^2` (avoiding
    //    cluttering the tiny `[-32..32]` focus with noise while keeping realistic 15k scene index size!).
    let remaining = 15_000usize - 160;
    for i in 0..remaining {
        let layer = (i % LAYER_COUNT) as u8;
        let author_idx = 1 + (i as u128 % 4);
        let mut x0 = (rng.f64_01() - 0.5) * 2000.0;
        let mut y0 = (rng.f64_01() - 0.5) * 2000.0;
        if x0.abs() < 64.0 && y0.abs() < 64.0 {
            x0 += if x0 >= 0.0 { 120.0 } else { -120.0 };
            y0 += if y0 >= 0.0 { 120.0 } else { -120.0 };
        }
        let x1 = x0 + (rng.f64_01() - 0.5) * 80.0;
        let y1 = y0 + (rng.f64_01() - 0.5) * 80.0;
        let pts = [
            StrokePoint { x: x0, y: y0, pressure: 0.8, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 0.0 },
            StrokePoint { x: x1, y: y1, pressure: 0.8, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 16.0 },
        ];
        let b = if i % 4 == 0 { &b_soft } else { &b_hard };
        let col = [0.15 + rng.f32_01() * 0.80, 0.15 + rng.f32_01() * 0.80, 0.15 + rng.f32_01() * 0.80, 0.78];
        let s = make_stroke(c, seq, author_idx, layer, &pts, b, col, false);
        let _ = apply_op(&mut world, author_idx, Edit::AddStroke { stroke: s });
        seq += 1;
    }

    (world, focus_l1_ids)
}

#[test]
#[ignore = "Run 3 15k-stroke TRL-09-B deep-zoom + PERF-09B giant live-brush --release acceptance benchmark & 1280x720 Visual QA"]
fn run3_15k_deep_zoom_perf09b_release_bench_and_visual_qa() {
    let _lock = photocraft_testkit::gpu_lock();
    let rss = RssSampler::start(Duration::from_millis(20));

    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let adapter = rs.adapter.get_info();
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    assert!(gpu.gpu_brush_active(), "Run 3 GPU brush pipeline must be active");
    let mut gpu_cpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    gpu_cpu.set_gpu_brush_enabled_for_test(false);

    let desktop_atlas_cap = u64::from(gpu.atlas.layout().page_side) * u64::from(gpu.atlas.layout().page_side) * 4 * u64::from(super::atlas::DESKTOP_MAX_PAGES);

    let screenshot_dir = std::env::var("KOMAPHONE_RUN3_SCREENSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../log/k7/run3-gpu-brush/screenshots"));
    std::fs::create_dir_all(&screenshot_dir).unwrap();

    // Build 15,000-stroke 8-layer mural with dense multi-bristle deep-zoom hero focus.
    let cid = canvas(1);
    let t_build = Instant::now();
    let (mut world, focus_l1_ids) = build_15k_multibristle_mural(cid);
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let mut peak_brush_vram_bytes = 0u64;
    let mut peak_atlas_vram_bytes = 0u64;

    // =========================================================================
    // Track (a): TRL-09-B 15,000-Stroke Deep-Zoom (50x, 85x, 120x) Cold Zoom-In
    // =========================================================================
    let mut deep_zoom_reports: Vec<DeepZoomTrackEntry> = Vec::new();
    for (zi, &zoom) in [50.0_f64, 85.0, 120.0].iter().enumerate() {
        let view = view_at(cid, 1280, 720, 0, [0.0, 0.0], zoom);

        // --- GPU cold zoom-in ---
        clear_stroke_dab_cache();
        let mut mgr_gpu = WorldTileManager::new(TileBudget::desktop(), None);
        mgr_gpu.set_scope(
            ScopeKey::new(100 + zi as u64, "https://run3-bench-gpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None),
            Arc::clone(renderer.index()),
        );

        let baked_before = gpu.stats.gpu_baked_tiles;
        let dabs_before = gpu.stats.gpu_baked_dabs;
        let fb_before = gpu.stats.gpu_fallback_cpu_tiles;
        let rb_before = gpu.stats.gpu_readback_completed;

        let t_gpu_start = Instant::now();
        let mut visual_ms: Option<f64> = None;
        let mut cpu_times = Vec::new();
        let mut synced_times = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let tf = Instant::now();
            gpu.present_interactive_layers(
                &mut mgr_gpu,
                InteractivePresentParams {
                    view: &view,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack,
                    active_layer: 1,
                    previews: &[],
                    live_tile_brush: None,
                    live_blend: None,
                    overlay: None,
                    retain_stale_for_review: false,
                },
                &mut resolve,
            )
            .unwrap();
            let f_cpu_ms = tf.elapsed().as_secs_f64() * 1000.0;
            assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
            let f_sync_ms = tf.elapsed().as_secs_f64() * 1000.0;
            cpu_times.push(f_cpu_ms);
            synced_times.push(f_sync_ms);

            peak_brush_vram_bytes = peak_brush_vram_bytes.max(gpu.gpu_brush_vram_bytes());
            peak_atlas_vram_bytes = peak_atlas_vram_bytes.max(gpu.stats.tile_array_bytes);

            if visual_ms.is_none() && gpu.stats.pending_tiles == 0 && gpu.stats.fallback_tiles == 0 {
                visual_ms = Some(t_gpu_start.elapsed().as_secs_f64() * 1000.0);
            }
            if !gpu.stats.is_refining && gpu.stats.anim_pending_tiles == 0 && !gpu.has_pending_gpu_readbacks() {
                break;
            }
            assert!(Instant::now() < deadline, "GPU {zoom}x cold zoom-in timed out");
        }
        let full_ms = t_gpu_start.elapsed().as_secs_f64() * 1000.0;
        let gpu_visual_ms = visual_ms.unwrap_or(full_ms);

        // Capture Visual QA Screenshot #1 at 85x deep zoom (`1280x720`).
        if (zoom - 85.0).abs() < 1e-3 {
            let px = readback(&gpu);
            save_rgba_png(&screenshot_dir.join("run3-visual-01-deep-zoom-85x-multibristle.png"), 1280, 720, &px);
        }

        let gpu_baked = gpu.stats.gpu_baked_tiles - baked_before;
        let gpu_dabs = gpu.stats.gpu_baked_dabs - dabs_before;
        let gpu_fb = gpu.stats.gpu_fallback_cpu_tiles - fb_before;
        let gpu_rb = gpu.stats.gpu_readback_completed - rb_before;
        let cpu_mgr_bakes = mgr_gpu.stats().static_tiles_baked_total;
        let cpu_dup = cpu_mgr_bakes.saturating_sub(gpu_rb);
        let target_lod = gpu.stats.target_lod;
        let vis_count = gpu.stats.visible_tiles;

        assert!(gpu_baked > 0, "GPU {zoom}x must bake tiles on GPU");
        assert_eq!(gpu_fb, 0, "GPU {zoom}x must have 0 CPU fallbacks");

        // --- Run 2 CPU baseline cold zoom-in ---
        clear_stroke_dab_cache();
        let mut mgr_cpu = WorldTileManager::new(TileBudget::desktop(), None);
        mgr_cpu.set_scope(
            ScopeKey::new(200 + zi as u64, "https://run3-bench-cpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None),
            Arc::clone(renderer.index()),
        );

        let t_cpu_start = Instant::now();
        let mut cpu_frames = 0usize;
        let cpu_deadline = Instant::now() + Duration::from_secs(120);
        loop {
            gpu_cpu
                .present_interactive_layers(
                    &mut mgr_cpu,
                    InteractivePresentParams {
                        view: &view,
                        density: 1.0,
                        elapsed_ms: 0,
                        stack: &stack,
                        active_layer: 1,
                        previews: &[],
                        live_tile_brush: None,
                        live_blend: None,
                        overlay: None,
                        retain_stale_for_review: false,
                    },
                    &mut resolve,
                )
                .unwrap();
            assert!(gpu_cpu.health.wait(&gpu_cpu.rs.device, None), "{:?}", gpu_cpu.health.fault());
            cpu_frames += 1;
            if !gpu_cpu.stats.is_refining && gpu_cpu.stats.anim_pending_tiles == 0 {
                break;
            }
            assert!(Instant::now() < cpu_deadline, "CPU baseline {zoom}x timed out");
            std::thread::sleep(Duration::from_micros(250));
        }
        let cpu_converge_ms = t_cpu_start.elapsed().as_secs_f64() * 1000.0;

        deep_zoom_reports.push(DeepZoomTrackEntry {
            zoom,
            target_lod,
            visible_tiles: vis_count,
            gpu_visual_converge_ms: gpu_visual_ms,
            gpu_full_settle_ms: full_ms,
            gpu_frames: cpu_times.len(),
            gpu_frame_cpu_timing: summarize_ms(cpu_times),
            gpu_frame_synced_timing: summarize_ms(synced_times),
            gpu_baked_tiles: gpu_baked,
            gpu_baked_dabs: gpu_dabs,
            gpu_fallback_cpu_tiles: gpu_fb,
            cpu_duplicate_bakes: cpu_dup,
            cpu_baseline_converge_ms: cpu_converge_ms,
            cpu_baseline_frames: cpu_frames,
            speedup_visual: if gpu_visual_ms > 0.0 { cpu_converge_ms / gpu_visual_ms } else { 0.0 },
            speedup_full: if full_ms > 0.0 { cpu_converge_ms / full_ms } else { 0.0 },
        });
    }

    // =========================================================================
    // Track (b): PERF-09B Giant Live Brush (154px, 300px, 500px) + ensure_lod
    // =========================================================================
    let mut live_reports: Vec<LiveBrushTrackEntry> = Vec::new();
    let live_cases =
        [("Filbert Paint", 154.0_f32), ("Canvas Texture", 300.0_f32), ("Filbert Paint", 500.0_f32), ("Canvas Texture", 500.0_f32), ("Rake 2", 500.0_f32)];

    let cid_live = canvas(2);
    let mut world_live = WorldState::new(cid_live, owner(1), "PERF-09B Live Bench".into()).unwrap();
    let mut bg_b = preset_brush("Soft Round");
    bg_b.size = 420.0;
    bg_b.smoothing.enabled = false;
    let bg_pts = [
        StrokePoint { x: -540.0, y: -120.0, pressure: 1.0, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 0.0 },
        StrokePoint { x: 540.0, y: 120.0, pressure: 1.0, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 16.0 },
    ];
    let _ = apply_op(&mut world_live, 1, Edit::AddStroke { stroke: make_stroke(cid_live, 1, 1, 0, &bg_pts, &bg_b, [0.90, 0.86, 0.80, 1.0], false) });
    let idx_live = Arc::new(WorldSceneIndex::new(&world_live).unwrap());
    let stack_live = LayerStackSpec::from_world(&world_live, 0, None, None);
    let view_live_0_5x = view_at(cid_live, 1280, 720, 0, [0.0, 0.0], 0.5);
    let view_live_1x = view_at(cid_live, 1280, 720, 0, [0.0, 0.0], 1.0);
    let view_live_2x = view_at(cid_live, 1280, 720, 0, [0.0, 0.0], 2.0);
    let lod_1x = photocraft_engine::scene::spatial::select_target_lod(&view_live_1x, 1.0, gpu.budget().max_visible_tiles, None).unwrap();

    // Generate a 120-step smooth ribbon path sweeping across ~15 tiles of the 1280x720 viewport.
    let sweep_pts: Vec<StrokePoint> = (0..120usize)
        .map(|i| {
            let t = i as f64 / 119.0;
            let x = -460.0 + t * 920.0;
            let y = (t * std::f64::consts::TAU * 1.5).sin() * 190.0;
            StrokePoint { x, y, pressure: 0.85, tilt_x: 8.0, tilt_y: -6.0, rotation: 0.0, wheel: 1.0, time: i as f64 * 8.3 }
        })
        .collect();

    for (ci, &(preset_name, size_px)) in live_cases.iter().enumerate() {
        let mut mgr_lg = WorldTileManager::new(TileBudget::desktop(), None);
        let mut mgr_lc = WorldTileManager::new(TileBudget::desktop(), None);
        mgr_lg.set_scope(
            ScopeKey::new(300 + ci as u64, "https://run3-live-g.invalid", owner(1).as_str(), device(1).as_str(), cid_live, None),
            Arc::clone(&idx_live),
        );
        mgr_lc.set_scope(
            ScopeKey::new(300 + ci as u64, "https://run3-live-c.invalid", owner(1).as_str(), device(1).as_str(), cid_live, None),
            Arc::clone(&idx_live),
        );

        // Pre-settle static backdrop at 2x -> 0.5x -> 1x so hysteresis releases 2x (LOD 93 -> 95 -> 94)
        // and the sweep runs cleanly at `LOD 94` (`1.0x`, `24` tiles) while `2x` static backdrop tiles
        // remain cached for the mid-stroke `ensure_lod` crossing (`LOD 94 -> LOD 93`).
        for v in [&view_live_2x, &view_live_0_5x, &view_live_1x] {
            for (g, m) in [(&mut gpu, &mut mgr_lg), (&mut gpu_cpu, &mut mgr_lc)] {
                loop {
                    g.present_interactive_layers(
                        m,
                        InteractivePresentParams {
                            view: v,
                            density: 1.0,
                            elapsed_ms: 0,
                            stack: &stack_live,
                            active_layer: 0,
                            previews: &[],
                            live_tile_brush: None,
                            live_blend: None,
                            overlay: None,
                            retain_stale_for_review: false,
                        },
                        &mut resolve,
                    )
                    .unwrap();
                    assert!(g.health.wait(&g.rs.device, None));
                    let _ = g.drain_gpu_readbacks_for_test(m);
                    if !g.stats.is_refining {
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(250));
                }
            }
        }

        let mut b = if preset_name == "Rake 2" {
            rake2_brush(size_px)
        } else {
            let mut x = preset_brush(preset_name);
            x.size = size_px;
            x
        };
        b.smoothing.enabled = false;
        let col = match ci % 3 {
            0 => [0.85, 0.28, 0.16, 0.78],
            1 => [0.16, 0.56, 0.78, 0.72],
            _ => [0.22, 0.68, 0.34, 0.80],
        };
        let mut stroke = make_stroke(cid_live, 5000 + ci as u128, 1, 0, &sweep_pts[..2], &b, col, false);
        let mut live_g = LiveTileBrush::new(&stroke, lod_1x).unwrap();
        let mut live_c = LiveTileBrush::new(&stroke, lod_1x).unwrap();

        let mut gpu_cpu_ms = Vec::with_capacity(119);
        let mut gpu_sync_ms = Vec::with_capacity(119);
        let mut cpu_ms = Vec::with_capacity(119);

        for step in 2..=sweep_pts.len() {
            stroke.points = sweep_pts[..step].iter().map(|p| [p.x, p.y]).collect();
            live_g.sync_points(&stroke.points, None).unwrap();
            let preview = SharedStroke { stroke: stroke.clone(), device: device(1), visible: true, created_revision: 5, changed_revision: 5, provenance: None };

            let tg = Instant::now();
            gpu.present_interactive_layers(
                &mut mgr_lg,
                InteractivePresentParams {
                    view: &view_live_1x,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack_live,
                    active_layer: 0,
                    previews: std::slice::from_ref(&preview),
                    live_tile_brush: Some(&mut live_g),
                    live_blend: None,
                    overlay: None,
                    retain_stale_for_review: false,
                },
                &mut resolve,
            )
            .unwrap();
            let f_cpu = tg.elapsed().as_secs_f64() * 1000.0;
            assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
            let f_sync = tg.elapsed().as_secs_f64() * 1000.0;
            // Skip step 2 warm-up buffer allocation from steady-state distribution? Keep all steps for full transparency!
            gpu_cpu_ms.push(f_cpu);
            gpu_sync_ms.push(f_sync);
            peak_brush_vram_bytes = peak_brush_vram_bytes.max(gpu.gpu_brush_vram_bytes());

            // CPU baseline live frame.
            live_c.sync_points(&stroke.points, None).unwrap();
            let tc = Instant::now();
            gpu_cpu
                .present_interactive_layers(
                    &mut mgr_lc,
                    InteractivePresentParams {
                        view: &view_live_1x,
                        density: 1.0,
                        elapsed_ms: 0,
                        stack: &stack_live,
                        active_layer: 0,
                        previews: std::slice::from_ref(&preview),
                        live_tile_brush: Some(&mut live_c),
                        live_blend: None,
                        overlay: None,
                        retain_stale_for_review: false,
                    },
                    &mut resolve,
                )
                .unwrap();
            assert!(gpu_cpu.health.wait(&gpu_cpu.rs.device, None), "{:?}", gpu_cpu.health.fault());
            cpu_ms.push(tc.elapsed().as_secs_f64() * 1000.0);
        }

        let active_lod = live_g.lod();
        let vis_active = visible_tiles(&view_live_1x, active_lod, 144).unwrap();
        let tiles_touched = live_g.intersecting_tiles_gpu(&vis_active).unwrap().len();
        assert!(tiles_touched >= 9, "{preset_name} {size_px}px expected >= 9 live tiles touched, got {tiles_touched}");
        for &t in &vis_active {
            assert!(live_g.get_prepared_tile(t).is_none(), "{preset_name} {size_px}px spilled onto CPU prepare_tiles on tile {t:?}!");
        }

        // Mid-stroke `ensure_lod` crossing (`1.0x` LOD 94 -> `2.0x` LOD 93 with all 120 steps committed!).
        let lod_before_crossing = live_g.lod();
        let preview_full =
            SharedStroke { stroke: stroke.clone(), device: device(1), visible: true, created_revision: 5, changed_revision: 5, provenance: None };
        let tel_g = Instant::now();
        gpu.present_interactive_layers(
            &mut mgr_lg,
            InteractivePresentParams {
                view: &view_live_2x,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack_live,
                active_layer: 0,
                previews: std::slice::from_ref(&preview_full),
                live_tile_brush: Some(&mut live_g),
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
        let el_gpu_cpu_ms = tel_g.elapsed().as_secs_f64() * 1000.0;
        assert!(gpu.health.wait(&gpu.rs.device, None));
        let el_gpu_sync_ms = tel_g.elapsed().as_secs_f64() * 1000.0;
        assert_ne!(live_g.lod(), lod_before_crossing, "{preset_name} {size_px}px ensure_lod crossing must genuinely change LOD");

        let tel_c = Instant::now();
        gpu_cpu
            .present_interactive_layers(
                &mut mgr_lc,
                InteractivePresentParams {
                    view: &view_live_2x,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack_live,
                    active_layer: 0,
                    previews: std::slice::from_ref(&preview_full),
                    live_tile_brush: Some(&mut live_c),
                    live_blend: None,
                    overlay: None,
                    retain_stale_for_review: false,
                },
                &mut resolve,
            )
            .unwrap();
        assert!(gpu_cpu.health.wait(&gpu_cpu.rs.device, None));
        let el_cpu_ms = tel_c.elapsed().as_secs_f64() * 1000.0;

        let gpu_cpu_sum = summarize_ms(gpu_cpu_ms);
        let gpu_sync_sum = summarize_ms(gpu_sync_ms);
        let cpu_sum = summarize_ms(cpu_ms);
        let live_speedup = if gpu_sync_sum.p95_ms > 0.0 { cpu_sum.p95_ms / gpu_sync_sum.p95_ms } else { 0.0 };
        let el_speedup = if el_gpu_sync_ms > 0.0 { el_cpu_ms / el_gpu_sync_ms } else { 0.0 };

        live_reports.push(LiveBrushTrackEntry {
            preset: preset_name.to_owned(),
            size_px,
            tiles_touched,
            steps: sweep_pts.len() - 1,
            gpu_cpu_frame_timing: gpu_cpu_sum,
            gpu_synced_frame_timing: gpu_sync_sum,
            cpu_frame_timing: cpu_sum,
            live_speedup_p95: live_speedup,
            ensure_lod_gpu_cpu_ms: el_gpu_cpu_ms,
            ensure_lod_gpu_synced_ms: el_gpu_sync_ms,
            ensure_lod_cpu_ms: el_cpu_ms,
            ensure_lod_speedup: el_speedup,
        });
    }

    // Capture Visual QA Screenshot #2 (`1280x720`): 500px live Filbert Paint + Canvas Texture sweep!
    {
        let mut mgr_vis2 = WorldTileManager::new(TileBudget::desktop(), None);
        mgr_vis2.set_scope(ScopeKey::new(399, "https://run3-vis2.invalid", owner(1).as_str(), device(1).as_str(), cid_live, None), Arc::clone(&idx_live));
        loop {
            gpu.present_interactive_layers(
                &mut mgr_vis2,
                InteractivePresentParams {
                    view: &view_live_1x,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack_live,
                    active_layer: 0,
                    previews: &[],
                    live_tile_brush: None,
                    live_blend: None,
                    overlay: None,
                    retain_stale_for_review: false,
                },
                &mut resolve,
            )
            .unwrap();
            assert!(gpu.health.wait(&gpu.rs.device, None));
            let _ = gpu.drain_gpu_readbacks_for_test(&mut mgr_vis2);
            if !gpu.stats.is_refining {
                break;
            }
        }
        let mut fb500 = preset_brush("Filbert Paint");
        fb500.size = 500.0;
        fb500.smoothing.enabled = false;
        let mut ct500 = preset_brush("Canvas Texture");
        ct500.size = 500.0;
        ct500.smoothing.enabled = false;
        let s_fb = make_stroke(cid_live, 8101, 1, 0, &sweep_pts, &fb500, [0.86, 0.24, 0.16, 0.78], false);
        let sweep_pts_2: Vec<StrokePoint> = sweep_pts.iter().map(|p| StrokePoint { y: -p.y * 0.85, ..*p }).collect();
        let s_ct = make_stroke(cid_live, 8102, 1, 0, &sweep_pts_2, &ct500, [0.14, 0.56, 0.82, 0.68], false);
        let mut l_fb = LiveTileBrush::new(&s_fb, lod_1x).unwrap();
        let mut l_ct = LiveTileBrush::new(&s_ct, lod_1x).unwrap();
        let p_fb = SharedStroke { stroke: s_fb, device: device(1), visible: true, created_revision: 20, changed_revision: 20, provenance: None };
        let p_ct = SharedStroke { stroke: s_ct, device: device(1), visible: true, created_revision: 21, changed_revision: 21, provenance: None };
        gpu.present_interactive_layers_with_ring(
            &mut mgr_vis2,
            InteractivePresentParams {
                view: &view_live_1x,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack_live,
                active_layer: 0,
                previews: &[p_fb, p_ct],
                live_tile_brush: Some(&mut l_fb),
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut [&mut l_ct],
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None));
        let px2 = readback(&gpu);
        save_rgba_png(&screenshot_dir.join("run3-visual-02-perf09b-500px-live-sweep.png"), 1280, 720, &px2);
    }

    // =========================================================================
    // Track (c): 15,000-Stroke Post-Cutoff Undo & Append via GPU-Ingested TRL-CHK
    // =========================================================================
    let view_chk = view_at(cid, 512, 512, 0, [0.0, 0.0], 1.0);
    let mut mgr_chk = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_chk.set_scope(ScopeKey::new(400, "https://run3-chk.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
    loop {
        gpu.present_interactive_layers(
            &mut mgr_chk,
            InteractivePresentParams {
                view: &view_chk,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 1,
                previews: &[],
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None));
        let _ = gpu.drain_gpu_readbacks_for_test(&mut mgr_chk);
        if !gpu.stats.is_refining {
            break;
        }
    }
    let chk_rungs = mgr_chk.checkpoint_stats().resident_rungs;
    assert!(chk_rungs >= 2, "15k hero tile must populate GPU-ingested TRL-CHK rungs, got {chk_rungs}");

    let hits_before_chk = mgr_chk.checkpoint_stats().milestone_hits;
    let mut append_times = Vec::new();
    let mut undo_times = Vec::new();
    let mut appended_ids: Vec<(StrokeId, u128)> = Vec::new();
    let mut fb_small = preset_brush("Filbert Paint");
    fb_small.size = 24.0;
    fb_small.smoothing.enabled = false;
    for k in 0..10usize {
        let pts = [
            StrokePoint { x: -20.0 + k as f64 * 4.0, y: -18.0, pressure: 0.85, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 0.0 },
            StrokePoint { x: 20.0 - k as f64 * 4.0, y: 18.0, pressure: 0.85, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 16.0 },
        ];
        let s = make_stroke(cid, 90_000 + k as u128, 1, 1, &pts, &fb_small, [0.92, 0.25, 0.18, 0.80], false);
        let sid = s.id;
        appended_ids.push((sid, 1));
        let ev = apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
        let delta = renderer.apply_accepted(&ev).unwrap();
        mgr_chk.update_scene(Arc::clone(renderer.index()), &delta);
        let ta = Instant::now();
        gpu.present_interactive_layers(
            &mut mgr_chk,
            InteractivePresentParams {
                view: &view_chk,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 1,
                previews: &[],
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None));
        append_times.push(ta.elapsed().as_secs_f64() * 1000.0);
        let _ = gpu.drain_gpu_readbacks_for_test(&mut mgr_chk);
    }

    for &(sid, author_idx) in appended_ids.iter().rev().take(5).chain(focus_l1_ids.iter().rev().take(5)) {
        let ev = apply_op(&mut world, author_idx, Edit::SetStrokeVisible { stroke: sid, visible: false });
        let delta = renderer.apply_accepted(&ev).unwrap();
        mgr_chk.update_scene(Arc::clone(renderer.index()), &delta);
        let tu = Instant::now();
        gpu.present_interactive_layers(
            &mut mgr_chk,
            InteractivePresentParams {
                view: &view_chk,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 1,
                previews: &[],
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None));
        undo_times.push(tu.elapsed().as_secs_f64() * 1000.0);
        let _ = gpu.drain_gpu_readbacks_for_test(&mut mgr_chk);
    }
    let chk_hits_delta = mgr_chk.checkpoint_stats().milestone_hits.saturating_sub(hits_before_chk);
    assert!(chk_hits_delta > 0, "Track (c) append/undo must hit GPU-ingested TRL-CHK checkpoints");

    // =========================================================================
    // Visual QA Screenshot #3 (`1280x720`): 8-Layer Mixed Blend + Alpha Lock + Dual Grain / Halftone / Confetti
    // =========================================================================
    {
        let cid_m = canvas(3);
        let mut wm = WorldState::new(cid_m, owner(1), "Run3 8-Layer Visual Mural".into()).unwrap();
        let layer_cfg = [
            (0u8, 1.0_f32, LayerBlendMode::Normal, false),
            (1, 0.90, LayerBlendMode::Multiply, false),
            (2, 0.84, LayerBlendMode::Screen, false),
            (3, 0.86, LayerBlendMode::Overlay, false),
            (4, 0.92, LayerBlendMode::HardLight, false),
            (5, 0.80, LayerBlendMode::SoftLight, false),
            (6, 0.78, LayerBlendMode::ColorDodge, false),
            (7, 0.88, LayerBlendMode::Normal, false),
        ];
        for (l, op, bm, la) in layer_cfg {
            update_layer(&mut wm, l, &format!("L{l}"), op, bm, la);
        }
        let mut sid = 1u128;
        // L0: Warm parchment-to-indigo watercolor wash backdrop.
        let mut b_wash = preset_brush("Watercolor Wash");
        b_wash.size = 110.0;
        b_wash.smoothing.enabled = false;
        for i in 0..14usize {
            let y = -320.0 + i as f64 * 50.0;
            let t = i as f32 / 13.0;
            let pts = [
                StrokePoint { x: -610.0, y, pressure: 0.9, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 0.0 },
                StrokePoint { x: 610.0, y, pressure: 0.9, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 16.0 },
            ];
            let _ = apply_op(
                &mut wm,
                1,
                Edit::AddStroke { stroke: make_stroke(cid_m, sid, 1, 0, &pts, &b_wash, [0.95 - t * 0.45, 0.86 - t * 0.30, 0.74 + t * 0.22, 0.82], false) },
            );
            sid += 1;
        }
        // L1 (Multiply): Canvas Texture & Rake diagonals.
        for (pname, pts, col) in [
            ("Canvas Texture", vec![[-540.0, -240.0], [540.0, 220.0]], [0.85, 0.36, 0.22, 0.75]),
            ("Rake", vec![[-520.0, 220.0], [520.0, -220.0]], [0.20, 0.48, 0.78, 0.82]),
        ] {
            let mut b = preset_brush(pname);
            b.size = 90.0;
            b.smoothing.enabled = false;
            let sp: Vec<StrokePoint> = pts
                .iter()
                .enumerate()
                .map(|(i, p)| StrokePoint { x: p[0], y: p[1], pressure: 0.9, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: i as f64 * 16.0 })
                .collect();
            let _ = apply_op(&mut wm, 1, Edit::AddStroke { stroke: make_stroke(cid_m, sid, 1, 1, &sp, &b, col, false) });
            sid += 1;
        }
        // L2 (Screen): Dual Grain glowing arcs.
        let mut b_dg = preset_brush("Dual Grain");
        b_dg.size = 84.0;
        b_dg.smoothing.enabled = false;
        let dg_pts: Vec<StrokePoint> = (0..18)
            .map(|i| {
                let a = i as f64 * 0.35;
                StrokePoint {
                    x: a.cos() * 260.0,
                    y: a.sin() * 190.0,
                    pressure: 0.85,
                    tilt_x: 0.0,
                    tilt_y: 0.0,
                    rotation: 0.0,
                    wheel: 1.0,
                    time: i as f64 * 12.0,
                }
            })
            .collect();
        let _ = apply_op(&mut wm, 1, Edit::AddStroke { stroke: make_stroke(cid_m, sid, 1, 2, &dg_pts, &b_dg, [0.98, 0.76, 0.26, 0.85], false) });
        sid += 1;

        // L3 (Overlay): Halftone Dots graphic sweeps.
        let mut b_ht = preset_brush("Halftone Dots");
        b_ht.size = 96.0;
        b_ht.smoothing.enabled = false;
        let ht_pts = [
            StrokePoint { x: -420.0, y: -140.0, pressure: 0.95, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 0.0 },
            StrokePoint { x: 0.0, y: 180.0, pressure: 0.95, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 16.0 },
            StrokePoint { x: 420.0, y: -140.0, pressure: 0.95, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 32.0 },
        ];
        let _ = apply_op(&mut wm, 1, Edit::AddStroke { stroke: make_stroke(cid_m, sid, 1, 3, &ht_pts, &b_ht, [0.16, 0.22, 0.36, 0.88], false) });
        sid += 1;

        // L4 (HardLight + Alpha Lock!): Bold Filbert Paint central emblem -> Alpha-Lock stripes clipped cleanly inside!
        let mut b_em = preset_brush("Filbert Paint");
        b_em.size = 110.0;
        b_em.smoothing.enabled = false;
        let em_pts: Vec<StrokePoint> = (0..24)
            .map(|i| {
                let t = i as f64 / 23.0;
                let a = t * std::f64::consts::TAU * 1.4;
                let r = 30.0 + t * 185.0;
                StrokePoint { x: a.cos() * r, y: a.sin() * r * 0.78, pressure: 0.9, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: i as f64 * 12.0 }
            })
            .collect();
        let _ = apply_op(&mut wm, 1, Edit::AddStroke { stroke: make_stroke(cid_m, sid, 1, 4, &em_pts, &b_em, [0.88, 0.22, 0.38, 1.0], false) });
        sid += 1;
        update_layer(&mut wm, 4, "L4-AlphaLock", 0.92, LayerBlendMode::HardLight, true);
        let mut b_st = preset_brush("Oil Bristle");
        b_st.size = 28.0;
        b_st.smoothing.enabled = false;
        for k in 0..10usize {
            let y = -200.0 + k as f64 * 44.0;
            let pts = [
                StrokePoint { x: -300.0, y, pressure: 0.9, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 0.0 },
                StrokePoint { x: 300.0, y, pressure: 0.9, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 16.0 },
            ];
            let col = if k % 2 == 0 { [0.12, 0.90, 0.94, 0.92] } else { [0.98, 0.88, 0.18, 0.92] };
            let _ = apply_op(&mut wm, 1, Edit::AddStroke { stroke: make_stroke(cid_m, sid, 1, 4, &pts, &b_st, col, true) });
            sid += 1;
        }

        // L5..L7: Watercolor Wet Edges + Confetti burst!
        let mut b_wc = preset_brush("Watercolor Wet Edges");
        b_wc.size = 76.0;
        b_wc.smoothing.enabled = false;
        let wc_pts = [
            StrokePoint { x: -480.0, y: 80.0, pressure: 0.85, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 0.0 },
            StrokePoint { x: 480.0, y: -80.0, pressure: 0.85, tilt_x: 0.0, tilt_y: 0.0, rotation: 0.0, wheel: 1.0, time: 16.0 },
        ];
        let _ = apply_op(&mut wm, 1, Edit::AddStroke { stroke: make_stroke(cid_m, sid, 1, 5, &wc_pts, &b_wc, [0.18, 0.72, 0.84, 0.76], false) });
        sid += 1;

        let mut b_cf = preset_brush("Confetti");
        b_cf.size = 54.0;
        b_cf.smoothing.enabled = false;
        let cf_pts: Vec<StrokePoint> = (0..16)
            .map(|i| {
                let t = i as f64 / 15.0;
                StrokePoint {
                    x: -520.0 + t * 1040.0,
                    y: (t * 8.0).sin() * 230.0,
                    pressure: 0.95,
                    tilt_x: 0.0,
                    tilt_y: 0.0,
                    rotation: 0.0,
                    wheel: 1.0,
                    time: i as f64 * 10.0,
                }
            })
            .collect();
        let _ = apply_op(&mut wm, 1, Edit::AddStroke { stroke: make_stroke(cid_m, sid, 1, 7, &cf_pts, &b_cf, [0.96, 0.42, 0.16, 0.95], false) });

        let idx_m = Arc::new(WorldSceneIndex::new(&wm).unwrap());
        let stack_m = LayerStackSpec::from_world(&wm, 0, None, None);
        let view_m = view_at(cid_m, 1280, 720, 0, [0.0, 0.0], 1.0);
        let mut mgr_m = WorldTileManager::new(TileBudget::desktop(), None);
        mgr_m.set_scope(ScopeKey::new(500, "https://run3-vis3.invalid", owner(1).as_str(), device(1).as_str(), cid_m, None), Arc::clone(&idx_m));
        loop {
            gpu.present_interactive_layers(
                &mut mgr_m,
                InteractivePresentParams {
                    view: &view_m,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack_m,
                    active_layer: 4,
                    previews: &[],
                    live_tile_brush: None,
                    live_blend: None,
                    overlay: None,
                    retain_stale_for_review: false,
                },
                &mut resolve,
            )
            .unwrap();
            assert!(gpu.health.wait(&gpu.rs.device, None));
            let _ = gpu.drain_gpu_readbacks_for_test(&mut mgr_m);
            if !gpu.stats.is_refining {
                break;
            }
        }
        let px3 = readback(&gpu);
        save_rgba_png(&screenshot_dir.join("run3-visual-03-8layer-blend-mural.png"), 1280, 720, &px3);
    }

    // Final purge & leak verification.
    mgr_chk.purge_scope();
    gpu.purge_slots();
    clear_stroke_dab_cache();
    assert_eq!(gpu.atlas.resident_count(), 0);
    assert_eq!(gpu.gpu_brush_vram_bytes(), 0);
    assert_eq!(mgr_chk.checkpoint_stats().used_bytes, 0);
    assert_eq!(stroke_dab_cache_stats().used_bytes, 0);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    assert!(peak_atlas_vram_bytes <= desktop_atlas_cap, "peak atlas VRAM exceeded desktop cap");

    let peak_rss_mib = rss.peak().unwrap_or(0) as f64 / (1024.0 * 1024.0);
    let report = serde_json::json!({
        "suite": "run3_15k_deep_zoom_perf09b_release_acceptance",
        "profile": "release",
        "adapter": format!("{} ({:?}, {:?})", adapter.name, adapter.device_type, adapter.backend),
        "fixture": {
            "total_strokes": 15_000,
            "focus_multibristle_strokes": 160,
            "layers": LAYER_COUNT,
            "build_ms": build_ms,
        },
        "track_a_trl09b_deep_zoom_cold_50x_85x_120x": deep_zoom_reports,
        "track_b_perf09b_giant_live_brush_154_300_500px": live_reports,
        "track_c_15k_trl_chk_undo_append": {
            "resident_rungs_after_cold": chk_rungs,
            "milestone_hits": chk_hits_delta,
            "append_10_ms": summarize_ms(append_times),
            "undo_10_ms": summarize_ms(undo_times),
        },
        "resources": {
            "peak_rss_mib": peak_rss_mib,
            "peak_gpu_brush_vram_mib": peak_brush_vram_bytes as f64 / (1024.0 * 1024.0),
            "peak_atlas_vram_mib": peak_atlas_vram_bytes as f64 / (1024.0 * 1024.0),
            "desktop_atlas_cap_mib": desktop_atlas_cap as f64 / (1024.0 * 1024.0),
            "resident_tiles_after_purge": gpu.atlas.resident_count(),
            "gpu_brush_vram_after_purge": gpu.gpu_brush_vram_bytes(),
            "device_healthy": gpu.health.is_ok(),
        },
        "visual_qa_screenshots": [
            screenshot_dir.join("run3-visual-01-deep-zoom-85x-multibristle.png"),
            screenshot_dir.join("run3-visual-02-perf09b-500px-live-sweep.png"),
            screenshot_dir.join("run3-visual-03-8layer-blend-mural.png"),
        ],
    });

    let out_path = std::env::var("KOMAPHONE_RUN3_BENCH_JSON")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../log/k7/run3-gpu-brush/run3-15k-release-bench.json"));
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let json = serde_json::to_string_pretty(&report).unwrap();
    std::fs::write(&out_path, &json).unwrap();
    eprintln!("=== RUN 3 BENCH REPORT WRITTEN TO {} ===\n{}", out_path.display(), json);
}
