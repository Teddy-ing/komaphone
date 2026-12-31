use super::*;
use photocraft_paint::presets;
use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, LayerBlendMode, OpId, PatchKind, WorldOp, WorldState};
use photocraft_scene::{OwnerId, RegionKey, Srgba};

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
fn make_brush_stroke_on_layer(id: u128, writer: u128, layer: u8, depth: u8, pts: Vec<[f64; 2]>, color: [f32; 4]) -> photocraft_scene::Stroke {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = 24.0;
    b.color = color;
    let sb = crate::world_brush::to_stroke_brush(&b, 1.0, false).unwrap();
    photocraft_scene::Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
        canvas: cid(),
        owner: owner(writer),
        revision: 0,
        layer,
        anchor: RegionKey { depth, ..Default::default() },
        points: pts,
        width: f64::from(b.size),
        color: Srgba { rgba: b.color },
        erase: false,
        brush: Some(Box::new(sb)),
        samples: None,
        preserve_alpha: false,
    }
}
fn make_brush_stroke(id: u128, writer: u128, depth: u8, pts: Vec<[f64; 2]>, color: [f32; 4]) -> photocraft_scene::Stroke {
    make_brush_stroke_on_layer(id, writer, 0, depth, pts, color)
}
fn append_edit(world: &mut WorldState, writer: u128, action: Edit) -> AcceptedOp {
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(writer)).unwrap();
    let op = AcceptedOp {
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
    };
    world.apply(&op).unwrap();
    op
}
fn append_stroke(world: &mut WorldState, writer: u128, stroke: photocraft_scene::Stroke) -> AcceptedOp {
    append_edit(world, writer, Edit::AddStroke { stroke })
}

#[test]
fn dirty_log_tracks_cross_lod_invalidations_and_since_rects() {
    let mut log = DirtyLog::default();
    assert_eq!(log.current_seq(), 1);
    let tile_d0 = TileKey::new(77, 0, 0).unwrap();
    let tile_coarse = TileKey::new(80, 0, 0).unwrap();
    let tile_far = TileKey::new(77, 50, 50).unwrap();
    let rect = tile_d0.logical_rect();
    let inv_rect = WorldRect { min_x: rect.max_x, min_y: rect.max_y, max_x: rect.min_x, max_y: rect.min_y };
    let seq2 = log.push_rect(inv_rect);
    assert_eq!(seq2, 2);
    assert!(!log.is_tile_valid(tile_d0, 1));
    assert!(!log.is_tile_valid(tile_coarse, 1));
    assert!(log.is_tile_valid(tile_far, 1));
    assert_eq!(log.dirty_rects_since(1).unwrap().len(), 1);
    assert!(log.dirty_rects_since(2).unwrap().is_empty());
    assert!(log.dirty_rects_since(0).is_none());
}

#[test]
fn cpu_tile_insertion_enforces_validated_seq_monotonicity() {
    let mut world = WorldState::new(cid(), owner(0), "Monotonic".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [50.0, 50.0]], [1.0, 0.0, 0.0, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);
    let key = LayerTileKey::new(TileKey::new(77, 0, 0).unwrap(), 0);

    let newer = CachedLayerTile { rgba8: Some(Arc::new(vec![11u8; TILE_RGBA_BYTES])), validated_seq: 5, pending_assets: 0, rendered_objects: 1, lru_tick: 0 };
    let older = CachedLayerTile { rgba8: Some(Arc::new(vec![22u8; TILE_RGBA_BYTES])), validated_seq: 3, pending_assets: 0, rendered_objects: 1, lru_tick: 0 };
    mgr.insert_layer_tile(key, newer);
    mgr.insert_layer_tile(key, older);
    let got = mgr.get_any_layer_tile(key).unwrap();
    assert_eq!(got.validated_seq, 5);
    assert_eq!(got.rgba8.unwrap()[0], 11);
}

#[test]
fn per_layer_invalidation_isolation_and_zero_bake_on_hide_unhide_opacity_blend_reorder() {
    let mut world = WorldState::new(cid(), owner(0), "PerLayerIso".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(1, 0, 0, 0, vec![[10.0, 10.0], [60.0, 10.0]], [1.0, 0.0, 0.0, 1.0]));
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(2, 0, 1, 0, vec![[10.0, 40.0], [60.0, 40.0]], [0.0, 1.0, 0.0, 1.0]));
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(3, 0, 2, 0, vec![[10.0, 70.0], [60.0, 70.0]], [0.0, 0.0, 1.0, 1.0]));

    let mut idx = WorldSceneIndex::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://iso.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::new(idx.clone()));

    let tile = TileKey::new(94, 0, 0).unwrap();
    let k0 = LayerTileKey::new(tile, 0);
    let k1 = LayerTileKey::new(tile, 1);
    let k2 = LayerTileKey::new(tile, 2);
    let k3 = LayerTileKey::new(tile, 3);

    // Bake layers 0, 1, 2; layer 3 is empty (0 bakes!).
    mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap();
    mgr.render_static_layer_tile_blocking(k1, 0, &mut |_| Ok(None)).unwrap();
    mgr.render_static_layer_tile_blocking(k2, 0, &mut |_| Ok(None)).unwrap();
    assert!(mgr.render_static_layer_tile_blocking(k3, 0, &mut |_| Ok(None)).unwrap().rgba8.is_none());

    let st0 = mgr.stats();
    assert_eq!(st0.static_tiles_baked_by_layer, [1, 1, 1, 0, 0, 0, 0, 0]);
    assert_eq!(st0.static_tiles_baked_total, 3);

    // 1. Hide & unhide Layer 1 -> ZERO invalidations, ZERO bakes!
    mgr.set_hidden_layers(1u8 << 1);
    assert!(mgr.get_valid_layer_tile(k0).is_some());
    assert!(mgr.get_valid_layer_tile(k1).is_some(), "hiding layer 1 must keep its cached tile valid in RAM");
    assert!(mgr.get_valid_layer_tile(k2).is_some());
    mgr.set_hidden_layers(0);
    assert!(mgr.get_valid_layer_tile(k1).is_some(), "unhiding layer 1 must hit RAM with 0 bakes");
    assert_eq!(mgr.stats().static_tiles_baked_total, 3);

    // 2. Edit::UpdateLayer (opacity, blend_mode, lock_alpha) & Edit::ReorderLayers -> empty delta, ZERO invalidations, ZERO bakes!
    let lr = world.layers_revision;
    let op_upd = append_edit(
        &mut world,
        0,
        Edit::UpdateLayer {
            layer: 1,
            name: "Ink".into(),
            opacity: 0.45,
            locked: false,
            blend_mode: LayerBlendMode::Multiply,
            lock_alpha: true,
            expected_revision: lr,
        },
    );
    let d_upd = idx.apply_accepted(&op_upd).unwrap();
    assert!(d_upd.is_empty(), "UpdateLayer must emit empty SceneDirtyDelta");
    mgr.update_scene(Arc::new(idx.clone()), &d_upd);

    let lr_unlock = world.layers_revision;
    let op_unlock = append_edit(
        &mut world,
        0,
        Edit::UpdateLayer {
            layer: 1,
            name: "Ink".into(),
            opacity: 0.45,
            locked: false,
            blend_mode: LayerBlendMode::Multiply,
            lock_alpha: false,
            expected_revision: lr_unlock,
        },
    );
    let d_unlock = idx.apply_accepted(&op_unlock).unwrap();
    assert!(d_unlock.is_empty(), "toggling lock_alpha off must emit empty SceneDirtyDelta");
    mgr.update_scene(Arc::new(idx.clone()), &d_unlock);

    let lr2 = world.layers_revision;
    let op_reord = append_edit(&mut world, 0, Edit::ReorderLayers { order: [2, 1, 0, 3, 4, 5, 6, 7], expected_revision: lr2 });
    let d_reord = idx.apply_accepted(&op_reord).unwrap();
    assert!(d_reord.is_empty(), "ReorderLayers must emit empty SceneDirtyDelta");
    mgr.update_scene(Arc::new(idx.clone()), &d_reord);

    assert!(mgr.get_valid_layer_tile(k0).is_some());
    assert!(mgr.get_valid_layer_tile(k1).is_some());
    assert!(mgr.get_valid_layer_tile(k2).is_some());
    assert_eq!(mgr.stats().static_tiles_baked_total, 3);

    // 3. Draw on Layer 1 -> invalidates ONLY Layer 1; Layers 0 and 2 remain 100% valid with 0 bakes!
    let op_s4 = append_stroke(&mut world, 0, make_brush_stroke_on_layer(4, 0, 1, 0, vec![[15.0, 45.0], [55.0, 45.0]], [0.9, 0.9, 0.0, 1.0]));
    let d_s4 = idx.apply_accepted(&op_s4).unwrap();
    assert!(d_s4.affects_layer(1));
    assert!(!d_s4.affects_layer(0) && !d_s4.affects_layer(2));
    mgr.update_scene(Arc::new(idx), &d_s4);

    assert!(mgr.get_valid_layer_tile(k0).is_some(), "Layer 0 must stay valid when Layer 1 is edited");
    assert!(mgr.get_valid_layer_tile(k1).is_none(), "Layer 1 must invalidate on Layer 1 stroke");
    assert!(mgr.get_valid_layer_tile(k2).is_some(), "Layer 2 must stay valid when Layer 1 is edited");

    mgr.render_static_layer_tile_blocking(k1, 0, &mut |_| Ok(None)).unwrap();
    let st1 = mgr.stats();
    assert_eq!(st1.static_tiles_baked_by_layer, [1, 2, 1, 0, 0, 0, 0, 0]);
    assert_eq!(st1.static_tiles_baked_total, 4);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn trl09a_gpu_satisfied_skips_cpu_scheduling_and_cancels_queued_jobs() {
    let mut world = WorldState::new(cid(), owner(0), "TRL09A-Skip".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(1, 0, 0, 0, vec![[-200.0, -200.0], [200.0, 200.0]], [1.0, 0.0, 0.0, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let paused_pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), Arc::clone(&view_gen), media, None, 0, Arc::clone(&compose_errors));

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.pool = paused_pool;
    mgr.scope_gen = scope_gen;
    mgr.view_gen = view_gen;
    mgr.scope = Some(ScopeKey::new(1, "https://mip.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr.scene = Some(idx);

    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 512, height: 512 };
    let parent_lod = 95u8;
    let t_sat = TileKey::new(parent_lod, 0, 0).unwrap();
    let t_partial = TileKey::new(parent_lod, -1, 0).unwrap();
    let k_sat = LayerTileKey::new(t_sat, 0);
    let k_partial = LayerTileKey::new(t_partial, 0);
    let empty_set = BTreeSet::new();

    // Step 1: Both visible tiles initially missing -> both queued.
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: parent_lod,
        active_layer: 0,
        visible_layer_mask: 1u8 << 0,
        visible_tiles: &[t_sat, t_partial],
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    let queued1: BTreeSet<LayerTileKey> = mgr.pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
    assert!(queued1.contains(&k_sat));
    assert!(queued1.contains(&k_partial));

    // Step 2: Mark `k_sat` as GPU-satisfied (`CompleteMip`), leave `k_partial` unsatisfied (`PartialMip`).
    // `k_sat` MUST be cancelled from the queue, `k_partial` stays queued, and ZERO fine `lod - 1` children are ever queued!
    let satisfied = BTreeSet::from([k_sat]);
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: parent_lod,
        active_layer: 0,
        visible_layer_mask: 1u8 << 0,
        visible_tiles: &[t_sat, t_partial],
        gpu_satisfied: &satisfied,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    let queued2: BTreeSet<LayerTileKey> = mgr.pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
    assert!(!queued2.contains(&k_sat), "gpu_satisfied tile must be cancelled/skipped from CPU queue");
    assert!(queued2.contains(&k_partial), "partial-mip tile must remain scheduled at parent_lod");
    assert!(queued2.iter().all(|k| k.tile.lod >= parent_lod), "partial mip must NEVER fan out to fine lod - 1 children");
}

#[test]
fn live_handoff_protects_active_stroke_tiles_and_respects_budget() {
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    let active_key = LayerTileKey::new(TileKey::new(77, -999, -999).unwrap(), 0);
    mgr.set_active_stroke_tiles(BTreeSet::from([active_key]));
    let s0 = StrokeId::new(&hex(1)).unwrap();
    let buf_active = Arc::new(vec![42u8; TILE_RGBA_BYTES]);
    mgr.record_live_layer_handoff(active_key, s0, 1, Arc::clone(&buf_active));

    let cap = (mgr.budget.live_handoff_bytes / TILE_RGBA_BYTES).max(32);
    for i in 0..(cap + 15) as i128 {
        let k = LayerTileKey::new(TileKey::new(77, i, 0).unwrap(), 0);
        let sid = StrokeId::new(&hex(10 + i as u128)).unwrap();
        mgr.record_live_layer_handoff(k, sid, 2, Arc::new(vec![99u8; TILE_RGBA_BYTES]));
    }

    let probe_stroke = StrokeId::new(&hex(9999)).unwrap();
    assert!(mgr.get_live_handoff_for_next_stroke(active_key, probe_stroke).is_some(), "active_stroke_tiles entry must never be evicted while active");
    assert!(mgr.live_handoff.len() <= cap + 1, "live_handoff must stay bounded by live_handoff_bytes cap ({cap})");
}

#[test]
fn live_layer_fallback_walks_far_ancestors_descendants_transparent_and_marks_uncached_provisional() {
    let mut world = WorldState::new(cid(), owner(0), "Fallback".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(1, 0, 0, 0, vec![[-10.0, -10.0], [80.0, 80.0]], [0.9, 0.1, 0.1, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));

    let fine_tile = TileKey::new(70, 0, 0).unwrap();
    let fine_l0 = LayerTileKey::new(fine_tile, 0);
    let live_stroke = make_brush_stroke_on_layer(2, 0, 0, 0, vec![[10.0, 10.0], [30.0, 30.0]], [0.1, 0.1, 0.9, 1.0]);
    let preview = SharedStroke { stroke: live_stroke.clone(), device: dev(0), provenance: None, visible: true, created_revision: 99, changed_revision: 99 };

    // 1. Uncached non-empty tile on Layer 0 marks provisional and blocks live_handoff.
    let cold_res = mgr
        .render_live_layer_tiles_nonblocking(0, &[(fine_tile, 0, false, None)], live_stroke.id, 0, std::slice::from_ref(&preview), &mut |_| Ok(None))
        .unwrap();
    assert!(cold_res[0].1.used_stale_base);
    assert!(mgr.is_live_layer_tile_provisional(fine_l0));
    if let Some(bytes) = cold_res[0].1.rgba8.clone() {
        mgr.record_live_layer_handoff(fine_l0, live_stroke.id, mgr.layer_edit_seq(0), Arc::new(bytes));
    }
    assert!(!mgr.live_handoff.contains_key(&fine_l0), "provisional live tile must NOT be recorded into live_handoff");

    // 2. EW24-03: an ancestor 10 LODs up (`lod 80`) is rejected (> +4 cap), while an ancestor
    //    within +4 LODs (`lod 74`) on Layer 0 synthesizes fallback ONLY on Layer 0!
    let far_ancestor = fallback_quads(fine_tile, 80, 4)[0].0;
    mgr.render_static_layer_tile_blocking(LayerTileKey::new(far_ancestor, 0), 0, &mut |_| Ok(None)).unwrap();
    assert!(mgr.synthesize_layer_fallback_rgba8(fine_l0).is_none(), "ancestor > +4 LODs away must be rejected");
    let near_ancestor = fallback_quads(fine_tile, 74, 4)[0].0;
    mgr.render_static_layer_tile_blocking(LayerTileKey::new(near_ancestor, 0), 0, &mut |_| Ok(None)).unwrap();
    assert!(mgr.synthesize_layer_fallback_rgba8(fine_l0).is_some(), "ancestor <= +4 LODs away must synthesize fallback on Layer 0");
    assert!(mgr.synthesize_layer_fallback_rgba8(LayerTileKey::new(fine_tile, 1)).is_none(), "Layer 0 ancestor must NEVER leak onto empty Layer 1");

    // 3. Descendant `lod - 2` children fallback.
    let mut mgr_desc = WorldTileManager::new(TileBudget::conservative(), None);
    mgr_desc.set_scope(ScopeKey::new(2, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);
    let target_parent = TileKey::new(77, 0, 0).unwrap();
    for (child, _, _) in fallback_quads(target_parent, 75, 64) {
        mgr_desc.render_static_layer_tile_blocking(LayerTileKey::new(child, 0), 0, &mut |_| Ok(None)).unwrap();
    }
    assert!(mgr_desc.synthesize_layer_fallback_rgba8(LayerTileKey::new(target_parent, 0)).is_some());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn worker_enqueue_coalesces_duplicate_static_jobs_and_throttles_disk_prune() {
    let tmp = tempfile::tempdir().unwrap();
    let mut world = WorldState::new(cid(), owner(0), "Queue".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [50.0, 50.0]], [1.0, 0.0, 0.0, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let pool =
        pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), view_gen, media, Some(tmp.path().to_path_buf()), 1024 * 1024, Arc::clone(&compose_errors));
    let key = LayerTileKey::new(TileKey::new(77, 0, 0).unwrap(), 0);
    let mut dl = DirtyLog::default();
    let seq10 = dl.push_rect(key.tile.logical_rect());
    let seq11 = dl.push_rect(key.tile.logical_rect());
    pool.sync_layer_dirty_log(0, &dl, None);
    pool.set_active_tiles(BTreeSet::from([key]), &BTreeSet::new());

    let make_job = |seq: u64| pool::TileJob {
        priority: pool::JobPriority::VisibleActiveLayer(0),
        key,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    };
    pool.enqueue(make_job(seq10));
    pool.enqueue(make_job(seq11));
    let static_pending = pool.pending_tiles_for_static();
    assert_eq!(static_pending, vec![(key, seq11)], "older seq must be coalesced/replaced by newer seq for same (tile, layer)");

    pool.trigger_test_compose_error(&compose_errors, key, seq11);
    assert_eq!(compose_errors.load(Ordering::Relaxed), 1);

    let before_runs = pool.prune_state().lock().unwrap().prune_runs;
    let dummy = vec![255u8; TILE_RGBA_BYTES];
    for i in 0..10u8 {
        let mut h = [0u8; 32];
        h[0] = i;
        pool::write_disk_tile(tmp.path(), &h, &dummy, 1024 * 1024, Some(pool.prune_state()));
    }
    let after_runs = pool.prune_state().lock().unwrap().prune_runs;
    assert_eq!(after_runs, before_runs, "10 rapid writes (< 32, < 10s) must throttle prune_disk_dir_if_needed");
    assert!(pool.prune_state().lock().unwrap().dirty);
}

#[test]
fn decoded_patch_store_lru_and_dedicated_budget_fit_multiple_2048_blend_patches() {
    let desktop = TileBudget::desktop();
    let conservative = TileBudget::conservative();
    assert!(desktop.decoded_patch_bytes >= 128 * 1024 * 1024);
    assert!(conservative.decoded_patch_bytes >= 64 * 1024 * 1024);

    let mut big_store = DecodedPatchStore::new(desktop.decoded_patch_bytes);
    let mk_hash = |n: u128| AssetHash::new(&format!("{n:064x}")).unwrap();
    for i in 1..=3u128 {
        big_store.insert(
            mk_hash(i),
            PatchAssetRole::Rgba8,
            DecodedPatchAsset::Rgba(Arc::new(RgbaFrame { width: 2048, height: 2048, rgba: vec![1u8; 2048 * 2048 * 4] })),
        );
        big_store.insert(
            mk_hash(100 + i),
            PatchAssetRole::Gray8,
            DecodedPatchAsset::Gray(Arc::new(super::super::compose::GrayFrame { width: 2048, height: 2048, gray: vec![255u8; 2048 * 2048] })),
        );
    }
    for i in 1..=3u128 {
        assert!(big_store.get(&mk_hash(i), PatchAssetRole::Rgba8).is_some());
        assert!(big_store.get(&mk_hash(100 + i), PatchAssetRole::Gray8).is_some());
    }

    let mut lru = DecodedPatchStore::new(8 * 1024);
    let a = mk_hash(10);
    let b = mk_hash(20);
    let c = mk_hash(30);
    let mk_4k = |v: u8| DecodedPatchAsset::Rgba(Arc::new(RgbaFrame { width: 32, height: 32, rgba: vec![v; 4096] }));
    lru.insert(a, PatchAssetRole::Rgba8, mk_4k(1));
    lru.insert(b, PatchAssetRole::Rgba8, mk_4k(2));
    assert!(lru.get(&a, PatchAssetRole::Rgba8).is_some());
    lru.insert(c, PatchAssetRole::Rgba8, mk_4k(3));
    assert!(lru.contains(&a, PatchAssetRole::Rgba8));
    assert!(!lru.contains(&b, PatchAssetRole::Rgba8));
    assert!(lru.contains(&c, PatchAssetRole::Rgba8));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn set_hidden_layers_drops_queued_only_keeps_inflight_and_preserves_cache() {
    let mut world = WorldState::new(cid(), owner(0), "HideDropsQueued".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(1, 0, 0, 0, vec![[10.0, 10.0], [80.0, 80.0]], [0.9, 0.1, 0.1, 1.0]));
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(2, 0, 1, 0, vec![[10.0, 10.0], [80.0, 80.0]], [0.1, 0.1, 0.9, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let paused_pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), Arc::clone(&view_gen), media, None, 0, compose_errors);

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.pool = paused_pool;
    mgr.scope_gen = scope_gen;
    mgr.view_gen = view_gen;
    mgr.scope = Some(ScopeKey::new(1, "https://hideq.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr.scene = Some(Arc::clone(&idx));

    let tile = TileKey::new(94, 0, 0).unwrap();
    let k0 = LayerTileKey::new(tile, 0);
    let k1 = LayerTileKey::new(tile, 1);
    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 256, height: 256 };
    let empty_set = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0b11,
        visible_tiles: &[tile],
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    let inflight_cancel = Arc::new(AtomicBool::new(false));
    mgr.pool.register_test_inflight_cancel(k0, mgr.layer_edit_seq(0), Arc::clone(&inflight_cancel));

    mgr.set_hidden_layers(1u8 << 0);
    let queued: Vec<_> = mgr.pool.pending_tiles_for_static();
    assert!(!queued.iter().any(|(k, _)| *k == k0), "queued job for newly hidden layer 0 must be dropped");
    assert!(queued.iter().any(|(k, _)| *k == k1), "queued job for visible layer 1 must stay");
    assert!(!inflight_cancel.load(Ordering::Relaxed), "in-flight job must NOT be cancelled on hide");
}

#[test]
fn chained_rapid_strokes_stay_non_provisional_and_isolate_other_layers() {
    let mut world = WorldState::new(cid(), owner(0), "Chain".into()).unwrap();
    let idx0 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx0);

    let tile = TileKey::new(94, 0, 0).unwrap();
    let k0 = LayerTileKey::new(tile, 0);
    mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap();

    let s1 = make_brush_stroke(101, 0, 0, vec![[20.0, 30.0], [100.0, 30.0]], [1.0, 0.0, 0.0, 1.0]);
    let p1 = SharedStroke { stroke: s1.clone(), device: dev(0), provenance: None, visible: true, created_revision: 1, changed_revision: 1 };
    let r1 = mgr.render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, None)], s1.id, 0, std::slice::from_ref(&p1), &mut |_| Ok(None)).unwrap();
    assert!(!r1[0].1.used_stale_base);
    mgr.record_live_layer_handoff(k0, s1.id, mgr.layer_edit_seq(0), Arc::new(r1[0].1.rgba8.clone().unwrap()));

    append_stroke(&mut world, 0, s1);
    let idx1 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    mgr.update_scene(idx1, &SceneDirtyDelta::from_rect(0, tile.logical_rect()));

    // Peer edit on Layer 2 must NOT disturb Layer 0's live handoff chain!
    let peer_l2 = make_brush_stroke_on_layer(201, 2, 2, 0, vec![[20.0, 30.0], [100.0, 30.0]], [0.5, 0.5, 0.5, 1.0]);
    append_stroke(&mut world, 2, peer_l2);
    let idx_peer = Arc::new(WorldSceneIndex::new(&world).unwrap());
    mgr.update_scene(idx_peer, &SceneDirtyDelta::from_rect(2, tile.logical_rect()));

    let s2_f1 = make_brush_stroke(102, 0, 0, vec![[20.0, 80.0], [60.0, 80.0]], [0.0, 1.0, 0.0, 1.0]);
    let p2_f1 = SharedStroke { stroke: s2_f1.clone(), device: dev(0), provenance: None, visible: true, created_revision: 3, changed_revision: 3 };
    let r2_f1 = mgr.render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, None)], s2_f1.id, 0, std::slice::from_ref(&p2_f1), &mut |_| Ok(None)).unwrap();
    assert!(!r2_f1[0].1.used_stale_base, "Stroke 2 frame 1 must stay non-provisional across Layer 2 peer edit");
    mgr.record_live_layer_handoff(k0, s2_f1.id, mgr.layer_edit_seq(0), Arc::new(r2_f1[0].1.rgba8.clone().unwrap()));

    let s2_f2 = make_brush_stroke(102, 0, 0, vec![[20.0, 80.0], [100.0, 80.0]], [0.0, 1.0, 0.0, 1.0]);
    let p2_f2 = SharedStroke { stroke: s2_f2.clone(), device: dev(0), provenance: None, visible: true, created_revision: 3, changed_revision: 3 };
    let r2_f2 = mgr.render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, None)], s2_f2.id, 0, std::slice::from_ref(&p2_f2), &mut |_| Ok(None)).unwrap();
    assert!(!r2_f2[0].1.used_stale_base);
    mgr.record_live_layer_handoff(k0, s2_f2.id, mgr.layer_edit_seq(0), Arc::new(r2_f2[0].1.rgba8.clone().unwrap()));

    append_stroke(&mut world, 0, s2_f2);
    let idx2 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    mgr.update_scene(idx2, &SceneDirtyDelta::from_rect(0, tile.logical_rect()));

    let s3 = make_brush_stroke(103, 0, 0, vec![[20.0, 130.0], [100.0, 130.0]], [0.0, 0.0, 1.0, 1.0]);
    let p3 = SharedStroke { stroke: s3.clone(), device: dev(0), provenance: None, visible: true, created_revision: 4, changed_revision: 4 };
    let r3 = mgr.render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, None)], s3.id, 0, std::slice::from_ref(&p3), &mut |_| Ok(None)).unwrap();
    assert!(!r3[0].1.used_stale_base);
    let bytes = r3[0].1.rgba8.as_ref().unwrap();

    let px = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
        let side = TILE_PHYSICAL as usize;
        let off = ((y + TILE_APRON as usize) * side + (x + TILE_APRON as usize)) * 4;
        [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
    };
    let p_s1 = px(bytes, 60, 30);
    let p_s2 = px(bytes, 60, 80);
    let p_s3 = px(bytes, 60, 130);
    assert!(p_s1[0] > 200 && p_s1[1] < 40 && p_s1[2] < 40);
    assert!(p_s2[1] > 200 && p_s2[0] < 40 && p_s2[2] < 40);
    assert!(p_s3[2] > 200 && p_s3[0] < 40 && p_s3[1] < 40);
}

#[test]
fn partial_lod_minus_one_child_never_beats_complete_coarse_ancestor() {
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let target = TileKey::new(77, 0, 0).unwrap();
    let parent = fallback_quads(target, 78, 4)[0].0;
    let first_child = fallback_quads(target, 76, 16)[0].0;

    let mut dark_parent = vec![0u8; TILE_RGBA_BYTES];
    for px in dark_parent.as_chunks_mut::<4>().0 {
        *px = [20, 30, 40, 255];
    }
    let mut child_buf = vec![0u8; TILE_RGBA_BYTES];
    for px in child_buf.as_chunks_mut::<4>().0 {
        *px = [80, 90, 100, 255];
    }
    mgr.insert_layer_tile(
        LayerTileKey::new(parent, 0),
        CachedLayerTile { rgba8: Some(Arc::new(dark_parent)), validated_seq: 5, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
    );
    mgr.insert_layer_tile(
        LayerTileKey::new(first_child, 0),
        CachedLayerTile { rgba8: Some(Arc::new(child_buf)), validated_seq: 9, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
    );

    let synth = mgr.synthesize_layer_fallback_rgba8(LayerTileKey::new(target, 0)).expect("must synthesize from full coarse ancestor");
    let transparent_pixels = synth.as_chunks::<4>().0.iter().filter(|p| p[3] == 0).count();
    assert_eq!(transparent_pixels, 0, "1/4 child must never produce a 3/4 cutout when a full coarse ancestor exists");
}

#[test]
fn synthesize_layer_fallback_populates_apron_uses_bilinear_and_stays_transparent() {
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let fine = TileKey::new(76, 0, 0).unwrap();
    let coarse = fallback_quads(fine, 77, 4)[0].0;
    let side = TILE_PHYSICAL as usize;

    let mut coarse_buf = vec![0u8; TILE_RGBA_BYTES];
    for py in 0..side {
        for px in 0..side {
            let v = (10 + (px * 200) / (side - 1)) as u8;
            let off = (py * side + px) * 4;
            coarse_buf[off..off + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    mgr.insert_layer_tile(
        LayerTileKey::new(coarse, 1),
        CachedLayerTile { rgba8: Some(Arc::new(coarse_buf)), validated_seq: 1, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
    );

    let synth = mgr.synthesize_layer_fallback_rgba8(LayerTileKey::new(fine, 1)).expect("synthesized fine fallback");
    for i in 0..side {
        for &(bx, by) in &[(i, 0), (i, 1), (i, side - 2), (i, side - 1), (0, i), (1, i), (side - 2, i), (side - 1, i)] {
            let off = (by * side + bx) * 4;
            assert_ne!(&synth[off..off + 4], &[0, 0, 0, 0], "border apron pixel ({bx},{by}) must be populated");
            assert_ne!(&synth[off..off + 4], &[255, 255, 255, 255], "border apron pixel ({bx},{by}) must not be opaque white");
        }
    }
    let row = 64 * side;
    let mut transitions = 0usize;
    let mut diffs_small = true;
    for px in 10..120 {
        let a = synth[(row + px) * 4];
        let b = synth[(row + px + 1) * 4];
        if a != b {
            transitions += 1;
        }
        if a.abs_diff(b) > 2 {
            diffs_small = false;
        }
    }
    assert!(diffs_small);
    assert!(transitions >= 30);

    // Verified-empty coarse ancestor on Layer 2 must synthesize `None` (transparent), never white!
    mgr.insert_layer_tile(LayerTileKey::new(coarse, 2), CachedLayerTile { rgba8: None, validated_seq: 1, pending_assets: 0, rendered_objects: 0, lru_tick: 0 });
    assert!(mgr.synthesize_layer_fallback_rgba8(LayerTileKey::new(fine, 2)).is_none());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn rapid_consecutive_strokes_do_not_starve_static_tile_completion_and_isolate_other_layers() {
    let mut world = WorldState::new(cid(), owner(0), "RapidStrokes".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [50.0, 50.0]], [1.0, 0.0, 0.0, 1.0]));
    let idx1 = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let patches = Arc::new(std::sync::Mutex::new(DecodedPatchStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let static_baked = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
    let pool = pool::WorkerPool::start(pool::WorkerPoolConfig {
        threads: 1,
        scope_gen: Arc::clone(&scope_gen),
        view_gen: Arc::clone(&view_gen),
        media,
        patches,
        checkpoints: Arc::new(std::sync::Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1))),
        disk_dir: None,
        disk_max_bytes: 0,
        compose_errors,
        static_baked_by_layer: Arc::clone(&static_baked),
    });

    let tile = TileKey::new(77, 0, 0).unwrap();
    let k0 = LayerTileKey::new(tile, 0);
    let k1 = LayerTileKey::new(tile, 1);
    let mut dl0 = DirtyLog::default();
    let seq1 = dl0.push_rect(tile.logical_rect());
    pool.sync_layer_dirty_log(0, &dl0, Some(&[tile.logical_rect()]));
    pool.set_active_tiles(BTreeSet::from([k0, k1]), &BTreeSet::new());

    let cancel_seq1 = Arc::new(AtomicBool::new(false));
    let cancel_l1 = Arc::new(AtomicBool::new(false));
    pool.register_test_inflight_cancel(k1, 1, Arc::clone(&cancel_l1));
    pool.set_test_hold_before_publish(Some((k0, seq1)));
    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleActiveLayer(0),
        key: k0,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq1,
        scene: Arc::clone(&idx1),
        cancel: Arc::clone(&cancel_seq1),
        kind: pool::JobKind::StaticLayer { is_review: false },
    });
    assert!(pool.wait_for_test_hold_before_publish(k0, seq1, std::time::Duration::from_secs(3)));

    append_stroke(&mut world, 0, make_brush_stroke(2, 0, 0, vec![[20.0, 20.0], [70.0, 70.0]], [0.0, 1.0, 0.0, 1.0]));
    let seq2 = dl0.push_rect(tile.logical_rect());
    append_stroke(&mut world, 0, make_brush_stroke(3, 0, 0, vec![[30.0, 30.0], [80.0, 80.0]], [0.0, 0.0, 1.0, 1.0]));
    let seq3 = dl0.push_rect(tile.logical_rect());
    let idx3 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    pool.sync_layer_dirty_log(0, &dl0, Some(&[tile.logical_rect()]));

    assert!(!cancel_seq1.load(Ordering::Relaxed), "incremental sync_layer_dirty_log(Some(rects)) must NOT cancel in-flight static job");
    assert!(!cancel_l1.load(Ordering::Relaxed), "Layer 0 sync must NEVER cancel Layer 1 in-flight job");

    pool.set_test_hold_before_publish(None);
    let mut got_seq1 = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        for done in pool.drain_completed() {
            if done.key == k0 && done.validated_seq == seq1 {
                got_seq1 = Some(done);
                break;
            }
        }
        if got_seq1.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let done1 = got_seq1.expect("near-current static completion at seq1 must not be discarded");
    assert!(done1.near_current);
    assert!(pool.should_accept_completed(&done1, 1, &dl0));
    assert!(!pool.should_accept_completed(&done1, 2, &dl0));

    pool.schedule_followup_static_tile(k0, done1.priority, (1, 1), seq3, idx3, false);
    let mut got_seq3 = None;
    let deadline3 = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline3 {
        for done in pool.drain_completed() {
            if done.key == k0 && done.validated_seq == seq3 {
                got_seq3 = Some(done);
                break;
            }
        }
        if got_seq3.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let done3 = got_seq3.expect("follow-up S_cur static tile must complete");
    assert!(!done3.near_current);
    assert!(seq2 < seq3);
    assert_eq!(static_baked[0].load(Ordering::Relaxed), 2);
    assert_eq!(static_baked[1].load(Ordering::Relaxed), 0);

    // Full invalidation on Layer 0 still must NOT cancel Layer 1 in-flight job!
    let mut dl0_full = dl0;
    dl0_full.invalidate_all();
    pool.sync_layer_dirty_log(0, &dl0_full, None);
    assert!(!cancel_l1.load(Ordering::Relaxed), "Layer 0 full invalidation must NOT cancel Layer 1");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn compose_error_retries_bounded_and_recovers_cleanly() {
    let mut world = WorldState::new(cid(), owner(0), "ComposeRetry".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [50.0, 50.0]], [1.0, 0.0, 0.0, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let patches = Arc::new(std::sync::Mutex::new(DecodedPatchStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let static_baked = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
    let pool = pool::WorkerPool::start(pool::WorkerPoolConfig {
        threads: 1,
        scope_gen: Arc::clone(&scope_gen),
        view_gen: Arc::clone(&view_gen),
        media,
        patches,
        checkpoints: Arc::new(std::sync::Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1))),
        disk_dir: None,
        disk_max_bytes: 0,
        compose_errors: Arc::clone(&compose_errors),
        static_baked_by_layer: static_baked,
    });

    let k_ok = LayerTileKey::new(TileKey::new(77, 0, 0).unwrap(), 0);
    let k_fail = LayerTileKey::new(TileKey::new(77, 1, 0).unwrap(), 0);
    let mut dl = DirtyLog::default();
    let seq1 = dl.push_rect(k_ok.tile.logical_rect());
    let seq1b = dl.push_rect(k_fail.tile.logical_rect());
    pool.sync_layer_dirty_log(0, &dl, Some(&[k_ok.tile.logical_rect(), k_fail.tile.logical_rect()]));
    pool.set_active_tiles(BTreeSet::from([k_ok, k_fail]), &BTreeSet::new());

    pool.inject_test_compose_failures(k_ok, usize::from(pool::MAX_STATIC_COMPOSE_RETRIES));
    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleActiveLayer(0),
        key: k_ok,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq1b,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    });
    let mut recovered = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if pool.drain_completed().iter().any(|c| c.key == k_ok && c.validated_seq == seq1b) {
            recovered = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(recovered);
    assert_eq!(compose_errors.load(Ordering::Relaxed), u64::from(pool::MAX_STATIC_COMPOSE_RETRIES));
    assert!(pool.drain_failed_tiles().is_empty());
    assert!(pool.persistent_compose_error(k_ok).is_none());
    assert!(seq1 < seq1b);

    pool.inject_test_compose_failures(k_fail, 5);
    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleActiveLayer(0),
        key: k_fail,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq1b,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    });
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline2 {
        if pool.is_tile_compose_exhausted(k_fail, seq1b) && pool.pending_count() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(pool.is_tile_compose_exhausted(k_fail, seq1b));
    assert!(pool.persistent_compose_error(k_fail).is_some());
    assert_eq!(pool.drain_failed_tiles().len(), 1);

    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleActiveLayer(0),
        key: k_fail,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq1b,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    });
    assert_eq!(pool.pending_count(), 0);

    let seq2 = dl.push_rect(k_fail.tile.logical_rect());
    pool.sync_layer_dirty_log(0, &dl, Some(&[k_fail.tile.logical_rect()]));
    pool.inject_test_compose_failures(k_fail, 0);
    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleActiveLayer(0),
        key: k_fail,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq2,
        scene: idx,
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    });
    let mut healed = false;
    let deadline3 = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline3 {
        if pool.drain_completed().iter().any(|c| c.key == k_fail && c.validated_seq == seq2) {
            healed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(healed);
    assert!(pool.persistent_compose_error(k_fail).is_none());
}

#[test]
fn hidden_first_lru_evicts_hidden_then_non_active_then_active_preserving_overview() {
    // Budget fits exactly 3 non-empty layer tiles!
    let tiny = TileBudget { cpu_cache_bytes: 3 * TILE_RGBA_BYTES, ..TileBudget::conservative() };
    let mut mgr = WorldTileManager::new(tiny, None);
    let overview_tile = TileKey::new(MAX_TILE_LOD, 0, 0).unwrap();
    mgr.overview_tiles.insert(overview_tile);
    mgr.active_layer = 1;
    mgr.hidden_layers = 1u8 << 2;

    let k_overview = LayerTileKey::new(overview_tile, 0);
    let k_active = LayerTileKey::new(TileKey::new(94, 1, 1).unwrap(), 1);
    let k_hidden = LayerTileKey::new(TileKey::new(94, 2, 2).unwrap(), 2);
    let k_non_active = LayerTileKey::new(TileKey::new(94, 3, 3).unwrap(), 0);
    let k_new = LayerTileKey::new(TileKey::new(94, 4, 4).unwrap(), 1);

    let dummy =
        |v: u8| CachedLayerTile { rgba8: Some(Arc::new(vec![v; TILE_RGBA_BYTES])), validated_seq: 1, pending_assets: 0, rendered_objects: 1, lru_tick: 0 };
    mgr.insert_layer_tile(k_overview, dummy(1));
    mgr.insert_layer_tile(k_active, dummy(2));
    mgr.insert_layer_tile(k_hidden, dummy(3));

    // Inserting 4th tile MUST evict k_hidden first (even though k_overview and k_active are older)!
    mgr.insert_layer_tile(k_non_active, dummy(4));
    assert!(mgr.get_any_layer_tile(k_hidden).is_none(), "hidden non-overview tile must evict first");
    assert!(mgr.get_any_layer_tile(k_overview).is_some(), "overview pin must survive");
    assert!(mgr.get_any_layer_tile(k_active).is_some(), "active-layer tile must survive");

    // Inserting 5th tile MUST evict k_non_active before k_active or k_overview!
    mgr.insert_layer_tile(k_new, dummy(5));
    assert!(mgr.get_any_layer_tile(k_non_active).is_none(), "visible non-active tile must evict before active/overview");
    assert!(mgr.get_any_layer_tile(k_active).is_some());
    assert!(mgr.get_any_layer_tile(k_overview).is_some());

    // Verified-empty metadata entry costs 0 cpu_bytes and must NOT evict any pixel tile!
    let k_empty = LayerTileKey::new(TileKey::new(94, 9, 9).unwrap(), 3);
    mgr.insert_layer_tile(k_empty, CachedLayerTile { rgba8: None, validated_seq: 1, pending_assets: 0, rendered_objects: 0, lru_tick: 0 });
    assert_eq!(mgr.stats().cpu_cache_tiles, 3);
    assert_eq!(mgr.stats().cpu_cache_empty_tiles, 1);
    assert_eq!(mgr.stats().cpu_cache_bytes, 3 * TILE_RGBA_BYTES);
}

#[test]
fn insert_layer_tile_retains_live_handoff_until_tile_valid_at_current_seq() {
    let world = WorldState::new(cid(), owner(0), "HandoffRetain".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://handoff.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    let key = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
    let sid = StrokeId::new(&hex(900)).unwrap();
    let seq0 = mgr.layer_edit_seq(0);
    mgr.record_live_layer_handoff(key, sid, seq0, Arc::new(vec![77u8; TILE_RGBA_BYTES]));
    assert!(mgr.live_handoff.contains_key(&key));

    let seq1 = mgr.layer_dirty_logs[0].push_rect(key.tile.logical_rect());
    let seq2 = mgr.layer_dirty_logs[0].push_rect(key.tile.logical_rect());
    mgr.insert_layer_tile(
        key,
        CachedLayerTile { rgba8: Some(Arc::new(vec![10u8; TILE_RGBA_BYTES])), validated_seq: seq1, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
    );
    assert!(mgr.live_handoff.contains_key(&key), "stale CPU completion seq1 < seq2 must NOT evict live_handoff");

    mgr.insert_layer_tile(
        key,
        CachedLayerTile { rgba8: Some(Arc::new(vec![20u8; TILE_RGBA_BYTES])), validated_seq: seq2, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
    );
    assert!(!mgr.live_handoff.contains_key(&key), "valid CPU completion at seq2 must retire live_handoff");
}

#[test]
fn apply_committed_fill_patch_handoff_stamps_layer_frame0_and_retires_on_static_complete() {
    let mut world = WorldState::new(cid(), owner(0), "FillHandoff".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(1, 0, 1, 0, vec![[20.0, 20.0], [60.0, 20.0]], [0.9, 0.1, 0.1, 1.0]));
    let mut idx = WorldSceneIndex::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://fill.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::new(idx.clone()));

    let tile = TileKey::new(94, 0, 0).unwrap();
    let k1 = LayerTileKey::new(tile, 1);
    mgr.render_static_layer_tile_blocking(k1, 0, &mut |_| Ok(None)).unwrap();

    let mask = GrayFrame { width: 16, height: 16, gray: vec![255u8; 256] };
    let patch = RasterPatch {
        id: PatchId::new(&hex(700)).unwrap(),
        canvas: cid(),
        owner: owner(0),
        layer: 1,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [10.0, 40.0],
        width: 32.0,
        height: 32.0,
        pixel_w: 16,
        pixel_h: 16,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.1, 0.85, 0.2, 1.0] }, mask_asset: AssetHash::new(&"b".repeat(64)).unwrap(), mask_byte_len: 16 },
    };
    let op = append_edit(&mut world, 0, Edit::AddPatch { patch: Box::new(patch.clone()) });
    let delta = idx.apply_accepted(&op).unwrap();

    // Call handoff BEFORE update_scene -> survives update_scene because patch is committed & visible!
    mgr.apply_committed_fill_patch_handoff(&patch, &mask, &[tile]);
    mgr.update_scene(Arc::new(idx.clone()), &delta);
    let handoff = mgr.get_live_blend_layer_handoff(k1).expect("fill patch handoff must survive its own update_scene");
    let side = TILE_PHYSICAL as usize;
    let px = |x: usize, y: usize| -> [u8; 4] {
        let off = ((y + TILE_APRON as usize) * side + (x + TILE_APRON as usize)) * 4;
        [handoff[off], handoff[off + 1], handoff[off + 2], handoff[off + 3]]
    };
    assert!(px(25, 55)[1] > 200 && px(25, 55)[3] == 255, "fill green must appear on Frame 0");
    assert!(px(35, 20)[0] > 200, "existing red stroke on Layer 1 must remain intact");

    // Static completion at cur_seq retires the handoff!
    let cur_seq = mgr.layer_edit_seq(1);
    mgr.insert_layer_tile(
        k1,
        CachedLayerTile { rgba8: Some(Arc::new(vec![1u8; TILE_RGBA_BYTES])), validated_seq: cur_seq, pending_assets: 0, rendered_objects: 2, lru_tick: 0 },
    );
    assert!(mgr.get_live_blend_layer_handoff(k1).is_none());

    // Undo patch visibility drops any active fill handoff!
    mgr.apply_committed_fill_patch_handoff(&patch, &mask, &[tile]);
    let op_undo = append_edit(&mut world, 0, Edit::SetPatchVisible { patch: patch.id, visible: false });
    let d_undo = idx.apply_accepted(&op_undo).unwrap();
    mgr.update_scene(Arc::new(idx), &d_undo);
    assert!(mgr.get_live_blend_layer_handoff(k1).is_none(), "undoing fill patch must drop its handoff");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn followup_static_tile_requires_active_tile_and_checks_7_tier_priority_order() {
    assert!(pool::JobPriority::ColdCoarse(0) < pool::JobPriority::AnimatedMedia(0));
    assert!(pool::JobPriority::AnimatedMedia(0) < pool::JobPriority::VisibleActiveLayer(0));
    assert!(pool::JobPriority::VisibleActiveLayer(0) < pool::JobPriority::VisibleOtherLayer(0));
    assert!(pool::JobPriority::VisibleOtherLayer(0) < pool::JobPriority::DeferredCoarse(0));
    assert!(pool::JobPriority::DeferredCoarse(0) < pool::JobPriority::OverviewPin(0));
    assert!(pool::JobPriority::OverviewPin(0) < pool::JobPriority::Prefetch(0));

    let world = WorldState::new(cid(), owner(0), "Followup".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://followup.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));
    let offscreen = LayerTileKey::new(TileKey::new(94, 50, 50).unwrap(), 0);
    let seq = mgr.layer_dirty_logs[0].push_rect(offscreen.tile.logical_rect());
    mgr.pool.sync_layer_dirty_log(0, &mgr.layer_dirty_logs[0], Some(&[offscreen.tile.logical_rect()]));
    mgr.pool.set_active_tiles(BTreeSet::new(), &BTreeSet::new());
    mgr.pool.schedule_followup_static_tile(offscreen, pool::JobPriority::Prefetch(3), (mgr.scope_gen(), 1), seq, idx, false);
    assert_eq!(mgr.stats().pending_jobs, 0, "followup for off-screen inactive tile must not enqueue");
}

#[test]
fn overview_tiles_pin_lod97_root_and_neighbor_ring_without_delta_overflow() {
    let world = WorldState::new(cid(), owner(0), "OverviewPin".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://overview.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    let view94 = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 256, height: 256 };
    let ov94 = mgr.compute_overview_tiles(&view94, 94);
    assert!(ov94.len() <= OVERVIEW_TILE_CAP_DESKTOP);
    assert!(ov94.iter().all(|t| t.lod <= MAX_TILE_LOD));
    for ty in -1_i128..=0 {
        for tx in -1_i128..=0 {
            assert!(ov94.contains(&TileKey { lod: MAX_TILE_LOD, tx, ty }));
        }
    }
    let lod97_count = ov94.iter().filter(|t| t.lod == MAX_TILE_LOD).count();
    assert!(lod97_count > 4);

    let view95 = Viewport { camera: photocraft_scene::coordinates::target(cid(), Default::default(), 0, 0.5).unwrap(), width: 256, height: 256 };
    let ov95 = mgr.compute_overview_tiles(&view95, 95);
    assert!(ov95.len() <= OVERVIEW_TILE_CAP_DESKTOP);
    assert!(ov95.iter().all(|t| t.lod <= MAX_TILE_LOD));
    assert!(ov95.iter().any(|t| t.lod == 96));
}

#[test]
fn failed_decode_hashes_quarantine_is_bounded_and_cleared_on_purge_scope() {
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    let h0 = AssetHash::new(&format!("{:064x}", 1)).unwrap();
    mgr.record_decode_failure(h0, "test", "corrupt");
    assert!(mgr.is_decode_failed(&h0));
    for i in 2..=(MAX_FAILED_DECODE_HASHES + 9) {
        let h = AssetHash::new(&format!("{i:064x}")).unwrap();
        mgr.record_decode_failure(h, "test", "corrupt");
    }
    assert_eq!(mgr.failed_decode_hashes.len(), MAX_FAILED_DECODE_HASHES);
    assert!(!mgr.is_decode_failed(&h0));
    let newest = AssetHash::new(&format!("{:064x}", MAX_FAILED_DECODE_HASHES + 9)).unwrap();
    assert!(mgr.is_decode_failed(&newest));
    mgr.purge_scope();
    assert!(mgr.failed_decode_hashes.is_empty());
}

#[test]
fn trl05_register_media_frame_bumps_patch_assets_gen_and_evicts_pending_tiles() {
    let world = WorldState::new(cid(), owner(0), "TRL05-MediaEvict".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl05.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    let seq = mgr.layer_edit_seq(0);
    let k_pending = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
    let k_complete = LayerTileKey::new(TileKey::new(94, 1, 0).unwrap(), 0);
    mgr.insert_layer_tile(
        k_pending,
        CachedLayerTile { rgba8: Some(Arc::new(vec![255u8; TILE_RGBA_BYTES])), validated_seq: seq, pending_assets: 1, rendered_objects: 0, lru_tick: 0 },
    );
    mgr.insert_layer_tile(
        k_complete,
        CachedLayerTile { rgba8: Some(Arc::new(vec![255u8; TILE_RGBA_BYTES])), validated_seq: seq, pending_assets: 0, rendered_objects: 0, lru_tick: 0 },
    );
    mgr.insert_dynamic_layer_tile(
        k_pending,
        CachedDynamicLayerTile { rgba8: Some(Arc::new(vec![255u8; TILE_RGBA_BYTES])), validated_seq: seq, dynamic_sig: 42, request_gen: 1, pending_assets: 1 },
    );

    let gen_before = mgr.patch_assets_gen();
    let h = AssetHash::new(&format!("{:064x}", 501u128)).unwrap();
    mgr.register_media_frame(h, Arc::new(RgbaFrame { width: 1, height: 1, rgba: vec![255, 0, 0, 255] }));

    assert_eq!(mgr.patch_assets_gen(), gen_before + 1);
    assert!(mgr.get_any_layer_tile(k_pending).is_none());
    assert!(mgr.get_valid_dynamic_layer_tile(k_pending, 42).is_none());
    assert!(mgr.get_any_layer_tile(k_complete).is_some());
}

#[test]
fn trl09_compute_overview_tiles_pins_3x2_lod97_wide_pan_outside_root() {
    let world = WorldState::new(cid(), owner(0), "TRL09-WidePan".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl09.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    let unit = photocraft_scene::coordinates::local_unit(0).unwrap();
    let center = photocraft_scene::Point { x: photocraft_scene::Wide(5696_i128 * unit), y: photocraft_scene::Wide(4096_i128 * unit) };
    let view = Viewport { camera: photocraft_scene::coordinates::target(cid(), center, 0, 0.5).unwrap(), width: 1606, height: 988 };
    let rect = viewport_world_rect(&view).unwrap();
    let (rx0, rx1, ry0, ry1) = tile_bounds_for_rect(rect, MAX_TILE_LOD);
    assert_eq!((rx1 - rx0 + 1, ry1 - ry0 + 1), (3, 2));
    assert!(rx0 > 0 && ry0 > 0);

    let ov = mgr.compute_overview_tiles(&view, 95);
    assert!(ov.len() <= OVERVIEW_TILE_CAP_DESKTOP);
    for ty in ry0..=ry1 {
        for tx in rx0..=rx1 {
            assert!(ov.contains(&TileKey { lod: MAX_TILE_LOD, tx, ty }));
        }
    }
    let neighbor_ring_pinned = ov
        .iter()
        .any(|t| t.lod == MAX_TILE_LOD && (t.tx < rx0 || t.tx > rx1 || t.ty < ry0 || t.ty > ry1) && !(t.tx >= -1 && t.tx <= 0 && t.ty >= -1 && t.ty <= 0));
    assert!(neighbor_ring_pinned);
}

#[test]
fn s02a_set_scope_retains_asset_stores_on_same_canvas_review_toggle_and_purges_on_switch() {
    let canvas_a = CanvasId::new(&hex(601)).unwrap();
    let canvas_b = CanvasId::new(&hex(602)).unwrap();
    let world_a = WorldState::new(canvas_a, owner(0), "CanvasA".into()).unwrap();
    let world_b = WorldState::new(canvas_b, owner(0), "CanvasB".into()).unwrap();
    let idx_a = Arc::new(WorldSceneIndex::new(&world_a).unwrap());
    let idx_b = Arc::new(WorldSceneIndex::new(&world_b).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    let live_a = ScopeKey::new(1, "https://s02a.invalid", owner(0).as_str(), dev(0).as_str(), canvas_a, None);
    let review_a = ScopeKey::new(1, "https://s02a.invalid", owner(0).as_str(), dev(0).as_str(), canvas_a, Some(5));
    mgr.set_scope(live_a.clone(), Arc::clone(&idx_a));

    let media_hash = AssetHash::new(&format!("{:064x}", 610u128)).unwrap();
    let patch_hash = AssetHash::new(&format!("{:064x}", 611u128)).unwrap();
    let seed_assets = |m: &mut WorldTileManager| {
        m.register_media_frame(media_hash, Arc::new(RgbaFrame { width: 1, height: 1, rgba: vec![1, 2, 3, 255] }));
        m.register_patch_asset(
            patch_hash,
            PatchAssetRole::Rgba8,
            DecodedPatchAsset::Rgba(Arc::new(RgbaFrame { width: 1, height: 1, rgba: vec![4, 5, 6, 255] })),
        );
    };
    seed_assets(&mut mgr);
    let sg_live = mgr.scope_gen();

    mgr.set_scope(review_a, Arc::clone(&idx_a));
    assert_ne!(mgr.scope_gen(), sg_live);
    assert!(mgr.has_media_frame(&media_hash));
    assert!(mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8));

    mgr.set_scope(live_a, Arc::clone(&idx_a));
    assert!(mgr.has_media_frame(&media_hash));
    assert!(mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8));

    let live_b = ScopeKey::new(1, "https://s02a.invalid", owner(0).as_str(), dev(0).as_str(), canvas_b, None);
    mgr.set_scope(live_b, Arc::clone(&idx_b));
    assert!(!mgr.has_media_frame(&media_hash));
    assert!(!mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8));

    seed_assets(&mut mgr);
    let live_b_other_acct = ScopeKey::new(1, "https://s02a.invalid", owner(1).as_str(), dev(1).as_str(), canvas_b, None);
    mgr.set_scope(live_b_other_acct, Arc::clone(&idx_b));
    assert!(!mgr.has_media_frame(&media_hash));
    assert!(!mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8));

    seed_assets(&mut mgr);
    let live_b_other_act = ScopeKey::new(2, "https://s02a.invalid", owner(1).as_str(), dev(1).as_str(), canvas_b, None);
    mgr.set_scope(live_b_other_act, idx_b);
    assert!(!mgr.has_media_frame(&media_hash));
    assert!(!mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn gpu_satisfied_cancels_queued_cold_coarse_and_inflight_static_layer_jobs() {
    let mut world = WorldState::new(cid(), owner(0), "GpuSatCancel".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(1, 0, 0, 0, vec![[-200.0, -200.0], [200.0, 200.0]], [1.0, 0.0, 0.0, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let paused_pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), Arc::clone(&view_gen), media, None, 0, Arc::clone(&compose_errors));

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.pool = paused_pool;
    mgr.scope_gen = scope_gen;
    mgr.view_gen = view_gen;
    mgr.scope = Some(ScopeKey::new(1, "https://gpu-sat.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr.scene = Some(Arc::clone(&idx));

    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 512, height: 512 };
    let parent_lod = 95u8;
    let t_sat = TileKey::new(parent_lod, 0, 0).unwrap();
    let t_other = TileKey::new(parent_lod, -1, 0).unwrap();
    let k_sat = LayerTileKey::new(t_sat, 0);
    let k_other = LayerTileKey::new(t_other, 0);

    // Enqueue a queued ColdCoarse job for k_sat plus in-flight static & dynamic tokens.
    let cold_cancel = Arc::new(AtomicBool::new(false));
    mgr.pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::ColdCoarse(0),
        key: k_sat,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: 1,
        scene: Arc::clone(&idx),
        cancel: Arc::clone(&cold_cancel),
        kind: pool::JobKind::StaticLayer { is_review: false },
    });
    let inflight_sat_static = Arc::new(AtomicBool::new(false));
    let inflight_sat_dynamic = Arc::new(AtomicBool::new(false));
    let inflight_other_static = Arc::new(AtomicBool::new(false));
    mgr.pool.insert_inflight_cancel_for_test(k_sat, 1, false, Arc::clone(&inflight_sat_static));
    mgr.pool.insert_inflight_cancel_for_test(k_sat, 1, true, Arc::clone(&inflight_sat_dynamic));
    mgr.pool.insert_inflight_cancel_for_test(k_other, 1, false, Arc::clone(&inflight_other_static));

    let satisfied = BTreeSet::from([k_sat]);
    let empty_set = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: parent_lod,
        active_layer: 0,
        visible_layer_mask: 1u8 << 0,
        visible_tiles: &[t_sat, t_other],
        gpu_satisfied: &satisfied,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });

    let queued: BTreeSet<LayerTileKey> = mgr.pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
    assert!(!queued.contains(&k_sat), "queued ColdCoarse job for gpu_satisfied key must be dropped");
    assert!(cold_cancel.load(Ordering::Relaxed), "dropped ColdCoarse job cancel token must be set");
    assert!(inflight_sat_static.load(Ordering::Relaxed), "in-flight StaticLayer job for gpu_satisfied key must be cancelled");
    assert!(!inflight_sat_dynamic.load(Ordering::Relaxed), "in-flight DynamicLayer job must not be cancelled by static gpu_satisfied");
    assert!(!inflight_other_static.load(Ordering::Relaxed), "unrelated in-flight StaticLayer job must not be cancelled");
}

#[test]
fn handoff_invalidates_on_undone_stroke_and_subpixel_summary_changes_on_same_layer() {
    let mut world = WorldState::new(cid(), owner(0), "HandoffUndoSubpixel".into()).unwrap();
    let s1 = make_brush_stroke_on_layer(1, 0, 0, 0, vec![[20.0, 20.0], [80.0, 20.0]], [1.0, 0.0, 0.0, 1.0]);
    let s1_id = s1.id;
    append_stroke(&mut world, 0, s1);

    let mut idx = WorldSceneIndex::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://handoff-exact.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::new(idx.clone()));

    let tile = TileKey::new(94, 0, 0).unwrap();
    let k0 = LayerTileKey::new(tile, 0);
    let base_l0 = mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap();
    assert!(base_l0.rgba8.is_some());

    // 1. Stroke handoff S2 + committed fill handoff P1 on Layer 0:
    //    Undoing earlier stroke S1 (SetStrokeVisible { visible: false }) MUST invalidate BOTH handoffs!
    let s2 = make_brush_stroke_on_layer(2, 0, 0, 0, vec![[20.0, 60.0], [80.0, 60.0]], [0.0, 1.0, 0.0, 1.0]);
    let p2 = SharedStroke { stroke: s2.clone(), device: dev(0), provenance: None, visible: true, created_revision: 2, changed_revision: 2 };
    let live2 = mgr.render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, None)], s2.id, 0, std::slice::from_ref(&p2), &mut |_| Ok(None)).unwrap();
    mgr.record_live_layer_handoff(k0, s2.id, mgr.layer_edit_seq(0), Arc::new(live2[0].1.rgba8.clone().unwrap()));

    let fill_patch = RasterPatch {
        id: PatchId::new(&hex(901)).unwrap(),
        canvas: cid(),
        owner: owner(0),
        layer: 0,
        anchor: RegionKey::default(),
        offset: [10.0, 10.0],
        width: 80.0,
        height: 80.0,
        pixel_w: 16,
        pixel_h: 16,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.1, 0.2, 0.9, 1.0] }, mask_asset: AssetHash::new(&"b".repeat(64)).unwrap(), mask_byte_len: 16 },
        preserve_alpha: false,
    };
    let mask = GrayFrame { width: 16, height: 16, gray: vec![255u8; 256] };
    mgr.apply_committed_fill_patch_handoff(&fill_patch, &mask, &[tile]);
    assert!(mgr.get_live_blend_layer_handoff(k0).is_some());

    // Commit S2 & fill patch AND undo earlier S1 on Layer 0.
    let op_s2 = append_stroke(&mut world, 0, s2);
    let op_fill = append_edit(&mut world, 0, Edit::AddPatch { patch: Box::new(fill_patch) });
    let op_undo_s1 = append_edit(&mut world, 0, Edit::SetStrokeVisible { stroke: s1_id, visible: false });
    let mut delta = idx.apply_accepted(&op_s2).unwrap();
    delta.merge(idx.apply_accepted(&op_fill).unwrap());
    delta.merge(idx.apply_accepted(&op_undo_s1).unwrap());
    mgr.update_scene(Arc::new(idx.clone()), &delta);

    assert!(!mgr.live_handoff.contains_key(&k0), "undoing earlier stroke S1 must drop stale stroke live_handoff");
    assert!(mgr.get_live_blend_layer_handoff(k0).is_none(), "undoing earlier stroke S1 must drop stale committed fill handoff");

    // 2. Sub-pixel summary change (depth-1 tiny stroke on coarse MAX_TILE_LOD overview tile):
    //    Not present in `query.direct`, yet MUST invalidate BOTH stroke & fill handoffs!
    let coarse_tile = TileKey::new(MAX_TILE_LOD, 0, 0).unwrap();
    let k_coarse = LayerTileKey::new(coarse_tile, 0);
    mgr.render_static_layer_tile_blocking(k_coarse, 0, &mut |_| Ok(None)).unwrap();

    let s3 = make_brush_stroke_on_layer(3, 0, 0, 0, vec![[30.0, 30.0], [90.0, 30.0]], [0.0, 0.0, 1.0, 1.0]);
    let p3 = SharedStroke { stroke: s3.clone(), device: dev(0), provenance: None, visible: true, created_revision: 5, changed_revision: 5 };
    let live3 = mgr.render_live_layer_tiles_nonblocking(0, &[(coarse_tile, 0, false, None)], s3.id, 0, std::slice::from_ref(&p3), &mut |_| Ok(None)).unwrap();
    mgr.record_live_layer_handoff(k_coarse, s3.id, mgr.layer_edit_seq(0), Arc::new(live3[0].1.rgba8.clone().unwrap()));

    let fill2 = RasterPatch {
        id: PatchId::new(&hex(902)).unwrap(),
        canvas: cid(),
        owner: owner(0),
        layer: 0,
        anchor: RegionKey::default(),
        offset: [10.0, 10.0],
        width: 80.0,
        height: 80.0,
        pixel_w: 16,
        pixel_h: 16,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.8, 0.8, 0.1, 1.0] }, mask_asset: AssetHash::new(&"c".repeat(64)).unwrap(), mask_byte_len: 16 },
        preserve_alpha: false,
    };
    mgr.apply_committed_fill_patch_handoff(&fill2, &mask, &[coarse_tile]);

    let op_s3 = append_stroke(&mut world, 0, s3);
    let op_fill2 = append_edit(&mut world, 0, Edit::AddPatch { patch: Box::new(fill2) });
    // Tiny depth-1 stroke at world (32, 32) -> falls into `query.summaries` at MAX_TILE_LOD (not `query.direct`)!
    let mut tiny = make_brush_stroke_on_layer(4, 0, 0, 1, vec![[3200.0, 3200.0], [3204.0, 3200.0]], [0.9, 0.1, 0.9, 1.0]);
    tiny.width = 4.0;
    tiny.brush = None;
    let tiny_id = tiny.id;
    let op_tiny = append_stroke(&mut world, 0, tiny);

    let mut d2 = idx.apply_accepted(&op_s3).unwrap();
    d2.merge(idx.apply_accepted(&op_fill2).unwrap());
    d2.merge(idx.apply_accepted(&op_tiny).unwrap());
    assert!(
        !idx.query_tile_layer(coarse_tile, 0).direct.contains(&SceneObject::Stroke(tiny_id)),
        "tiny depth-1 stroke must be in summaries, not direct, at MAX_TILE_LOD"
    );
    mgr.update_scene(Arc::new(idx), &d2);

    assert!(!mgr.live_handoff.contains_key(&k_coarse), "sub-pixel summary edit must drop stale stroke live_handoff");
    assert!(mgr.get_live_blend_layer_handoff(k_coarse).is_none(), "sub-pixel summary edit must drop stale fill handoff");
}

#[test]
fn insert_layer_tile_retains_fill_and_blend_handoff_while_pending_assets_or_stale() {
    let world = WorldState::new(cid(), owner(0), "BlendHandoffRetain".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://blend-retain.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    let tile = TileKey::new(94, 0, 0).unwrap();
    let k0 = LayerTileKey::new(tile, 0);
    let seq1 = mgr.layer_edit_seq(0);
    mgr.record_live_blend_layer_handoff(k0, seq1, Arc::new(vec![180u8; TILE_RGBA_BYTES]));
    assert!(mgr.get_live_blend_layer_handoff(k0).is_some());

    // 1. Static tile completing with `pending_assets > 0` MUST NOT drop the Frame-0 handoff!
    mgr.insert_layer_tile(
        k0,
        CachedLayerTile { rgba8: Some(Arc::new(vec![10u8; TILE_RGBA_BYTES])), validated_seq: seq1, pending_assets: 1, rendered_objects: 1, lru_tick: 0 },
    );
    assert!(mgr.get_live_blend_layer_handoff(k0).is_some(), "pending_assets > 0 static tile must retain live_blend_handoff");

    // 2. Static tile completing at a now-stale seq (layer dirty log moved past seq1) MUST NOT drop the handoff!
    let seq2 = mgr.layer_dirty_logs[0].push_rect(tile.physical_rect());
    mgr.insert_layer_tile(
        k0,
        CachedLayerTile { rgba8: Some(Arc::new(vec![20u8; TILE_RGBA_BYTES])), validated_seq: seq1, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
    );
    assert!(mgr.get_live_blend_layer_handoff(k0).is_some(), "stale static tile must retain live_blend_handoff");

    // 3. Complete valid static tile at current seq2 with pending_assets == 0 retires the handoff!
    mgr.insert_layer_tile(
        k0,
        CachedLayerTile { rgba8: Some(Arc::new(vec![30u8; TILE_RGBA_BYTES])), validated_seq: seq2, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
    );
    assert!(mgr.get_live_blend_layer_handoff(k0).is_none(), "valid static tile with pending_assets == 0 must retire live_blend_handoff");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn overview_tiles_prioritize_coarsest_lod97_and_defer_dyadic_ancestors_to_gpu_mip() {
    let mut world = WorldState::new(cid(), owner(0), "OverviewCoarsestFirst".into()).unwrap();
    // Populate all 8 layers across a 7x7 grid inside LOD 97 tile (0, 0) [0..2048, 0..2048].
    let mut sid = 10_000u128;
    for gy in 0..7 {
        for gx in 0..7 {
            let x = f64::from(gx) * 260.0 + 40.0;
            let y = f64::from(gy) * 260.0 + 40.0;
            for l in 0..LAYER_COUNT as u8 {
                append_stroke(&mut world, 0, make_brush_stroke_on_layer(sid, 0, l, 0, vec![[x, y], [x + 80.0, y + 20.0]], [0.3, 0.5, 0.8, 1.0]));
                sid += 1;
            }
        }
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    // 1. Under conservative cap (16) on an 8-layer canvas, coarsest-first iteration must pin all
    //    8 layers of `LOD 97 (0, 0)` first rather than exhausting the cap on `LOD 95/96`.
    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let paused_pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), Arc::clone(&view_gen), media, None, 0, Arc::clone(&compose_errors));
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.pool = paused_pool;
    mgr.scope_gen = scope_gen;
    mgr.view_gen = view_gen;
    mgr.scope = Some(ScopeKey::new(1, "https://coarsest.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr.scene = Some(Arc::clone(&idx));

    let unit = photocraft_scene::coordinates::local_unit(0).unwrap();
    let center = photocraft_scene::Point { x: photocraft_scene::Wide(256_i128 * unit), y: photocraft_scene::Wide(128_i128 * unit) };
    let view94 = Viewport { camera: photocraft_scene::coordinates::target(cid(), center, 0, 1.0).unwrap(), width: 512, height: 256 };
    let vis94 = vec![TileKey::new(94, 0, 0).unwrap(), TileKey::new(94, 1, 0).unwrap()];
    let empty_set = BTreeSet::new();
    // LS-02: while visible tiles are still missing (`missing_visible_count > 0`), OverviewPin jobs
    // MUST NOT be enqueued to race visible tile rebuilds on worker threads.
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view94,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0xFF,
        visible_tiles: &vis94,
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: true,
    });
    let queued_while_missing: BTreeSet<LayerTileKey> = mgr.pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
    assert!(
        queued_while_missing.iter().all(|k| k.tile.lod == 94),
        "LS-02: OverviewPin jobs must not race active visible tile rebuilds; queued={queued_while_missing:?}"
    );

    let overview_keys = mgr.overview_tiles_for_layers(0xFF);
    for l in 0..LAYER_COUNT as u8 {
        assert!(
            overview_keys.contains(&LayerTileKey::new(TileKey::new(MAX_TILE_LOD, 0, 0).unwrap(), l)),
            "conservative overview cap must prioritize LOD 97 root for layer {l}"
        );
    }

    // Once visible tiles are satisfied (`missing_visible_count == 0`), OverviewPin jobs enqueue!
    let vis94_sat: BTreeSet<LayerTileKey> = vis94.iter().flat_map(|&t| (0..LAYER_COUNT as u8).map(move |l| LayerTileKey::new(t, l))).collect();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view94,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0xFF,
        visible_tiles: &vis94,
        gpu_satisfied: &vis94_sat,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: true,
    });

    // 2. EW-10: When populated offscreen siblings exist (`(94,0,1)` and `(94,1,1)` are populated
    //    outside `vis94`), `delta = 1..=2` ancestors (`LOD 95`/`96`) MUST NOT be unconditionally
    //    deferred — they are allowed to pre-bake alongside the `LOD 97` root overview pin!
    let queued_partial: BTreeSet<LayerTileKey> = mgr.pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
    assert!(
        queued_partial.iter().any(|k| k.tile == TileKey::new(MAX_TILE_LOD, 0, 0).unwrap()),
        "sparse LOD 94 view must still keep unvisited LOD 97 root overview pin active"
    );
    assert!(
        queued_partial.iter().any(|k| k.tile.lod == 95 || k.tile.lod == 96),
        "EW-10: delta = 1..=2 ancestors with populated offscreen siblings must be allowed to pre-bake; queued={queued_partial:?}"
    );

    // 3. When ALL 4 populated LOD 94 children of `(95, 0, 0)` ARE visible, `(95, 0, 0)` MUST still
    //    defer to GPU mip synthesis, while `(96, 0, 0)` (which still has populated offscreen
    //    grandchildren) and `LOD 97 (0, 0)` remain allowed to pre-bake!
    let scope_gen_d = Arc::new(AtomicU64::new(2));
    let view_gen_d = Arc::new(AtomicU64::new(1));
    let media_d = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors_d = Arc::new(AtomicU64::new(0));
    let mut mgr_desk = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_desk.pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen_d), Arc::clone(&view_gen_d), media_d, None, 0, compose_errors_d);
    mgr_desk.scope_gen = scope_gen_d;
    mgr_desk.view_gen = view_gen_d;
    mgr_desk.scope = Some(ScopeKey::new(2, "https://coarsest-desk.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr_desk.scene = Some(Arc::clone(&idx));

    let center_quad = photocraft_scene::Point { x: photocraft_scene::Wide(256_i128 * unit), y: photocraft_scene::Wide(256_i128 * unit) };
    let view94_quad = Viewport { camera: photocraft_scene::coordinates::target(cid(), center_quad, 0, 1.0).unwrap(), width: 512, height: 512 };
    let vis94_quad = vec![TileKey::new(94, 0, 0).unwrap(), TileKey::new(94, 1, 0).unwrap(), TileKey::new(94, 0, 1).unwrap(), TileKey::new(94, 1, 1).unwrap()];
    let vis94_quad_sat: BTreeSet<LayerTileKey> = vis94_quad.iter().flat_map(|&t| (0..LAYER_COUNT as u8).map(move |l| LayerTileKey::new(t, l))).collect();
    mgr_desk.schedule_view_layers(&ScheduleViewRequest {
        view: &view94_quad,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0xFF,
        visible_tiles: &vis94_quad,
        gpu_satisfied: &vis94_quad_sat,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: true,
    });
    let queued_quad: BTreeSet<LayerTileKey> = mgr_desk.pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
    assert!(
        queued_quad.iter().all(|k| k.tile != TileKey::new(95, 0, 0).unwrap()),
        "LOD 95 (0, 0) with all 4 populated LOD 94 children visible must defer to GPU mip; queued={queued_quad:?}"
    );
    assert!(
        queued_quad.iter().any(|k| k.tile == TileKey::new(96, 0, 0).unwrap()),
        "EW-10: LOD 96 (0, 0) with populated offscreen grandchildren must be allowed to pre-bake; queued={queued_quad:?}"
    );
    assert!(
        queued_quad.iter().any(|k| k.tile == TileKey::new(MAX_TILE_LOD, 0, 0).unwrap()),
        "LOD 97 (0, 0) with populated offscreen descendants must remain active"
    );

    // 4. On a sparse world where ONLY the 4 visible LOD 94 children have content (offscreen
    //    siblings are empty), BOTH LOD 95 (delta=1) and LOD 96 (delta=2) defer to GPU mip!
    let mut sparse_world = WorldState::new(cid(), owner(0), "SparseDefer".into()).unwrap();
    append_stroke(&mut sparse_world, 0, make_brush_stroke_on_layer(90_001, 0, 0, 0, vec![[40.0, 40.0], [320.0, 320.0]], [0.8, 0.2, 0.2, 1.0]));
    let sparse_idx = Arc::new(WorldSceneIndex::new(&sparse_world).unwrap());
    let scope_gen_s = Arc::new(AtomicU64::new(3));
    let view_gen_s = Arc::new(AtomicU64::new(1));
    let media_s = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors_s = Arc::new(AtomicU64::new(0));
    let mut mgr_sparse = WorldTileManager::new(TileBudget::desktop(), None);
    mgr_sparse.pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen_s), Arc::clone(&view_gen_s), media_s, None, 0, compose_errors_s);
    mgr_sparse.scope_gen = scope_gen_s;
    mgr_sparse.view_gen = view_gen_s;
    mgr_sparse.scope = Some(ScopeKey::new(3, "https://coarsest-sparse.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr_sparse.scene = Some(sparse_idx);
    mgr_sparse.schedule_view_layers(&ScheduleViewRequest {
        view: &view94_quad,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0x01,
        visible_tiles: &vis94_quad,
        gpu_satisfied: &vis94_quad_sat,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: true,
    });
    let queued_sparse: BTreeSet<LayerTileKey> = mgr_sparse.pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
    assert!(
        queued_sparse.iter().all(|k| k.tile.lod != 95 && k.tile.lod != 96),
        "when all populated descendants are visible, LOD 95/96 must still defer to GPU mip; queued={queued_sparse:?}"
    );
}

#[test]
fn is_layer_tile_empty_fast_cache_and_overview_layers_cache_invalidation() {
    let mut world = WorldState::new(cid(), owner(0), "FastEmptyAndOverviewCache".into()).unwrap();
    let s0 = make_brush_stroke_on_layer(701, 0, 0, 0, vec![[20.0, 20.0], [80.0, 20.0]], [1.0, 0.0, 0.0, 1.0]);
    let s0_id = s0.id;
    let s1 = make_brush_stroke_on_layer(702, 0, 1, 0, vec![[30.0, 30.0], [90.0, 30.0]], [0.0, 0.8, 0.2, 1.0]);
    append_stroke(&mut world, 0, s0);
    append_stroke(&mut world, 0, s1);

    let mut idx = WorldSceneIndex::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://cache-test.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::new(idx.clone()));

    let t00 = TileKey::new(94, 0, 0).unwrap();
    let t_far = TileKey::new(94, 8, 8).unwrap();
    let k0_hit = LayerTileKey::new(t00, 0);
    let k0_empty = LayerTileKey::new(t_far, 0);

    // Bake populated and empty tiles into `cpu_cache`.
    let pop = mgr.render_static_layer_tile_blocking(k0_hit, 0, &mut |_| Ok(None)).unwrap();
    assert!(pop.rgba8.is_some() && pop.rendered_objects > 0);
    let emp = mgr.render_static_layer_tile_blocking(k0_empty, 0, &mut |_| Ok(None)).unwrap();
    assert!(emp.rgba8.is_none());
    assert!(!mgr.is_layer_tile_empty(k0_hit));
    assert!(mgr.is_layer_tile_empty(k0_empty));

    // Populate overview tiles and verify `overview_tiles_for_layers_cached` matches & invalidates on mask/edit changes.
    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 256, height: 256 };
    let empty_set = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0b0011,
        visible_tiles: &[t00],
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    let ov_both = mgr.overview_tiles_for_layers_cached(0b0011);
    assert_eq!(ov_both, mgr.overview_tiles_for_layers(0b0011));
    assert!(ov_both.iter().any(|k| k.layer == 0) && ov_both.iter().any(|k| k.layer == 1));
    let ov_l1_only = mgr.overview_tiles_for_layers_cached(0b0010);
    assert_eq!(ov_l1_only, mgr.overview_tiles_for_layers(0b0010));
    assert!(ov_l1_only.iter().all(|k| k.layer == 1));

    // Undoing the sole stroke on Layer 0 invalidates `cpu_cache` and overview cache immediately!
    let op_undo = append_edit(&mut world, 0, Edit::SetStrokeVisible { stroke: s0_id, visible: false });
    let delta_undo = idx.apply_accepted(&op_undo).unwrap();
    mgr.update_scene(Arc::new(idx.clone()), &delta_undo);
    assert!(mgr.is_layer_tile_empty(k0_hit), "erased/undone tile must immediately report empty despite stale cpu_cache pixels");
    let ov_after_undo = mgr.overview_tiles_for_layers_cached(0b0011);
    assert!(ov_after_undo.iter().all(|k| k.layer != 0), "overview cache must drop newly emptied layer 0");

    // Drawing into previously verified-empty `t_far` on Layer 0 immediately flips `is_layer_tile_empty` to false!
    let far_x = 8.0 * 256.0 + 40.0;
    let s_far = make_brush_stroke_on_layer(703, 0, 0, 0, vec![[far_x, far_x], [far_x + 40.0, far_x]], [0.1, 0.2, 0.9, 1.0]);
    let op_far = append_stroke(&mut world, 0, s_far);
    let delta_far = idx.apply_accepted(&op_far).unwrap();
    mgr.update_scene(Arc::new(idx), &delta_far);
    assert!(!mgr.is_layer_tile_empty(k0_empty), "newly drawn tile must immediately report non-empty despite prior verified-empty cache entry");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ew01_schedule_view_layers_deduplicates_occupancy_queries_and_batches_enqueues() {
    let mut world = WorldState::new(cid(), owner(0), "EW01-DedupBatch".into()).unwrap();
    let mut sid = 20_000u128;
    for l in 0..LAYER_COUNT as u8 {
        for tx in 0..2 {
            for ty in 0..2 {
                let x = f64::from(tx) * 256.0 + 40.0;
                let y = f64::from(ty) * 256.0 + 40.0;
                append_stroke(&mut world, 0, make_brush_stroke_on_layer(sid, 0, l, 0, vec![[x, y], [x + 80.0, y + 40.0]], [0.4, 0.6, 0.9, 1.0]));
                sid += 1;
            }
        }
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let paused_pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), Arc::clone(&view_gen), media, None, 0, compose_errors);

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.pool = paused_pool;
    mgr.scope_gen = scope_gen;
    mgr.view_gen = view_gen;
    mgr.scope = Some(ScopeKey::new(1, "https://ew01-dedup.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr.scene = Some(Arc::clone(&idx));

    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 512, height: 512 };
    let vis = vec![TileKey::new(94, 0, 0).unwrap(), TileKey::new(94, 1, 0).unwrap(), TileKey::new(94, 0, 1).unwrap(), TileKey::new(94, 1, 1).unwrap()];
    let empty_set = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0xFF,
        visible_tiles: &vis,
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    // 4 visible tiles x 8 layers = 32 distinct keys; without deduplication build_schedule_active_set
    // + enqueue_scheduled_layer_jobs queried 64 times.
    assert_eq!(mgr.last_schedule_content_queries, vis.len() * LAYER_COUNT, "schedule_view_layers must query each distinct (tile, layer) at most once");
    let queued = mgr.pool.pending_tiles_for_static();
    assert_eq!(queued.len(), vis.len() * LAYER_COUNT, "all 32 populated visible layer tiles must be enqueued in batch");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ew03_set_active_tiles_cancels_offscreen_inflight_drops_stale_cold_coarse_and_skips_disk_publish() {
    let mut world = WorldState::new(cid(), owner(0), "EW03-Cancel".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(1, 0, 0, 0, vec![[10.0, 10.0], [180.0, 180.0]], [0.9, 0.2, 0.1, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    // Part 1 & 2a: paused pool checks set_active_tiles cancellation of offscreen static & abandoned ColdCoarse.
    {
        let scope_gen = Arc::new(AtomicU64::new(1));
        let view_gen = Arc::new(AtomicU64::new(1));
        let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
        let compose_errors = Arc::new(AtomicU64::new(0));
        let pool = pool::WorkerPool::paused_for_test(scope_gen, view_gen, media, None, 0, compose_errors);

        let k_active = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
        let k_offscreen = LayerTileKey::new(TileKey::new(92, 0, 0).unwrap(), 0);
        let k_cold_stale = LayerTileKey::new(TileKey::new(96, 0, 0).unwrap(), 0);
        let k_cold_cur = LayerTileKey::new(TileKey::new(95, 0, 0).unwrap(), 0);

        let cancel_active_stat = Arc::new(AtomicBool::new(false));
        let cancel_off_stat = Arc::new(AtomicBool::new(false));
        let cancel_off_dyn = Arc::new(AtomicBool::new(false));
        pool.insert_inflight_cancel_for_test(k_active, 1, false, Arc::clone(&cancel_active_stat));
        pool.insert_inflight_cancel_for_test(k_offscreen, 1, false, Arc::clone(&cancel_off_stat));
        pool.insert_inflight_cancel_for_test(k_offscreen, 1, true, Arc::clone(&cancel_off_dyn));

        let cold_stale_cancel = Arc::new(AtomicBool::new(false));
        let cold_cur_cancel = Arc::new(AtomicBool::new(false));
        for (key, cancel) in [(k_cold_stale, Arc::clone(&cold_stale_cancel)), (k_cold_cur, Arc::clone(&cold_cur_cancel))] {
            pool.enqueue(pool::TileJob {
                priority: pool::JobPriority::ColdCoarse(0),
                key,
                scope_gen: 1,
                view_gen: 1,
                validated_seq: 1,
                scene: Arc::clone(&idx),
                cancel,
                kind: pool::JobKind::StaticLayer { is_review: false },
            });
        }

        pool.set_active_tiles(BTreeSet::from([k_active, k_cold_cur]), &BTreeSet::new());
        assert!(!cancel_active_stat.load(Ordering::Relaxed), "active static inflight must stay uncancelled");
        assert!(cancel_off_stat.load(Ordering::Relaxed), "offscreen static inflight must be cancelled");
        assert!(!cancel_off_dyn.load(Ordering::Relaxed), "dynamic inflight must not be cancelled by static set_active_tiles");
        assert!(cold_stale_cancel.load(Ordering::Relaxed), "abandoned ColdCoarse outside active_tiles must be dropped");
        assert!(!cold_cur_cancel.load(Ordering::Relaxed), "current ColdCoarse inside active_tiles must stay queued");
        let pending: Vec<LayerTileKey> = pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
        assert_eq!(pending, vec![k_cold_cur]);
    }

    // Part 2b & 3: live worker pool verifies view_gen mismatch skips stale ColdCoarse, current
    // ColdCoarse runs, and cancelled in-flight static job skips disk writes & completed insertion.
    {
        let tmp = tempfile::tempdir().unwrap();
        let scope_gen = Arc::new(AtomicU64::new(1));
        let view_gen = Arc::new(AtomicU64::new(2));
        let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
        let patches = Arc::new(std::sync::Mutex::new(DecodedPatchStore::new(1024 * 1024)));
        let compose_errors = Arc::new(AtomicU64::new(0));
        let static_baked = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
        let pool = pool::WorkerPool::start(pool::WorkerPoolConfig {
            threads: 1,
            scope_gen: Arc::clone(&scope_gen),
            view_gen: Arc::clone(&view_gen),
            media,
            patches,
            checkpoints: Arc::new(std::sync::Mutex::new(BakedCheckpointStore::new(16 * 1024 * 1024, 1))),
            disk_dir: Some(tmp.path().to_path_buf()),
            disk_max_bytes: 1024 * 1024,
            compose_errors,
            static_baked_by_layer: Arc::clone(&static_baked),
        });

        let k_stale_cold = LayerTileKey::new(TileKey::new(96, 0, 0).unwrap(), 0);
        let k_cur_cold = LayerTileKey::new(TileKey::new(95, 0, 0).unwrap(), 0);
        let k_cancel_disk = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
        pool.set_active_tiles(BTreeSet::from([k_cur_cold, k_cancel_disk]), &BTreeSet::new());

        // Enqueue stale ColdCoarse with old view_gen=1 (not in active_tiles) -> must be skipped!
        pool.enqueue(pool::TileJob {
            priority: pool::JobPriority::ColdCoarse(0),
            key: k_stale_cold,
            scope_gen: 1,
            view_gen: 1,
            validated_seq: 1,
            scene: Arc::clone(&idx),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::StaticLayer { is_review: false },
        });
        // Enqueue current ColdCoarse with view_gen=2 (in active_tiles) -> must complete!
        pool.enqueue(pool::TileJob {
            priority: pool::JobPriority::ColdCoarse(1),
            key: k_cur_cold,
            scope_gen: 1,
            view_gen: 2,
            validated_seq: 1,
            scene: Arc::clone(&idx),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::StaticLayer { is_review: false },
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_cur = false;
        let mut saw_stale = false;
        while std::time::Instant::now() < deadline {
            for done in pool.drain_completed() {
                if done.key == k_cur_cold {
                    saw_cur = true;
                }
                if done.key == k_stale_cold {
                    saw_stale = true;
                }
            }
            if saw_cur && pool.pending_count() == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(saw_cur, "current active ColdCoarse job must run and complete");
        assert!(!saw_stale, "stale-view_gen ColdCoarse outside active_tiles must be skipped");

        // Clear disk directory before Part 3 so any .ktile written would come strictly from k_cancel_disk.
        for entry in std::fs::read_dir(tmp.path()).unwrap().flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
        pool.set_test_hold_before_publish(Some((k_cancel_disk, 1)));
        pool.enqueue(pool::TileJob {
            priority: pool::JobPriority::VisibleActiveLayer(0),
            key: k_cancel_disk,
            scope_gen: 1,
            view_gen: 2,
            validated_seq: 1,
            scene: Arc::clone(&idx),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::StaticLayer { is_review: false },
        });
        assert!(pool.wait_for_test_hold_before_publish(k_cancel_disk, 1, std::time::Duration::from_secs(3)));
        // Remove k_cancel_disk from active_tiles while held -> cancels in-flight token!
        pool.set_active_tiles(BTreeSet::new(), &BTreeSet::new());
        pool.set_test_hold_before_publish(None);
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline2 && pool.pending_count() > 0 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(pool.drain_completed().is_empty(), "cancelled static job must not publish into completed queue");
        let ktile_count = std::fs::read_dir(tmp.path()).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "ktile")).count();
        assert_eq!(ktile_count, 0, "cancelled static job must skip disk write");
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ew04_visible_aware_lru_and_idle_prefetch_headroom_cap() {
    // Part A: historical active-layer (Layer 1) tiles from old LODs must evict BEFORE
    // current-LOD visible/pan_ring tiles on Layers 2-8.
    let tiny = TileBudget { cpu_cache_bytes: 6 * TILE_RGBA_BYTES, ..TileBudget::conservative() };
    let mut world = WorldState::new(cid(), owner(0), "EW04-LRU".into()).unwrap();
    for l in 1..=4u8 {
        append_stroke(&mut world, 0, make_brush_stroke_on_layer(u128::from(l), 0, l, 0, vec![[-100.0, -100.0], [400.0, 400.0]], [0.3, 0.5, 0.8, 1.0]));
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(tiny, None);
    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    mgr.pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), Arc::clone(&view_gen), media, None, 0, compose_errors);
    mgr.scope_gen = scope_gen;
    mgr.view_gen = view_gen;
    mgr.scope = Some(ScopeKey::new(1, "https://ew04-lru.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr.scene = Some(Arc::clone(&idx));

    let view94 = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 256, height: 256 };
    let vis_tile = TileKey::new(94, 0, 0).unwrap();
    let pan_tile = TileKey::new(94, 1, 0).unwrap();
    let empty_set = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view94,
        target_lod: 94,
        active_layer: 1,
        visible_layer_mask: 0xFF,
        visible_tiles: &[vis_tile],
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: true,
    });
    mgr.overview_tiles.clear();

    let dummy =
        |v: u8| CachedLayerTile { rgba8: Some(Arc::new(vec![v; TILE_RGBA_BYTES])), validated_seq: 1, pending_assets: 0, rendered_objects: 1, lru_tick: 0 };
    let cur_l2 = LayerTileKey::new(vis_tile, 2);
    let cur_l3 = LayerTileKey::new(vis_tile, 3);
    let cur_l4_pan = LayerTileKey::new(pan_tile, 4);
    let old_l1_a = LayerTileKey::new(TileKey::new(91, 0, 0).unwrap(), 1);
    let old_l1_b = LayerTileKey::new(TileKey::new(92, 0, 0).unwrap(), 1);
    let old_l1_c = LayerTileKey::new(TileKey::new(93, 0, 0).unwrap(), 1);
    // Insert current-LOD Layers 2..4 FIRST (oldest in LRU!), then historical old-LOD Layer 1 tiles.
    for (k, v) in [(cur_l2, 1), (cur_l3, 2), (cur_l4_pan, 3), (old_l1_a, 4), (old_l1_b, 5), (old_l1_c, 6)] {
        mgr.insert_layer_tile(k, dummy(v));
    }
    // Insert 3 new current-LOD tiles -> MUST evict all 3 old-LOD Layer 1 tiles, preserving Layers 2..4!
    for i in 0..3u8 {
        mgr.insert_layer_tile(LayerTileKey::new(vis_tile, 5 + i), dummy(10 + i));
    }
    assert!(mgr.get_any_layer_tile(old_l1_a).is_none(), "old-LOD Layer 1 tile A must evict first");
    assert!(mgr.get_any_layer_tile(old_l1_b).is_none(), "old-LOD Layer 1 tile B must evict first");
    assert!(mgr.get_any_layer_tile(old_l1_c).is_none(), "old-LOD Layer 1 tile C must evict first");
    assert!(mgr.get_any_layer_tile(cur_l2).is_some(), "current-LOD visible Layer 2 must survive");
    assert!(mgr.get_any_layer_tile(cur_l3).is_some(), "current-LOD visible Layer 3 must survive");
    assert!(mgr.get_any_layer_tile(cur_l4_pan).is_some(), "current-LOD pan_ring Layer 4 must survive");

    // Part B: repeated idle schedule_view_layers(allow_prefetch=true) converges with 0 re-enqueue thrash.
    // Populate a 3x3 grid inside single LOD-97 quadrant (0, 0) across 4 layers:
    // 4 overview tiles + 4 visible tiles = 8 protected slots, while pan_ring has 3*4 = 12 populated
    // tiles that exceed the remaining 2 slots of a 10-tile CPU cache.
    let mut big_world = WorldState::new(cid(), owner(0), "EW04-PrefetchCap".into()).unwrap();
    let mut sid = 50_000u128;
    for ty in 0..=2 {
        for tx in 0..=2 {
            let x = f64::from(tx) * 256.0 + 40.0;
            let y = f64::from(ty) * 256.0 + 40.0;
            for l in 0..4u8 {
                append_stroke(&mut big_world, 0, make_brush_stroke_on_layer(sid, 0, l, 0, vec![[x, y], [x + 80.0, y + 40.0]], [0.2, 0.7, 0.4, 1.0]));
                sid += 1;
            }
        }
    }
    let big_idx = Arc::new(WorldSceneIndex::new(&big_world).unwrap());
    // Cache holds 10 tiles total, while overview + visible + 4-layer pan_ring exceeds 10 tiles.
    let capped = TileBudget { cpu_cache_bytes: 10 * TILE_RGBA_BYTES, worker_threads: 1, ..TileBudget::conservative() };
    let mut live_mgr = WorldTileManager::new(capped, None);
    live_mgr.set_scope(ScopeKey::new(2, "https://ew04-cap.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), big_idx);

    let vis = [TileKey::new(94, 0, 0).unwrap()];
    let req = ScheduleViewRequest {
        view: &view94,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0x0F,
        visible_tiles: &vis,
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: true,
    };
    // Settle initial visible + overview + capped prefetch tiles.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let _ = live_mgr.poll_completed();
        live_mgr.schedule_view_layers(&req);
        if live_mgr.stats().pending_jobs == 0 && (0..4u8).all(|l| live_mgr.has_valid_layer_tile(LayerTileKey::new(vis[0], l))) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "EW04 idle prefetch did not converge");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let bakes_settled = live_mgr.stats().static_tiles_baked_total;
    for _ in 0..10 {
        let _ = live_mgr.poll_completed();
        live_mgr.schedule_view_layers(&req);
        assert_eq!(live_mgr.stats().pending_jobs, 0, "idle prefetch must converge with 0 re-enqueue thrash");
    }
    assert_eq!(live_mgr.stats().static_tiles_baked_total, bakes_settled, "settled idle frames must trigger 0 extra bakes");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ew07_job_pop_key_spatial_rank_and_tile_major_scheduling_under_saturation() {
    let mut world = WorldState::new(cid(), owner(0), "EW07-TileMajor".into()).unwrap();
    // Populate 8 layers across a 140-tile grid (140 * 8 = 1120 > MAX_QUEUED_JOBS = 1024),
    // centered around (0, 0) so every stroke stays well within MAX_STROKE_LOCAL.
    let mut sid = 70_000u128;
    let mut vis_tiles = Vec::with_capacity(140);
    for ty in -5..5i128 {
        for tx in -7..7i128 {
            let t = TileKey::new(94, tx, ty).unwrap();
            vis_tiles.push(t);
            let x = (tx as f64) * 256.0 + 40.0;
            let y = (ty as f64) * 256.0 + 40.0;
            for l in 0..LAYER_COUNT as u8 {
                append_stroke(&mut world, 0, make_brush_stroke_on_layer(sid, 0, l, 0, vec![[x, y], [x + 40.0, y + 20.0]], [0.5, 0.3, 0.8, 1.0]));
                sid += 1;
            }
        }
    }
    vis_tiles.sort_by_key(|t| (t.tx.unsigned_abs().saturating_add(t.ty.unsigned_abs()), t.ty, t.tx));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    // 1. Within VisibleOtherLayer, spatial rank r=0 with validated_seq=1 MUST pop before r=5 with validated_seq=20,
    //    while VisibleActiveLayer still beats VisibleOtherLayer.
    let mk_job = |priority: pool::JobPriority, layer: u8, validated_seq: u64| pool::TileJob {
        priority,
        key: LayerTileKey::new(vis_tiles[0], layer),
        scope_gen: 1,
        view_gen: 1,
        validated_seq,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    };
    let near_low_seq = mk_job(pool::JobPriority::VisibleOtherLayer(0), 2, 1);
    let far_high_seq = mk_job(pool::JobPriority::VisibleOtherLayer(5), 3, 20);
    let active_far = mk_job(pool::JobPriority::VisibleActiveLayer(99), 0, 1);
    assert!(pool::job_pop_key(&near_low_seq) < pool::job_pop_key(&far_high_seq), "spatial rank r=0 (seq=1) must beat r=5 (seq=20) within same tier");
    assert!(pool::job_pop_key(&active_far) < pool::job_pop_key(&near_low_seq), "VisibleActiveLayer must remain higher priority than VisibleOtherLayer");

    // 2. Under MAX_QUEUED_JOBS saturation (1120 > 1024), tile-major scheduling must interleave ALL 8
    //    layers for center tile 0 before outer edge tiles instead of dropping upper layers!
    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), Arc::clone(&view_gen), media, None, 0, compose_errors);
    mgr.scope_gen = scope_gen;
    mgr.view_gen = view_gen;
    mgr.scope = Some(ScopeKey::new(1, "https://ew07-sat.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr.scene = Some(idx);

    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 512, height: 512 };
    let empty_set = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0xFF,
        visible_tiles: &vis_tiles,
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    let queued = mgr.pool.pending_tiles_for_static();
    assert_eq!(queued.len(), MAX_QUEUED_JOBS, "queue should saturate at MAX_QUEUED_JOBS");
    let queued_set: BTreeSet<LayerTileKey> = queued.iter().map(|&(k, _)| k).collect();
    for l in 0..LAYER_COUNT as u8 {
        assert!(queued_set.contains(&LayerTileKey::new(vis_tiles[0], l)), "center tile 0 must be queued on layer {l} even under MAX_QUEUED_JOBS saturation");
    }
    let first_8_tiles: Vec<TileKey> = queued.iter().take(LAYER_COUNT).map(|&(k, _)| k.tile).collect();
    assert!(
        first_8_tiles.iter().all(|&t| t == vis_tiles[0]),
        "first LAYER_COUNT jobs must cover all layers of center tile 0 before moving to outer tiles: {first_8_tiles:?}"
    );
}

#[test]
fn ew23_03_overview_pin_cap_is_64_and_sorts_radially_from_center() {
    // 1. Desktop overview pin cap aligns with atlas.rs (128 = 16x8 layers under GPU-AUD-03A) without collapsing to 12.
    let desktop_budget = TileBudget::desktop();
    assert_eq!(desktop_budget.gpu_layers, 1024);
    assert_eq!(desktop_budget.cpu_cache_bytes, 256 * 1024 * 1024);
    assert_eq!(desktop_budget.reserved_fallback_slots, 128);
    assert_eq!(desktop_budget.max_uploads_per_frame, 32);
    assert!(desktop_budget.reserved_fallback_slots >= OVERVIEW_PIN_CAP_DESKTOP);
    let desktop = WorldTileManager::new(desktop_budget, None);
    assert_eq!(desktop.overview_pin_cap(), 128, "desktop overview_pin_cap must be 128 (matching reserved_fallback_slots=128)");
    let conservative = WorldTileManager::new(TileBudget::conservative(), None);
    assert_eq!(conservative.overview_pin_cap(), OVERVIEW_PIN_CAP_CONSERVATIVE);

    // 2. Radial sorting around origin/active view center prioritizes symmetric center tiles
    //    over far-left (-tx) outer corners rather than systematically evicting +tx tiles.
    let mut world = WorldState::new(cid(), owner(0), "EW23-03-Radial".into()).unwrap();
    let span94 = tile_span(94) as f64;
    let unit0 = photocraft_scene::coordinates::local_unit(0).unwrap() as f64;
    let tile_px = span94 / unit0;
    let mut sid = 80_000u128;
    // Populate 6 tiles along x = -3..=2 on 4 layers (24 populated LayerTileKeys > conservative cap 12).
    // At origin (0, 0), inner tiles are tx = -1 and tx = 0 (dist = 0.5 tile), next ring is tx = -2 and tx = 1 (dist = 1.5 tile),
    // outer ring is tx = -3 and tx = 2 (dist = 2.5 tile).
    let mut spatial = BTreeSet::new();
    for tx in -3i128..=2 {
        let t = TileKey::new(94, tx, 0).unwrap();
        spatial.insert(t);
        let cx = (tx as f64 + 0.5) * tile_px;
        let cy = 0.5 * tile_px;
        for l in 0..4u8 {
            append_stroke(&mut world, 0, make_brush_stroke_on_layer(sid, 0, l, 0, vec![[cx - 20.0, cy], [cx + 20.0, cy]], [0.8, 0.2, 0.4, 1.0]));
            sid += 1;
        }
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None); // cap = 12 (3 tiles * 4 layers)
    mgr.set_scope(ScopeKey::new(1, "https://ew23-03.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);
    mgr.overview_tiles = spatial;
    mgr.overview_tiles_gen = 1;

    // Centered at origin (0, 0): MUST include inner symmetric pair tx=-1 and tx=0, and exclude far-left tx=-3!
    mgr.overview_center_world = (0, 0);
    let pinned_origin = mgr.overview_tiles_for_layers(0x0F);
    assert_eq!(pinned_origin.len(), 12);
    let pinned_tx_origin: BTreeSet<i128> = pinned_origin.iter().map(|k| k.tile.tx).collect();
    assert!(pinned_tx_origin.contains(&-1) && pinned_tx_origin.contains(&0), "origin radial sort must pin inner symmetric tiles (-1, 0): {pinned_tx_origin:?}");
    assert!(!pinned_tx_origin.contains(&-3), "far-left tx=-3 must NOT beat inner right-side tx=0: {pinned_tx_origin:?}");

    // Panned right to center of tile tx=1 (+1.5 * span94): MUST pin right-side tiles (tx=0, 1, 2) and drop far-left (-3, -2, -1)!
    mgr.overview_center_world = (tile_span(94) + tile_span(94) / 2, tile_span(94) / 2);
    let pinned_right = mgr.overview_tiles_for_layers(0x0F);
    let pinned_tx_right: BTreeSet<i128> = pinned_right.iter().map(|k| k.tile.tx).collect();
    assert_eq!(pinned_tx_right, BTreeSet::from([0, 1, 2]), "right-centered view must prioritize right-side +tx tiles radially: {pinned_tx_right:?}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ew24_03_prepare_live_layer_base_skips_disk_io_caps_fallback_lod_and_caches_provisional_base() {
    let tmp = tempfile::tempdir().unwrap();
    let mut world = WorldState::new(cid(), owner(0), "EW24-03".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(1, 0, 0, 0, vec![[-10.0, -10.0], [120.0, 120.0]], [0.9, 0.1, 0.1, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let cold_tile = TileKey::new(70, 0, 0).unwrap();
    let cold_l0 = LayerTileKey::new(cold_tile, 0);
    let lod97_tile = fallback_quads(cold_tile, MAX_TILE_LOD, 4)[0].0;
    let lod74_tile = fallback_quads(cold_tile, 74, 4)[0].0;

    // 1. Seed the disk cache with BOTH the exact cold tile AND a LOD 74 ancestor via a warm-up manager.
    {
        let mut seeder = WorldTileManager::new(TileBudget::conservative(), Some(tmp.path().to_path_buf()));
        seeder.set_scope(ScopeKey::new(1, "https://ew24-03.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));
        seeder.render_static_layer_tile_blocking(cold_l0, 0, &mut |_| Ok(None)).unwrap();
        seeder.render_static_layer_tile_blocking(LayerTileKey::new(lod74_tile, 0), 0, &mut |_| Ok(None)).unwrap();
        assert!(seeder.stats().disk_writes >= 2, "seeder must write .ktile files to disk");
    }

    // 2. Fresh manager with the populated disk cache dir and ONLY LOD 97 (delta = +27 > 4) in CPU cache.
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), Some(tmp.path().to_path_buf()));
    mgr.set_scope(ScopeKey::new(2, "https://ew24-03.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));
    mgr.render_static_layer_tile_blocking(LayerTileKey::new(lod97_tile, 0), 0, &mut |_| Ok(None)).unwrap();
    assert_eq!(mgr.stats().disk_hits, 0);

    let live1 = make_brush_stroke_on_layer(10, 0, 0, 3, vec![[2.0, 2.0], [6.0, 6.0]], [0.1, 0.2, 0.9, 1.0]);
    let prev1 = SharedStroke { stroke: live1.clone(), device: dev(0), provenance: None, visible: true, created_revision: 99, changed_revision: 99 };

    // UI-thread live brush on cold tile:
    // - MUST NOT read exact disk tile or scan disk fallbacks (disk_hits stays 0, cold_tile stays uncached in CPU)
    // - MUST NOT synthesize from LOD 97 (> +4 octaves) -> provisional missing-base recorded & far corner transparent
    let r1 = mgr.render_live_layer_tiles_nonblocking(0, &[(cold_tile, 0, false, None)], live1.id, 0, std::slice::from_ref(&prev1), &mut |_| Ok(None)).unwrap();
    assert_eq!(mgr.stats().disk_hits, 0, "UI-thread prepare_live_layer_base must perform ZERO synchronous disk reads");
    assert!(mgr.get_any_layer_tile(cold_l0).is_none(), "cold tile must not be loaded from disk on UI thread");
    assert!(r1[0].1.used_stale_base, "cold tile without <= +4 CPU ancestor must stay provisional");
    assert!(mgr.is_live_layer_tile_provisional(cold_l0), "LOD 97 (> +4 octaves) must not supply a fallback base");
    let far_off = (240 * TILE_PHYSICAL as usize + 240) * 4;
    if let Some(r1_rgba) = r1[0].1.rgba8.as_deref() {
        assert_eq!(&r1_rgba[far_off..far_off + 4], &[0, 0, 0, 0], "far corner must stay transparent when only LOD 97 exists");
    }
    let synth_after_f1 = mgr.live_fallback_synth_calls;
    assert_eq!(synth_after_f1, 1);

    // Consecutive mouse-move frame of the same stroke hits cached provisional base (0 extra synth calls).
    let _ = mgr.render_live_layer_tiles_nonblocking(0, &[(cold_tile, 0, false, None)], live1.id, 0, std::slice::from_ref(&prev1), &mut |_| Ok(None)).unwrap();
    assert_eq!(mgr.live_fallback_synth_calls, synth_after_f1, "consecutive frame of same stroke must reuse cached provisional base");

    // 3. Populate valid LOD 74 (+4 octaves) on CPU: cache invalidates for Layer 0, synthesizes ONCE,
    //    then reuses the cached provisional RGBA8 across subsequent mouse-move frames!
    let mut ancestor_buf = vec![0u8; TILE_RGBA_BYTES];
    for px in ancestor_buf.as_chunks_mut::<4>().0 {
        *px = [200, 40, 40, 255];
    }
    let cur_seq = mgr.layer_edit_seq(0);
    for (anc_tile, _, _) in fallback_quads(cold_tile, 74, 4) {
        mgr.insert_layer_tile(
            LayerTileKey::new(anc_tile, 0),
            CachedLayerTile { rgba8: Some(Arc::new(ancestor_buf.clone())), validated_seq: cur_seq, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
        );
    }

    let r2 = mgr.render_live_layer_tiles_nonblocking(0, &[(cold_tile, 0, false, None)], live1.id, 0, std::slice::from_ref(&prev1), &mut |_| Ok(None)).unwrap();
    assert!(r2[0].1.used_stale_base);
    let r2_rgba = r2[0].1.rgba8.as_deref().expect("+4 octave CPU ancestor must synthesize non-empty provisional base");
    assert_eq!(&r2_rgba[far_off..far_off + 4], &[200, 40, 40, 255], "+4 octave red CPU ancestor pixels must appear in synthesized provisional base");
    assert_eq!(mgr.live_fallback_synth_calls, synth_after_f1 + 1, "first frame after +4 ancestor arrives must synthesize once");
    assert_eq!(mgr.stats().disk_hits, 0);

    for _ in 0..4 {
        let _ =
            mgr.render_live_layer_tiles_nonblocking(0, &[(cold_tile, 0, false, None)], live1.id, 0, std::slice::from_ref(&prev1), &mut |_| Ok(None)).unwrap();
    }
    assert_eq!(mgr.live_fallback_synth_calls, synth_after_f1 + 1, "subsequent frames of same stroke must hit cached provisional base (0 re-synthesis)");

    // 4. Starting a new stroke clears the per-stroke provisional base cache cleanly.
    let live2 = make_brush_stroke_on_layer(11, 0, 0, 3, vec![[8.0, 8.0], [18.0, 18.0]], [0.1, 0.9, 0.2, 1.0]);
    let prev2 = SharedStroke { stroke: live2.clone(), device: dev(0), provenance: None, visible: true, created_revision: 100, changed_revision: 100 };
    let _ = mgr.render_live_layer_tiles_nonblocking(0, &[(cold_tile, 0, false, None)], live2.id, 0, std::slice::from_ref(&prev2), &mut |_| Ok(None)).unwrap();
    assert_eq!(mgr.live_fallback_synth_calls, synth_after_f1 + 2, "new stroke must reset provisional base cache");
}

#[test]
fn ew24_05_overview_cache_survives_subtile_zoom_moves() {
    let mut world = WorldState::new(cid(), owner(0), "EW24-05-OverviewCache".into()).unwrap();
    let span94 = tile_span(94);
    let unit0 = photocraft_scene::coordinates::local_unit(0).unwrap() as f64;
    let tile_px = span94 as f64 / unit0;
    let mut sid = 85_000u128;
    let mut spatial = BTreeSet::new();
    for tx in -3i128..=2 {
        let t = TileKey::new(94, tx, 0).unwrap();
        spatial.insert(t);
        let cx = (tx as f64 + 0.5) * tile_px;
        let cy = 0.5 * tile_px;
        for l in 0..4u8 {
            append_stroke(&mut world, 0, make_brush_stroke_on_layer(sid, 0, l, 0, vec![[cx - 20.0, cy], [cx + 20.0, cy]], [0.8, 0.2, 0.4, 1.0]));
            sid += 1;
        }
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    // 1. Desktop cap (96) >= 6 tiles * 4 layers (24): overview_center_cell is omitted -> ANY move hits cache in O(1)!
    let mut desktop_mgr = WorldTileManager::new(TileBudget::desktop(), None);
    desktop_mgr.set_scope(ScopeKey::new(1, "https://ew24-05d.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));
    desktop_mgr.overview_tiles = spatial.clone();
    desktop_mgr.overview_tiles_gen = 1;
    let first = desktop_mgr.overview_tiles_for_layers_cached(0x0F);
    assert_eq!(desktop_mgr.overview_layers_recomputes, 1);
    for shift in [100i128, span94 / 8, span94, span94 * 3] {
        desktop_mgr.overview_center_world = (shift, shift / 2);
        let next = desktop_mgr.overview_tiles_for_layers_cached(0x0F);
        assert_eq!(next, first);
    }
    assert_eq!(desktop_mgr.overview_layers_recomputes, 1, "uncapped overview set must never bust cache on center moves");

    // 2. Conservative cap (12) < 6 tiles * 4 layers (24): sub-tile zoom moves (< span/4) hit cache,
    //    while panning to a different coarse cell recomputes accurately!
    let mut cons_mgr = WorldTileManager::new(TileBudget::conservative(), None);
    cons_mgr.set_scope(ScopeKey::new(2, "https://ew24-05c.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);
    cons_mgr.overview_tiles = spatial;
    cons_mgr.overview_tiles_gen = 1;
    cons_mgr.overview_center_world = (span94 / 16, span94 / 16);
    let c0 = cons_mgr.overview_tiles_for_layers_cached(0x0F);
    assert_eq!(cons_mgr.overview_layers_recomputes, 1);
    for delta in [1i128, span94 / 32, span94 / 16, span94 / 8] {
        cons_mgr.overview_center_world = (span94 / 16 + delta, span94 / 16 + delta / 2);
        let c = cons_mgr.overview_tiles_for_layers_cached(0x0F);
        assert_eq!(c, c0);
    }
    assert_eq!(cons_mgr.overview_layers_recomputes, 1, "sub-tile scroll-zoom jitter must hit quantized overview cache");

    // Pan across to right-side cell -> recomputes and matches exact radial selection.
    cons_mgr.overview_center_world = (span94 + span94 / 2, span94 / 2);
    let c_right = cons_mgr.overview_tiles_for_layers_cached(0x0F);
    assert_eq!(cons_mgr.overview_layers_recomputes, 2);
    assert_eq!(c_right, cons_mgr.overview_tiles_for_layers(0x0F));
    let tx_right: BTreeSet<i128> = c_right.iter().map(|k| k.tile.tx).collect();
    assert_eq!(tx_right, BTreeSet::from([0, 1, 2]));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ew24_05_pool_exhausted_fastpath_and_indexed_enqueue_batch() {
    let mut world = WorldState::new(cid(), owner(0), "EW24-05-Pool".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [80.0, 80.0]], [0.9, 0.1, 0.1, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    // 1. Lock-free exhausted fast path: starts false, flips true after retries exhaust, clears on layer dirty sync.
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ew24-05p.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));
    let fail_key = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
    assert!(!mgr.is_layer_tile_exhausted(fail_key));
    mgr.pool.inject_test_compose_failures(fail_key, usize::from(pool::MAX_STATIC_COMPOSE_RETRIES) + 1);
    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 256, height: 256 };
    let empty = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 94,
        active_layer: 0,
        visible_layer_mask: 0x01,
        visible_tiles: &[fail_key.tile],
        gpu_satisfied: &empty,
        missing_no_fallback: &[],
        stale_same_lod: &empty,
        allow_prefetch: false,
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !mgr.is_layer_tile_exhausted(fail_key) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(mgr.is_layer_tile_exhausted(fail_key), "exhausted failure must flip lock-free fast path true");
    mgr.update_scene(Arc::clone(&idx), &SceneDirtyDelta::from_rect(0, fail_key.tile.logical_rect()));
    assert!(!mgr.is_layer_tile_exhausted(fail_key), "invalidating layer must clear exhausted fast path");

    // 2. Indexed enqueue_batch: exact coalescing, priority upgrade, and dynamic replacement in O(log N).
    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), view_gen, media, None, 0, compose_errors);
    let k0 = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
    let k1 = LayerTileKey::new(TileKey::new(94, 1, 0).unwrap(), 0);
    let mut dl = DirtyLog::default();
    let seq1 = dl.push_rect(k0.tile.logical_rect());
    // Push seq2 on a disjoint tile so BOTH seq1 and seq2 remain valid on k0, exercising in-batch coalescing!
    let seq2 = dl.push_rect(TileKey::new(94, 99, 99).unwrap().logical_rect());
    pool.sync_layer_dirty_log(0, &dl, None);
    pool.set_active_tiles(BTreeSet::from([k0, k1]), &BTreeSet::new());

    let mk_static = |key: LayerTileKey, seq: u64, prio: pool::JobPriority| pool::TileJob {
        priority: prio,
        key,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    };
    let added = pool.enqueue_batch(vec![
        mk_static(k0, seq1, pool::JobPriority::Prefetch(5)),
        mk_static(k1, seq2, pool::JobPriority::VisibleOtherLayer(2)),
        mk_static(k0, seq2, pool::JobPriority::VisibleActiveLayer(1)), // supersedes seq1 on k0!
        mk_static(k1, seq2, pool::JobPriority::ColdCoarse(0)),         // upgrades k1 priority in-place!
    ]);
    assert_eq!(added, 3, "seq1(k0), seq2(k1), seq2(k0) added; duplicate seq2(k1) upgraded in-place");
    let pending_static = pool.pending_tiles_for_static();
    assert_eq!(pending_static.len(), 2, "older seq1 on k0 must be coalesced out");
    assert!(pending_static.contains(&(k0, seq2)));
    assert!(pending_static.contains(&(k1, seq2)));

    // 3. O(1) monotonic lru_tick preserves exact LRU ordering inside the same eviction tier.
    let mut lru_budget = TileBudget::conservative();
    lru_budget.cpu_cache_bytes = 2 * TILE_RGBA_BYTES;
    let mut lru_mgr = WorldTileManager::new(lru_budget, None);
    lru_mgr.set_scope(ScopeKey::new(3, "https://ew24-05lru.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);
    let ka = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
    let kb = LayerTileKey::new(TileKey::new(94, 1, 0).unwrap(), 0);
    let kc = LayerTileKey::new(TileKey::new(94, 2, 0).unwrap(), 0);
    let seq = lru_mgr.layer_edit_seq(0);
    let tile_entry =
        |v: u8| CachedLayerTile { rgba8: Some(Arc::new(vec![v; TILE_RGBA_BYTES])), validated_seq: seq, pending_assets: 0, rendered_objects: 1, lru_tick: 0 };
    lru_mgr.insert_layer_tile(ka, tile_entry(1));
    lru_mgr.insert_layer_tile(kb, tile_entry(2));
    // Touch `ka` so `kb` becomes the strictly oldest tile in tier 1!
    assert!(lru_mgr.get_valid_layer_tile(ka).is_some());
    lru_mgr.insert_layer_tile(kc, tile_entry(3));
    assert!(lru_mgr.get_any_layer_tile(ka).is_some(), "recently touched ka must survive LRU eviction");
    assert!(lru_mgr.get_any_layer_tile(kb).is_none(), "least recently used kb must evict first");
    assert!(lru_mgr.get_any_layer_tile(kc).is_some());
}

#[test]
fn ls01_find_fallback_candidate_prefers_valid_full_finer_children_over_coarse_overview_pin() {
    let mut world = WorldState::new(cid(), owner(0), "LS01-FallbackOrder".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(95_001, 0, 0, 0, vec![[-10.0, -10.0], [120.0, 120.0]], [0.1, 0.8, 0.2, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let target = TileKey::new(90, 0, 0).unwrap();
    let target_l0 = LayerTileKey::new(target, 0);
    let overview_pin = fallback_quads(target, 94, 4)[0].0;
    let fill_rgba = |px: [u8; 4]| {
        let mut buf = vec![0u8; TILE_RGBA_BYTES];
        for p in buf.as_chunks_mut::<4>().0 {
            *p = px;
        }
        Arc::new(buf)
    };
    let red_overview = fill_rgba([220, 20, 20, 255]);
    let green_child1 = fill_rgba([20, 210, 40, 255]);
    let blue_child2 = fill_rgba([30, 80, 230, 255]);

    // 1. Seed ONLY the valid lod+4 OverviewPin -> coarse fallback synthesizes AND marks
    //    `provisional_live_tiles` so GPU's resident-slot guard protects a sharp GPU CompleteMip.
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://ls01.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));
    let seq = mgr.layer_edit_seq(0);
    mgr.insert_layer_tile(
        LayerTileKey::new(overview_pin, 0),
        CachedLayerTile { rgba8: Some(Arc::clone(&red_overview)), validated_seq: seq, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
    );
    let cand_coarse = mgr.find_fallback_candidate(target_l0).expect("must find lod+4 OverviewPin");
    assert_eq!(cand_coarse.lod, 94);
    let live1 = make_brush_stroke_on_layer(95_002, 0, 0, 0, vec![[4.0, 4.0], [10.0, 10.0]], [0.9, 0.9, 0.1, 1.0]);
    let prev1 = SharedStroke { stroke: live1.clone(), device: dev(0), provenance: None, visible: true, created_revision: 10, changed_revision: 10 };
    let _ = mgr.render_live_layer_tiles_nonblocking(0, &[(target, 0, false, None)], live1.id, 0, std::slice::from_ref(&prev1), &mut |_| Ok(None)).unwrap();
    assert!(mgr.is_live_layer_tile_provisional(target_l0), "LS-01: coarse lod+4 synthesized fallback must activate provisional_live_tiles guard");

    // 2. Add valid full `lod - 2` children alongside the valid `lod + 4` OverviewPin:
    //    `find_fallback_candidate` MUST prefer sharp `lod - 2` children over `lod + 4`!
    for (child, _, _) in fallback_quads(target, 88, 64) {
        mgr.insert_layer_tile(
            LayerTileKey::new(child, 0),
            CachedLayerTile { rgba8: Some(Arc::clone(&blue_child2)), validated_seq: seq, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
        );
    }
    let cand_l2 = mgr.find_fallback_candidate(target_l0).expect("must find lod-2 children");
    assert_eq!(cand_l2.lod, 88, "LS-01: valid full lod-2 children must beat valid lod+4 OverviewPin");
    let synth_l2 = mgr.synthesize_layer_fallback_rgba8(target_l0).expect("synthesized lod-2");
    let far_off = (200 * TILE_PHYSICAL as usize + 200) * 4;
    assert_eq!(&synth_l2[far_off..far_off + 4], &[30, 80, 230, 255], "lod-2 blue pixels must be chosen over lod+4 red");
    let _ = mgr.render_live_layer_tiles_nonblocking(0, &[(target, 0, false, None)], live1.id, 0, std::slice::from_ref(&prev1), &mut |_| Ok(None)).unwrap();
    assert!(!mgr.is_live_layer_tile_provisional(target_l0), "LS-01: sharp full lod-2 synthesized base must clear provisional_live_tiles");

    // 3. Add valid full `lod - 1` children: `lod - 1` MUST beat both `lod - 2` and `lod + 4`!
    for (child, _, _) in fallback_quads(target, 89, 16) {
        mgr.insert_layer_tile(
            LayerTileKey::new(child, 0),
            CachedLayerTile { rgba8: Some(Arc::clone(&green_child1)), validated_seq: seq, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
        );
    }
    let cand_l1 = mgr.find_fallback_candidate(target_l0).expect("must find lod-1 children");
    assert_eq!(cand_l1.lod, 89, "LS-01: valid full lod-1 children must beat lod-2 and lod+4 OverviewPin");
    let synth_l1 = mgr.synthesize_layer_fallback_rgba8(target_l0).expect("synthesized lod-1");
    assert_eq!(&synth_l1[far_off..far_off + 4], &[20, 210, 40, 255], "lod-1 green pixels must be chosen");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ls02_overview_pin_jobs_wait_until_visible_tiles_complete() {
    let mut world = WorldState::new(cid(), owner(0), "LS02-OverviewGate".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(95_101, 0, 0, 0, vec![[10.0, 10.0], [180.0, 180.0]], [0.2, 0.4, 0.9, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), Arc::clone(&view_gen), media, None, 0, compose_errors);
    mgr.scope_gen = scope_gen;
    mgr.view_gen = view_gen;
    mgr.scope = Some(ScopeKey::new(1, "https://ls02-gate.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
    mgr.scene = Some(Arc::clone(&idx));

    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 256, height: 256 };
    let vis_tile = TileKey::new(90, 0, 0).unwrap();
    let vis_key = LayerTileKey::new(vis_tile, 0);
    let empty_set = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 90,
        active_layer: 0,
        visible_layer_mask: 0x01,
        visible_tiles: &[vis_tile],
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: true,
    });
    let queued_missing: BTreeSet<LayerTileKey> = mgr.pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
    assert!(queued_missing.contains(&vis_key), "missing visible tile must be enqueued");
    assert!(
        queued_missing.iter().all(|k| k.tile.lod == 90),
        "LS-02: OverviewPin (lod > target_lod) must NOT enqueue while missing_visible_count > 0; queued={queued_missing:?}"
    );

    // Once the visible tile is cached/valid (`missing_visible_count == 0`), OverviewPin jobs enqueue!
    let seq = mgr.layer_edit_seq(0);
    mgr.insert_layer_tile(
        vis_key,
        CachedLayerTile { rgba8: Some(Arc::new(vec![10u8; TILE_RGBA_BYTES])), validated_seq: seq, pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
    );
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 90,
        active_layer: 0,
        visible_layer_mask: 0x01,
        visible_tiles: &[vis_tile],
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: true,
    });
    let queued_idle: BTreeSet<LayerTileKey> = mgr.pool.pending_tiles_for_static().into_iter().map(|(k, _)| k).collect();
    assert!(queued_idle.iter().any(|k| k.tile.lod > 90), "once missing_visible_count == 0, OverviewPin jobs must enqueue; queued={queued_idle:?}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn gpu05_desktop_staging_ring_and_combined_pool_set_active_and_enqueue_batch() {
    // 1. Desktop & conservative staging rings must hold a full max_uploads_per_frame burst without splitting.
    const ALIGNED_ROW_BYTES: usize = ((TILE_PHYSICAL as usize) * 4).next_multiple_of(256);
    const STAGING_TILE_BYTES: usize = ALIGNED_ROW_BYTES * (TILE_PHYSICAL as usize);
    let desktop = TileBudget::desktop();
    let conservative = TileBudget::conservative();
    assert!(
        (desktop.staging_ring_bytes as usize) / STAGING_TILE_BYTES >= desktop.max_uploads_per_frame,
        "GPU-05: desktop staging ring ({} slots) must cover max_uploads_per_frame ({})",
        (desktop.staging_ring_bytes as usize) / STAGING_TILE_BYTES,
        desktop.max_uploads_per_frame
    );
    assert!(
        (conservative.staging_ring_bytes as usize) / STAGING_TILE_BYTES >= conservative.max_uploads_per_frame,
        "conservative staging ring must cover max_uploads_per_frame"
    );

    // 2. Combined `set_active_and_enqueue_batch` preserves active-set cancellation (queued + inflight)
    //    and job deduplication/priority-upgrade semantics under one SharedState lock.
    let mut world = WorldState::new(cid(), owner(0), "GPU05-Pool".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(95_201, 0, 0, vec![[10.0, 10.0], [80.0, 80.0]], [0.9, 0.1, 0.1, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), view_gen, media, None, 0, compose_errors);

    let k_keep = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
    let k_drop = LayerTileKey::new(TileKey::new(94, 1, 0).unwrap(), 0);
    let k_sat = LayerTileKey::new(TileKey::new(94, 2, 0).unwrap(), 0);
    let k_new = LayerTileKey::new(TileKey::new(94, 3, 0).unwrap(), 0);

    let mut dl = DirtyLog::default();
    let seq1 = dl.push_rect(k_keep.tile.logical_rect());
    pool.sync_layer_dirty_log(0, &dl, None);

    let mk_job = |key: LayerTileKey, prio: pool::JobPriority| pool::TileJob {
        priority: prio,
        key,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq1,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    };
    let inflight_drop_cancel = Arc::new(AtomicBool::new(false));
    let inflight_sat_cancel = Arc::new(AtomicBool::new(false));
    let inflight_keep_cancel = Arc::new(AtomicBool::new(false));
    pool.insert_inflight_cancel_for_test(k_drop, seq1, false, Arc::clone(&inflight_drop_cancel));
    pool.insert_inflight_cancel_for_test(k_sat, seq1, false, Arc::clone(&inflight_sat_cancel));
    pool.insert_inflight_cancel_for_test(k_keep, seq1, false, Arc::clone(&inflight_keep_cancel));

    // Seed initial active set with k_keep and k_drop queued.
    pool.set_active_and_enqueue_batch(
        BTreeSet::from([k_keep, k_drop, k_sat]),
        &BTreeSet::new(),
        vec![mk_job(k_keep, pool::JobPriority::Prefetch(4)), mk_job(k_drop, pool::JobPriority::VisibleActiveLayer(1))],
    );
    assert_eq!(pool.pending_tiles_for_static().len(), 2);

    // Combined call drops k_drop (inactive), cancels k_sat (gpu_satisfied), keeps k_keep (upgrading
    // priority in-place), and adds k_new (deduplicating duplicate k_new entries).
    let added = pool.set_active_and_enqueue_batch(
        BTreeSet::from([k_keep, k_new]),
        &BTreeSet::from([k_sat]),
        vec![
            mk_job(k_keep, pool::JobPriority::VisibleActiveLayer(0)),
            mk_job(k_new, pool::JobPriority::VisibleOtherLayer(1)),
            mk_job(k_new, pool::JobPriority::VisibleActiveLayer(0)),
        ],
    );
    assert_eq!(added, 1, "only k_new is newly added; k_keep and second k_new upgrade in-place");
    assert!(inflight_drop_cancel.load(Ordering::Relaxed), "inactive inflight job must be cancelled");
    assert!(inflight_sat_cancel.load(Ordering::Relaxed), "gpu_satisfied inflight job must be cancelled");
    assert!(!inflight_keep_cancel.load(Ordering::Relaxed), "active non-satisfied inflight job must remain uncancelled");
    let pending: BTreeSet<(LayerTileKey, u64)> = pool.pending_tiles_for_static().into_iter().collect();
    assert_eq!(pending, BTreeSet::from([(k_keep, seq1), (k_new, seq1)]));
}

#[test]
fn trl_chk_manager_scope_purge_clears_checkpoints_and_dab_cache() {
    use super::super::compose::{BakedLayerCheckpoint, CHECKPOINT_RGBA16_BYTES, CHECKPOINT_RGBA16_LEN, SlotKind};

    let mut world = WorldState::new(cid(), owner(0), "ScopePurgeChk".into()).unwrap();
    for i in 1..=65u128 {
        let x = 20.0 + ((i % 12) as f64) * 14.0;
        let y = 20.0 + ((i / 12) as f64) * 14.0;
        append_stroke(&mut world, 0, make_brush_stroke(i, 0, 0, vec![[x, y], [x + 30.0, y + 18.0]], [0.85, 0.25, 0.2, 0.8]));
    }
    // Add one heavy (>48 pt) stroke so global StrokeDabCache populates during render.
    let mut heavy_pts = Vec::with_capacity(64);
    for p in 0..64usize {
        heavy_pts.push([15.0 + (p as f64) * 2.5, 40.0 + ((p % 7) as f64) * 5.0]);
    }
    append_stroke(&mut world, 0, make_brush_stroke(999, 0, 0, heavy_pts, [0.1, 0.4, 0.9, 1.0]));

    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    let canvas_a = cid();
    let canvas_b = CanvasId::new(&hex(2)).unwrap();
    let scope_live_a = ScopeKey::new(1, "https://chk-scope.invalid", owner(0).as_str(), dev(0).as_str(), canvas_a, None);
    mgr.set_scope(scope_live_a, Arc::clone(&idx));

    let tile = TileKey::new(94, 0, 0).unwrap();
    let lkey = LayerTileKey::new(tile, 0);
    let rendered = mgr.render_static_layer_tile_blocking(lkey, 0, &mut |_| Ok(None)).unwrap();
    assert!(rendered.rgba8.is_some());

    let st_live = mgr.checkpoint_stats();
    assert!(st_live.resident_rungs >= 1, "66-stroke tile must populate milestone rung: {st_live:?}");
    assert_eq!(st_live.used_bytes, st_live.resident_rungs * CHECKPOINT_RGBA16_BYTES);
    assert!(crate::world_brush::stroke_dab_cache_stats().entries >= 1, "heavy stroke must populate global dab cache");

    // Stale scope_gen lookup/insert must be strictly rejected (`HIC-07`).
    let stale_sg = mgr.scope_gen().wrapping_add(999);
    {
        let mut store = mgr.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(store.lookup(stale_sg, lkey, SlotKind::Milestone(50)).is_none());
        let dummy = BakedLayerCheckpoint { cutoff_rev: 50, prefix_len: 50, prefix_fingerprint: [7u8; 32], rgba16: Arc::new(vec![0u16; CHECKPOINT_RGBA16_LEN]) };
        assert!(!store.insert(stale_sg, lkey, SlotKind::Milestone(50), dummy));
    }

    // Switching Live -> Review purges checkpoints + dab cache cleanly.
    let scope_review_a = ScopeKey::new(1, "https://chk-scope.invalid", owner(0).as_str(), dev(0).as_str(), canvas_a, Some(world.revision));
    mgr.set_scope(scope_review_a, Arc::clone(&idx));
    let st_after_review_switch = mgr.checkpoint_stats();
    assert_eq!(st_after_review_switch.used_bytes, 0);
    assert_eq!(st_after_review_switch.resident_rungs, 0);
    assert_eq!(st_after_review_switch.resident_review_heads, 0);
    assert_eq!(crate::world_brush::stroke_dab_cache_stats().entries, 0, "scope switch must clear global dab cache");

    // Populate a review_head, then switch Canvas A -> Canvas B -> verify 0 retained checkpoints.
    mgr.render_static_layer_tile_blocking(lkey, 0, &mut |_| Ok(None)).unwrap();
    let st_in_review = mgr.checkpoint_stats();
    assert!(st_in_review.resident_review_heads >= 1);
    assert!(st_in_review.used_bytes > 0);

    let world_b = WorldState::new(canvas_b, owner(0), "CanvasB".into()).unwrap();
    let idx_b = Arc::new(WorldSceneIndex::new(&world_b).unwrap());
    let scope_b = ScopeKey::new(1, "https://chk-scope.invalid", owner(0).as_str(), dev(0).as_str(), canvas_b, None);
    mgr.set_scope(scope_b, idx_b);
    let st_after_canvas_b = mgr.checkpoint_stats();
    assert_eq!(st_after_canvas_b.used_bytes, 0);
    assert_eq!(st_after_canvas_b.resident_rungs, 0);
    assert_eq!(st_after_canvas_b.resident_review_heads, 0);

    // Explicit `purge_scope()` also resets cleanly.
    mgr.purge_scope();
    let st_purged = mgr.checkpoint_stats();
    assert_eq!(st_purged.used_bytes, 0);
    assert_eq!(st_purged.resident_rungs, 0);
    assert_eq!(st_purged.resident_review_heads, 0);
}

#[test]
fn trl_chk_checkpoint_store_enforces_strict_lru_budget_cap() {
    use super::super::compose::{BakedLayerCheckpoint, CHECKPOINT_RGBA16_BYTES, CHECKPOINT_RGBA16_LEN, SlotKind};

    let cap = 2 * CHECKPOINT_RGBA16_BYTES;
    let mut store = BakedCheckpointStore::new(cap, 42);
    let mk_ckpt = |rev: u64, tag: u8| BakedLayerCheckpoint {
        cutoff_rev: rev,
        prefix_len: 50,
        prefix_fingerprint: [tag; 32],
        rgba16: Arc::new(vec![u16::from(tag); CHECKPOINT_RGBA16_LEN]),
    };
    let k1 = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
    let k2 = LayerTileKey::new(TileKey::new(94, 1, 0).unwrap(), 0);
    let k3 = LayerTileKey::new(TileKey::new(94, 2, 0).unwrap(), 0);
    let k4 = LayerTileKey::new(TileKey::new(94, 3, 0).unwrap(), 0);

    assert!(store.insert(42, k1, SlotKind::Milestone(50), mk_ckpt(50, 1)));
    assert!(store.insert(42, k2, SlotKind::Milestone(50), mk_ckpt(50, 2)));
    assert_eq!(store.stats().used_bytes, cap);
    assert_eq!(store.stats().evictions, 0);

    // Touch k1 so k2 becomes the LRU victim.
    assert!(store.lookup(42, k1, SlotKind::Milestone(50)).is_some());
    assert!(store.insert(42, k3, SlotKind::ReviewHead, mk_ckpt(60, 3)));
    let st1 = store.stats();
    assert_eq!(st1.used_bytes, cap, "budget cap must never be exceeded");
    assert_eq!(st1.evictions, 1);
    assert!(store.stack(42, k2).is_none(), "LRU k2 must be evicted");
    assert!(store.stack(42, k1).is_some(), "MRU k1 must survive");
    assert!(store.stack(42, k3).is_some(), "newly inserted k3 must be resident");

    // Insert k4 -> evicts k1 (now oldest), keeping k3 and k4 within exact 2-slot cap.
    assert!(store.insert(42, k4, SlotKind::Milestone(50), mk_ckpt(50, 4)));
    let st2 = store.stats();
    assert!(st2.used_bytes <= cap);
    assert_eq!(st2.evictions, 2);
    assert!(store.stack(42, k1).is_none());
    assert!(store.stack(42, k3).is_some());
    assert!(store.stack(42, k4).is_some());

    // Zero-budget store rejects inserts without panicking.
    let mut zero_store = BakedCheckpointStore::new(0, 7);
    assert!(!zero_store.insert(7, k1, SlotKind::Milestone(50), mk_ckpt(50, 1)));
    assert_eq!(zero_store.stats().used_bytes, 0);

    // Also verify end-to-end WorldTileManager obeys custom `TileBudget::checkpoint_cache_bytes`.
    let mut world = WorldState::new(cid(), owner(0), "LruManager".into()).unwrap();
    for t in 0..4i128 {
        let bx = (t as f64) * 256.0 + 32.0;
        for i in 0..55u128 {
            let sid = (t as u128) * 100 + i + 1;
            append_stroke(
                &mut world,
                0,
                make_brush_stroke(sid, 0, 0, vec![[bx + (i % 8) as f64 * 8.0, 32.0 + (i / 8) as f64 * 8.0], [bx + 120.0, 96.0]], [0.3, 0.6, 0.9, 0.9]),
            );
        }
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let capped_budget = TileBudget { checkpoint_cache_bytes: 2 * CHECKPOINT_RGBA16_BYTES, ..TileBudget::conservative() };
    let mut mgr = WorldTileManager::new(capped_budget, None);
    mgr.set_scope(ScopeKey::new(1, "https://lru-cap.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);
    for t in 0..4i128 {
        let k = LayerTileKey::new(TileKey::new(94, t, 0).unwrap(), 0);
        mgr.render_static_layer_tile_blocking(k, 0, &mut |_| Ok(None)).unwrap();
        assert!(
            mgr.checkpoint_stats().used_bytes <= 2 * CHECKPOINT_RGBA16_BYTES,
            "checkpoint memory {} exceeded cap {} after tile {t}",
            mgr.checkpoint_stats().used_bytes,
            2 * CHECKPOINT_RGBA16_BYTES
        );
    }
    assert!(mgr.checkpoint_stats().evictions >= 2, "4 heavy tiles under 2-slot cap must evict >= 2 checkpoints");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn rev01_manager_review_mode_bypasses_disk_writes_and_hits_review_head() {
    let tmp = tempfile::tempdir().unwrap();
    let mut canonical = WorldState::new(cid(), owner(0), "ReviewDiskBypass".into()).unwrap();
    for i in 1..=120u128 {
        let x = 24.0 + ((i % 10) as f64) * 16.0;
        let y = 24.0 + ((i / 10) as f64) * 12.0;
        append_stroke(&mut canonical, 0, make_brush_stroke(i, 0, 0, vec![[x, y], [x + 28.0, y + 14.0]], [0.15 + ((i % 5) as f32) * 0.15, 0.35, 0.85, 0.8]));
    }

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), Some(tmp.path().to_path_buf()));
    let mut rev_idx = WorldSceneIndex::new(&canonical.replay_to(0).unwrap()).unwrap();
    let review_scope = ScopeKey::new(1, "https://review-disk.invalid", owner(0).as_str(), dev(0).as_str(), cid(), Some(canonical.revision));
    mgr.set_scope(review_scope, Arc::new(rev_idx.clone()));

    let tile = TileKey::new(94, 0, 0).unwrap();
    let lkey = LayerTileKey::new(tile, 0);

    // 1. Blocking Review stepping `rev 1 -> 80`: hits review_head, promotes milestone 50, writes 0 .ktile files!
    for rev in 1..=80u64 {
        let delta = rev_idx.step_review_to(&canonical, rev).unwrap();
        mgr.update_scene(Arc::new(rev_idx.clone()), &delta);
        let tile_res = mgr.render_static_layer_tile_blocking(lkey, 0, &mut |_| Ok(None)).unwrap();
        assert!(tile_res.rgba8.is_some());
    }
    let st_block = mgr.checkpoint_stats();
    assert_eq!(st_block.review_head_hits, 79, "revs 2..=80 must all hit review_head");
    assert!(st_block.resident_review_heads >= 1);
    assert!(st_block.resident_rungs >= 1, "passing 50 items during Review must promote milestone rung");
    assert_eq!(st_block.review_disk_writes_skipped, 80);
    assert_eq!(mgr.stats().disk_writes, 0);

    // 2. Async WorkerPool Review stepping `rev 81 -> 120`: still hits review_head and writes 0 .ktile files!
    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 256, height: 256 };
    let empty_set = BTreeSet::new();
    for rev in [90u64, 105, 120] {
        let delta = rev_idx.step_review_to(&canonical, rev).unwrap();
        mgr.update_scene(Arc::new(rev_idx.clone()), &delta);
        mgr.schedule_view_layers(&ScheduleViewRequest {
            view: &view,
            target_lod: 94,
            active_layer: 0,
            visible_layer_mask: 0x01,
            visible_tiles: &[tile],
            gpu_satisfied: &empty_set,
            missing_no_fallback: &[lkey],
            stale_same_lod: &empty_set,
            allow_prefetch: false,
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let _ = mgr.poll_completed();
            if mgr.has_valid_layer_tile(lkey) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(mgr.has_valid_layer_tile(lkey), "async review tile at rev {rev} must settle");
    }

    let st_async = mgr.checkpoint_stats();
    assert!(st_async.review_head_hits >= 82, "async worker pool Review steps must hit review_head: {st_async:?}");
    assert!(st_async.review_disk_writes_skipped >= 83, "async worker pool Review steps must record skipped disk writes: {st_async:?}");
    let ktile_files: Vec<_> =
        std::fs::read_dir(tmp.path()).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().and_then(|e| e.to_str()) == Some("ktile")).collect();
    assert!(ktile_files.is_empty(), "Review mode must write ZERO .ktile files to disk (found {ktile_files:?})");

    // 3. Switch back to Live scope on the SAME disk dir -> .ktile file IS written in Live mode!
    let live_scope = ScopeKey::new(1, "https://review-disk.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None);
    let live_idx = Arc::new(WorldSceneIndex::new(&canonical).unwrap());
    mgr.set_scope(live_scope, live_idx);
    mgr.render_static_layer_tile_blocking(lkey, 0, &mut |_| Ok(None)).unwrap();
    assert_eq!(mgr.stats().disk_writes, 1, "Live mode must continue writing KLTIL01 disk cache");
    let live_ktiles: Vec<_> =
        std::fs::read_dir(tmp.path()).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().and_then(|e| e.to_str()) == Some("ktile")).collect();
    assert_eq!(live_ktiles.len(), 1);
}

#[test]
fn cow_event_log_forked_handoff_validation_uses_iter_events_after() {
    let mut world = WorldState::new(cid(), owner(0), "ForkedCowEvents".into()).unwrap();
    let s0 = make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [40.0, 40.0]], [0.9, 0.1, 0.1, 1.0]);
    append_stroke(&mut world, 0, s0);

    let mut idx = WorldSceneIndex::new(&world).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://fork-cow.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::new(idx.clone()));

    let key = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
    let buf = Arc::new(vec![128u8; TILE_RGBA_BYTES]);

    // Chain 3 owned local strokes while cloning `world` between EVERY append so `CowEventLog`
    // seals separate single-event chunks (forcing cross-chunk iteration in `has_unowned_layer_tile_changes_after`).
    let mut forks = Vec::new();
    for i in 2..=4u128 {
        let s = make_brush_stroke(i, 0, 0, vec![[20.0 + (i as f64) * 5.0, 20.0], [60.0, 60.0]], [0.2, 0.7, 0.3, 1.0]);
        let sid = s.id;
        let seq = mgr.layer_edit_seq(0);
        mgr.record_live_layer_handoff(key, sid, seq, Arc::clone(&buf));
        forks.push(world.clone());
        let op = append_stroke(&mut world, 0, s);
        let delta = idx.apply_accepted(&op).unwrap();
        mgr.update_scene(Arc::new(idx.clone()), &delta);
    }
    // Verify `events_after(1, 3)` would have short-read at chunk boundary while `iter_events_after` sees all 3!
    assert_eq!(world.events_after(1, 3).unwrap().len(), 1, "forked CowEventLog must seal single-event chunks");
    assert_eq!(world.iter_events_after(1, 3).unwrap().len(), 3, "iter_events_after must cross sealed chunks");
    assert!(mgr.get_exact_live_layer_handoff(key).is_some(), "live handoff chain must remain valid across forked multi-chunk CowEventLog");

    // Append an unowned peer stroke across another fork boundary -> handoff must invalidate!
    forks.push(world.clone());
    let peer = make_brush_stroke(99, 1, 0, vec![[25.0, 25.0], [55.0, 55.0]], [0.1, 0.1, 0.9, 1.0]);
    let peer_op = append_stroke(&mut world, 1, peer);
    let peer_delta = idx.apply_accepted(&peer_op).unwrap();
    mgr.update_scene(Arc::new(idx), &peer_delta);
    assert!(mgr.get_exact_live_layer_handoff(key).is_none(), "unowned peer stroke across fork boundary must invalidate handoff");
    drop(forks);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn gpu_aud_02a_review_reads_ktile_disk_cache_while_skipping_review_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut canonical = WorldState::new(cid(), owner(0), "ReviewDiskRead".into()).unwrap();
    append_stroke(&mut canonical, 0, make_brush_stroke_on_layer(1, 0, 0, 0, vec![[20.0, 20.0], [100.0, 100.0]], [0.8, 0.2, 0.2, 1.0]));
    append_stroke(&mut canonical, 0, make_brush_stroke_on_layer(2, 0, 1, 0, vec![[30.0, 30.0], [110.0, 90.0]], [0.2, 0.8, 0.2, 1.0]));

    let tile = TileKey::new(94, 0, 0).unwrap();
    let k0 = LayerTileKey::new(tile, 0);
    let k1 = LayerTileKey::new(tile, 1);

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), Some(tmp.path().to_path_buf()));
    let live_scope = ScopeKey::new(1, "https://gpu-aud-02a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None);
    let live_idx = Arc::new(WorldSceneIndex::new(&canonical).unwrap());
    mgr.set_scope(live_scope, Arc::clone(&live_idx));

    // Populate .ktile disk cache in Live mode for both k0 and k1.
    assert!(mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap().rgba8.is_some());
    assert!(mgr.render_static_layer_tile_blocking(k1, 0, &mut |_| Ok(None)).unwrap().rgba8.is_some());
    assert_eq!(mgr.stats().disk_writes, 2);

    // Enter Review scope at live head: blocking load on k0 MUST hit .ktile disk cache without baking!
    let review_scope = ScopeKey::new(1, "https://gpu-aud-02a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), Some(canonical.revision));
    mgr.set_scope(review_scope, Arc::clone(&live_idx));
    let baked_before = mgr.stats().static_tiles_baked_total;
    let hits_before = mgr.stats().disk_hits;
    assert!(mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap().rgba8.is_some());
    assert_eq!(mgr.stats().disk_hits, hits_before + 1, "blocking Review load must read content-addressed .ktile cache");
    assert_eq!(mgr.stats().static_tiles_baked_total, baked_before, "blocking Review disk hit must not rebake from scratch");

    // Async WorkerPool Review load on k1 MUST ALSO hit .ktile disk cache without baking!
    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 256, height: 256 };
    let empty_set = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 94,
        active_layer: 1,
        visible_layer_mask: 0x02,
        visible_tiles: &[tile],
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let _ = mgr.poll_completed();
        if mgr.has_valid_layer_tile(k1) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(mgr.has_valid_layer_tile(k1));
    assert_eq!(mgr.stats().disk_hits, hits_before + 2, "async WorkerPool Review load must hit .ktile disk cache");
    assert_eq!(mgr.stats().static_tiles_baked_total, baked_before, "async Review disk hit must not rebake from scratch");

    // Review miss (different historical content not on disk) MUST still skip disk writes (REV-01)!
    let mut rev1 = canonical.clone();
    append_stroke(&mut rev1, 0, make_brush_stroke_on_layer(3, 0, 0, 0, vec![[50.0, 50.0], [150.0, 50.0]], [0.1, 0.1, 0.9, 1.0]));
    let miss_scope = ScopeKey::new(1, "https://gpu-aud-02a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), Some(rev1.revision));
    mgr.set_scope(miss_scope, Arc::new(WorldSceneIndex::new(&rev1).unwrap()));
    let ktile_count_before =
        std::fs::read_dir(tmp.path()).unwrap().flatten().filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("ktile")).count();
    let _ = mgr.render_static_layer_tile_blocking(k0, 0, &mut |_| Ok(None)).unwrap();
    let ktile_count_after = std::fs::read_dir(tmp.path()).unwrap().flatten().filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("ktile")).count();
    assert_eq!(ktile_count_after, ktile_count_before, "Review miss must write zero new .ktile files");
    assert_eq!(mgr.checkpoint_stats().review_disk_writes_skipped, 1);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn gpu_aud_03a_idle_uses_tile_major_priority_live_edit_prioritizes_active_and_pin_cap_128() {
    let mut world = WorldState::new(cid(), owner(0), "GPU-AUD-03A".into()).unwrap();
    let vis_tiles = vec![TileKey::new(94, 0, 0).unwrap(), TileKey::new(94, 1, 0).unwrap(), TileKey::new(94, 0, 1).unwrap(), TileKey::new(94, 1, 1).unwrap()];
    let mut sid = 1u128;
    for &t in &vis_tiles {
        let bx = (t.tx as f64) * 256.0 + 40.0;
        let by = (t.ty as f64) * 256.0 + 40.0;
        for l in 0..LAYER_COUNT as u8 {
            append_stroke(&mut world, 0, make_brush_stroke_on_layer(sid, 0, l, 0, vec![[bx, by], [bx + 60.0, by + 30.0]], [0.4, 0.5, 0.7, 1.0]));
            sid += 1;
        }
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let make_paused_mgr = |idx: &Arc<WorldSceneIndex>| {
        let scope_gen = Arc::new(AtomicU64::new(1));
        let view_gen = Arc::new(AtomicU64::new(1));
        let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
        let compose_errors = Arc::new(AtomicU64::new(0));
        let paused_pool = pool::WorkerPool::paused_for_test(Arc::clone(&scope_gen), Arc::clone(&view_gen), media, None, 0, compose_errors);
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.pool = paused_pool;
        mgr.scope_gen = scope_gen;
        mgr.view_gen = view_gen;
        mgr.scope = Some(ScopeKey::new(1, "https://gpu-aud-03a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None));
        mgr.scene = Some(Arc::clone(idx));
        mgr
    };

    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 512, height: 512 };
    let empty_set = BTreeSet::new();

    // 1. Idle/browsing across 8 populated layers with active_layer = 7:
    //    tile 0 across ALL 8 layers MUST pop ahead of tile 1 on layer 7 (preventing layer 6 wash starvation).
    let mut idle_mgr = make_paused_mgr(&idx);
    idle_mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 94,
        active_layer: 7,
        visible_layer_mask: 0xFF,
        visible_tiles: &vis_tiles,
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    let idle_order = idle_mgr.pool.pending_static_pop_order();
    assert_eq!(idle_order.len(), vis_tiles.len() * LAYER_COUNT);
    assert_eq!(idle_order[0].0, LayerTileKey::new(vis_tiles[0], 7), "active layer still goes first within tile 0");
    let first_8_tiles: Vec<TileKey> = idle_order.iter().take(LAYER_COUNT).map(|(k, _)| k.tile).collect();
    assert!(first_8_tiles.iter().all(|&t| t == vis_tiles[0]), "idle browsing must pop all 8 layers of tile 0 before tile 1 on active_layer: {idle_order:?}");

    // 2. Active live editing on layer 7: active_layer pops across all 4 visible tiles ahead of other layers!
    let mut edit_mgr = make_paused_mgr(&idx);
    edit_mgr.set_active_stroke_tiles(BTreeSet::from([LayerTileKey::new(vis_tiles[0], 7)]));
    edit_mgr.schedule_view_layers(&ScheduleViewRequest {
        view: &view,
        target_lod: 94,
        active_layer: 7,
        visible_layer_mask: 0xFF,
        visible_tiles: &vis_tiles,
        gpu_satisfied: &empty_set,
        missing_no_fallback: &[],
        stale_same_lod: &empty_set,
        allow_prefetch: false,
    });
    let edit_order = edit_mgr.pool.pending_static_pop_order();
    let first_4_layers: Vec<u8> = edit_order.iter().take(vis_tiles.len()).map(|(k, _)| k.layer).collect();
    assert!(first_4_layers.iter().all(|&l| l == 7), "active live edit must prioritize active_layer across visible tiles: {first_4_layers:?}");

    // 3. Desktop overview pin cap accommodates 16 tiles * 8 layers = 128 without truncating layer 6/7.
    let mut wide = WorldState::new(cid(), owner(0), "PinCap128".into()).unwrap();
    let span94 = tile_span(94) as f64;
    let unit0 = photocraft_scene::coordinates::local_unit(0).unwrap() as f64;
    let tile_px = span94 / unit0;
    let mut spatial_16 = BTreeSet::new();
    let mut s2 = 1000u128;
    for ty in 0..4i128 {
        for tx in 0..4i128 {
            let t = TileKey::new(94, tx, ty).unwrap();
            spatial_16.insert(t);
            let cx = (tx as f64 + 0.5) * tile_px;
            let cy = (ty as f64 + 0.5) * tile_px;
            for l in 0..LAYER_COUNT as u8 {
                append_stroke(&mut wide, 0, make_brush_stroke_on_layer(s2, 0, l, 0, vec![[cx - 10.0, cy], [cx + 10.0, cy]], [0.5, 0.2, 0.8, 1.0]));
                s2 += 1;
            }
        }
    }
    let mut cap_mgr = WorldTileManager::new(TileBudget::desktop(), None);
    cap_mgr
        .set_scope(ScopeKey::new(1, "https://pin128.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::new(WorldSceneIndex::new(&wide).unwrap()));
    cap_mgr.overview_tiles = spatial_16;
    cap_mgr.overview_tiles_gen = 1;
    let pinned = cap_mgr.overview_tiles_for_layers(0xFF);
    assert_eq!(pinned.len(), 128, "desktop overview pin cap must hold all 16 * 8 = 128 layer-tiles");
    for l in 0..LAYER_COUNT as u8 {
        assert_eq!(pinned.iter().filter(|k| k.layer == l).count(), 16, "layer {l} must not be truncated");
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn perf02_worker_pool_caps_background_concurrency_and_converges_cleanly() {
    let mut world = WorldState::new(cid(), owner(0), "Perf02BgCap".into()).unwrap();
    for tx in 0..10i128 {
        let bx = (tx as f64) * 256.0 + 30.0;
        append_stroke(&mut world, 0, make_brush_stroke_on_layer(1 + tx as u128, 0, 0, 0, vec![[bx, 30.0], [bx + 40.0, 60.0]], [0.7, 0.3, 0.2, 1.0]));
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut budget = TileBudget::desktop();
    budget.worker_threads = 6;
    let mut mgr = WorldTileManager::new(budget, None);
    mgr.set_scope(ScopeKey::new(1, "https://perf02.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));
    mgr.pool.set_test_background_gate(true);

    let sg = mgr.scope_gen();
    let seq = mgr.layer_edit_seq(0);
    let bg_keys: Vec<LayerTileKey> = (0..8i128).map(|tx| LayerTileKey::new(TileKey::new(94, tx, 0).unwrap(), 0)).collect();
    let vis_key = LayerTileKey::new(TileKey::new(94, 9, 0).unwrap(), 0);
    let mut active: BTreeSet<LayerTileKey> = bg_keys.iter().copied().collect();
    active.insert(vis_key);
    let bg_jobs: Vec<pool::TileJob> = bg_keys
        .iter()
        .enumerate()
        .map(|(i, &k)| pool::TileJob {
            priority: if i % 2 == 0 { pool::JobPriority::OverviewPin(i as u128) } else { pool::JobPriority::Prefetch(i as u128) },
            key: k,
            scope_gen: sg,
            view_gen: 1,
            validated_seq: seq,
            scene: Arc::clone(&idx),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::StaticLayer { is_review: false },
        })
        .collect();
    mgr.pool.set_active_and_enqueue_batch(active, &BTreeSet::new(), bg_jobs);

    let expected_cap = pool::max_background_workers_for_threads(6);
    let gate_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while mgr.pool.inflight_background_count() < expected_cap && std::time::Instant::now() < gate_deadline {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(mgr.pool.inflight_background_count(), expected_cap, "background workers must fill up to the cap");
    // Give the remaining foreground workers a brief window to inspect the queue and confirm they stay capped.
    std::thread::sleep(std::time::Duration::from_millis(15));
    assert_eq!(mgr.pool.max_observed_inflight_background(), expected_cap, "background concurrency must not exceed cap while foreground workers are idle");

    // Enqueue a visible tile while the 2 background workers remain deterministically blocked on the gate.
    mgr.pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleActiveLayer(0),
        key: vis_key,
        scope_gen: sg,
        view_gen: 1,
        validated_seq: seq,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    });
    let vis_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !mgr.has_valid_layer_tile(vis_key) && std::time::Instant::now() < vis_deadline {
        let _ = mgr.poll_completed();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(mgr.has_valid_layer_tile(vis_key), "visible tile must complete while background workers remain gated");
    assert_eq!(mgr.pool.inflight_background_count(), expected_cap, "background workers must still be gated in-flight");
    assert!(bg_keys.iter().all(|&k| !mgr.has_valid_layer_tile(k)), "no gated background job should have completed yet");

    // Release the background gate and verify clean convergence to 0 pending without ever exceeding the cap.
    mgr.pool.set_test_background_gate(false);
    let conv_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < conv_deadline {
        let _ = mgr.poll_completed();
        if mgr.stats().pending_jobs == 0 && bg_keys.iter().all(|&k| mgr.has_valid_layer_tile(k)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(mgr.stats().pending_jobs, 0, "background jobs must converge cleanly to 0 pending");
    assert!(bg_keys.iter().all(|&k| mgr.has_valid_layer_tile(k)), "all background tiles must finish");
    assert!(
        mgr.pool.max_observed_inflight_background() <= expected_cap,
        "concurrent tier 5-6 background workers exceeded cap: {}",
        mgr.pool.max_observed_inflight_background()
    );
    assert!(mgr.pool.max_observed_inflight_background() >= 1);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn perf02_promoting_queued_background_job_to_foreground_wakes_idle_worker() {
    let mut world = WorldState::new(cid(), owner(0), "Perf02PromoteWake".into()).unwrap();
    for tx in 0..5i128 {
        let bx = (tx as f64) * 256.0 + 30.0;
        append_stroke(&mut world, 0, make_brush_stroke_on_layer(1 + tx as u128, 0, 0, 0, vec![[bx, 30.0], [bx + 40.0, 60.0]], [0.3, 0.5, 0.8, 1.0]));
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut budget = TileBudget::desktop();
    budget.worker_threads = 6;
    let mut mgr = WorldTileManager::new(budget, None);
    mgr.set_scope(ScopeKey::new(1, "https://perf02-promote.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));
    mgr.pool.set_test_background_gate(true);

    let sg = mgr.scope_gen();
    let seq = mgr.layer_edit_seq(0);
    let bg_keys: Vec<LayerTileKey> = (0..5i128).map(|tx| LayerTileKey::new(TileKey::new(94, tx, 0).unwrap(), 0)).collect();
    let active: BTreeSet<LayerTileKey> = bg_keys.iter().copied().collect();
    let bg_jobs: Vec<pool::TileJob> = bg_keys
        .iter()
        .enumerate()
        .map(|(i, &k)| pool::TileJob {
            priority: if i % 2 == 0 { pool::JobPriority::Prefetch(i as u128) } else { pool::JobPriority::OverviewPin(i as u128) },
            key: k,
            scope_gen: sg,
            view_gen: 1,
            validated_seq: seq,
            scene: Arc::clone(&idx),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::StaticLayer { is_review: false },
        })
        .collect();
    mgr.pool.set_active_and_enqueue_batch(active.clone(), &BTreeSet::new(), bg_jobs);

    let expected_cap = pool::max_background_workers_for_threads(6);
    let gate_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while mgr.pool.inflight_background_count() < expected_cap && std::time::Instant::now() < gate_deadline {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(mgr.pool.inflight_background_count(), expected_cap);
    // Let the remaining idle foreground workers observe the background-only queue and go to sleep on the condvar.
    std::thread::sleep(std::time::Duration::from_millis(20));

    let queued: Vec<LayerTileKey> = mgr.pool.pending_static_pop_order().into_iter().map(|(k, _)| k).collect();
    assert_eq!(queued.len(), 3, "three background jobs must remain queued while two are gated in-flight");
    let promote_single = queued[0];
    let promote_batch_a = queued[1];
    let promote_batch_b = queued[2];

    // 1. Promote a single queued background job via set_active_and_enqueue_batch (added == 0, wake_count == 1).
    let added_single = mgr.pool.set_active_and_enqueue_batch(
        active.clone(),
        &BTreeSet::new(),
        vec![pool::TileJob {
            priority: pool::JobPriority::VisibleActiveLayer(0),
            key: promote_single,
            scope_gen: sg,
            view_gen: 1,
            validated_seq: seq,
            scene: Arc::clone(&idx),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::StaticLayer { is_review: false },
        }],
    );
    assert_eq!(added_single, 0, "promoting an already-queued job must not inflate added count");

    let promote_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !mgr.has_valid_layer_tile(promote_single) && std::time::Instant::now() < promote_deadline {
        let _ = mgr.poll_completed();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        mgr.has_valid_layer_tile(promote_single),
        "promoted background job must immediately wake an idle foreground worker while background workers remain gated"
    );

    // 2. Promote the other two queued background jobs via enqueue() and enqueue_batch() while background workers stay gated.
    mgr.pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::ColdCoarse(0),
        key: promote_batch_a,
        scope_gen: sg,
        view_gen: 1,
        validated_seq: seq,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    });
    let added_batch = mgr.pool.enqueue_batch(vec![pool::TileJob {
        priority: pool::JobPriority::VisibleOtherLayer(0),
        key: promote_batch_b,
        scope_gen: sg,
        view_gen: 1,
        validated_seq: seq,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    }]);
    assert_eq!(added_batch, 0);

    let batch_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !(mgr.has_valid_layer_tile(promote_batch_a) && mgr.has_valid_layer_tile(promote_batch_b)) && std::time::Instant::now() < batch_deadline {
        let _ = mgr.poll_completed();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(mgr.has_valid_layer_tile(promote_batch_a), "enqueue() promotion must wake an idle foreground worker");
    assert!(mgr.has_valid_layer_tile(promote_batch_b), "enqueue_batch() promotion must wake an idle foreground worker");
    assert_eq!(mgr.pool.inflight_background_count(), expected_cap, "background workers must still be gated in-flight");

    mgr.pool.set_test_background_gate(false);
    let conv_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < conv_deadline {
        let _ = mgr.poll_completed();
        if mgr.stats().pending_jobs == 0 && bg_keys.iter().all(|&k| mgr.has_valid_layer_tile(k)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(mgr.stats().pending_jobs, 0);
    assert!(bg_keys.iter().all(|&k| mgr.has_valid_layer_tile(k)));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn perf03_skips_disk_writes_for_transient_priorities_and_raises_prune_cadence() {
    let tmp = tempfile::tempdir().unwrap();
    let mut world = WorldState::new(cid(), owner(0), "Perf03Disk".into()).unwrap();
    for tx in 0..5i128 {
        let bx = (tx as f64) * 256.0 + 30.0;
        append_stroke(&mut world, 0, make_brush_stroke_on_layer(1 + tx as u128, 0, 0, 0, vec![[bx, 30.0], [bx + 60.0, 60.0]], [0.2, 0.7, 0.4, 1.0]));
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), Some(tmp.path().to_path_buf()));
    mgr.set_scope(ScopeKey::new(1, "https://perf03.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));

    let sg = mgr.scope_gen();
    let seq = mgr.layer_edit_seq(0);
    let transient = [
        (LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0), pool::JobPriority::Prefetch(0)),
        (LayerTileKey::new(TileKey::new(94, 1, 0).unwrap(), 0), pool::JobPriority::ColdCoarse(0)),
        (LayerTileKey::new(TileKey::new(94, 2, 0).unwrap(), 0), pool::JobPriority::DeferredCoarse(0)),
    ];
    let settled = [
        (LayerTileKey::new(TileKey::new(94, 3, 0).unwrap(), 0), pool::JobPriority::VisibleActiveLayer(0)),
        (LayerTileKey::new(TileKey::new(94, 4, 0).unwrap(), 0), pool::JobPriority::OverviewPin(0)),
    ];
    let all_keys: BTreeSet<LayerTileKey> = transient.iter().chain(settled.iter()).map(|(k, _)| *k).collect();
    let mk_job = |k: LayerTileKey, p: pool::JobPriority| pool::TileJob {
        priority: p,
        key: k,
        scope_gen: sg,
        view_gen: 1,
        validated_seq: seq,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    };

    // Transient Prefetch / ColdCoarse / DeferredCoarse jobs must NOT write .ktile files.
    mgr.pool.set_active_and_enqueue_batch(all_keys.clone(), &BTreeSet::new(), transient.iter().map(|&(k, p)| mk_job(k, p)).collect());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let _ = mgr.poll_completed();
        if transient.iter().all(|(k, _)| mgr.has_valid_layer_tile(*k)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let count_ktiles = || std::fs::read_dir(tmp.path()).unwrap().flatten().filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("ktile")).count();
    assert_eq!(count_ktiles(), 0, "Prefetch/ColdCoarse/DeferredCoarse bakes must not write .ktile files");

    // Settled VisibleActiveLayer and OverviewPin Live bakes MUST persist .ktile files.
    mgr.pool.set_active_and_enqueue_batch(all_keys, &BTreeSet::new(), settled.iter().map(|&(k, p)| mk_job(k, p)).collect());
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline2 {
        let _ = mgr.poll_completed();
        if settled.iter().all(|(k, _)| mgr.has_valid_layer_tile(*k)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(count_ktiles(), 2, "VisibleActiveLayer and OverviewPin Live bakes must persist .ktile files");

    // Raised DiskPruneState cadence: 40 writes (< 256) do NOT trigger a prune; reaching 256 DOES trigger prune.
    let prune_dir = tempfile::tempdir().unwrap();
    let prune_state =
        std::sync::Mutex::new(pool::DiskPruneState { writes_since_prune: 0, last_prune: Some(std::time::Instant::now()), dirty: false, prune_runs: 0 });
    let dummy = vec![128u8; TILE_RGBA_BYTES];
    for i in 0..40u32 {
        let mut h = [0u8; 32];
        h[..4].copy_from_slice(&i.to_le_bytes());
        pool::write_disk_tile(prune_dir.path(), &h, &dummy, 16 * 1024 * 1024, Some(&prune_state));
    }
    assert_eq!(prune_state.lock().unwrap().prune_runs, 0, "40 writes (< 256, < 60s) must not run NTFS prune");
    for i in 40..pool::DISK_PRUNE_WRITE_CADENCE {
        let mut h = [0u8; 32];
        h[..4].copy_from_slice(&i.to_le_bytes());
        pool::write_disk_tile(prune_dir.path(), &h, &dummy, 16 * 1024 * 1024, Some(&prune_state));
    }
    assert_eq!(prune_state.lock().unwrap().prune_runs, 1, "reaching DISK_PRUNE_WRITE_CADENCE must trigger prune");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn perf06a_startup_disk_prune_runs_asynchronously_on_worker_and_enforces_cap() {
    let tmp = tempfile::tempdir().unwrap();
    // Seed 20 oversized .ktile files (~200 KiB) against a strict 32 KiB disk cap.
    for i in 0..20u32 {
        std::fs::write(tmp.path().join(format!("{i:064x}.ktile")), vec![0xABu8; 10 * 1024]).unwrap();
    }
    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let patches = Arc::new(std::sync::Mutex::new(DecodedPatchStore::new(1024 * 1024)));
    let checkpoints = Arc::new(std::sync::Mutex::new(BakedCheckpointStore::new(1024 * 1024, 1)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let baked = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));

    let pool = pool::WorkerPool::start(pool::WorkerPoolConfig {
        threads: 2,
        scope_gen,
        view_gen,
        media,
        patches,
        checkpoints,
        disk_dir: Some(tmp.path().to_path_buf()),
        disk_max_bytes: 32 * 1024,
        compose_errors,
        static_baked_by_layer: baked,
    });
    // Wait for worker 0's asynchronous startup prune to finish and enforce disk_max_bytes.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if pool.prune_state().lock().unwrap().prune_runs >= 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(pool.prune_state().lock().unwrap().prune_runs >= 1, "background startup prune must execute on worker thread");
    let remaining_bytes: u64 = std::fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("ktile"))
        .filter_map(|e| e.metadata().ok().map(|m| m.len()))
        .sum();
    assert!(remaining_bytes <= 32 * 1024, "background startup prune must enforce disk_max_bytes, got {remaining_bytes}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn perf04_live_transient_jobs_skip_checkpoint_creation_while_visible_and_review_create_rungs() {
    let mut world = WorldState::new(cid(), owner(0), "Perf04CheckpointGate".into()).unwrap();
    // Place 65 strokes (> CHECKPOINT_MIN_ITEMS = 50) in tile (94, 0, 0) and tile (94, 1, 0).
    for tile_x in 0..2i128 {
        let bx = (tile_x as f64) * 256.0 + 20.0;
        for i in 0..65u128 {
            let sid = (tile_x as u128 + 1) * 1000 + i;
            let x = bx + ((i % 10) as f64) * 12.0;
            let y = 20.0 + ((i / 10) as f64) * 12.0;
            append_stroke(&mut world, 0, make_brush_stroke_on_layer(sid, 0, 0, 0, vec![[x, y], [x + 15.0, y + 10.0]], [0.3, 0.4, 0.8, 1.0]));
        }
    }
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://perf04.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));

    let k_transient = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);
    let k_visible = LayerTileKey::new(TileKey::new(94, 1, 0).unwrap(), 0);
    let sg = mgr.scope_gen();
    let seq = mgr.layer_edit_seq(0);

    // 1. Live Prefetch job creates 0 checkpoint rungs.
    mgr.pool.set_active_and_enqueue_batch(
        BTreeSet::from([k_transient, k_visible]),
        &BTreeSet::new(),
        vec![pool::TileJob {
            priority: pool::JobPriority::Prefetch(0),
            key: k_transient,
            scope_gen: sg,
            view_gen: 1,
            validated_seq: seq,
            scene: Arc::clone(&idx),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::StaticLayer { is_review: false },
        }],
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let _ = mgr.poll_completed();
        if mgr.has_valid_layer_tile(k_transient) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(mgr.has_valid_layer_tile(k_transient));
    assert_eq!(mgr.checkpoint_stats().resident_rungs, 0, "live Prefetch job must create 0 TRL-CHK checkpoints");

    // 2. Live VisibleActiveLayer job DOES create checkpoint rungs!
    mgr.pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleActiveLayer(0),
        key: k_visible,
        scope_gen: sg,
        view_gen: 1,
        validated_seq: seq,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::StaticLayer { is_review: false },
    });
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline2 {
        let _ = mgr.poll_completed();
        if mgr.has_valid_layer_tile(k_visible) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(mgr.has_valid_layer_tile(k_visible));
    assert!(mgr.checkpoint_stats().resident_rungs >= 1, "live VisibleActiveLayer job must create TRL-CHK milestone checkpoint");

    // 3. Review Prefetch/ColdCoarse job still creates checkpoints (is_review == true).
    let review_scope = ScopeKey::new(1, "https://perf04.invalid", owner(0).as_str(), dev(0).as_str(), cid(), Some(world.revision));
    mgr.set_scope(review_scope, Arc::clone(&idx));
    let sg_rev = mgr.scope_gen();
    let seq_rev = mgr.layer_edit_seq(0);
    mgr.pool.set_active_and_enqueue_batch(
        BTreeSet::from([k_transient]),
        &BTreeSet::new(),
        vec![pool::TileJob {
            priority: pool::JobPriority::ColdCoarse(0),
            key: k_transient,
            scope_gen: sg_rev,
            view_gen: 1,
            validated_seq: seq_rev,
            scene: Arc::clone(&idx),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::StaticLayer { is_review: true },
        }],
    );
    let deadline3 = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline3 {
        let _ = mgr.poll_completed();
        if mgr.has_valid_layer_tile(k_transient) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(mgr.checkpoint_stats().resident_rungs >= 1, "Review mode must keep TRL-CHK checkpoint creation active");
}

#[test]
fn perf07a_empty_meta_lru_and_pixel_only_eviction_scan_preserve_exact_ordering() {
    let mut budget = TileBudget::conservative();
    // Exact room for 8 pixel tiles.
    budget.cpu_cache_bytes = 8 * TILE_RGBA_BYTES;
    let mut mgr = WorldTileManager::new(budget, None);

    // 1. Fill all 4,096 empty-meta slots; touch key 0 so key 1 becomes the oldest empty entry.
    let mk_empty = |tx: i128| LayerTileKey::new(TileKey::new(90, tx, 0).unwrap(), 0);
    let seq = mgr.layer_edit_seq(0);
    for tx in 0..MAX_EMPTY_META_ENTRIES as i128 {
        mgr.insert_layer_tile(mk_empty(tx), CachedLayerTile { rgba8: None, validated_seq: seq, pending_assets: 0, rendered_objects: 0, lru_tick: 0 });
    }
    assert_eq!(mgr.cpu_empty_tiles, MAX_EMPTY_META_ENTRIES);
    assert_eq!(mgr.cpu_empty_lru.len(), MAX_EMPTY_META_ENTRIES);
    assert!(mgr.get_valid_layer_tile(mk_empty(0)).is_some());

    // Inserting empty entry 4096 must evict key 1 (oldest untouched) and retain key 0 (touched).
    mgr.insert_layer_tile(
        mk_empty(MAX_EMPTY_META_ENTRIES as i128),
        CachedLayerTile { rgba8: None, validated_seq: seq, pending_assets: 0, rendered_objects: 0, lru_tick: 0 },
    );
    assert_eq!(mgr.cpu_empty_tiles, MAX_EMPTY_META_ENTRIES);
    assert_eq!(mgr.cpu_empty_lru.len(), MAX_EMPTY_META_ENTRIES);
    assert!(mgr.cpu_cache.contains_key(&mk_empty(0)), "touched empty meta entry 0 must survive");
    assert!(!mgr.cpu_cache.contains_key(&mk_empty(1)), "oldest untouched empty meta entry 1 must be evicted");

    // 2. Populate all 8 pixel-eviction tiers (0..=7) alongside the 4,096 empty entries and verify exact tier order!
    mgr.hidden_layers = 1u8 << 3;
    mgr.active_layer = 0;
    let t_overview = TileKey::new(94, 10, 0).unwrap();
    let t_vis = TileKey::new(94, 11, 0).unwrap();
    let t_pref = TileKey::new(94, 12, 0).unwrap();
    let t_off = TileKey::new(94, 13, 0).unwrap();
    mgr.overview_tiles.insert(t_overview);
    mgr.current_visible_tiles.insert(t_vis);
    mgr.current_prefetch_tiles.insert(t_pref);

    let expected_order = [
        LayerTileKey::new(t_off, 3),      // tier 0: hidden
        LayerTileKey::new(t_off, 1),      // tier 1: off-LOD non-active
        LayerTileKey::new(t_off, 0),      // tier 2: off-LOD active
        LayerTileKey::new(t_pref, 1),     // tier 3: prefetch non-active
        LayerTileKey::new(t_pref, 0),     // tier 4: prefetch active
        LayerTileKey::new(t_vis, 1),      // tier 5: visible non-active
        LayerTileKey::new(t_vis, 0),      // tier 6: visible active
        LayerTileKey::new(t_overview, 0), // tier 7: pinned overview
    ];
    let px = Arc::new(vec![200u8; TILE_RGBA_BYTES]);
    for &k in expected_order.iter().rev() {
        let s = mgr.layer_edit_seq(k.layer);
        mgr.insert_layer_tile(k, CachedLayerTile { rgba8: Some(Arc::clone(&px)), validated_seq: s, pending_assets: 0, rendered_objects: 1, lru_tick: 0 });
    }
    assert_eq!(mgr.cpu_pixel_tiles, 8);
    assert_eq!(mgr.cpu_pixel_keys.len(), 8);

    // Trigger 7 evictions one by one via new overview-tier tiles and confirm exact tier 0..6 eviction order!
    for (idx, &expected_victim) in expected_order.iter().take(7).enumerate() {
        assert_eq!(mgr.pick_cpu_eviction_key(), Some(expected_victim), "tier {idx} victim mismatch");
        let incoming_tile = TileKey::new(94, 100 + idx as i128, 0).unwrap();
        mgr.overview_tiles.insert(incoming_tile);
        let incoming = LayerTileKey::new(incoming_tile, 0);
        mgr.insert_layer_tile(
            incoming,
            CachedLayerTile { rgba8: Some(Arc::clone(&px)), validated_seq: mgr.layer_edit_seq(0), pending_assets: 0, rendered_objects: 1, lru_tick: 0 },
        );
        assert!(!mgr.cpu_cache.contains_key(&expected_victim), "tier {idx} victim must be evicted");
        assert_eq!(mgr.cpu_pixel_keys.len(), mgr.cpu_pixel_tiles);
    }
    assert!(mgr.cpu_cache.contains_key(&expected_order[7]), "tier 7 overview tile must survive last");
}

#[test]
fn perf08_is_layer_tile_empty_memoizes_and_invalidates_on_edit_and_scope_bump() {
    let mut world = WorldState::new(cid(), owner(0), "Perf08Memo".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(1, 0, 0, 0, vec![[10.0, 10.0], [80.0, 80.0]], [0.9, 0.2, 0.2, 1.0]));
    append_stroke(&mut world, 0, make_brush_stroke_on_layer(2, 0, 1, 0, vec![[10.0, 10.0], [80.0, 80.0]], [0.2, 0.9, 0.2, 1.0]));
    let mut idx = WorldSceneIndex::new(&world).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://perf08.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::new(idx.clone()));

    let k_empty_l0 = LayerTileKey::new(TileKey::new(80, 50_000, 50_000).unwrap(), 0);
    let k_empty_l1 = LayerTileKey::new(TileKey::new(80, 50_000, 50_000).unwrap(), 1);
    let k_hit_l0 = LayerTileKey::new(TileKey::new(94, 0, 0).unwrap(), 0);

    // First queries populate memo; repeated calls execute ZERO additional spatial index queries.
    assert!(mgr.is_layer_tile_empty(k_empty_l0));
    assert!(mgr.is_layer_tile_empty(k_empty_l1));
    assert!(!mgr.is_layer_tile_empty(k_hit_l0));
    let q_after_cold = mgr.tile_content_memo_spatial_queries();
    assert_eq!(q_after_cold, 3);

    for _ in 0..50 {
        assert!(mgr.is_layer_tile_empty(k_empty_l0));
        assert!(mgr.is_layer_tile_empty(k_empty_l1));
        assert!(!mgr.is_layer_tile_empty(k_hit_l0));
    }
    assert_eq!(mgr.tile_content_memo_spatial_queries(), q_after_cold, "repeated frames at same layer_edit_seq must be O(1) memo hits");

    // Edit ONLY layer 0: layer 0 invalidates immediately while layer 1 stays memoized!
    let far_rect = k_empty_l0.tile.logical_rect();
    let unit0 = photocraft_scene::coordinates::local_unit(0).unwrap() as f64;
    let fx = (far_rect.min_x as f64 / unit0) + 0.005;
    let fy = (far_rect.min_y as f64 / unit0) + 0.005;
    let op = append_stroke(&mut world, 0, make_brush_stroke_on_layer(3, 0, 0, 0, vec![[fx, fy], [fx + 0.02, fy + 0.02]], [0.1, 0.1, 0.9, 1.0]));
    let delta = idx.apply_accepted(&op).unwrap();
    mgr.update_scene(Arc::new(idx.clone()), &delta);

    assert!(mgr.is_layer_tile_empty(k_empty_l1));
    assert_eq!(mgr.tile_content_memo_spatial_queries(), q_after_cold, "unaffected layer 1 must remain memoized");
    assert!(!mgr.is_layer_tile_empty(k_empty_l0), "edited layer 0 must invalidate immediately and see new ink");
    assert_eq!(mgr.tile_content_memo_spatial_queries(), q_after_cold + 1);

    // Scope bump clears all memoized entries across all layers.
    mgr.set_scope(ScopeKey::new(1, "https://perf08.invalid", owner(0).as_str(), dev(0).as_str(), cid(), Some(world.revision)), Arc::new(idx));
    assert!(mgr.is_layer_tile_empty(k_empty_l1));
    assert_eq!(mgr.tile_content_memo_spatial_queries(), q_after_cold + 2, "scope bump must invalidate memo");
}
