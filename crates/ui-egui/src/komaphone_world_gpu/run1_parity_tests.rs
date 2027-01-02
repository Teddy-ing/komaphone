//! Run 1 (`TRL-07`) CPU-vs-GPU pixel-exact parity suite:
//! - All 16 W3C `LayerBlendMode`s across `opacity ∈ {0.0, 0.35, 0.75, 1.0}` on both desktop
//!   (`Rgba16Float` when supported) and conservative (`Rgba8Unorm`) accumulators, plus optional
//!   env-gated contact sheet (`01-run1-16blend-oracle-vs-gpu-diff.png`).
//! - Full 8-layer stack across 4-tile `(0,0)` seam with live metadata mutations (hide/unhide,
//!   opacity scrub, blend-mode cycle, `ReorderLayers`) verifying `0` CPU bakes and `0` uploads.
//! - Live previews & Alpha Lock z-order parity (`LiveTileBrush` Normal/Multiply/Behind/Erase,
//!   `LiveBlendInput`, committed `PatchKind::Fill` Frame-0 handoff, `LayerOverlayInput` with
//!   hardware `SOURCE_ATOP_BLENDING` vs unlocked, and simultaneous remote peer preview).
//! - Author-local Undo/Redo and strict per-layer isolation (`layer_edit_seq` + `0` bakes on
//!   untouched layers).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use photocraft_engine::{
    paint::{BrushSettings, presets},
    scene::{
        CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport,
        brush::BrushBlendMode,
        coordinates,
        shared::{
            AcceptedOp, DeviceId, Edit, LAYER_COUNT, LayerBlendMode, MediaId, MediaPlacement, OpId, PatchAssetRole, PatchId, SharedStroke, SourceId, WorldOp,
            WorldState,
            media::{AssetHash, Credit, MediaFrame, MediaSource, Provenance},
        },
        spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, WorldRect, select_target_lod, visible_tiles},
    },
    world_brush::{LiveTileBrush, to_stroke_brush},
    world_flood_fill::build_fill_patch,
    world_media::{WorldImage, WorldRenderer, encode_png, media_asset_hash},
    world_tiles::{
        LayerTileComposeParams, LayerTileKey, LiveBlendPreview, RgbaFrame, ScopeKey, TileBudget, TileComposeParams, WorldSceneIndex, WorldTileManager,
        compose_world_layer_tile, compose_world_tile, flatten_layer_tiles_cpu,
    },
};

use super::compositor_shader::{LayerOverlayInput, LayerStackSpec};
use super::geometry::{CpuLayerQuad, CpuPresentParams, CpuTilePresenter};
use super::tests::readback;
use super::{InteractivePresentParams, LiveBlendInput, WorldGpu};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(0xA000 + n)).unwrap()
}

fn device(n: u128) -> DeviceId {
    DeviceId::new(&hex(0xB000 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(0xC000 + n)).unwrap()
}

fn apply_op(world: &mut WorldState, author_idx: u128, action: Edit) -> AcceptedOp {
    let rev = world.revision + 1;
    let dev = device(author_idx);
    let seq = world.next_sequence(dev).unwrap();
    let event = AcceptedOp {
        revision: rev,
        op: WorldOp {
            id: OpId::new(&hex(0xD000_0000 + u128::from(rev))).unwrap(),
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

fn update_layer(world: &mut WorldState, author_idx: u128, layer: u8, name: &str, opacity: f32, blend_mode: LayerBlendMode, lock_alpha: bool) -> AcceptedOp {
    let exp = world.layers_revision;
    apply_op(world, author_idx, Edit::UpdateLayer { layer, name: name.into(), opacity, locked: false, blend_mode, lock_alpha, expected_revision: exp })
}

fn make_hard_stroke(c: CanvasId, id: u128, author_idx: u128, layer: u8, pts: Vec<[f64; 2]>, width: f64, color: [f32; 4], preserve_alpha: bool) -> Stroke {
    Stroke {
        id: StrokeId::new(&hex(0xE000_0000 + id)).unwrap(),
        canvas: c,
        owner: owner(author_idx),
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width,
        color: Srgba { rgba: color },
        erase: false,
        preserve_alpha,
        brush: None,
        samples: None,
        layer,
    }
}

fn make_brush_stroke(
    c: CanvasId,
    id: u128,
    author_idx: u128,
    layer: u8,
    preset_name: &str,
    pts: Vec<[f64; 2]>,
    size: f32,
    color: [f32; 4],
    blend: BrushBlendMode,
    behind: bool,
    erase: bool,
    preserve_alpha: bool,
) -> Stroke {
    let mut brush: BrushSettings =
        presets::builtin().into_iter().find(|p| p.name == preset_name).unwrap_or_else(|| panic!("missing preset {preset_name}")).brush;
    brush.size = size;
    brush.color = color;
    brush.opacity = color[3];
    brush.erase = erase;
    brush.seed = (id as u64).max(1);
    let mut sb = to_stroke_brush(&brush, 1.0, false).unwrap();
    sb.mode = blend;
    sb.behind = behind;
    Stroke {
        id: StrokeId::new(&hex(0xE100_0000 + id)).unwrap(),
        canvas: c,
        owner: owner(author_idx),
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width: f64::from(size),
        color: Srgba { rgba: color },
        erase,
        preserve_alpha,
        brush: Some(Box::new(sb)),
        samples: None,
        layer,
    }
}

#[derive(Clone, Default)]
struct MediaBank {
    frames: BTreeMap<AssetHash, Arc<RgbaFrame>>,
    pngs: BTreeMap<AssetHash, Vec<u8>>,
}

impl MediaBank {
    fn register_in(&self, mgr: &mut WorldTileManager) {
        for (h, f) in &self.frames {
            mgr.register_media_frame(*h, Arc::clone(f));
        }
    }

    fn make_frame(&mut self, width: u32, height: u32, rgba: Vec<u8>) -> MediaFrame {
        let img = WorldImage {
            width,
            height,
            pixels: rgba.chunks_exact(4).map(|p| [p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0, p[3] as f32 / 255.0]).collect(),
        };
        let png = encode_png(&img).unwrap();
        let hash = media_asset_hash(&png).unwrap();
        let byte_len = png.len() as u64;
        self.frames.insert(hash, Arc::new(RgbaFrame { width, height, rgba }));
        self.pngs.insert(hash, png);
        MediaFrame { hash, byte_len, width, height, duration_ms: 1000 }
    }
}

fn place_media(world: &mut WorldState, author_idx: u128, id: u128, layer: u8, offset: [f64; 2], width: f64, height: f64, frame: MediaFrame) -> AcceptedOp {
    let media = MediaPlacement {
        id: MediaId::new(&hex(0xF000_0000 + id)).unwrap(),
        canvas: world.canvas,
        owner: owner(author_idx),
        anchor: RegionKey::default(),
        offset,
        width,
        height,
        looping: false,
        layer,
        preserve_alpha: false,
        frames: vec![frame.clone()],
        provenance: Provenance {
            source: MediaSource::Gallery { entry: SourceId::new(&hex(0xF100_0000 + id)).unwrap(), room: None, game: None, chain: 0, frame: None },
            source_revision: 1,
            artifact_hash: frame.hash,
            authors: vec![Credit { profile: owner(author_idx), label: "Run1".into() }],
        },
    };
    apply_op(world, author_idx, Edit::PlaceMedia { media: Box::new(media) })
}

struct ParitySummary {
    max_delta: u8,
    p99_delta: u8,
    over_1: usize,
    over_2: usize,
}

fn compare_rgba(got: &[[u8; 4]], expected: &[[u8; 4]]) -> ParitySummary {
    assert_eq!(got.len(), expected.len(), "pixel count mismatch");
    let mut deltas = Vec::with_capacity(got.len());
    let mut max_d = 0u8;
    let mut over_1 = 0usize;
    let mut over_2 = 0usize;
    for (g, e) in got.iter().zip(expected.iter()) {
        let d = g[0].abs_diff(e[0]).max(g[1].abs_diff(e[1])).max(g[2].abs_diff(e[2])).max(g[3].abs_diff(e[3]));
        max_d = max_d.max(d);
        if d > 1 {
            over_1 += 1;
        }
        if d > 2 {
            over_2 += 1;
        }
        deltas.push(d);
    }
    deltas.sort_unstable();
    let p99 = if deltas.is_empty() { 0 } else { deltas[((deltas.len() - 1) as f64 * 0.99).round() as usize] };
    ParitySummary { max_delta: max_d, p99_delta: p99, over_1, over_2 }
}

fn world_image_to_rgba(img: &WorldImage) -> Vec<[u8; 4]> {
    img.pixels
        .iter()
        .map(|p| {
            [
                (p[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (p[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (p[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                (p[3].clamp(0.0, 1.0) * 255.0).round() as u8,
            ]
        })
        .collect()
}

fn settle_interactive(
    gpu: &mut WorldGpu,
    mgr: &mut WorldTileManager,
    view: &Viewport,
    stack: &LayerStackSpec,
    active_layer: u8,
    previews: &[SharedStroke],
    live_tile_brush: Option<&mut LiveTileBrush>,
    live_blend: Option<LiveBlendInput<'_>>,
    overlay: Option<LayerOverlayInput<'_>>,
    media: &MediaBank,
) {
    let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
    let mut live_brush = live_tile_brush;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        gpu.present_interactive_layers(
            mgr,
            InteractivePresentParams {
                view,
                density: 1.0,
                elapsed_ms: 0,
                stack,
                active_layer,
                previews,
                live_tile_brush: live_brush.as_deref_mut(),
                live_blend,
                overlay,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
        if !gpu.stats.is_refining && gpu.stats.anim_pending_tiles == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "interactive settle timed out (pending={}, anim_pending={})", gpu.stats.pending_tiles, gpu.stats.anim_pending_tiles);
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Stitch `compose_world_tile` (or `flatten_layer_tiles_cpu`) for an exact `1:1` depth-0 viewport
/// centered at `[0, 0]` (`width = 256` or `512`, `height = 256` or `512`, `zoom = 1.0`) so tile
/// coordinates align pixel-for-pixel with the GPU surface without resampling.
fn compose_tiles_oracle(
    index: &WorldSceneIndex,
    view: &Viewport,
    stack: &LayerStackSpec,
    previews: &[SharedStroke],
    live_brush: Option<&mut LiveTileBrush>,
    live_blend: Option<LiveBlendPreview<'_>>,
    media: &MediaBank,
    patch_blobs: &BTreeMap<(AssetHash, u8), (u32, u32, Vec<u8>)>,
    use_flatten_cpu: bool,
) -> Vec<[u8; 4]> {
    let w = view.width as usize;
    let h = view.height as usize;
    assert_eq!(w % 2, 0);
    assert_eq!(h % 2, 0);
    let lod = select_target_lod(view, 1.0, 144, None).unwrap();
    let vis = visible_tiles(view, lod, 144).unwrap();
    let mut out = vec![[255u8, 255, 255, 255]; w * h];
    let half_w = (w as i128) / 2;
    let half_h = (h as i128) / 2;
    let unit = coordinates::local_unit(0).unwrap();
    let side = TILE_PHYSICAL as usize;
    let apron = TILE_APRON as usize;
    let logical = TILE_LOGICAL as usize;

    let patch_resolver = |hash: AssetHash, role: PatchAssetRole| -> photocraft_engine::Result<Option<photocraft_engine::world_tiles::DecodedPatchAsset>> {
        let key_role = match role {
            PatchAssetRole::Rgba8 => 0u8,
            PatchAssetRole::Gray8 => 1u8,
        };
        let Some((pw, ph, bytes)) = patch_blobs.get(&(hash, key_role)) else {
            return Ok(None);
        };
        match role {
            PatchAssetRole::Rgba8 => {
                let frame = photocraft_engine::world_tiles::decode_patch_rgba8_png(bytes, *pw, *ph)?;
                Ok(Some(photocraft_engine::world_tiles::DecodedPatchAsset::Rgba(Arc::new(frame))))
            }
            PatchAssetRole::Gray8 => {
                let gray = photocraft_engine::world_tiles::decode_patch_gray8_png(bytes, *pw, *ph)?;
                Ok(Some(photocraft_engine::world_tiles::DecodedPatchAsset::Gray(Arc::new(gray))))
            }
        }
    };

    let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
    let mut lb_opt = live_brush;

    for &tile in &vis {
        let lb_arg = lb_opt.as_deref_mut().and_then(|lb| {
            lb.ensure_lod(tile.lod);
            let sid = lb.stroke_id();
            lb.raster_for_tile(tile).ok().flatten().map(|(_, r)| (sid, r))
        });
        let tile_rgba: Vec<u8> = if use_flatten_cpu {
            let mut owned: Vec<(LayerBlendMode, f32, Vec<u8>)> = Vec::new();
            for (layer_id, spec) in stack.visible_layers_bottom_to_top() {
                let lkey = LayerTileKey::new(tile, layer_id);
                let res = compose_world_layer_tile(
                    &LayerTileComposeParams {
                        index,
                        key: lkey,
                        scope_gen: 1,
                        validated_seq: 1,
                        elapsed_ms: 0,
                        previews,
                        live_brush: lb_arg,
                        live_blend,
                        patch_assets: Some(&patch_resolver),
                        allow_parallel_brush: false,
                        cancel: None,
                    },
                    &mut resolve,
                )
                .unwrap();
                if let Some(buf) = res.rgba8 {
                    owned.push((spec.blend_mode, spec.clamped_opacity(), buf));
                }
            }
            let refs: Vec<(LayerBlendMode, f32, &[u8])> = owned.iter().map(|(m, op, b)| (*m, *op, b.as_slice())).collect();
            flatten_layer_tiles_cpu(tile, &refs, true)
        } else {
            let composed = compose_world_tile(
                &TileComposeParams {
                    index,
                    tile,
                    scope_gen: 1,
                    validated_seq: 1,
                    elapsed_ms: 0,
                    hidden_layers: stack.hidden_mask(),
                    previews,
                    live_brush: lb_arg,
                    live_blend,
                    patch_assets: Some(&patch_resolver),
                    allow_parallel_brush: false,
                    cancel: None,
                },
                &mut resolve,
            )
            .unwrap();
            composed.rgba8
        };

        let lrect = tile.logical_rect();
        let ox = lrect.min_x / unit + half_w;
        let oy = lrect.min_y / unit + half_h;
        for ly in 0..logical {
            let sy = oy + ly as i128;
            if sy < 0 || sy >= h as i128 {
                continue;
            }
            for lx in 0..logical {
                let sx = ox + lx as i128;
                if sx < 0 || sx >= w as i128 {
                    continue;
                }
                let src_off = ((ly + apron) * side + (lx + apron)) * 4;
                out[sy as usize * w + sx as usize] = [tile_rgba[src_off], tile_rgba[src_off + 1], tile_rgba[src_off + 2], tile_rgba[src_off + 3]];
            }
        }
    }
    out
}

fn build_blend_mode_cell_world(c: CanvasId, mode: LayerBlendMode, opacity: f32) -> (WorldState, MediaBank) {
    let mut world = WorldState::new(c, owner(1), format!("Blend {mode:?}")).unwrap();
    let mut media = MediaBank::default();

    // Rich 96×96 multi-tone backdrop on L0 covering: pure white paper corners (outside 96×96),
    // pure black, deep crimson, vivid cyan, warm gold, 0.25 mid-dark (SoftLight cusp), 0.5 grey,
    // near-0 / near-1 ColorBurn/ColorDodge edge values, and low-alpha premul strips.
    let bw = 96u32;
    let bh = 96u32;
    let mut bg = Vec::with_capacity((bw * bh * 4) as usize);
    for y in 0..bh {
        for x in 0..bw {
            let band = y / 16;
            let t = (x as f32) / ((bw - 1) as f32);
            let px: [u8; 4] = match band {
                0 => {
                    // Near-0 to near-1 luminance ramp (exercises ColorBurn/ColorDodge/SoftLight 0.25 cusp).
                    let v = (t * 255.0).round() as u8;
                    [v, v, v, 255]
                }
                1 => {
                    // Crimson -> warm gold saturated gradient (HSL Hue/Sat/Color/Lum gamut edges).
                    let r = 235;
                    let g = (25.0 + t * 195.0).round() as u8;
                    let b = (30.0 + (1.0 - t) * 55.0).round() as u8;
                    [r, g, b, 255]
                }
                2 => {
                    // Deep teal -> bright cyan.
                    let r = (10.0 + t * 50.0).round() as u8;
                    let g = (75.0 + t * 175.0).round() as u8;
                    let b = (110.0 + t * 140.0).round() as u8;
                    [r, g, b, 255]
                }
                3 => {
                    // Explicit 0.25 (~64), 0.50 (~128), 0.0 (black), 1.0 (white) edge blocks.
                    match x / 24 {
                        0 => [0, 0, 0, 255],
                        1 => [64, 64, 64, 255],
                        2 => [128, 128, 128, 255],
                        _ => [254, 254, 254, 255],
                    }
                }
                4 => {
                    // Semi-transparent magenta/indigo alpha ramp (low-alpha premul edge test).
                    let a = (16.0 + t * 224.0).round() as u8;
                    [200, 45, 220, a]
                }
                _ => {
                    // Pure saturated RGB primaries + neutral grey.
                    match x / 24 {
                        0 => [255, 0, 0, 255],
                        1 => [0, 255, 0, 255],
                        2 => [0, 0, 255, 255],
                        _ => [180, 180, 180, 200],
                    }
                }
            };
            bg.extend_from_slice(&px);
        }
    }
    let frame = media.make_frame(bw, bh, bg);
    place_media(&mut world, 1, 1, 0, [-48.0, -48.0], 96.0, 96.0, frame);

    // Layer 1 strokes crossing all backdrop bands + overflowing slightly into white paper margin
    // (leaving outer 8px border purely untouched white paper `[255, 255, 255, 255]`).
    update_layer(&mut world, 1, 1, &format!("{mode:?}"), opacity, mode, false);
    // Opaque vivid diagonal stroke (use Hard Round brush so WorldRenderer and tile engine share identical rasterizer!)
    let s1 = make_brush_stroke(
        c,
        10,
        1,
        1,
        "Hard Round",
        vec![[-38.0, -34.0], [38.0, 34.0]],
        20.0,
        [0.95, 0.32, 0.14, 1.0],
        BrushBlendMode::Normal,
        false,
        false,
        false,
    );
    // Semi-transparent cool cyan cross-stroke
    let s2 = make_brush_stroke(
        c,
        11,
        1,
        1,
        "Hard Round",
        vec![[-38.0, 34.0], [38.0, -34.0]],
        22.0,
        [0.12, 0.78, 0.94, 0.62],
        BrushBlendMode::Normal,
        false,
        false,
        false,
    );
    // Low-alpha gold vertical bar
    let s3 = make_brush_stroke(
        c,
        12,
        1,
        1,
        "Hard Round",
        vec![[0.0, -40.0], [0.0, 40.0]],
        16.0,
        [0.96, 0.84, 0.18, 0.28],
        BrushBlendMode::Normal,
        false,
        false,
        false,
    );
    // Soft brush dab exercising anti-aliased premul alpha ramp
    let s4 = make_brush_stroke(
        c,
        13,
        1,
        1,
        "Soft Round",
        vec![[-26.0, 0.0], [26.0, 0.0]],
        26.0,
        [0.58, 0.18, 0.88, 0.72],
        BrushBlendMode::Normal,
        false,
        false,
        false,
    );
    for s in [s1, s2, s3, s4] {
        apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
    }
    (world, media)
}

#[test]
fn all_16_blend_modes_exact_grid() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let screenshot_dir = std::env::var("KOMAPHONE_RUN1_SCREENSHOT_DIR").ok().map(PathBuf::from);

    let cell = 128u32;
    let grid_side = cell * 4;
    let mut sheet_cpu = vec![[255u8, 255, 255, 255]; (grid_side * grid_side) as usize];
    let mut sheet_gpu = vec![[255u8, 255, 255, 255]; (grid_side * grid_side) as usize];
    let mut sheet_diff = vec![[0u8, 0, 0, 255]; (grid_side * grid_side) as usize];

    let mut worst_vs_flatten = 0u8;
    let mut worst_vs_oracle = 0u8;
    let mut worst_vs_renderer = 0u8;

    for conservative in [false, true] {
        let budget = if conservative { TileBudget::conservative() } else { TileBudget::desktop() };
        let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), budget).unwrap();

        for (mode_idx, &mode) in LayerBlendMode::ALL.iter().enumerate() {
            let cid = canvas(100 + mode_idx as u128 + if conservative { 50 } else { 0 });
            let (mut world, media) = build_blend_mode_cell_world(cid, mode, 0.75);
            let view = Viewport { camera: coordinates::home(cid), width: cell, height: cell };
            let mut mgr = WorldTileManager::new(budget, None);
            let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
            mgr.set_scope(ScopeKey::new(1, "https://run1-parity.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
            media.register_in(&mut mgr);

            for &opacity in &[0.0_f32, 0.35, 0.75, 1.0] {
                let stack = LayerStackSpec::from_world(&world, 0, Some((1, opacity)), None);
                settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
                let gpu_px = readback(&gpu);

                // 1. Empty white paper corners MUST remain exact [255, 255, 255, 255] (0 LSB).
                for &(px, py) in &[(2usize, 2usize), (125, 2), (2, 125), (125, 125)] {
                    assert_eq!(
                        gpu_px[py * cell as usize + px],
                        [255, 255, 255, 255],
                        "empty white paper drifted for mode={mode:?} opacity={opacity} conservative={conservative} at ({px},{py})"
                    );
                }

                // 2. Compare GPU vs flatten_layer_tiles_cpu:
                //    - CPU-baked inputs: <= 1 LSB max.
                //    - GPU-baked inputs (TRL-09-B): <= 1 LSB brush + <= 1 LSB compositor -> <= 2 LSB max, p99 <= 1, over1 <= 2.
                let empty_patches = BTreeMap::new();
                let flat_px = compose_tiles_oracle(&idx, &view, &stack, &[], None, None, &media, &empty_patches, true);
                let s_flat = compare_rgba(&gpu_px, &flat_px);
                worst_vs_flatten = worst_vs_flatten.max(s_flat.max_delta);
                let flat_allow_max = if gpu.gpu_brush_active() { 2 } else { 1 };
                assert!(
                    s_flat.max_delta <= flat_allow_max && s_flat.p99_delta <= 1 && s_flat.over_1 <= 2,
                    "GPU vs flatten_layer_tiles_cpu exceeded budget for mode={mode:?} opacity={opacity} conservative={conservative}: max={} (allow {flat_allow_max}) p99={} over1={}",
                    s_flat.max_delta,
                    s_flat.p99_delta,
                    s_flat.over_1
                );

                // 3. Compare GPU vs single-pass f32 compose_world_tile & WorldRenderer::render:
                //    - Bounded-derivative modes: strict <= 2 LSB max, p99 <= 1 LSB.
                //    - Division-amplified modes (ColorBurn/ColorDodge/Hue/Saturation/Color) on low-alpha Rgba8Unorm layers:
                //      GPU must introduce <= 1 LSB beyond `flatten_layer_tiles_cpu`'s own Rgba8Unorm quantization error!
                let mut world_for_oracle = world.clone();
                update_layer(&mut world_for_oracle, 1, 1, &format!("{mode:?}"), opacity, mode, false);
                let oracle_idx = WorldSceneIndex::new(&world_for_oracle).unwrap();
                let tile_oracle_px = compose_tiles_oracle(&oracle_idx, &view, &stack, &[], None, None, &media, &empty_patches, false);
                let flat_vs_oracle = compare_rgba(&flat_px, &tile_oracle_px);
                let s_oracle = compare_rgba(&gpu_px, &tile_oracle_px);
                worst_vs_oracle = worst_vs_oracle.max(s_oracle.max_delta);
                let is_div_mode = matches!(
                    mode,
                    LayerBlendMode::ColorBurn | LayerBlendMode::ColorDodge | LayerBlendMode::Hue | LayerBlendMode::Saturation | LayerBlendMode::Color
                );
                // HardLight / Overlay have slope 2.0, so Rgba8Unorm per-layer quantization in CPU
                // `flatten_layer_tiles_cpu` itself can differ from single-pass f32 `compose_world_tile`
                // (`flat_vs_oracle` up to max=3, p99=2 at opacity=1.0); GPU must stay <= 1 LSB vs
                // `flatten_layer_tiles_cpu` above and add <= 0..1 LSB beyond `flat_vs_oracle`.
                let allowed_oracle_max =
                    if is_div_mode { flat_vs_oracle.max_delta.saturating_add(1).max(2) } else { flat_vs_oracle.max_delta.saturating_add(1).clamp(2, 3) };
                let allowed_oracle_p99 = if is_div_mode {
                    flat_vs_oracle.p99_delta.saturating_add(1).max(1)
                } else if conservative {
                    flat_vs_oracle.p99_delta.saturating_add(1).clamp(1, 2)
                } else {
                    flat_vs_oracle.p99_delta.clamp(1, 2)
                };
                assert!(
                    s_oracle.max_delta <= allowed_oracle_max && s_oracle.p99_delta <= allowed_oracle_p99,
                    "GPU vs compose_world_tile exceeded budget for mode={mode:?} opacity={opacity} conservative={conservative}: max={} (allow {allowed_oracle_max}) p99={} (allow {allowed_oracle_p99}) over2={} (flat_vs_oracle max={} p99={})",
                    s_oracle.max_delta,
                    s_oracle.p99_delta,
                    s_oracle.over_2,
                    flat_vs_oracle.max_delta,
                    flat_vs_oracle.p99_delta
                );

                let mut renderer = WorldRenderer::new(&world_for_oracle).unwrap();
                let mut resolve_png = |mf: &MediaFrame| -> photocraft_engine::Result<Vec<u8>> {
                    media.pngs.get(&mf.hash).cloned().ok_or_else(|| photocraft_engine::EngineError::Other("missing png".into()))
                };
                let cpu_img = renderer.render(&view, 0, &mut resolve_png).unwrap();
                let renderer_px = world_image_to_rgba(&cpu_img);
                let flat_vs_ren = compare_rgba(&flat_px, &renderer_px);
                let s_ren = compare_rgba(&gpu_px, &renderer_px);
                worst_vs_renderer = worst_vs_renderer.max(s_ren.max_delta);
                let allowed_ren_max =
                    if is_div_mode { flat_vs_ren.max_delta.saturating_add(1).max(2) } else { flat_vs_ren.max_delta.saturating_add(1).clamp(2, 3) };
                let allowed_ren_p99 = if is_div_mode {
                    flat_vs_ren.p99_delta.saturating_add(1).max(1)
                } else if conservative {
                    flat_vs_ren.p99_delta.saturating_add(1).clamp(1, 2)
                } else {
                    flat_vs_ren.p99_delta.clamp(1, 2)
                };
                assert!(
                    s_ren.max_delta <= allowed_ren_max && s_ren.p99_delta <= allowed_ren_p99,
                    "GPU vs WorldRenderer exceeded budget for mode={mode:?} opacity={opacity} conservative={conservative}: max={} (allow {allowed_ren_max}) p99={} (allow {allowed_ren_p99}) over2={} (flat_vs_ren max={})",
                    s_ren.max_delta,
                    s_ren.p99_delta,
                    s_ren.over_2,
                    flat_vs_ren.max_delta
                );

                // Populate 4×4 contact sheet on desktop pass at opacity = 0.75.
                if !conservative && (opacity - 0.75).abs() < 1e-4 {
                    let gx = (mode_idx % 4) as u32 * cell;
                    let gy = (mode_idx / 4) as u32 * cell;
                    for y in 0..cell {
                        for x in 0..cell {
                            let si = (y * cell + x) as usize;
                            let di = ((gy + y) * grid_side + (gx + x)) as usize;
                            let is_border = x == 0 || y == 0;
                            if is_border {
                                sheet_cpu[di] = [42, 42, 46, 255];
                                sheet_gpu[di] = [42, 42, 46, 255];
                                sheet_diff[di] = [42, 42, 46, 255];
                            } else {
                                let cpx = renderer_px[si];
                                let gpx = gpu_px[si];
                                sheet_cpu[di] = cpx;
                                sheet_gpu[di] = gpx;
                                let dr = gpx[0].abs_diff(cpx[0]).saturating_mul(10);
                                let dg = gpx[1].abs_diff(cpx[1]).saturating_mul(10);
                                let db = gpx[2].abs_diff(cpx[2]).saturating_mul(10);
                                sheet_diff[di] = [dr, dg, db, 255];
                            }
                        }
                    }
                }
            }
            // Also ensure UpdateLayer persistence matches override on opacity = 1.0.
            update_layer(&mut world, 1, 1, &format!("{mode:?}"), 1.0, mode, false);
        }
        assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    }

    if let Some(out_dir) = screenshot_dir {
        std::fs::create_dir_all(&out_dir).unwrap();
        let total_w = grid_side * 3 + 4;
        let total_h = grid_side;
        let mut pixels = vec![[0.12_f32, 0.12, 0.14, 1.0]; (total_w * total_h) as usize];
        let blit = |dst: &mut [[f32; 4]], src: &[[u8; 4]], x_off: u32| {
            for y in 0..grid_side {
                for x in 0..grid_side {
                    let p = src[(y * grid_side + x) as usize];
                    dst[(y * total_w + x_off + x) as usize] = [p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0, 1.0];
                }
            }
        };
        blit(&mut pixels, &sheet_cpu, 0);
        blit(&mut pixels, &sheet_gpu, grid_side + 2);
        blit(&mut pixels, &sheet_diff, grid_side * 2 + 4);
        let png = encode_png(&WorldImage { width: total_w, height: total_h, pixels }).unwrap();
        let path = out_dir.join("01-run1-16blend-oracle-vs-gpu-diff.png");
        std::fs::write(&path, png).unwrap();
    }

    eprintln!(
        "run1_parity::all_16_blend_modes_exact_grid PASS: worst_vs_flatten={worst_vs_flatten} LSB, worst_vs_compose_oracle={worst_vs_oracle} LSB, worst_vs_world_renderer={worst_vs_renderer} LSB"
    );
}

#[test]
fn eight_layer_stack_live_mutations_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = canvas(200);
    let mut world = WorldState::new(cid, owner(1), "8-Layer Stack".into()).unwrap();
    let mut media = MediaBank::default();
    let mut patch_blobs: BTreeMap<(AssetHash, u8), (u32, u32, Vec<u8>)> = BTreeMap::new();
    let view = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };

    // Configure all 8 layers with varied blend modes and opacities.
    let configs = [
        (0u8, "L0 Base", 1.0_f32, LayerBlendMode::Normal, false),
        (1, "L1 Multiply", 0.85, LayerBlendMode::Multiply, false),
        (2, "L2 Screen", 0.70, LayerBlendMode::Screen, false),
        (3, "L3 Overlay", 0.90, LayerBlendMode::Overlay, false),
        (4, "L4 Dodge", 0.65, LayerBlendMode::ColorDodge, false),
        (5, "L5 SoftLight", 0.80, LayerBlendMode::SoftLight, false),
        (6, "L6 Difference", 0.55, LayerBlendMode::Difference, false),
        (7, "L7 Luminosity", 0.75, LayerBlendMode::Luminosity, false),
    ];
    for (l, name, op, bm, la) in configs {
        update_layer(&mut world, 1, l, name, op, bm, la);
    }

    // Populate all 8 layers straddling the 4-tile (0,0) seam, including media + RasterPatch fill.
    let mut tile_img = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64u32 {
        for x in 0..64u32 {
            tile_img.extend_from_slice(&[((x * 4) & 255) as u8, ((y * 4) & 255) as u8, 170, 230]);
        }
    }
    let mframe = media.make_frame(64, 64, tile_img);
    place_media(&mut world, 1, 201, 0, [-32.0, -32.0], 140.0, 140.0, mframe.clone());
    place_media(&mut world, 1, 202, 5, [-100.0, -20.0], 120.0, 90.0, mframe);

    // Fill patch on L1 straddling (0,0) seam.
    let fill_mask = vec![255u8; 48 * 48];
    let (fill_patch, blobs) = build_fill_patch(
        PatchId::new(&hex(0xAA01)).unwrap(),
        cid,
        owner(1),
        1,
        Srgba { rgba: [0.85, 0.22, 0.35, 0.9] },
        &view,
        [0, 0],
        [232, 232, 280, 280],
        &fill_mask,
    )
    .unwrap();
    for (hash, png) in &blobs {
        patch_blobs.insert((*hash, 1u8), (fill_patch.pixel_w, fill_patch.pixel_h, png.clone()));
    }
    apply_op(&mut world, 1, Edit::AddPatch { patch: Box::new(fill_patch.clone()) });

    let strokes = [
        (0u8, vec![[-210.0, -140.0], [210.0, 140.0]], 42.0, [0.22, 0.45, 0.78, 1.0]),
        (1, vec![[-200.0, 110.0], [200.0, -110.0]], 38.0, [0.92, 0.38, 0.20, 0.90]),
        (2, vec![[-180.0, 0.0], [180.0, 0.0]], 52.0, [0.35, 0.85, 0.62, 0.80]),
        (3, vec![[0.0, -190.0], [0.0, 190.0]], 46.0, [0.94, 0.76, 0.22, 0.85]),
        (4, vec![[-140.0, -160.0], [140.0, -40.0]], 32.0, [0.40, 0.65, 0.98, 0.75]),
        (5, vec![[-150.0, 80.0], [160.0, 150.0]], 34.0, [0.76, 0.30, 0.82, 0.85]),
        (6, vec![[-90.0, -120.0], [90.0, 120.0]], 28.0, [0.18, 0.88, 0.92, 0.78]),
        (7, vec![[-160.0, -50.0], [170.0, 60.0]], 30.0, [0.98, 0.92, 0.50, 0.85]),
    ];
    for (i, (layer, pts, w, col)) in strokes.into_iter().enumerate() {
        let s = make_brush_stroke(cid, 210 + i as u128, 1, layer, "Hard Round", pts, w, col, BrushBlendMode::Normal, false, false, false);
        apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
    }

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://run1-8layer.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
    media.register_in(&mut mgr);
    for (hash, png) in &blobs {
        mgr.register_patch_png(*hash, fill_patch.pixel_w, fill_patch.pixel_h, PatchAssetRole::Gray8, png).unwrap();
    }

    let baseline_stack = LayerStackSpec::from_world(&world, 0, None, None);
    settle_interactive(&mut gpu, &mut mgr, &view, &baseline_stack, 1, &[], None, None, None, &media);

    // Wait briefly so any initial background prefetch completes before verifying zero-bake mutations.
    std::thread::sleep(Duration::from_millis(25));
    let _ = mgr.poll_completed();
    settle_interactive(&mut gpu, &mut mgr, &view, &baseline_stack, 1, &[], None, None, None, &media);

    let assert_oracle_parity = |gpu: &WorldGpu, w: &WorldState, stack: &LayerStackSpec, label: &str| {
        let gpu_px = readback(gpu);
        // Outer white paper corners stay exact [255, 255, 255, 255].
        for &(x, y) in &[(2usize, 2usize), (509, 2), (2, 509), (509, 509)] {
            assert_eq!(gpu_px[y * 512 + x], [255, 255, 255, 255], "{label}: empty paper corner drifted at ({x},{y})");
        }
        let mut oracle_world = w.clone();
        if oracle_world.layer_order != stack.order {
            let exp = oracle_world.layers_revision;
            apply_op(&mut oracle_world, 1, Edit::ReorderLayers { order: stack.order, expected_revision: exp });
        }
        for (idx_l, spec) in stack.layers.iter().enumerate() {
            let cur = &oracle_world.layers[idx_l];
            if (cur.opacity - spec.clamped_opacity()).abs() > 1e-6 || cur.blend_mode != spec.blend_mode || cur.lock_alpha != spec.lock_alpha {
                let name = cur.name.clone();
                update_layer(&mut oracle_world, 1, idx_l as u8, &name, spec.clamped_opacity(), spec.blend_mode, spec.lock_alpha);
            }
        }
        let idx = WorldSceneIndex::new(&oracle_world).unwrap();
        let flat_px = compose_tiles_oracle(&idx, &view, stack, &[], None, None, &media, &patch_blobs, true);
        let s_flat = compare_rgba(&gpu_px, &flat_px);
        // Across 8 chained layers where `ColorBurn` sits underneath `Overlay` + `ColorDodge` + `HardLight`
        // (or when `TRL-09-B` GPU brush baking contributes <= 1 LSB on an antialiased fringe pixel),
        // an isolated 2-LSB pixel (`over_1 <= 2` out of 262,144, `p99 <= 1`) is within tight parity.
        let flat_max_allow = if gpu.gpu_brush_active() || stack.layers.iter().any(|l| matches!(l.blend_mode, LayerBlendMode::ColorBurn)) { 2 } else { 1 };
        assert!(
            s_flat.max_delta <= flat_max_allow && s_flat.p99_delta <= 1 && s_flat.over_1 <= 2,
            "{label}: GPU vs flatten_layer_tiles_cpu exceeded budget (max={} allow={} p99={} over1={})",
            s_flat.max_delta,
            flat_max_allow,
            s_flat.p99_delta,
            s_flat.over_1
        );
        let cpu_px = compose_tiles_oracle(&idx, &view, stack, &[], None, None, &media, &patch_blobs, false);
        let flat_vs_cpu = compare_rgba(&flat_px, &cpu_px);
        let summary = compare_rgba(&gpu_px, &cpu_px);
        // When `ColorBurn` sits over quantized `Rgba8Unorm` layers (`254.6/255` rounds to `1.0`),
        // `ColorBurn(1.0, 0) = 1.0` vs `ColorBurn(0.9985, 0) = 0.0` creates a W3C discontinuity in
        // `flatten_layer_tiles_cpu` vs unquantized f32 `compose_world_tile` (`flat_vs_cpu`); GPU must
        // stay within `<= 2 LSB` of `flatten_layer_tiles_cpu` above and introduce `<= 2 LSB` beyond `flat_vs_cpu`!
        let has_discontinuous = stack.layers.iter().any(|l| matches!(l.blend_mode, LayerBlendMode::ColorBurn | LayerBlendMode::ColorDodge));
        let allow_max = if has_discontinuous { flat_vs_cpu.max_delta.saturating_add(2).max(3) } else { 3 };
        let allow_over2 = if has_discontinuous { flat_vs_cpu.over_2.saturating_add(16) } else { 16 };
        assert!(
            summary.p99_delta <= 1 && summary.max_delta <= allow_max && summary.over_2 <= allow_over2,
            "{label}: GPU vs single-pass CPU oracle failed (max={} allow={allow_max} p99={} over2={} allow_over2={allow_over2}, flat_vs_cpu max={} over2={}, vs flatten_cpu max={})",
            summary.max_delta,
            summary.p99_delta,
            summary.over_2,
            flat_vs_cpu.max_delta,
            flat_vs_cpu.over_2,
            s_flat.max_delta
        );
    };

    assert_oracle_parity(&gpu, &world, &baseline_stack, "baseline");
    let bakes_after_settle = mgr.stats().static_tiles_baked_total;

    let present_once_zero_bake = |gpu: &mut WorldGpu, mgr: &mut WorldTileManager, w: &WorldState, stack: &LayerStackSpec, label: &str| {
        let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
        mgr.set_hidden_layers(stack.hidden_mask());
        gpu.present_interactive_layers(
            mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack,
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
        assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
        assert_eq!(gpu.stats.uploads_this_frame, 0, "{label}: expected 0 GPU tile uploads on metadata mutation");
        assert!(!gpu.stats.is_refining, "{label}: metadata mutation must stay settled on Frame 0");
        assert_eq!(mgr.stats().static_tiles_baked_total, bakes_after_settle, "{label}: expected 0 CPU tile bakes on metadata mutation");
        assert_oracle_parity(gpu, w, stack, label);
    };

    // 1. Hide L3 and L6 via personal hidden_layers, then unhide.
    let hidden_mask = (1u8 << 3) | (1u8 << 6);
    let hidden_stack = LayerStackSpec::from_world(&world, hidden_mask, None, None);
    present_once_zero_bake(&mut gpu, &mut mgr, &world, &hidden_stack, "hide_L3_L6");
    present_once_zero_bake(&mut gpu, &mut mgr, &world, &baseline_stack, "unhide_L3_L6");

    // 2. Opacity scrub on L1 via live override (0.40, 0.0, 0.95) and persisted UpdateLayer.
    for op in [0.40_f32, 0.0, 0.95] {
        let s = LayerStackSpec::from_world(&world, 0, Some((1, op)), None);
        present_once_zero_bake(&mut gpu, &mut mgr, &world, &s, &format!("opacity_override_{op}"));
    }
    let op_ev = update_layer(&mut world, 1, 1, "L1 Multiply", 0.52, LayerBlendMode::Multiply, false);
    let delta = renderer.apply_accepted(&op_ev).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &delta);
    let after_op_stack = LayerStackSpec::from_world(&world, 0, None, None);
    present_once_zero_bake(&mut gpu, &mut mgr, &world, &after_op_stack, "persisted_opacity_0.52");

    // 3. Blend-mode cycle on L5 via Edit::UpdateLayer.
    for mode in [LayerBlendMode::ColorBurn, LayerBlendMode::HardLight, LayerBlendMode::Hue, LayerBlendMode::Color, LayerBlendMode::Exclusion] {
        let ev = update_layer(&mut world, 1, 5, "L5 Cycled", 0.80, mode, false);
        let d = renderer.apply_accepted(&ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &d);
        let s = LayerStackSpec::from_world(&world, 0, None, None);
        present_once_zero_bake(&mut gpu, &mut mgr, &world, &s, &format!("blend_cycle_{mode:?}"));
    }

    // 4. ReorderLayers: swap L1 <-> L5, reverse all 8, then restore.
    for (label, order) in
        [("swap_L1_L5", [0u8, 5, 2, 3, 4, 1, 6, 7]), ("reverse_all_8", [7u8, 6, 5, 4, 3, 2, 1, 0]), ("restore_0_to_7", [0u8, 1, 2, 3, 4, 5, 6, 7])]
    {
        let exp = world.layers_revision;
        let ev = apply_op(&mut world, 1, Edit::ReorderLayers { order, expected_revision: exp });
        let d = renderer.apply_accepted(&ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &d);
        let s = LayerStackSpec::from_world(&world, 0, None, None);
        present_once_zero_bake(&mut gpu, &mut mgr, &world, &s, label);
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn live_preview_and_alpha_lock_z_order_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = canvas(300);
    let mut world = WorldState::new(cid, owner(1), "Live Preview + Alpha Lock".into()).unwrap();
    let media = MediaBank::default();
    let view = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };

    // L0: Normal 1.0 teal base backdrop across center
    // L1: Multiply 0.75, lock_alpha = true (compact red/gold badge in [-80..80, -80..80], transparent outside!)
    // L2: Overlay 0.85, lock_alpha = false (cyan vertical band crossing L1)
    // L3: Normal 0.90, lock_alpha = false (dark purple badge over top-right corner of L1 to prove z-order!)
    // Add initial strokes BEFORE enabling Alpha Lock on L1!
    apply_op(
        &mut world,
        1,
        Edit::AddStroke {
            stroke: make_brush_stroke(
                cid,
                301,
                1,
                0,
                "Hard Round",
                vec![[-200.0, 0.0], [200.0, 0.0]],
                260.0,
                [0.40, 0.72, 0.76, 1.0],
                BrushBlendMode::Normal,
                false,
                false,
                false,
            ),
        },
    );
    apply_op(
        &mut world,
        1,
        Edit::AddStroke {
            stroke: make_brush_stroke(
                cid,
                302,
                1,
                1,
                "Hard Round",
                vec![[-55.0, 0.0], [55.0, 0.0]],
                110.0,
                [0.92, 0.30, 0.25, 0.85],
                BrushBlendMode::Normal,
                false,
                false,
                false,
            ),
        },
    );
    apply_op(
        &mut world,
        1,
        Edit::AddStroke {
            stroke: make_brush_stroke(
                cid,
                303,
                1,
                2,
                "Hard Round",
                vec![[-10.0, -160.0], [-10.0, 160.0]],
                48.0,
                [0.18, 0.84, 0.96, 0.80],
                BrushBlendMode::Normal,
                false,
                false,
                false,
            ),
        },
    );
    apply_op(
        &mut world,
        1,
        Edit::AddStroke {
            stroke: make_brush_stroke(
                cid,
                304,
                1,
                3,
                "Hard Round",
                vec![[30.0, -35.0], [70.0, -35.0]],
                52.0,
                [0.22, 0.10, 0.36, 0.95],
                BrushBlendMode::Normal,
                false,
                false,
                false,
            ),
        },
    );

    update_layer(&mut world, 1, 0, "L0 Base", 1.0, LayerBlendMode::Normal, false);
    update_layer(&mut world, 1, 1, "L1 AlphaLock", 0.75, LayerBlendMode::Multiply, true);
    update_layer(&mut world, 1, 2, "L2 Overlay", 0.85, LayerBlendMode::Overlay, false);
    update_layer(&mut world, 1, 3, "L3 TopBadge", 0.90, LayerBlendMode::Normal, false);

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://run1-live.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));

    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
    let baseline_px = readback(&gpu);
    let target_lod = gpu.stats.target_lod;
    let empty_patches = BTreeMap::new();

    // Helper: pixels at (-150, 0) are inside L0 teal backdrop ONLY (outside L1's alpha!);
    // pixels at (-40, 0) are inside L1 (under L0 only);
    // pixels at (45, -35) are inside L1 AND underneath L3 top badge!
    let px_at = |buf: &[[u8; 4]], lx: i32, ly: i32| buf[((ly + 256) as usize) * 512 + ((lx + 256) as usize)];

    // (a) Local LiveTileBrush on L1 with preserve_alpha = true: Normal, Multiply, Behind (no-op).
    for (label, blend_mode, behind, expect_noop) in [
        ("live_brush_normal_alphalock", BrushBlendMode::Normal, false, false),
        ("live_brush_multiply_alphalock", BrushBlendMode::Multiply, false, false),
        ("live_brush_behind_alphalock_noop", BrushBlendMode::Normal, true, true),
    ] {
        let stroke = make_brush_stroke(
            cid,
            310 + if expect_noop {
                2
            } else if matches!(blend_mode, BrushBlendMode::Multiply) {
                1
            } else {
                0
            },
            1,
            1,
            "Hard Round",
            vec![[-170.0, -25.0], [170.0, -25.0]],
            36.0,
            [0.95, 0.88, 0.12, 1.0],
            blend_mode,
            behind,
            false,
            true,
        );
        let shared = SharedStroke { stroke: stroke.clone(), provenance: None, device: device(1), visible: true, created_revision: 99, changed_revision: 99 };
        let mut live_brush = LiveTileBrush::new(&stroke, target_lod).unwrap();
        let previews = [shared];
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &previews, Some(&mut live_brush), None, None, &media);
        let got = readback(&gpu);

        // Outside L1 (-150, -25): MUST stay exact baseline (Alpha Lock clips strictly to L1 alpha!).
        assert_eq!(px_at(&got, -150, -25), px_at(&baseline_px, -150, -25), "{label}: stroke leaked outside Alpha Lock silhouette");
        if expect_noop {
            assert_eq!(got, baseline_px, "{label}: Behind + preserve_alpha must be exact 0-LSB no-op");
        } else {
            assert_ne!(px_at(&got, -40, -25), px_at(&baseline_px, -40, -25), "{label}: stroke should paint inside L1");
        }
        let oracle = compose_tiles_oracle(renderer.index(), &view, &stack, &previews, Some(&mut live_brush), None, &media, &empty_patches, false);
        let summary = compare_rgba(&got, &oracle);
        assert!(summary.max_delta <= 2 && summary.p99_delta <= 1, "{label}: parity failed max={} p99={}", summary.max_delta, summary.p99_delta);
    }

    // (a2) LiveTileBrush Eraser on L1: erases ONLY L1 while preserving L0 below and L2/L3 above!
    {
        let erase_stroke = make_brush_stroke(
            cid,
            315,
            1,
            1,
            "Hard Round",
            vec![[-45.0, 20.0], [55.0, 20.0]],
            28.0,
            [1.0, 1.0, 1.0, 1.0],
            BrushBlendMode::Normal,
            false,
            true,
            false,
        );
        let shared =
            SharedStroke { stroke: erase_stroke.clone(), provenance: None, device: device(1), visible: true, created_revision: 100, changed_revision: 100 };
        let mut live_brush = LiveTileBrush::new(&erase_stroke, target_lod).unwrap();
        let previews = [shared];
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &previews, Some(&mut live_brush), None, None, &media);
        let got = readback(&gpu);
        let oracle = compose_tiles_oracle(renderer.index(), &view, &stack, &previews, Some(&mut live_brush), None, &media, &empty_patches, false);
        let summary = compare_rgba(&got, &oracle);
        let flat_oracle = compose_tiles_oracle(renderer.index(), &view, &stack, &previews, Some(&mut live_brush), None, &media, &empty_patches, true);
        let s_flat = compare_rgba(&got, &flat_oracle);
        assert!(
            summary.p99_delta <= 1 && summary.max_delta <= 3 && summary.over_2 <= 4 && s_flat.max_delta <= 2,
            "live_brush_erase parity failed vs compose_world_tile max={} p99={} over2={} (vs flatten_cpu max={} over1={})",
            summary.max_delta,
            summary.p99_delta,
            summary.over_2,
            s_flat.max_delta,
            s_flat.over_1
        );
        // At (-40, 20), L1 was erased so L0 teal shows through instead of white paper!
        let erased_px = px_at(&got, -40, 20);
        assert_ne!(erased_px, [255, 255, 255, 255], "erasing L1 must reveal L0 underneath, never white paper");
    }

    // (b) LiveBlendInput on L1 with lock_alpha = true AND lock_alpha = false.
    {
        let unit = coordinates::local_unit(0).unwrap();
        let blend_rect = WorldRect::new(-160 * unit, -20 * unit, 60 * unit, 20 * unit);
        let bw = 220u32;
        let bh = 40u32;
        let premul_rgba = vec![[0.12_f32 * 0.9, 0.88 * 0.9, 0.25 * 0.9, 0.9]; (bw * bh) as usize];
        let mask = vec![0.85_f32; (bw * bh) as usize];
        let dirty_stamps = [(blend_rect, 1u64)];
        let preview = LiveBlendPreview { layer: 1, world_rect: blend_rect, pixel_w: bw, pixel_h: bh, premul_rgba: &premul_rgba, mask: &mask };

        // Lock alpha = true (world currently has L1 lock_alpha = true)
        let lb_in = LiveBlendInput { blend_id: 77, preview, total_dirty: blend_rect, dirty_stamps: &dirty_stamps };
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, Some(lb_in), None, &media);
        let got_locked = readback(&gpu);
        assert_eq!(px_at(&got_locked, -140, 0), px_at(&baseline_px, -140, 0), "LiveBlend with lock_alpha=true must not bleed outside L1");
        let oracle_locked = compose_tiles_oracle(renderer.index(), &view, &stack, &[], None, Some(preview), &media, &empty_patches, false);
        let s_locked = compare_rgba(&got_locked, &oracle_locked);
        assert!(s_locked.max_delta <= 2 && s_locked.p99_delta <= 1, "LiveBlend lock_alpha=true parity failed max={}", s_locked.max_delta);

        // Lock alpha = false
        let unlock_ev = update_layer(&mut world, 1, 1, "L1 Unlocked", 0.75, LayerBlendMode::Multiply, false);
        let d_unlock = renderer.apply_accepted(&unlock_ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &d_unlock);
        let unlocked_stack = LayerStackSpec::from_world(&world, 0, None, None);
        let lb_in2 = LiveBlendInput { blend_id: 78, preview, total_dirty: blend_rect, dirty_stamps: &dirty_stamps };
        settle_interactive(&mut gpu, &mut mgr, &view, &unlocked_stack, 1, &[], None, Some(lb_in2), None, &media);
        let got_unlocked = readback(&gpu);
        assert_ne!(px_at(&got_unlocked, -140, 0), px_at(&baseline_px, -140, 0), "LiveBlend with lock_alpha=false should smudge outside L1");
        let oracle_unlocked = compose_tiles_oracle(renderer.index(), &view, &unlocked_stack, &[], None, Some(preview), &media, &empty_patches, false);
        let s_unlocked = compare_rgba(&got_unlocked, &oracle_unlocked);
        assert!(s_unlocked.max_delta <= 2 && s_unlocked.p99_delta <= 1, "LiveBlend lock_alpha=false parity failed max={}", s_unlocked.max_delta);

        // Restore L1 lock_alpha = true and clear live blend handoff (mirrors Presentation::clear_live_blender).
        gpu.clear_live_blend_handoff();
        let relock_ev = update_layer(&mut world, 1, 1, "L1 AlphaLock", 0.75, LayerBlendMode::Multiply, true);
        let d_relock = renderer.apply_accepted(&relock_ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &d_relock);
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
    }

    // (c) LayerOverlayInput (`LineDraft` / `ShapeDraft` overlay path): locked (SOURCE_ATOP_BLENDING)
    //     AND unlocked (PREMULTIPLIED_ALPHA_BLENDING) vs CpuTilePresenter exact <= 1 LSB!
    {
        let ow = 260u32;
        let oh = 100u32;
        let mut premul_bytes = Vec::with_capacity((ow * oh * 4) as usize);
        for y in 0..oh {
            for x in 0..ow {
                // Diagonal anti-aliased line + filled box inside the overlay rectangle.
                let dy = (y as f32) - (x as f32 * (oh as f32 / ow as f32));
                let cov_line = (1.0 - (dy.abs() - 6.0).max(0.0) / 2.0).clamp(0.0, 1.0);
                let in_shape = x >= 150 && x < 230 && y >= 15 && y < 85;
                let a = if in_shape { 0.85_f32 } else { cov_line * 0.90 };
                let r = (0.12_f32 * a * 255.0).round() as u8;
                let g = (0.94_f32 * a * 255.0).round() as u8;
                let b = (0.30_f32 * a * 255.0).round() as u8;
                let au = (a * 255.0).round() as u8;
                premul_bytes.extend_from_slice(&[r, g, b, au]);
            }
        }
        // Place overlay straddling both outside L1 (x=100..176 -> world -156..-80) and inside L1 + under L3!
        let ov_locked = LayerOverlayInput {
            layer: 1,
            screen_rect: [100.0, 190.0, 360.0, 290.0],
            pixel_w: ow,
            pixel_h: oh,
            premul_rgba: &premul_bytes,
            preserve_alpha: true,
        };
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, Some(ov_locked), &media);
        let gpu_locked = readback(&gpu);
        // Outside L1 (screen x=115, y=200 => world -141, -56): MUST remain exact baseline under SOURCE_ATOP!
        assert_eq!(px_at(&gpu_locked, -141, -56), px_at(&baseline_px, -141, -56), "locked LayerOverlayInput leaked outside L1 alpha");
        // Inside L1 (world 40, -15 -> screen 296, 241): receives green shape overlay!
        assert_ne!(px_at(&gpu_locked, 40, -15), px_at(&baseline_px, 40, -15), "locked LayerOverlayInput should paint inside L1");

        // Compare GPU overlay composite directly against CpuTilePresenter with exact same layer tiles + overlay!
        let vis = visible_tiles(&view, target_lod, 144).unwrap();
        let u0 = TILE_APRON as f32 / TILE_PHYSICAL as f32;
        let u1 = (TILE_APRON + TILE_LOGICAL) as f32 / TILE_PHYSICAL as f32;
        let uv = [u0, u0, u1, u1];
        let mut owned_layers: [Vec<(WorldRect, [f32; 4], Arc<Vec<u8>>)>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());
        for (lid, _) in stack.visible_layers_bottom_to_top() {
            for &tile in &vis {
                if let Some(hit) = mgr.get_valid_layer_tile(LayerTileKey::new(tile, lid))
                    && let Some(rgba) = hit.rgba8
                {
                    owned_layers[usize::from(lid)].push((tile.logical_rect(), uv, rgba));
                }
            }
        }
        let refs: [Vec<CpuLayerQuad<'_>>; LAYER_COUNT] = std::array::from_fn(|l| owned_layers[l].iter().map(|(r, u, b)| (*r, *u, b.as_slice())).collect());
        let egui_ctx = egui::Context::default();
        let mut cpu_pres = CpuTilePresenter::default();
        cpu_pres
            .present_layers_for_review(
                &egui_ctx,
                CpuPresentParams {
                    view: &view,
                    density: 1.0,
                    scope_gen: mgr.scope_gen(),
                    incomplete: false,
                    retain_stale_for_review: false,
                    stack: &stack,
                    layer_quads: &refs,
                    overlay: Some(ov_locked),
                },
            )
            .unwrap();
        let cpu_locked: Vec<[u8; 4]> = cpu_pres.last_rgba8_for_test().chunks_exact(4).map(|p| [p[0], p[1], p[2], p[3]]).collect();
        let s_ov_locked = compare_rgba(&gpu_locked, &cpu_locked);
        assert!(s_ov_locked.max_delta <= 1, "locked LayerOverlayInput GPU vs CpuTilePresenter exceeded 1 LSB: max={}", s_ov_locked.max_delta);

        // Unlocked overlay (`preserve_alpha = false` & `L1.lock_alpha = false`)
        let mut unlocked_spec = stack;
        unlocked_spec.layers[1].lock_alpha = false;
        let ov_unlocked = LayerOverlayInput { preserve_alpha: false, ..ov_locked };
        settle_interactive(&mut gpu, &mut mgr, &view, &unlocked_spec, 1, &[], None, None, Some(ov_unlocked), &media);
        let gpu_unlocked = readback(&gpu);
        // Outside L1 along diagonal (screen x=120, y=198 => world -136, -58): NOW painted!
        assert_ne!(px_at(&gpu_unlocked, -136, -58), px_at(&baseline_px, -136, -58), "unlocked LayerOverlayInput should paint outside L1");
        cpu_pres
            .present_layers_for_review(
                &egui_ctx,
                CpuPresentParams {
                    view: &view,
                    density: 1.0,
                    scope_gen: mgr.scope_gen(),
                    incomplete: false,
                    retain_stale_for_review: false,
                    stack: &unlocked_spec,
                    layer_quads: &refs,
                    overlay: Some(ov_unlocked),
                },
            )
            .unwrap();
        let cpu_unlocked: Vec<[u8; 4]> = cpu_pres.last_rgba8_for_test().chunks_exact(4).map(|p| [p[0], p[1], p[2], p[3]]).collect();
        let s_ov_unlocked = compare_rgba(&gpu_unlocked, &cpu_unlocked);
        assert!(s_ov_unlocked.max_delta <= 1, "unlocked LayerOverlayInput GPU vs CpuTilePresenter exceeded 1 LSB: max={}", s_ov_unlocked.max_delta);
    }

    // (d) Simultaneous remote peer preview on L2 + local LiveTileBrush stroke on L1.
    {
        let local_s = make_brush_stroke(
            cid,
            320,
            1,
            1,
            "Hard Round",
            vec![[-60.0, 20.0], [60.0, 20.0]],
            26.0,
            [0.95, 0.90, 0.15, 1.0],
            BrushBlendMode::Normal,
            false,
            false,
            true,
        );
        let peer_s = make_brush_stroke(
            cid,
            321,
            2,
            2,
            "Hard Round",
            vec![[-80.0, 20.0], [80.0, 20.0]],
            24.0,
            [0.92, 0.18, 0.78, 0.85],
            BrushBlendMode::Normal,
            false,
            false,
            false,
        );
        let previews = [
            SharedStroke { stroke: local_s.clone(), provenance: None, device: device(1), visible: true, created_revision: 101, changed_revision: 101 },
            SharedStroke { stroke: peer_s, provenance: None, device: device(2), visible: true, created_revision: 102, changed_revision: 102 },
        ];
        let mut live_brush = LiveTileBrush::new(&local_s, target_lod).unwrap();
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &previews, Some(&mut live_brush), None, None, &media);
        let got = readback(&gpu);
        let flat_oracle = compose_tiles_oracle(renderer.index(), &view, &stack, &previews, Some(&mut live_brush), None, &media, &empty_patches, true);
        let s_flat = compare_rgba(&got, &flat_oracle);
        // LiveTileBrush composites on top of L1's quantized Rgba8Unorm base tile, then L2 Overlay (slope 2.0)
        // amplifies ±0.5 LSB double-quantization on isolated anti-aliased edge pixels to <= 2 LSB (`p99 <= 1`).
        assert!(
            s_flat.max_delta <= 2 && s_flat.p99_delta <= 1 && s_flat.over_1 <= 16,
            "local L1 + peer L2 GPU vs flatten_layer_tiles_cpu exceeded budget: max={} p99={} over1={}",
            s_flat.max_delta,
            s_flat.p99_delta,
            s_flat.over_1
        );
        let oracle = compose_tiles_oracle(renderer.index(), &view, &stack, &previews, Some(&mut live_brush), None, &media, &empty_patches, false);
        let flat_vs_oracle = compare_rgba(&flat_oracle, &oracle);
        let summary = compare_rgba(&got, &oracle);
        let allow_max = flat_vs_oracle.max_delta.saturating_add(1).clamp(2, 3);
        assert!(
            summary.max_delta <= allow_max && summary.p99_delta <= 1,
            "local L1 + peer L2 simultaneous preview parity failed max={} (allow {allow_max}, flat_vs_oracle={}) p99={}",
            summary.max_delta,
            flat_vs_oracle.max_delta,
            summary.p99_delta
        );
    }

    // (e) Committed PatchKind::Fill (`apply_committed_fill_patch_handoff`, `preserve_alpha = true`) Frame-0 parity.
    {
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
        let mask_w = 240u32;
        let mask_h = 80u32;
        let mask_bytes = vec![255u8; (mask_w * mask_h) as usize];
        // Straddles screen x=120..360 (world -136..+104), y=216..296 (world -40..+40) — both outside & inside L1 + under L3!
        let (mut patch, blobs) = build_fill_patch(
            PatchId::new(&hex(0xBB01)).unwrap(),
            cid,
            owner(1),
            1,
            Srgba { rgba: [0.15, 0.90, 0.45, 0.92] },
            &view,
            [0, 0],
            [120, 216, 360, 296],
            &mask_bytes,
        )
        .unwrap();
        patch.preserve_alpha = true;
        let vis = visible_tiles(&view, target_lod, 144).unwrap();
        let decoded_mask = photocraft_engine::world_tiles::GrayFrame { width: mask_w, height: mask_h, gray: mask_bytes };
        mgr.apply_committed_fill_patch_handoff(&patch, &decoded_mask, &vis);

        // Present Frame 0 immediately BEFORE adding patch to scene or waiting for background workers!
        let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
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
        assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
        let frame0_px = readback(&gpu);
        // Outside L1 (-120, 0): MUST remain exact baseline under preserve_alpha = true!
        assert_eq!(px_at(&frame0_px, -120, 0), px_at(&baseline_px, -120, 0), "Frame-0 fill patch handoff leaked outside L1 alpha");
        // Inside L1 (-40, 0): MUST reflect the fill immediately on Frame 0!
        assert_ne!(px_at(&frame0_px, -40, 0), px_at(&baseline_px, -40, 0), "Frame-0 fill patch handoff missing inside L1");

        // Now commit patch to world + register mask PNG, settle CPU static tiles, and compare Frame-0 vs settled CPU oracle!
        let mut pblobs = BTreeMap::new();
        for (hash, png) in &blobs {
            mgr.register_patch_png(*hash, patch.pixel_w, patch.pixel_h, PatchAssetRole::Gray8, png).unwrap();
            pblobs.insert((*hash, 1u8), (patch.pixel_w, patch.pixel_h, png.clone()));
        }
        let ev = apply_op(&mut world, 1, Edit::AddPatch { patch: Box::new(patch) });
        let delta = renderer.apply_accepted(&ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &delta);
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
        let settled_px = readback(&gpu);
        let oracle_px = compose_tiles_oracle(renderer.index(), &view, &stack, &[], None, None, &media, &pblobs, false);
        let flat_px = compose_tiles_oracle(renderer.index(), &view, &stack, &[], None, None, &media, &pblobs, true);
        let s_frame0_flat = compare_rgba(&frame0_px, &flat_px);
        let s_frame0 = compare_rgba(&frame0_px, &oracle_px);
        let s_settled = compare_rgba(&settled_px, &oracle_px);
        // Frame-0 fill handoff stamps onto quantized Rgba8Unorm L1 before L2 Overlay, so allow <= 3 LSB (p99 <= 1) vs single-pass f32
        // and <= 2 LSB vs flatten_layer_tiles_cpu, while settled matches within <= 2 LSB!
        assert!(
            s_frame0.p99_delta <= 1 && s_frame0.max_delta <= 3 && s_frame0_flat.max_delta <= 2,
            "Frame-0 fill handoff vs oracle failed max={} p99={} (vs flatten max={})",
            s_frame0.max_delta,
            s_frame0.p99_delta,
            s_frame0_flat.max_delta
        );
        assert!(
            s_settled.max_delta <= 2 && s_settled.p99_delta <= 1,
            "Settled fill patch vs oracle failed max={} p99={}",
            s_settled.max_delta,
            s_settled.p99_delta
        );
    }

    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

#[test]
fn undo_redo_and_layer_isolation_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();

    let cid = canvas(400);
    let mut world = WorldState::new(cid, owner(1), "Undo Redo Isolation".into()).unwrap();
    let media = MediaBank::default();
    let view = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };

    update_layer(&mut world, 1, 0, "L0 Heavy", 1.0, LayerBlendMode::Normal, false);
    update_layer(&mut world, 1, 1, "L1 Active", 0.80, LayerBlendMode::Multiply, false);
    update_layer(&mut world, 1, 2, "L2 HeavyTop", 0.75, LayerBlendMode::Screen, false);

    // Populate L0 and L2 with heavy overlapping strokes, plus initial stroke on L1.
    for i in 0..40u128 {
        let off = -180.0 + (i as f64) * 9.0;
        let s0 = make_brush_stroke(
            cid,
            410 + i,
            1,
            0,
            "Hard Round",
            vec![[off, -180.0], [off, 180.0]],
            24.0,
            [0.20, 0.55, 0.82, 0.9],
            BrushBlendMode::Normal,
            false,
            false,
            false,
        );
        let s2 = make_brush_stroke(
            cid,
            510 + i,
            2,
            2,
            "Hard Round",
            vec![[-180.0, off], [180.0, off]],
            20.0,
            [0.90, 0.65, 0.25, 0.65],
            BrushBlendMode::Normal,
            false,
            false,
            false,
        );
        apply_op(&mut world, 1, Edit::AddStroke { stroke: s0 });
        apply_op(&mut world, 2, Edit::AddStroke { stroke: s2 });
    }
    let base_l1 = make_hard_stroke(cid, 600, 1, 1, vec![[-150.0, -30.0], [150.0, 30.0]], 64.0, [0.88, 0.22, 0.30, 1.0], false);
    apply_op(&mut world, 1, Edit::AddStroke { stroke: base_l1 });

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://run1-undo.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
    // Let any initial background overview/prefetch finish so baseline bake counters for L0/L2 are stable.
    let drain_deadline = Instant::now() + Duration::from_secs(5);
    while mgr.stats().pending_jobs > 0 && Instant::now() < drain_deadline {
        let _ = mgr.poll_completed();
        std::thread::sleep(Duration::from_millis(2));
    }
    let _ = mgr.poll_completed();
    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);

    let baseline_px = readback(&gpu);
    let seq_l0 = mgr.layer_edit_seq(0);
    let seq_l2 = mgr.layer_edit_seq(2);
    let baked_l0 = mgr.stats().static_tiles_baked_by_layer[0];
    let baked_l2 = mgr.stats().static_tiles_baked_by_layer[2];
    let empty_patches = BTreeMap::new();

    let assert_isolation = |mgr: &WorldTileManager, label: &str| {
        assert_eq!(mgr.layer_edit_seq(0), seq_l0, "{label}: L0 layer_edit_seq changed");
        assert_eq!(mgr.layer_edit_seq(2), seq_l2, "{label}: L2 layer_edit_seq changed");
        assert_eq!(mgr.stats().static_tiles_baked_by_layer[0], baked_l0, "{label}: untouched L0 was CPU-rebaked");
        assert_eq!(mgr.stats().static_tiles_baked_by_layer[2], baked_l2, "{label}: untouched L2 was CPU-rebaked");
    };

    // 1. Add Normal ink stroke on L1.
    let ink_s = make_brush_stroke(
        cid,
        601,
        1,
        1,
        "Hard Round",
        vec![[-120.0, 90.0], [120.0, -90.0]],
        40.0,
        [0.15, 0.25, 0.90, 0.95],
        BrushBlendMode::Normal,
        false,
        false,
        false,
    );
    let ink_id = ink_s.id;
    let ev_ink = apply_op(&mut world, 1, Edit::AddStroke { stroke: ink_s });
    let d_ink = renderer.apply_accepted(&ev_ink).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &d_ink);
    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
    let after_ink_px = readback(&gpu);
    assert_ne!(after_ink_px, baseline_px);
    assert_isolation(&mgr, "add_ink_L1");
    let s_ink = compare_rgba(&after_ink_px, &compose_tiles_oracle(renderer.index(), &view, &stack, &[], None, None, &media, &empty_patches, false));
    assert!(s_ink.max_delta <= 2 && s_ink.p99_delta <= 1, "add_ink parity failed max={}", s_ink.max_delta);

    // 2. Add shared Eraser stroke on L1 (erasing through center of L1 only).
    let mut erase_s = make_hard_stroke(cid, 602, 2, 1, vec![[-90.0, 0.0], [90.0, 0.0]], 50.0, [1.0, 1.0, 1.0, 1.0], false);
    erase_s.erase = true;
    let erase_id = erase_s.id;
    let ev_erase = apply_op(&mut world, 2, Edit::AddStroke { stroke: erase_s });
    let d_erase = renderer.apply_accepted(&ev_erase).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &d_erase);
    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
    let after_erase_px = readback(&gpu);
    assert_ne!(after_erase_px, after_ink_px);
    assert_isolation(&mgr, "add_erase_L1");
    let s_erase = compare_rgba(&after_erase_px, &compose_tiles_oracle(renderer.index(), &view, &stack, &[], None, None, &media, &empty_patches, false));
    assert!(s_erase.max_delta <= 2 && s_erase.p99_delta <= 1, "add_erase parity failed max={}", s_erase.max_delta);

    // 3. Undo Eraser on L1 -> check Frame 0 has zero white dropout on center artwork, then settled matches `after_ink_px` (0 LSB).
    let ev_undo_erase = apply_op(&mut world, 2, Edit::SetStrokeVisible { stroke: erase_id, visible: false });
    let d_ue = renderer.apply_accepted(&ev_undo_erase).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &d_ue);
    let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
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
    assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
    let frame0_undo = readback(&gpu);
    assert_ne!(frame0_undo[256 * 512 + 256], [255, 255, 255, 255], "Frame 0 after L1 eraser undo must not flash white paper");

    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
    assert_eq!(readback(&gpu), after_ink_px, "settling after eraser undo must match pre-eraser frame bit-for-bit");
    assert_isolation(&mgr, "undo_erase_L1");

    // 4. Undo Normal ink on L1 -> settled matches initial `baseline_px` bit-for-bit (0 ghosting!).
    let ev_undo_ink = apply_op(&mut world, 1, Edit::SetStrokeVisible { stroke: ink_id, visible: false });
    let d_ui = renderer.apply_accepted(&ev_undo_ink).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &d_ui);
    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
    assert_eq!(readback(&gpu), baseline_px, "settling after ink undo must restore baseline bit-for-bit with 0 ghosting");
    assert_isolation(&mgr, "undo_ink_L1");

    // 5. Redo ink and eraser -> matches `after_erase_px` bit-for-bit.
    let ev_redo_ink = apply_op(&mut world, 1, Edit::SetStrokeVisible { stroke: ink_id, visible: true });
    let d_ri = renderer.apply_accepted(&ev_redo_ink).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &d_ri);
    let ev_redo_erase = apply_op(&mut world, 2, Edit::SetStrokeVisible { stroke: erase_id, visible: true });
    let d_re = renderer.apply_accepted(&ev_redo_erase).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &d_re);
    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], None, None, None, &media);
    assert_eq!(readback(&gpu), after_erase_px, "redoing ink + eraser must match after_erase_px bit-for-bit");
    assert_isolation(&mgr, "redo_L1");

    // Ensure any background jobs also stay isolated on L1.
    std::thread::sleep(Duration::from_millis(20));
    let _ = mgr.poll_completed();
    assert_isolation(&mgr, "post_drain");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}
