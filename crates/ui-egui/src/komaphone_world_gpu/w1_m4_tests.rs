use super::tests::readback;
use super::*;
use photocraft_engine::paint::presets;
use photocraft_engine::scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::world_media::WorldRenderer;
use photocraft_engine::world_tiles::{ScopeKey, WorldSceneIndex};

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
    let dirty: Vec<_> = renderer.apply_accepted(&ev).unwrap().into_iter().collect();
    mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty));

    // Pre-populate ONLY the `lod - 1` (`lod 93`) child tiles at seq=2 into CPU cache (not `lod 94`!).
    let lod94 = gpu.target_lod(&view94, 1.0).unwrap();
    let vis94 = visible_tiles(&view94, lod94, gpu.budget().max_visible_tiles).unwrap();
    for &t94 in &vis94 {
        for (c93, _, _) in fallback_quads(t94, lod94 - 1, 16) {
            mgr.render_static_tile_blocking(c93, 0, &mut resolve).unwrap();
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

    // Part A: Layer A uploads stale cached CPU ancestor tile via `get_any_cpu_tile` rather than leaving white void.
    let view95 = Viewport { camera: coordinates::target(canvas, Default::default(), 0, 0.5).unwrap(), width: 256, height: 256 };
    let lod95 = gpu.target_lod(&view95, 1.0).unwrap();
    for t95 in visible_tiles(&view95, lod95, gpu.budget().max_visible_tiles).unwrap() {
        mgr.render_static_tile_blocking(t95, 0, &mut resolve).unwrap();
    }
    // Invalidate scene at rev 2 far off-center so `lod 95` is stale in CPU cache (`get_valid_cpu_tile` is None,
    // `get_any_cpu_tile` is Some) and GPU atlas is empty.
    let far = make_brush_stroke(canvas, author, 412, vec![[0.0, 0.0], [10.0, 0.0]], 4.0, [0.05, 0.05, 0.95, 1.0]);
    let ev2 = apply_op(&mut world, author, device, 413, Edit::AddStroke { stroke: far });
    let dirty2: Vec<_> = renderer.apply_accepted(&ev2).unwrap().into_iter().collect();
    mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty2));
    gpu.purge_slots();

    let view94 = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let px_a = readback(&gpu)[20 * 256 + 20];
    assert!(px_a[0] > 200 && px_a[1] < 50 && px_a[2] < 50, "Layer A must use cached CPU tile via get_any_cpu_tile instead of white void: {px_a:?}");

    // Part B: Fresh manager with ONLY `lod - 4` (`lod 90`) tiles cached -> zoom out to `lod 94` renders `lod - 4` fallback + rapid-zoom prefetches `lod + 1 / lod + 2`.
    let mut mgr_b = WorldTileManager::new(TileBudget::conservative(), None);
    mgr_b.set_scope(ScopeKey::new(2, "https://layerb.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    gpu.purge_slots();

    let view90 = Viewport { camera: coordinates::target(canvas, Default::default(), 0, 16.0).unwrap(), width: 256, height: 256 };
    let lod90 = select_target_lod(&view90, 1.0, gpu.budget().max_visible_tiles, None).unwrap();
    assert_eq!(lod90, 90);
    for t90 in visible_tiles(&view90, lod90, gpu.budget().max_visible_tiles).unwrap() {
        mgr_b.render_static_tile_blocking(t90, 0, &mut resolve).unwrap();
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
        if !gpu.stats.is_refining && lod95_tiles.iter().all(|&t| mgr_b.has_valid_cpu_tile(t)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(lod95_tiles.iter().all(|&t| mgr_b.has_valid_cpu_tile(t)), "rapid zoom must eagerly enqueue and populate lod+1 parent tiles");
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
    let dirty: Vec<_> = renderer.apply_accepted(&ev_undo).unwrap().into_iter().collect();
    mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty));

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
    let dirty_redo: Vec<_> = renderer.apply_accepted(&ev_redo).unwrap().into_iter().collect();
    mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty_redo));
    let ev_undo2 = apply_op(&mut world, author, device, 524, Edit::SetStrokeVisible { stroke: blue_id, visible: false });
    let dirty_undo2: Vec<_> = renderer.apply_accepted(&ev_undo2).unwrap().into_iter().collect();
    mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty_undo2));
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
        vis94.iter().any(|&t| gpu.atlas.peek_slot(t, false).is_some_and(|(_, m)| m.pending_assets > 0)),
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
fn set_hidden_layers_invalidates_vram_slots_across_zoom_tiers_and_triggers_atomic_hold() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();

    let canvas = CanvasId::new(&hex(721)).unwrap();
    let author = OwnerId::new(&hex(722)).unwrap();
    let device = DeviceId::new(&hex(723)).unwrap();
    let mut world = WorldState::new(canvas, author, "TL-06 Layer Hide".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 724, vec![[-220.0, 0.0], [220.0, 0.0]], 500.0, [0.95, 0.05, 0.05, 1.0]);
    let _ = apply_op(&mut world, author, device, 725, Edit::AddStroke { stroke: red });
    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://tl06.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // 1. Settle BOTH coarse `lod 95` (`zoom: 0.5`) and `lod 94` (`zoom: 1.0`) in VRAM with solid red stroke.
    let view95 = Viewport { camera: coordinates::target(canvas, Default::default(), 0, 0.5).unwrap(), width: 256, height: 256 };
    let view94 = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    for view in [&view95, &view94] {
        for _ in 0..80 {
            gpu.present_interactive(&mut mgr, view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            if !gpu.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    let before = readback(&gpu)[128 * 256 + 128];
    assert!(before[0] > 200 && before[1] < 50 && before[2] < 50, "settled red before hide: {before:?}");

    // 2. Hide layer 0 locally: stationary hide retains prior pixels without re-tagging (no white flash
    //    before tiles finish), and zooming to `lod 95` must NEVER serve pre-hide red VRAM slots!
    mgr.set_hidden_layers(1u8 << 0);
    gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    // Wait for `view94` to finish re-rendering hidden white.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view94, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let hidden_94 = readback(&gpu)[128 * 256 + 128];
    assert_eq!(hidden_94, [255, 255, 255, 255], "hidden layer 0 must render white at lod 94");

    // 3. Immediately zoom out to `view95` (whose VRAM still holds pre-hide red slots at old `layers_vis_gen`!):
    //    Frame 1 must NOT flash the pre-hide red VRAM slot.
    gpu.present_interactive(&mut mgr, &view95, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    let frame1_95 = readback(&gpu)[128 * 256 + 128];
    assert!(
        !(frame1_95[0] > 200 && frame1_95[1] < 50 && frame1_95[2] < 50),
        "zooming out after set_hidden_layers must NEVER serve pre-hide red VRAM slot: {frame1_95:?}"
    );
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
    let renderer = WorldRenderer::new(&world).unwrap();

    // Small CPU tile cache (2 tiles) while GPU atlas holds 128 layers, reproducing VRAM-resident / CPU-evicted state.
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

    // 2. Evict visible tiles from `mgr.cpu_cache` by rendering far-offscreen tiles while GPU VRAM stays hot.
    let lod94 = gpu.target_lod(&view94, 1.0).unwrap();
    for tx in 200..206 {
        let far = TileKey::new(lod94, tx, 200).unwrap();
        mgr.render_static_tile_blocking(far, 0, &mut resolve).unwrap();
    }
    let vis94 = visible_tiles(&view94, lod94, gpu.budget().max_visible_tiles).unwrap();
    assert!(vis94.iter().all(|&t| mgr.get_valid_cpu_tile(t).is_none()), "visible tiles must be cold in CPU cache");
    assert!(vis94.iter().all(|&t| gpu.atlas.peek_slot(t, false).is_some()), "visible tiles must remain resident in GPU VRAM");

    // 3. Present a live brush stroke across the viewport while CPU base is cold:
    //    `present_local_brush_tiles` must NOT overwrite the resident red GPU static slot with a white `#FFFFFF` dynamic tile!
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
    use super::geometry::{OVERVIEW_PIN_CAP_CONSERVATIVE, OVERVIEW_PIN_CAP_DESKTOP, SlotKind, TileAtlas};

    assert_eq!(OVERVIEW_PIN_CAP_DESKTOP, 16);
    assert_eq!(OVERVIEW_PIN_CAP_CONSERVATIVE, 6);

    for (budget, expected_cap) in [(TileBudget::desktop(), OVERVIEW_PIN_CAP_DESKTOP), (TileBudget::conservative(), OVERVIEW_PIN_CAP_CONSERVATIVE)] {
        let mut atlas = TileAtlas::new(budget);
        assert_eq!(atlas.overview_pin_cap(), expected_cap);

        let scope_gen = 7u64;
        let mut pinned_tiles = Vec::with_capacity(expected_cap);
        for i in 0..expected_cap {
            let tile = TileKey::new(95, i as i128, 0).unwrap();
            let layer = atlas.allocate(tile, false, SlotKind::CoarseFallback, 1, scope_gen, 1, 1).unwrap();
            assert!(!atlas.peek_slot(tile, false).unwrap().1.pinned_overview, "new slots must default pinned_overview = false");
            assert!(atlas.mark_overview_pinned(tile, scope_gen, true));
            assert!(atlas.peek_slot(tile, false).unwrap().1.pinned_overview);
            assert!(layer < budget.gpu_layers);
            pinned_tiles.push(tile);
        }
        assert_eq!(atlas.pinned_overview_count(), expected_cap);

        // Wrong scope_gen must be rejected (HIC-07 isolation).
        assert!(!atlas.mark_overview_pinned(pinned_tiles[0], scope_gen + 1, true));
        assert!(!atlas.mark_overview_pinned(pinned_tiles[0], scope_gen + 1, false));
        assert!(atlas.peek_slot(pinned_tiles[0], false).unwrap().1.pinned_overview);

        // Exceeding OVERVIEW_PIN_CAP must be refused without evicting or over-pinning.
        let overflow_tile = TileKey::new(95, expected_cap as i128 + 1, 0).unwrap();
        atlas.allocate(overflow_tile, false, SlotKind::CoarseFallback, 1, scope_gen, 1, 1).unwrap();
        assert!(!atlas.mark_overview_pinned(overflow_tile, scope_gen, true));
        assert_eq!(atlas.pinned_overview_count(), expected_cap);

        // Flood the atlas with 3x its total capacity across Static, Dynamic, and unpinned CoarseFallback
        // slots across multiple frames; every pinned overview tile must survive eviction!
        let total = budget.gpu_layers as usize * 3;
        for step in 0..total {
            let frame = 2 + (step as u64 / 8);
            let (dynamic, kind) = match step % 5 {
                0 => (true, SlotKind::Dynamic),
                1 => (false, SlotKind::CoarseFallback),
                _ => (false, SlotKind::Static),
            };
            let tile = TileKey::new(80, step as i128, 10).unwrap();
            let allocated = atlas.allocate(tile, dynamic, kind, 2, scope_gen, 1, frame);
            assert!(allocated.is_some(), "atlas must always evict unpinned slots under pressure");
        }

        assert_eq!(atlas.pinned_overview_count(), expected_cap);
        for &tile in &pinned_tiles {
            let (_, meta) = atlas.peek_slot(tile, false).unwrap_or_else(|| panic!("pinned overview tile {tile:?} was evicted under LRU pressure"));
            assert!(meta.pinned_overview, "pinned overview flag must remain intact for {tile:?}");
        }

        // Re-allocating a pinned overview tile in the same scope preserves its pinned status.
        atlas.allocate(pinned_tiles[0], false, SlotKind::Static, 3, scope_gen, 1, 100).unwrap();
        assert!(atlas.peek_slot(pinned_tiles[0], false).unwrap().1.pinned_overview);

        // Lowering the pin cap unpins excess slots cleanly.
        atlas.set_overview_pin_cap(2);
        assert_eq!(atlas.overview_pin_cap(), 2);
        assert_eq!(atlas.pinned_overview_count(), 2);
    }
}

#[test]
fn rapid_zoom_out_uses_coarse_overview_backdrop_instead_of_white_void() {
    use super::geometry::SlotKind;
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

    // Small CPU cache so intermediate LODs cannot linger in CPU RAM and we can evict `lod 95` from CPU too.
    let small_cpu_budget = TileBudget { cpu_cache_bytes: 6 * TILE_RGBA_BYTES, ..TileBudget::conservative() };
    let mut mgr = WorldTileManager::new(small_cpu_budget, None);
    let scope = ScopeKey::new(1, "https://tl07.invalid", author.as_str(), device.as_str(), canvas, None);
    mgr.set_scope(scope, Arc::clone(renderer.index()));
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    let anchor_pt = coordinates::point(&RegionKey::default(), [256.0, 256.0]).unwrap();
    let view95 = Viewport { camera: coordinates::target(canvas, anchor_pt, 0, 0.5).unwrap(), width: 256, height: 256 };
    let lod95 = gpu.target_lod(&view95, 1.0).unwrap();
    assert_eq!(lod95, 95);

    // 1. Settle and pin the coarse overview tile (`lod 95`) in GPU TileAtlas.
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
        assert!(gpu.atlas.peek_slot(t95, false).is_some_and(|(_, m)| m.pinned_overview), "overview tile {t95:?} must auto-pin cleanly");
    }
    assert!(gpu.atlas.pinned_overview_count() <= super::geometry::OVERVIEW_PIN_CAP_CONSERVATIVE);

    // 2. Flood BOTH CPU cache and GPU atlas with offscreen tiles so only pinned overview slots survive!
    for tx in 200..220 {
        let far = TileKey::new(80, tx, 200).unwrap();
        mgr.render_static_tile_blocking(far, 0, &mut resolve).unwrap();
    }
    for &t95 in &vis95 {
        assert!(mgr.is_overview_tile(t95), "CPU manager must protect overview tile {t95:?}");
        assert!(mgr.get_any_cpu_tile(t95).is_some(), "pinned CPU overview tile {t95:?} must survive LRU pressure");
    }
    for i in 0..160_i128 {
        let offscreen = TileKey::new(78, i, 500).unwrap();
        gpu.atlas.allocate(offscreen, false, SlotKind::Static, 1, scope_gen, mgr.layers_vis_gen(), 50 + (i as u64 / 4)).unwrap();
    }
    for &t95 in &vis95 {
        assert!(gpu.atlas.peek_slot(t95, false).is_some_and(|(_, m)| m.pinned_overview), "pinned GPU overview tile {t95:?} must survive LRU pressure");
    }

    // 3. Enter deep zoom (`depth = 2, zoom = 12.0` -> `1.2e5x`, `lod <= 77`), then rapidly zoom out > 8 LODs
    //    to `depth = 1, zoom = 16.0` (`lod = 83`, 12 LODs below `lod 95`)!
    let deep_view = Viewport { camera: coordinates::target(canvas, anchor_pt, 2, 12.0).unwrap(), width: 256, height: 256 };
    let mid_view = Viewport { camera: coordinates::target(canvas, anchor_pt, 1, 16.0).unwrap(), width: 256, height: 256 };
    let mid_lod = gpu.target_lod(&mid_view, 1.0).unwrap();
    assert!(lod95.saturating_sub(mid_lod) > 8, "test requires > +8 LOD gap between mid_lod ({mid_lod}) and overview ({lod95})");

    gpu.present_interactive(&mut mgr, &deep_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    gpu.present_interactive(&mut mgr, &mid_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();

    // Frame 1 at `mid_view` MUST display the pinned `lod 95` red overview pixels instead of a white void!
    let frame1 = readback(&gpu);
    for (qx, qy) in [(32, 32), (128, 128), (224, 224)] {
        let px = frame1[qy * 256 + qx];
        assert!(px[0] > 200 && px[1] < 50 && px[2] < 50, "rapid multi-octave zoom-out exposed white/blank void at ({qx},{qy}): {px:?}");
    }
    assert!(gpu.stats.fallback_tiles > 0);

    // 4. Drive `mid_view` to settled convergence cleanly.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &mid_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!gpu.stats.is_refining);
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
    let dirty: Vec<_> = renderer.apply_accepted(&ev).unwrap().into_iter().collect();
    mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty));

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
    let dirty: Vec<_> = renderer.apply_accepted(&ev).unwrap().into_iter().collect();
    mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty));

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
    let dirty2: Vec<_> = renderer.apply_accepted(&ev2).unwrap().into_iter().collect();
    mgr.update_scene(Arc::clone(renderer.index()), Some(&dirty2));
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
fn stationary_layer_hide_retains_stale_vis_placeholder_without_retagging() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
    let canvas = CanvasId::new(&hex(911)).unwrap();
    let author = OwnerId::new(&hex(912)).unwrap();
    let device = DeviceId::new(&hex(913)).unwrap();
    let mut world = WorldState::new(canvas, author, "EW03 Placeholder".into()).unwrap();
    let red = make_brush_stroke(canvas, author, 914, vec![[-120.0, 0.0], [120.0, 0.0]], 300.0, [0.95, 0.05, 0.05, 1.0]);
    let _ = apply_op(&mut world, author, device, 915, Edit::AddStroke { stroke: red });
    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew03.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let old_gen = mgr.layers_vis_gen();
    let tile = TileKey::new(gpu.stats.target_lod, 0, 0).unwrap();
    mgr.set_hidden_layers(1u8 << 0);
    let new_gen = mgr.layers_vis_gen();
    assert!(new_gen > old_gen);
    // Immediately on Frame 1 after stationary toggle, while tile is still pending, stale slot stays untagged.
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    if let Some((_, meta)) = gpu.atlas.peek_slot(tile, false)
        && mgr.get_valid_cpu_tile(tile).is_none()
    {
        assert_eq!(meta.layers_vis_gen, old_gen, "stale-vis placeholder GPU slot must NOT be re-tagged to new_gen");
    }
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
    let mut atlas = TileAtlas::new(TileBudget::desktop());
    let sg = mgr.scope_gen();
    let lvg = mgr.layers_vis_gen();
    let target = TileKey::new(90, 0, 0).unwrap();
    let parent4 = fallback_quads(target, 94, 4)[0].0;

    // Advance dirty edit twice: parent4 at `seq1` is strictly fresher than `seq0` yet STALE vs `seq2`.
    let seq0 = mgr.edit_seq();
    mgr.update_scene(Arc::clone(&idx), Some(&[target.logical_rect()]));
    let seq1 = mgr.edit_seq();
    mgr.update_scene(Arc::clone(&idx), Some(&[target.logical_rect()]));
    let seq2 = mgr.edit_seq();

    atlas.allocate(parent4, false, SlotKind::CoarseFallback, seq1, sg, lvg, 1);
    assert!(!has_fresher_fallback(&mgr, &atlas, target, sg, lvg, seq0), "stale coarser parent must NEVER replace crisp same-LOD tile");

    // Once parent4 is strictly valid at `seq2`, the extended `lod + 4` scan detects it.
    let layer = atlas.peek_slot(parent4, false).unwrap().0;
    atlas.update_validated_seq(layer, seq2);
    assert!(has_fresher_fallback(&mgr, &atlas, target, sg, lvg, seq0), "strictly valid lod + 4 parent must be detected");

    // On a fresh atlas with strictly valid children (no stale/missing child), `lod - 1` is detected;
    // leaving even one child stale blocks `has_fresher_fallback`.
    let mut child_atlas = TileAtlas::new(TileBudget::desktop());
    let children = fallback_quads(target, 89, 256);
    assert!(!children.is_empty());
    for (i, &(ckey, _, _)) in children.iter().enumerate() {
        let seq = if i == 0 { seq1 } else { seq2 };
        child_atlas.allocate(ckey, false, SlotKind::Static, seq, sg, lvg, 1);
    }
    assert!(!has_fresher_fallback(&mgr, &child_atlas, target, sg, lvg, seq0), "partially stale child set must not pass has_fresher_fallback");
    let first_layer = child_atlas.peek_slot(children[0].0, false).unwrap().0;
    child_atlas.update_validated_seq(first_layer, seq2);
    assert!(has_fresher_fallback(&mgr, &child_atlas, target, sg, lvg, seq0), "strictly valid child set must pass has_fresher_fallback");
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
    let lvg = mgr.layers_vis_gen();
    let tile = TileKey::new(90, 0, 0).unwrap();
    let seq0 = mgr.edit_seq();
    mgr.update_scene(Arc::clone(&idx), Some(&[tile.logical_rect()]));
    let seq1 = mgr.edit_seq();

    let stat_layer = gpu.atlas.allocate(tile, false, SlotKind::Static, seq0, sg, lvg, 1).unwrap();
    let dyn_layer = gpu.atlas.allocate(tile, true, SlotKind::Dynamic, seq1, sg, lvg, 1).unwrap();
    gpu.atlas.set_provisional(dyn_layer, true);
    gpu.atlas.set_erase_provisional(dyn_layer, false);

    let mut uploads = Vec::new();
    let mut used = 0;
    let mut budget = 64;
    gpu.quads.clear();
    let fb = gpu.present_cold_or_stale_tile(&mut mgr, tile, &view, sg, lvg, 10, false, &mut uploads, &mut used, &mut budget).unwrap();
    assert!(fb.drew_any);
    assert_eq!(gpu.atlas.peek_slot(tile, true).unwrap().1.last_frame, 10, "non-erase provisional dyn must beat strictly older stat");
    assert_eq!(gpu.atlas.peek_slot(tile, false).unwrap().1.last_frame, 1);

    // Flip `erase_provisional = true`: must fall back to older stat instead of the cold-erase provisional slot.
    gpu.atlas.set_erase_provisional(dyn_layer, true);
    gpu.quads.clear();
    let _ = gpu.present_cold_or_stale_tile(&mut mgr, tile, &view, sg, lvg, 20, false, &mut uploads, &mut used, &mut budget).unwrap();
    assert_eq!(gpu.atlas.peek_slot(tile, false).unwrap().1.last_frame, 20, "erase provisional dyn must NOT beat older stat");
    assert_eq!(gpu.atlas.peek_slot(tile, true).unwrap().1.last_frame, 10);
    let _ = stat_layer;
}

#[test]
fn sync_overview_pins_retains_stale_lod97_during_active_edits() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let canvas = CanvasId::new(&hex(931)).unwrap();
    let author = OwnerId::new(&hex(932)).unwrap();
    let device = DeviceId::new(&hex(933)).unwrap();
    let world = WorldState::new(canvas, author, "EW13".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew13.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(&idx));
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let root97 = TileKey::new(MAX_TILE_LOD, 0, 0).unwrap();
    let _ = mgr.render_static_tile_blocking(root97, 0, &mut resolve).unwrap();
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
    assert!(gpu.pinned_overview_tiles.contains(&root97));

    // Dirty root97 without re-rendering it: stale LOD 97 must stay pinned.
    mgr.update_scene(Arc::clone(&idx), Some(&[root97.logical_rect()]));
    let mut uploads = Vec::new();
    let mut used = 0;
    let (sg, lvg, ag) = (mgr.scope_gen(), mgr.layers_vis_gen(), mgr.patch_assets_gen());
    gpu.sync_overview_pins(&mut mgr, sg, lvg, ag, 99, &mut uploads, &mut used);
    assert!(gpu.pinned_overview_tiles.contains(&root97), "stale LOD 97 overview tile must remain pinned during active edits");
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
    let lvg = mgr.layers_vis_gen();

    let parent = TileKey::new(94, 0, 0).unwrap();
    let children = fallback_quads(parent, 93, 256);
    assert_eq!(children.len(), 4, "LOD 94 parent must have 4 LOD 93 children");

    let seq_old = mgr.edit_seq();
    mgr.update_scene(Arc::clone(&idx), Some(&[parent.logical_rect()]));
    let seq_new = mgr.edit_seq();
    assert!(seq_new > seq_old);

    // Stale parent at seq_old, and 3 of 4 strictly fresher valid children at seq_new (1 child missing).
    let parent_layer = gpu.atlas.allocate(parent, false, SlotKind::Static, seq_old, sg, lvg, 1).unwrap();
    let mut child_layers = Vec::new();
    for &(ckey, _, _) in children.iter().take(3) {
        let cl = gpu.atlas.allocate(ckey, false, SlotKind::Static, seq_new, sg, lvg, 1).unwrap();
        child_layers.push((ckey, cl));
    }
    assert!(!has_fresher_fallback(&mgr, &gpu.atlas, parent, sg, lvg, seq_old), "missing 4th child keeps all-or-nothing has_fresher_fallback false");

    let mut uploads = Vec::new();
    let mut used = 0;
    let mut budget = 64;
    gpu.quads.clear();
    let fb = gpu.present_cold_or_stale_tile(&mut mgr, parent, &view, sg, lvg, 15, false, &mut uploads, &mut used, &mut budget).unwrap();
    assert!(fb.drew_any);
    assert!(fb.fully_covered);
    // 1 parent backdrop quad + 3 fresh child quads = 4 quads = 16 vertices.
    assert_eq!(gpu.quads.vertex_count(), 16, "must draw stale parent backdrop plus all 3 fresh child overlays");
    assert_eq!(gpu.atlas.peek_slot(parent, false).unwrap().1.last_frame, 15, "stale parent backdrop must be touched");
    for &(ckey, _) in &child_layers {
        assert_eq!(gpu.atlas.peek_slot(ckey, false).unwrap().1.last_frame, 15, "fresh child {ckey:?} must be overlaid on top");
    }
    // Verify draw order in vertex buffer: vertex 0 (quad 0) uses parent_layer; quads 1..4 use the 3 child layers.
    let quad_layer = |q: usize| -> u32 {
        let off = q * 4 * 20 + 16;
        u32::from_le_bytes(gpu.quads.vertices[off..off + 4].try_into().unwrap())
    };
    assert_eq!(quad_layer(0), parent_layer, "stale parent must draw first as Layer-A backdrop");
    let drawn_children: Vec<u32> = (1..4).map(quad_layer).collect();
    for &(_, cl) in &child_layers {
        assert!(drawn_children.contains(&cl), "fresh child layer {cl} must draw over backdrop");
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
    let lvg = mgr.layers_vis_gen();
    let tile = TileKey::new(94, 0, 0).unwrap();

    // Both stat_peek and provisional dyn_peek were stamped at seq0, then stroke commits -> edit_seq = seq1.
    let seq0 = mgr.edit_seq();
    mgr.update_scene(Arc::clone(&idx), Some(&[tile.logical_rect()]));
    let seq1 = mgr.edit_seq();
    assert!(seq1 > seq0);

    let _stat_layer = gpu.atlas.allocate(tile, false, SlotKind::Static, seq0, sg, lvg, 1).unwrap();
    let dyn_layer = gpu.atlas.allocate(tile, true, SlotKind::Dynamic, seq0, sg, lvg, 1).unwrap();
    gpu.atlas.set_provisional(dyn_layer, true);
    gpu.atlas.set_erase_provisional(dyn_layer, false);

    let mut uploads = Vec::new();
    let mut used = 0;
    let mut budget = 64;
    gpu.quads.clear();
    let fb = gpu.present_cold_or_stale_tile(&mut mgr, tile, &view, sg, lvg, 10, false, &mut uploads, &mut used, &mut budget).unwrap();
    assert!(fb.drew_any);
    assert_eq!(
        gpu.atlas.peek_slot(tile, true).unwrap().1.last_frame,
        10,
        "provisional dyn at equal stale seq0 (< edit_seq) must stay preferred over stale stat during Synced handoff"
    );
    assert_eq!(gpu.atlas.peek_slot(tile, false).unwrap().1.last_frame, 1);

    // Clearing provisional dynamic slots (as triggered on is_live_undo_or_hide) evicts dyn so undo never resurrects it.
    gpu.clear_provisional_dynamic_slots();
    assert!(gpu.atlas.peek_slot(tile, true).is_none(), "clear_provisional_dynamic_slots must evict provisional dyn slot");
    gpu.quads.clear();
    let fb2 = gpu.present_cold_or_stale_tile(&mut mgr, tile, &view, sg, lvg, 20, false, &mut uploads, &mut used, &mut budget).unwrap();
    assert!(fb2.drew_any);
    assert_eq!(gpu.atlas.peek_slot(tile, false).unwrap().1.last_frame, 20, "after undo clear, stale stat must draw instead of evicted provisional dyn");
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
    let before_meta = gpu.atlas.peek_slot(tile, false).expect("complete GPU static slot").1;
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
    mgr.update_scene(Arc::clone(renderer2.index()), None);

    // Wait for CPU workers to populate the partial (`pending_assets > 0`) CPU tile, then present.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if mgr.get_valid_cpu_tile(tile).is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let cpu = mgr.get_valid_cpu_tile(tile).expect("partial CPU tile ready");
    assert!(cpu.pending_assets > 0, "expected partial CPU tile with missing patch blob");
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();

    // GPU slot must STILL hold the previous complete (`pending_assets == 0`) render rather than overwriting with partial!
    let after_meta = gpu.atlas.peek_slot(tile, false).expect("GPU slot preserved").1;
    assert_eq!(after_meta.pending_assets, 0, "step 3b must NOT overwrite a pending_assets == 0 GPU slot with a pending_assets > 0 CPU tile");
    assert!(gpu.stats.pending_assets > 0, "stats must still surface pending_assets > 0 for asset loading");
}

#[test]
fn trl06_ew03_uses_prev_vis_gen_fallback_and_never_resurrects_g1_on_g2_to_g3() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let canvas = CanvasId::new(&hex(981)).unwrap();
    let author = OwnerId::new(&hex(982)).unwrap();
    let device = DeviceId::new(&hex(983)).unwrap();
    let world = WorldState::new(canvas, author, "TRL06".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl06.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(&idx));
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let sg = mgr.scope_gen();

    let g1 = mgr.layers_vis_gen();
    mgr.set_hidden_layers(1u8 << 0); // Hide Layer 1 -> G2
    let g2 = mgr.layers_vis_gen();
    mgr.set_hidden_layers((1u8 << 0) | (1u8 << 1)); // Hide Layer 2 -> G3
    let g3 = mgr.layers_vis_gen();
    assert_eq!(g2, g1 + 1);
    assert_eq!(g3, g2 + 1);

    let edge_tile = TileKey::new(94, 0, 0).unwrap();
    let coarse_parent = fallback_quads(edge_tile, 95, 4)[0].0;
    let seq = mgr.edit_seq();

    // Simulate edge tile still stuck at G1 (contains already-hidden Layer 1), while coarse parent rendered at G2.
    let g1_layer = gpu.atlas.allocate(edge_tile, false, SlotKind::Static, seq, sg, g1, 1).unwrap();
    let g2_parent_layer = gpu.atlas.allocate(coarse_parent, false, SlotKind::CoarseFallback, seq, sg, g2, 1).unwrap();

    let mut uploads = Vec::new();
    let mut used = 0;
    let mut budget = 64;
    gpu.quads.clear();
    let fb = gpu.present_cold_or_stale_tile(&mut mgr, edge_tile, &view, sg, g3, 25, true, &mut uploads, &mut used, &mut budget).unwrap();
    assert!(fb.drew_any, "must draw G2 coarse fallback");
    assert!(!fb.fully_covered);
    assert_eq!(gpu.atlas.peek_slot(coarse_parent, false).unwrap().1.last_frame, 25, "G2 coarse fallback must be drawn");
    assert_eq!(gpu.atlas.peek_slot(edge_tile, false).unwrap().1.last_frame, 1, "G1 tile containing already-hidden Layer 1 must NEVER be resurrected");
    let drawn_layer = u32::from_le_bytes(gpu.quads.vertices[16..20].try_into().unwrap());
    assert_eq!(drawn_layer, g2_parent_layer);
    assert_ne!(drawn_layer, g1_layer);
}

#[test]
fn trl08_gpu_prefetches_neighbors_under_higher_layer_and_preserves_warm_jobs_on_mouse_up() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let canvas = CanvasId::new(&hex(991)).unwrap();
    let author = OwnerId::new(&hex(992)).unwrap();
    let device = DeviceId::new(&hex(993)).unwrap();
    let mut world = WorldState::new(canvas, author, "TRL08-Prefetch".into()).unwrap();

    // Layer 1 (index 1, above Layer 0) has a wide stroke spanning tile (0, 0) AND cardinal neighbor (1, 0).
    let mut upper = make_brush_stroke(canvas, author, 994, vec![[10.0, 20.0], [320.0, 20.0]], 20.0, [0.1, 0.2, 0.95, 1.0]);
    upper.layer = 1;
    let _ = apply_op(&mut world, author, device, 995, Edit::AddStroke { stroke: upper });
    let renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl08gpu.invalid", author.as_str(), device.as_str(), canvas, None), Arc::clone(renderer.index()));

    // Viewport centered at (256, 128) with width 512x256 so LOD 94 tiles (0, 0) and (1, 0) are both visible.
    let unit = coordinates::local_unit(0).unwrap();
    let center = photocraft_engine::scene::Point { x: photocraft_engine::scene::Wide(256 * unit), y: photocraft_engine::scene::Wide(128 * unit) };
    let view = Viewport { camera: coordinates::target(canvas, center, 0, 1.0).unwrap(), width: 512, height: 256 };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // Settle static tiles first.
    for _ in 0..80 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    // Draw a live Normal stroke on Layer 0 confined strictly inside tile (0, 0).
    let mut draft_stroke = make_brush_stroke(canvas, author, 996, vec![[30.0, 30.0], [80.0, 80.0]], 16.0, [0.95, 0.1, 0.1, 1.0]);
    draft_stroke.layer = 0;
    let preview = SharedStroke { stroke: draft_stroke.clone(), device, provenance: None, visible: true, created_revision: 99, changed_revision: 99 };
    let mut live_brush = LiveTileBrush::new(&draft_stroke, gpu.stats.target_lod).unwrap();

    // First settle tile (0, 0)'s own urgent warm split bands.
    for _ in 0..100 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, std::slice::from_ref(&preview), Some(&mut live_brush), &mut resolve, false).unwrap();
        if gpu.stats.anim_pending_tiles == 0 && mgr.stats().dynamic_split_bytes > 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    let bytes_with_active_only = mgr.stats().dynamic_split_bytes;
    assert!(bytes_with_active_only > 0, "active tile (0,0) split bands must warm first");

    // Present one live frame with warmed active tile (triggers prefetch for cardinal neighbor (1,0)),
    // then IMMEDIATELY simulate pointer mouse-up (`previews = &[]`, `live_tile_brush = None`) and let
    // the preserved queued WarmSplitBands job complete!
    gpu.present_interactive(&mut mgr, &view, 1.0, 0, std::slice::from_ref(&preview), Some(&mut live_brush), &mut resolve, false).unwrap();
    for _ in 0..100 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if mgr.stats().dynamic_split_bytes > bytes_with_active_only {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    assert!(
        mgr.stats().dynamic_split_bytes > bytes_with_active_only,
        "cardinal neighbor split prefetch must trigger for Layer 0 under Layer 1 and survive pointer mouse-up ({} vs {})",
        mgr.stats().dynamic_split_bytes,
        bytes_with_active_only
    );
}
