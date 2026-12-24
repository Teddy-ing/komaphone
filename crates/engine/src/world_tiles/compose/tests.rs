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
