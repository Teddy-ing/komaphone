#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine;
use photocraft_color::BlendMode;
use photocraft_engine::world_blender::WorldBlenderSession;
use photocraft_engine::world_brush::{LiveTileBrush, to_stroke_brush};
use photocraft_engine::world_flood_fill::{FloodFillOptions, FloodFillOutcome, build_fill_patch, encode_gray8_png, encode_rgba8_png, flood_fill_rgba8};
use photocraft_engine::world_media::{
    WorldRenderer, export_archive, export_tour_gif, export_tour_sequence, export_view_png, inspect_archive_for_upload, read_archive, render_view, rgba8,
};
use photocraft_engine::world_tiles::{
    DecodedPatchAsset, LayerTileKey, ScopeKey, TileBudget, TileComposeParams, WorldSceneIndex, WorldTileManager, compose_world_tile, decode_patch_asset_png,
    flatten_layer_tiles_cpu,
};
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_engine::{EngineError, Session};
use photocraft_paint::{BrushSettings, SmudgeMode, SmudgeSettings, StrokePoint, presets};
use photocraft_scene::LAYER_COUNT;
use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::patch::{PatchAssetRole, PatchKind, RasterPatch};
use photocraft_scene::shared::tours::{ExportSettings, FrozenTour};
use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, OpId, PatchId, SharedStroke, Tour, TourId, TourStop, WorldOp, WorldState};
use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey, select_target_lod};
use photocraft_scene::world_protocol as wire;
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates};
use serde_json::json;

fn flatten_world_layers(world: &WorldState, tile: TileKey, hidden_layers: u8, layer_bufs: &[Option<&[u8]>; LAYER_COUNT]) -> Vec<u8> {
    let mut stack = Vec::new();
    for &l in &world.layer_order {
        if (hidden_layers & (1u8 << l)) != 0 {
            continue;
        }
        let meta = &world.layers[usize::from(l)];
        if meta.opacity <= 0.0 {
            continue;
        }
        if let Some(px) = layer_bufs[usize::from(l)] {
            stack.push((meta.blend_mode, meta.opacity, px));
        }
    }
    flatten_layer_tiles_cpu(tile, &stack, false)
}

fn hex(n: u128) -> String {
    format!("{n:032x}")
}
fn cid(n: u128) -> CanvasId {
    CanvasId::new(&hex(n)).unwrap()
}
fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(10 + n)).unwrap()
}
fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex(100 + n)).unwrap()
}
fn sid(n: u128) -> StrokeId {
    StrokeId::new(&hex(1000 + n)).unwrap()
}
fn pid(n: u128) -> PatchId {
    PatchId::new(&hex(2000 + n)).unwrap()
}

fn append_edit(world: &mut WorldState, writer: u128, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(writer)).unwrap();
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex(50_000 + u128::from(rev))).unwrap(),
                canvas: world.canvas,
                author: owner(writer),
                device: dev(writer),
                sequence: seq,
                authority_epoch: 1,
                action,
            },
        })
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn brush_stroke_on_layer(
    canvas: CanvasId,
    id: u128,
    writer: u128,
    layer: u8,
    color: [f32; 4],
    opacity: f32,
    erase: bool,
    mode: BlendMode,
    pts: Vec<[f64; 2]>,
    width: f32,
) -> Stroke {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = width;
    b.color = color;
    b.opacity = opacity;
    b.erase = erase;
    b.mode = mode;
    b.smoothing.enabled = false;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    Stroke {
        id: sid(id),
        canvas,
        owner: owner(writer),
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width: f64::from(width),
        color: Srgba { rgba: color },
        erase,
        preserve_alpha: false,
        brush: Some(Box::new(sb)),
        samples: None,
        layer,
    }
}

fn px_rgba(buf: &[u8], stride_w: usize, x: usize, y: usize) -> [u8; 4] {
    let off = (y * stride_w + x) * 4;
    [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
}

fn tile_px(buf: &[u8], logical_x: usize, logical_y: usize) -> [u8; 4] {
    px_rgba(buf, TILE_PHYSICAL as usize, logical_x + TILE_APRON as usize, logical_y + TILE_APRON as usize)
}

#[test]
fn eight_layer_compositing_order_opacity_and_eraser_isolation() {
    let canvas = cid(1);
    let mut world = WorldState::new(canvas, owner(0), "Eight Layers".into()).unwrap();

    // Layer 0: solid red horizontal bar through (60, 60).
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 1, 0, 0, [1.0, 0.0, 0.0, 1.0], 1.0, false, BlendMode::Normal, vec![[20.0, 60.0], [100.0, 60.0]], 28.0),
        },
    );
    // Layer 1: solid blue vertical bar through (60, 60).
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 2, 0, 1, [0.0, 0.0, 1.0, 1.0], 1.0, false, BlendMode::Normal, vec![[60.0, 20.0], [60.0, 100.0]], 28.0),
        },
    );
    // Layer 2: solid green dot at (60, 60).
    append_edit(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke_on_layer(canvas, 3, 0, 2, [0.0, 1.0, 0.0, 1.0], 1.0, false, BlendMode::Normal, vec![[60.0, 60.0]], 24.0) },
    );

    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();

    let check_center = |w: &WorldState, expected: [u8; 4], tol: u8, label: &str| {
        let index = WorldSceneIndex::new(w).unwrap();
        let tiled = compose_world_tile(
            &TileComposeParams {
                index: &index,
                tile,
                scope_gen: 1,
                validated_seq: w.revision,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                hidden_layers: 0,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |_| Ok(None),
        )
        .unwrap();
        let exported = rgba8(&render_view(w, &view, 0, &mut |_| Err(EngineError::Other("no media".into()))).unwrap()).unwrap();
        let tp = tile_px(&tiled.rgba8, 60, 60);
        let ep = px_rgba(&exported, 256, 128 + 60, 128 + 60);
        for c in 0..4 {
            assert!(tp[c].abs_diff(expected[c]) <= tol, "{label}: tile ch {c} got {tp:?}, want {expected:?}");
            assert!(ep[c].abs_diff(expected[c]) <= tol, "{label}: export ch {c} got {ep:?}, want {expected:?}");
            assert!(tp[c].abs_diff(ep[c]) <= 1, "{label}: tile vs export ch {c} mismatch: {tp:?} vs {ep:?}");
        }
    };

    // Default stack [0,1,2,...]: green (L2) on top.
    check_center(&world, [0, 255, 0, 255], 2, "default stack L2 top");

    // Set L2 opacity to 0.0 -> skipped, revealing L1 (blue).
    let lr = world.layers_revision;
    append_edit(
        &mut world,
        0,
        Edit::UpdateLayer {
            layer: 2,
            name: "Layer 3".into(),
            opacity: 0.0,
            locked: false,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: lr,
        },
    );
    check_center(&world, [0, 0, 255, 255], 2, "L2 zero opacity reveals L1 blue");

    // Set L1 opacity to 0.5 -> blends 50% blue over L0 red => (128, 0, 128, 255).
    let lr = world.layers_revision;
    append_edit(
        &mut world,
        0,
        Edit::UpdateLayer {
            layer: 1,
            name: "Layer 2".into(),
            opacity: 0.5,
            locked: false,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: lr,
        },
    );
    check_center(&world, [128, 0, 128, 255], 3, "L1 50% opacity over L0 red");

    // Restore L1 to 1.0, then reorder layers so L0 is above L1: [1, 0, 2, 3, 4, 5, 6, 7] -> red on top!
    let lr = world.layers_revision;
    append_edit(
        &mut world,
        0,
        Edit::UpdateLayer {
            layer: 1,
            name: "Layer 2".into(),
            opacity: 1.0,
            locked: false,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: lr,
        },
    );
    let lr = world.layers_revision;
    append_edit(&mut world, 0, Edit::ReorderLayers { order: [1, 0, 2, 3, 4, 5, 6, 7], expected_revision: lr });
    check_center(&world, [255, 0, 0, 255], 2, "reordered L0 above L1 shows red");

    // Restore default order [0,1,2,...], then erase on Layer 1 at (60, 60):
    // Layer 1's blue MUST be erased while Layer 0's red underneath remains 100% intact!
    let lr = world.layers_revision;
    append_edit(&mut world, 0, Edit::ReorderLayers { order: [0, 1, 2, 3, 4, 5, 6, 7], expected_revision: lr });
    append_edit(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke_on_layer(canvas, 4, 0, 1, [0.0; 4], 1.0, true, BlendMode::Normal, vec![[60.0, 60.0]], 20.0) },
    );
    check_center(&world, [255, 0, 0, 255], 2, "eraser on L1 isolates L0 red underneath");
}

#[test]
fn personal_hidden_layers_affect_local_tiles_but_never_exports_tours_or_thumbnails() {
    let canvas = cid(2);
    let mut world = WorldState::new(canvas, owner(0), "Canonical Exports".into()).unwrap();
    // Layer 0: red; Layer 1: blue on top at (0, 0) (center of home view).
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 1, 0, 0, [1.0, 0.0, 0.0, 1.0], 1.0, false, BlendMode::Normal, vec![[-30.0, 0.0], [30.0, 0.0]], 40.0),
        },
    );
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 2, 0, 1, [0.0, 0.0, 1.0, 1.0], 1.0, false, BlendMode::Normal, vec![[-30.0, 0.0], [30.0, 0.0]], 40.0),
        },
    );

    let tour = Tour {
        id: TourId::new(&hex(900)).unwrap(),
        canvas,
        name: "Check".into(),
        revision: 0,
        stops: vec![TourStop { camera: coordinates::home(canvas), travel_ms: 0, pause_ms: 500, target: None }],
    };
    append_edit(&mut world, 0, Edit::PutTour { tour: tour.clone(), expected_revision: 0 });

    let view = Viewport { camera: coordinates::home(canvas), width: 128, height: 128 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();

    // WorldTileManager with personal `hidden_layers = 1 << 1` hides Layer 1 locally (shows red!) with ZERO re-bakes!
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://hide.invalid", owner(0).as_str(), dev(0).as_str(), canvas, None), Arc::new(WorldSceneIndex::new(&world).unwrap()));
    let k0 = LayerTileKey::new(tile, 0);
    let k1 = LayerTileKey::new(tile, 1);
    let c0 = mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap();
    let c1 = mgr.render_static_layer_tile_blocking(k1, 0, &mut |_| Ok(None)).unwrap();
    assert_eq!(mgr.stats().static_tiles_baked_total, 2);

    mgr.set_hidden_layers(1 << 1);
    assert!(mgr.get_valid_layer_tile(k0).is_some() && mgr.get_valid_layer_tile(k1).is_some(), "changing hidden_layers must NOT invalidate cached layer tiles");
    assert_eq!(mgr.stats().static_tiles_baked_total, 2, "hiding a layer must trigger ZERO bakes");
    let mut slices: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
    slices[0] = c0.rgba8.as_deref().map(Vec::as_slice);
    slices[1] = c1.rgba8.as_deref().map(Vec::as_slice);
    let hidden_flat = flatten_world_layers(&world, tile, mgr.hidden_layers(), &slices);
    let p_hidden = tile_px(&hidden_flat, 4, 4);
    assert!(p_hidden[0] > 240 && p_hidden[2] < 15, "personal hidden_layers must hide L1 locally, got {p_hidden:?}");

    // Unhiding preserves all cached layer tiles with ZERO re-bakes and immediately restores L1 blue!
    mgr.set_hidden_layers(0);
    assert!(mgr.get_valid_layer_tile(k0).is_some() && mgr.get_valid_layer_tile(k1).is_some(), "unhiding must preserve cached layer tiles");
    assert_eq!(mgr.stats().static_tiles_baked_total, 2, "unhiding a layer must trigger ZERO bakes");
    let visible_flat = flatten_world_layers(&world, tile, mgr.hidden_layers(), &slices);
    let p_vis = tile_px(&visible_flat, 4, 4);
    assert!(p_vis[2] > 240 && p_vis[0] < 15, "unhiding L1 must restore blue, got {p_vis:?}");

    // Canonical PNG export, Tour PNG sequence, and Tour GIF ALWAYS show blue (ignoring personal hide flags)!
    let tmp = tempfile::tempdir().unwrap();
    let png_path = tmp.path().join("view.png");
    let mut no_media = |_: &MediaFrame| Err(EngineError::Other("no media".into()));
    export_view_png(&world, &view, 0, &png_path, &mut no_media).unwrap();
    let img = image::open(&png_path).unwrap().into_rgba8();
    assert_eq!(img.get_pixel(64, 64).0, [0, 0, 255, 255]);

    let frozen = FrozenTour::new(&world, tour.id, ExportSettings { width: 64, height: 64, fps: 4 }).unwrap();
    let seq_dir = tmp.path().join("tour-seq");
    let frames = export_tour_sequence(&frozen, &seq_dir, &mut no_media, |_, _| true).unwrap();
    let frame0 = image::open(&frames[0]).unwrap().into_rgba8();
    assert_eq!(frame0.get_pixel(32, 32).0, [0, 0, 255, 255]);

    let gif_path = tmp.path().join("tour.gif");
    export_tour_gif(&frozen, &gif_path, true, &mut no_media, |_, _| true).unwrap();
    let gif_img = image::open(&gif_path).unwrap().into_rgba8();
    let gpx = gif_img.get_pixel(32, 32).0;
    assert!(gpx[2] > 230 && gpx[0] < 25, "tour GIF must render canonical L1 blue: {gpx:?}");

    // Thumbnail also renders canonical L1 blue (never hidden)!
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let rendered = rgba8(&renderer.render(&view, 0, &mut no_media).unwrap()).unwrap();
    assert_eq!(px_rgba(&rendered, 128, 64, 64), [0, 0, 255, 255]);
}

#[test]
fn per_layer_live_draw_and_blend_under_higher_layers_matches_single_pass() {
    let canvas = cid(3);
    let mut world = WorldState::new(canvas, owner(0), "Per-Layer Live Under Top".into()).unwrap();
    // Layer 0 (below active L1): opaque red bar.
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 1, 0, 0, [0.95, 0.1, 0.1, 1.0], 1.0, false, BlendMode::Normal, vec![[20.0, 60.0], [140.0, 60.0]], 36.0),
        },
    );
    // Layer 1 (active layer): yellow bar.
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 2, 0, 1, [0.95, 0.9, 0.1, 1.0], 1.0, false, BlendMode::Normal, vec![[30.0, 45.0], [130.0, 75.0]], 26.0),
        },
    );
    // Layer 2 (above active L1): blue bar at 50% layer opacity!
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 3, 0, 2, [0.1, 0.2, 0.95, 1.0], 1.0, false, BlendMode::Normal, vec![[70.0, 20.0], [70.0, 120.0]], 30.0),
        },
    );
    let lr = world.layers_revision;
    append_edit(
        &mut world,
        0,
        Edit::UpdateLayer {
            layer: 2,
            name: "Top".into(),
            opacity: 0.5,
            locked: false,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: lr,
        },
    );

    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();
    let index = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://blend-layer.invalid", owner(0).as_str(), dev(0).as_str(), canvas, None), Arc::clone(&index));
    let l0 = mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, 0), 0, &mut |_| Ok(None)).unwrap();
    let _l1 = mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, 1), 0, &mut |_| Ok(None)).unwrap();
    let l2 = mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, 2), 0, &mut |_| Ok(None)).unwrap();
    let bakes_before_live = mgr.stats().static_tiles_baked_total;

    // Test live strokes (Normal, Multiply, Erase) on Layer 1 underneath Layer 2!
    for (idx_id, erase, mode) in [(90u128, false, BlendMode::Normal), (91, false, BlendMode::Multiply), (92, true, BlendMode::Normal)] {
        let live = brush_stroke_on_layer(canvas, idx_id, 0, 1, [0.1, 0.85, 0.2, 1.0], 0.8, erase, mode, vec![[40.0, 60.0], [110.0, 60.0]], 24.0);
        let preview = SharedStroke { stroke: live.clone(), device: dev(0), provenance: None, visible: true, created_revision: 99, changed_revision: 99 };
        let mut lb = LiveTileBrush::new(&live, lod).unwrap();
        lb.prepare_tiles(&[tile]).unwrap();
        let (_, raster) = lb.get_prepared_tile(tile).unwrap();

        let direct = compose_world_tile(
            &TileComposeParams {
                index: &index,
                tile,
                scope_gen: 1,
                validated_seq: world.revision,
                elapsed_ms: 0,
                previews: std::slice::from_ref(&preview),
                live_brush: Some((live.id, raster)),
                live_blend: None,
                hidden_layers: 0,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |_| Ok(None),
        )
        .unwrap();
        let live_l1 = mgr
            .render_live_layer_tiles_nonblocking(1, &[(tile, 0, false, Some((live.id, raster)))], live.id, 0, std::slice::from_ref(&preview), &mut |_| Ok(None))
            .unwrap();
        let mut slices: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
        slices[0] = l0.rgba8.as_deref().map(Vec::as_slice);
        slices[1] = live_l1[0].1.rgba8.as_deref();
        slices[2] = l2.rgba8.as_deref().map(Vec::as_slice);
        let flat = flatten_world_layers(&world, tile, 0, &slices);
        let max_d = direct.rgba8.iter().zip(&flat).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(max_d <= 2, "per-layer live draw mismatch for id={idx_id}: max_diff={max_d}");

        // Hiding Layer 2 at composite time requires ZERO re-bakes and matches hidden_layers oracle!
        let direct_h = compose_world_tile(
            &TileComposeParams {
                index: &index,
                tile,
                scope_gen: 1,
                validated_seq: world.revision,
                elapsed_ms: 0,
                previews: std::slice::from_ref(&preview),
                live_brush: Some((live.id, raster)),
                live_blend: None,
                hidden_layers: 1 << 2,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |_| Ok(None),
        )
        .unwrap();
        let flat_h = flatten_world_layers(&world, tile, 1 << 2, &slices);
        let max_dh = direct_h.rgba8.iter().zip(&flat_h).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(max_dh <= 2, "per-layer hidden top mismatch for id={idx_id}: max_diff={max_dh}");
    }

    // Live blend preview on Layer 1 underneath Layer 2 via WorldTileManager::render_live_blend_layer_tiles!
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let cap = renderer.render_capture_premul(&view, 0, 1u8 << 1, false, false, &mut |_| Err(EngineError::Other("no media".into()))).unwrap();
    let mut blend_brush = BrushSettings { size: 20.0, hardness: 0.5, spacing: 0.2, opacity: 0.9, flow: 1.0, ..Default::default() };
    blend_brush.smoothing.enabled = false;
    let mut blender = WorldBlenderSession::new(
        1,
        view.clone(),
        [0, 0],
        256,
        256,
        cap,
        &blend_brush,
        SmudgeSettings { mode: SmudgeMode::Dulling, smudge_length: 0.7, smudge_radius: 0.5, color_rate: 0.0, blur_strength: None, sample_all_layers: false },
        [0.0; 4],
    )
    .unwrap();
    let drag: Vec<StrokePoint> = (0..10).map(|i| StrokePoint::new(180.0 + i as f64 * 3.0, 188.0, 1.0)).collect();
    blender.push_screen_points(&drag);
    let live_blend = blender.live_preview();
    let mgr_blend = mgr.render_live_blend_layer_tiles(&[tile], 0, &[], live_blend, &mut |_| Ok(None)).unwrap();
    let direct_blend = compose_world_tile(
        &TileComposeParams {
            index: &index,
            tile,
            scope_gen: mgr.scope_gen(),
            validated_seq: mgr.layer_edit_seq(1),
            elapsed_ms: 0,
            previews: &[],
            live_brush: None,
            live_blend: Some(live_blend),
            hidden_layers: 0,
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: None,
        },
        &mut |_| Ok(None),
    )
    .unwrap();
    let mut slices_blend: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
    slices_blend[0] = l0.rgba8.as_deref().map(Vec::as_slice);
    slices_blend[1] = mgr_blend[0].1.rgba8.as_deref();
    slices_blend[2] = l2.rgba8.as_deref().map(Vec::as_slice);
    let flat_blend = flatten_world_layers(&world, tile, 0, &slices_blend);
    let max_db = flat_blend.iter().zip(&direct_blend.rgba8).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
    assert!(max_db <= 2, "render_live_blend_layer_tiles under Layer 2 diverged by {max_db}/255");
    assert_eq!(mgr.stats().static_tiles_baked_total, bakes_before_live, "live draw/blend must not re-bake static layers");
}

#[test]
fn sparse_per_layer_micro_summaries_isolate_subpixel_eraser_across_layers() {
    let canvas = cid(33);
    let mut world = WorldState::new(canvas, owner(0), "Sparse Summaries".into()).unwrap();
    // Depth-1 tiny red marks on Layer 0 and blue marks on Layer 2 at world (32, 32) -> depth-1 (3200, 3200).
    for k in 0..8u128 {
        let x = 3200.0 + k as f64 * 5.0;
        let mut s0 =
            brush_stroke_on_layer(canvas, 10 + k, 0, 0, [1.0, 0.0, 0.0, 1.0], 1.0, false, BlendMode::Normal, vec![[x, 3200.0], [x + 4.0, 3200.0]], 4.0);
        s0.anchor.depth = 1;
        s0.brush = None;
        append_edit(&mut world, 0, Edit::AddStroke { stroke: s0 });

        let mut s2 =
            brush_stroke_on_layer(canvas, 30 + k, 0, 2, [0.0, 0.0, 1.0, 1.0], 1.0, false, BlendMode::Normal, vec![[x, 3200.0], [x + 4.0, 3200.0]], 4.0);
        s2.anchor.depth = 1;
        s2.brush = None;
        append_edit(&mut world, 0, Edit::AddStroke { stroke: s2 });
    }
    // Coarse depth-0 eraser on Layer 2 at (32, 32): MUST erase Layer 2's blue summary while keeping Layer 0's red summary intact!
    let mut erase_l2 = brush_stroke_on_layer(canvas, 99, 0, 2, [0.0, 0.0, 0.0, 1.0], 1.0, true, BlendMode::Normal, vec![[32.0, 32.0]], 48.0);
    erase_l2.brush = None;
    append_edit(&mut world, 0, Edit::AddStroke { stroke: erase_l2 });

    let index = WorldSceneIndex::new(&world).unwrap();
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();
    let q = index.query_tile(tile);
    assert!(q.summaries.iter().any(|(_, e)| e.layer == 0), "Layer 0 summary must exist");
    assert!(q.summaries.iter().any(|(_, e)| e.layer == 2), "Layer 2 summary must exist");
    assert!(q.summaries.iter().all(|(_, e)| e.layer == 0 || e.layer == 2), "unpopulated layers must NOT emit summary epochs");

    let res = compose_world_tile(
        &TileComposeParams {
            index: &index,
            tile,
            scope_gen: 1,
            validated_seq: world.revision,
            elapsed_ms: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            hidden_layers: 0,
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: None,
        },
        &mut |_| Ok(None),
    )
    .unwrap();
    let mut saw_red_survived = false;
    for py in 30..=38 {
        for px in 30..=38 {
            let p = tile_px(&res.rgba8, px, py);
            if p[0] > p[2].saturating_add(5) {
                saw_red_survived = true;
            }
        }
    }
    assert!(saw_red_survived, "Layer 0 sub-pixel red marks must survive Layer 2 coarse eraser");
}

#[test]
fn blend_and_fill_patches_match_bit_identically_across_4way_tile_seams_and_export() {
    let canvas = cid(4);
    let mut world = WorldState::new(canvas, owner(0), "Patch Seams".into()).unwrap();
    // Base red stroke on L0 crossing (0, 0).
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 1, 0, 0, [0.9, 0.1, 0.1, 1.0], 1.0, false, BlendMode::Normal, vec![[-40.0, 0.0], [40.0, 0.0]], 36.0),
        },
    );

    // Create a 32x32 Blend patch spanning [-20..20, -20..20] across all 4 tiles (-1,-1), (0,-1), (-1,0), (0,0)!
    let pw = 32u32;
    let ph = 32u32;
    let mut premul_rgba = Vec::with_capacity((pw * ph * 4) as usize);
    let mut blend_mask = Vec::with_capacity((pw * ph) as usize);
    for y in 0..ph {
        for x in 0..pw {
            let fx = (x as f32 + 0.5) / pw as f32;
            let fy = (y as f32 + 0.5) / ph as f32;
            let a = (0.3 + 0.7 * fx).clamp(0.0, 1.0);
            let r = (0.2 * a * 255.0).round() as u8;
            let g = (0.8 * fy * a * 255.0).round() as u8;
            let b = (0.9 * a * 255.0).round() as u8;
            let a_u8 = (a * 255.0).round() as u8;
            premul_rgba.extend_from_slice(&[r.min(a_u8), g.min(a_u8), b.min(a_u8), a_u8]);
            blend_mask.push(((fx * 0.5 + fy * 0.5) * 255.0).round() as u8);
        }
    }
    let (rgba_png, rgba_hash) = encode_rgba8_png(&premul_rgba, pw, ph).unwrap();
    let (bmask_png, bmask_hash) = encode_gray8_png(&blend_mask, pw, ph).unwrap();
    let blend_patch = RasterPatch {
        id: pid(1),
        canvas,
        owner: owner(0),
        layer: 0,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [-20.0, -20.0],
        width: 40.0,
        height: 40.0,
        pixel_w: pw,
        pixel_h: ph,
        kind: PatchKind::Blend { asset: rgba_hash, byte_len: rgba_png.len() as u64, mask_asset: bmask_hash, mask_byte_len: bmask_png.len() as u64 },
    };
    append_edit(&mut world, 0, Edit::AddPatch { patch: Box::new(blend_patch.clone()) });

    // Create a 32x32 Fill patch on Layer 1 crossing [-16..16, -16..16]!
    let mut fill_mask = Vec::with_capacity((pw * ph) as usize);
    for y in 0..ph {
        for x in 0..pw {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let cov = (1.0 - ((dx * dx + dy * dy).sqrt() / 16.0)).clamp(0.0, 1.0);
            fill_mask.push((cov * 255.0).round() as u8);
        }
    }
    let (fmask_png, fmask_hash) = encode_gray8_png(&fill_mask, pw, ph).unwrap();
    let fill_patch = RasterPatch {
        id: pid(2),
        canvas,
        owner: owner(0),
        layer: 1,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [-16.0, -16.0],
        width: 32.0,
        height: 32.0,
        pixel_w: pw,
        pixel_h: ph,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.1, 0.2, 0.95, 0.75] }, mask_asset: fmask_hash, mask_byte_len: fmask_png.len() as u64 },
    };
    append_edit(&mut world, 0, Edit::AddPatch { patch: Box::new(fill_patch.clone()) });

    let decoded_rgba = decode_patch_asset_png(&rgba_png, pw, ph, PatchAssetRole::Rgba8).unwrap();
    let decoded_bmask = decode_patch_asset_png(&bmask_png, pw, ph, PatchAssetRole::Gray8).unwrap();
    let decoded_fmask = decode_patch_asset_png(&fmask_png, pw, ph, PatchAssetRole::Gray8).unwrap();
    let index = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();

    let resolve_patch = |hash: AssetHash, role: PatchAssetRole| -> photocraft_engine::Result<Option<DecodedPatchAsset>> {
        if hash == rgba_hash && role == PatchAssetRole::Rgba8 {
            Ok(Some(decoded_rgba.clone()))
        } else if hash == bmask_hash && role == PatchAssetRole::Gray8 {
            Ok(Some(decoded_bmask.clone()))
        } else if hash == fmask_hash && role == PatchAssetRole::Gray8 {
            Ok(Some(decoded_fmask.clone()))
        } else {
            Ok(None)
        }
    };

    let compose = |tx: i128, ty: i128| {
        let t = TileKey::new(lod, tx, ty).unwrap();
        let res = compose_world_tile(
            &TileComposeParams {
                index: &index,
                tile: t,
                scope_gen: 1,
                validated_seq: world.revision,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                hidden_layers: 0,
                patch_assets: Some(&resolve_patch),
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |_| Ok(None),
        )
        .unwrap();
        assert!(res.pending_assets.is_empty());
        res.rgba8
    };
    let tl = compose(-1, -1);
    let tr = compose(0, -1);
    let bl = compose(-1, 0);
    let br = compose(0, 0);

    let side = TILE_PHYSICAL as usize;
    let apron = (2 * TILE_APRON) as usize;
    let log = TILE_LOGICAL as usize;
    for y in 0..side {
        for k in 0..apron {
            assert_eq!(px_rgba(&bl, side, log + k, y), px_rgba(&br, side, k, y), "V seam mismatch row={y} k={k}");
            assert_eq!(px_rgba(&tl, side, log + k, y), px_rgba(&tr, side, k, y), "Top V seam mismatch row={y} k={k}");
        }
    }
    for x in 0..side {
        for k in 0..apron {
            assert_eq!(px_rgba(&tr, side, x, log + k), px_rgba(&br, side, x, k), "H seam mismatch col={x} k={k}");
            assert_eq!(px_rgba(&tl, side, x, log + k), px_rgba(&bl, side, x, k), "Left H seam mismatch col={x} k={k}");
        }
    }
    for ky in 0..apron {
        for kx in 0..apron {
            let c = px_rgba(&tl, side, log + kx, log + ky);
            assert_eq!(c, px_rgba(&tr, side, kx, log + ky));
            assert_eq!(c, px_rgba(&bl, side, log + kx, ky));
            assert_eq!(c, px_rgba(&br, side, kx, ky));
        }
    }

    // Export parity with WorldRenderer!
    let raw_map: BTreeMap<AssetHash, Vec<u8>> =
        BTreeMap::from([(rgba_hash, rgba_png.clone()), (bmask_hash, bmask_png.clone()), (fmask_hash, fmask_png.clone())]);
    let exported = rgba8(&render_view(&world, &view, 0, &mut |f| Ok(raw_map.get(&f.hash).unwrap().clone())).unwrap()).unwrap();
    for y in 0..24 {
        for x in 0..24 {
            let tp = tile_px(&br, x, y);
            let ep = px_rgba(&exported, 256, 128 + x, 128 + y);
            for c in 0..4 {
                assert!(tp[c].abs_diff(ep[c]) <= 1, "patch tile vs export mismatch at ({x},{y}) ch {c}: {tp:?} vs {ep:?}");
            }
        }
    }

    verify_missing_patch_assets_and_register_flow(canvas, &world, &index, &view, lod, &raw_map, &br);
}

fn verify_missing_patch_assets_and_register_flow(
    canvas: CanvasId,
    world: &WorldState,
    index: &Arc<WorldSceneIndex>,
    view: &Viewport,
    lod: u8,
    raw_map: &BTreeMap<AssetHash, Vec<u8>>,
    br: &[u8],
) {
    // WorldTileManager missing_patch_assets_in_rect & register_patch_png flow!
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://patch.invalid", owner(0).as_str(), dev(0).as_str(), canvas, None), Arc::clone(index));
    let rect = photocraft_scene::spatial::viewport_world_rect(view).unwrap();
    let missing = mgr.missing_patch_assets_in_rect(rect);
    assert_eq!(missing.len(), 3, "should report all 3 missing patch blobs");
    let br_tile = TileKey::new(lod, 0, 0).unwrap();
    let k0 = LayerTileKey::new(br_tile, 0);
    let k1 = LayerTileKey::new(br_tile, 1);
    let br_pending_l0 = mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap();
    let br_pending_l1 = mgr.render_static_layer_tile_blocking(k1, 0, &mut |_| Ok(None)).unwrap();
    assert!(br_pending_l0.pending_assets > 0);
    assert!(br_pending_l1.pending_assets > 0);
    for (h, _, w, h_px, role) in missing {
        mgr.register_patch_png(h, w, h_px, role, &raw_map[&h]).unwrap();
    }
    assert!(mgr.missing_patch_assets_in_rect(rect).is_empty());
    assert!(mgr.get_valid_layer_tile(k0).is_none(), "registering patch PNG must evict pending layer 0 tile");
    assert!(mgr.get_valid_layer_tile(k1).is_none(), "registering patch PNG must evict pending layer 1 tile");
    let br_done_l0 = mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap();
    let br_done_l1 = mgr.render_static_layer_tile_blocking(k1, 0, &mut |_| Ok(None)).unwrap();
    assert_eq!(br_done_l0.pending_assets, 0);
    assert_eq!(br_done_l1.pending_assets, 0);
    let mut slices: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
    slices[0] = br_done_l0.rgba8.as_deref().map(Vec::as_slice);
    slices[1] = br_done_l1.rgba8.as_deref().map(Vec::as_slice);
    let br_flat = flatten_world_layers(world, br_tile, 0, &slices);
    let max_d = br_flat.iter().zip(br).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
    assert!(max_d <= 2, "per-layer flattened patch tile diverged from oracle by {max_d}/255");
}

#[test]
fn flood_fill_closed_unclosed_expand_and_anti_alias() {
    let w = 64u32;
    let h = 64u32;
    let mut buf = vec![255u8; (w * h * 4) as usize];
    // Draw a closed black box border from x=16..=48, y=16..=48.
    for y in 16..=48 {
        for x in 16..=48 {
            if x == 16 || x == 48 || y == 16 || y == 48 {
                let off = ((y * w + x) * 4) as usize;
                buf[off..off + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }

    // 1. Expand=0, AA=false: exact interior [17..48, 17..48], strictly binary {0, 255}.
    let out0 = flood_fill_rgba8(&buf, w, h, 32, 32, FloodFillOptions { tolerance: 10, anti_alias: false, expand: 0, sample_all_layers: true }).unwrap();
    let FloodFillOutcome::Filled { bbox: b0, mask_gray8: m0, width: w0, height: h0 } = out0 else {
        panic!("expected closed fill");
    };
    assert_eq!(b0, [17, 17, 48, 48]);
    assert_eq!((w0, h0), (31, 31));
    assert!(m0.iter().all(|&v| v == 255));

    // 2. Expand=1, AA=false: tucks 1 px into the border -> [16..49, 16..49].
    let out1 = flood_fill_rgba8(&buf, w, h, 32, 32, FloodFillOptions { tolerance: 10, anti_alias: false, expand: 1, sample_all_layers: true }).unwrap();
    let FloodFillOutcome::Filled { bbox: b1, .. } = out1 else {
        panic!("expected expand=1 fill");
    };
    assert_eq!(b1, [16, 16, 49, 49]);

    // 3. Expand=2, AA=true: expands 2 px and adds smooth partial-alpha halo (1..=254) on fringe!
    let out2 = flood_fill_rgba8(&buf, w, h, 32, 32, FloodFillOptions { tolerance: 10, anti_alias: true, expand: 2, sample_all_layers: true }).unwrap();
    let FloodFillOutcome::Filled { bbox: b2, mask_gray8: m2, .. } = out2 else {
        panic!("expected expand=2 AA fill");
    };
    assert!(b2[0] < b1[0] && b2[2] > b1[2]);
    assert!(m2.iter().any(|&v| v > 0 && v < 255), "anti_alias=true must produce partial coverage fringe");

    // 4. Build RasterPatch + Gray8 PNG round-trip.
    let view = Viewport { camera: coordinates::home(cid(5)), width: w, height: h };
    let (patch, blobs) = build_fill_patch(pid(10), cid(5), owner(0), 0, Srgba { rgba: [0.2, 0.7, 0.3, 1.0] }, &view, [0, 0], b0, &m0).unwrap();
    assert_eq!(blobs.len(), 1);
    decode_patch_asset_png(&blobs[0].1, patch.pixel_w, patch.pixel_h, PatchAssetRole::Gray8).unwrap();

    // 5. Clicking outside the box (reaches outer edge) => Unclosed!
    assert_eq!(flood_fill_rgba8(&buf, w, h, 5, 5, FloodFillOptions::default()).unwrap(), FloodFillOutcome::Unclosed);

    // 6. Punch a 1-pixel gap in the top border -> clicking inside leaks to outer edge => Unclosed!
    let gap = ((16 * w + 32) * 4) as usize;
    buf[gap..gap + 4].copy_from_slice(&[255, 255, 255, 255]);
    assert_eq!(flood_fill_rgba8(&buf, w, h, 32, 32, FloodFillOptions::default()).unwrap(), FloodFillOutcome::Unclosed);
}

#[test]
fn world_blender_session_live_preview_matches_committed_patch_for_single_and_all_layers() {
    for sample_all in [false, true] {
        let canvas = cid(6);
        let mut world = WorldState::new(canvas, owner(0), "Blender RoundTrip".into()).unwrap();
        // Layer 0: red on left half, blue on right half around (40, 40).
        append_edit(
            &mut world,
            0,
            Edit::AddStroke {
                stroke: brush_stroke_on_layer(canvas, 1, 0, 0, [1.0, 0.0, 0.0, 1.0], 1.0, false, BlendMode::Normal, vec![[15.0, 40.0], [38.0, 40.0]], 36.0),
            },
        );
        append_edit(
            &mut world,
            0,
            Edit::AddStroke {
                stroke: brush_stroke_on_layer(canvas, 2, 0, 0, [0.0, 0.0, 1.0, 1.0], 1.0, false, BlendMode::Normal, vec![[42.0, 40.0], [65.0, 40.0]], 36.0),
            },
        );
        // Layer 1: green stroke nearby (sampled only when sample_all == true).
        append_edit(
            &mut world,
            0,
            Edit::AddStroke {
                stroke: brush_stroke_on_layer(canvas, 3, 0, 1, [0.0, 1.0, 0.0, 1.0], 1.0, false, BlendMode::Normal, vec![[20.0, 20.0], [60.0, 20.0]], 20.0),
            },
        );

        let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
        let mut renderer = WorldRenderer::new(&world).unwrap();
        let (layer_mask, opaque_paper, apply_op) = if sample_all { (u8::MAX, true, true) } else { (1u8 << 0, false, false) };
        let captured =
            renderer.render_capture_premul(&view, 0, layer_mask, opaque_paper, apply_op, &mut |_| Err(EngineError::Other("no media".into()))).unwrap();

        let mut brush = BrushSettings { size: 22.0, hardness: 0.5, spacing: 0.15, opacity: 0.85, flow: 1.0, ..Default::default() };
        brush.smoothing.enabled = false;
        let smudge = SmudgeSettings {
            mode: SmudgeMode::Dulling,
            smudge_length: 0.75,
            smudge_radius: 0.5,
            color_rate: 0.0,
            blur_strength: None,
            sample_all_layers: sample_all,
        };
        let mut session = WorldBlenderSession::new(0, view.clone(), [0, 0], 256, 256, captured, &brush, smudge, [0.0, 0.0, 0.0, 1.0]).unwrap();

        // Drag across the red -> blue boundary in screen coords (world (25,40)..(55,40) => screen (153,168)..(183,168)).
        let pts: Vec<StrokePoint> = (0..=15).map(|i| StrokePoint::new(153.0 + i as f64 * 2.0, 168.0, 1.0)).collect();
        let dirty = session.push_screen_points(&pts);
        assert!(dirty.is_some());

        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let tile = TileKey::new(lod, 0, 0).unwrap();
        let idx_before = WorldSceneIndex::new(&world).unwrap();
        let live_res = compose_world_tile(
            &TileComposeParams {
                index: &idx_before,
                tile,
                scope_gen: 1,
                validated_seq: world.revision,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: Some(session.live_preview()),
                hidden_layers: 0,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |_| Ok(None),
        )
        .unwrap();

        // Finish and commit PatchKind::Blend onto Layer 0!
        let (patch, blobs) = session.finish(pid(50), canvas, owner(0)).unwrap().expect("blend stroke must produce a patch");
        assert_eq!(blobs.len(), 2);
        let decoded: BTreeMap<(AssetHash, u8), DecodedPatchAsset> = patch
            .typed_assets()
            .into_iter()
            .map(|(h, _, role)| {
                let raw = &blobs.iter().find(|(bh, _)| *bh == h).unwrap().1;
                let rk = match role {
                    PatchAssetRole::Rgba8 => 0,
                    PatchAssetRole::Gray8 => 1,
                };
                ((h, rk), decode_patch_asset_png(raw, patch.pixel_w, patch.pixel_h, role).unwrap())
            })
            .collect();
        append_edit(&mut world, 0, Edit::AddPatch { patch: Box::new(patch) });

        let idx_after = WorldSceneIndex::new(&world).unwrap();
        let resolve_patch = |h: AssetHash, role: PatchAssetRole| {
            let rk = match role {
                PatchAssetRole::Rgba8 => 0,
                PatchAssetRole::Gray8 => 1,
            };
            Ok(decoded.get(&(h, rk)).cloned())
        };
        let committed_res = compose_world_tile(
            &TileComposeParams {
                index: &idx_after,
                tile,
                scope_gen: 1,
                validated_seq: world.revision,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                hidden_layers: 0,
                patch_assets: Some(&resolve_patch),
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |_| Ok(None),
        )
        .unwrap();

        // Live preview and committed Blend patch must match within 8-bit quantization tolerance!
        let max_diff = live_res.rgba8.iter().zip(&committed_res.rgba8).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(max_diff <= 3, "sample_all={sample_all}: live preview vs committed Blend diverged by {max_diff}/255");
        // Verify blending actually mixed red and blue into a mixed color at (45, 40)!
        let blended = tile_px(&committed_res.rgba8, 45, 40);
        assert!(blended[0] > 30 && blended[2] > 30, "sample_all={sample_all}: expected blended purple at (45,40), got {blended:?}");
    }
}

#[test]
fn archive_round_trip_and_catchup_playback_include_layers_and_patches() {
    let canvas = cid(7);
    let mut world = WorldState::new(canvas, owner(0), "Archive + Catchup".into()).unwrap();

    // Rev 1: red on L0; Rev 2: blue on L1; Rev 3: L1 opacity -> 0.5; Rev 4: reorder L0 above L1;
    // Rev 5: AddPatch (Fill green on L0); Rev 6: AddPatch (Blend on L1); Rev 7: hide Fill patch.
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 1, 0, 0, [1.0, 0.0, 0.0, 1.0], 1.0, false, BlendMode::Normal, vec![[-20.0, 0.0], [20.0, 0.0]], 28.0),
        },
    );
    append_edit(
        &mut world,
        0,
        Edit::AddStroke {
            stroke: brush_stroke_on_layer(canvas, 2, 0, 1, [0.0, 0.0, 1.0, 1.0], 1.0, false, BlendMode::Normal, vec![[0.0, -20.0], [0.0, 20.0]], 28.0),
        },
    );
    let lr = world.layers_revision;
    append_edit(
        &mut world,
        0,
        Edit::UpdateLayer {
            layer: 1,
            name: "Mid".into(),
            opacity: 0.5,
            locked: false,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: lr,
        },
    );
    let lr = world.layers_revision;
    append_edit(&mut world, 0, Edit::ReorderLayers { order: [1, 0, 2, 3, 4, 5, 6, 7], expected_revision: lr });

    let (fill_png, fill_hash) = encode_gray8_png(&[255u8; 64], 8, 8).unwrap();
    let fill_patch = RasterPatch {
        id: pid(100),
        canvas,
        owner: owner(0),
        layer: 0,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [-8.0, -8.0],
        width: 16.0,
        height: 16.0,
        pixel_w: 8,
        pixel_h: 8,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.0, 0.9, 0.1, 1.0] }, mask_asset: fill_hash, mask_byte_len: fill_png.len() as u64 },
    };
    append_edit(&mut world, 0, Edit::AddPatch { patch: Box::new(fill_patch) });

    let (b_rgba_png, b_rgba_hash) = encode_rgba8_png(&[200u8, 100, 0, 200].repeat(16), 4, 4).unwrap();
    let (b_mask_png, b_mask_hash) = encode_gray8_png(&[180u8; 16], 4, 4).unwrap();
    let blend_patch = RasterPatch {
        id: pid(101),
        canvas,
        owner: owner(0),
        layer: 1,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [4.0, 4.0],
        width: 12.0,
        height: 12.0,
        pixel_w: 4,
        pixel_h: 4,
        kind: PatchKind::Blend { asset: b_rgba_hash, byte_len: b_rgba_png.len() as u64, mask_asset: b_mask_hash, mask_byte_len: b_mask_png.len() as u64 },
    };
    append_edit(&mut world, 0, Edit::AddPatch { patch: Box::new(blend_patch) });
    append_edit(&mut world, 0, Edit::SetPatchVisible { patch: pid(100), visible: false });

    let blobs = BTreeMap::from([(fill_hash, fill_png), (b_rgba_hash, b_rgba_png), (b_mask_hash, b_mask_png)]);

    // 1. Archive export, inspect_archive_for_upload, read_archive, and import_to!
    let tmp = tempfile::tempdir().unwrap();
    let archive_dir = tmp.path().join("creative-archive");
    export_archive(&world, &archive_dir, &mut |f| Ok(blobs.get(&f.hash).unwrap().clone()), |_, _| true).unwrap();
    let (loaded, loaded_assets) = read_archive(&archive_dir).unwrap();
    assert_eq!(loaded.patches.len(), 2);
    assert_eq!(loaded_assets.len(), 3);
    assert_eq!(loaded.layer_order, [1, 0, 2, 3, 4, 5, 6, 7]);
    let upload = inspect_archive_for_upload(&archive_dir, &mut || true).unwrap();
    assert_eq!(upload.assets.len(), 3);
    let imported = upload.world.import_to(cid(99), owner(5)).unwrap();
    assert_eq!(imported.patches.len(), 2);
    assert_eq!(imported.archive_asset_inventory().unwrap().len(), 3);

    // 2. Catch-up playback (`step_review_to`) forward & backward across all revisions!
    let view = Viewport { camera: coordinates::home(canvas), width: 64, height: 64 };
    let mut incremental = WorldRenderer::new(&world.replay_to(0).unwrap()).unwrap();
    for rev in [1u64, 2, 3, 4, 5, 6, 7, 5, 3, 1, 7] {
        incremental.step_review_to(&world, rev).unwrap();
        let mut res = |f: &MediaFrame| Ok(blobs.get(&f.hash).unwrap().clone());
        let inc_img = rgba8(&incremental.render(&view, 0, &mut res).unwrap()).unwrap();
        let ref_img = rgba8(&render_view(&world.replay_to(rev).unwrap(), &view, 0, &mut res).unwrap()).unwrap();
        assert_eq!(inc_img, ref_img, "catch-up step_review_to diverged at rev {rev}");
    }
}

fn setup_cmd_session(tmp: &tempfile::TempDir, canvas: CanvasId, profile: OwnerId, device: DeviceId) -> Session {
    let world = WorldState::new(canvas, profile, "Commands".into()).unwrap();
    let mut s = Session::new();
    s.enable_worlds(tmp.path().join("world.db"), Default::default()).unwrap();
    s.worlds.account = Some(Account { endpoint: "https://localhost:43195".into(), profile, device });
    s.world_open(canvas).unwrap();
    let world_arc = Arc::new(world);
    s.worlds.active = Some(Canvas {
        info: wire::CanvasSummary {
            canvas,
            owner: profile,
            name: "Commands".into(),
            import_origin: None,
            initial_name: "Commands".into(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: Arc::clone(&world_arc),
        display: world_arc,
        pending: 0,
        viewer: Viewer { camera: coordinates::home(canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });
    s
}

#[test]
fn world_cmds_layers_lock_hidden_and_reorder() {
    let tmp = tempfile::tempdir().unwrap();
    let canvas = cid(8);
    let profile = owner(0);
    let device = dev(0);
    let mut s = setup_cmd_session(&tmp, canvas, profile, device);

    // 1. setActiveLayer & setLayerHidden update local viewer state ONLY (no world op!).
    let r = s.execute("komaphone.world.setActiveLayer", json!({"layer": 2})).unwrap();
    assert_eq!(r["active_layer"], 2);
    assert_eq!(s.worlds.active.as_ref().unwrap().viewer.active_layer, 2);
    assert!(!s.worlds.has_pending_edits(), "setActiveLayer must only save local viewer state, never emit a world op");
    assert!(s.execute("komaphone.world.setActiveLayer", json!({"layer": 8})).is_err());

    let r = s.execute("komaphone.world.setLayerHidden", json!({"layer": 2, "hidden": true})).unwrap();
    assert_eq!(r["hidden_layers"], 4);
    assert!(!s.worlds.has_pending_edits(), "setLayerHidden must NEVER emit a world op");

    // 2. Hidden layer refuses stroke and paintBucket with exact message!
    let stroke_params = json!({
        "canvas": canvas,
        "anchor": RegionKey::default(),
        "points": [[0.0, 0.0], [10.0, 0.0]],
        "width": 6.0,
        "color": {"rgba": [0.0, 0.0, 0.0, 1.0]},
        "layer": 2
    });
    assert_eq!(s.execute("komaphone.world.stroke", stroke_params).unwrap_err().to_string(), "This layer is hidden in your view");
    assert_eq!(
        s.execute("komaphone.world.paintBucket", json!({"x": 32, "y": 32, "width": 64, "height": 64, "layer": 2})).unwrap_err().to_string(),
        "This layer is hidden in your view"
    );

    // Unhide layer 2, then lock layer 1 via updateLayer!
    s.execute("komaphone.world.setLayerHidden", json!({"layer": 2, "hidden": false})).unwrap();
    s.execute("komaphone.world.updateLayer", json!({"layer": 1, "name": "Ink", "opacity": 0.8, "locked": true})).unwrap();
    assert_eq!(s.worlds.active.as_ref().unwrap().display.layers[1].name, "Ink");
    assert!(s.worlds.active.as_ref().unwrap().display.layers[1].locked);
    assert_eq!(s.worlds.active.as_ref().unwrap().display.layers_revision, 1);

    // Locked layer refuses stroke & paintBucket!
    let locked_stroke = json!({
        "canvas": canvas,
        "anchor": RegionKey::default(),
        "points": [[0.0, 0.0], [10.0, 0.0]],
        "width": 6.0,
        "color": {"rgba": [0.0, 0.0, 0.0, 1.0]},
        "layer": 1
    });
    assert_eq!(s.execute("komaphone.world.stroke", locked_stroke).unwrap_err().to_string(), "Layer is locked");
    assert_eq!(
        s.execute("komaphone.world.paintBucket", json!({"x": 32, "y": 32, "width": 64, "height": 64, "layer": 1})).unwrap_err().to_string(),
        "Layer is locked"
    );

    // 3. reorderLayers works with both direction ("up"/"down") and explicit order!
    s.execute("komaphone.world.reorderLayers", json!({"layer": 0, "direction": "up"})).unwrap();
    assert_eq!(s.worlds.active.as_ref().unwrap().display.layer_order, [1, 0, 2, 3, 4, 5, 6, 7]);
    assert!(s.execute("komaphone.world.reorderLayers", json!({"layer": 7, "direction": "up"})).is_err());
    assert!(s.execute("komaphone.world.reorderLayers", json!({"layer": 1, "direction": "down"})).is_err());
    s.execute("komaphone.world.reorderLayers", json!({"order": [0, 1, 2, 3, 4, 5, 6, 7]})).unwrap();
    assert_eq!(s.worlds.active.as_ref().unwrap().display.layer_order, [0, 1, 2, 3, 4, 5, 6, 7]);

    // 4. updateLayer optional blend_mode + lock_alpha merge cleanly, and stroke/presence seams enforce HIC-12 & active_layer!
    s.execute("komaphone.world.updateLayer", json!({"layer": 2, "blend_mode": "multiply", "lock_alpha": true})).unwrap();
    let l2 = &s.worlds.active.as_ref().unwrap().display.layers[2];
    assert_eq!(l2.blend_mode, photocraft_scene::shared::LayerBlendMode::Multiply);
    assert!(l2.lock_alpha);
    assert_eq!(l2.name, "Layer 3");
    // Partial update of opacity preserves blend_mode & lock_alpha.
    s.execute("komaphone.world.updateLayer", json!({"layer": 2, "opacity": 0.6})).unwrap();
    let l2 = &s.worlds.active.as_ref().unwrap().display.layers[2];
    assert_eq!(l2.blend_mode, photocraft_scene::shared::LayerBlendMode::Multiply);
    assert!(l2.lock_alpha);
    assert!((l2.opacity - 0.6).abs() < 1e-6);

    // Alpha-locked layer rejects erase and explicit preserve_alpha=false, auto-stamps preserve_alpha=true when omitted.
    assert!(
        s.execute(
            "komaphone.world.stroke",
            json!({
                "canvas": canvas,
                "anchor": RegionKey::default(),
                "points": [[0.0, 0.0], [10.0, 0.0]],
                "width": 6.0,
                "color": {"rgba": [0.0, 0.0, 0.0, 1.0]},
                "erase": true,
                "layer": 2
            }),
        )
        .is_err()
    );
    assert!(
        s.execute(
            "komaphone.world.stroke",
            json!({
                "canvas": canvas,
                "anchor": RegionKey::default(),
                "points": [[0.0, 0.0], [10.0, 0.0]],
                "width": 6.0,
                "color": {"rgba": [0.0, 0.0, 0.0, 1.0]},
                "preserve_alpha": false,
                "layer": 2
            }),
        )
        .is_err()
    );
    s.execute(
        "komaphone.world.stroke",
        json!({
            "canvas": canvas,
            "anchor": RegionKey::default(),
            "points": [[0.0, 0.0], [10.0, 0.0]],
            "width": 6.0,
            "color": {"rgba": [0.2, 0.3, 0.4, 1.0]},
            "layer": 2
        }),
    )
    .unwrap();
    assert!(
        s.worlds.active.as_ref().unwrap().display.strokes.values().any(|st| st.stroke.layer == 2 && st.stroke.preserve_alpha),
        "stroke on alpha-locked layer must auto-stamp preserve_alpha = true"
    );

    // Presence accepts omitted active_layer (defaults to viewer.active_layer) and rejects out-of-range active_layer >= 8.
    s.execute("komaphone.world.presence", json!({"camera": coordinates::home(canvas), "preview": [], "cursor": null, "stroke": null})).unwrap();
    assert!(
        s.execute("komaphone.world.presence", json!({"camera": coordinates::home(canvas), "preview": [], "cursor": null, "stroke": null, "active_layer": 8}),)
            .is_err()
    );
}

#[test]
fn world_cmds_add_patch_paint_bucket_copy_and_undo_redo() {
    let tmp = tempfile::tempdir().unwrap();
    let canvas = cid(9);
    let profile = owner(0);
    let device = dev(0);
    let mut s = setup_cmd_session(&tmp, canvas, profile, device);

    // 1. paintBucket on unclosed empty canvas fails with exact message!
    let err = s.execute("komaphone.world.paintBucket", json!({"x": 32, "y": 32, "width": 64, "height": 64, "layer": 0})).unwrap_err().to_string();
    assert_eq!(err, "Area isn't closed on screen");

    // Draw a closed black box on Layer 0 directly in display, then paintBucket inside -> succeeds!
    {
        let active = s.worlds.active.as_mut().unwrap();
        let w = Arc::make_mut(&mut active.display);
        let box_pts = vec![[-16.0, -16.0], [16.0, -16.0], [16.0, 16.0], [-16.0, 16.0], [-16.0, -16.0]];
        append_edit(
            w,
            0,
            Edit::AddStroke { stroke: brush_stroke_on_layer(canvas, 500, 0, 0, [0.0, 0.0, 0.0, 1.0], 1.0, false, BlendMode::Normal, box_pts, 4.0) },
        );
    }
    let filled = s
        .execute("komaphone.world.paintBucket", json!({"x": 32, "y": 32, "width": 64, "height": 64, "color": {"rgba": [0.1, 0.8, 0.2, 1.0]}, "layer": 0}))
        .unwrap();
    assert_eq!(filled["filled"], true);
    let bucket_patch_id: PatchId = serde_json::from_value(filled["patch"].clone()).unwrap();
    assert!(s.worlds.active.as_ref().unwrap().display.patches.contains_key(&bucket_patch_id));

    // 2. addPatch commits a patch on Layer 2 with base64 PNG blob and caches blob immediately!
    let (mask_png, mask_hash) = encode_gray8_png(&[255u8; 16], 4, 4).unwrap();
    let patch_id = pid(777);
    let patch = RasterPatch {
        id: patch_id,
        canvas,
        owner: profile,
        layer: 2,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 8.0,
        height: 8.0,
        pixel_w: 4,
        pixel_h: 4,
        kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.5, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(&mask_png);
    s.execute("komaphone.world.addPatch", json!({"patch": patch, "blobs": [{"hash": mask_hash, "png_b64": b64}]})).unwrap();
    assert!(s.world_cached_patch_blob(canvas, mask_hash).is_some(), "committed patch blob must be immediately cached");
    assert!(s.worlds.active.as_ref().unwrap().display.patches[&patch_id].visible);

    // 3. Lock Layer 2 -> undo MUST refuse with exact locked-layer undo message!
    s.execute("komaphone.world.updateLayer", json!({"layer": 2, "locked": true})).unwrap();
    let undo_err = s.execute("komaphone.world.undo", json!({})).unwrap_err().to_string();
    assert!(undo_err.contains("Layer is locked — unlock it to undo or redo edits on this layer"), "unexpected locked undo error: {undo_err}");
    let status = s.execute("komaphone.world.status", json!({})).unwrap();
    assert_eq!(status["active"]["patch_count"], 2);
    assert_eq!(status["active"]["layers"].as_array().unwrap().len(), 8);
    assert_eq!(status["active"]["layer_order"], json!([0, 1, 2, 3, 4, 5, 6, 7]));

    // Unlock Layer 2 -> undo hides patch_id, redo restores patch_id!
    s.execute("komaphone.world.updateLayer", json!({"layer": 2, "locked": false})).unwrap();
    s.execute("komaphone.world.undo", json!({})).unwrap();
    assert!(!s.worlds.active.as_ref().unwrap().display.patches[&patch_id].visible);
    s.execute("komaphone.world.redo", json!({})).unwrap();
    assert!(s.worlds.active.as_ref().unwrap().display.patches[&patch_id].visible);

    // 4. Copy + paste stroke respects lock and hidden-layer refusals!
    s.execute("komaphone.world.updateLayer", json!({"layer": 1, "locked": true})).unwrap();
    {
        let active = s.worlds.active.as_mut().unwrap();
        active.canonical = Arc::clone(&active.display);
    }
    s.worlds.people = vec![wire::Person { profile, display_name: "Artist".into() }];
    s.execute("komaphone.world.stroke.copy", json!({"stroke": sid(500)})).unwrap();
    assert_eq!(
        s.execute("komaphone.world.stroke.paste", json!({"anchor": RegionKey::default(), "offset": [0.0, 0.0], "scale": 1.0, "layer": 1}))
            .unwrap_err()
            .to_string(),
        "Layer is locked"
    );
    s.execute("komaphone.world.setLayerHidden", json!({"layer": 3, "hidden": true})).unwrap();
    assert_eq!(
        s.execute("komaphone.world.stroke.paste", json!({"anchor": RegionKey::default(), "offset": [0.0, 0.0], "scale": 1.0, "layer": 3}))
            .unwrap_err()
            .to_string(),
        "This layer is hidden in your view"
    );
}

#[test]
fn step_review_to_handles_multipage_forward_and_rewind_batches() {
    let canvas = cid(42);
    let author = owner(0);
    let mut world = WorldState::new(canvas, author, "High-speed batch replay".into()).unwrap();
    let total_revs = 650u64;
    for rev in 1..=total_revs {
        let x = -40.0 + ((rev % 25) as f64) * 3.2;
        let y = -40.0 + (((rev / 25) % 26) as f64) * 3.0;
        let layer = (rev % 4) as u8;
        let s = Stroke {
            id: sid(10_000 + u128::from(rev)),
            canvas,
            owner: author,
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[x, y], [x + 4.0, y + 2.0]],
            samples: None,
            brush: None,
            width: 4.0,
            color: Srgba { rgba: [0.15, 0.35, 0.75, 1.0] },
            erase: false,
            preserve_alpha: false,
            layer,
        };
        append_edit(&mut world, 0, Edit::AddStroke { stroke: s });
    }

    let view = Viewport { camera: coordinates::home(canvas), width: 64, height: 64 };
    let mut incremental = WorldRenderer::new(&world.replay_to(0).unwrap()).unwrap();
    let mut no_media = |_: &MediaFrame| -> photocraft_engine::Result<Vec<u8>> { Err(photocraft_engine::EngineError::Other("unexpected media".into())) };

    // Jump forward >2x MAX_EVENT_PAGE (256) in a single batched call and coalesce dirty rects per layer.
    let dirty_fwd = incremental.step_review_to(&world, 600).unwrap();
    for layer in 0..LAYER_COUNT as u8 {
        if let Some(rects) = dirty_fwd.layer_rects(layer) {
            assert!(rects.len() <= 256, "layer {layer} dirty rects must stay bounded, got {}", rects.len());
        }
    }
    assert_eq!(
        rgba8(&incremental.render(&view, 0, &mut no_media).unwrap()).unwrap(),
        rgba8(&render_view(&world.replay_to(600).unwrap(), &view, 0, &mut no_media).unwrap()).unwrap(),
        "batched 0 -> 600 forward step must match fresh replay"
    );

    // Finish to 650, then rewind > MAX_EVENT_PAGE (650 -> 200) in a single call.
    incremental.step_review_to(&world, 650).unwrap();
    let dirty_rew = incremental.step_review_to(&world, 200).unwrap();
    for layer in 0..LAYER_COUNT as u8 {
        if let Some(rects) = dirty_rew.layer_rects(layer) {
            assert!(rects.len() <= 256, "layer {layer} rewind dirty rects must stay bounded, got {}", rects.len());
        }
    }
    assert_eq!(
        rgba8(&incremental.render(&view, 0, &mut no_media).unwrap()).unwrap(),
        rgba8(&render_view(&world.replay_to(200).unwrap(), &view, 0, &mut no_media).unwrap()).unwrap(),
        "batched 650 -> 200 rewind step must match fresh replay"
    );
}

#[test]
fn world_cmds_review_control_accepts_high_speeds_and_rejects_out_of_range() {
    let tmp = tempfile::tempdir().unwrap();
    let canvas = cid(43);
    let profile = owner(0);
    let device = dev(0);
    let mut s = setup_cmd_session(&tmp, canvas, profile, device);
    s.worlds.active.as_mut().unwrap().viewer.review = Some(photocraft_scene::shared::ReviewState::first_visit(canvas, profile, 0).unwrap());

    s.execute("komaphone.world.review.begin", json!({})).unwrap();
    s.execute("komaphone.world.review.control", json!({"state": "play", "speed": 512.0})).unwrap();
    assert_eq!(s.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().interval.as_ref().unwrap().speed, 512.0);
    s.execute("komaphone.world.review.control", json!({"state": "pause", "speed": 4096.0})).unwrap();
    assert_eq!(s.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().interval.as_ref().unwrap().speed, 4096.0);

    for bad in [json!(0.1), json!(4096.1), json!(-4.0), json!("fast")] {
        assert!(s.execute("komaphone.world.review.control", json!({"state": "play", "speed": bad})).is_err(), "invalid review speed {bad} must fail");
    }
}
