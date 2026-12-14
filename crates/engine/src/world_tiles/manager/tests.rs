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
