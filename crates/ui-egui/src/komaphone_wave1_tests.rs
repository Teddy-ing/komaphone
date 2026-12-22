//! Wave 1 black-box acceptance tests and headless `wgpu` visual captures.
//! Always asserts chronological shared-paper parity, author-local undo without
//! cutout flashes, zoom-out multi-LOD fallback, and off-home sidebar thumbnails;
//! when `KOMAPHONE_WAVE1_EVIDENCE_DIR` is set, writes PNG renders into `<dir>/renders/`.
#![cfg(test)]
#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use photocraft_codecs::{ChannelLayout, EncodeOptions, Format, Image};
use photocraft_engine::Session;
use photocraft_engine::paint::{BrushSettings, presets};
use photocraft_engine::scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates,
    shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState, media::MediaFrame},
    world_protocol::CanvasSummary,
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::world_media::{WorldRenderer, render_view, rgba8};
use photocraft_engine::world_tiles::{RgbaFrame, ScopeKey, TileBudget, WorldTileManager};
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_room_client::world_worker::WorldAccess;

use crate::komaphone_world_gpu::{WorldGpu, tests::readback};
use crate::{PhotocraftApp, Tool};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn evidence_renders_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("KOMAPHONE_WAVE1_EVIDENCE_DIR").map(PathBuf::from)?;
    let renders = dir.join("renders");
    std::fs::create_dir_all(&renders).unwrap();
    Some(renders)
}

fn save_png(path: &Path, w: u32, h: u32, rgba: &[u8]) {
    let img = Image::from_u8(w, h, ChannelLayout::Rgba, rgba.to_vec()).unwrap();
    let encoded = photocraft_codecs::encode(&img, Format::Png, &EncodeOptions::default()).unwrap();
    std::fs::write(path, encoded).unwrap();
}

struct GridSheet {
    cols: u32,
    rows: u32,
    cell_w: u32,
    cell_h: u32,
    pad: u32,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl GridSheet {
    fn new(cols: u32, rows: u32, cell_w: u32, cell_h: u32, pad: u32) -> Self {
        let width = cols * cell_w + (cols + 1) * pad;
        let height = rows * cell_h + (rows + 1) * pad;
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        for px in rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[38, 41, 48, 255]);
        }
        Self { cols, rows, cell_w, cell_h, pad, width, height, rgba }
    }

    fn blit(&mut self, col: u32, row: u32, src: &[u8]) {
        assert!(col < self.cols && row < self.rows);
        assert_eq!(src.len(), (self.cell_w * self.cell_h * 4) as usize);
        let ox = self.pad + col * (self.cell_w + self.pad);
        let oy = self.pad + row * (self.cell_h + self.pad);
        for y in 0..self.cell_h {
            let s0 = (y * self.cell_w * 4) as usize;
            let s1 = s0 + (self.cell_w * 4) as usize;
            let d0 = (((oy + y) * self.width + ox) * 4) as usize;
            let d1 = d0 + (self.cell_w * 4) as usize;
            self.rgba[d0..d1].copy_from_slice(&src[s0..s1]);
        }
    }
}

fn preset_brush(name: &str) -> BrushSettings {
    presets::builtin().into_iter().find(|p| p.name == name).unwrap_or_else(|| panic!("missing preset {name}")).brush
}

#[derive(Clone, Copy)]
struct StrokeStyle {
    size: f32,
    color: [f32; 4],
    opacity: f32,
    erase: bool,
    hardness: f32,
}

fn make_stroke(canvas: CanvasId, id: u128, owner: OwnerId, depth: u8, pts: Vec<[f64; 2]>, style: StrokeStyle) -> Stroke {
    let mut brush = preset_brush(if style.hardness >= 0.8 { "Hard Round" } else { "Soft Round" });
    brush.size = style.size;
    brush.hardness = style.hardness;
    brush.opacity = style.opacity;
    brush.color = style.color;
    brush.erase = style.erase;
    brush.seed = 900 + id as u64;
    let sb = to_stroke_brush(&brush, 1.0, false).unwrap();
    Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey { depth, ..Default::default() },
        points: pts,
        width: f64::from(style.size),
        color: Srgba { rgba: [style.color[0], style.color[1], style.color[2], style.opacity] },
        erase: style.erase,
        brush: Some(Box::new(sb)),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    }
}

fn append_op(world: &mut WorldState, op_id: u128, author: OwnerId, device: DeviceId, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(device).unwrap();
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp { id: OpId::new(&hex(op_id)).unwrap(), canvas: world.canvas, author, device, sequence: seq, authority_epoch: 1, action },
        })
        .unwrap();
}

fn max_diff(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b.iter()).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
}

fn no_assets(_: &MediaFrame) -> photocraft_engine::Result<Vec<u8>> {
    panic!("Wave 1 fixture has no media")
}

fn settle_interactive(gpu: &mut WorldGpu, mgr: &mut WorldTileManager, view: &Viewport, density: f32) -> Vec<[u8; 4]> {
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        gpu.present_interactive(mgr, view, density, 0, &[], None, &mut resolve, false).unwrap();
        if !gpu.stats.is_refining && gpu.stats.pending_tiles == 0 && gpu.stats.fallback_tiles == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    assert!(
        !gpu.stats.is_refining && gpu.stats.pending_tiles == 0 && gpu.stats.fallback_tiles == 0,
        "GPU failed to settle within timeout (pending={}, fallback={})",
        gpu.stats.pending_tiles,
        gpu.stats.fallback_tiles
    );
    readback(gpu)
}

#[test]
fn wave1_chronological_shared_paper_and_low_opacity_overlap_1x_and_2x() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let health = photocraft_gpu::DeviceHealth::watch(&rs.device);
    let mut gpu = WorldGpu::new(&rs, health.clone()).unwrap();
    let renders_dir = evidence_renders_dir();

    let (w, h) = (256u32, 256u32);
    let canvas = CanvasId::new(&hex(0xA100)).unwrap();
    let owner_a = OwnerId::new(&hex(0xA201)).unwrap();
    let owner_b = OwnerId::new(&hex(0xA202)).unwrap();
    let owner_c = OwnerId::new(&hex(0xA203)).unwrap();
    let center = coordinates::point(&RegionKey::default(), [0.0, 0.0]).unwrap();
    let view = Viewport { camera: coordinates::target(canvas, center, 0, 1.0).unwrap(), width: w, height: h };

    // Test both `device_a < device_b < device_c` AND `device_a > device_b > device_c`.
    let configs = [
        ("asc", DeviceId::new(&hex(0x1001)).unwrap(), DeviceId::new(&hex(0x2002)).unwrap(), DeviceId::new(&hex(0x3003)).unwrap()),
        ("desc", DeviceId::new(&hex(0x9003)).unwrap(), DeviceId::new(&hex(0x5002)).unwrap(), DeviceId::new(&hex(0x1001)).unwrap()),
    ];

    for density in [1.0f32, 2.0f32] {
        let mut physical = view.clone();
        physical.width = (f32::from(w as u16) * density) as u32;
        physical.height = (f32::from(h as u16) * density) as u32;
        physical.camera.zoom = f64::from(density);

        let mut cpus = Vec::new();
        let mut gpus = Vec::new();
        for (label, dev_a, dev_b, dev_c) in &configs {
            let mut world = WorldState::new(canvas, owner_a, "Chronological Shared Paper".into()).unwrap();
            // A-ink (50% cobalt blue) -> B-ink (50% crimson) -> A-ink (50% emerald) -> C-eraser (65% soft) -> A-ink (75% amber)
            let s1 = make_stroke(
                canvas,
                1,
                owner_a,
                0,
                vec![[-100.0, 0.0], [100.0, 0.0]],
                StrokeStyle { size: 40.0, color: [0.12, 0.35, 0.92, 1.0], opacity: 0.50, erase: false, hardness: 0.85 },
            );
            let s2 = make_stroke(
                canvas,
                2,
                owner_b,
                0,
                vec![[0.0, -100.0], [0.0, 100.0]],
                StrokeStyle { size: 40.0, color: [0.90, 0.16, 0.22, 1.0], opacity: 0.50, erase: false, hardness: 0.85 },
            );
            let s3 = make_stroke(
                canvas,
                3,
                owner_a,
                0,
                vec![[-85.0, -85.0], [85.0, 85.0]],
                StrokeStyle { size: 32.0, color: [0.14, 0.72, 0.34, 1.0], opacity: 0.50, erase: false, hardness: 0.85 },
            );
            let s4 = make_stroke(
                canvas,
                4,
                owner_c,
                0,
                vec![[-60.0, 0.0], [60.0, 0.0]],
                StrokeStyle { size: 44.0, color: [0.0, 0.0, 0.0, 1.0], opacity: 0.65, erase: true, hardness: 0.25 },
            );
            let s5 = make_stroke(
                canvas,
                5,
                owner_a,
                0,
                vec![[0.0, -45.0], [0.0, 45.0]],
                StrokeStyle { size: 20.0, color: [0.95, 0.62, 0.08, 1.0], opacity: 0.75, erase: false, hardness: 0.85 },
            );

            append_op(&mut world, 11, owner_a, *dev_a, Edit::AddStroke { stroke: s1 });
            append_op(&mut world, 12, owner_b, *dev_b, Edit::AddStroke { stroke: s2 });
            append_op(&mut world, 13, owner_a, *dev_a, Edit::AddStroke { stroke: s3 });
            append_op(&mut world, 14, owner_c, *dev_c, Edit::AddStroke { stroke: s4 });
            append_op(&mut world, 15, owner_a, *dev_a, Edit::AddStroke { stroke: s5 });

            let cpu_img = render_view(&world, &physical, 0, &mut no_assets).unwrap();
            let cpu = rgba8(&cpu_img).unwrap();

            let mut renderer = WorldRenderer::new(&world).unwrap();
            gpu.render(&mut renderer, &view, density, 0, &mut |_| panic!("No media")).unwrap();
            let gpu_bytes: Vec<u8> = readback(&gpu).into_iter().flatten().collect();

            let d = max_diff(&cpu, &gpu_bytes);
            assert!(d <= 2, "{label} density={density}: CPU vs GPU max diff {d} > 2");

            // Check chronological semantics directly on GPU pixels:
            let side = physical.width as usize;
            let k = density as usize;
            let px_at = |x_off: isize, y_off: isize| -> [u8; 4] {
                let px = (128 + x_off) as usize * k;
                let py = (128 + y_off) as usize * k;
                let off = (py * side + px) * 4;
                [gpu_bytes[off], gpu_bytes[off + 1], gpu_bytes[off + 2], gpu_bytes[off + 3]]
            };
            // At (-45, 0): A's blue bar erased 65% by C's soft eraser (far from A5's x=0 amber stroke).
            let erased_blue = px_at(-45, 0);
            assert!(erased_blue[0] > 140 && erased_blue[2] > 210, "{label} d={density}: expected C-eraser over A-blue at (-45,0), got {erased_blue:?}");
            // At (0, 0): A5 (75% amber) painted AFTER C4 eraser, so amber sits cleanly ON TOP!
            let center_amber = px_at(0, 0);
            assert!(
                center_amber[0] > 200 && center_amber[1] > 120 && center_amber[2] < 120,
                "{label} d={density}: expected A5 amber over C4 eraser at center, got {center_amber:?}"
            );

            cpus.push(cpu);
            gpus.push(gpu_bytes);
        }

        // `device_a < device_b` and `device_a > device_b` MUST produce identical chronological compositing!
        assert_eq!(cpus[0], cpus[1], "CPU render differed between asc and desc DeviceId ordering at density={density}");
        assert!(max_diff(&gpus[0], &gpus[1]) <= 1, "GPU render differed between asc and desc DeviceId ordering at density={density}");

        if let Some(dir) = &renders_dir {
            if (density - 1.0).abs() < 0.01 {
                let mut sheet = GridSheet::new(4, 1, w, h, 4);
                sheet.blit(0, 0, &cpus[0]);
                sheet.blit(1, 0, &gpus[0]);
                sheet.blit(2, 0, &cpus[1]);
                sheet.blit(3, 0, &gpus[1]);
                save_png(&dir.join("01a-chronological-shared-paper-1x.png"), sheet.width, sheet.height, &sheet.rgba);
            } else {
                save_png(&dir.join("01b-chronological-shared-paper-2x.png"), physical.width, physical.height, &gpus[1]);
            }
        }
    }
    assert!(health.is_ok(), "{:?}", health.fault());
}

#[test]
fn wave1_shared_eraser_and_author_local_undo_restore_zero_cutout() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let health = photocraft_gpu::DeviceHealth::watch(&rs.device);
    let mut gpu = WorldGpu::new_with_budget(&rs, health.clone(), TileBudget::conservative()).unwrap();
    let renders_dir = evidence_renders_dir();

    let (w, h) = (256u32, 256u32);
    let canvas = CanvasId::new(&hex(0xB100)).unwrap();
    let owner_a = OwnerId::new(&hex(0xB201)).unwrap();
    let owner_b = OwnerId::new(&hex(0xB202)).unwrap();
    let owner_c = OwnerId::new(&hex(0xB203)).unwrap();
    let dev_a = DeviceId::new(&hex(0xB303)).unwrap(); // intentionally dev_a > dev_b > dev_c
    let dev_b = DeviceId::new(&hex(0xB302)).unwrap();
    let dev_c = DeviceId::new(&hex(0xB301)).unwrap();

    let mut world = WorldState::new(canvas, owner_a, "Shared Eraser Undo Restore".into()).unwrap();
    let s_a = make_stroke(
        canvas,
        1,
        owner_a,
        0,
        vec![[-110.0, 0.0], [110.0, 0.0]],
        StrokeStyle { size: 36.0, color: [0.92, 0.12, 0.14, 1.0], opacity: 1.0, erase: false, hardness: 0.90 },
    );
    let s_b = make_stroke(
        canvas,
        2,
        owner_b,
        0,
        vec![[0.0, -110.0], [0.0, 110.0]],
        StrokeStyle { size: 36.0, color: [0.10, 0.30, 0.92, 1.0], opacity: 1.0, erase: false, hardness: 0.90 },
    );
    let s_c_erase = make_stroke(
        canvas,
        3,
        owner_c,
        0,
        vec![[-45.0, 0.0], [45.0, 0.0]],
        StrokeStyle { size: 48.0, color: [0.0, 0.0, 0.0, 1.0], opacity: 1.0, erase: true, hardness: 0.95 },
    );
    let eraser_id = s_c_erase.id;

    append_op(&mut world, 21, owner_a, dev_a, Edit::AddStroke { stroke: s_a });
    append_op(&mut world, 22, owner_b, dev_b, Edit::AddStroke { stroke: s_b });
    append_op(&mut world, 23, owner_c, dev_c, Edit::AddStroke { stroke: s_c_erase });

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://wave1-undo.invalid", owner_a.as_str(), dev_a.as_str(), canvas, None), Arc::clone(renderer.index()));

    let center = coordinates::point(&RegionKey::default(), [0.0, 0.0]).unwrap();
    let view = Viewport { camera: coordinates::target(canvas, center, 0, 1.0).unwrap(), width: w, height: h };

    // 1. Settle pre-undo canvas with C's shared-paper eraser cutting through A and B.
    let pre_undo = settle_interactive(&mut gpu, &mut mgr, &view, 1.0);
    assert_eq!(pre_undo[128 * 256 + 128], [255, 255, 255, 255], "shared-paper eraser must erase A & B at center");
    assert!(pre_undo[128 * 256 + 40][0] > 200 && pre_undo[128 * 256 + 40][2] < 40, "A-red outside eraser must be visible");
    assert!(pre_undo[40 * 256 + 128][2] > 200 && pre_undo[40 * 256 + 128][0] < 40, "B-blue outside eraser must be visible");
    if let Some(dir) = &renders_dir {
        let flat: Vec<u8> = pre_undo.iter().copied().flatten().collect();
        save_png(&dir.join("02a-before-undo-eraser.png"), w, h, &flat);
    }

    // 2. Author C undoes their shared eraser via `SetStrokeVisible { visible: false }`.
    let undo_rev = world.revision + 1;
    let undo_seq = world.next_sequence(dev_c).unwrap();
    let undo_ev = AcceptedOp {
        revision: undo_rev,
        op: WorldOp {
            id: OpId::new(&hex(24)).unwrap(),
            canvas,
            author: owner_c,
            device: dev_c,
            sequence: undo_seq,
            authority_epoch: 1,
            action: Edit::SetStrokeVisible { stroke: eraser_id, visible: false },
        },
    };
    world.apply(&undo_ev).unwrap();
    let dirty = renderer.apply_accepted(&undo_ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &dirty);

    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let mut captured_immediate = false;
    let mut settled_undo = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        let frame = readback(&gpu);
        // Zero cutout flash check: A-red outside eraser `(40, 128)` and B-blue outside eraser `(128, 40)`
        // must NEVER flash white during the undo transition!
        let a_arm = frame[128 * 256 + 40];
        let b_arm = frame[40 * 256 + 128];
        assert!(a_arm[0] > 200 && a_arm[2] < 40, "undo cutout flash on A-red arm: {a_arm:?}");
        assert!(b_arm[2] > 200 && b_arm[0] < 40, "undo cutout flash on B-blue arm: {b_arm:?}");

        if !captured_immediate {
            captured_immediate = true;
            if let Some(dir) = &renders_dir {
                let flat: Vec<u8> = frame.iter().copied().flatten().collect();
                save_png(&dir.join("02b-immediate-post-undo-no-cutout.png"), w, h, &flat);
            }
        }
        if !gpu.stats.is_refining && gpu.stats.pending_tiles == 0 && gpu.stats.fallback_tiles == 0 {
            settled_undo = frame;
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    assert!(!settled_undo.is_empty(), "undo restore failed to settle");

    // 3. Verify center reveals B-blue on top of A-red, and side reveals A-red!
    let restored_center = settled_undo[128 * 256 + 128];
    let restored_red = settled_undo[128 * 256 + 90];
    assert!(restored_center[2] > 200 && restored_center[0] < 50, "undo must restore B-blue at center, got {restored_center:?}");
    assert!(restored_red[0] > 200 && restored_red[2] < 50, "undo must restore A-red at (90,128), got {restored_red:?}");

    let cpu_expected = rgba8(&render_view(&world, &view, 0, &mut no_assets).unwrap()).unwrap();
    let gpu_flat: Vec<u8> = settled_undo.into_iter().flatten().collect();
    assert!(max_diff(&cpu_expected, &gpu_flat) <= 2, "settled undo restore diverged from CPU oracle");

    if let Some(dir) = &renders_dir {
        save_png(&dir.join("02c-settled-after-undo-restore.png"), w, h, &gpu_flat);
    }
    assert!(health.is_ok(), "{:?}", health.fault());
}

#[test]
fn wave1_zoom_out_multilod_fallback_and_offhome_sidebar_thumbnail() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let renders_dir = evidence_renders_dir();

    // =========================================================================
    // Part A: Zoom-Out Multi-LOD Fallback (`lod - 1 ..= lod - 4` + `SummaryNode`) at 1x & 2x DPI
    // =========================================================================
    let canvas_zoom = CanvasId::new(&hex(0xC100)).unwrap();
    let owner_1 = OwnerId::new(&hex(0xC201)).unwrap();
    let owner_2 = OwnerId::new(&hex(0xC202)).unwrap();
    let dev_1 = DeviceId::new(&hex(0xC301)).unwrap();
    let dev_2 = DeviceId::new(&hex(0xC302)).unwrap();

    let mut zoom_world = WorldState::new(canvas_zoom, owner_1, "Multi-LOD Zoom Out".into()).unwrap();
    let deep_region = RegionKey { depth: 2, x: Default::default(), y: Default::default() };
    // Paint a dense multi-author colored patch centered at (512, 512) in depth 2 fitting inside `512x512`
    // `fine_view` (`[256..768]`) so all fine `lod - 3` tiles settle cleanly before zooming out 3 LODs.
    let s1 = make_stroke(
        canvas_zoom,
        1,
        owner_1,
        2,
        vec![[330.0, 512.0], [694.0, 512.0]],
        StrokeStyle { size: 260.0, color: [0.88, 0.16, 0.22, 1.0], opacity: 1.0, erase: false, hardness: 0.90 },
    );
    let s2 = make_stroke(
        canvas_zoom,
        2,
        owner_2,
        2,
        vec![[512.0, 330.0], [512.0, 694.0]],
        StrokeStyle { size: 180.0, color: [0.12, 0.42, 0.90, 1.0], opacity: 0.85, erase: false, hardness: 0.90 },
    );
    let s3 = make_stroke(
        canvas_zoom,
        3,
        owner_1,
        2,
        vec![[460.0, 460.0], [564.0, 564.0]],
        StrokeStyle { size: 90.0, color: [0.0, 0.0, 0.0, 1.0], opacity: 1.0, erase: true, hardness: 0.95 },
    );
    append_op(&mut zoom_world, 31, owner_1, dev_1, Edit::AddStroke { stroke: s1 });
    append_op(&mut zoom_world, 32, owner_2, dev_2, Edit::AddStroke { stroke: s2 });
    append_op(&mut zoom_world, 33, owner_1, dev_1, Edit::AddStroke { stroke: s3 });
    // Also add sub-pixel depth-4 artwork inside the same area so `SummaryNode` single-paper aggregation is active at coarse zoom-out!
    let s4_d4 = make_stroke(
        canvas_zoom,
        4,
        owner_2,
        4,
        vec![[0.0, 0.0], [2048.0, 2048.0]],
        StrokeStyle { size: 400.0, color: [0.10, 0.72, 0.35, 1.0], opacity: 1.0, erase: false, hardness: 0.90 },
    );
    append_op(&mut zoom_world, 34, owner_2, dev_2, Edit::AddStroke { stroke: s4_d4 });

    let center_d2 = coordinates::point(&deep_region, [512.0, 512.0]).unwrap();
    let fine_view = Viewport { camera: coordinates::target(canvas_zoom, center_d2, 2, 1.0).unwrap(), width: 512, height: 512 };
    let coarse_view = Viewport { camera: coordinates::target(canvas_zoom, center_d2, 2, 0.125).unwrap(), width: 256, height: 256 };

    for (density, tag) in [(1.0f32, "1x"), (2.0f32, "2x")] {
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);
        let mut gpu = WorldGpu::new_with_budget(&rs, health.clone(), TileBudget::conservative()).unwrap();
        let mut renderer = WorldRenderer::new(&zoom_world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        mgr.set_scope(ScopeKey::new(1, "https://wave1-zoom.invalid", owner_1.as_str(), dev_1.as_str(), canvas_zoom, None), Arc::clone(renderer.index()));

        let fine_lod = gpu.target_lod(&fine_view, density).unwrap();
        let coarse_lod = gpu.target_lod(&coarse_view, density).unwrap();
        assert_eq!(coarse_lod.saturating_sub(fine_lod), 3, "expected 3-LOD zoom-out step at {tag}");

        // 1. Settle fine tiles in GPU atlas.
        let _ = settle_interactive(&mut gpu, &mut mgr, &fine_view, density);

        // 2. Immediately zoom out 3 LODs (`lod - 3` children resident) and capture Frame 1!
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
        gpu.present_interactive(&mut mgr, &coarse_view, density, 0, &[], None, &mut resolve, false).unwrap();
        assert!(gpu.stats.fallback_tiles > 0, "{tag}: expected multi-LOD child fallback on Frame 1");
        let frame1 = readback(&gpu);
        let side = (256.0 * density) as usize;
        let k = density as usize;

        // Verify continuous fallback artwork without checkerboard seams or white cutouts around the colored bars.
        // At `dx in -30..=-18, dy in -12..=-4` (`x in 272..368, y in 416..480` in depth-2), we are solidly inside `s1` red
        // (`x: 200..824, y: 382..642`) and completely outside `s2` blue (`x: 422..602`) and `s3` eraser (`x: 415..609, y: 415..609` -> wait `x <= 368` is outside!).
        let mut red_band_whites = 0usize;
        for dy in -12isize..=-4 {
            for dx in -30isize..=-18 {
                let p = frame1[((128 + dy) as usize * k) * side + ((128 + dx) as usize * k)];
                if p[0] > 240 && p[1] > 240 && p[2] > 240 {
                    red_band_whites += 1;
                }
            }
        }
        assert_eq!(red_band_whites, 0, "{tag}: Frame 1 zoom-out fallback had white cutout/seam in red band");

        if let Some(dir) = &renders_dir {
            let flat: Vec<u8> = frame1.into_iter().flatten().collect();
            save_png(&dir.join(format!("03a-zoom-out-multilod-frame1-{tag}.png")), side as u32, side as u32, &flat);
        }

        // 3. Settle coarse `SummaryNode` / target LOD tiles and verify blocking GPU & CPU oracle parity!
        let settled = settle_interactive(&mut gpu, &mut mgr, &coarse_view, density);
        let settled_flat: Vec<u8> = settled.into_iter().flatten().collect();

        let mut gpu_ref = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
        gpu_ref.render_available(&mut renderer, &coarse_view, density, 0, &mut |_| Ok(None), &[]).unwrap();
        let expected_gpu: Vec<u8> = readback(&gpu_ref).into_iter().flatten().collect();
        let d_gpu = max_diff(&settled_flat, &expected_gpu);
        let mean_gpu: f64 =
            expected_gpu.iter().zip(settled_flat.iter()).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / (expected_gpu.len().max(1) as f64 * 255.0);
        if gpu.stats.mip_syntheses_total > 0 {
            // Under TRL-09-A, authoritative `CompleteMip` (`2×2` premul GPU box filter of finer
            // tiles) satisfies dyadic coarse tiles without a CPU re-bake; 1px antialiased stroke
            // edges can differ modestly from fresh coarse rasterization while mean drift stays tiny.
            assert!(
                mean_gpu < 0.002 && d_gpu <= 16,
                "{tag}: settled CompleteMip GPU diverged from blocking GPU oracle (mips={}, max={d_gpu}/255, mean={mean_gpu:.5})",
                gpu.stats.mip_syntheses_total
            );
        } else {
            assert!(d_gpu <= 1, "{tag}: settled zoom-out GPU diverged from blocking GPU oracle by {d_gpu}/255");
        }

        let mut phys_coarse = coarse_view.clone();
        phys_coarse.width = side as u32;
        phys_coarse.height = side as u32;
        phys_coarse.camera.zoom *= f64::from(density);
        let cpu_coarse = rgba8(&render_view(&zoom_world, &phys_coarse, 0, &mut no_assets).unwrap()).unwrap();
        let mean_cpu: f64 =
            cpu_coarse.iter().zip(settled_flat.iter()).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / (cpu_coarse.len().max(1) as f64 * 255.0);
        assert!(mean_cpu < 0.008, "{tag}: settled zoom-out GPU vs CPU mean drift {mean_cpu:.5} >= 0.008");
        if let Some(dir) = &renders_dir {
            save_png(&dir.join(format!("03b-zoom-out-multilod-settled-{tag}.png")), side as u32, side as u32, &settled_flat);
        }
        assert!(health.is_ok(), "{:?}", health.fault());
    }

    // =========================================================================
    // Part B: Non-Blank Active-Canvas Sidebar Thumbnail for Off-`(0,0) 640x400` Art
    // =========================================================================
    #[derive(Default)]
    struct Credentials(Mutex<BTreeMap<(String, String), String>>);
    impl photocraft_room_client::CredentialStore for Credentials {
        fn get(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<Option<String>> {
            Ok(self.0.lock().unwrap().get(&(namespace.into(), key.into())).cloned())
        }
        fn set(&self, namespace: &str, key: &str, secret: &str) -> photocraft_room_client::Result<()> {
            self.0.lock().unwrap().insert((namespace.into(), key.into()), secret.into());
            Ok(())
        }
        fn remove(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<()> {
            self.0.lock().unwrap().remove(&(namespace.into(), key.into()));
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mut room = photocraft_room_client::Outbox::open(tmp.path().join("room.sqlite"), Box::<Credentials>::default()).unwrap();
    room.configure("https://wave1-thumb.invalid", "Wave1 Sidebar Thumbnail").unwrap();
    let pair = room.next().unwrap().unwrap();
    room.acknowledge(&pair, &photocraft_engine::party::protocol::RpcResponse::Paired { participant: room.status().profile.unwrap() }).unwrap();
    let access = WorldAccess::from_room(&room).unwrap().unwrap();
    let thumb_owner = access.scope().profile;
    let thumb_dev = access.scope().device;
    let thumb_canvas = CanvasId::new(&hex(0xD100)).unwrap();

    let mut thumb_world = WorldState::new(thumb_canvas, thumb_owner, "Off-Home Art".into()).unwrap();
    // Draw ONLY far away from `(0,0) 640x400`: bright magenta + teal strokes around `(5200, 5200)`.
    let far_1 = make_stroke(
        thumb_canvas,
        1,
        thumb_owner,
        0,
        vec![[5050.0, 5200.0], [5350.0, 5200.0]],
        StrokeStyle { size: 80.0, color: [0.92, 0.14, 0.56, 1.0], opacity: 1.0, erase: false, hardness: 0.90 },
    );
    let far_2 = make_stroke(
        thumb_canvas,
        2,
        thumb_owner,
        0,
        vec![[5200.0, 5050.0], [5200.0, 5350.0]],
        StrokeStyle { size: 80.0, color: [0.08, 0.72, 0.68, 1.0], opacity: 1.0, erase: false, hardness: 0.90 },
    );
    append_op(&mut thumb_world, 41, thumb_owner, thumb_dev, Edit::AddStroke { stroke: far_1 });
    append_op(&mut thumb_world, 42, thumb_owner, thumb_dev, Edit::AddStroke { stroke: far_2 });

    let summary = CanvasSummary {
        canvas: thumb_canvas,
        owner: thumb_owner,
        name: thumb_world.name.clone(),
        initial_name: thumb_world.name.clone(),
        revision: thumb_world.revision,
        epoch: 1,
        updated_ms: 0,
        import_origin: None,
    };
    let thumb_world_arc = Arc::new(thumb_world);
    let thumb_cam = coordinates::target(thumb_canvas, coordinates::point(&RegionKey::default(), [5200.0, 5200.0]).unwrap(), 0, 1.0).unwrap();
    let thumb_cache_dir = tmp.path().join("thumbs");
    let assets_dir = tmp.path().join("assets");

    let mut harness = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1280.0, 720.0))
        .with_pixels_per_point(1.0)
        .with_max_steps(32)
        .wgpu()
        .wgpu_setup(eframe::egui_wgpu::WgpuSetup::without_display_handle())
        .build_eframe(move |cc| {
            PhotocraftApp::setup_context(&cc.egui_ctx, crate::theme::ThemeKind::Studio);
            let mut session = Session::new();
            session.enable_world_assets(assets_dir.clone()).unwrap();
            session.enable_world_thumbnails(thumb_cache_dir.clone(), None).unwrap();
            session.thumbnail_access(Some(&access));
            session.worlds.account = Some(Account { endpoint: "https://wave1-thumb.invalid".into(), profile: thumb_owner, device: thumb_dev });
            session.worlds.items = vec![summary.clone()];
            session.thumbnail_catalog_changed();
            session.worlds.active = Some(Canvas {
                info: summary,
                canonical: Arc::clone(&thumb_world_arc),
                display: Arc::clone(&thumb_world_arc),
                pending: 0,
                viewer: Viewer { camera: thumb_cam, bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
                notice: None,
            });
            let mut app = PhotocraftApp::new(session, crate::Services::default());
            app.ui.komaphone.enabled = true;
            app.ui.world.open = true;
            app.ui.world.sidebar_collapsed = false;
            app.ui.tool = Tool::Brush;
            if let Some(state) = cc.wgpu_render_state.as_ref() {
                app.set_wgpu(state.clone());
            }
            app
        });

    let mut thumb_ready = false;
    for _ in 0..80 {
        harness.run_steps(2);
        let has_thumb = harness.state_mut().session.world_thumbnail(thumb_canvas).unwrap().is_some();
        let canvas_ready = harness.state().world_render.rendered_revision.is_some();
        if has_thumb && canvas_ready {
            thumb_ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(thumb_ready, "off-home active-canvas thumbnail and main view must finish rendering");
    // In Option B, canvas preview cards (`world.thumbnail.<id>`) live inside the Canvas Gallery modal.
    harness.state_mut().ui.world.canvas_gallery_open = true;
    harness.run_steps(4);

    let thumb_id = format!("world.thumbnail.{}", thumb_canvas.as_str());
    let thumb_rect = crate::komaphone_workspace::control_rect(&harness.ctx, &thumb_id).expect("sidebar thumbnail rect missing");
    let shot = harness.render().unwrap();
    let x0 = (thumb_rect.min.x.max(0.0).ceil() as u32 + 2).min(shot.width().saturating_sub(1));
    let y0 = (thumb_rect.min.y.max(0.0).ceil() as u32 + 2).min(shot.height().saturating_sub(1));
    let x1 = (thumb_rect.max.x.floor() as u32).saturating_sub(2).min(shot.width());
    let y1 = (thumb_rect.max.y.floor() as u32).saturating_sub(2).min(shot.height());
    assert!(x1 > x0 && y1 > y0, "invalid sidebar thumbnail rect {thumb_rect:?}");

    let mut colored_pixels = 0usize;
    let mut white_pixels = 0usize;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = shot.get_pixel(x, y);
            if p[0] > 245 && p[1] > 245 && p[2] > 245 {
                white_pixels += 1;
            }
            if p[0].abs_diff(p[1]) > 40 || p[1].abs_diff(p[2]) > 40 || p[0].abs_diff(p[2]) > 40 {
                colored_pixels += 1;
            }
        }
    }
    assert!(white_pixels > 0, "expected white paper background in sidebar thumbnail");
    assert!(colored_pixels > 40, "off-home active-canvas sidebar thumbnail was blank (colored_pixels={colored_pixels})");

    if let Some(dir) = &renders_dir {
        shot.save(dir.join("04-sidebar-offhome-thumbnail-1280x720.png")).unwrap();
    }
}
