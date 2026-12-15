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

    let newer = CachedCpuTile { rgba8: Arc::new(vec![11u8; TILE_RGBA_BYTES]), validated_seq: 5, pending_assets: 0, device_layers: 1, rendered_objects: 1 };
    let older = CachedCpuTile { rgba8: Arc::new(vec![22u8; TILE_RGBA_BYTES]), validated_seq: 3, pending_assets: 0, device_layers: 1, rendered_objects: 1 };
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
    for px in dark_parent.chunks_exact_mut(4) {
        px.copy_from_slice(&[20, 30, 40, 255]);
    }
    let mut child_buf = vec![0u8; TILE_RGBA_BYTES];
    for px in child_buf.chunks_exact_mut(4) {
        px.copy_from_slice(&[80, 90, 100, 255]);
    }
    mgr.insert_cpu_tile(parent, CachedCpuTile { rgba8: Arc::new(dark_parent), validated_seq: 5, pending_assets: 0, device_layers: 0, rendered_objects: 1 });
    mgr.insert_cpu_tile(first_child, CachedCpuTile { rgba8: Arc::new(child_buf), validated_seq: 9, pending_assets: 0, device_layers: 0, rendered_objects: 1 });

    let synth = mgr.synthesize_fallback_rgba8(target).expect("must synthesize from full coarse ancestor");
    // Every single pixel (including the 3/4 outside first_child) must be non-white!
    let white_pixels = synth.chunks_exact(4).filter(|p| *p == [255, 255, 255, 255]).count();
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
    mgr.insert_cpu_tile(coarse, CachedCpuTile { rgba8: Arc::new(coarse_buf), validated_seq: 1, pending_assets: 0, device_layers: 0, rendered_objects: 1 });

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
