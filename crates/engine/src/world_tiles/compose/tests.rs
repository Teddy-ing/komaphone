use super::super::LayerTileKey;
use super::super::index::WorldSceneIndex;
use super::*;
use photocraft_color::BlendMode;
use photocraft_paint::presets;
use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, LayerBlendMode, OpId, PatchId, PatchKind, RasterPatch, WorldOp, WorldState};
use photocraft_scene::spatial::{TILE_APRON, TileKey, select_target_lod};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates};

use crate::world_brush::{LiveTileBrush, to_stroke_brush};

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
            &mut |_| Ok(None),
        )
        .unwrap();
        assert_eq!(restored.rgba8, before.rgba8);
    }
}

#[test]
fn blend_patch_mask_weighted_bilinear_avoids_dark_fringe_at_non_unit_zoom() {
    use photocraft_scene::shared::media::AssetHash;
    use photocraft_scene::shared::patch::PatchAssetRole;

    let mut world = WorldState::new(cid(), owner(0), "BlendFringe".into()).unwrap();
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
        &mut |_| Ok(None),
    )
    .unwrap();

    for x in 15..75 {
        let p = tile_px(&composed.rgba8, x, 45);
        assert!(p[0] >= 253 && p[1] >= 253 && p[2] <= 2 && p[3] == 255, "dark fringe at x={x}: {p:?}");
    }
}

#[test]
fn world_blender_sync_live_rect_matches_extract_blend_patch_at_low_alpha() {
    use crate::world_blender::WorldBlenderSession;
    use photocraft_paint::{BrushSettings, SmudgeMode, SmudgeSettings, StrokePoint};

    let view = Viewport { camera: coordinates::home(cid()), width: 64, height: 64 };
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
fn per_layer_compose_and_flatten_matches_cpu_oracle_across_all_16_blend_modes() {
    let all_modes = [
        LayerBlendMode::Normal,
        LayerBlendMode::Multiply,
        LayerBlendMode::Screen,
        LayerBlendMode::Overlay,
        LayerBlendMode::Darken,
        LayerBlendMode::Lighten,
        LayerBlendMode::ColorDodge,
        LayerBlendMode::ColorBurn,
        LayerBlendMode::HardLight,
        LayerBlendMode::SoftLight,
        LayerBlendMode::Difference,
        LayerBlendMode::Exclusion,
        LayerBlendMode::Hue,
        LayerBlendMode::Saturation,
        LayerBlendMode::Color,
        LayerBlendMode::Luminosity,
    ];

    let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();

    // Build base 3-layer artwork once; per-layer tiles NEVER need re-baking as blend modes change!
    let mut world = WorldState::new(cid(), owner(0), "16-Mode Oracle".into()).unwrap();
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(1, 0, 0, [0.85, 0.35, 0.25, 0.80], false, BlendMode::Normal, vec![[20.0, 40.0], [110.0, 40.0]], 40.0) },
    );
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(2, 0, 1, [0.25, 0.70, 0.90, 0.65], false, BlendMode::Normal, vec![[50.0, 15.0], [50.0, 95.0]], 38.0) },
    );
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(3, 0, 2, [0.95, 0.80, 0.15, 0.55], false, BlendMode::Normal, vec![[25.0, 20.0], [95.0, 80.0]], 34.0) },
    );

    let idx0 = WorldSceneIndex::new(&world).unwrap();
    let baked_layers: Vec<Vec<u8>> = (0..3u8)
        .map(|l| {
            compose_world_layer_tile(
                &LayerTileComposeParams {
                    index: &idx0,
                    key: LayerTileKey::new(tile, l),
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
            .rgba8
            .expect("populated layer must produce non-empty bytes")
        })
        .collect();
    // Unpopulated layer 4 must produce `None` (verified empty).
    let empty_l4 = compose_world_layer_tile(
        &LayerTileComposeParams {
            index: &idx0,
            key: LayerTileKey::new(tile, 4),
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
    .unwrap();
    assert!(empty_l4.rgba8.is_none());

    for mode in all_modes {
        let lr = world.layers_revision;
        append(
            &mut world,
            0,
            Edit::UpdateLayer { layer: 1, name: "Layer 2".into(), opacity: 0.72, locked: false, blend_mode: mode, lock_alpha: false, expected_revision: lr },
        );
        let lr = world.layers_revision;
        append(
            &mut world,
            0,
            Edit::UpdateLayer { layer: 2, name: "Layer 3".into(), opacity: 0.64, locked: false, blend_mode: mode, lock_alpha: false, expected_revision: lr },
        );
        let idx = WorldSceneIndex::new(&world).unwrap();
        let oracle = compose_world_tile(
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
            &mut |_| Ok(None),
        )
        .unwrap();
        let flattened = flatten_layer_tiles_cpu(
            tile,
            &[(LayerBlendMode::Normal, 1.0, &baked_layers[0]), (mode, 0.72, &baked_layers[1]), (mode, 0.64, &baked_layers[2])],
            false,
        );
        let max_diff = oracle.rgba8.iter().zip(&flattened).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        // ColorDodge/ColorBurn can amplify 1/255 intermediate quantization near 0/1 singularities up to ~3 LSB.
        let tol = if matches!(mode, LayerBlendMode::ColorDodge | LayerBlendMode::ColorBurn) { 4 } else { 2 };
        assert!(max_diff <= tol, "mode {mode:?}: flatten_layer_tiles_cpu diverged from single-pass f32 oracle by {max_diff}/255 (tol {tol})");
    }
}

#[test]
fn isolated_live_brush_blend_and_fill_handoff_respect_alpha_lock_and_erase() {
    let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();
    let lkey = LayerTileKey::new(tile, 1);

    // 1. Paint red stroke onto transparent empty Layer 1.
    let base_stroke = brush_stroke(1, 0, 1, [0.9, 0.1, 0.1, 1.0], false, BlendMode::Normal, vec![[30.0, 40.0], [80.0, 40.0]], 20.0);
    let mut lb0 = LiveTileBrush::new(&base_stroke, lod).unwrap();
    lb0.prepare_tiles(&[tile]).unwrap();
    let base_bytes = composite_live_brush_onto_layer_rgba8(lkey, &base_stroke, lb0.get_prepared_tile(tile).map(|(_, r)| (base_stroke.id, r)), None, false)
        .unwrap()
        .expect("painted stroke must be non-empty");
    assert_eq!(tile_px(&base_bytes, 10, 10), [0, 0, 0, 0], "unpainted pixels must stay transparent zero");
    assert!(tile_px(&base_bytes, 50, 40)[0] > 200 && tile_px(&base_bytes, 50, 40)[3] == 255);

    // 2. Alpha-locked blue stroke across both painted (50, 40) and transparent (10, 10):
    //    painted pixel turns blue with identical alpha; transparent pixel stays [0,0,0,0]!
    let mut locked_stroke = brush_stroke(2, 0, 1, [0.1, 0.2, 0.95, 1.0], false, BlendMode::Normal, vec![[5.0, 10.0], [60.0, 45.0]], 28.0);
    locked_stroke.preserve_alpha = true;
    let locked_bytes = composite_live_brush_onto_layer_rgba8(lkey, &locked_stroke, None, Some(&base_bytes), false).unwrap().unwrap();
    assert_eq!(tile_px(&locked_bytes, 10, 10), [0, 0, 0, 0], "preserve_alpha must leave transparent pixels untouched");
    let recolored = tile_px(&locked_bytes, 50, 40);
    assert!(recolored[2] > 200 && recolored[0] < 40 && recolored[3] == tile_px(&base_bytes, 50, 40)[3]);

    // 3. Alpha-locked live blend preview preserves transparent [0,0,0,0] while recoloring painted area!
    let p0 = coordinates::point(&RegionKey::default(), [0.0, 0.0]).unwrap();
    let p1 = coordinates::point(&RegionKey::default(), [100.0, 100.0]).unwrap();
    let live_blend = LiveBlendPreview {
        layer: 1,
        world_rect: WorldRect::new(p0.x.0, p0.y.0, p1.x.0, p1.y.0),
        pixel_w: 32,
        pixel_h: 32,
        premul_rgba: &vec![[0.0, 0.9, 0.1, 1.0]; 32 * 32],
        mask: &vec![1.0; 32 * 32],
    };
    let blended = composite_live_blend_onto_layer_rgba8(lkey, &live_blend, Some(&base_bytes), true).unwrap();
    assert_eq!(tile_px(&blended, 10, 10), [0, 0, 0, 0], "alpha-locked live blend must leave transparent pixels zero");
    assert!(tile_px(&blended, 50, 40)[1] > 200 && tile_px(&blended, 50, 40)[3] == 255);

    // 4. Alpha-locked Fill patch handoff recolors painted area and skips transparent pixels!
    let fill_patch = RasterPatch {
        id: PatchId::new(&hex(88)).unwrap(),
        canvas: cid(),
        owner: owner(0),
        layer: 1,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 100.0,
        height: 100.0,
        pixel_w: 16,
        pixel_h: 16,
        kind: PatchKind::Fill {
            color: Srgba { rgba: [0.9, 0.8, 0.1, 1.0] },
            mask_asset: photocraft_scene::shared::media::AssetHash::new(&"a".repeat(64)).unwrap(),
            mask_byte_len: 16,
        },
        preserve_alpha: true,
    };
    let mask = GrayFrame { width: 16, height: 16, gray: vec![255u8; 256] };
    let filled = composite_fill_patch_onto_layer_rgba8(lkey, &fill_patch, &mask, Some(&base_bytes)).unwrap().unwrap();
    assert_eq!(tile_px(&filled, 10, 10), [0, 0, 0, 0], "alpha-locked fill patch must leave transparent pixels zero");
    assert!(tile_px(&filled, 50, 40)[0] > 200 && tile_px(&filled, 50, 40)[1] > 180);

    // 5. Full eraser wipes every pixel on Layer 1 -> returns None (verified empty)!
    let wipe = brush_stroke(3, 0, 1, [0.0, 0.0, 0.0, 1.0], true, BlendMode::Normal, vec![[30.0, 40.0], [80.0, 40.0]], 64.0);
    let wiped = composite_live_brush_onto_layer_rgba8(lkey, &wipe, None, Some(&base_bytes), false).unwrap();
    assert!(wiped.is_none(), "erasing all pixels on isolated layer must return None (verified transparent empty)");
}

#[test]
fn compose_world_layer_tile_cancel_aborts_cleanly_and_erased_tile_returns_none() {
    use photocraft_scene::shared::SourceId;
    use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance};
    use std::sync::atomic::AtomicBool;

    let mut world = WorldState::new(cid(), owner(0), "CancelLayer".into()).unwrap();
    let trigger_hash = AssetHash::new(&format!("{:064x}", 101u128)).unwrap();
    let mid = MediaId::new(&hex(101)).unwrap();
    append(
        &mut world,
        0,
        Edit::PlaceMedia {
            media: Box::new(MediaPlacement {
                id: mid,
                canvas: cid(),
                owner: owner(0),
                layer: 0,
                anchor: RegionKey::default(),
                offset: [10.0, 10.0],
                width: 32.0,
                height: 32.0,
                frames: vec![MediaFrame { hash: trigger_hash, byte_len: 16, width: 2, height: 2, duration_ms: 100 }],
                looping: true,
                provenance: Provenance {
                    source: MediaSource::Gallery { entry: SourceId::new(&hex(9101)).unwrap(), room: None, game: None, chain: 0, frame: None },
                    source_revision: 1,
                    artifact_hash: AssetHash::new(&format!("{:064x}", 9101u128)).unwrap(),
                    authors: vec![Credit { profile: owner(0), label: "A0".into() }],
                },
                preserve_alpha: false,
            }),
        },
    );
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(102, 0, 0, [0.9, 0.1, 0.1, 1.0], false, BlendMode::Normal, vec![[10.0, 10.0], [80.0, 80.0]], 20.0) },
    );

    let idx = WorldSceneIndex::new(&world).unwrap();
    let tile = TileKey::new(94, 0, 0).unwrap();
    let cancel = AtomicBool::new(false);
    let solid_frame = Arc::new(RgbaFrame { width: 2, height: 2, rgba: vec![255u8; 16] });
    let res = compose_world_layer_tile(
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
            cancel: Some(&cancel),
        },
        &mut |frame| {
            if frame.hash == trigger_hash {
                cancel.store(true, Ordering::Relaxed);
            }
            Ok(Some(Arc::clone(&solid_frame)))
        },
    )
    .unwrap();
    assert!(res.cancelled, "compose_world_layer_tile must abort cleanly when cancel flips mid-item");
    assert!(res.rgba8.is_none());

    // Stroke completely erased on Layer 2 must produce verified-empty `rgba8: None`.
    append(&mut world, 0, Edit::AddStroke { stroke: brush_stroke(201, 0, 2, [0.9, 0.1, 0.1, 1.0], false, BlendMode::Normal, vec![[40.0, 40.0]], 12.0) });
    append(&mut world, 0, Edit::AddStroke { stroke: brush_stroke(202, 0, 2, [0.0, 0.0, 0.0, 1.0], true, BlendMode::Normal, vec![[40.0, 40.0]], 40.0) });
    let idx2 = WorldSceneIndex::new(&world).unwrap();
    let erased_l2 = compose_world_layer_tile(
        &LayerTileComposeParams {
            index: &idx2,
            key: LayerTileKey::new(tile, 2),
            scope_gen: 1,
            validated_seq: 2,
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
    .unwrap();
    assert!(!erased_l2.cancelled);
    assert!(erased_l2.rgba8.is_none(), "fully erased layer tile must pack to verified-empty None");
}

#[test]
fn ew08_compose_world_layer_tile_with_precomputed_query_is_bit_identical() {
    let mut world = WorldState::new(cid(), owner(0), "PrecomputedQuery".into()).unwrap();
    append(
        &mut world,
        0,
        Edit::AddStroke { stroke: brush_stroke(301, 0, 1, [0.85, 0.25, 0.15, 0.75], false, BlendMode::Normal, vec![[20.0, 30.0], [180.0, 140.0]], 26.0) },
    );
    append(
        &mut world,
        1,
        Edit::AddStroke { stroke: brush_stroke(302, 1, 1, [0.10, 0.65, 0.90, 0.60], false, BlendMode::Multiply, vec![[160.0, 30.0], [30.0, 160.0]], 22.0) },
    );
    let idx = WorldSceneIndex::new(&world).unwrap();
    let tile = TileKey::new(94, 0, 0).unwrap();
    let params = LayerTileComposeParams {
        index: &idx,
        key: LayerTileKey::new(tile, 1),
        scope_gen: 1,
        validated_seq: 2,
        elapsed_ms: 0,
        previews: &[],
        live_brush: None,
        live_blend: None,
        patch_assets: None,
        allow_parallel_brush: false,
        cancel: None,
    };
    let fresh = compose_world_layer_tile(&params, &mut |_| Ok(None)).unwrap();
    let precomputed_query = idx.query_tile_layer(tile, 1);
    let reused = compose_world_layer_tile_with_query(&params, &precomputed_query, &mut |_| Ok(None)).unwrap();
    assert_eq!(fresh.rgba8, reused.rgba8, "precomputed query render must be bit-identical");
    assert_eq!(fresh.rendered_objects, reused.rendered_objects);
    assert_eq!(fresh.pending_assets, reused.pending_assets);

    let wrong_layer_query = idx.query_tile_layer(tile, 0);
    assert!(compose_world_layer_tile_with_query(&params, &wrong_layer_query, &mut |_| Ok(None)).is_err(), "mismatched LayerTileQuery layer must return Err");
}

fn max_rgba_diff(a: &Option<Vec<u8>>, b: &Option<Vec<u8>>) -> u8 {
    match (a, b) {
        (None, None) => 0,
        (Some(x), Some(y)) => {
            assert_eq!(x.len(), y.len());
            x.iter().zip(y.iter()).map(|(p, q)| p.abs_diff(*q)).max().unwrap_or(0)
        }
        (Some(x), None) | (None, Some(x)) => x.iter().copied().max().unwrap_or(0),
    }
}

#[allow(clippy::too_many_arguments)]
fn styled_brush_stroke(
    id: u128,
    writer: u128,
    layer: u8,
    color: [f32; 4],
    erase: bool,
    behind: bool,
    preserve_alpha: bool,
    mode: BlendMode,
    pts: Vec<[f64; 2]>,
    width: f32,
) -> Stroke {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Soft Round").unwrap().brush.clone();
    b.size = width;
    b.color = [color[0], color[1], color[2], 1.0];
    b.opacity = color[3];
    b.erase = erase;
    b.behind = behind;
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
        preserve_alpha,
    }
}

#[test]
fn trl_chk_pixel_exact_parity_across_180_ops_all_blend_paths_and_undo_redo() {
    use photocraft_scene::shared::StrokeProvenance;
    use photocraft_scene::shared::media::{AssetHash, Credit};
    use photocraft_scene::shared::patch::PatchAssetRole;

    let mut world = WorldState::new(cid(), owner(0), "TrlChkParity180".into()).unwrap();
    let fill_mask_hash = AssetHash::new(&format!("{:064x}", 701u128)).unwrap();
    let blend_rgba_hash = AssetHash::new(&format!("{:064x}", 702u128)).unwrap();
    let blend_mask_hash = AssetHash::new(&format!("{:064x}", 703u128)).unwrap();

    let (pw, ph) = (32u32, 32u32);
    let mut fill_mask = vec![0u8; (pw * ph) as usize];
    let mut blend_rgba = vec![0u8; (pw * ph * 4) as usize];
    let mut blend_mask = vec![0u8; (pw * ph) as usize];
    for y in 0..ph {
        for x in 0..pw {
            let i = (y * pw + x) as usize;
            let inside = (4..28).contains(&x) && (4..28).contains(&y);
            fill_mask[i] = if inside { 220 } else { 0 };
            blend_mask[i] = if inside { 190 } else { 0 };
            blend_rgba[i * 4..i * 4 + 4].copy_from_slice(&[200, 140, 60, 220]);
        }
    }
    let fill_gray = Arc::new(GrayFrame { width: pw, height: ph, gray: fill_mask });
    let blend_rgbaf = Arc::new(RgbaFrame { width: pw, height: ph, rgba: blend_rgba });
    let blend_gray = Arc::new(GrayFrame { width: pw, height: ph, gray: blend_mask });

    let patch_lookup = |hash: AssetHash, role: PatchAssetRole| -> crate::Result<Option<DecodedPatchAsset>> {
        if hash == fill_mask_hash && role == PatchAssetRole::Gray8 {
            Ok(Some(DecodedPatchAsset::Gray(Arc::clone(&fill_gray))))
        } else if hash == blend_rgba_hash && role == PatchAssetRole::Rgba8 {
            Ok(Some(DecodedPatchAsset::Rgba(Arc::clone(&blend_rgbaf))))
        } else if hash == blend_mask_hash && role == PatchAssetRole::Gray8 {
            Ok(Some(DecodedPatchAsset::Gray(Arc::clone(&blend_gray))))
        } else {
            Ok(None)
        }
    };

    let modes = [
        BlendMode::Normal,
        BlendMode::Multiply,
        BlendMode::Screen,
        BlendMode::Overlay,
        BlendMode::Darken,
        BlendMode::Lighten,
        BlendMode::ColorDodge,
        BlendMode::ColorBurn,
        BlendMode::HardLight,
    ];

    let mut stroke_ids: Vec<(u64, u128, StrokeId)> = Vec::new();
    for step in 1..=180u128 {
        let x = 20.0 + ((step * 17) % 160) as f64;
        let y = 20.0 + ((step * 29) % 160) as f64;
        let x2 = (x + 36.0).min(220.0);
        let y2 = (y + 24.0).min(220.0);
        let col = [((step * 37) % 200) as f32 / 255.0 + 0.15, ((step * 67) % 200) as f32 / 255.0 + 0.15, ((step * 97) % 200) as f32 / 255.0 + 0.15, 0.72];
        if step == 42 || step == 112 {
            // RasterPatch::Fill (including preserve_alpha on step 112)
            let patch = RasterPatch {
                id: PatchId::new(&hex(1000 + step)).unwrap(),
                canvas: cid(),
                owner: owner(0),
                layer: 0,
                anchor: RegionKey::default(),
                offset: [40.0 + (step % 30) as f64, 40.0],
                width: 64.0,
                height: 64.0,
                pixel_w: pw,
                pixel_h: ph,
                kind: PatchKind::Fill { color: Srgba { rgba: [0.2, 0.8, 0.4, 0.8] }, mask_asset: fill_mask_hash, mask_byte_len: 100 },
                preserve_alpha: step == 112,
            };
            append(&mut world, 0, Edit::AddPatch { patch: Box::new(patch) });
        } else if step == 64 || step == 145 {
            // RasterPatch::Blend
            let patch = RasterPatch {
                id: PatchId::new(&hex(1000 + step)).unwrap(),
                canvas: cid(),
                owner: owner(0),
                layer: 0,
                anchor: RegionKey::default(),
                offset: [55.0, 55.0 + (step % 20) as f64],
                width: 56.0,
                height: 56.0,
                pixel_w: pw,
                pixel_h: ph,
                kind: PatchKind::Blend { asset: blend_rgba_hash, byte_len: 100, mask_asset: blend_mask_hash, mask_byte_len: 100 },
                preserve_alpha: step == 145,
            };
            append(&mut world, 0, Edit::AddPatch { patch: Box::new(patch) });
        } else if step == 88 || step == 162 {
            // CopyStroke
            let s = styled_brush_stroke(step, 0, 0, [0.95, 0.3, 0.1, 0.85], false, false, false, BlendMode::Overlay, vec![[x, y], [x2, y2]], 20.0);
            let sid = s.id;
            let prov = StrokeProvenance {
                canvas: cid(),
                stroke: StrokeId::new(&hex(5000 + step)).unwrap(),
                source_revision: 1,
                artifact_hash: fill_mask_hash,
                author: Credit { profile: owner(0), label: "Copy".into() },
                offset: [0.0, 0.0],
                scale: 1.0,
            };
            append(&mut world, 0, Edit::CopyStroke { stroke: s, provenance: Box::new(prov) });
            stroke_ids.push((world.revision, 0, sid));
        } else if step % 23 == 0 {
            // Erase crossing checkpoint boundaries
            let s = styled_brush_stroke(step, 1, 0, [0.0, 0.0, 0.0, 0.9], true, false, false, BlendMode::Normal, vec![[x, y], [x2, y2]], 26.0);
            let sid = s.id;
            append(&mut world, 1, Edit::AddStroke { stroke: s });
            stroke_ids.push((world.revision, 1, sid));
        } else if step % 17 == 0 {
            // AlphaLock (preserve_alpha = true)
            let s = styled_brush_stroke(step, 0, 0, [0.1, 0.95, 0.85, 0.85], false, false, true, BlendMode::Normal, vec![[x, y], [x2, y2]], 24.0);
            let sid = s.id;
            append(&mut world, 0, Edit::AddStroke { stroke: s });
            stroke_ids.push((world.revision, 0, sid));
        } else if step % 19 == 0 {
            // Behind
            let s = styled_brush_stroke(step, 0, 0, [0.95, 0.85, 0.1, 0.9], false, true, false, BlendMode::Normal, vec![[x, y], [x2, y2]], 28.0);
            let sid = s.id;
            append(&mut world, 0, Edit::AddStroke { stroke: s });
            stroke_ids.push((world.revision, 0, sid));
        } else if step % 29 == 0 {
            // Legacy brush: None stroke (requires opaque alpha == 1.0 per scene validator)
            let s = Stroke {
                id: StrokeId::new(&hex(step)).unwrap(),
                canvas: cid(),
                owner: owner(0),
                revision: 0,
                layer: 0,
                anchor: RegionKey::default(),
                points: vec![[x, y], [x2, y2]],
                width: 14.0,
                color: Srgba { rgba: [col[0], col[1], col[2], 1.0] },
                erase: false,
                brush: None,
                samples: None,
                preserve_alpha: false,
            };
            let sid = s.id;
            append(&mut world, 0, Edit::AddStroke { stroke: s });
            stroke_ids.push((world.revision, 0, sid));
        } else {
            let mode = modes[(step as usize) % modes.len()];
            let writer = step % 2;
            let s = styled_brush_stroke(step, writer, 0, col, false, false, false, mode, vec![[x, y], [x2, y2]], 22.0);
            let sid = s.id;
            append(&mut world, writer, Edit::AddStroke { stroke: s });
            stroke_ids.push((world.revision, writer, sid));
        }
    }

    let tile = TileKey::new(94, 0, 0).unwrap();
    let lkey = LayerTileKey::new(tile, 0);
    let store = Mutex::new(BakedCheckpointStore::new(48 * 1024 * 1024, 1));

    let compose_pair = |world: &WorldState, seq: u64| {
        let idx = WorldSceneIndex::new(world).unwrap();
        let q = idx.query_tile_layer(tile, 0);
        let params = LayerTileComposeParams {
            index: &idx,
            key: lkey,
            scope_gen: 1,
            validated_seq: seq,
            elapsed_ms: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: Some(&patch_lookup),
            allow_parallel_brush: false,
            cancel: None,
        };
        let oracle = compose_world_layer_tile_with_query(&params, &q, &mut |_| Ok(None)).unwrap();
        let ckpt = compose_world_layer_tile_with_checkpoints(&params, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: false }), &mut |_| Ok(None))
            .unwrap();
        assert_eq!(oracle.rendered_objects, ckpt.rendered_objects, "rendered_objects must match full replay");
        let diff = max_rgba_diff(&oracle.rgba8, &ckpt.rgba8);
        assert!(diff <= 1, "checkpointed compose diverged from oracle by {diff} LSB at seq {seq}");
        (oracle, ckpt)
    };

    // 1. Cold render of 180 ops -> populates 3 spaced rungs (50, 100, 150).
    compose_pair(&world, 1);
    let st1 = store.lock().unwrap().stats();
    assert_eq!(st1.resident_rungs, MAX_RUNGS_PER_TILE);
    assert_eq!(st1.used_bytes, MAX_RUNGS_PER_TILE * CHECKPOINT_RGBA16_BYTES);
    assert_eq!(st1.misses, 1);

    // 2. Append 5 post-cutoff strokes (Normal, Erase, AlphaLock, Behind, Multiply) -> MUST hit latest rung 150!
    let extra_specs = [
        (201u128, false, false, false, BlendMode::Normal),
        (202, true, false, false, BlendMode::Normal),
        (203, false, false, true, BlendMode::Normal),
        (204, false, true, false, BlendMode::Normal),
        (205, false, false, false, BlendMode::Multiply),
    ];
    for (id, erase, behind, pa, mode) in extra_specs {
        let s = styled_brush_stroke(id, 0, 0, [0.8, 0.2, 0.7, 0.85], erase, behind, pa, mode, vec![[50.0, 50.0], [140.0, 140.0]], 22.0);
        append(&mut world, 0, Edit::AddStroke { stroke: s });
    }
    compose_pair(&world, 2);
    let st2 = store.lock().unwrap().stats();
    assert_eq!(st2.milestone_hits, 1, "post-cutoff append must hit rung 150");
    assert_eq!(st2.prefix_items_skipped, 150);

    // 3. Post-cutoff Undo & Redo (rev > 150) -> BOTH hit latest rung 150!
    let &(_, post_writer, post_id) = stroke_ids.iter().find(|(rev, _, _)| *rev >= 165 && *rev <= 178).unwrap();
    append(&mut world, post_writer, Edit::SetStrokeVisible { stroke: post_id, visible: false });
    compose_pair(&world, 3);
    let st3 = store.lock().unwrap().stats();
    assert_eq!(st3.milestone_hits, 2, "post-cutoff undo must hit latest rung 150");

    append(&mut world, post_writer, Edit::SetStrokeVisible { stroke: post_id, visible: true });
    compose_pair(&world, 4);
    let st4 = store.lock().unwrap().stats();
    assert_eq!(st4.milestone_hits, 3, "post-cutoff redo must hit latest rung 150");

    // 4. Pre-cutoff Undo (rev between 101 and 149) -> misses rung 150, HITS earlier rung 100 cleanly with zero ghosting!
    let &(_, mid_writer, mid_id) = stroke_ids.iter().find(|(rev, _, _)| *rev >= 115 && *rev <= 135).unwrap();
    append(&mut world, mid_writer, Edit::SetStrokeVisible { stroke: mid_id, visible: false });
    compose_pair(&world, 5);
    let st5 = store.lock().unwrap().stats();
    assert_eq!(st5.milestone_hits, 4, "pre-cutoff undo (100 < rev < 150) must hit earlier rung 100");
    assert_eq!(st5.prefix_items_skipped, 150 * 3 + 100, "earlier rung 100 must skip exactly 100 prefix items");
    assert_eq!(st5.resident_rungs, MAX_RUNGS_PER_TILE, "minimax thinning preserves 3 rungs");

    // Redo of mid stroke -> misses stale 151 rung, hits rung 100 cleanly!
    append(&mut world, mid_writer, Edit::SetStrokeVisible { stroke: mid_id, visible: true });
    compose_pair(&world, 6);
    let st6 = store.lock().unwrap().stats();
    assert_eq!(st6.milestone_hits, 5);

    // 5. Early pre-cutoff Undo (rev < 50) -> misses all rungs, clean full replay with zero ghosting!
    let &(_, early_writer, early_id) = stroke_ids.iter().find(|(rev, _, _)| *rev >= 10 && *rev <= 30).unwrap();
    append(&mut world, early_writer, Edit::SetStrokeVisible { stroke: early_id, visible: false });
    compose_pair(&world, 7);
    let st7 = store.lock().unwrap().stats();
    assert_eq!(st7.misses, 2, "undo before earliest rung 50 must cleanly fall back to full replay");
}

#[test]
fn trl_chk_excludes_animated_media_pending_assets_straddling_summaries_and_cancelled_bakes() {
    use photocraft_scene::shared::SourceId;
    use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance};
    use photocraft_scene::shared::patch::PatchAssetRole;
    use std::sync::atomic::AtomicBool;

    let tile = TileKey::new(94, 0, 0).unwrap();
    let lkey = LayerTileKey::new(tile, 0);

    // (a) Animated media inside prefix (rev 5, followed by 60 strokes) -> NEVER checkpointed!
    {
        let mut world = WorldState::new(cid(), owner(0), "AnimNoCkpt".into()).unwrap();
        let h1 = AssetHash::new(&format!("{:064x}", 801u128)).unwrap();
        let h2 = AssetHash::new(&format!("{:064x}", 802u128)).unwrap();
        for i in 1..=4u128 {
            append(
                &mut world,
                0,
                Edit::AddStroke { stroke: brush_stroke(i, 0, 0, [0.8, 0.2, 0.2, 0.8], false, BlendMode::Normal, vec![[20.0, 20.0], [90.0, 90.0]], 16.0) },
            );
        }
        append(
            &mut world,
            0,
            Edit::PlaceMedia {
                media: Box::new(MediaPlacement {
                    id: MediaId::new(&hex(800)).unwrap(),
                    canvas: cid(),
                    owner: owner(0),
                    layer: 0,
                    anchor: RegionKey::default(),
                    offset: [30.0, 30.0],
                    width: 48.0,
                    height: 48.0,
                    looping: true,
                    frames: vec![
                        MediaFrame { hash: h1, byte_len: 16, width: 2, height: 2, duration_ms: 100 },
                        MediaFrame { hash: h2, byte_len: 16, width: 2, height: 2, duration_ms: 100 },
                    ],
                    provenance: Provenance {
                        source: MediaSource::Gallery { entry: SourceId::new(&hex(9800)).unwrap(), room: None, game: None, chain: 0, frame: None },
                        source_revision: 1,
                        artifact_hash: h1,
                        authors: vec![Credit { profile: owner(0), label: "Anim".into() }],
                    },
                    preserve_alpha: false,
                }),
            },
        );
        for i in 6..=65u128 {
            append(
                &mut world,
                0,
                Edit::AddStroke { stroke: brush_stroke(i, 0, 0, [0.1, 0.5, 0.9, 0.4], false, BlendMode::Normal, vec![[100.0, 20.0], [180.0, 120.0]], 14.0) },
            );
        }
        let idx = WorldSceneIndex::new(&world).unwrap();
        let q = idx.query_tile_layer(tile, 0);
        let store = Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1));
        let f1 = Arc::new(RgbaFrame { width: 2, height: 2, rgba: [255, 0, 0, 255].repeat(4) });
        let f2 = Arc::new(RgbaFrame { width: 2, height: 2, rgba: [0, 255, 0, 255].repeat(4) });
        let mut resolve = |f: &MediaFrame| Ok(Some(if f.hash == h1 { Arc::clone(&f1) } else { Arc::clone(&f2) }));

        let mut outputs = Vec::new();
        for (is_review, elapsed_ms) in [(false, 0u64), (false, 120), (true, 0), (true, 120)] {
            let params = LayerTileComposeParams {
                index: &idx,
                key: lkey,
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            };
            let oracle = compose_world_layer_tile_with_query(&params, &q, &mut resolve).unwrap();
            let ckpt = compose_world_layer_tile_with_checkpoints(&params, &q, Some(LayerTileCheckpointCtx { store: &store, is_review }), &mut resolve).unwrap();
            assert_eq!(oracle.rgba8, ckpt.rgba8);
            outputs.push(ckpt.rgba8.unwrap());
        }
        assert_ne!(outputs[0], outputs[1], "animated media must update across elapsed_ms");
        let st = store.lock().unwrap().stats();
        assert_eq!(st.inserts, 0, "animated media inside prefix must never be checkpointed");
        assert_eq!(st.resident_rungs, 0);
        assert_eq!(st.resident_review_heads, 0);
    }

    // (b) Pending assets inside prefix -> NEVER checkpointed until resolved!
    {
        let mut world = WorldState::new(cid(), owner(0), "PendingNoCkpt".into()).unwrap();
        let mask_hash = AssetHash::new(&format!("{:064x}", 811u128)).unwrap();
        for i in 1..=60u128 {
            if i == 15 {
                let patch = RasterPatch {
                    id: PatchId::new(&hex(815)).unwrap(),
                    canvas: cid(),
                    owner: owner(0),
                    layer: 0,
                    anchor: RegionKey::default(),
                    offset: [25.0, 25.0],
                    width: 40.0,
                    height: 40.0,
                    pixel_w: 8,
                    pixel_h: 8,
                    kind: PatchKind::Fill { color: Srgba { rgba: [0.2, 0.9, 0.3, 1.0] }, mask_asset: mask_hash, mask_byte_len: 16 },
                    preserve_alpha: false,
                };
                append(&mut world, 0, Edit::AddPatch { patch: Box::new(patch) });
            } else {
                append(
                    &mut world,
                    0,
                    Edit::AddStroke { stroke: brush_stroke(i, 0, 0, [0.9, 0.2, 0.2, 0.6], false, BlendMode::Normal, vec![[30.0, 30.0], [120.0, 80.0]], 16.0) },
                );
            }
        }
        let idx = WorldSceneIndex::new(&world).unwrap();
        let q = idx.query_tile_layer(tile, 0);
        let store = Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1));
        let params_missing = LayerTileComposeParams {
            index: &idx,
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
        assert_eq!(store.lock().unwrap().stats().inserts, 0, "pending assets inside prefix must block checkpoint insert");

        let decoded_mask = Arc::new(GrayFrame { width: 8, height: 8, gray: vec![255u8; 64] });
        let lookup = |h: AssetHash, r: PatchAssetRole| -> crate::Result<Option<DecodedPatchAsset>> {
            if h == mask_hash && r == PatchAssetRole::Gray8 { Ok(Some(DecodedPatchAsset::Gray(Arc::clone(&decoded_mask)))) } else { Ok(None) }
        };
        let params_ready = LayerTileComposeParams { patch_assets: Some(&lookup), ..params_missing };
        let res_ready =
            compose_world_layer_tile_with_checkpoints(&params_ready, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: false }), &mut |_| Ok(None))
                .unwrap();
        assert!(res_ready.pending_assets.is_empty());
        assert_eq!(store.lock().unwrap().stats().resident_rungs, 1, "once pending asset decodes, checkpoint must populate cleanly");
    }

    // (c) Straddling SummaryCell covering [rev 1, rev 62] while direct strokes fill revs 2..=61 ->
    //     stride-50 boundary straddles summary max_rev=62 and must NOT produce a corrupt checkpoint!
    {
        let mut world = WorldState::new(cid(), owner(0), "StraddlingSummary".into()).unwrap();
        // Tiny depth-1 red mark at rev 1 at (32, 32)
        append(
            &mut world,
            0,
            Edit::AddStroke {
                stroke: Stroke {
                    id: StrokeId::new(&hex(1)).unwrap(),
                    canvas: cid(),
                    owner: owner(0),
                    revision: 0,
                    layer: 0,
                    anchor: RegionKey { depth: 1, ..Default::default() },
                    points: vec![[3200.0, 3200.0], [3204.0, 3200.0]],
                    width: 4.0,
                    color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
                    erase: false,
                    brush: None,
                    samples: None,
                    preserve_alpha: false,
                },
            },
        );
        // 60 direct depth-0 strokes at (160, 160) — does NOT intersect the summary cell at (32, 32), so summary isn't split!
        for i in 2..=61u128 {
            append(
                &mut world,
                0,
                Edit::AddStroke { stroke: brush_stroke(i, 0, 0, [0.2, 0.4, 0.8, 0.5], false, BlendMode::Normal, vec![[150.0, 150.0], [200.0, 200.0]], 14.0) },
            );
        }
        // Tiny depth-1 blue mark at rev 62 in the SAME summary cell at (32, 32) -> summary spans [1..=62]!
        append(
            &mut world,
            0,
            Edit::AddStroke {
                stroke: Stroke {
                    id: StrokeId::new(&hex(62)).unwrap(),
                    canvas: cid(),
                    owner: owner(0),
                    revision: 0,
                    layer: 0,
                    anchor: RegionKey { depth: 1, ..Default::default() },
                    points: vec![[3200.0, 3200.0], [3204.0, 3200.0]],
                    width: 4.0,
                    color: Srgba { rgba: [0.0, 0.0, 1.0, 1.0] },
                    erase: false,
                    brush: None,
                    samples: None,
                    preserve_alpha: false,
                },
            },
        );
        let idx = WorldSceneIndex::new(&world).unwrap();
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let sum_tile = TileKey::new(lod, 0, 0).unwrap();
        let q = idx.query_tile_layer(sum_tile, 0);
        assert!(!q.summaries.is_empty(), "test requires a live sub-pixel summary");
        let store = Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1));
        let params = LayerTileComposeParams {
            index: &idx,
            key: LayerTileKey::new(sum_tile, 0),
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
        let oracle = compose_world_layer_tile_with_query(&params, &q, &mut |_| Ok(None)).unwrap();
        let ckpt = compose_world_layer_tile_with_checkpoints(&params, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: false }), &mut |_| Ok(None))
            .unwrap();
        assert_eq!(oracle.rgba8, ckpt.rgba8);
        assert_eq!(store.lock().unwrap().stats().resident_rungs, 0, "straddling summary [1..=62] must prevent stride-50 checkpoint");
    }

    // (d) Mid-bake cancellation after passing stride 50 -> aborts with ZERO checkpoint inserts!
    {
        let mut world = WorldState::new(cid(), owner(0), "CancelMidBake".into()).unwrap();
        let cancel_hash = AssetHash::new(&format!("{:064x}", 833u128)).unwrap();
        for i in 1..=58u128 {
            if i == 54 {
                append(
                    &mut world,
                    0,
                    Edit::PlaceMedia {
                        media: Box::new(MediaPlacement {
                            id: MediaId::new(&hex(833)).unwrap(),
                            canvas: cid(),
                            owner: owner(0),
                            layer: 0,
                            anchor: RegionKey::default(),
                            offset: [10.0, 10.0],
                            width: 24.0,
                            height: 24.0,
                            looping: false,
                            frames: vec![MediaFrame { hash: cancel_hash, byte_len: 16, width: 2, height: 2, duration_ms: 100 }],
                            provenance: Provenance {
                                source: MediaSource::Gallery { entry: SourceId::new(&hex(9833)).unwrap(), room: None, game: None, chain: 0, frame: None },
                                source_revision: 1,
                                artifact_hash: cancel_hash,
                                authors: vec![Credit { profile: owner(0), label: "Cancel".into() }],
                            },
                            preserve_alpha: false,
                        }),
                    },
                );
            } else {
                append(
                    &mut world,
                    0,
                    Edit::AddStroke { stroke: brush_stroke(i, 0, 0, [0.3, 0.7, 0.2, 0.7], false, BlendMode::Normal, vec![[20.0, 20.0], [100.0, 100.0]], 16.0) },
                );
            }
        }
        let idx = WorldSceneIndex::new(&world).unwrap();
        let q = idx.query_tile_layer(tile, 0);
        let store = Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1));
        let cancel = AtomicBool::new(false);
        let frame = Arc::new(RgbaFrame { width: 2, height: 2, rgba: vec![255u8; 16] });
        let params = LayerTileComposeParams {
            index: &idx,
            key: lkey,
            scope_gen: 1,
            validated_seq: 1,
            elapsed_ms: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: Some(&cancel),
        };
        let res = compose_world_layer_tile_with_checkpoints(&params, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: true }), &mut |f| {
            if f.hash == cancel_hash {
                cancel.store(true, Ordering::Relaxed);
            }
            Ok(Some(Arc::clone(&frame)))
        })
        .unwrap();
        assert!(res.cancelled);
        assert!(res.rgba8.is_none());
        let st = store.lock().unwrap().stats();
        assert_eq!(st.inserts, 0, "cancelled mid-bake compose must insert ZERO checkpoints");
        assert_eq!(st.resident_rungs, 0);
        assert_eq!(st.resident_review_heads, 0);
    }

    // (e) Live previews & live_blend must never leak into baked checkpoints.
    {
        let mut world = WorldState::new(cid(), owner(0), "NoPreviewLeak".into()).unwrap();
        for i in 1..=55u128 {
            append(
                &mut world,
                0,
                Edit::AddStroke { stroke: brush_stroke(i, 0, 0, [0.2, 0.3, 0.8, 0.6], false, BlendMode::Normal, vec![[20.0, 20.0], [90.0, 90.0]], 16.0) },
            );
        }
        let idx = WorldSceneIndex::new(&world).unwrap();
        let q = idx.query_tile_layer(tile, 0);
        let store = Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1));
        let preview_stroke = SharedStroke {
            stroke: brush_stroke(999, 1, 0, [1.0, 0.0, 0.0, 1.0], false, BlendMode::Normal, vec![[140.0, 140.0], [200.0, 200.0]], 40.0),
            device: dev(1),
            provenance: None,
            visible: true,
            created_revision: 0,
            changed_revision: 0,
        };
        let blend_rgba = vec![[1.0f32, 1.0, 0.0, 1.0]; 16 * 16];
        let blend_mask = vec![1.0f32; 16 * 16];
        let live_blend = LiveBlendPreview {
            layer: 0,
            world_rect: WorldRect::new(0, 0, 100 * coordinates::local_unit(0).unwrap(), 100 * coordinates::local_unit(0).unwrap()),
            pixel_w: 16,
            pixel_h: 16,
            premul_rgba: &blend_rgba,
            mask: &blend_mask,
        };
        let params_live = LayerTileComposeParams {
            index: &idx,
            key: lkey,
            scope_gen: 1,
            validated_seq: 1,
            elapsed_ms: 0,
            previews: std::slice::from_ref(&preview_stroke),
            live_brush: None,
            live_blend: Some(live_blend),
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: None,
        };
        let _ =
            compose_world_layer_tile_with_checkpoints(&params_live, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: false }), &mut |_| Ok(None))
                .unwrap();

        let params_clean = LayerTileComposeParams { previews: &[], live_blend: None, ..params_live };
        let oracle = compose_world_layer_tile_with_query(&params_clean, &q, &mut |_| Ok(None)).unwrap();
        let ckpt =
            compose_world_layer_tile_with_checkpoints(&params_clean, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: false }), &mut |_| Ok(None))
                .unwrap();
        assert!(max_rgba_diff(&oracle.rgba8, &ckpt.rgba8) <= 1, "live preview/blend must never ghost into static checkpoints");
    }
}

#[test]
fn rev01_incremental_review_monotonic_stepping_undo_and_backward_scrub() {
    use photocraft_scene::shared::media::AssetHash;
    use photocraft_scene::shared::patch::PatchAssetRole;

    let mut canonical = WorldState::new(cid(), owner(0), "Rev01Incremental200".into()).unwrap();
    let mask_hash = AssetHash::new(&format!("{:064x}", 901u128)).unwrap();
    let mask_frame = Arc::new(GrayFrame { width: 16, height: 16, gray: vec![230u8; 256] });
    let patch_lookup = |h: AssetHash, r: PatchAssetRole| -> crate::Result<Option<DecodedPatchAsset>> {
        if h == mask_hash && r == PatchAssetRole::Gray8 { Ok(Some(DecodedPatchAsset::Gray(Arc::clone(&mask_frame)))) } else { Ok(None) }
    };

    let mut undo_target_early = None;
    let mut undo_target_mid = None;
    for step in 1..=200u128 {
        let x = 24.0 + ((step * 19) % 150) as f64;
        let y = 24.0 + ((step * 23) % 150) as f64;
        if step == 85 {
            let sid = undo_target_early.unwrap();
            append(&mut canonical, 0, Edit::SetStrokeVisible { stroke: sid, visible: false });
        } else if step == 142 {
            let sid = undo_target_mid.unwrap();
            append(&mut canonical, 0, Edit::SetStrokeVisible { stroke: sid, visible: false });
        } else if step == 158 {
            let sid = undo_target_mid.unwrap();
            append(&mut canonical, 0, Edit::SetStrokeVisible { stroke: sid, visible: true });
        } else if step == 60 || step == 175 {
            let patch = RasterPatch {
                id: PatchId::new(&hex(4000 + step)).unwrap(),
                canvas: cid(),
                owner: owner(0),
                layer: 0,
                anchor: RegionKey::default(),
                offset: [48.0, 48.0],
                width: 48.0,
                height: 48.0,
                pixel_w: 16,
                pixel_h: 16,
                kind: PatchKind::Fill { color: Srgba { rgba: [0.15, 0.85, 0.55, 0.75] }, mask_asset: mask_hash, mask_byte_len: 32 },
                preserve_alpha: step == 175,
            };
            append(&mut canonical, 0, Edit::AddPatch { patch: Box::new(patch) });
        } else {
            let erase = step % 31 == 0;
            let pa = !erase && step % 21 == 0;
            let behind = !erase && !pa && step % 27 == 0;
            let mode = if step % 7 == 0 { BlendMode::Multiply } else { BlendMode::Normal };
            let col = [((step * 41) % 210) as f32 / 255.0 + 0.1, ((step * 73) % 210) as f32 / 255.0 + 0.1, ((step * 101) % 210) as f32 / 255.0 + 0.1, 0.75];
            let s = styled_brush_stroke(step, 0, 0, col, erase, behind, pa, mode, vec![[x, y], [x + 32.0, y + 20.0]], 20.0);
            let sid = s.id;
            append(&mut canonical, 0, Edit::AddStroke { stroke: s });
            if step == 35 {
                undo_target_early = Some(sid);
            } else if step == 120 {
                undo_target_mid = Some(sid);
            }
        }
    }

    let tile = TileKey::new(94, 0, 0).unwrap();
    let lkey = LayerTileKey::new(tile, 0);
    let store = Mutex::new(BakedCheckpointStore::new(48 * 1024 * 1024, 9));
    let mut rev_idx = WorldSceneIndex::new(&canonical.replay_to(0).unwrap()).unwrap();

    // Monotonic forward stepping rev 1 -> 200.
    for rev in 1..=200u64 {
        let _ = rev_idx.step_review_to(&canonical, rev).unwrap();
        let q = rev_idx.query_tile_layer(tile, 0);
        let params = LayerTileComposeParams {
            index: &rev_idx,
            key: lkey,
            scope_gen: 9,
            validated_seq: rev,
            elapsed_ms: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: Some(&patch_lookup),
            allow_parallel_brush: false,
            cancel: None,
        };
        let ckpt =
            compose_world_layer_tile_with_checkpoints(&params, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: true }), &mut |_| Ok(None)).unwrap();

        // Cross-check against fresh full replay at milestones, undo/redo transitions, and periodic samples.
        if rev % 25 == 0 || matches!(rev, 1 | 50 | 84 | 85 | 86 | 141 | 142 | 143 | 157 | 158 | 159 | 175 | 200) {
            let fresh_world = canonical.replay_to(rev).unwrap();
            let fresh_idx = WorldSceneIndex::new(&fresh_world).unwrap();
            let fq = fresh_idx.query_tile_layer(tile, 0);
            let fparams = LayerTileComposeParams { index: &fresh_idx, ..params };
            let oracle = compose_world_layer_tile_with_query(&fparams, &fq, &mut |_| Ok(None)).unwrap();
            let diff = max_rgba_diff(&oracle.rgba8, &ckpt.rgba8);
            assert!(diff <= 1, "Review forward step at rev {rev} diverged from fresh replay_to by {diff} LSB");
        }
    }

    let st_fwd = store.lock().unwrap().stats();
    assert!(st_fwd.review_head_hits >= 190, "expected >=190 review_head hits over 200 monotonic steps, got {st_fwd:?}");
    assert_eq!(st_fwd.resident_rungs, MAX_RUNGS_PER_TILE, "milestone rungs must promote every 50 items");
    assert_eq!(st_fwd.resident_review_heads, 1);
    assert!(
        st_fwd.tail_items_replayed < 600,
        "incremental review must replay O(N) delta items (~200-400), not O(N^2) (~20,000); got {}",
        st_fwd.tail_items_replayed
    );

    // Backward scrub 200 -> 130 -> 70 -> forward 71 -> forward 165 -> verify milestone hits + pixel parity!
    let milestone_hits_before_scrub = st_fwd.milestone_hits;
    for target_rev in [130u64, 70, 71, 165] {
        let _ = rev_idx.step_review_to(&canonical, target_rev).unwrap();
        let q = rev_idx.query_tile_layer(tile, 0);
        let params = LayerTileComposeParams {
            index: &rev_idx,
            key: lkey,
            scope_gen: 9,
            validated_seq: 1000 + target_rev,
            elapsed_ms: 0,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: Some(&patch_lookup),
            allow_parallel_brush: false,
            cancel: None,
        };
        let ckpt =
            compose_world_layer_tile_with_checkpoints(&params, &q, Some(LayerTileCheckpointCtx { store: &store, is_review: true }), &mut |_| Ok(None)).unwrap();
        let fresh_world = canonical.replay_to(target_rev).unwrap();
        let fresh_idx = WorldSceneIndex::new(&fresh_world).unwrap();
        let fq = fresh_idx.query_tile_layer(tile, 0);
        let fparams = LayerTileComposeParams { index: &fresh_idx, ..params };
        let oracle = compose_world_layer_tile_with_query(&fparams, &fq, &mut |_| Ok(None)).unwrap();
        let diff = max_rgba_diff(&oracle.rgba8, &ckpt.rgba8);
        assert!(diff <= 1, "Review scrub to rev {target_rev} diverged from fresh replay_to by {diff} LSB");
    }
    let st_scrub = store.lock().unwrap().stats();
    assert!(st_scrub.milestone_hits > milestone_hits_before_scrub, "backward scrub must hit promoted historical milestone rung: {st_scrub:?}");
}

#[test]
fn perf02_legacy_huge_capsule_respects_cooperative_cancel() {
    use super::render::compute_legacy_stroke_coverage;
    use photocraft_scene::{RegionKey, Srgba, Stroke, StrokeId};

    let canvas = cid();
    let auth = owner(0);
    // Anchor at depth 0, width = 100.0; at tile LOD 78 (16 octaves deeper than depth 0 LOD 94),
    // stroke width in tile pixels is 100 * 2^16 = 6.55e6 > 2048.0 -> hits `raster_huge_capsule`!
    // Place stroke edge right across tile (78, 0, 0) so corner fast-paths do not short-circuit.
    let stroke = Stroke {
        id: StrokeId::new(&"a".repeat(32)).unwrap(),
        canvas,
        owner: auth,
        revision: 1,
        anchor: RegionKey::default(),
        points: vec![[50.0, 0.0], [50.0, 200.0]],
        width: 100.0,
        color: Srgba { rgba: [0.9, 0.2, 0.1, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    let deep_tile = TileKey::new(78, 0, 0).unwrap();

    let uncancelled = AtomicBool::new(false);
    let cov = compute_legacy_stroke_coverage(&stroke, deep_tile, Some(&uncancelled)).unwrap();
    assert!(cov.is_some(), "uncancelled huge legacy capsule must produce coverage");

    let cancelled = AtomicBool::new(true);
    let aborted = compute_legacy_stroke_coverage(&stroke, deep_tile, Some(&cancelled)).unwrap();
    assert!(aborted.is_none(), "cancelled huge legacy capsule must abort early returning None");
}
