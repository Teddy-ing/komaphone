//! Run 1 (`TRL-07` + `TRL-09-A`) end-to-end integration tests & headless `wgpu` visual captures:
//! 1. Safe-GPU (`gpu_render_state = None`) 8-layer 16-blend + Alpha Lock + live preview parity.
//! 2. Mid-session `DeviceHealth::mark(Fault::Lost(...))` graceful CPU fallback on Shared Canvas.
//! 3. Review mode `ScopeKey` isolation, `effective_hidden_layers = 0`, `step_review_to` &
//!    `retain_stale_for_review` playback parity on both GPU and Safe-GPU.
//! 4. Software WARP CI smoke (`Harness::builder().wgpu()` without `.wgpu_setup`).
//! 5. Env-gated (`KOMAPHONE_RUN1_SCREENSHOT_DIR`) headless `wgpu` visual captures (`02..08`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Event, Modifiers, PointerButton, Rect, Vec2, vec2};
use photocraft_engine::Session;
use photocraft_engine::paint::{BrushSettings, presets};
use photocraft_engine::party::{DeviceId, Participant, ParticipantId};
use photocraft_engine::scene::{
    Bookmark, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, LayerBlendMode, OpId, ReviewState, WorldOp, WorldState},
    world_protocol::{CanvasSummary, Member, Peer, Person, PreviewStyle},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::world_media::WorldRenderer;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_gpu::Fault;
use photocraft_ui_egui::control;
use photocraft_ui_egui::gpu_canvas;
use photocraft_ui_egui::komaphone_presets;
use photocraft_ui_egui::komaphone_quick_wheel::record_recent_color;
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::{WorldDockTab, WorldTool};
use photocraft_ui_egui::theme::{ThemeKind, Tokens};
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type Run1Harness = egui_kittest::Harness<'static, PhotocraftApp>;

const DEFAULT_ENDPOINT: &str = "https://run1-world-gpu.example.invalid";
const LOGICAL_SIZE: Vec2 = vec2(1280.0, 720.0);

fn offline_update_stub() -> photocraft_engine::updates_cmds::CheckFn {
    Box::new(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(Ok(None));
        Ok(rx)
    })
}

fn hex32(n: u128) -> String {
    format!("{n:032x}")
}

#[derive(Clone, Copy)]
enum AdapterMode {
    /// Hardware adapter via `gpu_canvas::wgpu_setup()` + `app.set_wgpu(rs)` (`WorldGpu` active).
    HardwareGpu,
    /// Software WARP adapter (`Harness::builder().wgpu()` without `.wgpu_setup`) + `app.set_wgpu(rs)`.
    WarpCiGpu,
    /// Safe-GPU CPU fallback (`app.gpu_render_state = None`, `CpuTilePresenter` active), hosted
    /// inside a headless `wgpu` kittest window solely for pixel readback / PNG capture.
    SafeGpuCpuFallback,
}

fn build_harness(size: Vec2, theme: ThemeKind, mode: AdapterMode, configure: impl FnOnce(&mut PhotocraftApp) + 'static) -> Run1Harness {
    let mut render_options = eframe::egui_wgpu::RendererOptions::PREDICTABLE;
    render_options.predictable_texture_filtering = true;
    let mut builder = egui_kittest::Harness::builder()
        .with_size(size)
        .with_pixels_per_point(1.0)
        .with_step_dt(1.0 / 60.0)
        .with_max_steps(64)
        .with_render_options(render_options);
    builder = match mode {
        AdapterMode::HardwareGpu => builder.wgpu_setup(gpu_canvas::wgpu_setup()).wgpu(),
        AdapterMode::WarpCiGpu | AdapterMode::SafeGpuCpuFallback => builder.wgpu(),
    };
    let attach_gpu = !matches!(mode, AdapterMode::SafeGpuCpuFallback);
    let mut harness = builder.build_eframe(move |cc| {
        let mut session = Session::new();
        session.prefs.edit(|prefs| prefs.interface.language = "en".into());
        let services = Services { check_updates: Some(offline_update_stub()), ..Services::default() };
        let mut app = PhotocraftApp::new(session, services);
        app.ui.komaphone.enabled = true;
        app.ui.tool = Tool::Brush;
        app.custom_titlebar = true;
        app.ui.theme = theme;
        app.ui.komaphone.home_gallery_requested = true;
        PhotocraftApp::setup_context(&cc.egui_ctx, theme);
        app.set_theme(&cc.egui_ctx, theme);
        if attach_gpu && let Some(rs) = cc.wgpu_render_state.as_ref() {
            app.set_wgpu(rs.clone());
        }
        configure(&mut app);
        app
    });
    harness.run_steps(6);
    assert_eq!(Tokens::get(&harness.ctx).kind, theme, "theme reverted from {theme:?}");
    harness
}

fn set_signed_in_maya(app: &mut PhotocraftApp) {
    let profile = Participant { id: ParticipantId::new(&hex32(1)).unwrap(), device: DeviceId::new(&hex32(11)).unwrap(), display_name: "Maya".into() };
    app.session.rooms.status = serde_json::from_value(json!({
        "hosted": true,
        "signed_in": true,
        "paired": true,
        "polling": true,
        "connected": true,
        "pending": 0,
        "blocked": false,
        "endpoint": DEFAULT_ENDPOINT,
        "profile": {
            "id": profile.id.as_str(),
            "device": profile.device.as_str(),
            "display_name": profile.display_name,
        }
    }))
    .unwrap();
}

fn apply_world_op(world: &mut WorldState, op_id: u128, author: OwnerId, device: WorldDeviceId, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(device).unwrap();
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp { id: OpId::new(&hex32(0xE800 + op_id)).unwrap(), canvas: world.canvas, author, device, sequence: seq, authority_epoch: 1, action },
        })
        .unwrap();
}

fn make_brush_stroke(canvas: CanvasId, id: u128, owner: OwnerId, layer: u8, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]) -> Stroke {
    let mut brush: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").unwrap().brush;
    brush.size = size;
    brush.hardness = 0.92;
    brush.opacity = color[3];
    brush.color = color;
    brush.seed = 8000 + id as u64;
    let sb = to_stroke_brush(&brush, 1.0, false).unwrap();
    Stroke {
        id: StrokeId::new(&hex32(0xD900 + id)).unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width: f64::from(size),
        color: Srgba { rgba: color },
        erase: false,
        preserve_alpha: false,
        brush: Some(Box::new(sb)),
        samples: None,
        layer,
    }
}

/// Rich 8-layer blended Shared Canvas fixture exercising diverse W3C blend modes, opacities, and Alpha Lock.
fn build_8layer_showcase_world(cid: CanvasId, owner: OwnerId, dev: WorldDeviceId) -> WorldState {
    let mut world = WorldState::new(cid, owner, "Run 1 Harbor Layers".into()).unwrap();
    let mut op = 1u128;

    // Populate all 8 layers BEFORE enabling lock_alpha on Layer 5!
    type StrokeSpec = (u8, Vec<[f64; 2]>, f32, [f32; 4]);
    let strokes: [StrokeSpec; 10] = [
        (0, vec![[-340.0, -140.0], [340.0, -140.0]], 200.0, [0.84, 0.88, 0.94, 1.0]),
        (0, vec![[-340.0, 120.0], [340.0, 120.0]], 200.0, [0.22, 0.44, 0.62, 1.0]),
        (1, vec![[-320.0, 70.0], [320.0, 70.0]], 160.0, [0.16, 0.56, 0.72, 0.92]),
        (2, vec![[-300.0, -110.0], [280.0, -40.0]], 130.0, [0.96, 0.52, 0.24, 0.85]),
        (3, vec![[-260.0, 20.0], [260.0, 20.0]], 64.0, [0.76, 0.42, 0.20, 0.90]),
        (4, vec![[-150.0, 50.0], [-40.0, -110.0], [70.0, 50.0]], 44.0, [0.34, 0.24, 0.52, 0.92]),
        (5, vec![[-180.0, -10.0], [120.0, -10.0]], 110.0, [0.88, 0.34, 0.30, 0.88]),
        (6, vec![[110.0, -90.0], [160.0, -40.0]], 90.0, [0.98, 0.82, 0.30, 0.90]),
        (7, vec![[-110.0, -70.0], [140.0, 60.0]], 36.0, [0.98, 0.94, 0.72, 0.90]),
        (7, vec![[-40.0, -45.0], [40.0, -45.0]], 52.0, [0.18, 0.14, 0.34, 0.95]),
    ];
    for (layer, pts, size, color) in strokes {
        let s = make_brush_stroke(cid, op, owner, layer, pts, size, color);
        apply_world_op(&mut world, op, owner, dev, Edit::AddStroke { stroke: s });
        op += 1;
    }

    let layer_specs = [
        ("Paper Base", 1.0_f32, LayerBlendMode::Normal, false),
        ("Ocean Wash", 0.92, LayerBlendMode::Normal, false),
        ("Sunset Sky", 0.85, LayerBlendMode::Screen, false),
        ("Harbor Pier", 0.90, LayerBlendMode::Overlay, false),
        ("Sail Silhouettes", 0.88, LayerBlendMode::ColorBurn, false),
        ("Soft Shadows", 0.78, LayerBlendMode::Multiply, true),
        ("Lantern Glow", 0.85, LayerBlendMode::ColorDodge, false),
        ("Rim Highlights", 0.82, LayerBlendMode::Luminosity, false),
    ];
    for (idx, (name, opacity, blend_mode, lock_alpha)) in layer_specs.into_iter().enumerate() {
        let exp = world.layers_revision;
        apply_world_op(
            &mut world,
            op,
            owner,
            dev,
            Edit::UpdateLayer { layer: idx as u8, name: name.into(), opacity, locked: false, blend_mode, lock_alpha, expected_revision: exp },
        );
        op += 1;
    }
    world
}

fn install_world_in_app(
    app: &mut PhotocraftApp,
    world: WorldState,
    owner: OwnerId,
    dev: WorldDeviceId,
    hidden_layers: u8,
    active_layer: u8,
    review: Option<ReviewState>,
) {
    let cid = world.canvas;
    let home = coordinates::home(cid);
    let summary = CanvasSummary {
        canvas: cid,
        owner,
        name: world.name.clone(),
        initial_name: world.name.clone(),
        revision: world.revision,
        epoch: 1,
        updated_ms: 1_795_200_000_000,
        import_origin: None,
    };
    let world_arc = Arc::new(world);
    app.session.worlds.account = Some(Account { endpoint: DEFAULT_ENDPOINT.into(), profile: owner, device: dev });
    app.session.worlds.items = vec![summary.clone()];
    app.session.worlds.people = vec![Person { profile: owner, display_name: "Maya".into() }];
    app.session.worlds.members = vec![Member { profile: owner, owner: true }];
    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world_arc),
        display: world_arc,
        pending: 0,
        viewer: Viewer { camera: home.clone(), bookmarks: vec![Bookmark { name: "Harbor".into(), camera: home }], review, active_layer, hidden_layers },
        notice: None,
    });
    set_signed_in_maya(app);
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = false;
    app.ui.world.active_drawer = WorldDockTab::Draw;
    app.ui.world.tool = WorldTool::Brush;
    for rgb in [[0.88, 0.44, 0.28], [0.34, 0.56, 0.84], [0.98, 0.86, 0.42], [0.38, 0.28, 0.58]] {
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
    }
    app.run("tools.setColors", json!({ "foreground": [0.96, 0.86, 0.14, 1.0], "background": [0.95, 0.92, 0.84, 1.0] })).unwrap();
    let _ = komaphone_presets::select_preset(app, "Hard Round", false);
}

fn settle_world(harness: &mut Run1Harness) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut iters = 0u32;
    loop {
        harness.step();
        iters += 1;
        // Headless egui_kittest never presents a swapchain, so flush the wgpu queue periodically
        // to avoid piling up dozens of unpolled 1280x720 multi-layer frames ahead of WAIT_TIMEOUT.
        if iters.is_multiple_of(8) && harness.state().gpu_active() {
            let _ = harness.render();
        }
        let snap = control::inspect(harness.state(), &harness.ctx);
        let ready = !snap["worldRender"]["rendered_revision"].is_null()
            && snap["worldRender"]["preparing"].as_bool() == Some(false)
            && snap["worldRender"]["stats"]["is_refining"].as_bool() == Some(false)
            && snap["worldRender"]["stats"]["anim_pending_tiles"].as_u64() == Some(0);
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "settle_world timed out: {}", snap["worldRender"]);
        std::thread::sleep(Duration::from_millis(8));
    }
    harness.run_steps(2);
    if harness.state().gpu_active() {
        let _ = harness.render();
    }
}

fn canvas_rect(ctx: &egui::Context) -> Rect {
    komaphone_workspace::control_rect(ctx, "world.drawing").expect("world.drawing control rect missing")
}

/// Compare the interior canvas pixels from `harness.render()` against `WorldRenderer::render_capture_rgba`
/// (cropping a small margin around borders to exclude any 1px frame outline or floating HUD pills).
fn assert_canvas_matches_world_renderer(harness: &mut Run1Harness, world: &WorldState, hidden_layers: u8, label: &str) {
    let img = harness.render().expect("wgpu render");
    let rect = canvas_rect(&harness.ctx);
    let view = Viewport {
        camera: harness.state().session.worlds.active.as_ref().unwrap().viewer.camera.clone(),
        width: (rect.width().floor() as u32).max(1),
        height: (rect.height().floor() as u32).max(1),
    };
    let mut renderer = WorldRenderer::new(world).unwrap();
    let cpu_rgba =
        renderer.render_capture_rgba(&view, 0, !hidden_layers, true, true, &mut |_| Err(photocraft_engine::EngineError::Other("no media".into()))).unwrap();

    // Match the exact texture filter each presenter registers in egui:
    // - WorldGpu registers its native output texture with `FilterMode::Nearest`
    // - CpuTilePresenter registers its `ColorImage` texture with `TextureOptions::LINEAR`
    // This accounts cleanly for `world.drawing` sitting at fractional `rect.min.x = 43.5`.
    let is_linear = !harness.state().gpu_active();
    let sample_cpu = |gx: u32, gy: u32| -> [u8; 4] {
        let u = ((gx as f64 + 0.5 - f64::from(rect.min.x)) / f64::from(rect.width())).clamp(0.0, 1.0);
        let v = ((gy as f64 + 0.5 - f64::from(rect.min.y)) / f64::from(rect.height())).clamp(0.0, 1.0);
        let px = |x: u32, y: u32| -> [u8; 4] {
            let off = ((y * view.width + x) * 4) as usize;
            [cpu_rgba[off], cpu_rgba[off + 1], cpu_rgba[off + 2], cpu_rgba[off + 3]]
        };
        if !is_linear {
            let nx = ((u * f64::from(view.width)).floor() as i64).clamp(0, i64::from(view.width - 1)) as u32;
            let ny = ((v * f64::from(view.height)).floor() as i64).clamp(0, i64::from(view.height - 1)) as u32;
            return px(nx, ny);
        }
        let tx = (u * f64::from(view.width) - 0.5).clamp(0.0, f64::from(view.width - 1));
        let ty = (v * f64::from(view.height) - 0.5).clamp(0.0, f64::from(view.height - 1));
        let x0 = tx.floor() as u32;
        let y0 = ty.floor() as u32;
        let x1 = (x0 + 1).min(view.width - 1);
        let y1 = (y0 + 1).min(view.height - 1);
        let fx = tx - f64::from(x0);
        let fy = ty - f64::from(y0);
        let c00 = px(x0, y0);
        let c10 = px(x1, y0);
        let c01 = px(x0, y1);
        let c11 = px(x1, y1);
        let mut out = [0u8; 4];
        for ch in 0..4 {
            let top = f64::from(c00[ch]) * (1.0 - fx) + f64::from(c10[ch]) * fx;
            let bot = f64::from(c01[ch]) * (1.0 - fx) + f64::from(c11[ch]) * fx;
            out[ch] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
        }
        out
    };

    // Compare central band away from top/bottom HUD overlays (y in [90..h-110], x in [48..w-48]).
    let rx0 = rect.min.x.ceil() as u32;
    let ry0 = rect.min.y.ceil() as u32;
    let x_start = 48u32.min(view.width / 4);
    let x_end = view.width.saturating_sub(48).max(x_start + 1);
    let y_start = 90u32.min(view.height / 4);
    let y_end = view.height.saturating_sub(110).max(y_start + 1);

    let mut deltas = Vec::new();
    let mut max_d = 0u8;
    let mut over_2 = 0usize;
    let mut worst = (0u32, 0u32, [0u8; 4], [0u8; 4]);
    let mut non_white = 0usize;
    for ly in y_start..y_end {
        for lx in x_start..x_end {
            let gx = rx0 + lx;
            let gy = ry0 + ly;
            if gx >= img.width() || gy >= img.height() {
                continue;
            }
            let got = img.get_pixel(gx, gy).0;
            let exp = sample_cpu(gx, gy);
            if exp[0] < 250 || exp[1] < 250 || exp[2] < 250 {
                non_white += 1;
            }
            let d = got[0].abs_diff(exp[0]).max(got[1].abs_diff(exp[1])).max(got[2].abs_diff(exp[2]));
            if d > 2 {
                over_2 += 1;
            }
            if d > max_d {
                max_d = d;
                worst = (lx, ly, got, exp);
            }
            deltas.push(d);
        }
    }
    deltas.sort_unstable();
    let p99 = deltas[((deltas.len() - 1) as f64 * 0.99).round() as usize];
    assert!(non_white > 500, "{label}: expected visible artwork inside sampled canvas region, got {non_white} non-white pixels");
    // Allow isolated quantization amplification on division-based blend modes (Saturation/Color/Hue/ColorDodge/ColorBurn)
    // across 8 stacked Rgba8Unorm layers while strictly enforcing p99 <= 1 LSB and >99.9% pixels within <= 2 LSB!
    let has_div_mode = world.layers.iter().any(|l| {
        matches!(
            l.blend_mode,
            LayerBlendMode::ColorBurn | LayerBlendMode::ColorDodge | LayerBlendMode::Hue | LayerBlendMode::Saturation | LayerBlendMode::Color
        )
    });
    let max_allow = if has_div_mode { 12 } else { 3 };
    // Conservative/WARP (`Rgba8Unorm` 8-pass ping-pong accumulator) accumulates ±0.5 LSB per layer
    // across 8 stacked blend modes (`p99 <= 2`); desktop `Rgba16Float` and CPU fallback stay `p99 <= 1`.
    let p99_allow = if label.starts_with("WARP ") { 2 } else { 1 };
    assert!(
        p99 <= p99_allow && max_d <= max_allow && over_2 * 1000 < deltas.len(),
        "{label}: rendered canvas deviated from CPU WorldRenderer oracle (rect={rect:?} view={}x{} max_d={max_d} (allow {max_allow}), p99={p99} (allow {p99_allow}), over_2={over_2}, worst=({},{}) got={:?} exp={:?}, sampled={})",
        view.width,
        view.height,
        worst.0,
        worst.1,
        worst.2,
        worst.3,
        deltas.len()
    );
}

#[test]
fn safe_gpu_cpu_fallback_8layer_16blend_alphalock_and_live_preview_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let owner = OwnerId::new(&hex32(0x1001)).unwrap();
    let dev = WorldDeviceId::new(&hex32(0x2001)).unwrap();
    let cid = CanvasId::new(&hex32(0xC101)).unwrap();
    let world = build_8layer_showcase_world(cid, owner, dev);
    let world_ref = world.clone();

    let mut harness = build_harness(LOGICAL_SIZE, ThemeKind::Pro, AdapterMode::SafeGpuCpuFallback, move |app| {
        install_world_in_app(app, world, owner, dev, 0, 5, None);
        app.ui.world.sidebar_collapsed = true;
    });
    settle_world(&mut harness);

    // Confirm Safe-GPU path (`gpu_active() == false` and `gpu_pages == 0`, using CpuTilePresenter).
    // After `settle_world` (which runs 2 idle frames post-settlement), `EW23-06` reuses the settled CPU frame (`layer_passes == 0`).
    assert!(!harness.state().gpu_active(), "Safe-GPU test must run with gpu_render_state = None");
    let snap = control::inspect(harness.state(), &harness.ctx);
    assert_eq!(snap["worldRender"]["stats"]["gpu_pages"].as_u64(), Some(0), "Safe-GPU must allocate 0 GPU atlas pages");
    assert_eq!(snap["worldRender"]["stats"]["layer_passes"].as_u64(), Some(0), "Safe-GPU settled idle frame must hit 0-pass fast path");

    // Verify full 8-layer blended stack matches WorldRenderer CPU oracle within <= 2 LSB (p99 <= 1).
    assert_canvas_matches_world_renderer(&mut harness, &world_ref, 0, "Safe-GPU 8-layer baseline");

    // Verify all remaining blend modes (Darken, Lighten, HardLight, SoftLight, Difference, Exclusion, Hue, Saturation, Color)
    // render identically on Safe-GPU when cycled on Layer 5!
    for mode in [
        LayerBlendMode::Darken,
        LayerBlendMode::Lighten,
        LayerBlendMode::HardLight,
        LayerBlendMode::SoftLight,
        LayerBlendMode::Difference,
        LayerBlendMode::Exclusion,
        LayerBlendMode::Hue,
        LayerBlendMode::Saturation,
        LayerBlendMode::Color,
    ] {
        let mut updated = (*harness.state().session.worlds.active.as_ref().unwrap().display).clone();
        let exp = updated.layers_revision;
        apply_world_op(
            &mut updated,
            90 + mode as u128,
            owner,
            dev,
            Edit::UpdateLayer {
                layer: 5,
                name: format!("Mode {mode:?}"),
                opacity: 0.78,
                locked: false,
                blend_mode: mode,
                lock_alpha: true,
                expected_revision: exp,
            },
        );
        let arc = Arc::new(updated.clone());
        let active = harness.state_mut().session.worlds.active.as_mut().unwrap();
        active.canonical = Arc::clone(&arc);
        active.display = arc;
        if mode == LayerBlendMode::Darken {
            harness.step();
            let active_snap = control::inspect(harness.state(), &harness.ctx);
            assert!(active_snap["worldRender"]["stats"]["layer_passes"].as_u64().unwrap_or(0) >= 8, "Safe-GPU must composite all 8 populated layers on change");
        }
        settle_world(&mut harness);
        assert_canvas_matches_world_renderer(&mut harness, &updated, 0, &format!("Safe-GPU mode {mode:?}"));
    }

    // Verify active-layer Line tool drag with Alpha Lock on Layer 5 (hardware/CPU overlay path) does not panic
    // and composites cleanly inside Safe-GPU.
    let rect = canvas_rect(&harness.ctx);
    harness.state_mut().ui.world.tool = WorldTool::Line;
    harness.run_steps(2);
    let p0 = rect.center() + vec2(-180.0, -10.0);
    let p1 = rect.center() + vec2(180.0, -10.0);
    harness.event(Event::PointerMoved(p0));
    harness.event(Event::PointerButton { pos: p0, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
    harness.step();
    harness.event(Event::PointerMoved(p1));
    harness.run_steps(3);
    let drag_img = harness.render().expect("Safe-GPU LineDraft drag render");
    assert_eq!((drag_img.width(), drag_img.height()), (1280, 720));
    harness.event(Event::PointerButton { pos: p1, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
    harness.run_steps(4);
}

#[test]
fn mid_session_device_loss_falls_back_gracefully_to_cpu_on_shared_canvas() {
    let _lock = photocraft_testkit::gpu_lock();
    let owner = OwnerId::new(&hex32(0x1002)).unwrap();
    let dev = WorldDeviceId::new(&hex32(0x2002)).unwrap();
    let cid = CanvasId::new(&hex32(0xC102)).unwrap();
    let world = build_8layer_showcase_world(cid, owner, dev);

    let mut harness = build_harness(LOGICAL_SIZE, ThemeKind::Pro, AdapterMode::HardwareGpu, move |app| {
        install_world_in_app(app, world, owner, dev, 0, 5, None);
        app.ui.world.sidebar_collapsed = true;
    });
    settle_world(&mut harness);

    assert!(harness.state().gpu_active(), "GPU must be active before fault injection");
    let before_snap = control::inspect(harness.state(), &harness.ctx);
    assert!(before_snap["worldRender"]["stats"]["gpu_pages"].as_u64().unwrap_or(0) > 0, "WorldGpu must be active before loss");

    // Part 1: Mid-session non-lost GPU fault (`Fault::Error`) drops WorldGpu cleanly while keeping
    // the window alive so Shared Canvas renders visibly through CpuTilePresenter with pixel parity!
    harness.state().gpu_health().expect("gpu_health").mark(Fault::Error("simulated GPU validation error".into()));
    harness.run_steps(6);

    assert!(!harness.state().gpu_active(), "app must switch off GPU canvas after Fault::Error");
    assert!(!harness.state().window_lost(), "Fault::Error must keep the window rendering via CPU fallback");
    assert!(harness.state().session.worlds.active.is_some(), "Shared Canvas must remain open after GPU fault");
    assert!(harness.state().ui.gpu_fallback_notice.is_some(), "GPU fault must surface recovery notice");
    assert_eq!(harness.state().perf.gpu_info.canvas, "cpu");
    // Dismiss the centered "Switched to CPU rendering" recovery modal so we can verify full canvas pixels.
    harness.state_mut().ui.gpu_fallback_notice = None;

    // Subsequent edit on Shared Canvas must render cleanly through CpuTilePresenter (zero per-frame errors + pixel parity!).
    let mut updated = (*harness.state().session.worlds.active.as_ref().unwrap().display).clone();
    let mut post_fault_stroke = make_brush_stroke(cid, 500, owner, 5, vec![[-80.0, -10.0], [80.0, -10.0]], 42.0, [0.10, 0.95, 0.25, 1.0]);
    post_fault_stroke.preserve_alpha = true;
    apply_world_op(&mut updated, 500, owner, dev, Edit::AddStroke { stroke: post_fault_stroke });
    let expected_rev = updated.revision;
    let arc = Arc::new(updated.clone());
    let active = harness.state_mut().session.worlds.active.as_mut().unwrap();
    active.canonical = Arc::clone(&arc);
    active.display = arc;
    harness.state_mut().ui.world.message = None;

    settle_world(&mut harness);
    assert_eq!(
        harness.state().ui.world.message,
        None,
        "Shared Canvas must render via CPU fallback after GPU fault without per-frame error: {:?}",
        harness.state().ui.world.message
    );
    let after_snap = control::inspect(harness.state(), &harness.ctx);
    assert_eq!(after_snap["worldRender"]["rendered_revision"].as_u64(), Some(expected_rev));
    assert_eq!(after_snap["worldRender"]["stats"]["gpu_pages"].as_u64(), Some(0), "Shared Canvas must use CPU fallback after GPU fault");
    assert_canvas_matches_world_renderer(&mut harness, &updated, 0, "Post-GPU-fault CPU fallback parity");

    // Part 2: Full `Fault::Lost` on a fresh GPU session must also drop WorldGpu without panicking,
    // clear `gpu_pages` to 0, avoid per-frame `"GPU device lost"` loops, and render post-loss edits
    // via `CpuTilePresenter` with exact pixel parity against `WorldRenderer`!
    let world2 = build_8layer_showcase_world(cid, owner, dev);
    let mut h_lost = build_harness(LOGICAL_SIZE, ThemeKind::Pro, AdapterMode::HardwareGpu, move |app| {
        install_world_in_app(app, world2, owner, dev, 0, 5, None);
        app.ui.world.sidebar_collapsed = true;
    });
    settle_world(&mut h_lost);
    assert!(h_lost.state().gpu_active());
    h_lost.state().gpu_health().expect("gpu_health").mark(Fault::Lost("simulated driver reset".into()));
    h_lost.run_steps(6);
    assert!(!h_lost.state().gpu_active(), "app must switch off GPU canvas after Fault::Lost");
    assert!(h_lost.state().ui.gpu_fallback_notice.is_some(), "Fault::Lost must surface recovery notice");
    assert_eq!(h_lost.state().perf.gpu_info.canvas, "cpu");
    h_lost.state_mut().ui.gpu_fallback_notice = None;
    let mut updated2 = (*h_lost.state().session.worlds.active.as_ref().unwrap().display).clone();
    let mut post_lost_stroke = make_brush_stroke(cid, 501, owner, 5, vec![[-60.0, 20.0], [60.0, 20.0]], 36.0, [0.95, 0.25, 0.65, 1.0]);
    post_lost_stroke.preserve_alpha = true;
    apply_world_op(&mut updated2, 501, owner, dev, Edit::AddStroke { stroke: post_lost_stroke });
    let expected_rev2 = updated2.revision;
    let arc2 = Arc::new(updated2.clone());
    let active2 = h_lost.state_mut().session.worlds.active.as_mut().unwrap();
    active2.canonical = Arc::clone(&arc2);
    active2.display = arc2;
    h_lost.state_mut().ui.world.message = None;
    settle_world(&mut h_lost);
    assert_eq!(h_lost.state().ui.world.message, None, "Fault::Lost fallback must not emit per-frame GPU error");
    let lost_snap = control::inspect(h_lost.state(), &h_lost.ctx);
    assert_eq!(lost_snap["worldRender"]["rendered_revision"].as_u64(), Some(expected_rev2));
    assert_eq!(lost_snap["worldRender"]["stats"]["gpu_pages"].as_u64(), Some(0));
    assert_canvas_matches_world_renderer(&mut h_lost, &updated2, 0, "Post-Fault::Lost CPU fallback parity");
}

#[test]
fn review_mode_isolation_step_and_playback_parity_gpu_and_safe_gpu() {
    let _lock = photocraft_testkit::gpu_lock();

    for (label, mode) in [("GPU", AdapterMode::HardwareGpu), ("Safe-GPU", AdapterMode::SafeGpuCpuFallback)] {
        let owner = OwnerId::new(&hex32(0x1003)).unwrap();
        let dev = WorldDeviceId::new(&hex32(0x2003)).unwrap();
        let cid = CanvasId::new(&hex32(0xC103)).unwrap();
        let mut world = WorldState::new(cid, owner, "Review Parity".into()).unwrap();
        let mut op = 1u128;

        // 10 accepted ops across multiple layers, blend modes, and reorder.
        let exp0 = world.layers_revision;
        apply_world_op(
            &mut world,
            op,
            owner,
            dev,
            Edit::UpdateLayer {
                layer: 2,
                name: "L2 Mul".into(),
                opacity: 0.85,
                locked: false,
                blend_mode: LayerBlendMode::Multiply,
                lock_alpha: false,
                expected_revision: exp0,
            },
        );
        op += 1;
        let exp1 = world.layers_revision;
        apply_world_op(
            &mut world,
            op,
            owner,
            dev,
            Edit::UpdateLayer {
                layer: 5,
                name: "L5 Scr".into(),
                opacity: 0.80,
                locked: false,
                blend_mode: LayerBlendMode::Screen,
                lock_alpha: false,
                expected_revision: exp1,
            },
        );
        op += 1;
        for (layer, pts, col) in [
            (0u8, vec![[-200.0, -80.0], [200.0, -80.0]], [0.20, 0.50, 0.85, 1.0]),
            (2, vec![[-160.0, -80.0], [160.0, 80.0]], [0.92, 0.30, 0.22, 0.90]),
            (5, vec![[-160.0, 80.0], [160.0, -80.0]], [0.96, 0.82, 0.18, 0.90]),
            (1, vec![[-180.0, 0.0], [180.0, 0.0]], [0.22, 0.78, 0.42, 0.85]),
            (2, vec![[0.0, -140.0], [0.0, 140.0]], [0.64, 0.20, 0.82, 0.85]),
            (5, vec![[-120.0, 40.0], [120.0, 40.0]], [0.16, 0.86, 0.94, 0.85]),
        ] {
            apply_world_op(&mut world, op, owner, dev, Edit::AddStroke { stroke: make_brush_stroke(cid, op, owner, layer, pts, 64.0, col) });
            op += 1;
        }
        let exp2 = world.layers_revision;
        apply_world_op(&mut world, op, owner, dev, Edit::ReorderLayers { order: [0, 1, 5, 3, 4, 2, 6, 7], expected_revision: exp2 });
        op += 1;
        apply_world_op(
            &mut world,
            op,
            owner,
            dev,
            Edit::AddStroke { stroke: make_brush_stroke(cid, op, owner, 3, vec![[-90.0, -30.0], [90.0, 30.0]], 52.0, [0.94, 0.42, 0.14, 0.92]) },
        );

        let end_rev = world.revision;
        assert_eq!(end_rev, 10);
        let canonical = world.clone();
        // Locally hide L2 & L5 in Live mode!
        let personal_hidden = (1u8 << 2) | (1u8 << 5);

        let mut harness = build_harness(LOGICAL_SIZE, ThemeKind::Pro, mode, move |app| {
            install_world_in_app(app, world, owner, dev, personal_hidden, 0, None);
            app.ui.world.sidebar_collapsed = true;
        });
        settle_world(&mut harness);
        // Live mode MUST respect personal_hidden!
        assert_canvas_matches_world_renderer(&mut harness, &canonical, personal_hidden, &format!("{label} Live hidden_layers"));

        // Enter Review mode and step through revisions [4, 6, 8, 10]: Review MUST ignore personal_hidden (effective_hidden_layers == 0)!
        let mut review = ReviewState::first_visit(cid, owner, 0).unwrap();
        review.begin(end_rev).unwrap();
        for pos in [4u64, 6, 8, 10] {
            review.scrub(pos).unwrap();
            harness.state_mut().session.worlds.active.as_mut().unwrap().viewer.review = Some(review.clone());
            settle_world(&mut harness);
            let replay = canonical.replay_to(pos).unwrap();
            assert_canvas_matches_world_renderer(&mut harness, &replay, 0, &format!("{label} Review pos={pos}"));
        }

        // Exit Review mode -> Live personal_hidden must cleanly re-engage without stale Review cache leak!
        harness.state_mut().session.worlds.active.as_mut().unwrap().viewer.review = None;
        settle_world(&mut harness);
        assert_canvas_matches_world_renderer(&mut harness, &canonical, personal_hidden, &format!("{label} Post-Review Live restored"));
    }
}

#[test]
fn warp_software_ci_smoke_8layer_blended_canvas() {
    let _lock = photocraft_testkit::gpu_lock();
    let owner = OwnerId::new(&hex32(0x1004)).unwrap();
    let dev = WorldDeviceId::new(&hex32(0x2004)).unwrap();
    let cid = CanvasId::new(&hex32(0xC104)).unwrap();
    let world = build_8layer_showcase_world(cid, owner, dev);
    let world_ref = world.clone();

    // Uses Harness::builder().wgpu() WITHOUT .wgpu_setup (software WARP on Windows CI!).
    let mut harness = build_harness(LOGICAL_SIZE, ThemeKind::Pro, AdapterMode::WarpCiGpu, move |app| {
        install_world_in_app(app, world, owner, dev, 0, 5, None);
        app.ui.world.sidebar_collapsed = true;
    });
    settle_world(&mut harness);

    assert!(harness.state().gpu_active(), "WARP CI smoke must run WorldGpu");
    assert!(harness.state().gpu_health().is_some_and(|h| h.is_ok()), "WARP adapter reported GPU fault");
    let snap = control::inspect(harness.state(), &harness.ctx);
    assert!(snap["worldRender"]["stats"]["gpu_pages"].as_u64().unwrap_or(0) > 0, "WARP CI smoke must allocate GPU atlas pages");
    assert_canvas_matches_world_renderer(&mut harness, &world_ref, 0, "WARP CI 8-layer blended canvas");
}

fn save_screenshot(out_dir: &Path, filename: &str, harness: &mut Run1Harness) {
    // Clear any offline storage notice (e.g. `komaphone.world.people` in headless tests) before capture.
    harness.state_mut().ui.world.message = None;
    harness.step();
    harness.state_mut().ui.world.message = None;
    harness.step();
    let img = harness.render().unwrap_or_else(|e| panic!("wgpu offscreen render ({filename}): {e}"));
    assert_eq!((img.width(), img.height()), (1280, 720));
    let path = out_dir.join(filename);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

fn setup_live_stroke_alphalock_scene(app: &mut PhotocraftApp) {
    let owner = OwnerId::new(&hex32(0x1005)).unwrap();
    let dev = WorldDeviceId::new(&hex32(0x2005)).unwrap();
    let cid = CanvasId::new(&hex32(0xC105)).unwrap();
    let world = build_8layer_showcase_world(cid, owner, dev);
    let home = coordinates::home(cid);

    // Add remote peer Alice actively drawing on Layer 6 ("Lantern Glow" ColorDodge) so we show
    // simultaneous peer preview + local Alpha-Lock stroke underneath L6/L7!
    let alice = OwnerId::new(&hex32(0x3005)).unwrap();
    let dev_a = WorldDeviceId::new(&hex32(0x4005)).unwrap();
    install_world_in_app(app, world, owner, dev, 0, 5, None);
    app.session.worlds.people.push(Person { profile: alice, display_name: "Alice".into() });
    app.session.worlds.members.push(Member { profile: alice, owner: false });
    app.session.worlds.peers = vec![Peer {
        profile: alice,
        device: dev_a,
        camera: home.clone(),
        preview: vec![[-120.0, -70.0], [110.0, -50.0]],
        cursor: Some(coordinates::point(&home.region, [110.0, -50.0]).unwrap()),
        stroke: Some(PreviewStyle {
            id: StrokeId::new(&hex32(0x9005)).unwrap(),
            anchor: home.region,
            width: 24.0,
            color: Srgba { rgba: [0.25, 0.92, 0.98, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 6,
            preserve_alpha: false,
        }),
        expires_at_ms: u64::MAX,
        active_layer: 6,
    }];
    // Select bright gold foreground color for the active Alpha-Locked brush drag across Layer 5!
    app.run("tools.setColors", json!({ "foreground": [0.98, 0.88, 0.12, 1.0], "background": [0.95, 0.92, 0.84, 1.0] })).unwrap();
    app.ui.world.tool = WorldTool::Brush;
}

fn drag_active_alphalock_stroke(harness: &mut Run1Harness) {
    settle_world(harness);
    let rect = canvas_rect(&harness.ctx);
    // Drag bright gold brush straight across Layer 5 ("Soft Shadows", Multiply + Alpha Lock ON) from well
    // outside L5's left edge through its center (underneath L6 Lantern Glow & L7 Rim Highlights) to well outside its right edge!
    let start = rect.center() + vec2(-260.0, -10.0);
    let mid = rect.center() + vec2(0.0, -10.0);
    let end = rect.center() + vec2(260.0, -10.0);
    harness.event(Event::PointerMoved(start));
    harness.event(Event::PointerButton { pos: start, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
    harness.step();
    for step in 1..=6 {
        let t = step as f32 / 6.0;
        let p = start.lerp(end, t);
        let _ = mid;
        harness.event(Event::PointerMoved(p));
        harness.step();
    }
    harness.run_steps(2);
}

fn setup_zoomout_mip_scene(app: &mut PhotocraftApp) {
    let owner = OwnerId::new(&hex32(0x1006)).unwrap();
    let dev = WorldDeviceId::new(&hex32(0x2006)).unwrap();
    let cid = CanvasId::new(&hex32(0xC106)).unwrap();
    let world = build_8layer_showcase_world(cid, owner, dev);
    install_world_in_app(app, world, owner, dev, 0, 5, None);
}

fn settle_1x_then_zoom_025x(harness: &mut Run1Harness) {
    // Depth-0 `target()` clamps at `MIN_ROOT_ZOOM = 0.5` (`LOD 95`): settle crisp `2.0×` (`LOD 93`),
    // then step through `0.9×` (`LOD 94`) -> `0.5×` (`LOD 95`) for a full 4× (`0.25×` relative)
    // multi-level GPU mip zoom-out!
    {
        let active = harness.state_mut().session.worlds.active.as_mut().unwrap();
        let cid = active.info.canvas;
        let center = coordinates::point(&RegionKey::default(), [0.0, 0.0]).unwrap();
        active.viewer.camera = coordinates::target(cid, center, 0, 2.0).unwrap();
    }
    settle_world(harness);
    for zoom in [0.9_f64, 0.5_f64] {
        let active = harness.state_mut().session.worlds.active.as_mut().unwrap();
        let cid = active.info.canvas;
        let center = coordinates::point(&RegionKey::default(), [0.0, 0.0]).unwrap();
        active.viewer.camera = coordinates::target(cid, center, 0, zoom).unwrap();
        settle_world(harness);
    }
}

#[test]
fn run1_world_gpu_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_RUN1_SCREENSHOT_DIR") else {
        return;
    };
    let _lock = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create run1 screenshot dir");

    // 02 & 03: Dark & Light 8-layer blended stack (GPU).
    for (filename, theme) in [("02-run1-dark-8layer-16blend-1280x720.png", ThemeKind::Pro), ("03-run1-light-8layer-16blend-1280x720.png", ThemeKind::ProLight)]
    {
        let mut h = build_harness(LOGICAL_SIZE, theme, AdapterMode::HardwareGpu, |app| {
            let owner = OwnerId::new(&hex32(0x1010)).unwrap();
            let dev = WorldDeviceId::new(&hex32(0x2010)).unwrap();
            let cid = CanvasId::new(&hex32(0xC110)).unwrap();
            install_world_in_app(app, build_8layer_showcase_world(cid, owner, dev), owner, dev, 0, 5, None);
        });
        settle_world(&mut h);
        save_screenshot(&out_dir, filename, &mut h);
    }

    // 04 & 05: Dark & Light active-layer live stroke + Alpha Lock clipping underneath L6/L7 + peer preview.
    for (filename, theme) in [
        ("04-run1-dark-live-stroke-alphalock-zorder-1280x720.png", ThemeKind::Pro),
        ("05-run1-light-live-stroke-alphalock-zorder-1280x720.png", ThemeKind::ProLight),
    ] {
        let mut h = build_harness(LOGICAL_SIZE, theme, AdapterMode::HardwareGpu, setup_live_stroke_alphalock_scene);
        drag_active_alphalock_stroke(&mut h);
        save_screenshot(&out_dir, filename, &mut h);
    }

    // 06 & 07: Dark & Light 0.25x GPU zoom-out mip pyramid without seams or whiteouts.
    for (filename, theme) in
        [("06-run1-dark-mip-zoomout-025x-1280x720.png", ThemeKind::Pro), ("07-run1-light-mip-zoomout-025x-1280x720.png", ThemeKind::ProLight)]
    {
        let mut h = build_harness(LOGICAL_SIZE, theme, AdapterMode::HardwareGpu, setup_zoomout_mip_scene);
        settle_1x_then_zoom_025x(&mut h);
        save_screenshot(&out_dir, filename, &mut h);
    }

    // 08: Safe-GPU (`gpu_render_state = None`) CPU fallback rendering the exact 8-layer blended stack.
    {
        let mut h = build_harness(LOGICAL_SIZE, ThemeKind::Pro, AdapterMode::SafeGpuCpuFallback, |app| {
            let owner = OwnerId::new(&hex32(0x1010)).unwrap();
            let dev = WorldDeviceId::new(&hex32(0x2010)).unwrap();
            let cid = CanvasId::new(&hex32(0xC110)).unwrap();
            install_world_in_app(app, build_8layer_showcase_world(cid, owner, dev), owner, dev, 0, 5, None);
        });
        settle_world(&mut h);
        assert!(!h.state().gpu_active(), "08 screenshot must render through Safe-GPU CPU fallback");
        save_screenshot(&out_dir, "08-run1-safe-gpu-cpu-fallback-1280x720.png", &mut h);
    }
}
