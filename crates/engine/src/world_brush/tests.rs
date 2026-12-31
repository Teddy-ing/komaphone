use super::rasterize::{
    AccumTile, BrushTransform, DabSampler, StrokeRenderCtx, accumulate_dab_on_tile, deposit_dab_pixel, finalize_single_tile, generate_capped_dabs,
    prepare_assets, sample_texture,
};
use super::*;
use photocraft_codecs::{ChannelLayout, EncodeOptions, Format, Image};
use photocraft_color::BlendMode;
use photocraft_paint::{
    BrushSettings, Pattern, PatternStyle, TipShape, dynamics::DabGenerator, procedural::chalk_tip, render::texture_combine, rng::hash2, tile::b64_encode,
};
use photocraft_scene::brush::{BrushDynamic, BrushMaskMode, BrushPattern, BrushTexture, StrokeSample};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, Wide, coordinates};
use std::collections::BTreeMap;

/// Naive reference rasterizer (sequential, no saturation early-out, no core fast-fill,
/// no fast-round specialization, full `to_paint_settings`) used as the exact equivalence oracle.
fn rasterize_reference(stroke: &Stroke, view: &Viewport, density: f32) -> Option<RasterizedBrushStroke> {
    let brush = stroke.brush.as_deref()?;
    let xf = BrushTransform::new(stroke, brush, view, density).unwrap();
    let assets = prepare_assets(brush).unwrap();
    let settings = to_paint_settings(stroke, brush).unwrap();
    let smoothing_zoom = brush.smoothing.as_ref().map_or(1.0, |sm| sm.zoom);
    let mut generator = DabGenerator::new(&settings, smoothing_zoom);
    let points = stroke_points_in_brush_space(stroke, brush);
    let mut dabs = Vec::new();
    let mut duals = Vec::new();
    generator.push(&points, &mut dabs, &mut duals);
    generator.finish(&mut dabs, &mut duals);

    let ctx = StrokeRenderCtx::new(stroke, brush, assets, xf);
    let mut tiles: BTreeMap<(u32, u32), AccumTile> = BTreeMap::new();
    for (d, dual) in dabs.iter().map(|d| (d, false)).chain(duals.iter().map(|d| (d, true))).take(MAX_STROKE_DABS) {
        let Some(mut pd) = ctx.prepare_dab(d, dual) else { continue };
        // Force generic non-specialized path and disable core fast-fill & tile min_cov early-out.
        pd.fast_round = false;
        pd.core2 = 0.0;
        let t0x = pd.x0 / WORLD_BRUSH_TILE;
        let t1x = (pd.x1 - 1) / WORLD_BRUSH_TILE;
        let t0y = pd.y0 / WORLD_BRUSH_TILE;
        let t1y = (pd.y1 - 1) / WORLD_BRUSH_TILE;
        for ty in t0y..=t1y {
            for tx in t0x..=t1x {
                let tile = tiles.entry((tx, ty)).or_insert_with(|| AccumTile::new_dense(ctx.wet, ctx.per_dab_color, ctx.has_dual));
                tile.min_cov = -1.0; // disable whole-tile early-out
                let mips = if pd.dual { ctx.assets.dual_tip.as_deref() } else { ctx.assets.tip.as_deref() };
                let sampler = DabSampler { pd: &pd, dbx: ctx.xf.brush_per_phys_x, dby: ctx.xf.brush_per_phys_y, mips };
                let tile_x0 = tx * WORLD_BRUSH_TILE;
                let tile_y0 = ty * WORLD_BRUSH_TILE;
                let tile_w = ctx.xf.phys_w.saturating_sub(tile_x0).min(WORLD_BRUSH_TILE);
                let tile_h = ctx.xf.phys_h.saturating_sub(tile_y0).min(WORLD_BRUSH_TILE);
                let px0 = tile_x0.max(pd.x0);
                let px1 = (tile_x0 + tile_w).min(pd.x1);
                let py0 = tile_y0.max(pd.y0);
                let py1 = (tile_y0 + tile_h).min(pd.y1);
                let half_w = f64::from(ctx.xf.phys_w) * 0.5;
                let half_h = f64::from(ctx.xf.phys_h) * 0.5;
                let dbx = ctx.xf.brush_per_phys_x;
                let dby = ctx.xf.brush_per_phys_y;
                let stride = WORLD_BRUSH_TILE as usize;
                let tex_origin =
                    pd.tex_tip.then(|| ctx.assets.texture.as_deref().map(|pat| (pat, ctx.xf.tile_tex_origin(px0, py0, pat, pd.tex_scale)))).flatten();
                let hash_origin = pd.noise.then(|| ctx.xf.tile_hash_origin(px0, py0));
                for py in py0..py1 {
                    let dy_base = pd.dab_off_y + (f64::from(py) + 0.5 - half_h) * dby;
                    let ly = (py - tile_y0) as usize;
                    let sy_step = py - py0;
                    let hy = hash_origin.map(|(_, _, hy0, fy0)| ctx.xf.hash_cell_y(hy0, fy0, sy_step, py));
                    let row_tex_y = tex_origin.map(|(_, (_, ty0))| ty0 + f64::from(sy_step) * dby);
                    for px in px0..px1 {
                        let dx_base = pd.dab_off_x + (f64::from(px) + 0.5 - half_w) * dbx;
                        let Some((mut val, rn)) = sampler.sample(dx_base, dy_base) else { continue };
                        if val <= 0.0 {
                            continue;
                        }
                        let sx_step = px - px0;
                        if let (Some((hx0, fx0, _, _)), Some(hy_val)) = (hash_origin, hy)
                            && val < 1.0
                        {
                            let hx_val = ctx.xf.hash_cell_x(hx0, fx0, sx_step, px);
                            let n = hash2(hx_val, hy_val, NOISE_SALT);
                            let hard = if n < val { 1.0 } else { 0.0 };
                            val += (hard - val) * 0.7;
                        }
                        if let (Some((pat, (tx0, _))), Some(wy)) = (tex_origin, row_tex_y) {
                            let wx = tx0 + f64::from(sx_step) * dbx;
                            val = texture_combine(pd.tex_mode, val, sample_texture(pat, pd.tex_scale, wx, wy), pd.depth);
                        }
                        let v = val * pd.alpha;
                        if v <= 0.0 {
                            continue;
                        }
                        let lx = (px - tile_x0) as usize;
                        deposit_dab_pixel(tile, ly * stride + lx, &pd, ctx.per_dab_color, v, rn);
                    }
                }
            }
        }
    }
    let out_tiles: Vec<BrushTile> = tiles.iter().filter_map(|(&(tx, ty), tile)| finalize_single_tile(&ctx, tx, ty, tile)).collect();
    (!out_tiles.is_empty()).then_some(RasterizedBrushStroke {
        mode: blend_mode_to_paint(brush.mode),
        behind: brush.behind && !stroke.erase,
        erase: stroke.erase,
        aliased: brush.aliased,
        phys_w: xf.phys_w,
        phys_h: xf.phys_h,
        tiles: out_tiles,
    })
}

fn test_ids() -> (CanvasId, OwnerId, StrokeId) {
    (
        CanvasId::new("11111111111111111111111111111111").unwrap(),
        OwnerId::new("22222222222222222222222222222222").unwrap(),
        StrokeId::new("33333333333333333333333333333333").unwrap(),
    )
}

fn make_view(canvas: CanvasId, zoom: f64, depth: u8, center_local: [f64; 2]) -> Viewport {
    let region = RegionKey { depth, x: Wide(0), y: Wide(0) };
    let pt = coordinates::point(&region, center_local).unwrap();
    let camera = coordinates::target(canvas, pt, depth, zoom).unwrap();
    Viewport { camera, width: 320, height: 240 }
}

fn tiles_map(r: &Option<RasterizedBrushStroke>) -> BTreeMap<(u32, u32), &BrushTile> {
    let mut m = BTreeMap::new();
    if let Some(r) = r {
        for t in &r.tiles {
            m.insert((t.x0, t.y0), t);
        }
    }
    m
}

fn max_raster_diff(a: &Option<RasterizedBrushStroke>, b: &Option<RasterizedBrushStroke>) -> f32 {
    let ma = tiles_map(a);
    let mb = tiles_map(b);
    assert_eq!(ma.keys().collect::<Vec<_>>(), mb.keys().collect::<Vec<_>>(), "tile keys differ");
    let stride = WORLD_BRUSH_TILE as usize;
    let pixel_at = |t: &BrushTile, lx: usize, ly: usize| -> ([f32; 4], f32) {
        if let Some(u) = t.uniform_pixel {
            return u;
        }
        let i = ly * stride + lx;
        (t.pixels.get(i).copied().unwrap_or([0.0; 4]), t.mask.get(i).copied().unwrap_or(0.0))
    };
    let mut max_d = 0.0f32;
    for (k, ta) in &ma {
        let tb = mb[k];
        assert_eq!((ta.width, ta.height), (tb.width, tb.height));
        for ly in 0..ta.height as usize {
            for lx in 0..ta.width as usize {
                let (pa, xa) = pixel_at(ta, lx, ly);
                let (pb, xb) = pixel_at(tb, lx, ly);
                for c in 0..4 {
                    max_d = max_d.max((pa[c] - pb[c]).abs());
                }
                max_d = max_d.max((xa - xb).abs());
            }
        }
    }
    max_d
}

#[test]
fn optimized_rasterizer_matches_reference_exact_across_brushes_and_zooms() {
    let (canvas, owner, id) = test_ids();
    let pts: Vec<[f64; 2]> = (0..25).map(|i| [40.0 + i as f64 * 9.0, 60.0 + (i as f64 * 0.4).sin() * 35.0]).collect();
    let samples: Vec<StrokeSample> = (0..25).map(|i| StrokeSample { time_ms: i as f64 * 40.0, ..Default::default() }).collect();

    let make_brush = |mut b: BrushSettings| {
        b.seed = 42;
        to_stroke_brush(&b, 1.0, false).unwrap()
    };
    let mut hard = BrushSettings { size: 30.0, hardness: 1.0, spacing: 0.05, opacity: 1.0, flow: 1.0, ..Default::default() };
    hard.smoothing.enabled = false;
    let mut airbrush =
        BrushSettings { size: 64.0, hardness: 0.0, spacing: 0.10, opacity: 1.0, flow: 0.10, build_up: true, build_up_rate: 25.0, ..Default::default() };
    airbrush.smoothing.enabled = false;
    let mut water = BrushSettings { size: 48.0, hardness: 0.3, spacing: 0.10, opacity: 0.8, flow: 0.6, wet_edges: true, ..Default::default() };
    water.texture.enabled = true;
    water.texture.pattern = Pattern::Procedural { style: PatternStyle::Paper, size: 128, seed: 7 };
    water.smoothing.enabled = false;
    let mut chalk =
        BrushSettings { size: 36.0, hardness: 1.0, spacing: 0.12, opacity: 0.9, flow: 0.8, tip: TipShape::Sampled(chalk_tip(64, 7)), ..Default::default() };
    chalk.smoothing.enabled = false;
    let mut color_dyn = BrushSettings { size: 32.0, hardness: 0.5, spacing: 0.15, opacity: 0.85, flow: 0.5, noise: true, ..Default::default() };
    color_dyn.color_dynamics.enabled = true;
    color_dyn.color_dynamics.per_tip = true;
    color_dyn.color_dynamics.hue_jitter = 0.4;
    color_dyn.mode = BlendMode::Multiply;
    color_dyn.smoothing.enabled = false;

    let cases = [
        ("hard_1x", make_brush(hard.clone()), 1.0, false),
        ("hard_4x", make_brush(hard.clone()), 4.0, false),
        ("hard_16x", make_brush(hard), 16.0, false),
        ("airbrush_4x", make_brush(airbrush.clone()), 4.0, true),
        ("airbrush_16x", make_brush(airbrush), 16.0, true),
        ("watercolor_4x", make_brush(water), 4.0, false),
        ("chalk_4x", make_brush(chalk), 4.0, false),
        ("colordyn_mult_2x", make_brush(color_dyn), 2.0, false),
    ];

    for (label, brush, zoom, with_samples) in cases {
        let stroke = Stroke {
            id,
            canvas,
            owner,
            revision: 0,
            anchor: RegionKey { depth: 0, x: Wide(0), y: Wide(0) },
            points: pts.clone(),
            width: f64::from(brush.authored_size),
            color: Srgba { rgba: [0.2, 0.5, 0.85, 1.0] },
            erase: false,
            brush: Some(Box::new(brush)),
            samples: with_samples.then(|| samples.clone()),
            layer: 0,
            preserve_alpha: false,
        };
        let view = make_view(canvas, zoom, 0, [140.0, 60.0]);
        let mut work = 0u64;
        let opt = rasterize_world_stroke(&stroke, &view, 1.0, &mut work, MAX_BRUSH_WORK_SAMPLES).unwrap();
        let reference = rasterize_reference(&stroke, &view, 1.0);
        let diff = max_raster_diff(&opt, &reference);
        assert!(diff <= 1e-4, "{label}: optimized vs reference max f32 diff = {diff}");
        if let (Some(a), Some(b)) = (&opt, &reference)
            && a.is_direct_premul()
        {
            let ma = tiles_map(&opt);
            let mb = tiles_map(&reference);
            let mut max_u8 = 0u8;
            for (k, ta) in &ma {
                let pa = ta.to_premul_rgba8_padded(a.aliased);
                let pb = mb[k].to_premul_rgba8_padded(b.aliased);
                for (&xa, &xb) in pa.iter().zip(&pb) {
                    max_u8 = max_u8.max(xa.abs_diff(xb));
                }
            }
            assert_eq!(max_u8, 0, "{label}: optimized vs reference max u8 diff = {max_u8}");
        }
    }
}

#[test]
fn custom_non_pow2_pattern_preserves_exact_native_period_past_65536() {
    let (canvas, owner, id) = test_ids();
    // 96×96 custom gradient tile (96 does NOT divide 65536) at scale 1.37 -> exact period 131.52.
    let side = 96u16;
    let mut pixels = vec![0u8; (side as usize) * (side as usize)];
    for y in 0..side as usize {
        for x in 0..side as usize {
            pixels[y * side as usize + x] = ((x * 255) / (side as usize - 1)) as u8;
        }
    }
    let img = Image::from_u8(u32::from(side), u32::from(side), ChannelLayout::Gray, pixels).unwrap();
    let png = photocraft_codecs::encode(&img, Format::Png, &EncodeOptions::default()).unwrap();
    let png_b64 = b64_encode(&png);
    let scale = 1.37_f32;
    let period = f64::from(side) * f64::from(scale);

    let make_stroke_at = |x_offset: f64| {
        let mut b = BrushSettings { size: 40.0, hardness: 1.0, spacing: 0.1, opacity: 1.0, flow: 1.0, ..Default::default() };
        b.smoothing.enabled = false;
        let mut sb = to_stroke_brush(&b, 1.0, false).unwrap();
        sb.texture = Some(BrushTexture {
            pattern: BrushPattern::Tile { width: side, height: side, png_b64: png_b64.clone() },
            invert: false,
            scale,
            brightness: 0.0,
            contrast: 0.0,
            each_tip: false,
            mode: BrushMaskMode::Multiply,
            depth: 1.0,
            depth_jitter: BrushDynamic::default(),
        });
        Stroke {
            id,
            canvas,
            owner,
            revision: 0,
            anchor: RegionKey { depth: 0, x: Wide(0), y: Wide(0) },
            points: vec![[x_offset, 100.0], [x_offset + 60.0, 100.0]],
            width: 40.0,
            color: Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
            erase: false,
            brush: Some(Box::new(sb)),
            samples: None,
            layer: 0,
            preserve_alpha: false,
        }
    };

    // Shift by an exact multiple of the pattern's native period (`period * 600 = 78,912 > 65,536`).
    // With an arbitrary 65536 wrap, these two strokes would jump out of phase; with exact
    // per-pattern period wrapping, their texture phases match identically!
    let x0 = 50.0;
    let x1 = x0 + period * 600.0;
    assert!(x1 > 65536.0 && x1 <= 8192.0 * 10.0);
    // Use a fine brush_per_local (authored_size = 400, stroke.width = 40 -> 10x) so local coords stay within MAX_STROKE_LOCAL!
    let mut s0 = make_stroke_at(50.0);
    s0.brush.as_mut().unwrap().authored_size = 400.0;
    s0.width = 40.0; // brush_per_local = 10 -> p0 = 50 -> bx = 500
    let local_shift = (period * 600.0) / 10.0; // 7891.2 local -> 78912 brush units (> 65536!)
    let mut s1 = make_stroke_at(50.0 + local_shift);
    s1.brush.as_mut().unwrap().authored_size = 400.0;
    s1.width = 40.0;

    let v0 = make_view(canvas, 1.0, 0, [80.0, 100.0]);
    let v1 = make_view(canvas, 1.0, 0, [80.0 + local_shift, 100.0]);
    let mut w0 = 0u64;
    let mut w1 = 0u64;
    let r0 = rasterize_world_stroke(&s0, &v0, 1.0, &mut w0, MAX_BRUSH_WORK_SAMPLES).unwrap();
    let r1 = rasterize_world_stroke(&s1, &v1, 1.0, &mut w1, MAX_BRUSH_WORK_SAMPLES).unwrap();
    let diff = max_raster_diff(&r0, &r1);
    assert!(diff <= 2e-3, "pattern shifted by exact 600*native_period past 65536 drifted by {diff}");
}

#[test]
fn live_brush_dirty_tile_cache_matches_full_raster_with_smoothing_tail() {
    let (canvas, owner, id) = test_ids();
    let mut b = BrushSettings { size: 32.0, hardness: 0.4, spacing: 0.1, opacity: 0.75, flow: 0.4, wet_edges: true, ..Default::default() };
    b.smoothing.enabled = true;
    b.smoothing.amount = 0.6;
    b.smoothing.catch_up_on_end = true;
    b.seed = 99;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let pts: Vec<[f64; 2]> = (0..30).map(|i| [20.0 + i as f64 * 8.0, 40.0 + (i as f64 * 0.3).cos() * 40.0]).collect();
    let samples: Vec<StrokeSample> = (0..30).map(|i| StrokeSample { time_ms: i as f64 * 16.0, ..Default::default() }).collect();
    let full_stroke = Stroke {
        id,
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey { depth: 0, x: Wide(0), y: Wide(0) },
        points: pts.clone(),
        width: 32.0,
        color: Srgba { rgba: [0.8, 0.2, 0.3, 1.0] },
        erase: false,
        brush: Some(Box::new(sb)),
        samples: Some(samples.clone()),
        layer: 0,
        preserve_alpha: false,
    };
    let view = make_view(canvas, 1.0, 0, [140.0, 40.0]);
    let mut init = full_stroke.clone();
    init.points = vec![pts[0]];
    init.samples = Some(vec![samples[0]]);
    let mut live = LiveWorldBrush::new(&init, &view, 1.0).unwrap();
    for end in 2..=pts.len() {
        live.sync_points(&pts[..end], Some(&samples[..end])).unwrap();
        let _ = live.preview_raster().unwrap();
    }
    let live_final = live.preview_raster().unwrap();
    let mut work = 0u64;
    let batch_final = rasterize_world_stroke(&full_stroke, &view, 1.0, &mut work, MAX_BRUSH_WORK_SAMPLES).unwrap();
    let diff = max_raster_diff(&live_final, &batch_final);
    assert!(diff <= 1e-5, "LiveWorldBrush incremental cache diverged from full raster by {diff}");
}

#[test]
fn cp8_deep_zoom_uniform_equivalence_matches_dense_oracle() {
    let (canvas, owner, id) = test_ids();
    let pts: Vec<[f64; 2]> = (0..16).map(|i| [-60.0 + i as f64 * 10.0, -20.0 + (i as f64 * 0.35).sin() * 14.0]).collect();
    let samples: Vec<StrokeSample> = (0..16).map(|i| StrokeSample { time_ms: i as f64 * 16.0, ..Default::default() }).collect();
    let make_brush = |mut b: BrushSettings| {
        b.seed = 77;
        b.smoothing.enabled = false;
        to_stroke_brush(&b, 1.0, false).unwrap()
    };
    let hard = BrushSettings { size: 40.0, hardness: 1.0, spacing: 0.1, opacity: 1.0, flow: 1.0, ..Default::default() };
    let soft = BrushSettings { size: 48.0, hardness: 0.0, spacing: 0.12, opacity: 0.7, flow: 0.25, ..Default::default() };
    let airbrush =
        BrushSettings { size: 50.0, hardness: 0.0, spacing: 0.10, opacity: 1.0, flow: 0.10, build_up: true, build_up_rate: 20.0, ..Default::default() };
    let mut water = BrushSettings { size: 44.0, hardness: 0.3, spacing: 0.12, opacity: 0.85, flow: 0.6, wet_edges: true, ..Default::default() };
    water.texture.enabled = true;
    water.texture.pattern = Pattern::Procedural { style: PatternStyle::Paper, size: 256, seed: 5 };
    let chalk =
        BrushSettings { size: 36.0, hardness: 1.0, spacing: 0.12, opacity: 0.9, flow: 0.8, tip: TipShape::Sampled(chalk_tip(64, 5)), ..Default::default() };
    let mut dissolve_noise = BrushSettings { size: 36.0, hardness: 0.5, spacing: 0.15, opacity: 0.75, flow: 0.5, noise: true, ..Default::default() };
    dissolve_noise.mode = BlendMode::Dissolve;
    let mut color_dyn = BrushSettings { size: 38.0, hardness: 0.4, spacing: 0.15, opacity: 0.85, flow: 0.5, ..Default::default() };
    color_dyn.color_dynamics.enabled = true;
    color_dyn.color_dynamics.per_tip = true;
    color_dyn.color_dynamics.hue_jitter = 0.35;
    color_dyn.mode = BlendMode::Multiply;

    let cases = [
        ("hard_d6_interior", make_brush(hard.clone()), 6u8, [0.0, 0.0], true),
        ("hard_d6_rim_aa", make_brush(hard.clone()), 6u8, [-60.0, 0.0], false),
        ("soft_d6", make_brush(soft), 6u8, [0.0, 0.0], true),
        ("airbrush_d12", make_brush(airbrush), 12u8, [0.0, 0.0], true),
        ("watercolor_d6", make_brush(water.clone()), 6u8, [0.0, 0.0], true),
        ("watercolor_d12", make_brush(water), 12u8, [0.0, 0.0], true),
        ("chalk_d12", make_brush(chalk), 12u8, [0.0, 0.0], true),
        ("dissolve_noise_d6", make_brush(dissolve_noise), 6u8, [0.0, 0.0], true),
        ("colordyn_mult_d12", make_brush(color_dyn), 12u8, [0.0, 0.0], true),
    ];

    for (label, sb, depth, center_local, expect_uniform) in cases {
        let stroke = Stroke {
            id,
            canvas,
            owner,
            revision: 0,
            anchor: RegionKey { depth: 0, x: Wide(0), y: Wide(0) },
            points: pts.clone(),
            width: f64::from(sb.authored_size),
            color: Srgba { rgba: [0.18, 0.44, 0.82, 1.0] },
            erase: false,
            brush: Some(Box::new(sb)),
            samples: Some(samples.clone()),
            layer: 0,
            preserve_alpha: false,
        };
        let view = make_view(canvas, 1.0, depth, center_local);
        let mut work = 0u64;
        let fast = rasterize_world_stroke(&stroke, &view, 1.0, &mut work, MAX_BRUSH_WORK_SAMPLES).unwrap();
        let oracle = rasterize_reference(&stroke, &view, 1.0);
        let diff = max_raster_diff(&fast, &oracle);
        assert!(diff <= 1e-4, "{label}: uniform fast path diverged from dense oracle by {diff}");
        if expect_uniform && let Some(ref f) = fast {
            assert!(f.tiles.iter().any(|t| t.uniform_pixel.is_some()), "{label}: expected uniform sub-tile shortcut to engage at depth {depth}");
        }
        if let (Some(fa), Some(or)) = (&fast, &oracle) {
            let ma = tiles_map(&fast);
            let mb = tiles_map(&oracle);
            for (k, ta) in &ma {
                let pa = ta.to_premul_rgba8_padded(fa.aliased);
                let pb = mb[k].to_premul_rgba8_padded(or.aliased);
                let max_u8 = pa.iter().zip(&pb).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
                assert_eq!(max_u8, 0, "{label}: RGBA8 delta {max_u8} != 0 vs dense oracle");
            }
        }
    }
}

#[test]
fn shared_paper_live_eraser_on_rgba8_tile_matches_transparent_layer_composition() {
    use photocraft_scene::spatial::{TILE_PHYSICAL, TileKey, select_target_lod};
    let (canvas, owner, id) = test_ids();
    let view = make_view(canvas, 1.0, 0, [80.0, 60.0]);
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();

    // Prepare a partial-opacity paint stroke on a transparent layer, plus a white-paper RGBA8 base.
    let mut paint_b = BrushSettings { size: 32.0, hardness: 0.7, spacing: 0.1, opacity: 0.8, color: [0.1, 0.3, 0.9, 1.0], ..Default::default() };
    paint_b.smoothing.enabled = false;
    let paint_sb = to_stroke_brush(&paint_b, 1.0, false).unwrap();
    let paint_stroke = Stroke {
        id,
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[30.0, 60.0], [130.0, 60.0]],
        width: 32.0,
        color: Srgba { rgba: paint_b.color },
        erase: false,
        brush: Some(Box::new(paint_sb)),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let mut work = 0u64;
    let paint_raster = rasterize_world_stroke_in_tile(&paint_stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None).unwrap().unwrap();
    let side = TILE_PHYSICAL as usize;
    let mut layer = vec![[0.0f32; 4]; side * side];
    composite_brush_onto_layer(&paint_raster, &mut layer, TILE_PHYSICAL, false, |_| {});
    let mut paper = vec![[1.0f32; 4]; side * side];
    for (dst, src) in paper.iter_mut().zip(&layer) {
        let inv = 1.0 - src[3];
        for ch in 0..4 {
            dst[ch] = (src[ch] + dst[ch] * inv).clamp(0.0, 1.0);
        }
    }
    let base_rgba8 = pack_world_tile_rgba8(tile, &paper, false);

    // Now build a LiveTileBrush for a 50% shared-paper eraser crossing the stroke.
    let mut erase_b = BrushSettings { size: 28.0, hardness: 0.6, spacing: 0.1, opacity: 0.5, erase: true, ..Default::default() };
    erase_b.smoothing.enabled = false;
    let erase_sb = to_stroke_brush(&erase_b, 1.0, false).unwrap();
    let erase_id = StrokeId::new("44444444444444444444444444444444").unwrap();
    let erase_stroke = Stroke {
        id: erase_id,
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[80.0, 20.0], [80.0, 100.0]],
        width: 28.0,
        color: Srgba { rgba: [0.0; 4] },
        erase: true,
        brush: Some(Box::new(erase_sb)),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let mut live_tile_brush = LiveTileBrush::new(&erase_stroke, tile.lod).unwrap();
    live_tile_brush.prepare_tiles(&[tile]).unwrap();
    let (_, erase_raster) = live_tile_brush.get_prepared_tile(tile).unwrap();

    let fast_rgba8 = composite_brush_onto_rgba8_tile(tile, erase_raster, &base_rgba8, false);

    // Reference: erase transparent `layer` and composite once over white paper `[1.0; 4]`.
    composite_brush_onto_layer(erase_raster, &mut layer, TILE_PHYSICAL, false, |_| {});
    let mut ref_paper = vec![[1.0f32; 4]; side * side];
    for (dst, src) in ref_paper.iter_mut().zip(&layer) {
        let inv = 1.0 - src[3];
        for ch in 0..4 {
            dst[ch] = (src[ch] + dst[ch] * inv).clamp(0.0, 1.0);
        }
    }
    let ref_rgba8 = pack_world_tile_rgba8(tile, &ref_paper, false);

    for (a, b) in fast_rgba8.iter().zip(&ref_rgba8) {
        assert!(a.abs_diff(*b) <= 1, "shared-paper live eraser diverged from transparent layer: {a} vs {b}");
    }
    // Center intersection (physical ~82, 62) must be lighter than original blue stroke.
    let center_off = (62 * side + 82) * 4;
    assert!(fast_rgba8[center_off] > base_rgba8[center_off], "eraser must lighten stroke toward white paper");
}

#[test]
fn dense_300px_stroke_at_81_45x_capture_and_deep_zoom_rake_succeed_while_hostile_budget_rejects() {
    let canvas = CanvasId::new("00000000000000000000000000000001").unwrap();
    let owner = OwnerId::new("00000000000000000000000000000002").unwrap();
    let id = StrokeId::new("55555555555555555555555555555555").unwrap();

    // 1. Reproduce 17-03 Paint Bucket catch-22: dense 300px Hard Round stroke at 1.00x,
    //    captured at 81.45x zoom over a 2048x1080 viewport.
    let mut b = BrushSettings { size: 300.0, hardness: 1.0, spacing: 0.03, opacity: 1.0, color: [0.2, 0.4, 0.8, 1.0], ..Default::default() };
    b.smoothing.enabled = false;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let mut pts = Vec::new();
    for pass in 0..6 {
        let y = if pass % 2 == 0 { 0.0 } else { 10.0 };
        pts.push([-120.0, y]);
        pts.push([120.0, y]);
    }
    let big_stroke = Stroke {
        id,
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width: 300.0,
        color: Srgba { rgba: b.color },
        erase: false,
        brush: Some(Box::new(sb)),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let mut cam = coordinates::home(canvas);
    cam.zoom = 81.45;
    let capture_view = Viewport { camera: cam, width: 2048, height: 1080 };
    let mut work = 0u64;
    let res = rasterize_world_stroke(&big_stroke, &capture_view, 1.0, &mut work, MAX_BRUSH_WORK_SAMPLES).unwrap();
    assert!(res.is_some(), "dense 300px stroke captured at 81.45x must rasterize without tripping upfront budget");
    assert!(work < MAX_BRUSH_WORK_SAMPLES / 10, "O(1) uniform collapse should keep actual work tiny, got {work}");

    // 2. Deep-zoom Rake tile (uniform sub-tile collapse on sampled procedural tip).
    let presets = photocraft_paint::presets::builtin();
    let mut rake_b = photocraft_paint::presets::find(&presets, "Rake").unwrap().brush.clone();
    rake_b.size = 200.0;
    rake_b.spacing = 0.03;
    rake_b.smoothing.enabled = false;
    let rake_sb = to_stroke_brush(&rake_b, 1.0, false).unwrap();
    let rake_stroke = Stroke {
        id: StrokeId::new("66666666666666666666666666666666").unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[-100.0, 0.0], [100.0, 0.0], [-100.0, 5.0], [100.0, 5.0]],
        width: 200.0,
        color: Srgba { rgba: [0.1, 0.1, 0.1, 1.0] },
        erase: false,
        brush: Some(Box::new(rake_sb)),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let deep_tile = photocraft_scene::spatial::TileKey::new(45, 0, 0).unwrap();
    let mut rake_work = 0u64;
    let _ = rasterize_world_stroke_in_tile(&rake_stroke, deep_tile, &mut rake_work, MAX_BRUSH_WORK_SAMPLES, false, None).unwrap();

    // 3. Truly hostile uncollapsed workload (wet + noise + low budget) must still reject with Err!
    let mut hostile_b = BrushSettings { size: 120.0, hardness: 0.2, spacing: 0.05, wet_edges: true, noise: true, opacity: 1.0, ..Default::default() };
    hostile_b.smoothing.enabled = false;
    let hostile_sb = to_stroke_brush(&hostile_b, 1.0, false).unwrap();
    let hostile_stroke = Stroke {
        id: StrokeId::new("77777777777777777777777777777777").unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0], [200.0, 200.0]],
        width: 120.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        brush: Some(Box::new(hostile_sb)),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let normal_view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let mut hostile_work = 0u64;
    let err = rasterize_world_stroke(&hostile_stroke, &normal_view, 1.0, &mut hostile_work, 10_000);
    assert!(err.is_err(), "uncollapsed workload exceeding max_work must still be rejected");
}

#[test]
fn dense_sampled_tip_rake_ancestor_stroke_matches_oracle_within_tolerance() {
    let (canvas, owner, id) = test_ids();
    let presets = photocraft_paint::presets::builtin();
    let mut rake_b = photocraft_paint::presets::find(&presets, "Rake").unwrap().brush.clone();
    rake_b.size = 60.0;
    rake_b.spacing = 0.03;
    rake_b.smoothing.enabled = false;
    let rake_sb = to_stroke_brush(&rake_b, 1.0, false).unwrap();

    // Multi-segment curved/angled polyline (covers straight segments + curved turns).
    let pts: Vec<[f64; 2]> = (0..24)
        .map(|i| {
            let t = i as f64;
            [-120.0 + t * 18.0, (t * 0.45).sin() * 45.0]
        })
        .collect();
    let samples: Vec<StrokeSample> = (0..pts.len()).map(|i| StrokeSample { time_ms: i as f64 * 16.0, pressure: 0.75, ..Default::default() }).collect();
    let rake_stroke = Stroke {
        id,
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width: 60.0,
        color: Srgba { rgba: [0.15, 0.25, 0.65, 1.0] },
        erase: false,
        brush: Some(Box::new(rake_sb)),
        samples: Some(samples),
        layer: 0,
        preserve_alpha: false,
    };

    // Test at small physical screen radii (`r_phys = 6.0 px`, `2.4 px`, `0.9 px` -> all <= 8 px).
    for (label, zoom) in [("rake_6px", 0.20_f64), ("rake_2_4px", 0.08_f64), ("rake_0_9px", 0.03_f64)] {
        let view = make_view(canvas, zoom, 0, [60.0, 0.0]);
        let mut work = 0u64;
        let fast = rasterize_world_stroke(&rake_stroke, &view, 1.0, &mut work, MAX_BRUSH_WORK_SAMPLES).unwrap();
        let oracle = rasterize_reference(&rake_stroke, &view, 1.0);
        assert!(fast.is_some(), "{label}: fast raster should produce tiles");
        assert!(work < MAX_BRUSH_WORK_SAMPLES / 10, "{label}: work {work} should stay well below budget");
        let diff = max_raster_diff(&fast, &oracle);
        assert!(diff <= 1.0 / 255.0, "{label}: fast sampled-tip path diverged from oracle by {diff} (> 1/255)");
        if let (Some(fa), Some(or)) = (&fast, &oracle) {
            let ma = tiles_map(&fast);
            let mb = tiles_map(&oracle);
            for (k, ta) in &ma {
                let pa = ta.to_premul_rgba8_padded(fa.aliased);
                let pb = mb[k].to_premul_rgba8_padded(or.aliased);
                let max_u8 = pa.iter().zip(&pb).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                assert!(max_u8 <= 1, "{label}: u8 diff {max_u8} > 1");
            }
        }
    }

    // Also verify ancestor world-tile rasterization (`LOD 80` and `LOD 79`) + LiveTileBrush parity.
    for lod in [79u8, 80u8] {
        let tile = photocraft_scene::spatial::TileKey::new(lod, 0, 0).unwrap();
        let mut tile_work = 0u64;
        let tile_fast = rasterize_world_stroke_in_tile(&rake_stroke, tile, &mut tile_work, MAX_BRUSH_WORK_SAMPLES, false, None).unwrap();
        assert!(tile_work < MAX_BRUSH_WORK_SAMPLES / 10, "LOD {lod} tile work {tile_work} must stay bounded");
        let mut live = LiveTileBrush::new(&rake_stroke, lod).unwrap();
        live.prepare_tiles(&[tile]).unwrap();
        let live_raster = live.get_prepared_tile(tile).map(|(_, r)| r.clone());
        let diff = max_raster_diff(&tile_fast, &live_raster);
        assert!(diff <= 1.0 / 255.0, "LOD {lod}: LiveTileBrush diverged from tile raster by {diff}");
    }
}

#[test]
fn soft_round_core_zero_updates_min_cov_on_full_tile() {
    use super::rasterize::Accumulator;
    let canvas = CanvasId::new(&"1".repeat(32)).unwrap();
    let author = OwnerId::new(&"2".repeat(32)).unwrap();
    let b = BrushSettings { size: 300.0, hardness: 0.0, opacity: 1.0, flow: 1.0, spacing: 0.05, ..Default::default() };
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let stroke = Stroke {
        id: StrokeId::new(&"3".repeat(32)).unwrap(),
        canvas,
        owner: author,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[32.0, 32.0], [33.0, 32.0]],
        width: 300.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        brush: Some(Box::new(sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let view = Viewport { camera: coordinates::home(canvas), width: 128, height: 128 };
    let xf = BrushTransform::new(&stroke, &sb, &view, 1.0).unwrap();
    let assets = prepare_assets(&sb).unwrap();
    let settings = to_paint_settings(&stroke, &sb).unwrap();
    let mut generator = DabGenerator::new(&settings, 1.0);
    let mut dabs = Vec::new();
    let mut duals = Vec::new();
    let pts = stroke_points_in_brush_space(&stroke, &sb);
    generator.push(&pts, &mut dabs, &mut duals);
    generator.finish(&mut dabs, &mut duals);
    let mut accum = Accumulator::new(&stroke, &sb, assets, xf);
    let mut work = 0u64;
    for d in &dabs {
        accum.accumulate_dab(d, false, &mut work, MAX_BRUSH_WORK_SAMPLES, None).unwrap();
    }
    let tile = accum.tiles.get(&(0, 0)).expect("tile (0,0) must be populated");
    assert!(tile.min_cov > 0.0, "core == 0.0 soft round full-tile dab must advance tile.min_cov, got {}", tile.min_cov);
}

#[test]
fn live_tile_brush_prepare_tiles_skips_untouched_tiles() {
    let canvas = CanvasId::new(&"4".repeat(32)).unwrap();
    let author = OwnerId::new(&"5".repeat(32)).unwrap();
    let b = BrushSettings { size: 40.0, hardness: 1.0, spacing: 0.25, ..Default::default() };
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let stroke = Stroke {
        id: StrokeId::new(&"6".repeat(32)).unwrap(),
        canvas,
        owner: author,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[30.0, 30.0], [40.0, 30.0]],
        width: 40.0,
        color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
        erase: false,
        brush: Some(Box::new(sb)),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let lod = 94u8;
    let near = photocraft_scene::spatial::TileKey::new(lod, 0, 0).unwrap();
    let far1 = photocraft_scene::spatial::TileKey::new(lod, 5, 0).unwrap();
    let far2 = photocraft_scene::spatial::TileKey::new(lod, 0, 5).unwrap();
    let mut live = LiveTileBrush::new(&stroke, lod).unwrap();
    live.prepare_tiles(&[near, far1, far2]).unwrap();
    assert_eq!(live.last_prepared_tile_count(), 1, "only touched tile should be prepared");
    assert_eq!(live.tile_state_count(), 1, "untouched tiles must not allocate LiveTileAccum");

    // Re-preparing with no new dabs does zero work.
    live.prepare_tiles(&[near, far1, far2]).unwrap();
    assert_eq!(live.last_prepared_tile_count(), 0);

    // Extending stroke still only touches `near`, skipping `far1` and `far2`.
    live.sync_points(&[[30.0, 30.0], [40.0, 30.0], [50.0, 30.0]], None).unwrap();
    live.prepare_tiles(&[near, far1, far2]).unwrap();
    assert_eq!(live.last_prepared_tile_count(), 1);
    assert!(live.get_prepared_tile(near).is_some());
    assert!(live.get_prepared_tile(far1).is_none());
}

#[test]
fn ew08_chunked_dab_generator_bit_identical_cancels_and_large_sampled_saturation_cull_exact() {
    use std::sync::atomic::AtomicBool;

    let canvas = CanvasId::new(&"7".repeat(32)).unwrap();
    let author = OwnerId::new(&"8".repeat(32)).unwrap();
    let mut b =
        BrushSettings { size: 48.0, hardness: 0.7, spacing: 0.15, opacity: 0.8, flow: 1.0, tip: TipShape::Sampled(chalk_tip(64, 42)), ..Default::default() };
    b.smoothing.enabled = true;
    b.smoothing.amount = 0.35;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();

    // 1. Chunked DabGenerator::push (chunks of 64) is bit-identical to single-call push, and
    //    pre-set cancel token aborts rasterize_world_stroke_in_tile promptly.
    let pts: Vec<[f64; 2]> = (0..220).map(|i| [f64::from(i) * 1.5, (f64::from(i) * 0.25).sin() * 20.0]).collect();
    let stroke = Stroke {
        id: StrokeId::new(&"9".repeat(32)).unwrap(),
        canvas,
        owner: author,
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width: 48.0,
        color: Srgba { rgba: [0.2, 0.4, 0.85, 0.8] },
        erase: false,
        brush: Some(Box::new(sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let settings = to_paint_settings(&stroke, &sb).unwrap();
    let brush_pts = stroke_points_in_brush_space(&stroke, &sb);
    let mut gen_single = DabGenerator::new(&settings, 1.0);
    let (mut dabs_single, mut duals_single) = (Vec::new(), Vec::new());
    gen_single.push(&brush_pts, &mut dabs_single, &mut duals_single);
    gen_single.finish(&mut dabs_single, &mut duals_single);

    let mut gen_chunked = DabGenerator::new(&settings, 1.0);
    let (mut dabs_chunked, mut duals_chunked) = (Vec::new(), Vec::new());
    for chunk in brush_pts.chunks(64) {
        gen_chunked.push(chunk, &mut dabs_chunked, &mut duals_chunked);
    }
    gen_chunked.finish(&mut dabs_chunked, &mut duals_chunked);
    assert_eq!(dabs_single.len(), dabs_chunked.len(), "chunked push dab count must match");
    for (a, b) in dabs_single.iter().zip(&dabs_chunked) {
        assert_eq!(a.center.x.to_bits(), b.center.x.to_bits());
        assert_eq!(a.center.y.to_bits(), b.center.y.to_bits());
        assert_eq!(a.radius.to_bits(), b.radius.to_bits());
        assert_eq!(a.opacity.to_bits(), b.opacity.to_bits());
        assert_eq!(a.alpha.to_bits(), b.alpha.to_bits());
        assert_eq!(a.angle.to_bits(), b.angle.to_bits());
    }
    assert_eq!(duals_single.len(), duals_chunked.len());

    let tile_key = photocraft_scene::spatial::TileKey::new(94, 0, 0).unwrap();
    let cancel_true = AtomicBool::new(true);
    let mut cancel_work = 0u64;
    let aborted = rasterize_world_stroke_in_tile(&stroke, tile_key, &mut cancel_work, MAX_BRUSH_WORK_SAMPLES, false, Some(&cancel_true)).unwrap();
    assert!(aborted.is_none(), "cancelled stroke rasterization must abort promptly");
    assert_eq!(cancel_work, 0, "pre-cancelled stroke must do zero dab work");

    // 2. Zoomed >32 px saturated sampled-tip dab returns bit-identical pixels with work == 1.
    let mut big_b =
        BrushSettings { size: 44.0, hardness: 1.0, spacing: 0.25, opacity: 0.75, flow: 1.0, tip: TipShape::Sampled(chalk_tip(64, 7)), ..Default::default() };
    big_b.smoothing.enabled = false;
    let big_sb = to_stroke_brush(&big_b, 1.0, false).unwrap();
    let big_stroke = Stroke {
        id: StrokeId::new(&"a".repeat(32)).unwrap(),
        canvas,
        owner: author,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0]],
        width: 44.0,
        color: Srgba { rgba: [0.9, 0.2, 0.1, 0.75] },
        erase: false,
        brush: Some(Box::new(big_sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let big_view = make_view(canvas, 1.0, 0, [32.0, 32.0]);
    let xf = BrushTransform::new(&big_stroke, &big_sb, &big_view, 1.0).unwrap();
    let assets = prepare_assets(&big_sb).unwrap();
    let ctx = StrokeRenderCtx::new(&big_stroke, &big_sb, assets, xf);
    let big_settings = to_paint_settings(&big_stroke, &big_sb).unwrap();
    let mut g = DabGenerator::new(&big_settings, 1.0);
    let (mut dabs, mut duals) = (Vec::new(), Vec::new());
    g.push(&stroke_points_in_brush_space(&big_stroke, &big_sb), &mut dabs, &mut duals);
    g.finish(&mut dabs, &mut duals);
    // Position dab so its >32 px bbox lands strictly inside tile (0, 0) away from pixel (0, 0).
    let mut sat_dab = dabs[0];
    sat_dab.center.x = 32.0 - f64::from(ctx.xf.phys_w) * 0.5 + 32.0;
    sat_dab.center.y = 32.0 - f64::from(ctx.xf.phys_h) * 0.5 + 32.0;
    sat_dab.radius = 22.0;
    let pd = ctx.prepare_dab(&sat_dab, false).expect("prepared sampled dab");
    assert!(pd.use_sampled_affine, "expected sampled affine path");
    assert!(pd.x1 - pd.x0 > 32 && pd.y1 - pd.y0 > 32, "expected >32 px sampled dab, got {}x{}", pd.x1 - pd.x0, pd.y1 - pd.y0);
    let tx = pd.x0 / WORLD_BRUSH_TILE;
    let ty = pd.y0 / WORLD_BRUSH_TILE;
    // Pre-saturate tile (tx, ty) everywhere except pixel (0, 0) so tile.min_cov == 0.0 and
    // the sampled-affine sub-box saturation cull itself is exercised.
    let mut tile = AccumTile::new_dense(ctx.wet, ctx.per_dab_color, ctx.has_dual);
    tile.min_cov = 0.0;
    tile.cov.fill(pd.opacity);
    tile.cov[0] = 0.0;
    let before_cov = tile.cov.clone();
    let w_sat = accumulate_dab_on_tile(&mut tile, &ctx, tx, ty, &pd);
    assert_eq!(w_sat, 1, "saturated >32 px sampled-tip dab must early-out with work == 1, got {w_sat}");
    assert_eq!(tile.cov, before_cov, "early-out must leave pixels bit-identical");
}

#[test]
fn ew23_05_capped_dab_generation_bounds_allocations_and_is_bit_exact_with_and_without_dual() {
    let (canvas, author, _) = test_ids();
    let view = make_view(canvas, 1.0, 0, [64.0, 64.0]);

    // Case A: primary dabs alone exceed MAX_STROKE_DABS (> 40,000 raw dabs).
    // 200 segments oscillating over [10..110], spacing = 0.01 * size(10) = 0.1 -> clamped step 0.25 px -> ~400 dabs/seg = ~80,000 raw dabs.
    let dense_pts: Vec<[f64; 2]> = (0..220).map(|i| [if i % 2 == 0 { 10.0 } else { 110.0 }, 20.0 + (i as f64) * 0.25]).collect();

    // Case B: primary dabs < MAX_STROKE_DABS (~19,000), dual dabs push combined total > MAX_STROKE_DABS (~38,000).
    let dual_pts: Vec<[f64; 2]> = (0..190).map(|i| [if i % 2 == 0 { 10.0 } else { 60.0 }, 20.0 + (i as f64) * 0.25]).collect();

    for (label, enable_dual, pts) in
        [("primary_over_cap_no_dual", false, &dense_pts), ("primary_over_cap_with_dual", true, &dense_pts), ("combined_dual_over_cap", true, &dual_pts)]
    {
        let mut b = BrushSettings { size: 10.0, hardness: 0.8, spacing: 0.025, opacity: 0.5, flow: 0.6, ..Default::default() };
        b.smoothing.enabled = false;
        if enable_dual {
            b.dual_brush.enabled = true;
            b.dual_brush.size = 6.0;
            b.dual_brush.spacing = 0.04;
        }
        let sb = to_stroke_brush(&b, 1.0, false).unwrap();
        let stroke = Stroke {
            id: StrokeId::new(&"b".repeat(32)).unwrap(),
            canvas,
            owner: author,
            revision: 0,
            anchor: RegionKey::default(),
            points: pts.clone(),
            width: f64::from(b.size),
            color: Srgba { rgba: [0.3, 0.6, 0.9, 0.5] },
            erase: false,
            brush: Some(Box::new(sb.clone())),
            samples: None,
            layer: 0,
            preserve_alpha: false,
        };
        let settings = to_paint_settings(&stroke, &sb).unwrap();
        let brush_pts = stroke_points_in_brush_space(&stroke, &sb);

        let mut uncapped_gen = DabGenerator::new(&settings, 1.0);
        let (mut raw_dabs, mut raw_duals) = (Vec::new(), Vec::new());
        uncapped_gen.push(&brush_pts, &mut raw_dabs, &mut raw_duals);
        uncapped_gen.finish(&mut raw_dabs, &mut raw_duals);
        assert!(
            raw_dabs.len() + raw_duals.len() > MAX_STROKE_DABS,
            "{label}: test fixture must exceed MAX_STROKE_DABS (got {} + {})",
            raw_dabs.len(),
            raw_duals.len()
        );

        let mut capped_gen = DabGenerator::new(&settings, 1.0);
        let (capped_dabs, capped_duals) = generate_capped_dabs(&mut capped_gen, &brush_pts, None).expect("not cancelled");
        assert!(capped_dabs.len() <= MAX_STROKE_DABS, "{label}: dabs.len()={} > MAX_STROKE_DABS", capped_dabs.len());
        assert!(capped_duals.len() <= MAX_STROKE_DABS, "{label}: duals.len()={} > MAX_STROKE_DABS", capped_duals.len());
        assert!(
            capped_dabs.len() + capped_duals.len() <= MAX_STROKE_DABS,
            "{label}: combined {} + {} > MAX_STROKE_DABS",
            capped_dabs.len(),
            capped_duals.len()
        );

        let mut work = 0u64;
        let fast = rasterize_world_stroke(&stroke, &view, 1.0, &mut work, MAX_BRUSH_WORK_SAMPLES).unwrap();
        let reference = rasterize_reference(&stroke, &view, 1.0);
        assert_eq!(fast.is_some(), reference.is_some(), "{label}: Some/None presence mismatch");
        if label != "primary_over_cap_with_dual" {
            assert!(fast.is_some(), "{label}: expected non-empty raster");
        }
        assert!(max_raster_diff(&fast, &reference) <= 1e-5, "{label}: fast raster differed from reference");
    }
}

// ---------------------------------------------------------------------------
// SKIP24-01 (PERF-DZ-01) Part 1: Cross-tile StrokeDabCache + Chunk AABB tests
// ---------------------------------------------------------------------------

fn assert_bit_exact_rasters(label: &str, cached: &Option<RasterizedBrushStroke>, uncached: &Option<RasterizedBrushStroke>) {
    assert_eq!(cached.is_some(), uncached.is_some(), "{label}: cached vs uncached Some/None mismatch");
    let (Some(a), Some(b)) = (cached, uncached) else {
        return;
    };
    assert_eq!(a.mode, b.mode, "{label}: mode mismatch");
    assert_eq!(a.behind, b.behind, "{label}: behind mismatch");
    assert_eq!(a.erase, b.erase, "{label}: erase mismatch");
    assert_eq!(a.aliased, b.aliased, "{label}: aliased mismatch");
    assert_eq!((a.phys_w, a.phys_h), (b.phys_w, b.phys_h), "{label}: physical dims mismatch");
    let ma = tiles_map(cached);
    let mb = tiles_map(uncached);
    assert_eq!(ma.keys().collect::<Vec<_>>(), mb.keys().collect::<Vec<_>>(), "{label}: tile keys differ");
    let stride = WORLD_BRUSH_TILE as usize;
    for (k, ta) in &ma {
        let tb = mb[k];
        assert_eq!((ta.width, ta.height), (tb.width, tb.height), "{label}: tile {k:?} dims differ");
        assert_eq!(ta.uniform_pixel.is_some(), tb.uniform_pixel.is_some(), "{label}: tile {k:?} uniform_pixel mismatch");
        if let (Some((pa, ma_v)), Some((pb, mb_v))) = (ta.uniform_pixel, tb.uniform_pixel) {
            for c in 0..4 {
                assert_eq!(pa[c].to_bits(), pb[c].to_bits(), "{label}: tile {k:?} uniform ch {c} bits differ");
            }
            assert_eq!(ma_v.to_bits(), mb_v.to_bits(), "{label}: tile {k:?} uniform mask bits differ");
        } else {
            for ly in 0..ta.height as usize {
                for lx in 0..ta.width as usize {
                    let i = ly * stride + lx;
                    let pa = ta.pixels.get(i).copied().unwrap_or([0.0; 4]);
                    let pb = tb.pixels.get(i).copied().unwrap_or([0.0; 4]);
                    for c in 0..4 {
                        assert_eq!(pa[c].to_bits(), pb[c].to_bits(), "{label}: tile {k:?} px ({lx},{ly}) ch {c} bits differ: {} vs {}", pa[c], pb[c]);
                    }
                    let xa = ta.mask.get(i).copied().unwrap_or(0.0);
                    let xb = tb.mask.get(i).copied().unwrap_or(0.0);
                    assert_eq!(xa.to_bits(), xb.to_bits(), "{label}: tile {k:?} px ({lx},{ly}) mask bits differ: {xa} vs {xb}");
                }
            }
        }
        if a.is_direct_premul() {
            let pa8 = ta.to_premul_rgba8_padded(a.aliased);
            let pb8 = tb.to_premul_rgba8_padded(b.aliased);
            let max_u8 = pa8.iter().zip(&pb8).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
            assert_eq!(max_u8, 0, "{label}: tile {k:?} max_u8 diff = {max_u8} (expected 0-LSB)");
        }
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

fn make_stroke_id_u64(n: u64) -> StrokeId {
    StrokeId::new(&format!("{n:032x}")).unwrap()
}

#[test]
fn skip24_01_dab_cache_0_lsb_parity_hollow_spirals_smoothed_pulled_string_and_all_brushes() {
    use photocraft_scene::spatial::{TILE_PHYSICAL, TileKey};

    let (canvas, owner, _) = test_ids();
    let spiral_pts = make_spiral_points([128.0, 128.0], 420.0, 720.0, 2.5, 360);
    let spiral_samples: Vec<StrokeSample> = (0..spiral_pts.len())
        .map(|i| StrokeSample {
            time_ms: i as f64 * 12.0,
            pressure: 0.4 + 0.6 * ((i as f32 * 0.07).sin() * 0.5 + 0.5),
            tilt_x: 15.0 * (i as f32 * 0.05).cos(),
            tilt_y: 10.0 * (i as f32 * 0.05).sin(),
            rotation: (i as f32 * 3.0) % 360.0,
            wheel: 0.8,
        })
        .collect();

    // Tiles at LOD 94 (1 world local px == 1 physical px):
    // - (0, 0) covers [0..256]^2 -> strictly inside the hollow interior of the r=420..720 spiral!
    // - (2, 0), (3, 0), (-2, 0), (0, 2), (1, 2) -> boundary tiles intersecting the spiral rings.
    // - (12, 12) -> strictly outside the global dabs_aabb!
    // Plus LOD 93 (zoomed out 2x) and LOD 96 (zoomed in 4x) to test cross-LOD cache hits.
    let tiles = [
        TileKey::new(94, 0, 0).unwrap(),
        TileKey::new(94, 2, 0).unwrap(),
        TileKey::new(94, 3, 0).unwrap(),
        TileKey::new(94, -2, 0).unwrap(),
        TileKey::new(94, 0, 2).unwrap(),
        TileKey::new(94, 1, 2).unwrap(),
        TileKey::new(94, 12, 12).unwrap(),
        TileKey::new(93, 1, 0).unwrap(),
        TileKey::new(96, 8, 2).unwrap(),
    ];

    let presets = photocraft_paint::presets::builtin();

    // (a) Giant unsmoothed soft-round outer spiral
    let mut unsmoothed = BrushSettings { size: 36.0, hardness: 0.0, spacing: 0.12, opacity: 0.85, flow: 0.45, seed: 11, ..Default::default() };
    unsmoothed.smoothing.enabled = false;

    // (b1) Giant exponential-smoothed outer spiral
    let mut smoothed_exp = BrushSettings { size: 34.0, hardness: 0.4, spacing: 0.12, opacity: 0.9, flow: 0.55, seed: 22, ..Default::default() };
    smoothed_exp.smoothing.enabled = true;
    smoothed_exp.smoothing.amount = 0.75;
    smoothed_exp.smoothing.pulled_string = false;
    smoothed_exp.smoothing.catch_up_on_end = true;

    // (b2) Giant pulled-string smoothed outer spiral (lags behind raw polyline by up to 85 px!)
    let mut smoothed_string = BrushSettings { size: 32.0, hardness: 0.6, spacing: 0.12, opacity: 0.8, flow: 0.7, seed: 33, ..Default::default() };
    smoothed_string.smoothing.enabled = true;
    smoothed_string.smoothing.amount = 0.85;
    smoothed_string.smoothing.pulled_string = true;
    smoothed_string.smoothing.catch_up_on_end = true;

    // (c1) Scattered both-axes + dual brush with procedural tip
    let mut scatter_dual = BrushSettings { size: 28.0, hardness: 0.5, spacing: 0.2, opacity: 0.85, flow: 0.7, seed: 44, ..Default::default() };
    scatter_dual.smoothing.enabled = false;
    scatter_dual.scattering.enabled = true;
    scatter_dual.scattering.both_axes = true;
    scatter_dual.scattering.count = 3;
    scatter_dual.scattering.scatter.jitter = 1.2;
    scatter_dual.dual_brush.enabled = true;
    scatter_dual.dual_brush.tip = TipShape::Sampled(chalk_tip(64, 7));
    scatter_dual.dual_brush.size = 24.0;
    scatter_dual.dual_brush.spacing = 0.25;
    scatter_dual.dual_brush.scatter = 0.8;
    scatter_dual.dual_brush.count = 2;

    // (c2) Scattered perpendicular-only + shape dynamics + color dynamics + Multiply
    let mut scatter_perp = BrushSettings { size: 26.0, hardness: 0.7, spacing: 0.18, opacity: 0.9, flow: 0.6, seed: 55, ..Default::default() };
    scatter_perp.smoothing.enabled = false;
    scatter_perp.scattering.enabled = true;
    scatter_perp.scattering.both_axes = false;
    scatter_perp.scattering.scatter.jitter = 0.9;
    scatter_perp.shape_dynamics.enabled = true;
    scatter_perp.shape_dynamics.size.jitter = 0.5;
    scatter_perp.shape_dynamics.angle.jitter = 0.8;
    scatter_perp.color_dynamics.enabled = true;
    scatter_perp.color_dynamics.per_tip = true;
    scatter_perp.color_dynamics.hue_jitter = 0.35;
    scatter_perp.mode = BlendMode::Multiply;

    // (d1) Textured watercolor + each_tip texture + wet_edges + noise
    let mut textured =
        BrushSettings { size: 38.0, hardness: 0.25, spacing: 0.15, opacity: 0.85, flow: 0.5, wet_edges: true, noise: true, seed: 66, ..Default::default() };
    textured.smoothing.enabled = false;
    textured.texture.enabled = true;
    textured.texture.each_tip = true;
    textured.texture.pattern = Pattern::Procedural { style: PatternStyle::Paper, size: 128, seed: 9 };

    // (d2) Procedural Bristle / Rake brush
    let mut rake = photocraft_paint::presets::find(&presets, "Rake").unwrap().brush.clone();
    rake.size = 40.0;
    rake.spacing = 0.15;
    rake.smoothing.enabled = false;
    rake.seed = 77;

    // (d3) Custom tiny 2x2 Sampled PNG tip (exercises max_dim edge case `1 + 2/big`)
    let tiny_img = Image::from_u8(2, 2, ChannelLayout::Gray, vec![255, 180, 120, 255]).unwrap();
    let tiny_png = photocraft_codecs::encode(&tiny_img, Format::Png, &EncodeOptions::default()).unwrap();
    let mut custom_sampled_sb = to_stroke_brush(&unsmoothed, 1.0, false).unwrap();
    custom_sampled_sb.tip = photocraft_scene::brush::BrushTip::Sampled { width: 2, height: 2, png_b64: b64_encode(&tiny_png) };
    custom_sampled_sb.hardness = 1.0;

    // (d4) Aliased square pencil
    let mut pencil =
        BrushSettings { size: 14.0, hardness: 1.0, spacing: 0.15, aliased: true, square: true, opacity: 1.0, flow: 1.0, seed: 88, ..Default::default() };
    pencil.smoothing.enabled = false;

    // (d5) Soft eraser
    let mut eraser = BrushSettings { size: 32.0, hardness: 0.3, spacing: 0.15, opacity: 0.75, flow: 0.6, erase: true, seed: 99, ..Default::default() };
    eraser.smoothing.enabled = false;

    let mut cases: Vec<(&str, photocraft_scene::brush::StrokeBrush, bool, bool, bool)> = vec![
        ("unsmoothed_soft_spiral", to_stroke_brush(&unsmoothed, 1.0, false).unwrap(), false, false, false),
        ("smoothed_exp_spiral", to_stroke_brush(&smoothed_exp, 1.0, false).unwrap(), false, false, false),
        ("smoothed_pulled_string_spiral", to_stroke_brush(&smoothed_string, 1.0, false).unwrap(), false, false, false),
        ("scatter_dual_spiral", to_stroke_brush(&scatter_dual, 1.0, false).unwrap(), false, false, false),
        ("scatter_perp_colordyn_spiral", to_stroke_brush(&scatter_perp, 1.0, false).unwrap(), false, false, false),
        ("textured_wet_noise_spiral", to_stroke_brush(&textured, 1.0, false).unwrap(), false, false, false),
        ("bristle_rake_spiral", to_stroke_brush(&rake, 1.0, false).unwrap(), false, false, false),
        ("custom_2x2_sampled_spiral", custom_sampled_sb, false, false, false),
        ("aliased_square_pencil_spiral", to_stroke_brush(&pencil, 1.0, false).unwrap(), false, false, false),
        ("eraser_spiral", to_stroke_brush(&eraser, 1.0, false).unwrap(), true, false, false),
        ("preserve_alpha_spiral", to_stroke_brush(&unsmoothed, 1.0, false).unwrap(), false, true, true),
    ];

    for (idx, (label, sb, is_erase, preserve_alpha, test_composite)) in cases.drain(..).enumerate() {
        let stroke = Stroke {
            id: make_stroke_id_u64(0x100 + idx as u64),
            canvas,
            owner,
            revision: 1,
            anchor: RegionKey::default(),
            points: spiral_pts.clone(),
            width: f64::from(sb.authored_size),
            color: Srgba { rgba: [0.22, 0.58, 0.84, 1.0] },
            erase: is_erase,
            brush: Some(Box::new(sb)),
            samples: Some(spiral_samples.clone()),
            layer: 0,
            preserve_alpha,
        };
        let cache = StrokeDabCache::new();
        let mut saw_nonempty_boundary = false;
        for (t_idx, &tile) in tiles.iter().enumerate() {
            let mut w_cached = 0u64;
            let mut w_uncached = 0u64;
            let r_cached =
                rasterize_world_stroke_in_tile_with_dab_cache(&stroke, tile, &mut w_cached, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&cache)).unwrap();
            let r_uncached = rasterize_world_stroke_in_tile_with_dab_cache(&stroke, tile, &mut w_uncached, MAX_BRUSH_WORK_SAMPLES, false, None, None).unwrap();
            let tag = format!("{label}@tile[{t_idx}](lod={},tx={},ty={})", tile.lod, tile.tx, tile.ty);
            assert_bit_exact_rasters(&tag, &r_cached, &r_uncached);
            assert_eq!(w_cached, w_uncached, "{tag}: work budget mismatch (cached={w_cached}, uncached={w_uncached})");
            if t_idx == 0 {
                // Hollow center tile (0, 0) at LOD 94 must reject cleanly with zero work!
                assert!(r_cached.is_none(), "{tag}: hollow interior tile should be empty");
                assert_eq!(w_cached, 0, "{tag}: hollow interior tile should charge zero work");
            }
            if t_idx == 6 {
                // Far exterior tile (12, 12) must reject via dabs_aabb with zero work!
                assert!(r_cached.is_none(), "{tag}: far exterior tile should be empty");
                assert_eq!(w_cached, 0, "{tag}: far exterior tile should charge zero work");
            }
            if r_cached.is_some() {
                saw_nonempty_boundary = true;
                if test_composite {
                    let side = TILE_PHYSICAL as usize;
                    let mut layer_a = vec![[0.2, 0.3, 0.4, 0.6]; side * side];
                    let mut layer_b = layer_a.clone();
                    composite_brush_onto_layer(r_cached.as_ref().unwrap(), &mut layer_a, TILE_PHYSICAL, preserve_alpha, |_| {});
                    composite_brush_onto_layer(r_uncached.as_ref().unwrap(), &mut layer_b, TILE_PHYSICAL, preserve_alpha, |_| {});
                    assert_eq!(layer_a, layer_b, "{tag}: preserve_alpha composited layer diverged");
                }
            }
        }
        assert!(saw_nonempty_boundary, "{label}: expected at least one boundary tile to rasterize pixels");
        let st = cache.stats();
        assert_eq!(st.entries, 1, "{label}: expected exactly 1 cached stroke");
        assert_eq!(st.inserts, 1, "{label}: expected single insert");
        assert_eq!(st.misses, 1, "{label}: expected single miss on first tile");
        assert_eq!(st.hits, (tiles.len() - 1) as u64, "{label}: expected hits on every subsequent tile");
    }

    // (e) Legacy `brush: None` stroke returns Ok(None) identically and leaves cache untouched.
    let legacy = Stroke {
        id: make_stroke_id_u64(0x999),
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: spiral_pts,
        width: 12.0,
        color: Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let legacy_cache = StrokeDabCache::new();
    let mut wl_c = 0u64;
    let mut wl_u = 0u64;
    let rl_c = rasterize_world_stroke_in_tile_with_dab_cache(&legacy, tiles[1], &mut wl_c, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&legacy_cache)).unwrap();
    let rl_u = rasterize_world_stroke_in_tile_with_dab_cache(&legacy, tiles[1], &mut wl_u, MAX_BRUSH_WORK_SAMPLES, false, None, None).unwrap();
    assert!(rl_c.is_none() && rl_u.is_none());
    assert_eq!((wl_c, wl_u), (0, 0));
    let lst = legacy_cache.stats();
    assert_eq!((lst.entries, lst.hits, lst.misses, lst.inserts), (0, 0, 0, 0));
}

#[test]
fn skip24_01_dab_cache_viewport_seam_and_max_stroke_dabs_cap_bit_exact() {
    let (canvas, owner, _) = test_ids();
    // Over-cap primary + dual stroke (> MAX_STROKE_DABS) across multiple viewports & zooms.
    let pts: Vec<[f64; 2]> = (0..200).map(|i| [if i % 2 == 0 { 10.0 } else { 80.0 }, 20.0 + i as f64 * 0.25]).collect();
    let mut b = BrushSettings { size: 12.0, hardness: 0.6, spacing: 0.025, opacity: 0.6, flow: 0.5, seed: 123, ..Default::default() };
    b.smoothing.enabled = false;
    b.dual_brush.enabled = true;
    b.dual_brush.size = 8.0;
    b.dual_brush.spacing = 0.04;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let stroke = Stroke {
        id: make_stroke_id_u64(0x200),
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: pts,
        width: 12.0,
        color: Srgba { rgba: [0.7, 0.25, 0.4, 1.0] },
        erase: false,
        brush: Some(Box::new(sb)),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };

    let cache = StrokeDabCache::new();
    for (label, zoom, center) in [
        ("zoom_0_05_out", 0.05, [45.0, 45.0]),
        ("zoom_1x_hit", 1.0, [45.0, 45.0]),
        ("zoom_8x_detail", 8.0, [45.0, 45.0]),
        ("zoom_1x_miss_offscreen", 1.0, [2000.0, 2000.0]),
    ] {
        let view = make_view(canvas, zoom, 0, center);
        let mut wc = 0u64;
        let mut wu = 0u64;
        let rc = rasterize_world_stroke_with_dab_cache(&stroke, &view, 1.0, &mut wc, MAX_BRUSH_WORK_SAMPLES, Some(&cache)).unwrap();
        let ru = rasterize_world_stroke_with_dab_cache(&stroke, &view, 1.0, &mut wu, MAX_BRUSH_WORK_SAMPLES, None).unwrap();
        assert_bit_exact_rasters(label, &rc, &ru);
        assert_eq!(wc, wu, "{label}: work mismatch");
    }
    let st = cache.stats();
    assert_eq!(st.entries, 1);
    assert_eq!(st.inserts, 1);
    assert_eq!(st.hits, 3);
}

#[test]
fn skip24_01_dab_cache_behavior_hits_bypass_cancel_lru_eviction_and_clear() {
    use super::dab_cache::{ResolvedStrokeDabs, resolve_stroke_dabs_with_hook, stroke_dab_cache_key};
    use photocraft_scene::spatial::TileKey;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (canvas, owner, _) = test_ids();
    let tile_a = TileKey::new(94, 0, 0).unwrap();
    let tile_b = TileKey::new(94, 1, 0).unwrap();

    // 1. Small stroke (<48 pts and <128 dabs) bypasses cache completely.
    let mut small_b = BrushSettings { size: 20.0, hardness: 1.0, spacing: 0.5, opacity: 1.0, flow: 1.0, seed: 1, ..Default::default() };
    small_b.smoothing.enabled = false;
    let small_sb = to_stroke_brush(&small_b, 1.0, false).unwrap();
    let small_stroke = Stroke {
        id: make_stroke_id_u64(0x301),
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: (0..10).map(|i| [10.0 + i as f64 * 10.0, 20.0]).collect(),
        width: 20.0,
        color: Srgba { rgba: [0.2, 0.3, 0.4, 1.0] },
        erase: false,
        brush: Some(Box::new(small_sb)),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let small_cache = StrokeDabCache::new();
    for tile in [tile_a, tile_b, tile_a] {
        let mut w = 0u64;
        let _ = rasterize_world_stroke_in_tile_with_dab_cache(&small_stroke, tile, &mut w, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&small_cache)).unwrap();
    }
    let sst = small_cache.stats();
    assert_eq!(sst.entries, 0, "small stroke must not enter cache");
    assert_eq!(sst.used_bytes, 0, "small stroke must use 0 cache bytes");
    assert_eq!(sst.inserts, 0);
    assert_eq!(sst.bypassed_small, 3);

    // 2. Heavy stroke qualifies via >= 128 dabs even with only 2 points, and hits on second tile.
    let mut dense_b = BrushSettings { size: 20.0, hardness: 0.8, spacing: 0.05, opacity: 0.9, flow: 0.8, seed: 2, ..Default::default() };
    dense_b.smoothing.enabled = false;
    let dense_sb = to_stroke_brush(&dense_b, 1.0, false).unwrap();
    let two_pt_heavy = Stroke {
        id: make_stroke_id_u64(0x302),
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: vec![[10.0, 40.0], [350.0, 40.0]], // 340 px / (20*0.05=1px) => ~341 dabs >= 128
        width: 20.0,
        color: Srgba { rgba: [0.8, 0.2, 0.1, 1.0] },
        erase: false,
        brush: Some(Box::new(dense_sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let hit_cache = StrokeDabCache::new();
    let mut w1 = 0u64;
    let mut w2 = 0u64;
    let _ = rasterize_world_stroke_in_tile_with_dab_cache(&two_pt_heavy, tile_a, &mut w1, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&hit_cache)).unwrap();
    let _ = rasterize_world_stroke_in_tile_with_dab_cache(&two_pt_heavy, tile_b, &mut w2, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&hit_cache)).unwrap();
    let hst = hit_cache.stats();
    assert_eq!((hst.entries, hst.misses, hst.hits, hst.inserts), (1, 1, 1, 1));
    assert!(hst.used_bytes > 0);

    // Mutating content under the SAME StrokeId misses and caches separately (blake3 signature safety).
    let mut mutated = two_pt_heavy.clone();
    mutated.points[1][0] += 5.0;
    let mut w3 = 0u64;
    let _ = rasterize_world_stroke_in_tile_with_dab_cache(&mutated, tile_a, &mut w3, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&hit_cache)).unwrap();
    let hst2 = hit_cache.stats();
    assert_eq!((hst2.entries, hst2.misses, hst2.hits, hst2.inserts), (2, 2, 1, 2));

    // Local clear drops entries & used_bytes to exact 0.
    hit_cache.clear();
    let hst_cleared = hit_cache.stats();
    assert_eq!((hst_cleared.entries, hst_cleared.used_bytes), (0, 0));

    // 3. Cancel mid-generation (after partial chunks have generated dabs) does NOT insert partial entry!
    let heavy_pts: Vec<[f64; 2]> = (0..260).map(|i| [10.0 + i as f64 * 2.0, 50.0 + (i as f64 * 0.2).sin() * 20.0]).collect();
    let heavy_stroke = Stroke {
        id: make_stroke_id_u64(0x303),
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: heavy_pts,
        width: 20.0,
        color: Srgba { rgba: [0.3, 0.7, 0.2, 1.0] },
        erase: false,
        brush: Some(Box::new(dense_sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let cancel_cache = StrokeDabCache::new();
    let cancel = AtomicBool::new(false);
    let mut chunks_seen = 0usize;
    let mid_cancelled = resolve_stroke_dabs_with_hook(&heavy_stroke, &dense_sb, Some(&cancel_cache), Some(&cancel), |chunk_idx| {
        chunks_seen += 1;
        if chunk_idx == 1 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(mid_cancelled.is_none(), "mid-generation cancel must abort");
    assert_eq!(chunks_seen, 2, "cancel must fire mid-generation after chunk 1");
    let cst = cancel_cache.stats();
    assert_eq!((cst.entries, cst.used_bytes, cst.inserts), (0, 0, 0), "mid-generation cancel must NOT insert partial entry");

    // Pre-cancelled rasterize_world_stroke_in_tile also does zero work and inserts nothing.
    let mut wc = 0u64;
    let pre_cancelled =
        rasterize_world_stroke_in_tile_with_dab_cache(&heavy_stroke, tile_a, &mut wc, MAX_BRUSH_WORK_SAMPLES, false, Some(&cancel), Some(&cancel_cache))
            .unwrap();
    assert!(pre_cancelled.is_none());
    assert_eq!(wc, 0);
    assert_eq!(cancel_cache.stats().entries, 0);

    // Subsequent uncancelled call completes and inserts full dab set cleanly.
    let full_ok = resolve_stroke_dabs_with_hook(&heavy_stroke, &dense_sb, Some(&cancel_cache), None, |_| {});
    let Some(ResolvedStrokeDabs::Cached(full_cached)) = full_ok else {
        panic!("expected cached result on uncancelled heavy stroke");
    };
    assert!(full_cached.dabs.len() >= 400);
    assert_eq!(cancel_cache.stats().entries, 1);

    // 4. LRU eviction strictly respects 256-entry cap AND preserves recently-touched entries.
    let make_50pt_stroke = |id_num: u64| Stroke {
        id: make_stroke_id_u64(id_num),
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: (0..STROKE_DAB_CACHE_MIN_POINTS).map(|i| [i as f64 * 4.0, (id_num % 17) as f64]).collect(),
        width: 20.0,
        color: Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
        erase: false,
        brush: Some(Box::new(dense_sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let entry_cap_cache = StrokeDabCache::new();
    let s0 = make_50pt_stroke(0x1000);
    let _ = resolve_stroke_dabs_with_hook(&s0, &dense_sb, Some(&entry_cap_cache), None, |_| {});
    for i in 1..STROKE_DAB_CACHE_MAX_ENTRIES as u64 {
        let s = make_50pt_stroke(0x1000 + i);
        let _ = resolve_stroke_dabs_with_hook(&s, &dense_sb, Some(&entry_cap_cache), None, |_| {});
    }
    assert_eq!(entry_cap_cache.stats().entries, STROKE_DAB_CACHE_MAX_ENTRIES);
    // Touch s0 so it becomes MRU, making s1 the LRU victim!
    let _ = resolve_stroke_dabs_with_hook(&s0, &dense_sb, Some(&entry_cap_cache), None, |_| {});
    let s_overflow = make_50pt_stroke(0x2000);
    let _ = resolve_stroke_dabs_with_hook(&s_overflow, &dense_sb, Some(&entry_cap_cache), None, |_| {});
    let est = entry_cap_cache.stats();
    assert_eq!(est.entries, STROKE_DAB_CACHE_MAX_ENTRIES, "entry cap 256 must hold strictly");
    assert_eq!(est.evictions, 1);
    // Verify s0 survived (hit) while s1 was evicted (miss).
    let hits_before = entry_cap_cache.stats().hits;
    let _ = resolve_stroke_dabs_with_hook(&s0, &dense_sb, Some(&entry_cap_cache), None, |_| {});
    assert_eq!(entry_cap_cache.stats().hits, hits_before + 1, "recently used s0 must survive LRU eviction");
    let s1 = make_50pt_stroke(0x1001);
    let misses_before = entry_cap_cache.stats().misses;
    let _ = resolve_stroke_dabs_with_hook(&s1, &dense_sb, Some(&entry_cap_cache), None, |_| {});
    assert_eq!(entry_cap_cache.stats().misses, misses_before + 1, "oldest untouched s1 must be evicted");

    // 5. Byte budget cap strictly respects 16 MiB (default) and tight custom byte limits.
    let mut ultra_dense = BrushSettings { size: 10.0, hardness: 1.0, spacing: 0.025, opacity: 1.0, flow: 1.0, seed: 5, ..Default::default() };
    ultra_dense.smoothing.enabled = false;
    let ultra_sb = to_stroke_brush(&ultra_dense, 1.0, false).unwrap();
    // Each stroke produces ~16,000 dabs (~1.4 MiB) -> 16 strokes (~22 MiB) must trigger eviction under 16 MiB!
    let byte_cap_cache = StrokeDabCache::new();
    for i in 0..16u64 {
        let pts: Vec<[f64; 2]> = (0..64).map(|k| [if k % 2 == 0 { 0.0 } else { 128.0 }, (k + i as usize) as f64]).collect();
        let st = Stroke {
            id: make_stroke_id_u64(0x3000 + i),
            canvas,
            owner,
            revision: 1,
            anchor: RegionKey::default(),
            points: pts,
            width: 10.0,
            color: Srgba { rgba: [0.5, 0.5, 0.5, 1.0] },
            erase: false,
            brush: Some(Box::new(ultra_sb.clone())),
            samples: None,
            layer: 0,
            preserve_alpha: false,
        };
        let _ = resolve_stroke_dabs_with_hook(&st, &ultra_sb, Some(&byte_cap_cache), None, |_| {});
        let snap = byte_cap_cache.stats();
        assert!(snap.used_bytes <= STROKE_DAB_CACHE_MAX_BYTES, "used_bytes {} exceeded 16 MiB cap", snap.used_bytes);
        assert!(snap.entries <= STROKE_DAB_CACHE_MAX_ENTRIES);
    }
    assert!(byte_cap_cache.stats().evictions > 0, "expected byte-budget LRU evictions beyond 16 MiB");

    // Oversized single entry (> max_bytes) never violates budget.
    let tiny_budget_cache = StrokeDabCache::with_limits(512, 16);
    let _ = resolve_stroke_dabs_with_hook(&heavy_stroke, &dense_sb, Some(&tiny_budget_cache), None, |_| {});
    assert_eq!(tiny_budget_cache.stats().entries, 0);
    assert_eq!(tiny_budget_cache.stats().used_bytes, 0);

    // 6. Global cache clear_stroke_dab_cache() drops global usage / removes resident entries.
    let global_unique = make_50pt_stroke(0xdead_beef_cafe);
    let gkey = stroke_dab_cache_key(&global_unique, &dense_sb);
    let mut wg = 0u64;
    let _ = rasterize_world_stroke_in_tile(&global_unique, tile_a, &mut wg, MAX_BRUSH_WORK_SAMPLES, false, None).unwrap();
    assert!(stroke_dab_cache_stats().entries >= 1);
    assert!(stroke_dab_cache_stats().used_bytes > 0);
    assert!(global_stroke_dab_cache().get(&gkey).is_some());
    clear_stroke_dab_cache();
    assert!(global_stroke_dab_cache().get(&gkey).is_none(), "clear_stroke_dab_cache() must evict global entries");
}

#[test]
fn skip24_01_rects_intersect_handles_empty_sentinel_and_non_finite_safely() {
    use super::dab_cache::{EMPTY_AABB, rects_intersect};
    let normal = [0.0, 0.0, 10.0, 10.0];
    assert!(!rects_intersect(EMPTY_AABB, normal));
    assert!(!rects_intersect(normal, EMPTY_AABB));
    assert!(rects_intersect(normal, [10.0, 10.0, 20.0, 20.0]));
    assert!(!rects_intersect(normal, [10.01, 0.0, 20.0, 10.0]));
    // Non-finite query/box fails safe (never drops dabs).
    assert!(rects_intersect(normal, [f64::NAN, 0.0, 10.0, 10.0]));
    assert!(rects_intersect(normal, [f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY]));

    // Degenerate / non-invertible BrushTransform::query_brush_rect returns None cleanly (triggers full fallback).
    let (canvas, owner, id) = test_ids();
    let b = BrushSettings { size: 20.0, hardness: 1.0, spacing: 0.1, ..Default::default() };
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let stroke = Stroke {
        id,
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: make_spiral_points([0.0, 0.0], 40.0, 120.0, 1.5, 64),
        width: 20.0,
        color: Srgba { rgba: [0.1, 0.4, 0.7, 1.0] },
        erase: false,
        brush: Some(Box::new(sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let view = make_view(canvas, 1.0, 0, [0.0, 0.0]);
    let base_xf = BrushTransform::new(&stroke, &sb, &view, 1.0).unwrap();
    assert!(base_xf.query_brush_rect().is_some());
    assert!(base_xf.with_test_scale(0, 1.0, 1.0, Double::scalar(0.0)).query_brush_rect().is_none());
    assert!(base_xf.with_test_scale(64, 0.0, 1.0, Double::scalar(0.0)).query_brush_rect().is_none());
    assert!(base_xf.with_test_scale(64, 1.0, f64::INFINITY, Double::scalar(0.0)).query_brush_rect().is_none());
    assert!(base_xf.with_test_scale(64, 1.0, 1.0, Double::scalar(f64::NAN)).query_brush_rect().is_none());
    assert!(base_xf.with_test_scale(64, 1.0, f64::MAX, Double::scalar(0.0)).query_brush_rect().is_none());

    // Deep-zoom (depth 12) bit-exact parity across interior and rim points.
    let cache = StrokeDabCache::new();
    for center in [[0.0, 0.0], [40.0, 0.0], [80.0, 0.0]] {
        let deep_view = make_view(canvas, 1.0, 12, center);
        let mut wc = 0u64;
        let mut wu = 0u64;
        let rc = rasterize_world_stroke_with_dab_cache(&stroke, &deep_view, 1.0, &mut wc, MAX_BRUSH_WORK_SAMPLES, Some(&cache)).unwrap();
        let ru = rasterize_world_stroke_with_dab_cache(&stroke, &deep_view, 1.0, &mut wu, MAX_BRUSH_WORK_SAMPLES, None).unwrap();
        assert_bit_exact_rasters("deep_zoom_d12", &rc, &ru);
        assert_eq!(wc, wu);
    }
    assert_eq!(cache.stats().hits, 2);
}

#[test]
fn perf01_small_stroke_fast_bypass_and_concurrent_inflight_dedup() {
    use super::dab_cache::{ResolvedStrokeDabs, guaranteed_small_stroke, resolve_stroke_dabs_with_hook};
    use photocraft_scene::spatial::TileKey;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    let (canvas, owner, _) = test_ids();
    let tile_a = TileKey::new(94, 0, 0).unwrap();
    let tile_b = TileKey::new(94, 1, 0).unwrap();

    // 1. Short small-arc stroke bypasses hashing & cache mutex completely (0 misses, 0 inserts, 0-LSB identical).
    let mut small_b = BrushSettings { size: 20.0, hardness: 0.7, spacing: 0.25, opacity: 0.9, flow: 0.8, seed: 11, ..Default::default() };
    small_b.pressure_size = true;
    small_b.smoothing.enabled = false;
    let small_sb = to_stroke_brush(&small_b, 1.0, false).unwrap();
    let small_stroke = Stroke {
        id: make_stroke_id_u64(0x901),
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: (0..12).map(|i| [10.0 + i as f64 * 8.0, 20.0 + (i as f64 * 0.4).sin() * 4.0]).collect(),
        width: 20.0,
        color: Srgba { rgba: [0.3, 0.5, 0.7, 1.0] },
        erase: false,
        brush: Some(Box::new(small_sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    assert!(guaranteed_small_stroke(&small_stroke, &small_sb));
    let small_cache = StrokeDabCache::new();
    let mut w_cached = 0u64;
    let mut w_uncached = 0u64;
    let r_cached =
        rasterize_world_stroke_in_tile_with_dab_cache(&small_stroke, tile_a, &mut w_cached, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&small_cache)).unwrap();
    let r_uncached = rasterize_world_stroke_in_tile_with_dab_cache(&small_stroke, tile_a, &mut w_uncached, MAX_BRUSH_WORK_SAMPLES, false, None, None).unwrap();
    assert_bit_exact_rasters("perf01_small_bypass", &r_cached, &r_uncached);
    assert_eq!(w_cached, w_uncached);
    let sst = small_cache.stats();
    assert_eq!((sst.bypassed_small, sst.misses, sst.hits, sst.inserts, sst.entries), (1, 0, 0, 0, 0));

    // 2. 2-point long straight line generating >= 128 dabs is NOT bypassed and still caches + hits.
    let mut dense_b = BrushSettings { size: 20.0, hardness: 0.8, spacing: 0.05, opacity: 0.9, flow: 0.8, seed: 12, ..Default::default() };
    dense_b.smoothing.enabled = false;
    let dense_sb = to_stroke_brush(&dense_b, 1.0, false).unwrap();
    let two_pt_long = Stroke {
        id: make_stroke_id_u64(0x902),
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: vec![[0.0, 20.0], [400.0, 20.0]],
        width: 20.0,
        color: Srgba { rgba: [0.8, 0.2, 0.1, 1.0] },
        erase: false,
        brush: Some(Box::new(dense_sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    assert!(!guaranteed_small_stroke(&two_pt_long, &dense_sb));
    let long_cache = StrokeDabCache::new();
    let mut w1 = 0u64;
    let mut w2 = 0u64;
    let _ = rasterize_world_stroke_in_tile_with_dab_cache(&two_pt_long, tile_a, &mut w1, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&long_cache)).unwrap();
    let _ = rasterize_world_stroke_in_tile_with_dab_cache(&two_pt_long, tile_b, &mut w2, MAX_BRUSH_WORK_SAMPLES, false, None, Some(&long_cache)).unwrap();
    let lst = long_cache.stats();
    assert_eq!((lst.entries, lst.misses, lst.hits, lst.inserts, lst.bypassed_small), (1, 1, 1, 1, 0));

    // 3. 6 concurrent threads resolving the same heavy stroke run DabGenerator exactly ONCE (no thundering herd).
    let heavy_stroke = Arc::new(Stroke {
        id: make_stroke_id_u64(0x903),
        canvas,
        owner,
        revision: 1,
        anchor: RegionKey::default(),
        points: (0..260).map(|i| [10.0 + i as f64 * 2.0, 30.0 + (i as f64 * 0.2).cos() * 15.0]).collect(),
        width: 20.0,
        color: Srgba { rgba: [0.2, 0.6, 0.3, 1.0] },
        erase: false,
        brush: Some(Box::new(dense_sb.clone())),
        samples: None,
        layer: 0,
        preserve_alpha: false,
    });
    let shared_cache = Arc::new(StrokeDabCache::new());
    let start_barrier = Arc::new(Barrier::new(6));
    let generator_runs = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..6 {
        let stroke = Arc::clone(&heavy_stroke);
        let brush = dense_sb.clone();
        let cache = Arc::clone(&shared_cache);
        let barrier = Arc::clone(&start_barrier);
        let runs = Arc::clone(&generator_runs);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut counted = false;
            let resolved = resolve_stroke_dabs_with_hook(&stroke, &brush, Some(&cache), None, |_| {
                if !counted {
                    counted = true;
                    runs.fetch_add(1, Ordering::SeqCst);
                    // Hold leader briefly so all 5 sibling threads collide on `in_flight`.
                    std::thread::sleep(Duration::from_millis(40));
                }
            });
            match resolved {
                Some(ResolvedStrokeDabs::Cached(arc)) => arc,
                _ => panic!("expected Cached result from concurrent dedup"),
            }
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(generator_runs.load(Ordering::SeqCst), 1, "6 concurrent threads must invoke DabGenerator only once");
    for res in &results[1..] {
        assert!(Arc::ptr_eq(&results[0], res), "all 6 threads must share the exact same Arc<CachedStrokeDabs>");
    }
    let cst = shared_cache.stats();
    assert_eq!((cst.entries, cst.misses, cst.hits, cst.inserts), (1, 1, 5, 1));
}
