//! Run 1 (`TRL-09-A`) GPU Zoom-Out Dyadic Mip Pyramid end-to-end test suite:
//! 1. `mip_2x_premul_box_filter_parity_and_apron_seams`
//! 2. `mip_multi_level_cascade_lod94_to_97_zero_cpu_rebake`
//! 3. `mip_partial_quadrant_coverage_and_known_empty_siblings`
//! 4. `mip_depth_boundary_1_5625x_guard`
//! 5. `mip_fine_tile_edit_propagates_upward_without_cpu_coarse_bake`
//! 6. `mip_pan_unvisited_vram_cap_lru_and_zero_leak_scope_switch`

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::wgpu;
use photocraft_engine::{
    paint::{BrushSettings, presets},
    scene::{
        CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, Wide, coordinates,
        shared::{AcceptedOp, DeviceId, Edit, LayerBlendMode, OpId, WorldOp, WorldState, media::MediaFrame},
        spatial::{TILE_PHYSICAL, TileKey, pixel_ticks, select_target_lod, tile_span, visible_tiles},
    },
    world_brush::to_stroke_brush,
    world_media::WorldRenderer,
    world_tiles::{LayerTileKey, RgbaFrame, ScopeKey, TileBudget, WorldSceneIndex, WorldTileManager},
};

use super::atlas::{LayerTileSlotKey, SlotAddress, SlotOrigin};
use super::compositor_shader::LayerStackSpec;
use super::mip::{MipPlanOutcome, is_gpu_satisfied, plan_parent_mip};
use super::tests::readback;
use super::{InteractivePresentParams, WorldGpu};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(0x1100 + n)).unwrap()
}

fn device(n: u128) -> DeviceId {
    DeviceId::new(&hex(0x2200 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(0x3300 + n)).unwrap()
}

fn apply_op(world: &mut WorldState, author_idx: u128, action: Edit) -> AcceptedOp {
    let rev = world.revision + 1;
    let dev = device(author_idx);
    let seq = world.next_sequence(dev).unwrap();
    let event = AcceptedOp {
        revision: rev,
        op: WorldOp {
            id: OpId::new(&hex(0x4400_0000 + u128::from(rev))).unwrap(),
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

fn update_layer(world: &mut WorldState, layer: u8, name: &str, opacity: f32, blend_mode: LayerBlendMode) -> AcceptedOp {
    let exp = world.layers_revision;
    apply_op(world, 1, Edit::UpdateLayer { layer, name: name.into(), opacity, locked: false, blend_mode, lock_alpha: false, expected_revision: exp })
}

fn make_stroke(c: CanvasId, id: u128, layer: u8, depth: u8, pts: Vec<[f64; 2]>, width: f64, color: [f32; 4]) -> Stroke {
    let brush = if (color[3] - 1.0).abs() > 1e-4 {
        let mut b: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").unwrap().brush;
        b.size = width as f32;
        b.color = color;
        b.opacity = color[3];
        b.seed = (id as u64).max(1);
        Some(Box::new(to_stroke_brush(&b, 1.0, false).unwrap()))
    } else {
        None
    };
    Stroke {
        id: StrokeId::new(&hex(0x5500_0000 + id)).unwrap(),
        canvas: c,
        owner: owner(1),
        revision: 0,
        anchor: RegionKey { depth, x: Wide(0), y: Wide(0) },
        points: pts,
        width,
        color: Srgba { rgba: color },
        erase: false,
        preserve_alpha: false,
        brush,
        samples: None,
        layer,
    }
}

fn view_at(c: CanvasId, w: u32, h: u32, depth: u8, center_local: [f64; 2], zoom: f64) -> Viewport {
    let p = coordinates::point(&RegionKey { depth, ..Default::default() }, center_local).unwrap();
    Viewport { camera: coordinates::target(c, p, depth, zoom).unwrap(), width: w, height: h }
}

fn readback_atlas_slot(gpu: &WorldGpu, addr: SlotAddress) -> Vec<[u8; 4]> {
    let side = TILE_PHYSICAL;
    let row = (side * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buf = gpu.rs.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("mip atlas slot readback"),
        size: u64::from(row) * u64::from(side),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = gpu.rs.device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &gpu.tile_array,
            mip_level: 0,
            origin: wgpu::Origin3d { x: addr.origin_x, y: addr.origin_y, z: addr.slice },
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(side) } },
        wgpu::Extent3d { width: side, height: side, depth_or_array_layers: 1 },
    );
    gpu.rs.queue.submit([enc.finish()]);
    buf.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
    assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
    let data = buf.slice(..).get_mapped_range().unwrap();
    let mut out = Vec::with_capacity((side * side) as usize);
    for y in 0..side {
        for x in 0..side {
            let off = (y * row + x * 4) as usize;
            out.push([data[off], data[off + 1], data[off + 2], data[off + 3]]);
        }
    }
    out
}

fn cpu_box_filter_2x2(children: &[Option<&[[u8; 4]]>; 4]) -> Vec<[u8; 4]> {
    let side = TILE_PHYSICAL as usize;
    let mut out = vec![[0u8; 4]; side * side];
    for py in 0..side {
        for px in 0..side {
            let pcx = (px as i32).clamp(1, 258);
            let pcy = (py as i32).clamp(1, 258);
            let qx = usize::from(pcx >= 130);
            let qy = usize::from(pcy >= 130);
            let ci = qy * 2 + qx;
            let Some(child) = children[ci] else {
                out[py * side + px] = [0, 0, 0, 0];
                continue;
            };
            let cx = if qx == 0 { (pcx - 1) * 2 } else { (pcx - 130) * 2 + 2 } as usize;
            let cy = if qy == 0 { (pcy - 1) * 2 } else { (pcy - 130) * 2 + 2 } as usize;
            let mut sum = [0.0_f32; 4];
            for dy in 0..2 {
                for dx in 0..2 {
                    let p = child[(cy + dy) * side + (cx + dx)];
                    for ch in 0..4 {
                        sum[ch] += f32::from(p[ch]) / 255.0;
                    }
                }
            }
            out[py * side + px] = [
                (sum[0] * 0.25 * 255.0).round().clamp(0.0, 255.0) as u8,
                (sum[1] * 0.25 * 255.0).round().clamp(0.0, 255.0) as u8,
                (sum[2] * 0.25 * 255.0).round().clamp(0.0, 255.0) as u8,
                (sum[3] * 0.25 * 255.0).round().clamp(0.0, 255.0) as u8,
            ];
        }
    }
    out
}

fn present_once(gpu: &mut WorldGpu, mgr: &mut WorldTileManager, view: &Viewport, stack: &LayerStackSpec) {
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    gpu.present_interactive_layers(
        mgr,
        InteractivePresentParams {
            view,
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
        &mut resolve,
    )
    .unwrap();
    assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
}

fn settle_view(gpu: &mut WorldGpu, mgr: &mut WorldTileManager, view: &Viewport, stack: &LayerStackSpec) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        present_once(gpu, mgr, view, stack);
        if !gpu.stats.is_refining && gpu.stats.anim_pending_tiles == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "settle_view timed out (pending={})", gpu.stats.pending_tiles);
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Populate `gpu.atlas` with exact `CpuStatic` tiles for a specific `lod` and tile list using
/// synchronous `render_static_layer_tile_blocking` + `present_once`, WITHOUT touching coarser LODs
/// on the CPU cache (deterministic setup for pure mip-pyramid synthesis tests).
fn populate_fine_tiles_on_gpu(
    gpu: &mut WorldGpu,
    mgr: &mut WorldTileManager,
    world: &WorldState,
    stack: &LayerStackSpec,
    view: &Viewport,
    lod: u8,
    layers: &[u8],
) {
    let vis = visible_tiles(view, lod, gpu.budget().max_visible_tiles).unwrap();
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    for &l in layers {
        for &t in &vis {
            let lkey = LayerTileKey::new(t, l);
            if mgr.scene().is_some_and(|s| s.layer_tile_has_content(lkey)) {
                let _ = mgr.render_static_layer_tile_blocking(lkey, 0, &mut resolve).unwrap();
            }
        }
    }
    let _ = world;
    // Upload all visible fine tiles into gpu.atlas (may take multiple frames if > max_uploads_per_frame).
    settle_view(gpu, mgr, view, stack);
}

#[test]
fn mip_2x_premul_box_filter_parity_and_apron_seams() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = canvas(1);
    let mut world = WorldState::new(cid, owner(1), "Mip 2x Box Parity".into()).unwrap();
    update_layer(&mut world, 0, "L0", 1.0, LayerBlendMode::Normal);
    update_layer(&mut world, 1, "L1", 0.85, LayerBlendMode::Multiply);

    // Draw strokes spanning TWO adjacent LOD 95 parent tiles: P_left = (95, 0, 0) [0..512, 0..512]
    // and P_right = (95, 1, 0) [512..1024, 0..512], including:
    // - solid opaque band crossing x=512 seam (verifying 0-LSB solid & exact apron continuity)
    // - translucent anti-aliased diagonal strokes (verifying premul math & zero haloing)
    // - empty transparent margin on the bottom-right (verifying 0-LSB empty)
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 1, 0, 0, vec![[20.0, 120.0], [980.0, 120.0]], 90.0, [0.85, 0.25, 0.18, 1.0]) });
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 2, 0, 0, vec![[40.0, 40.0], [920.0, 440.0]], 48.0, [0.15, 0.72, 0.90, 0.55]) });
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 3, 1, 0, vec![[80.0, 340.0], [880.0, 180.0]], 56.0, [0.95, 0.80, 0.12, 0.70]) });

    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://run1-mip1.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
    let stack = LayerStackSpec::from_world(&world, 0, None, None);

    // Settle all 8 LOD 94 children covering P_left=(95,0,0) and P_right=(95,1,0): x in [0..1024], y in [0..512].
    let view_94 = view_at(cid, 1024, 512, 0, [512.0, 256.0], 1.0);
    assert_eq!(select_target_lod(&view_94, 1.0, 144, None).unwrap(), 94);
    populate_fine_tiles_on_gpu(&mut gpu, &mut mgr, &world, &stack, &view_94, 94, &[0, 1]);

    // Capture the 8 resident LOD 94 child tiles directly from gpu.tile_array for exact CPU 2x2 oracle.
    let p_left = TileKey::new(95, 0, 0).unwrap();
    let p_right = TileKey::new(95, 1, 0).unwrap();
    let read_children = |gpu: &WorldGpu, parent: TileKey, lid: u8| -> [Option<Vec<[u8; 4]>>; 4] {
        let kids = parent.dyadic_children().unwrap();
        std::array::from_fn(|i| {
            gpu.atlas
                .peek_slot(LayerTileSlotKey { layer_id: lid, tile: kids[i], dynamic: false })
                .map(|(slot, _)| readback_atlas_slot(gpu, gpu.atlas.slot_address(slot)))
        })
    };
    let left_kids_l0 = read_children(&gpu, p_left, 0);
    let right_kids_l0 = read_children(&gpu, p_right, 0);

    // Zoom out 2x to LOD 95 (center [512, 256], width=512, height=256, zoom=0.5).
    let view_95 = view_at(cid, 512, 256, 0, [512.0, 256.0], 0.5);
    assert_eq!(select_target_lod(&view_95, 1.0, 144, None).unwrap(), 95);
    let synths_before = gpu.stats.mip_syntheses_total;
    present_once(&mut gpu, &mut mgr, &view_95, &stack);
    assert!(gpu.stats.mip_syntheses_total >= synths_before + 2, "expected GPU mip synthesis for P_left & P_right");

    // Verify P_left and P_right on L0 match CPU 2x2 premul box filter within <= 1 LSB over [1..259],
    // 0 LSB on solid/empty, zero premul haloing (rgb <= a), and exact apron continuity across seam!
    let (pl_slot, pl_meta) = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: p_left, dynamic: false }).expect("P_left L0 resident");
    let (pr_slot, pr_meta) = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: p_right, dynamic: false }).expect("P_right L0 resident");
    assert_eq!(pl_meta.origin, SlotOrigin::CompleteMip { mip_depth: 1 }, "P_left should be CompleteMip(1), got {:?}", pl_meta.origin);
    assert_eq!(pr_meta.origin, SlotOrigin::CompleteMip { mip_depth: 1 }, "P_right should be CompleteMip(1), got {:?}", pr_meta.origin);

    let pl_gpu = readback_atlas_slot(&gpu, gpu.atlas.slot_address(pl_slot));
    let pr_gpu = readback_atlas_slot(&gpu, gpu.atlas.slot_address(pr_slot));
    let pl_cpu = cpu_box_filter_2x2(&[left_kids_l0[0].as_deref(), left_kids_l0[1].as_deref(), left_kids_l0[2].as_deref(), left_kids_l0[3].as_deref()]);
    let pr_cpu = cpu_box_filter_2x2(&[right_kids_l0[0].as_deref(), right_kids_l0[1].as_deref(), right_kids_l0[2].as_deref(), right_kids_l0[3].as_deref()]);

    let side = TILE_PHYSICAL as usize;
    for (name, got, exp) in [("P_left", &pl_gpu, &pl_cpu), ("P_right", &pr_gpu, &pr_cpu)] {
        for y in 1..259 {
            for x in 1..259 {
                let g = got[y * side + x];
                let e = exp[y * side + x];
                // Strict premultiplied alpha invariant (zero neon haloing): r,g,b <= a.
                assert!(g[0] <= g[3] && g[1] <= g[3] && g[2] <= g[3], "{name} premul violation at ({x},{y}): {g:?}");
                if e == [0, 0, 0, 0] {
                    assert_eq!(g, [0, 0, 0, 0], "{name} empty pixel drift at ({x},{y})");
                }
                for ch in 0..4 {
                    assert!(g[ch].abs_diff(e[ch]) <= 1, "{name} mip mismatch at ({x},{y}): got={g:?} exp={e:?}");
                }
            }
        }
    }

    // Exact apron continuity across P_left right border (x=257,258) and P_right left border (x=1,2).
    for y in 1..259 {
        assert_eq!(pl_gpu[y * side + 257], pr_gpu[y * side + 1], "seam mismatch y={y} (257 vs 1)");
        assert_eq!(pl_gpu[y * side + 258], pr_gpu[y * side + 2], "seam mismatch y={y} (258 vs 2)");
    }

    // Solid interior band around world (400, 120) (well clear of the translucent cyan diagonal at y≈204)
    // -> parent (2 + 200, 2 + 60) = (202, 62) must be exact 0-LSB solid red!
    let solid_px = pl_gpu[62 * side + 202];
    assert_eq!(solid_px, pl_cpu[62 * side + 202], "solid opaque band must have 0-LSB mip error");
    assert_eq!(solid_px, [217, 64, 46, 255], "solid opaque band must preserve exact premul red");

    // Render at fractional zoom 0.43x centered on the seam x=512 (linear texture filtering across P_left | P_right)
    // and assert uniform solid red band across seam with zero dark/white seam line!
    let seam_view = view_at(cid, 256, 256, 0, [512.0, 120.0], 0.43);
    present_once(&mut gpu, &mut mgr, &seam_view, &stack);
    let seam_px = readback(&gpu);
    let center_ref = seam_px[128 * 256 + 116];
    for x in 120..136 {
        let p = seam_px[128 * 256 + x];
        for ch in 0..4 {
            assert!(p[ch].abs_diff(center_ref[ch]) <= 1, "linear seam discontinuity at screen x={x}: {p:?} vs {center_ref:?}");
        }
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn mip_multi_level_cascade_lod94_to_97_zero_cpu_rebake() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    // Depth-0 interactive `target()` clamps to `MIN_ROOT_ZOOM = 0.5` (`LOD 95`), so the full 3-level
    // interactive dyadic cascade (`CompleteMip(1) -> CompleteMip(2) -> CompleteMip(3)`) is
    // `LOD 92 -> 93 -> 94 -> 95` (`zoom = 4.0 -> 1.8 -> 0.9 -> 0.5`, clearing `LOD_HYSTERESIS_OCTAVES = 0.10`).
    let cid = canvas(2);
    let mut world = WorldState::new(cid, owner(1), "Mip Cascade 92->95".into()).unwrap();
    update_layer(&mut world, 0, "L0", 1.0, LayerBlendMode::Normal);
    update_layer(&mut world, 1, "L1", 0.80, LayerBlendMode::Multiply);
    update_layer(&mut world, 2, "L2", 0.70, LayerBlendMode::Screen);
    // L3..L7 stay completely empty!

    // Place vivid strokes strictly inside LOD 95 tile (0, 0) [0..512, 0..512] (specifically within
    // central [80..360, 80..360] so some LOD 92 children are populated and outer ones are known-empty).
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 21, 0, 0, vec![[90.0, 110.0], [340.0, 330.0]], 48.0, [0.22, 0.50, 0.86, 1.0]) });
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 22, 1, 0, vec![[95.0, 320.0], [335.0, 115.0]], 44.0, [0.92, 0.36, 0.24, 0.85]) });
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 23, 2, 0, vec![[130.0, 220.0], [300.0, 220.0]], 38.0, [0.95, 0.88, 0.30, 0.80]) });

    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://run1-cascade.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
    let stack = LayerStackSpec::from_world(&world, 0, None, None);

    // Settle ALL 64 LOD 92 tiles covering (95, 0, 0) [0..512, 0..512] in 4 quadrant viewports of 1024×1024 @ zoom 4.0
    // so LOD 92 is 100% resident/empty-marked in gpu.atlas.
    for (cx, cy) in [(128.0, 128.0), (384.0, 128.0), (128.0, 384.0), (384.0, 384.0)] {
        let v = view_at(cid, 1024, 1024, 0, [cx, cy], 4.0);
        assert_eq!(select_target_lod(&v, 1.0, 144, None).unwrap(), 92);
        populate_fine_tiles_on_gpu(&mut gpu, &mut mgr, &world, &stack, &v, 92, &[0, 1, 2]);
    }

    // Build exact cascaded CPU 2x2 box-filter oracle directly from the resident LOD 92 tiles on L0!
    let mut l0_92 = std::collections::BTreeMap::new();
    for ty in 0..8i128 {
        for tx in 0..8i128 {
            let t = TileKey::new(92, tx, ty).unwrap();
            if let Some((slot, _)) = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: t, dynamic: false }) {
                l0_92.insert((tx, ty), readback_atlas_slot(&gpu, gpu.atlas.slot_address(slot)));
            }
        }
    }
    let build_next_level = |prev: &std::collections::BTreeMap<(i128, i128), Vec<[u8; 4]>>, n: i128| {
        let mut next = std::collections::BTreeMap::new();
        for py in 0..n {
            for px in 0..n {
                let kids = [
                    prev.get(&(px * 2, py * 2)).map(Vec::as_slice),
                    prev.get(&(px * 2 + 1, py * 2)).map(Vec::as_slice),
                    prev.get(&(px * 2, py * 2 + 1)).map(Vec::as_slice),
                    prev.get(&(px * 2 + 1, py * 2 + 1)).map(Vec::as_slice),
                ];
                if kids.iter().any(Option::is_some) {
                    next.insert((px, py), cpu_box_filter_2x2(&kids));
                }
            }
        }
        next
    };
    let l0_93_cpu = build_next_level(&l0_92, 4);
    let l0_94_cpu = build_next_level(&l0_93_cpu, 2);
    let l0_95_cpu = build_next_level(&l0_94_cpu, 1);

    // Record CPU bake baseline RIGHT BEFORE zooming out LOD 92 -> 93 -> 94 -> 95!
    let bakes_before_zoomout = mgr.stats().static_tiles_baked_total;
    let synths_before = gpu.stats.mip_syntheses_total;

    // Step 1: LOD 93 (zoom 1.8x clears 0.10-octave hysteresis from LOD 92, covering [0..512, 0..512])
    let v93 = view_at(cid, 922, 922, 0, [256.0, 256.0], 1.8);
    assert_eq!(select_target_lod(&v93, 1.0, 144, Some(92)).unwrap(), 93);
    present_once(&mut gpu, &mut mgr, &v93, &stack);
    assert_eq!(gpu.stats.target_lod, 93);
    assert!(!gpu.stats.is_refining, "LOD 93 must settle on Frame 1 via CompleteMip(1) with zero refining");
    assert!(gpu.stats.mip_syntheses_total > synths_before, "LOD 93 must synthesize GPU mips");
    let px93 = readback(&gpu);
    assert!(px93.iter().any(|p| *p != [255, 255, 255, 255]), "LOD 93 must not whiteout");

    // Step 2: LOD 94 (zoom 0.9x clears hysteresis from LOD 93, covering [0..512, 0..512])
    let synths_after_93 = gpu.stats.mip_syntheses_total;
    let v94 = view_at(cid, 462, 462, 0, [256.0, 256.0], 0.9);
    assert_eq!(select_target_lod(&v94, 1.0, 144, Some(93)).unwrap(), 94);
    present_once(&mut gpu, &mut mgr, &v94, &stack);
    assert_eq!(gpu.stats.target_lod, 94);
    assert!(!gpu.stats.is_refining, "LOD 94 must settle on Frame 1 via CompleteMip(2)");
    assert!(gpu.stats.mip_syntheses_total > synths_after_93, "LOD 94 must synthesize GPU mips");
    let px94 = readback(&gpu);
    assert!(px94.iter().any(|p| *p != [255, 255, 255, 255]), "LOD 94 must not whiteout");

    // Step 3: LOD 95 (zoom 0.5x = MIN_ROOT_ZOOM, covering [0..512, 0..512])
    let synths_after_94 = gpu.stats.mip_syntheses_total;
    let v95 = view_at(cid, 256, 256, 0, [256.0, 256.0], 0.5);
    assert_eq!(select_target_lod(&v95, 1.0, 144, Some(94)).unwrap(), 95);
    present_once(&mut gpu, &mut mgr, &v95, &stack);
    assert_eq!(gpu.stats.target_lod, 95);
    assert!(!gpu.stats.is_refining, "LOD 95 must settle on Frame 1 via CompleteMip(3)");
    assert!(gpu.stats.mip_syntheses_total > synths_after_94, "LOD 95 must synthesize GPU mips");
    let px95 = readback(&gpu);
    assert!(px95.iter().any(|p| *p != [255, 255, 255, 255]), "LOD 95 must not whiteout");

    // Verify ZERO CPU static bakes occurred across the entire 3-hop cascade!
    std::thread::sleep(Duration::from_millis(15));
    let _ = mgr.poll_completed();
    assert_eq!(
        mgr.stats().static_tiles_baked_total,
        bakes_before_zoomout,
        "LOD 92 -> 93 -> 94 -> 95 GPU mip cascade must trigger 0 CPU coarse bakes (got +{})",
        mgr.stats().static_tiles_baked_total.saturating_sub(bakes_before_zoomout)
    );

    // Verify empty layers L3..L7 consumed 0 GPU slots.
    for empty_l in 3..8u8 {
        assert!(
            gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: empty_l, tile: TileKey::new(95, 0, 0).unwrap(), dynamic: false }).is_none(),
            "empty layer {empty_l} must not allocate GPU slots"
        );
    }

    // Verify cascaded CompleteMip(3) tile on L0 matches cascaded CPU 2x2 box filter within <= 2 LSB!
    let (slot95, meta95) =
        gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: TileKey::new(95, 0, 0).unwrap(), dynamic: false }).expect("LOD 95 L0 resident");
    assert_eq!(meta95.origin, SlotOrigin::CompleteMip { mip_depth: 3 }, "LOD 95 L0 must be CompleteMip(3), got {:?}", meta95.origin);
    assert!(is_gpu_satisfied(meta95.origin, meta95.pending_assets));

    let gpu_95 = readback_atlas_slot(&gpu, gpu.atlas.slot_address(slot95));
    let cpu_95 = l0_95_cpu.get(&(0, 0)).unwrap();
    let side = TILE_PHYSICAL as usize;
    let mut max_err = 0u8;
    for y in 1..259 {
        for x in 1..259 {
            let g = gpu_95[y * side + x];
            let e = cpu_95[y * side + x];
            for ch in 0..4 {
                max_err = max_err.max(g[ch].abs_diff(e[ch]));
            }
        }
    }
    assert!(max_err <= 2, "cascaded LOD 92->95 GPU mip exceeded 2 LSB vs CPU cascade: max_err={max_err}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn mip_partial_quadrant_coverage_and_known_empty_siblings() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    // --- Subtest A: 2 of 4 non-empty children resident -> PartialMip + single parent CPU backfill ---
    {
        let cid = canvas(3);
        let mut world = WorldState::new(cid, owner(1), "Partial Quadrant".into()).unwrap();
        // Put distinct colored blobs in ALL 4 LOD-94 quadrants of parent P=(95, 0, 0) [0..512, 0..512].
        apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 31, 0, 0, vec![[80.0, 128.0], [180.0, 128.0]], 80.0, [0.90, 0.15, 0.15, 1.0]) });
        apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 32, 0, 0, vec![[330.0, 128.0], [430.0, 128.0]], 80.0, [0.15, 0.80, 0.25, 1.0]) });
        apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 33, 0, 0, vec![[80.0, 384.0], [180.0, 384.0]], 80.0, [0.15, 0.30, 0.90, 1.0]) });
        apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 34, 0, 0, vec![[330.0, 384.0], [430.0, 384.0]], 80.0, [0.92, 0.78, 0.12, 1.0]) });

        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(1, "https://run1-partial.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
        let stack = LayerStackSpec::from_world(&world, 0, None, None);

        // Populate ONLY the left 2 children (c00=(94,0,0) and c01=(94,0,1)) via a 256×512 left-half view!
        let v_left = view_at(cid, 256, 512, 0, [128.0, 256.0], 1.0);
        populate_fine_tiles_on_gpu(&mut gpu, &mut mgr, &world, &stack, &v_left, 94, &[0]);

        let parent = TileKey::new(95, 0, 0).unwrap();
        let skey = LayerTileSlotKey { layer_id: 0, tile: parent, dynamic: false };
        let bakes_before_95 = mgr.stats().static_tiles_baked_total;

        // Zoom out to parent P=(95,0,0) [0..512, 0..512] at 256×256 zoom=0.5.
        let v_95 = view_at(cid, 256, 256, 0, [256.0, 256.0], 0.5);
        present_once(&mut gpu, &mut mgr, &v_95, &stack);

        // If background overview hadn't already baked P, Frame 1 MUST synthesize PartialMip(valid_mask=0b0101)
        // and mark is_refining = true to backfill ONLY P on CPU (NOT fanning out missing c10/c11 children!).
        if let Some((_, meta)) = gpu.atlas.peek_slot(skey)
            && matches!(meta.origin, SlotOrigin::PartialMip { .. })
        {
            assert!(!is_gpu_satisfied(meta.origin, meta.pending_assets), "PartialMip must NOT be gpu_satisfied");
            assert!(gpu.stats.is_refining, "PartialMip must keep is_refining=true until CPU parent backfills");
            // Frame 1 pixels on left half MUST show crisp red (top-left) and blue (bottom-left) strokes, zero garbage!
            let f1 = readback(&gpu);
            let tl = f1[64 * 256 + 64];
            let bl = f1[192 * 256 + 64];
            assert!(tl[0] > 180 && tl[1] < 80, "PartialMip top-left red missing: {tl:?}");
            assert!(bl[2] > 180 && bl[0] < 80, "PartialMip bottom-left blue missing: {bl:?}");
        }

        // Settle -> upgrades to a complete gpu_satisfied origin (CpuStatic via parent backfill, or
        // CompleteMip if Layer-B uploaded pan-ring-cached siblings) and all 4 quadrants render cleanly!
        settle_view(&mut gpu, &mut mgr, &v_95, &stack);
        let (_, settled_meta) = gpu.atlas.peek_slot(skey).expect("settled parent");
        assert!(
            settled_meta.origin.is_direct_static() || matches!(settled_meta.origin, SlotOrigin::CompleteMip { .. }),
            "parent must settle to direct static (CpuStatic/GpuStatic) or CompleteMip (never PartialMip), got {:?}",
            settled_meta.origin
        );
        let settled = readback(&gpu);
        assert!(settled[64 * 256 + 64][0] > 180, "red top-left");
        assert!(settled[64 * 256 + 192][1] > 160, "green top-right");
        assert!(settled[192 * 256 + 64][2] > 180, "blue bottom-left");
        assert!(settled[192 * 256 + 192][0] > 180 && settled[192 * 256 + 192][1] > 160, "gold bottom-right");
        // Verify CPU did NOT fan out to bake the 2 unvisited LOD 94 children (only parent + at most overview).
        let added_bakes = mgr.stats().static_tiles_baked_total.saturating_sub(bakes_before_95);
        assert!(
            mgr.get_valid_layer_tile(LayerTileKey::new(TileKey::new(94, 1, 0).unwrap(), 0)).is_none() || added_bakes <= 4,
            "PartialMip backfill must schedule parent tile rather than fanning out 4^k children (added_bakes={added_bakes})"
        );
    }

    // --- Subtest B: 1 non-empty child + 3 known-empty siblings -> CompleteMip(1), 0 CPU jobs! ---
    {
        let cid = canvas(4);
        let mut world = WorldState::new(cid, owner(1), "1 NonEmpty + 3 Empty".into()).unwrap();
        // Stroke ONLY inside quadrant c00 = (94, 0, 0) [0..256, 0..256]; c10, c01, c11 are completely empty!
        apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 41, 0, 0, vec![[40.0, 128.0], [200.0, 128.0]], 64.0, [0.85, 0.20, 0.72, 1.0]) });

        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(1, "https://run1-knownempty.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
        let stack = LayerStackSpec::from_world(&world, 0, None, None);

        // Settle all 4 LOD 94 tiles covering P=(95,0,0) -> c00 is CpuStatic, c10/c01/c11 marked empty_seq!
        let v_94 = view_at(cid, 512, 512, 0, [256.0, 256.0], 1.0);
        populate_fine_tiles_on_gpu(&mut gpu, &mut mgr, &world, &stack, &v_94, 94, &[0]);

        let parent = TileKey::new(95, 0, 0).unwrap();
        let bakes_before = mgr.stats().static_tiles_baked_total;
        let v_95 = view_at(cid, 256, 256, 0, [256.0, 256.0], 0.5);
        present_once(&mut gpu, &mut mgr, &v_95, &stack);

        let (_, pmeta) = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: parent, dynamic: false }).expect("parent L0 resident");
        assert_eq!(pmeta.origin, SlotOrigin::CompleteMip { mip_depth: 1 }, "1 resident + 3 known-empty must produce CompleteMip(1)");
        assert!(!gpu.stats.is_refining, "1 resident + 3 known-empty must settle immediately on Frame 1");
        std::thread::sleep(Duration::from_millis(15));
        let _ = mgr.poll_completed();
        assert_eq!(mgr.stats().static_tiles_baked_total, bakes_before, "1 resident + 3 known-empty must trigger 0 CPU bakes");
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn mip_depth_boundary_1_5625x_guard() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    // Confirm exact 1.5625x cross-depth boundary between LOD 87 (depth 1 unit) and LOD 88 (depth 0 unit/64).
    let t87 = TileKey::new(87, 0, 0).unwrap();
    let t88 = TileKey::new(88, 0, 0).unwrap();
    assert_eq!(pixel_ticks(88) * 16, pixel_ticks(87) * 25, "LOD 88 / LOD 87 ratio must be exact 25/16 = 1.5625x");
    assert!(t87.dyadic_parent().is_none(), "LOD 87 must have no dyadic parent");
    assert!(t88.dyadic_children().is_none(), "LOD 88 must have no dyadic children");

    let cid = canvas(5);
    let mut world = WorldState::new(cid, owner(1), "Depth Boundary 1.5625x".into()).unwrap();
    // Draw bright teal strokes at depth 1 (local unit = LOD 87).
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 51, 0, 1, vec![[-160.0, -80.0], [160.0, 80.0]], 70.0, [0.10, 0.78, 0.72, 1.0]) });
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 52, 0, 1, vec![[-120.0, 100.0], [120.0, -100.0]], 60.0, [0.94, 0.34, 0.22, 0.90]) });

    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://run1-boundary.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
    let stack = LayerStackSpec::from_world(&world, 0, None, None);

    // Settle at LOD 87 (depth 1, zoom = 1.0).
    let v87 = view_at(cid, 512, 512, 1, [0.0, 0.0], 1.0);
    assert_eq!(select_target_lod(&v87, 1.0, 144, None).unwrap(), 87);
    settle_view(&mut gpu, &mut mgr, &v87, &stack);
    assert_eq!(
        plan_parent_mip(&gpu.atlas, 0, t88, mgr.scope_gen(), mgr.layer_edit_seq(0), |_, _, _| true),
        MipPlanOutcome::NotDyadic,
        "plan_parent_mip must return NotDyadic across 1.5625x boundary"
    );

    // Zoom out across the 1.5625x boundary past LOD hysteresis into LOD 88 (depth 0, zoom = 56.0 < 64 / 2^0.10).
    let synths_before = gpu.stats.mip_syntheses_total;
    let v88 = view_at(cid, 512, 512, 0, [0.0, 0.0], 56.0);
    assert_eq!(select_target_lod(&v88, 1.0, 144, Some(87)).unwrap(), 88);
    present_once(&mut gpu, &mut mgr, &v88, &stack);
    assert_eq!(gpu.stats.target_lod, 88, "viewport must transition across 1.5625x boundary to LOD 88");

    // Must NOT synthesize misaligned dyadic mip at LOD 88!
    assert_eq!(gpu.stats.mip_syntheses_total, synths_before, "cross-depth 1.5625x zoom must not synthesize dyadic mip");
    // Frame 1 MUST draw fresh LOD 87 Layer-B fallback quads without whiteout!
    let frame1_px = readback(&gpu);
    assert!(frame1_px.iter().any(|p| *p != [255, 255, 255, 255]), "LOD 87->88 transition must not flash white");

    // Converge cleanly via CPU LOD 88 and verify parity vs single-pass tile oracle (and WorldRenderer interior)!
    settle_view(&mut gpu, &mut mgr, &v88, &stack);
    let settled_px = readback(&gpu);
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let cpu_img = renderer.render(&v88, 0, &mut |_| Err(photocraft_engine::EngineError::Other("no media".into()))).unwrap();
    let mut deltas = Vec::with_capacity(settled_px.len());
    let mut max_d = 0u8;
    let mut over_2 = 0usize;
    for (g, c) in settled_px.iter().zip(cpu_img.pixels.iter()) {
        let cr = (c[0].clamp(0.0, 1.0) * 255.0).round() as u8;
        let cg = (c[1].clamp(0.0, 1.0) * 255.0).round() as u8;
        let cb = (c[2].clamp(0.0, 1.0) * 255.0).round() as u8;
        let ca = (c[3].clamp(0.0, 1.0) * 255.0).round() as u8;
        let d = g[0].abs_diff(cr).max(g[1].abs_diff(cg)).max(g[2].abs_diff(cb)).max(g[3].abs_diff(ca));
        if d > 2 {
            over_2 += 1;
        }
        max_d = max_d.max(d);
        deltas.push(d);
    }
    deltas.sort_unstable();
    let p99 = deltas[((deltas.len() - 1) as f64 * 0.99).round() as usize];
    // Compare exact GPU vs blocking render_with_live on LOD 88 (same tile rasterizer): <= 1 LSB everywhere!
    let mut gpu_ref = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    gpu_ref.render(&mut renderer, &v88, 1.0, 0, &mut |_| Err(photocraft_engine::EngineError::Other("no media".into()))).unwrap();
    let ref_px = readback(&gpu_ref);
    let max_vs_ref = settled_px
        .iter()
        .zip(ref_px.iter())
        .map(|(a, b)| a[0].abs_diff(b[0]).max(a[1].abs_diff(b[1])).max(a[2].abs_diff(b[2])).max(a[3].abs_diff(b[3])))
        .max()
        .unwrap_or(0);
    assert!(max_vs_ref <= 1, "settled LOD 88 GPU vs blocking tile-render mismatch: max_vs_ref={max_vs_ref}");
    assert!(p99 <= 1, "settled LOD 88 vs WorldRenderer p99 exceeded 1 LSB: p99={p99} max_d={max_d} over_2={over_2}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn mip_fine_tile_edit_propagates_upward_without_cpu_coarse_bake() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = canvas(6);
    let mut world = WorldState::new(cid, owner(1), "Mip Upward Propagation".into()).unwrap();
    update_layer(&mut world, 0, "L0 Base", 1.0, LayerBlendMode::Normal);
    update_layer(&mut world, 1, "L1 Edited", 0.90, LayerBlendMode::Normal);

    // Base blue strokes on L0 and warm orange on L1 inside LOD 95 tile (0, 0) [0..512, 0..512].
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 61, 0, 0, vec![[30.0, 30.0], [450.0, 450.0]], 40.0, [0.18, 0.42, 0.85, 1.0]) });
    apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 62, 1, 0, vec![[40.0, 220.0], [220.0, 220.0]], 32.0, [0.92, 0.45, 0.15, 1.0]) });

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://run1-upward.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
    let stack = LayerStackSpec::from_world(&world, 0, None, None);

    // Settle all 64 LOD 92 tiles in [0..512, 0..512], then zoom out through 93 -> 94 -> 95 so all
    // 3 coarse ancestor levels are resident in gpu.atlas as CompleteMip(1..=3).
    for (cx, cy) in [(128.0, 128.0), (384.0, 128.0), (128.0, 384.0), (384.0, 384.0)] {
        let v = view_at(cid, 1024, 1024, 0, [cx, cy], 4.0);
        populate_fine_tiles_on_gpu(&mut gpu, &mut mgr, &world, &stack, &v, 92, &[0, 1]);
    }
    let v93 = view_at(cid, 922, 922, 0, [256.0, 256.0], 1.8);
    let v94 = view_at(cid, 462, 462, 0, [256.0, 256.0], 0.9);
    let v95 = view_at(cid, 256, 256, 0, [256.0, 256.0], 0.5);
    present_once(&mut gpu, &mut mgr, &v93, &stack);
    let pre_edit_93 = readback(&gpu);
    present_once(&mut gpu, &mut mgr, &v94, &stack);
    let pre_edit_94 = readback(&gpu);
    present_once(&mut gpu, &mut mgr, &v95, &stack);
    let pre_edit_95 = readback(&gpu);

    // Return to LOD 92 focused strictly on tile (92, 0, 0) [0..64, 0..64].
    let v92_local = view_at(cid, 256, 256, 0, [32.0, 32.0], 4.0);
    present_once(&mut gpu, &mut mgr, &v92_local, &stack);
    assert_eq!(gpu.stats.target_lod, 92);

    // Drain any idle jobs and snapshot per-layer bake counts before editing ONE LOD 92 tile on L1.
    std::thread::sleep(Duration::from_millis(15));
    let _ = mgr.poll_completed();
    let bakes_l0_before = mgr.stats().static_tiles_baked_by_layer[0];
    let bakes_l1_before = mgr.stats().static_tiles_baked_by_layer[1];
    let synths_before_edit = gpu.stats.mip_syntheses_total;

    // Add a vivid bright green stroke strictly inside LOD 92 tile (92, 0, 0) [14..50, 14..50] on L1
    // (staying >= 4px away from tile borders so only that 1 LOD 92 tile's physical rect is dirtied!).
    let edit_s = make_stroke(cid, 63, 1, 0, vec![[24.0, 32.0], [40.0, 32.0]], 20.0, [0.10, 0.96, 0.20, 1.0]);
    let edit_id = edit_s.id;
    let ev_add = apply_op(&mut world, 1, Edit::AddStroke { stroke: edit_s });
    let delta_add = renderer.apply_accepted(&ev_add).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &delta_add);

    // Settle ONLY at LOD 92! Upward O(depth) propagation must refresh resident LOD 93, 94, 95 on GPU!
    settle_view(&mut gpu, &mut mgr, &v92_local, &stack);
    assert!(gpu.stats.mip_syntheses_total >= synths_before_edit + 3, "expected O(depth) upward mip propagation across LOD 93, 94, 95");
    assert_eq!(mgr.stats().static_tiles_baked_by_layer[0], bakes_l0_before, "untouched L0 must have 0 CPU bakes");
    // Only the 1 visible LOD 92 tile (plus optional root OverviewPin tiers at LOD 96/97 beyond
    // `MAX_AUTHORITATIVE_MIP_DEPTH = 3`) may bake on CPU; LOD 93, 94, 95 MUST have 0 CPU bakes
    // and remain authoritative GPU `CompleteMip(1..=3)`.
    let l1_bakes_after_add = mgr.stats().static_tiles_baked_by_layer[1] - bakes_l1_before;
    assert!(l1_bakes_after_add <= 3, "editing 1 LOD 92 tile triggered unexpected CPU bakes on L1: got {l1_bakes_after_add}");
    for lod in [93u8, 94, 95] {
        let t = TileKey::new(lod, 0, 0).unwrap();
        assert!(!mgr.has_valid_layer_tile(LayerTileKey::new(t, 1)), "LOD {lod} (within mip depth 3) must NOT CPU-bake on fine tile edit");
        let meta = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 1, tile: t, dynamic: false }).expect("upward-propagated LOD resident").1;
        assert_eq!(meta.origin, SlotOrigin::CompleteMip { mip_depth: lod - 92 }, "LOD {lod} must be CompleteMip({})", lod - 92);
    }

    // Immediately zoom out to LOD 93, 94, 95: Frame 1 MUST show the bright green edit with 0 CPU coarse bakes!
    let bakes_before_check = mgr.stats().static_tiles_baked_total;
    for (label, v, pre) in [("LOD 93", &v93, &pre_edit_93), ("LOD 94", &v94, &pre_edit_94), ("LOD 95", &v95, &pre_edit_95)] {
        present_once(&mut gpu, &mut mgr, v, &stack);
        assert!(!gpu.stats.is_refining, "{label}: upward-propagated mip must be settled immediately on Frame 1");
        let now = readback(&gpu);
        assert_ne!(now, *pre, "{label}: upward-propagated mip must reflect the new L1 stroke on Frame 1");
    }
    assert_eq!(mgr.stats().static_tiles_baked_total, bakes_before_check, "zooming out after upward propagation must trigger 0 CPU coarse bakes");

    // Now Undo the stroke at LOD 92, settle at LOD 92, and verify LOD 93, 94, 95 immediately revert!
    present_once(&mut gpu, &mut mgr, &v92_local, &stack);
    let bakes_l1_pre_undo = mgr.stats().static_tiles_baked_by_layer[1];
    let ev_undo = apply_op(&mut world, 1, Edit::SetStrokeVisible { stroke: edit_id, visible: false });
    let delta_undo = renderer.apply_accepted(&ev_undo).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &delta_undo);
    settle_view(&mut gpu, &mut mgr, &v92_local, &stack);
    assert_eq!(mgr.stats().static_tiles_baked_by_layer[0], bakes_l0_before, "L0 must still have 0 CPU bakes after L1 undo");
    let l1_bakes_after_undo = mgr.stats().static_tiles_baked_by_layer[1] - bakes_l1_pre_undo;
    assert!(
        l1_bakes_after_undo <= 3,
        "undoing 1 LOD 92 tile must CPU-bake 0 coarse LOD 93..95 tiles (at most 0..1 fine + optional LOD 96/97 root overview pins), got {l1_bakes_after_undo}"
    );
    for lod in [93u8, 94, 95] {
        let t = TileKey::new(lod, 0, 0).unwrap();
        assert!(!mgr.has_valid_layer_tile(LayerTileKey::new(t, 1)), "LOD {lod} must NOT CPU-bake on fine tile undo");
    }
    let bakes_before_undo_check = mgr.stats().static_tiles_baked_total;

    for (label, v, pre) in [("LOD 93 undo", &v93, &pre_edit_93), ("LOD 94 undo", &v94, &pre_edit_94), ("LOD 95 undo", &v95, &pre_edit_95)] {
        present_once(&mut gpu, &mut mgr, v, &stack);
        assert!(!gpu.stats.is_refining, "{label}: upward-propagated undo must stay settled on Frame 1");
        let now = readback(&gpu);
        let max_d = now
            .iter()
            .zip(pre.iter())
            .map(|(a, b)| a[0].abs_diff(b[0]).max(a[1].abs_diff(b[1])).max(a[2].abs_diff(b[2])).max(a[3].abs_diff(b[3])))
            .max()
            .unwrap_or(0);
        assert!(max_d <= 1, "{label}: undone mip must match pre-edit zoom-out frame within <= 1 LSB (got {max_d})");
    }
    assert_eq!(mgr.stats().static_tiles_baked_total, bakes_before_undo_check, "zooming out after upward-propagated undo must trigger 0 CPU coarse bakes");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn mip_pan_unvisited_vram_cap_lru_and_zero_leak_scope_switch() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());

    // --- Part A: Pan into unvisited LOD 95 space converges cleanly without stuck is_refining ---
    {
        let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
        let cid = canvas(7);
        let mut world = WorldState::new(cid, owner(1), "Pan Unvisited".into()).unwrap();
        apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 71, 0, 0, vec![[80.0, 128.0], [420.0, 380.0]], 80.0, [0.20, 0.55, 0.90, 1.0]) });
        apply_op(&mut world, 1, Edit::AddStroke { stroke: make_stroke(cid, 72, 0, 0, vec![[2200.0, 120.0], [2700.0, 380.0]], 90.0, [0.92, 0.25, 0.20, 1.0]) });

        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(1, "https://run1-pan.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
        let stack = LayerStackSpec::from_world(&world, 0, None, None);

        // Settle LOD 94 at origin, zoom to LOD 95 (mip-covered), then pan to unvisited X=2450!
        let v_origin_94 = view_at(cid, 512, 512, 0, [256.0, 256.0], 1.0);
        populate_fine_tiles_on_gpu(&mut gpu, &mut mgr, &world, &stack, &v_origin_94, 94, &[0]);
        let v_origin_95 = view_at(cid, 256, 256, 0, [256.0, 256.0], 0.5);
        present_once(&mut gpu, &mut mgr, &v_origin_95, &stack);
        assert!(!gpu.stats.is_refining);

        let v_far_95 = view_at(cid, 256, 256, 0, [2450.0, 250.0], 0.5);
        settle_view(&mut gpu, &mut mgr, &v_far_95, &stack);
        assert!(!gpu.stats.is_refining, "pan into unvisited LOD 95 must converge cleanly");
        let far_px = readback(&gpu);
        assert!(far_px.iter().any(|p| p[0] > 180 && p[1] < 100), "unvisited pan region red stroke must appear");
        assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    }

    // --- Part B: VRAM cap & LRU eviction under 3x atlas capacity flood (conservative & desktop) ---
    for (label, budget, max_pages_cap) in
        [("conservative", TileBudget::conservative(), 4u32), ("desktop", TileBudget::desktop(), super::atlas::DESKTOP_MAX_PAGES)]
    {
        let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), budget).unwrap();
        let cid = canvas(80 + u128::from(max_pages_cap));
        let mut world = WorldState::new(cid, owner(1), format!("Flood {label}")).unwrap();

        // Spread strokes across all 8 layers over a wide 2D grid inside MAX_STROKE_LOCAL ([-3200..3200] × [-3200..3200])
        // so panning across rows & columns demands > atlas slot capacity without violating stroke coordinate limits.
        let mut sid = 800u128;
        let grid_cols: i32 = if max_pages_cap == 4 { 7 } else { 12 };
        let grid_rows: i32 = if max_pages_cap == 4 { 7 } else { 12 };
        for gy in 0..grid_rows {
            for gx in 0..grid_cols {
                let x = f64::from(gx) * 260.0 + 40.0;
                let y_base = f64::from(gy) * 260.0 + 30.0;
                for l in 0..8u8 {
                    let y = y_base + f64::from(l) * 22.0;
                    apply_op(
                        &mut world,
                        1,
                        Edit::AddStroke {
                            stroke: make_stroke(cid, sid, l, 0, vec![[x, y], [x + 160.0, y + 32.0]], 20.0, [0.2 + f32::from(l) * 0.09, 0.4, 0.7, 0.9]),
                        },
                    );
                    sid += 1;
                }
            }
        }
        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(budget, None);
        mgr.set_scope(ScopeKey::new(1, "https://run1-flood.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
        let stack = LayerStackSpec::from_world(&world, 0, None, None);

        // Settle initial view and let overview pins populate; verify pinned overview tiles survive > 3x LRU flood!
        let v_init = view_at(cid, 512, 256, 0, [256.0, 128.0], 1.0);
        settle_view(&mut gpu, &mut mgr, &v_init, &stack);
        // Drain overview jobs so overview tiles are cached and pinned by sync_overview_pins.
        let drain_dl = Instant::now() + Duration::from_secs(5);
        while mgr.stats().pending_jobs > 0 && Instant::now() < drain_dl {
            let _ = mgr.poll_completed();
            std::thread::sleep(Duration::from_millis(2));
        }
        present_once(&mut gpu, &mut mgr, &v_init, &stack);
        let pinned_snapshot: Vec<LayerTileKey> = gpu.pinned_overview_tiles.iter().copied().collect();
        assert!(!pinned_snapshot.is_empty(), "{label}: expected pinned overview tiles before flood");

        let max_slots = (max_pages_cap * gpu.atlas.layout().tiles_per_page) as usize;
        let page_bytes = u64::from(gpu.atlas.layout().page_side) * u64::from(gpu.atlas.layout().page_side) * 4;
        let max_vram_bytes = page_bytes * u64::from(max_pages_cap);

        // Pan across the full 2D grid, checking VRAM cap, slot cap, and pinned overview survival on every step.
        let mut total_uploads = 0usize;
        for gy in 0..grid_rows {
            for gx in (0..grid_cols).step_by(2) {
                let cx = f64::from(gx) * 260.0 + 128.0;
                let cy = f64::from(gy) * 260.0 + 128.0;
                let v = view_at(cid, 512, 256, 0, [cx, cy], 1.0);
                settle_view(&mut gpu, &mut mgr, &v, &stack);
                total_uploads += gpu.stats.uploads_this_frame;
                assert!(gpu.stats.gpu_pages <= max_pages_cap, "{label}: gpu_pages {} exceeded cap {max_pages_cap}", gpu.stats.gpu_pages);
                assert!(gpu.stats.tile_array_bytes <= max_vram_bytes, "{label}: tile_array_bytes {} exceeded cap {max_vram_bytes}", gpu.stats.tile_array_bytes);
                assert!(gpu.stats.resident_tiles <= max_slots, "{label}: resident_tiles {} exceeded max_slots {max_slots}", gpu.stats.resident_tiles);
                // Every still-pinned overview tile must remain resident in the GPU atlas during the flood!
                for &pkey in &gpu.pinned_overview_tiles {
                    assert!(
                        gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: pkey.layer, tile: pkey.tile, dynamic: false }).is_some(),
                        "{label}: pinned overview tile {pkey:?} was evicted during flood at ({gx},{gy})"
                    );
                }
                assert!(gpu.health.is_ok(), "{label}: {:?}", gpu.health.fault());
            }
        }
        assert!(total_uploads > 0 || gpu.stats.resident_tiles > 0);
        // Sanity: tile_span(94) is 256 * local_unit(0)
        assert!(tile_span(94) > 0);
    }

    // --- Part C: 20 scope_gen switches (Canvas A <-> Canvas B) zero-leak verification ---
    {
        let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
        let ca = canvas(91);
        let cb = canvas(92);
        let mut wa = WorldState::new(ca, owner(1), "Canvas A".into()).unwrap();
        let mut wb = WorldState::new(cb, owner(1), "Canvas B".into()).unwrap();
        for l in 0..4u8 {
            apply_op(
                &mut wa,
                1,
                Edit::AddStroke { stroke: make_stroke(ca, 900 + u128::from(l), l, 0, vec![[-180.0, 0.0], [180.0, 0.0]], 50.0, [0.9, 0.2, 0.2, 1.0]) },
            );
            apply_op(
                &mut wb,
                1,
                Edit::AddStroke { stroke: make_stroke(cb, 950 + u128::from(l), l, 0, vec![[0.0, -180.0], [0.0, 180.0]], 50.0, [0.2, 0.3, 0.9, 1.0]) },
            );
        }
        let idx_a = Arc::new(WorldSceneIndex::new(&wa).unwrap());
        let idx_b = Arc::new(WorldSceneIndex::new(&wb).unwrap());
        let stack_a = LayerStackSpec::from_world(&wa, 0, None, None);
        let stack_b = LayerStackSpec::from_world(&wb, 0, None, None);
        let view_a = view_at(ca, 512, 512, 0, [0.0, 0.0], 1.0);
        let view_b = view_at(cb, 512, 512, 0, [0.0, 0.0], 1.0);
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);

        let mut stable_tile_bytes = 0u64;
        let mut stable_tex_bytes = 0u64;
        for iter in 0..20u64 {
            let use_a = iter % 2 == 0;
            let (cid, idx, stack, view) = if use_a { (ca, &idx_a, &stack_a, &view_a) } else { (cb, &idx_b, &stack_b, &view_b) };
            mgr.set_scope(ScopeKey::new(iter + 1, "https://run1-switch.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(idx));
            settle_view(&mut gpu, &mut mgr, view, stack);
            if iter == 2 {
                stable_tile_bytes = gpu.stats.tile_array_bytes;
                stable_tex_bytes = gpu.stats.texture_bytes;
            } else if iter > 2 {
                assert_eq!(gpu.stats.tile_array_bytes, stable_tile_bytes, "tile_array_bytes grew across scope switch {iter}");
                assert_eq!(gpu.stats.texture_bytes, stable_tex_bytes, "texture_bytes grew across scope switch {iter}");
            }
            assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
        }
        gpu.purge_slots();
        assert_eq!(gpu.atlas.resident_count(), 0, "purge_slots must drop all resident tiles to 0");
    }
}

#[test]
fn ew02_unseeded_partial_mip_preserves_coarse_veil_backdrop_and_guards_pins_and_satisfied() {
    use photocraft_engine::scene::spatial::MAX_TILE_LOD;
    use std::collections::BTreeSet;

    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    // 2-layer stack:
    // - Layer 0: dark near-black sketch across [0..512, 0..512]
    // - Layer 1: bright pastel pink veil (alpha = 0.85) across [0..512, 0..512]
    // If an unseeded PartialMip writes [0,0,0,0] into the 2 missing right-half quadrants of Layer 1,
    // raw dark Layer 0 punches straight through instead of showing the pastel veil from LOD 97!
    let cid = canvas(202);
    let mut world = WorldState::new(cid, owner(1), "EW02-VeilBackdrop".into()).unwrap();
    update_layer(&mut world, 0, "L0 Dark Sketch", 1.0, LayerBlendMode::Normal);
    update_layer(&mut world, 1, "L1 Pastel Veil", 1.0, LayerBlendMode::Normal);
    for y in [64.0, 192.0, 320.0, 448.0] {
        apply_op(
            &mut world,
            1,
            Edit::AddStroke { stroke: make_stroke(cid, 2000 + y as u128, 0, 0, vec![[0.0, y], [512.0, y]], 150.0, [0.08, 0.08, 0.12, 1.0]) },
        );
        apply_op(
            &mut world,
            1,
            Edit::AddStroke { stroke: make_stroke(cid, 3000 + y as u128, 1, 0, vec![[0.0, y], [512.0, y]], 150.0, [0.98, 0.86, 0.92, 0.85]) },
        );
    }

    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew02-veil.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // 1. Pre-render and pin LOD 97 root tiles for Layer 0 and Layer 1 directly into gpu.atlas!
    let root97 = TileKey::new(MAX_TILE_LOD, 0, 0).unwrap();
    let sg = mgr.scope_gen();
    let mut root_uploads = Vec::new();
    for lid in [0u8, 1u8] {
        let lkey = LayerTileKey::new(root97, lid);
        let tile = mgr.render_static_layer_tile_blocking(lkey, 0, &mut resolve).unwrap();
        let rgba8 = tile.rgba8.expect("LOD 97 root must have pixels");
        let slot = gpu
            .allocate_slot(super::atlas::SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: lid, tile: root97, dynamic: false },
                kind: super::atlas::LayerSlotKind::CoarseFallback,
                origin: SlotOrigin::CpuStatic,
                validated_seq: tile.validated_seq,
                scope_gen: sg,
                frame: 1,
                hidden_layers_mask: 0,
            })
            .unwrap()
            .unwrap();
        root_uploads.push(super::PendingUpload { slot, rgba8 });
        assert!(gpu.atlas.mark_overview_pinned(lid, root97, sg, true));
        gpu.pinned_overview_tiles.insert(lkey);
    }
    gpu.upload_pending_tiles(&root_uploads).unwrap();

    // 2. Populate ONLY the left 2 of 4 LOD 94 children ((94,0,0) and (94,0,1)) on Layers 0 & 1
    //    directly into gpu.atlas (leaving right-half siblings (94,1,0) & (94,1,1) genuinely cold
    //    on BOTH GPU and CPU so Frame 1 MUST draw the LOD 97 coarse veil backdrop in those quadrants!).
    let mut left_uploads = Vec::new();
    for lid in [0u8, 1u8] {
        for ty in [0i128, 1i128] {
            let child = TileKey::new(94, 0, ty).unwrap();
            let tile = mgr.render_static_layer_tile_blocking(LayerTileKey::new(child, lid), 0, &mut resolve).unwrap();
            let rgba8 = tile.rgba8.expect("left LOD 94 child must have pixels");
            let slot = gpu
                .allocate_slot(super::atlas::SlotAllocRequest {
                    key: LayerTileSlotKey { layer_id: lid, tile: child, dynamic: false },
                    kind: super::atlas::LayerSlotKind::Static,
                    origin: SlotOrigin::CpuStatic,
                    validated_seq: tile.validated_seq,
                    scope_gen: sg,
                    frame: 1,
                    hidden_layers_mask: 0,
                })
                .unwrap()
                .unwrap();
            left_uploads.push(super::PendingUpload { slot, rgba8 });
        }
    }
    gpu.upload_pending_tiles(&left_uploads).unwrap();
    let parent95 = TileKey::new(95, 0, 0).unwrap();
    for lid in [0u8, 1u8] {
        assert!(mgr.get_any_layer_tile(LayerTileKey::new(TileKey::new(94, 1, 0).unwrap(), lid)).is_none(), "right-top sibling must be cold");
        assert!(mgr.get_any_layer_tile(LayerTileKey::new(TileKey::new(94, 1, 1).unwrap(), lid)).is_none(), "right-bottom sibling must be cold");
        assert!(gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: lid, tile: parent95, dynamic: false }).is_none(), "LOD 95 parent must be cold");
    }

    // 3. Zoom out to LOD 95: Frame 1 MUST skip unseeded PartialMip and show LOD 97 coarse veil
    //    backdrop across the 2 missing right-half quadrants with ZERO [0,0,0,0] dark holes!
    let v_95 = view_at(cid, 256, 256, 0, [256.0, 256.0], 0.5);
    present_once(&mut gpu, &mut mgr, &v_95, &stack);

    for lid in [0u8, 1u8] {
        let skey = LayerTileSlotKey { layer_id: lid, tile: parent95, dynamic: false };
        assert!(
            gpu.atlas.peek_slot(skey).is_none_or(|(_, m)| !matches!(m.origin, SlotOrigin::PartialMip { .. })),
            "unseeded PartialMip must never be allocated/presented for layer {lid}"
        );
    }
    let f1 = readback(&gpu);
    // Missing right-half quadrants (x=192, y=64 and y=192) must show pastel veil over dark sketch
    // (~[216, 189, 203]), NOT raw dark bottom layer (~[20, 20, 31])!
    for (label, py) in [("top-right missing quadrant", 64usize), ("bottom-right missing quadrant", 192usize)] {
        let px = f1[py * 256 + 192];
        assert!(px[0] > 170 && px[1] > 140 && px[2] > 155, "EW-02 {label} exposed raw dark bottom layer (veil hole!): {px:?}");
    }
    // Left-half resident quadrants (x=64, y=64 and y=192) also render pastel veil cleanly!
    for (label, py) in [("top-left resident quadrant", 64usize), ("bottom-left resident quadrant", 192usize)] {
        let px = f1[py * 256 + 64];
        assert!(px[0] > 170 && px[1] > 140 && px[2] > 155, "EW-02 {label} wrong color: {px:?}");
    }

    // 4. Verify a PartialMip slot in atlas is NEVER pinned as overview or marked gpu_satisfied!
    let partial_tile = TileKey::new(96, 0, 0).unwrap();
    let partial_lkey = LayerTileKey::new(partial_tile, 1);
    let partial_skey = LayerTileSlotKey { layer_id: 1, tile: partial_tile, dynamic: false };
    let seq1 = mgr.layer_edit_seq(1);
    let _ = gpu
        .allocate_slot(super::atlas::SlotAllocRequest {
            key: partial_skey,
            kind: super::atlas::LayerSlotKind::CoarseFallback,
            origin: SlotOrigin::PartialMip { valid_mask: 0b0101, mip_depth: 1 },
            validated_seq: seq1,
            scope_gen: sg,
            frame: gpu.frame_counter + 1,
            hidden_layers_mask: 0,
        })
        .unwrap()
        .unwrap();
    let mut gpu_sat = BTreeSet::new();
    gpu.mark_gpu_mip_covered_ancestors(&mgr, sg, 0b11, 94, &[TileKey::new(94, 0, 0).unwrap()], &mut gpu_sat);
    assert!(!gpu_sat.contains(&partial_lkey), "PartialMip must never enter gpu_satisfied");

    let mut pin_uploads = Vec::new();
    let mut uploads_used = 0usize;
    let pag = mgr.patch_assets_gen();
    let _ = gpu.sync_overview_pins_with_uploads(&mut mgr, 0b11, 0, sg, pag, gpu.frame_counter + 1, false, &mut pin_uploads, &mut uploads_used).unwrap();
    assert!(gpu.atlas.peek_slot(partial_skey).is_none_or(|(_, m)| !m.pinned_overview), "PartialMip must never be pinned as an overview tile");

    // Clean up synthetic PartialMip and verify settle_view converges cleanly to CpuStatic.
    gpu.atlas.remove_slot(partial_skey);
    settle_view(&mut gpu, &mut mgr, &v_95, &stack);
    for lid in [0u8, 1u8] {
        let (_, meta) = gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: lid, tile: parent95, dynamic: false }).expect("settled parent95");
        assert!(
            meta.origin.is_direct_static(),
            "cold right-half parent must settle to direct static (CpuStatic/GpuStatic) on layer {lid}, got {:?}",
            meta.origin
        );
    }
    assert!(!gpu.stats.is_refining);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}
