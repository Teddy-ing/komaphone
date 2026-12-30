use std::sync::Arc;
use std::time::Instant;

use photocraft_color::BlendMode;
use photocraft_engine::world_brush::{
    MAX_BRUSH_WORK_SAMPLES, composite_brush_onto_layer, pack_world_layer_tile_rgba8, rasterize_world_stroke_in_tile, to_stroke_brush,
};
use photocraft_engine::world_media::WorldRenderer;
use photocraft_engine::world_tiles::compose::{
    DecodedPatchAsset, GrayFrame, LayerTileComposeParams, RgbaFrame, TileComposeParams, compose_world_layer_tile, compose_world_tile,
};
use photocraft_engine::world_tiles::index::POLYLINE_CHUNK_PTS;
use photocraft_engine::world_tiles::{LayerTileKey, SceneObject, WorldSceneIndex};
use photocraft_paint::presets;
use photocraft_scene::brush::{BrushSmoothing, StrokeBrush};
use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance};
use photocraft_scene::shared::{
    AcceptedOp, DeviceId, Edit, LayerBlendMode, MediaId, OpId, PatchAssetRole, PatchId, PatchKind, RasterPatch, SourceId, WorldOp, WorldState,
};
use photocraft_scene::spatial::{TILE_PHYSICAL, TileKey, pixel_ticks, select_target_lod, stroke_world_rect};
use photocraft_scene::{CanvasId, LAYER_COUNT, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, Wide, coordinates};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn cid(seed: u128) -> CanvasId {
    CanvasId::new(&hex(0xC000_0000 + seed)).unwrap()
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(0xA000_0000 + n)).unwrap()
}

fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex(0xD000_0000 + n)).unwrap()
}

fn append_action(world: &mut WorldState, op_seed: u128, writer: u128, action: Edit) -> AcceptedOp {
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(writer)).unwrap();
    let ev = AcceptedOp {
        revision: rev,
        op: WorldOp {
            id: OpId::new(&hex(0xE000_0000_0000 + op_seed)).unwrap(),
            canvas: world.canvas,
            author: owner(writer),
            device: dev(writer),
            sequence: seq,
            authority_epoch: 1,
            action,
        },
    };
    world.apply(&ev).unwrap();
    ev
}

fn simple_stroke(canvas: CanvasId, id: u128, writer: u128, layer_depth: (u8, u8), pts: Vec<[f64; 2]>, width: f64, color: [f32; 4]) -> Stroke {
    let (layer, depth) = layer_depth;
    Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
        canvas,
        owner: owner(writer),
        revision: 0,
        layer,
        anchor: RegionKey { depth, x: Wide(0), y: Wide(0) },
        points: pts,
        width,
        color: Srgba { rgba: color },
        erase: false,
        brush: None,
        samples: None,
        preserve_alpha: false,
    }
}

fn hard_round_brush(size: f32, color: [f32; 4], smoothing: Option<BrushSmoothing>) -> StrokeBrush {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = size;
    b.color = color;
    b.opacity = color[3];
    b.mode = BlendMode::Normal;
    b.smoothing.enabled = false;
    b.smoothing.amount = 0.0;
    let mut sb = to_stroke_brush(&b, 1.0, false).unwrap();
    sb.smoothing = smoothing;
    sb
}

fn sample_media(canvas: CanvasId, id: u128, writer: u128, layer: u8, off: [f64; 2], hash: AssetHash) -> MediaPlacement {
    MediaPlacement {
        id: MediaId::new(&hex(id)).unwrap(),
        canvas,
        owner: owner(writer),
        layer,
        anchor: RegionKey::default(),
        offset: off,
        width: 32.0,
        height: 32.0,
        frames: vec![MediaFrame { hash, byte_len: 16, width: 2, height: 2, duration_ms: 100 }],
        looping: false,
        provenance: Provenance {
            source: MediaSource::Gallery { entry: SourceId::new(&hex(0x9000 + id)).unwrap(), room: None, game: None, chain: 0, frame: None },
            source_revision: 1,
            artifact_hash: hash,
            authors: vec![Credit { profile: owner(writer), label: format!("U{writer}") }],
        },
        preserve_alpha: false,
    }
}

fn sample_fill_patch(canvas: CanvasId, id: u128, writer: u128, layer: u8, off: [f64; 2], hash: AssetHash, color: [f32; 4]) -> RasterPatch {
    RasterPatch {
        id: PatchId::new(&hex(id)).unwrap(),
        canvas,
        owner: owner(writer),
        layer,
        anchor: RegionKey::default(),
        offset: off,
        width: 32.0,
        height: 32.0,
        pixel_w: 2,
        pixel_h: 2,
        kind: PatchKind::Fill { color: Srgba { rgba: color }, mask_asset: hash, mask_byte_len: 16 },
        preserve_alpha: false,
    }
}

fn assert_only_layer_mutated(before: &WorldSceneIndex, after: &WorldSceneIndex, mutated: u8, context: &str) {
    for l in 0..LAYER_COUNT as u8 {
        if l == mutated {
            assert!(!before.layers_ptr_eq(after, l), "{context}: mutated layer {l} must allocate a new Arc");
            assert_ne!(before.layer_state_ptr(l), after.layer_state_ptr(l), "{context}: mutated layer {l} pointer must differ");
        } else {
            assert!(before.layers_ptr_eq(after, l), "{context}: untouched layer {l} must preserve Arc::ptr_eq");
            assert_eq!(before.layer_state_ptr(l), after.layer_state_ptr(l), "{context}: untouched layer {l} pointer must match");
        }
    }
}

fn assert_all_layers_shared(before: &WorldSceneIndex, after: &WorldSceneIndex, context: &str) {
    for l in 0..LAYER_COUNT as u8 {
        assert!(before.layers_ptr_eq(after, l), "{context}: layer {l} must preserve Arc::ptr_eq");
    }
}

fn assert_tile_single_stroke_0lsb(idx: &WorldSceneIndex, stroke: &Stroke, tile: TileKey, layer: u8) -> bool {
    let composed = compose_world_layer_tile(
        &LayerTileComposeParams {
            index: idx,
            key: LayerTileKey::new(tile, layer),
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
    let mut work = 0u64;
    let direct_raster = rasterize_world_stroke_in_tile(stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None).unwrap();
    let oracle_rgba8 = direct_raster.and_then(|r| {
        let mut buf = vec![[0.0f32; 4]; (TILE_PHYSICAL * TILE_PHYSICAL) as usize];
        composite_brush_onto_layer(&r, &mut buf, TILE_PHYSICAL, false, |_| {});
        pack_world_layer_tile_rgba8(tile, layer, &buf, false)
    });
    assert_eq!(composed.rgba8, oracle_rgba8, "0-LSB mismatch on layer {layer} tile {tile:?}");
    composed.rgba8.is_some()
}

fn assert_index_matches_fresh(
    actual: &WorldSceneIndex,
    target: &WorldState,
    tiles: &[TileKey],
    patch_assets: Option<&photocraft_engine::world_tiles::PatchAssetResolver<'_>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
) {
    let fresh = WorldSceneIndex::new(target).unwrap();
    assert_eq!(actual.world(), fresh.world(), "WorldState must match target exactly");
    assert_eq!(actual.indexed_references(), fresh.indexed_references(), "indexed_references mismatch");
    assert_eq!(actual.populated_layer_mask(), fresh.populated_layer_mask(), "populated_layer_mask mismatch");
    for layer in 0..LAYER_COUNT as u8 {
        assert_eq!(actual.layer_object_count(layer), fresh.layer_object_count(layer), "layer {layer} object count mismatch");
    }
    for &id in target.strokes.keys() {
        let a = actual.entry(SceneObject::Stroke(id)).unwrap();
        let b = fresh.entry(SceneObject::Stroke(id)).unwrap();
        assert_eq!(
            (a.layer, a.rect, a.device, a.created_rev, a.changed_rev, a.visible, a.polyline_chunks.as_deref()),
            (b.layer, b.rect, b.device, b.created_rev, b.changed_rev, b.visible, b.polyline_chunks.as_deref())
        );
    }
    for &id in target.media.keys() {
        let a = actual.entry(SceneObject::Media(id)).unwrap();
        let b = fresh.entry(SceneObject::Media(id)).unwrap();
        assert_eq!((a.layer, a.rect, a.device, a.created_rev, a.changed_rev, a.visible), (b.layer, b.rect, b.device, b.created_rev, b.changed_rev, b.visible));
    }
    for &id in target.patches.keys() {
        let a = actual.entry(SceneObject::Patch(id)).unwrap();
        let b = fresh.entry(SceneObject::Patch(id)).unwrap();
        assert_eq!((a.layer, a.rect, a.device, a.created_rev, a.changed_rev, a.visible), (b.layer, b.rect, b.device, b.created_rev, b.changed_rev, b.visible));
    }
    for &tile in tiles {
        let qa = actual.query_tile(tile);
        let qb = fresh.query_tile(tile);
        let mut da = qa.direct.clone();
        let mut db = qb.direct.clone();
        da.sort_unstable();
        db.sort_unstable();
        assert_eq!(da, db, "direct query mismatch on {tile:?}");
        assert_eq!(qa.summaries.len(), qb.summaries.len(), "summary count mismatch on {tile:?}");
        for layer in 0..LAYER_COUNT as u8 {
            let lqa = actual.query_tile_layer(tile, layer);
            let lqb = fresh.query_tile_layer(tile, layer);
            assert_eq!(
                actual.layer_tile_content_hash(LayerTileKey::new(tile, layer), &lqa),
                fresh.layer_tile_content_hash(LayerTileKey::new(tile, layer), &lqb),
                "content hash mismatch on {tile:?} layer {layer}"
            );
        }
        let px_a = compose_world_tile(
            &TileComposeParams {
                index: actual,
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
            resolve_media,
        )
        .unwrap()
        .rgba8;
        let px_b = compose_world_tile(
            &TileComposeParams {
                index: &fresh,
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
            resolve_media,
        )
        .unwrap()
        .rgba8;
        assert_eq!(px_a, px_b, "composed tile pixels diverged on {tile:?}");
    }
}

#[test]
fn world_scene_index_per_layer_cow_isolates_untouched_layers_across_all_edit_kinds() {
    let canvas = cid(1);
    let mut world = WorldState::new(canvas, owner(0), "PerLayerCowIsolation".into()).unwrap();
    let media_hash = AssetHash::new(&format!("{:064x}", 0x1111u128)).unwrap();
    let mask_hash = AssetHash::new(&format!("{:064x}", 0x2222u128)).unwrap();

    // Seed all 8 layers with both depth-0 strokes and depth-1 tiny strokes (populating summaries).
    let mut op_seq = 1u128;
    for l in 0..LAYER_COUNT as u8 {
        let base_x = f64::from(l) * 40.0 + 10.0;
        let s = simple_stroke(canvas, 100 + u128::from(l), 1, (l, 0), vec![[base_x, 20.0], [base_x + 24.0, 20.0]], 8.0, [0.8, 0.2, 0.2, 1.0]);
        append_action(&mut world, op_seq, 1, Edit::AddStroke { stroke: s });
        op_seq += 1;
        let tiny = simple_stroke(canvas, 200 + u128::from(l), 1, (l, 1), vec![[3200.0, 3200.0], [3205.0, 3200.0]], 4.0, [0.2, 0.8, 0.2, 1.0]);
        append_action(&mut world, op_seq, 1, Edit::AddStroke { stroke: tiny });
        op_seq += 1;
    }
    let m0 = sample_media(canvas, 300, 1, 3, [60.0, 60.0], media_hash);
    let m0_id = m0.id;
    append_action(&mut world, op_seq, 1, Edit::PlaceMedia { media: Box::new(m0) });
    op_seq += 1;
    let p0 = sample_fill_patch(canvas, 400, 1, 4, [120.0, 60.0], mask_hash, [0.2, 0.3, 0.9, 1.0]);
    let p0_id = p0.id;
    append_action(&mut world, op_seq, 1, Edit::AddPatch { patch: Box::new(p0) });
    op_seq += 1;

    let mut renderer = WorldRenderer::new(&world).unwrap();
    assert!(renderer.index().layer_state_ptr(LAYER_COUNT as u8).is_none());
    assert!(!renderer.index().layers_ptr_eq(renderer.index(), LAYER_COUNT as u8));

    // 1. AddStroke on Layer 2 -> ONLY Layer 2 Arc changes; visible_media & visible_patches untouched.
    let before_add = Arc::clone(renderer.index());
    let s_l2 = simple_stroke(canvas, 501, 1, (2, 0), vec![[50.0, 150.0], [110.0, 150.0]], 10.0, [0.1, 0.4, 0.9, 1.0]);
    let s_l2_id = s_l2.id;
    let ev_add = append_action(&mut world, op_seq, 1, Edit::AddStroke { stroke: s_l2 });
    op_seq += 1;
    assert!(renderer.apply_accepted(&ev_add).unwrap().affects_layer(2));
    assert_only_layer_mutated(&before_add, renderer.index(), 2, "AddStroke L2");
    assert!(before_add.visible_media_ptr_eq(renderer.index()));
    assert!(before_add.visible_patches_ptr_eq(renderer.index()));

    // 2. Duplicate apply_accepted -> ALL 8 layers preserve Arc::ptr_eq.
    let before_dup = Arc::clone(renderer.index());
    assert!(renderer.apply_accepted(&ev_add).unwrap().is_empty());
    assert_all_layers_shared(&before_dup, renderer.index(), "Duplicate apply_accepted");

    // 3. SetStrokeVisible(false / true) on Layer 2 -> ONLY Layer 2 changes.
    for visible in [false, true] {
        let before_vis = Arc::clone(renderer.index());
        let ev_vis = append_action(&mut world, op_seq, 1, Edit::SetStrokeVisible { stroke: s_l2_id, visible });
        op_seq += 1;
        let _ = renderer.apply_accepted(&ev_vis).unwrap();
        assert_only_layer_mutated(&before_vis, renderer.index(), 2, "SetStrokeVisible L2");
        assert!(before_vis.visible_media_ptr_eq(renderer.index()));
        assert!(before_vis.visible_patches_ptr_eq(renderer.index()));
    }

    // 4. SetMediaVisible on Layer 3 -> ONLY Layer 3 + visible_media change; visible_patches stays shared.
    let before_media = Arc::clone(renderer.index());
    let ev_media = append_action(&mut world, op_seq, 1, Edit::SetMediaVisible { media: m0_id, visible: false });
    op_seq += 1;
    let _ = renderer.apply_accepted(&ev_media).unwrap();
    assert_only_layer_mutated(&before_media, renderer.index(), 3, "SetMediaVisible L3");
    assert!(!before_media.visible_media_ptr_eq(renderer.index()));
    assert!(before_media.visible_patches_ptr_eq(renderer.index()));

    // 5. SetPatchVisible on Layer 4 -> ONLY Layer 4 + visible_patches change; visible_media stays shared.
    let before_patch = Arc::clone(renderer.index());
    let ev_patch = append_action(&mut world, op_seq, 1, Edit::SetPatchVisible { patch: p0_id, visible: false });
    op_seq += 1;
    let _ = renderer.apply_accepted(&ev_patch).unwrap();
    assert_only_layer_mutated(&before_patch, renderer.index(), 4, "SetPatchVisible L4");
    assert!(before_patch.visible_media_ptr_eq(renderer.index()));
    assert!(!before_patch.visible_patches_ptr_eq(renderer.index()));

    // 6. UpdateLayer & ReorderLayers -> ALL 8 layers preserve Arc::ptr_eq!
    let before_meta = Arc::clone(renderer.index());
    let l1 = world.layers[1].clone();
    let lr = world.layers_revision;
    let ev_upd = append_action(
        &mut world,
        op_seq,
        1,
        Edit::UpdateLayer {
            layer: 1,
            name: l1.name,
            opacity: 0.55,
            locked: l1.locked,
            blend_mode: LayerBlendMode::Multiply,
            lock_alpha: false,
            expected_revision: lr,
        },
    );
    op_seq += 1;
    assert!(renderer.apply_accepted(&ev_upd).unwrap().is_empty());
    let lr2 = world.layers_revision;
    let ev_reord = append_action(&mut world, op_seq, 1, Edit::ReorderLayers { order: [1, 0, 2, 3, 4, 5, 6, 7], expected_revision: lr2 });
    assert!(renderer.apply_accepted(&ev_reord).unwrap().is_empty());
    assert_all_layers_shared(&before_meta, renderer.index(), "UpdateLayer + ReorderLayers");

    // 7. No-op and invalid `WorldRenderer::step_review_to` must NOT even clone the outer `Arc<WorldSceneIndex>`.
    let outer_before = Arc::clone(renderer.index());
    assert!(renderer.step_review_to(&world, world.revision).unwrap().is_empty());
    assert!(Arc::ptr_eq(&outer_before, renderer.index()), "no-op step_review_to must not clone Arc<WorldSceneIndex>");
    assert!(renderer.step_review_to(&world, world.revision + 1).is_err());
    assert!(Arc::ptr_eq(&outer_before, renderer.index()), "invalid step_review_to must not clone Arc<WorldSceneIndex>");
}

fn build_15k_single_layer_world(canvas: CanvasId) -> (WorldState, Vec<StrokeId>) {
    let mut world = WorldState::new(canvas, owner(0), "15kSingleLayerCow".into()).unwrap();
    append_action(
        &mut world,
        1,
        1,
        Edit::AddStroke { stroke: simple_stroke(canvas, 1, 1, (0, 0), vec![[20.0, 20.0], [60.0, 20.0]], 8.0, [1.0, 0.0, 0.0, 1.0]) },
    );
    append_action(
        &mut world,
        2,
        1,
        Edit::AddStroke { stroke: simple_stroke(canvas, 2, 1, (2, 0), vec![[20.0, 60.0], [60.0, 60.0]], 8.0, [0.0, 0.0, 1.0, 1.0]) },
    );

    let mut undo_ids = Vec::with_capacity(30);
    for i in 0..15_000u128 {
        let gx = ((i * 73) % 1920) as f64 + 32.0;
        let gy = ((i * 137) % 1920) as f64 + 32.0;
        let span = if i % 10 == 0 { 96.0 } else { 24.0 };
        let s = simple_stroke(canvas, 100 + i, 1, (1, 0), vec![[gx, gy], [gx + span, gy + span * 0.5]], 10.0, [0.2, 0.5, 0.8, 1.0]);
        if i >= 14_970 {
            undo_ids.push(s.id);
        }
        append_action(&mut world, 100 + i, 1, Edit::AddStroke { stroke: s });
    }
    (world, undo_ids)
}

#[test]
fn world_scene_index_15k_single_layer_make_mut_apply_and_undo_stays_fast_and_isolated() {
    let canvas = cid(2);
    let (mut world, undo_ids) = build_15k_single_layer_world(canvas);
    assert_eq!(world.strokes.len(), 15_002);

    let mut renderer = WorldRenderer::new(&world).unwrap();
    assert_eq!(renderer.index().layer_object_count(1), 15_000);
    assert_eq!(renderer.index().layer_object_count(0), 1);
    assert_eq!(renderer.index().layer_object_count(2), 1);

    // Measure 25 new commits + 25 Undos on Layer 1 while holding an external Arc clone on EVERY op!
    let mut timings_us = Vec::with_capacity(50);
    let mut op_seed = 50_000u128;
    for k in 0..25u128 {
        let gx = ((k * 97) % 1800) as f64 + 40.0;
        let gy = ((k * 151) % 1800) as f64 + 40.0;
        let s = simple_stroke(canvas, 20_000 + k, 1, (1, 0), vec![[gx, gy], [gx + 30.0, gy + 10.0]], 10.0, [0.9, 0.3, 0.1, 1.0]);
        let ev = append_action(&mut world, op_seed, 1, Edit::AddStroke { stroke: s });
        op_seed += 1;

        let snapshot = Arc::clone(renderer.index());
        let t0 = Instant::now();
        let delta = renderer.apply_accepted(&ev).unwrap();
        timings_us.push(t0.elapsed().as_micros());

        assert!(delta.affects_layer(1) && !delta.affects_layer(0) && !delta.affects_layer(2));
        assert_only_layer_mutated(&snapshot, renderer.index(), 1, "15k AddStroke L1");
        assert!(snapshot.visible_media_ptr_eq(renderer.index()));
        assert!(snapshot.visible_patches_ptr_eq(renderer.index()));
    }

    for &stroke_id in undo_ids.iter().take(25) {
        let ev = append_action(&mut world, op_seed, 1, Edit::SetStrokeVisible { stroke: stroke_id, visible: false });
        op_seed += 1;

        let snapshot = Arc::clone(renderer.index());
        let t0 = Instant::now();
        let delta = renderer.apply_accepted(&ev).unwrap();
        timings_us.push(t0.elapsed().as_micros());

        assert!(delta.affects_layer(1));
        assert_only_layer_mutated(&snapshot, renderer.index(), 1, "15k Undo L1");
    }

    timings_us.sort_unstable();
    let median_us = timings_us[timings_us.len() / 2];
    let p95_us = timings_us[(timings_us.len() * 95) / 100];
    let max_us = *timings_us.last().unwrap();
    eprintln!("15k single-layer Arc::make_mut + apply_accepted/undo: median={median_us}us p95={p95_us}us max={max_us}us");
    let budget_us = if cfg!(debug_assertions) { 5_000 } else { 1_000 };
    assert!(median_us < budget_us, "15k single-layer Arc::make_mut + apply_accepted/undo too slow: median={median_us}us p95={p95_us}us (budget={budget_us}us)");

    let fresh = WorldSceneIndex::new(&world).unwrap();
    assert_eq!(renderer.index().indexed_references(), fresh.indexed_references());
    assert_eq!(renderer.index().populated_layer_mask(), fresh.populated_layer_mask());
    for l in 0..LAYER_COUNT as u8 {
        assert_eq!(renderer.index().layer_object_count(l), fresh.layer_object_count(l));
    }
    for (tx, ty) in [(0, 0), (1, 1), (3, 2), (6, 5)] {
        let tile = TileKey::new(94, tx, ty).unwrap();
        for l in [0u8, 1, 2] {
            let qa = renderer.index().query_tile_layer(tile, l);
            let qb = fresh.query_tile_layer(tile, l);
            assert_eq!(
                renderer.index().layer_tile_content_hash(LayerTileKey::new(tile, l), &qa),
                fresh.layer_tile_content_hash(LayerTileKey::new(tile, l), &qb),
                "15k single-layer tile ({tx},{ty}) layer {l} hash mismatch"
            );
        }
    }
}

#[test]
fn forked_multichunk_event_log_step_review_and_reconcile_match_fresh_rebuild() {
    let canvas = cid(3);
    let media_hash = AssetHash::new(&format!("{:064x}", 0x3333u128)).unwrap();
    let mask_hash = AssetHash::new(&format!("{:064x}", 0x4444u128)).unwrap();
    let media_frame = Arc::new(RgbaFrame { width: 2, height: 2, rgba: [30, 180, 90, 255].repeat(4) });
    let mask_frame = Arc::new(GrayFrame { width: 2, height: 2, gray: vec![255; 4] });
    let patch_lookup = |hash: AssetHash, role: PatchAssetRole| -> photocraft_engine::Result<Option<DecodedPatchAsset>> {
        if hash == mask_hash && role == PatchAssetRole::Gray8 { Ok(Some(DecodedPatchAsset::Gray(Arc::clone(&mask_frame)))) } else { Ok(None) }
    };
    let mut resolve_media = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> {
        if frame.hash == media_hash { Ok(Some(Arc::clone(&media_frame))) } else { Ok(None) }
    };

    // Build a >700-op history while taking periodic snapshots to force irregular fork-sealed chunks in CowEventLog!
    let mut canonical = WorldState::new(canvas, owner(0), "ForkedMultiChunk".into()).unwrap();
    let mut pinned_forks: Vec<WorldState> = Vec::new();
    let fork_revs = [13u64, 77, 199, 255, 256, 257, 340, 412, 511, 512, 513, 600, 640, 690];
    let mut stroke_ids: Vec<StrokeId> = Vec::new();

    for step in 0..720u128 {
        let op_seed = step + 1;
        let layer = (step % 3) as u8;
        if step == 150 {
            let m = sample_media(canvas, 8001, 1, 1, [40.0, 40.0], media_hash);
            append_action(&mut canonical, op_seed, 1, Edit::PlaceMedia { media: Box::new(m) });
        } else if step == 310 {
            let p = sample_fill_patch(canvas, 8002, 1, 2, [90.0, 40.0], mask_hash, [0.8, 0.4, 0.1, 1.0]);
            append_action(&mut canonical, op_seed, 1, Edit::AddPatch { patch: Box::new(p) });
        } else if step % 45 == 44 && !stroke_ids.is_empty() {
            let target_id = stroke_ids[(step as usize / 45) % stroke_ids.len()];
            append_action(&mut canonical, op_seed, 1, Edit::SetStrokeVisible { stroke: target_id, visible: (step % 90) != 44 });
        } else if step == 460 {
            let lr = canonical.layers_revision;
            append_action(&mut canonical, op_seed, 1, Edit::ReorderLayers { order: [0, 2, 1, 3, 4, 5, 6, 7], expected_revision: lr });
        } else if step % 25 == 0 {
            let x = 3200.0 + ((step * 7) % 120) as f64;
            let s = simple_stroke(canvas, 10_000 + step, 1, (layer, 1), vec![[x, 3200.0], [x + 4.0, 3200.0]], 4.0, [0.2, 0.7, 0.9, 1.0]);
            stroke_ids.push(s.id);
            append_action(&mut canonical, op_seed, 1, Edit::AddStroke { stroke: s });
        } else {
            let x = ((step * 31) % 400) as f64 + 16.0;
            let y = ((step * 47) % 400) as f64 + 16.0;
            let s = simple_stroke(canvas, 10_000 + step, 1, (layer, 0), vec![[x, y], [x + 22.0, y + 8.0]], 10.0, [0.8, 0.2, 0.4, 1.0]);
            stroke_ids.push(s.id);
            append_action(&mut canonical, op_seed, 1, Edit::AddStroke { stroke: s });
        }
        if fork_revs.contains(&canonical.revision) {
            pinned_forks.push(canonical.clone());
        }
    }
    assert_eq!(canonical.revision, 720);
    assert!(canonical.events_after(0, 256).unwrap().len() < 256, "fork at rev 13 must seal chunk 0 short of 256");

    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tiles = [TileKey::new(lod, 0, 0).unwrap(), TileKey::new(lod, 1, 1).unwrap()];

    // Step review forward & backward across every chunk/fork boundary!
    let base_zero = canonical.replay_to(0).unwrap();
    let mut review_renderer = WorldRenderer::new(&base_zero).unwrap();
    for &target_rev in &[50u64, 260, 520, 720, 610, 240, 480, 720] {
        let before = Arc::clone(review_renderer.index());
        let _delta = review_renderer.step_review_to(&canonical, target_rev).unwrap();
        for untouched in 3..LAYER_COUNT as u8 {
            assert!(before.layers_ptr_eq(review_renderer.index(), untouched), "step_review_to({target_rev}) must preserve untouched layer {untouched}");
        }
        let expected_world = canonical.replay_to(target_rev).unwrap();
        assert_index_matches_fresh(review_renderer.index(), &expected_world, &tiles, Some(&patch_lookup), &mut resolve_media);
    }

    // Reconcile diverged across a forked multi-chunk (>640 rev) base where `events_after` would short-read!
    let fork_base = pinned_forks.iter().find(|w| w.revision == 640).unwrap().clone();
    let mut old_display = fork_base.clone();
    let mut surviving_local_ops = Vec::new();
    for k in 0..15u128 {
        let s = simple_stroke(canvas, 30_000 + k, 1, (6, 0), vec![[20.0 + k as f64 * 10.0, 200.0], [40.0 + k as f64 * 10.0, 200.0]], 8.0, [0.1, 0.2, 0.9, 1.0]);
        let ev = append_action(&mut old_display, 80_000 + k, 1, Edit::AddStroke { stroke: s });
        if k < 12 {
            surviving_local_ops.push(ev.op);
        }
        if k == 5 {
            pinned_forks.push(old_display.clone());
        }
    }

    let mut target = fork_base;
    for k in 0..20u128 {
        let s = simple_stroke(canvas, 40_000 + k, 2, (7, 0), vec![[20.0 + k as f64 * 10.0, 240.0], [40.0 + k as f64 * 10.0, 240.0]], 8.0, [0.9, 0.6, 0.1, 1.0]);
        append_action(&mut target, 90_000 + k, 2, Edit::AddStroke { stroke: s });
        if k == 7 {
            pinned_forks.push(target.clone());
        }
    }
    for op in surviving_local_ops {
        let rev = target.revision + 1;
        target.apply(&AcceptedOp { revision: rev, op }).unwrap();
    }

    let mut rec_renderer = WorldRenderer::new(&old_display).unwrap();
    let before_rec = Arc::clone(rec_renderer.index());
    let delta = rec_renderer.reconcile_diverged(&target).unwrap().expect("forked multi-chunk history must reconcile in-place, never short-read");
    assert!(delta.affects_layer(6) && delta.affects_layer(7));
    for untouched in 0..=5u8 {
        assert!(!delta.affects_layer(untouched), "untouched layer {untouched} must not be dirtied");
        assert!(before_rec.layers_ptr_eq(rec_renderer.index(), untouched), "reconcile_diverged must preserve untouched layer {untouched} Arc::ptr_eq");
    }
    assert_index_matches_fresh(rec_renderer.index(), &target, &tiles, Some(&patch_lookup), &mut resolve_media);
    assert!(!pinned_forks.is_empty());
}

fn build_hollow_square_loop_points(min_xy: f64, max_xy: f64, pts_per_side: usize) -> Vec<[f64; 2]> {
    let mut pts = Vec::with_capacity(pts_per_side * 4 + 1);
    for i in 0..pts_per_side {
        let t = i as f64 / pts_per_side as f64;
        pts.push([min_xy + (max_xy - min_xy) * t, min_xy]);
    }
    for i in 0..pts_per_side {
        let t = i as f64 / pts_per_side as f64;
        pts.push([max_xy, min_xy + (max_xy - min_xy) * t]);
    }
    for i in 0..pts_per_side {
        let t = i as f64 / pts_per_side as f64;
        pts.push([max_xy - (max_xy - min_xy) * t, max_xy]);
    }
    for i in 0..=pts_per_side {
        let t = i as f64 / pts_per_side as f64;
        pts.push([min_xy, max_xy - (max_xy - min_xy) * t]);
    }
    pts
}

fn build_hollow_outer_spiral_points(center: f64, r_inner: f64, r_outer: f64, turns: usize, pts_per_turn: usize) -> Vec<[f64; 2]> {
    let total = turns * pts_per_turn;
    let mut pts = Vec::with_capacity(total + 1);
    for i in 0..=total {
        let frac = i as f64 / total as f64;
        let angle = frac * (turns as f64) * std::f64::consts::TAU;
        let r = r_inner + (r_outer - r_inner) * frac;
        pts.push([center + r * angle.cos(), center + r * angle.sin()]);
    }
    pts
}

struct PolylineTestIds {
    s32: StrokeId,
    s33: StrokeId,
    legacy_spiral: StrokeId,
    brush_unsmoothed: StrokeId,
    brush_zero_smooth: StrokeId,
    brush_exp_smooth: StrokeId,
    brush_pulled_smooth: StrokeId,
    l_smoothed: StrokeId,
    sq_stroke: StrokeId,
    expected_legacy_rect: photocraft_scene::spatial::WorldRect,
}

fn build_polyline_chunks_world(canvas: CanvasId) -> (WorldState, PolylineTestIds) {
    let mut world = WorldState::new(canvas, owner(0), "PolylineChunks".into()).unwrap();

    let pts_32: Vec<[f64; 2]> = (0..POLYLINE_CHUNK_PTS).map(|i| [i as f64 * 4.0, 0.0]).collect();
    let pts_33: Vec<[f64; 2]> = (0..=POLYLINE_CHUNK_PTS).map(|i| [i as f64 * 4.0, 20.0]).collect();
    let s32 = simple_stroke(canvas, 1, 1, (0, 0), pts_32, 8.0, [0.5, 0.5, 0.5, 1.0]);
    let s33 = simple_stroke(canvas, 2, 1, (0, 0), pts_33, 8.0, [0.5, 0.5, 0.5, 1.0]);
    let s32_id = s32.id;
    let s33_id = s33.id;
    append_action(&mut world, 1, 1, Edit::AddStroke { stroke: s32 });
    append_action(&mut world, 2, 1, Edit::AddStroke { stroke: s33 });

    let spiral_pts = build_hollow_outer_spiral_points(1024.0, 820.0, 960.0, 3, 360);
    let legacy_spiral = simple_stroke(canvas, 10, 1, (1, 0), spiral_pts.clone(), 16.0, [0.9, 0.1, 0.1, 1.0]);
    let legacy_spiral_id = legacy_spiral.id;
    let expected_legacy_rect = stroke_world_rect(&legacy_spiral).unwrap();

    let mut brush_unsmoothed = simple_stroke(canvas, 11, 1, (2, 0), spiral_pts.clone(), 16.0, [0.1, 0.8, 0.2, 1.0]);
    brush_unsmoothed.brush = Some(Box::new(hard_round_brush(16.0, [0.1, 0.8, 0.2, 1.0], None)));
    let brush_unsmoothed_id = brush_unsmoothed.id;

    let mut brush_zero_smooth = simple_stroke(canvas, 12, 1, (3, 0), spiral_pts.clone(), 16.0, [0.1, 0.3, 0.9, 1.0]);
    brush_zero_smooth.brush = Some(Box::new(hard_round_brush(
        16.0,
        [0.1, 0.3, 0.9, 1.0],
        Some(BrushSmoothing { amount: 0.0, pulled_string: false, catch_up: true, catch_up_on_end: true, adjust_for_zoom: true, zoom: 1.0 }),
    )));
    let brush_zero_smooth_id = brush_zero_smooth.id;

    let mut brush_exp_smooth = simple_stroke(canvas, 13, 1, (4, 0), spiral_pts.clone(), 16.0, [0.8, 0.2, 0.8, 1.0]);
    brush_exp_smooth.brush = Some(Box::new(hard_round_brush(
        16.0,
        [0.8, 0.2, 0.8, 1.0],
        Some(BrushSmoothing { amount: 0.85, pulled_string: false, catch_up: true, catch_up_on_end: true, adjust_for_zoom: true, zoom: 1.0 }),
    )));
    let brush_exp_smooth_id = brush_exp_smooth.id;

    let mut brush_pulled_smooth = simple_stroke(canvas, 14, 1, (5, 0), spiral_pts, 16.0, [0.9, 0.6, 0.1, 1.0]);
    brush_pulled_smooth.brush = Some(Box::new(hard_round_brush(
        16.0,
        [0.9, 0.6, 0.1, 1.0],
        Some(BrushSmoothing { amount: 0.85, pulled_string: true, catch_up: true, catch_up_on_end: true, adjust_for_zoom: true, zoom: 1.0 }),
    )));
    let brush_pulled_smooth_id = brush_pulled_smooth.id;

    // Sharp L-corner smoothed stroke on Layer 6: raw segments lie at y=32 (ty=0) and x=560 (tx=2),
    // >= 48 px outside tile (1, 1) ([256..512] x [256..512]), while exponential lag cuts right through (1, 1)!
    let mut l_pts = Vec::with_capacity(51);
    for i in 0..=20 {
        l_pts.push([32.0 + (528.0 * i as f64 / 20.0), 32.0]);
    }
    for i in 1..=30 {
        l_pts.push([560.0, 32.0 + (688.0 * i as f64 / 30.0)]);
    }
    let mut l_smoothed = simple_stroke(canvas, 15, 1, (6, 0), l_pts, 16.0, [0.95, 0.15, 0.15, 1.0]);
    l_smoothed.brush = Some(Box::new(hard_round_brush(
        16.0,
        [0.95, 0.15, 0.15, 1.0],
        Some(BrushSmoothing { amount: 0.95, pulled_string: false, catch_up: true, catch_up_on_end: true, adjust_for_zoom: true, zoom: 1.0 }),
    )));
    let l_smoothed_id = l_smoothed.id;

    let sq_pts = build_hollow_square_loop_points(48.0, 1996.0, 64);
    let mut sq_stroke = simple_stroke(canvas, 16, 1, (7, 0), sq_pts, 16.0, [0.15, 0.55, 0.85, 1.0]);
    sq_stroke.brush = Some(Box::new(hard_round_brush(16.0, [0.15, 0.55, 0.85, 1.0], None)));
    let sq_stroke_id = sq_stroke.id;

    for (k, s) in [legacy_spiral, brush_unsmoothed, brush_zero_smooth, brush_exp_smooth, brush_pulled_smooth, l_smoothed, sq_stroke].into_iter().enumerate() {
        append_action(&mut world, 100 + k as u128, 1, Edit::AddStroke { stroke: s });
    }

    let ids = PolylineTestIds {
        s32: s32_id,
        s33: s33_id,
        legacy_spiral: legacy_spiral_id,
        brush_unsmoothed: brush_unsmoothed_id,
        brush_zero_smooth: brush_zero_smooth_id,
        brush_exp_smooth: brush_exp_smooth_id,
        brush_pulled_smooth: brush_pulled_smooth_id,
        l_smoothed: l_smoothed_id,
        sq_stroke: sq_stroke_id,
        expected_legacy_rect,
    };
    (world, ids)
}

fn assert_polyline_chunk_metadata(idx: &WorldSceneIndex, ids: &PolylineTestIds) {
    assert!(idx.entry(SceneObject::Stroke(ids.s32)).unwrap().polyline_chunks.is_none(), "len == 32 must stay None");
    assert!(idx.entry(SceneObject::Stroke(ids.s33)).unwrap().polyline_chunks.is_some(), "len == 33 unsmoothed must populate chunks");

    let e_legacy = idx.entry(SceneObject::Stroke(ids.legacy_spiral)).unwrap();
    assert_eq!(e_legacy.rect, ids.expected_legacy_rect, "chunked builder must preserve exact stroke_world_rect");
    let chunks_legacy = e_legacy.polyline_chunks.as_deref().expect("legacy long stroke must have polyline_chunks");
    assert_eq!(chunks_legacy.len(), (1081usize - 1).div_ceil(POLYLINE_CHUNK_PTS));
    assert_eq!(chunks_legacy.iter().copied().reduce(|a, b| a.union(&b)).unwrap(), e_legacy.rect);

    assert!(idx.entry(SceneObject::Stroke(ids.brush_unsmoothed)).unwrap().polyline_chunks.is_some());
    assert!(idx.entry(SceneObject::Stroke(ids.brush_zero_smooth)).unwrap().polyline_chunks.is_some());
    assert!(idx.entry(SceneObject::Stroke(ids.brush_exp_smooth)).unwrap().polyline_chunks.is_none(), "smoothing.amount > 0.0 MUST disable polyline_chunks");
    assert!(idx.entry(SceneObject::Stroke(ids.brush_pulled_smooth)).unwrap().polyline_chunks.is_none(), "pulled_string smoothing MUST disable polyline_chunks");
    assert!(idx.entry(SceneObject::Stroke(ids.l_smoothed)).unwrap().polyline_chunks.is_none());
    assert!(idx.entry(SceneObject::Stroke(ids.sq_stroke)).unwrap().polyline_chunks.is_some());
}

#[test]
fn polyline_chunks_cull_unsmoothed_hollow_spiral_and_keep_edges() {
    let canvas = cid(4);
    let (world, ids) = build_polyline_chunks_world(canvas);
    let idx = WorldSceneIndex::new(&world).unwrap();
    assert_polyline_chunk_metadata(&idx, &ids);

    // Hollow interior tiles near center (1024, 1024) must reject unsmoothed spirals while retaining smoothed spirals.
    for (tx, ty) in [(3, 3), (4, 3), (3, 4), (4, 4)] {
        let tile = TileKey::new(94, tx, ty).unwrap();
        for unsmoothed_layer in [1u8, 2, 3] {
            assert!(idx.query_tile_layer(tile, unsmoothed_layer).is_empty(), "hollow interior {tile:?} L{unsmoothed_layer} must be empty");
            assert!(!idx.layer_tile_has_content(LayerTileKey::new(tile, unsmoothed_layer)));
            assert!(!idx.layer_tile_has_logical_content(LayerTileKey::new(tile, unsmoothed_layer)));
            assert!(!idx.layer_rect_has_any_object(unsmoothed_layer, tile.physical_rect()));
        }
        assert_eq!(idx.query_tile_layer(tile, 4).direct, vec![SceneObject::Stroke(ids.brush_exp_smooth)]);
        assert_eq!(idx.query_tile_layer(tile, 5).direct, vec![SceneObject::Stroke(ids.brush_pulled_smooth)]);

        let q_all = idx.query_rect_at_pitch(tile.physical_rect(), pixel_ticks(tile.lod));
        assert!(!q_all.direct.contains(&SceneObject::Stroke(ids.legacy_spiral)));
        assert!(!q_all.direct.contains(&SceneObject::Stroke(ids.brush_unsmoothed)));
        assert!(!q_all.direct.contains(&SceneObject::Stroke(ids.brush_zero_smooth)));
        assert!(!q_all.direct.contains(&SceneObject::Stroke(ids.sq_stroke)));
        assert!(q_all.direct.contains(&SceneObject::Stroke(ids.brush_exp_smooth)));
        assert!(q_all.direct.contains(&SceneObject::Stroke(ids.brush_pulled_smooth)));
    }

    // Boundary/edge tiles along all 4 sides MUST still hit.
    for (tx, ty) in [(7, 4), (0, 4), (4, 0), (4, 7)] {
        let edge_tile = TileKey::new(94, tx, ty).unwrap();
        for (layer, expected_id) in [(1u8, ids.legacy_spiral), (2u8, ids.brush_unsmoothed), (3u8, ids.brush_zero_smooth)] {
            assert_eq!(idx.query_tile_layer(edge_tile, layer).direct, vec![SceneObject::Stroke(expected_id)]);
            assert!(idx.layer_tile_has_content(LayerTileKey::new(edge_tile, layer)));
            assert!(idx.layer_rect_has_any_object(layer, edge_tile.physical_rect()));
        }
    }
}

#[test]
fn polyline_chunks_0lsb_parity_on_hollow_square_and_smoothed_lagging_corner() {
    let canvas = cid(40);
    let (world, ids) = build_polyline_chunks_world(canvas);
    let idx = WorldSceneIndex::new(&world).unwrap();

    // Exhaustive 8x8 tile 0-LSB pixel parity on the giant unsmoothed square loop (Layer 7).
    let sq_ref = &world.strokes.get(&ids.sq_stroke).unwrap().stroke;
    let mut culled_hollow_count = 0usize;
    let mut inked_edge_count = 0usize;
    for ty in 0..8i128 {
        for tx in 0..8i128 {
            let tile = TileKey::new(94, tx, ty).unwrap();
            culled_hollow_count += usize::from(idx.query_tile_layer(tile, 7).is_empty());
            inked_edge_count += usize::from(assert_tile_single_stroke_0lsb(&idx, sq_ref, tile, 7));
        }
    }
    assert!(culled_hollow_count >= 36, "expected >= 36 hollow interior tiles culled out of 64, got {culled_hollow_count}");
    assert!(inked_edge_count >= 24, "expected >= 24 inked perimeter tiles out of 64, got {inked_edge_count}");

    // Verify sharp-corner smoothed L-stroke on Layer 6 is NOT clipped inside tile (1, 1)!
    let l_ref = &world.strokes.get(&ids.l_smoothed).unwrap().stroke;
    let mut saw_lagging_ink_in_interior = false;
    for (tx, ty) in [(0, 0), (1, 0), (1, 1), (0, 1)] {
        let tile = TileKey::new(94, tx, ty).unwrap();
        let has_ink = assert_tile_single_stroke_0lsb(&idx, l_ref, tile, 6);
        saw_lagging_ink_in_interior |= (tx, ty) == (1, 1) && has_ink;
    }
    assert!(saw_lagging_ink_in_interior, "exponentially smoothed L-corner must bow into tile (1,1) without clipping");
}

#[test]
fn optimistic_world_state_make_mut_15k_shared_and_local_avoids_cloning_untouched_strokes() {
    let canvas = cid(5);
    let mut world = WorldState::new(canvas, owner(0), "15kOptimisticCow".into()).unwrap();
    let mut existing_ids = Vec::with_capacity(15_000);
    for i in 0..15_000u128 {
        let s = simple_stroke(
            canvas,
            1_000 + i,
            1,
            ((i % 8) as u8, 0),
            vec![[(i % 1000) as f64, (i / 1000) as f64], [(i % 1000) as f64 + 10.0, (i / 1000) as f64]],
            6.0,
            [0.3, 0.4, 0.5, 1.0],
        );
        existing_ids.push(s.id);
        append_action(&mut world, 1_000 + i, 1, Edit::AddStroke { stroke: s });
    }

    // Simulate Shared & Local UI/worker split: `canonical` holds an Arc clone while `display` receives optimistic edits via `Arc::make_mut`.
    let canonical = Arc::new(world);
    let mut display = Arc::clone(&canonical);

    // 1. Optimistic AddStroke via `Arc::make_mut(&mut display).apply(...)`.
    let new_stroke = simple_stroke(canvas, 999_001, 1, (1, 0), vec![[10.0, 10.0], [50.0, 50.0]], 12.0, [1.0, 0.0, 0.0, 1.0]);
    let new_id = new_stroke.id;
    let rev = display.revision + 1;
    let seq = display.next_sequence(dev(1)).unwrap();
    let opt_add = AcceptedOp {
        revision: rev,
        op: WorldOp {
            id: OpId::new(&hex(0xF000_0001)).unwrap(),
            canvas,
            author: owner(1),
            device: dev(1),
            sequence: seq,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: new_stroke },
        },
    };
    let t0 = Instant::now();
    Arc::make_mut(&mut display).apply(&opt_add).unwrap();
    let add_us = t0.elapsed().as_micros();

    for &id in &existing_ids {
        let before_arc = canonical.strokes.get_arc(&id).unwrap();
        let after_arc = display.strokes.get_arc(&id).unwrap();
        assert!(Arc::ptr_eq(before_arc, after_arc), "optimistic AddStroke must never clone untouched stroke {id:?}");
    }
    assert!(display.strokes.contains_key(&new_id));
    assert!(display.media.root_ptr_eq(&canonical.media));
    assert!(display.patches.root_ptr_eq(&canonical.patches));
    assert!(display.tours.root_ptr_eq(&canonical.tours));

    // 2. Second forked optimistic Undo (`SetStrokeVisible`) on the newly added stroke while holding another snapshot.
    let mid_snapshot = Arc::clone(&display);
    let rev2 = display.revision + 1;
    let seq2 = display.next_sequence(dev(1)).unwrap();
    let opt_undo = AcceptedOp {
        revision: rev2,
        op: WorldOp {
            id: OpId::new(&hex(0xF000_0002)).unwrap(),
            canvas,
            author: owner(1),
            device: dev(1),
            sequence: seq2,
            authority_epoch: 1,
            action: Edit::SetStrokeVisible { stroke: new_id, visible: false },
        },
    };
    Arc::make_mut(&mut display).apply(&opt_undo).unwrap();
    assert!(!Arc::ptr_eq(mid_snapshot.strokes.get_arc(&new_id).unwrap(), display.strokes.get_arc(&new_id).unwrap()));
    for &id in &existing_ids {
        assert!(Arc::ptr_eq(canonical.strokes.get_arc(&id).unwrap(), display.strokes.get_arc(&id).unwrap()));
    }

    // 3. Optimistic `UpdateLayer` leaves ALL 15,001 strokes sharing the exact same CowMap root pointer!
    let pre_layer = Arc::clone(&display);
    let rev3 = display.revision + 1;
    let seq3 = display.next_sequence(dev(1)).unwrap();
    let l1 = display.layers[1].clone();
    let lr = display.layers_revision;
    let opt_layer = AcceptedOp {
        revision: rev3,
        op: WorldOp {
            id: OpId::new(&hex(0xF000_0003)).unwrap(),
            canvas,
            author: owner(1),
            device: dev(1),
            sequence: seq3,
            authority_epoch: 1,
            action: Edit::UpdateLayer {
                layer: 1,
                name: l1.name,
                opacity: 0.75,
                locked: l1.locked,
                blend_mode: LayerBlendMode::Screen,
                lock_alpha: false,
                expected_revision: lr,
            },
        },
    };
    Arc::make_mut(&mut display).apply(&opt_layer).unwrap();
    assert!(display.strokes.root_ptr_eq(&pre_layer.strokes), "UpdateLayer must keep strokes CowMap root identical");

    // Verify canonical hash matches full replay AND checkpoint state_hash round-trips cleanly.
    let replayed = display.replay_to(display.revision).unwrap();
    assert_eq!(display.canonical_hash().unwrap(), replayed.canonical_hash().unwrap());
    let ckpt = display.to_checkpoint();
    let restored = WorldState::from_checkpoint(ckpt.clone()).unwrap();
    assert_eq!(ckpt.state_hash().unwrap(), restored.to_checkpoint().state_hash().unwrap());
    eprintln!("15k WorldState Arc::make_mut + apply optimistic edit: {add_us}us");

    let budget_us = if cfg!(debug_assertions) { 5_000 } else { 1_000 };
    assert!(add_us < budget_us, "15k WorldState Arc::make_mut + apply too slow: {add_us}us (budget={budget_us}us)");
}
