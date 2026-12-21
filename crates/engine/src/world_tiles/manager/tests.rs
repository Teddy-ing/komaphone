use super::*;
use photocraft_paint::presets;
use photocraft_scene::shared::{AcceptedOp, Edit, OpId, WorldOp, WorldState};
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
fn make_brush_stroke(id: u128, writer: u128, depth: u8, pts: Vec<[f64; 2]>, color: [f32; 4]) -> photocraft_scene::Stroke {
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
        layer: 0,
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
fn append_stroke(world: &mut WorldState, writer: u128, stroke: photocraft_scene::Stroke) {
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
                action: Edit::AddStroke { stroke },
            },
        })
        .unwrap();
}

#[test]
fn dirty_log_tracks_cross_lod_invalidations_and_since_rects() {
    let mut log = DirtyLog::default();
    assert_eq!(log.current_seq(), 1);
    let tile_d0 = TileKey::new(77, 0, 0).unwrap();
    let tile_coarse = TileKey::new(80, 0, 0).unwrap();
    let tile_far = TileKey::new(77, 50, 50).unwrap();
    let rect = tile_d0.logical_rect();
    // Push inverted rect to ensure normalization works across all LODs.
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
    let tile = TileKey::new(77, 0, 0).unwrap();

    let newer = CachedCpuTile {
        rgba8: Arc::new(vec![11u8; TILE_RGBA_BYTES]),
        validated_seq: 5,
        layers_vis_gen: 1,
        pending_assets: 0,
        device_layers: 1,
        rendered_objects: 1,
    };
    let older = CachedCpuTile {
        rgba8: Arc::new(vec![22u8; TILE_RGBA_BYTES]),
        validated_seq: 3,
        layers_vis_gen: 1,
        pending_assets: 0,
        device_layers: 1,
        rendered_objects: 1,
    };
    mgr.insert_cpu_tile(tile, newer);
    mgr.insert_cpu_tile(tile, older);
    let got = mgr.get_any_cpu_tile(tile).unwrap();
    assert_eq!(got.validated_seq, 5);
    assert_eq!(got.rgba8[0], 11);
}

#[test]
fn live_handoff_raises_cap_and_protects_active_stroke_tiles() {
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    let active_tile = TileKey::new(77, -999, -999).unwrap();
    mgr.set_active_stroke_tiles(BTreeSet::from([active_tile]));
    let s0 = StrokeId::new(&hex(1)).unwrap();
    let buf_active = Arc::new(vec![42u8; TILE_RGBA_BYTES]);
    mgr.record_live_handoff(active_tile, s0, 1, Arc::clone(&buf_active));

    // Insert 130 additional tiles (> desktop cap 128).
    for i in 0..130_i128 {
        let t = TileKey::new(77, i, 0).unwrap();
        let sid = StrokeId::new(&hex(10 + i as u128)).unwrap();
        mgr.record_live_handoff(t, sid, 2, Arc::new(vec![99u8; TILE_RGBA_BYTES]));
    }

    let probe_stroke = StrokeId::new(&hex(9999)).unwrap();
    let kept_active = mgr.get_live_handoff_for_next_stroke(active_tile, probe_stroke);
    assert!(kept_active.is_some(), "active_stroke_tiles entry must never be evicted while active");
    assert!(mgr.live_handoff.len() <= 129, "live_handoff should remain bounded around desktop cap 128");
    assert!(mgr.live_handoff.len() >= 128, "live_handoff desktop cap must be raised from 30 to 128");
}

#[test]
fn live_fallback_walks_far_ancestors_descendants_and_marks_uncached_provisional() {
    let mut world = WorldState::new(cid(), owner(0), "Fallback".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [80.0, 80.0]], [0.9, 0.1, 0.1, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));

    let fine_tile = TileKey::new(70, 0, 0).unwrap();
    let live_stroke = make_brush_stroke(2, 0, 0, vec![[10.0, 10.0], [30.0, 30.0]], [0.1, 0.1, 0.9, 1.0]);
    let preview = SharedStroke { stroke: live_stroke.clone(), device: dev(0), provenance: None, visible: true, created_revision: 99, changed_revision: 99 };

    // 1. With NO cached ancestor/descendant/exact tile anywhere, non-empty tile must be marked provisional
    //    and MUST NOT record into live_handoff!
    let cold_res =
        mgr.render_live_tiles_nonblocking(&[(fine_tile, 0, false, None)], live_stroke.id, 0, std::slice::from_ref(&preview), &mut |_| Ok(None)).unwrap();
    assert!(cold_res[0].1.used_stale_base);
    assert!(mgr.is_live_tile_provisional(fine_tile));
    mgr.record_live_handoff(fine_tile, live_stroke.id, mgr.edit_seq(), Arc::new(cold_res[0].1.rgba8.clone()));
    assert!(!mgr.live_handoff.contains_key(&fine_tile), "provisional live tile must NOT be recorded into live_handoff");

    // 2. Populate an ancestor 10 LODs up (`lod 80`, beyond old `+6` cap) -> `synthesize_fallback_rgba8` MUST find it!
    let far_ancestor = fallback_quads(fine_tile, 80, 4)[0].0;
    mgr.render_static_tile_blocking(far_ancestor, 0, &mut |_| Ok(None)).unwrap();
    assert!(mgr.synthesize_fallback_rgba8(fine_tile).is_some(), "ancestor > +6 LODs away must synthesize fallback");

    // 3. Also test `lod - 2` descendant fallback when `cpu_cache` has only `lod - 2` children.
    let mut mgr_desc = WorldTileManager::new(TileBudget::conservative(), None);
    mgr_desc.set_scope(ScopeKey::new(2, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);
    let target_parent = TileKey::new(77, 0, 0).unwrap();
    for (child, _, _) in fallback_quads(target_parent, 75, 64) {
        mgr_desc.render_static_tile_blocking(child, 0, &mut |_| Ok(None)).unwrap();
    }
    assert!(mgr_desc.synthesize_fallback_rgba8(target_parent).is_some(), "lod - 2 children must synthesize fallback");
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
    let split_cache = Arc::new(std::sync::Mutex::new(DynamicSplitCache::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let pool = pool::WorkerPool::paused_for_test(
        Arc::clone(&scope_gen),
        view_gen,
        media,
        split_cache,
        Some(tmp.path().to_path_buf()),
        1024 * 1024,
        Arc::clone(&compose_errors),
    );
    let tile = TileKey::new(77, 0, 0).unwrap();
    let mut dl = DirtyLog::default();
    let seq10 = dl.push_rect(tile.logical_rect());
    let seq11 = dl.push_rect(tile.logical_rect());
    pool.sync_dirty_log(&dl, None);
    pool.set_active_tiles(BTreeSet::from([tile]));

    let make_job = |seq: u64| pool::TileJob {
        priority: pool::JobPriority::VisibleTarget(0),
        tile,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq,
        hidden_layers: 0,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::Static,
    };
    pool.enqueue(make_job(seq10));
    pool.enqueue(make_job(seq11));
    let static_pending = pool.pending_tiles_for_static();
    assert_eq!(static_pending, vec![(tile, seq11)], "older seq must be coalesced/replaced by newer seq for same tile");

    // Verify compose error counter increments cleanly.
    pool.trigger_test_compose_error(&compose_errors, tile, seq11);
    assert_eq!(compose_errors.load(Ordering::Relaxed), 1);

    // Verify disk prune throttling: 10 writes must NOT run directory prunes on every write.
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
    assert!(desktop.decoded_patch_bytes >= 128 * 1024 * 1024, "desktop decoded_patch_bytes must be >= 128 MiB");
    assert!(conservative.decoded_patch_bytes >= 64 * 1024 * 1024, "conservative decoded_patch_bytes must be >= 64 MiB");

    // 3x 2048x2048 RGBA+Gray blend patches = 3 * (16 MiB + 4 MiB) = 60 MiB -> fits desktop 128 MiB cleanly!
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
        assert!(big_store.get(&mk_hash(i), PatchAssetRole::Rgba8).is_some(), "patch {i} RGBA must stay resident");
        assert!(big_store.get(&mk_hash(100 + i), PatchAssetRole::Gray8).is_some(), "patch {i} Gray must stay resident");
    }

    // Verify true LRU refresh on get(): capacity fits 2 patches of 4 KiB each; touch A before inserting C -> B evicts, A survives!
    let mut lru = DecodedPatchStore::new(8 * 1024);
    let a = mk_hash(10);
    let b = mk_hash(20);
    let c = mk_hash(30);
    let mk_4k = |v: u8| DecodedPatchAsset::Rgba(Arc::new(RgbaFrame { width: 32, height: 32, rgba: vec![v; 4096] }));
    lru.insert(a, PatchAssetRole::Rgba8, mk_4k(1));
    lru.insert(b, PatchAssetRole::Rgba8, mk_4k(2));
    assert!(lru.get(&a, PatchAssetRole::Rgba8).is_some(), "touch A to make it MRU");
    lru.insert(c, PatchAssetRole::Rgba8, mk_4k(3));
    assert!(lru.contains(&a, PatchAssetRole::Rgba8), "hot patch A must survive eviction (LRU, not FIFO)");
    assert!(!lru.contains(&b, PatchAssetRole::Rgba8), "cold patch B must be evicted");
    assert!(lru.contains(&c, PatchAssetRole::Rgba8), "new patch C must be resident");
}

#[test]
fn set_hidden_layers_bumps_layers_vis_gen_clears_split_cache_and_cancels_inflight_jobs() {
    let mut world = WorldState::new(cid(), owner(0), "LayerVis".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [80.0, 80.0]], [0.9, 0.1, 0.1, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));

    let tile = TileKey::new(77, 0, 0).unwrap();
    // Populate DynamicSplitCache by warming split bands on layer 0.
    let preview = SharedStroke {
        stroke: make_brush_stroke(2, 0, 0, vec![[10.0, 10.0], [40.0, 40.0]], [0.1, 0.1, 0.9, 1.0]),
        device: dev(0),
        provenance: None,
        visible: true,
        created_revision: 50,
        changed_revision: 50,
    };
    let _ = mgr.render_dynamic_tile(tile, 0, std::slice::from_ref(&preview), None, &mut |_| Ok(None)).unwrap();
    assert!(mgr.stats().dynamic_split_bytes > 0, "split cache should hold bands before hide");

    let gen_before = mgr.layers_vis_gen();
    let inflight_cancel = Arc::new(AtomicBool::new(false));
    #[cfg(not(target_arch = "wasm32"))]
    mgr.pool.register_test_inflight_cancel(tile, mgr.edit_seq(), Arc::clone(&inflight_cancel));

    mgr.set_hidden_layers(1u8 << 0);
    assert!(mgr.layers_vis_gen() > gen_before, "set_hidden_layers must bump layers_vis_gen");
    assert_eq!(mgr.stats().dynamic_split_bytes, 0, "set_hidden_layers must clear split_cache");
    #[cfg(not(target_arch = "wasm32"))]
    assert!(inflight_cancel.load(Ordering::Relaxed), "WorkerPool::sync_dirty_log must set cancel=true on tracked in-flight jobs");
}

#[test]
fn chained_rapid_strokes_stay_non_provisional_and_preserve_all_prior_strokes() {
    let mut world = WorldState::new(cid(), owner(0), "Chain".into()).unwrap();
    let idx0 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx0);

    let tile = TileKey::new(94, 0, 0).unwrap();
    // Seed valid static blank tile at initial edit_seq.
    mgr.render_static_tile_blocking(tile, 0, &mut |_| Ok(None)).unwrap();

    // Stroke 1 (red at y=30) draws while static cache is valid.
    let s1 = make_brush_stroke(101, 0, 0, vec![[20.0, 30.0], [100.0, 30.0]], [1.0, 0.0, 0.0, 1.0]);
    let p1 = SharedStroke { stroke: s1.clone(), device: dev(0), provenance: None, visible: true, created_revision: 1, changed_revision: 1 };
    let r1 = mgr.render_live_tiles_nonblocking(&[(tile, 0, false, None)], s1.id, 0, std::slice::from_ref(&p1), &mut |_| Ok(None)).unwrap();
    assert!(!r1[0].1.used_stale_base, "Stroke 1 must be non-provisional");
    mgr.record_live_handoff(tile, s1.id, mgr.edit_seq(), Arc::new(r1[0].1.rgba8.clone()));

    // Commit Stroke 1 to scene (static worker NOT run -> cpu_cache is stale!).
    append_stroke(&mut world, 0, s1.clone());
    let idx1 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    mgr.update_scene(idx1, Some(&[tile.logical_rect()]));

    // Stroke 2 (green at y=80): frame 1 and frame 2 drag while static worker still hasn't finished!
    let s2_f1 = make_brush_stroke(102, 0, 0, vec![[20.0, 80.0], [60.0, 80.0]], [0.0, 1.0, 0.0, 1.0]);
    let p2_f1 = SharedStroke { stroke: s2_f1.clone(), device: dev(0), provenance: None, visible: true, created_revision: 2, changed_revision: 2 };
    let r2_f1 = mgr.render_live_tiles_nonblocking(&[(tile, 0, false, None)], s2_f1.id, 0, std::slice::from_ref(&p2_f1), &mut |_| Ok(None)).unwrap();
    assert!(!r2_f1[0].1.used_stale_base, "Stroke 2 frame 1 must stay non-provisional via chained live_handoff");
    mgr.record_live_handoff(tile, s2_f1.id, mgr.edit_seq(), Arc::new(r2_f1[0].1.rgba8.clone()));

    let s2_f2 = make_brush_stroke(102, 0, 0, vec![[20.0, 80.0], [100.0, 80.0]], [0.0, 1.0, 0.0, 1.0]);
    let p2_f2 = SharedStroke { stroke: s2_f2.clone(), device: dev(0), provenance: None, visible: true, created_revision: 2, changed_revision: 2 };
    let r2_f2 = mgr.render_live_tiles_nonblocking(&[(tile, 0, false, None)], s2_f2.id, 0, std::slice::from_ref(&p2_f2), &mut |_| Ok(None)).unwrap();
    assert!(!r2_f2[0].1.used_stale_base, "Stroke 2 frame 2 must stay non-provisional via pre_last snapshot");
    mgr.record_live_handoff(tile, s2_f2.id, mgr.edit_seq(), Arc::new(r2_f2[0].1.rgba8.clone()));

    // Commit Stroke 2 to scene (static worker STILL hasn't finished!).
    append_stroke(&mut world, 0, s2_f2.clone());
    let idx2 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    mgr.update_scene(idx2, Some(&[tile.logical_rect()]));

    // Stroke 3 (blue at y=130): must composite atop BOTH Stroke 1 (red) AND Stroke 2 (green)!
    let s3 = make_brush_stroke(103, 0, 0, vec![[20.0, 130.0], [100.0, 130.0]], [0.0, 0.0, 1.0, 1.0]);
    let p3 = SharedStroke { stroke: s3.clone(), device: dev(0), provenance: None, visible: true, created_revision: 3, changed_revision: 3 };
    let r3 = mgr.render_live_tiles_nonblocking(&[(tile, 0, false, None)], s3.id, 0, std::slice::from_ref(&p3), &mut |_| Ok(None)).unwrap();
    assert!(!r3[0].1.used_stale_base, "Stroke 3 must stay non-provisional via chained live_handoff");

    let px = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
        let side = TILE_PHYSICAL as usize;
        let off = ((y + TILE_APRON as usize) * side + (x + TILE_APRON as usize)) * 4;
        [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
    };
    let p_s1 = px(&r3[0].1.rgba8, 60, 30);
    let p_s2 = px(&r3[0].1.rgba8, 60, 80);
    let p_s3 = px(&r3[0].1.rgba8, 60, 130);
    assert!(p_s1[0] > 200 && p_s1[1] < 40 && p_s1[2] < 40, "Stroke 1 red must survive into Stroke 3: {p_s1:?}");
    assert!(p_s2[1] > 200 && p_s2[0] < 40 && p_s2[2] < 40, "Stroke 2 green must survive into Stroke 3: {p_s2:?}");
    assert!(p_s3[2] > 200 && p_s3[0] < 40 && p_s3[1] < 40, "Stroke 3 blue must render cleanly: {p_s3:?}");
}

#[test]
fn partial_lod_minus_one_child_never_beats_complete_coarse_ancestor() {
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let target = TileKey::new(77, 0, 0).unwrap();
    let parent = fallback_quads(target, 78, 4)[0].0;
    let first_child = fallback_quads(target, 76, 16)[0].0;

    // Insert a complete dark coarse ancestor at seq 5 and only 1/4 child at newer seq 9.
    let mut dark_parent = vec![0u8; TILE_RGBA_BYTES];
    for px in dark_parent.as_chunks_mut::<4>().0 {
        *px = [20, 30, 40, 255];
    }
    let mut child_buf = vec![0u8; TILE_RGBA_BYTES];
    for px in child_buf.as_chunks_mut::<4>().0 {
        *px = [80, 90, 100, 255];
    }
    mgr.insert_cpu_tile(
        parent,
        CachedCpuTile { rgba8: Arc::new(dark_parent), validated_seq: 5, layers_vis_gen: 1, pending_assets: 0, device_layers: 0, rendered_objects: 1 },
    );
    mgr.insert_cpu_tile(
        first_child,
        CachedCpuTile { rgba8: Arc::new(child_buf), validated_seq: 9, layers_vis_gen: 1, pending_assets: 0, device_layers: 0, rendered_objects: 1 },
    );

    let synth = mgr.synthesize_fallback_rgba8(target).expect("must synthesize from full coarse ancestor");
    // Every single pixel (including the 3/4 outside first_child) must be non-white!
    let white_pixels = synth.as_chunks::<4>().0.iter().filter(|p| **p == [255, 255, 255, 255]).count();
    assert_eq!(white_pixels, 0, "1/4 child must never produce a 3/4 white cutout when a full coarse ancestor exists");
}

#[test]
fn synthesize_fallback_populates_apron_and_uses_bilinear_filtering() {
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let fine = TileKey::new(76, 0, 0).unwrap();
    let coarse = fallback_quads(fine, 77, 4)[0].0;
    let side = TILE_PHYSICAL as usize;

    // Build a smooth horizontal gradient (10..=210) across the dark coarse ancestor, including its 2 px apron.
    let mut coarse_buf = vec![0u8; TILE_RGBA_BYTES];
    for py in 0..side {
        for px in 0..side {
            let v = (10 + (px * 200) / (side - 1)) as u8;
            let off = (py * side + px) * 4;
            coarse_buf[off..off + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    mgr.insert_cpu_tile(
        coarse,
        CachedCpuTile { rgba8: Arc::new(coarse_buf), validated_seq: 1, layers_vis_gen: 1, pending_assets: 0, device_layers: 0, rendered_objects: 1 },
    );

    let synth = mgr.synthesize_fallback_rgba8(fine).expect("synthesized fine fallback");

    // 1. Zero pure-white (255, 255, 255, 255) apron pixels on all 4 borders!
    for i in 0..side {
        for &(bx, by) in &[(i, 0), (i, 1), (i, side - 2), (i, side - 1), (0, i), (1, i), (side - 2, i), (side - 1, i)] {
            let off = (by * side + bx) * 4;
            assert_ne!(&synth[off..off + 4], &[255, 255, 255, 255], "border apron pixel ({bx},{by}) must not stay white");
        }
    }

    // 2. Bilinear interpolation produces smooth intermediate steps rather than duplicate nearest-neighbor pairs.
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
    assert!(diffs_small, "bilinear ramp must step smoothly");
    assert!(transitions >= 30, "bilinear ramp should produce smooth per-pixel transitions, got {transitions}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn rapid_consecutive_strokes_do_not_starve_static_tile_completion() {
    let mut world = WorldState::new(cid(), owner(0), "RapidStrokes".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [50.0, 50.0]], [1.0, 0.0, 0.0, 1.0]));
    let idx1 = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let scope_gen = Arc::new(AtomicU64::new(1));
    let view_gen = Arc::new(AtomicU64::new(1));
    let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
    let patches = Arc::new(std::sync::Mutex::new(DecodedPatchStore::new(1024 * 1024)));
    let split_cache = Arc::new(std::sync::Mutex::new(DynamicSplitCache::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let pool = pool::WorkerPool::start(pool::WorkerPoolConfig {
        threads: 1,
        scope_gen: Arc::clone(&scope_gen),
        view_gen: Arc::clone(&view_gen),
        media,
        patches,
        split_cache,
        disk_dir: None,
        disk_max_bytes: 0,
        compose_errors,
    });

    let tile = TileKey::new(77, 0, 0).unwrap();
    let mut dl = DirtyLog::default();
    let seq1 = dl.push_rect(tile.logical_rect());
    pool.sync_dirty_log(&dl, Some(&[tile.logical_rect()]));
    pool.set_active_tiles(BTreeSet::from([tile]));

    // Hold job at seq1 right after compose_world_tile completes, simulating an active stroke burst
    // mutating the scene while static composition is in-flight.
    let cancel_seq1 = Arc::new(AtomicBool::new(false));
    pool.set_test_hold_before_publish(Some((tile, seq1)));
    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleTarget(0),
        tile,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq1,
        hidden_layers: 0,
        scene: Arc::clone(&idx1),
        cancel: Arc::clone(&cancel_seq1),
        kind: pool::JobKind::Static,
    });
    assert!(pool.wait_for_test_hold_before_publish(tile, seq1, std::time::Duration::from_secs(3)), "worker must enter static compose and hit publish gate");

    // Incremental stroke burst lands on the exact same tile (`rects = Some(...)`) while seq1 is in-flight.
    append_stroke(&mut world, 0, make_brush_stroke(2, 0, 0, vec![[20.0, 20.0], [70.0, 70.0]], [0.0, 1.0, 0.0, 1.0]));
    let seq2 = dl.push_rect(tile.logical_rect());
    append_stroke(&mut world, 0, make_brush_stroke(3, 0, 0, vec![[30.0, 30.0], [80.0, 80.0]], [0.0, 0.0, 1.0, 1.0]));
    let seq3 = dl.push_rect(tile.logical_rect());
    let idx3 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    pool.sync_dirty_log(&dl, Some(&[tile.logical_rect()]));

    // 1. Incremental stroke burst must NOT abort in-flight static worker when scope_gen & layers_vis_gen match.
    assert!(!cancel_seq1.load(Ordering::Relaxed), "incremental sync_dirty_log(Some(rects)) must NOT cancel in-flight static job");

    // Release seq1 and verify it emits as a near-current completion rather than being dropped.
    pool.set_test_hold_before_publish(None);
    let mut got_seq1 = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        for done in pool.drain_completed() {
            if done.tile == tile && done.validated_seq == seq1 {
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
    assert!(done1.near_current, "seq1 completed after seq2/seq3 must be flagged near_current");
    assert!(pool.should_accept_completed(&done1, 1, 1, &dl), "Coordinator seam must accept near-current static completion");
    assert!(!pool.should_accept_completed(&done1, 2, 1, &dl), "scope_gen mismatch must reject");
    assert!(!pool.should_accept_completed(&done1, 1, 2, &dl), "layers_vis_gen mismatch must reject");

    // 2. Schedule follow-up at S_cur (seq3) and verify monotonic progression completes cleanly.
    pool.schedule_followup_static_tile(tile, done1.priority, 1, 1, seq3, 0, Arc::clone(&idx3));
    let mut got_seq3 = None;
    let deadline3 = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline3 {
        for done in pool.drain_completed() {
            if done.tile == tile && done.validated_seq == seq3 {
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
    assert!(!done3.near_current, "S_cur completion should not be near_current");
    assert!(seq2 < seq3);

    // 3. Verify layers_vis_gen change DOES cancel tracked in-flight static jobs.
    let cancel_lvg = Arc::new(AtomicBool::new(false));
    pool.register_test_inflight_cancel(tile, seq3, Arc::clone(&cancel_lvg));
    pool.set_layers_vis_gen(2);
    assert!(cancel_lvg.load(Ordering::Relaxed), "layers_vis_gen change must cancel in-flight static jobs");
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
    let split_cache = Arc::new(std::sync::Mutex::new(DynamicSplitCache::new(1024 * 1024)));
    let compose_errors = Arc::new(AtomicU64::new(0));
    let pool = pool::WorkerPool::start(pool::WorkerPoolConfig {
        threads: 1,
        scope_gen: Arc::clone(&scope_gen),
        view_gen: Arc::clone(&view_gen),
        media,
        patches,
        split_cache,
        disk_dir: None,
        disk_max_bytes: 0,
        compose_errors: Arc::clone(&compose_errors),
    });

    let tile_ok = TileKey::new(77, 0, 0).unwrap();
    let tile_fail = TileKey::new(77, 1, 0).unwrap();
    let mut dl = DirtyLog::default();
    let seq1 = dl.push_rect(tile_ok.logical_rect());
    let seq1b = dl.push_rect(tile_fail.logical_rect());
    pool.sync_dirty_log(&dl, Some(&[tile_ok.logical_rect(), tile_fail.logical_rect()]));
    pool.set_active_tiles(BTreeSet::from([tile_ok, tile_fail]));

    // 1. Transient failure (2 errors <= MAX_STATIC_COMPOSE_RETRIES=2): recovers on 3rd attempt cleanly.
    pool.inject_test_compose_failures(tile_ok, usize::from(pool::MAX_STATIC_COMPOSE_RETRIES));
    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleTarget(0),
        tile: tile_ok,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq1b,
        hidden_layers: 0,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::Static,
    });
    let mut recovered = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if pool.drain_completed().iter().any(|c| c.tile == tile_ok && c.validated_seq == seq1b) {
            recovered = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(recovered, "tile_ok must recover after bounded transient retries");
    assert_eq!(compose_errors.load(Ordering::Relaxed), u64::from(pool::MAX_STATIC_COMPOSE_RETRIES));
    assert!(pool.drain_failed_tiles().is_empty());
    assert!(pool.persistent_compose_error(tile_ok).is_none());
    assert!(!pool.is_tile_compose_exhausted(tile_ok, seq1b));
    assert!(seq1 < seq1b);

    // 2. Persistent failure (5 injected > 1 + 2 retries): stops at 3 attempts (no infinite loop) & surfaces error.
    pool.inject_test_compose_failures(tile_fail, 5);
    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleTarget(0),
        tile: tile_fail,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq1b,
        hidden_layers: 0,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::Static,
    });
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline2 {
        if pool.is_tile_compose_exhausted(tile_fail, seq1b) && pool.pending_count() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(pool.is_tile_compose_exhausted(tile_fail, seq1b), "persistent compose error must exhaust retries cleanly");
    assert_eq!(
        compose_errors.load(Ordering::Relaxed),
        u64::from(pool::MAX_STATIC_COMPOSE_RETRIES) + u64::from(pool::MAX_STATIC_COMPOSE_RETRIES) + 1,
        "must stop at 1 initial + MAX_STATIC_COMPOSE_RETRIES attempts"
    );
    assert!(pool.persistent_compose_error(tile_fail).is_some());
    assert_eq!(pool.drain_failed_tiles().len(), 1);

    // Re-enqueuing at the exact same exhausted seq must be ignored (zero infinite loop).
    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleTarget(0),
        tile: tile_fail,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq1b,
        hidden_layers: 0,
        scene: Arc::clone(&idx),
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::Static,
    });
    assert_eq!(pool.pending_count(), 0, "exhausted tile at same seq must not re-enqueue");

    // 3. A new edit touching `tile_fail` resets failure state and recovers cleanly.
    let seq2 = dl.push_rect(tile_fail.logical_rect());
    pool.sync_dirty_log(&dl, Some(&[tile_fail.logical_rect()]));
    pool.inject_test_compose_failures(tile_fail, 0);
    assert!(!pool.is_tile_compose_exhausted(tile_fail, seq2));
    pool.enqueue(pool::TileJob {
        priority: pool::JobPriority::VisibleTarget(0),
        tile: tile_fail,
        scope_gen: 1,
        view_gen: 1,
        validated_seq: seq2,
        hidden_layers: 0,
        scene: idx,
        cancel: Arc::new(AtomicBool::new(false)),
        kind: pool::JobKind::Static,
    });
    let mut healed = false;
    let deadline3 = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline3 {
        if pool.drain_completed().iter().any(|c| c.tile == tile_fail && c.validated_seq == seq2) {
            healed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(healed, "tile_fail must recover on new edit seq2");
    assert!(pool.persistent_compose_error(tile_fail).is_none());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn tl07_and_spp03_manager_protects_overview_lru_and_bumps_layers_vis_gen() {
    let mut world = WorldState::new(cid(), owner(0), "TL07-SPP03".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [120.0, 120.0]], [0.9, 0.1, 0.1, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    // Small CPU cache (6 tiles): enough for overview + a couple visible tiles so non-overview tiles rotate out.
    let small_budget = TileBudget { cpu_cache_bytes: 6 * TILE_RGBA_BYTES, ..TileBudget::conservative() };
    let mut mgr = WorldTileManager::new(small_budget, None);
    mgr.set_scope(ScopeKey::new(1, "https://tl07-cpu.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    let view = Viewport { camera: photocraft_scene::coordinates::home(cid()), width: 256, height: 256 };
    let vis_tile = TileKey::new(94, 0, 0).unwrap();
    // Schedule view while visible tile is missing (`missing_visible_count == 1`):
    // overview tiles must still be computed and protected from LRU eviction!
    mgr.schedule_view_interactive(&view, 94, &[vis_tile], &[], false);
    let overview = mgr.overview_tiles().clone();
    assert!(!overview.is_empty(), "overview pyramid must populate for valid viewport");
    assert!(overview.len() <= mgr.overview_pin_cap());
    let first_overview = *overview.iter().next().unwrap();

    // Populate the overview tile in CPU cache, then flood >6 non-overview tiles -> overview MUST survive LRU eviction!
    mgr.render_static_tile_blocking(first_overview, 0, &mut |_| Ok(None)).unwrap();
    for tx in 10..20_i128 {
        let non_overview = TileKey::new(94, tx, 99).unwrap();
        assert!(!mgr.is_overview_tile(non_overview));
        mgr.render_static_tile_blocking(non_overview, 0, &mut |_| Ok(None)).unwrap();
    }
    assert!(mgr.get_valid_cpu_tile(first_overview).is_some(), "pinned CPU overview tile must survive non-overview LRU pressure");

    // SPP-03: set_hidden_layers increments layers_vis_gen so in-flight results from old visibility are rejected.
    let vis_gen_before = mgr.layers_vis_gen();
    mgr.set_hidden_layers(1u8 << 0);
    assert!(mgr.layers_vis_gen() > vis_gen_before);
}

#[test]
fn set_hidden_layers_preserves_untouched_tiles_and_keeps_stale_affected_unretagged() {
    let mut world = WorldState::new(cid(), owner(0), "VisSkip".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [40.0, 40.0]], [1.0, 0.0, 0.0, 1.0]));
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://visskip.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    let touched = TileKey::new(94, 0, 0).unwrap();
    let untouched = TileKey::new(94, 10, 10).unwrap();
    mgr.render_static_tile_blocking(touched, 0, &mut |_| Ok(None)).unwrap();
    mgr.render_static_tile_blocking(untouched, 0, &mut |_| Ok(None)).unwrap();
    let old_gen = mgr.layers_vis_gen();

    mgr.set_hidden_layers(1u8 << 0);
    let new_gen = mgr.layers_vis_gen();
    assert!(new_gen > old_gen);

    // Untouched tile stays valid immediately without re-render.
    let got_untouched = mgr.get_valid_cpu_tile(untouched).expect("tile without objects on toggled layer must stay valid");
    assert_eq!(got_untouched.layers_vis_gen, new_gen);

    // Touched tile is NOT valid, yet remains in `cpu_cache` with its OLD `layers_vis_gen` (never re-tagged).
    assert!(mgr.get_valid_cpu_tile(touched).is_none(), "tile with stroke on toggled layer must be invalidated");
    let stale_touched = mgr.get_any_cpu_tile(touched).expect("affected tile should remain in cpu_cache as stale placeholder");
    assert_eq!(stale_touched.layers_vis_gen, old_gen, "stale affected tile must NOT be re-tagged to new layers_vis_gen");
}

#[test]
fn insert_cpu_tile_retains_live_handoff_until_tile_valid_at_current_seq() {
    let world = WorldState::new(cid(), owner(0), "HandoffRetain".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://handoff.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));

    let tile = TileKey::new(94, 0, 0).unwrap();
    let sid = StrokeId::new(&hex(900)).unwrap();
    let seq0 = mgr.edit_seq();
    mgr.record_live_handoff(tile, sid, seq0, Arc::new(vec![77u8; TILE_RGBA_BYTES]));
    assert!(mgr.live_handoff.contains_key(&tile));

    // Advance two dirty edits on `tile` so `seq1` is strictly greater than `seq0` yet NOT valid at `seq2`.
    let seq1 = mgr.dirty_log.push_rect(tile.logical_rect());
    let seq2 = mgr.dirty_log.push_rect(tile.logical_rect());
    let lvg = mgr.layers_vis_gen();
    mgr.insert_cpu_tile(
        tile,
        CachedCpuTile {
            rgba8: Arc::new(vec![10u8; TILE_RGBA_BYTES]),
            validated_seq: seq1,
            layers_vis_gen: lvg,
            pending_assets: 0,
            device_layers: 1,
            rendered_objects: 1,
        },
    );
    assert!(mgr.live_handoff.contains_key(&tile), "stale CPU completion seq1 < seq2 must NOT evict live_handoff");

    mgr.insert_cpu_tile(
        tile,
        CachedCpuTile {
            rgba8: Arc::new(vec![20u8; TILE_RGBA_BYTES]),
            validated_seq: seq2,
            layers_vis_gen: lvg,
            pending_assets: 0,
            device_layers: 1,
            rendered_objects: 1,
        },
    );
    assert!(!mgr.live_handoff.contains_key(&tile), "valid CPU completion at seq2 must retire live_handoff");
}

#[test]
fn cold_erase_over_lower_layer_marks_tile_provisional_and_blocks_handoff() {
    let mut world = WorldState::new(cid(), owner(0), "ColdEraseMgr".into()).unwrap();
    append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [60.0, 60.0]], [0.9, 0.1, 0.1, 1.0]));
    let mut top = make_brush_stroke(2, 0, 0, vec![[10.0, 10.0], [60.0, 60.0]], [0.1, 0.1, 0.9, 1.0]);
    top.layer = 1;
    append_stroke(&mut world, 0, top);
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://colderase.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    let tile = TileKey::new(94, 0, 0).unwrap();
    let base = mgr.render_static_tile_blocking(tile, 0, &mut |_| Ok(None)).unwrap();
    let mut erase = make_brush_stroke(3, 0, 0, vec![[20.0, 20.0], [50.0, 50.0]], [1.0, 1.0, 1.0, 1.0]);
    erase.layer = 1;
    erase.erase = true;
    let preview = SharedStroke { stroke: erase.clone(), device: dev(0), provenance: None, visible: true, created_revision: 50, changed_revision: 50 };
    let res = mgr.render_live_tiles_nonblocking(&[(tile, 0, false, None)], erase.id, 0, std::slice::from_ref(&preview), &mut |_| Ok(None)).unwrap();
    assert!(res[0].1.used_cold_split_fallback);
    assert_eq!(res[0].1.rgba8, *base.rgba8);
    assert!(mgr.is_live_tile_provisional(tile), "cold erase over lower layer must guard provisional_live_tiles");
    mgr.record_live_handoff(tile, erase.id, mgr.edit_seq(), Arc::new(res[0].1.rgba8.clone()));
    assert!(!mgr.live_handoff.contains_key(&tile), "cold erase provisional tile must not record into live_handoff");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn followup_static_tile_requires_active_tile_and_demotes_cold_coarse() {
    assert!(pool::JobPriority::ColdCoarse(0) < pool::JobPriority::VisibleTarget(0));
    assert!(pool::JobPriority::VisibleTarget(0) < pool::JobPriority::DeferredCoarse(0));
    assert!(pool::JobPriority::DeferredCoarse(0) < pool::JobPriority::Prefetch(0));

    let world = WorldState::new(cid(), owner(0), "Followup".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://followup.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));
    let offscreen = TileKey::new(94, 50, 50).unwrap();
    let seq = mgr.dirty_log.push_rect(offscreen.logical_rect());
    mgr.pool.sync_dirty_log(&mgr.dirty_log, Some(&[offscreen.logical_rect()]));
    mgr.pool.set_active_tiles(BTreeSet::new());
    mgr.pool.schedule_followup_static_tile(offscreen, pool::JobPriority::Prefetch(3), mgr.scope_gen(), 1, seq, 0, idx);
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
    assert!(ov94.len() <= OVERVIEW_PIN_CAP_DESKTOP);
    assert!(ov94.iter().all(|t| t.lod <= MAX_TILE_LOD));
    for ty in -1_i128..=0 {
        for tx in -1_i128..=0 {
            assert!(ov94.contains(&TileKey { lod: MAX_TILE_LOD, tx, ty }), "root LOD 97 quadrant ({tx},{ty}) must be pinned");
        }
    }
    let lod97_count = ov94.iter().filter(|t| t.lod == MAX_TILE_LOD).count();
    assert!(lod97_count > 4, "LOD 97 compact neighbor ring should extend beyond the 4 root quadrants (got {lod97_count})");

    let view95 = Viewport { camera: photocraft_scene::coordinates::target(cid(), Default::default(), 0, 0.5).unwrap(), width: 256, height: 256 };
    let ov95 = mgr.compute_overview_tiles(&view95, 95);
    assert!(ov95.len() <= OVERVIEW_PIN_CAP_DESKTOP);
    assert!(ov95.iter().all(|t| t.lod <= MAX_TILE_LOD));
    assert!(ov95.iter().any(|t| t.lod == 96), "target_lod=95 delta fallback must include LOD 96 without overflowing 97");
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
    assert!(!mgr.is_decode_failed(&h0), "oldest quarantined hash must evict once cap is exceeded");
    let newest = AssetHash::new(&format!("{:064x}", MAX_FAILED_DECODE_HASHES + 9)).unwrap();
    assert!(mgr.is_decode_failed(&newest));
    mgr.purge_scope();
    assert!(mgr.failed_decode_hashes.is_empty(), "purge_scope must clear failed_decode_hashes quarantine");
}

#[test]
fn trl05_register_media_frame_bumps_patch_assets_gen_and_evicts_pending_tiles() {
    let world = WorldState::new(cid(), owner(0), "TRL05-MediaEvict".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl05.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    let seq = mgr.edit_seq();
    let lvg = mgr.layers_vis_gen();
    let tile_pending = TileKey::new(94, 0, 0).unwrap();
    let tile_complete = TileKey::new(94, 1, 0).unwrap();
    mgr.insert_cpu_tile(
        tile_pending,
        CachedCpuTile {
            rgba8: Arc::new(vec![255u8; TILE_RGBA_BYTES]),
            validated_seq: seq,
            layers_vis_gen: lvg,
            pending_assets: 1,
            device_layers: 0,
            rendered_objects: 0,
        },
    );
    mgr.insert_cpu_tile(
        tile_complete,
        CachedCpuTile {
            rgba8: Arc::new(vec![255u8; TILE_RGBA_BYTES]),
            validated_seq: seq,
            layers_vis_gen: lvg,
            pending_assets: 0,
            device_layers: 0,
            rendered_objects: 0,
        },
    );
    mgr.insert_dynamic_tile(
        tile_pending,
        CachedDynamicTile { rgba8: Arc::new(vec![255u8; TILE_RGBA_BYTES]), validated_seq: seq, dynamic_sig: 42, request_gen: 1, pending_assets: 1 },
    );

    let gen_before = mgr.patch_assets_gen();
    let h = AssetHash::new(&format!("{:064x}", 501u128)).unwrap();
    mgr.register_media_frame(h, Arc::new(RgbaFrame { width: 1, height: 1, rgba: vec![255, 0, 0, 255] }));

    assert_eq!(mgr.patch_assets_gen(), gen_before + 1, "register_media_frame must bump patch_assets_gen");
    assert!(mgr.get_any_cpu_tile(tile_pending).is_none(), "pending_assets > 0 CPU tile must be evicted on register_media_frame");
    assert!(mgr.get_valid_dynamic_tile(tile_pending, 42).is_none(), "pending_assets > 0 dynamic tile must be evicted on register_media_frame");
    assert!(mgr.get_any_cpu_tile(tile_complete).is_some(), "complete pending_assets == 0 CPU tile must stay cached");
}

#[test]
fn trl09_compute_overview_tiles_pins_3x2_lod97_wide_pan_outside_root() {
    let world = WorldState::new(cid(), owner(0), "TRL09-WidePan".into()).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://trl09.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);

    // 0.50x 1606x988 viewport -> world span 3212x1976 centered at (5696, 4096) in depth-0 px:
    // x in [4090, 7302] -> LOD 97 (span 2048) tx in 1..=3 (3 tiles); y in [3108, 5084] -> ty in 1..=2 (2 tiles).
    let unit = photocraft_scene::coordinates::local_unit(0).unwrap();
    let center = photocraft_scene::Point { x: photocraft_scene::Wide(5696_i128 * unit), y: photocraft_scene::Wide(4096_i128 * unit) };
    let view = Viewport { camera: photocraft_scene::coordinates::target(cid(), center, 0, 0.5).unwrap(), width: 1606, height: 988 };
    let rect = viewport_world_rect(&view).unwrap();
    let (rx0, rx1, ry0, ry1) = tile_bounds_for_rect(rect, MAX_TILE_LOD);
    assert_eq!((rx1 - rx0 + 1, ry1 - ry0 + 1), (3, 2), "test viewport must span exactly 3x2 LOD 97 tiles");
    assert!(rx0 > 0 && ry0 > 0, "test viewport must lie outside [-2048, +2048]^2 root quadrants");

    let ov = mgr.compute_overview_tiles(&view, 95);
    assert!(ov.len() <= OVERVIEW_PIN_CAP_DESKTOP, "must stay within OVERVIEW_PIN_CAP_DESKTOP (16)");
    for ty in ry0..=ry1 {
        for tx in rx0..=rx1 {
            assert!(ov.contains(&TileKey { lod: MAX_TILE_LOD, tx, ty }), "covering LOD 97 tile ({tx},{ty}) must be pinned");
        }
    }
    let neighbor_ring_pinned = ov
        .iter()
        .any(|t| t.lod == MAX_TILE_LOD && (t.tx < rx0 || t.tx > rx1 || t.ty < ry0 || t.ty > ry1) && !(t.tx >= -1 && t.tx <= 0 && t.ty >= -1 && t.ty <= 0));
    assert!(neighbor_ring_pinned, "±1 neighbor ring around covering LOD 97 footprint should receive remaining pin slots");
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

    // 1. Live -> Review on identical (activation, account_hash, canvas) retains media/patch stores while bumping scope_gen.
    mgr.set_scope(review_a, Arc::clone(&idx_a));
    assert_ne!(mgr.scope_gen(), sg_live, "Live -> Review must still bump scope_gen");
    assert!(mgr.has_media_frame(&media_hash), "media_store must be retained on same-scope Review toggle");
    assert!(mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8), "patch_store must be retained on same-scope Review toggle");

    // 2. Review -> Live on identical (activation, account_hash, canvas) retains media/patch stores.
    mgr.set_scope(live_a, Arc::clone(&idx_a));
    assert!(mgr.has_media_frame(&media_hash));
    assert!(mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8));

    // 3. Canvas change purges both stores.
    let live_b = ScopeKey::new(1, "https://s02a.invalid", owner(0).as_str(), dev(0).as_str(), canvas_b, None);
    mgr.set_scope(live_b, Arc::clone(&idx_b));
    assert!(!mgr.has_media_frame(&media_hash), "canvas change must purge media_store");
    assert!(!mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8), "canvas change must purge patch_store");

    // 4. Account change purges both stores.
    seed_assets(&mut mgr);
    let live_b_other_acct = ScopeKey::new(1, "https://s02a.invalid", owner(1).as_str(), dev(1).as_str(), canvas_b, None);
    mgr.set_scope(live_b_other_acct, Arc::clone(&idx_b));
    assert!(!mgr.has_media_frame(&media_hash), "account change must purge media_store");
    assert!(!mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8), "account change must purge patch_store");

    // 5. Activation change purges both stores.
    seed_assets(&mut mgr);
    let live_b_other_act = ScopeKey::new(2, "https://s02a.invalid", owner(1).as_str(), dev(1).as_str(), canvas_b, None);
    mgr.set_scope(live_b_other_act, idx_b);
    assert!(!mgr.has_media_frame(&media_hash), "activation change must purge media_store");
    assert!(!mgr.has_patch_asset(&patch_hash, PatchAssetRole::Rgba8), "activation change must purge patch_store");
}
