use super::super::index::WorldSceneIndex;
use super::*;
use photocraft_color::BlendMode;
use photocraft_paint::presets;
use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState};
use photocraft_scene::spatial::{TILE_APRON, TileKey, select_target_lod};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates};

use crate::world_brush::to_stroke_brush;

fn hex(n: u128) -> String {
    format!("{n:032x}")
}
fn cid() -> CanvasId {
    CanvasId::new(&hex(1)).unwrap()
}
fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(10 + n)).unwrap()
}
fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex(100 + n)).unwrap()
}
fn append(world: &mut WorldState, writer: u128, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(writer)).unwrap();
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex(20_000 + u128::from(rev))).unwrap(),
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
fn brush_stroke(id: u128, writer: u128, layer: u8, color: [f32; 4], erase: bool, mode: BlendMode, pts: Vec<[f64; 2]>, width: f32) -> Stroke {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = width;
    b.color = [color[0], color[1], color[2], 1.0];
    b.opacity = color[3];
    b.erase = erase;
    b.mode = mode;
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
        erase: b.erase,
        brush: Some(Box::new(sb)),
        samples: None,
        preserve_alpha: false,
    }
}
fn tile_px(rgba8: &[u8], lx: usize, ly: usize) -> [u8; 4] {
    let px = lx + TILE_APRON as usize;
    let py = ly + TILE_APRON as usize;
    let off = (py * SIDE + px) * 4;
    [rgba8[off], rgba8[off + 1], rgba8[off + 2], rgba8[off + 3]]
}

#[test]
fn multi_author_chronological_order_and_shared_eraser_undo_restore() {
    for (first_dev, second_dev) in [(1u128, 9u128), (9u128, 1u128)] {
        let mut world = WorldState::new(cid(), owner(0), "Shared Paper".into()).unwrap();
        let s1 = brush_stroke(1, first_dev, 0, [1.0, 0.0, 0.0, 0.5], false, BlendMode::Normal, vec![[30.0, 40.0], [70.0, 40.0]], 20.0);
        let s2 = brush_stroke(2, second_dev, 0, [0.0, 0.0, 1.0, 0.5], false, BlendMode::Normal, vec![[50.0, 20.0], [50.0, 60.0]], 20.0);
        let erase_id = StrokeId::new(&hex(3)).unwrap();
        let s3 = brush_stroke(3, first_dev, 0, [0.0, 0.0, 0.0, 1.0], true, BlendMode::Normal, vec![[50.0, 40.0]], 16.0);
        append(&mut world, first_dev, Edit::AddStroke { stroke: s1 });
        append(&mut world, second_dev, Edit::AddStroke { stroke: s2 });
        let idx_before = WorldSceneIndex::new(&world).unwrap();
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let tile = TileKey::new(lod, 0, 0).unwrap();
        let before = compose_world_tile(
            &TileComposeParams {
                index: &idx_before,
                tile,
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            None,
            &mut |_| Ok(None),
        )
        .unwrap();
        let overlap = tile_px(&before.rgba8, 50, 40);
        assert!(overlap[2] > overlap[0], "rev 2 blue must lie over rev 1 red regardless of DeviceId: {overlap:?}");

        append(&mut world, first_dev, Edit::AddStroke { stroke: s3 });
        let idx_erased = WorldSceneIndex::new(&world).unwrap();
        let erased = compose_world_tile(
            &TileComposeParams {
                index: &idx_erased,
                tile,
                scope_gen: 1,
                validated_seq: 2,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            None,
            &mut |_| Ok(None),
        )
        .unwrap();
        assert_eq!(tile_px(&erased.rgba8, 50, 40), [255, 255, 255, 255]);

        append(&mut world, first_dev, Edit::SetStrokeVisible { stroke: erase_id, visible: false });
        let idx_restored = WorldSceneIndex::new(&world).unwrap();
        let restored = compose_world_tile(
            &TileComposeParams {
                index: &idx_restored,
                tile,
                scope_gen: 1,
                validated_seq: 3,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            None,
            &mut |_| Ok(None),
        )
        .unwrap();
        assert_eq!(restored.rgba8, before.rgba8);
    }
}

#[test]
fn blend_patch_mask_weighted_bilinear_avoids_dark_fringe_at_non_unit_zoom() {
    use photocraft_scene::shared::PatchId;
    use photocraft_scene::shared::media::AssetHash;
    use photocraft_scene::shared::patch::{PatchAssetRole, PatchKind, RasterPatch};

    let mut world = WorldState::new(cid(), owner(0), "BlendFringe".into()).unwrap();
    // Draw a uniform bright yellow opaque stroke covering the tile, then apply a uniform bright yellow
    // Blend patch whose left half has mask=255 and right half has mask=0 (untouched [0,0,0,0]) at 1.11x scale.
    let bg = brush_stroke(1, 0, 0, [1.0, 1.0, 0.0, 1.0], false, BlendMode::Normal, vec![[0.0, 50.0], [200.0, 50.0]], 200.0);
    append(&mut world, 0, Edit::AddStroke { stroke: bg });

    let (pw, ph) = (64u32, 64u32);
    let mut rgba = vec![0u8; (pw * ph * 4) as usize];
    let mut mask = vec![0u8; (pw * ph) as usize];
    for y in 0..ph {
        for x in 0..32 {
            let i = (y * pw + x) as usize;
            mask[i] = 255;
            rgba[i * 4..i * 4 + 4].copy_from_slice(&[255, 255, 0, 255]);
        }
    }
    let rgba_hash = AssetHash::new(&format!("{:064x}", 11u128)).unwrap();
    let mask_hash = AssetHash::new(&format!("{:064x}", 12u128)).unwrap();
    // Place patch at 1.11x scale (`width = 64 * 1.11 = 71.04`) so the mask edge lands mid-texel!
    let patch = RasterPatch {
        id: PatchId::new(&hex(55)).unwrap(),
        canvas: cid(),
        owner: owner(0),
        layer: 0,
        anchor: RegionKey::default(),
        offset: [10.0, 10.0],
        width: 71.04,
        height: 71.04,
        pixel_w: pw,
        pixel_h: ph,
        kind: PatchKind::Blend { asset: rgba_hash, byte_len: 100, mask_asset: mask_hash, mask_byte_len: 100 },
        preserve_alpha: false,
    };
    append(&mut world, 0, Edit::AddPatch { patch: Box::new(patch) });

    let idx = WorldSceneIndex::new(&world).unwrap();
    let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();
    let rgba_frame = Arc::new(RgbaFrame { width: pw, height: ph, rgba });
    let gray_frame = Arc::new(GrayFrame { width: pw, height: ph, gray: mask });
    let lookup = |hash: AssetHash, role: PatchAssetRole| -> crate::Result<Option<DecodedPatchAsset>> {
        if hash == rgba_hash && role == PatchAssetRole::Rgba8 {
            Ok(Some(DecodedPatchAsset::Rgba(Arc::clone(&rgba_frame))))
        } else if hash == mask_hash && role == PatchAssetRole::Gray8 {
            Ok(Some(DecodedPatchAsset::Gray(Arc::clone(&gray_frame))))
        } else {
            Ok(None)
        }
    };
    let composed = compose_world_tile(
        &TileComposeParams {
            index: &idx,
            tile,
            scope_gen: 1,
            validated_seq: 1,
            elapsed_ms: 0,
            hidden_layers: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: Some(&lookup),
            allow_parallel_brush: false,
            cancel: None,
        },
        None,
        &mut |_| Ok(None),
    )
    .unwrap();

    // Scan horizontally right across the mask edge (around x = 10 + 32*1.11 ≈ 45.5): zero dark drop!
    for x in 15..75 {
        let p = tile_px(&composed.rgba8, x, 45);
        assert!(p[0] >= 253 && p[1] >= 253 && p[2] <= 2 && p[3] == 255, "dark fringe at x={x}: {p:?}");
    }
}

#[test]
fn world_blender_sync_live_rect_matches_extract_blend_patch_at_low_alpha() {
    use crate::world_blender::WorldBlenderSession;
    use photocraft_paint::{BrushSettings, SmudgeMode, SmudgeSettings, StrokePoint};
    use photocraft_scene::shared::PatchId;

    let view = Viewport { camera: coordinates::home(cid()), width: 64, height: 64 };
    // Start with a colored gradient buffer so un-lerp vs patch_accum would diverge on low-alpha dabs.
    let mut initial = vec![[0.0f32; 4]; 64 * 64];
    for y in 0..64 {
        for x in 0..64 {
            let t = x as f32 / 63.0;
            initial[y * 64 + x] = [0.2 + 0.6 * t, 0.7 - 0.5 * t, 0.4, 1.0];
        }
    }
    let mut brush = BrushSettings { size: 24.0, hardness: 0.0, spacing: 0.15, opacity: 0.6, flow: 0.08, ..Default::default() };
    brush.smoothing.enabled = false;
    let smudge =
        SmudgeSettings { mode: SmudgeMode::Dulling, smudge_length: 0.85, smudge_radius: 0.25, color_rate: 0.1, blur_strength: None, sample_all_layers: false };
    let mut blender = WorldBlenderSession::new(0, view.clone(), [0, 0], 64, 64, initial, &brush, smudge, [0.9, 0.2, 0.3, 1.0]).unwrap();
    blender.push_capture_points(&[StrokePoint::new(16.0, 32.0, 1.0), StrokePoint::new(48.0, 32.0, 1.0)]);

    let live = blender.live_preview();
    let live_premul = live.premul_rgba.to_vec();
    let live_mask = live.mask.to_vec();

    let (patch, blobs) = blender.finish(PatchId::new(&hex(77)).unwrap(), cid(), owner(0)).unwrap().expect("extracted patch");
    let (_, rgba_png) = &blobs[0];
    let (_, mask_png) = &blobs[1];
    let DecodedPatchAsset::Rgba(rgba_f) =
        decode_patch_asset_png(rgba_png, patch.pixel_w, patch.pixel_h, photocraft_scene::shared::PatchAssetRole::Rgba8).unwrap()
    else {
        panic!("expected rgba");
    };
    let DecodedPatchAsset::Gray(mask_f) =
        decode_patch_asset_png(mask_png, patch.pixel_w, patch.pixel_h, photocraft_scene::shared::PatchAssetRole::Gray8).unwrap()
    else {
        panic!("expected gray");
    };

    // Map patch crop back to capture coordinates via `coordinates::point_to_screen`.
    let origin_pt = photocraft_scene::coordinates::point(&patch.anchor, patch.offset).unwrap();
    let [sx0, sy0] = photocraft_scene::coordinates::point_to_screen(&view, origin_pt).unwrap();
    let x0 = sx0.round() as usize;
    let y0 = sy0.round() as usize;
    let mut checked_low_alpha = 0usize;
    for py in 0..patch.pixel_h as usize {
        for px in 0..patch.pixel_w as usize {
            let pi = py * patch.pixel_w as usize + px;
            let ci = (y0 + py) * 64 + (x0 + px);
            let m_live_u8 = (live_mask[ci].clamp(0.0, 1.0) * 255.0).round() as u8;
            assert!(m_live_u8.abs_diff(mask_f.gray[pi]) <= 1, "mask diverged at ({px},{py}): live={m_live_u8} vs extracted={}", mask_f.gray[pi]);
            if mask_f.gray[pi] > 0 {
                if mask_f.gray[pi] <= 12 {
                    checked_low_alpha += 1;
                }
                for ch in 0..4 {
                    let live_u8 = (live_premul[ci][ch].clamp(0.0, 1.0) * 255.0).round() as u8;
                    let ext_u8 = rgba_f.rgba[pi * 4 + ch];
                    assert!(live_u8.abs_diff(ext_u8) <= 2, "premul ch {ch} diverged at ({px},{py}) mask={}: live={live_u8} vs ext={ext_u8}", mask_f.gray[pi]);
                }
            }
        }
    }
    assert!(checked_low_alpha > 0, "test must exercise low-alpha soft dab fringe pixels");
}

#[test]
fn live_blend_cold_split_bands_renders_preview_immediately() {
    let mut world = WorldState::new(cid(), owner(0), "ColdLiveBlend".into()).unwrap();
    // Layer 0: committed red stroke around (40, 40); Layer 1: committed blue stroke elsewhere so
    // split-band isolation is required around focus Layer 0.
    let s0 = brush_stroke(1, 0, 0, [1.0, 0.0, 0.0, 1.0], false, BlendMode::Normal, vec![[20.0, 40.0], [60.0, 40.0]], 24.0);
    let s1 = brush_stroke(2, 0, 1, [0.0, 0.0, 1.0, 1.0], false, BlendMode::Normal, vec![[120.0, 120.0], [160.0, 120.0]], 24.0);
    append(&mut world, 0, Edit::AddStroke { stroke: s0 });
    append(&mut world, 0, Edit::AddStroke { stroke: s1 });

    let idx = WorldSceneIndex::new(&world).unwrap();
    let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();

    // Base static tile before live blend.
    let base_res = compose_world_tile(
        &TileComposeParams {
            index: &idx,
            tile,
            scope_gen: 1,
            validated_seq: world.revision,
            elapsed_ms: 0,
            hidden_layers: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: None,
        },
        None,
        &mut |_| Ok(None),
    )
    .unwrap();

    // Active green live blend preview over an empty area (70..90, 70..90) on Layer 0.
    let (pw, ph) = (32u32, 32u32);
    let premul_rgba = vec![[0.0f32, 0.85, 0.15, 1.0]; (pw * ph) as usize];
    let mask = vec![1.0f32; (pw * ph) as usize];
    let p0 = coordinates::point(&RegionKey::default(), [68.0, 68.0]).unwrap();
    let p1 = coordinates::point(&RegionKey::default(), [100.0, 100.0]).unwrap();
    let live_blend = LiveBlendPreview {
        layer: 0,
        world_rect: WorldRect::new(p0.x.0, p0.y.0, p1.x.0, p1.y.0),
        pixel_w: pw,
        pixel_h: ph,
        premul_rgba: &premul_rgba,
        mask: &mask,
    };

    // Cold split cache (64 MiB capacity, 0 entries warmed).
    let split_cache = std::sync::Mutex::new(DynamicSplitCache::new(64 * 1024 * 1024));
    let params = TileComposeParams {
        index: &idx,
        tile,
        scope_gen: 1,
        validated_seq: world.revision,
        elapsed_ms: 0,
        hidden_layers: 0,
        previews: &[],
        live_brush: None,
        live_blend: Some(live_blend),
        patch_assets: None,
        allow_parallel_brush: false,
        cancel: None,
    };
    let base = LiveColdBase { rgba8: Some(&base_res.rgba8), is_exact_anim: true, is_exact_static: true };
    let dummy_stroke_id = StrokeId::new(&hex(999)).unwrap();
    let cold_res = compose_world_tile_nonblocking_live(&params, dummy_stroke_id, base, &split_cache, &mut |_| Ok(None)).unwrap();

    assert!(cold_res.used_cold_split_fallback, "cold cache must flag fallback so WarmSplitBands schedules");
    assert_eq!(cold_res.rendered_objects, 1);
    let px_cold = tile_px(&cold_res.rgba8, 84, 84);
    assert!(px_cold[1] > 200 && px_cold[0] < 10 && px_cold[3] == 255, "cold fallback must render live blend immediately, got {px_cold:?}");
    assert_ne!(cold_res.rgba8, base_res.rgba8);

    // Warm the split bands, then verify exact warm composition matches `compose_world_tile`.
    let warm_params = TileComposeParams { live_blend: None, ..params };
    assert!(warm_dynamic_split_bands(&warm_params, 0, &split_cache, &mut |_| Ok(None)).unwrap());
    let warm_res = compose_world_tile_nonblocking_live(&params, dummy_stroke_id, base, &split_cache, &mut |_| Ok(None)).unwrap();
    assert!(!warm_res.used_cold_split_fallback, "warm split cache must render exact 8-layer split path");
    let oracle = compose_world_tile(&params, None, &mut |_| Ok(None)).unwrap();
    assert_eq!(warm_res.rgba8, oracle.rgba8);
}

#[test]
fn cold_live_erase_with_layers_below_returns_unmodified_base_and_flags_fallback() {
    let mut world = WorldState::new(cid(), owner(0), "ColdErase".into()).unwrap();
    let base_stroke = brush_stroke(1, 0, 0, [0.9, 0.1, 0.1, 1.0], false, BlendMode::Normal, vec![[10.0, 10.0], [100.0, 100.0]], 80.0);
    let top_stroke = brush_stroke(2, 0, 1, [0.1, 0.2, 0.9, 1.0], false, BlendMode::Normal, vec![[10.0, 10.0], [100.0, 100.0]], 80.0);
    append(&mut world, 0, Edit::AddStroke { stroke: base_stroke });
    append(&mut world, 0, Edit::AddStroke { stroke: top_stroke });
    let idx = WorldSceneIndex::new(&world).unwrap();
    let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 64, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();

    let base_params = TileComposeParams {
        index: &idx,
        tile,
        scope_gen: 1,
        validated_seq: 1,
        elapsed_ms: 0,
        hidden_layers: 0,
        previews: &[],
        live_brush: None,
        live_blend: None,
        patch_assets: None,
        allow_parallel_brush: false,
        cancel: None,
    };
    let base_res = compose_world_tile(&base_params, None, &mut |_| Ok(None)).unwrap();

    let erase = brush_stroke(3, 0, 1, [1.0, 1.0, 1.0, 1.0], true, BlendMode::Normal, vec![[20.0, 20.0], [90.0, 90.0]], 80.0);
    let erase_id = erase.id;
    let preview = SharedStroke { stroke: erase, device: dev(0), provenance: None, visible: true, created_revision: 99, changed_revision: 99 };
    let cold_cache = std::sync::Mutex::new(DynamicSplitCache::new(64 * 1024 * 1024));
    let params = TileComposeParams { previews: std::slice::from_ref(&preview), ..base_params };
    let base = LiveColdBase { rgba8: Some(&base_res.rgba8), is_exact_anim: true, is_exact_static: true };

    let cold_res = compose_world_tile_nonblocking_live(&params, erase_id, base, &cold_cache, &mut |_| Ok(None)).unwrap();
    assert!(cold_res.used_cold_split_fallback, "cold erase over lower layer must flag used_cold_split_fallback");
    assert_eq!(cold_res.rendered_objects, 0, "cold erase fallback must not claim rendered erase objects");
    assert_eq!(cold_res.rgba8, base_res.rgba8, "cold erase over lower layer must return unmodified base instead of washing toward white");
}

#[test]
fn split_cache_warm_probe_refreshes_lru_and_snapshot_avoids_toctou() {
    use super::split_cache::{SplitBandKey, all_required_split_bands_warm, take_warm_split_snapshot};

    let mut world = WorldState::new(cid(), owner(0), "SplitLru".into()).unwrap();
    let s0 = brush_stroke(10, 0, 0, [0.9, 0.1, 0.1, 1.0], false, BlendMode::Normal, vec![[10.0, 10.0], [60.0, 60.0]], 40.0);
    let s1 = brush_stroke(11, 0, 1, [0.1, 0.9, 0.1, 1.0], false, BlendMode::Normal, vec![[10.0, 10.0], [60.0, 60.0]], 40.0);
    append(&mut world, 0, Edit::AddStroke { stroke: s0 });
    append(&mut world, 0, Edit::AddStroke { stroke: s1 });
    let idx = WorldSceneIndex::new(&world).unwrap();
    let tile = TileKey::new(94, 0, 0).unwrap();
    let erase = brush_stroke(12, 0, 1, [1.0, 1.0, 1.0, 1.0], true, BlendMode::Normal, vec![[20.0, 20.0], [50.0, 50.0]], 30.0);
    let preview = SharedStroke { stroke: erase, device: dev(0), provenance: None, visible: true, created_revision: 99, changed_revision: 99 };

    // Capacity fits 3 bands (below + focus = 2 bands for tile, plus 1 extra filler band).
    let cache_mutex = std::sync::Mutex::new(DynamicSplitCache::new(BAND_BYTES * 3));
    let warm_params = TileComposeParams {
        index: &idx,
        tile,
        scope_gen: 1,
        validated_seq: 1,
        elapsed_ms: 0,
        hidden_layers: 0,
        previews: &[],
        live_brush: None,
        live_blend: None,
        patch_assets: None,
        allow_parallel_brush: false,
        cancel: None,
    };
    assert!(warm_dynamic_split_bands(&warm_params, 1, &cache_mutex, &mut |_| Ok(None)).unwrap());
    let live_params = TileComposeParams { previews: std::slice::from_ref(&preview), ..warm_params };
    let plan = build_layered_plan(&live_params, &idx.query_tile(tile), tile.physical_rect(), true).unwrap();

    // Insert filler A (fills 3rd slot), probe tile (must refresh both tile bands past filler A),
    // then insert filler B (must evict filler A, keeping tile bands warm!).
    let filler_a = SplitBandKey { scope_gen: 1, tile: TileKey::new(94, 9, 9).unwrap(), band_hash: [0xAA; 32] };
    let filler_b = SplitBandKey { scope_gen: 1, tile: TileKey::new(94, 9, 10).unwrap(), band_hash: [0xBB; 32] };
    let mut snap = {
        let mut guard = cache_mutex.lock().unwrap();
        guard.insert(filler_a.clone(), Arc::new(vec![[0.0; 4]; TILE_PIXELS]));
        assert!(all_required_split_bands_warm(&live_params, &plan, Some(1), &mut guard));
        guard.insert(filler_b, Arc::new(vec![[0.0; 4]; TILE_PIXELS]));
        assert!(guard.get(&filler_a).is_none(), "LRU-refreshed tile bands must cause older filler_a to be evicted first");
        take_warm_split_snapshot(&live_params, &plan, Some(1), &mut guard).expect("tile bands must remain warm and snapshottable")
    };
    // Clear the shared cache (simulating concurrent worker eviction) — snapshot still holds the Arcs!
    cache_mutex.lock().unwrap().clear();
    assert!(all_required_split_bands_warm(&live_params, &plan, Some(1), &mut snap));
    let out = compose_world_tile_with_focus(&live_params, Some(SplitCacheRef::Direct(&mut snap)), true, Some(1), &mut |_| Ok(None)).unwrap();
    let oracle = compose_world_tile(&live_params, None, &mut |_| Ok(None)).unwrap();
    assert_eq!(out.rgba8, oracle.rgba8);
}

#[test]
fn trl01_cancelled_mid_stroke_aborts_and_never_poisons_dynamic_split_cache() {
    use photocraft_scene::shared::SourceId;
    use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance};
    use std::sync::atomic::AtomicBool;

    let make_media = |id: u128, layer: u8, frame_hashes: &[u128]| -> Box<MediaPlacement> {
        let mid = MediaId::new(&hex(id)).unwrap();
        let frames = frame_hashes
            .iter()
            .map(|&fh| MediaFrame { hash: AssetHash::new(&format!("{fh:064x}")).unwrap(), byte_len: 16, width: 2, height: 2, duration_ms: 100 })
            .collect();
        Box::new(MediaPlacement {
            id: mid,
            canvas: cid(),
            owner: owner(0),
            layer,
            anchor: RegionKey::default(),
            offset: [10.0, 10.0],
            width: 32.0,
            height: 32.0,
            frames,
            looping: true,
            provenance: Provenance {
                source: MediaSource::Gallery { entry: SourceId::new(&hex(900 + id)).unwrap(), room: None, game: None, chain: 0, frame: None },
                source_revision: 1,
                artifact_hash: AssetHash::new(&format!("{:064x}", 1900 + id)).unwrap(),
                authors: vec![Credit { profile: owner(0), label: "A0".into() }],
            },
            preserve_alpha: false,
        })
    };
    let solid_frame = Arc::new(RgbaFrame { width: 2, height: 2, rgba: vec![255u8; 16] });
    let tile = TileKey::new(94, 0, 0).unwrap();

    // 1. run_plan_items (<32 items) + compose_layer_group_band: cancel flips after media item before brush stroke.
    {
        let mut world = WorldState::new(cid(), owner(0), "TRL01-GroupBand".into()).unwrap();
        let trigger_hash = AssetHash::new(&format!("{:064x}", 101u128)).unwrap();
        append(&mut world, 0, Edit::PlaceMedia { media: make_media(101, 0, &[101]) });
        append(
            &mut world,
            0,
            Edit::AddStroke { stroke: brush_stroke(102, 0, 0, [0.9, 0.1, 0.1, 1.0], false, BlendMode::Normal, vec![[10.0, 10.0], [80.0, 80.0]], 20.0) },
        );
        append(
            &mut world,
            0,
            Edit::AddStroke { stroke: brush_stroke(103, 0, 1, [0.1, 0.1, 0.9, 1.0], false, BlendMode::Normal, vec![[15.0, 15.0], [85.0, 85.0]], 20.0) },
        );
        let idx = WorldSceneIndex::new(&world).unwrap();
        let cancel = AtomicBool::new(false);
        let params = TileComposeParams {
            index: &idx,
            tile,
            scope_gen: 1,
            validated_seq: 1,
            elapsed_ms: 0,
            hidden_layers: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: Some(&cancel),
        };
        let plan = build_layered_plan(&params, &idx.query_tile(tile), tile.physical_rect(), true).unwrap();
        assert!(plan.layers[0].items.len() < CANCEL_STROKE_STRIDE);

        // Direct run_plan_items check: cancel flips during step 0 media -> step 1 brush stroke returns Ok(None) -> Ok(false).
        let mut buf = vec![[0.0f32; 4]; TILE_PIXELS];
        let mut pending = BTreeSet::new();
        let mut rendered = 0usize;
        let mut work = 0u64;
        let ok = run_plan_items(&params, &plan.layers[0].items, &mut buf, &mut pending, &mut rendered, &mut work, &mut |frame| {
            if frame.hash == trigger_hash {
                cancel.store(true, Ordering::Relaxed);
            }
            Ok(Some(Arc::clone(&solid_frame)))
        })
        .unwrap();
        assert!(!ok, "run_plan_items must abort with Ok(false) when cancel flips on a <32-item band");

        // compose_layer_group_band must record 0 DynamicSplitCache insertions on cancel.
        cancel.store(false, Ordering::Relaxed);
        let mut cache = DynamicSplitCache::new(BAND_BYTES * 8);
        let mut cache_ref = SplitCacheRef::Direct(&mut cache);
        let mut stale = false;
        let out = compose_layer_group_band(
            &params,
            &plan,
            b"below-band-v1:",
            &[0],
            true,
            &mut cache_ref,
            false,
            &mut stale,
            &mut pending,
            &mut rendered,
            &mut work,
            &mut |frame| {
                if frame.hash == trigger_hash {
                    cancel.store(true, Ordering::Relaxed);
                }
                Ok(Some(Arc::clone(&solid_frame)))
            },
        )
        .unwrap();
        assert!(out.is_empty(), "cancelled compose_layer_group_band must return empty buffer");
        assert_eq!(cache.used_bytes(), 0, "cancelled compose_layer_group_band must never insert into DynamicSplitCache");
    }

    // 2. compose_single_layer_with_splits (prefix path): cancel flips mid-prefix -> 0 cache insertions.
    {
        let mut world = WorldState::new(cid(), owner(0), "TRL01-Prefix".into()).unwrap();
        let trigger_hash = AssetHash::new(&format!("{:064x}", 201u128)).unwrap();
        append(&mut world, 0, Edit::PlaceMedia { media: make_media(201, 0, &[201]) });
        append(
            &mut world,
            0,
            Edit::AddStroke { stroke: brush_stroke(202, 0, 0, [0.8, 0.2, 0.1, 1.0], false, BlendMode::Normal, vec![[10.0, 10.0], [60.0, 60.0]], 20.0) },
        );
        let idx = WorldSceneIndex::new(&world).unwrap();
        let cancel = AtomicBool::new(false);
        let params = TileComposeParams {
            index: &idx,
            tile,
            scope_gen: 1,
            validated_seq: 1,
            elapsed_ms: 0,
            hidden_layers: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: Some(&cancel),
        };
        let plan = build_layered_plan(&params, &idx.query_tile(tile), tile.physical_rect(), true).unwrap();
        let mut cache = DynamicSplitCache::new(BAND_BYTES * 8);
        let mut cache_ref = SplitCacheRef::Direct(&mut cache);
        let mut stale = false;
        let mut pending = BTreeSet::new();
        let mut rendered = 0usize;
        let mut work = 0u64;
        let out = compose_single_layer_with_splits(
            &params,
            0,
            &plan.layers[0],
            &mut cache_ref,
            false,
            &mut stale,
            &mut pending,
            &mut rendered,
            &mut work,
            &mut |frame| {
                if frame.hash == trigger_hash {
                    cancel.store(true, Ordering::Relaxed);
                }
                Ok(Some(Arc::clone(&solid_frame)))
            },
        )
        .unwrap();
        assert!(out.is_empty());
        assert_eq!(cache.used_bytes(), 0, "cancelled prefix compose must never poison DynamicSplitCache");
    }

    // 3. run_suffix_with_associative_cache + anim_accepted: animated media followed by >= 8 static items
    // (1 static media + 8 strokes, < 32 total) where cancel flips on the static media -> 0 cache insertions.
    {
        let mut world = WorldState::new(cid(), owner(0), "TRL01-Suffix".into()).unwrap();
        let trigger_hash = AssetHash::new(&format!("{:064x}", 303u128)).unwrap();
        append(&mut world, 0, Edit::PlaceMedia { media: make_media(301, 0, &[301, 302]) });
        append(&mut world, 0, Edit::PlaceMedia { media: make_media(303, 0, &[303]) });
        for i in 0u128..8 {
            append(
                &mut world,
                0,
                Edit::AddStroke {
                    stroke: brush_stroke(310 + i, 0, 0, [0.2, 0.7, 0.2, 1.0], false, BlendMode::Normal, vec![[10.0 + i as f64, 10.0], [50.0, 50.0]], 12.0),
                },
            );
        }
        let idx = WorldSceneIndex::new(&world).unwrap();
        let cancel = AtomicBool::new(false);
        let params = TileComposeParams {
            index: &idx,
            tile,
            scope_gen: 1,
            validated_seq: 1,
            elapsed_ms: 0,
            hidden_layers: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: Some(&cancel),
        };
        let plan = build_layered_plan(&params, &idx.query_tile(tile), tile.physical_rect(), true).unwrap();
        let mut cache = DynamicSplitCache::new(BAND_BYTES * 8);
        let mut cache_ref = SplitCacheRef::Direct(&mut cache);
        let mut stale = false;
        let mut pending = BTreeSet::new();
        let mut rendered = 0usize;
        let mut work = 0u64;
        let out = compose_single_layer_with_splits(
            &params,
            0,
            &plan.layers[0],
            &mut cache_ref,
            false,
            &mut stale,
            &mut pending,
            &mut rendered,
            &mut work,
            &mut |frame| {
                if frame.hash == trigger_hash {
                    cancel.store(true, Ordering::Relaxed);
                }
                Ok(Some(Arc::clone(&solid_frame)))
            },
        )
        .unwrap();
        assert!(out.is_empty());
        assert_eq!(cache.used_bytes(), 0, "cancelled suffix/anim_accepted compose must never poison DynamicSplitCache");
    }
}

#[test]
fn trl08_compose_split_bands_caches_below_and_above_before_focus_layer_cancels() {
    use super::split_cache::is_band_group_warm;
    use photocraft_scene::shared::SourceId;
    use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance};
    use std::sync::atomic::AtomicBool;

    let mut world = WorldState::new(cid(), owner(0), "TRL08-Order".into()).unwrap();
    // Layer 0 (below), Layer 1 (focus, contains media that triggers cancel), Layer 2 (above).
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(401, 0, 0, [0.9, 0.1, 0.1, 1.0], false, BlendMode::Normal, vec![[10.0, 10.0], [60.0, 60.0]], 24.0) },
    );
    let focus_hash = AssetHash::new(&format!("{:064x}", 402u128)).unwrap();
    let mid = MediaId::new(&hex(402)).unwrap();
    append(
        &mut world,
        0,
        Edit::PlaceMedia {
            media: Box::new(MediaPlacement {
                id: mid,
                canvas: cid(),
                owner: owner(0),
                layer: 1,
                anchor: RegionKey::default(),
                offset: [10.0, 10.0],
                width: 32.0,
                height: 32.0,
                frames: vec![MediaFrame { hash: focus_hash, byte_len: 16, width: 2, height: 2, duration_ms: 100 }],
                looping: true,
                provenance: Provenance {
                    source: MediaSource::Gallery { entry: SourceId::new(&hex(9402)).unwrap(), room: None, game: None, chain: 0, frame: None },
                    source_revision: 1,
                    artifact_hash: AssetHash::new(&format!("{:064x}", 9402u128)).unwrap(),
                    authors: vec![Credit { profile: owner(0), label: "A0".into() }],
                },
                preserve_alpha: false,
            }),
        },
    );
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(403, 0, 2, [0.1, 0.1, 0.9, 1.0], false, BlendMode::Normal, vec![[20.0, 20.0], [70.0, 70.0]], 24.0) },
    );

    let idx = WorldSceneIndex::new(&world).unwrap();
    let tile = TileKey::new(94, 0, 0).unwrap();
    let cancel = AtomicBool::new(false);
    let params = TileComposeParams {
        index: &idx,
        tile,
        scope_gen: 1,
        validated_seq: 1,
        elapsed_ms: 0,
        hidden_layers: 0,
        previews: &[],
        live_brush: None,
        live_blend: None,
        patch_assets: None,
        allow_parallel_brush: false,
        cancel: Some(&cancel),
    };
    let solid_frame = Arc::new(RgbaFrame { width: 2, height: 2, rgba: vec![255u8; 16] });
    let cache_mutex = std::sync::Mutex::new(DynamicSplitCache::new(BAND_BYTES * 8));

    let ok = warm_dynamic_split_bands(&params, 1, &cache_mutex, &mut |frame| {
        if frame.hash == focus_hash {
            cancel.store(true, Ordering::Relaxed);
        }
        Ok(Some(Arc::clone(&solid_frame)))
    })
    .unwrap();
    assert!(!ok, "warm_dynamic_split_bands must report cancelled when focus layer cancels");

    let plan = build_layered_plan(&params, &idx.query_tile(tile), tile.physical_rect(), true).unwrap();
    let mut guard = cache_mutex.lock().unwrap();
    assert!(is_band_group_warm(&params, &plan, b"below-band-v1:", &[0], &mut guard), "below-band-v1 must be cached before focus layer cancels");
    assert!(is_band_group_warm(&params, &plan, b"above-band-v1:", &[2], &mut guard), "above-band-v1 must be cached before focus layer cancels");
}
