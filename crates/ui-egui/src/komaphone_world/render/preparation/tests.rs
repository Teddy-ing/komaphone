use super::*;
use photocraft_engine::scene::{
    OwnerId, Srgba, Stroke, StrokeId,
    shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp},
};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

fn world(n: u128) -> Arc<WorldState> {
    let canvas = CanvasId::new(&format!("{n:032x}")).unwrap();
    let owner = OwnerId::new(&format!("{:032x}", n + 100)).unwrap();
    let mut world = WorldState::new(canvas, owner, "Synthetic projection".into()).unwrap();
    for revision in 1..=3 {
        let id = format!("{:032x}", revision + 1000);
        world
            .apply(&AcceptedOp {
                revision,
                op: WorldOp {
                    id: OpId::new(&id).unwrap(),
                    canvas,
                    author: owner,
                    device: DeviceId::new(&format!("{:032x}", n + 200)).unwrap(),
                    sequence: revision,
                    authority_epoch: 1,
                    action: Edit::AddStroke {
                        stroke: Stroke {
                            id: StrokeId::new(&id).unwrap(),
                            canvas,
                            owner,
                            revision: 0,
                            anchor: Default::default(),
                            points: vec![[revision as f64, 0.]],
                            width: 2.,
                            color: Srgba { rgba: [0., 0., 0., 1.] },
                            erase: false,
                            preserve_alpha: false,
                            brush: None,
                            samples: None,
                            layer: 0,
                        },
                    },
                },
            })
            .unwrap();
    }
    Arc::new(world)
}
fn key(world: &WorldState, activation: u64) -> Key {
    Key {
        scope: Scope {
            activation,
            canvas: world.canvas,
            account: Account { endpoint: "https://synthetic.invalid".into(), profile: world.owner, device: DeviceId::new(&format!("{:032x}", 900)).unwrap() },
        },
        revision: Revision::Live { canonical: world.revision, display: world.revision, pending: 0 },
    }
}
fn wait(worker: &Worker) -> Completed {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(result) = worker.take() {
            return result;
        }
        assert!(Instant::now() < until, "CPU projection did not complete");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn fixed_review_projection_ignores_later_arrivals_and_keeps_exact_history_cursor() {
    let source = world(1);
    let mut request_key = key(&source, 1);
    request_key.revision = Revision::Review { end: 2, position: 1 };
    let worker = Worker::start().unwrap();
    worker.request(request_key.clone(), source.clone()).unwrap();
    let projected = wait(&worker);
    assert_eq!(projected.key, request_key);
    let expected = source.replay_to(1).unwrap();
    assert_eq!(projected.result.unwrap().world(), &expected);
    let mut later = (*source).clone();
    later
        .apply(&AcceptedOp {
            revision: 4,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 1004)).unwrap(),
                canvas: later.canvas,
                author: later.owner,
                device: DeviceId::new(&format!("{:032x}", 201)).unwrap(),
                sequence: 4,
                authority_epoch: 1,
                action: Edit::SetStrokeVisible { stroke: StrokeId::new(&format!("{:032x}", 1001)).unwrap(), visible: false },
            },
        })
        .unwrap();
    // New current-world content changes no part of the frozen review cache key.
    worker.request(request_key.clone(), Arc::new(later)).unwrap();
    let again = wait(&worker);
    assert_eq!(again.key, request_key);
    assert_eq!(again.result.unwrap().world(), &expected);
    assert_eq!(source.revision, 3);
}

#[test]
fn account_switch_during_cpu_work_discards_stale_result_and_coalesces_pending_requests() {
    let first = world(1);
    let final_source = world(2);
    let (entered, observed) = mpsc::sync_channel(1);
    let (release, wait_release) = mpsc::sync_channel(1);
    let mut wait_release = Some(wait_release);
    let worker = Worker::start_with(move |_| {
        if let Some(wait_release) = wait_release.take() {
            entered.send(()).unwrap();
            wait_release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    })
    .unwrap();
    worker.request(key(&first, 1), first).unwrap();
    observed.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.invalidate();
    for activation in 2..=100 {
        worker.request(key(&final_source, activation), final_source.clone()).unwrap();
    }
    assert!(worker.take().is_none());
    let expected = key(&final_source, 100);
    release.send(()).unwrap();
    let result = wait(&worker);
    assert_eq!(result.key, expected);
    assert_eq!(result.result.unwrap().world(), &*final_source);
    assert!(worker.take().is_none());
}

#[test]
fn hostile_scope_and_future_review_requests_fail_without_publishing_foreign_art() {
    let source = world(1);
    let foreign = world(2);
    let worker = Worker::start().unwrap();
    worker.request(key(&foreign, 1), source.clone()).unwrap();
    assert!(wait(&worker).result.is_err());
    let mut future = key(&source, 1);
    future.revision = Revision::Review { end: 4, position: 4 };
    worker.request(future, source).unwrap();
    assert!(wait(&worker).result.is_err());
}

#[test]
fn busy_live_updates_publish_same_scope_progress_then_the_latest_projection() {
    let latest = world(1);
    let earlier = Arc::new(latest.replay_to(1).unwrap());
    let (entered, observed) = mpsc::sync_channel(1);
    let (release, wait_release) = mpsc::sync_channel(1);
    let worker = Worker::start_with(move |_| {
        entered.send(()).unwrap();
        wait_release.recv_timeout(Duration::from_secs(5)).unwrap();
    })
    .unwrap();
    let earlier_key = key(&earlier, 1);
    let latest_key = key(&latest, 1);
    worker.request(earlier_key.clone(), earlier).unwrap();
    observed.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.request(latest_key.clone(), latest.clone()).unwrap();
    release.send(()).unwrap();
    observed.recv_timeout(Duration::from_secs(5)).unwrap();
    let progress = wait(&worker);
    assert_eq!(progress.key, earlier_key);
    assert!(progress.key.may_show_before(&latest_key));
    assert_eq!(progress.result.unwrap().world().revision, 1);
    release.send(()).unwrap();
    let finished = wait(&worker);
    assert_eq!(finished.key, latest_key);
    assert_eq!(finished.result.unwrap().world(), &*latest);
}

#[test]
fn installed_review_and_quarantined_future_projection_cannot_masquerade_as_live_scene() {
    let latest = world(1);
    let earlier = latest.replay_to(1).unwrap();
    let live = key(&latest, 1);
    let mut historical = live.clone();
    historical.revision = Revision::Review { end: 2, position: 1 };
    let mut historical_next = live.clone();
    historical_next.revision = Revision::Review { end: 2, position: 2 };
    let mut historical_prev = live.clone();
    historical_prev.revision = Revision::Review { end: 2, position: 0 };
    let mut different_interval = live.clone();
    different_interval.revision = Revision::Review { end: 3, position: 2 };
    let mut presentation =
        super::super::Presentation { renderer: Some(WorldRenderer::new(&earlier).unwrap()), ready: Some(historical.clone()), ..Default::default() };
    assert!(presentation.can_render(&historical));
    assert!(presentation.can_render(&historical_next), "Forward same-interval review step must retain previous frame without white flash");
    presentation.ready = Some(historical_next.clone());
    assert!(presentation.can_render(&historical_prev), "Backward same-interval scrub must retain previous frame without white flash");
    assert!(!presentation.can_render(&different_interval), "Cross-interval review frames cannot masquerade across different end snapshots");
    assert!(!presentation.can_render(&live), "Leaving review must await a live projection");
    presentation.renderer = Some(WorldRenderer::new(&latest).unwrap());
    presentation.ready = Some(live.clone());
    let reduced = key(&earlier, 1);
    assert!(!presentation.can_render(&reduced), "A quarantined future projection must disappear");
    presentation.renderer = Some(WorldRenderer::new(&earlier).unwrap());
    presentation.ready = Some(reduced);
    assert!(presentation.can_render(&live), "Older same-scope live progress remains explicitly labelled while preparing");
}

#[test]
fn ack_with_identical_display_state_skips_rebuild_and_emits_zero_dirty_rects() {
    let source = world(1);
    let worker = Worker::start().unwrap();
    let mut pending_key = key(&source, 1);
    pending_key.revision = Revision::Live { canonical: 2, display: 3, pending: 1 };
    worker.request(pending_key.clone(), source.clone()).unwrap();
    let initial = wait(&worker);
    assert_eq!(initial.key, pending_key);
    assert!(initial.result.is_ok());
    assert!(initial.dirty_rects.is_none());

    // Server ACK transitions canonical 2->3 and pending 1->0 with identical display history.
    let mut acked_key = pending_key.clone();
    acked_key.revision = Revision::Live { canonical: 3, display: 3, pending: 0 };
    worker.request(acked_key.clone(), source.clone()).unwrap();
    let acked = wait(&worker);
    assert_eq!(acked.key, acked_key);
    assert_eq!(acked.dirty_rects, Some(Vec::new()), "identical ACK must not invalidate any tiles");
    assert_eq!(acked.result.unwrap().world(), &*source);
}

#[test]
fn ack_plus_peer_stroke_takes_incremental_path_while_conflicting_ack_rebuilds() {
    let base = world(1);
    let worker = Worker::start().unwrap();
    let mut pending_key = key(&base, 1);
    pending_key.revision = Revision::Live { canonical: 2, display: 3, pending: 1 };
    worker.request(pending_key.clone(), base.clone()).unwrap();
    let _ = wait(&worker);

    // 1. ACK + concurrent peer stroke on rev 4: prefix 1..=3 matches, so apply incrementally.
    let mut with_peer = (*base).clone();
    let peer_device = DeviceId::new(&format!("{:032x}", 301)).unwrap();
    with_peer
        .apply(&AcceptedOp {
            revision: 4,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 1004)).unwrap(),
                canvas: with_peer.canvas,
                author: with_peer.owner,
                device: peer_device,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke {
                    stroke: Stroke {
                        id: StrokeId::new(&format!("{:032x}", 1004)).unwrap(),
                        canvas: with_peer.canvas,
                        owner: with_peer.owner,
                        revision: 0,
                        anchor: Default::default(),
                        points: vec![[40., 40.], [60., 60.]],
                        width: 4.,
                        color: Srgba { rgba: [0., 0., 1., 1.] },
                        erase: false,
                        preserve_alpha: false,
                        brush: None,
                        samples: None,
                        layer: 0,
                    },
                },
            },
        })
        .unwrap();
    let with_peer = Arc::new(with_peer);
    let mut peer_key = pending_key.clone();
    peer_key.revision = Revision::Live { canonical: 4, display: 4, pending: 0 };
    worker.request(peer_key.clone(), with_peer.clone()).unwrap();
    let inc = wait(&worker);
    assert_eq!(inc.key, peer_key);
    assert!(inc.dirty_rects.as_ref().is_some_and(|rects| !rects.is_empty()), "matching prefix ACK + peer stroke must apply incrementally");
    assert_eq!(inc.result.unwrap().world(), &*with_peer);

    // 2. Conflicting/reordered history at the same display rev (op ID differs): MUST fall back to full rebuild.
    let mut diverged = with_peer.replay_to(2).unwrap();
    for (rev, op_num) in [(3u64, 9003u128), (4u64, 9004u128)] {
        let seq = diverged.next_sequence(peer_device).unwrap();
        diverged
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&format!("{op_num:032x}")).unwrap(),
                    canvas: diverged.canvas,
                    author: diverged.owner,
                    device: peer_device,
                    sequence: seq,
                    authority_epoch: 1,
                    action: Edit::AddStroke {
                        stroke: Stroke {
                            id: StrokeId::new(&format!("{op_num:032x}")).unwrap(),
                            canvas: diverged.canvas,
                            owner: diverged.owner,
                            revision: 0,
                            anchor: Default::default(),
                            points: vec![[-20., -20.]],
                            width: 4.,
                            color: Srgba { rgba: [1., 0., 0., 1.] },
                            erase: false,
                            preserve_alpha: false,
                            brush: None,
                            samples: None,
                            layer: 0,
                        },
                    },
                },
            })
            .unwrap();
    }
    let diverged = Arc::new(diverged);
    let mut conflict_key = pending_key;
    conflict_key.revision = Revision::Live { canonical: 4, display: 4, pending: 0 };
    // First re-install pending rev 4 from `with_peer` as pending=2 so next transition tests conflict check.
    let mut pending2_key = conflict_key.clone();
    pending2_key.revision = Revision::Live { canonical: 2, display: 4, pending: 2 };
    worker.request(pending2_key, with_peer).unwrap();
    let _ = wait(&worker);
    worker.request(conflict_key.clone(), diverged.clone()).unwrap();
    let rebuilt = wait(&worker);
    assert_eq!(rebuilt.key, conflict_key);
    let rects = rebuilt.dirty_rects.expect("diverged op IDs on ACK must emit targeted dirty rects when <= 256 items");
    assert!(!rects.is_empty(), "targeted diverged dirty rects must cover changed strokes");
    let new_stroke_rect = photocraft_engine::scene::spatial::stroke_world_rect(&diverged.strokes.values().last().unwrap().stroke).unwrap();
    assert!(rects.iter().any(|r| r.intersects(&new_stroke_rect)), "targeted diverged dirty rects must intersect new diverged stroke at [-20, -20]");
    assert_eq!(rebuilt.result.unwrap().world(), &*diverged);
}

#[test]
fn dirty_rects_merge_preserves_none_and_coalesces_above_256() {
    let r1 = WorldRect::new(0, 0, 10, 10);
    let r2 = WorldRect::new(20, 20, 30, 30);
    assert_eq!(merge_dirty_rects(None, Some(vec![r1])), None);
    assert_eq!(merge_dirty_rects(Some(vec![r1]), None), None);
    assert_eq!(merge_dirty_rects(None, None), None);
    assert_eq!(merge_dirty_rects(Some(vec![r1]), Some(vec![r1, r2])), Some(vec![r1, r2]));

    let many: Vec<WorldRect> = (0..=256).map(|i| WorldRect::new(i * 10, 0, i * 10 + 5, 5)).collect();
    assert_eq!(merge_dirty_rects(Some(vec![]), Some(many)), None, ">256 distinct dirty rects must coalesce to None");

    // Verify Worker mailbox merges unconsumed dirty_rects when R2 overwrites unconsumed R1.
    let mut base = (*world(1)).clone();
    let s3 = Arc::new(base.clone());
    let dev = DeviceId::new(&format!("{:032x}", 201)).unwrap();
    let mut push_stroke = |rev: u64, x: f64| {
        let seq = base.next_sequence(dev).unwrap();
        let id = format!("{:032x}", 5000 + rev);
        base.apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&id).unwrap(),
                canvas: base.canvas,
                author: base.owner,
                device: dev,
                sequence: seq,
                authority_epoch: 1,
                action: Edit::AddStroke {
                    stroke: Stroke {
                        id: StrokeId::new(&id).unwrap(),
                        canvas: base.canvas,
                        owner: base.owner,
                        revision: 0,
                        anchor: Default::default(),
                        points: vec![[x, 0.0]],
                        width: 4.0,
                        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                        erase: false,
                        preserve_alpha: false,
                        brush: None,
                        samples: None,
                        layer: 0,
                    },
                },
            },
        })
        .unwrap();
        Arc::new(base.clone())
    };
    let s4 = push_stroke(4, 200.0);
    let s5 = push_stroke(5, -200.0);

    let (step_tx, step_rx) = mpsc::sync_channel(4);
    let (go_tx, go_rx) = mpsc::sync_channel(4);
    let worker = Worker::start_with(move |k| {
        let _ = step_tx.send(k.clone());
        let _ = go_rx.recv_timeout(Duration::from_secs(5));
    })
    .unwrap();
    // 1. Seed worker cache at rev 3 (dirty_rects = None).
    worker.request(key(&s3, 1), s3).unwrap();
    step_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    go_tx.send(()).unwrap();
    let init = wait(&worker);
    assert!(init.dirty_rects.is_none());

    // 2. Request rev 4 (R1), let it complete into mailbox WITHOUT calling take(), then request rev 5 (R2).
    worker.request(key(&s4, 1), s4).unwrap();
    step_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    go_tx.send(()).unwrap();
    // Wait until rev 4 result sits in mailbox.
    let deadline = Instant::now() + Duration::from_secs(5);
    while lock(&worker.shared).result.is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    worker.request(key(&s5, 1), s5).unwrap();
    step_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    go_tx.send(()).unwrap();

    // Wait for rev 5 to overwrite mailbox.result; R1's dirty rect MUST be preserved alongside R2!
    let merged = loop {
        let done = lock(&worker.shared).result.as_ref().is_some_and(|c| c.key.revision == Revision::Live { canonical: 5, display: 5, pending: 0 });
        if done {
            break worker.take().unwrap();
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    };
    let rects = merged.dirty_rects.expect("incremental R1+R2 merge must keep bounded dirty_rects");
    assert!(rects.len() >= 2, "expected merged dirty_rects from both rev 4 and rev 5, got {}", rects.len());
}

#[test]
fn worker_take_runs_before_request_and_retains_non_may_show_before_dirty_rects() {
    use photocraft_engine::world_tiles::{ScopeKey, TileBudget, WorldTileManager};

    let s3 = world(1);
    let mut s4_state = (*s3).clone();
    let dev = DeviceId::new(&format!("{:032x}", 201)).unwrap();
    let seq = s4_state.next_sequence(dev).unwrap();
    s4_state
        .apply(&AcceptedOp {
            revision: 4,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 6004)).unwrap(),
                canvas: s4_state.canvas,
                author: s4_state.owner,
                device: dev,
                sequence: seq,
                authority_epoch: 1,
                action: Edit::AddStroke {
                    stroke: Stroke {
                        id: StrokeId::new(&format!("{:032x}", 6004)).unwrap(),
                        canvas: s4_state.canvas,
                        owner: s4_state.owner,
                        revision: 0,
                        anchor: Default::default(),
                        points: vec![[320.0, 120.0]],
                        width: 6.0,
                        color: Srgba { rgba: [0.2, 0.4, 0.8, 1.0] },
                        erase: false,
                        preserve_alpha: false,
                        brush: None,
                        samples: None,
                        layer: 0,
                    },
                },
            },
        })
        .unwrap();
    let s4 = Arc::new(s4_state);

    let worker = Worker::start().unwrap();
    let k3 = key(&s3, 1);
    let mut k_rev_old = k3.clone();
    k_rev_old.revision = Revision::Review { end: 3, position: 2 };
    let mut k_rev_new = k3.clone();
    k_rev_new.revision = Revision::Review { end: 4, position: 3 };

    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let mut pres = super::super::Presentation { worker: Some(worker), ..Default::default() };

    // Seed initial review projection at end=3, pos=2 and attach tile manager.
    pres.request_if_needed(&k_rev_old, || s3.clone()).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while pres.ready.as_ref() != Some(&k_rev_old) {
        assert!(Instant::now() < until);
        pres.poll_worker(&k_rev_old);
        std::thread::sleep(Duration::from_millis(1));
    }
    let sk = ScopeKey::new(1, "https://synthetic.invalid", s3.owner.as_str(), k3.scope.account.device.as_str(), s3.canvas, Some(3));
    mgr.set_scope(sk, Arc::clone(pres.renderer.as_ref().unwrap().index()));
    pres.tile_manager = Some(mgr);

    // Worker completes a Live rev-3 result while UI switches to Review end=4 (non-`may_show_before`).
    let mut k_live3 = k3.clone();
    k_live3.revision = Revision::Live { canonical: 3, display: 3, pending: 0 };
    pres.worker.as_ref().unwrap().request(k_live3.clone(), s3.clone()).unwrap();
    while lock(&pres.worker.as_ref().unwrap().shared).result.is_none() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }

    // Call poll_worker BEFORE request_if_needed for a same-scope non-`may_show_before` target (k_rev_new):
    // it must absorb the completed result's dirty metadata into pending_dirty_rects (None here),
    // NOT install the non-may_show_before renderer, and THEN request k_rev_new.
    pres.poll_worker(&k_rev_new);
    assert_eq!(pres.ready.as_ref(), Some(&k_rev_old), "non-may_show_before result must not overwrite ready");
    assert_eq!(pres.pending_dirty_rects, Some(None), "valid dirty metadata from non-may_show_before result must be retained");
    pres.request_if_needed(&k_rev_new, || s4.clone()).unwrap();
    assert_eq!(pres.key.as_ref(), Some(&k_rev_new));

    // Wait for k_rev_new (Review end=4): because scope review_end changed (3 -> 4), set_scope consumes & clears pending_dirty_rects.
    while pres.ready.as_ref() != Some(&k_rev_new) {
        assert!(Instant::now() < until);
        pres.poll_worker(&k_rev_new);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(pres.pending_dirty_rects.is_none(), "pending_dirty_rects must drain once consumed by tile_manager");

    // Also verify when tile_manager is None (unconsumed), dirty_rects are retained across poll_worker until consumed!
    let mut pres2 = super::super::Presentation { worker: Some(Worker::start().unwrap()), ..Default::default() };
    pres2.request_if_needed(&k3, || s3.clone()).unwrap();
    while pres2.ready.as_ref() != Some(&k3) {
        assert!(Instant::now() < until);
        pres2.poll_worker(&k3);
        std::thread::sleep(Duration::from_millis(1));
    }
    let k4 = key(&s4, 1);
    pres2.poll_worker(&k4);
    pres2.request_if_needed(&k4, || s4.clone()).unwrap();
    while pres2.ready.as_ref() != Some(&k4) {
        assert!(Instant::now() < until);
        pres2.poll_worker(&k4);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        pres2.pending_dirty_rects.as_ref().is_some_and(|d| d.as_ref().is_some_and(|v| !v.is_empty())),
        "unconsumed dirty rects must be retained when no tile_manager has consumed them yet"
    );
}

#[test]
fn same_history_prefix_false_emits_exact_targeted_dirty_rects_and_coalesces_over_256() {
    let base = world(1);
    let peer_dev = DeviceId::new(&format!("{:032x}", 301)).unwrap();

    // 1. Old state has pending local stroke at rev 4 at [500, 500].
    let mut old_state = (*base).clone();
    let local_dev = DeviceId::new(&format!("{:032x}", 200)).unwrap();
    let s_old = Stroke {
        id: StrokeId::new(&format!("{:032x}", 7004)).unwrap(),
        canvas: old_state.canvas,
        owner: old_state.owner,
        revision: 0,
        anchor: Default::default(),
        points: vec![[500.0, 500.0]],
        width: 8.0,
        color: Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    let old_rect = photocraft_engine::scene::spatial::stroke_world_rect(&s_old).unwrap();
    let seq_local = old_state.next_sequence(local_dev).unwrap();
    old_state
        .apply(&AcceptedOp {
            revision: 4,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 7004)).unwrap(),
                canvas: old_state.canvas,
                author: old_state.owner,
                device: local_dev,
                sequence: seq_local,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: s_old },
            },
        })
        .unwrap();

    // New state diverges at rev 4 (peer stroke at [-600, -600] interleaved before local stroke at rev 5).
    let mut new_state = (*base).clone();
    let s_peer = Stroke {
        id: StrokeId::new(&format!("{:032x}", 7104)).unwrap(),
        canvas: new_state.canvas,
        owner: new_state.owner,
        revision: 0,
        anchor: Default::default(),
        points: vec![[-600.0, -600.0]],
        width: 8.0,
        color: Srgba { rgba: [0.8, 0.2, 0.1, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    let peer_rect = photocraft_engine::scene::spatial::stroke_world_rect(&s_peer).unwrap();
    let seq_peer = new_state.next_sequence(peer_dev).unwrap();
    new_state
        .apply(&AcceptedOp {
            revision: 4,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 7104)).unwrap(),
                canvas: new_state.canvas,
                author: new_state.owner,
                device: peer_dev,
                sequence: seq_peer,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: s_peer },
            },
        })
        .unwrap();
    let s_new_local = Stroke {
        id: StrokeId::new(&format!("{:032x}", 7004)).unwrap(),
        canvas: new_state.canvas,
        owner: new_state.owner,
        revision: 0,
        anchor: Default::default(),
        points: vec![[500.0, 500.0]],
        width: 8.0,
        color: Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    let seq_local2 = new_state.next_sequence(local_dev).unwrap();
    new_state
        .apply(&AcceptedOp {
            revision: 5,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 7004)).unwrap(),
                canvas: new_state.canvas,
                author: new_state.owner,
                device: local_dev,
                sequence: seq_local2,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: s_new_local },
            },
        })
        .unwrap();

    let unrelated_rect = WorldRect::new(0, 0, 10, 10);
    let diff = compute_diverged_dirty_rects(&old_state, &new_state).expect("small diverged diff must produce targeted rects");
    assert!(diff.iter().any(|r| r.intersects(&old_rect)));
    assert!(diff.iter().any(|r| r.intersects(&peer_rect)));
    assert!(!diff.iter().any(|r| r.intersects(&unrelated_rect)), "unrelated origin tiles must stay clean");

    // 2. Rollback (`new.revision < old.revision`): rev 4 removed -> emits old_rect.
    let rollback_diff = compute_diverged_dirty_rects(&old_state, &base).expect("rollback must emit removed stroke rect");
    assert_eq!(rollback_diff, vec![old_rect]);

    // 3. >256 diverged items must coalesce to None.
    let mut big = (*base).clone();
    for i in 0..260u128 {
        let rev = big.revision + 1;
        let seq = big.next_sequence(peer_dev).unwrap();
        let id = format!("{:032x}", 80_000 + i);
        big.apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&id).unwrap(),
                canvas: big.canvas,
                author: big.owner,
                device: peer_dev,
                sequence: seq,
                authority_epoch: 1,
                action: Edit::AddStroke {
                    stroke: Stroke {
                        id: StrokeId::new(&id).unwrap(),
                        canvas: big.canvas,
                        owner: big.owner,
                        revision: 0,
                        anchor: Default::default(),
                        points: vec![[(i % 16) as f64 * 50.0, (i / 16) as f64 * 50.0]],
                        width: 4.0,
                        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                        erase: false,
                        preserve_alpha: false,
                        brush: None,
                        samples: None,
                        layer: 0,
                    },
                },
            },
        })
        .unwrap();
    }
    assert_eq!(compute_diverged_dirty_rects(&old_state, &big), None, ">256 diverged items must coalesce to None");
}

#[test]
fn optimistic_add_patch_with_pre_minted_op_id_satisfies_same_history_prefix() {
    use photocraft_engine::scene::shared::media::AssetHash;
    use photocraft_engine::scene::shared::{AcceptedOp, DeviceId, Edit, PatchId, PatchKind, RasterPatch, WorldOp};
    use photocraft_engine::scene::{CanvasId, OwnerId, Srgba};

    let canvas = CanvasId::new(&format!("{:032x}", 9101u128)).unwrap();
    let author = OwnerId::new(&format!("{:032x}", 9102u128)).unwrap();
    let local_dev = DeviceId::new(&format!("{:032x}", 9103u128)).unwrap();
    let base = Arc::new(WorldState::new(canvas, author, "CST-02 Prefix".into()).unwrap());
    let pre_minted = photocraft_engine::worlds::new_op_id().unwrap();
    let patch = RasterPatch {
        id: PatchId::new(&format!("{:032x}", 9001u128)).unwrap(),
        canvas: base.canvas,
        owner: base.owner,
        layer: 0,
        preserve_alpha: false,
        anchor: Default::default(),
        offset: [0.0, 0.0],
        width: 64.0,
        height: 64.0,
        pixel_w: 64,
        pixel_h: 64,
        kind: PatchKind::Fill {
            color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
            mask_asset: AssetHash::new(&format!("{:064x}", 9002u128)).unwrap(),
            mask_byte_len: 128,
        },
    };

    // Optimistic display applies the pre-minted `OpId` (`old_pending = 1`).
    let mut optimistic = (*base).clone();
    let seq = optimistic.next_sequence(local_dev).unwrap();
    let op = WorldOp {
        id: pre_minted,
        canvas: base.canvas,
        author: base.owner,
        device: local_dev,
        sequence: seq,
        authority_epoch: 1,
        action: Edit::AddPatch { patch: Box::new(patch) },
    };
    optimistic.apply(&AcceptedOp { revision: 1, op: op.clone() }).unwrap();

    // Worker/server `Event::State` commits with the exact same pre-minted `OpId` (`pending = 0`).
    let mut committed = (*base).clone();
    committed.apply(&AcceptedOp { revision: 1, op }).unwrap();

    assert!(
        same_history_prefix(&optimistic, &committed, 1, 1),
        "matching pre-minted OpId between optimistic display and worker Event::State must take incremental path instead of WorldRenderer::new rebuild"
    );
}

#[test]
fn s04b_peer_interleaved_optimistic_shift_reconciles_incrementally_and_preserves_unaffected_tiles() {
    use photocraft_engine::scene::spatial::{TileKey, select_target_lod, stroke_world_rect};
    use photocraft_engine::scene::{RegionKey, Viewport};
    use photocraft_engine::world_tiles::{ScopeKey, TileBudget, WorldTileManager};

    let mut base = (*world(1)).clone();
    let local_dev = DeviceId::new(&format!("{:032x}", 201)).unwrap();
    let peer_dev = DeviceId::new(&format!("{:032x}", 301)).unwrap();

    // Seed an unrelated far-away stroke in tile (4, 4) plus tiny depth-1 marks so summary pyramid is populated.
    let far_stroke = Stroke {
        id: StrokeId::new(&format!("{:032x}", 9200u128)).unwrap(),
        canvas: base.canvas,
        owner: base.owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[1100.0, 1100.0], [1120.0, 1120.0]],
        width: 8.0,
        color: Srgba { rgba: [0.2, 0.7, 0.2, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    let seq = base.next_sequence(local_dev).unwrap();
    base.apply(&AcceptedOp {
        revision: base.revision + 1,
        op: WorldOp {
            id: OpId::new(&format!("{:032x}", 9200u128)).unwrap(),
            canvas: base.canvas,
            author: base.owner,
            device: local_dev,
            sequence: seq,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: far_stroke },
        },
    })
    .unwrap();
    let tiny_stroke = Stroke {
        id: StrokeId::new(&format!("{:032x}", 9201u128)).unwrap(),
        canvas: base.canvas,
        owner: base.owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[1140.0, 1140.0], [1140.25, 1140.0]],
        width: 0.25,
        color: Srgba { rgba: [0.9, 0.5, 0.1, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    let seq2 = base.next_sequence(local_dev).unwrap();
    base.apply(&AcceptedOp {
        revision: base.revision + 1,
        op: WorldOp {
            id: OpId::new(&format!("{:032x}", 9201u128)).unwrap(),
            canvas: base.canvas,
            author: base.owner,
            device: local_dev,
            sequence: seq2,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: tiny_stroke },
        },
    })
    .unwrap();

    // Optimistic display has local stroke at rev R+1 in tile (0, 0).
    let local_stroke = Stroke {
        id: StrokeId::new(&format!("{:032x}", 9202u128)).unwrap(),
        canvas: base.canvas,
        owner: base.owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[40.0, 40.0], [80.0, 40.0]],
        width: 10.0,
        color: Srgba { rgba: [0.1, 0.2, 0.9, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    let local_rect = stroke_world_rect(&local_stroke).unwrap();
    let mut old_display = base.clone();
    let local_seq = old_display.next_sequence(local_dev).unwrap();
    let local_op = WorldOp {
        id: OpId::new(&format!("{:032x}", 9202u128)).unwrap(),
        canvas: base.canvas,
        author: base.owner,
        device: local_dev,
        sequence: local_seq,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: local_stroke },
    };
    old_display.apply(&AcceptedOp { revision: old_display.revision + 1, op: local_op.clone() }).unwrap();

    // Server interleaves a peer stroke at rev R+1 in tile (-2, -2) and shifts local stroke to rev R+2!
    let peer_stroke = Stroke {
        id: StrokeId::new(&format!("{:032x}", 9203u128)).unwrap(),
        canvas: base.canvas,
        owner: base.owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[-400.0, -400.0], [-360.0, -400.0]],
        width: 10.0,
        color: Srgba { rgba: [0.9, 0.1, 0.1, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    let peer_rect = stroke_world_rect(&peer_stroke).unwrap();
    let mut new_display = base;
    let peer_seq = new_display.next_sequence(peer_dev).unwrap();
    new_display
        .apply(&AcceptedOp {
            revision: new_display.revision + 1,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 9203u128)).unwrap(),
                canvas: new_display.canvas,
                author: new_display.owner,
                device: peer_dev,
                sequence: peer_seq,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: peer_stroke },
            },
        })
        .unwrap();
    new_display.apply(&AcceptedOp { revision: new_display.revision + 1, op: local_op }).unwrap();

    let old_arc = Arc::new(old_display);
    let new_arc = Arc::new(new_display);
    let mut old_key = key(&old_arc, 1);
    old_key.revision = Revision::Live { canonical: old_arc.revision - 1, display: old_arc.revision, pending: 1 };
    let mut new_key = key(&new_arc, 1);
    new_key.revision = Revision::Live { canonical: new_arc.revision - 1, display: new_arc.revision, pending: 1 };

    let mut cached: Option<(Key, WorldRenderer)> = None;
    let (init_res, init_dirty) = prepare_incremental(&Request { key: old_key, source: Arc::clone(&old_arc) }, &mut cached);
    let init_renderer = init_res.unwrap();
    assert!(init_dirty.is_none());

    // Populate WorldTileManager with affected tile (0,0) and unaffected far tile (4,4).
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    let scope = ScopeKey::new(1, "https://synthetic.invalid", old_arc.owner.as_str(), new_key.scope.account.device.as_str(), old_arc.canvas, None);
    mgr.set_scope(scope, Arc::clone(init_renderer.index()));
    let view = Viewport { camera: coordinates::home(old_arc.canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let t_local = TileKey::new(lod, 0, 0).unwrap();
    let t_far = TileKey::new(lod, 4, 4).unwrap();
    mgr.render_static_tile_blocking(t_local, 0, &mut |_| Ok(None)).unwrap();
    mgr.render_static_tile_blocking(t_far, 0, &mut |_| Ok(None)).unwrap();

    // Diverged peer-interleaved update MUST reconcile incrementally with targeted dirty rects!
    let (rec_res, rec_dirty) = prepare_incremental(&Request { key: new_key, source: Arc::clone(&new_arc) }, &mut cached);
    let rec_renderer = rec_res.unwrap();
    let dirty_rects = rec_dirty.expect("peer-interleaved optimistic shift must return targeted dirty rects");
    assert_eq!(dirty_rects.len(), 2, "expected deduplicated dirty rects for shifted local + peer stroke only: {dirty_rects:?}");
    assert!(dirty_rects.iter().any(|r| r.intersects(&local_rect)));
    assert!(dirty_rects.iter().any(|r| r.intersects(&peer_rect)));

    // Updating WorldTileManager preserves unaffected far tile (4,4) while invalidating (0,0)!
    mgr.update_scene(Arc::clone(rec_renderer.index()), Some(&dirty_rects));
    assert!(mgr.get_valid_cpu_tile(t_local).is_none(), "tile touched by shifted stroke must invalidate");
    assert!(mgr.get_valid_cpu_tile(t_far).is_some(), "unaffected far tile must stay warm and valid");

    // Verify reconciled index matches fresh WorldRenderer::new on queries & summary pyramid!
    let fresh = WorldRenderer::new(&new_arc).unwrap();
    for tile in [t_local, t_far, TileKey::new(lod, -2, -2).unwrap(), TileKey::new(lod + 3, 0, 0).unwrap()] {
        let q_rec = rec_renderer.index().query_tile(tile);
        let q_fresh = fresh.index().query_tile(tile);
        assert_eq!(q_rec.direct, q_fresh.direct, "direct query diverged on {tile:?}");
        assert_eq!(q_rec.summaries.len(), q_fresh.summaries.len(), "summary count diverged on {tile:?}");
        assert_eq!(
            rec_renderer.index().tile_content_hash(tile, &q_rec),
            fresh.index().tile_content_hash(tile, &q_fresh),
            "tile content hash diverged on {tile:?}"
        );
    }
}
