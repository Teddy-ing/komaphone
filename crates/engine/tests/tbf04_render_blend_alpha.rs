use std::sync::Arc;

use photocraft_color::BlendMode;
use photocraft_engine::world_blender::{AsyncBlenderRequest, AsyncWorldBlender, WorldBlenderSession};
use photocraft_engine::world_brush::{to_color_blend_mode, to_stroke_brush};
use photocraft_engine::world_flood_fill::{
    FloodFillOptions, FloodFillOutcome, build_fill_patch_with_preserve_alpha, encode_gray8_png, encode_rgba8_png, flood_fill_rgba8_with_alpha_lock,
    flood_fill_world_layer,
};
use photocraft_engine::world_media::{WorldRenderer, render_view, rgba8};
use photocraft_engine::world_tiles::compose::{DecodedPatchAsset, GrayFrame, RgbaFrame, TileComposeParams, compose_world_tile, flatten_layer_tiles_cpu};
use photocraft_engine::world_tiles::{LayerTileKey, ScopeKey, TileBudget, WorldSceneIndex, WorldTileManager};
use photocraft_paint::{BrushSettings, SmudgeMode, SmudgeSettings, StrokePoint, presets};
use photocraft_scene::LAYER_COUNT;
use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance};
use photocraft_scene::shared::{
    AcceptedOp, DeviceId, Edit, LayerBlendMode, MediaId, OpId, PatchAssetRole, PatchId, PatchKind, RasterPatch, SharedStroke, SourceId, WorldOp, WorldState,
};
use photocraft_scene::spatial::{TILE_APRON, TILE_PHYSICAL, TileKey, select_target_lod};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates};

const SIDE: usize = TILE_PHYSICAL as usize;

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn cid() -> CanvasId {
    CanvasId::new(&hex(0x7001)).unwrap()
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(0x7100 + n)).unwrap()
}

fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex(0x7200 + n)).unwrap()
}

fn append(world: &mut WorldState, writer: u128, action: Edit) -> AcceptedOp {
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(writer)).unwrap();
    let op = AcceptedOp {
        revision: rev,
        op: WorldOp {
            id: OpId::new(&hex(0x7000_0000 + u128::from(rev))).unwrap(),
            canvas: world.canvas,
            author: owner(writer),
            device: dev(writer),
            sequence: seq,
            authority_epoch: 1,
            action,
        },
    };
    world.apply(&op).unwrap();
    op
}

fn update_layer(world: &mut WorldState, layer: u8, blend_mode: LayerBlendMode, opacity: f32, lock_alpha: bool) -> AcceptedOp {
    let cur = world.layers[usize::from(layer)].clone();
    let expected_revision = world.layers_revision;
    append(world, 0, Edit::UpdateLayer { layer, name: cur.name, opacity, locked: cur.locked, blend_mode, lock_alpha, expected_revision })
}

#[allow(clippy::too_many_arguments)]
fn brush_stroke(
    id: u128,
    writer: u128,
    layer: u8,
    color: [f32; 4],
    mode: BlendMode,
    behind: bool,
    preserve_alpha: bool,
    pts: Vec<[f64; 2]>,
    width: f32,
) -> Stroke {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = width;
    b.color = [color[0], color[1], color[2], 1.0];
    b.opacity = color[3];
    b.erase = false;
    b.behind = behind;
    b.mode = mode;
    b.smoothing.enabled = false;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
        canvas: cid(),
        owner: owner(writer),
        revision: 0,
        layer,
        anchor: RegionKey::default(),
        points: pts,
        width: f64::from(b.size),
        color: Srgba { rgba: b.color },
        erase: false,
        brush: Some(Box::new(sb)),
        samples: None,
        preserve_alpha,
    }
}

fn legacy_stroke(id: u128, writer: u128, layer: u8, color: [f32; 4], preserve_alpha: bool, pts: Vec<[f64; 2]>, width: f64) -> Stroke {
    Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
        canvas: cid(),
        owner: owner(writer),
        revision: 0,
        layer,
        anchor: RegionKey::default(),
        points: pts,
        width,
        color: Srgba { rgba: color },
        erase: false,
        brush: None,
        samples: None,
        preserve_alpha,
    }
}

fn tile_px(rgba8: &[u8], lx: usize, ly: usize) -> [u8; 4] {
    let px = lx + TILE_APRON as usize;
    let py = ly + TILE_APRON as usize;
    let off = (py * SIDE + px) * 4;
    [rgba8[off], rgba8[off + 1], rgba8[off + 2], rgba8[off + 3]]
}

fn view_256() -> Viewport {
    Viewport { camera: coordinates::home(cid()), width: 256, height: 256 }
}

fn tile_0_0() -> TileKey {
    let lod = select_target_lod(&view_256(), 1.0, 144, None).unwrap();
    TileKey::new(lod, 0, 0).unwrap()
}

fn compose_tile(
    index: &WorldSceneIndex,
    tile: TileKey,
    previews: &[SharedStroke],
    patch_assets: Option<&photocraft_engine::world_tiles::PatchAssetResolver<'_>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
) -> Vec<u8> {
    compose_world_tile(
        &TileComposeParams {
            index,
            tile,
            scope_gen: 1,
            validated_seq: 1,
            elapsed_ms: 0,
            hidden_layers: 0,
            previews,
            live_brush: None,
            live_blend: None,
            patch_assets,
            allow_parallel_brush: false,
            cancel: None,
        },
        resolve_media,
    )
    .unwrap()
    .rgba8
}

#[test]
fn layer_blend_modes_zero_neon_empty_artifacts_no_double_blend_and_export_parity() {
    // Verify exhaustive 1:1 mapping for all 16 modes.
    for mode in LayerBlendMode::ALL {
        let mapped = to_color_blend_mode(mode);
        assert_eq!(mode.is_normal(), mapped == BlendMode::Normal);
    }

    // Test key non-Normal modes plus aggressive modes (ColorDodge, ColorBurn, Difference, Exclusion).
    let modes = [
        LayerBlendMode::Multiply,
        LayerBlendMode::Luminosity,
        LayerBlendMode::Screen,
        LayerBlendMode::Overlay,
        LayerBlendMode::ColorDodge,
        LayerBlendMode::ColorBurn,
        LayerBlendMode::Difference,
        LayerBlendMode::Exclusion,
    ];

    let view = Viewport { camera: coordinates::home(cid()), width: 400, height: 400 };
    let tile = tile_0_0();

    for mode in modes {
        let mut world = WorldState::new(cid(), owner(0), format!("Blend-{mode:?}")).unwrap();
        // Layer 0: warm base rectangle covering (20..110, 20..110).
        let base_rgb = [0.80f32, 0.45, 0.25];
        append(
            &mut world,
            0,
            Edit::AddStroke {
                stroke: brush_stroke(
                    1,
                    0,
                    0,
                    [base_rgb[0], base_rgb[1], base_rgb[2], 1.0],
                    BlendMode::Normal,
                    false,
                    false,
                    vec![[40.0, 64.0], [90.0, 64.0]],
                    70.0,
                ),
            },
        );
        // Layer 1: two overlapping opaque blue-teal strokes at (64, 64) so we can verify ZERO
        // double-blending on Layer 1 AND zero neon artifacts over empty areas (150, 150) & (40, 64).
        let top_rgb = [0.25f32, 0.55, 0.85];
        let opacity = 0.75f32;
        update_layer(&mut world, 1, mode, opacity, false);
        append(
            &mut world,
            0,
            Edit::AddStroke {
                stroke: brush_stroke(
                    2,
                    0,
                    1,
                    [top_rgb[0], top_rgb[1], top_rgb[2], 1.0],
                    BlendMode::Normal,
                    false,
                    false,
                    vec![[58.0, 64.0], [72.0, 64.0]],
                    28.0,
                ),
            },
        );
        append(
            &mut world,
            0,
            Edit::AddStroke {
                stroke: brush_stroke(
                    3,
                    0,
                    1,
                    [top_rgb[0], top_rgb[1], top_rgb[2], 1.0],
                    BlendMode::Normal,
                    false,
                    false,
                    vec![[64.0, 56.0], [64.0, 72.0]],
                    28.0,
                ),
            },
        );

        let index = WorldSceneIndex::new(&world).unwrap();
        let tiled = compose_tile(&index, tile, &[], None, &mut |_| Ok(None));

        // 1. Empty area outside both layers MUST remain pure white paper [255, 255, 255, 255].
        assert_eq!(tile_px(&tiled, 180, 180), [255, 255, 255, 255], "{mode:?}: empty canvas had neon/non-white artifact");

        // 2. Area on Layer 0 where Layer 1 is empty MUST equal pure Layer 0 base color (Layer 1 empty pixels skipped).
        let base_only = tile_px(&tiled, 32, 64);
        for c in 0..3 {
            let exp = (base_rgb[c] * 255.0).round() as u8;
            assert!(base_only[c].abs_diff(exp) <= 2, "{mode:?}: Layer 1 empty pixels polluted Layer 0 ch {c}: got {base_only:?}");
        }

        // 3. Overlap of the two Layer 1 strokes at (64, 64) MUST match single isolated blend `lerp(base, B(base, top), opacity)`
        //    (proving zero double-blending of overlapping strokes on the same layer!).
        let b = photocraft_color::blend::blend_rgb(to_color_blend_mode(mode), base_rgb, top_rgb);
        let overlap = tile_px(&tiled, 64, 64);
        for c in 0..3 {
            let expected_f = (1.0 - opacity) * base_rgb[c] + opacity * b[c];
            let expected_u8 = (expected_f.clamp(0.0, 1.0) * 255.0).round() as u8;
            assert!(overlap[c].abs_diff(expected_u8) <= 2, "{mode:?}: ch {c} expected single-blended {expected_u8}, got {} (pixel={overlap:?})", overlap[c]);
        }

        // 4. WorldRenderer export MUST match compose_world_tile across all sampled pixels!
        let mut no_media = |_: &MediaFrame| Err(photocraft_engine::EngineError::Other("unexpected media".into()));
        let exported = rgba8(&render_view(&world, &view, 0, &mut no_media).unwrap()).unwrap();
        for (lx, ly) in [(64usize, 64usize), (32, 64), (180, 180), (64, 54)] {
            let exp_off = ((200 + ly) * 400 + (200 + lx)) * 4;
            let tpx = tile_px(&tiled, lx, ly);
            for c in 0..4 {
                assert!(
                    exported[exp_off + c].abs_diff(tpx[c]) <= 1,
                    "{mode:?}: WorldRenderer export diverged from tile compositor at ({lx},{ly}) ch {c}: exp={} tile={}",
                    exported[exp_off + c],
                    tpx[c]
                );
            }
        }
    }
}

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

#[test]
fn per_layer_live_compose_with_non_normal_above_layer_matches_static_oracle_on_frame_zero() {
    for above_mode in [LayerBlendMode::Multiply, LayerBlendMode::Overlay, LayerBlendMode::Luminosity, LayerBlendMode::Screen] {
        let mut world = WorldState::new(cid(), owner(0), format!("PerLayerAbove-{above_mode:?}")).unwrap();
        // Layer 0 (below/focus): warm orange base stroke.
        append(
            &mut world,
            0,
            Edit::AddStroke {
                stroke: brush_stroke(1, 0, 0, [0.95, 0.55, 0.15, 1.0], BlendMode::Normal, false, false, vec![[30.0, 64.0], [110.0, 64.0]], 50.0),
            },
        );
        // Layer 1 (above): non-Normal blend mode with cyan-blue stroke overlapping Layer 0.
        update_layer(&mut world, 1, above_mode, 0.85, false);
        append(
            &mut world,
            0,
            Edit::AddStroke { stroke: brush_stroke(2, 0, 1, [0.20, 0.65, 0.90, 1.0], BlendMode::Normal, false, false, vec![[50.0, 40.0], [90.0, 90.0]], 40.0) },
        );
        // Layer 2 (above Layer 1): Normal semi-transparent magenta stroke so above_layers has >1 layer!
        update_layer(&mut world, 2, LayerBlendMode::Normal, 0.60, false);
        append(
            &mut world,
            0,
            Edit::AddStroke { stroke: brush_stroke(3, 0, 2, [0.90, 0.15, 0.70, 1.0], BlendMode::Normal, false, false, vec![[65.0, 35.0], [75.0, 95.0]], 26.0) },
        );

        let index = WorldSceneIndex::new(&world).unwrap();
        let tile = tile_0_0();

        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        mgr.set_scope(ScopeKey::new(1, "https://tbf04.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::new(index.clone()));
        let static_l0 = mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, 0), 0, &mut |_| Ok(None)).unwrap();
        let static_l1 = mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, 1), 0, &mut |_| Ok(None)).unwrap();
        let static_l2 = mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, 2), 0, &mut |_| Ok(None)).unwrap();

        // 1. Live preview stroke drawn on Layer 0 UNDERNEATH non-Normal Layer 1 + Normal Layer 2 — Frame-0 exact!
        let live_stroke = brush_stroke(99, 1, 0, [0.15, 0.85, 0.25, 0.9], BlendMode::Normal, false, false, vec![[40.0, 50.0], [100.0, 80.0]], 24.0);
        let preview = SharedStroke { stroke: live_stroke.clone(), device: dev(1), provenance: None, visible: true, created_revision: 99, changed_revision: 99 };
        let oracle_l0 = compose_tile(&index, tile, std::slice::from_ref(&preview), None, &mut |_| Ok(None));

        let live_l0 = mgr
            .render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, None)], live_stroke.id, 0, std::slice::from_ref(&preview), &mut |_| Ok(None))
            .unwrap();
        let mut layers_l0: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
        layers_l0[0] = live_l0[0].1.rgba8.as_deref();
        layers_l0[1] = static_l1.rgba8.as_deref().map(Vec::as_slice);
        layers_l0[2] = static_l2.rgba8.as_deref().map(Vec::as_slice);
        let flat_l0 = flatten_world_layers(&world, tile, 0, &layers_l0);
        let max_d0 = flat_l0.iter().zip(&oracle_l0).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(max_d0 <= 3, "{above_mode:?}: live L0 + per-layer flatten diverged from oracle by {max_d0}/255");

        // 2. Live preview stroke drawn directly on non-Normal Layer 1 — Frame-0 exact with zero cold fallback!
        let live_on_l1 = brush_stroke(100, 1, 1, [0.9, 0.8, 0.1, 1.0], BlendMode::Normal, false, false, vec![[50.0, 60.0], [85.0, 60.0]], 20.0);
        let preview_l1 =
            SharedStroke { stroke: live_on_l1.clone(), device: dev(1), provenance: None, visible: true, created_revision: 100, changed_revision: 100 };
        let oracle_l1 = compose_tile(&index, tile, std::slice::from_ref(&preview_l1), None, &mut |_| Ok(None));

        let live_l1 = mgr
            .render_live_layer_tiles_nonblocking(1, &[(tile, 0, false, None)], live_on_l1.id, 0, std::slice::from_ref(&preview_l1), &mut |_| Ok(None))
            .unwrap();
        let mut layers_l1: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
        layers_l1[0] = static_l0.rgba8.as_deref().map(Vec::as_slice);
        layers_l1[1] = live_l1[0].1.rgba8.as_deref();
        layers_l1[2] = static_l2.rgba8.as_deref().map(Vec::as_slice);
        let flat_l1 = flatten_world_layers(&world, tile, 0, &layers_l1);
        let max_d1 = flat_l1.iter().zip(&oracle_l1).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(max_d1 <= 3, "{above_mode:?}: live L1 + per-layer flatten diverged from oracle by {max_d1}/255");
    }
}

#[test]
fn preserve_alpha_clips_brush_legacy_fill_blend_media_smudge_and_survives_lock_alpha_toggles() {
    let mut world = WorldState::new(cid(), owner(0), "PreserveAlphaAllTools".into()).unwrap();
    let tile = tile_0_0();
    let view = view_256();

    // Step 1: Paint a semi-transparent (alpha = 0.5) red circle centered at (64, 64), radius ~20 on Layer 0
    //         while `lock_alpha == false`.
    append(&mut world, 0, Edit::AddStroke { stroke: brush_stroke(1, 0, 0, [1.0, 0.0, 0.0, 0.5], BlendMode::Normal, false, false, vec![[64.0, 64.0]], 40.0) });
    let idx_initial = WorldSceneIndex::new(&world).unwrap();
    let hash_unlocked = idx_initial.layer_tile_content_hash(LayerTileKey::new(tile, 0), &idx_initial.query_tile_layer(tile, 0));
    let initial_tile = compose_tile(&idx_initial, tile, &[], None, &mut |_| Ok(None));

    // Step 2: Toggle `lock_alpha = true`.
    //         - Must NOT change `layer_tile_content_hash` (zero tile invalidation).
    //         - `apply_accepted` must return an empty `SceneDirtyDelta`.
    //         - Must NOT erase the prior stroke!
    let mut idx_inc = idx_initial.clone();
    let lock_op = update_layer(&mut world, 0, LayerBlendMode::Normal, 1.0, true);
    let lock_dirty = idx_inc.apply_accepted(&lock_op).unwrap();
    assert!(lock_dirty.is_empty(), "toggling lock_alpha alone must not invalidate tiles");
    assert_eq!(
        idx_inc.layer_tile_content_hash(LayerTileKey::new(tile, 0), &idx_inc.query_tile_layer(tile, 0)),
        hash_unlocked,
        "layer_tile_content_hash must omit lock_alpha"
    );
    let after_lock_tile = compose_tile(&idx_inc, tile, &[], None, &mut |_| Ok(None));
    assert_eq!(after_lock_tile, initial_tile, "toggling lock_alpha ON must never erase prior strokes");

    // Step 3: While `lock_alpha == true`, paint:
    //   (a) Normal brush stroke with `preserve_alpha = true` crossing from empty (20, 64) across red (64, 64) to empty (110, 64).
    //   (b) Non-Normal `BrushBlendMode::Multiply` brush stroke with `preserve_alpha = true` over the same band.
    //   (c) `behind = true` brush stroke with `preserve_alpha = true` (must be a complete no-op!).
    //   (d) Legacy stroke (`brush: None`) with `preserve_alpha = true` crossing (20, 72)..(110, 72).
    //   (e) `PatchKind::Fill` with `preserve_alpha = true` covering (20..110, 52..60).
    //   (f) `MediaPlacement` with `preserve_alpha = true` covering (20..110, 74..80).
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(2, 0, 0, [0.0, 0.0, 1.0, 1.0], BlendMode::Normal, false, true, vec![[20.0, 64.0], [110.0, 64.0]], 12.0) },
    );
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(3, 0, 0, [0.5, 1.0, 0.5, 1.0], BlendMode::Multiply, false, true, vec![[20.0, 64.0], [110.0, 64.0]], 8.0) },
    );
    let idx_before_behind = WorldSceneIndex::new(&world).unwrap();
    let tile_before_behind = compose_tile(&idx_before_behind, tile, &[], None, &mut |_| Ok(None));
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(4, 0, 0, [0.0, 1.0, 0.0, 1.0], BlendMode::Normal, true, true, vec![[20.0, 64.0], [110.0, 64.0]], 30.0) },
    );
    let idx_after_behind = WorldSceneIndex::new(&world).unwrap();
    let tile_after_behind = compose_tile(&idx_after_behind, tile, &[], None, &mut |_| Ok(None));
    assert_eq!(tile_after_behind, tile_before_behind, "behind brush with preserve_alpha=true must be a complete no-op");

    append(&mut world, 0, Edit::AddStroke { stroke: legacy_stroke(5, 0, 0, [0.0, 1.0, 0.0, 1.0], true, vec![[20.0, 72.0], [110.0, 72.0]], 6.0) });

    // Fill patch with preserve_alpha = true covering logical [20..110, 52..60] (screen [148..238, 180..188]).
    let fill_w = 90u32;
    let fill_h = 8u32;
    let fill_mask = vec![255u8; (fill_w * fill_h) as usize];
    let (fill_patch, fill_blobs) = build_fill_patch_with_preserve_alpha(
        PatchId::new(&hex(10)).unwrap(),
        cid(),
        owner(0),
        0,
        Srgba { rgba: [0.0, 1.0, 0.0, 1.0] },
        &view,
        [0, 0],
        [148, 180, 148 + fill_w, 180 + fill_h],
        &fill_mask,
        true,
    )
    .unwrap();
    assert!(fill_patch.preserve_alpha);
    let fill_mask_hash = fill_blobs[0].0;
    let fill_mask_png = fill_blobs[0].1.clone();
    let fill_gray = Arc::new(GrayFrame { width: fill_w, height: fill_h, gray: fill_mask });
    append(&mut world, 0, Edit::AddPatch { patch: Box::new(fill_patch) });

    // Media placement with preserve_alpha = true covering logical [20..110, 74..80].
    let media_rgba = [20u8, 220, 220, 255].repeat(4);
    let (media_png, media_hash) = encode_rgba8_png(&media_rgba, 2, 2).unwrap();
    let media_frame_arc = Arc::new(RgbaFrame { width: 2, height: 2, rgba: media_rgba });
    let media = MediaPlacement {
        id: MediaId::new(&hex(20)).unwrap(),
        canvas: cid(),
        owner: owner(0),
        layer: 0,
        anchor: RegionKey::default(),
        offset: [20.0, 74.0],
        width: 90.0,
        height: 6.0,
        frames: vec![MediaFrame { hash: media_hash, byte_len: media_png.len() as u64, width: 2, height: 2, duration_ms: 100 }],
        looping: false,
        provenance: Provenance {
            source: MediaSource::Gallery { entry: SourceId::new(&hex(21)).unwrap(), room: None, game: None, chain: 0, frame: None },
            source_revision: 1,
            artifact_hash: media_hash,
            authors: vec![Credit { profile: owner(0), label: "A0".into() }],
        },
        preserve_alpha: true,
    };
    append(&mut world, 0, Edit::PlaceMedia { media: Box::new(media) });

    // Blend patch with preserve_alpha = true covering logical [20..110, 58..68] (screen [148..238, 186..196]).
    let blend_w = 90u32;
    let blend_h = 10u32;
    let blend_rgba = [240u8, 220, 20, 255].repeat((blend_w * blend_h) as usize);
    let blend_mask = vec![255u8; (blend_w * blend_h) as usize];
    let (blend_rgba_png, blend_rgba_hash) = encode_rgba8_png(&blend_rgba, blend_w, blend_h).unwrap();
    let (blend_mask_png, blend_mask_hash) = encode_gray8_png(&blend_mask, blend_w, blend_h).unwrap();
    let blend_rgba_frame = Arc::new(RgbaFrame { width: blend_w, height: blend_h, rgba: blend_rgba });
    let blend_mask_frame = Arc::new(GrayFrame { width: blend_w, height: blend_h, gray: blend_mask });
    let blend_patch = RasterPatch {
        id: PatchId::new(&hex(30)).unwrap(),
        canvas: cid(),
        owner: owner(0),
        layer: 0,
        anchor: RegionKey::default(),
        offset: [20.0, 58.0],
        width: 90.0,
        height: 10.0,
        pixel_w: blend_w,
        pixel_h: blend_h,
        kind: PatchKind::Blend {
            asset: blend_rgba_hash,
            byte_len: blend_rgba_png.len() as u64,
            mask_asset: blend_mask_hash,
            mask_byte_len: blend_mask_png.len() as u64,
        },
        preserve_alpha: true,
    };
    append(&mut world, 0, Edit::AddPatch { patch: Box::new(blend_patch) });

    let lookup = |hash: AssetHash, role: PatchAssetRole| -> photocraft_engine::Result<Option<DecodedPatchAsset>> {
        if hash == fill_mask_hash && role == PatchAssetRole::Gray8 {
            Ok(Some(DecodedPatchAsset::Gray(Arc::clone(&fill_gray))))
        } else if hash == blend_rgba_hash && role == PatchAssetRole::Rgba8 {
            Ok(Some(DecodedPatchAsset::Rgba(Arc::clone(&blend_rgba_frame))))
        } else if hash == blend_mask_hash && role == PatchAssetRole::Gray8 {
            Ok(Some(DecodedPatchAsset::Gray(Arc::clone(&blend_mask_frame))))
        } else {
            Ok(None)
        }
    };
    let mut resolve_tile_media = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> {
        if frame.hash == media_hash { Ok(Some(Arc::clone(&media_frame_arc))) } else { Ok(None) }
    };
    let mut resolve_export_bytes = |frame: &MediaFrame| -> photocraft_engine::Result<Vec<u8>> {
        if frame.hash == media_hash {
            Ok(media_png.clone())
        } else if frame.hash == fill_mask_hash {
            Ok(fill_mask_png.clone())
        } else if frame.hash == blend_rgba_hash {
            Ok(blend_rgba_png.clone())
        } else if frame.hash == blend_mask_hash {
            Ok(blend_mask_png.clone())
        } else {
            Err(photocraft_engine::EngineError::Other("unexpected asset".into()))
        }
    };

    let idx_locked = WorldSceneIndex::new(&world).unwrap();
    let locked_tile = compose_tile(&idx_locked, tile, &[], Some(&lookup), &mut resolve_tile_media);

    // Every pixel outside the original red circle (e.g. x=24, x=104 across y=54, 64, 72, 76) MUST remain pure white!
    for y in [55usize, 64, 72, 76] {
        for x in [24usize, 104] {
            assert_eq!(tile_px(&locked_tile, x, y), [255, 255, 255, 255], "preserve_alpha bled into transparent pixel at ({x},{y})");
        }
    }
    // Inside the original 50%-alpha circle:
    // - (64, 56): covered by opaque green Fill with preserve_alpha -> 50% green over white paper => (~128, 255, ~128).
    let fill_inside = tile_px(&locked_tile, 64, 56);
    assert!(
        fill_inside[1] > 240 && fill_inside[0] >= 118 && fill_inside[0] <= 138 && fill_inside[2] >= 118 && fill_inside[2] <= 138,
        "preserve_alpha Fill must preserve 50% backdrop alpha, got {fill_inside:?}"
    );
    // - (64, 64): covered by yellow Blend patch with preserve_alpha -> preserves 50% alpha (blended yellow over white => high R & G, ~138 B).
    let blend_inside = tile_px(&locked_tile, 64, 64);
    assert!(
        blend_inside[0] > 235 && blend_inside[1] > 225 && blend_inside[2] >= 120 && blend_inside[2] <= 150,
        "preserve_alpha Blend patch must preserve 50% backdrop alpha, got {blend_inside:?}"
    );
    // - (64, 72): covered by green legacy stroke with preserve_alpha -> preserves 50% alpha (~128, 255, ~128).
    let legacy_inside = tile_px(&locked_tile, 64, 72);
    assert!(
        legacy_inside[1] > 240 && legacy_inside[0] >= 118 && legacy_inside[0] <= 138,
        "preserve_alpha legacy stroke must preserve 50% backdrop alpha, got {legacy_inside:?}"
    );
    // - (64, 76): covered by cyan media with preserve_alpha -> preserves 50% alpha!
    let media_inside = tile_px(&locked_tile, 64, 76);
    assert!(
        media_inside[1] > 220 && media_inside[2] > 220 && media_inside[0] >= 120 && media_inside[0] <= 155,
        "preserve_alpha media must preserve 50% backdrop alpha, got {media_inside:?}"
    );

    // WorldRenderer export MUST match tile compositor across all clipped & interior points!
    let exported = rgba8(&render_view(&world, &view, 0, &mut resolve_export_bytes).unwrap()).unwrap();
    for (lx, ly) in [(24usize, 55usize), (24, 64), (24, 72), (24, 76), (64, 56), (64, 64), (64, 72), (64, 76)] {
        let exp_off = ((128 + ly) * 256 + (128 + lx)) * 4;
        let tpx = tile_px(&locked_tile, lx, ly);
        for c in 0..4 {
            assert!(
                exported[exp_off + c].abs_diff(tpx[c]) <= 2,
                "export vs tile mismatch at ({lx},{ly}) ch {c}: exp={} tile={}",
                exported[exp_off + c],
                tpx[c]
            );
        }
    }

    // Step 4: Toggle `lock_alpha` back OFF -> MUST NOT unclip any prior `preserve_alpha = true` objects!
    update_layer(&mut world, 0, LayerBlendMode::Normal, 1.0, false);
    let idx_unlocked_again = WorldSceneIndex::new(&world).unwrap();
    let after_unlock_tile = compose_tile(&idx_unlocked_again, tile, &[], Some(&lookup), &mut resolve_tile_media);
    assert_eq!(after_unlock_tile, locked_tile, "toggling lock_alpha OFF must NEVER unclip prior preserve_alpha objects");

    // Step 5: Verify `AsyncWorldBlender` reads `world.layers[layer].lock_alpha` internally and stamps `patch.preserve_alpha = true`,
    //         while keeping transparent pixels untouched.
    update_layer(&mut world, 0, LayerBlendMode::Normal, 1.0, true);
    let mut blend_brush = BrushSettings { size: 20.0, hardness: 0.6, spacing: 0.15, opacity: 1.0, flow: 1.0, ..Default::default() };
    blend_brush.smoothing.enabled = false;
    let smudge =
        SmudgeSettings { mode: SmudgeMode::Dulling, smudge_length: 0.85, smudge_radius: 0.35, color_rate: 0.0, blur_strength: None, sample_all_layers: false };
    let blender_index = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let media_png_c = media_png.clone();
    let fill_mask_png_c = fill_mask_png.clone();
    let blend_rgba_png_c = blend_rgba_png.clone();
    let blend_mask_png_c = blend_mask_png.clone();
    let worker = AsyncWorldBlender::start(AsyncBlenderRequest {
        index: blender_index,
        view: view.clone(),
        pixels_per_point: 1.0,
        layer: 0,
        hidden_layers: 0,
        elapsed_ms: 0,
        brush: blend_brush.clone(),
        smudge,
        fg_color: [0.0; 4],
        resolve_asset: Arc::new(move |frame| {
            if frame.hash == media_hash {
                Ok(media_png_c.clone())
            } else if frame.hash == fill_mask_hash {
                Ok(fill_mask_png_c.clone())
            } else if frame.hash == blend_rgba_hash {
                Ok(blend_rgba_png_c.clone())
            } else if frame.hash == blend_mask_hash {
                Ok(blend_mask_png_c.clone())
            } else {
                Err(photocraft_engine::EngineError::Other("unexpected asset".into()))
            }
        }),
    })
    .unwrap();
    // Drag from empty screen (152, 192) across circle center (192, 192) to empty (232, 192).
    let pts: Vec<StrokePoint> = (0..=16).map(|i| StrokePoint::new(152.0 + i as f64 * 5.0, 192.0, 1.0)).collect();
    assert!(worker.push_screen_points(&pts));
    let finished = worker.finish(PatchId::new(&hex(40)).unwrap(), cid(), owner(0)).unwrap().expect("blender must produce patch on inked circle");
    assert!(finished.patch.preserve_alpha, "AsyncWorldBlender must read world.layers[layer].lock_alpha and stamp patch.preserve_alpha = true");

    // Also verify WorldBlenderSession::with_lock_alpha on empty buffer produces None (no bleed).
    let empty_buf = vec![[0.0f32; 4]; 64 * 64];
    let small_view = Viewport { camera: coordinates::home(cid()), width: 64, height: 64 };
    let mut sess =
        WorldBlenderSession::new(0, small_view, [0, 0], 64, 64, empty_buf, &blend_brush, smudge, [1.0, 0.0, 0.0, 1.0]).unwrap().with_lock_alpha(true);
    assert!(sess.push_capture_points(&[StrokePoint::new(16.0, 32.0, 1.0), StrokePoint::new(48.0, 32.0, 1.0)]).is_none());
    assert!(sess.finish(PatchId::new(&hex(41)).unwrap(), cid(), owner(0)).unwrap().is_none());

    // Step 6: Per-layer live brush with `preserve_alpha = true` operates directly on Layer 0's isolated
    //         transparent premul RGBA8 tile on Frame 0 (zero cold fallback, zero bleed into transparent pixels!).
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let idx_live = Arc::new(WorldSceneIndex::new(&world).unwrap());
    mgr.set_scope(ScopeKey::new(2, "https://tbf04-alpha.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx_live));
    mgr.register_media_frame(media_hash, Arc::clone(&media_frame_arc));
    mgr.register_decoded_patch_frames(blend_rgba_hash, Arc::clone(&blend_rgba_frame), Some(blend_mask_hash), Some(Arc::clone(&blend_mask_frame)));
    mgr.register_decoded_patch_frames(
        fill_mask_hash,
        Arc::new(RgbaFrame { width: 1, height: 1, rgba: vec![0; 4] }),
        Some(fill_mask_hash),
        Some(Arc::clone(&fill_gray)),
    );
    let static_base = mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, 0), 0, &mut resolve_tile_media).unwrap();
    assert_eq!(static_base.pending_assets, 0, "static base must have all assets resolved and be cached");
    let static_rgba = static_base.rgba8.as_ref().expect("Layer 0 must be non-empty");

    let live_locked = brush_stroke(120, 1, 0, [0.9, 0.1, 0.9, 1.0], BlendMode::Normal, false, true, vec![[20.0, 64.0], [110.0, 64.0]], 24.0);
    let live_preview =
        SharedStroke { stroke: live_locked.clone(), device: dev(1), provenance: None, visible: true, created_revision: 120, changed_revision: 120 };
    let live_alpha = mgr
        .render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, None)], live_locked.id, 0, std::slice::from_ref(&live_preview), &mut resolve_tile_media)
        .unwrap();
    let live_rgba = live_alpha[0].1.rgba8.as_deref().expect("alpha-locked live stroke on inked circle must stay non-empty");
    assert_eq!(tile_px(live_rgba, 24, 64), [0, 0, 0, 0], "live preserve_alpha must not bleed into transparent left side");
    assert_eq!(tile_px(live_rgba, 104, 64), [0, 0, 0, 0], "live preserve_alpha must not bleed into transparent right side");
    assert_eq!(tile_px(live_rgba, 64, 64)[3], tile_px(static_rgba, 64, 64)[3], "live preserve_alpha must keep exact backdrop alpha at circle center");
    let oracle_live = compose_tile(&idx_live, tile, std::slice::from_ref(&live_preview), Some(&lookup), &mut resolve_tile_media);
    let mut layer_slices: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
    layer_slices[0] = Some(live_rgba);
    let flat_live = flatten_world_layers(&world, tile, 0, &layer_slices);
    let max_d = flat_live.iter().zip(&oracle_live).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
    assert!(max_d <= 2, "live preserve_alpha per-layer flatten diverged from oracle by {max_d}/255");
}

#[test]
fn flood_fill_on_alpha_locked_layer_rejects_empty_pixel_and_clips_tight_bbox() {
    let mut world = WorldState::new(cid(), owner(0), "FloodFillAlphaLock".into()).unwrap();
    // Layer 0: solid white square [32..64, 32..64] centered around logical (0, 0) (screen (64, 64) in 128x128 view)
    //          plus Layer 1: dark border line around it; Layer 0 has `lock_alpha = true`.
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(1, 0, 0, [1.0, 0.0, 0.0, 1.0], BlendMode::Normal, false, false, vec![[-10.0, 0.0], [10.0, 0.0]], 30.0) },
    );
    update_layer(&mut world, 0, LayerBlendMode::Normal, 1.0, true);

    let view = Viewport { camera: coordinates::home(cid()), width: 128, height: 128 };
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let mut no_media = |_: &MediaFrame| Err(photocraft_engine::EngineError::Other("unexpected media".into()));

    // 1. Clicking an empty transparent pixel on Layer 0 (10, 10) MUST return the exact alpha-lock error
    //    for both `sample_all_layers = false` and `sample_all_layers = true`!
    for sample_all_layers in [false, true] {
        let err = flood_fill_world_layer(
            &mut renderer,
            PatchId::new(&hex(50)).unwrap(),
            owner(0),
            0,
            0,
            &view,
            10,
            10,
            Srgba { rgba: [0.0, 0.0, 1.0, 1.0] },
            FloodFillOptions::for_sample_mode(sample_all_layers),
            &mut no_media,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("Transparent pixels are locked on this layer"),
            "sample_all_layers={sample_all_layers}: expected transparent-pixel lock error, got {err}"
        );
    }

    // 2. Clicking inside the inked red shape (64, 64) MUST succeed, keep bbox tight (no expand bleed into
    //    transparent pixels), and stamp `patch.preserve_alpha == true`!
    let ((patch, _blobs), bbox, w, h) = flood_fill_world_layer(
        &mut renderer,
        PatchId::new(&hex(51)).unwrap(),
        owner(0),
        0,
        0,
        &view,
        64,
        64,
        Srgba { rgba: [0.0, 0.8, 0.2, 1.0] },
        FloodFillOptions { tolerance: 32, anti_alias: true, expand: 2, sample_all_layers: true },
        &mut no_media,
    )
    .unwrap()
    .expect("clicking inked pixel on alpha-locked layer must fill");
    assert!(patch.preserve_alpha, "flood fill on alpha-locked layer must stamp patch.preserve_alpha = true");
    assert!(w > 0 && h > 0 && bbox[0] >= 35 && bbox[2] <= 95, "bbox must stay tightly clipped to inked shape: {bbox:?}");

    // 3. Direct unit check: `flood_fill_rgba8_with_alpha_lock` on a white shape over white paper
    //    (`sample_all_layers == true`) stops cleanly at Layer L alpha == 0 instead of leaking as `Unclosed`!
    let sw = 20u32;
    let sh = 20u32;
    let all_white = [255u8, 255, 255, 255].repeat((sw * sh) as usize);
    let mut layer_l = vec![0u8; (sw * sh * 4) as usize];
    for y in 6..14 {
        for x in 6..14 {
            let off = ((y * sw + x) * 4) as usize;
            layer_l[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    let out = flood_fill_rgba8_with_alpha_lock(
        &all_white,
        Some(&layer_l),
        sw,
        sh,
        10,
        10,
        FloodFillOptions { tolerance: 32, anti_alias: true, expand: 2, sample_all_layers: true },
        true,
    )
    .unwrap();
    let FloodFillOutcome::Filled { bbox: b, mask_gray8, width: mw, height: mh } = out else {
        panic!("white shape on alpha-locked layer must stay bounded by Layer L alpha, got {out:?}");
    };
    assert_eq!(b, [6, 6, 14, 14], "expand=2 + AA must be multiplied by Layer L alpha to keep bbox tight");
    assert_eq!((mw, mh), (8, 8));
    assert!(mask_gray8.iter().all(|&v| v == 255));
}

#[test]
fn blend_mode_opacity_and_reorder_trigger_zero_tile_invalidations_and_zero_bakes() {
    let mut world = WorldState::new(cid(), owner(0), "BlendZeroBake".into()).unwrap();
    append(&mut world, 0, Edit::AddStroke { stroke: brush_stroke(1, 0, 0, [0.9, 0.3, 0.2, 1.0], BlendMode::Normal, false, false, vec![[60.0, 60.0]], 30.0) });
    append(&mut world, 0, Edit::AddStroke { stroke: brush_stroke(2, 0, 1, [0.2, 0.5, 0.9, 1.0], BlendMode::Normal, false, false, vec![[60.0, 60.0]], 30.0) });
    let mut idx = WorldSceneIndex::new(&world).unwrap();
    let tile = tile_0_0();
    let k0 = LayerTileKey::new(tile, 0);
    let k1 = LayerTileKey::new(tile, 1);
    let h0_before = idx.layer_tile_content_hash(k0, &idx.query_tile_layer(tile, 0));
    let h1_before = idx.layer_tile_content_hash(k1, &idx.query_tile_layer(tile, 1));

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(3, "https://tbf04-zero.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::new(idx.clone()));
    let c0 = mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap();
    let c1 = mgr.render_static_layer_tile_blocking(k1, 0, &mut |_| Ok(None)).unwrap();
    let bakes_initial = mgr.stats().static_tiles_baked_total;
    assert_eq!(bakes_initial, 2);

    // Changing blend_mode and opacity MUST emit empty SceneDirtyDelta and trigger ZERO re-bakes.
    let op = update_layer(&mut world, 1, LayerBlendMode::Multiply, 0.65, false);
    let dirty = idx.apply_accepted(&op).unwrap();
    assert!(dirty.is_empty(), "changing layer blend_mode/opacity must emit empty SceneDirtyDelta");
    assert_eq!(idx.layer_tile_content_hash(k0, &idx.query_tile_layer(tile, 0)), h0_before);
    assert_eq!(idx.layer_tile_content_hash(k1, &idx.query_tile_layer(tile, 1)), h1_before);
    mgr.update_scene(Arc::new(idx.clone()), &dirty);
    assert!(mgr.get_valid_layer_tile(k0).is_some());
    assert!(mgr.get_valid_layer_tile(k1).is_some());
    assert_eq!(mgr.stats().static_tiles_baked_total, bakes_initial);

    let mut slices: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
    slices[0] = c0.rgba8.as_deref().map(Vec::as_slice);
    slices[1] = c1.rgba8.as_deref().map(Vec::as_slice);
    let flat_mul = flatten_world_layers(&world, tile, 0, &slices);
    let oracle_mul = compose_tile(&idx, tile, &[], None, &mut |_| Ok(None));
    let max_d = flat_mul.iter().zip(&oracle_mul).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
    assert!(max_d <= 2, "flattened cached tiles with Multiply diverged from oracle by {max_d}/255");

    // Reordering layers MUST also emit empty SceneDirtyDelta and trigger ZERO re-bakes.
    let lr = world.layers_revision;
    let reorder_op = append(&mut world, 0, Edit::ReorderLayers { order: [1, 0, 2, 3, 4, 5, 6, 7], expected_revision: lr });
    let reorder_dirty = idx.apply_accepted(&reorder_op).unwrap();
    assert!(reorder_dirty.is_empty(), "ReorderLayers must emit empty SceneDirtyDelta");
    mgr.update_scene(Arc::new(idx.clone()), &reorder_dirty);
    assert!(mgr.get_valid_layer_tile(k0).is_some());
    assert!(mgr.get_valid_layer_tile(k1).is_some());
    assert_eq!(mgr.stats().static_tiles_baked_total, bakes_initial);
    let flat_reordered = flatten_world_layers(&world, tile, 0, &slices);
    let oracle_reordered = compose_tile(&idx, tile, &[], None, &mut |_| Ok(None));
    let max_d_reordered = flat_reordered.iter().zip(&oracle_reordered).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
    assert!(max_d_reordered <= 2, "flattened cached tiles after ReorderLayers diverged from oracle by {max_d_reordered}/255");
}
