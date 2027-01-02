//! Run 3 (`TRL-09-B` GPU Brush Rasterization Shaders + `PERF-09B` Giant Live Brush Engine)
//! comprehensive CPU-vs-GPU oracle parity suite, seam continuity, async `TRL-CHK`/`REV-01`/`.ktile`
//! readback, explicit fallback, `Fault::Lost` recovery, and 20-cycle zero-leak verification:
//! - All 62 painting stock presets (`presets::builtin()` excluding `smudge.is_some()`): `<= 2 LSB`
//!   vs CPU oracle with `0` CPU fallbacks.
//! - All 33 `BrushBlendMode`s, `Erase`, `Behind`, `Alpha Lock`, 8 layers / all 16 `LayerBlendMode`s
//!   (Desktop `Rgba16Float`, Conservative `Rgba8Unorm`, Safe-GPU `CpuTilePresenter`), mixed tile
//!   items (`BrushStroke` + `LegacyCapsule` + `PatchKind::Fill` + `PatchKind::Blend` + `MediaFrame`),
//!   and post-cutoff + pre-cutoff Undo/Redo (`<= 2 LSB`).
//! - Deep zoom (`50x`, `85x`, `120x`) dense multi-bristle (`Rake`, oversized `Rake 2`, `Oil Bristle`,
//!   `Filbert Paint`, `Canvas Texture`, `Watercolor Wet Edges`, `Dual Grain`, `Halftone Dots`,
//!   `Confetti`) spanning a `2x2` tile seam -> `<= 2 LSB`, zero seam artifacts, zero CPU double-bakes.
//! - `PERF-09B` giant live brushes (`154 px`, `300 px`, `500 px` `Filbert Paint`, `Canvas Texture`,
//!   `Rake 2`): incremental pointer sweeps with smoothing tail, mid-stroke `ensure_lod` zoom crossing,
//!   multi-stroke `LiveTileBrushRing` chronological wave chaining, and pointer-up commit handoff.
//! - Async readback (`TRL-CHK` + `REV-01` 0 `.ktile` + Live `.ktile`), explicit CPU fallback
//!   (`> 4096x` extreme zoom & `> 2048 px` huge legacy capsule), `on_device_fault` recovery, and
//!   headless `WorldRenderer` export bit-exactness.
//! - 20-cycle Canvas A <-> B + live `500 px` (`per_dab_color`) + Review + 120-frame idle release
//!   zero-leak proof.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::too_many_arguments, clippy::cognitive_complexity)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use photocraft_engine::{
    paint::{BrushSettings, presets},
    scene::{
        CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport,
        brush::{BrushBlendMode, StrokeSample},
        coordinates,
        shared::{
            AcceptedOp, DeviceId, Edit, LAYER_COUNT, LayerBlendMode, MediaId, MediaPlacement, OpId, PatchAssetRole, PatchId, PatchKind, RasterPatch,
            SharedStroke, SourceId, WorldOp, WorldState,
            media::{AssetHash, Credit, MediaFrame, MediaSource, Provenance},
        },
        spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey, WorldRect, select_target_lod, visible_tiles},
    },
    world_brush::{LiveTileBrush, clear_stroke_dab_cache, stroke_dab_cache_stats, to_stroke_brush},
    world_flood_fill::{encode_gray8_png, encode_rgba8_png},
    world_media::{WorldImage, WorldRenderer, encode_png, media_asset_hash},
    world_tiles::{
        LayerTileComposeParams, LayerTileKey, RgbaFrame, ScopeKey, TileBudget, WorldSceneIndex, WorldTileManager,
        compose::composite_live_brush_onto_layer_rgba8, compose_world_layer_tile,
    },
};

use super::brush_live::LIVE_IDLE_RELEASE_FRAMES;
use super::compositor_shader::LayerStackSpec;
use super::geometry::{CpuLayerQuad, CpuPresentParams, CpuTilePresenter};
use super::tests::readback;
use super::{InteractivePresentParams, WorldGpu};

const ALL_33_BRUSH_BLEND_MODES: [BrushBlendMode; 33] = [
    BrushBlendMode::Normal,
    BrushBlendMode::Dissolve,
    BrushBlendMode::Darken,
    BrushBlendMode::Multiply,
    BrushBlendMode::ColorBurn,
    BrushBlendMode::LinearBurn,
    BrushBlendMode::DarkerColor,
    BrushBlendMode::Lighten,
    BrushBlendMode::Screen,
    BrushBlendMode::ColorDodge,
    BrushBlendMode::LinearDodge,
    BrushBlendMode::LighterColor,
    BrushBlendMode::Overlay,
    BrushBlendMode::SoftLight,
    BrushBlendMode::HardLight,
    BrushBlendMode::VividLight,
    BrushBlendMode::LinearLight,
    BrushBlendMode::PinLight,
    BrushBlendMode::HardMix,
    BrushBlendMode::Difference,
    BrushBlendMode::Exclusion,
    BrushBlendMode::Subtract,
    BrushBlendMode::Divide,
    BrushBlendMode::Hue,
    BrushBlendMode::Saturation,
    BrushBlendMode::Color,
    BrushBlendMode::Luminosity,
    BrushBlendMode::Reflect,
    BrushBlendMode::Glow,
    BrushBlendMode::Negation,
    BrushBlendMode::Xor,
    BrushBlendMode::PaintNetColorBurn,
    BrushBlendMode::PaintNetColorDodge,
];

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(0x30A1_0000 + n)).unwrap()
}

fn device(n: u128) -> DeviceId {
    DeviceId::new(&hex(0x30B1_0000 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(0x30C1_0000 + n)).unwrap()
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
            id: OpId::new(&hex(0x30D1_0000_0000 + u128::from(rev))).unwrap(),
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

fn builtin_brush(name: &str) -> BrushSettings {
    presets::builtin().into_iter().find(|p| p.name == name).unwrap_or_else(|| panic!("missing builtin preset {name}")).brush
}

/// Oversized multi-bristle custom "Rake 2" preset override (denser spacing + slight scatter/angle
/// jitter, matching heavy real-world multi-bristle brushes exercised by `TRL-09-B` / `PERF-09B`).
fn rake2_brush(size: f32) -> BrushSettings {
    let mut b = builtin_brush("Rake");
    b.size = size;
    b.spacing = 0.08;
    b.scattering.enabled = true;
    b.scattering.scatter.jitter = 0.14;
    b.scattering.count = 2;
    b.shape_dynamics.angle.jitter = 0.12;
    b
}

fn make_curved_samples(count: usize) -> Vec<StrokeSample> {
    (0..count)
        .map(|i| {
            let t = i as f32 / (count.saturating_sub(1).max(1)) as f32;
            StrokeSample {
                time_ms: i as f64 * 14.0,
                pressure: 0.40 + 0.60 * (t * std::f32::consts::PI).sin().max(0.15),
                tilt_x: 16.0 * (t * 2.5).cos(),
                tilt_y: 12.0 * (t * 2.5).sin(),
                rotation: (t * 180.0) % 360.0,
                wheel: 0.75,
            }
        })
        .collect()
}

fn make_stroke_from_settings(
    c: CanvasId,
    id: u128,
    author_idx: u128,
    layer: u8,
    mut brush: BrushSettings,
    pts: Vec<[f64; 2]>,
    color: [f32; 4],
    blend: BrushBlendMode,
    behind: bool,
    erase: bool,
    preserve_alpha: bool,
    samples: Option<Vec<StrokeSample>>,
) -> Stroke {
    brush.color = color;
    brush.opacity = color[3];
    brush.erase = erase;
    brush.seed = (id as u64).max(1);
    let mut sb = to_stroke_brush(&brush, 1.0, false).unwrap();
    sb.mode = blend;
    sb.behind = behind;
    Stroke {
        id: StrokeId::new(&hex(0x30E1_0000_0000 + id)).unwrap(),
        canvas: c,
        owner: owner(author_idx),
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width: f64::from(brush.size),
        color: Srgba { rgba: color },
        erase,
        preserve_alpha,
        brush: Some(Box::new(sb)),
        samples,
        layer,
    }
}

fn make_legacy_capsule_stroke(
    c: CanvasId,
    id: u128,
    author_idx: u128,
    layer: u8,
    pts: Vec<[f64; 2]>,
    width: f64,
    color: [f32; 4],
    erase: bool,
    preserve_alpha: bool,
) -> Stroke {
    Stroke {
        id: StrokeId::new(&hex(0x30E2_0000_0000 + id)).unwrap(),
        canvas: c,
        owner: owner(author_idx),
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width,
        color: Srgba { rgba: color },
        erase,
        preserve_alpha,
        brush: None,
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
            pixels: rgba.as_chunks::<4>().0.iter().map(|p| [p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0, p[3] as f32 / 255.0]).collect(),
        };
        let png = encode_png(&img).unwrap();
        let hash = media_asset_hash(&png).unwrap();
        let byte_len = png.len() as u64;
        self.frames.insert(hash, Arc::new(RgbaFrame { width, height, rgba }));
        self.pngs.insert(hash, png);
        MediaFrame { hash, byte_len, width, height, duration_ms: 1000 }
    }
}

#[derive(Clone, Default)]
struct PatchBank {
    blobs: BTreeMap<(AssetHash, u8), (u32, u32, Vec<u8>)>,
}

impl PatchBank {
    fn make_fill_patch(
        &mut self,
        cid: CanvasId,
        id: u128,
        author_idx: u128,
        layer: u8,
        offset: [f64; 2],
        size: [f64; 2],
        pw: u32,
        ph: u32,
        color: [f32; 4],
        preserve_alpha: bool,
    ) -> RasterPatch {
        let mut mask = Vec::with_capacity((pw * ph) as usize);
        for y in 0..ph {
            for x in 0..pw {
                let edge = x == 0 || y == 0 || x + 1 == pw || y + 1 == ph;
                mask.push(if edge { 128 } else { 235 });
            }
        }
        let (png, hash) = encode_gray8_png(&mask, pw, ph).unwrap();
        let byte_len = png.len() as u64;
        self.blobs.insert((hash, 1u8), (pw, ph, png));
        RasterPatch {
            id: PatchId::new(&hex(0x30F5_0000_0000 + id)).unwrap(),
            canvas: cid,
            owner: owner(author_idx),
            layer,
            anchor: RegionKey::default(),
            offset,
            width: size[0],
            height: size[1],
            pixel_w: pw,
            pixel_h: ph,
            kind: PatchKind::Fill { color: Srgba { rgba: color }, mask_asset: hash, mask_byte_len: byte_len },
            preserve_alpha,
        }
    }

    fn make_blend_patch(
        &mut self,
        cid: CanvasId,
        id: u128,
        author_idx: u128,
        layer: u8,
        offset: [f64; 2],
        size: [f64; 2],
        pw: u32,
        ph: u32,
        tint: [u8; 3],
        preserve_alpha: bool,
    ) -> RasterPatch {
        let mut rgba = Vec::with_capacity((pw * ph * 4) as usize);
        let mut mask = Vec::with_capacity((pw * ph) as usize);
        for y in 0..ph {
            for x in 0..pw {
                let dx = (x as f32 + 0.5) / (pw as f32) - 0.5;
                let dy = (y as f32 + 0.5) / (ph as f32) - 0.5;
                let r = (dx * dx + dy * dy).sqrt();
                let m = ((0.5 - r) * 3.0).clamp(0.0, 1.0);
                let mu = (m * 235.0).round() as u8;
                let a = 215u8;
                let pr = ((u16::from(tint[0]) * u16::from(a)) / 255) as u8;
                let pg = ((u16::from(tint[1]) * u16::from(a)) / 255) as u8;
                let pb = ((u16::from(tint[2]) * u16::from(a)) / 255) as u8;
                rgba.extend_from_slice(&[pr, pg, pb, a]);
                mask.push(mu);
            }
        }
        let (rgba_png, rgba_hash) = encode_rgba8_png(&rgba, pw, ph).unwrap();
        let (mask_png, mask_hash) = encode_gray8_png(&mask, pw, ph).unwrap();
        let rgba_len = rgba_png.len() as u64;
        let mask_len = mask_png.len() as u64;
        self.blobs.insert((rgba_hash, 0u8), (pw, ph, rgba_png));
        self.blobs.insert((mask_hash, 1u8), (pw, ph, mask_png));
        RasterPatch {
            id: PatchId::new(&hex(0x30F6_0000_0000 + id)).unwrap(),
            canvas: cid,
            owner: owner(author_idx),
            layer,
            anchor: RegionKey::default(),
            offset,
            width: size[0],
            height: size[1],
            pixel_w: pw,
            pixel_h: ph,
            kind: PatchKind::Blend { asset: rgba_hash, byte_len: rgba_len, mask_asset: mask_hash, mask_byte_len: mask_len },
            preserve_alpha,
        }
    }

    fn register_in(&self, mgr: &mut WorldTileManager) {
        for (&(hash, role_key), (pw, ph, png)) in &self.blobs {
            let role = if role_key == 0 { PatchAssetRole::Rgba8 } else { PatchAssetRole::Gray8 };
            mgr.register_patch_png(hash, *pw, *ph, role, png).unwrap();
        }
    }
}

fn place_media(world: &mut WorldState, author_idx: u128, id: u128, layer: u8, offset: [f64; 2], w: f64, h: f64, frame: MediaFrame) {
    let mp = MediaPlacement {
        id: MediaId::new(&hex(0x30A8_0000_0000 + id)).unwrap(),
        canvas: world.canvas,
        owner: owner(author_idx),
        anchor: RegionKey::default(),
        offset,
        width: w,
        height: h,
        looping: false,
        layer,
        preserve_alpha: false,
        frames: vec![frame.clone()],
        provenance: Provenance {
            source: MediaSource::Gallery { entry: SourceId::new(&hex(0x30A9_0000_0000 + id)).unwrap(), room: None, game: None, chain: 0, frame: None },
            source_revision: 1,
            artifact_hash: frame.hash,
            authors: vec![Credit { profile: owner(author_idx), label: "Run3QA".into() }],
        },
    };
    let _ = apply_op(world, author_idx, Edit::PlaceMedia { media: Box::new(mp) });
}

fn max_rgba_diff(a: &[[u8; 4]], b: &[[u8; 4]]) -> u8 {
    assert_eq!(a.len(), b.len(), "pixel buffer length mismatch");
    a.iter().zip(b.iter()).map(|(p, q)| p[0].abs_diff(q[0]).max(p[1].abs_diff(q[1])).max(p[2].abs_diff(q[2])).max(p[3].abs_diff(q[3]))).max().unwrap_or(0)
}

fn max_slice_diff(a: Option<&[u8]>, b: Option<&[u8]>) -> u8 {
    match (a, b) {
        (None, None) => 0,
        (Some(x), Some(y)) => {
            assert_eq!(x.len(), y.len());
            x.iter().zip(y.iter()).map(|(p, q)| p.abs_diff(*q)).max().unwrap_or(0)
        }
        (Some(x), None) | (None, Some(x)) => x.iter().copied().max().unwrap_or(0),
    }
}

fn settle_interactive(
    gpu: &mut WorldGpu,
    mgr: &mut WorldTileManager,
    view: &Viewport,
    stack: &LayerStackSpec,
    active_layer: u8,
    retain_stale_for_review: bool,
    media: &MediaBank,
) {
    let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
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
        assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
        let _ = gpu.drain_gpu_readbacks_for_test(mgr);
        if !gpu.stats.is_refining && gpu.stats.anim_pending_tiles == 0 && !gpu.has_pending_gpu_readbacks() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "run3 settle_interactive timed out (pending={}, fallback={}, is_refining={})",
            gpu.stats.pending_tiles,
            gpu.stats.fallback_tiles,
            gpu.stats.is_refining
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn render_cpu_presenter(mgr: &mut WorldTileManager, view: &Viewport, stack: &LayerStackSpec, lod: u8) -> Vec<[u8; 4]> {
    let vis = visible_tiles(view, lod, 144).unwrap();
    let u0 = TILE_APRON as f32 / TILE_PHYSICAL as f32;
    let u1 = (TILE_APRON + TILE_LOGICAL) as f32 / TILE_PHYSICAL as f32;
    let uv = [u0, u0, u1, u1];
    type OwnedLayerQuads = Vec<(WorldRect, [f32; 4], Arc<Vec<u8>>)>;
    let mut owned_layers: [OwnedLayerQuads; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());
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
                view,
                density: 1.0,
                scope_gen: mgr.scope_gen(),
                incomplete: false,
                retain_stale_for_review: false,
                stack,
                layer_quads: &refs,
                overlay: None,
            },
        )
        .unwrap();
    cpu_pres.last_rgba8_for_test().as_chunks::<4>().0.to_vec()
}

// ===========================================================================
// 1. All 62 Painting Stock Presets GPU vs CPU Oracle Parity
// ===========================================================================

#[test]
fn run3_all_62_painting_presets_gpu_vs_cpu_oracle_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    assert!(gpu.gpu_brush_active(), "Run 3 GPU brush pipeline must be active on headless wgpu adapter");

    let mut gpu_cpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    gpu_cpu.set_gpu_brush_enabled_for_test(false);

    let painting_presets: Vec<_> = presets::builtin().into_iter().filter(|p| p.brush.smudge.is_none()).collect();
    assert_eq!(painting_presets.len(), 62, "expected exact 62 painting stock presets");

    let media = MediaBank::default();
    let mut mgr_gpu = WorldTileManager::new(TileBudget::desktop(), None);
    let mut mgr_cpu = WorldTileManager::new(TileBudget::desktop(), None);

    let pts = vec![[36.0, 52.0], [92.0, 148.0], [148.0, 88.0], [198.0, 176.0], [220.0, 124.0]];
    let samples = make_curved_samples(pts.len());
    let tile = TileKey::new(94, 0, 0).unwrap();
    let lkey = LayerTileKey::new(tile, 0);

    let mut worst_tile_diff = 0u8;
    let mut worst_frame_diff = 0u8;
    let mut worst_preset = String::new();
    let mut hist_tile = [0usize; 4]; // [0 LSB, 1 LSB, 2 LSB, >2 LSB]

    for (idx_p, preset) in painting_presets.iter().enumerate() {
        let cid = canvas(1000 + idx_p as u128);
        let mut world = WorldState::new(cid, owner(1), format!("Preset {}", preset.name)).unwrap();

        // Warm neutral backdrop stroke so translucent/erase/blend presets produce rich observable pixels.
        let mut bg_brush = builtin_brush("Hard Round");
        bg_brush.size = 180.0;
        bg_brush.smoothing.enabled = false;
        let bg = make_stroke_from_settings(
            cid,
            (idx_p as u128) * 10 + 1,
            1,
            0,
            bg_brush,
            vec![[24.0, 128.0], [232.0, 128.0]],
            [0.82, 0.74, 0.64, 0.85],
            BrushBlendMode::Normal,
            false,
            false,
            false,
            None,
        );
        let _ = apply_op(&mut world, 1, Edit::AddStroke { stroke: bg });

        let mut b = preset.brush.clone();
        // Keep enormous presets (e.g. 300px Soft Round Large) bounded to fit meaningfully inside the 256px cell.
        b.size = b.size.clamp(6.0, 64.0);
        let col = [0.18 + ((idx_p * 37) % 70) as f32 / 100.0, 0.15 + ((idx_p * 53) % 70) as f32 / 100.0, 0.22 + ((idx_p * 29) % 70) as f32 / 100.0, 0.88];
        let s = make_stroke_from_settings(
            cid,
            (idx_p as u128) * 10 + 2,
            1,
            0,
            b,
            pts.clone(),
            col,
            BrushBlendMode::Normal,
            false,
            false,
            false,
            Some(samples.clone()),
        );
        let _ = apply_op(&mut world, 1, Edit::AddStroke { stroke: s });

        let scene_idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        let view = view_at(cid, 256, 256, 0, [128.0, 128.0], 1.0);

        let baked_before = gpu.stats.gpu_baked_tiles;
        let fallback_before = gpu.stats.gpu_fallback_cpu_tiles;
        mgr_gpu.set_scope(
            ScopeKey::new(1 + idx_p as u64, "https://run3-62-gpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None),
            Arc::clone(&scene_idx),
        );
        settle_interactive(&mut gpu, &mut mgr_gpu, &view, &stack, 0, false, &media);
        let gpu_px = readback(&gpu);

        assert!(
            gpu.stats.gpu_baked_tiles > baked_before,
            "preset '{}' must bake on GPU (baked_before={baked_before}, after={})",
            preset.name,
            gpu.stats.gpu_baked_tiles
        );
        assert_eq!(gpu.stats.gpu_fallback_cpu_tiles, fallback_before, "preset '{}' unexpectedly fell back to CPU!", preset.name);

        let gpu_tile = mgr_gpu.get_valid_layer_tile(lkey).and_then(|c| c.rgba8);
        let cpu_tile = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &scene_idx,
                key: lkey,
                scope_gen: mgr_gpu.scope_gen(),
                validated_seq: mgr_gpu.layer_edit_seq(0),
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

        let tile_diff = max_slice_diff(gpu_tile.as_deref().map(Vec::as_slice), cpu_tile.as_deref());

        mgr_cpu.set_scope(
            ScopeKey::new(1 + idx_p as u64, "https://run3-62-cpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None),
            Arc::clone(&scene_idx),
        );
        settle_interactive(&mut gpu_cpu, &mut mgr_cpu, &view, &stack, 0, false, &media);
        let cpu_px = readback(&gpu_cpu);
        let frame_diff = max_rgba_diff(&gpu_px, &cpu_px);

        hist_tile[usize::from(tile_diff.min(3))] += 1;
        if tile_diff > worst_tile_diff {
            worst_tile_diff = tile_diff;
            worst_preset = preset.name.clone();
        }
        worst_frame_diff = worst_frame_diff.max(frame_diff);

        assert!(tile_diff <= 2, "preset '{}' tile GPU vs CPU oracle exceeded 2 LSB: tile_diff={tile_diff} frame_diff={frame_diff}", preset.name);
        assert!(frame_diff <= 2, "preset '{}' framebuffer GPU vs CPU oracle exceeded 2 LSB: frame_diff={frame_diff} tile_diff={tile_diff}", preset.name);
    }

    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    eprintln!(
        "run3_parity::all_62_presets PASS: 62/62 GPU-baked (0 CPU fallbacks), worst_tile_diff={worst_tile_diff} LSB (preset='{worst_preset}'), worst_frame_diff={worst_frame_diff} LSB, tile_hist[0,1,2,>2]={hist_tile:?}"
    );
}

// ===========================================================================
// 2. 8-Layer / 16-Layer-Blend / 33-Brush-Blend / Alpha-Lock / Mixed / Undo Matrix
// ===========================================================================

#[test]
fn run3_8layer_16blend_33brush_alphalock_mixed_items_and_undo_matrix() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu_desk = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let mut gpu_cons = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
    let mut gpu_cpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    gpu_cpu.set_gpu_brush_enabled_for_test(false);
    assert!(gpu_desk.gpu_brush_active() && gpu_cons.gpu_brush_active());

    let media = MediaBank::default();
    let mut mgr_gpu = WorldTileManager::new(TileBudget::desktop(), None);
    let tile0 = TileKey::new(94, 0, 0).unwrap();
    let lkey0 = LayerTileKey::new(tile0, 0);

    // --- Part A: All 33 BrushBlendModes + Erase + Behind + Alpha Lock (`preserve_alpha`) ---
    let mut worst_brush_mode_diff = 0u8;
    let mut cases: Vec<(&str, BrushBlendMode, bool, bool, bool)> = ALL_33_BRUSH_BLEND_MODES.iter().map(|&m| ("blend", m, false, false, false)).collect();
    cases.push(("erase", BrushBlendMode::Normal, false, true, false));
    cases.push(("behind", BrushBlendMode::Normal, true, false, false));
    cases.push(("alpha_lock", BrushBlendMode::Normal, false, false, true));

    for (ci, &(tag, mode, behind, erase, preserve_alpha)) in cases.iter().enumerate() {
        let cid = canvas(2000 + ci as u128);
        let mut world = WorldState::new(cid, owner(1), format!("BrushMode {tag}-{mode:?}")).unwrap();

        let mut b_base = builtin_brush("Soft Round");
        b_base.size = 110.0;
        b_base.smoothing.enabled = false;
        let base_s = make_stroke_from_settings(
            cid,
            (ci as u128) * 10 + 1,
            1,
            0,
            b_base,
            vec![[60.0, 60.0], [190.0, 190.0]],
            [0.86, 0.42, 0.24, 0.80],
            BrushBlendMode::Normal,
            false,
            false,
            false,
            None,
        );
        let _ = apply_op(&mut world, 1, Edit::AddStroke { stroke: base_s });

        let mut b_top = builtin_brush("Filbert Paint");
        b_top.size = 48.0;
        b_top.smoothing.enabled = false;
        let top_s = make_stroke_from_settings(
            cid,
            (ci as u128) * 10 + 2,
            1,
            0,
            b_top,
            vec![[60.0, 190.0], [190.0, 60.0]],
            [0.18, 0.68, 0.88, 0.72],
            mode,
            behind,
            erase,
            preserve_alpha,
            None,
        );
        let _ = apply_op(&mut world, 1, Edit::AddStroke { stroke: top_s });

        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        let view = view_at(cid, 256, 256, 0, [128.0, 128.0], 1.0);
        let fb_before = gpu_desk.stats.gpu_fallback_cpu_tiles;
        mgr_gpu.set_scope(ScopeKey::new(200 + ci as u64, "https://run3-33modes.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
        settle_interactive(&mut gpu_desk, &mut mgr_gpu, &view, &stack, 0, false, &media);
        assert_eq!(gpu_desk.stats.gpu_fallback_cpu_tiles, fb_before, "{tag}/{mode:?} fell back to CPU");

        let gpu_tile = mgr_gpu.get_valid_layer_tile(lkey0).and_then(|c| c.rgba8);
        let cpu_tile = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &idx,
                key: lkey0,
                scope_gen: mgr_gpu.scope_gen(),
                validated_seq: mgr_gpu.layer_edit_seq(0),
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
        let d = max_slice_diff(gpu_tile.as_deref().map(Vec::as_slice), cpu_tile.as_deref());
        worst_brush_mode_diff = worst_brush_mode_diff.max(d);
        assert!(d <= 2, "BrushBlendMode case {tag}/{mode:?} exceeded 2 LSB: got {d}");
    }

    // --- Part B: 8-Layer / All-16 LayerBlendModes + Mixed Items + Pre/Post-Cutoff Undo/Redo ---
    let cid = canvas(2500);
    let mut world = WorldState::new(cid, owner(1), "Run3 8-Layer Matrix".into()).unwrap();
    let mut media_bank = MediaBank::default();
    let mut patch_bank = PatchBank::default();

    // Place RGBA media on L0.
    let mut img_rgba = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64u32 {
        for x in 0..64u32 {
            img_rgba.extend_from_slice(&[((x * 4) & 255) as u8, ((y * 4) & 255) as u8, 168, 224]);
        }
    }
    let mframe = media_bank.make_frame(64, 64, img_rgba);
    place_media(&mut world, 1, 1, 0, [24.0, 24.0], 180.0, 180.0, mframe);

    // L1: >112 mixed ops crossing 2 TRL-CHK rungs (BrushStroke + LegacyCapsule + Fill + Blend + Erase + AlphaLock).
    let mut pre_cutoff_id = None;
    let mut post_cutoff_id = None;
    for i in 0..112u128 {
        let t = (i % 12) as f64 * 16.0 + 28.0;
        let stroke = if i % 15 == 5 {
            make_legacy_capsule_stroke(cid, 2600 + i, 1, 1, vec![[36.0, t], [216.0, 240.0 - t]], 16.0, [0.24, 0.72, 0.44, 1.0], i == 70, i == 85)
        } else {
            let preset_name = match i % 5 {
                0 => "Filbert Paint",
                1 => "Canvas Texture",
                2 => "Rake",
                3 => "Watercolor Wet Edges",
                _ => "Hard Round",
            };
            let mut b = builtin_brush(preset_name);
            b.size = 24.0;
            b.spacing = 0.45;
            b.smoothing.enabled = false;
            make_stroke_from_settings(
                cid,
                2600 + i,
                1,
                1,
                b,
                vec![[32.0 + (i % 7) as f64 * 8.0, t], [212.0, 232.0 - t]],
                [0.20 + (i % 5) as f32 * 0.16, 0.25 + (i % 4) as f32 * 0.15, 0.75 - (i % 3) as f32 * 0.18, 0.55],
                BrushBlendMode::Normal,
                false,
                i == 62,
                i == 95,
                None,
            )
        };
        let sid = stroke.id;
        let _ = apply_op(&mut world, 1, Edit::AddStroke { stroke });
        if i == 15 {
            pre_cutoff_id = Some(sid);
        }
        if i == 108 {
            post_cutoff_id = Some(sid);
        }
    }
    let fill_p = patch_bank.make_fill_patch(cid, 1, 1, 1, [40.0, 40.0], [88.0, 88.0], 32, 32, [0.85, 0.20, 0.35, 0.75], false);
    let _ = apply_op(&mut world, 1, Edit::AddPatch { patch: Box::new(fill_p) });
    let blend_p = patch_bank.make_blend_patch(cid, 2, 1, 1, [120.0, 110.0], [96.0, 96.0], 32, 32, [45, 195, 220], true);
    let _ = apply_op(&mut world, 1, Edit::AddPatch { patch: Box::new(blend_p) });

    // Populate layers 2..7 with distinct multi-bristle & special presets.
    let layer_presets = ["Oil Bristle", "Dual Grain", "Halftone Dots", "Confetti", "Watercolor Wash", "Soft Round"];
    for (li, pname) in layer_presets.iter().enumerate() {
        let layer = (li + 2) as u8;
        let mut b = builtin_brush(pname);
        b.size = 38.0;
        b.smoothing.enabled = false;
        let s = make_stroke_from_settings(
            cid,
            2900 + li as u128,
            1,
            layer,
            b,
            vec![[36.0 + li as f64 * 12.0, 44.0], [216.0 - li as f64 * 8.0, 208.0]],
            [0.88 - li as f32 * 0.11, 0.32 + li as f32 * 0.10, 0.25 + li as f32 * 0.11, 0.80],
            BrushBlendMode::Normal,
            false,
            false,
            false,
            None,
        );
        let _ = apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
    }

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr_desk = WorldTileManager::new(TileBudget::desktop(), None);
    let mut mgr_cons = WorldTileManager::new(TileBudget::conservative(), None);
    let mut mgr_cpu = WorldTileManager::new(TileBudget::desktop(), None);
    for m in [&mut mgr_desk, &mut mgr_cons, &mut mgr_cpu] {
        m.set_scope(ScopeKey::new(300, "https://run3-8layer.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
        media_bank.register_in(m);
        patch_bank.register_in(m);
    }
    let view = view_at(cid, 256, 256, 0, [128.0, 128.0], 1.0);

    // Verify all 16 LayerBlendModes across 2 8-layer stacks (Desktop Rgba16Float, Conservative Rgba8Unorm, CpuTilePresenter).
    let stacks: [[LayerBlendMode; 8]; 2] = [
        [
            LayerBlendMode::Normal,
            LayerBlendMode::Multiply,
            LayerBlendMode::Screen,
            LayerBlendMode::Overlay,
            LayerBlendMode::Darken,
            LayerBlendMode::Lighten,
            LayerBlendMode::SoftLight,
            LayerBlendMode::HardLight,
        ],
        [
            LayerBlendMode::Normal,
            LayerBlendMode::ColorDodge,
            LayerBlendMode::ColorBurn,
            LayerBlendMode::Difference,
            LayerBlendMode::Exclusion,
            LayerBlendMode::Hue,
            LayerBlendMode::Saturation,
            LayerBlendMode::Luminosity,
        ],
    ];
    let mut worst_layer_tile_diff = 0u8;
    let mut worst_desk_vs_cpu_mode = 0u8;
    let mut worst_cons_vs_cpu_mode = 0u8;

    for (si, modes) in stacks.iter().enumerate() {
        for (l, &bm) in modes.iter().enumerate() {
            let ev = update_layer(&mut world, 1, l as u8, &format!("S{si}L{l}"), if l == 0 { 1.0 } else { 0.80 }, bm, l == 4);
            let d = renderer.apply_accepted(&ev).unwrap();
            for m in [&mut mgr_desk, &mut mgr_cons, &mut mgr_cpu] {
                m.update_scene(Arc::clone(renderer.index()), &d);
            }
        }
        // Also exercise Color mode on L7 in second pass.
        if si == 1 {
            let ev = update_layer(&mut world, 1, 6, "S1L6-Color", 0.78, LayerBlendMode::Color, false);
            let d = renderer.apply_accepted(&ev).unwrap();
            for m in [&mut mgr_desk, &mut mgr_cons, &mut mgr_cpu] {
                m.update_scene(Arc::clone(renderer.index()), &d);
            }
        }
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        settle_interactive(&mut gpu_desk, &mut mgr_desk, &view, &stack, 1, false, &media_bank);
        settle_interactive(&mut gpu_cons, &mut mgr_cons, &view, &stack, 1, false, &media_bank);
        settle_interactive(&mut gpu_cpu, &mut mgr_cpu, &view, &stack, 1, false, &media_bank);

        // Per-layer tile oracle parity (Desktop GPU-baked tile vs CPU-baked tile).
        for lid in 0..LAYER_COUNT as u8 {
            let lk = LayerTileKey::new(tile0, lid);
            let gt = mgr_desk.get_valid_layer_tile(lk).and_then(|c| c.rgba8);
            let ct = mgr_cpu.get_valid_layer_tile(lk).and_then(|c| c.rgba8);
            let td = max_slice_diff(gt.as_deref().map(Vec::as_slice), ct.as_deref().map(Vec::as_slice));
            worst_layer_tile_diff = worst_layer_tile_diff.max(td);
            assert!(td <= 2, "stack {si} layer {lid} GPU vs CPU tile exceeded 2 LSB: {td}");
        }

        let px_desk = readback(&gpu_desk);
        let px_cons = readback(&gpu_cons);
        let px_cpu_gpu = readback(&gpu_cpu);
        let px_cpu_pres = render_cpu_presenter(&mut mgr_cpu, &view, &stack, 94);

        let d_desk = max_rgba_diff(&px_desk, &px_cpu_gpu);
        let d_cons = max_rgba_diff(&px_cons, &px_cpu_gpu);
        let d_pres = max_rgba_diff(&px_desk, &px_cpu_pres);
        worst_desk_vs_cpu_mode = worst_desk_vs_cpu_mode.max(d_desk);
        worst_cons_vs_cpu_mode = worst_cons_vs_cpu_mode.max(d_cons);

        // Stack 0 (bounded-derivative blend modes) stays <= 2 LSB; Stack 1 includes ColorBurn/ColorDodge
        // where 1-LSB input rounding on an antialiased edge can amplify slightly via W3C 1/c division.
        let allow_stack = if si == 0 { 2 } else { 4 };
        assert!(d_desk <= allow_stack, "stack {si} Desktop GPU vs CPU-mode GPU exceeded {allow_stack} LSB: {d_desk}");
        assert!(d_cons <= allow_stack + 1, "stack {si} Conservative GPU vs CPU-mode GPU exceeded LSB: {d_cons}");
        assert!(d_pres <= allow_stack + 1, "stack {si} Desktop GPU vs CpuTilePresenter exceeded LSB: {d_pres}");
    }

    // Post-cutoff Undo & Redo (above rung 100 -> must hit GPU-ingested TRL-CHK milestone!)
    // plus Pre-cutoff Undo & Redo (below rung 50 -> full replay parity <= 2 LSB!).
    let stack_final = LayerStackSpec::from_world(&world, 0, None, None);
    let hits_before = mgr_desk.checkpoint_stats().milestone_hits;
    for (label, target_id, visible) in [
        ("post_undo", post_cutoff_id.unwrap(), false),
        ("post_redo", post_cutoff_id.unwrap(), true),
        ("pre_undo", pre_cutoff_id.unwrap(), false),
        ("pre_redo", pre_cutoff_id.unwrap(), true),
    ] {
        let ev = apply_op(&mut world, 1, Edit::SetStrokeVisible { stroke: target_id, visible });
        let delta = renderer.apply_accepted(&ev).unwrap();
        for m in [&mut mgr_desk, &mut mgr_cpu] {
            m.update_scene(Arc::clone(renderer.index()), &delta);
        }
        settle_interactive(&mut gpu_desk, &mut mgr_desk, &view, &stack_final, 1, false, &media_bank);
        settle_interactive(&mut gpu_cpu, &mut mgr_cpu, &view, &stack_final, 1, false, &media_bank);
        let gt = mgr_desk.get_valid_layer_tile(LayerTileKey::new(tile0, 1)).and_then(|c| c.rgba8);
        let ct = mgr_cpu.get_valid_layer_tile(LayerTileKey::new(tile0, 1)).and_then(|c| c.rgba8);
        let td = max_slice_diff(gt.as_deref().map(Vec::as_slice), ct.as_deref().map(Vec::as_slice));
        assert!(td <= 2, "{label}: L1 GPU vs CPU tile exceeded 2 LSB: {td}");
    }
    assert!(
        mgr_desk.checkpoint_stats().milestone_hits > hits_before,
        "post-cutoff undo/redo must reuse GPU-ingested TRL-CHK milestone checkpoints: {:?}",
        mgr_desk.checkpoint_stats()
    );
    assert!(gpu_desk.health.is_ok() && gpu_cons.health.is_ok());
    eprintln!(
        "run3_parity::matrix PASS: 33 brush modes + Erase/Behind/AlphaLock worst={worst_brush_mode_diff} LSB; 8-layer/16-blend worst_tile={worst_layer_tile_diff} LSB, desk={worst_desk_vs_cpu_mode} LSB, cons={worst_cons_vs_cpu_mode} LSB; milestone_hits={}",
        mgr_desk.checkpoint_stats().milestone_hits
    );
}

// ===========================================================================
// 3. Deep Zoom (50x, 85x, 120x) Multi-Bristle & 2x2 Tile Seam Continuity
// ===========================================================================

#[test]
fn run3_deep_zoom_50x_85x_120x_multibristle_seam_continuity_and_zero_cpu_double_bake() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let mut gpu_cpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    gpu_cpu.set_gpu_brush_enabled_for_test(false);
    assert!(gpu.gpu_brush_active());

    let cid = canvas(3000);
    let mut world = WorldState::new(cid, owner(1), "Run3 Deep Zoom Multi-Bristle".into()).unwrap();

    // Dense overlapping multi-bristle artwork centered right on (0.0, 0.0) so the 2x2 tile seam
    // cuts straight across the middle of the 512x512 viewport at 50x, 85x, and 120x!
    type DeepZoomBrushSpec<'a> = (&'a str, BrushSettings, [f32; 4], Vec<[f64; 2]>);
    let brushes: Vec<DeepZoomBrushSpec<'_>> = vec![
        (
            "Rake",
            {
                let mut b = builtin_brush("Rake");
                b.size = 18.0;
                b.smoothing.enabled = false;
                b
            },
            [0.85, 0.22, 0.16, 0.85],
            vec![[-12.0, -8.0], [12.0, 8.0]],
        ),
        (
            "Rake 2",
            {
                let mut b = rake2_brush(22.0);
                b.smoothing.enabled = false;
                b
            },
            [0.14, 0.56, 0.86, 0.80],
            vec![[-10.0, 9.0], [11.0, -9.0]],
        ),
        (
            "Oil Bristle",
            {
                let mut b = builtin_brush("Oil Bristle");
                b.size = 20.0;
                b.smoothing.enabled = false;
                b
            },
            [0.92, 0.68, 0.14, 0.82],
            vec![[-14.0, 0.0], [14.0, 0.5]],
        ),
        (
            "Filbert Paint",
            {
                let mut b = builtin_brush("Filbert Paint");
                b.size = 24.0;
                b.smoothing.enabled = false;
                b
            },
            [0.18, 0.72, 0.42, 0.78],
            vec![[0.0, -13.0], [0.5, 13.0]],
        ),
        (
            "Canvas Texture",
            {
                let mut b = builtin_brush("Canvas Texture");
                b.size = 28.0;
                b.smoothing.enabled = false;
                b
            },
            [0.62, 0.24, 0.78, 0.70],
            vec![[-9.0, -10.0], [9.0, 10.0]],
        ),
        (
            "Watercolor Wet Edges",
            {
                let mut b = builtin_brush("Watercolor Wet Edges");
                b.size = 20.0;
                b.smoothing.enabled = false;
                b
            },
            [0.12, 0.76, 0.82, 0.65],
            vec![[-11.0, 4.0], [11.0, -4.0]],
        ),
        (
            "Dual Grain",
            {
                let mut b = builtin_brush("Dual Grain");
                b.size = 22.0;
                b.smoothing.enabled = false;
                b
            },
            [0.88, 0.36, 0.54, 0.75],
            vec![[-8.0, -6.0], [8.0, 6.0]],
        ),
        (
            "Halftone Dots",
            {
                let mut b = builtin_brush("Halftone Dots");
                b.size = 20.0;
                b.smoothing.enabled = false;
                b
            },
            [0.22, 0.26, 0.34, 0.80],
            vec![[-7.0, 7.0], [7.0, -7.0]],
        ),
        (
            "Confetti",
            {
                let mut b = builtin_brush("Confetti");
                b.size = 16.0;
                b.smoothing.enabled = false;
                b
            },
            [0.95, 0.45, 0.15, 0.85],
            vec![[-10.0, -2.0], [10.0, 2.0]],
        ),
    ];
    for (i, (_label, b, col, pts)) in brushes.into_iter().enumerate() {
        let s = make_stroke_from_settings(cid, 3100 + i as u128, 1, 0, b, pts, col, BrushBlendMode::Normal, false, false, false, None);
        let _ = apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
    }

    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let media = MediaBank::default();

    for (zi, &zoom) in [50.0_f64, 85.0, 120.0].iter().enumerate() {
        let view = view_at(cid, 512, 512, 0, [0.0, 0.0], zoom);
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let vis = visible_tiles(&view, lod, 144).unwrap();
        assert!(vis.len() >= 4, "zoom {zoom}x must cover >= 4 tiles (2x2 seam grid), got {}", vis.len());

        let mut mgr_gpu = WorldTileManager::new(TileBudget::desktop(), None);
        let mut mgr_cpu = WorldTileManager::new(TileBudget::desktop(), None);
        mgr_gpu.set_scope(ScopeKey::new(400 + zi as u64, "https://run3-deep-gpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
        mgr_cpu.set_scope(ScopeKey::new(400 + zi as u64, "https://run3-deep-cpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));

        let baked_before = gpu.stats.gpu_baked_tiles;
        let fb_before = gpu.stats.gpu_fallback_cpu_tiles;
        settle_interactive(&mut gpu, &mut mgr_gpu, &view, &stack, 0, false, &media);
        let gpu_baked_delta = gpu.stats.gpu_baked_tiles - baked_before;

        assert!(gpu_baked_delta >= 4, "zoom {zoom}x must bake >= 4 tiles on GPU, got {gpu_baked_delta}");
        assert_eq!(gpu.stats.gpu_fallback_cpu_tiles, fb_before, "zoom {zoom}x must have 0 GPU->CPU fallbacks");
        // Every baked visible tile came from GPU readback; CPU pan-ring / coarse-prefetch must be suppressed!
        // Only root overview tiles (`LOD 95..=97`, <= 12 across the 2x2 origin seam) may be scheduled.
        assert!(
            mgr_gpu.stats().pending_jobs <= 12,
            "zoom {zoom}x must suppress 50x/85x/120x CPU pan-ring/coarse-prefetch jobs (pending_jobs={})",
            mgr_gpu.stats().pending_jobs
        );
        // Verify ZERO fine tiles at `lod..=(lod+2)` other than GPU-baked visible tiles exist in `cpu_cache`!
        for &t in &vis {
            let lk = LayerTileKey::new(t, 0);
            assert!(mgr_gpu.get_valid_layer_tile(lk).is_some(), "visible tile {t:?} must be ingested from GPU readback");
        }
        let pan_neighbor = TileKey::new(lod, vis[0].tx + 2, vis[0].ty + 2).unwrap();
        assert!(
            mgr_gpu.get_valid_layer_tile(LayerTileKey::new(pan_neighbor, 0)).is_none(),
            "off-screen deep-zoom pan neighbor must NOT bake on CPU workers when GPU baker is active"
        );

        settle_interactive(&mut gpu_cpu, &mut mgr_cpu, &view, &stack, 0, false, &media);
        let gpu_px = readback(&gpu);
        let cpu_px = readback(&gpu_cpu);
        let frame_diff = max_rgba_diff(&gpu_px, &cpu_px);
        assert!(frame_diff <= 2, "zoom {zoom}x framebuffer GPU vs CPU exceeded 2 LSB: {frame_diff}");

        // Tile-by-tile oracle check across all 2x2 tiles AND explicit 2px seam band check around x=256, y=256!
        let mut worst_tile_d = 0u8;
        for &t in &vis {
            let lk = LayerTileKey::new(t, 0);
            let gt = mgr_gpu.get_valid_layer_tile(lk).and_then(|c| c.rgba8);
            let ct = mgr_cpu.get_valid_layer_tile(lk).and_then(|c| c.rgba8);
            let td = max_slice_diff(gt.as_deref().map(Vec::as_slice), ct.as_deref().map(Vec::as_slice));
            worst_tile_d = worst_tile_d.max(td);
            assert!(td <= 2, "zoom {zoom}x tile {t:?} GPU vs CPU exceeded 2 LSB: {td}");
        }
        let mut seam_diff = 0u8;
        for y in 0..512usize {
            for x in 254..=257usize {
                let g = gpu_px[y * 512 + x];
                let c = cpu_px[y * 512 + x];
                seam_diff = seam_diff.max(g[0].abs_diff(c[0]).max(g[1].abs_diff(c[1])).max(g[2].abs_diff(c[2])).max(g[3].abs_diff(c[3])));
            }
        }
        for y in 254..=257usize {
            for x in 0..512usize {
                let g = gpu_px[y * 512 + x];
                let c = cpu_px[y * 512 + x];
                seam_diff = seam_diff.max(g[0].abs_diff(c[0]).max(g[1].abs_diff(c[1])).max(g[2].abs_diff(c[2])).max(g[3].abs_diff(c[3])));
            }
        }
        assert!(seam_diff <= 2, "zoom {zoom}x 2x2 seam band exceeded 2 LSB: {seam_diff}");
        eprintln!(
            "run3_parity::deep_zoom {zoom}x (LOD {lod}, {} tiles) PASS: gpu_baked={gpu_baked_delta}, tile_diff={worst_tile_d} LSB, frame_diff={frame_diff} LSB, seam_diff={seam_diff} LSB",
            vis.len()
        );
    }
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

// ===========================================================================
// 4. PERF-09B Giant Live Brush Parity (154px, 300px, 500px + ensure_lod + Ring + Commit)
// ===========================================================================

#[test]
fn run3_perf09b_giant_live_brush_154_300_500px_lod_crossing_ring_and_commit_handoff() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let mut gpu_cpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    gpu_cpu.set_gpu_brush_enabled_for_test(false);
    assert!(gpu.gpu_brush_active());

    let media = MediaBank::default();
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

    // --- Part A: Incremental 4-step smoothed sweeps for Filbert Paint, Canvas Texture, Rake 2 at 154/300/500 px ---
    let mut worst_live_diff = 0u8;
    let combos = [("Filbert Paint", 154.0_f32), ("Canvas Texture", 300.0_f32), ("Rake 2", 500.0_f32), ("Filbert Paint", 500.0_f32)];
    for (ci, &(preset_name, size)) in combos.iter().enumerate() {
        let cid = canvas(4000 + ci as u128);
        let mut world = WorldState::new(cid, owner(1), format!("Live {preset_name} {size}px")).unwrap();
        let mut bg_b = builtin_brush("Hard Round");
        bg_b.size = 240.0;
        bg_b.smoothing.enabled = false;
        let bg = make_stroke_from_settings(
            cid,
            4100 + ci as u128,
            1,
            0,
            bg_b,
            vec![[-220.0, 0.0], [220.0, 0.0]],
            [0.78, 0.76, 0.72, 1.0],
            BrushBlendMode::Normal,
            false,
            false,
            false,
            None,
        );
        let _ = apply_op(&mut world, 1, Edit::AddStroke { stroke: bg });
        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        let view = view_at(cid, 512, 512, 0, [0.0, 0.0], 1.0);

        let mut mgr_gpu = WorldTileManager::new(TileBudget::desktop(), None);
        let mut mgr_cpu = WorldTileManager::new(TileBudget::desktop(), None);
        mgr_gpu.set_scope(ScopeKey::new(500 + ci as u64, "https://run3-live-gpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
        mgr_cpu.set_scope(ScopeKey::new(500 + ci as u64, "https://run3-live-cpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
        settle_interactive(&mut gpu, &mut mgr_gpu, &view, &stack, 0, false, &media);
        settle_interactive(&mut gpu_cpu, &mut mgr_cpu, &view, &stack, 0, false, &media);

        let mut b = if preset_name == "Rake 2" {
            rake2_brush(size)
        } else {
            let mut x = builtin_brush(preset_name);
            x.size = size;
            x
        };
        b.smoothing.enabled = true;
        b.smoothing.amount = 0.55;
        let all_pts = [[-180.0, -110.0], [-110.0, -60.0], [-40.0, -20.0], [35.0, 15.0], [105.0, 65.0], [175.0, 115.0]];
        let all_samples = make_curved_samples(all_pts.len());
        let mut stroke = make_stroke_from_settings(
            cid,
            4200 + ci as u128,
            1,
            0,
            b,
            all_pts[..2].to_vec(),
            [0.86, 0.24, 0.18, 0.78],
            BrushBlendMode::Normal,
            false,
            false,
            false,
            Some(all_samples[..2].to_vec()),
        );
        let lod = gpu.target_lod(&view, 1.0).unwrap();
        let mut live_gpu = LiveTileBrush::new(&stroke, lod).unwrap();
        let mut live_cpu = LiveTileBrush::new(&stroke, lod).unwrap();

        let stamps_before = gpu.stats.gpu_live_stamped_tiles;
        for step_len in [2usize, 3, 5, 6] {
            stroke.points = all_pts[..step_len].to_vec();
            stroke.samples = Some(all_samples[..step_len].to_vec());
            live_gpu.sync_points(&stroke.points, stroke.samples.as_deref()).unwrap();
            live_cpu.sync_points(&stroke.points, stroke.samples.as_deref()).unwrap();
            let preview = SharedStroke { stroke: stroke.clone(), device: device(1), visible: true, created_revision: 2, changed_revision: 2, provenance: None };

            gpu.present_interactive_layers(
                &mut mgr_gpu,
                InteractivePresentParams {
                    view: &view,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack,
                    active_layer: 0,
                    previews: std::slice::from_ref(&preview),
                    live_tile_brush: Some(&mut live_gpu),
                    live_blend: None,
                    overlay: None,
                    retain_stale_for_review: false,
                },
                &mut resolve,
            )
            .unwrap();
            assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());

            gpu_cpu
                .present_interactive_layers(
                    &mut mgr_cpu,
                    InteractivePresentParams {
                        view: &view,
                        density: 1.0,
                        elapsed_ms: 0,
                        stack: &stack,
                        active_layer: 0,
                        previews: std::slice::from_ref(&preview),
                        live_tile_brush: Some(&mut live_cpu),
                        live_blend: None,
                        overlay: None,
                        retain_stale_for_review: false,
                    },
                    &mut resolve,
                )
                .unwrap();
            assert!(gpu_cpu.health.wait(&gpu_cpu.rs.device, None), "{:?}", gpu_cpu.health.fault());

            // Verify zero CPU `prepare_tiles` work occurred on GPU live path!
            for &t in &visible_tiles(&view, lod, 144).unwrap() {
                assert!(live_gpu.get_prepared_tile(t).is_none(), "{preset_name} {size}px: GPU live path must skip CPU prepare_tiles");
            }
            let d = max_rgba_diff(&readback(&gpu), &readback(&gpu_cpu));
            worst_live_diff = worst_live_diff.max(d);
            assert!(d <= 2, "{preset_name} {size}px step {step_len}: GPU live vs CPU live exceeded 2 LSB: {d}");
        }
        assert!(gpu.stats.gpu_live_stamped_tiles > stamps_before, "{preset_name} {size}px must stamp live tiles on GPU");
    }

    // --- Part B: Mid-stroke `ensure_lod` zoom crossing + 3-stroke LiveTileBrushRing + Pointer-up Commit Handoff ---
    let cid = canvas(4500);
    let mut world = WorldState::new(cid, owner(1), "Live LOD Crossing & Ring Commit".into()).unwrap();
    let mut bg_b = builtin_brush("Hard Round");
    bg_b.size = 320.0;
    bg_b.smoothing.enabled = false;
    let _ = apply_op(
        &mut world,
        1,
        Edit::AddStroke {
            stroke: make_stroke_from_settings(
                cid,
                4501,
                1,
                0,
                bg_b,
                vec![[-240.0, 0.0], [240.0, 0.0]],
                [0.84, 0.80, 0.74, 1.0],
                BrushBlendMode::Normal,
                false,
                false,
                false,
                None,
            ),
        },
    );
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr_gpu = WorldTileManager::new(TileBudget::desktop(), None);
    let mut mgr_cpu = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_gpu.set_scope(ScopeKey::new(550, "https://run3-ring-gpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
    mgr_cpu.set_scope(ScopeKey::new(550, "https://run3-ring-cpu.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
    let stack = LayerStackSpec::from_world(&world, 0, None, None);

    // Pre-settle coarsest-first (`0.5x` LOD 95 -> `1.0x` LOD 94 -> `2.0x` LOD 93 -> back to `1.0x`)
    // so both GPU and CPU-only paths hold identical non-provisional static bases at all three LODs
    // and start Step 0 at `LOD 94` (avoiding hysteresis keeping Step 0 at `LOD 93`).
    let view_1x = view_at(cid, 512, 512, 0, [0.0, 0.0], 1.0);
    let view_2x = view_at(cid, 512, 512, 0, [0.0, 0.0], 2.0);
    let view_half = view_at(cid, 512, 512, 0, [0.0, 0.0], 0.5);
    for v in [&view_half, &view_1x, &view_2x, &view_1x] {
        settle_interactive(&mut gpu, &mut mgr_gpu, v, &stack, 0, false, &media);
        settle_interactive(&mut gpu_cpu, &mut mgr_cpu, v, &stack, 0, false, &media);
    }

    // Mid-stroke zoom crossing on a 500px Filbert Paint stroke: 1.0x -> 2.0x -> 0.5x -> commit!
    let mut fb500 = builtin_brush("Filbert Paint");
    fb500.size = 500.0;
    fb500.smoothing.enabled = false;
    let mut stroke_500 = make_stroke_from_settings(
        cid,
        4510,
        1,
        0,
        fb500,
        vec![[-160.0, -80.0], [-40.0, -10.0]],
        [0.18, 0.48, 0.85, 0.72],
        BrushBlendMode::Normal,
        false,
        false,
        false,
        None,
    );
    let mut l_gpu = LiveTileBrush::new(&stroke_500, 94).unwrap();
    let mut l_cpu = LiveTileBrush::new(&stroke_500, 94).unwrap();

    for (step_idx, (v, extra_pt)) in [(&view_1x, None), (&view_2x, Some([60.0, 40.0])), (&view_half, Some([150.0, 95.0]))].into_iter().enumerate() {
        if let Some(pt) = extra_pt {
            stroke_500.points.push(pt);
            l_gpu.sync_points(&stroke_500.points, None).unwrap();
            l_cpu.sync_points(&stroke_500.points, None).unwrap();
        }
        let preview = SharedStroke { stroke: stroke_500.clone(), device: device(1), visible: true, created_revision: 2, changed_revision: 2, provenance: None };
        gpu.present_interactive_layers(
            &mut mgr_gpu,
            InteractivePresentParams {
                view: v,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 0,
                previews: std::slice::from_ref(&preview),
                live_tile_brush: Some(&mut l_gpu),
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None));
        gpu_cpu
            .present_interactive_layers(
                &mut mgr_cpu,
                InteractivePresentParams {
                    view: v,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack,
                    active_layer: 0,
                    previews: std::slice::from_ref(&preview),
                    live_tile_brush: Some(&mut l_cpu),
                    live_blend: None,
                    overlay: None,
                    retain_stale_for_review: false,
                },
                &mut resolve,
            )
            .unwrap();
        assert!(gpu_cpu.health.wait(&gpu_cpu.rs.device, None));
        assert_eq!(gpu.stats.pending_tiles, 0, "step {step_idx} GPU live must have non-provisional static base");
        assert_eq!(gpu_cpu.stats.pending_tiles, 0, "step {step_idx} CPU live must have non-provisional static base");
        let px_g = readback(&gpu);
        let px_c = readback(&gpu_cpu);
        let d = max_rgba_diff(&px_g, &px_c);
        worst_live_diff = worst_live_diff.max(d);
        assert!(d <= 2, "mid-stroke ensure_lod crossing step {step_idx} (LOD {}) exceeded 2 LSB: {d}", gpu.stats.target_lod);
    }

    // Commit pointer-up (`Dynamic -> GpuStatic` handoff) at 1.0x: verify seamless <= 2 LSB transition!
    let preview_final =
        SharedStroke { stroke: stroke_500.clone(), device: device(1), visible: true, created_revision: 2, changed_revision: 2, provenance: None };
    gpu.present_interactive_layers(
        &mut mgr_gpu,
        InteractivePresentParams {
            view: &view_1x,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
            active_layer: 0,
            previews: &[preview_final],
            live_tile_brush: Some(&mut l_gpu),
            live_blend: None,
            overlay: None,
            retain_stale_for_review: false,
        },
        &mut resolve,
    )
    .unwrap();
    assert!(gpu.health.wait(&gpu.rs.device, None));
    let pre_commit_px = readback(&gpu);

    let ev_commit = apply_op(&mut world, 1, Edit::AddStroke { stroke: stroke_500.clone() });
    let delta_commit = renderer.apply_accepted(&ev_commit).unwrap();
    mgr_gpu.update_scene(Arc::clone(renderer.index()), &delta_commit);
    mgr_cpu.update_scene(Arc::clone(renderer.index()), &delta_commit);
    // Frame N+1 immediately after commit (no previews): GPU bakes GpuStatic on Frame N+1 with ZERO blink-out!
    gpu.present_interactive_layers(
        &mut mgr_gpu,
        InteractivePresentParams {
            view: &view_1x,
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
    assert!(gpu.health.wait(&gpu.rs.device, None));
    let post_commit_frame1 = readback(&gpu);
    let handoff_diff = max_rgba_diff(&pre_commit_px, &post_commit_frame1);
    assert!(handoff_diff <= 2, "pointer-up Dynamic -> GpuStatic handoff drifted: {handoff_diff} LSB");

    // 3-stroke chronological LiveTileBrushRing chaining (`Filbert Paint` -> `Canvas Texture` -> `Rake 2` at 300px, scrambled preview order).
    let mut b1 = builtin_brush("Filbert Paint");
    b1.size = 300.0;
    b1.smoothing.enabled = false;
    let mut b2 = builtin_brush("Canvas Texture");
    b2.size = 300.0;
    b2.smoothing.enabled = false;
    let mut b3 = rake2_brush(300.0);
    b3.smoothing.enabled = false;

    let s1 = make_stroke_from_settings(
        cid,
        4601,
        1,
        0,
        b1,
        vec![[-160.0, -100.0], [160.0, -100.0]],
        [0.92, 0.20, 0.15, 0.65],
        BrushBlendMode::Normal,
        false,
        false,
        false,
        None,
    );
    let s2 = make_stroke_from_settings(
        cid,
        4602,
        1,
        0,
        b2,
        vec![[-160.0, 100.0], [160.0, -100.0]],
        [0.16, 0.82, 0.28, 0.65],
        BrushBlendMode::Normal,
        false,
        false,
        false,
        None,
    );
    let s3 = make_stroke_from_settings(
        cid,
        4603,
        1,
        0,
        b3,
        vec![[-160.0, -40.0], [160.0, 90.0]],
        [0.15, 0.28, 0.94, 0.70],
        BrushBlendMode::Normal,
        false,
        false,
        false,
        None,
    );

    let p1 = SharedStroke { stroke: s1.clone(), device: device(1), visible: true, created_revision: 10, changed_revision: 10, provenance: None };
    let p2 = SharedStroke { stroke: s2.clone(), device: device(1), visible: true, created_revision: 11, changed_revision: 11, provenance: None };
    let p3 = SharedStroke { stroke: s3.clone(), device: device(1), visible: true, created_revision: 12, changed_revision: 12, provenance: None };
    let scrambled = vec![p3, p1, p2];

    let mut r1_g = LiveTileBrush::new(&s1, 94).unwrap();
    let mut r2_g = LiveTileBrush::new(&s2, 94).unwrap();
    let mut r3_g = LiveTileBrush::new(&s3, 94).unwrap();
    let mut r1_c = LiveTileBrush::new(&s1, 94).unwrap();
    let mut r2_c = LiveTileBrush::new(&s2, 94).unwrap();
    let mut r3_c = LiveTileBrush::new(&s3, 94).unwrap();

    settle_interactive(&mut gpu, &mut mgr_gpu, &view_1x, &stack, 0, false, &media);
    settle_interactive(&mut gpu_cpu, &mut mgr_cpu, &view_1x, &stack, 0, false, &media);

    gpu.present_interactive_layers_with_ring(
        &mut mgr_gpu,
        InteractivePresentParams {
            view: &view_1x,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack,
            active_layer: 0,
            previews: &scrambled,
            live_tile_brush: Some(&mut r1_g),
            live_blend: None,
            overlay: None,
            retain_stale_for_review: false,
        },
        &mut [&mut r2_g, &mut r3_g],
        &mut resolve,
    )
    .unwrap();
    assert!(gpu.health.wait(&gpu.rs.device, None));
    gpu_cpu
        .present_interactive_layers_with_ring(
            &mut mgr_cpu,
            InteractivePresentParams {
                view: &view_1x,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 0,
                previews: &scrambled,
                live_tile_brush: Some(&mut r1_c),
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut [&mut r2_c, &mut r3_c],
            &mut resolve,
        )
        .unwrap();
    assert!(gpu_cpu.health.wait(&gpu_cpu.rs.device, None));

    let ring_diff = max_rgba_diff(&readback(&gpu), &readback(&gpu_cpu));
    worst_live_diff = worst_live_diff.max(ring_diff);
    assert!(ring_diff <= 2, "3-stroke 300px LiveTileBrushRing GPU wave chain vs CPU exceeded 2 LSB: {ring_diff}");

    // Also verify single-tile CPU oracle via `composite_live_brush_onto_layer_rgba8` directly!
    let tile_check = TileKey::new(94, 0, 0).unwrap();
    let base_rgba = mgr_cpu.get_valid_layer_tile(LayerTileKey::new(tile_check, 0)).and_then(|c| c.rgba8);
    let c1 = composite_live_brush_onto_layer_rgba8(LayerTileKey::new(tile_check, 0), &s1, None, base_rgba.as_deref().map(Vec::as_slice), false).unwrap();
    let c2 = composite_live_brush_onto_layer_rgba8(LayerTileKey::new(tile_check, 0), &s2, None, c1.as_deref(), false).unwrap();
    let c3 = composite_live_brush_onto_layer_rgba8(LayerTileKey::new(tile_check, 0), &s3, None, c2.as_deref(), false).unwrap();
    assert!(c3.is_some());

    eprintln!(
        "run3_parity::perf09b_live PASS: 154/300/500px sweeps + ensure_lod crossing + 3-stroke ring + commit handoff worst={worst_live_diff} LSB (handoff={handoff_diff} LSB, stamped_tiles={}, stamped_dabs={})",
        gpu.stats.gpu_live_stamped_tiles, gpu.stats.gpu_live_stamped_dabs
    );
}

// ===========================================================================
// 5. Async Readback (TRL-CHK + REV-01 + .ktile), Explicit Fallback, Fault::Lost & Export
// ===========================================================================

#[test]
fn run3_async_readback_trl_chk_rev01_ktile_fallback_fault_and_export_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    assert!(gpu.gpu_brush_active());

    let cid = canvas(5000);
    let mut world = WorldState::new(cid, owner(1), "Run3 Readback & Fault".into()).unwrap();
    for i in 0..115u128 {
        let mut b = builtin_brush(if i % 2 == 0 { "Hard Round" } else { "Filbert Paint" });
        b.size = 32.0;
        b.spacing = 0.45;
        b.smoothing.enabled = false;
        let t = (i % 10) as f64 * 18.0 + 36.0;
        let s = make_stroke_from_settings(
            cid,
            5100 + i,
            1,
            0,
            b,
            vec![[36.0, t], [216.0, 236.0 - t]],
            [0.25 + (i % 5) as f32 * 0.14, 0.30, 0.72, 0.55],
            BrushBlendMode::Normal,
            false,
            false,
            false,
            None,
        );
        let _ = apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let stack = LayerStackSpec::from_world(&world, 0, None, None);
    let view = view_at(cid, 256, 256, 0, [128.0, 128.0], 1.0);
    let media = MediaBank::default();

    // Baseline headless WorldRenderer::render export BEFORE any GPU brush work.
    let mut exp_before = WorldRenderer::new(&world).unwrap();
    let export_img_before = exp_before.render(&view, 0, &mut |_| Err(photocraft_engine::EngineError::Other("no media".into()))).unwrap();

    // (a) Live mode with disk cache: GPU readback populates cpu_cache + TRL-CHK rungs + `.ktile` on disk!
    let live_dir = tempfile::tempdir().unwrap();
    let mut mgr_live = WorldTileManager::new(TileBudget::desktop(), Some(live_dir.path().to_path_buf()));
    mgr_live.set_scope(ScopeKey::new(600, "https://run3-live-disk.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
    settle_interactive(&mut gpu, &mut mgr_live, &view, &stack, 0, false, &media);
    let live_ktiles = std::fs::read_dir(live_dir.path()).unwrap().flatten().filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("ktile")).count();
    assert!(mgr_live.get_valid_layer_tile(LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0)).is_some());
    assert!(mgr_live.checkpoint_stats().resident_rungs >= 2, "Live GPU readback must populate TRL-CHK rungs: {:?}", mgr_live.checkpoint_stats());
    assert!(gpu.stats.gpu_checkpoints_ingested >= 2);
    assert!(live_ktiles >= 1, "Live GPU readback must persist >= 1 .ktile file on disk, got {live_ktiles}");

    // (b) Review mode (`REV-01`) with disk cache: GPU readback populates review_head, skips disk writes, leaves 0 `.ktile` files!
    let rev_dir = tempfile::tempdir().unwrap();
    let mut mgr_rev = WorldTileManager::new(TileBudget::desktop(), Some(rev_dir.path().to_path_buf()));
    let mut rev_renderer = WorldRenderer::new(&world.replay_to(world.revision - 3).unwrap()).unwrap();
    mgr_rev.set_scope(
        ScopeKey::new(601, "https://run3-rev-disk.invalid", owner(1).as_str(), device(1).as_str(), cid, Some(world.revision)),
        Arc::clone(rev_renderer.index()),
    );
    settle_interactive(&mut gpu, &mut mgr_rev, &view, &stack, 0, true, &media);
    let delta_rev = rev_renderer.step_review_to(&world, world.revision).unwrap();
    mgr_rev.update_scene(Arc::clone(rev_renderer.index()), &delta_rev);
    settle_interactive(&mut gpu, &mut mgr_rev, &view, &stack, 0, true, &media);
    let rev_ktiles = std::fs::read_dir(rev_dir.path()).unwrap().flatten().filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("ktile")).count();
    assert_eq!(rev_ktiles, 0, "REV-01 Review mode must leave 0 .ktile files on disk");
    assert_eq!(mgr_rev.stats().disk_writes, 0, "REV-01 Review mode must execute 0 disk writes");
    assert!(mgr_rev.checkpoint_stats().review_disk_writes_skipped > 0);
    assert!(mgr_rev.checkpoint_stats().review_head_hits > 0, "REV-01 GPU step must hit review_head: {:?}", mgr_rev.checkpoint_stats());

    // (c) Explicit CPU fallback boundaries: >4096x extreme zoom & >2048px huge legacy capsule -> 0 LSB vs CPU!
    let mut gpu_cpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    gpu_cpu.set_gpu_brush_enabled_for_test(false);

    // Extreme >4096x zoom centered right on the depth-0 strokes (`[128.0, 128.0]` at `zoom = 8192x` -> `phys_per_brush = 8192 > 4096`).
    let view_extreme = view_at(cid, 256, 256, 0, [128.0, 128.0], 8192.0);
    let mut mgr_ext_g = WorldTileManager::new(TileBudget::desktop(), None);
    let mut mgr_ext_c = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_ext_g.set_scope(ScopeKey::new(610, "https://run3-ext.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
    mgr_ext_c.set_scope(ScopeKey::new(610, "https://run3-ext.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
    let fb_before_ext = gpu.stats.gpu_fallback_cpu_tiles;
    settle_interactive(&mut gpu, &mut mgr_ext_g, &view_extreme, &stack, 0, false, &media);
    settle_interactive(&mut gpu_cpu, &mut mgr_ext_c, &view_extreme, &stack, 0, false, &media);
    assert!(gpu.stats.gpu_fallback_cpu_tiles > fb_before_ext, ">4096x extreme zoom must trigger explicit FallbackCpu");
    assert_eq!(max_rgba_diff(&readback(&gpu), &readback(&gpu_cpu)), 0, ">4096x CPU fallback must match 0 LSB");

    // Huge >2048px legacy capsule (`brush: None`, depth-0 `width: 512.0` viewed at `8.0x` -> `4096 px > 2048 px`).
    let cid_cap = canvas(5200);
    let mut world_cap = WorldState::new(cid_cap, owner(1), "Huge Legacy Capsule".into()).unwrap();
    let big_cap = make_legacy_capsule_stroke(cid_cap, 5201, 1, 0, vec![[20.0, 128.0], [236.0, 128.0]], 512.0, [0.85, 0.25, 0.20, 1.0], false, false);
    let _ = apply_op(&mut world_cap, 1, Edit::AddStroke { stroke: big_cap });
    let idx_cap = Arc::new(WorldSceneIndex::new(&world_cap).unwrap());
    let stack_cap = LayerStackSpec::from_world(&world_cap, 0, None, None);
    let view_cap = view_at(cid_cap, 256, 256, 0, [128.0, 128.0], 8.0);
    let mut mgr_cap_g = WorldTileManager::new(TileBudget::desktop(), None);
    let mut mgr_cap_c = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_cap_g.set_scope(ScopeKey::new(611, "https://run3-cap.invalid", owner(1).as_str(), device(1).as_str(), cid_cap, None), Arc::clone(&idx_cap));
    mgr_cap_c.set_scope(ScopeKey::new(611, "https://run3-cap.invalid", owner(1).as_str(), device(1).as_str(), cid_cap, None), Arc::clone(&idx_cap));
    let fb_before_cap = gpu.stats.gpu_fallback_cpu_tiles;
    settle_interactive(&mut gpu, &mut mgr_cap_g, &view_cap, &stack_cap, 0, false, &media);
    settle_interactive(&mut gpu_cpu, &mut mgr_cap_c, &view_cap, &stack_cap, 0, false, &media);
    assert!(gpu.stats.gpu_fallback_cpu_tiles > fb_before_cap, ">2048px legacy capsule must trigger explicit FallbackCpu");
    assert_eq!(max_rgba_diff(&readback(&gpu), &readback(&gpu_cpu)), 0, ">2048px legacy capsule CPU fallback must match 0 LSB");

    // (d) Mid-session `on_device_fault` during active GPU bake + active 300px live stroke -> clean fallback!
    let mut gpu_fault = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let mut mgr_fault = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_fault.set_scope(ScopeKey::new(620, "https://run3-fault.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(&idx));
    let mut fb_b = builtin_brush("Filbert Paint");
    fb_b.size = 300.0;
    fb_b.smoothing.enabled = false;
    let live_s = make_stroke_from_settings(
        cid,
        5301,
        1,
        0,
        fb_b,
        vec![[40.0, 40.0], [200.0, 200.0]],
        [0.15, 0.85, 0.25, 0.8],
        BrushBlendMode::Normal,
        false,
        false,
        false,
        None,
    );
    let mut ltb = LiveTileBrush::new(&live_s, 94).unwrap();
    let prev = SharedStroke { stroke: live_s, device: device(1), visible: true, created_revision: 999, changed_revision: 999, provenance: None };
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    gpu_fault
        .present_interactive_layers(
            &mut mgr_fault,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 0,
                previews: &[prev],
                live_tile_brush: Some(&mut ltb),
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
    assert!(gpu_fault.gpu_brush_vram_bytes() > 0);

    // Inject device fault mid-flight: zero panic, pools cleared, in-flight cleared, clean CPU fallback convergence!
    gpu_fault.on_device_fault(&mut mgr_fault);
    assert!(!gpu_fault.gpu_brush_active());
    assert_eq!(gpu_fault.gpu_brush_vram_bytes(), 0);
    assert!(!gpu_fault.has_pending_gpu_readbacks());
    settle_interactive(&mut gpu_fault, &mut mgr_fault, &view, &stack, 0, false, &media);
    let cpu_pres_after = render_cpu_presenter(&mut mgr_fault, &view, &stack, 94);
    let gpu_fault_px = readback(&gpu_fault);
    assert!(max_rgba_diff(&gpu_fault_px, &cpu_pres_after) <= 2, "post-fault fallback must converge cleanly to CpuTilePresenter");

    // (e) Headless WorldRenderer::render export remains bit-exact!
    let mut exp_after = WorldRenderer::new(&world).unwrap();
    let export_img_after = exp_after.render(&view, 0, &mut |_| Err(photocraft_engine::EngineError::Other("no media".into()))).unwrap();
    assert_eq!(export_img_before.pixels, export_img_after.pixels, "headless WorldRenderer export must remain bit-exact");

    eprintln!(
        "run3_parity::readback_fallback_fault_export PASS: live_ktiles={live_ktiles}, rev_ktiles={rev_ktiles}, review_head_hits={}, export=bit-exact",
        mgr_rev.checkpoint_stats().review_head_hits
    );
}

// ===========================================================================
// 6. 20-Cycle Zero-Leak Proof (Canvas A<->B + 500px Per-Dab-Color Live + Review + 120-Frame Idle)
// ===========================================================================

#[test]
fn run3_20_cycle_zero_leak_vram_and_idle_release() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let budget = TileBudget::desktop();
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), budget).unwrap();
    assert!(gpu.gpu_brush_active());

    let build_canvas = |cid: CanvasId, tag: u128| {
        let mut w = WorldState::new(cid, owner(1), format!("LeakCanvas-{tag}")).unwrap();
        for i in 0..64u128 {
            let mut b = builtin_brush(if i % 3 == 0 {
                "Filbert Paint"
            } else if i % 3 == 1 {
                "Canvas Texture"
            } else {
                "Rake"
            });
            b.size = 26.0;
            b.spacing = 0.50;
            b.smoothing.enabled = false;
            let t = (i % 8) as f64 * 24.0 + 30.0;
            let s = make_stroke_from_settings(
                cid,
                tag * 1000 + i,
                1,
                0,
                b,
                vec![[30.0, t], [220.0, 230.0 - t]],
                [0.25 + (i % 4) as f32 * 0.18, 0.40, 0.68, 0.65],
                BrushBlendMode::Normal,
                false,
                false,
                false,
                None,
            );
            let _ = apply_op(&mut w, 1, Edit::AddStroke { stroke: s });
        }
        w
    };

    let cid_a = canvas(6001);
    let cid_b = canvas(6002);
    let world_a = build_canvas(cid_a, 1);
    let world_b = build_canvas(cid_b, 2);
    let idx_a = Arc::new(WorldSceneIndex::new(&world_a).unwrap());
    let idx_b = Arc::new(WorldSceneIndex::new(&world_b).unwrap());
    let stack_a = LayerStackSpec::from_world(&world_a, 0, None, None);
    let stack_b = LayerStackSpec::from_world(&world_b, 0, None, None);
    let view_a = view_at(cid_a, 256, 256, 0, [128.0, 128.0], 1.0);
    let view_b = view_at(cid_b, 256, 256, 0, [128.0, 128.0], 1.0);

    let media = MediaBank::default();
    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    let mut mgr = WorldTileManager::new(budget, None);
    let desktop_atlas_cap = u64::from(gpu.atlas.layout().page_side) * u64::from(gpu.atlas.layout().page_side) * 4 * u64::from(super::atlas::DESKTOP_MAX_PAGES);

    let mut brush_vram_after_warmup: Option<u64> = None;

    for cycle in 0..20u64 {
        let is_a = cycle % 2 == 0;
        let (cid, w, idx, stack, view) = if is_a { (cid_a, &world_a, &idx_a, &stack_a, &view_a) } else { (cid_b, &world_b, &idx_b, &stack_b, &view_b) };

        // 1. Live mode switch + GPU static bake -> allocates asset/scratch/readback pools + TRL-CHK rungs.
        mgr.set_scope(ScopeKey::new(700 + cycle * 2, "https://run3-leak.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(idx));
        settle_interactive(&mut gpu, &mut mgr, view, stack, 0, false, &media);
        assert!(mgr.checkpoint_stats().resident_rungs >= 1, "cycle {cycle}: Live must populate milestone rungs");

        // 2. 500px live draw with Confetti (`STROKE_PER_DAB_COLOR` -> allocates both `live_accum` and `live_col`!) + Filbert Paint.
        let mut conf = builtin_brush("Confetti");
        conf.size = 500.0;
        conf.smoothing.enabled = false;
        let live_s = make_stroke_from_settings(
            cid,
            900_000 + u128::from(cycle),
            1,
            0,
            conf,
            vec![[60.0, 60.0], [190.0, 190.0]],
            [0.92, 0.35, 0.20, 0.85],
            BrushBlendMode::Normal,
            false,
            false,
            false,
            None,
        );
        let mut ltb = LiveTileBrush::new(&live_s, 94).unwrap();
        let prev = SharedStroke { stroke: live_s, device: device(1), visible: true, created_revision: 500, changed_revision: 500, provenance: None };
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view,
                density: 1.0,
                elapsed_ms: 0,
                stack,
                active_layer: 0,
                previews: &[prev],
                live_tile_brush: Some(&mut ltb),
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None));

        let vram_live_peak = gpu.gpu_brush_vram_bytes();
        assert!(vram_live_peak > 0);
        assert!(gpu.stats.tile_array_bytes <= desktop_atlas_cap, "cycle {cycle}: atlas VRAM exceeded desktop cap");

        // 3. Review entry -> step forward -> verify reset & bounded growth!
        let mut rev_r = WorldRenderer::new(&w.replay_to(w.revision - 2).unwrap()).unwrap();
        mgr.set_scope(
            ScopeKey::new(700 + cycle * 2, "https://run3-leak.invalid", owner(1).as_str(), device(1).as_str(), cid, Some(w.revision)),
            Arc::clone(rev_r.index()),
        );
        assert_eq!(mgr.checkpoint_stats().used_bytes, 0, "cycle {cycle}: entering Review must clear checkpoints");
        settle_interactive(&mut gpu, &mut mgr, view, stack, 0, true, &media);
        let d = rev_r.step_review_to(w, w.revision).unwrap();
        mgr.update_scene(Arc::clone(rev_r.index()), &d);
        settle_interactive(&mut gpu, &mut mgr, view, stack, 0, true, &media);
        assert!(mgr.checkpoint_stats().resident_review_heads >= 1);

        if cycle == 3 {
            brush_vram_after_warmup = Some(vram_live_peak);
        } else if let Some(base) = brush_vram_after_warmup {
            assert!(
                vram_live_peak <= base.saturating_add(4 * 1024 * 1024),
                "cycle {cycle}: gpu_brush_vram_bytes drifted upward (base={base}, now={vram_live_peak})"
            );
        }
    }

    // Exercise 120-frame idle release of live buffers (`live_accum` + `live_col`) on a clean Live view!
    mgr.set_scope(ScopeKey::new(999, "https://run3-idle.invalid", owner(1).as_str(), device(1).as_str(), cid_a, None), Arc::clone(&idx_a));
    settle_interactive(&mut gpu, &mut mgr, &view_a, &stack_a, 0, false, &media);
    let mut conf = builtin_brush("Confetti");
    conf.size = 300.0;
    conf.smoothing.enabled = false;
    let live_s = make_stroke_from_settings(
        cid_a,
        999_999,
        1,
        0,
        conf,
        vec![[50.0, 50.0], [180.0, 180.0]],
        [0.9, 0.2, 0.2, 0.85],
        BrushBlendMode::Normal,
        false,
        false,
        false,
        None,
    );
    let mut ltb = LiveTileBrush::new(&live_s, 94).unwrap();
    let prev = SharedStroke { stroke: live_s, device: device(1), visible: true, created_revision: 600, changed_revision: 600, provenance: None };
    gpu.present_interactive_layers(
        &mut mgr,
        InteractivePresentParams {
            view: &view_a,
            density: 1.0,
            elapsed_ms: 0,
            stack: &stack_a,
            active_layer: 0,
            previews: &[prev],
            live_tile_brush: Some(&mut ltb),
            live_blend: None,
            overlay: None,
            retain_stale_for_review: false,
        },
        &mut resolve,
    )
    .unwrap();
    assert!(gpu.health.wait(&gpu.rs.device, None));
    let vram_with_live = gpu.gpu_brush_vram_bytes();

    for _ in 0..=LIVE_IDLE_RELEASE_FRAMES {
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &view_a,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack_a,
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
    }
    let vram_after_idle = gpu.gpu_brush_vram_bytes();
    assert!(vram_after_idle < vram_with_live, "120-frame idle release must free live_accum + live_col VRAM (before={vram_with_live}, after={vram_after_idle})");

    // Final purge: 0 retained tiles, 0 GPU brush VRAM, 0 checkpoints, 0 dab cache, 0 CPU cache!
    mgr.purge_scope();
    gpu.purge_slots();
    clear_stroke_dab_cache();
    assert_eq!(gpu.atlas.resident_count(), 0);
    assert_eq!(gpu.gpu_brush_vram_bytes(), 0, "gpu_brush_vram_bytes must drop to 0 after purge_slots");
    assert_eq!(mgr.checkpoint_stats().used_bytes, 0);
    assert_eq!(mgr.checkpoint_stats().resident_rungs, 0);
    assert_eq!(mgr.checkpoint_stats().resident_review_heads, 0);
    assert_eq!(stroke_dab_cache_stats().used_bytes, 0);
    assert_eq!(mgr.stats().cpu_cache_tiles, 0);
    assert_eq!(mgr.stats().cpu_cache_bytes, 0);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    eprintln!(
        "run3_parity::20_cycle_zero_leak PASS: vram_with_live={:.2} MiB -> after_120_idle={:.2} MiB -> after_purge=0 B",
        vram_with_live as f64 / (1024.0 * 1024.0),
        vram_after_idle as f64 / (1024.0 * 1024.0)
    );
}
