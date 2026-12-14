use super::tests::readback;
use super::*;
use photocraft_engine::paint::presets;
use photocraft_engine::scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::world_media::WorldRenderer;
use photocraft_engine::world_tiles::ScopeKey;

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
fn live_atomic_undo_swap_barrier_holds_up_to_15_frames_and_swaps_atomically() {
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

    // Drive until all background static tiles finish; while incomplete (with 1 upload/frame across >=4 tiles),
    // the undo barrier MUST hold the exact pre-undo image with ZERO partial-tile tears, then swap all tiles atomically!
    let mut saw_held = false;
    let mut swapped = false;
    for _ in 0..40 {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        let px = readback(&gpu);
        if gpu.held_undo_frames() > 0 {
            saw_held = true;
            assert!(gpu.held_undo_frames() <= MAX_HELD_UNDO_FRAMES);
            assert_eq!(px, pre_undo, "held undo frame must keep exact pre-undo presentation without partial tile tears");
        } else if !gpu.stats.is_refining {
            // Atomic swap landed: ALL 4 quadrants must now be pure red!
            for (qx, qy) in [(64, 64), (448, 64), (64, 448), (448, 448)] {
                let q = px[qy * 512 + qx];
                assert!(q[0] > 200 && q[2] < 50, "post-undo quadrant ({qx},{qy}) not atomically swapped: {q:?}");
            }
            swapped = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(saw_held, "multi-tile undo with bounded uploads must hold pre-undo frames");
    assert!(swapped, "atomic undo swap must complete once dirty visible tiles finish");

    // Verify the hard 15-frame timeout cap on a 25-tile viewport (`1024x1024` with `max_uploads_per_frame = 1`).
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
    for frame_idx in 1..=16 {
        gpu.present_interactive(&mut mgr, &big_view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        if frame_idx <= MAX_HELD_UNDO_FRAMES {
            assert_eq!(gpu.held_undo_frames(), frame_idx, "expected undo barrier to hold on frame {frame_idx}");
        } else {
            assert_eq!(gpu.held_undo_frames(), 0, "undo barrier MUST release at frame 16 after 15-frame timeout");
        }
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}
