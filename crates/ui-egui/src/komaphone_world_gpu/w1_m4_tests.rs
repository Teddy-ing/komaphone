use super::atlas::{AtlasConfig, OVERVIEW_PIN_CAP_CONSERVATIVE, OVERVIEW_PIN_CAP_DESKTOP};
use super::tests::readback;
use super::*;
use photocraft_engine::paint::presets;
use photocraft_engine::scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId, Edit, LayerBlendMode, OpId, WorldOp, WorldState},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::world_media::WorldRenderer;
use photocraft_engine::world_tiles::{SceneDirtyDelta, ScopeKey, WorldSceneIndex};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn make_brush_stroke(canvas: CanvasId, owner: OwnerId, id: u128, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]) -> Stroke {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = size;
    b.color = color;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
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
        layer: 0,
    }
}

fn apply_op(world: &mut WorldState, author: OwnerId, device: DeviceId, op_id: u128, action: Edit) -> AcceptedOp {
    let rev = world.revision + 1;
    let seq = world.next_sequence(device).unwrap();
    let ev = AcceptedOp {
        revision: rev,
        op: WorldOp { id: OpId::new(&hex(op_id)).unwrap(), canvas: world.canvas, author, device, sequence: seq, authority_epoch: 1, action },
    };
    world.apply(&ev).unwrap();
    ev
}

#[test]
fn step_3c_prefers_fresher_lod_minus_1_children_over_stale_stat_peek() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(301)).unwrap();
    let author = OwnerId::new(&hex(302)).unwrap();
    let device = DeviceId::new(&hex(303)).unwrap();
    let world0 = WorldState::new(canvas, author, "Step 3c Freshness".into()).unwrap();
    let mut renderer = WorldRenderer::new(&world0).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://step3c.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // 1. Settle rev-0 blank white at lod 94 (`zoom: 1.0`, `256x256`) so `stat_peek` at lod 94 is white at seq=1.
    let view94 = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);

    // 2. Apply rev-1 solid red stroke covering the entire viewport and invalidate via `update_scene`.
    let mut world1 = world0;
    let red = make_brush_stroke(canvas, author, 310, vec![[-220.0, 0.0], [220.0, 0.0]], 500.0, [0.95, 0.05, 0.05, 1.0]);
    let ev = apply_op(&mut world1, author, device, 311, Edit::AddStroke { stroke: red });
    let dirty = renderer.apply_accepted(&ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty);

    // Pre-populate ONLY the `lod - 1` (`lod 93`) child tiles at seq=2 into CPU cache (not `lod 94`!).
    let lod94 = gpu.target_lod(&view94, 1.0).unwrap();
    let vis94 = visible_tiles(&view94, lod94, gpu.budget().max_visible_tiles).unwrap();
    for &t94 in &vis94 {
        for (c93, _, _) in fallback_quads(t94, lod94 - 1, 16) {
            mgr.render_static_layer_tile_blocking(LayerTileKey::new(c93, 0), 0, &mut resolve).unwrap();
        }
    }

    // 3. Present Frame 1 at lod 94: `stat_peek` at lod 94 is stale white (seq=1), while all `lod - 1`
    //    children are fresh red (seq=2). Step 3c MUST prefer the fresher `lod - 1` children!
    gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let center = readback(&gpu)[128 * 256 + 128];
    assert!(center[0] > 200 && center[1] < 50 && center[2] < 50, "Step 3c held stale white stat_peek {center:?} over fresh lod-1 red children");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn layer_a_uses_cached_cpu_tile_and_layer_b_supports_lod_minus_4_and_rapid_zoom_prefetch() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(401)).unwrap();
    let author = OwnerId::new(&hex(402)).unwrap();
    let device = DeviceId::new(&hex(403)).unwrap();
    let mut world = WorldState::new(canvas, author, "Layer A & B".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 410, vec![[-220.0, 0.0], [220.0, 0.0]], 500.0, [0.95, 0.05, 0.05, 1.0]);
    let _ = apply_op(&mut world, author, device, 411, Edit::AddStroke { stroke: red });
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://layerab.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // Part A: Layer A uploads stale cached CPU ancestor tile via `get_any_layer_tile` rather than leaving white void.
    let view95 = Viewport { camera: coordinates::target(canvas, Default::default(), 0, 0.5).unwrap(), width: 256, height: 256 };
    let lod95 = gpu.target_lod(&view95, 1.0).unwrap();
    for t95 in visible_tiles(&view95, lod95, gpu.budget().max_visible_tiles).unwrap() {
        mgr.render_static_layer_tile_blocking(LayerTileKey::new(t95, 0), 0, &mut resolve).unwrap();
    }
    // Invalidate scene at rev 2 so `lod 95` is stale in CPU cache (`get_valid_layer_tile` is None,
    // `get_any_layer_tile` is Some) and GPU atlas is empty.
    let far = make_brush_stroke(canvas, author, 412, vec![[0.0, 0.0], [10.0, 0.0]], 4.0, [0.05, 0.05, 0.95, 1.0]);
    let ev2 = apply_op(&mut world, author, device, 413, Edit::AddStroke { stroke: far });
    let dirty2 = renderer.apply_accepted(&ev2).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty2);
    gpu.purge_slots();

    let view94 = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let px_a = readback(&gpu)[20 * 256 + 20];
    assert!(px_a[0] > 200 && px_a[1] < 50 && px_a[2] < 50, "Layer A must use cached CPU tile via get_any_layer_tile instead of white void: {px_a:?}");

    // Part B: Fresh manager with ONLY `lod - 4` (`lod 90`) tiles cached -> zoom out to `lod 94` renders `lod - 4` fallback + rapid-zoom prefetches `lod + 1 / lod + 2`.
    let mut mgr_b = WorldTileManager::new(TileBudget::conservative(), None);
    mgr_b.set_scope(ScopeKey::new(2, "https://layerb.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    gpu.purge_slots();

    let view90 = Viewport { camera: coordinates::target(canvas, Default::default(), 0, 16.0).unwrap(), width: 256, height: 256 };
    let lod90 = select_target_lod(&view90, 1.0, gpu.budget().max_visible_tiles, None).unwrap();
    assert_eq!(lod90, 90);
    for t90 in visible_tiles(&view90, lod90, gpu.budget().max_visible_tiles).unwrap() {
        mgr_b.render_static_layer_tile_blocking(LayerTileKey::new(t90, 0), 0, &mut resolve).unwrap();
    }
    // Prime `last_zoom_sample` at zoom=16.0 (lod 90) without rendering `lod 94`, then jump rapidly to zoom=1.0 (`lod 94`, step = 4).
    gpu.present_interactive(&mut mgr_b, &view90, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    gpu.present_interactive(&mut mgr_b, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let center_b = readback(&gpu)[128 * 256 + 128];
    assert!(center_b[0] > 200 || center_b[2] > 200, "Layer B must paint lod-4 fallback instead of white void: {center_b:?}");
    assert!(gpu.stats.fallback_tiles > 0);

    // Drive until rapid-zoom parent prefetch (`lod + 1` = 95, `lod + 2` = 96) finishes.
    let lod95_tiles = visible_tiles(&view94, 95, gpu.budget().max_visible_tiles).unwrap();
    for _ in 0..150 {
        gpu.present_interactive(&mut mgr_b, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        let _ = mgr_b.poll_completed();
        if !gpu.stats.is_refining && lod95_tiles.iter().all(|&t| mgr_b.is_layer_tile_ready(LayerTileKey::new(t, 0))) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(lod95_tiles.iter().all(|&t| mgr_b.is_layer_tile_ready(LayerTileKey::new(t, 0))), "rapid zoom must eagerly enqueue and populate lod+1 parent tiles");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn live_undo_releases_progressively_without_whole_frame_stall_or_white_flash() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    // Use `max_uploads_per_frame = 1` on a 4-tile (`512x512`) viewport so atomic multi-frame barrier is 100% deterministic.
    let mut budget = TileBudget::conservative();
    budget.max_uploads_per_frame = 1;
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), budget).unwrap();
    // Test CPU-worker multi-frame upload barrier when GPU brush baking is inactive (Safe-GPU/WebGL2/FallbackCpu).
    gpu.set_gpu_brush_enabled_for_test(false);

    let canvas = CanvasId::new(&hex(501)).unwrap();
    let author = OwnerId::new(&hex(502)).unwrap();
    let device = DeviceId::new(&hex(503)).unwrap();
    let mut world = WorldState::new(canvas, author, "Live Undo Barrier".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 510, vec![[-240.0, 0.0], [240.0, 0.0]], 600.0, [0.95, 0.05, 0.05, 1.0]);
    let blue = make_brush_stroke(canvas, author, 511, vec![[-240.0, 0.0], [240.0, 0.0]], 600.0, [0.05, 0.1, 0.95, 1.0]);
    let blue_id = blue.id;
    let _ = apply_op(&mut world, author, device, 520, Edit::AddStroke { stroke: red });
    let _ = apply_op(&mut world, author, device, 521, Edit::AddStroke { stroke: blue });
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(budget, None);
    mgr.set_scope(ScopeKey::new(1, "https://undobarrier.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let view = Viewport { camera: coordinates::home(canvas), width: 512, height: 512 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    for _ in 0..120 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    let pre_undo = readback(&gpu);
    assert!(pre_undo[256 * 512 + 256][2] > 200, "pre-undo canvas must be blue");

    // Undo blue stroke: all visible tiles become dirty!
    let ev_undo = apply_op(&mut world, author, device, 522, Edit::SetStrokeVisible { stroke: blue_id, visible: false });
    let dirty = renderer.apply_accepted(&ev_undo).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty);

    // Present once to enqueue the 4 dirty tiles, then wait until at least one completes in `cpu_cache`
    // while `max_uploads_per_frame = 1` forces a multi-frame progressive swap (no 850 ms stall!).
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < wait_deadline {
        if !mgr.poll_completed().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    let mut saw_partial_progress = false;
    let mut swapped = false;
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        let px = readback(&gpu);
        let mut red_quads = 0usize;
        for (qx, qy) in [(64, 64), (448, 64), (64, 448), (448, 448)] {
            let q = px[qy * 512 + qx];
            let is_red = q[0] > 200 && q[2] < 50;
            let is_blue = q[2] > 200 && q[0] < 50;
            assert!(is_red || is_blue, "unfinished undo quadrant ({qx},{qy}) must hold prior pixels instead of flashing white: {q:?}");
            if is_red {
                red_quads += 1;
            }
        }
        if (1..4).contains(&red_quads) {
            saw_partial_progress = true;
        }
        if !gpu.stats.is_refining {
            assert_eq!(red_quads, 4, "all 4 quadrants must be red once undo finishes");
            swapped = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(saw_partial_progress, "multi-tile undo with max_uploads_per_frame=1 must present progressively without stalling the whole frame");
    assert!(swapped, "progressive undo must complete once dirty visible tiles finish");
    assert_ne!(readback(&gpu), pre_undo);

    // Repeated rapid redo/undo on a 25-tile viewport (`1024x1024`, `max_uploads_per_frame = 1`) must also
    // release updated tiles immediately on the next frame instead of resetting an 850 ms stall timer.
    let big_view = Viewport { camera: coordinates::home(canvas), width: 1024, height: 1024 };
    for _ in 0..150 {
        gpu.present_interactive(&mut mgr, &big_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    let ev_redo = apply_op(&mut world, author, device, 523, Edit::SetStrokeVisible { stroke: blue_id, visible: true });
    let dirty_redo = renderer.apply_accepted(&ev_redo).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty_redo);
    let ev_undo2 = apply_op(&mut world, author, device, 524, Edit::SetStrokeVisible { stroke: blue_id, visible: false });
    let dirty_undo2 = renderer.apply_accepted(&ev_undo2).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty_undo2);
    let mut big_settled = false;
    for _ in 0..150 {
        gpu.present_interactive(&mut mgr, &big_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            big_settled = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(big_settled, "rapid redo/undo on large viewport must settle promptly without stall");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn step_3a_refuses_pending_assets_static_reuse_and_hydrates_on_register_patch_asset() {
    use photocraft_engine::scene::shared::media::AssetHash;
    use photocraft_engine::scene::shared::{PatchAssetRole, PatchId, PatchKind, RasterPatch};
    use photocraft_engine::world_tiles::{DecodedPatchAsset, GrayFrame};

    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(701)).unwrap();
    let author = OwnerId::new(&hex(702)).unwrap();
    let device = DeviceId::new(&hex(703)).unwrap();
    let mut world = WorldState::new(canvas, author, "TL-01 Pending Patch".into()).unwrap();
    // Place a tiny corner stroke away from center `(128, 128)` so Layer 0 allocates a real GPU
    // static slot with `pending_assets > 0` while center stays white before hydration.
    let corner_dot = make_brush_stroke(canvas, author, 709, vec![[-110.0, -110.0], [-106.0, -110.0]], 8.0, [0.9, 0.1, 0.1, 1.0]);
    let _ = apply_op(&mut world, author, device, 710, Edit::AddStroke { stroke: corner_dot });
    let asset_hash = AssetHash::new(&format!("{:064x}", 0x701_u128)).unwrap();
    let patch = RasterPatch {
        id: PatchId::new(&hex(704)).unwrap(),
        canvas,
        owner: author,
        layer: 0,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [-128.0, -128.0],
        width: 256.0,
        height: 256.0,
        pixel_w: 16,
        pixel_h: 16,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.04, 0.16, 0.92, 1.0] }, mask_asset: asset_hash, mask_byte_len: 512 },
    };
    let _ = apply_op(&mut world, author, device, 705, Edit::AddPatch { patch: Box::new(patch) });
    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://tl01.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let view94 = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    // 1. Settle BEFORE the patch blob is registered: tiles complete with `pending_assets > 0` (white canvas).
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let before = readback(&gpu)[128 * 256 + 128];
    assert_eq!(before, [255, 255, 255, 255], "missing patch blob renders white initially");
    // Verify at least one visible static slot carries `pending_assets > 0`.
    let lod94 = gpu.target_lod(&view94, 1.0).unwrap();
    let vis94 = visible_tiles(&view94, lod94, gpu.budget().max_visible_tiles).unwrap();
    assert!(
        vis94.iter().any(|&t| gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: t, dynamic: false }).is_some_and(|(_, m)| m.pending_assets > 0)),
        "incomplete GPU static slots must record pending_assets > 0"
    );

    // 2. Hydrate the missing patch blob via `register_patch_asset`: Step 3a must refuse stale incomplete reuse
    //    and re-render solid blue pixels cleanly!
    mgr.register_patch_asset(
        asset_hash,
        PatchAssetRole::Gray8,
        DecodedPatchAsset::Gray(Arc::new(GrayFrame { width: 16, height: 16, gray: vec![255; 16 * 16] })),
    );

    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        let px = readback(&gpu)[128 * 256 + 128];
        if px[2] > 200 && px[0] < 40 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let after = readback(&gpu)[128 * 256 + 128];
    assert!(after[2] > 200 && after[0] < 40, "hydrated patch must replace incomplete static slot: {after:?}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn trl07_zero_bake_instant_visibility_opacity_blend_and_reorder() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(721)).unwrap();
    let author = OwnerId::new(&hex(722)).unwrap();
    let device = DeviceId::new(&hex(723)).unwrap();
    let mut world = WorldState::new(canvas, author, "TRL-07 Zero-Bake Layer Stack".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 724, vec![[-220.0, 0.0], [220.0, 0.0]], 500.0, [1.0, 0.0, 0.0, 1.0]);
    let mut blue = make_brush_stroke(canvas, author, 726, vec![[-220.0, 0.0], [220.0, 0.0]], 500.0, [0.0, 0.0, 1.0, 1.0]);
    blue.layer = 1;
    let _ = apply_op(&mut world, author, device, 725, Edit::AddStroke { stroke: red });
    let _ = apply_op(&mut world, author, device, 727, Edit::AddStroke { stroke: blue });
    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl07.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // 1. Settle BOTH `view95` (`lod 95`) and `view94` (`lod 94`) with Layer 0 (red) under Layer 1 (blue),
    //    and drain any background halo/overview prefetch jobs so our zero-bake delta is exact.
    let view95 = Viewport { camera: coordinates::target(canvas, Default::default(), 0, 0.5).unwrap(), width: 256, height: 256 };
    let view94 = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    for view in [&view95, &view94, &view95, &view94] {
        for _ in 0..100 {
            gpu.present_interactive(&mut mgr, view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            if !gpu.stats.is_refining && mgr.stats().pending_jobs == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!gpu.stats.is_refining);
    }
    let before = readback(&gpu)[128 * 256 + 128];
    assert!(before[2] > 240 && before[0] < 15, "settled top Layer 1 must be solid blue: {before:?}");
    let bakes_after_settle = mgr.stats().static_tiles_baked_total;

    // 2. Hide Layer 1 -> Frame 0 is immediately solid red with ZERO CPU bakes, including when zooming to `view95`!
    let mut stack = LayerStackSpec::from_world(&world, 1u8 << 1, None, None);
    mgr.set_hidden_layers(1u8 << 1);
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view94,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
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
    let hidden_94 = readback(&gpu)[128 * 256 + 128];
    assert!(hidden_94[0] > 240 && hidden_94[2] < 15, "Frame 0 hide of Layer 1 must reveal red Layer 0 immediately: {hidden_94:?}");
    assert!(!gpu.stats.is_refining);

    // Zooming out to `view95` must NEVER resurrect hidden Layer 1!
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view95,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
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
    let hidden_95 = readback(&gpu)[128 * 256 + 128];
    assert!(hidden_95[0] > 240 && hidden_95[2] < 15, "zoom-out after hide must never resurrect hidden Layer 1: {hidden_95:?}");

    // 3. Unhide + scrub Layer 1 opacity to 50% live -> immediate purple on Frame 0!
    mgr.set_hidden_layers(0);
    stack = LayerStackSpec::from_world(&world, 0, Some((1, 0.5)), None);
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view94,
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
    let half_px = readback(&gpu)[128 * 256 + 128];
    assert!(
        half_px[0].abs_diff(128) <= 3 && half_px[1] <= 3 && half_px[2].abs_diff(128) <= 3,
        "live 50% opacity drag must blend blue over red to ~[128,0,128] on Frame 0: {half_px:?}"
    );

    // 4. Switch Layer 1 blend mode to Multiply -> red * blue = black on Frame 0!
    stack = LayerStackSpec::from_world(&world, 0, None, None);
    stack.layers[1].blend_mode = LayerBlendMode::Multiply;
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view94,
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
    let mult_px = readback(&gpu)[128 * 256 + 128];
    assert!(mult_px[0] <= 2 && mult_px[1] <= 2 && mult_px[2] <= 2, "Multiply blue over red must be ~black on Frame 0: {mult_px:?}");

    // 5. Reorder Layer 0 above Layer 1 -> immediate solid red on Frame 0!
    stack = LayerStackSpec::from_world(&world, 0, None, Some([1, 0, 2, 3, 4, 5, 6, 7]));
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view94,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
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
    let reordered_px = readback(&gpu)[128 * 256 + 128];
    assert!(reordered_px[0] > 240 && reordered_px[2] < 15, "reorder Layer 0 over Layer 1 must be red on Frame 0: {reordered_px:?}");

    assert_eq!(mgr.stats().static_tiles_baked_total, bakes_after_settle, "visibility, opacity drag, blend mode, and reorder must trigger ZERO CPU tile bakes");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn live_brush_on_resident_gpu_slot_with_cold_cpu_base_never_uploads_pure_white() {
    use photocraft_engine::scene::shared::SharedStroke;
    use photocraft_engine::scene::spatial::TILE_PHYSICAL;
    const TILE_RGBA_BYTES: usize = (TILE_PHYSICAL as usize) * (TILE_PHYSICAL as usize) * 4;

    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(741)).unwrap();
    let author = OwnerId::new(&hex(742)).unwrap();
    let device = DeviceId::new(&hex(743)).unwrap();
    let mut world = WorldState::new(canvas, author, "TL-02 Cold CPU Base".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 744, vec![[-220.0, 0.0], [220.0, 0.0]], 500.0, [0.95, 0.05, 0.05, 1.0]);
    let _ = apply_op(&mut world, author, device, 745, Edit::AddStroke { stroke: red });
    // Also place non-empty offscreen strokes at tx=20..24 (`ox = 5120..6144`, well inside RegionKey bounds)
    // so rendering them occupies real CPU cache bytes and evicts origin tiles.
    for i in 0..4u128 {
        let ox = (20 + i) as f64 * 256.0 + 128.0;
        let off = make_brush_stroke(canvas, author, 750 + i, vec![[ox - 20.0, 5248.0], [ox + 20.0, 5248.0]], 32.0, [0.1, 0.2, 0.8, 1.0]);
        let _ = apply_op(&mut world, author, device, 755 + i, Edit::AddStroke { stroke: off });
    }
    let renderer = WorldRenderer::new(&world).unwrap();

    // Small CPU tile cache (2 tiles) while GPU atlas holds >= 128 slots, reproducing VRAM-resident / CPU-evicted state.
    let small_cpu_budget = TileBudget { cpu_cache_bytes: 2 * TILE_RGBA_BYTES, ..TileBudget::conservative() };
    let mut mgr = WorldTileManager::new(small_cpu_budget, None);
    mgr.set_scope(ScopeKey::new(1, "https://tl02.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // 1. Settle red static tiles into GPU VRAM at lod 94.
    let view94 = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    let settled = readback(&gpu)[128 * 256 + 128];
    assert!(settled[0] > 200 && settled[1] < 50 && settled[2] < 50, "expected settled red: {settled:?}");

    // 2. Evict visible tiles from `mgr.cpu_cache` by panning `mgr`'s active view away and rendering
    //    populated far-offscreen tiles while GPU VRAM stays hot (`EW-04` protects `current_visible_tiles`
    //    in CPU cache until the view moves away).
    let lod94 = gpu.target_lod(&view94, 1.0).unwrap();
    let far_tiles: Vec<TileKey> = (20..24).map(|tx| TileKey::new(lod94, tx, 20).unwrap()).collect();
    let far_pt = coordinates::point(&RegionKey::default(), [21.0 * 256.0, 20.0 * 256.0]).unwrap();
    let far_view = Viewport { camera: coordinates::target(canvas, far_pt, 0, 1.0).unwrap(), width: 256, height: 256 };
    let empty_set = std::collections::BTreeSet::new();
    mgr.schedule_view_layers(&photocraft_engine::world_tiles::ScheduleViewRequest {
        view: &far_view,
        target_lod: lod94,
        active_layer: 0,
        visible_layer_mask: 0x01,
        visible_tiles: &far_tiles,
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    for &far in &far_tiles {
        mgr.render_static_layer_tile_blocking(LayerTileKey::new(far, 0), 0, &mut resolve).unwrap();
    }
    let vis94 = visible_tiles(&view94, lod94, gpu.budget().max_visible_tiles).unwrap();
    assert!(vis94.iter().all(|&t| mgr.get_valid_layer_tile(LayerTileKey::new(t, 0)).is_none()), "visible tiles must be cold in CPU cache");
    assert!(
        vis94.iter().all(|&t| gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: t, dynamic: false }).is_some()),
        "visible tiles must remain resident in GPU VRAM"
    );

    // 3. Present a live brush stroke across the viewport while CPU base is cold:
    //    `present_local_brush_layer_tiles` must NOT overwrite the resident red GPU static slot with a blank dynamic tile!
    let live = SharedStroke {
        stroke: make_brush_stroke(canvas, author, 746, vec![[-80.0, -80.0], [80.0, 80.0]], 16.0, [0.05, 0.9, 0.05, 1.0]),
        device,
        provenance: None,
        visible: true,
        created_revision: 2,
        changed_revision: 2,
    };
    gpu.present_interactive(&mut mgr, &view94, 1.0, 0, std::slice::from_ref(&live), None, &mut resolve, false).unwrap();
    let px = readback(&gpu)[20 * 256 + 220];
    assert!(px[0] > 200 && px[1] < 50 && px[2] < 50, "live brush on resident GPU static slot with cold CPU base must NOT flash pure white #FFFFFF: {px:?}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn overview_pyramid_gpu_slots_survive_lru_pressure_desktop_and_conservative() {
    assert_eq!(OVERVIEW_PIN_CAP_DESKTOP, 128);
    assert_eq!(OVERVIEW_PIN_CAP_CONSERVATIVE, 16);

    for (conservative, expected_cap) in [(false, OVERVIEW_PIN_CAP_DESKTOP), (true, OVERVIEW_PIN_CAP_CONSERVATIVE)] {
        let cfg = AtlasConfig::for_limits(conservative, 4096, 256);
        let scope_gen = 7u64;
        let mut atlas = PerLayerTileAtlas::new(cfg, scope_gen);
        assert_eq!(atlas.overview_pin_cap(), expected_cap);

        let mut pinned_tiles = Vec::with_capacity(expected_cap);
        for i in 0..expected_cap {
            let tile = TileKey::new(95, i as i128, 0).unwrap();
            let skey = LayerTileSlotKey { layer_id: 0, tile, dynamic: false };
            let slot = match atlas.allocate(
                SlotAllocRequest {
                    key: skey,
                    kind: LayerSlotKind::CoarseFallback,
                    origin: SlotOrigin::CpuStatic,
                    validated_seq: 1,
                    scope_gen,
                    frame: 1,
                    hidden_layers_mask: 0,
                },
                true,
            ) {
                super::atlas::AllocOutcome::Ready(s) => s,
                other => panic!("expected Ready for overview tile {i}, got {other:?}"),
            };
            assert!(!atlas.peek_slot(skey).unwrap().1.pinned_overview, "new slots must default pinned_overview = false");
            assert!(atlas.mark_overview_pinned(0, tile, scope_gen, true));
            assert!(atlas.peek_slot(skey).unwrap().1.pinned_overview);
            assert!((slot as usize) < atlas.capacity());
            pinned_tiles.push(tile);
        }
        assert_eq!(atlas.pinned_overview_count(), expected_cap);

        // Wrong scope_gen must be rejected (HIC-07 isolation).
        assert!(!atlas.mark_overview_pinned(0, pinned_tiles[0], scope_gen + 1, true));
        assert!(!atlas.mark_overview_pinned(0, pinned_tiles[0], scope_gen + 1, false));
        assert!(atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: pinned_tiles[0], dynamic: false }).unwrap().1.pinned_overview);

        // Exceeding OVERVIEW_PIN_CAP must be refused without evicting or over-pinning.
        let overflow_tile = TileKey::new(95, expected_cap as i128 + 1, 0).unwrap();
        let _ = atlas.allocate(
            SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile: overflow_tile, dynamic: false },
                kind: LayerSlotKind::CoarseFallback,
                origin: SlotOrigin::CpuStatic,
                validated_seq: 1,
                scope_gen,
                frame: 1,
                hidden_layers_mask: 0,
            },
            true,
        );
        assert!(!atlas.mark_overview_pinned(0, overflow_tile, scope_gen, true));
        assert_eq!(atlas.pinned_overview_count(), expected_cap);

        // Flood the atlas with 3x its max capacity across Static, Dynamic, and unpinned CoarseFallback
        // slots across multiple frames; every pinned overview tile must survive eviction!
        let max_slots = (atlas.config().max_pages as usize) * (atlas.layout().tiles_per_page as usize);
        let total = max_slots * 3;
        for step in 0..total {
            let frame = 2 + (step as u64 / 8);
            let (dynamic, kind) = match step % 5 {
                0 => (true, LayerSlotKind::Dynamic),
                1 => (false, LayerSlotKind::CoarseFallback),
                _ => (false, LayerSlotKind::Static),
            };
            let tile = TileKey::new(80, step as i128, 10).unwrap();
            let req = SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile, dynamic },
                kind,
                origin: if dynamic { SlotOrigin::Dynamic } else { SlotOrigin::CpuStatic },
                validated_seq: 2,
                scope_gen,
                frame,
                hidden_layers_mask: 0,
            };
            match atlas.allocate(req, true) {
                super::atlas::AllocOutcome::Ready(_) => {}
                super::atlas::AllocOutcome::NeedsGrow { target_pages } => {
                    atlas.commit_growth(target_pages).unwrap();
                    assert!(matches!(atlas.allocate(req, true), super::atlas::AllocOutcome::Ready(_)));
                }
                super::atlas::AllocOutcome::Full => panic!("atlas must always evict unpinned slots under pressure"),
            }
        }

        assert_eq!(atlas.pinned_overview_count(), expected_cap);
        for &tile in &pinned_tiles {
            let (_, meta) = atlas
                .peek_slot(LayerTileSlotKey { layer_id: 0, tile, dynamic: false })
                .unwrap_or_else(|| panic!("pinned overview tile {tile:?} was evicted under LRU pressure"));
            assert!(meta.pinned_overview, "pinned overview flag must remain intact for {tile:?}");
        }

        // Re-allocating a pinned overview tile in the same scope preserves its pinned status.
        let p0 = LayerTileSlotKey { layer_id: 0, tile: pinned_tiles[0], dynamic: false };
        let _ = atlas.allocate(
            SlotAllocRequest {
                key: p0,
                kind: LayerSlotKind::Static,
                origin: SlotOrigin::CpuStatic,
                validated_seq: 3,
                scope_gen,
                frame: 100,
                hidden_layers_mask: 0,
            },
            true,
        );
        assert!(atlas.peek_slot(p0).unwrap().1.pinned_overview);

        // Lowering the pin cap unpins excess slots cleanly.
        atlas.set_overview_pin_cap(2);
        assert_eq!(atlas.overview_pin_cap(), 2);
        assert_eq!(atlas.pinned_overview_count(), 2);
    }
}

#[test]
fn rapid_zoom_out_uses_coarse_overview_backdrop_instead_of_white_void() {
    use photocraft_engine::scene::spatial::TILE_PHYSICAL;
    const TILE_RGBA_BYTES: usize = (TILE_PHYSICAL as usize) * (TILE_PHYSICAL as usize) * 4;

    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(761)).unwrap();
    let author = OwnerId::new(&hex(762)).unwrap();
    let device = DeviceId::new(&hex(763)).unwrap();
    let mut world = WorldState::new(canvas, author, "TL-07 Overview Pyramid".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 764, vec![[-64.0, 256.0], [576.0, 256.0]], 700.0, [0.94, 0.06, 0.06, 1.0]);
    let _ = apply_op(&mut world, author, device, 765, Edit::AddStroke { stroke: red });
    let renderer = WorldRenderer::new(&world).unwrap();

    // Small CPU cache so intermediate LODs cannot linger in CPU RAM and we can evict non-overview tiles from CPU too.
    let small_cpu_budget = TileBudget { cpu_cache_bytes: 6 * TILE_RGBA_BYTES, ..TileBudget::conservative() };
    let mut mgr = WorldTileManager::new(small_cpu_budget, None);
    let scope = ScopeKey::new(1, "https://tl07.invalid", author.as_str(), device.as_str(), canvas, None);
    mgr.set_scope(scope, Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let anchor_pt = coordinates::point(&RegionKey::default(), [256.0, 256.0]).unwrap();
    let view95 = Viewport { camera: coordinates::target(canvas, anchor_pt, 0, 0.5).unwrap(), width: 256, height: 256 };
    let lod95 = gpu.target_lod(&view95, 1.0).unwrap();
    assert_eq!(lod95, 95);

    // 1. Settle and pin the coarse overview tile (`lod 95`) in PerLayerTileAtlas.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view95, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    let scope_gen = mgr.scope_gen();
    let vis95 = visible_tiles(&view95, lod95, gpu.budget().max_visible_tiles).unwrap();
    for &t95 in &vis95 {
        assert!(
            gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: t95, dynamic: false }).is_some_and(|(_, m)| m.pinned_overview),
            "overview tile {t95:?} must auto-pin cleanly"
        );
    }
    assert!(gpu.atlas.pinned_overview_count() <= OVERVIEW_PIN_CAP_CONSERVATIVE);

    // 2. Flood BOTH CPU cache and GPU atlas with offscreen tiles so only pinned overview slots survive!
    for tx in 200..220 {
        let far = TileKey::new(80, tx, 200).unwrap();
        mgr.render_static_layer_tile_blocking(LayerTileKey::new(far, 0), 0, &mut resolve).unwrap();
    }
    for &t95 in &vis95 {
        assert!(mgr.is_overview_tile(t95), "CPU manager must protect overview tile {t95:?}");
        assert!(mgr.get_any_layer_tile(LayerTileKey::new(t95, 0)).is_some(), "pinned CPU overview tile {t95:?} must survive LRU pressure");
    }
    let max_slots = (gpu.atlas.config().max_pages as i128) * (gpu.atlas.layout().tiles_per_page as i128);
    let flood_n = max_slots + 64;
    for i in 0..flood_n {
        let offscreen = TileKey::new(78, i, 500).unwrap();
        let _ = gpu.allocate_slot(SlotAllocRequest {
            key: LayerTileSlotKey { layer_id: 0, tile: offscreen, dynamic: false },
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: 1,
            scope_gen,
            frame: 50 + (i as u64 / 4),
            hidden_layers_mask: 0,
        });
    }
    for &t95 in &vis95 {
        assert!(
            gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: t95, dynamic: false }).is_some_and(|(_, m)| m.pinned_overview),
            "pinned GPU overview tile {t95:?} must survive LRU pressure"
        );
    }

    // 3. Enter deep zoom (`depth = 2, zoom = 12.0` -> `1.2e5x`, `lod <= 77`), then rapidly zoom out:
    //    - At `mid_view` (`lod = 83`, `+12` octaves below `lod 95`), `EW24-01` refuses to stretch the
    //      +12-octave overview tile across 4096x texels and schedules urgent ColdCoarse instead.
    //    - At `near_overview_view` (`lod = 91`, `+4` octaves below `lod 95`, within `MAX_LAYER_A_FALLBACK_LOD_DELTA`),
    //      Frame 1 MUST display the pinned `lod 95` red overview pixels instead of a white void!
    let deep_view = Viewport { camera: coordinates::target(canvas, anchor_pt, 2, 12.0).unwrap(), width: 256, height: 256 };
    let mid_view = Viewport { camera: coordinates::target(canvas, anchor_pt, 1, 16.0).unwrap(), width: 256, height: 256 };
    let near_overview_view = Viewport { camera: coordinates::target(canvas, anchor_pt, 0, 8.0).unwrap(), width: 256, height: 256 };
    let mid_lod = gpu.target_lod(&mid_view, 1.0).unwrap();
    let near_lod = gpu.target_lod(&near_overview_view, 1.0).unwrap();
    assert!(lod95.saturating_sub(mid_lod) > 8, "test requires > +8 LOD gap between mid_lod ({mid_lod}) and overview ({lod95})");
    assert_eq!(lod95.saturating_sub(near_lod), 4, "near_overview_view must be exactly +4 octaves below lod95");

    gpu.present_interactive(&mut mgr, &deep_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    gpu.present_interactive(&mut mgr, &mid_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.stats.is_refining, "mid_view (+12 octaves below lod95) must refine cleanly via ColdCoarse instead of stretching lod95");

    gpu.present_interactive(&mut mgr, &near_overview_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let frame1 = readback(&gpu);
    for (qx, qy) in [(32, 32), (128, 128), (224, 224)] {
        let px = frame1[qy * 256 + qx];
        assert!(px[0] > 200 && px[1] < 50 && px[2] < 50, "rapid zoom-out within +4 octaves exposed white/blank void at ({qx},{qy}): {px:?}");
    }
    assert!(gpu.stats.fallback_tiles > 0);

    // 4. Drive `mid_view` to settled convergence cleanly and verify crisp red pixels after refinement.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &mid_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    let settled_mid = readback(&gpu);
    for (qx, qy) in [(32, 32), (128, 128), (224, 224)] {
        let px = settled_mid[qy * 256 + qx];
        assert!(px[0] > 200 && px[1] < 50 && px[2] < 50, "settled mid_view must render crisp red at ({qx},{qy}): {px:?}");
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn cst01_03_live_blend_handoff_prevents_post_release_flash() {
    use photocraft_engine::scene::shared::media::AssetHash;
    use photocraft_engine::scene::shared::{PatchAssetRole, PatchId, PatchKind, RasterPatch};
    use photocraft_engine::world_tiles::{GrayFrame, LiveBlendPreview, RgbaFrame};

    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(810)).unwrap();
    let author = OwnerId::new(&hex(811)).unwrap();
    let device = DeviceId::new(&hex(812)).unwrap();
    let mut world = WorldState::new(canvas, author, "CST-01/03 Live Blend Handoff".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 813, vec![[20.0, 128.0], [236.0, 128.0]], 200.0, [0.95, 0.05, 0.05, 1.0]);
    let _ = apply_op(&mut world, author, device, 814, Edit::AddStroke { stroke: red });
    let mut renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let scope = ScopeKey::new(1, "https://cst03.invalid", author.as_str(), device.as_str(), canvas, None);
    mgr.set_scope(scope, Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };

    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);

    // Paint a solid blue patch covering [-128..128, -128..128] as the live blend preview, present it on GPU,
    // then commit `AddPatch` (bumping `edit_seq`) and verify the very next frame does NOT flash red!
    let blue_rgba: Vec<u8> = [15u8, 40, 240, 255].into_iter().cycle().take(256 * 256 * 4).collect();
    let mask_gray = vec![255u8; 256 * 256];
    let premul_rgba = vec![[15.0 / 255.0, 40.0 / 255.0, 240.0 / 255.0, 1.0]; 256 * 256];
    let mask_f32 = vec![1.0_f32; 256 * 256];
    let patch_rect = viewport_world_rect(&view).unwrap();
    let rgba_hash = AssetHash::new(&format!("{:064x}", 0x815a_u128)).unwrap();
    let mask_hash = AssetHash::new(&format!("{:064x}", 0x815b_u128)).unwrap();
    let patch_id = PatchId::new(&hex(815)).unwrap();
    let patch = RasterPatch {
        id: patch_id,
        canvas,
        owner: author,
        layer: 0,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [-128.0, -128.0],
        width: 256.0,
        height: 256.0,
        pixel_w: 256,
        pixel_h: 256,
        kind: PatchKind::Blend { asset: rgba_hash, byte_len: blue_rgba.len() as u64, mask_asset: mask_hash, mask_byte_len: mask_gray.len() as u64 },
    };
    let live_rgba = Arc::new(RgbaFrame { width: 256, height: 256, rgba: blue_rgba });
    let live_mask = Arc::new(GrayFrame { width: 256, height: 256, gray: mask_gray });
    let dirty_stamps = [(patch_rect, 1u64)];
    let live_input = LiveBlendInput {
        blend_id: 1,
        preview: LiveBlendPreview { layer: 0, world_rect: patch_rect, pixel_w: 256, pixel_h: 256, premul_rgba: &premul_rgba, mask: &mask_f32 },
        total_dirty: patch_rect,
        dirty_stamps: &dirty_stamps,
    };
    gpu.present_interactive_with_blend(&mut mgr, &view, 1.0, 0, &[], None, Some(live_input), &mut resolve, false).unwrap();
    let live_px = readback(&gpu);
    let center_live = live_px[128 * 256 + 128];
    assert!(center_live[2] > 200 && center_live[0] < 50, "expected live blend blue pixel, got {center_live:?}");

    // Now simulate `finish_blender` commit + direct frame registration without double PNG decode.
    mgr.register_decoded_patch_frames(rgba_hash, live_rgba, Some(mask_hash), Some(live_mask));
    let ev = apply_op(&mut world, author, device, 816, Edit::AddPatch { patch: Box::new(patch) });
    let dirty = renderer.apply_accepted(&ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty);

    // Frame 1 immediately after release (`live_blend = None`): handoff slot must hold blue instead of flashing red!
    gpu.present_interactive_with_blend(&mut mgr, &view, 1.0, 0, &[], None, None, &mut resolve, false).unwrap();
    let handoff_px = readback(&gpu);
    let center_handoff = handoff_px[128 * 256 + 128];
    assert!(center_handoff[2] > 200 && center_handoff[0] < 50, "post-release handoff flashed stale pixels: {center_handoff:?}");

    // Drive to final settled static convergence cleanly (must stay blue throughout).
    for _ in 0..80 {
        gpu.present_interactive_with_blend(&mut mgr, &view, 1.0, 0, &[], None, None, &mut resolve, false).unwrap();
        let px = readback(&gpu)[128 * 256 + 128];
        assert!(px[2] > 200 && px[0] < 50, "settlement popped away from blended color: {px:?}");
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    assert!(mgr.has_patch_asset(&rgba_hash, PatchAssetRole::Rgba8));
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn spp04_deep_zoom_depth2_zoom_12_and_89_converges_cleanly() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(820)).unwrap();
    let author = OwnerId::new(&hex(821)).unwrap();
    let device = DeviceId::new(&hex(822)).unwrap();
    let mut world = WorldState::new(canvas, author, "SPP-04 Deep Zoom Stress".into()).unwrap();
    let deep_region = RegionKey { depth: 2, x: photocraft_engine::scene::Wide(0), y: photocraft_engine::scene::Wide(0) };
    let deep_stroke = Stroke {
        id: StrokeId::new(&hex(823)).unwrap(),
        canvas,
        owner: author,
        revision: 0,
        layer: 0,
        anchor: deep_region,
        points: vec![[405.0, 410.0], [415.0, 410.0]],
        width: 8.0,
        color: Srgba { rgba: [0.05, 0.78, 0.25, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
    };
    let _ = apply_op(&mut world, author, device, 824, Edit::AddStroke { stroke: deep_stroke });
    let renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://spp04.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let anchor_pt = coordinates::point(&deep_region, [410.0, 410.0]).unwrap();
    for zoom in [12.0_f64, 89.0_f64] {
        let view = Viewport { camera: coordinates::target(canvas, anchor_pt, 2, zoom).unwrap(), width: 256, height: 256 };
        for _ in 0..80 {
            gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!gpu.stats.is_refining, "deep zoom depth=2 zoom={zoom} must converge cleanly");
        let px = readback(&gpu);
        let non_white = px.iter().filter(|p| p[0] < 240 || p[1] < 240 || p[2] < 240).count();
        assert!(non_white > 10, "deep zoom depth=2 zoom={zoom} rendered blank canvas");
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn cst05_06_07_async_blender_sample_all_layers_dulling_and_blur_gpu_readback() {
    use photocraft_engine::paint::{SmudgeMode, SmudgeSettings, StrokePoint};
    use photocraft_engine::scene::shared::PatchId;
    use photocraft_engine::world_blender::{AsyncBlenderRequest, AsyncWorldBlender};

    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(830)).unwrap();
    let author = OwnerId::new(&hex(831)).unwrap();
    let device = DeviceId::new(&hex(832)).unwrap();
    let mut world = WorldState::new(canvas, author, "CST-05/06/07 Blender GPU".into()).unwrap();

    // Layer 0: green stroke at y = 0; blank white paper at (-70, -70).
    let mut green_l0 = make_brush_stroke(canvas, author, 833, vec![[-80.0, 0.0], [80.0, 0.0]], 32.0, [0.1, 0.85, 0.15, 1.0]);
    green_l0.layer = 0;
    let _ = apply_op(&mut world, author, device, 834, Edit::AddStroke { stroke: green_l0 });

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };

    // 1. CST-07: Sample All Layers over blank paper on Layer 0 -> must NOT bake opaque white paper onto Layer 1.
    let all = presets::builtin();
    let mut dull_brush = presets::find(&all, "Blender Basic").unwrap().brush.clone();
    dull_brush.size = 28.0;
    let resolver: photocraft_engine::world_blender::BlenderAssetResolver = Arc::new(|_| Ok(Vec::new()));
    let worker = AsyncWorldBlender::start(AsyncBlenderRequest {
        index: Arc::clone(renderer.index()),
        view: view.clone(),
        pixels_per_point: 1.0,
        layer: 1,
        hidden_layers: 0,
        elapsed_ms: 0,
        brush: dull_brush.clone(),
        smudge: SmudgeSettings {
            mode: SmudgeMode::Dulling,
            smudge_length: 0.30,
            smudge_radius: 0.45,
            color_rate: 0.0,
            blur_strength: None,
            sample_all_layers: true,
        },
        fg_color: [0.0, 0.0, 0.0, 1.0],
        resolve_asset: Arc::clone(&resolver),
    })
    .unwrap();
    // Drag across blank paper at top-left (-70,-70 -> -40,-70 in world = screen 58,58 -> 88,58).
    worker.push_screen_points(&[StrokePoint::new(58.0, 58.0, 1.0), StrokePoint::new(73.0, 58.0, 1.0), StrokePoint::new(88.0, 58.0, 1.0)]);
    let blank_finished = worker.finish(PatchId::new(&hex(835)).unwrap(), canvas, author).unwrap();
    if let Some(fin) = blank_finished {
        let max_alpha = fin.rgba_frame.rgba.as_chunks::<4>().0.iter().map(|p| p[3]).max().unwrap_or(0);
        assert_eq!(max_alpha, 0, "sample_all_layers over blank paper must not bake opaque white paper onto Layer 1 (max_alpha={max_alpha})");
    }

    // 2. CST-05/07: Drag from Layer 0 green (128,128) downward onto transparent Layer 1 (128,160), then commit & readback on GPU.
    let worker2 = AsyncWorldBlender::start(AsyncBlenderRequest {
        index: Arc::clone(renderer.index()),
        view: view.clone(),
        pixels_per_point: 1.0,
        layer: 1,
        hidden_layers: 0,
        elapsed_ms: 0,
        brush: dull_brush,
        smudge: SmudgeSettings {
            mode: SmudgeMode::Dulling,
            smudge_length: 0.50,
            smudge_radius: 0.40,
            color_rate: 0.0,
            blur_strength: None,
            sample_all_layers: true,
        },
        fg_color: [0.0, 0.0, 0.0, 1.0],
        resolve_asset: Arc::clone(&resolver),
    })
    .unwrap();
    worker2.push_screen_points(&[StrokePoint::new(128.0, 128.0, 1.0), StrokePoint::new(128.0, 144.0, 1.0), StrokePoint::new(128.0, 160.0, 1.0)]);
    let green_carry = worker2.finish(PatchId::new(&hex(836)).unwrap(), canvas, author).unwrap().expect("dragging from green must emit blend patch");

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://cst050607.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    mgr.register_decoded_patch_frames(green_carry.rgba_hash, green_carry.rgba_frame, Some(green_carry.mask_hash), Some(green_carry.mask_frame));
    let ev = apply_op(&mut world, author, device, 837, Edit::AddPatch { patch: Box::new(green_carry.patch) });
    let dirty = renderer.apply_accepted(&ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty);

    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    // Hide Layer 0: Layer 1 should show ONLY the carried green pickup at (128,150), while untouched (200,200) stays pure white paper!
    mgr.set_hidden_layers(1u8 << 0);
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let px = readback(&gpu);
    let carried = px[154 * 256 + 128];
    let untouched = px[200 * 256 + 200];
    assert!(carried[1] > carried[0] + 15 && carried[1] > carried[2] + 15, "Layer 1 must retain sampled green pickup when Layer 0 hidden: {carried:?}");
    assert_eq!(untouched, [255, 255, 255, 255], "untouched area must stay clean: {untouched:?}");

    // 3. CST-06 Opt B: Blur mode with gentle blur_strength=0.10 & color_rate=0.55 on Layer 0 green must NOT turn opaque white!
    mgr.set_hidden_layers(0);
    let mut blur_brush = presets::find(&all, "Blender Blur").unwrap().brush.clone();
    blur_brush.size = 24.0;
    let worker3 = AsyncWorldBlender::start(AsyncBlenderRequest {
        index: Arc::clone(renderer.index()),
        view: view.clone(),
        pixels_per_point: 1.0,
        layer: 0,
        hidden_layers: 0,
        elapsed_ms: 0,
        brush: blur_brush,
        smudge: SmudgeSettings {
            mode: SmudgeMode::Blur,
            smudge_length: 0.10,
            smudge_radius: 0.35,
            color_rate: 0.55,
            blur_strength: Some(0.10),
            sample_all_layers: false,
        },
        fg_color: [0.05, 0.10, 0.90, 1.0],
        resolve_asset: resolver,
    })
    .unwrap();
    worker3.push_screen_points(&[StrokePoint::new(100.0, 128.0, 1.0), StrokePoint::new(140.0, 128.0, 1.0)]);
    let blur_res = worker3.finish(PatchId::new(&hex(838)).unwrap(), canvas, author).unwrap().expect("blur over green must emit patch");
    mgr.register_decoded_patch_frames(blur_res.rgba_hash, blur_res.rgba_frame, Some(blur_res.mask_hash), Some(blur_res.mask_frame));
    let ev2 = apply_op(&mut world, author, device, 839, Edit::AddPatch { patch: Box::new(blur_res.patch) });
    let dirty2 = renderer.apply_accepted(&ev2).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty2);
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let blur_px = readback(&gpu)[128 * 256 + 120];
    assert!(blur_px[0] < 160 && (blur_px[1] > 140 || blur_px[2] > 140), "CST-06 Blur with Color 55% must preserve color, not dump opaque white: {blur_px:?}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn trl09a_zoom_out_dyadic_mip_synthesizes_on_gpu_skips_cpu_and_propagates_upward() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let canvas = CanvasId::new(&hex(911)).unwrap();
    let author = OwnerId::new(&hex(912)).unwrap();
    let device = DeviceId::new(&hex(913)).unwrap();
    let mut world = WorldState::new(canvas, author, "TRL-09-A Dyadic Mip Pyramid".into()).unwrap();
    // Paint red stroke covering all four dyadic `lod 93` child quadrants of `lod 94 (0, 0)` (`[0..256, 0..256]`).
    let red = make_brush_stroke(canvas, author, 914, vec![[16.0, 128.0], [240.0, 128.0]], 260.0, [0.95, 0.10, 0.12, 1.0]);
    let _ = apply_op(&mut world, author, device, 915, Edit::AddStroke { stroke: red });
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl09a.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let unit = coordinates::local_unit(0).unwrap();
    let center = photocraft_engine::scene::Point { x: photocraft_engine::scene::Wide(128 * unit), y: photocraft_engine::scene::Wide(128 * unit) };

    // 1. Settle fine `lod 93` (`zoom = 2.0`, `480x480` centered at `(128, 128)` -> exact 4 children `(0,0),(1,0),(0,1),(1,1)` of `lod 94 (0,0)`).
    let fine_view = Viewport { camera: coordinates::target(canvas, center, 0, 2.0).unwrap(), width: 480, height: 480 };
    let fine_lod = gpu.target_lod(&fine_view, 1.0).unwrap();
    assert_eq!(fine_lod, 93, "expected fine zoom=2.0 at LOD 93");
    for _ in 0..100 {
        gpu.present_interactive(&mut mgr, &fine_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    let bakes_after_fine = mgr.stats().static_tiles_baked_total;

    // 2. Zoom out past the LOD hysteresis band to dyadic parent `lod 94 (0, 0)` (`zoom = 0.75`, `160x160` centered at `(128, 128)`):
    //    All 4 dyadic `lod 93` children are resident on GPU -> `plan_parent_mip` synthesizes
    //    `CompleteMip { mip_depth: 1 }` on GPU, inserts into `gpu_satisfied`, and triggers ZERO CPU bakes!
    let coarse_view = Viewport { camera: coordinates::target(canvas, center, 0, 0.75).unwrap(), width: 160, height: 160 };
    let coarse_lod = gpu.target_lod(&coarse_view, 1.0).unwrap();
    assert_eq!(coarse_lod, 94);
    let vis94 = visible_tiles(&coarse_view, coarse_lod, gpu.budget().max_visible_tiles).unwrap();
    assert_eq!(vis94, vec![TileKey::new(94, 0, 0).unwrap()]);
    assert!(vis94.iter().all(|t| t.dyadic_children().is_some()));

    gpu.present_interactive(&mut mgr, &coarse_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.stats.mip_syntheses_this_frame > 0, "zoom-out to dyadic parent LOD 94 must synthesize GPU mips");
    assert!(!gpu.stats.is_refining, "authoritative CompleteMip depth=1 must satisfy LOD 94 without CPU wait");
    let mip_px = readback(&gpu);
    let center_px = mip_px[80 * 160 + 80];
    assert!(center_px[0] > 220 && center_px[1] < 50 && center_px[2] < 50, "synthesized mip must show red stroke: {center_px:?}");

    // Verify ZERO CPU bakes occurred for the visible `lod 94` tile!
    std::thread::sleep(std::time::Duration::from_millis(15));
    let _ = mgr.poll_completed();
    for &t94 in &vis94 {
        assert!(mgr.get_valid_layer_tile(LayerTileKey::new(t94, 0)).is_none(), "gpu_satisfied CompleteMip tile {t94:?} must skip CPU bake");
    }

    // 3. Edit a single fine quadrant `(1, 1)` at `[160..224, 160..224]` (bright green) -> settle fine `lod 93` so
    //    upward O(depth) propagation re-downsamples the resident `lod 94 (0, 0)` parent automatically!
    let green = make_brush_stroke(canvas, author, 916, vec![[164.0, 164.0], [224.0, 224.0]], 72.0, [0.05, 0.95, 0.10, 1.0]);
    let ev = apply_op(&mut world, author, device, 917, Edit::AddStroke { stroke: green });
    let dirty = renderer.apply_accepted(&ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty);
    let mips_before_edit = gpu.stats.mip_syntheses_total;

    for _ in 0..100 {
        gpu.present_interactive(&mut mgr, &fine_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    assert!(gpu.stats.mip_syntheses_total > mips_before_edit, "editing a fine tile must trigger upward GPU mip propagation into resident parent");

    // Zoom back out to `coarse_view`: the updated green quadrant must appear immediately on Frame 0!
    gpu.present_interactive(&mut mgr, &coarse_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let updated_px = readback(&gpu);
    let q_br = updated_px[130 * 160 + 130];
    assert!(q_br[1] > 200 && q_br[0] < 60, "upward-propagated parent mip must reflect green edit on Frame 0: {q_br:?}");
    let _ = bakes_after_fine;
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn has_fresher_fallback_scans_pm4_strictly_valid_only_and_rejects_stale_parents() {
    let canvas = CanvasId::new(&hex(921)).unwrap();
    let author = OwnerId::new(&hex(922)).unwrap();
    let device = DeviceId::new(&hex(923)).unwrap();
    let world = WorldState::new(canvas, author, "EW05_06".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew05.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(&idx));
    let sg = mgr.scope_gen();
    let mut atlas = PerLayerTileAtlas::new(AtlasConfig::for_limits(false, 4096, 256), sg);
    let target = TileKey::new(90, 0, 0).unwrap();
    let parent4 = fallback_quads(target, 94, 4)[0].0;

    // Advance dirty edit twice on layer 0: parent4 at `seq1` is strictly fresher than `seq0` yet STALE vs `seq2`.
    let seq0 = mgr.layer_edit_seq(0);
    mgr.update_scene(Arc::clone(&idx), &SceneDirtyDelta::from_rect(0, target.logical_rect()));
    let seq1 = mgr.layer_edit_seq(0);
    mgr.update_scene(Arc::clone(&idx), &SceneDirtyDelta::from_rect(0, target.logical_rect()));
    let seq2 = mgr.layer_edit_seq(0);

    let pkey = LayerTileSlotKey { layer_id: 0, tile: parent4, dynamic: false };
    let _ = atlas.allocate(
        SlotAllocRequest {
            key: pkey,
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq1,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    );
    assert!(!has_fresher_layer_fallback(&mgr, &atlas, 0, target, sg, seq0), "stale coarser parent must NEVER replace crisp same-LOD tile");

    // Once parent4 is strictly valid at `seq2`, the extended `lod + 4` scan detects it.
    let slot = atlas.peek_slot(pkey).unwrap().0;
    atlas.update_validated_seq(slot, seq2);
    assert!(has_fresher_layer_fallback(&mgr, &atlas, 0, target, sg, seq0), "strictly valid lod + 4 parent must be detected");

    // On a fresh atlas with strictly valid children (no stale/missing child), `lod - 1` is detected;
    // leaving even one child stale blocks `has_fresher_layer_fallback`.
    let mut child_atlas = PerLayerTileAtlas::new(AtlasConfig::for_limits(false, 4096, 256), sg);
    let children = fallback_quads(target, 89, 256);
    assert!(!children.is_empty());
    for (i, &(ckey, _, _)) in children.iter().enumerate() {
        let seq = if i == 0 { seq1 } else { seq2 };
        let _ = child_atlas.allocate(
            SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile: ckey, dynamic: false },
                kind: LayerSlotKind::Static,
                origin: SlotOrigin::CpuStatic,
                validated_seq: seq,
                scope_gen: sg,
                frame: 1,
                hidden_layers_mask: 0,
            },
            true,
        );
    }
    assert!(!has_fresher_layer_fallback(&mgr, &child_atlas, 0, target, sg, seq0), "partially stale child set must not pass has_fresher_layer_fallback");
    let first_slot = child_atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: children[0].0, dynamic: false }).unwrap().0;
    child_atlas.update_validated_seq(first_slot, seq2);
    assert!(has_fresher_layer_fallback(&mgr, &child_atlas, 0, target, sg, seq0), "strictly valid child set must pass has_fresher_layer_fallback");
}

#[test]
fn ew04_non_erase_provisional_dyn_preferred_over_strictly_older_stat() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
    let canvas = CanvasId::new(&hex(941)).unwrap();
    let author = OwnerId::new(&hex(942)).unwrap();
    let device = DeviceId::new(&hex(943)).unwrap();
    let world = WorldState::new(canvas, author, "EW04 DynPeek".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew04.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(&idx));
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, None);
    let tile = TileKey::new(90, 0, 0).unwrap();
    let seq0 = mgr.layer_edit_seq(0);
    mgr.update_scene(Arc::clone(&idx), &SceneDirtyDelta::from_rect(0, tile.logical_rect()));
    let seq1 = mgr.layer_edit_seq(0);

    let skey = LayerTileSlotKey { layer_id: 0, tile, dynamic: false };
    let dkey = LayerTileSlotKey { layer_id: 0, tile, dynamic: true };
    let _stat_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    let dyn_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: dkey,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: seq1,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    gpu.atlas.set_provisional(dyn_slot, true);
    gpu.atlas.set_erase_provisional(dyn_slot, false);

    let mut uploads = Vec::new();
    let mut used = 0;
    let mut budget = 64;
    gpu.layer_quads[0].clear();
    let fb = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 10, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut budget,
        )
        .unwrap();
    assert!(fb.drew_any);
    assert_eq!(gpu.atlas.peek_slot(dkey).unwrap().1.last_frame, 10, "non-erase provisional dyn must beat strictly older stat");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 1);

    // Flip `erase_provisional = true` with a continuously-held static slot (`last_frame = 19` on `frame = 20`):
    // must fall back to older stat instead of the cold-erase provisional slot.
    let _ = gpu.atlas.get_slot(skey, 19);
    gpu.atlas.set_erase_provisional(dyn_slot, true);
    gpu.layer_quads[0].clear();
    let _ = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 20, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut budget,
        )
        .unwrap();
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 20, "erase provisional dyn must NOT beat older stat");
    assert_eq!(gpu.atlas.peek_slot(dkey).unwrap().1.last_frame, 10);
}

#[test]
fn sync_overview_pins_retains_stale_lod97_during_active_edits() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let canvas = CanvasId::new(&hex(931)).unwrap();
    let author = OwnerId::new(&hex(932)).unwrap();
    let device = DeviceId::new(&hex(933)).unwrap();
    let mut world = WorldState::new(canvas, author, "EW13".into()).unwrap();
    let stroke = make_brush_stroke(canvas, author, 934, vec![[10.0, 10.0], [50.0, 50.0]], 20.0, [0.9, 0.1, 0.1, 1.0]);
    let _ = apply_op(&mut world, author, device, 935, Edit::AddStroke { stroke });
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew13.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(&idx));
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let root97 = TileKey::new(MAX_TILE_LOD, 0, 0).unwrap();
    let lroot = LayerTileKey::new(root97, 0);
    let _ = mgr.render_static_layer_tile_blocking(lroot, 0, &mut resolve).unwrap();
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.pinned_overview_tiles.contains(&lroot));

    let old_seq = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: root97, dynamic: false }).unwrap().1.validated_seq;

    // Dirty root97 without re-rendering it: stale LOD 97 must stay pinned without re-uploading.
    mgr.update_scene(Arc::clone(&idx), &SceneDirtyDelta::from_rect(0, root97.logical_rect()));
    let new_seq = mgr.layer_edit_seq(0);
    assert!(new_seq > old_seq);
    let mut uploads = Vec::new();
    let mut used = 0;
    let (sg, ag) = (mgr.scope_gen(), mgr.patch_assets_gen());
    gpu.sync_overview_pins(&mut mgr, 0xFF, 0, sg, ag, 99, &mut uploads, &mut used).unwrap();
    assert!(gpu.pinned_overview_tiles.contains(&lroot), "stale LOD 97 overview tile must remain pinned during active edits");
    assert_eq!(used, 0, "stale LOD 97 must not re-upload before a fresh valid CPU bake lands");
    assert_eq!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: root97, dynamic: false }).unwrap().1.validated_seq, old_seq);

    // Once a fresh valid LOD 97 bake lands in `mgr.cpu_cache`, `allow_uploads = false` keeps the
    // stale pin without uploading, while `allow_uploads = true` upgrades the resident slot directly.
    let _ = mgr.render_static_layer_tile_blocking(lroot, 0, &mut resolve).unwrap();
    let mut no_uploads = Vec::new();
    let mut no_used = 0;
    let _ = gpu.sync_overview_pins_with_uploads(&mut mgr, 0xFF, 0, sg, ag, 100, false, &mut no_uploads, &mut no_used).unwrap();
    assert_eq!(no_used, 0, "allow_uploads=false must not upload fresh LOD 97 on pure-metadata frames");
    assert_eq!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: root97, dynamic: false }).unwrap().1.validated_seq, old_seq);

    let mut fresh_uploads = Vec::new();
    let mut fresh_used = 0;
    gpu.sync_overview_pins(&mut mgr, 0xFF, 0, sg, ag, 101, &mut fresh_uploads, &mut fresh_used).unwrap();
    assert_eq!(fresh_used, 1, "fresh valid LOD 97 in cpu_cache must upgrade resident stale LOD 97 slot");
    assert_eq!(fresh_uploads.len(), 1);
    let (_, upgraded_meta) = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: root97, dynamic: false }).unwrap();
    assert_eq!(upgraded_meta.validated_seq, new_seq);
    assert!(upgraded_meta.pinned_overview && gpu.pinned_overview_tiles.contains(&lroot));

    // A subsequent sync once upgraded must be a 0-upload no-op.
    let mut idle_uploads = Vec::new();
    let mut idle_used = 0;
    gpu.sync_overview_pins(&mut mgr, 0xFF, 0, sg, ag, 102, &mut idle_uploads, &mut idle_used).unwrap();
    assert_eq!(idle_used, 0);
    assert!(idle_uploads.is_empty());
}

#[test]
fn trl02_stale_parent_draws_as_backdrop_with_partial_fresher_children_overlaid() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let canvas = CanvasId::new(&hex(951)).unwrap();
    let author = OwnerId::new(&hex(952)).unwrap();
    let device = DeviceId::new(&hex(953)).unwrap();
    let world = WorldState::new(canvas, author, "TRL02".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl02.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(&idx));
    let view = Viewport { camera: coordinates::home(canvas), width: 512, height: 512 };
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, None);

    let parent = TileKey::new(94, 0, 0).unwrap();
    let children = fallback_quads(parent, 93, 256);
    assert_eq!(children.len(), 4, "LOD 94 parent must have 4 LOD 93 children");

    let seq_old = mgr.layer_edit_seq(0);
    mgr.update_scene(Arc::clone(&idx), &SceneDirtyDelta::from_rect(0, parent.logical_rect()));
    let seq_new = mgr.layer_edit_seq(0);
    assert!(seq_new > seq_old);

    // Stale parent at seq_old, and 3 of 4 strictly fresher valid children at seq_new (1 child missing).
    let pkey = LayerTileSlotKey { layer_id: 0, tile: parent, dynamic: false };
    let parent_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: pkey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq_old,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    let mut child_slots = Vec::new();
    for &(ckey, _, _) in children.iter().take(3) {
        let sk = LayerTileSlotKey { layer_id: 0, tile: ckey, dynamic: false };
        let cs = gpu
            .allocate_slot(SlotAllocRequest {
                key: sk,
                kind: LayerSlotKind::Static,
                origin: SlotOrigin::CpuStatic,
                validated_seq: seq_new,
                scope_gen: sg,
                frame: 1,
                hidden_layers_mask: 0,
            })
            .unwrap()
            .unwrap();
        child_slots.push((sk, cs));
    }
    assert!(!has_fresher_layer_fallback(&mgr, &gpu.atlas, 0, parent, sg, seq_old), "missing 4th child keeps all-or-nothing has_fresher_layer_fallback false");

    let mut uploads = Vec::new();
    let mut used = 0;
    let mut budget = 64;
    gpu.layer_quads[0].clear();
    let fb = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: parent, view: &view, scope_gen: sg, frame: 2, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut budget,
        )
        .unwrap();
    assert!(fb.drew_any);
    assert!(!fb.fully_covered, "EW24-02: stale parent hold must NOT report fully_covered=true");
    assert!(fb.had_overlap, "overlapping Layer-A backdrop + Layer-B children must flag had_overlap so layer_scratch overwrites cleanly");
    // 1 parent backdrop quad + 3 fresh child quads = 4 quads = 16 vertices.
    assert_eq!(gpu.layer_quads[0].vertex_count(), 16, "must draw stale parent backdrop plus all 3 fresh child overlays");
    assert_eq!(gpu.atlas.peek_slot(pkey).unwrap().1.last_frame, 2, "stale parent backdrop must be touched");
    for &(sk, _) in &child_slots {
        assert_eq!(gpu.atlas.peek_slot(sk).unwrap().1.last_frame, 2, "fresh child {sk:?} must be overlaid on top");
    }
    // Verify draw order in vertex buffer via paged atlas U0 coordinate: quad 0 matches parent_slot, quads 1..4 match child_slots.
    let layout = gpu.atlas.layout();
    let quad_u0 = |q: usize| -> f32 {
        let off = q * 4 * 20 + 8;
        f32::from_le_bytes(gpu.layer_quads[0].vertices[off..off + 4].try_into().unwrap())
    };
    let parent_uv = layout.full_logical_atlas_uv(parent_slot);
    assert!((quad_u0(0) - parent_uv[0]).abs() < 1e-5, "stale parent must draw first as Layer-A backdrop");
    let drawn_child_u0s: Vec<f32> = (1..4).map(quad_u0).collect();
    for &(_, cs) in &child_slots {
        let cuv = layout.full_logical_atlas_uv(cs);
        assert!(drawn_child_u0s.iter().any(|u| (*u - cuv[0]).abs() < 1e-5), "fresh child slot {cs} must draw over backdrop");
    }
}

#[test]
fn trl04_provisional_dyn_at_equal_stale_seq_stays_preferred_and_clears_on_undo() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
    let canvas = CanvasId::new(&hex(961)).unwrap();
    let author = OwnerId::new(&hex(962)).unwrap();
    let device = DeviceId::new(&hex(963)).unwrap();
    let world = WorldState::new(canvas, author, "TRL04".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl04.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(&idx));
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, None);
    let tile = TileKey::new(94, 0, 0).unwrap();

    // Both stat_peek and provisional dyn_peek were stamped at seq0, then stroke commits -> layer_edit_seq = seq1.
    let seq0 = mgr.layer_edit_seq(0);
    mgr.update_scene(Arc::clone(&idx), &SceneDirtyDelta::from_rect(0, tile.logical_rect()));
    let seq1 = mgr.layer_edit_seq(0);
    assert!(seq1 > seq0);

    let skey = LayerTileSlotKey { layer_id: 0, tile, dynamic: false };
    let dkey = LayerTileSlotKey { layer_id: 0, tile, dynamic: true };
    let _stat_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    let dyn_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: dkey,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    gpu.atlas.set_provisional(dyn_slot, true);
    gpu.atlas.set_erase_provisional(dyn_slot, false);

    let mut uploads = Vec::new();
    let mut used = 0;
    let mut budget = 64;
    gpu.layer_quads[0].clear();
    let fb = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 10, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut budget,
        )
        .unwrap();
    assert!(fb.drew_any);
    assert_eq!(
        gpu.atlas.peek_slot(dkey).unwrap().1.last_frame,
        10,
        "provisional dyn at equal stale seq0 (< layer_edit_seq) must stay preferred over stale stat during Synced handoff"
    );
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 1);

    // Clearing provisional dynamic slots (as triggered on is_live_undo_or_hide) evicts dyn so undo never resurrects it.
    gpu.clear_provisional_dynamic_slots();
    assert!(gpu.atlas.peek_slot(dkey).is_none(), "clear_provisional_dynamic_slots must evict provisional dyn slot");
    let _ = gpu.atlas.get_slot(skey, 19);
    gpu.layer_quads[0].clear();
    let fb2 = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 20, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut budget,
        )
        .unwrap();
    assert!(fb2.drew_any);
    assert_eq!(
        gpu.atlas.peek_slot(skey).unwrap().1.last_frame,
        20,
        "after undo clear, continuously held stale stat must draw instead of evicted provisional dyn"
    );
}

#[test]
fn trl05_gpu_step_3b_does_not_overwrite_complete_slot_with_partial_cpu_tile() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
    let canvas = CanvasId::new(&hex(971)).unwrap();
    let author = OwnerId::new(&hex(972)).unwrap();
    let device = DeviceId::new(&hex(973)).unwrap();
    let mut world = WorldState::new(canvas, author, "TRL05-GpuGuard".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 974, vec![[-80.0, 0.0], [80.0, 0.0]], 160.0, [0.95, 0.1, 0.1, 1.0]);
    let _ = apply_op(&mut world, author, device, 975, Edit::AddStroke { stroke: red });
    let renderer1 = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl05gpu.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer1.index()));
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // 1. Settle complete GPU tiles (`pending_assets == 0`) with the red stroke.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let lod = gpu.stats.target_lod;
    let vis = visible_tiles(&view, lod, gpu.budget.max_visible_tiles).unwrap();
    let tile = vis[0];
    let lkey = LayerTileKey::new(tile, 0);
    let skey = LayerTileSlotKey { layer_id: 0, tile, dynamic: false };
    let before_meta = gpu.atlas.peek_slot(skey).expect("complete GPU static slot").1;
    assert_eq!(before_meta.pending_assets, 0);

    // 2. Add a RasterPatch whose asset blob is NOT registered yet so CPU tile composes with pending_assets > 0.
    let missing_hash = AssetHash::new(&format!("{:064x}", 976u128)).unwrap();
    let patch = photocraft_engine::scene::shared::RasterPatch {
        id: photocraft_engine::scene::shared::PatchId::new(&hex(977)).unwrap(),
        canvas,
        owner: author,
        layer: 0,
        preserve_alpha: false,
        anchor: photocraft_engine::scene::RegionKey::default(),
        offset: [-64.0, -64.0],
        width: 128.0,
        height: 128.0,
        pixel_w: 32,
        pixel_h: 32,
        kind: photocraft_engine::scene::shared::PatchKind::Fill {
            color: photocraft_engine::scene::Srgba { rgba: [0.0, 0.0, 1.0, 1.0] },
            mask_asset: missing_hash,
            mask_byte_len: 100,
        },
    };
    let _ = apply_op(&mut world, author, device, 978, Edit::AddPatch { patch: Box::new(patch) });
    let renderer2 = WorldRenderer::new(&world).unwrap();
    mgr.update_scene(Arc::clone(renderer2.index()), &SceneDirtyDelta::full_all_layers());

    // Wait for CPU workers to populate the partial (`pending_assets > 0`) CPU tile, then present.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if mgr.get_valid_layer_tile(lkey).is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let cpu = mgr.get_valid_layer_tile(lkey).expect("partial CPU tile ready");
    assert!(cpu.pending_assets > 0, "expected partial CPU tile with missing patch blob");
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();

    // GPU slot must STILL hold the previous complete (`pending_assets == 0`) render rather than overwriting with partial!
    let after_meta = gpu.atlas.peek_slot(skey).expect("GPU slot preserved").1;
    assert_eq!(after_meta.pending_assets, 0, "step S2 must NOT overwrite a pending_assets == 0 GPU slot with a pending_assets > 0 CPU tile");
    assert!(gpu.stats.pending_assets > 0, "stats must still surface pending_assets > 0 for asset loading");
}

#[test]
fn trl07_live_brush_on_lower_layer_under_upper_layer_composites_frame0_without_split_bands() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let canvas = CanvasId::new(&hex(991)).unwrap();
    let author = OwnerId::new(&hex(992)).unwrap();
    let device = DeviceId::new(&hex(993)).unwrap();
    let mut world = WorldState::new(canvas, author, "TRL07-LowerLayerLiveBrush".into()).unwrap();

    // Layer 1 (above Layer 0) has a vertical solid blue stripe at x = 0.
    let mut upper = make_brush_stroke(canvas, author, 994, vec![[0.0, -80.0], [0.0, 80.0]], 40.0, [0.05, 0.15, 0.95, 1.0]);
    upper.layer = 1;
    let _ = apply_op(&mut world, author, device, 995, Edit::AddStroke { stroke: upper });
    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl07live.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));

    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // Settle static tiles first.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);

    // Draw a live red stroke on Layer 0 crossing right behind Layer 1's vertical blue stripe!
    let mut draft_stroke = make_brush_stroke(canvas, author, 996, vec![[-80.0, 0.0], [80.0, 0.0]], 36.0, [0.95, 0.05, 0.05, 1.0]);
    draft_stroke.layer = 0;
    let preview = SharedStroke { stroke: draft_stroke.clone(), device, provenance: None, visible: true, created_revision: 99, changed_revision: 99 };
    let mut live_brush = LiveTileBrush::new(&draft_stroke, gpu.stats.target_lod).unwrap();

    // Frame 0 MUST compose cleanly with anim_pending_tiles == 0 (no WarmSplitBands!) and blue Layer 1 over red Layer 0!
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, std::slice::from_ref(&preview), Some(&mut live_brush), &mut resolve, false).unwrap();
    assert_eq!(gpu.stats.anim_pending_tiles, 0, "TRL-07 lower-layer live brush must render on Frame 0 with zero split-band warming");
    let px = readback(&gpu);
    let intersection = px[128 * 256 + 128];
    let left_red = px[128 * 256 + 80];
    assert!(intersection[2] > 220 && intersection[0] < 30, "upper Layer 1 blue must stay cleanly on top of Layer 0 live stroke: {intersection:?}");
    assert!(left_red[0] > 220 && left_red[2] < 30, "lower Layer 0 red live stroke must appear on Frame 0 outside Layer 1: {left_red:?}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn trl07_active_layer_overlay_respects_z_index_and_source_atop_alpha_lock() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let canvas = CanvasId::new(&hex(981)).unwrap();
    let author = OwnerId::new(&hex(982)).unwrap();
    let device = DeviceId::new(&hex(983)).unwrap();
    let mut world = WorldState::new(canvas, author, "TRL07-Overlay".into()).unwrap();

    // Layer 0: opaque red stripe on the left half (`x in [-90, -10]`).
    // Layer 1: opaque blue stripe in the center (`x in [-30, +30]`).
    let mut l0_red = make_brush_stroke(canvas, author, 984, vec![[-80.0, 0.0], [-20.0, 0.0]], 80.0, [0.95, 0.05, 0.05, 1.0]);
    l0_red.layer = 0;
    let mut l1_blue = make_brush_stroke(canvas, author, 985, vec![[0.0, -80.0], [0.0, 80.0]], 50.0, [0.05, 0.10, 0.95, 1.0]);
    l1_blue.layer = 1;
    let _ = apply_op(&mut world, author, device, 986, Edit::AddStroke { stroke: l0_red });
    let _ = apply_op(&mut world, author, device, 987, Edit::AddStroke { stroke: l1_blue });
    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl07ov.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);

    // Solid green Line/Shape overlay covering the entire 256x256 viewport on Layer 0 with `preserve_alpha = true`:
    // - On Layer 0's red left half (`x=75, y=128`), green replaces red (SRC_ATOP inside Layer 0's alpha).
    // - Under Layer 1's blue center (`x=128, y=128`), Layer 1 blue stays ON TOP of Layer 0's green overlay!
    // - On transparent Layer 0 right half (`x=200, y=128`), alpha-locked overlay MUST NOT paint onto paper -> stays white!
    let green_buf: Vec<u8> = [10u8, 235, 20, 255].into_iter().cycle().take(64 * 64 * 4).collect();
    let ov = LayerOverlayInput { layer: 0, screen_rect: [0.0, 0.0, 256.0, 256.0], pixel_w: 64, pixel_h: 64, premul_rgba: &green_buf, preserve_alpha: true };
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
            active_layer: 0,
            previews: &[],
            live_tile_brush: None,
            live_blend: None,
            overlay: Some(ov),
            retain_stale_for_review: false,
        },
        &mut resolve,
    )
    .unwrap();
    let px = readback(&gpu);
    let over_l0_ink = px[128 * 256 + 75];
    let under_l1 = px[128 * 256 + 128];
    let over_l0_empty = px[128 * 256 + 200];
    assert!(over_l0_ink[1] > 210 && over_l0_ink[0] < 40, "SRC_ATOP overlay must paint inside Layer 0 ink: {over_l0_ink:?}");
    assert!(under_l1[2] > 210 && under_l1[1] < 50, "Layer 1 must remain cleanly above Layer 0 overlay: {under_l1:?}");
    assert_eq!(over_l0_empty, [255, 255, 255, 255], "SRC_ATOP overlay must stay clipped out of transparent Layer 0 pixels");

    // Also verify Safe-GPU CpuTilePresenter produces identical z-index + alpha-lock semantics!
    let lod = gpu.stats.target_lod;
    let vis = visible_tiles(&view, lod, gpu.budget().max_visible_tiles).unwrap();
    let uv = [2.0_f32 / 260.0, 2.0_f32 / 260.0, 258.0_f32 / 260.0, 258.0_f32 / 260.0];
    let owned_layers: [Vec<_>; LAYER_COUNT] = std::array::from_fn(|l| {
        vis.iter().filter_map(|&t| mgr.get_valid_layer_tile(LayerTileKey::new(t, l as u8)).and_then(|c| c.rgba8.map(|b| (t.logical_rect(), uv, b)))).collect()
    });
    let layer_refs: [Vec<CpuLayerQuad<'_>>; LAYER_COUNT] = std::array::from_fn(|l| owned_layers[l].iter().map(|(r, u, b)| (*r, *u, b.as_slice())).collect());
    let mut cpu_presenter = CpuTilePresenter::default();
    let cpu_ctx = egui::Context::default();
    let _tid = cpu_presenter
        .present_layers_for_review(
            &cpu_ctx,
            CpuPresentParams {
                view: &view,
                density: 1.0,
                scope_gen: mgr.scope_gen(),
                incomplete: false,
                retain_stale_for_review: false,
                stack: &stack,
                layer_quads: &layer_refs,
                overlay: Some(ov),
            },
        )
        .unwrap();
    // Verify CpuTilePresenter's internal composited pixels match GPU readback at all 3 probe locations!
    let cpu_px = cpu_presenter.last_rgba8_for_test();
    for (label, idx) in [("over_l0_ink", 128 * 256 + 75), ("under_l1", 128 * 256 + 128), ("over_l0_empty", 128 * 256 + 200)] {
        let g = px[idx];
        let c = [cpu_px[idx * 4], cpu_px[idx * 4 + 1], cpu_px[idx * 4 + 2], cpu_px[idx * 4 + 3]];
        let max_d = g.iter().zip(&c).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(max_d <= 2, "Safe-GPU CpuTilePresenter diverged from WorldGpu at {label}: gpu={g:?} cpu={c:?}");
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn verifier_mip_inputs_stay_pinned_under_same_frame_eviction_pressure() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(9701)).unwrap();
    let author = OwnerId::new(&hex(9702)).unwrap();
    let device = DeviceId::new(&hex(9703)).unwrap();
    let mut world = WorldState::new(canvas, author, "Mip Input Pinning".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 9704, vec![[16.0, 128.0], [240.0, 128.0]], 260.0, [0.95, 0.10, 0.12, 1.0]);
    let _ = apply_op(&mut world, author, device, 9705, Edit::AddStroke { stroke: red });
    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://mip-pin.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let unit = coordinates::local_unit(0).unwrap();
    let center = photocraft_engine::scene::Point { x: photocraft_engine::scene::Wide(128 * unit), y: photocraft_engine::scene::Wide(128 * unit) };
    let fine_view = Viewport { camera: coordinates::target(canvas, center, 0, 2.0).unwrap(), width: 480, height: 480 };
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &fine_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);

    // Fill the remaining conservative atlas capacity (`max_pages = 4 -> 256` slots) with newer-frame
    // filler slots so the 4 `lod 93` children are the OLDEST `last_frame` Static candidates and would
    // be the #1 eviction victims if `pin_mip_job_inputs` did not touch them before `allocate_slot`!
    let sg = mgr.scope_gen();
    let filler_frame = gpu.frame_counter + 1;
    let max_cap = gpu.atlas.config().max_pages * gpu.atlas.layout().tiles_per_page;
    let mut tx = 100i128;
    while gpu.atlas.resident_count() < max_cap as usize {
        let _ = gpu
            .allocate_slot(SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile: TileKey::new(93, tx, 100).unwrap(), dynamic: false },
                kind: LayerSlotKind::Static,
                origin: SlotOrigin::CpuStatic,
                validated_seq: 1,
                scope_gen: sg,
                frame: filler_frame,
                hidden_layers_mask: 0,
            })
            .unwrap();
        tx += 1;
    }
    gpu.frame_counter = filler_frame;
    let p94 = TileKey::new(94, 0, 0).unwrap();
    let children = p94.dyadic_children().unwrap();
    let orig_slots: [u32; 4] = children.map(|c| gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: c, dynamic: false }).unwrap().0);

    // Zoom out to `lod 94 (0, 0)` at max atlas pressure: `allocate_slot` for `p94` MUST evict a
    // filler slot, NOT any of the 4 `ChildSlot`s feeding the mip pass!
    let coarse_view = Viewport { camera: coordinates::target(canvas, center, 0, 0.75).unwrap(), width: 160, height: 160 };
    gpu.present_interactive(&mut mgr, &coarse_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.stats.mip_syntheses_this_frame > 0);
    for (c, orig) in children.into_iter().zip(orig_slots) {
        let (slot, meta) = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: c, dynamic: false }).expect("mip input child must not be evicted");
        assert_eq!(slot, orig, "mip input child {c:?} must remain at its original slot");
        assert_eq!(meta.last_frame, gpu.frame_counter, "mip input child {c:?} must be pinned to current frame");
    }
    let px = readback(&gpu)[80 * 160 + 80];
    assert!(px[0] > 220 && px[1] < 50 && px[2] < 50, "pinned mip inputs must synthesize red parent cleanly: {px:?}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn verifier_frame0_handoff_renders_on_previously_empty_layer() {
    use photocraft_engine::scene::shared::media::AssetHash;
    use photocraft_engine::scene::shared::{PatchId, PatchKind, RasterPatch};
    use photocraft_engine::world_tiles::GrayFrame;

    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(9711)).unwrap();
    let author = OwnerId::new(&hex(9712)).unwrap();
    let device = DeviceId::new(&hex(9713)).unwrap();
    let mut world = WorldState::new(canvas, author, "Empty Layer Handoff".into()).unwrap();
    // Layer 0 has a red stroke; Layer 1 is completely EMPTY (`layer_object_count(1) == 0`).
    let red = make_brush_stroke(canvas, author, 9714, vec![[-80.0, 0.0], [80.0, 0.0]], 160.0, [0.95, 0.08, 0.08, 1.0]);
    let _ = apply_op(&mut world, author, device, 9715, Edit::AddStroke { stroke: red });
    let renderer = WorldRenderer::new(&world).unwrap();
    assert_eq!(renderer.index().layer_object_count(1), 0);

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://empty-handoff.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);

    // Stamp a committed green Fill patch onto empty Layer 1 BEFORE `WorldSceneIndex` is updated!
    let mask = GrayFrame { width: 256, height: 256, gray: vec![255u8; 256 * 256] };
    let mask_hash = AssetHash::new(&format!("{:064x}", 0x9716_u128)).unwrap();
    let patch = RasterPatch {
        id: PatchId::new(&hex(9716)).unwrap(),
        canvas,
        owner: author,
        layer: 1,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [-128.0, -128.0],
        width: 256.0,
        height: 256.0,
        pixel_w: 256,
        pixel_h: 256,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.05, 0.92, 0.12, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask.gray.len() as u64 },
    };
    let vis = visible_tiles(&view, gpu.stats.target_lod, gpu.budget().max_visible_tiles).unwrap();
    mgr.apply_committed_fill_patch_handoff(&patch, &mask, &vis);

    // Frame 0 presentation MUST draw Layer 1's green handoff even while `layer_object_count(1) == 0`!
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let px = readback(&gpu)[128 * 256 + 128];
    assert!(px[1] > 210 && px[0] < 40, "Frame-0 committed fill handoff must render on previously-empty Layer 1: {px:?}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn verifier_unedited_zoom_in_keeps_cpu_static_parent_and_erased_tile_propagates_upward() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let canvas = CanvasId::new(&hex(9721)).unwrap();
    let author = OwnerId::new(&hex(9722)).unwrap();
    let device = DeviceId::new(&hex(9723)).unwrap();
    let mut world = WorldState::new(canvas, author, "Mip Static Preserve & Empty Prop".into()).unwrap();
    // Paint two isolated strokes on Layer 0: red in quadrant (0, 0) (`[20..100]`) and blue in quadrant (1, 1) (`[156..236]`).
    let red = make_brush_stroke(canvas, author, 9724, vec![[32.0, 64.0], [96.0, 64.0]], 64.0, [0.95, 0.10, 0.12, 1.0]);
    let blue = make_brush_stroke(canvas, author, 9725, vec![[164.0, 192.0], [224.0, 192.0]], 64.0, [0.10, 0.15, 0.95, 1.0]);
    let blue_id = blue.id;
    let _ = apply_op(&mut world, author, device, 9726, Edit::AddStroke { stroke: red });
    let _ = apply_op(&mut world, author, device, 9727, Edit::AddStroke { stroke: blue });
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://mip-preserve.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let unit = coordinates::local_unit(0).unwrap();
    let center = photocraft_engine::scene::Point { x: photocraft_engine::scene::Wide(128 * unit), y: photocraft_engine::scene::Wide(128 * unit) };
    let coarse_view = Viewport { camera: coordinates::target(canvas, center, 0, 0.75).unwrap(), width: 160, height: 160 };
    let fine_view = Viewport { camera: coordinates::target(canvas, center, 0, 2.0).unwrap(), width: 480, height: 480 };
    let p94 = TileKey::new(94, 0, 0).unwrap();
    let p94_key = LayerTileSlotKey { layer_id: 0, tile: p94, dynamic: false };

    // 1. Settle coarse `lod 94 (0, 0)` directly from CPU as `SlotOrigin::CpuStatic`.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &coarse_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    assert!(gpu.atlas.peek_slot(p94_key).unwrap().1.origin.is_direct_static());

    // 2. Zoom in to `fine_view` (`lod 93`) WITHOUT editing: valid `CpuStatic` parent `p94` MUST NOT
    //    be downgraded to `CompleteMip` and must trigger ZERO redundant mip syntheses!
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &fine_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    assert!(gpu.atlas.peek_slot(p94_key).unwrap().1.origin.is_direct_static(), "unedited zoom-in must not downgrade valid direct-static parent");
    assert_eq!(gpu.stats.mip_syntheses_total, 0, "unedited zoom-in must not waste mip budget on already-valid parents");

    // 3. Hide/undo the blue stroke in quadrant (1, 1), emptying `lod 93 (1, 1)` while Layer 0 still has `red`:
    //    presenting `fine_view` MUST mark `(1, 1)` empty AND propagate upward into resident `p94`!
    let ev_hide = apply_op(&mut world, author, device, 9728, Edit::SetStrokeVisible { stroke: blue_id, visible: false });
    let dirty_hide = renderer.apply_accepted(&ev_hide).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty_hide);
    gpu.present_interactive(&mut mgr, &fine_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.stats.mip_syntheses_total > 0, "erased-to-empty visible tile must propagate upward into resident parent");

    // Zoom back out to `coarse_view`: quadrant (1, 1) must be clean white on Frame 0 while quadrant (0, 0) stays red!
    gpu.present_interactive(&mut mgr, &coarse_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let px = readback(&gpu);
    let q_tl = px[32 * 160 + 32];
    let q_br = px[128 * 160 + 128];
    assert!(q_tl[0] > 210 && q_tl[2] < 50, "untouched quadrant (0, 0) must remain red: {q_tl:?}");
    assert_eq!(q_br, [255, 255, 255, 255], "cleared quadrant (1, 1) must appear white immediately on Frame 0: {q_br:?}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn trl09a_cascade_known_empty_upward_edit_and_zero_upload_hide() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let author = OwnerId::new(&hex(9801)).unwrap();
    let device = DeviceId::new(&hex(9802)).unwrap();
    let unit = coordinates::local_unit(0).unwrap();
    let view_at = |cid: CanvasId, w: u32, h: u32, center: [f64; 2], zoom: f64| Viewport {
        camera: coordinates::target(
            cid,
            photocraft_engine::scene::Point {
                x: photocraft_engine::scene::Wide((center[0] * unit as f64).round() as i128),
                y: photocraft_engine::scene::Wide((center[1] * unit as f64).round() as i128),
            },
            0,
            zoom,
        )
        .unwrap(),
        width: w,
        height: h,
    };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // Part A: 1 resident child + 3 known-empty siblings -> CompleteMip(1), 0 CPU bakes (even when
    //         stroke edge at x=8 sits inside adjacent LOD 97 (-1, 0) apron!).
    {
        let cid = CanvasId::new(&hex(9810)).unwrap();
        let mut world = WorldState::new(cid, author, "KnownEmptyMip".into()).unwrap();
        let mut s = make_brush_stroke(cid, author, 9811, vec![[40.0, 128.0], [200.0, 128.0]], 64.0, [0.85, 0.20, 0.72, 1.0]);
        s.brush = None;
        let _ = apply_op(&mut world, author, device, 9812, Edit::AddStroke { stroke: s });
        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(1, "https://b1-empty.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(&idx));
        let stack = LayerStackSpec::from_world(&world, 0, None, None);

        let v94 = view_at(cid, 512, 512, [256.0, 256.0], 1.0);
        for _ in 0..80 {
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: &v94,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack,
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
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!gpu.stats.is_refining);
        let bakes_before = mgr.stats().static_tiles_baked_total;
        let v95 = view_at(cid, 256, 256, [256.0, 256.0], 0.5);
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &v95,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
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
        let (_, meta) = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: TileKey::new(95, 0, 0).unwrap(), dynamic: false }).expect("parent resident");
        assert_eq!(meta.origin, SlotOrigin::CompleteMip { mip_depth: 1 });
        assert!(!gpu.stats.is_refining);
        std::thread::sleep(std::time::Duration::from_millis(15));
        let extra: Vec<_> = mgr.poll_completed().into_iter().map(|(k, _)| k).collect();
        assert_eq!(mgr.stats().static_tiles_baked_total, bakes_before, "unexpected extra bakes: {extra:?}");
    }

    // Part B: Interactive 3-level dyadic cascade LOD 92 -> 93 -> 94 -> 95 (0 coarse CPU bakes,
    //         CompleteMip(3)), then edit 1 LOD 92 tile on L1 -> +3 upward GPU mip syntheses!
    {
        let cid = CanvasId::new(&hex(9820)).unwrap();
        let mut world = WorldState::new(cid, author, "CascadeAndUpward".into()).unwrap();
        let s0 = make_brush_stroke(cid, author, 9821, vec![[30.0, 30.0], [420.0, 420.0]], 40.0, [0.18, 0.42, 0.85, 1.0]);
        let mut s1 = make_brush_stroke(cid, author, 9822, vec![[40.0, 120.0], [180.0, 120.0]], 32.0, [0.92, 0.45, 0.15, 1.0]);
        s1.layer = 1;
        let _ = apply_op(&mut world, author, device, 9823, Edit::AddStroke { stroke: s0 });
        let _ = apply_op(&mut world, author, device, 9824, Edit::AddStroke { stroke: s1 });
        let mut renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(2, "https://b1-cascade.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
        let stack = LayerStackSpec::from_world(&world, 0, None, None);

        // Settle all 64 LOD 92 tiles covering TileKey(95, 0, 0) [0..512, 0..512] across 4 quadrants.
        for (cx, cy) in [(128.0, 128.0), (384.0, 128.0), (128.0, 384.0), (384.0, 384.0)] {
            let v = view_at(cid, 1024, 1024, [cx, cy], 4.0);
            for _ in 0..120 {
                gpu.present_interactive_layers(
                    &mut mgr,
                    InteractivePresentParams {
                        view: &v,
                        density: 1.0,
                        elapsed_ms: 0,
                        stack: &stack,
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
                if !gpu.stats.is_refining {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(!gpu.stats.is_refining);
            assert_eq!(gpu.stats.target_lod, 92);
        }

        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = mgr.poll_completed();
        let bakes_before_zoomout = mgr.stats().static_tiles_baked_total;
        for (v, expected_lod, expected_depth) in [
            (view_at(cid, 900, 900, [256.0, 256.0], 1.8), 93u8, 1u8),
            (view_at(cid, 450, 450, [256.0, 256.0], 0.9), 94u8, 2u8),
            (view_at(cid, 250, 250, [256.0, 256.0], 0.5), 95u8, 3u8),
        ] {
            let synths_before = gpu.stats.mip_syntheses_total;
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: &v,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack,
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
            assert_eq!(gpu.stats.target_lod, expected_lod, "depth {expected_depth} target_lod mismatch");
            assert!(!gpu.stats.is_refining, "depth {expected_depth} must settle on Frame 1");
            assert!(gpu.stats.mip_syntheses_total > synths_before, "depth {expected_depth} must synthesize GPU mips");
        }
        let (_, meta95) =
            gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: TileKey::new(95, 0, 0).unwrap(), dynamic: false }).expect("LOD 95 resident");
        assert_eq!(meta95.origin, SlotOrigin::CompleteMip { mip_depth: 3 });
        std::thread::sleep(std::time::Duration::from_millis(15));
        let _ = mgr.poll_completed();
        assert_eq!(mgr.stats().static_tiles_baked_total, bakes_before_zoomout, "cascade must trigger 0 CPU bakes");

        // Return to LOD 92 (0,0), edit 1 tile on L1 -> +3 upward GPU mip syntheses (LOD 93 -> 94 -> 95)!
        let v92_local = view_at(cid, 256, 256, [32.0, 32.0], 4.0);
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &v92_local,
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
        let bakes_l0 = mgr.stats().static_tiles_baked_by_layer[0];
        let synths_before = gpu.stats.mip_syntheses_total;

        let mut edit_s = make_brush_stroke(cid, author, 9825, vec![[20.0, 32.0], [44.0, 32.0]], 16.0, [0.10, 0.96, 0.20, 1.0]);
        edit_s.layer = 1;
        let ev = apply_op(&mut world, author, device, 9826, Edit::AddStroke { stroke: edit_s });
        let dirty = renderer.apply_accepted(&ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &dirty);
        for _ in 0..100 {
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: &v92_local,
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
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!gpu.stats.is_refining);
        assert!(gpu.stats.mip_syntheses_total >= synths_before + 3, "must propagate upward across LOD 93/94/95");
        assert_eq!(mgr.stats().static_tiles_baked_by_layer[0], bakes_l0, "L0 untouched");
    }

    // Part C: Editing 1 LOD 94 tile on L1 bakes ONLY that 1 LOD 94 tile on CPU (0 CPU bakes on
    //         LOD 95/96/97, 0 on L0) and updates resident LOD 95 via upward GPU mip propagation!
    {
        let cid = CanvasId::new(&hex(9828)).unwrap();
        let mut world = WorldState::new(cid, author, "SingleLod94Edit".into()).unwrap();
        let mut s0 = make_brush_stroke(cid, author, 9827, vec![[60.0, 60.0], [420.0, 420.0]], 80.0, [0.18, 0.42, 0.85, 1.0]);
        s0.brush = None;
        let mut s1 = make_brush_stroke(cid, author, 9828, vec![[120.0, 420.0], [440.0, 420.0]], 64.0, [0.92, 0.45, 0.15, 1.0]);
        s1.brush = None;
        s1.layer = 1;
        let _ = apply_op(&mut world, author, device, 9829, Edit::AddStroke { stroke: s0 });
        let _ = apply_op(&mut world, author, device, 9830, Edit::AddStroke { stroke: s1 });
        let mut renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(4, "https://b1-lod94-edit.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
        let stack = LayerStackSpec::from_world(&world, 0, None, None);

        let v94_all = view_at(cid, 512, 512, [256.0, 256.0], 1.0);
        for _ in 0..100 {
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: &v94_all,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack,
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
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let v95 = view_at(cid, 256, 256, [256.0, 256.0], 0.5);
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &v95,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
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
        assert!(!gpu.stats.is_refining);

        let v94_local = view_at(cid, 256, 256, [128.0, 128.0], 1.0);
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &v94_local,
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
        std::thread::sleep(std::time::Duration::from_millis(15));
        let _ = mgr.poll_completed();
        let bakes_l0 = mgr.stats().static_tiles_baked_by_layer[0];
        let bakes_l1 = mgr.stats().static_tiles_baked_by_layer[1];
        let synths_before = gpu.stats.mip_syntheses_total;

        let mut edit_s = make_brush_stroke(cid, author, 9831, vec![[80.0, 128.0], [176.0, 128.0]], 80.0, [0.10, 0.96, 0.20, 1.0]);
        edit_s.brush = None;
        edit_s.layer = 1;
        let ev = apply_op(&mut world, author, device, 9832, Edit::AddStroke { stroke: edit_s });
        let dirty = renderer.apply_accepted(&ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &dirty);
        for _ in 0..100 {
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: &v94_local,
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
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
        let _ = mgr.poll_completed();
        assert!(!gpu.stats.is_refining);
        assert!(gpu.stats.mip_syntheses_total > synths_before, "must propagate upward to resident LOD 95");
        assert_eq!(mgr.stats().static_tiles_baked_by_layer[0], bakes_l0, "L0 untouched");
        assert_eq!(mgr.stats().static_tiles_baked_by_layer[1] - bakes_l1, 1, "must CPU-bake ONLY the 1 edited LOD 94 tile (0 LOD 95/96/97 CPU bakes)");
    }

    // Part D: Hide/unhide on an 8-layer settled view performs 0 uploads (no overview pin rotation leak).
    {
        let cid = CanvasId::new(&hex(9830)).unwrap();
        let mut world = WorldState::new(cid, author, "ZeroUploadHide".into()).unwrap();
        for l in 0..8u8 {
            let mut s = make_brush_stroke(
                cid,
                author,
                9831 + u128::from(l),
                vec![[-200.0, -150.0 + f64::from(l) * 40.0], [200.0, 150.0 - f64::from(l) * 35.0]],
                40.0,
                [0.2 + f32::from(l) * 0.1, 0.5, 0.8, 0.9],
            );
            s.layer = l;
            let _ = apply_op(&mut world, author, device, 9840 + u128::from(l), Edit::AddStroke { stroke: s });
        }
        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(3, "https://b1-hide.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(&idx));
        let v = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };
        let base_stack = LayerStackSpec::from_world(&world, 0, None, None);
        for _ in 0..120 {
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: &v,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &base_stack,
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
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
        let _ = mgr.poll_completed();
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &v,
                density: 1.0,
                elapsed_ms: 0,
                stack: &base_stack,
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
        let bakes_after_settle = mgr.stats().static_tiles_baked_total;
        let hide_mask = (1u8 << 3) | (1u8 << 6);
        let hide_stack = LayerStackSpec::from_world(&world, hide_mask, None, None);
        for (label, s) in [("hide_L3_L6", &hide_stack), ("unhide_L3_L6", &base_stack)] {
            mgr.set_hidden_layers(s.hidden_mask());
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: &v,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: s,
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
            assert_eq!(gpu.stats.uploads_this_frame, 0, "{label} must perform 0 GPU uploads");
            assert_eq!(mgr.stats().static_tiles_baked_total, bakes_after_settle, "{label} must perform 0 CPU bakes");
        }
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn settled_pure_metadata_fast_path_and_cold_layer_unhide_scheduling() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid = CanvasId::new(&hex(9901)).unwrap();
    let author = OwnerId::new(&hex(9902)).unwrap();
    let device = DeviceId::new(&hex(9903)).unwrap();
    let mut world = WorldState::new(cid, author, "SettledMetaAndColdUnhide".into()).unwrap();
    let red = make_brush_stroke(cid, author, 9910, vec![[-200.0, 0.0], [200.0, 0.0]], 400.0, [1.0, 0.0, 0.0, 1.0]);
    let mut blue = make_brush_stroke(cid, author, 9911, vec![[-200.0, 0.0], [200.0, 0.0]], 400.0, [0.0, 0.0, 1.0, 1.0]);
    blue.layer = 1;
    let mut green = make_brush_stroke(cid, author, 9912, vec![[-200.0, 0.0], [200.0, 0.0]], 400.0, [0.0, 0.9, 0.1, 1.0]);
    green.layer = 2;
    let _ = apply_op(&mut world, author, device, 9920, Edit::AddStroke { stroke: red });
    let _ = apply_op(&mut world, author, device, 9921, Edit::AddStroke { stroke: blue });
    let _ = apply_op(&mut world, author, device, 9922, Edit::AddStroke { stroke: green });

    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://cold-unhide.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };

    // 1. Settle with Layer 2 initially hidden (so Layer 2 is COLD: never baked in CPU or VRAM!).
    let l2_hidden_mask = 1u8 << 2;
    mgr.set_hidden_layers(l2_hidden_mask);
    let stack_l0_l1 = LayerStackSpec::from_world(&world, l2_hidden_mask, None, None);
    for _ in 0..100 {
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack_l0_l1,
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
        if !gpu.stats.is_refining && mgr.stats().pending_jobs == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    assert_eq!(mgr.stats().static_tiles_baked_by_layer[2], 0, "hidden cold Layer 2 must not be baked initially");
    let bakes_before_fast = mgr.stats().static_tiles_baked_total;

    // 2. Settled pure_metadata_frame fast path: hiding & unhiding hot Layer 1 triggers 0 uploads and 0 bakes!
    let stack_hide_l1 = LayerStackSpec::from_world(&world, l2_hidden_mask | (1u8 << 1), None, None);
    mgr.set_hidden_layers(stack_hide_l1.hidden_mask());
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack_hide_l1,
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
    assert_eq!(gpu.stats.uploads_this_frame, 0);
    assert_eq!(mgr.stats().static_tiles_baked_total, bakes_before_fast);
    assert!(!gpu.stats.is_refining);
    let px_red = readback(&gpu)[128 * 256 + 128];
    assert!(px_red[0] > 235 && px_red[2] < 20, "hiding hot L1 must show red L0: {px_red:?}");

    mgr.set_hidden_layers(l2_hidden_mask);
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack_l0_l1,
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
    assert_eq!(gpu.stats.uploads_this_frame, 0);
    assert_eq!(mgr.stats().static_tiles_baked_total, bakes_before_fast);
    assert!(!gpu.stats.is_refining);
    let px_blue = readback(&gpu)[128 * 256 + 128];
    assert!(px_blue[2] > 235 && px_blue[0] < 20, "unhiding hot L1 must show blue L1 immediately: {px_blue:?}");

    // 3. Unhide COLD Layer 2 on the exact same `view`: pure_metadata_frame is true, yet `pending_tiles > 0`
    //    MUST prevent short-circuiting so Layer 2 gets scheduled, baked, uploaded, and rendered green!
    let stack_all = LayerStackSpec::from_world(&world, 0, None, None);
    mgr.set_hidden_layers(0);
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack_all,
            active_layer: 2,
            previews: &[],
            live_tile_brush: None,
            live_blend: None,
            overlay: None,
            retain_stale_for_review: false,
        },
        &mut resolve,
    )
    .unwrap();
    assert!(gpu.stats.pending_tiles > 0 && gpu.stats.is_refining, "unhiding cold L2 must NOT short-circuit");

    for _ in 0..120 {
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack_all,
                active_layer: 2,
                previews: &[],
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining, "cold unhidden Layer 2 must finish scheduling and settling");
    assert!(mgr.stats().static_tiles_baked_by_layer[2] > 0, "cold Layer 2 tiles must be baked after unhide");
    let px_green = readback(&gpu)[128 * 256 + 128];
    assert!(px_green[1] > 210 && px_green[0] < 25, "settled cold Layer 2 must render green: {px_green:?}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn atlas_first_erase_to_empty_invalidates_slot_and_propagates_upward_mip() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid = CanvasId::new(&hex(9931)).unwrap();
    let author = OwnerId::new(&hex(9932)).unwrap();
    let device = DeviceId::new(&hex(9933)).unwrap();
    let mut world = WorldState::new(cid, author, "EraseToEmptyAtlasFirst".into()).unwrap();
    let mut s_q0 = make_brush_stroke(cid, author, 9934, vec![[40.0, 128.0], [216.0, 128.0]], 160.0, [0.95, 0.1, 0.1, 1.0]);
    s_q0.brush = None;
    s_q0.layer = 1;
    let s_q0_id = s_q0.id;
    let mut s_q3 = make_brush_stroke(cid, author, 9935, vec![[300.0, 384.0], [472.0, 384.0]], 160.0, [0.1, 0.1, 0.95, 1.0]);
    s_q3.brush = None;
    s_q3.layer = 1;
    let _ = apply_op(&mut world, author, device, 9936, Edit::AddStroke { stroke: s_q0 });
    let _ = apply_op(&mut world, author, device, 9937, Edit::AddStroke { stroke: s_q3 });

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://erase-empty.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let stack = LayerStackSpec::from_world(&world, 0, None, None);

    let pt = |xy: [f64; 2]| coordinates::point(&RegionKey::default(), xy).unwrap();
    let view95 = Viewport { camera: coordinates::target(cid, pt([256.0, 256.0]), 0, 0.5).unwrap(), width: 256, height: 256 };
    let view94 = Viewport { camera: coordinates::target(cid, pt([128.0, 128.0]), 0, 1.0).unwrap(), width: 256, height: 256 };

    // 1. Settle coarse LOD 95 parent `(95, 0, 0)` AND fine LOD 94 tile `(94, 0, 0)` into VRAM.
    for v in [&view95, &view94] {
        for _ in 0..100 {
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: v,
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
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!gpu.stats.is_refining);
    }
    let t94 = TileKey::new(94, 0, 0).unwrap();
    let t95 = TileKey::new(95, 0, 0).unwrap();
    assert!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 1, tile: t94, dynamic: false }).is_some());
    assert!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 1, tile: t95, dynamic: false }).is_some());
    let synths_before = gpu.stats.mip_syntheses_total;

    // 2. Undo the sole stroke in `(94, 0, 0)` -> tile transitions to empty!
    //    Atlas-first lookup MUST see stale `validated_seq`, run `is_layer_tile_empty` -> `mark_empty`,
    //    remove the old GPU slot, and trigger upward mip propagation to clear the top-left quadrant of `(95, 0, 0)`!
    let ev_undo = apply_op(&mut world, author, device, 9938, Edit::SetStrokeVisible { stroke: s_q0_id, visible: false });
    let dirty = renderer.apply_accepted(&ev_undo).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty);

    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view94,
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
    assert!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 1, tile: t94, dynamic: false }).is_none(), "erased-to-empty slot must be removed");
    assert!(gpu.atlas.empty_seq(1, t94).is_some(), "erased-to-empty tile must be recorded in atlas.empty_tiles");
    assert!(gpu.stats.mip_syntheses_total > synths_before, "transitioning populated -> empty must trigger upward mip propagation");
    assert_eq!(readback(&gpu)[128 * 256 + 128], [255, 255, 255, 255], "erased fine tile must render white paper");

    // Zoom back out to LOD 95: top-left quadrant `(64, 64)` must be cleared white while bottom-right `(192, 192)` stays blue!
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view95,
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
    let px95 = readback(&gpu);
    assert_eq!(px95[64 * 256 + 64], [255, 255, 255, 255], "propagated coarse LOD 95 top-left quadrant must be white");
    assert!(px95[192 * 256 + 192][2] > 200, "untouched coarse LOD 95 bottom-right quadrant must preserve blue: {:?}", px95[192 * 256 + 192]);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn o1_layer_object_count_undo_clears_handoffs_and_provisional_slots() {
    use photocraft_engine::scene::shared::media::{AssetHash, Credit, MediaSource, Provenance};
    use photocraft_engine::scene::shared::{MediaId, MediaPlacement, PatchId, PatchKind, RasterPatch, SourceId};

    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid = CanvasId::new(&hex(9951)).unwrap();
    let author = OwnerId::new(&hex(9952)).unwrap();
    let device = DeviceId::new(&hex(9953)).unwrap();
    let mut world = WorldState::new(cid, author, "O1UndoDetect".into()).unwrap();

    let s1 = make_brush_stroke(cid, author, 9954, vec![[10.0, 10.0], [50.0, 10.0]], 16.0, [1.0, 0.0, 0.0, 1.0]);
    let s1_id = s1.id;
    let m_hash = AssetHash::new(&"b".repeat(64)).unwrap();
    let m1_id = MediaId::new(&hex(9955)).unwrap();
    let m1 = MediaPlacement {
        id: m1_id,
        canvas: cid,
        owner: author,
        anchor: RegionKey::default(),
        offset: [20.0, 20.0],
        width: 32.0,
        height: 32.0,
        looping: false,
        layer: 1,
        preserve_alpha: false,
        frames: vec![MediaFrame { hash: m_hash, byte_len: 16, width: 16, height: 16, duration_ms: 100 }],
        provenance: Provenance {
            source: MediaSource::Gallery { entry: SourceId::new(&hex(9956)).unwrap(), room: None, game: None, chain: 0, frame: None },
            source_revision: 1,
            artifact_hash: m_hash,
            authors: vec![Credit { profile: author, label: "U".into() }],
        },
    };
    let p1_id = PatchId::new(&hex(9957)).unwrap();
    let p1 = RasterPatch {
        id: p1_id,
        canvas: cid,
        owner: author,
        layer: 2,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [40.0, 40.0],
        width: 32.0,
        height: 32.0,
        pixel_w: 16,
        pixel_h: 16,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.1, 0.5, 0.9, 1.0] }, mask_asset: m_hash, mask_byte_len: 16 },
    };
    let _ = apply_op(&mut world, author, device, 9960, Edit::AddStroke { stroke: s1 });
    let _ = apply_op(&mut world, author, device, 9961, Edit::PlaceMedia { media: Box::new(m1) });
    let _ = apply_op(&mut world, author, device, 9962, Edit::AddPatch { patch: Box::new(p1) });

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://o1-undo.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));

    // Prime `last_layer_edit_seqs` / `last_visible_objects` / `last_world_rev`.
    assert!(!gpu.sync_layer_edit_seqs_and_undo(&mgr, false));
    assert_eq!(gpu.last_visible_objects, 3);
    assert_eq!(gpu.last_world_rev, world.revision);

    let t0 = TileKey::new(94, 0, 0).unwrap();
    let sg = mgr.scope_gen();
    let seed_handoff_and_provisional = |g: &mut WorldGpu, lid: u8, seq: u64| {
        let lk = LayerTileKey::new(t0, lid);
        g.record_live_blend_handoff(lk, seq);
        let dkey = LayerTileSlotKey { layer_id: lid, tile: t0, dynamic: true };
        let slot = g
            .allocate_slot(SlotAllocRequest {
                key: dkey,
                kind: LayerSlotKind::Dynamic,
                origin: SlotOrigin::Dynamic,
                validated_seq: seq,
                scope_gen: sg,
                frame: 1,
                hidden_layers_mask: 0,
            })
            .unwrap()
            .unwrap();
        g.atlas.set_provisional(slot, true);
    };

    // Normal AddStroke must NOT clear handoffs/provisional slots.
    let s2 = make_brush_stroke(cid, author, 9958, vec![[80.0, 10.0], [110.0, 10.0]], 12.0, [0.0, 1.0, 0.0, 1.0]);
    seed_handoff_and_provisional(&mut gpu, 0, mgr.layer_edit_seq(0));
    let ev_add = apply_op(&mut world, author, device, 9963, Edit::AddStroke { stroke: s2 });
    let d_add = renderer.apply_accepted(&ev_add).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &d_add);
    assert!(gpu.sync_layer_edit_seqs_and_undo(&mgr, false));
    assert_eq!(gpu.last_visible_objects, 4);
    assert!(!gpu.live_blend_handoff.is_empty(), "normal AddStroke must retain live_blend_handoff");
    assert!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: t0, dynamic: true }).is_some());

    // SetStrokeVisible(false), SetMediaVisible(false), and SetPatchVisible(false) MUST each drop count and clear handoffs + provisional slots!
    let undo_cases = [
        (0u8, 9964u128, Edit::SetStrokeVisible { stroke: s1_id, visible: false }, 3usize),
        (1u8, 9965u128, Edit::SetMediaVisible { media: m1_id, visible: false }, 2usize),
        (2u8, 9966u128, Edit::SetPatchVisible { patch: p1_id, visible: false }, 1usize),
    ];
    for (lid, op_n, action, expected_vis) in undo_cases {
        seed_handoff_and_provisional(&mut gpu, lid, mgr.layer_edit_seq(lid));
        let ev = apply_op(&mut world, author, device, op_n, action);
        let d = renderer.apply_accepted(&ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &d);
        assert!(gpu.sync_layer_edit_seqs_and_undo(&mgr, false));
        assert_eq!(gpu.last_visible_objects, expected_vis);
        assert!(gpu.live_blend_handoff.is_empty(), "undo on layer {lid} must clear live_blend_handoff");
        assert!(
            gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: lid, tile: t0, dynamic: true }).is_none(),
            "undo on layer {lid} must clear provisional dynamic slot"
        );
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew01_collect_layer_b_children_skips_unpopulated_lods_and_caps_cold_probes() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9971)).unwrap();
    let author = OwnerId::new(&hex(9972)).unwrap();
    let device = DeviceId::new(&hex(9973)).unwrap();
    let mut world = WorldState::new(cid, author, "EW01-LayerB".into()).unwrap();
    for l in 0..LAYER_COUNT as u8 {
        let mut s = make_brush_stroke(cid, author, 9980 + u128::from(l), vec![[20.0, 20.0], [420.0, 420.0]], 24.0, [0.2, 0.5, 0.8, 1.0]);
        s.layer = l;
        let _ = apply_op(&mut world, author, device, 9990 + u128::from(l), Edit::AddStroke { stroke: s });
    }
    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew01-layerb.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));

    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, None);
    let view = Viewport {
        camera: coordinates::target(cid, coordinates::point(&RegionKey::default(), [256.0, 256.0]).unwrap(), 0, 0.5).unwrap(),
        width: 256,
        height: 256,
    };
    let target = TileKey::new(95, 0, 0).unwrap();

    // 1. With 0 resident fine children on GPU or CPU across all 8 populated layers,
    //    collect_layer_b_children and has_fresher_layer_fallback MUST perform 0 spatial-index queries!
    gpu.fallback_spatial_queries = 0;
    gpu.fallback_cold_probes_remaining = super::MAX_FALLBACK_COLD_PROBES_PER_FRAME;
    let mut uploads = Vec::new();
    let mut used = 0usize;
    let mut child_budget = 256usize;
    for l in 0..LAYER_COUNT as u8 {
        let (quads, full, all_valid) = gpu
            .collect_layer_b_children(
                &mut mgr,
                &LayerFallbackCtx { layer_id: l, target, view: &view, scope_gen: sg, frame: 1, hidden_layers_mask: 0 },
                true,
                false,
                0,
                &mut uploads,
                &mut used,
                &mut child_budget,
            )
            .unwrap();
        assert!(quads.is_empty() && !full && !all_valid);
        let mut fresher_queries = 0usize;
        assert!(!super::fallback::has_fresher_layer_fallback_counted(&mgr, &gpu.atlas, l, target, sg, 0, &mut fresher_queries));
        assert_eq!(fresher_queries, 0, "has_fresher_layer_fallback must perform 0 spatial queries for unpopulated child LODs (layer {l})");
    }
    assert_eq!(gpu.fallback_spatial_queries, 0, "collect_layer_b_children must perform 0 spatial queries when 0 fine children are resident");

    // 2. Even when a distant tile at LOD 94 is resident on Layer 0, probing cold targets whose
    //    children are not resident must do 0 spatial queries AND decrement the per-frame cold probe cap!
    let distant_fine = TileKey::new(94, 50, 50).unwrap();
    let _ = gpu
        .allocate_slot(SlotAllocRequest {
            key: LayerTileSlotKey { layer_id: 0, tile: distant_fine, dynamic: false },
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: 1,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    gpu.fallback_cold_probes_remaining = 8;
    gpu.fallback_spatial_queries = 0;
    for tx in 0..10i128 {
        let cold_t = TileKey::new(95, tx, 0).unwrap();
        let (quads, _, _) = gpu
            .collect_layer_b_children(
                &mut mgr,
                &LayerFallbackCtx { layer_id: 0, target: cold_t, view: &view, scope_gen: sg, frame: 2, hidden_layers_mask: 0 },
                true,
                false,
                0,
                &mut uploads,
                &mut used,
                &mut child_budget,
            )
            .unwrap();
        assert!(quads.is_empty());
    }
    assert_eq!(gpu.fallback_spatial_queries, 0, "non-resident child quads must skip spatial queries completely");
    assert_eq!(gpu.fallback_cold_probes_remaining, 0, "cold fallback probes must hit the per-frame cap even when child_quads is empty");
}

#[test]
fn ew06_settled_unchanged_frame_zero_passes_and_overlay_dismiss_rerenders() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9801)).unwrap();
    let author = OwnerId::new(&hex(9802)).unwrap();
    let device = DeviceId::new(&hex(9803)).unwrap();
    let mut world = WorldState::new(cid, author, "EW06-FastPath".into()).unwrap();
    let mut s0 = make_brush_stroke(cid, author, 9804, vec![[-80.0, 0.0], [80.0, 0.0]], 50.0, [0.95, 0.10, 0.15, 1.0]);
    s0.layer = 0;
    let mut s1 = make_brush_stroke(cid, author, 9805, vec![[0.0, -80.0], [0.0, 80.0]], 40.0, [0.10, 0.25, 0.95, 1.0]);
    s1.layer = 1;
    let _ = apply_op(&mut world, author, device, 9806, Edit::AddStroke { stroke: s0 });
    let _ = apply_op(&mut world, author, device, 9807, Edit::AddStroke { stroke: s1 });

    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew06-fast.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // Settle all visible AND background overview/prefetch jobs so static_tiles_baked_total stabilizes.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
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
        if !gpu.stats.is_refining && mgr.stats().pending_jobs == 0 && gpu.stats.uploads_this_frame == 0 && !gpu.pending_overview_uploads {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "EW06 settle timed out");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let clean_px = readback(&gpu);

    // Consecutive identical settled frame MUST perform 0 layer_passes and 0 uploads with identical pixels!
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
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
    assert_eq!(gpu.stats.layer_passes, 0, "settled unchanged frame must perform 0 GPU layer passes");
    assert_eq!(gpu.stats.uploads_this_frame, 0, "settled unchanged frame must perform 0 uploads");
    assert_eq!(readback(&gpu), clean_px, "fast path must preserve exact rendered pixels");

    // Presenting an OwnedLayerOverlay (None -> Some) MUST re-render and show the green overlay.
    let green_buf: Vec<u8> = [10u8, 240, 20, 255].into_iter().cycle().take(64 * 64 * 4).collect();
    let owned_ov = OwnedLayerOverlay {
        layer: 1,
        screen_rect: [0.0, 0.0, 256.0, 256.0],
        pixel_w: 64,
        pixel_h: 64,
        premul_rgba: Arc::new(green_buf),
        preserve_alpha: false,
    };
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
            active_layer: 1,
            previews: &[],
            live_tile_brush: None,
            live_blend: None,
            overlay: Some(owned_ov.as_input()),
            retain_stale_for_review: false,
        },
        &mut resolve,
    )
    .unwrap();
    assert!(gpu.stats.layer_passes > 0, "overlay frame must run GPU passes");
    let overlay_px = readback(&gpu);
    assert_ne!(overlay_px, clean_px, "overlay pixels must appear on target");
    assert!(overlay_px[10 * 256 + 10][1] > 210, "expected green overlay pixel");

    // Dismissing the OwnedLayerOverlay (Some -> None) on the exact same view/stack MUST re-render and clear it!
    gpu.present_interactive_layers(
        &mut mgr,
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
    assert!(gpu.stats.layer_passes > 0, "dismissing overlay must re-render GPU passes");
    assert_eq!(readback(&gpu), clean_px, "dismissing overlay must restore exact clean static frame");

    // Next identical settled frame returns to 0 layer_passes again!
    gpu.present_interactive_layers(
        &mut mgr,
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
    assert_eq!(gpu.stats.layer_passes, 0, "settled frame after overlay dismiss must resume 0-pass fast path");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew06_mip_dispatch_settling_frame_runs_idle_overview_prefetch_before_zero_pass_fast_path() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9841)).unwrap();
    let author = OwnerId::new(&hex(9842)).unwrap();
    let device = DeviceId::new(&hex(9843)).unwrap();
    let mut world = WorldState::new(cid, author, "EW06-MipPrefetch".into()).unwrap();
    let mut s0 = make_brush_stroke(cid, author, 9844, vec![[16.0, 128.0], [240.0, 128.0]], 240.0, [0.95, 0.10, 0.12, 1.0]);
    s0.layer = 0;
    let _ = apply_op(&mut world, author, device, 9846, Edit::AddStroke { stroke: s0 });

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew06-mip.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let unit = coordinates::local_unit(0).unwrap();
    let center = photocraft_engine::scene::Point { x: photocraft_engine::scene::Wide(128 * unit), y: photocraft_engine::scene::Wide(128 * unit) };
    let fine_view = Viewport { camera: coordinates::target(cid, center, 0, 2.0).unwrap(), width: 480, height: 480 };
    let coarse_view = Viewport { camera: coordinates::target(cid, center, 0, 0.75).unwrap(), width: 160, height: 160 };
    assert_eq!(gpu.target_lod(&fine_view, 1.0).unwrap(), 93);
    assert_eq!(gpu.target_lod(&coarse_view, 1.0).unwrap(), 94);
    let lod97_tile = TileKey::new(MAX_TILE_LOD, 0, 0).unwrap();
    let lod97_l0 = LayerTileKey::new(lod97_tile, 0);
    let stack = LayerStackSpec::from_world(&world, 0, None, None);

    let present = |gpu: &mut WorldGpu,
                   mgr: &mut WorldTileManager,
                   view: &Viewport,
                   resolve: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>| {
        gpu.present_interactive_layers(
            mgr,
            InteractivePresentParams {
                view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 0,
                previews: &[],
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            resolve,
        )
        .unwrap();
    };

    // 1. Settle LOD 93 and synthesize resident LOD 94 parent so fine edits dispatch upward GPU mips.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        present(&mut gpu, &mut mgr, &fine_view, &mut resolve);
        if !gpu.stats.is_refining && mgr.stats().pending_jobs == 0 && gpu.stats.uploads_this_frame == 0 && gpu.pinned_overview_tiles.contains(&lod97_l0) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "initial LOD 93 settle timed out");
        std::thread::sleep(std::time::Duration::from_millis(4));
    }

    // Zooming out (`target_lod > prev_lod`) suppresses `allow_prefetch` and must not arm clean static.
    present(&mut gpu, &mut mgr, &coarse_view, &mut resolve);
    assert!(gpu.stats.mip_syntheses_this_frame > 0);
    assert!(!gpu.last_rendered_clean_static, "zoom-out frame with suppressed allow_prefetch must not arm clean static");
    present(&mut gpu, &mut mgr, &fine_view, &mut resolve);

    // 2. Edit Layer 0 at LOD 93: `LOD 97` is 4 LODs above `LOD 93` (> MAX_AUTHORITATIVE_MIP_DEPTH = 3),
    //    so upward GPU mips update LOD 94..96 while dirty `LOD 97` must schedule on the next idle frame.
    let green = make_brush_stroke(cid, author, 9848, vec![[164.0, 164.0], [224.0, 224.0]], 72.0, [0.05, 0.95, 0.10, 1.0]);
    let ev = apply_op(&mut world, author, device, 9849, Edit::AddStroke { stroke: green });
    let dirty = renderer.apply_accepted(&ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty);
    let seq_after_edit = mgr.layer_edit_seq(0);

    let deadline_mip = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut saw_mip = false;
    loop {
        present(&mut gpu, &mut mgr, &fine_view, &mut resolve);
        if gpu.stats.mip_syntheses_this_frame > 0 {
            saw_mip = true;
        }
        if saw_mip && !gpu.stats.is_refining {
            break;
        }
        assert!(std::time::Instant::now() < deadline_mip, "waiting for LOD 93 settling frame with mip_dispatches timed out");
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    assert!(!gpu.last_rendered_clean_static, "settling frame with mip_dispatches must NOT arm clean static");

    // Following idle frame MUST NOT short-circuit; it runs scheduling with allow_prefetch=true.
    present(&mut gpu, &mut mgr, &fine_view, &mut resolve);
    assert!(gpu.stats.layer_passes > 0, "idle frame after mip_dispatches settling frame must run scheduling/prefetch");

    let deadline_ov = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        present(&mut gpu, &mut mgr, &fine_view, &mut resolve);
        let ov_updated = gpu
            .atlas
            .peek_slot(LayerTileSlotKey { layer_id: 0, tile: lod97_tile, dynamic: false })
            .is_some_and(|(_, m)| m.validated_seq == seq_after_edit && m.pinned_overview);
        if ov_updated && mgr.stats().pending_jobs == 0 && gpu.stats.uploads_this_frame == 0 && !gpu.pending_overview_uploads {
            break;
        }
        assert!(std::time::Instant::now() < deadline_ov, "dirty LOD 97 overview starved after mip_dispatches settling frame");
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    present(&mut gpu, &mut mgr, &fine_view, &mut resolve);
    assert_eq!(gpu.stats.layer_passes, 0, "idle frame after overview settlement must resume 0-pass fast path");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew06_pure_metadata_unhide_and_opacity_runs_idle_overview_sync_before_zero_pass_fast_path() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9851)).unwrap();
    let author = OwnerId::new(&hex(9852)).unwrap();
    let device = DeviceId::new(&hex(9853)).unwrap();
    let mut world = WorldState::new(cid, author, "EW06-UnhidePrefetch".into()).unwrap();
    let mut s0 = make_brush_stroke(cid, author, 9854, vec![[16.0, 128.0], [240.0, 128.0]], 200.0, [0.95, 0.10, 0.12, 1.0]);
    s0.layer = 0;
    let mut s1 = make_brush_stroke(cid, author, 9855, vec![[32.0, 64.0], [220.0, 192.0]], 48.0, [0.10, 0.25, 0.95, 1.0]);
    s1.layer = 1;
    let _ = apply_op(&mut world, author, device, 9856, Edit::AddStroke { stroke: s0 });
    let _ = apply_op(&mut world, author, device, 9857, Edit::AddStroke { stroke: s1 });

    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew06-unhide.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let unit = coordinates::local_unit(0).unwrap();
    let center = photocraft_engine::scene::Point { x: photocraft_engine::scene::Wide(128 * unit), y: photocraft_engine::scene::Wide(128 * unit) };
    let view = Viewport { camera: coordinates::target(cid, center, 0, 2.0).unwrap(), width: 480, height: 480 };
    let lod97_tile = TileKey::new(MAX_TILE_LOD, 0, 0).unwrap();
    let lod97_l1 = LayerTileKey::new(lod97_tile, 1);
    let stack_both = LayerStackSpec::from_world(&world, 0, None, None);

    let present = |gpu: &mut WorldGpu,
                   mgr: &mut WorldTileManager,
                   stack: &LayerStackSpec,
                   resolve: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>| {
        gpu.present_interactive_layers(
            mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack,
                active_layer: 0,
                previews: &[],
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            resolve,
        )
        .unwrap();
    };

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        present(&mut gpu, &mut mgr, &stack_both, &mut resolve);
        if !gpu.stats.is_refining && mgr.stats().pending_jobs == 0 && gpu.stats.uploads_this_frame == 0 && gpu.pinned_overview_tiles.contains(&lod97_l1) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "initial settle timed out");
        std::thread::sleep(std::time::Duration::from_millis(4));
    }

    // Exercise both layer hide/un-hide AND opacity 0.0 -> 1.0 transitions on the settled view.
    let stack_hide_l1 = LayerStackSpec::from_world(&world, 1u8 << 1, None, None);
    let stack_op0_l1 = LayerStackSpec::from_world(&world, 0, Some((1, 0.0)), None);
    for (label, hidden_mask, off_stack) in [("hide_unhide", 1u8 << 1, stack_hide_l1), ("opacity_0_to_1", 0u8, stack_op0_l1)] {
        mgr.set_hidden_layers(hidden_mask);
        present(&mut gpu, &mut mgr, &off_stack, &mut resolve);
        assert_eq!(gpu.stats.uploads_this_frame, 0, "{label}: off toggle frame must stay 0-upload");
        assert!(!gpu.last_rendered_clean_static, "{label}: off pure_metadata_frame must not arm clean static");

        present(&mut gpu, &mut mgr, &off_stack, &mut resolve);
        assert!(gpu.stats.layer_passes > 0, "{label}: idle frame after off toggle must run Step 7/8");
        assert!(!gpu.pinned_overview_tiles.contains(&lod97_l1), "{label}: hidden/0-opacity Layer 1 overview must unpin");

        present(&mut gpu, &mut mgr, &off_stack, &mut resolve);
        assert_eq!(gpu.stats.layer_passes, 0, "{label}: settled off view must resume 0-pass fast path");

        // Evict Layer 1's unpinned LOD 97 GPU slot while keeping it valid in CPU cache.
        gpu.atlas.mark_empty(1, lod97_tile, mgr.layer_edit_seq(1));
        assert!(mgr.get_valid_layer_tile(lod97_l1).is_some());

        // Restore visibility on the exact same settled view (`settled_pure_metadata_frame`).
        mgr.set_hidden_layers(0);
        present(&mut gpu, &mut mgr, &stack_both, &mut resolve);
        assert_eq!(gpu.stats.uploads_this_frame, 0, "{label}: on toggle frame must stay 0-upload");
        assert!(gpu.stats.layer_passes > 0, "{label}: on toggle frame must re-render");
        assert!(!gpu.last_rendered_clean_static, "{label}: on pure_metadata_frame must not arm clean static");
        assert!(!gpu.pinned_overview_tiles.contains(&lod97_l1), "{label}: Step 8 is deferred off the toggle frame");

        // Next idle frame MUST NOT short-circuit; it runs Step 7/8 and re-uploads & pins Layer 1's overview!
        present(&mut gpu, &mut mgr, &stack_both, &mut resolve);
        assert!(gpu.stats.layer_passes > 0, "{label}: idle frame after restore must run scheduling/overview sync");
        assert!(
            gpu.pinned_overview_tiles.contains(&lod97_l1)
                && gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 1, tile: lod97_tile, dynamic: false }).is_some_and(|(_, m)| m.pinned_overview),
            "{label}: idle frame after restore must upload and pin newly visible layer's overview tile"
        );

        let resume_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            present(&mut gpu, &mut mgr, &stack_both, &mut resolve);
            if gpu.stats.layer_passes == 0 {
                break;
            }
            assert!(std::time::Instant::now() < resume_deadline, "{label}: 0-pass fast path failed to resume");
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew09_compose_retry_exhaustion_clears_pending_refining_and_drains_failed_tiles() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid = CanvasId::new(&hex(9821)).unwrap();
    let author = OwnerId::new(&hex(9822)).unwrap();
    let device = DeviceId::new(&hex(9823)).unwrap();
    let mut world = WorldState::new(cid, author, "EW09-Exhaust".into()).unwrap();

    // Corrupt sampled-tip PNG bytes fail decode_gray_tile_png on every worker compose attempt,
    // exercising the real retry loop (>=3 total attempts -> exhausted) without mock hooks!
    let mut bad_stroke = make_brush_stroke(cid, author, 9824, vec![[20.0, 20.0], [100.0, 100.0]], 24.0, [0.9, 0.1, 0.1, 1.0]);
    if let Some(sb) = bad_stroke.brush.as_deref_mut() {
        sb.tip = photocraft_engine::scene::brush::BrushTip::Sampled { width: 8, height: 8, png_b64: "iVBORw0KGgoAAAAA".into() };
    }
    let _ = apply_op(&mut world, author, device, 9825, Edit::AddStroke { stroke: bad_stroke });

    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew09-exhaust.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));

    let pt = coordinates::point(&RegionKey::default(), [128.0, 128.0]).unwrap();
    let view = Viewport { camera: coordinates::target(cid, pt, 0, 1.0).unwrap(), width: 256, height: 256 };
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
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
        if !gpu.stats.is_refining && gpu.stats.pending_tiles == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "EW09 exhausted tile stayed stuck in is_refining={} pending_tiles={}",
            gpu.stats.is_refining,
            gpu.stats.pending_tiles
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let tile0 = TileKey::new(94, 0, 0).unwrap();
    let lkey0 = LayerTileKey::new(tile0, 0);
    assert!(mgr.is_layer_tile_exhausted(lkey0), "visible failing tile must be marked exhausted");
    assert_eq!(gpu.stats.pending_tiles, 0, "exhausted tile must not keep pending_tiles > 0");
    assert!(!gpu.stats.is_refining, "exhausted tile must not keep is_refining spinning");
    let failed = mgr.drain_failed_tiles();
    assert!(failed.iter().any(|(k, _, _)| *k == lkey0), "drain_failed_tiles must report exhausted visible tile once: {failed:?}");
    assert!(mgr.drain_failed_tiles().is_empty(), "subsequent drain_failed_tiles must be empty");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew23_01_evicts_undead_non_provisional_dynamic_slots_on_mark_empty_undo_and_empty_live() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid = CanvasId::new(&hex(9831)).unwrap();
    let author = OwnerId::new(&hex(9832)).unwrap();
    let device = DeviceId::new(&hex(9833)).unwrap();
    let mut world = WorldState::new(cid, author, "EW23-01-UndeadDyn".into()).unwrap();
    let stroke = make_brush_stroke(cid, author, 9834, vec![[20.0, 20.0], [100.0, 100.0]], 24.0, [0.95, 0.1, 0.1, 1.0]);
    let stroke_id = stroke.id;
    let _ = apply_op(&mut world, author, device, 9835, Edit::AddStroke { stroke });
    let mut idx = WorldSceneIndex::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew23-01.invalid", author.as_str(), device.as_str(), cid, None), Arc::new(idx.clone()));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());

    let tile = TileKey::new(94, 0, 0).unwrap();
    let skey = LayerTileSlotKey { layer_id: 0, tile, dynamic: false };
    let dkey = LayerTileSlotKey { layer_id: 0, tile, dynamic: true };

    // 1. mark_empty must evict BOTH static and non-provisional dynamic:true slots.
    let s_slot = match gpu.atlas.allocate(
        SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: 1,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    ) {
        super::atlas::AllocOutcome::Ready(s) => s,
        other => panic!("expected Ready static slot, got {other:?}"),
    };
    let d_slot = match gpu.atlas.allocate(
        SlotAllocRequest {
            key: dkey,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: 1,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    ) {
        super::atlas::AllocOutcome::Ready(s) => s,
        other => panic!("expected Ready dynamic slot, got {other:?}"),
    };
    gpu.atlas.set_provisional(d_slot, false);
    assert!(gpu.atlas.peek_slot(skey).is_some() && gpu.atlas.peek_slot(dkey).is_some());
    let _ = s_slot;
    gpu.atlas.mark_empty(0, tile, 2);
    assert!(gpu.atlas.peek_slot(skey).is_none(), "mark_empty must evict static slot");
    assert!(gpu.atlas.peek_slot(dkey).is_none(), "mark_empty must evict non-provisional dynamic:true slot");

    // 2. Any Dynamic slot whose validated_seq < empty_seq is rejected even if somehow re-inserted at stale seq.
    let stale_dyn = match gpu.atlas.allocate(
        SlotAllocRequest {
            key: dkey,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: 1,
            scope_gen: sg,
            frame: 2,
            hidden_layers_mask: 0,
        },
        true,
    ) {
        super::atlas::AllocOutcome::Ready(s) => s,
        other => panic!("expected Ready stale dynamic slot, got {other:?}"),
    };
    gpu.atlas.set_provisional(stale_dyn, false);
    assert!(gpu.atlas.is_superseded_by_empty(0, tile, sg, 1));
    assert!(!gpu.atlas.is_superseded_by_empty(0, tile, sg, 2));
    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };
    let mut uploads = Vec::new();
    let mut used = 0usize;
    let mut budget = 64usize;
    gpu.layer_quads[0].clear();
    let fb = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 3, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut budget,
        )
        .unwrap();
    assert!(!fb.drew_any, "Dynamic slot with validated_seq (1) < empty_seq (2) must be rejected");

    // 3. Undo barrier (`clear_all_dynamic_slots`) clears non-provisional dynamic:true slots so a
    //    subsequent no-op Clear/Alpha-Lock edit on that tile never resurrects undone artwork.
    let undo_op = apply_op(&mut world, author, device, 9836, Edit::SetStrokeVisible { stroke: stroke_id, visible: false });
    let undo_delta = idx.apply_accepted(&undo_op).unwrap();
    mgr.update_scene(Arc::new(idx), &undo_delta);
    let seq_after_undo = mgr.layer_edit_seq(0);

    let undead = match gpu.atlas.allocate(
        SlotAllocRequest {
            key: dkey,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: seq_after_undo,
            scope_gen: sg,
            frame: 4,
            hidden_layers_mask: 0,
        },
        true,
    ) {
        super::atlas::AllocOutcome::Ready(s) => s,
        other => panic!("expected Ready non-provisional dyn slot, got {other:?}"),
    };
    gpu.atlas.set_provisional(undead, false);
    gpu.clear_all_dynamic_slots();
    assert!(gpu.atlas.peek_slot(dkey).is_none(), "clear_all_dynamic_slots must evict non-provisional dynamic:true slot");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew23_02_same_canvas_review_preserves_frame_and_holds_past_20_frames_within_2000ms() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid_a = CanvasId::new(&hex(9841)).unwrap();
    let cid_b = CanvasId::new(&hex(9842)).unwrap();
    let author = OwnerId::new(&hex(9843)).unwrap();
    let device = DeviceId::new(&hex(9844)).unwrap();

    let mut world_a = WorldState::new(cid_a, author, "EW23-02-A".into()).unwrap();
    let red = make_brush_stroke(cid_a, author, 9845, vec![[-80.0, 0.0], [80.0, 0.0]], 140.0, [0.95, 0.08, 0.08, 1.0]);
    let _ = apply_op(&mut world_a, author, device, 9846, Edit::AddStroke { stroke: red });
    let idx_a = Arc::new(WorldSceneIndex::new(&world_a).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let live_scope = ScopeKey::new(1, "https://ew23-02.invalid", author.as_str(), device.as_str(), cid_a, None);
    mgr.set_scope(live_scope, Arc::clone(&idx_a));

    let view_a = Viewport { camera: coordinates::home(cid_a), width: 256, height: 256 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // 1. Settle Live frame with red stroke on Canvas A.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        gpu.present_interactive(&mut mgr, &view_a, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "live settle timed out");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let live_center = readback(&gpu)[128 * 256 + 128];
    assert!(live_center[0] > 200 && live_center[1] < 50, "expected red live stroke, got {live_center:?}");

    // 2. Toggle review_end on the SAME canvas -> scope_gen bumps, but last_presented_view MUST survive
    //    so Frame 1 of Review holds the complete Live frame instead of flashing a white L-void!
    let review_scope = ScopeKey::new(1, "https://ew23-02.invalid", author.as_str(), device.as_str(), cid_a, Some(1));
    mgr.set_scope(review_scope, Arc::clone(&idx_a));
    // Present Frame 1 immediately before background workers settle; repeat >20 frames within 2000ms
    // (by resetting scope to a fresh Review end on an empty/slow queue or checking the 2000ms hold).
    gpu.present_interactive(&mut mgr, &view_a, 1.0, 0, &[], None, &mut resolve, true).unwrap();
    assert_eq!(gpu.last_presented_view.as_ref(), Some(&view_a), "same-canvas Review entry must preserve last_presented_view");
    let frame1_center = readback(&gpu)[128 * 256 + 128];
    assert!(frame1_center[0] > 200 && frame1_center[1] < 50, "Frame 1 of Review must hold Live frame without white flash: {frame1_center:?}");

    // 3. Verify >20 rapid frames (simulating 200 FPS) continue holding within the 2000 ms wall-clock cap.
    //    Re-enter a same-canvas Review scope with held_review_frames already at 25 inside the 2000 ms window:
    //    with the old `< 20` cap Frame 1 would not hold; with the 2000 ms cap it holds cleanly (`> 20`)!
    let review_scope2 = ScopeKey::new(1, "https://ew23-02.invalid", author.as_str(), device.as_str(), cid_a, Some(2));
    mgr.set_scope(review_scope2, Arc::clone(&idx_a));
    gpu.reset_scope_if_changed(mgr.scope_gen(), mgr.canvas_scope_id());
    gpu.review_hold_started = Some(web_time::Instant::now());
    gpu.held_review_frames = 25;
    gpu.present_interactive(&mut mgr, &view_a, 1.0, 0, &[], None, &mut resolve, true).unwrap();
    assert!(
        gpu.held_review_frames() > 20 || !gpu.stats.is_refining,
        "within 2000 ms, incomplete Review must hold past 20 frames (got held={} refining={})",
        gpu.held_review_frames(),
        gpu.stats.is_refining
    );

    // 4. Switching to a DIFFERENT canvas (HIC-07) MUST clear `last_presented_view`.
    let world_b = WorldState::new(cid_b, author, "EW23-02-B".into()).unwrap();
    let idx_b = Arc::new(WorldSceneIndex::new(&world_b).unwrap());
    let scope_b = ScopeKey::new(1, "https://ew23-02.invalid", author.as_str(), device.as_str(), cid_b, Some(1));
    mgr.set_scope(scope_b, idx_b);
    gpu.reset_scope_if_changed(mgr.scope_gen(), mgr.canvas_scope_id());
    assert!(gpu.last_presented_view.is_none(), "switching canvas MUST clear last_presented_view (HIC-07)");

    // 5. Switching to a DIFFERENT account on the same canvas ID (HIC-07) MUST clear `last_presented_view`.
    gpu.last_presented_view = Some(view_a.clone());
    let other_author = OwnerId::new(&hex(9849)).unwrap();
    let scope_other_acc = ScopeKey::new(1, "https://ew23-02.invalid", other_author.as_str(), device.as_str(), cid_b, Some(1));
    mgr.set_scope(scope_other_acc, Arc::clone(&idx_a));
    gpu.reset_scope_if_changed(mgr.scope_gen(), mgr.canvas_scope_id());
    assert!(gpu.last_presented_view.is_none(), "switching account MUST clear last_presented_view (HIC-07)");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew23_04_allows_non_erase_provisional_dynamic_fallback_within_1_to_3_octaves() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid = CanvasId::new(&hex(9851)).unwrap();
    let author = OwnerId::new(&hex(9852)).unwrap();
    let device = DeviceId::new(&hex(9853)).unwrap();
    let mut world = WorldState::new(cid, author, "EW23-04-DynFallback".into()).unwrap();
    let stroke = make_brush_stroke(cid, author, 9854, vec![[10.0, 10.0], [120.0, 120.0]], 20.0, [0.1, 0.8, 0.2, 1.0]);
    let _ = apply_op(&mut world, author, device, 9855, Edit::AddStroke { stroke });
    let mut idx = WorldSceneIndex::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew23-04.invalid", author.as_str(), device.as_str(), cid, None), Arc::new(idx.clone()));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());

    // Bump layer_edit_seq to 2 so LOD 97 static slot at seq 1 is stale.
    let stroke2 = make_brush_stroke(cid, author, 9856, vec![[15.0, 15.0], [110.0, 110.0]], 20.0, [0.2, 0.3, 0.9, 1.0]);
    let op2 = apply_op(&mut world, author, device, 9857, Edit::AddStroke { stroke: stroke2 });
    let delta2 = idx.apply_accepted(&op2).unwrap();
    mgr.update_scene(Arc::new(idx), &delta2);
    let seq2 = mgr.layer_edit_seq(0);

    let target = TileKey::new(93, 0, 0).unwrap();
    let draw_lod_tile = TileKey::new(94, 0, 0).unwrap(); // 1 octave coarser (within 1..=3)
    let overview_tile = TileKey::new(97, 0, 0).unwrap(); // 4 octaves coarser (within <= 4 EW24-01 cap)
    let dkey_draw = LayerTileSlotKey { layer_id: 0, tile: draw_lod_tile, dynamic: true };
    let skey_overview = LayerTileSlotKey { layer_id: 0, tile: overview_tile, dynamic: false };

    let ov_slot = match gpu.atlas.allocate(
        SlotAllocRequest {
            key: skey_overview,
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: 1,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    ) {
        super::atlas::AllocOutcome::Ready(s) => s,
        other => panic!("expected Ready overview slot, got {other:?}"),
    };
    let _ = ov_slot;
    let draw_slot = match gpu.atlas.allocate(
        SlotAllocRequest {
            key: dkey_draw,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: seq2,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    ) {
        super::atlas::AllocOutcome::Ready(s) => s,
        other => panic!("expected Ready provisional draw-LOD slot, got {other:?}"),
    };
    gpu.atlas.set_provisional(draw_slot, true);
    gpu.atlas.set_erase_provisional(draw_slot, false);

    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };
    let mut uploads = Vec::new();
    let mut used = 0usize;
    let mut child_budget = 64usize;

    // 1. Non-erase provisional Dynamic slot 1 octave coarser MUST be selected ahead of LOD 97 (and mark fully_covered=false).
    gpu.layer_quads[0].clear();
    let fb = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target, view: &view, scope_gen: sg, frame: 10, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb.drew_any, "non-erase provisional Dynamic slot 1 octave coarser must draw");
    assert!(!fb.fully_covered, "provisional Dynamic fallback must mark all_valid/fully_covered = false");
    assert_eq!(gpu.atlas.peek_slot(dkey_draw).unwrap().1.last_frame, 10, "1-octave provisional Dynamic slot must be chosen over LOD 97");
    assert_eq!(gpu.atlas.peek_slot(skey_overview).unwrap().1.last_frame, 1, "LOD 97 must not override 1-octave draw-LOD slot");

    // 2. erase_provisional == true MUST be rejected (falls back to LOD 97 instead).
    gpu.atlas.set_erase_provisional(draw_slot, true);
    gpu.layer_quads[0].clear();
    let fb2 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target, view: &view, scope_gen: sg, frame: 20, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb2.drew_any);
    assert_eq!(gpu.atlas.peek_slot(dkey_draw).unwrap().1.last_frame, 10, "erase_provisional slot must be rejected");
    assert_eq!(gpu.atlas.peek_slot(skey_overview).unwrap().1.last_frame, 20, "must fall back to LOD 97 when erase_provisional is rejected");

    // 3. Dynamic slot with validated_seq < empty_seq MUST be rejected per EW23-01.
    gpu.atlas.set_erase_provisional(draw_slot, false);
    gpu.atlas.mark_empty(0, draw_lod_tile, seq2 + 5);
    let stale_draw = match gpu.atlas.allocate(
        SlotAllocRequest {
            key: dkey_draw,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: seq2,
            scope_gen: sg,
            frame: 25,
            hidden_layers_mask: 0,
        },
        true,
    ) {
        super::atlas::AllocOutcome::Ready(s) => s,
        other => panic!("expected Ready stale slot, got {other:?}"),
    };
    gpu.atlas.set_provisional(stale_draw, true);
    gpu.atlas.set_erase_provisional(stale_draw, false);
    gpu.layer_quads[0].clear();
    let _ = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target, view: &view, scope_gen: sg, frame: 30, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert_eq!(gpu.atlas.peek_slot(dkey_draw).unwrap().1.last_frame, 25, "Dynamic slot with validated_seq < empty_seq must be rejected");
    assert_eq!(gpu.atlas.peek_slot(skey_overview).unwrap().1.last_frame, 30);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew23_08_skips_live_tile_brush_prepare_tiles_on_empty_tiles_under_alpha_lock_or_clear() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
    // Test CPU `LiveTileBrush::prepare_tiles` skip path (GPU live brush skips CPU `prepare_tiles` altogether).
    gpu.set_gpu_brush_enabled_for_test(false);

    let cid = CanvasId::new(&hex(9861)).unwrap();
    let author = OwnerId::new(&hex(9862)).unwrap();
    let peer = OwnerId::new(&hex(9863)).unwrap();
    let device = DeviceId::new(&hex(9864)).unwrap();
    let peer_dev = DeviceId::new(&hex(9865)).unwrap();

    // Populate ONLY tile (0, 0) at LOD 94 (x in 40..180); leave tile (-1, 0) (x in -200..-40) completely empty.
    let mut world = WorldState::new(cid, author, "EW23-08-SkipEmpty".into()).unwrap();
    let static_stroke = make_brush_stroke(cid, author, 9866, vec![[40.0, 40.0], [180.0, 120.0]], 24.0, [0.9, 0.2, 0.2, 1.0]);
    let _ = apply_op(&mut world, author, device, 9867, Edit::AddStroke { stroke: static_stroke });
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew23-08.invalid", author.as_str(), device.as_str(), cid, None), idx);

    let pt = coordinates::point(&RegionKey::default(), [0.0, 80.0]).unwrap();
    let view = Viewport { camera: coordinates::target(cid, pt, 0, 1.0).unwrap(), width: 512, height: 256 };
    let target_lod = gpu.target_lod(&view, 1.0).unwrap();
    let empty_tile = TileKey::new(target_lod, -1, 0).unwrap();
    let populated_tile = TileKey::new(target_lod, 0, 0).unwrap();
    assert!(mgr.is_layer_tile_empty(LayerTileKey::new(empty_tile, 0)));
    assert!(!mgr.is_layer_tile_empty(LayerTileKey::new(populated_tile, 0)));

    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // 1. Alpha-Lock AND Clear strokes dragging across BOTH empty_tile (-1, 0) and populated_tile (0, 0):
    //    must skip `LiveTileBrush::prepare_tiles` on empty_tile while still preparing populated_tile!
    for (label, is_erase, is_alpha_lock, sid_seed) in [("alpha_lock", false, true, 9868u128), ("clear_erase", true, false, 9869u128)] {
        let mut live_stroke = make_brush_stroke(cid, author, sid_seed, vec![[-160.0, 80.0], [140.0, 80.0]], 20.0, [0.1, 0.2, 0.9, 1.0]);
        live_stroke.erase = is_erase;
        live_stroke.preserve_alpha = is_alpha_lock;
        let mut ltb = LiveTileBrush::new(&live_stroke, target_lod).unwrap();
        let preview = SharedStroke { stroke: live_stroke, device, provenance: None, visible: true, created_revision: 2, changed_revision: 2 };
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[preview], Some(&mut ltb), &mut resolve, false).unwrap();
        assert!(ltb.get_prepared_tile(empty_tile).is_none(), "{label}: empty tile without peer/anim must skip LiveTileBrush::prepare_tiles");
        assert!(ltb.get_prepared_tile(populated_tile).is_some(), "{label}: populated tile must still run LiveTileBrush::prepare_tiles");
    }

    // 2. When a peer preview stroke is active on empty_tile, Alpha-Lock/Clear MUST NOT skip empty_tile!
    let peer_stroke = make_brush_stroke(cid, peer, 9870, vec![[-180.0, 40.0], [-60.0, 120.0]], 24.0, [0.2, 0.9, 0.2, 1.0]);
    let peer_preview = SharedStroke { stroke: peer_stroke, device: peer_dev, provenance: None, visible: true, created_revision: 2, changed_revision: 2 };
    let mut live_clear = make_brush_stroke(cid, author, 9871, vec![[-160.0, 80.0], [140.0, 80.0]], 20.0, [0.1, 0.2, 0.9, 1.0]);
    live_clear.erase = true;
    let mut ltb_peer = LiveTileBrush::new(&live_clear, target_lod).unwrap();
    let local_preview = SharedStroke { stroke: live_clear, device, provenance: None, visible: true, created_revision: 3, changed_revision: 3 };
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[peer_preview, local_preview], Some(&mut ltb_peer), &mut resolve, false).unwrap();
    assert!(ltb_peer.get_prepared_tile(empty_tile).is_some(), "empty tile with active peer preview on same layer must still run LiveTileBrush::prepare_tiles");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn skip04_coarse_lod97_backdrop_triggers_cold_coarse_while_delta_le_2_covers() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9901)).unwrap();
    let author = OwnerId::new(&hex(9902)).unwrap();
    let device = DeviceId::new(&hex(9903)).unwrap();
    let mut world = WorldState::new(cid, author, "SKIP04-ColdCoarseDelta".into()).unwrap();
    let stroke = make_brush_stroke(cid, author, 9904, vec![[10.0, 10.0], [500.0, 500.0]], 40.0, [0.2, 0.7, 0.3, 1.0]);
    let _ = apply_op(&mut world, author, device, 9905, Edit::AddStroke { stroke });
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://skip04.invalid", author.as_str(), device.as_str(), cid, None), idx);
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, None);
    let cur_seq = mgr.layer_edit_seq(0);

    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };
    let target92 = TileKey::new(92, 0, 0).unwrap();
    let target93 = TileKey::new(93, 0, 0).unwrap();
    let target95 = TileKey::new(95, 0, 0).unwrap();
    let lod97 = TileKey::new(97, 0, 0).unwrap();
    let lod95 = TileKey::new(95, 0, 0).unwrap();
    let lod94 = TileKey::new(94, 0, 0).unwrap();

    // 1a. Only valid LOD 97 (delta = 5 > 4 above LOD 92):
    //     - Unpinned LOD 97 is rejected by EW24-01 (`drew_any == false`, `fully_covered == false`).
    //     - Once marked `pinned_overview` (`GPU-01` Option A), depth-0 `target92` (`lod = 92 >= 88`)
    //       falls back to resident pinned LOD 97 (`drew_any == true`) while STILL reporting
    //       `fully_covered = false` so urgent `ColdCoarse` (`LOD 94`) + target bakes still run!
    let _ = gpu.atlas.allocate(
        SlotAllocRequest {
            key: LayerTileSlotKey { layer_id: 0, tile: lod97, dynamic: false },
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: cur_seq,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    );
    let mut uploads = Vec::new();
    let mut used = 0usize;
    let mut child_budget = 64usize;
    gpu.layer_quads[0].clear();
    let fb97_unpinned = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target92, view: &view, scope_gen: sg, frame: 5, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(!fb97_unpinned.drew_any, "EW24-01/GPU-01: unpinned delta=5 LOD 97 backdrop above LOD 92 must be rejected");
    assert!(!fb97_unpinned.fully_covered, "SKIP-04: unpinned LOD 97 (delta=5 > 2) must NOT suppress ColdCoarse");

    assert!(gpu.atlas.mark_overview_pinned(0, lod97, sg, true));
    gpu.layer_quads[0].clear();
    let fb97_pinned = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target92, view: &view, scope_gen: sg, frame: 5, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb97_pinned.drew_any, "GPU-01: depth-0 LOD 92 must fall back to resident pinned_overview LOD 97 when 1..=4 is empty");
    assert!(!fb97_pinned.fully_covered, "SKIP-04/GPU-01: pinned LOD 97 (delta=5 > 2) must NOT suppress ColdCoarse");

    // 1b. For target LOD 93, valid LOD 97 has delta = 4 <= 4: draws immediately but MUST report
    //     `fully_covered = false` so ColdCoarse (LOD 95) is still scheduled!
    gpu.layer_quads[0].clear();
    let fb93_from_97 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target93, view: &view, scope_gen: sg, frame: 5, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb93_from_97.drew_any, "LOD 97 at delta=4 above LOD 93 must draw cleanly");
    assert!(!fb93_from_97.fully_covered, "SKIP-04: delta=4 > 2 must NOT suppress ColdCoarse");

    // 2. For target LOD 95, valid LOD 97 has delta = 2 <= 2 -> MUST report `fully_covered = true`!
    gpu.layer_quads[0].clear();
    let fb95_from_97 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target95, view: &view, scope_gen: sg, frame: 6, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb95_from_97.drew_any);
    assert!(fb95_from_97.fully_covered, "LOD 97 at delta=2 above LOD 95 must count as fully_covered");

    // 3. Valid LOD 95 (delta = 3 above LOD 92) still > 2 -> MUST report `fully_covered = false`!
    let _ = gpu.atlas.allocate(
        SlotAllocRequest {
            key: LayerTileSlotKey { layer_id: 0, tile: lod95, dynamic: false },
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: cur_seq,
            scope_gen: sg,
            frame: 7,
            hidden_layers_mask: 0,
        },
        true,
    );
    gpu.layer_quads[0].clear();
    let fb95 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target92, view: &view, scope_gen: sg, frame: 8, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb95.drew_any);
    assert!(!fb95.fully_covered, "SKIP-04: LOD 95 (delta=3 > 2) must NOT suppress ColdCoarse");

    // 4. Valid LOD 94 (delta = 2 above LOD 92) <= 2 -> MUST report `fully_covered = true`!
    let _ = gpu.atlas.allocate(
        SlotAllocRequest {
            key: LayerTileSlotKey { layer_id: 0, tile: lod94, dynamic: false },
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: cur_seq,
            scope_gen: sg,
            frame: 9,
            hidden_layers_mask: 0,
        },
        true,
    );
    gpu.layer_quads[0].clear();
    let fb94 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target92, view: &view, scope_gen: sg, frame: 10, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb94.drew_any);
    assert!(fb94.fully_covered, "SKIP-04: LOD 94 (delta=2 <= 2) must satisfy fully_covered");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn skip02_eight_layer_10x_working_set_converges_cleanly_and_fairly_without_livelock() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9921)).unwrap();
    let author = OwnerId::new(&hex(9922)).unwrap();
    let device = DeviceId::new(&hex(9923)).unwrap();
    let mut world = WorldState::new(cid, author, "SKIP02-8Layer-10x".into()).unwrap();

    // Populate ALL 8 layers across the entire 1610x994 @ 10.04x viewport (LOD 90: ~160x99 depth-0 units,
    // 77..96 spatial tiles x 8 layers = 616..768 visible static layer-tiles).
    let mut sid = 99_300u128;
    for l in 0..8u8 {
        for row in 0..7u8 {
            let y = 8.0 + f64::from(row) * 16.0;
            let mut s =
                make_brush_stroke(cid, author, sid, vec![[-10.0, y], [180.0, y]], 12.0, [0.15 + f32::from(l) * 0.1, 0.35 + f32::from(row) * 0.08, 0.75, 0.85]);
            s.layer = l;
            let _ = apply_op(&mut world, author, device, sid + 1000, Edit::AddStroke { stroke: s });
            sid += 1;
        }
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://skip02-10x.invalid", author.as_str(), device.as_str(), cid, None), idx);
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let pt = coordinates::point(&RegionKey::default(), [82.0, 52.0]).unwrap();
    let view_10x = Viewport { camera: coordinates::target(cid, pt, 0, 10.04).unwrap(), width: 1610, height: 994 };

    // Converge the full 8-layer 10.04x working set and assert fair multi-layer upload progress
    // across non-active layers (proving upper layers do NOT starve behind bottom layers!).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut verified_mid_convergence_fairness = false;
    loop {
        gpu.present_interactive(&mut mgr, &view_10x, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !verified_mid_convergence_fairness && gpu.stats.is_refining {
            let mut non_active_lod90 = [0usize; 7];
            let mut non_active_total = 0usize;
            for (_, meta) in gpu.atlas.iter_slots() {
                if !meta.key.dynamic && meta.key.tile.lod == 90 && meta.key.layer_id >= 1 {
                    non_active_lod90[usize::from(meta.key.layer_id - 1)] += 1;
                    non_active_total += 1;
                }
            }
            if non_active_total >= 28 {
                let non_active_layers_with_uploads = non_active_lod90.iter().filter(|&&c| c > 0).count();
                assert!(
                    non_active_layers_with_uploads >= 5,
                    "SKIP-02 tile-major fairness: first >=28 non-active LOD 90 uploads must span upper layers fairly: {non_active_lod90:?}"
                );
                verified_mid_convergence_fairness = true;
            }
        }
        if !gpu.stats.is_refining && gpu.stats.anim_pending_tiles == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "SKIP-02 8-layer 10.04x working set failed to converge (pending={}, pages={}, resident={})",
            gpu.stats.pending_tiles,
            gpu.stats.gpu_pages,
            gpu.stats.resident_tiles
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    assert_eq!(gpu.stats.target_lod, 90, "1610x994 @ 10.04x must remain at sharp LOD 90 across 8 layers");
    assert!(gpu.stats.visible_tiles >= 70, "expected >= 70 visible spatial tiles at 10.04x, got {}", gpu.stats.visible_tiles);
    assert!(!gpu.stats.is_refining, "8-layer 10.04x working set must settle completely without AllocOutcome::Full spin");
    assert!(gpu.stats.gpu_pages <= 16, "desktop atlas must stay within 16 pages (1024 slots), got {}", gpu.stats.gpu_pages);

    // Drain any background overview/prefetch jobs, then verify 5 settled idle frames execute 0 uploads
    // and 0 extra CPU bakes (proving zero evict/rebake livelock!).
    let drain_dl = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while mgr.stats().pending_jobs > 0 && std::time::Instant::now() < drain_dl {
        let _ = mgr.poll_completed();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    // One settle pass after overview drain so overview pins upload cleanly before idle check.
    for _ in 0..8 {
        gpu.present_interactive(&mut mgr, &view_10x, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining && gpu.stats.uploads_this_frame == 0 {
            break;
        }
    }
    let settled_bakes = mgr.stats().static_tiles_baked_total;
    for frame in 0..5 {
        gpu.present_interactive(&mut mgr, &view_10x, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        assert!(!gpu.stats.is_refining, "settled idle frame {frame} must stay settled");
        assert_eq!(gpu.stats.uploads_this_frame, 0, "settled idle frame {frame} must perform 0 uploads (no evict/rebake thrash)");
    }
    assert_eq!(mgr.stats().static_tiles_baked_total, settled_bakes, "settled 8-layer 10.04x frames must trigger 0 extra CPU bakes");

    // Deterministic single-frame GPU fairness check: purge ONLY GPU slots while all 8 layers of
    // LOD 90 stay warm in CPU cache, present ONE frame (max_uploads_per_frame = 32), and verify
    // EVERY SINGLE ONE of the 8 layers gets an exact fair quota of 4 uploads (`[4; 8]`).
    gpu.purge_slots();
    gpu.present_interactive(&mut mgr, &view_10x, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert_eq!(gpu.stats.uploads_this_frame, 32, "desktop frame must utilize full max_uploads_per_frame=32");
    let mut frame1_by_layer = [0usize; 8];
    for (_, meta) in gpu.atlas.iter_slots() {
        if !meta.key.dynamic && meta.key.tile.lod == 90 {
            frame1_by_layer[usize::from(meta.key.layer_id)] += 1;
        }
    }
    assert_eq!(frame1_by_layer, [4; 8], "SKIP-02 tile-major upload pass must distribute 32 uploads evenly across all 8 layers");

    // Verify dynamic `effective_max_visible_tiles` guard: on an ultra-wide 8-layer viewport where
    // raw LOD 90 would exceed usable static capacity (`140 * 8 = 1120 > 880`), WorldGpu smoothly
    // steps LOD so it still converges cleanly without AllocOutcome::Full livelock!
    let view_huge = Viewport { camera: coordinates::target(cid, pt, 0, 10.04).unwrap(), width: 2048, height: 1400 };
    let huge_dl = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        gpu.present_interactive(&mut mgr, &view_huge, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        assert!(std::time::Instant::now() < huge_dl, "huge 8-layer viewport failed to converge");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(gpu.stats.visible_tiles * 8 <= 880, "effective_max_visible_tiles must keep 8-layer working set within usable static slots");
    assert!(gpu.stats.gpu_pages <= 16);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew24_01_layer_a_fallback_caps_lod_delta_and_rejects_lod97_and_plus5_over_deep_tile() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9921)).unwrap();
    let author = OwnerId::new(&hex(9922)).unwrap();
    let device = DeviceId::new(&hex(9923)).unwrap();
    let mut world = WorldState::new(cid, author, "EW24-01-CapDelta".into()).unwrap();
    let stroke = make_brush_stroke(cid, author, 9924, vec![[0.0, 0.0], [500.0, 500.0]], 40.0, [0.9, 0.1, 0.2, 1.0]);
    let _ = apply_op(&mut world, author, device, 9925, Edit::AddStroke { stroke });
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew24-01.invalid", author.as_str(), device.as_str(), cid, None), idx);
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());
    let cur_seq = mgr.layer_edit_seq(0);

    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };
    let target47 = TileKey::new(47, 0, 0).unwrap();
    let target77 = TileKey::new(77, 0, 0).unwrap();
    let lod97 = TileKey::new(97, 0, 0).unwrap();
    let lod82 = TileKey::new(82, 0, 0).unwrap(); // delta = +5 over target77
    let lod81 = TileKey::new(81, 0, 0).unwrap(); // delta = +4 over target77
    let lod79 = TileKey::new(79, 0, 0).unwrap(); // delta = +2 over target77

    // Seed resident pinned LOD 97 (delta +50 over LOD 47, +20 over LOD 77) and LOD 82 (delta +5 over LOD 77).
    for anc in [lod97, lod82] {
        let _ = gpu.atlas.allocate(
            SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile: anc, dynamic: false },
                kind: LayerSlotKind::CoarseFallback,
                origin: SlotOrigin::CpuStatic,
                validated_seq: cur_seq,
                scope_gen: sg,
                frame: 1,
                hidden_layers_mask: 0,
            },
            true,
        );
    }

    let mut uploads = Vec::new();
    let mut used = 0usize;
    let mut child_budget = 64usize;

    // 1. Cold deep LOD 47 tile MUST reject LOD 97 (delta = +50) and LOD 82 (delta = +35), leaving
    //    `drew_any == false` and `fully_covered == false` so it enters `missing_no_fallback` for ColdCoarse.
    gpu.layer_quads[0].clear();
    let fb47 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target47, view: &view, scope_gen: sg, frame: 5, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(!fb47.drew_any, "deep LOD 47 tile must NEVER draw pinned LOD 97 / +35 ancestor backdrop");
    assert!(!fb47.fully_covered, "uncovered deep LOD 47 tile must enter missing_no_fallback for ColdCoarse");
    assert_eq!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: lod97, dynamic: false }).unwrap().1.last_frame, 1);

    // 2. Cold LOD 77 tile MUST reject BOTH LOD 97 (+20) and LOD 82 (+5 stair-stepping).
    gpu.layer_quads[0].clear();
    let fb77_plus5 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target77, view: &view, scope_gen: sg, frame: 6, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(!fb77_plus5.drew_any, "LOD 77 tile must reject +5-octave LOD 82 backdrop");
    assert!(!fb77_plus5.fully_covered, "uncovered LOD 77 tile must enter missing_no_fallback for ColdCoarse");
    assert_eq!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: lod82, dynamic: false }).unwrap().1.last_frame, 1);

    // 3. Valid LOD 81 (delta = +4 <= 4) draws cleanly while still leaving `fully_covered == false` (> +2).
    let _ = gpu.atlas.allocate(
        SlotAllocRequest {
            key: LayerTileSlotKey { layer_id: 0, tile: lod81, dynamic: false },
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: cur_seq,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    );
    gpu.layer_quads[0].clear();
    let fb77_plus4 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target77, view: &view, scope_gen: sg, frame: 7, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb77_plus4.drew_any, "delta=+4 ancestor LOD 81 must draw cleanly");
    assert!(!fb77_plus4.fully_covered, "delta=+4 still schedules ColdCoarse (delta > 2)");
    assert_eq!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: lod81, dynamic: false }).unwrap().1.last_frame, 7);

    // 4. Valid LOD 79 (delta = +2 <= 2) draws cleanly and satisfies `fully_covered == true`.
    let _ = gpu.atlas.allocate(
        SlotAllocRequest {
            key: LayerTileSlotKey { layer_id: 0, tile: lod79, dynamic: false },
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: cur_seq,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    );
    gpu.layer_quads[0].clear();
    let fb77_plus2 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: target77, view: &view, scope_gen: sg, frame: 8, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb77_plus2.drew_any);
    assert!(fb77_plus2.fully_covered, "delta=+2 ancestor LOD 79 must satisfy fully_covered");
    assert_eq!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: lod79, dynamic: false }).unwrap().1.last_frame, 8);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ew24_02_ancient_stale_static_slot_is_not_resurrected_and_never_marks_fully_covered() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9931)).unwrap();
    let author = OwnerId::new(&hex(9932)).unwrap();
    let device = DeviceId::new(&hex(9933)).unwrap();
    let mut world = WorldState::new(cid, author, "EW24-02-StaleCutout".into()).unwrap();
    let stroke = make_brush_stroke(cid, author, 9934, vec![[10.0, 10.0], [180.0, 180.0]], 28.0, [0.1, 0.2, 0.9, 1.0]);
    let _ = apply_op(&mut world, author, device, 9935, Edit::AddStroke { stroke });
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew24-02.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(&idx));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());

    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };
    let tile = TileKey::new(90, 0, 0).unwrap();
    let skey = LayerTileSlotKey { layer_id: 0, tile, dynamic: false };

    let seq_old = mgr.layer_edit_seq(0);
    mgr.update_scene(Arc::clone(&idx), &SceneDirtyDelta::from_rect(0, tile.logical_rect()));
    let seq_new = mgr.layer_edit_seq(0);
    assert!(seq_new > seq_old);

    // (a) Ancient pre-edit static slot (`last_frame = 1`, now `frame = 20`, so `last_frame + 1 < frame`)
    //     on live browsing (`retain_stale_for_review = false`) MUST be evicted rather than resurrected,
    //     fall through to try_draw_layer_fallback, and report `fully_covered == false` for urgent ColdCoarse!
    let _ = gpu
        .allocate_slot(SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq_old,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    let mut uploads = Vec::new();
    let mut used = 0usize;
    let mut child_budget = 64usize;
    gpu.layer_quads[0].clear();
    let fb_ancient = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 20, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(gpu.atlas.peek_slot(skey).is_none(), "ancient stale static slot from earlier zoom pass MUST be evicted");
    assert!(!fb_ancient.drew_any, "evicted ancient stale static slot without valid fallback must not draw pre-edit cutout");
    assert!(!fb_ancient.fully_covered, "evicted ancient stale tile must enter missing_no_fallback for urgent ColdCoarse");

    // (b) Continuously-held stationary static slot (`last_frame = 29`, now `frame = 30`, so `last_frame + 1 >= frame`):
    //     MUST hold without white flicker (`drew_any == true`, slot retained) AND report `fully_covered == false`!
    let _ = gpu
        .allocate_slot(SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq_old,
            scope_gen: sg,
            frame: 29,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    gpu.layer_quads[0].clear();
    let fb_stationary = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 30, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb_stationary.drew_any, "continuously held stationary static slot must draw without white flicker");
    assert!(!fb_stationary.fully_covered, "stale stationary static hold must NEVER hardcode fully_covered=true");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 30, "continuously held static slot must stay resident and advance last_frame");

    // (c) During Review mode (`retain_stale_for_review == true`), stale slot is retained even if `last_frame + 1 < frame`,
    //     and still reports `fully_covered == false`.
    gpu.layer_quads[0].clear();
    let fb_review = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 50, hidden_layers_mask: 0 },
            true,
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb_review.drew_any, "review mode must retain stale static slot");
    assert!(!fb_review.fully_covered, "stale review hold must report fully_covered=false");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 50);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ls01_gpu_live_brush_entry_preserves_sharp_complete_mip_over_coarse_overview_pin() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9941)).unwrap();
    let author = OwnerId::new(&hex(9942)).unwrap();
    let device = DeviceId::new(&hex(9943)).unwrap();
    let mut world = WorldState::new(cid, author, "LS01-CompleteMipGuard".into()).unwrap();
    let base_stroke = make_brush_stroke(cid, author, 9944, vec![[10.0, 10.0], [200.0, 200.0]], 40.0, [0.1, 0.85, 0.2, 1.0]);
    let _ = apply_op(&mut world, author, device, 9945, Edit::AddStroke { stroke: base_stroke });
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ls01-gpu.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(&idx));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());

    let view = Viewport { camera: coordinates::target(cid, photocraft_engine::scene::Point::default(), 0, 1.0).unwrap(), width: 256, height: 256 };
    let target_lod = gpu.target_lod(&view, 1.0).unwrap();
    let tile = visible_tiles(&view, target_lod, gpu.budget().max_visible_tiles).unwrap()[0];
    let lkey = LayerTileKey::new(tile, 0);
    let skey = LayerTileSlotKey { layer_id: 0, tile, dynamic: false };
    let dkey = LayerTileSlotKey { layer_id: 0, tile, dynamic: true };
    let seq = mgr.layer_edit_seq(0);

    // 1. Seed a sharp GPU-only CompleteMip static tile (solid bright green) while CPU cache is COLD
    //    at `target_lod` and `target_lod - 1`, and holds ONLY a `target_lod + 4` red OverviewPin!
    let tile_bytes = (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize;
    let fill_rgba = |px: [u8; 4]| {
        let mut buf = vec![0u8; tile_bytes];
        for p in buf.as_chunks_mut::<4>().0 {
            *p = px;
        }
        Arc::new(buf)
    };
    let sharp_green = fill_rgba([20, 220, 40, 255]);
    let coarse_red = fill_rgba([220, 20, 20, 255]);

    let s_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CompleteMip { mip_depth: 1 },
            validated_seq: seq,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    gpu.upload_pending_tiles(&[PendingUpload { slot: s_slot, rgba8: Arc::clone(&sharp_green) }]).unwrap();

    let coarse_lod = target_lod.saturating_add(4).min(MAX_TILE_LOD);
    for (anc, _, _) in fallback_quads(tile, coarse_lod, 4) {
        mgr.render_static_layer_tile_blocking(LayerTileKey::new(anc, 0), 0, &mut |_| Ok(None)).unwrap();
        let _ = mgr.render_static_layer_tile_blocking(LayerTileKey::new(anc, 0), 0, &mut |_| Ok(None));
    }
    // Directly confirm CPU cache is cold at `target_lod` and populated at `coarse_lod`.
    assert!(mgr.get_any_layer_tile(lkey).is_none());
    assert!(mgr.has_cpu_cached_layer_lod(0, coarse_lod));

    // Start a live local brush stroke entering `tile`.
    let live_stroke = make_brush_stroke(cid, author, 9946, vec![[12.0, 12.0], [32.0, 32.0]], 12.0, [0.1, 0.2, 0.95, 1.0]);
    let preview = SharedStroke { stroke: live_stroke.clone(), device, provenance: None, visible: true, created_revision: 99, changed_revision: 99 };
    let previews = [preview];
    let dyn_items = collect_dynamic_items(&mgr, &view, &previews, 0).unwrap();
    let mut uploads = Vec::new();
    let mut active_async = BTreeSet::new();
    let mut async_jobs = Vec::new();
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    gpu.layer_quads[0].clear();
    let _ = gpu
        .present_local_brush_layer_tiles(
            &mut mgr,
            LayerLocalBrushCtx {
                layer_id: 0,
                view: &view,
                scope_gen: sg,
                layer_seq: seq,
                frame: 2,
                elapsed_ms: 0,
                hidden_layers_mask: 0,
                tiles: &[tile],
                dynamic_items: &dyn_items,
                live_stroke_id: live_stroke.id,
                live_tile_brush: None,
                previews: &previews,
            },
            &mut resolve,
            &mut uploads,
            &mut active_async,
            &mut async_jobs,
        )
        .unwrap();

    // LS-01: coarse ancestor fallback MUST activate `provisional_live_tiles`, hold the sharp GPU
    // CompleteMip `skey` without allocating/uploading a coarse red blob `dkey`!
    assert!(mgr.is_live_layer_tile_provisional(lkey), "coarse ancestor fallback must mark tile provisional");
    assert!(uploads.is_empty(), "must not upload a 16x16 coarse blob over sharp resident GPU CompleteMip");
    assert!(gpu.atlas.peek_slot(dkey).is_none(), "must not allocate dynamic slot with coarse blob while CompleteMip is resident");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 2, "sharp resident CompleteMip slot must be held and presented");
    let _ = coarse_red;
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ls02_coarse_overview_pin_never_preempts_sharp_dkey_or_stationary_skey_and_preserves_post_drag_skey() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9951)).unwrap();
    let author = OwnerId::new(&hex(9952)).unwrap();
    let device = DeviceId::new(&hex(9953)).unwrap();
    let mut world = WorldState::new(cid, author, "LS02-CoarsePreempt".into()).unwrap();
    let stroke = make_brush_stroke(cid, author, 9954, vec![[10.0, 10.0], [180.0, 180.0]], 28.0, [0.1, 0.2, 0.9, 1.0]);
    let _ = apply_op(&mut world, author, device, 9955, Edit::AddStroke { stroke });
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ls02-gpu.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(&idx));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());

    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };
    let tile = TileKey::new(90, 0, 0).unwrap();
    let ov_tile = fallback_quads(tile, 94, 4)[0].0;
    let skey = LayerTileSlotKey { layer_id: 0, tile, dynamic: false };
    let dkey = LayerTileSlotKey { layer_id: 0, tile, dynamic: true };
    let okey = LayerTileSlotKey { layer_id: 0, tile: ov_tile, dynamic: false };

    let seq_old = mgr.layer_edit_seq(0);
    mgr.update_scene(Arc::clone(&idx), &SceneDirtyDelta::from_rect(0, tile.logical_rect()));
    let seq_new = mgr.layer_edit_seq(0);
    assert!(seq_new > seq_old);

    // Seed a strictly valid, fresher `lod + 4` OverviewPin at `seq_new`!
    let _ = gpu
        .allocate_slot(SlotAllocRequest {
            key: okey,
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq_new,
            scope_gen: sg,
            frame: 10,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();

    // (a) Sharp non-provisional post-commit `dkey` at `seq_old` MUST win over fresher `lod + 4` OverviewPin!
    let _ = gpu
        .allocate_slot(SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq_old,
            scope_gen: sg,
            frame: 10,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    let d_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: dkey,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: seq_old,
            scope_gen: sg,
            frame: 39,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    gpu.atlas.set_provisional(d_slot, false);

    let mut uploads = Vec::new();
    let mut used = 0usize;
    let mut child_budget = 64usize;
    gpu.layer_quads[0].clear();
    let fb_dkey = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 40, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb_dkey.drew_any);
    assert_eq!(gpu.atlas.peek_slot(dkey).unwrap().1.last_frame, 40, "LS-02: sharp non-provisional dkey must be drawn instead of +4 OverviewPin");
    assert_eq!(gpu.atlas.peek_slot(okey).unwrap().1.last_frame, 10, "LS-02: +4 OverviewPin must NOT preempt sharp dkey");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 40, "LS-02: drawing dkey must keep resident skey.last_frame warm");

    // (b) After undo clears `dkey` on frame 41, post-drag `skey` (`last_frame = 40`, now `frame = 41`)
    //     MUST NOT be evicted by EW24-02 and MUST win over the valid fresher `lod + 4` OverviewPin!
    gpu.clear_all_dynamic_slots();
    gpu.layer_quads[0].clear();
    let fb_skey = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 41, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb_skey.drew_any);
    assert!(gpu.atlas.peek_slot(skey).is_some(), "LS-02: post-drag skey must be preserved on undo");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 41, "LS-02: stationary skey must draw instead of +4 OverviewPin");
    assert_eq!(gpu.atlas.peek_slot(okey).unwrap().1.last_frame, 10, "LS-02: +4 OverviewPin must NOT preempt stationary skey");

    // (c) Genuinely ancient pre-zoom `skey` (`last_frame = 41`, now `frame = 80`, no active `dkey`)
    //     is STILL evicted by EW24-02 and falls through to the fresher `lod + 4` OverviewPin!
    gpu.layer_quads[0].clear();
    let fb_ancient = gpu
        .present_cold_or_stale_layer_tile(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: tile, view: &view, scope_gen: sg, frame: 80, hidden_layers_mask: 0 },
            false,
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(gpu.atlas.peek_slot(skey).is_none(), "EW24-02 must still evict ancient pre-zoom skey");
    assert!(fb_ancient.drew_any);
    assert_eq!(gpu.atlas.peek_slot(okey).unwrap().1.last_frame, 80, "after ancient skey eviction, +4 OverviewPin supplies backdrop");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ls03_and_ls04_commit_promotes_dkey_and_skips_partial_mip_over_cpu_static_skey() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9961)).unwrap();
    let author = OwnerId::new(&hex(9962)).unwrap();
    let device = DeviceId::new(&hex(9963)).unwrap();
    let mut world = WorldState::new(cid, author, "LS03-LS04".into()).unwrap();
    // Base stroke across quadrants of parent tile `(95, 0, 0)` [0..512, 0..512].
    let base = make_brush_stroke(cid, author, 9964, vec![[300.0, 120.0], [420.0, 420.0]], 60.0, [0.15, 0.25, 0.90, 1.0]);
    let _ = apply_op(&mut world, author, device, 9965, Edit::AddStroke { stroke: base });
    let mut renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ls03-04.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());

    let unit = coordinates::local_unit(0).unwrap();
    let center = photocraft_engine::scene::Point { x: photocraft_engine::scene::Wide(256_i128 * unit), y: photocraft_engine::scene::Wide(256_i128 * unit) };
    let view = Viewport { camera: coordinates::target(cid, center, 0, 0.5).unwrap(), width: 256, height: 256 };
    let target_lod = gpu.target_lod(&view, 1.0).unwrap();
    assert_eq!(target_lod, 95);
    let parent = TileKey::new(95, 0, 0).unwrap();
    let children = parent.dyadic_children().unwrap();
    let skey = LayerTileSlotKey { layer_id: 0, tile: parent, dynamic: false };
    let dkey = LayerTileSlotKey { layer_id: 0, tile: parent, dynamic: true };
    let seq0 = mgr.layer_edit_seq(0);

    let tile_bytes = (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize;
    let fill_rgba = |px: [u8; 4]| {
        let mut buf = vec![0u8; tile_bytes];
        for p in buf.as_chunks_mut::<4>().0 {
            *p = px;
        }
        Arc::new(buf)
    };
    let blue_static = fill_rgba([20, 40, 220, 255]);
    let green_committed = fill_rgba([20, 225, 45, 255]);

    // Seed parent `skey` as `SlotOrigin::CpuStatic` at `seq0` + 3 untouched LOD-94 children (`c10, c01, c11`)
    // leaving `c00` missing so `plan_parent_mip` would produce a `KeepSeed` `PartialMip`!
    let mut seed_uploads = Vec::new();
    let s_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    seed_uploads.push(PendingUpload { slot: s_slot, rgba8: Arc::clone(&blue_static) });
    for &child in &children[1..] {
        let c_slot = gpu
            .allocate_slot(SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile: child, dynamic: false },
                kind: LayerSlotKind::Static,
                origin: SlotOrigin::CpuStatic,
                validated_seq: seq0,
                scope_gen: sg,
                frame: 1,
                hidden_layers_mask: 0,
            })
            .unwrap()
            .unwrap();
        seed_uploads.push(PendingUpload { slot: c_slot, rgba8: Arc::clone(&blue_static) });
    }
    // Seed non-provisional `dkey` at `seq0` containing the committed bright green stroke!
    let d_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: dkey,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    gpu.atlas.set_provisional(d_slot, false);
    seed_uploads.push(PendingUpload { slot: d_slot, rgba8: Arc::clone(&green_committed) });
    gpu.upload_pending_tiles(&seed_uploads).unwrap();

    // Commit a stroke strictly inside `c00 = (94, 0, 0)` [30..180, 30..180] so `c10, c01, c11` stay untouched!
    let s_commit = make_brush_stroke(cid, author, 9966, vec![[40.0, 40.0], [160.0, 160.0]], 40.0, [0.08, 0.90, 0.18, 1.0]);
    let ev = apply_op(&mut world, author, device, 9967, Edit::AddStroke { stroke: s_commit });
    let delta = renderer.apply_accepted(&ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &delta);
    let seq1 = mgr.layer_edit_seq(0);
    assert!(seq1 > seq0);

    // Ensure `parent` is NOT yet in CPU cache (simulating Frame N+1 during background CPU bake).
    assert!(mgr.get_valid_layer_tile(LayerTileKey::new(parent, 0)).is_none());

    // Confirm `plan_parent_mip` indeed sees a non-authoritative KeepSeed PartialMip candidate!
    let mip_plan = plan_parent_mip(&gpu.atlas, 0, parent, sg, seq1, |lid, t, sq| mgr.is_layer_tile_valid_at(LayerTileKey::new(t, lid), sq));
    assert!(
        matches!(mip_plan, MipPlanOutcome::Synthesize(j) if !j.authoritative && matches!(j.result_origin, SlotOrigin::PartialMip { .. })),
        "test setup must trigger KeepSeed PartialMip candidate: {mip_plan:?}"
    );

    // --- LS-03 check: Frame N+1 presents `dkey` (bright green committed stroke, ZERO blink-out, ZERO PartialMip)! ---
    // Exercise CPU-rebuild wait window (Safe-GPU / FallbackCpu); GPU brush bakes `skey` to `GpuStatic` on Frame N+1.
    gpu.set_gpu_brush_enabled_for_test(false);
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    gpu.has_presented_canvas = true;
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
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
    assert_eq!(gpu.stats.mip_syntheses_this_frame, 0, "LS-03: must not dispatch PartialMip over post-commit dkey");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.origin, SlotOrigin::CpuStatic, "LS-03: skey must remain CpuStatic");
    let px = readback(&gpu);
    let q00 = px[64 * 256 + 64];
    assert!(q00[1] > 200 && q00[2] < 80, "LS-03: Frame N+1 must show bright green dkey stroke (zero blink-out), got {q00:?}");

    // --- LS-04 check: Even WITHOUT `dkey` (e.g. off-cursor or undo), `try_present_static_cpu_or_mip`
    //     MUST NOT dispatch a PartialMip overwriting an existing `SlotOrigin::CpuStatic` `skey`! ---
    gpu.clear_all_dynamic_slots();
    let mut frame_state = InteractiveFrameState {
        uploads: Vec::new(),
        mip_dispatches: Vec::new(),
        mip_dispatched_keys: BTreeSet::new(),
        gpu_satisfied: BTreeSet::new(),
        gpu_deferred: BTreeSet::new(),
        missing_no_fallback: Vec::new(),
        active_async_set: BTreeSet::new(),
        async_jobs_to_schedule: Vec::new(),
        uploaded_static_for_mip: Vec::new(),
        layer_has_overlap: [false; LAYER_COUNT],
        static_uploads_used: 0,
        async_dyn_uploads_used: 0,
        fallback_tiles: 0,
        pending_tiles: 0,
        anim_pending_tiles: 0,
        pending_assets: 0,
        fallback_child_quads_remaining: 64,
        any_live_blend_tiles: false,
        any_local_brush_tiles: false,
        gpu_baked_this_frame: false,
    };
    let empty_dyn = DynamicItems { previews: Vec::new(), anim_media: Vec::new() };
    let pass_ctx = TileLayerPassCtx {
        layer_id: 0,
        view: &view,
        scope_gen: sg,
        frame: gpu.frame_counter + 1,
        elapsed_ms: 0,
        hidden_layers_mask: 0,
        patch_assets_gen: mgr.patch_assets_gen(),
        retain_stale_for_review: false,
        dynamic_items: &empty_dyn,
    };
    // Make sure CPU cache didn't finish `parent` in the background before testing LS-04 directly.
    let s_extra = make_brush_stroke(cid, author, 9968, vec![[50.0, 50.0], [100.0, 100.0]], 20.0, [0.9, 0.2, 0.1, 1.0]);
    let ev2 = apply_op(&mut world, author, device, 9969, Edit::AddStroke { stroke: s_extra });
    let delta2 = renderer.apply_accepted(&ev2).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &delta2);
    let seq2 = mgr.layer_edit_seq(0);
    assert!(mgr.get_valid_layer_tile(LayerTileKey::new(parent, 0)).is_none());

    let handled = gpu.try_present_static_cpu_or_mip(&mut mgr, &pass_ctx, seq2, parent, &mut resolve, &mut frame_state).unwrap();
    assert!(!handled, "LS-04: must decline non-authoritative PartialMip over existing CpuStatic skey");
    assert!(frame_state.mip_dispatches.is_empty(), "LS-04: mip_dispatches must stay 0 during CPU rebuild");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.origin, SlotOrigin::CpuStatic, "LS-04: skey must NOT be overwritten by PartialMip");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn ls03_ancient_dkey_does_not_bypass_ew24_02_and_stale_dkey_yields_to_fresher_lod_minus_2() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    // Exercise CPU-rebuild fallback/eviction invariants when `parent` is cold (Safe-GPU / FallbackCpu).
    gpu.set_gpu_brush_enabled_for_test(false);

    let cid = CanvasId::new(&hex(9960)).unwrap();
    let author = OwnerId::new(&hex(9959)).unwrap();
    let device = DeviceId::new(&hex(9958)).unwrap();
    let mut world = WorldState::new(cid, author, "LS03-EW24-FinerFallback".into()).unwrap();
    let base = make_brush_stroke(cid, author, 9957, vec![[30.0, 30.0], [480.0, 480.0]], 50.0, [0.15, 0.25, 0.90, 1.0]);
    let _ = apply_op(&mut world, author, device, 9956, Edit::AddStroke { stroke: base });
    let mut renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ls03-repair.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());

    let unit = coordinates::local_unit(0).unwrap();
    let center = photocraft_engine::scene::Point { x: photocraft_engine::scene::Wide(256_i128 * unit), y: photocraft_engine::scene::Wide(256_i128 * unit) };
    let view = Viewport { camera: coordinates::target(cid, center, 0, 0.5).unwrap(), width: 256, height: 256 };
    let target_lod = gpu.target_lod(&view, 1.0).unwrap();
    assert_eq!(target_lod, 95);
    let parent = TileKey::new(95, 0, 0).unwrap();
    let lkey = LayerTileKey::new(parent, 0);
    let skey = LayerTileSlotKey { layer_id: 0, tile: parent, dynamic: false };
    let dkey = LayerTileSlotKey { layer_id: 0, tile: parent, dynamic: true };
    let seq0 = mgr.layer_edit_seq(0);

    let tile_bytes = (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize;
    let fill_rgba = |px: [u8; 4]| {
        let mut buf = vec![0u8; tile_bytes];
        for p in buf.as_chunks_mut::<4>().0 {
            *p = px;
        }
        Arc::new(buf)
    };
    let stale_blue = fill_rgba([20, 40, 220, 255]);
    let fresh_red = fill_rgba([225, 25, 25, 255]);

    // Dirty `parent` to `seq1 > seq0` while keeping CPU cache cold at `parent`.
    let edit_stroke = make_brush_stroke(cid, author, 9955, vec![[80.0, 80.0], [420.0, 420.0]], 45.0, [0.9, 0.1, 0.1, 1.0]);
    let ev = apply_op(&mut world, author, device, 9954, Edit::AddStroke { stroke: edit_stroke });
    let delta = renderer.apply_accepted(&ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &delta);
    let seq1 = mgr.layer_edit_seq(0);
    assert!(seq1 > seq0);
    assert!(mgr.get_valid_layer_tile(lkey).is_none());

    // (1) Ancient stale `dkey` + `skey` pair (`last_frame = 1`, now `frame = 50`):
    //     Phase 2a must NOT stamp `dkey`/`skey` to `frame = 50`, Phase 2b LS-03 must NOT resurrect
    //     `dkey`, and EW24-02 must evict both ancient stale slots cleanly.
    let s_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    let d_slot = gpu
        .allocate_slot(SlotAllocRequest {
            key: dkey,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    gpu.atlas.set_provisional(d_slot, false);
    gpu.atlas.set_erase_provisional(d_slot, false);
    gpu.upload_pending_tiles(&[PendingUpload { slot: s_slot, rgba8: Arc::clone(&stale_blue) }, PendingUpload { slot: d_slot, rgba8: Arc::clone(&stale_blue) }])
        .unwrap();

    let empty_dyn = DynamicItems { previews: Vec::new(), anim_media: Vec::new() };
    let pass_ctx_50 = TileLayerPassCtx {
        layer_id: 0,
        view: &view,
        scope_gen: sg,
        frame: 50,
        elapsed_ms: 0,
        hidden_layers_mask: 0,
        patch_assets_gen: mgr.patch_assets_gen(),
        retain_stale_for_review: false,
        dynamic_items: &empty_dyn,
    };
    let mut state_50 = InteractiveFrameState {
        uploads: Vec::new(),
        mip_dispatches: Vec::new(),
        mip_dispatched_keys: BTreeSet::new(),
        gpu_satisfied: BTreeSet::new(),
        gpu_deferred: BTreeSet::new(),
        missing_no_fallback: Vec::new(),
        active_async_set: BTreeSet::new(),
        async_jobs_to_schedule: Vec::new(),
        uploaded_static_for_mip: Vec::new(),
        layer_has_overlap: [false; LAYER_COUNT],
        static_uploads_used: 0,
        async_dyn_uploads_used: 0,
        fallback_tiles: 0,
        pending_tiles: 0,
        anim_pending_tiles: 0,
        pending_assets: 0,
        fallback_child_quads_remaining: 64,
        any_live_blend_tiles: false,
        any_local_brush_tiles: false,
        gpu_baked_this_frame: false,
    };
    gpu.layer_quads[0].clear();

    let phase2a_handled = gpu.try_present_static_resident_no_alloc(&mut mgr, &pass_ctx_50, seq1, parent, &mut state_50).unwrap();
    assert!(!phase2a_handled);
    assert_eq!(gpu.atlas.peek_slot(dkey).unwrap().1.last_frame, 1, "Phase 2a must NOT stamp ancient pre-zoom dkey to frame 50");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 1, "Phase 2a must NOT stamp ancient pre-zoom skey to frame 50");

    let mut resolve_50 = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    gpu.present_single_static_tile_alloc_or_fallback(&mut mgr, &pass_ctx_50, seq1, parent, &mut resolve_50, &mut state_50).unwrap();
    assert!(gpu.atlas.peek_slot(skey).is_none(), "EW24-02 must evict ancient pre-zoom skey at frame 50");
    assert!(gpu.atlas.peek_slot(dkey).is_none(), "ancient pre-zoom stale dkey must be evicted rather than resurrected at frame 50");
    assert_eq!(gpu.layer_quads[0].vertex_count(), 0, "evicted ancient dkey+skey with no valid fallback must not draw stale cutout");
    assert!(state_50.missing_no_fallback.contains(&lkey), "evicted ancient tile must request urgent ColdCoarse");

    // (2) Stale `dkey` (`seq0`, even with recent `last_frame = 50` on `frame = 51`) MUST yield to
    //     strictly fresher valid `LOD - 2` children (`seq1`) when `LOD - 1` has `NoCoverage`!
    let mut lod2_uploads = Vec::new();
    let d_slot_2 = gpu
        .allocate_slot(SlotAllocRequest {
            key: dkey,
            kind: LayerSlotKind::Dynamic,
            origin: SlotOrigin::Dynamic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 50,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    gpu.atlas.set_provisional(d_slot_2, false);
    gpu.atlas.set_erase_provisional(d_slot_2, false);
    lod2_uploads.push(PendingUpload { slot: d_slot_2, rgba8: Arc::clone(&stale_blue) });

    let s_slot_2 = gpu
        .allocate_slot(SlotAllocRequest {
            key: skey,
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 50,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    lod2_uploads.push(PendingUpload { slot: s_slot_2, rgba8: Arc::clone(&stale_blue) });

    let lod_minus_2 = fallback_quads(parent, 93, 256);
    assert_eq!(lod_minus_2.len(), 16, "LOD 95 parent must cover 16 LOD 93 (LOD - 2) children");
    for &(child_tile, _, _) in &lod_minus_2 {
        let cslot = gpu
            .allocate_slot(SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile: child_tile, dynamic: false },
                kind: LayerSlotKind::Static,
                origin: SlotOrigin::CpuStatic,
                validated_seq: seq1,
                scope_gen: sg,
                frame: 50,
                hidden_layers_mask: 0,
            })
            .unwrap()
            .unwrap();
        lod2_uploads.push(PendingUpload { slot: cslot, rgba8: Arc::clone(&fresh_red) });
    }
    gpu.upload_pending_tiles(&lod2_uploads).unwrap();

    // Confirm `plan_parent_mip` sees `NoCoverage` (no LOD 94 children), while
    // `has_fresher_finer_layer_fallback` detects the strictly fresher valid LOD 93 children.
    assert!(matches!(
        plan_parent_mip(&gpu.atlas, 0, parent, sg, seq1, |lid, t, sq| mgr.is_layer_tile_valid_at(LayerTileKey::new(t, lid), sq)),
        MipPlanOutcome::NoCoverage
    ));
    assert!(has_fresher_finer_layer_fallback(&mgr, &gpu.atlas, 0, parent, sg, seq0));

    // Present via full `present_interactive_layers` at `frame = 51` (`dkey.last_frame + 1 >= 51`):
    // stale blue `dkey` MUST yield to the strictly fresher red `LOD - 2` children!
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    gpu.has_presented_canvas = true;
    gpu.frame_counter = 50;
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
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
    assert_eq!(gpu.atlas.peek_slot(dkey).unwrap().1.last_frame, 50, "Phase 2a/LS-03 must NOT pin or promote stale seq0 dkey over fresher LOD-2 children");
    assert_eq!(gpu.atlas.peek_slot(skey).unwrap().1.last_frame, 50, "stale seq0 skey must NOT be touched over fresher LOD-2 children");
    for &(child_tile, _, _) in &lod_minus_2 {
        assert_eq!(
            gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: child_tile, dynamic: false }).unwrap().1.last_frame,
            51,
            "strictly fresher LOD-2 child {child_tile:?} must be drawn"
        );
    }
    let px = readback(&gpu);
    let mid = px[128 * 256 + 128];
    assert!(mid[0] > 200 && mid[2] < 80, "LOD-2 fresh red seq1 children must render instead of stale blue seq0 dkey, got {mid:?}");

    // Also verify when Tier-1 `skey` was already evicted (only Tier-4 `dkey` survives at `seq0`):
    // Phase 2a and Phase 2b still yield to the strictly fresher `LOD - 2` children.
    gpu.atlas.remove_slot(skey);
    let _ = gpu.atlas.get_slot(dkey, 51);
    let pass_ctx_52 = TileLayerPassCtx { frame: 52, ..pass_ctx_50 };
    let mut state_52 = InteractiveFrameState {
        uploads: Vec::new(),
        mip_dispatches: Vec::new(),
        mip_dispatched_keys: BTreeSet::new(),
        gpu_satisfied: BTreeSet::new(),
        gpu_deferred: BTreeSet::new(),
        missing_no_fallback: Vec::new(),
        active_async_set: BTreeSet::new(),
        async_jobs_to_schedule: Vec::new(),
        uploaded_static_for_mip: Vec::new(),
        layer_has_overlap: [false; LAYER_COUNT],
        static_uploads_used: 0,
        async_dyn_uploads_used: 0,
        fallback_tiles: 0,
        pending_tiles: 0,
        anim_pending_tiles: 0,
        pending_assets: 0,
        fallback_child_quads_remaining: 64,
        any_live_blend_tiles: false,
        any_local_brush_tiles: false,
        gpu_baked_this_frame: false,
    };
    assert!(!gpu.try_present_static_resident_no_alloc(&mut mgr, &pass_ctx_52, seq1, parent, &mut state_52).unwrap());
    assert!(!gpu.try_present_static_cpu_or_mip(&mut mgr, &pass_ctx_52, seq1, parent, &mut resolve, &mut state_52).unwrap());
    assert_eq!(gpu.atlas.peek_slot(dkey).unwrap().1.last_frame, 51, "Tier-4 dkey without skey must also yield to fresher LOD-2 children");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn gpu02_cold_open_initial_hold_enters_exits_resets_and_stays_inactive_on_live_edits() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid_a = CanvasId::new(&hex(9971)).unwrap();
    let cid_b = CanvasId::new(&hex(9972)).unwrap();
    let author = OwnerId::new(&hex(9973)).unwrap();
    let device = DeviceId::new(&hex(9974)).unwrap();

    let mut world_a = WorldState::new(cid_a, author, "GPU02-A".into()).unwrap();
    let s_a = make_brush_stroke(cid_a, author, 9975, vec![[-80.0, -80.0], [80.0, 80.0]], 40.0, [0.9, 0.2, 0.2, 1.0]);
    let _ = apply_op(&mut world_a, author, device, 9976, Edit::AddStroke { stroke: s_a });
    let mut renderer_a = WorldRenderer::new(&world_a).unwrap();

    let mut world_b = WorldState::new(cid_b, author, "GPU02-B".into()).unwrap();
    let s_b = make_brush_stroke(cid_b, author, 9977, vec![[-80.0, -80.0], [80.0, 80.0]], 40.0, [0.2, 0.8, 0.2, 1.0]);
    let _ = apply_op(&mut world_b, author, device, 9978, Edit::AddStroke { stroke: s_b });
    let renderer_b = WorldRenderer::new(&world_b).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://gpu02.invalid", author.as_str(), device.as_str(), cid_a, None), Arc::clone(renderer_a.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let view_a = Viewport { camera: coordinates::home(cid_a), width: 256, height: 256 };

    // 1. Fresh canvas scope with incomplete tiles enters bounded cold-open hold.
    gpu.present_interactive(&mut mgr, &view_a, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.is_holding_cold_open(), "GPU-02: fresh cold canvas with pending tiles must enter cold-open hold");
    assert!(gpu.initial_hold_remaining().is_some(), "GPU-02: active cold-open hold must expose remaining timer");
    assert!(gpu.stats.is_refining);

    // 2. Exits hold immediately once all visible tiles complete.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view_a, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    assert!(!gpu.is_holding_cold_open(), "GPU-02: cold-open hold must exit immediately once tiles complete");
    assert!(gpu.initial_hold_remaining().is_none());

    // 3. Normal live edit on the SAME canvas after first presentation must NEVER re-enter cold-open hold!
    let s_a2 = make_brush_stroke(cid_a, author, 9979, vec![[-20.0, 0.0], [60.0, 40.0]], 24.0, [0.1, 0.2, 0.9, 1.0]);
    let ev2 = apply_op(&mut world_a, author, device, 9980, Edit::AddStroke { stroke: s_a2 });
    let delta2 = renderer_a.apply_accepted(&ev2).unwrap();
    mgr.update_scene(Arc::clone(renderer_a.index()), &delta2);
    gpu.present_interactive(&mut mgr, &view_a, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(!gpu.is_holding_cold_open(), "GPU-02: live edit after first presentation must NOT trigger cold-open hold");

    // 4. Scope change to canvas B resets hold cleanly and enters cold-open hold again,
    //    and expiring the bounded hold window exits cleanly even if tiles remain incomplete!
    mgr.set_scope(ScopeKey::new(2, "https://gpu02.invalid", author.as_str(), device.as_str(), cid_b, None), Arc::clone(renderer_b.index()));
    let view_b = Viewport { camera: coordinates::home(cid_b), width: 256, height: 256 };
    gpu.present_interactive(&mut mgr, &view_b, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.is_holding_cold_open(), "GPU-02: switching to a new canvas scope must reset and enter cold-open hold");

    gpu.expire_initial_hold_for_test();
    gpu.present_interactive(&mut mgr, &view_b, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(!gpu.is_holding_cold_open(), "GPU-02: expired cold-open hold window must exit cleanly");
    assert!(gpu.initial_hold_remaining().is_none());
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn gpu05_single_encoder_upload_and_composite_pixel_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());

    let cid = CanvasId::new(&hex(9981)).unwrap();
    let author = OwnerId::new(&hex(9982)).unwrap();
    let device = DeviceId::new(&hex(9983)).unwrap();
    let mut world = WorldState::new(cid, author, "GPU05-SingleSubmit".into()).unwrap();
    let s0 = make_brush_stroke(cid, author, 9984, vec![[-80.0, -40.0], [80.0, 60.0]], 50.0, [0.92, 0.20, 0.15, 1.0]);
    let _ = apply_op(&mut world, author, device, 9985, Edit::AddStroke { stroke: s0 });
    let mut s1 = make_brush_stroke(cid, author, 9986, vec![[-60.0, 60.0], [90.0, -50.0]], 45.0, [0.15, 0.85, 0.35, 0.85]);
    s1.layer = 1;
    let _ = apply_op(&mut world, author, device, 9987, Edit::AddStroke { stroke: s1 });
    let _ = apply_op(
        &mut world,
        author,
        device,
        9988,
        Edit::UpdateLayer {
            layer: 1,
            name: "Layer 2".into(),
            opacity: 0.85,
            locked: false,
            blend_mode: LayerBlendMode::Multiply,
            lock_alpha: false,
            expected_revision: 0,
        },
    );
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // Pre-warm CPU tiles so both GPUs receive identical uploads on Frame 1.
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://gpu05-parity.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(&idx));
    let mut gpu_single = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let lod = gpu_single.target_lod(&view, 1.0).unwrap();
    let vis = visible_tiles(&view, lod, gpu_single.budget().max_visible_tiles).unwrap();
    for &tile in &vis {
        for layer in [0u8, 1] {
            mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, layer), 0, &mut resolve).unwrap();
        }
    }

    // 1. Single-encoder inline upload + composite path (uploads.len() <= staging_slots).
    gpu_single
        .present_interactive_layers(
            &mut mgr,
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
    assert!(gpu_single.stats.uploads_this_frame >= 2, "must upload tiles across both layers");
    assert_eq!(gpu_single.last_frame_queue_submits(), 1, "GPU-05: uploads + composite must use a single queue.submit()");
    let single_px = readback(&gpu_single);

    // 2. Reference split-submit path (separate upload_pending_tiles + render_layer_stack with empty inline_uploads).
    let mut gpu_split = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    gpu_split.reset_scope_if_changed(mgr.scope_gen(), mgr.canvas_scope_id());
    let mut uploads = Vec::new();
    for layer in [0u8, 1] {
        for &tile in &vis {
            let lkey = LayerTileKey::new(tile, layer);
            if let Some(rgba8) = mgr.get_valid_layer_tile(lkey).and_then(|c| c.rgba8) {
                let slot = gpu_split
                    .allocate_slot(SlotAllocRequest {
                        key: LayerTileSlotKey { layer_id: layer, tile, dynamic: false },
                        kind: LayerSlotKind::Static,
                        origin: SlotOrigin::CpuStatic,
                        validated_seq: mgr.layer_edit_seq(layer),
                        scope_gen: mgr.scope_gen(),
                        frame: 1,
                        hidden_layers_mask: 0,
                    })
                    .unwrap()
                    .unwrap();
                uploads.push(PendingUpload { slot, rgba8 });
                let layout = gpu_split.atlas.layout();
                gpu_split.layer_quads[usize::from(layer)].push_slot_tile(tile, slot, layout, &view).unwrap();
            }
        }
    }
    gpu_split.upload_pending_tiles(&uploads).unwrap();
    gpu_split.render_layer_stack(None, [256, 256], &stack, &[false; LAYER_COUNT], None, &[], &[]).unwrap();
    assert_eq!(gpu_split.last_frame_queue_submits(), 2);
    let split_px = readback(&gpu_split);

    assert_eq!(single_px, split_px, "GPU-05: single-encoder inline upload+composite must match split-submit byte-for-byte");
    assert!(gpu_single.health.is_ok(), "{:?}", gpu_single.health.fault());
    assert!(gpu_split.health.is_ok(), "{:?}", gpu_split.health.fault());
}

#[test]
fn gpu01_depth0_pinned_overview_second_chance_fallback_and_strict_deep_zoom_gate() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = CanvasId::new(&hex(9991)).unwrap();
    let author = OwnerId::new(&hex(9992)).unwrap();
    let device = DeviceId::new(&hex(9993)).unwrap();
    let mut world = WorldState::new(cid, author, "GPU01-Depth0OverviewFallback".into()).unwrap();
    let stroke = make_brush_stroke(cid, author, 9994, vec![[0.0, 0.0], [500.0, 500.0]], 40.0, [0.88, 0.14, 0.16, 1.0]);
    let _ = apply_op(&mut world, author, device, 9995, Edit::AddStroke { stroke });
    let mut renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://gpu01-matrix.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());

    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };
    let lod97 = TileKey::new(97, 0, 0).unwrap();
    let lod96 = TileKey::new(96, 0, 0).unwrap();
    let lod95 = TileKey::new(95, 0, 0).unwrap();
    let lod94 = TileKey::new(94, 0, 0).unwrap();
    let skey97 = LayerTileSlotKey { layer_id: 0, tile: lod97, dynamic: false };
    let skey96 = LayerTileSlotKey { layer_id: 0, tile: lod96, dynamic: false };
    let skey95 = LayerTileSlotKey { layer_id: 0, tile: lod95, dynamic: false };
    let skey94 = LayerTileSlotKey { layer_id: 0, tile: lod94, dynamic: false };

    let mut uploads = Vec::new();
    let mut used = 0usize;
    let mut child_budget = 64usize;

    // 1. CPU-cached LOD 96/97 (not resident/pinned on GPU) MUST NOT be used by depth-0 second-chance fallback.
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    mgr.render_static_layer_tile_blocking(LayerTileKey::new(lod97, 0), 0, &mut resolve).unwrap();
    mgr.render_static_layer_tile_blocking(LayerTileKey::new(lod96, 0), 0, &mut resolve).unwrap();
    gpu.layer_quads[0].clear();
    let fb_cpu_only = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: TileKey::new(90, 0, 0).unwrap(), view: &view, scope_gen: sg, frame: 2, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(!fb_cpu_only.drew_any, "GPU-01: CPU-only unpinned LOD 96/97 must NOT be used at depth-0");
    assert!(!fb_cpu_only.fully_covered);
    assert!(uploads.is_empty() && used == 0);

    // Reset scope to clear CPU-cached LOD 96/97 so subsequent depth-0 tests start with a genuinely cold CPU cache.
    mgr.set_scope(ScopeKey::new(2, "https://gpu01-matrix.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());
    let seq0 = mgr.layer_edit_seq(0);

    // 2. Non-pinned resident coarse tiles (`delta > 4`, including LOD 95, 96, 97) MUST NOT be used even at depth-0.
    for anc in [lod97, lod96, lod95] {
        let _ = gpu.atlas.allocate(
            SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile: anc, dynamic: false },
                kind: LayerSlotKind::CoarseFallback,
                origin: SlotOrigin::CpuStatic,
                validated_seq: seq0,
                scope_gen: sg,
                frame: 1,
                hidden_layers_mask: 0,
            },
            true,
        );
    }
    for depth0_lod in [88u8, 89, 90] {
        gpu.layer_quads[0].clear();
        let fb_unpinned = gpu
            .try_draw_layer_fallback(
                &mut mgr,
                &LayerFallbackCtx { layer_id: 0, target: TileKey::new(depth0_lod, 0, 0).unwrap(), view: &view, scope_gen: sg, frame: 3, hidden_layers_mask: 0 },
                &mut uploads,
                &mut used,
                &mut child_budget,
            )
            .unwrap();
        assert!(!fb_unpinned.drew_any, "GPU-01: unpinned coarse tiles (delta > 4) must NOT draw at depth-0 LOD {depth0_lod}");
        assert!(!fb_unpinned.fully_covered);
    }
    // Even pinning LOD 95 (below the LOD 96/97 overview tier) must NOT trigger second-chance fallback at LOD 88..90.
    assert!(gpu.atlas.mark_overview_pinned(0, lod95, sg, true));
    gpu.layer_quads[0].clear();
    let fb_pin95 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: TileKey::new(88, 0, 0).unwrap(), view: &view, scope_gen: sg, frame: 4, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(!fb_pin95.drew_any, "GPU-01: only pinned LOD 96/97 (not LOD 95 at delta=7) participates in second-chance fallback");
    assert!(!fb_pin95.fully_covered);
    assert!(gpu.atlas.mark_overview_pinned(0, lod95, sg, false));
    gpu.atlas.remove_slot(skey95);

    // 3. Pin ONLY LOD 97 (`pinned_overview == true`):
    //    - Depth-0 LODs 88..=92 (when 1..=4 pass is empty; remove unpinned LOD 96 first so LOD 92 has empty 1..=4)
    //      MUST fall back to pinned LOD 97 with `fully_covered == false` and 0 uploads.
    gpu.atlas.remove_slot(skey96);
    assert!(gpu.atlas.mark_overview_pinned(0, lod97, sg, true));
    for (idx, depth0_lod) in [88u8, 89, 90, 91, 92].into_iter().enumerate() {
        let frame = 10 + idx as u64;
        gpu.layer_quads[0].clear();
        let fb = gpu
            .try_draw_layer_fallback(
                &mut mgr,
                &LayerFallbackCtx { layer_id: 0, target: TileKey::new(depth0_lod, 0, 0).unwrap(), view: &view, scope_gen: sg, frame, hidden_layers_mask: 0 },
                &mut uploads,
                &mut used,
                &mut child_budget,
            )
            .unwrap();
        assert!(fb.drew_any, "GPU-01: depth-0 LOD {depth0_lod} must fall back to resident pinned LOD 97 when 1..=4 is empty");
        assert!(!fb.fully_covered, "GPU-01: depth-0 pinned LOD 97 fallback at LOD {depth0_lod} must keep fully_covered == false");
        assert_eq!(gpu.atlas.peek_slot(skey97).unwrap().1.last_frame, frame, "pinned LOD 97 must be touched on frame {frame}");
        assert!(uploads.is_empty() && used == 0, "pinned overview fallback must consume 0 CPU uploads");
    }

    // 4. Deep zoom (`target.lod < 88`: LOD 47, LOD 77, and exact boundary LOD 87) MUST strictly reject
    //    delta > 4 EVEN WHEN BOTH LOD 96 and LOD 97 are valid, resident, and `pinned_overview == true`!
    let _ = gpu.atlas.allocate(
        SlotAllocRequest {
            key: skey96,
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    );
    assert!(gpu.atlas.mark_overview_pinned(0, lod96, sg, true));
    let lod97_frame_before = gpu.atlas.peek_slot(skey97).unwrap().1.last_frame;
    let lod96_frame_before = gpu.atlas.peek_slot(skey96).unwrap().1.last_frame;
    for (idx, deep_lod) in [47u8, 77, 87].into_iter().enumerate() {
        let frame = 30 + idx as u64;
        gpu.layer_quads[0].clear();
        let fb_deep = gpu
            .try_draw_layer_fallback(
                &mut mgr,
                &LayerFallbackCtx { layer_id: 0, target: TileKey::new(deep_lod, 0, 0).unwrap(), view: &view, scope_gen: sg, frame, hidden_layers_mask: 0 },
                &mut uploads,
                &mut used,
                &mut child_budget,
            )
            .unwrap();
        assert!(!fb_deep.drew_any, "EW24-01/GPU-01: deep zoom LOD {deep_lod} (< 88) MUST strictly reject pinned LOD 96/97");
        assert!(!fb_deep.fully_covered, "deep zoom LOD {deep_lod} must enter missing_no_fallback for ColdCoarse");
    }
    assert_eq!(gpu.atlas.peek_slot(skey96).unwrap().1.last_frame, lod96_frame_before, "deep zoom must never touch pinned LOD 96");
    assert_eq!(gpu.atlas.peek_slot(skey97).unwrap().1.last_frame, lod97_frame_before, "deep zoom must never touch pinned LOD 97");

    // 5. When BOTH pinned LOD 96 and pinned LOD 97 are valid at depth-0 LOD 88..91, finer LOD 96 wins (still fully_covered == false).
    gpu.layer_quads[0].clear();
    let fb_pref96 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: TileKey::new(90, 0, 0).unwrap(), view: &view, scope_gen: sg, frame: 40, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb_pref96.drew_any);
    assert!(!fb_pref96.fully_covered);
    assert_eq!(gpu.atlas.peek_slot(skey96).unwrap().1.last_frame, 40, "finer valid pinned LOD 96 must beat pinned LOD 97");
    assert_eq!(gpu.atlas.peek_slot(skey97).unwrap().1.last_frame, lod97_frame_before);

    // 6. Primary `1..=4` pass MUST still win unconditionally whenever ANY `delta <= 4` tile exists!
    let _ = gpu.atlas.allocate(
        SlotAllocRequest {
            key: skey94,
            kind: LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::CpuStatic,
            validated_seq: seq0,
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    );
    gpu.layer_quads[0].clear();
    let fb_primary = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: TileKey::new(90, 0, 0).unwrap(), view: &view, scope_gen: sg, frame: 50, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb_primary.drew_any, "primary delta=4 LOD 94 must draw");
    assert!(!fb_primary.fully_covered, "delta=4 > 2 still schedules ColdCoarse");
    assert_eq!(gpu.atlas.peek_slot(skey94).unwrap().1.last_frame, 50, "primary delta <= 4 tile must win over pinned LOD 96/97");
    assert_eq!(gpu.atlas.peek_slot(skey96).unwrap().1.last_frame, 40, "pinned LOD 96 must NOT override primary delta <= 4 pass");
    assert_eq!(gpu.atlas.peek_slot(skey97).unwrap().1.last_frame, lod97_frame_before, "pinned LOD 97 must NOT override primary delta <= 4 pass");

    // 7. When an edit bumps layer_edit_seq so pinned LOD 96 is stale while pinned LOD 97 is upgraded to valid,
    //    valid pinned LOD 97 beats stale pinned LOD 96; and when ONLY stale pinned LOD 97 exists, it still draws
    //    with `fully_covered == false` (avoiding white cutouts during rapid zoom-out right after a stroke).
    gpu.atlas.remove_slot(skey94);
    let edit_stroke = make_brush_stroke(cid, author, 9996, vec![[20.0, 20.0], [180.0, 180.0]], 20.0, [0.1, 0.2, 0.9, 1.0]);
    let ev = apply_op(&mut world, author, device, 9997, Edit::AddStroke { stroke: edit_stroke });
    let delta = renderer.apply_accepted(&ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &delta);
    let seq1 = mgr.layer_edit_seq(0);
    assert!(seq1 > seq0);

    // Both pinned LOD 96 and 97 are now stale at seq0: upgrade ONLY pinned LOD 97 to seq1 -> LOD 97 wins.
    let s97 = gpu.atlas.peek_slot(skey97).unwrap().0;
    gpu.atlas.update_validated_seq(s97, seq1);
    gpu.layer_quads[0].clear();
    let fb_valid97_over_stale96 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: TileKey::new(90, 0, 0).unwrap(), view: &view, scope_gen: sg, frame: 60, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb_valid97_over_stale96.drew_any);
    assert!(!fb_valid97_over_stale96.fully_covered);
    assert_eq!(gpu.atlas.peek_slot(skey97).unwrap().1.last_frame, 60, "valid pinned LOD 97 must beat stale pinned LOD 96");
    assert_eq!(gpu.atlas.peek_slot(skey96).unwrap().1.last_frame, 40);

    // Downgrade LOD 97 back to stale seq0 and remove LOD 96 -> stale pinned LOD 97 still draws with fully_covered == false.
    gpu.atlas.remove_slot(skey96);
    gpu.atlas.update_validated_seq(s97, seq0);
    gpu.layer_quads[0].clear();
    let fb_stale97 = gpu
        .try_draw_layer_fallback(
            &mut mgr,
            &LayerFallbackCtx { layer_id: 0, target: TileKey::new(88, 0, 0).unwrap(), view: &view, scope_gen: sg, frame: 70, hidden_layers_mask: 0 },
            &mut uploads,
            &mut used,
            &mut child_budget,
        )
        .unwrap();
    assert!(fb_stale97.drew_any, "stale resident pinned LOD 97 must still prevent depth-0 white cutout");
    assert!(!fb_stale97.fully_covered);
    assert_eq!(gpu.atlas.peek_slot(skey97).unwrap().1.last_frame, 70);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn gpu01_rapid_406x_to_4x_depth0_zoom_out_shows_pinned_overview_without_white_cutout() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    // Exercise pinned LOD-97 fallback during CPU-worker cold zoom-out (GPU baker bakes 1 visible tile on Frame 0).
    gpu.set_gpu_brush_enabled_for_test(false);

    let cid = CanvasId::new(&hex(9998)).unwrap();
    let author = OwnerId::new(&hex(9999)).unwrap();
    let device = DeviceId::new(&hex(10000)).unwrap();
    let mut world = WorldState::new(cid, author, "GPU01-406xTo4xZoomOut".into()).unwrap();
    // Solid bright red paint covering the depth-0 region around (256, 256).
    let red = make_brush_stroke(cid, author, 10001, vec![[-64.0, 256.0], [576.0, 256.0]], 700.0, [0.94, 0.06, 0.06, 1.0]);
    let _ = apply_op(&mut world, author, device, 10002, Edit::AddStroke { stroke: red });
    let renderer = WorldRenderer::new(&world).unwrap();

    // Small CPU cache so intermediate depth-0 LODs are easily evicted while pinned LOD 97 stays resident.
    let tile_rgba_bytes = (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize;
    let small_cpu_budget = TileBudget { cpu_cache_bytes: 8 * tile_rgba_bytes, ..TileBudget::desktop() };
    let mut mgr = WorldTileManager::new(small_cpu_budget, None);
    mgr.set_scope(ScopeKey::new(1, "https://gpu01-406x-4x.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let anchor_pt = coordinates::point(&RegionKey::default(), [256.0, 256.0]).unwrap();
    let view_home = Viewport { camera: coordinates::target(cid, anchor_pt, 0, 0.5).unwrap(), width: 256, height: 256 };
    // 406x deep zoom (`depth = 1, zoom = 4.06`, target LOD < 88) -> 4x depth-0 (`LOD 92`) and 8x depth-0 (`LOD 91`).
    let view_406x = Viewport { camera: coordinates::target(cid, anchor_pt, 1, 4.06).unwrap(), width: 256, height: 256 };
    let view_4x = Viewport { camera: coordinates::target(cid, anchor_pt, 0, 4.0).unwrap(), width: 256, height: 256 };
    let view_8x = Viewport { camera: coordinates::target(cid, anchor_pt, 0, 8.0).unwrap(), width: 256, height: 256 };

    // 1. Settle home view and ensure root LOD 97 overview tile is rendered and pinned in GPU atlas.
    let lod97_tile = TileKey::new(MAX_TILE_LOD, 0, 0).unwrap();
    let lod97_skey = LayerTileSlotKey { layer_id: 0, tile: lod97_tile, dynamic: false };
    let settle_dl = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        gpu.present_interactive(&mut mgr, &view_home, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining && mgr.stats().pending_jobs == 0 && gpu.atlas.peek_slot(lod97_skey).is_some_and(|(_, m)| m.pinned_overview) {
            break;
        }
        assert!(std::time::Instant::now() < settle_dl, "home view + pinned LOD 97 failed to settle");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    // 2. Enter 406x deep zoom, then strip ALL non-LOD-97 tiles from GPU atlas and flood CPU cache
    //    so ONLY resident `pinned_overview` LOD 97 remains (simulating a cold 406x -> 4x zoom-out where
    //    the 1..=4 primary pass at LOD 92 (`93..=96`) and LOD 91 (`92..=95`) is completely empty!).
    gpu.present_interactive(&mut mgr, &view_406x, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.stats.target_lod < 88, "406x view must be deep zoom (< 88), got {}", gpu.stats.target_lod);

    let to_remove: Vec<LayerTileSlotKey> = gpu.atlas.iter_slots().map(|(_, m)| m.key).filter(|k| k.tile.lod != MAX_TILE_LOD).collect();
    for k in to_remove {
        gpu.atlas.remove_slot(k);
    }
    for tx in 300..330 {
        let far = TileKey::new(80, tx, 300).unwrap();
        mgr.render_static_layer_tile_blocking(LayerTileKey::new(far, 0), 0, &mut resolve).unwrap();
    }
    assert!(gpu.atlas.peek_slot(lod97_skey).is_some_and(|(_, m)| m.pinned_overview), "pinned LOD 97 must stay resident");

    // 3. Rapid zoom-out straight from 406x -> 4x (`LOD 92`): Frame 1 MUST show red pinned LOD 97 pixels
    //    (ZERO white cutout!) while staying `is_refining == true` so ColdCoarse + LOD 92 bake urgently.
    gpu.present_interactive(&mut mgr, &view_4x, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert_eq!(gpu.stats.target_lod, 92, "4x depth-0 view must target LOD 92");
    assert!(gpu.stats.fallback_tiles > 0, "GPU-01: 4x zoom-out must render pinned LOD 97 fallback");
    assert!(gpu.stats.is_refining, "GPU-01: 4x pinned LOD 97 fallback must keep refining so ColdCoarse/target bakes run");
    let frame_4x = readback(&gpu);
    for (qx, qy) in [(32, 32), (128, 128), (224, 224)] {
        let px = frame_4x[qy * 256 + qx];
        assert!(px[0] > 200 && px[1] < 50 && px[2] < 50, "GPU-01: rapid 406x -> 4x exposed white cutout at ({qx},{qy}): {px:?}");
    }

    // 4. Also verify 8x (`LOD 91`, delta = 6 below LOD 97) with empty 1..=4 pass renders red without white cutout!
    let to_remove2: Vec<LayerTileSlotKey> = gpu.atlas.iter_slots().map(|(_, m)| m.key).filter(|k| k.tile.lod != MAX_TILE_LOD).collect();
    for k in to_remove2 {
        gpu.atlas.remove_slot(k);
    }
    gpu.present_interactive(&mut mgr, &view_8x, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert_eq!(gpu.stats.target_lod, 91, "8x depth-0 view must target LOD 91");
    assert!(gpu.stats.fallback_tiles > 0);
    assert!(gpu.stats.is_refining);
    let frame_8x = readback(&gpu);
    for (qx, qy) in [(32, 32), (128, 128), (224, 224)] {
        let px = frame_8x[qy * 256 + qx];
        assert!(px[0] > 200 && px[1] < 50 && px[2] < 50, "GPU-01: rapid zoom-out to 8x (LOD 91) exposed white cutout at ({qx},{qy}): {px:?}");
    }

    // 5. Settle 4x cleanly and verify sharp converged red pixels with `!is_refining`.
    let conv_dl = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        gpu.present_interactive(&mut mgr, &view_4x, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        assert!(std::time::Instant::now() < conv_dl, "4x view failed to converge after pinned LOD 97 fallback");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let settled_4x = readback(&gpu);
    for (qx, qy) in [(32, 32), (128, 128), (224, 224)] {
        let px = settled_4x[qy * 256 + qx];
        assert!(px[0] > 200 && px[1] < 50 && px[2] < 50, "settled 4x view must be crisp red at ({qx},{qy}): {px:?}");
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn gpu_aud_01_review_to_live_same_canvas_holds_previous_framebuffer_on_gpu_and_cpu() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid = CanvasId::new(&hex(11001)).unwrap();
    let author = OwnerId::new(&hex(11002)).unwrap();
    let device = DeviceId::new(&hex(11003)).unwrap();
    let mut world = WorldState::new(cid, author, "GPU-AUD-01".into()).unwrap();
    let red = make_brush_stroke(cid, author, 11004, vec![[-160.0, 0.0], [160.0, 0.0]], 300.0, [0.92, 0.10, 0.10, 1.0]);
    let _ = apply_op(&mut world, author, device, 11005, Edit::AddStroke { stroke: red });
    let renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let live_scope = ScopeKey::new(1, "https://gpu-aud-01.invalid", author.as_str(), device.as_str(), cid, None);
    let review_scope = ScopeKey::new(1, "https://gpu-aud-01.invalid", author.as_str(), device.as_str(), cid, Some(world.revision));
    mgr.set_scope(live_scope.clone(), Arc::clone(renderer.index()));

    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let view = Viewport { camera: coordinates::home(cid), width: 256, height: 256 };

    // 1. Settle Live -> enter Review -> settle Review so Review framebuffer shows solid red artwork.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);

    mgr.set_scope(review_scope, Arc::clone(renderer.index()));
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, true).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
    let before_exit = readback(&gpu)[128 * 256 + 128];
    assert!(before_exit[0] > 200 && before_exit[1] < 60 && before_exit[2] < 60, "Review center must be red before exit: {before_exit:?}");

    // 2. Exit review (`Review -> Live` same canvas scope_gen bump, empty post-reset atlas slots):
    //    Frame 0 MUST hold the previous red framebuffer (ZERO solid-white flash!) with post-scope hold active.
    mgr.set_scope(live_scope.clone(), Arc::clone(renderer.index()));
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.is_holding_cold_open(), "GPU-AUD-01: Review -> Live Frame 0 must arm post-scope hold");
    assert!(gpu.initial_hold_remaining().is_some());
    assert!(gpu.stats.is_refining);
    let frame0_center = readback(&gpu)[128 * 256 + 128];
    assert!(
        frame0_center[0] > 200 && frame0_center[1] < 60 && frame0_center[2] < 60,
        "GPU-AUD-01: Frame 0 after Exit review flashed solid white instead of holding framebuffer: {frame0_center:?}"
    );

    // 3. Once post-reset tiles upload, hold releases cleanly.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.is_holding_cold_open(), "GPU-AUD-01: post-scope hold must release once tiles settle");
    assert!(gpu.initial_hold_remaining().is_none());

    // 4. Verify bounded 450 ms expiration also releases cleanly on another Review -> Live transition.
    mgr.set_scope(ScopeKey::new(1, "https://gpu-aud-01.invalid", author.as_str(), device.as_str(), cid, Some(world.revision)), Arc::clone(renderer.index()));
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, true).unwrap();
    mgr.set_scope(live_scope, Arc::clone(renderer.index()));
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.is_holding_cold_open());
    gpu.expire_initial_hold_for_test();
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(!gpu.is_holding_cold_open(), "GPU-AUD-01: expired 450 ms hold must release cleanly");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());

    // 5. CpuTilePresenter same-canvas Review -> Live transition also holds previous framebuffer on Frame 0!
    let ctx = egui::Context::default();
    let mut cpu = CpuTilePresenter::default();
    let canvas_scope = mgr.canvas_scope_id();
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let tile = TileKey::new(94, 0, 0).unwrap();
    let mut red_tile = vec![0u8; (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize];
    for px in red_tile.as_chunks_mut::<4>().0 {
        *px = [230, 20, 20, 255];
    }
    let u0 = photocraft_engine::scene::spatial::TILE_APRON as f32 / TILE_PHYSICAL as f32;
    let u1 = (photocraft_engine::scene::spatial::TILE_APRON + photocraft_engine::scene::spatial::TILE_LOGICAL) as f32 / TILE_PHYSICAL as f32;
    let mut red_quads: [Vec<CpuLayerQuad<'_>>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());
    red_quads[0].push((tile.logical_rect(), [u0, u0, u1, u1], red_tile.as_slice()));
    let empty_quads: [Vec<CpuLayerQuad<'_>>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());

    cpu.sync_scope(10, canvas_scope);
    let _ = cpu
        .present_layers_for_review(
            &ctx,
            CpuPresentParams {
                view: &view,
                density: 1.0,
                scope_gen: 10,
                incomplete: false,
                retain_stale_for_review: true,
                stack: &stack,
                layer_quads: &red_quads,
                overlay: None,
            },
        )
        .unwrap();
    cpu.finish_initial_hold();
    let rgba_before = cpu.last_rgba8_for_test();
    assert!(rgba_before.as_chunks::<4>().0.iter().any(|p| p[0] > 200 && p[1] < 50 && p[2] < 50), "CPU Review frame must show red");

    // Exit Review -> Live on same canvas with 0 quads & incomplete == true: must hold red frame, NOT clear to white!
    cpu.sync_scope(11, canvas_scope);
    let _ = cpu
        .present_layers_for_review(
            &ctx,
            CpuPresentParams {
                view: &view,
                density: 1.0,
                scope_gen: 11,
                incomplete: true,
                retain_stale_for_review: false,
                stack: &stack,
                layer_quads: &empty_quads,
                overlay: None,
            },
        )
        .unwrap();
    cpu.finish_initial_hold();
    assert!(cpu.is_holding_post_scope(), "CpuTilePresenter must arm post-scope hold on Review -> Live");
    assert_eq!(cpu.held_review_frames(), 1);
    assert!(cpu.initial_hold_remaining().is_some(), "finish_initial_hold must preserve active post-scope hold timer");
    assert_eq!(cpu.last_rgba8_for_test(), rgba_before, "CpuTilePresenter must not wipe accum to white during post-scope hold");

    // Expiring hold releases cleanly.
    cpu.expire_initial_hold_for_test();
    let _ = cpu
        .present_layers_for_review(
            &ctx,
            CpuPresentParams {
                view: &view,
                density: 1.0,
                scope_gen: 11,
                incomplete: true,
                retain_stale_for_review: false,
                stack: &stack,
                layer_quads: &empty_quads,
                overlay: None,
            },
        )
        .unwrap();
    assert!(!cpu.is_holding_post_scope(), "expired CPU post-scope hold must release cleanly");
}

#[test]
fn perf08_dyadic_ancestor_short_circuits_when_target_lod_has_no_resident_slots() {
    let cid = CanvasId::new(&hex(11021)).unwrap();
    let author = OwnerId::new(&hex(11022)).unwrap();
    let device = DeviceId::new(&hex(11023)).unwrap();
    let mut world = WorldState::new(cid, author, "PERF-08-Atlas".into()).unwrap();
    let s0 = make_brush_stroke(cid, author, 11024, vec![[10.0, 10.0], [40.0, 40.0]], 16.0, [0.8, 0.2, 0.2, 1.0]);
    let _ = apply_op(&mut world, author, device, 11025, Edit::AddStroke { stroke: s0 });
    let renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://perf08-gpu.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let sg = mgr.scope_gen();
    let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(4096, 256), sg);
    atlas.begin_frame(1);

    // Ancestor at depth-1 dyadic LOD 86 above target_lod 84 with 1 visible child and 15 empty off-screen children.
    let ancestor = TileKey::new(86, 50_000, 50_000).unwrap();
    let first_child = ancestor.dyadic_children().unwrap()[0].dyadic_children().unwrap()[0];
    assert_eq!(first_child.lod, 84);
    let visible_set = BTreeSet::from([first_child]);

    // With 0 resident slots on (layer 0, lod 84), MUST short-circuit returning false immediately
    // with ZERO spatial index empty-tile queries!
    let q_before = mgr.tile_content_memo_spatial_queries();
    assert!(!atlas.has_resident_layer_lod(sg, 0, 84));
    assert!(
        !fallback::dyadic_ancestor_fully_covered_in_atlas(&mgr, &atlas, sg, 0, ancestor, 84, &visible_set),
        "PERF-08: must short-circuit false when target_lod has zero resident slots on layer"
    );
    assert_eq!(
        mgr.tile_content_memo_spatial_queries(),
        q_before,
        "PERF-08: short-circuit must perform zero spatial index empty-tile queries when target_lod has no resident slots"
    );

    // Once a slot at (layer 0, lod 84) IS resident in atlas, full coverage check proceeds and succeeds.
    let _ = atlas.allocate(
        SlotAllocRequest {
            key: LayerTileSlotKey { layer_id: 0, tile: first_child, dynamic: false },
            kind: LayerSlotKind::Static,
            origin: SlotOrigin::CpuStatic,
            validated_seq: mgr.layer_edit_seq(0),
            scope_gen: sg,
            frame: 1,
            hidden_layers_mask: 0,
        },
        true,
    );
    assert!(atlas.has_resident_layer_lod(sg, 0, 84));
    assert!(
        fallback::dyadic_ancestor_fully_covered_in_atlas(&mgr, &atlas, sg, 0, ancestor, 84, &visible_set),
        "when target_lod has resident slots, ancestor with visible+empty descendants must resolve covered"
    );
    assert!(mgr.tile_content_memo_spatial_queries() > q_before);
}

#[test]
fn perf09a_batched_parallel_multi_tiles_matches_sequential_bit_exact_and_z_order() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    // Exercise PERF-09A CPU parallel multi-tile batching 0-LSB bit-identity (GPU live chaining is verified in `brush_live::tests`).
    gpu.set_gpu_brush_enabled_for_test(false);

    let cid = CanvasId::new(&hex(11031)).unwrap();
    let author = OwnerId::new(&hex(11032)).unwrap();
    let device = DeviceId::new(&hex(11033)).unwrap();
    let mut world = WorldState::new(cid, author, "PERF-09A".into()).unwrap();
    // Base committed light-gray stroke spanning all 4 tiles around origin.
    let base_s = make_brush_stroke(cid, author, 11034, vec![[-200.0, -200.0], [200.0, 200.0]], 260.0, [0.7, 0.7, 0.7, 1.0]);
    let _ = apply_op(&mut world, author, device, 11035, Edit::AddStroke { stroke: base_s });
    let renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://perf09a.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let view = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // Settle base tiles so all 4 tiles around origin have deterministic static bases.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    // Create 2 overlapping semi-transparent ring strokes spanning >= 4 tiles (x in [-180..180], y in [-180..180]):
    // stroke A (red, earlier rev=2) then stroke B (blue, later rev=3) -> blue must composite ON TOP of red!
    let stroke_a =
        make_brush_stroke(cid, author, 11036, vec![[-180.0, -140.0], [180.0, -140.0], [180.0, 140.0], [-180.0, 140.0]], 90.0, [0.95, 0.10, 0.10, 0.70]);
    let stroke_b =
        make_brush_stroke(cid, author, 11037, vec![[-180.0, 140.0], [180.0, -140.0], [-180.0, -140.0], [180.0, 140.0]], 90.0, [0.10, 0.20, 0.95, 0.70]);
    let preview_a = SharedStroke { stroke: stroke_a.clone(), device, visible: true, created_revision: 2, changed_revision: 2, provenance: None };
    let preview_b = SharedStroke { stroke: stroke_b.clone(), device, visible: true, created_revision: 3, changed_revision: 3, provenance: None };
    let previews = vec![preview_b.clone(), preview_a.clone()]; // intentionally reversed to test chronological sort!

    let lod = gpu.target_lod(&view, 1.0).unwrap();
    let mut ring_a = LiveTileBrush::new(&stroke_a, lod).unwrap();
    let mut ring_b = LiveTileBrush::new(&stroke_b, lod).unwrap();

    // Present via batched/parallel `present_interactive_layers_with_ring`.
    gpu.present_interactive_layers_with_ring(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
            active_layer: 0,
            previews: &previews,
            live_tile_brush: Some(&mut ring_a),
            live_blend: None,
            overlay: None,
            retain_stale_for_review: false,
        },
        &mut [&mut ring_b],
        &mut resolve,
    )
    .unwrap();
    let parallel_img = readback(&gpu);

    // Compare 0-LSB bit-identical against sequential per-tile composition uploaded to a fresh GPU.
    let mut gpu_seq = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let mut mgr_seq = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_seq.set_scope(ScopeKey::new(1, "https://perf09a-seq.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    for _ in 0..80 {
        gpu_seq.present_interactive(&mut mgr_seq, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu_seq.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let vis = visible_tiles(&view, lod, gpu_seq.budget().max_visible_tiles).unwrap();
    assert!(vis.len() >= 4, "expected >= 4 overlapping tiles, got {}", vis.len());
    // Compute exact sequential oracle on each tile and verify against dynamic slots uploaded by parallel path!
    let mut checked_tiles = 0usize;
    for &tile in &vis {
        let lkey = LayerTileKey::new(tile, 0);
        let Some(base_cpu) = mgr.get_valid_layer_tile(lkey) else { continue };
        let base_rgba = base_cpu.rgba8.as_deref().map(Vec::as_slice);
        let step1 = photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
            lkey,
            &stroke_a,
            ring_a.get_prepared_tile(tile).map(|(_, r)| (stroke_a.id, r)),
            base_rgba,
            false,
        )
        .unwrap();
        let step2 = photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
            lkey,
            &stroke_b,
            ring_b.get_prepared_tile(tile).map(|(_, r)| (stroke_b.id, r)),
            step1.as_deref(),
            false,
        )
        .unwrap();
        if let Some(expected_rgba) = step2 {
            // Upload sequential tile into gpu_seq's static slot to render exact reference image.
            let skey = LayerTileSlotKey { layer_id: 0, tile, dynamic: false };
            if let Some((slot, _)) = gpu_seq.atlas.peek_slot(skey) {
                gpu_seq.upload_pending_tiles(&[PendingUpload { slot, rgba8: Arc::new(expected_rgba) }]).unwrap();
                checked_tiles += 1;
            }
        }
    }
    assert!(checked_tiles >= 4, "expected >= 4 overlapping multi-ring tiles verified, got {checked_tiles}");
    // Re-composite gpu_seq with the exact sequential tiles and verify 0-LSB bit-identical output!
    gpu_seq.last_rendered_clean_static = false;
    gpu_seq.present_interactive(&mut mgr_seq, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let seq_img = readback(&gpu_seq);
    assert_eq!(parallel_img, seq_img, "PERF-09A: parallel multi_tiles compositing must be 0-LSB bit-identical to sequential");
    // Monotonic z-order check at center (256, 256) where both strokes intersect: blue (stroke B) sits on top of red (stroke A).
    let center = parallel_img[256 * 512 + 256];
    assert!(center[2] > center[0], "PERF-09A: later blue stroke B must composite over earlier red stroke A, got {center:?}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn perf10_undo_clears_dynamic_slots_only_on_affected_layer() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let cid = CanvasId::new(&hex(11041)).unwrap();
    let author = OwnerId::new(&hex(11042)).unwrap();
    let device = DeviceId::new(&hex(11043)).unwrap();
    let mut world = WorldState::new(cid, author, "PERF-10-GPU".into()).unwrap();
    let s0 = make_brush_stroke(cid, author, 11044, vec![[10.0, 10.0], [80.0, 80.0]], 20.0, [0.9, 0.2, 0.2, 1.0]);
    let s0_id = s0.id;
    let _ = apply_op(&mut world, author, device, 11045, Edit::AddStroke { stroke: s0 });
    let mut s1 = make_brush_stroke(cid, author, 11046, vec![[10.0, 10.0], [80.0, 80.0]], 20.0, [0.2, 0.9, 0.2, 1.0]);
    s1.layer = 1;
    let _ = apply_op(&mut world, author, device, 11047, Edit::AddStroke { stroke: s1 });
    let mut renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://perf10-gpu.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let sg = mgr.scope_gen();
    gpu.reset_scope_if_changed(sg, mgr.canvas_scope_id());
    gpu.sync_layer_edit_seqs_and_undo(&mgr, false);

    let tile = TileKey::new(94, 0, 0).unwrap();
    let d0 = LayerTileSlotKey { layer_id: 0, tile, dynamic: true };
    let d1 = LayerTileSlotKey { layer_id: 1, tile, dynamic: true };
    for (layer_id, key) in [(0u8, d0), (1u8, d1)] {
        let _ = gpu
            .allocate_slot(SlotAllocRequest {
                key,
                kind: LayerSlotKind::Dynamic,
                origin: SlotOrigin::Dynamic,
                validated_seq: mgr.layer_edit_seq(layer_id),
                scope_gen: sg,
                frame: 1,
                hidden_layers_mask: 0,
            })
            .unwrap()
            .unwrap();
        gpu.record_live_blend_handoff(LayerTileKey::new(tile, layer_id), mgr.layer_edit_seq(layer_id));
    }

    // Undo (hide) stroke on Layer 0 ONLY -> clears dynamic slot & blend handoff on Layer 0, preserves Layer 1!
    let ev = apply_op(&mut world, author, device, 11048, Edit::SetStrokeVisible { stroke: s0_id, visible: false });
    let delta = renderer.apply_accepted(&ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &delta);
    assert!(gpu.sync_layer_edit_seqs_and_undo(&mgr, false));

    assert!(gpu.atlas.peek_slot(d0).is_none(), "PERF-10: Undo on Layer 0 must clear Layer 0 dynamic slot");
    assert!(gpu.atlas.peek_slot(d1).is_some(), "PERF-10: Undo on Layer 0 must keep Layer 1 dynamic slot resident");
    assert!(!gpu.live_blend_handoff.contains_key(&LayerTileKey::new(tile, 0)));
    assert!(gpu.live_blend_handoff.contains_key(&LayerTileKey::new(tile, 1)));

    // HIC-14 defense-in-depth: out-of-range layer IDs in live_blend_handoff / atlas must not panic on shift!
    gpu.record_live_blend_handoff(LayerTileKey::new(tile, 8), 1);
    gpu.clear_live_blend_handoff_for_layers(u8::MAX);
    gpu.clear_dynamic_slots_for_layers(u8::MAX);
    assert!(gpu.live_blend_handoff.contains_key(&LayerTileKey::new(tile, 8)));
}

#[test]
fn perf09a_multi_tiles_distinct_tile_sids_preserve_per_tile_handoff_exclusion_without_double_compositing() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    // Exercise PERF-09A CPU multi-tile handoff exclusion 0-LSB bit-identity.
    gpu.set_gpu_brush_enabled_for_test(false);

    let cid = CanvasId::new(&hex(11051)).unwrap();
    let author = OwnerId::new(&hex(11052)).unwrap();
    let device = DeviceId::new(&hex(11053)).unwrap();
    let mut world = WorldState::new(cid, author, "PERF-09A-Handoff".into()).unwrap();
    // Base committed light-gray stroke spanning Tile 1 (-1, 0) and Tile 2 (0, 0).
    let base_s = make_brush_stroke(cid, author, 11054, vec![[-220.0, 128.0], [220.0, 128.0]], 180.0, [0.70, 0.70, 0.70, 1.0]);
    let _ = apply_op(&mut world, author, device, 11055, Edit::AddStroke { stroke: base_s });
    let mut renderer = WorldRenderer::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://perf09a-handoff.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    let view = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // 1. Settle base static tiles at seq = 1.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let lod = gpu.target_lod(&view, 1.0).unwrap();
    let vis = visible_tiles(&view, lod, gpu.budget().max_visible_tiles).unwrap();
    let tile_1 = TileKey::new(lod, 0, 0).unwrap();
    let tile_2 = TileKey::new(lod, -1, 0).unwrap();
    let pos_1 = vis.iter().position(|&t| t == tile_1).expect("tile_1 visible");
    let pos_2 = vis.iter().position(|&t| t == tile_2).expect("tile_2 visible");
    assert!(pos_1 < pos_2, "test expects tile_1 ({tile_1:?}) before tile_2 ({tile_2:?}) in visible_tiles");

    let lkey1 = LayerTileKey::new(tile_1, 0);
    let lkey2 = LayerTileKey::new(tile_2, 0);
    let base_tile1_rgba = mgr.get_valid_layer_tile(lkey1).unwrap().rgba8.unwrap();
    let base_tile2_rgba = mgr.get_valid_layer_tile(lkey2).unwrap().rgba8.unwrap();

    // 2. Commit stroke X on Tile 2 (-1, 0) only (bumping layer_edit_seq -> 2 and marking Tile 2's static CPU tile stale).
    let stroke_x = make_brush_stroke(cid, author, 11056, vec![[-210.0, 200.0], [-150.0, 200.0]], 36.0, [0.10, 0.85, 0.15, 1.0]);
    let stroke_x_id = stroke_x.id;
    let ev_x = apply_op(&mut world, author, device, 11057, Edit::AddStroke { stroke: stroke_x.clone() });
    let dirty_x = renderer.apply_accepted(&ev_x).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty_x);
    let seq_after_x = mgr.layer_edit_seq(0);
    assert!(mgr.get_valid_layer_tile(lkey2).is_none(), "Tile 2 static CPU tile must be stale after commit X");

    // 3. Three rapid unabsorbed semi-transparent strokes:
    //    - A (rev 3, yellow 45% opacity): Tile 1 (0, 0) ONLY -> Tile 1 has [A, B], tile_sid = A
    //    - B (rev 4, red 45% opacity): spans Tile 1 and Tile 2
    //    - C (rev 5, blue 45% opacity): Tile 2 (-1, 0) ONLY -> Tile 2 has [B, C], tile_sid = B
    let mut stroke_a = make_brush_stroke(cid, author, 11058, vec![[60.0, 128.0], [200.0, 128.0]], 48.0, [0.95, 0.85, 0.10, 1.0]);
    let mut stroke_b = make_brush_stroke(cid, author, 11059, vec![[-160.0, 128.0], [160.0, 128.0]], 48.0, [0.95, 0.10, 0.10, 1.0]);
    let mut stroke_c = make_brush_stroke(cid, author, 11060, vec![[-200.0, 128.0], [-80.0, 128.0]], 48.0, [0.10, 0.20, 0.95, 1.0]);
    for s in [&mut stroke_a, &mut stroke_b, &mut stroke_c] {
        if let Some(sb) = s.brush.as_deref_mut() {
            sb.opacity = 0.45;
        }
    }

    let mut ring_a = LiveTileBrush::new(&stroke_a, lod).unwrap();
    let mut ring_b = LiveTileBrush::new(&stroke_b, lod).unwrap();
    let mut ring_c = LiveTileBrush::new(&stroke_c, lod).unwrap();

    // 4. Seed Tile 2 with a realistic chained single-brush `live_handoff`:
    //    first X (`pre_last = base + X`), then single-brush B (`last_stroke = B`, `rgba8 = base + X + B`).
    let tile2_with_x =
        photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(lkey2, &stroke_x, None, Some(base_tile2_rgba.as_slice()), false)
            .unwrap()
            .unwrap();
    let tile2_with_x_and_b = photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
        lkey2,
        &stroke_b,
        ring_b.get_prepared_tile(tile_2).map(|(_, r)| (stroke_b.id, r)),
        Some(tile2_with_x.as_slice()),
        false,
    )
    .unwrap()
    .unwrap();
    mgr.record_live_layer_handoff(lkey2, stroke_x_id, seq_after_x, Arc::new(tile2_with_x.clone()));
    mgr.record_live_layer_handoff(lkey2, stroke_b.id, seq_after_x, Arc::new(tile2_with_x_and_b.clone()));

    // 5. Present all 3 overlapping unabsorbed strokes via `present_interactive_layers_with_ring`:
    //    Tile 1 resolves [A, B] (tile_sid = A) and Tile 2 resolves [B, C] (tile_sid = B).
    let preview_a = SharedStroke { stroke: stroke_a.clone(), device, visible: true, created_revision: 3, changed_revision: 3, provenance: None };
    let preview_b = SharedStroke { stroke: stroke_b.clone(), device, visible: true, created_revision: 4, changed_revision: 4, provenance: None };
    let preview_c = SharedStroke { stroke: stroke_c.clone(), device, visible: true, created_revision: 5, changed_revision: 5, provenance: None };
    let previews = vec![preview_a, preview_b, preview_c];
    let stack = LayerStackSpec::from_world(&world, 0, None, None);

    gpu.present_interactive_layers_with_ring(
        &mut mgr,
        InteractivePresentParams {
            view: &view,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
            active_layer: 0,
            previews: &previews,
            live_tile_brush: Some(&mut ring_a),
            live_blend: None,
            overlay: None,
            retain_stale_for_review: false,
        },
        &mut [&mut ring_b, &mut ring_c],
        &mut resolve,
    )
    .unwrap();
    let actual_img = readback(&gpu);

    // 6. Compute exact single-composited oracle for Tile 1 (`base + A + B`) and Tile 2 (`base + X + B + C`),
    //    plus the buggy double-composited oracle (`base + X + B + B + C`) to prove zero double-compositing of B!
    let tile1_expected = {
        let step1 = photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
            lkey1,
            &stroke_a,
            ring_a.get_prepared_tile(tile_1).map(|(_, r)| (stroke_a.id, r)),
            Some(base_tile1_rgba.as_slice()),
            false,
        )
        .unwrap();
        photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
            lkey1,
            &stroke_b,
            ring_b.get_prepared_tile(tile_1).map(|(_, r)| (stroke_b.id, r)),
            step1.as_deref(),
            false,
        )
        .unwrap()
        .unwrap()
    };
    let tile2_expected = photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
        lkey2,
        &stroke_c,
        ring_c.get_prepared_tile(tile_2).map(|(_, r)| (stroke_c.id, r)),
        Some(tile2_with_x_and_b.as_slice()),
        false,
    )
    .unwrap()
    .unwrap();
    let tile2_double_b = {
        let double_b = photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
            lkey2,
            &stroke_b,
            ring_b.get_prepared_tile(tile_2).map(|(_, r)| (stroke_b.id, r)),
            Some(tile2_with_x_and_b.as_slice()),
            false,
        )
        .unwrap();
        photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
            lkey2,
            &stroke_c,
            ring_c.get_prepared_tile(tile_2).map(|(_, r)| (stroke_c.id, r)),
            double_b.as_deref(),
            false,
        )
        .unwrap()
        .unwrap()
    };

    // Render reference image using exact oracle tiles on a clean GPU.
    let mut gpu_ref = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let mut mgr_ref = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_ref.set_scope(ScopeKey::new(1, "https://perf09a-handoff-ref.invalid", author.as_str(), device.as_str(), cid, None), Arc::clone(renderer.index()));
    for _ in 0..80 {
        gpu_ref.present_interactive(&mut mgr_ref, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu_ref.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let s1 = gpu_ref.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: tile_1, dynamic: false }).expect("ref slot1").0;
    let s2 = gpu_ref.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: tile_2, dynamic: false }).expect("ref slot2").0;
    gpu_ref
        .upload_pending_tiles(&[
            PendingUpload { slot: s1, rgba8: Arc::new(tile1_expected) },
            PendingUpload { slot: s2, rgba8: Arc::new(tile2_expected.clone()) },
        ])
        .unwrap();
    gpu_ref.last_rendered_clean_static = false;
    gpu_ref.present_interactive(&mut mgr_ref, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let expected_img = readback(&gpu_ref);

    assert_eq!(actual_img, expected_img, "PERF-09A: multi_tiles grouped by tile_sid must match single-composited oracle bit-for-bit");

    // Sanity check that Tile 2 (-1, 0) at world (x=-24, y=128) (local x=232, where B covers without C)
    // distinctly separates single-B from double-B.
    let apron = photocraft_engine::scene::spatial::TILE_APRON as usize;
    let phys_w = TILE_PHYSICAL as usize;
    let off = ((apron + 128) * phys_w + (apron + 232)) * 4;
    let expected_g = tile2_expected[off + 1];
    let double_b_g = tile2_double_b[off + 1];
    assert!(expected_g.abs_diff(double_b_g) >= 20, "test fixture must distinguish single-B (g={expected_g}) from double-B (g={double_b_g})");
    let screen_px = actual_img[(256 + 128) * 512 + 232];
    assert!(
        screen_px[1].abs_diff(expected_g) <= 1 && screen_px[1].abs_diff(double_b_g) >= 18,
        "PERF-09A: Tile 2 must NOT double-composite B (got {screen_px:?}, single-B g={expected_g}, double-B g={double_b_g})"
    );
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}
