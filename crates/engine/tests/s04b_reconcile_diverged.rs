use std::sync::Arc;

use photocraft_engine::world_media::WorldRenderer;
use photocraft_engine::world_tiles::compose::{DecodedPatchAsset, GrayFrame, RgbaFrame, TileComposeParams, compose_world_tile};
use photocraft_engine::world_tiles::index::MAX_DIVERGED_EVENT_WALK;
use photocraft_engine::world_tiles::{LayerTileKey, SceneDirtyDelta, SceneObject, WorldSceneIndex};
use photocraft_scene::LAYER_COUNT;
use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance};
use photocraft_scene::shared::{
    AcceptedOp, DeviceId, Edit, LayerBlendMode, MediaId, OpId, PatchAssetRole, PatchId, PatchKind, RasterPatch, SourceId, WorldOp, WorldState,
};
use photocraft_scene::spatial::{TileKey, media_world_rect, patch_world_rect, select_target_lod, stroke_world_rect};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn cid() -> CanvasId {
    CanvasId::new(&hex(0x8001)).unwrap()
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(0x8100 + n)).unwrap()
}

fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex(0x8200 + n)).unwrap()
}

fn make_op(world: &WorldState, op_id: u128, writer: u128, seq: u64, action: Edit) -> WorldOp {
    WorldOp { id: OpId::new(&hex(op_id)).unwrap(), canvas: world.canvas, author: owner(writer), device: dev(writer), sequence: seq, authority_epoch: 1, action }
}

fn append(world: &mut WorldState, op_id: u128, writer: u128, action: Edit) -> WorldOp {
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(writer)).unwrap();
    let op = make_op(world, op_id, writer, seq, action);
    world.apply(&AcceptedOp { revision: rev, op: op.clone() }).unwrap();
    op
}

fn stroke_at(id: u128, writer: u128, depth: u8, layer: u8, pt: [f64; 2], width: f64, color: [f32; 4]) -> Stroke {
    Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
        canvas: cid(),
        owner: owner(writer),
        revision: 0,
        layer,
        anchor: RegionKey { depth, ..Default::default() },
        points: vec![pt, [pt[0] + width, pt[1]]],
        width,
        color: Srgba { rgba: color },
        erase: false,
        brush: None,
        samples: None,
        preserve_alpha: false,
    }
}

fn media_at(id: u128, writer: u128, layer: u8, off: [f64; 2], frame_hash: AssetHash) -> MediaPlacement {
    MediaPlacement {
        id: MediaId::new(&hex(id)).unwrap(),
        canvas: cid(),
        owner: owner(writer),
        layer,
        anchor: RegionKey::default(),
        offset: off,
        width: 24.0,
        height: 24.0,
        frames: vec![MediaFrame { hash: frame_hash, byte_len: 16, width: 2, height: 2, duration_ms: 100 }],
        looping: false,
        provenance: Provenance {
            source: MediaSource::Gallery { entry: SourceId::new(&hex(0x8800 + id)).unwrap(), room: None, game: None, chain: 0, frame: None },
            source_revision: 1,
            artifact_hash: frame_hash,
            authors: vec![Credit { profile: owner(writer), label: format!("W{writer}") }],
        },
        preserve_alpha: false,
    }
}

fn fill_patch_at(id: u128, writer: u128, layer: u8, off: [f64; 2], mask_hash: AssetHash, color: [f32; 4]) -> RasterPatch {
    RasterPatch {
        id: PatchId::new(&hex(id)).unwrap(),
        canvas: cid(),
        owner: owner(writer),
        layer,
        anchor: RegionKey::default(),
        offset: off,
        width: 24.0,
        height: 24.0,
        pixel_w: 2,
        pixel_h: 2,
        kind: PatchKind::Fill { color: Srgba { rgba: color }, mask_asset: mask_hash, mask_byte_len: 16 },
        preserve_alpha: false,
    }
}

fn assert_index_equivalent(
    reconciled: &WorldSceneIndex,
    target: &WorldState,
    tiles: &[TileKey],
    patch_assets: Option<&photocraft_engine::world_tiles::PatchAssetResolver<'_>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
) {
    let fresh = WorldSceneIndex::new(target).unwrap();
    assert_eq!(reconciled.world(), fresh.world(), "WorldState must match target exactly");
    assert_eq!(reconciled.indexed_references(), fresh.indexed_references(), "indexed_references count must match fresh build");
    assert_eq!(reconciled.world().layers, fresh.world().layers);
    assert_eq!(reconciled.world().layer_order, fresh.world().layer_order);
    assert_eq!(reconciled.populated_layer_mask(), fresh.populated_layer_mask());

    for &id in target.strokes.keys() {
        let a = reconciled.entry(SceneObject::Stroke(id)).unwrap();
        let b = fresh.entry(SceneObject::Stroke(id)).unwrap();
        assert_eq!((a.layer, a.rect, a.device, a.created_rev, a.changed_rev, a.visible), (b.layer, b.rect, b.device, b.created_rev, b.changed_rev, b.visible));
    }
    for &id in target.media.keys() {
        let a = reconciled.entry(SceneObject::Media(id)).unwrap();
        let b = fresh.entry(SceneObject::Media(id)).unwrap();
        assert_eq!((a.layer, a.rect, a.device, a.created_rev, a.changed_rev, a.visible), (b.layer, b.rect, b.device, b.created_rev, b.changed_rev, b.visible));
    }
    for &id in target.patches.keys() {
        let a = reconciled.entry(SceneObject::Patch(id)).unwrap();
        let b = fresh.entry(SceneObject::Patch(id)).unwrap();
        assert_eq!((a.layer, a.rect, a.device, a.created_rev, a.changed_rev, a.visible), (b.layer, b.rect, b.device, b.created_rev, b.changed_rev, b.visible));
    }

    for &tile in tiles {
        let qa = reconciled.query_tile(tile);
        let qb = fresh.query_tile(tile);
        let mut da = qa.direct.clone();
        let mut db = qb.direct.clone();
        da.sort_unstable();
        db.sort_unstable();
        assert_eq!(da, db, "direct query mismatch on {tile:?}");
        assert_eq!(qa.summaries.len(), qb.summaries.len(), "summary count mismatch on {tile:?}");
        for layer in 0..LAYER_COUNT as u8 {
            let lqa = reconciled.query_tile_layer(tile, layer);
            let lqb = fresh.query_tile_layer(tile, layer);
            assert_eq!(
                reconciled.layer_tile_content_hash(LayerTileKey::new(tile, layer), &lqa),
                fresh.layer_tile_content_hash(LayerTileKey::new(tile, layer), &lqb),
                "layer_tile_content_hash mismatch on {tile:?} layer {layer}"
            );
        }

        let render = |idx: &WorldSceneIndex, resolve: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>| {
            compose_world_tile(
                &TileComposeParams {
                    index: idx,
                    tile,
                    scope_gen: 1,
                    validated_seq: 1,
                    elapsed_ms: 0,
                    hidden_layers: 0,
                    previews: &[],
                    live_brush: None,
                    live_blend: None,
                    patch_assets,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                resolve,
            )
            .unwrap()
            .rgba8
        };
        let px_a = render(reconciled, resolve_media);
        let px_b = render(&fresh, resolve_media);
        assert_eq!(px_a, px_b, "composed RGBA8 pixels diverged on {tile:?}");
    }
}

#[test]
fn reconcile_diverged_peer_interleaved_shifts_undo_hide_and_multi_object_updates() {
    let media_hash = AssetHash::new(&format!("{:064x}", 0xA001u128)).unwrap();
    let mask_hash = AssetHash::new(&format!("{:064x}", 0xA002u128)).unwrap();
    let media_frame = Arc::new(RgbaFrame { width: 2, height: 2, rgba: [40, 200, 120, 255].repeat(4) });
    let mask_frame = Arc::new(GrayFrame { width: 2, height: 2, gray: vec![255; 4] });
    let patch_lookup = |hash: AssetHash, role: PatchAssetRole| -> photocraft_engine::Result<Option<DecodedPatchAsset>> {
        if hash == mask_hash && role == PatchAssetRole::Gray8 { Ok(Some(DecodedPatchAsset::Gray(Arc::clone(&mask_frame)))) } else { Ok(None) }
    };
    let mut resolve_media = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> {
        if frame.hash == media_hash { Ok(Some(Arc::clone(&media_frame))) } else { Ok(None) }
    };

    // Base world with coarse strokes, tiny depth-1 strokes (populating summary pyramid), media, and fill patch.
    let mut base = WorldState::new(cid(), owner(0), "S04bMulti".into()).unwrap();
    let peer_s0 = stroke_at(1, 2, 0, 0, [20.0, 20.0], 18.0, [1.0, 0.0, 0.0, 1.0]);
    let peer_s0_id = peer_s0.id;
    let peer_s0_rect = stroke_world_rect(&peer_s0).unwrap();
    append(&mut base, 1001, 2, Edit::AddStroke { stroke: peer_s0 });

    let base_tiny = stroke_at(2, 2, 1, 0, [3200.0, 3200.0], 4.0, [0.0, 0.8, 0.2, 1.0]);
    append(&mut base, 1002, 2, Edit::AddStroke { stroke: base_tiny });

    let peer_m0 = media_at(3, 2, 0, [60.0, 20.0], media_hash);
    let peer_m0_id = peer_m0.id;
    let peer_m0_rect = media_world_rect(&peer_m0).unwrap();
    append(&mut base, 1003, 2, Edit::PlaceMedia { media: Box::new(peer_m0) });

    let peer_p0 = fill_patch_at(4, 2, 0, [100.0, 20.0], mask_hash, [0.2, 0.2, 0.9, 1.0]);
    let peer_p0_id = peer_p0.id;
    let peer_p0_rect = patch_world_rect(&peer_p0).unwrap();
    append(&mut base, 1004, 2, Edit::AddPatch { patch: Box::new(peer_p0) });

    // Unrelated far-away stroke in tile (3, 3) that must NEVER appear in dirty_rects.
    let far = stroke_at(5, 0, 0, 0, [800.0, 800.0], 12.0, [0.5, 0.5, 0.5, 1.0]);
    let far_rect = stroke_world_rect(&far).unwrap();
    append(&mut base, 1005, 0, Edit::AddStroke { stroke: far });

    // Old optimistic display (writer 1): local stroke at (30, 80) + local tiny depth-1 stroke + local fill patch + local stroke that will be rolled back!
    let mut old = base.clone();
    let local_s1 = stroke_at(10, 1, 0, 0, [30.0, 80.0], 16.0, [0.1, 0.2, 0.9, 1.0]);
    let local_s1_rect = stroke_world_rect(&local_s1).unwrap();
    let op_local_s1 = append(&mut old, 2001, 1, Edit::AddStroke { stroke: local_s1 });

    let local_tiny = stroke_at(11, 1, 1, 0, [3200.0, 3200.0], 4.0, [0.9, 0.1, 0.9, 1.0]);
    let op_local_tiny = append(&mut old, 2002, 1, Edit::AddStroke { stroke: local_tiny });

    let local_p1 = fill_patch_at(12, 1, 0, [70.0, 80.0], mask_hash, [0.9, 0.6, 0.1, 1.0]);
    let local_p1_rect = patch_world_rect(&local_p1).unwrap();
    let op_local_p1 = append(&mut old, 2003, 1, Edit::AddPatch { patch: Box::new(local_p1) });

    let dropped_s = stroke_at(13, 1, 0, 0, [140.0, 140.0], 12.0, [0.0, 0.0, 0.0, 1.0]);
    let dropped_rect = stroke_world_rect(&dropped_s).unwrap();
    append(&mut old, 2004, 1, Edit::AddStroke { stroke: dropped_s });

    // Target state: peer interleaves 4 ops BEFORE writer 1's shifted pending ops (and dropped_s was quarantined!):
    //  - Peer adds new stroke overlapping local_s1 at (30, 80) (so chronological order changes!)
    //  - Peer hides `peer_s0`, `peer_m0`, and `peer_p0`
    //  - Then writer 1's 3 surviving ops shift to higher revisions!
    let mut target = base;
    let peer_interleaved = stroke_at(20, 2, 0, 0, [30.0, 80.0], 16.0, [0.9, 0.8, 0.0, 1.0]);
    let peer_interleaved_rect = stroke_world_rect(&peer_interleaved).unwrap();
    append(&mut target, 3001, 2, Edit::AddStroke { stroke: peer_interleaved });
    append(&mut target, 3002, 2, Edit::SetStrokeVisible { stroke: peer_s0_id, visible: false });
    append(&mut target, 3003, 2, Edit::SetMediaVisible { media: peer_m0_id, visible: false });
    append(&mut target, 3004, 2, Edit::SetPatchVisible { patch: peer_p0_id, visible: false });

    for op in [op_local_s1, op_local_tiny, op_local_p1] {
        let rev = target.revision + 1;
        target.apply(&AcceptedOp { revision: rev, op }).unwrap();
    }

    let mut idx = WorldSceneIndex::new(&old).unwrap();
    let delta: SceneDirtyDelta = idx.reconcile_diverged(&target).unwrap().expect("bounded diverged history must reconcile incrementally");
    assert_eq!(delta.full_layers, 0, "<= 256 rects per layer must stay targeted");
    for untouched_layer in 1..LAYER_COUNT as u8 {
        assert!(!delta.affects_layer(untouched_layer), "untouched layer {untouched_layer} must not be dirtied");
    }
    let dirty_rects = delta.layer_rects(0).expect("layer 0 must stay targeted");

    // Verify dirty_rects contains every changed object rect, is deduplicated, and excludes unrelated far stroke!
    assert!(dirty_rects.iter().any(|r| r.intersects(&peer_s0_rect)));
    assert!(dirty_rects.iter().any(|r| r.intersects(&peer_m0_rect)));
    assert!(dirty_rects.iter().any(|r| r.intersects(&peer_p0_rect)));
    assert!(dirty_rects.iter().any(|r| r.intersects(&local_s1_rect)));
    assert!(dirty_rects.iter().any(|r| r.intersects(&local_p1_rect)));
    assert!(dirty_rects.iter().any(|r| r.intersects(&dropped_rect)));
    assert!(dirty_rects.iter().any(|r| r.intersects(&peer_interleaved_rect)));
    assert!(!dirty_rects.iter().any(|r| r.intersects(&far_rect)), "unaffected far stroke must not be dirtied");
    for i in 0..dirty_rects.len() {
        for j in (i + 1)..dirty_rects.len() {
            assert_ne!(dirty_rects[i], dirty_rects[j], "dirty_rects must be deduplicated");
        }
    }

    let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tiles = [TileKey::new(lod, 0, 0).unwrap(), TileKey::new(lod, 3, 3).unwrap()];
    assert_index_equivalent(&idx, &target, &tiles, Some(&patch_lookup), &mut resolve_media);
    // Dropped optimistic stroke must no longer be in entries!
    assert!(idx.entry(SceneObject::Stroke(StrokeId::new(&hex(13)).unwrap())).is_none());
}

#[test]
fn reconcile_diverged_layer_metadata_diff_and_walk_limit_and_256_rect_fallbacks() {
    let mut base = WorldState::new(cid(), owner(0), "S04bFallbacks".into()).unwrap();
    append(&mut base, 1, 0, Edit::AddStroke { stroke: stroke_at(1, 0, 0, 0, [20.0, 20.0], 20.0, [0.8, 0.2, 0.2, 1.0]) });
    append(&mut base, 2, 0, Edit::AddStroke { stroke: stroke_at(2, 0, 0, 1, [20.0, 20.0], 20.0, [0.2, 0.2, 0.8, 1.0]) });

    // 1. Layer metadata diff (blend_mode / opacity / reorder) in diverged tail -> in-place with ZERO
    //    tile invalidation for the metadata-only layer (only the shifted stroke on Layer 0 is dirtied!).
    let mut old = base.clone();
    let local_op = append(&mut old, 10, 1, Edit::AddStroke { stroke: stroke_at(10, 1, 0, 0, [60.0, 60.0], 10.0, [0.0, 0.0, 0.0, 1.0]) });
    let mut target_layer = base.clone();
    let cur_l1 = target_layer.layers[1].clone();
    let exp_rev = target_layer.layers_revision;
    append(
        &mut target_layer,
        11,
        2,
        Edit::UpdateLayer {
            layer: 1,
            name: cur_l1.name,
            opacity: 0.65,
            locked: cur_l1.locked,
            blend_mode: LayerBlendMode::Multiply,
            lock_alpha: false,
            expected_revision: exp_rev,
        },
    );
    target_layer.apply(&AcceptedOp { revision: target_layer.revision + 1, op: local_op }).unwrap();

    let mut idx = WorldSceneIndex::new(&old).unwrap();
    let layer_delta = idx.reconcile_diverged(&target_layer).unwrap().expect("layer metadata diff must reconcile in-place");
    assert_eq!(layer_delta.full_layers, 0, "UpdateLayer must not trigger full_layers invalidation");
    assert!(!layer_delta.affects_layer(1), "UpdateLayer on layer 1 must emit zero tile invalidations for layer 1");
    assert!(layer_delta.affects_layer(0), "shifted stroke on layer 0 must still dirty layer 0");
    let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    assert_index_equivalent(&idx, &target_layer, &[TileKey::new(lod, 0, 0).unwrap()], None, &mut |_| Ok(None));

    // Pure metadata-only divergence (no stroke/media/patch changes) must return an empty SceneDirtyDelta.
    let mut meta_target = base.clone();
    let lr = meta_target.layers_revision;
    append(&mut meta_target, 12, 2, Edit::ReorderLayers { order: [1, 0, 2, 3, 4, 5, 6, 7], expected_revision: lr });
    let mut idx_meta = WorldSceneIndex::new(&base).unwrap();
    let meta_delta = idx_meta.reconcile_diverged(&meta_target).unwrap().expect("reorder must reconcile in-place");
    assert!(meta_delta.is_empty(), "pure ReorderLayers divergence must emit an empty SceneDirtyDelta");
    assert_index_equivalent(&idx_meta, &meta_target, &[TileKey::new(lod, 0, 0).unwrap()], None, &mut |_| Ok(None));

    // 2. > 256 distinct dirty rects on layer 0 (still <= MAX_DIVERGED_EVENT_WALK) -> promotes ONLY layer 0 into full_layers!
    let mut target_270 = base.clone();
    for i in 0..270u128 {
        append(
            &mut target_270,
            5000 + i,
            2,
            Edit::AddStroke { stroke: stroke_at(5000 + i, 2, 0, 0, [(i % 20) as f64 * 12.0, (i / 20) as f64 * 12.0], 4.0, [0.3, 0.4, 0.5, 1.0]) },
        );
    }
    let mut idx_270 = WorldSceneIndex::new(&old).unwrap();
    let delta_270 = idx_270.reconcile_diverged(&target_270).unwrap().expect(">256 rects must reconcile in-place");
    assert_eq!(delta_270.full_layers, 1u8 << 0, ">256 distinct dirty rects on layer 0 must promote ONLY layer 0 into full_layers");
    assert!(!delta_270.affects_layer(1), "layer 0 overflow must not cross-contaminate layer 1");
    assert_index_equivalent(&idx_270, &target_270, &[TileKey::new(lod, 0, 0).unwrap()], None, &mut |_| Ok(None));

    // 3. > MAX_DIVERGED_EVENT_WALK (1024) -> `Ok(None)` fallback without mutating index or cloning WorldRenderer!
    let mut target_huge = base.clone();
    for i in 0..(MAX_DIVERGED_EVENT_WALK as u128 + 10) {
        append(
            &mut target_huge,
            20_000 + i,
            2,
            Edit::AddStroke { stroke: stroke_at(20_000 + i, 2, 0, 0, [(i % 32) as f64 * 5.0, (i / 32) as f64 * 5.0], 2.0, [0.1, 0.1, 0.1, 1.0]) },
        );
    }
    let mut renderer_huge = WorldRenderer::new(&old).unwrap();
    let ptr_before = Arc::as_ptr(renderer_huge.index());
    let huge_res = renderer_huge.reconcile_diverged(&target_huge).unwrap();
    assert_eq!(huge_res, None, "> MAX_DIVERGED_EVENT_WALK must return Ok(None) for full rebuild fallback");
    assert_eq!(Arc::as_ptr(renderer_huge.index()), ptr_before, "Ok(None) fallback must not clone Arc<WorldSceneIndex>");
    assert_eq!(renderer_huge.world(), &old, "Ok(None) fallback must leave existing index unmutated");

    // 4. HIC-14 fallible pre-pass before mutation: invalid target returns Err and leaves `self` untouched!
    let mut invalid_target = target_layer.clone();
    // Corrupt one stroke's layer to out-of-bounds (9 >= LAYER_COUNT) directly on the target WorldState.
    if let Some(shared) = invalid_target.strokes.values_mut().next() {
        shared.stroke.layer = 9;
    }
    let mut renderer_err = WorldRenderer::new(&old).unwrap();
    let ptr_err = Arc::as_ptr(renderer_err.index());
    let err = renderer_err.reconcile_diverged(&invalid_target).unwrap_err();
    assert!(!err.to_string().is_empty());
    assert_eq!(Arc::as_ptr(renderer_err.index()), ptr_err, "Err pre-pass must not clone or mutate index");
    assert_eq!(renderer_err.world(), &old, "Err pre-pass must leave existing WorldSceneIndex intact");
}
