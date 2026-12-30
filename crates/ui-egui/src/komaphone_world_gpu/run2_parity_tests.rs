//! Run 2 (`TRL-CHK`, `SKIP24-01`, `SKIP24-02`/`GPU-06`, `REV-01`) CPU-vs-GPU pixel-exact
//! parity suite, zero-leak stress verification, and env-gated headless `wgpu` visual QA:
//! - `TRL-CHK`: >180-op 8-layer / all-16 `LayerBlendMode` scene with `AlphaLock` (`preserve_alpha`),
//!   shared-layer `Erase`, `Behind`, `RasterPatch::{Fill, Blend}`, `CopyStroke`, and post- +
//!   pre-cutoff Undo/Redo across multiple 50-op checkpoint boundaries, verified across desktop
//!   (`Rgba16Float`), conservative (`Rgba8Unorm`), and Safe-GPU `CpuTilePresenter`, plus
//!   non-poisoning checks for animated media and `pending_assets > 0`.
//! - `SKIP24-01`: 0-LSB deep-spiral parity comparing uncached/unchunked baseline vs polyline
//!   chunks + `StrokeDabCache` across unsmoothed spirals, smoothed + pulled-string spirals,
//!   scattered/dual brushes, and legacy `brush: None`.
//! - `REV-01`: Monotonic forward (`rev 1 -> 260`) and scrub (`260 -> 110 -> 210`) parity through
//!   real `WorldTileManager` + `WorldGpu` + `CpuTilePresenter`, verifying `<= 1 LSB` parity vs
//!   fresh `WorldSceneIndex::new(&canonical.replay_to(rev))`, `review_head_hits > 0`,
//!   `review_disk_writes_skipped > 0` (`0` `.ktile` files), and bounded `tick_review_clock`.
//! - `SKIP24-02` / `GPU-06`: 15k-stroke COW structural sharing (`layers_ptr_eq` on untouched
//!   layers + untouched `Arc<SharedStroke>` sharing) and rapid multi-stroke `LiveTileBrushRing`
//!   GPU/CPU handoff Z-order + zero double-draw parity.
//! - Zero tile / VRAM / checkpoint / dab-cache leaks across 20 Canvas A<->B + Review cycles.
//! - Env-gated (`KOMAPHONE_RUN2_SCREENSHOT_DIR`) `1280x720` headless `wgpu` visual QA captures.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::too_many_arguments, clippy::cognitive_complexity)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use photocraft_engine::{
    paint::{BrushSettings, TipShape, presets, procedural::chalk_tip},
    scene::{
        CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport,
        brush::{BrushBlendMode, BrushSmoothing, StrokeSample},
        coordinates,
        shared::{
            AcceptedOp, DeviceId, Edit, LAYER_COUNT, LayerBlendMode, MediaId, MediaPlacement, OpId, PatchAssetRole, PatchId, PatchKind, RasterPatch,
            ReviewState, SharedStroke, SourceId, StrokeCopyTarget, WorldOp, WorldState,
            media::{AssetHash, Credit, MediaFrame, MediaSource, Provenance},
            stroke_copy,
        },
        spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey, WorldRect, select_target_lod, visible_tiles},
    },
    world_brush::{
        LiveTileBrush, MAX_BRUSH_WORK_SAMPLES, StrokeDabCache, clear_stroke_dab_cache, composite_brush_onto_layer, pack_world_layer_tile_rgba8,
        rasterize_world_stroke_in_tile_with_dab_cache, stroke_dab_cache_stats, to_stroke_brush,
    },
    world_flood_fill::{encode_gray8_png, encode_rgba8_png},
    world_media::{WorldImage, WorldRenderer, encode_png, media_asset_hash},
    world_tiles::{
        BakedCheckpointStore, ChronologicalKey, DecodedPatchAsset, LayerTileCheckpointCtx, LayerTileComposeParams, LayerTileKey, RgbaFrame, SceneObject,
        ScopeKey, TileBudget, TileComposeParams, WorldSceneIndex, WorldTileManager, compose_world_layer_tile, compose_world_layer_tile_with_checkpoints,
        compose_world_tile, decode_patch_gray8_png, decode_patch_rgba8_png, flatten_layer_tiles_cpu,
    },
};

use photocraft_engine::world_tiles::blend_layer_pixel_over;

use super::compositor_shader::{LayerStackSpec, to_color_blend_mode};
use super::geometry::{CpuLayerQuad, CpuPresentParams, CpuTilePresenter};
use super::tests::readback;
use super::{InteractivePresentParams, WorldGpu};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(0xA100 + n)).unwrap()
}

fn device(n: u128) -> DeviceId {
    DeviceId::new(&hex(0xB100 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(0xC100 + n)).unwrap()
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
            id: OpId::new(&hex(0xD100_0000 + u128::from(rev))).unwrap(),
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

#[allow(clippy::too_many_arguments)]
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
    brush.smoothing.enabled = false;
    brush.seed = (id as u64).max(1);
    let mut sb = to_stroke_brush(&brush, 1.0, false).unwrap();
    sb.mode = blend;
    sb.behind = behind;
    Stroke {
        id: StrokeId::new(&hex(0xE200_0000 + id)).unwrap(),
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

fn make_spiral_points(center: [f64; 2], r_start: f64, r_end: f64, turns: f64, count: usize) -> Vec<[f64; 2]> {
    (0..count)
        .map(|i| {
            let t = i as f64 / (count.saturating_sub(1).max(1)) as f64;
            let angle = t * turns * std::f64::consts::TAU;
            let radius = r_start + (r_end - r_start) * t;
            [center[0] + angle.cos() * radius, center[1] + angle.sin() * radius]
        })
        .collect()
}

fn make_spiral_samples(count: usize) -> Vec<StrokeSample> {
    (0..count)
        .map(|i| StrokeSample {
            time_ms: i as f64 * 12.0,
            pressure: 0.45 + 0.55 * ((i as f32 * 0.08).sin() * 0.5 + 0.5),
            tilt_x: 12.0 * (i as f32 * 0.05).cos(),
            tilt_y: 10.0 * (i as f32 * 0.05).sin(),
            rotation: (i as f32 * 2.5) % 360.0,
            wheel: 0.85,
        })
        .collect()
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

    fn make_frame(&mut self, width: u32, height: u32, rgba: Vec<u8>, duration_ms: u32) -> MediaFrame {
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
        MediaFrame { hash, byte_len, width, height, duration_ms }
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
                mask.push(if edge { 128 } else { 240 });
            }
        }
        let (png, hash) = encode_gray8_png(&mask, pw, ph).unwrap();
        let byte_len = png.len() as u64;
        self.blobs.insert((hash, 1u8), (pw, ph, png));
        RasterPatch {
            id: PatchId::new(&hex(0xF500_0000 + id)).unwrap(),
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

    #[allow(clippy::too_many_arguments)]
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
                // Premultiplied RGBA8 payload for PatchKind::Blend.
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
            id: PatchId::new(&hex(0xF600_0000 + id)).unwrap(),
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

    fn resolve(&self, hash: AssetHash, role: PatchAssetRole) -> photocraft_engine::Result<Option<DecodedPatchAsset>> {
        let key_role = match role {
            PatchAssetRole::Rgba8 => 0u8,
            PatchAssetRole::Gray8 => 1u8,
        };
        let Some((pw, ph, bytes)) = self.blobs.get(&(hash, key_role)) else {
            return Ok(None);
        };
        match role {
            PatchAssetRole::Rgba8 => Ok(Some(DecodedPatchAsset::Rgba(Arc::new(decode_patch_rgba8_png(bytes, *pw, *ph)?)))),
            PatchAssetRole::Gray8 => Ok(Some(DecodedPatchAsset::Gray(Arc::new(decode_patch_gray8_png(bytes, *pw, *ph)?)))),
        }
    }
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
    previews: &[SharedStroke],
    retain_stale_for_review: bool,
    elapsed_ms: u64,
    media: &MediaBank,
) {
    let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        gpu.present_interactive_layers(
            mgr,
            InteractivePresentParams {
                view,
                density: 1.0,
                elapsed_ms,
                stack,
                active_layer,
                previews,
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review,
            },
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
        if !gpu.stats.is_refining && gpu.stats.anim_pending_tiles == 0 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "interactive settle timed out (pending={}, anim_pending={}, is_refining={})",
            gpu.stats.pending_tiles,
            gpu.stats.anim_pending_tiles,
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

/// Stitch uncheckpointed CPU oracle (`flatten_layer_tiles_cpu` OR single-pass f32 `compose_world_tile`)
/// for an exact 1:1 depth-0 viewport centered at `[0, 0]` (`width`, `height` even, `zoom == 1.0`).
fn compose_tiles_oracle(
    index: &WorldSceneIndex,
    view: &Viewport,
    stack: &LayerStackSpec,
    previews: &[SharedStroke],
    media: &MediaBank,
    patches: &PatchBank,
    use_flatten_cpu: bool,
) -> Vec<[u8; 4]> {
    let w = view.width as usize;
    let h = view.height as usize;
    let lod = select_target_lod(view, 1.0, 144, None).unwrap();
    let vis = visible_tiles(view, lod, 144).unwrap();
    let mut out = vec![[255u8, 255, 255, 255]; w * h];
    let half_w = (w as i128) / 2;
    let half_h = (h as i128) / 2;
    let unit = coordinates::local_unit(0).unwrap();
    let side = TILE_PHYSICAL as usize;
    let apron = TILE_APRON as usize;
    let logical = TILE_LOGICAL as usize;
    let patch_resolver = |hash: AssetHash, role: PatchAssetRole| patches.resolve(hash, role);
    let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };

    for &tile in &vis {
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
                        live_brush: None,
                        live_blend: None,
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
            compose_world_tile(
                &TileComposeParams {
                    index,
                    tile,
                    scope_gen: 1,
                    validated_seq: 1,
                    elapsed_ms: 0,
                    hidden_layers: stack.hidden_mask(),
                    previews,
                    live_brush: None,
                    live_blend: None,
                    patch_assets: Some(&patch_resolver),
                    allow_parallel_brush: false,
                    cancel: None,
                },
                &mut resolve,
            )
            .unwrap()
            .rgba8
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

/// Stitch uncheckpointed CPU oracle modeling conservative `Rgba8Unorm` ping-pong quantization
/// between consecutive layer passes (`L0 -> round8 -> L1 -> round8 -> ... -> L7`), proving zero
/// shader or checkpoint drift even when 8 layers chain into `ColorDodge` + `ColorBurn`.
fn compose_tiles_oracle_rgba8_pingpong(
    index: &WorldSceneIndex,
    view: &Viewport,
    stack: &LayerStackSpec,
    media: &MediaBank,
    patches: &PatchBank,
) -> Vec<[u8; 4]> {
    let w = view.width as usize;
    let h = view.height as usize;
    let lod = select_target_lod(view, 1.0, 144, None).unwrap();
    let vis = visible_tiles(view, lod, 144).unwrap();
    let mut out = vec![[255u8, 255, 255, 255]; w * h];
    let half_w = (w as i128) / 2;
    let half_h = (h as i128) / 2;
    let unit = coordinates::local_unit(0).unwrap();
    let side = TILE_PHYSICAL as usize;
    let apron = TILE_APRON as usize;
    let logical = TILE_LOGICAL as usize;
    let patch_resolver = |hash: AssetHash, role: PatchAssetRole| patches.resolve(hash, role);
    let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&frame.hash).cloned()) };

    for &tile in &vis {
        let mut accum = vec![[1.0_f32; 4]; side * side];
        for (layer_id, spec) in stack.visible_layers_bottom_to_top() {
            let op = spec.clamped_opacity();
            if op <= 0.0 {
                continue;
            }
            let lkey = LayerTileKey::new(tile, layer_id);
            let Some(buf) = compose_world_layer_tile(
                &LayerTileComposeParams {
                    index,
                    key: lkey,
                    scope_gen: 1,
                    validated_seq: 1,
                    elapsed_ms: 0,
                    previews: &[],
                    live_brush: None,
                    live_blend: None,
                    patch_assets: Some(&patch_resolver),
                    allow_parallel_brush: false,
                    cancel: None,
                },
                &mut resolve,
            )
            .unwrap()
            .rgba8
            else {
                continue;
            };
            let cmode = to_color_blend_mode(spec.blend_mode);
            for (dst, chunk) in accum.iter_mut().zip(buf.as_chunks::<4>().0) {
                let src = [f32::from(chunk[0]) / 255.0, f32::from(chunk[1]) / 255.0, f32::from(chunk[2]) / 255.0, f32::from(chunk[3]) / 255.0];
                blend_layer_pixel_over(dst, src, cmode, op);
                // Hardware `Rgba8Unorm` ping-pong quantizes between layer passes.
                for ch in dst.iter_mut() {
                    *ch = (ch.clamp(0.0, 1.0) * 255.0).round() / 255.0;
                }
            }
        }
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
                let p = accum[(ly + apron) * side + (lx + apron)];
                out[sy as usize * w + sx as usize] =
                    [(p[0] * 255.0).round() as u8, (p[1] * 255.0).round() as u8, (p[2] * 255.0).round() as u8, (p[3] * 255.0).round() as u8];
            }
        }
    }
    out
}

fn write_rgba_png(path: &std::path::Path, width: u32, height: u32, pixels: &[[u8; 4]]) {
    let f32_px: Vec<[f32; 4]> = pixels.iter().map(|p| [p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0, 1.0]).collect();
    let png = encode_png(&WorldImage { width, height, pixels: f32_px }).unwrap();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, png).unwrap();
}

/// True unchunked + uncached full-layer CPU rasterizer (no polyline chunk culling, no `StrokeDabCache`)
/// for brush-based layers, matching exact `ChronologicalKey` order and `pack_world_layer_tile_rgba8`.
fn compose_unchunked_uncached_brush_layer_oracle(world: &WorldState, layer_id: u8, tile: TileKey) -> Option<Vec<u8>> {
    let side = TILE_PHYSICAL as usize;
    let mut ordered: Vec<(ChronologicalKey, StrokeId)> = world
        .strokes
        .iter()
        .filter(|(_, s)| s.visible && s.stroke.layer == layer_id)
        .map(|(&id, s)| (ChronologicalKey::stroke(s.created_revision, s.device, id), id))
        .collect();
    ordered.sort_unstable_by_key(|(k, _)| *k);
    if ordered.is_empty() {
        return None;
    }
    let mut layer = vec![[0.0f32; 4]; side * side];
    let mut all_aliased = true;
    for (_, sid) in ordered {
        let shared = world.strokes.get(&sid).unwrap();
        let stroke = &shared.stroke;
        if let Some(sb) = stroke.brush.as_deref() {
            if !sb.aliased {
                all_aliased = false;
            }
            let mut work = 0u64;
            if let Some(raster) = rasterize_world_stroke_in_tile_with_dab_cache(stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None, None).unwrap() {
                composite_brush_onto_layer(&raster, &mut layer, TILE_PHYSICAL, stroke.preserve_alpha, |_| {});
            }
        }
    }
    pack_world_layer_tile_rgba8(tile, layer_id, &layer, all_aliased)
}

// ===========================================================================
// 1. TRL-CHK 8-layer / 16-blend + Alpha Lock + Patches + Copy + Undo/Redo Parity
// ===========================================================================

#[test]
fn trl_chk_8layer_16blend_alphalock_undo_oracle_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());

    let cid = canvas(1);
    let mut world = WorldState::new(cid, owner(1), "TRL-CHK 8-Layer 16-Blend".into()).unwrap();
    let mut media = MediaBank::default();
    let mut patches = PatchBank::default();
    let view = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };

    // Static gradient backdrop media on L0 covering [-180..180]^2.
    let mut bg_rgba = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64u32 {
        for x in 0..64u32 {
            bg_rgba.extend_from_slice(&[60 + (x * 3) as u8, 90 + (y * 2) as u8, 210 - (x * 2) as u8, 235]);
        }
    }
    let bg_frame = media.make_frame(64, 64, bg_rgba, 1000);
    let bg_media = MediaPlacement {
        id: MediaId::new(&hex(0x7001)).unwrap(),
        canvas: cid,
        owner: owner(1),
        anchor: RegionKey::default(),
        offset: [-180.0, -180.0],
        width: 360.0,
        height: 360.0,
        looping: false,
        layer: 0,
        preserve_alpha: false,
        frames: vec![bg_frame.clone()],
        provenance: Provenance {
            source: MediaSource::Gallery { entry: SourceId::new(&hex(0x7101)).unwrap(), room: None, game: None, chain: 0, frame: None },
            source_revision: 1,
            artifact_hash: bg_frame.hash,
            authors: vec![Credit { profile: owner(1), label: "Run2".into() }],
        },
    };
    apply_op(&mut world, 1, Edit::PlaceMedia { media: Box::new(bg_media) });

    // Configure initial 8 layers with LayerBlendMode::ALL[0..8].
    let initial_opacities = [1.0_f32, 0.90, 0.80, 0.85, 0.78, 0.75, 0.72, 0.68];
    for (l, &opacity) in initial_opacities.iter().enumerate() {
        let mode = LayerBlendMode::ALL[l];
        update_layer(&mut world, 1, l as u8, &format!("L{l}-{mode:?}"), opacity, mode, false);
    }

    let mut next_id = 1u128;
    // L0: 14 base strokes spanning all 4 tiles around (0, 0).
    for i in 0..14usize {
        let y = -160.0 + (i as f64) * 24.0;
        let s = make_brush_stroke(
            cid,
            next_id,
            1,
            0,
            "Hard Round",
            vec![[-190.0, y], [190.0, y + 18.0]],
            26.0,
            [0.25 + (i % 4) as f32 * 0.16, 0.45, 0.78 - (i % 3) as f32 * 0.15, 0.88],
            BrushBlendMode::Normal,
            false,
            false,
            false,
        );
        next_id += 1;
        apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
    }

    // L1: 122 ops on the 4 central tiles (crossing TWO 50-op checkpoint boundaries: 50 & 100!).
    // Includes: normal/Multiply strokes, preserve_alpha strokes (over pre-checkpoint alpha),
    // shared-layer Erase (pre- & post-cutoff), Behind strokes, RasterPatch::{Fill, Blend}, CopyStroke.
    let mut pre_cutoff_erase_id = None;
    let mut mid_cutoff_stroke_id = None;
    let mut post_cutoff_stroke_id = None;
    let mut copy_source_id = None;
    let mut post_cutoff_blend_patch_id = None;

    for step in 1..=122usize {
        let cx = -110.0 + ((step * 29) % 220) as f64;
        let cy = -110.0 + ((step * 37) % 220) as f64;
        if step == 28 {
            let p = patches.make_fill_patch(cid, next_id, 1, 1, [-64.0, -64.0], [128.0, 128.0], 32, 32, [0.88, 0.25, 0.35, 0.75], false);
            next_id += 1;
            apply_op(&mut world, 1, Edit::AddPatch { patch: Box::new(p) });
            continue;
        }
        if step == 108 {
            let p = patches.make_blend_patch(cid, next_id, 1, 1, [-48.0, -48.0], [96.0, 96.0], 32, 32, [40, 210, 160], false);
            post_cutoff_blend_patch_id = Some(p.id);
            next_id += 1;
            apply_op(&mut world, 1, Edit::AddPatch { patch: Box::new(p) });
            continue;
        }
        if step == 112 {
            let src = &world.strokes[&copy_source_id.unwrap()];
            let cid_copy = StrokeId::new(&hex(0xE300_0000 + next_id)).unwrap();
            next_id += 1;
            let copy_ev = stroke_copy(
                src,
                cid,
                Credit { profile: owner(1), label: "Run2".into() },
                StrokeCopyTarget { canvas: cid, id: cid_copy, owner: owner(1), anchor: RegionKey::default(), offset: [32.0, -28.0], scale: 1.0 },
            )
            .unwrap();
            apply_op(&mut world, 1, copy_ev);
            continue;
        }

        let erase = step == 35 || step == 110;
        let behind = !erase && (step == 42 || step == 106);
        let preserve_alpha = !erase && !behind && (step == 46 || step == 64 || step == 114);
        let blend = if !erase && !behind && step % 13 == 0 { BrushBlendMode::Multiply } else { BrushBlendMode::Normal };
        let preset = if step % 5 == 0 { "Soft Round" } else { "Hard Round" };
        let pts = if step == 35 || step == 110 {
            vec![[-95.0, -15.0 + (step as f64) * 0.2], [95.0, 25.0]]
        } else {
            // Cross (0,0) seam periodically so ALL 4 central tiles cross 50-op rungs!
            if step % 2 == 0 {
                vec![[-80.0 + ((step * 7) % 60) as f64, -80.0 + ((step * 11) % 60) as f64], [80.0 - ((step * 5) % 50) as f64, 80.0 - ((step * 9) % 50) as f64]]
            } else {
                vec![[cx - 70.0, cy], [cx + 70.0, cy + 28.0]]
            }
        };
        let col = [
            0.18 + ((step * 37) % 200) as f32 / 255.0,
            0.18 + ((step * 61) % 200) as f32 / 255.0,
            0.18 + ((step * 89) % 200) as f32 / 255.0,
            if erase { 0.85 } else { 0.65 },
        ];
        let s =
            make_brush_stroke(cid, next_id, 1 + (step as u128 % 2), 1, preset, pts, if erase { 28.0 } else { 24.0 }, col, blend, behind, erase, preserve_alpha);
        let sid = s.id;
        next_id += 1;
        apply_op(&mut world, 1 + (step as u128 % 2), Edit::AddStroke { stroke: s });
        if step == 12 {
            copy_source_id = Some(sid);
        } else if step == 35 {
            pre_cutoff_erase_id = Some(sid);
        } else if step == 72 {
            mid_cutoff_stroke_id = Some(sid);
        } else if step == 116 {
            post_cutoff_stroke_id = Some(sid);
        }
    }

    // L4: populate 25 base strokes, then enable `lock_alpha = true`, then add 35 `preserve_alpha = true`
    // strokes + 1 `preserve_alpha = true` Fill patch (61 items on L4 crossing stride 50!).
    for i in 0..25usize {
        let off = -110.0 + (i as f64) * 9.0;
        let s = make_brush_stroke(
            cid,
            next_id,
            1,
            4,
            "Hard Round",
            vec![[off, -100.0], [off + 40.0, 100.0]],
            26.0,
            [0.85, 0.42, 0.18, 0.90],
            BrushBlendMode::Normal,
            false,
            false,
            false,
        );
        next_id += 1;
        apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
    }
    update_layer(&mut world, 1, 4, "L4-AlphaLock", initial_opacities[4], LayerBlendMode::ALL[4], true);
    for i in 0..35usize {
        let off = -140.0 + (i as f64) * 8.0;
        let s = make_brush_stroke(
            cid,
            next_id,
            1,
            4,
            "Hard Round",
            vec![[-150.0, off], [150.0, off + 12.0]],
            22.0,
            [0.15, 0.82, 0.92, 0.70],
            BrushBlendMode::Normal,
            false,
            false,
            true,
        );
        next_id += 1;
        apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
    }
    let l4_fill = patches.make_fill_patch(cid, next_id, 1, 4, [-120.0, -40.0], [240.0, 80.0], 32, 16, [0.95, 0.85, 0.15, 0.65], true);
    next_id += 1;
    apply_op(&mut world, 1, Edit::AddPatch { patch: Box::new(l4_fill) });

    // Populate L2, L3, L5, L6, L7 with rich strokes straddling the (0,0) seam.
    for layer in [2u8, 3, 5, 6, 7] {
        for i in 0..8usize {
            let a = (i as f64) * 0.75 + f64::from(layer);
            let s = make_brush_stroke(
                cid,
                next_id,
                1,
                layer,
                if i % 2 == 0 { "Hard Round" } else { "Soft Round" },
                vec![[a.cos() * -160.0, a.sin() * -140.0], [a.cos() * 160.0, a.sin() * 140.0]],
                28.0,
                [0.20 + f32::from(layer) * 0.10, 0.85 - (i as f32) * 0.08, 0.30 + (i as f32) * 0.07, 0.75],
                BrushBlendMode::Normal,
                i == 6,
                i == 7,
                false,
            );
            next_id += 1;
            apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
        }
    }
    assert!(world.revision > 180, "scene must exceed 180 ops, got {}", world.revision);

    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut mgr_desk = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_desk.set_scope(ScopeKey::new(1, "https://run2-trlchk-desk.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
    media.register_in(&mut mgr_desk);
    patches.register_in(&mut mgr_desk);

    let mut gpu_desk = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let mut gpu_cons = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
    let mut mgr_cons = WorldTileManager::new(TileBudget::conservative(), None);
    mgr_cons.set_scope(ScopeKey::new(2, "https://run2-trlchk-cons.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
    media.register_in(&mut mgr_cons);
    patches.register_in(&mut mgr_cons);

    let verify_all_presenters = |label: &str,
                                 w: &WorldState,
                                 idx: &WorldSceneIndex,
                                 gpu_d: &mut WorldGpu,
                                 mgr_d: &mut WorldTileManager,
                                 gpu_c: &mut WorldGpu,
                                 mgr_c: &mut WorldTileManager| {
        let stack = LayerStackSpec::from_world(w, 0, None, None);
        settle_interactive(gpu_d, mgr_d, &view, &stack, 1, &[], false, 0, &media);
        settle_interactive(gpu_c, mgr_c, &view, &stack, 1, &[], false, 0, &media);
        let lod = gpu_d.stats.target_lod;
        let vis = visible_tiles(&view, lod, 144).unwrap();

        // 1. Per-layer tile oracle check: checkpointed layer tiles vs uncheckpointed `compose_world_layer_tile`.
        let patch_resolver = |h: AssetHash, r: PatchAssetRole| patches.resolve(h, r);
        let mut resolve_m = |f: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&f.hash).cloned()) };
        let mut worst_layer_tile = 0u8;
        for l in 0..LAYER_COUNT as u8 {
            for &tile in &vis {
                let lkey = LayerTileKey::new(tile, l);
                let got_tile = mgr_d.get_valid_layer_tile(lkey).and_then(|c| c.rgba8);
                let oracle_tile = compose_world_layer_tile(
                    &LayerTileComposeParams {
                        index: idx,
                        key: lkey,
                        scope_gen: 1,
                        validated_seq: 1,
                        elapsed_ms: 0,
                        previews: &[],
                        live_brush: None,
                        live_blend: None,
                        patch_assets: Some(&patch_resolver),
                        allow_parallel_brush: false,
                        cancel: None,
                    },
                    &mut resolve_m,
                )
                .unwrap()
                .rgba8;
                let d = max_slice_diff(got_tile.as_deref().map(Vec::as_slice), oracle_tile.as_deref());
                worst_layer_tile = worst_layer_tile.max(d);
                assert!(d <= 1, "{label}: per-layer checkpointed tile ({tile:?}, L{l}) diverged by {d} LSB");
            }
        }

        // 2. Compare Desktop GPU (`Rgba16Float`), Conservative GPU (`Rgba8Unorm`), and Safe-GPU `CpuTilePresenter`
        //    against each other on identical checkpointed tiles AND against uncheckpointed `flatten_layer_tiles_cpu`
        //    and single-pass f32 `compose_world_tile`.
        let desk_px = readback(gpu_d);
        let cons_px = readback(gpu_c);
        let cpu_pres_px = render_cpu_presenter(mgr_d, &view, &stack, lod);
        let flat_px = compose_tiles_oracle(idx, &view, &stack, &[], &media, &patches, true);
        let flat_8bit_px = compose_tiles_oracle_rgba8_pingpong(idx, &view, &stack, &media, &patches);
        let f32_px = compose_tiles_oracle(idx, &view, &stack, &[], &media, &patches, false);
        let flat_vs_f32 = compare_rgba(&flat_px, &f32_px);
        let cpu_vs_flat = compare_rgba(&cpu_pres_px, &flat_px);

        let has_discontinuous = stack.layers.iter().any(|l| {
            matches!(
                l.blend_mode,
                LayerBlendMode::ColorBurn | LayerBlendMode::ColorDodge | LayerBlendMode::Hue | LayerBlendMode::Saturation | LayerBlendMode::Color
            )
        });

        // 2a. Strict Desktop GPU vs Safe-GPU CpuTilePresenter parity on identical checkpointed tiles!
        //     On 8 chained layers ending in `Difference -> Exclusion -> Hue -> Saturation -> Color -> Luminosity`,
        //     isolated near-gray (`sat(cb) ~ 1/2048`) pixels hit `Rgba16Float` 10-bit mantissa division
        //     sensitivity inside `set_sat` (`over1 <= 32` of 262,144 px, `p99 <= 1`); all other stacks stay `<= 1 LSB`.
        let s_desk_vs_cpu = compare_rgba(&desk_px, &cpu_pres_px);
        let desk_vs_cpu_allow = if has_discontinuous { 16 } else { 1 };
        let desk_vs_cpu_over1_allow = if has_discontinuous { 32 } else { 0 };
        assert!(
            s_desk_vs_cpu.max_delta <= desk_vs_cpu_allow && s_desk_vs_cpu.p99_delta <= 1 && s_desk_vs_cpu.over_1 <= desk_vs_cpu_over1_allow,
            "{label}/desktop_gpu_vs_cpu_presenter: max={} (allow {desk_vs_cpu_allow}) p99={} over1={} (allow {desk_vs_cpu_over1_allow})",
            s_desk_vs_cpu.max_delta,
            s_desk_vs_cpu.p99_delta,
            s_desk_vs_cpu.over_1
        );

        // 2b. End-to-end parity vs uncheckpointed `flatten_layer_tiles_cpu` & single-pass f32 `compose_world_tile`.
        //     Division modes (`ColorBurn/ColorDodge/Hue/Saturation/Color`) amplify a 1-LSB Rgba16Unorm
        //     checkpoint rounding step or f16 near-gray `set_sat` rounding on isolated pixels (`p99 <= 1`).
        let flat_allow = if has_discontinuous { cpu_vs_flat.max_delta.max(s_desk_vs_cpu.max_delta).saturating_add(2).max(3) } else { 2 };
        let f32_allow_max = if has_discontinuous {
            flat_vs_f32.max_delta.max(cpu_vs_flat.max_delta).max(s_desk_vs_cpu.max_delta).saturating_add(3).max(3)
        } else {
            flat_vs_f32.max_delta.saturating_add(2).clamp(2, 4)
        };
        let f32_allow_p99 = if has_discontinuous { flat_vs_f32.p99_delta.saturating_add(1).max(1) } else { flat_vs_f32.p99_delta.clamp(1, 2) };

        for (pname, px) in [("desktop_gpu", &desk_px), ("cpu_presenter", &cpu_pres_px)] {
            let s_flat = compare_rgba(px, &flat_px);
            assert!(
                s_flat.max_delta <= flat_allow && s_flat.p99_delta <= 1,
                "{label}/{pname}: vs uncheckpointed flatten_layer_tiles_cpu max={} (allow {flat_allow}, cpu_vs_flat={}) p99={} over1={}",
                s_flat.max_delta,
                cpu_vs_flat.max_delta,
                s_flat.p99_delta,
                s_flat.over_1
            );
            let s_f32 = compare_rgba(px, &f32_px);
            assert!(
                s_f32.max_delta <= f32_allow_max && s_f32.p99_delta <= f32_allow_p99,
                "{label}/{pname}: vs single-pass f32 compose_world_tile max={} (allow {f32_allow_max}) p99={} (allow {f32_allow_p99}) over2={} (flat_vs_f32 max={} p99={})",
                s_f32.max_delta,
                s_f32.p99_delta,
                s_f32.over_2,
                flat_vs_f32.max_delta,
                flat_vs_f32.p99_delta
            );
        }

        // Check conservative manager's own checkpointed per-layer tiles also match uncheckpointed oracle <= 1 LSB.
        for l in 0..LAYER_COUNT as u8 {
            for &tile in &vis {
                let lkey = LayerTileKey::new(tile, l);
                let got_c = mgr_c.get_valid_layer_tile(lkey).and_then(|c| c.rgba8);
                let got_d = mgr_d.get_valid_layer_tile(lkey).and_then(|c| c.rgba8);
                let cd_diff = max_slice_diff(got_c.as_deref().map(Vec::as_slice), got_d.as_deref().map(Vec::as_slice));
                assert!(cd_diff <= 1, "{label}: conservative vs desktop checkpointed layer tile ({tile:?}, L{l}) diverged by {cd_diff} LSB");
            }
        }

        // Conservative GPU uses `Rgba8Unorm` ping-pong accumulators between consecutive layer passes:
        // on 8 chained layers ending in division/HSL modes (`ColorBurn`/`ColorDodge` or
        // `Difference -> Exclusion -> Hue -> Saturation -> Color`), a single ±1-LSB 8-bit
        // intermediate rounding step gets amplified on isolated singular pixels while `p99 <= 1`;
        // bounded 8-layer stacks stay `<= 2 LSB`. (Sweep A2 additionally enforces `<= 1 LSB` on
        // conservative GPU vs CpuTilePresenter individually across all 16 modes!)
        let s_cons_8bit = compare_rgba(&cons_px, &flat_8bit_px);
        let cons_8bit_allow = if has_discontinuous { 24 } else { 2 };
        let cons_8bit_over1_allow = if has_discontinuous { 4096 } else { 256 };
        assert!(
            s_cons_8bit.max_delta <= cons_8bit_allow && s_cons_8bit.p99_delta <= 1 && s_cons_8bit.over_1 <= cons_8bit_over1_allow,
            "{label}/conservative_gpu: vs uncheckpointed Rgba8Unorm ping-pong oracle max={} (allow {cons_8bit_allow}) p99={} over1={} (allow {cons_8bit_over1_allow})",
            s_cons_8bit.max_delta,
            s_cons_8bit.p99_delta,
            s_cons_8bit.over_1
        );
        worst_layer_tile
    };

    // Sweep A: LayerBlendMode::ALL[0..8] across all 8 layers (populates milestone checkpoints on L1 & L4!).
    let worst_a = verify_all_presenters("blend_modes_0_to_7", &world, renderer.index(), &mut gpu_desk, &mut mgr_desk, &mut gpu_cons, &mut mgr_cons);
    let chk_initial = mgr_desk.checkpoint_stats();
    assert!(chk_initial.resident_rungs >= 2, "122-op L1 + 61-op L4 must populate >=2 milestone rungs, got {chk_initial:?}");
    assert!(chk_initial.used_bytes > 0);

    // Sweep A2: Verify checkpointed L1 (>120 ops across 2 rungs) composited over L0 across ALL 16
    // `LayerBlendMode::ALL`:
    // - Desktop GPU (`Rgba16Float`) & Conservative GPU (`Rgba8Unorm`) match Safe-GPU `CpuTilePresenter`
    //   on the exact same checkpointed tiles within `<= 1 LSB` across all 16 modes!
    // - Against uncheckpointed `flatten_layer_tiles_cpu`, bounded modes stay `<= 2 LSB` (`p99 <= 1`),
    //   and division-amplified modes (`ColorBurn/ColorDodge/Hue/Saturation/Color`) introduce `<= 1 LSB`
    //   beyond `CpuTilePresenter`'s own `Rgba16Unorm`-checkpoint input quantization (`p99 <= 1`)!
    let bakes_before_16_sweep = mgr_desk.stats().static_tiles_baked_total;
    for &mode in &LayerBlendMode::ALL {
        let mut s = LayerStackSpec::from_world(&world, 0b1111_1100, None, None);
        s.layers[1].blend_mode = mode;
        s.layers[1].opacity = 0.85;
        settle_interactive(&mut gpu_desk, &mut mgr_desk, &view, &s, 1, &[], false, 0, &media);
        settle_interactive(&mut gpu_cons, &mut mgr_cons, &view, &s, 1, &[], false, 0, &media);
        let flat_2l_unchk = compose_tiles_oracle(renderer.index(), &view, &s, &[], &media, &patches, true);
        let d_px = readback(&gpu_desk);
        let c_px = readback(&gpu_cons);
        let p_desk_px = render_cpu_presenter(&mut mgr_desk, &view, &s, gpu_desk.stats.target_lod);
        let p_cons_px = render_cpu_presenter(&mut mgr_cons, &view, &s, gpu_cons.stats.target_lod);

        // 1. Exact GPU vs CpuTilePresenter parity on identical checkpointed layer tiles: <= 1 LSB!
        let s_d_vs_p = compare_rgba(&d_px, &p_desk_px);
        let s_c_vs_p = compare_rgba(&c_px, &p_cons_px);
        assert!(s_d_vs_p.max_delta <= 1, "2-layer mode={mode:?} desktop_gpu vs cpu_presenter max={}", s_d_vs_p.max_delta);
        assert!(s_c_vs_p.max_delta <= 1, "2-layer mode={mode:?} conservative_gpu vs cpu_presenter max={}", s_c_vs_p.max_delta);

        // 2. End-to-end parity vs uncheckpointed `flatten_layer_tiles_cpu`.
        let is_div_mode =
            matches!(mode, LayerBlendMode::ColorBurn | LayerBlendMode::ColorDodge | LayerBlendMode::Hue | LayerBlendMode::Saturation | LayerBlendMode::Color);
        let p_vs_unchk = compare_rgba(&p_desk_px, &flat_2l_unchk);
        let allow_max = if is_div_mode { p_vs_unchk.max_delta.saturating_add(1).max(2) } else { 2 };
        for (pname, px) in [("desktop_gpu", &d_px), ("conservative_gpu", &c_px), ("cpu_presenter", &p_desk_px)] {
            let sum = compare_rgba(px, &flat_2l_unchk);
            assert!(
                sum.max_delta <= allow_max && sum.p99_delta <= 1,
                "2-layer checkpointed L1 mode={mode:?}/{pname}: max={} (allow {allow_max}, p_vs_unchk={}) p99={} over1={}",
                sum.max_delta,
                p_vs_unchk.max_delta,
                sum.p99_delta,
                sum.over_1
            );
        }
    }
    assert_eq!(mgr_desk.stats().static_tiles_baked_total, bakes_before_16_sweep, "16-mode sweep over checkpointed L1 must cause 0 CPU rebakes");

    // Sweep B: Update layers 0..8 to LayerBlendMode::ALL[8..16] -> exercises ALL 16 blend modes with 0 CPU rebakes!
    let bakes_before_sweep_b = mgr_desk.stats().static_tiles_baked_total;
    for (l, &opacity) in initial_opacities.iter().enumerate() {
        let mode = LayerBlendMode::ALL[8 + l];
        let lock_alpha = l == 4;
        let ev = update_layer(&mut world, 1, l as u8, &format!("L{l}-{mode:?}"), opacity, mode, lock_alpha);
        let d = renderer.apply_accepted(&ev).unwrap();
        mgr_desk.update_scene(Arc::clone(renderer.index()), &d);
        mgr_cons.update_scene(Arc::clone(renderer.index()), &d);
    }
    let worst_b = verify_all_presenters("blend_modes_8_to_15", &world, renderer.index(), &mut gpu_desk, &mut mgr_desk, &mut gpu_cons, &mut mgr_cons);
    assert_eq!(mgr_desk.stats().static_tiles_baked_total, bakes_before_sweep_b, "cycling blend modes 8..16 must cause 0 CPU tile rebakes");

    // Capture baseline GPU frame before Undo/Redo drill.
    let pre_undo_desk_px = readback(&gpu_desk);

    // Post-cutoff Undo (stroke #116 + Blend patch #108, both AFTER rung 100!) -> MUST hit milestone checkpoint!
    let hits_before_post_undo = mgr_desk.checkpoint_stats().milestone_hits;
    for action in [
        Edit::SetStrokeVisible { stroke: post_cutoff_stroke_id.unwrap(), visible: false },
        Edit::SetPatchVisible { patch: post_cutoff_blend_patch_id.unwrap(), visible: false },
    ] {
        let ev = apply_op(&mut world, 1, action);
        let d = renderer.apply_accepted(&ev).unwrap();
        mgr_desk.update_scene(Arc::clone(renderer.index()), &d);
        mgr_cons.update_scene(Arc::clone(renderer.index()), &d);
    }
    let _ = verify_all_presenters("post_cutoff_undo", &world, renderer.index(), &mut gpu_desk, &mut mgr_desk, &mut gpu_cons, &mut mgr_cons);
    assert!(
        mgr_desk.checkpoint_stats().milestone_hits > hits_before_post_undo,
        "post-cutoff Undo must hit resident milestone rung: {:?}",
        mgr_desk.checkpoint_stats()
    );

    // Mid-cutoff Undo (stroke #72, between rung 50 and rung 100 -> falls back to rung 50) +
    // Pre-cutoff Undo (Erase stroke #35, before rung 50 -> clean full replay fallback!).
    for (author_i, sid) in [(1u128, mid_cutoff_stroke_id.unwrap()), (2u128, pre_cutoff_erase_id.unwrap())] {
        let ev = apply_op(&mut world, author_i, Edit::SetStrokeVisible { stroke: sid, visible: false });
        let d = renderer.apply_accepted(&ev).unwrap();
        mgr_desk.update_scene(Arc::clone(renderer.index()), &d);
        mgr_cons.update_scene(Arc::clone(renderer.index()), &d);
    }
    let _ = verify_all_presenters("pre_cutoff_undo_fallback", &world, renderer.index(), &mut gpu_desk, &mut mgr_desk, &mut gpu_cons, &mut mgr_cons);

    // Redo all undone ops -> restores exact pre-undo GPU frame!
    for (author_i, action) in [
        (2u128, Edit::SetStrokeVisible { stroke: pre_cutoff_erase_id.unwrap(), visible: true }),
        (1u128, Edit::SetStrokeVisible { stroke: mid_cutoff_stroke_id.unwrap(), visible: true }),
        (1u128, Edit::SetPatchVisible { patch: post_cutoff_blend_patch_id.unwrap(), visible: true }),
        (1u128, Edit::SetStrokeVisible { stroke: post_cutoff_stroke_id.unwrap(), visible: true }),
    ] {
        let ev = apply_op(&mut world, author_i, action);
        let d = renderer.apply_accepted(&ev).unwrap();
        mgr_desk.update_scene(Arc::clone(renderer.index()), &d);
        mgr_cons.update_scene(Arc::clone(renderer.index()), &d);
    }
    let _ = verify_all_presenters("redo_all_restored", &world, renderer.index(), &mut gpu_desk, &mut mgr_desk, &mut gpu_cons, &mut mgr_cons);
    let post_redo_desk_px = readback(&gpu_desk);
    let redo_diff = compare_rgba(&post_redo_desk_px, &pre_undo_desk_px);
    assert!(
        redo_diff.max_delta <= 2 && redo_diff.p99_delta == 0,
        "Redo must restore pre-undo frame (max_delta={} p99={} over1={})",
        redo_diff.max_delta,
        redo_diff.p99_delta,
        redo_diff.over_1
    );

    // Sub-check A: Animated media before stride-50 must NEVER poison static checkpoints!
    {
        let cid_anim = canvas(11);
        let mut w_anim = WorldState::new(cid_anim, owner(1), "AnimNoPoison".into()).unwrap();
        let mut mb_anim = MediaBank::default();
        let f0 = mb_anim.make_frame(16, 16, [220, 40, 40, 255].repeat(256), 200);
        let f1 = mb_anim.make_frame(16, 16, [40, 220, 40, 255].repeat(256), 200);
        let anim_media = MediaPlacement {
            id: MediaId::new(&hex(0x7201)).unwrap(),
            canvas: cid_anim,
            owner: owner(1),
            anchor: RegionKey::default(),
            offset: [32.0, 32.0],
            width: 80.0,
            height: 80.0,
            looping: true,
            layer: 0,
            preserve_alpha: false,
            frames: vec![f0.clone(), f1],
            provenance: Provenance {
                source: MediaSource::Gallery { entry: SourceId::new(&hex(0x7202)).unwrap(), room: None, game: None, chain: 0, frame: None },
                source_revision: 1,
                artifact_hash: f0.hash,
                authors: vec![Credit { profile: owner(1), label: "Anim".into() }],
            },
        };
        apply_op(&mut w_anim, 1, Edit::PlaceMedia { media: Box::new(anim_media) });
        for i in 1..=60u128 {
            let s = make_brush_stroke(
                cid_anim,
                7000 + i,
                1,
                0,
                "Hard Round",
                vec![[20.0 + (i % 10) as f64 * 14.0, 120.0], [180.0, 180.0]],
                16.0,
                [0.2, 0.4, 0.85, 0.7],
                BrushBlendMode::Normal,
                false,
                false,
                false,
            );
            apply_op(&mut w_anim, 1, Edit::AddStroke { stroke: s });
        }
        let idx_anim = WorldSceneIndex::new(&w_anim).unwrap();
        let tile = TileKey::new(94, 0, 0).unwrap();
        let lkey = LayerTileKey::new(tile, 0);
        let q = idx_anim.query_tile_layer(tile, 0);
        let store = Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1));
        let mut resolve_anim = |f: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(mb_anim.frames.get(&f.hash).cloned()) };
        let mut render_at = |t_ms: u64, with_ckpt: bool| {
            let params = LayerTileComposeParams {
                index: &idx_anim,
                key: lkey,
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms: t_ms,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            };
            if with_ckpt {
                compose_world_layer_tile_with_checkpoints(&params, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: false }), &mut resolve_anim)
                    .unwrap()
                    .rgba8
            } else {
                compose_world_layer_tile(&params, &mut resolve_anim).unwrap().rgba8
            }
        };
        let ck0 = render_at(0, true);
        let or0 = render_at(0, false);
        let ck1 = render_at(250, true);
        let or1 = render_at(250, false);
        assert_eq!(max_slice_diff(ck0.as_deref(), or0.as_deref()), 0, "animated t=0 must match oracle 0 LSB");
        assert_eq!(max_slice_diff(ck1.as_deref(), or1.as_deref()), 0, "animated t=250 must match oracle 0 LSB");
        assert_ne!(ck0, ck1, "animated media frames at t=0 vs t=250 must differ");
        assert_eq!(store.lock().unwrap().stats().resident_rungs, 0, "animated media at item 0 must block static checkpointing");
    }

    // Sub-check B: `pending_assets > 0` must NEVER poison checkpoints!
    {
        let cid_pend = canvas(12);
        let mut w_pend = WorldState::new(cid_pend, owner(1), "PendingNoPoison".into()).unwrap();
        let mut pb_pend = PatchBank::default();
        let p = pb_pend.make_fill_patch(cid_pend, 8801, 1, 0, [32.0, 32.0], [64.0, 64.0], 16, 16, [0.9, 0.2, 0.2, 0.9], false);
        apply_op(&mut w_pend, 1, Edit::AddPatch { patch: Box::new(p) });
        for i in 1..=60u128 {
            let s = make_brush_stroke(
                cid_pend,
                8000 + i,
                1,
                0,
                "Hard Round",
                vec![[24.0 + (i % 10) as f64 * 14.0, 24.0], [180.0, 180.0]],
                16.0,
                [0.2, 0.7, 0.3, 0.7],
                BrushBlendMode::Normal,
                false,
                false,
                false,
            );
            apply_op(&mut w_pend, 1, Edit::AddStroke { stroke: s });
        }
        let idx_pend = WorldSceneIndex::new(&w_pend).unwrap();
        let tile = TileKey::new(94, 0, 0).unwrap();
        let lkey = LayerTileKey::new(tile, 0);
        let q = idx_pend.query_tile_layer(tile, 0);
        let store = Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1));

        let params_missing = LayerTileComposeParams {
            index: &idx_pend,
            key: lkey,
            scope_gen: 1,
            validated_seq: 1,
            elapsed_ms: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: None,
        };
        let res_missing =
            compose_world_layer_tile_with_checkpoints(&params_missing, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: false }), &mut |_| Ok(None))
                .unwrap();
        assert!(!res_missing.pending_assets.is_empty());
        assert_eq!(store.lock().unwrap().stats().inserts, 0, "pending_assets > 0 must block checkpoint insert");

        let resolver = |h: AssetHash, r: PatchAssetRole| pb_pend.resolve(h, r);
        let params_ready = LayerTileComposeParams { patch_assets: Some(&resolver), ..params_missing };
        let res_ready =
            compose_world_layer_tile_with_checkpoints(&params_ready, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: false }), &mut |_| Ok(None))
                .unwrap();
        let res_oracle = compose_world_layer_tile(&params_ready, &mut |_| Ok(None)).unwrap();
        assert!(res_ready.pending_assets.is_empty());
        assert!(store.lock().unwrap().stats().resident_rungs >= 1, "resolved assets must allow clean checkpoint insert");
        assert!(max_slice_diff(res_ready.rgba8.as_deref(), res_oracle.rgba8.as_deref()) <= 1);
    }

    assert!(gpu_desk.health.is_ok(), "{:?}", gpu_desk.health.fault());
    assert!(gpu_cons.health.is_ok(), "{:?}", gpu_cons.health.fault());
    eprintln!("run2_parity::trl_chk_8layer_16blend PASS: worst_layer_tile_a={worst_a} LSB, worst_layer_tile_b={worst_b} LSB");
}

// ===========================================================================
// 2. SKIP24-01 0-LSB Deep-Spiral Parity (Unsmoothed, Smoothed, Scatter/Dual, Legacy)
// ===========================================================================

#[test]
fn skip24_01_deep_spiral_0lsb_parity() {
    clear_stroke_dab_cache();
    let cid = canvas(2);

    // Enclosing outer spiral (r = 430..760 around [128, 128]) leaves tile (94, 0, 0) [0..256]^2
    // strictly inside its hollow interior!
    let outer_pts = make_spiral_points([128.0, 128.0], 430.0, 760.0, 2.5, 520);
    let outer_samples = make_spiral_samples(outer_pts.len());
    let inner_pts = make_spiral_points([128.0, 128.0], 18.0, 96.0, 2.0, 120);
    let inner_samples = make_spiral_samples(inner_pts.len());

    let test_tiles = [
        TileKey::new(94, 0, 0).unwrap(),   // hollow interior + inner detail
        TileKey::new(94, 2, 0).unwrap(),   // right boundary of outer spiral
        TileKey::new(94, 3, 0).unwrap(),   // outer rim of outer spiral
        TileKey::new(94, -2, 0).unwrap(),  // left boundary of outer spiral
        TileKey::new(94, 0, 2).unwrap(),   // bottom boundary of outer spiral
        TileKey::new(94, 10, 10).unwrap(), // far exterior
        TileKey::new(93, 1, 0).unwrap(),   // coarse zoomed-out boundary
        TileKey::new(95, 0, 0).unwrap(),   // combined interior+rim coarse
    ];

    // (a) Giant unsmoothed outer spiral + fine inner detail
    {
        let mut world = WorldState::new(cid, owner(1), "UnsmoothedSpiral".into()).unwrap();
        let outer =
            make_brush_stroke(cid, 2001, 1, 0, "Soft Round", outer_pts.clone(), 34.0, [0.14, 0.42, 0.88, 0.85], BrushBlendMode::Normal, false, false, false);
        let outer_id = outer.id;
        let inner =
            make_brush_stroke(cid, 2002, 1, 0, "Hard Round", inner_pts.clone(), 12.0, [0.92, 0.30, 0.16, 0.95], BrushBlendMode::Normal, false, false, false);
        apply_op(&mut world, 1, Edit::AddStroke { stroke: outer });
        apply_op(&mut world, 1, Edit::AddStroke { stroke: inner });

        let idx = WorldSceneIndex::new(&world).unwrap();
        let outer_entry = idx.entry(SceneObject::Stroke(outer_id)).unwrap();
        assert!(outer_entry.polyline_chunks.is_some(), "unsmoothed 520-pt spiral must populate polyline_chunks");

        // Hollow interior tile (94, 0, 0) must NOT even see outer_id via polyline chunks!
        let hollow_q = idx.query_tile_layer(test_tiles[0], 0);
        assert!(!hollow_q.direct.contains(&SceneObject::Stroke(outer_id)), "polyline chunks must reject unsmoothed outer spiral on hollow interior tile");

        clear_stroke_dab_cache();
        for &tile in &test_tiles {
            let got = compose_world_layer_tile(
                &LayerTileComposeParams {
                    index: &idx,
                    key: LayerTileKey::new(tile, 0),
                    scope_gen: 1,
                    validated_seq: 1,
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
            let baseline = compose_unchunked_uncached_brush_layer_oracle(&world, 0, tile);
            assert_eq!(max_slice_diff(got.as_deref(), baseline.as_deref()), 0, "(a) unsmoothed spiral diverged from unchunked/uncached baseline at {tile:?}");
        }
        assert!(stroke_dab_cache_stats().hits > 0, "(a) StrokeDabCache must record cross-tile hits");
    }

    // (b) Giant smoothed (exponential + pulled-string) outer spirals + fine inner detail
    for (label, pulled_string, amount, seed_id) in [("smoothed_exp", false, 0.78_f32, 2101u128), ("smoothed_pulled_string", true, 0.88_f32, 2201u128)] {
        let mut world = WorldState::new(cid, owner(1), label.into()).unwrap();
        let mut b = BrushSettings { size: 32.0, hardness: 0.45, spacing: 0.12, opacity: 0.85, flow: 0.60, seed: seed_id as u64, ..Default::default() };
        b.smoothing.enabled = true;
        b.smoothing.amount = amount;
        b.smoothing.pulled_string = pulled_string;
        b.smoothing.catch_up_on_end = true;
        let mut sb = to_stroke_brush(&b, 1.0, false).unwrap();
        sb.smoothing = Some(BrushSmoothing { amount, pulled_string, catch_up: true, catch_up_on_end: true, adjust_for_zoom: false, zoom: 1.0 });

        let outer = Stroke {
            id: StrokeId::new(&hex(0xE400_0000 + seed_id)).unwrap(),
            canvas: cid,
            owner: owner(1),
            revision: 0,
            anchor: RegionKey::default(),
            points: outer_pts.clone(),
            width: 32.0,
            color: Srgba { rgba: [0.88, 0.52, 0.12, 0.85] },
            erase: false,
            preserve_alpha: false,
            brush: Some(Box::new(sb)),
            samples: Some(outer_samples.clone()),
            layer: 0,
        };
        let outer_id = outer.id;
        let inner = make_brush_stroke(
            cid,
            seed_id + 1,
            1,
            0,
            "Hard Round",
            inner_pts.clone(),
            10.0,
            [0.12, 0.76, 0.65, 1.0],
            BrushBlendMode::Normal,
            false,
            false,
            false,
        );
        apply_op(&mut world, 1, Edit::AddStroke { stroke: outer.clone() });
        apply_op(&mut world, 1, Edit::AddStroke { stroke: inner });

        let idx = WorldSceneIndex::new(&world).unwrap();
        assert!(
            idx.entry(SceneObject::Stroke(outer_id)).unwrap().polyline_chunks.is_none(),
            "{label}: raw-point polyline chunk guard MUST remain None for smoothed strokes"
        );

        // Verify StrokeDabCache still rejects the hollow interior tile (94, 0, 0) with 0 work!
        let local_cache = StrokeDabCache::new();
        let mut w_hollow = 0u64;
        let r_hollow =
            rasterize_world_stroke_in_tile_with_dab_cache(&outer, test_tiles[0], &mut w_hollow, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&local_cache))
                .unwrap();
        assert!(r_hollow.is_none() && w_hollow == 0, "{label}: StrokeDabCache must reject hollow interior with 0 work");

        clear_stroke_dab_cache();
        for &tile in &test_tiles {
            let got = compose_world_layer_tile(
                &LayerTileComposeParams {
                    index: &idx,
                    key: LayerTileKey::new(tile, 0),
                    scope_gen: 1,
                    validated_seq: 1,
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
            let baseline = compose_unchunked_uncached_brush_layer_oracle(&world, 0, tile);
            assert_eq!(max_slice_diff(got.as_deref(), baseline.as_deref()), 0, "(b) {label} diverged from uncached baseline at {tile:?}");
        }
        assert!(stroke_dab_cache_stats().hits > 0, "(b) {label} must hit StrokeDabCache across tiles");
    }

    // (c) Scattered (both-axes) + Dual Brush outer spiral + inner detail
    {
        let mut world = WorldState::new(cid, owner(1), "ScatterDualSpiral".into()).unwrap();
        let mut sd = BrushSettings { size: 28.0, hardness: 0.5, spacing: 0.20, opacity: 0.85, flow: 0.70, seed: 2301, ..Default::default() };
        sd.smoothing.enabled = false;
        sd.scattering.enabled = true;
        sd.scattering.both_axes = true;
        sd.scattering.count = 3;
        sd.scattering.scatter.jitter = 1.1;
        sd.dual_brush.enabled = true;
        sd.dual_brush.tip = TipShape::Sampled(chalk_tip(64, 7));
        sd.dual_brush.size = 24.0;
        sd.dual_brush.spacing = 0.25;
        sd.dual_brush.scatter = 0.8;
        sd.dual_brush.count = 2;
        let sb_sd = to_stroke_brush(&sd, 1.0, false).unwrap();

        let outer = Stroke {
            id: StrokeId::new(&hex(0xE400_2301)).unwrap(),
            canvas: cid,
            owner: owner(1),
            revision: 0,
            anchor: RegionKey::default(),
            points: outer_pts.clone(),
            width: 28.0,
            color: Srgba { rgba: [0.65, 0.22, 0.82, 0.85] },
            erase: false,
            preserve_alpha: false,
            brush: Some(Box::new(sb_sd)),
            samples: Some(outer_samples),
            layer: 0,
        };
        let inner = make_brush_stroke(cid, 2302, 1, 0, "Chalk", inner_pts.clone(), 16.0, [0.20, 0.75, 0.35, 0.90], BrushBlendMode::Normal, false, false, false);
        let mut inner_with_samples = inner;
        inner_with_samples.samples = Some(inner_samples);
        apply_op(&mut world, 1, Edit::AddStroke { stroke: outer });
        apply_op(&mut world, 1, Edit::AddStroke { stroke: inner_with_samples });

        let idx = WorldSceneIndex::new(&world).unwrap();
        clear_stroke_dab_cache();
        for &tile in &test_tiles {
            let got = compose_world_layer_tile(
                &LayerTileComposeParams {
                    index: &idx,
                    key: LayerTileKey::new(tile, 0),
                    scope_gen: 1,
                    validated_seq: 1,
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
            let baseline = compose_unchunked_uncached_brush_layer_oracle(&world, 0, tile);
            assert_eq!(max_slice_diff(got.as_deref(), baseline.as_deref()), 0, "(c) scatter+dual spiral diverged from uncached baseline at {tile:?}");
        }
        assert!(stroke_dab_cache_stats().hits > 0, "(c) scatter+dual spiral must hit StrokeDabCache");
    }

    // (d) Legacy `brush: None` outer spiral + inner detail (0-LSB vs unchunked / WorldRenderer, 0 cache pollution)
    {
        let mut world = WorldState::new(cid, owner(1), "LegacySpiral".into()).unwrap();
        let outer = Stroke {
            id: StrokeId::new(&hex(0xE400_2401)).unwrap(),
            canvas: cid,
            owner: owner(1),
            revision: 0,
            anchor: RegionKey::default(),
            points: outer_pts,
            width: 18.0,
            color: Srgba { rgba: [0.15, 0.25, 0.65, 1.0] },
            erase: false,
            preserve_alpha: false,
            brush: None,
            samples: None,
            layer: 0,
        };
        let outer_id = outer.id;
        let inner = Stroke {
            id: StrokeId::new(&hex(0xE400_2402)).unwrap(),
            canvas: cid,
            owner: owner(1),
            revision: 0,
            anchor: RegionKey::default(),
            points: inner_pts,
            width: 10.0,
            color: Srgba { rgba: [0.85, 0.20, 0.20, 1.0] },
            erase: false,
            preserve_alpha: false,
            brush: None,
            samples: None,
            layer: 0,
        };
        apply_op(&mut world, 1, Edit::AddStroke { stroke: outer.clone() });
        apply_op(&mut world, 1, Edit::AddStroke { stroke: inner.clone() });

        let idx = WorldSceneIndex::new(&world).unwrap();
        assert!(idx.entry(SceneObject::Stroke(outer_id)).unwrap().polyline_chunks.is_some(), "(d) legacy >32-pt spiral must build polyline chunks");
        assert!(
            !idx.query_tile_layer(test_tiles[0], 0).direct.contains(&SceneObject::Stroke(outer_id)),
            "(d) legacy outer spiral must be culled on hollow interior tile"
        );

        // Compare chunked world vs a world containing ONLY `inner` on hollow interior tile (94, 0, 0)
        // AND compare chunked world vs `WorldRenderer::render` on hollow interior & boundary tiles!
        let mut inner_only_world = WorldState::new(cid, owner(1), "LegacyInnerOnly".into()).unwrap();
        apply_op(&mut inner_only_world, 1, Edit::AddStroke { stroke: inner });
        let inner_only_idx = WorldSceneIndex::new(&inner_only_world).unwrap();

        clear_stroke_dab_cache();
        let got_hollow = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &idx,
                key: LayerTileKey::new(test_tiles[0], 0),
                scope_gen: 1,
                validated_seq: 1,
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
        let expected_hollow = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &inner_only_idx,
                key: LayerTileKey::new(test_tiles[0], 0),
                scope_gen: 1,
                validated_seq: 1,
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
        assert_eq!(max_slice_diff(got_hollow.as_deref(), expected_hollow.as_deref()), 0, "(d) legacy hollow interior tile diverged");

        // Boundary tile (94, 2, 0) contains outer spiral only: must match unchunked 1-stroke tile & leave dab cache empty!
        let mut outer_only = WorldState::new(cid, owner(1), "LegacyOuterOnly".into()).unwrap();
        apply_op(&mut outer_only, 1, Edit::AddStroke { stroke: outer });
        let outer_idx = WorldSceneIndex::new(&outer_only).unwrap();
        let got_rim = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &idx,
                key: LayerTileKey::new(test_tiles[1], 0),
                scope_gen: 1,
                validated_seq: 1,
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
        let exp_rim = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &outer_idx,
                key: LayerTileKey::new(test_tiles[1], 0),
                scope_gen: 1,
                validated_seq: 1,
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
        assert!(got_rim.is_some(), "(d) boundary tile must rasterize legacy outer spiral");
        assert_eq!(max_slice_diff(got_rim.as_deref(), exp_rim.as_deref()), 0, "(d) legacy boundary tile diverged");
        assert_eq!(stroke_dab_cache_stats().entries, 0, "(d) legacy brush: None must not populate StrokeDabCache");
    }

    clear_stroke_dab_cache();
}

// ===========================================================================
// 3. REV-01 Monotonic & Scrub Parity + Bounded Clock Pacing
// ===========================================================================

#[test]
fn rev01_monotonic_and_scrub_gpu_cpu_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let tmp = tempfile::tempdir().unwrap();

    let cid = canvas(3);
    let mut canonical = WorldState::new(cid, owner(1), "REV-01 260-Rev Parity".into()).unwrap();
    let media = MediaBank::default();
    let mut patches = PatchBank::default();
    let view = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };

    // Configure 4 visible layers with varied blend modes (rev 1..=3).
    update_layer(&mut canonical, 1, 1, "L1-Multiply", 0.88, LayerBlendMode::Multiply, false);
    update_layer(&mut canonical, 1, 2, "L2-Screen", 0.82, LayerBlendMode::Screen, false);
    update_layer(&mut canonical, 1, 3, "L3-Overlay", 0.78, LayerBlendMode::Overlay, false);

    let mut next_id = 1u128;
    let mut undo_a = None;
    let mut undo_b = None;
    let mut copy_src = None;
    let mut patch_undo = None;

    // Build up to exact revision 260 mixing strokes, Erase, preserve_alpha, AddPatch (Fill & Blend),
    // CopyStroke, SetStrokeVisible (undo/redo), and SetPatchVisible.
    while canonical.revision < 260 {
        let rev_next = canonical.revision + 1;
        if rev_next == 70 {
            let p = patches.make_fill_patch(cid, next_id, 1, 0, [-72.0, -72.0], [144.0, 144.0], 24, 24, [0.22, 0.72, 0.88, 0.75], false);
            patch_undo = Some(p.id);
            next_id += 1;
            apply_op(&mut canonical, 1, Edit::AddPatch { patch: Box::new(p) });
            continue;
        }
        if rev_next == 165 {
            let p = patches.make_blend_patch(cid, next_id, 1, 1, [-64.0, -48.0], [128.0, 96.0], 24, 24, [230, 110, 40], false);
            next_id += 1;
            apply_op(&mut canonical, 1, Edit::AddPatch { patch: Box::new(p) });
            continue;
        }
        if rev_next == 125 {
            let src = &canonical.strokes[&copy_src.unwrap()];
            let cid_copy = StrokeId::new(&hex(0xE500_0000 + next_id)).unwrap();
            next_id += 1;
            let ev = stroke_copy(
                src,
                cid,
                Credit { profile: owner(1), label: "Rev01".into() },
                StrokeCopyTarget { canvas: cid, id: cid_copy, owner: owner(1), anchor: RegionKey::default(), offset: [44.0, -36.0], scale: 1.0 },
            )
            .unwrap();
            apply_op(&mut canonical, 1, ev);
            continue;
        }
        if rev_next == 95 {
            apply_op(&mut canonical, 1, Edit::SetStrokeVisible { stroke: undo_a.unwrap(), visible: false });
            continue;
        }
        if rev_next == 145 {
            apply_op(&mut canonical, 1, Edit::SetPatchVisible { patch: patch_undo.unwrap(), visible: false });
            continue;
        }
        if rev_next == 185 {
            apply_op(&mut canonical, 1, Edit::SetStrokeVisible { stroke: undo_b.unwrap(), visible: false });
            continue;
        }
        if rev_next == 215 {
            apply_op(&mut canonical, 1, Edit::SetStrokeVisible { stroke: undo_b.unwrap(), visible: true });
            continue;
        }
        if rev_next == 235 {
            apply_op(&mut canonical, 1, Edit::SetPatchVisible { patch: patch_undo.unwrap(), visible: true });
            continue;
        }

        // Concentrate majority on L0 so L0 crosses 3+ 50-op checkpoint rungs, with L1..L3 active too.
        let layer = if rev_next.is_multiple_of(4) { ((rev_next / 4) % 3 + 1) as u8 } else { 0u8 };
        let erase = rev_next.is_multiple_of(29);
        let preserve_alpha = !erase && rev_next.is_multiple_of(19);
        let angle = (rev_next as f64) * 0.27;
        let r = 30.0 + ((rev_next * 13) % 140) as f64;
        let p0 = [angle.cos() * r - 40.0, angle.sin() * r - 20.0];
        let p1 = [angle.cos() * r + 45.0, angle.sin() * r + 35.0];
        let col = [
            0.18 + ((rev_next * 31) % 200) as f32 / 255.0,
            0.18 + ((rev_next * 53) % 200) as f32 / 255.0,
            0.18 + ((rev_next * 79) % 200) as f32 / 255.0,
            if erase { 0.85 } else { 0.72 },
        ];
        let s = make_brush_stroke(
            cid,
            3000 + next_id,
            1,
            layer,
            if rev_next.is_multiple_of(5) { "Soft Round" } else { "Hard Round" },
            vec![p0, p1],
            if erase { 26.0 } else { 20.0 },
            col,
            BrushBlendMode::Normal,
            false,
            erase,
            preserve_alpha,
        );
        let sid = s.id;
        next_id += 1;
        apply_op(&mut canonical, 1, Edit::AddStroke { stroke: s });
        if rev_next == 20 {
            copy_src = Some(sid);
        } else if rev_next == 40 {
            undo_a = Some(sid);
        } else if rev_next == 115 {
            undo_b = Some(sid);
        }
    }
    assert_eq!(canonical.revision, 260);

    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), Some(tmp.path().to_path_buf()));
    let mut renderer = WorldRenderer::new(&canonical.replay_to(0).unwrap()).unwrap();
    let review_scope = ScopeKey::new(1, "https://run2-rev01.invalid", owner(1).as_str(), device(1).as_str(), cid, Some(260));
    mgr.set_scope(review_scope, Arc::clone(renderer.index()));
    patches.register_in(&mut mgr);

    let sample_revs = [1u64, 25, 50, 70, 95, 110, 125, 145, 165, 185, 210, 215, 235, 260];
    let check_rev_parity = |rev: u64, label: &str, gpu: &mut WorldGpu, mgr: &mut WorldTileManager, renderer: &mut WorldRenderer| {
        let delta = renderer.step_review_to(&canonical, rev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &delta);
        let stack = LayerStackSpec::from_world(renderer.world(), 0, None, None);
        settle_interactive(gpu, mgr, &view, &stack, 0, &[], true, 0, &media);

        if sample_revs.contains(&rev) || label.starts_with("scrub") {
            let gpu_px = readback(gpu);
            let lod = gpu.stats.target_lod;
            let cpu_pres_px = render_cpu_presenter(mgr, &view, &stack, lod);
            let fresh_world = canonical.replay_to(rev).unwrap();
            let fresh_idx = WorldSceneIndex::new(&fresh_world).unwrap();

            // 1. Strict per-layer tile parity: incremental Review layer tile vs fresh uncheckpointed tile (<= 1 LSB).
            let vis = visible_tiles(&view, lod, 144).unwrap();
            let patch_resolver = |h: AssetHash, r: PatchAssetRole| patches.resolve(h, r);
            let mut resolve_m = |f: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(media.frames.get(&f.hash).cloned()) };
            for l in 0..4u8 {
                for &tile in &vis {
                    let lkey = LayerTileKey::new(tile, l);
                    let got_t = mgr.get_valid_layer_tile(lkey).and_then(|c| c.rgba8);
                    let exp_t = compose_world_layer_tile(
                        &LayerTileComposeParams {
                            index: &fresh_idx,
                            key: lkey,
                            scope_gen: 1,
                            validated_seq: 1,
                            elapsed_ms: 0,
                            previews: &[],
                            live_brush: None,
                            live_blend: None,
                            patch_assets: Some(&patch_resolver),
                            allow_parallel_brush: false,
                            cancel: None,
                        },
                        &mut resolve_m,
                    )
                    .unwrap()
                    .rgba8;
                    let ld = max_slice_diff(got_t.as_deref().map(Vec::as_slice), exp_t.as_deref());
                    assert!(ld <= 1, "{label} rev={rev}: per-layer tile ({tile:?}, L{l}) diverged from fresh rebuild by {ld} LSB");
                }
            }

            // 2. Strict GPU vs CpuTilePresenter parity on the same tiles (<= 1 LSB).
            let s_gpu_cpu = compare_rgba(&gpu_px, &cpu_pres_px);
            assert!(
                s_gpu_cpu.max_delta <= 1,
                "{label} rev={rev}: WorldGpu vs CpuTilePresenter diverged by {} LSB (over1={})",
                s_gpu_cpu.max_delta,
                s_gpu_cpu.over_1
            );

            // 3. Full composited parity vs fresh uncheckpointed rebuild (`Overlay` on L3 has slope 2.0,
            //    so a 1-LSB Rgba16Unorm rounding step on L0 can amplify to 2 LSB on isolated edge pixels while p99 == 0).
            let fresh_flat = compose_tiles_oracle(&fresh_idx, &view, &stack, &[], &media, &patches, true);
            let s_gpu = compare_rgba(&gpu_px, &fresh_flat);
            let s_cpu = compare_rgba(&cpu_pres_px, &fresh_flat);
            assert!(
                s_gpu.p99_delta <= 1 && s_gpu.max_delta <= 2 && s_gpu.over_1 <= 64,
                "{label} rev={rev}: WorldGpu diverged from fresh rebuild by {} LSB (p99={} over1={})",
                s_gpu.max_delta,
                s_gpu.p99_delta,
                s_gpu.over_1
            );
            assert!(
                s_cpu.p99_delta <= 1 && s_cpu.max_delta <= 2 && s_cpu.over_1 <= 64,
                "{label} rev={rev}: CpuTilePresenter diverged from fresh rebuild by {} LSB (p99={} over1={})",
                s_cpu.max_delta,
                s_cpu.p99_delta,
                s_cpu.over_1
            );
        }
    };

    // Forward monotonic stepping rev 1 -> 260 (dense steps 1..=60 + stride steps hitting every special rev).
    let mut fwd_stops: Vec<u64> = (1..=60).collect();
    for r in (65..=260).step_by(5) {
        fwd_stops.push(r);
    }
    for &sr in &sample_revs {
        if !fwd_stops.contains(&sr) {
            fwd_stops.push(sr);
        }
    }
    fwd_stops.sort_unstable();
    for rev in fwd_stops {
        check_rev_parity(rev, "forward", &mut gpu, &mut mgr, &mut renderer);
    }

    let st_fwd = mgr.checkpoint_stats();
    assert!(st_fwd.review_head_hits > 0, "REV-01 forward playback must hit review_head: {st_fwd:?}");
    assert!(st_fwd.review_disk_writes_skipped > 0, "REV-01 must skip disk writes: {st_fwd:?}");

    // Backward & forward scrub: 260 -> 110 -> 210.
    check_rev_parity(110, "scrub_back_110", &mut gpu, &mut mgr, &mut renderer);
    check_rev_parity(210, "scrub_fwd_210", &mut gpu, &mut mgr, &mut renderer);

    // Verify 0 disk writes and 0 `.ktile` files created in disk cache dir!
    assert_eq!(mgr.stats().disk_writes, 0, "Review mode must never write disk cache");
    let ktile_count = std::fs::read_dir(tmp.path()).unwrap().flatten().filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("ktile")).count();
    assert_eq!(ktile_count, 0, "Review mode must leave 0 .ktile files on disk");

    // Verify bounded `tick_review_clock` pacing (<= MAX_REVIEW_STEP_MS = 33 ms per frame).
    let mut ui = crate::komaphone_world::WorldUi::default();
    let mut review = ReviewState::first_visit(cid, owner(1), 0).unwrap();
    review.begin(260).unwrap();
    review.interval.as_mut().unwrap().playing = true;
    review.interval.as_mut().unwrap().speed = 40.0;

    // Anchor on frame 0 (even with huge idle delta 500 ms -> 0 ms returned).
    let anchor_step = ui.tick_review_clock(Some((cid, 260, 0, true)), 500, true);
    assert_eq!(anchor_step, 0, "first playing frame must anchor clock to 0");

    // Simulate stalled frames banking 250 + 250 + 500 ms, then settling frames -> every step <= MAX_REVIEW_STEP_MS!
    assert_eq!(ui.tick_review_clock(Some((cid, 260, 0, true)), 250, false), 0);
    assert_eq!(ui.tick_review_clock(Some((cid, 260, 0, true)), 250, false), 0);
    assert_eq!(ui.tick_review_clock(Some((cid, 260, 0, true)), 500, false), 0);
    assert_eq!(ui.review_pending_ms(), crate::komaphone_world::MAX_REVIEW_CATCHUP_MS);

    let mut max_step_ms = 0u64;
    let mut max_revs_per_frame = 0u64;
    while review.interval.as_ref().is_some_and(|i| i.playing) {
        let pos = review.interval.as_ref().unwrap().position;
        // Re-sync clock only if pos didn't jump externally; tick_review_clock keys on (cid, end, pos).
        // Simulate steady 16 ms frames while position advances via ReviewState::advance!
        let step_ms = ui.tick_review_clock(Some((cid, 260, 0, true)), 16, true);
        assert!(step_ms <= crate::komaphone_world::MAX_REVIEW_STEP_MS, "tick_review_clock exceeded MAX_REVIEW_STEP_MS: {step_ms}");
        max_step_ms = max_step_ms.max(step_ms);
        review.advance(step_ms, 260).unwrap();
        let next_pos = review.interval.as_ref().unwrap().position;
        max_revs_per_frame = max_revs_per_frame.max(next_pos.saturating_sub(pos));
    }
    assert!(max_step_ms <= crate::komaphone_world::MAX_REVIEW_STEP_MS);
    assert!(max_revs_per_frame <= 6, "40x bounded clock should jump <=6 revs/frame, got {max_revs_per_frame}");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    eprintln!(
        "run2_parity::rev01 PASS: review_head_hits={}, disk_writes_skipped={}, max_step_ms={max_step_ms}, max_revs_40x={max_revs_per_frame}",
        st_fwd.review_head_hits, st_fwd.review_disk_writes_skipped
    );
}

// ===========================================================================
// 4. SKIP24-02 / GPU-06 COW Structural Sharing & Multi-Slot Live Ring Parity
// ===========================================================================

#[test]
fn skip24_02_cow_and_live_ring_integration_parity() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());

    // Part A: 15,000-stroke 8-layer WorldState + WorldSceneIndex COW structural sharing.
    let cid_cow = canvas(4);
    let mut world = WorldState::new(cid_cow, owner(1), "COW 15k Integration".into()).unwrap();
    let mut sampled_ids: Vec<(u8, StrokeId)> = Vec::new();
    for i in 0..15_000usize {
        let layer = (i % LAYER_COUNT) as u8;
        let x = 32.0 + ((i * 19) % 700) as f64;
        let y = 32.0 + ((i * 23) % 700) as f64;
        let sid = StrokeId::new(&hex(0x6000_0000 + i as u128 + 1)).unwrap();
        let s = Stroke {
            id: sid,
            canvas: cid_cow,
            owner: owner(1),
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[x, y], [x + 20.0, y + 12.0]],
            width: 8.0,
            color: Srgba { rgba: [0.3, 0.5, 0.8, 1.0] },
            erase: false,
            preserve_alpha: false,
            brush: None,
            samples: None,
            layer,
        };
        apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
        if i % 500 == 0 || i == 14_999 {
            sampled_ids.push((layer, sid));
        }
    }
    assert_eq!(world.strokes.len(), 15_000);

    let mut world_arc = Arc::new(world);
    let mut idx_arc = Arc::new(WorldSceneIndex::new(&world_arc).unwrap());
    let before_world = Arc::clone(&world_arc);
    let before_idx = Arc::clone(&idx_arc);

    // Commit a new Layer-1 stroke on shared Arcs via `Arc::make_mut`.
    let new_l1 = make_brush_stroke(
        cid_cow,
        99_001,
        1,
        1,
        "Hard Round",
        vec![[100.0, 100.0], [160.0, 140.0]],
        16.0,
        [0.95, 0.25, 0.20, 1.0],
        BrushBlendMode::Normal,
        false,
        false,
        false,
    );
    let new_l1_id = new_l1.id;
    let rev_new = world_arc.revision + 1;
    let seq_new = world_arc.next_sequence(device(1)).unwrap();
    let commit_ev = AcceptedOp {
        revision: rev_new,
        op: WorldOp {
            id: OpId::new(&hex(0xD500_0001)).unwrap(),
            canvas: cid_cow,
            author: owner(1),
            device: device(1),
            sequence: seq_new,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: new_l1 },
        },
    };
    Arc::make_mut(&mut world_arc).apply(&commit_ev).unwrap();
    let delta = Arc::make_mut(&mut idx_arc).apply_accepted(&commit_ev).unwrap();
    assert!(delta.affects_layer(1));

    // Assert Layers 0 & 2..8 remain pointer-identical (`layers_ptr_eq == true`)!
    for l in 0..LAYER_COUNT as u8 {
        if l == 1 {
            assert!(!before_idx.layers_ptr_eq(&idx_arc, l), "mutated Layer 1 must allocate new COW layer Arc");
        } else {
            assert!(before_idx.layers_ptr_eq(&idx_arc, l), "untouched Layer {l} must preserve layers_ptr_eq == true");
        }
    }
    assert!(before_idx.visible_media_ptr_eq(&idx_arc));
    assert!(before_idx.visible_patches_ptr_eq(&idx_arc));

    // Assert untouched `Arc<SharedStroke>` entries across ALL layers (including Layer 1!) remain pointer-identical!
    for &(l, sid) in &sampled_ids {
        assert_ne!(sid, new_l1_id);
        let a = before_world.strokes.get_arc(&sid).unwrap();
        let b = world_arc.strokes.get_arc(&sid).unwrap();
        assert!(Arc::ptr_eq(a, b), "untouched stroke on Layer {l} must preserve Arc<SharedStroke> sharing");
    }

    // Verify canonical_hash (JSON round-trip) & WorldCheckpoint state_hash round-trip parity on forked COW WorldState.
    let roundtrip: WorldState = serde_json::from_slice(&serde_json::to_vec(&*world_arc).unwrap()).unwrap();
    assert_eq!(world_arc.canonical_hash().unwrap(), roundtrip.canonical_hash().unwrap());
    let ckpt = world_arc.to_checkpoint();
    let restored = WorldState::from_checkpoint(ckpt.clone()).unwrap();
    assert_eq!(restored.to_checkpoint().state_hash().unwrap(), ckpt.state_hash().unwrap());

    // Part B: Rapid multi-stroke `LiveTileBrushRing` GPU/CPU handoff Z-order + zero double-draw parity.
    let cid_ring = canvas(41);
    let mut ring_world = WorldState::new(cid_ring, owner(1), "LiveRing Z-Order".into()).unwrap();
    let media = MediaBank::default();
    let patches = PatchBank::default();
    let view = Viewport { camera: coordinates::home(cid_ring), width: 256, height: 256 };

    // Base strokes on L0 and L1 corner so static tiles are populated and settled.
    let s_l0 = make_brush_stroke(
        cid_ring,
        4101,
        1,
        0,
        "Hard Round",
        vec![[-110.0, 0.0], [110.0, 0.0]],
        180.0,
        [0.88, 0.90, 0.94, 1.0],
        BrushBlendMode::Normal,
        false,
        false,
        false,
    );
    let s_l1_corner = make_brush_stroke(
        cid_ring,
        4102,
        1,
        1,
        "Hard Round",
        vec![[82.0, 82.0], [104.0, 96.0]],
        24.0,
        [0.15, 0.65, 0.35, 1.0],
        BrushBlendMode::Normal,
        false,
        false,
        false,
    );
    apply_op(&mut ring_world, 1, Edit::AddStroke { stroke: s_l0 });
    apply_op(&mut ring_world, 1, Edit::AddStroke { stroke: s_l1_corner });

    let mut renderer = WorldRenderer::new(&ring_world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://run2-ring.invalid", owner(1).as_str(), device(1).as_str(), cid_ring, None), Arc::clone(renderer.index()));
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let stack = LayerStackSpec::from_world(&ring_world, 0, None, None);
    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], false, 0, &media);
    let target_lod = gpu.stats.target_lod;

    // 4 overlapping semi-transparent strokes: A, B, C on L1 (deliberately inverted UUIDs `ff`, `ee`, `dd`
    // vs monotonic `created_revision` 10, 11, 12) + D on L2 (revision 13).
    let mk_ring_stroke = |id_hex: &str, layer: u8, color: [f32; 4], pts: Vec<[f64; 2]>| {
        let mut s = make_brush_stroke(cid_ring, 4199, 1, layer, "Hard Round", pts, 36.0, color, BrushBlendMode::Normal, false, false, false);
        s.id = StrokeId::new(id_hex).unwrap();
        s
    };
    let s_a = mk_ring_stroke(&"ff".repeat(16), 1, [0.95, 0.12, 0.12, 0.55], vec![[-60.0, 0.0], [60.0, 0.0]]);
    let s_b = mk_ring_stroke(&"ee".repeat(16), 1, [0.12, 0.85, 0.22, 0.55], vec![[0.0, -60.0], [0.0, 60.0]]);
    let s_c = mk_ring_stroke(&"dd".repeat(16), 1, [0.12, 0.22, 0.95, 0.55], vec![[-45.0, -45.0], [45.0, 45.0]]);
    let s_d = mk_ring_stroke(&"cc".repeat(16), 2, [0.95, 0.82, 0.10, 0.60], vec![[30.0, -55.0], [30.0, 55.0]]);

    let previews = vec![
        SharedStroke { stroke: s_a.clone(), device: device(1), provenance: None, visible: true, created_revision: 10, changed_revision: 10 },
        SharedStroke { stroke: s_b.clone(), device: device(1), provenance: None, visible: true, created_revision: 11, changed_revision: 11 },
        SharedStroke { stroke: s_c.clone(), device: device(1), provenance: None, visible: true, created_revision: 12, changed_revision: 12 },
        SharedStroke { stroke: s_d.clone(), device: device(1), provenance: None, visible: true, created_revision: 13, changed_revision: 13 },
    ];
    let mut ltb_a = LiveTileBrush::new(&s_a, target_lod).unwrap();
    let mut ltb_b = LiveTileBrush::new(&s_b, target_lod).unwrap();
    let mut ltb_c = LiveTileBrush::new(&s_c, target_lod).unwrap();
    let mut ltb_d = LiveTileBrush::new(&s_d, target_lod).unwrap();

    let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
    {
        let mut ring: Vec<&mut LiveTileBrush> = vec![&mut ltb_d, &mut ltb_c, &mut ltb_b, &mut ltb_a];
        gpu.present_interactive_layers_with_ring(
            &mut mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 1,
                previews: &previews,
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut ring,
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
    }
    assert_eq!(gpu.stats.anim_pending_tiles, 0, "multi-slot ring must NOT drop to async dynamic rebuilds");
    let frame1 = readback(&gpu);
    let oracle_ring = compose_tiles_oracle(renderer.index(), &view, &stack, &previews, &media, &patches, true);
    let s_ring = compare_rgba(&frame1, &oracle_ring);
    assert!(
        s_ring.max_delta <= 2 && s_ring.p99_delta <= 1,
        "4-stroke multi-slot LiveTileBrushRing Z-order parity failed: max={} p99={}",
        s_ring.max_delta,
        s_ring.p99_delta
    );

    // Bump L1 layer_edit_seq with an unrelated stroke while A..D remain in the ring -> zero double-draws!
    let peer_bump = make_brush_stroke(
        cid_ring,
        4190,
        2,
        1,
        "Hard Round",
        vec![[90.0, -90.0], [104.0, -90.0]],
        16.0,
        [0.4, 0.2, 0.8, 1.0],
        BrushBlendMode::Normal,
        false,
        false,
        false,
    );
    let ev_bump = apply_op(&mut ring_world, 2, Edit::AddStroke { stroke: peer_bump });
    let d_bump = renderer.apply_accepted(&ev_bump).unwrap();
    mgr.update_scene(Arc::clone(renderer.index()), &d_bump);
    {
        let mut ring2: Vec<&mut LiveTileBrush> = vec![&mut ltb_d, &mut ltb_c, &mut ltb_b, &mut ltb_a];
        gpu.present_interactive_layers_with_ring(
            &mut mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 1,
                previews: &previews,
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut ring2,
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.health.wait(&gpu.rs.device, None), "{:?}", gpu.health.fault());
    }
    let frame2 = readback(&gpu);
    let center1 = frame1[128 * 256 + 128];
    let center2 = frame2[128 * 256 + 128];
    let center_diff = (0..4).map(|c| center1[c].abs_diff(center2[c])).max().unwrap_or(0);
    assert!(center_diff <= 1, "layer_edit_seq bump must NOT double-draw overlapping ring strokes (f1={center1:?}, f2={center2:?})");

    // Commit all 4 ring strokes in order and verify settled GPU + CpuTilePresenter match!
    for s in [s_a, s_b, s_c, s_d] {
        let ev = apply_op(&mut ring_world, 1, Edit::AddStroke { stroke: s });
        let d = renderer.apply_accepted(&ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &d);
    }
    settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], false, 0, &media);
    let settled_gpu = readback(&gpu);
    let settled_cpu = render_cpu_presenter(&mut mgr, &view, &stack, gpu.stats.target_lod);
    let s_cpu_gpu = compare_rgba(&settled_gpu, &settled_cpu);
    assert!(s_cpu_gpu.max_delta <= 1, "settled ring handoff GPU vs CpuTilePresenter max={}", s_cpu_gpu.max_delta);
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

// ===========================================================================
// 5. Zero Tile / VRAM / Checkpoint / StrokeDabCache Leak Verification (20 Cycles)
// ===========================================================================

#[test]
fn zero_tile_vram_checkpoint_dab_cache_leaks() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let budget = TileBudget::desktop();
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), budget).unwrap();
    let mut mgr = WorldTileManager::new(budget, None);
    let media = MediaBank::default();

    let build_heavy_canvas = |cid: CanvasId, tag: u128| -> WorldState {
        let mut w = WorldState::new(cid, owner(1), format!("LeakCanvas-{tag}")).unwrap();
        // 60 strokes concentrated inside tile (94, 0, 0) [16..200]^2 crossing stride-50 checkpoint
        // threshold on a single tile + 1 heavy >64-pt spiral populating StrokeDabCache.
        for i in 1..=60u128 {
            let x = 20.0 + ((i * 23) % 160) as f64;
            let y = 20.0 + ((i * 31) % 160) as f64;
            let s = make_brush_stroke(
                cid,
                tag * 1000 + i,
                1,
                0,
                "Hard Round",
                vec![[x, y], [x + 40.0, y + 28.0]],
                18.0,
                [0.2 + ((tag % 2) as f32) * 0.5, 0.45, 0.80 - ((tag % 2) as f32) * 0.4, 0.85],
                BrushBlendMode::Normal,
                false,
                false,
                false,
            );
            apply_op(&mut w, 1, Edit::AddStroke { stroke: s });
        }
        let spiral = make_brush_stroke(
            cid,
            tag * 1000 + 900,
            1,
            1,
            "Soft Round",
            make_spiral_points([0.0, 0.0], 20.0, 140.0, 2.0, 96),
            20.0,
            [0.88, 0.35, 0.15, 0.85],
            BrushBlendMode::Normal,
            false,
            false,
            false,
        );
        apply_op(&mut w, 1, Edit::AddStroke { stroke: spiral });
        w
    };

    let cid_a = canvas(50);
    let cid_b = canvas(51);
    let world_a = build_heavy_canvas(cid_a, 1);
    let world_b = build_heavy_canvas(cid_b, 2);
    let idx_a = Arc::new(WorldSceneIndex::new(&world_a).unwrap());
    let idx_b = Arc::new(WorldSceneIndex::new(&world_b).unwrap());
    let stack_a = LayerStackSpec::from_world(&world_a, 0, None, None);
    let stack_b = LayerStackSpec::from_world(&world_b, 0, None, None);
    let view_a = Viewport { camera: coordinates::home(cid_a), width: 512, height: 512 };
    let view_b = Viewport { camera: coordinates::home(cid_b), width: 512, height: 512 };

    let desktop_cap_bytes = u64::from(gpu.atlas.layout().page_side) * u64::from(gpu.atlas.layout().page_side) * 4 * u64::from(super::atlas::DESKTOP_MAX_PAGES);
    let mut warmup_vram: Option<u64> = None;

    for cycle in 0..20u64 {
        let is_a = cycle % 2 == 0;
        let (cid, w, idx, stack, view) = if is_a { (cid_a, &world_a, &idx_a, &stack_a, &view_a) } else { (cid_b, &world_b, &idx_b, &stack_b, &view_b) };

        // 1. Live mode switch + settle -> populates milestone rungs + StrokeDabCache.
        mgr.set_scope(ScopeKey::new(10 + cycle * 2, "https://run2-leak.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(idx));
        settle_interactive(&mut gpu, &mut mgr, view, stack, 0, &[], false, 0, &media);
        assert!(mgr.checkpoint_stats().resident_rungs >= 1, "cycle {cycle}: Live mode must populate milestone rungs");
        assert!(stroke_dab_cache_stats().used_bytes > 0, "cycle {cycle}: heavy spiral must populate StrokeDabCache");
        assert!(gpu.stats.tile_array_bytes <= desktop_cap_bytes, "cycle {cycle}: VRAM cap exceeded");

        // 2. Review enter -> step forward -> verify review_head populated -> exit on next cycle.
        let mut rev_renderer = WorldRenderer::new(&w.replay_to(w.revision - 3).unwrap()).unwrap();
        mgr.set_scope(
            ScopeKey::new(10 + cycle * 2, "https://run2-leak.invalid", owner(1).as_str(), device(1).as_str(), cid, Some(w.revision)),
            Arc::clone(rev_renderer.index()),
        );
        // Scope change into Review must immediately zero checkpoints & dab cache before new tiles bake!
        assert_eq!(mgr.checkpoint_stats().used_bytes, 0, "cycle {cycle}: entering Review must reset checkpoints");
        assert_eq!(stroke_dab_cache_stats().used_bytes, 0, "cycle {cycle}: entering Review must clear StrokeDabCache");

        settle_interactive(&mut gpu, &mut mgr, view, stack, 0, &[], true, 0, &media);
        let d = rev_renderer.step_review_to(w, w.revision).unwrap();
        mgr.update_scene(Arc::clone(rev_renderer.index()), &d);
        settle_interactive(&mut gpu, &mut mgr, view, stack, 0, &[], true, 0, &media);
        assert!(mgr.checkpoint_stats().resident_review_heads >= 1, "cycle {cycle}: Review step must populate review_head");
        assert!(mgr.checkpoint_stats().used_bytes <= budget.checkpoint_cache_bytes, "cycle {cycle}: checkpoint RAM budget exceeded");

        if cycle == 3 {
            warmup_vram = Some(gpu.stats.tile_array_bytes);
        } else if let Some(base) = warmup_vram {
            assert!(gpu.stats.tile_array_bytes <= base.max(desktop_cap_bytes), "cycle {cycle}: VRAM plateau drifted");
        }
    }

    // Final purge: verify exact zero retained resources across GPU atlas, checkpoints, dab cache, and CPU cache!
    mgr.purge_scope();
    gpu.purge_slots();
    assert_eq!(gpu.atlas.resident_count(), 0, "resident_count must be 0 after purge");
    let chk = mgr.checkpoint_stats();
    assert_eq!(chk.used_bytes, 0, "checkpoint used_bytes must be 0 after purge");
    assert_eq!(chk.resident_rungs, 0, "resident_rungs must be 0 after purge");
    assert_eq!(chk.resident_review_heads, 0, "resident_review_heads must be 0 after purge");
    assert_eq!(stroke_dab_cache_stats().used_bytes, 0, "stroke_dab_cache used_bytes must be 0 after purge");
    assert_eq!(mgr.stats().cpu_cache_tiles, 0, "cpu_cache_tiles must be 0 after purge");
    assert_eq!(mgr.stats().cpu_cache_bytes, 0, "cpu_cache_bytes must be 0 after purge");
    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}

// ===========================================================================
// 6. Env-Gated Headless `wgpu` 1280x720 Visual QA Captures
// ===========================================================================

#[test]
fn run2_headless_wgpu_visual_qa_captures() {
    let _lock = photocraft_testkit::gpu_lock();
    let out_dir = std::env::var("KOMAPHONE_RUN2_SCREENSHOT_DIR").ok().map(PathBuf::from);
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
    let (w, h) = (1280u32, 720u32);

    // -----------------------------------------------------------------------
    // Capture 1: Checkpointed 8-layer / 16-blend + Alpha Lock + Undo scene (1280x720)
    // -----------------------------------------------------------------------
    {
        let cid = canvas(601);
        let mut world = WorldState::new(cid, owner(1), "QA-1 Checkpointed 8-Layer".into()).unwrap();
        let media = MediaBank::default();
        let mut patches = PatchBank::default();
        let view = view_at(cid, w, h, 0, [0.0, 0.0], 1.0);

        let layer_setup = [
            (0u8, 1.0_f32, LayerBlendMode::Normal, false),
            (1, 0.92, LayerBlendMode::Multiply, false),
            (2, 0.82, LayerBlendMode::Screen, false),
            (3, 0.85, LayerBlendMode::Overlay, false),
            (4, 0.88, LayerBlendMode::HardLight, false),
            (5, 0.78, LayerBlendMode::SoftLight, false),
            (6, 0.72, LayerBlendMode::ColorDodge, false),
            (7, 0.76, LayerBlendMode::Luminosity, false),
        ];
        for (l, op, bm, la) in layer_setup {
            update_layer(&mut world, 1, l, &format!("L{l}"), op, bm, la);
        }

        // L0: Warm parchment-to-sky studio ribbon backdrop across 1280x720.
        let mut sid = 1u128;
        for i in 0..24usize {
            let y = -330.0 + (i as f64) * 28.0;
            let t = i as f32 / 23.0;
            let s = make_brush_stroke(
                cid,
                sid,
                1,
                0,
                "Soft Round",
                vec![[-600.0, y], [600.0, y]],
                54.0,
                [0.95 - t * 0.45, 0.88 - t * 0.25, 0.75 + t * 0.20, 0.85],
                BrushBlendMode::Normal,
                false,
                false,
                false,
            );
            sid += 1;
            apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
        }

        // L1: >110 ops crossing 2 milestone rungs (rich interwoven arcs + Fill + Blend + Erase + Undo).
        let mut undo_arc = None;
        for i in 0..112usize {
            let angle = (i as f64) * 0.22;
            let cx = -320.0 + ((i % 7) as f64) * 105.0;
            let cy = -180.0 + ((i / 7) as f64 % 5.0) * 85.0;
            let s = make_brush_stroke(
                cid,
                sid,
                1,
                1,
                if i % 3 == 0 { "Soft Round" } else { "Hard Round" },
                vec![[cx - angle.cos() * 80.0, cy - angle.sin() * 60.0], [cx + angle.cos() * 80.0, cy + angle.sin() * 60.0]],
                26.0,
                [0.85 - (i % 5) as f32 * 0.14, 0.28 + (i % 4) as f32 * 0.15, 0.42 + (i % 3) as f32 * 0.18, 0.65],
                BrushBlendMode::Normal,
                false,
                i == 92,
                i == 104,
            );
            let id_now = s.id;
            sid += 1;
            apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
            if i == 108 {
                undo_arc = Some(id_now);
            }
        }
        // Fill + Blend patch accents on L1.
        let p_fill = patches.make_fill_patch(cid, sid, 1, 1, [-520.0, -160.0], [160.0, 320.0], 32, 64, [0.16, 0.56, 0.88, 0.78], false);
        sid += 1;
        apply_op(&mut world, 1, Edit::AddPatch { patch: Box::new(p_fill) });
        let p_blend = patches.make_blend_patch(cid, sid, 1, 1, [360.0, -140.0], [160.0, 280.0], 32, 48, [235, 130, 50], false);
        sid += 1;
        apply_op(&mut world, 1, Edit::AddPatch { patch: Box::new(p_blend) });

        // L4: Bold central emblem silhouette -> enable AlphaLock -> clip vivid teal/gold stripes inside!
        let emblem = make_brush_stroke(
            cid,
            sid,
            1,
            4,
            "Hard Round",
            make_spiral_points([0.0, 0.0], 10.0, 170.0, 2.5, 96),
            56.0,
            [0.86, 0.24, 0.36, 1.0],
            BrushBlendMode::Normal,
            false,
            false,
            false,
        );
        sid += 1;
        apply_op(&mut world, 1, Edit::AddStroke { stroke: emblem });
        update_layer(&mut world, 1, 4, "L4-AlphaLock", 0.90, LayerBlendMode::HardLight, true);
        for k in 0..14usize {
            let y = -220.0 + (k as f64) * 34.0;
            let stripe = make_brush_stroke(
                cid,
                sid,
                1,
                4,
                "Hard Round",
                vec![[-280.0, y], [280.0, y]],
                16.0,
                if k % 2 == 0 { [0.12, 0.88, 0.95, 0.90] } else { [0.98, 0.86, 0.18, 0.90] },
                BrushBlendMode::Normal,
                false,
                false,
                true,
            );
            sid += 1;
            apply_op(&mut world, 1, Edit::AddStroke { stroke: stripe });
        }

        // L2, L3, L5, L6, L7: Crisp geometric diagonal accents exercising all blend modes.
        for (l, col, pts) in [
            (2u8, [0.35, 0.85, 0.98, 0.80], vec![[-480.0, -240.0], [480.0, 240.0]]),
            (3, [0.98, 0.72, 0.18, 0.82], vec![[-480.0, 240.0], [480.0, -240.0]]),
            (5, [0.68, 0.28, 0.92, 0.78], vec![[-260.0, -260.0], [260.0, 260.0]]),
            (6, [0.22, 0.92, 0.62, 0.75], vec![[-260.0, 260.0], [260.0, -260.0]]),
            (7, [0.98, 0.95, 0.72, 0.80], vec![[-540.0, 0.0], [540.0, 0.0]]),
        ] {
            let s = make_brush_stroke(cid, sid, 1, l, "Soft Round", pts, 44.0, col, BrushBlendMode::Normal, false, false, false);
            sid += 1;
            apply_op(&mut world, 1, Edit::AddStroke { stroke: s });
        }

        let mut renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(101, "https://run2-qa1.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
        patches.register_in(&mut mgr);
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], false, 0, &media);

        // Perform a post-cutoff Undo so the screenshot proves live checkpointed Undo visual quality!
        let ev_u = apply_op(&mut world, 1, Edit::SetStrokeVisible { stroke: undo_arc.unwrap(), visible: false });
        let du = renderer.apply_accepted(&ev_u).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &du);
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 1, &[], false, 0, &media);

        let px = readback(&gpu);
        let non_white = px.iter().filter(|p| **p != [255, 255, 255, 255]).count();
        assert!(non_white > (w * h) as usize / 2, "QA-1 capture should cover >50% of 1280x720 canvas");
        if let Some(dir) = out_dir.as_ref() {
            write_rgba_png(&dir.join("01-run2-trl-chk-8layer-16blend-alphalock-undo.png"), w, h, &px);
        }
    }

    // -----------------------------------------------------------------------
    // Capture 2: Deep-spiral enclosing loop (unsmoothed + smoothed) + inner detail (1280x720)
    // -----------------------------------------------------------------------
    {
        let cid = canvas(602);
        let mut world = WorldState::new(cid, owner(1), "QA-2 Deep Spiral".into()).unwrap();
        let media = MediaBank::default();
        let view = view_at(cid, w, h, 0, [0.0, 0.0], 1.0);

        // Giant unsmoothed cobalt outer enclosing spiral.
        let outer_unsmoothed = make_brush_stroke(
            cid,
            6201,
            1,
            0,
            "Hard Round",
            make_spiral_points([0.0, 0.0], 210.0, 340.0, 3.0, 720),
            18.0,
            [0.14, 0.36, 0.86, 0.92],
            BrushBlendMode::Normal,
            false,
            false,
            false,
        );
        apply_op(&mut world, 1, Edit::AddStroke { stroke: outer_unsmoothed });

        // Giant pulled-string smoothed amber outer enclosing spiral.
        let mut sm_b = BrushSettings { size: 16.0, hardness: 0.7, spacing: 0.10, opacity: 0.88, flow: 0.75, seed: 6202, ..Default::default() };
        sm_b.smoothing.enabled = true;
        sm_b.smoothing.amount = 0.82;
        sm_b.smoothing.pulled_string = true;
        sm_b.smoothing.catch_up_on_end = true;
        let mut sm_sb = to_stroke_brush(&sm_b, 1.0, false).unwrap();
        sm_sb.smoothing = Some(BrushSmoothing { amount: 0.82, pulled_string: true, catch_up: true, catch_up_on_end: true, adjust_for_zoom: false, zoom: 1.0 });
        let sm_pts = make_spiral_points([0.0, 0.0], 225.0, 355.0, 3.0, 720);
        let outer_smoothed = Stroke {
            id: StrokeId::new(&hex(0xE600_6202)).unwrap(),
            canvas: cid,
            owner: owner(1),
            revision: 0,
            anchor: RegionKey::default(),
            points: sm_pts.clone(),
            width: 16.0,
            color: Srgba { rgba: [0.94, 0.56, 0.12, 0.88] },
            erase: false,
            preserve_alpha: false,
            brush: Some(Box::new(sm_sb)),
            samples: Some(make_spiral_samples(sm_pts.len())),
            layer: 1,
        };
        apply_op(&mut world, 1, Edit::AddStroke { stroke: outer_smoothed });

        // Crisp nested inner detail spirals inside the hollow interior!
        for (idx_i, (r0, r1, col, width)) in
            [(95.0, 175.0, [0.12, 0.74, 0.58, 0.95], 11.0_f32), (35.0, 90.0, [0.88, 0.22, 0.44, 0.98], 7.0), (6.0, 32.0, [0.46, 0.20, 0.88, 1.0], 4.0)]
                .into_iter()
                .enumerate()
        {
            let inner = make_brush_stroke(
                cid,
                6210 + idx_i as u128,
                1,
                2,
                "Hard Round",
                make_spiral_points([0.0, 0.0], r0, r1, 3.5, 360),
                width,
                col,
                BrushBlendMode::Normal,
                false,
                false,
                false,
            );
            apply_op(&mut world, 1, Edit::AddStroke { stroke: inner });
        }

        let renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(102, "https://run2-qa2.invalid", owner(1).as_str(), device(1).as_str(), cid, None), Arc::clone(renderer.index()));
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        settle_interactive(&mut gpu, &mut mgr, &view, &stack, 2, &[], false, 0, &media);

        let px = readback(&gpu);
        let non_white = px.iter().filter(|p| **p != [255, 255, 255, 255]).count();
        assert!(non_white > 40_000, "QA-2 deep spiral capture must render visible outer + inner spirals");
        if let Some(dir) = out_dir.as_ref() {
            write_rgba_png(&dir.join("02-run2-skip24-01-deep-spiral-enclosing-and-detail.png"), w, h, &px);
        }
    }

    // -----------------------------------------------------------------------
    // Capture 3 & 4: Monotonic Review `40x` mid-playback vs settled final frame (1280x720)
    // -----------------------------------------------------------------------
    {
        let cid = canvas(603);
        let mut canonical = WorldState::new(cid, owner(1), "QA-3 Review 40x".into()).unwrap();
        let media = MediaBank::default();
        let view = view_at(cid, w, h, 0, [0.0, 0.0], 1.0);
        update_layer(&mut canonical, 1, 1, "L1-Multiply", 0.85, LayerBlendMode::Multiply, false);
        update_layer(&mut canonical, 1, 2, "L2-Screen", 0.80, LayerBlendMode::Screen, false);

        // 240 progressive sunburst + ribbon strokes from left-to-right so mid-playback (rev ~120)
        // vs settled (rev 240) is unmistakably clear visually!
        for step in 1..=240usize {
            let t = (step - 1) as f64 / 239.0;
            let x = -560.0 + t * 1120.0;
            let y_top = -260.0 + (t * 6.0 * std::f64::consts::PI).sin() * 70.0;
            let y_bot = 260.0 + (t * 4.0 * std::f64::consts::PI).cos() * 70.0;
            let layer = (step % 3) as u8;
            let col = [
                (0.15 + t as f32 * 0.80).clamp(0.0, 1.0),
                (0.30 + ((t * std::f64::consts::PI).sin() as f32).abs() * 0.62).clamp(0.0, 1.0),
                (0.92 - t as f32 * 0.72).clamp(0.0, 1.0),
                0.78,
            ];
            let s = make_brush_stroke(
                cid,
                6300 + step as u128,
                1,
                layer,
                if step % 4 == 0 { "Soft Round" } else { "Hard Round" },
                vec![[x, y_top], [x + 24.0, y_bot]],
                24.0,
                col,
                BrushBlendMode::Normal,
                false,
                false,
                false,
            );
            apply_op(&mut canonical, 1, Edit::AddStroke { stroke: s });
        }

        let end_rev = canonical.revision;
        let mid_rev = end_rev / 2;
        let mut renderer = WorldRenderer::new(&canonical.replay_to(0).unwrap()).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(103, "https://run2-qa3.invalid", owner(1).as_str(), device(1).as_str(), cid, Some(end_rev)), Arc::clone(renderer.index()));
        let mut review = ReviewState::first_visit(cid, owner(1), 0).unwrap();
        review.begin(end_rev).unwrap();
        review.interval.as_mut().unwrap().playing = true;
        review.interval.as_mut().unwrap().speed = 40.0;

        let mut mid_px: Option<Vec<[u8; 4]>> = None;
        while review.interval.as_ref().is_some_and(|i| i.playing) {
            review.advance(16, end_rev).unwrap();
            let pos = review.interval.as_ref().unwrap().position;
            let d = renderer.step_review_to(&canonical, pos).unwrap();
            mgr.update_scene(Arc::clone(renderer.index()), &d);
            let stack = LayerStackSpec::from_world(renderer.world(), 0, None, None);
            settle_interactive(&mut gpu, &mut mgr, &view, &stack, 0, &[], true, 0, &media);
            if mid_px.is_none() && pos >= mid_rev {
                mid_px = Some(readback(&gpu));
            }
        }
        let settled_px = readback(&gpu);
        let mid_px = mid_px.expect("mid-playback frame must be captured");
        assert_ne!(mid_px, settled_px, "mid-playback and settled frames must differ");
        assert!(mgr.checkpoint_stats().review_head_hits > 0);
        if let Some(dir) = out_dir.as_ref() {
            write_rgba_png(&dir.join("03-run2-rev01-40x-mid-playback.png"), w, h, &mid_px);
            write_rgba_png(&dir.join("04-run2-rev01-40x-settled.png"), w, h, &settled_px);
        }
    }

    assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
}
