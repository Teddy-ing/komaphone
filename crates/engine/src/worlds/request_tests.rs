use super::*;
use photocraft_room_client::world_worker::WorldWorker;
use photocraft_scene::{
    RegionKey, Srgba, Stroke, StrokeId,
    shared::{AcceptedOp, Edit, OpId, WorldOp},
};

#[test]
fn newer_world_presence_is_forwarded_while_older_publication_is_pending_and_1000_rapid_calls_never_busy() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::new();
    session.worlds.worker = Some(WorldWorker::start(root.path().join("world.db"), None).unwrap());
    let canvas = CanvasId::new("00000000000000000000000000000001").unwrap();
    let presence = |x| wire::Action::Presence {
        canvas,
        epoch: 1,
        camera: photocraft_scene::coordinates::home(canvas),
        preview: vec![[x, 0.0]],
        cursor: None,
        stroke: None,
    };
    let old = session.world_request(presence(0.0)).unwrap();
    let latest = session.world_request(presence(20.0)).unwrap();
    assert_ne!(old, latest, "A newer gesture must reach the worker before the old response arrives");
    assert!(session.worlds.requests.is_empty(), "Presence must bypass durable 128-entry requests map");
    assert_eq!(session.worlds.requests_pending(), 0);
    assert_eq!(session.worlds.presence_requests_pending(), 2);

    // 1,000 rapid Presence calls must never return Busy or block durable requests!
    let mut prev = latest;
    for i in 1..=1000 {
        let seq = session.set_presence(presence(f64::from(i))).unwrap();
        assert_ne!(seq, prev);
        prev = seq;
    }
    assert!(session.worlds.requests.is_empty());
    assert!(session.worlds.presence_requests_pending() <= MAX_PRESENCE_REQUESTS);
    // Durable request still succeeds immediately without hitting the 32-slot command cap or 128-request cap.
    let list_seq = session.world_request(wire::Action::List { after: None, limit: wire::MAX_PAGE }).unwrap();
    assert!(session.worlds.requests.contains_key(&list_seq));
    assert_eq!(session.worlds.requests_pending(), 1);

    // Read-only Peers polling still coalesces cleanly.
    let peers = session.world_request(wire::Action::Peers { canvas }).unwrap();
    assert_eq!(session.world_request(wire::Action::Peers { canvas }).unwrap(), peers);
    assert_eq!(session.worlds.requests.len(), 2);
}

#[test]
fn late_peers_response_for_evicted_presence_sequence_does_not_raise_mismatch_error() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::new();
    session.worlds.worker = Some(WorldWorker::start(root.path().join("world.db"), None).unwrap());
    let canvas = CanvasId::new("0000000000000000000000000000000c").unwrap();
    let owner = OwnerId::new("0000000000000000000000000000000d").unwrap();
    let peer_dev = DeviceId::new("0000000000000000000000000000000e").unwrap();
    session.worlds.selected = Some(canvas);

    let presence = |x| wire::Action::Presence {
        canvas,
        epoch: 1,
        camera: photocraft_scene::coordinates::home(canvas),
        preview: vec![[x, 0.0]],
        cursor: None,
        stroke: None,
    };
    let seq_1 = session.set_presence(presence(0.0)).unwrap();
    for i in 1..=(MAX_PRESENCE_REQUESTS + 10) {
        session.set_presence(presence(i as f64)).unwrap();
    }
    assert!(session.worlds.evicted_presence_seq >= seq_1);

    // Late Response::Peers for evicted `seq_1` must not trigger "Service response does not match its canvas request".
    let stale_peer = wire::Peer {
        profile: owner,
        device: peer_dev,
        camera: photocraft_scene::coordinates::home(canvas),
        preview: vec![],
        cursor: None,
        stroke: None,
        expires_at_ms: 2000,
    };
    session.world_event(photocraft_room_client::world_worker::Event::Response { sequence: seq_1, response: wire::Response::Peers { peers: vec![stale_peer] } });
    assert!(session.worlds.error.is_none());
    assert!(session.worlds.peers.is_empty(), "evicted stale peers reply must not overwrite newer state");

    // Non-Peers response for an evicted presence sequence still fails validation strictly.
    session.world_event(photocraft_room_client::world_worker::Event::Response { sequence: seq_1, response: wire::Response::Done });
    assert!(session.worlds.error.is_some());

    // After clear_private/Event::Stopped, `evicted_presence_seq` resets so untracked Peers fail strictly again.
    session.world_event(photocraft_room_client::world_worker::Event::Stopped { message: String::new() });
    session.worlds.error = None;
    session.world_event(photocraft_room_client::world_worker::Event::Response { sequence: seq_1, response: wire::Response::Peers { peers: vec![] } });
    assert!(session.worlds.error.is_some());
}

#[test]
fn stopped_worker_surfaces_error_clears_busy_state_and_preserves_active_canvas() {
    let canvas = CanvasId::new("00000000000000000000000000000004").unwrap();
    let owner = OwnerId::new("00000000000000000000000000000005").unwrap();
    let device = DeviceId::new("00000000000000000000000000000006").unwrap();
    let world = Arc::new(WorldState::new(canvas, owner, "Preserved".into()).unwrap());

    let mut session = Session::new();
    session.worlds.account = Some(Account { endpoint: "http://127.0.0.1:1".into(), profile: owner, device });
    session.worlds.selected = Some(canvas);
    session.worlds.active = Some(Canvas {
        info: wire::CanvasSummary {
            canvas,
            owner,
            name: world.name.clone(),
            import_origin: None,
            initial_name: world.name.clone(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: world.clone(),
        display: world,
        pending: 1,
        viewer: Viewer { camera: photocraft_scene::coordinates::home(canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });
    session.worlds.pending.insert(42);
    session.worlds.requests.insert(43, wire::Action::Info { canvas });
    session.worlds.presence_requests.push_back((44, canvas));

    session.world_event(photocraft_room_client::world_worker::Event::Stopped { message: String::new() });
    assert!(session.worlds.worker_stopped());
    assert!(!session.worlds.busy());
    assert_eq!(session.worlds.requests_pending(), 0);
    assert_eq!(session.worlds.presence_requests_pending(), 0);
    assert_eq!(session.worlds.error.as_deref(), Some("Background sync stopped; reopen or reconnect your profile"));
    assert!(session.worlds.active.is_some(), "local cached active view must remain intact");
    assert!(session.worlds.account.is_some());
}

#[test]
fn durable_strokes_evicts_oldest_fifo_at_capacity_without_blanket_clear() {
    let canvas = CanvasId::new("00000000000000000000000000000007").unwrap();
    let mut worlds = Worlds::default();
    let sid = |n: u32| StrokeId::new(&format!("{n:032x}")).unwrap();
    for i in 1..=1024_u32 {
        worlds.record_durable_stroke(canvas, sid(i));
    }
    assert_eq!(worlds.durable_strokes.len(), 1024);
    worlds.record_durable_stroke(canvas, sid(1025));
    assert_eq!(worlds.durable_strokes.len(), 1024);
    assert!(!worlds.durable_strokes.contains(&(canvas, sid(1))), "oldest durable stroke must be evicted");
    assert!(worlds.durable_strokes.contains(&(canvas, sid(2))), "newer durable strokes must survive overflow");
    assert!(worlds.durable_strokes.contains(&(canvas, sid(1025))));
}

#[test]
fn retained_peer_previews_bridge_commit_drop_until_durable_stroke_or_ttl() {
    let canvas = CanvasId::new("00000000000000000000000000000008").unwrap();
    let owner = OwnerId::new("00000000000000000000000000000009").unwrap();
    let local_dev = DeviceId::new("0000000000000000000000000000000a").unwrap();
    let peer_dev = DeviceId::new("0000000000000000000000000000000b").unwrap();
    let s1 = StrokeId::new("00000000000000000000000000000101").unwrap();
    let s2 = StrokeId::new("00000000000000000000000000000102").unwrap();

    let mut session = Session::new();
    session.worlds.account = Some(Account { endpoint: "http://127.0.0.1:1".into(), profile: owner, device: local_dev });
    session.worlds.selected = Some(canvas);
    let mut world = WorldState::new(canvas, owner, "Retained".into()).unwrap();
    let world_arc = Arc::new(world.clone());
    session.worlds.active = Some(Canvas {
        info: wire::CanvasSummary {
            canvas,
            owner,
            name: world.name.clone(),
            import_origin: None,
            initial_name: world.name.clone(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: world_arc.clone(),
        display: world_arc,
        pending: 0,
        viewer: Viewer { camera: photocraft_scene::coordinates::home(canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });

    let make_peer = |sid: Option<StrokeId>| wire::Peer {
        profile: owner,
        device: peer_dev,
        camera: photocraft_scene::coordinates::home(canvas),
        preview: if sid.is_some() { vec![[0.0, 0.0], [10.0, 10.0]] } else { vec![] },
        cursor: None,
        stroke: sid.map(|id| wire::PreviewStyle {
            id,
            anchor: RegionKey::default(),
            width: 4.0,
            color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 0,
        }),
        expires_at_ms: 5000,
    };

    // 1. Peer streams s1 -> retained.
    session.worlds.retain_peer_previews(canvas, &[make_peer(Some(s1))]);
    assert!(session.worlds.retained_peer_previews.contains_key(&(canvas, peer_dev, s1)));

    // 2. Peer commits locally and drops stroke to None (or switches to s2) -> s1 remains retained!
    session.worlds.retain_peer_previews(canvas, &[make_peer(None)]);
    assert!(session.worlds.retained_peer_previews.contains_key(&(canvas, peer_dev, s1)));
    session.worlds.retain_peer_previews(canvas, &[make_peer(Some(s2))]);
    assert!(session.worlds.retained_peer_previews.contains_key(&(canvas, peer_dev, s1)));
    assert!(session.worlds.retained_peer_previews.contains_key(&(canvas, peer_dev, s2)));

    // 3. Once durable s1 lands in display.strokes, s1 is evicted cleanly while s2 stays.
    let committed_s1 = Stroke {
        id: s1,
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0], [10.0, 10.0]],
        width: 4.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    world
        .apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new("00000000000000000000000000000201").unwrap(),
                canvas,
                author: owner,
                device: peer_dev,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: committed_s1 },
            },
        })
        .unwrap();
    let updated = Arc::new(world);
    if let Some(active) = session.worlds.active.as_mut() {
        active.canonical = updated.clone();
        active.display = updated;
    }
    session.worlds.prune_retained_peer_previews();
    assert!(!session.worlds.retained_peer_previews.contains_key(&(canvas, peer_dev, s1)));
    assert!(session.worlds.retained_peer_previews.contains_key(&(canvas, peer_dev, s2)));

    // 4. Expired >5s TTL entries are pruned.
    if let Some(entry) = session.worlds.retained_peer_previews.get_mut(&(canvas, peer_dev, s2)) {
        entry.last_seen = web_time::Instant::now() - std::time::Duration::from_secs(6);
    }
    session.worlds.prune_retained_peer_previews();
    assert!(!session.worlds.retained_peer_previews.contains_key(&(canvas, peer_dev, s2)));
}

#[test]
fn has_pending_edits_ignores_view_pending_checkpoints() {
    let mut worlds = Worlds::default();
    let canvas = CanvasId::new("00000000000000000000000000000002").unwrap();
    let owner = OwnerId::new("00000000000000000000000000000003").unwrap();
    let viewer = Viewer { camera: photocraft_scene::coordinates::home(canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 };

    assert!(!worlds.busy());
    assert!(!worlds.has_pending_edits());

    // Simulate an in-flight viewport/review checkpoint save only.
    worlds.view_pending.insert(10, (canvas, viewer));
    worlds.pending.insert(10);
    assert!(worlds.busy());
    assert!(!worlds.has_pending_edits());

    // Simulate a real stroke/edit upload alongside the view checkpoint.
    worlds.pending.insert(11);
    assert!(worlds.has_pending_edits());

    worlds.pending.remove(&11);
    assert!(!worlds.has_pending_edits());

    worlds.view_pending.remove(&10);
    worlds.pending.remove(&10);
    let _ = owner;
    assert!(!worlds.busy());
    assert!(!worlds.has_pending_edits());
}

#[test]
fn unsolicited_ws_peers_sequence_zero_updates_peers_while_untracked_nonzero_errors() {
    let canvas = CanvasId::new("00000000000000000000000000000010").unwrap();
    let owner = OwnerId::new("00000000000000000000000000000011").unwrap();
    let local_dev = DeviceId::new("00000000000000000000000000000012").unwrap();
    let peer_dev = DeviceId::new("00000000000000000000000000000013").unwrap();
    let stroke_id = StrokeId::new("00000000000000000000000000000114").unwrap();

    let mut session = Session::new();
    session.worlds.account = Some(Account { endpoint: "http://127.0.0.1:1".into(), profile: owner, device: local_dev });
    session.worlds.selected = Some(canvas);
    let world = Arc::new(WorldState::new(canvas, owner, "WS Presence".into()).unwrap());
    session.worlds.active = Some(Canvas {
        info: wire::CanvasSummary {
            canvas,
            owner,
            name: world.name.clone(),
            import_origin: None,
            initial_name: world.name.clone(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: world.clone(),
        display: world,
        pending: 0,
        viewer: Viewer { camera: photocraft_scene::coordinates::home(canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });

    let peer = wire::Peer {
        profile: owner,
        device: peer_dev,
        camera: photocraft_scene::coordinates::home(canvas),
        preview: vec![[1.0, 2.0], [10.0, 12.0]],
        cursor: None,
        stroke: Some(wire::PreviewStyle {
            id: stroke_id,
            anchor: RegionKey::default(),
            width: 4.0,
            color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 0,
        }),
        expires_at_ms: 5000,
    };

    // Unsolicited WS CanvasPresence (`sequence: 0`) updates peers + retained previews cleanly.
    session.world_event(photocraft_room_client::world_worker::Event::Response { sequence: 0, response: wire::Response::Peers { peers: vec![peer.clone()] } });
    assert!(session.worlds.error.is_none());
    assert_eq!(session.worlds.peers.len(), 1);
    assert_eq!(session.worlds.peers[0].device, peer_dev);
    assert!(session.worlds.peers_received.is_some());
    assert!(session.worlds.retained_peer_previews.contains_key(&(canvas, peer_dev, stroke_id)));

    // Duplicate devices in unsolicited sequence 0 frame still fail validation.
    session.world_event(photocraft_room_client::world_worker::Event::Response {
        sequence: 0,
        response: wire::Response::Peers { peers: vec![peer.clone(), peer] },
    });
    assert!(session.worlds.error.is_some());
    session.worlds.error = None;

    // Untracked nonzero `sequence > evicted_presence_seq` must be rejected strictly.
    session.worlds.evicted_presence_seq = 5;
    session.world_event(photocraft_room_client::world_worker::Event::Response { sequence: 6, response: wire::Response::Peers { peers: vec![] } });
    assert!(session.worlds.error.is_some());
    assert_eq!(session.worlds.peers.len(), 1, "rejected nonzero response must not clobber existing peers");
}

#[test]
fn status_pluralization_error_dedup_autoclear_and_canvas_sorting() {
    let c1 = CanvasId::new("00000000000000000000000000000001").unwrap();
    let c2 = CanvasId::new("00000000000000000000000000000002").unwrap();
    let c3 = CanvasId::new("00000000000000000000000000000003").unwrap();
    let owner = OwnerId::new("00000000000000000000000000000010").unwrap();
    let dev = DeviceId::new("00000000000000000000000000000020").unwrap();
    let world = Arc::new(WorldState::new(c1, owner, "Alpha".into()).unwrap());

    let mut session = Session::new();
    session.worlds.account = Some(Account { endpoint: "http://127.0.0.1:1".into(), profile: owner, device: dev });
    session.worlds.selected = Some(c1);
    let info1 = wire::CanvasSummary {
        canvas: c1,
        owner,
        name: "Zulu".into(),
        import_origin: None,
        initial_name: "Zulu".into(),
        revision: 2,
        epoch: 1,
        updated_ms: 100,
    };
    let info2 = wire::CanvasSummary {
        canvas: c2,
        owner,
        name: "beta".into(),
        import_origin: None,
        initial_name: "beta".into(),
        revision: 0,
        epoch: 1,
        updated_ms: 200,
    };
    let info3 = wire::CanvasSummary {
        canvas: c3,
        owner,
        name: "Alpha".into(),
        import_origin: None,
        initial_name: "Alpha".into(),
        revision: 0,
        epoch: 1,
        updated_ms: 200,
    };

    session.worlds.active = Some(Canvas {
        info: info1.clone(),
        canonical: world.clone(),
        display: world.clone(),
        pending: 1,
        viewer: Viewer { camera: photocraft_scene::coordinates::home(c1), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });

    // 1 edit pluralization + view_pending does NOT trigger "Saving locally…" + error is not duplicated in status().
    assert_eq!(session.worlds.status(), "Saved locally · 1 edit waiting to sync");
    session.worlds.active.as_mut().unwrap().pending = 2;
    assert_eq!(session.worlds.status(), "Saved locally · 2 edits waiting to sync");
    session.worlds.view_pending.insert(50, (c1, session.worlds.active.as_ref().unwrap().viewer.clone()));
    session.worlds.pending.insert(50);
    assert_eq!(session.worlds.status(), "Saved locally · 2 edits waiting to sync");
    session.worlds.error = Some("Transient sync error".into());
    assert_eq!(session.worlds.status(), "Saved locally · 2 edits waiting to sync");

    // Healthy Event::State auto-clears worlds.error.
    session.world_event(photocraft_room_client::world_worker::Event::State {
        info: info1.clone(),
        canonical: world.clone(),
        display: world,
        pending: 0,
        view: None,
        notice: None,
    });
    assert!(session.worlds.error.is_none());

    // Canvas sorting: updated_ms DESC, name.to_lowercase() ASC, canvas ASC.
    session.worlds.items = vec![info1, info2, info3];
    session.worlds.sort_canvases();
    assert_eq!(session.worlds.items.iter().map(|i| i.canvas).collect::<Vec<_>>(), vec![c3, c2, c1]);

    // local_mru_ms lifts c1 to top on local open/edit.
    session.worlds.record_local_mru(c1);
    assert_eq!(session.worlds.items[0].canvas, c1);
}

#[test]
fn live_members_changed_and_prefs_sync_behave_monotonically() {
    let root = tempfile::tempdir().unwrap();
    let canvas = CanvasId::new("00000000000000000000000000000041").unwrap();
    let owner = OwnerId::new("00000000000000000000000000000042").unwrap();
    let dev = DeviceId::new("00000000000000000000000000000043").unwrap();
    let mut world = WorldState::new(canvas, owner, "Prefs".into()).unwrap();
    for rev in 1..=6_u64 {
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&format!("{:032x}", 500 + rev)).unwrap(),
                    canvas,
                    author: owner,
                    device: dev,
                    sequence: rev,
                    authority_epoch: 1,
                    action: Edit::Rename { name: format!("Rev {rev}"), expected_revision: rev - 1 },
                },
            })
            .unwrap();
    }
    let world = Arc::new(world);

    let mut session = Session::new();
    session.enable_worlds(root.path().join("world.db"), Default::default()).unwrap();
    session.worlds.account = Some(Account { endpoint: "http://127.0.0.1:1".into(), profile: owner, device: dev });
    session.worlds.selected = Some(canvas);
    session.worlds.active = Some(Canvas {
        info: wire::CanvasSummary {
            canvas,
            owner,
            name: world.name.clone(),
            import_origin: None,
            initial_name: "Prefs".into(),
            revision: 6,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: world.clone(),
        display: world,
        pending: 0,
        viewer: Viewer {
            camera: photocraft_scene::coordinates::home(canvas),
            bookmarks: vec![],
            review: Some(ReviewState::first_visit(canvas, owner, 2).unwrap()),
            hidden_layers: 0,
            active_layer: 0,
        },
        notice: None,
    });

    // CanvasMembersChanged queues Action::Members + Action::Info.
    session.world_event(photocraft_room_client::world_worker::Event::CanvasMembersChanged { canvas });
    assert!(session.worlds.requests.values().any(|a| matches!(a, wire::Action::Members { canvas: c, .. } if *c == canvas)));
    assert!(session.worlds.requests.values().any(|a| matches!(a, wire::Action::Info { canvas: c } if *c == canvas)));

    // Response::Prefs advances reviewed_revision monotonically (2 -> 5) and adopts newer bookmarks.
    let seq = session.world_request(wire::Action::GetPrefs { canvas }).unwrap();
    let bm = photocraft_scene::Bookmark { name: "Synced".into(), camera: photocraft_scene::coordinates::home(canvas) };
    session.world_event(photocraft_room_client::world_worker::Event::Response {
        sequence: seq,
        response: wire::Response::Prefs { canvas, reviewed_revision: 5, bookmarks: vec![bm.clone()], bookmarks_updated_ms: 1000 },
    });
    let active = session.worlds.active.as_ref().unwrap();
    assert_eq!(active.viewer.review.as_ref().unwrap().reviewed_revision, 5);
    assert_eq!(active.viewer.bookmarks, vec![bm]);

    // Stale Response::Prefs (rev 3, bm_ms 400) never regresses local state and triggers PutPrefs push!
    let seq2 = session.world_request(wire::Action::GetPrefs { canvas }).unwrap();
    session.world_event(photocraft_room_client::world_worker::Event::Response {
        sequence: seq2,
        response: wire::Response::Prefs { canvas, reviewed_revision: 3, bookmarks: vec![], bookmarks_updated_ms: 400 },
    });
    let active = session.worlds.active.as_ref().unwrap();
    assert_eq!(active.viewer.review.as_ref().unwrap().reviewed_revision, 5);
    assert_eq!(active.viewer.bookmarks.len(), 1);
    assert!(
        session
            .worlds
            .requests
            .values()
            .any(|a| matches!(a, wire::Action::PutPrefs { canvas: c, reviewed_revision: 5, bookmarks: Some(_), .. } if *c == canvas))
    );
}
