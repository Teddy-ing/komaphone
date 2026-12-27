use super::dispatch::submit;
use super::*;
use photocraft_party::ProjectId;
use photocraft_party::protocol::RpcResponse;
use photocraft_party::room::{Assignment, AssignmentView, Phase, Room};
use photocraft_party::{AssetRef, AssignmentId, CheckpointId, CheckpointRef, ReplayId, ReplayRef, SubmissionId};
struct FixtureCredentials;
#[test]
fn cancel_reaches_a_busy_login_without_waiting_for_the_command_queue() {
    let (tx, _commands) = mpsc::sync_channel(1);
    let (_events, rx) = mpsc::sync_channel(1);
    let canceled = Arc::new(AtomicBool::new(false));
    let through = Arc::new(AtomicU64::new(0));
    let worker = Worker {
        alive: Arc::new(AtomicBool::new(true)),
        tx,
        rx,
        sequence: AtomicU64::new(1),
        login_cancel: canceled.clone(),
        canceled_through: through.clone(),
        auth_fence: Arc::new(AuthFence::default()),
        priority: Arc::new(Priority::default()),
        completion: Arc::new(Priority::default()),
        signout_requested: Arc::new(AtomicBool::new(false)),
        status: Arc::new(Priority::default()),
        wakeup: crate::WakeupNotifier::default(),
    };
    worker.send(ClientCommand::WorldAccess).unwrap();
    assert_eq!(worker.send(ClientCommand::CancelSignIn).unwrap(), 2, "cancellation has a separate priority slot");
    let id = photocraft_party::RequestId::new(&"1".repeat(32)).unwrap();
    worker.send(ClientCommand::CompleteRelocation { id }).unwrap();
    assert!(matches!(worker.priority.take().unwrap().command, ClientCommand::CancelSignIn), "late completion cannot replace cancellation");
    assert!(matches!(worker.completion.take().unwrap().command, ClientCommand::CompleteRelocation { .. }));
    assert!(canceled.load(Ordering::Acquire), "cancellation still interrupts the callback worker");
    assert_eq!(through.load(Ordering::Acquire), 2, "an earlier queued sign-in must not reset cancellation");
    worker.send(ClientCommand::SignOut).unwrap();
    worker.send(ClientCommand::Connect { endpoint: "invalid".into(), display_name: "Replacement".into() }).unwrap();
    assert!(worker.signout_requested.load(Ordering::Acquire), "coalescing never discards sign-out cleanup");
    assert!(matches!(worker.priority.take().unwrap().command, ClientCommand::Connect { .. }));
    let events = RoomEvents {
        tx: _events,
        ticket: worker.auth_fence.ticket(),
        fence: Arc::clone(&worker.auth_fence),
        status: Arc::clone(&worker.status),
        wakeup: worker.wakeup.clone(),
        last_status: std::cell::RefCell::new(None),
    };
    assert!(events.try_send(ClientEvent::MediaError("queue full".into())).is_ok());
    assert!(events.try_send(ClientEvent::Status { handled_sequence: 4, status: Box::default() }).is_ok());
    assert!(matches!(worker.poll().unwrap(), ClientEvent::Status { handled_sequence: 4, .. }), "transition status survives a full media channel");
    drop(worker);
    assert_eq!(through.load(Ordering::Acquire), u64::MAX, "closing the app cancels queued as well as active sign-in");
}
impl CredentialStore for FixtureCredentials {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>> {
        Ok(Some("a".repeat(64)))
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    fn remove(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
}

#[test]
fn wrong_pinned_revision_never_queues_artifacts_or_a_submission() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Outbox::open(root.path().join("client.sqlite3"), Box::new(FixtureCredentials)).unwrap();
    store.configure("http://127.0.0.1:43127", "Pin fixture").unwrap();
    let pair = store.next().unwrap().unwrap();
    let profile = store.status().profile.unwrap();
    store.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let room = Room::new(RoomId::new(&"1".repeat(32)).unwrap(), profile.clone(), Mode::Animation { rotations: 1 }, Some(1000)).unwrap();
    let mut view = room.view(profile.id).unwrap();
    view.phase = Phase::Transfer;
    view.epoch = 2;
    let assignment = Assignment {
        id: AssignmentId { game: GameId::new(&"2".repeat(32)).unwrap(), chain: 0, round: 0 },
        player: profile.id,
        project: ProjectId::new(&"3".repeat(32)).unwrap(),
    };
    view.assignment = Some(AssignmentView { assignment: assignment.clone(), submitted: false, reference: None, background: None });
    store.update_poll(view.clone()).unwrap();
    store.pin_freeze(FreezePin { room: view.id, epoch: view.epoch, assignment: assignment.id, project: assignment.project, revision: 1 }).unwrap();
    let image = AssetRef { hash: AssetHash::new(&"4".repeat(64)).unwrap(), bytes: 4 };
    let checkpoint =
        CheckpointRef { id: CheckpointId::new(&"5".repeat(32)).unwrap(), asset: AssetRef { hash: AssetHash::new(&"6".repeat(64)).unwrap(), bytes: 4 } };
    let submission = Submission {
        id: SubmissionId::new(&"7".repeat(32)).unwrap(),
        assignment: assignment.id,
        author: profile.id,
        project: assignment.project,
        revision: 2,
        image,
        checkpoint,
        replay: ReplayRef {
            id: ReplayId::new(&"8".repeat(32)).unwrap(),
            manifest: None,
            baseline: checkpoint,
            end_event: None,
            event_count: 0,
            duration_ms: 0,
        },
        assets: vec![image, checkpoint.asset],
        note: String::new(),
        seam: None,
        extent: None,
        guide: None,
        background: None,
        foreground: None,
    };
    for freeze in [true, false] {
        assert!(submit(&mut store, submission.clone(), vec![b"future artifact".to_vec()], submission.revision, freeze).is_err());
        assert_eq!(store.status().pending, 0);
        assert!(store.next().unwrap().is_none());
        assert!(store.status().submission_project.is_none());
    }
    assert!(submit(&mut store, submission.clone(), Vec::new(), 1, true).is_err(), "replay steps exceeding the pinned local revision must never queue");
    let mut original = submission;
    original.revision = 1;
    submit(&mut store, original, Vec::new(), 1, true).unwrap();
    assert_eq!(store.status().pending, 2);
}

#[test]
fn keyframed_submission_matches_pinned_local_revision_while_rejecting_mismatched_pins() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Outbox::open(root.path().join("client.sqlite3"), Box::new(FixtureCredentials)).unwrap();
    store.configure("http://127.0.0.1:43127", "Keyframe pin fixture").unwrap();
    let pair = store.next().unwrap().unwrap();
    let profile = store.status().profile.unwrap();
    store.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let room = Room::new(RoomId::new(&"1".repeat(32)).unwrap(), profile.clone(), Mode::Animation { rotations: 1 }, Some(1000)).unwrap();
    let mut view = room.view(profile.id).unwrap();
    view.phase = Phase::Transfer;
    view.epoch = 2;
    let assignment = Assignment {
        id: AssignmentId { game: GameId::new(&"2".repeat(32)).unwrap(), chain: 0, round: 0 },
        player: profile.id,
        project: ProjectId::new(&"3".repeat(32)).unwrap(),
    };
    view.assignment = Some(AssignmentView { assignment: assignment.clone(), submitted: false, reference: None, background: None });
    store.update_poll(view.clone()).unwrap();
    store.pin_freeze(FreezePin { room: view.id, epoch: view.epoch, assignment: assignment.id, project: assignment.project, revision: 120 }).unwrap();
    let image = AssetRef { hash: AssetHash::new(&"4".repeat(64)).unwrap(), bytes: 4 };
    let checkpoint =
        CheckpointRef { id: CheckpointId::new(&"5".repeat(32)).unwrap(), asset: AssetRef { hash: AssetHash::new(&"6".repeat(64)).unwrap(), bytes: 4 } };
    let manifest = AssetRef { hash: AssetHash::new(&"9".repeat(64)).unwrap(), bytes: 4 };
    let keyframed = Submission {
        id: SubmissionId::new(&"7".repeat(32)).unwrap(),
        assignment: assignment.id,
        author: profile.id,
        project: assignment.project,
        revision: 36,
        image,
        checkpoint,
        replay: ReplayRef {
            id: ReplayId::new(&"8".repeat(32)).unwrap(),
            manifest: Some(manifest),
            baseline: checkpoint,
            end_event: Some(photocraft_party::EventId::new(&"a".repeat(32)).unwrap()),
            event_count: 35,
            duration_ms: 5000,
        },
        assets: vec![image, checkpoint.asset, manifest],
        note: String::new(),
        seam: None,
        extent: None,
        guide: None,
        background: None,
        foreground: None,
    };
    for bad_local in [0, 35, 119, 121] {
        assert!(submit(&mut store, keyframed.clone(), Vec::new(), bad_local, true).is_err(), "accepted bad local_revision {bad_local}");
        assert_eq!(store.status().pending, 0);
    }
    submit(&mut store, keyframed, Vec::new(), 120, true).unwrap();
    assert_eq!(store.status().pending, 2);
}

#[test]
fn kicked_room_clears_state_retains_outbox_and_kicked_join_does_not_block() {
    let root = tempfile::tempdir().unwrap();
    let db_path = root.path().join("client.sqlite3");
    let mut store = Outbox::open(&db_path, Box::new(FixtureCredentials)).unwrap();
    store.configure("http://127.0.0.1:43127", "Guest").unwrap();
    let pair = store.next().unwrap().unwrap();
    let profile = store.status().profile.unwrap();
    store.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();

    let room_a = RoomId::new(&"1".repeat(32)).unwrap();
    let room_b = RoomId::new(&"2".repeat(32)).unwrap();
    let room = Room::new(room_a, profile.clone(), Mode::ExquisiteCorpse, None).unwrap();
    store.update_poll(room.view(profile.id).unwrap()).unwrap();
    store
        .enqueue(photocraft_party::protocol::Operation::Apply {
            room: room_a,
            expected_revision: 0,
            action: Box::new(photocraft_party::room::Action::Ready { ready: true }),
        })
        .unwrap();
    assert_eq!(store.status().pending, 1);

    // Stale kick for a different room is ignored.
    assert!(!store.complete_removed_from_room(room_b).unwrap());
    assert_eq!(store.status().room.as_ref().map(|r| r.id), Some(room_a));

    // Kick for the active room quarantines unretained rows, keeps connected, and sets removed_notice.
    assert!(store.complete_removed_from_room(room_a).unwrap());
    let status = store.status();
    assert!(status.room.is_none());
    assert_eq!(status.pending, 0);
    assert!(!status.blocked);
    assert!(status.connected);
    assert!(status.error.is_none());
    assert_eq!(status.removed_notice.as_deref(), Some("You were removed by the host"));
    assert_eq!(status.notice.as_deref(), Some("You were removed by the host"));
    let retained: i64 = rusqlite::Connection::open(&db_path).unwrap().query_row("SELECT COUNT(*) FROM outbox WHERE retained=1", [], |r| r.get(0)).unwrap();
    assert_eq!(retained, 1);

    // Dismiss clears removed_notice and matching notice.
    store.dismiss_removed_notice().unwrap();
    assert!(store.status().removed_notice.is_none());
    assert!(store.status().notice.is_none());

    // Rejected Join with "kicked" auto-retains without leaving the client blocked.
    let join_id = store.enqueue(photocraft_party::protocol::Operation::Join { room: room_a, invitation: "a".repeat(64) }).unwrap();
    assert!(store.complete_kicked_join(join_id).unwrap());
    let status = store.status();
    assert_eq!(status.pending, 0);
    assert!(!status.blocked);
    assert!(status.error.is_none());
    assert_eq!(status.removed_notice.as_deref(), Some("You were removed by the host"));

    // Enqueueing a new Join clears removed_notice cleanly.
    store.enqueue(photocraft_party::protocol::Operation::Join { room: room_b, invitation: "b".repeat(64) }).unwrap();
    assert!(store.status().removed_notice.is_none());
}

#[test]
fn start_supports_eight_player_four_rotation_schedule() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Outbox::open(root.path().join("client.sqlite3"), Box::new(FixtureCredentials)).unwrap();
    store.configure("http://127.0.0.1:43127", "Host").unwrap();
    let pair = store.next().unwrap().unwrap();
    let host = store.status().profile.unwrap();
    store.acknowledge(&pair, &RpcResponse::Paired { participant: host.clone() }).unwrap();

    let mut room = Room::new(RoomId::new(&"1".repeat(32)).unwrap(), host.clone(), Mode::Animation { rotations: 4 }, None).unwrap();
    for idx in 2..=photocraft_party::MAX_PLAYERS {
        let guest = photocraft_party::Participant {
            id: photocraft_party::ParticipantId::new(&format!("{idx:032x}")).unwrap(),
            device: photocraft_party::DeviceId::new(&format!("{:032x}", idx + 100)).unwrap(),
            display_name: format!("Player {idx}"),
        };
        room.apply(guest.id, room.revision(), 0, photocraft_party::room::Action::Join { participant: guest }).unwrap();
    }
    store.update_poll(room.view(host.id).unwrap()).unwrap();
    handle(&mut store, ClientCommand::Start).unwrap();
    let req = store.next().unwrap().unwrap();
    match req.operation {
        photocraft_party::protocol::Operation::Apply { action, .. } => match *action {
            photocraft_party::room::Action::Start { projects, .. } => {
                assert_eq!(projects.len(), photocraft_party::MAX_ASSIGNMENTS);
            }
            other => panic!("unexpected action: {other:?}"),
        },
        _ => panic!("expected Apply(Start)"),
    }
}

#[test]
fn submit_allows_guide_asset_outside_submission_assets() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Outbox::open(root.path().join("client.sqlite3"), Box::new(FixtureCredentials)).unwrap();
    store.configure("http://127.0.0.1:43127", "Artist").unwrap();
    let pair = store.next().unwrap().unwrap();
    let profile = store.status().profile.unwrap();
    store.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let room = Room::new(RoomId::new(&"1".repeat(32)).unwrap(), profile.clone(), Mode::Animation { rotations: 1 }, None).unwrap();
    let mut view = room.view(profile.id).unwrap();
    view.phase = Phase::Drawing;
    view.epoch = 1;
    let assignment = Assignment {
        id: AssignmentId { game: GameId::new(&"2".repeat(32)).unwrap(), chain: 0, round: 0 },
        player: profile.id,
        project: ProjectId::new(&"3".repeat(32)).unwrap(),
    };
    view.assignment = Some(AssignmentView { assignment: assignment.clone(), submitted: false, reference: None, background: None });
    store.update_poll(view).unwrap();
    let image = AssetRef { hash: AssetHash::new(&"4".repeat(64)).unwrap(), bytes: 4 };
    let checkpoint =
        CheckpointRef { id: CheckpointId::new(&"5".repeat(32)).unwrap(), asset: AssetRef { hash: AssetHash::new(&"6".repeat(64)).unwrap(), bytes: 4 } };
    let guide_bytes = vec![9u8; 16];
    let guide = AssetRef { hash: AssetHash::new(&format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&guide_bytes))).unwrap(), bytes: 16 };
    let submission = Submission {
        id: SubmissionId::new(&"7".repeat(32)).unwrap(),
        assignment: assignment.id,
        author: profile.id,
        project: assignment.project,
        revision: 1,
        image,
        checkpoint,
        replay: ReplayRef {
            id: ReplayId::new(&"8".repeat(32)).unwrap(),
            manifest: None,
            baseline: checkpoint,
            end_event: None,
            event_count: 0,
            duration_ms: 0,
        },
        assets: vec![image, checkpoint.asset],
        note: String::new(),
        seam: None,
        extent: None,
        guide: Some(guide),
        background: None,
        foreground: None,
    };
    submit(&mut store, submission, vec![guide_bytes], 1, false).unwrap();
    assert_eq!(store.status().pending, 2, "1 guide Upload + 1 Submit Apply");
}

#[test]
fn submit_allows_guide_background_foreground_plus_max_assets_and_omitted_inherited_bg() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Outbox::open(root.path().join("client.sqlite3"), Box::new(FixtureCredentials)).unwrap();
    store.configure("http://127.0.0.1:43127", "Artist").unwrap();
    let pair = store.next().unwrap().unwrap();
    let profile = store.status().profile.unwrap();
    store.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let room = Room::new(RoomId::new(&"1".repeat(32)).unwrap(), profile.clone(), Mode::Animation { rotations: 1 }, None).unwrap();
    let mut view = room.view(profile.id).unwrap();
    view.phase = Phase::Drawing;
    view.epoch = 1;
    let assignment = Assignment {
        id: AssignmentId { game: GameId::new(&"2".repeat(32)).unwrap(), chain: 0, round: 0 },
        player: profile.id,
        project: ProjectId::new(&"3".repeat(32)).unwrap(),
    };
    view.assignment = Some(AssignmentView { assignment: assignment.clone(), submitted: false, reference: None, background: None });
    store.update_poll(view).unwrap();
    let make_ref =
        |bytes: &[u8]| AssetRef { hash: AssetHash::new(&format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(bytes))).unwrap(), bytes: bytes.len() as u64 };
    let mut assets_vec = Vec::new();
    let mut payloads = Vec::new();
    for i in 0..photocraft_party::MAX_ASSETS {
        let data = (i as u32).to_le_bytes().to_vec();
        assets_vec.push(make_ref(&data));
        payloads.push(data);
    }
    let guide_bytes = vec![0xAA; 12];
    let bg_bytes = vec![0xBB; 12];
    let fg_bytes = vec![0xCC; 12];
    let guide = make_ref(&guide_bytes);
    let bg = make_ref(&bg_bytes);
    let fg = make_ref(&fg_bytes);
    payloads.extend([guide_bytes, bg_bytes, fg_bytes]);
    let checkpoint = CheckpointRef { id: CheckpointId::new(&"5".repeat(32)).unwrap(), asset: assets_vec[1] };
    let submission = Submission {
        id: SubmissionId::new(&"7".repeat(32)).unwrap(),
        assignment: assignment.id,
        author: profile.id,
        project: assignment.project,
        revision: 1,
        image: assets_vec[0],
        checkpoint,
        replay: ReplayRef {
            id: ReplayId::new(&"8".repeat(32)).unwrap(),
            manifest: None,
            baseline: checkpoint,
            end_event: None,
            event_count: 0,
            duration_ms: 0,
        },
        assets: assets_vec,
        note: String::new(),
        seam: None,
        extent: None,
        guide: Some(guide),
        background: Some(bg),
        foreground: Some(fg),
    };
    // Exceeding MAX_ASSETS + 3 is rejected.
    let mut too_many = payloads.clone();
    too_many.push(vec![0xDD; 4]);
    assert!(submit(&mut store, submission.clone(), too_many, 1, false).is_err());
    // Omitting an inherited background from `assets` payloads (only sending 1 foreground) succeeds.
    submit(&mut store, submission.clone(), vec![vec![0xCC; 12]], 1, false).unwrap();
    assert_eq!(store.status().pending, 2, "1 fg Upload + 1 Submit Apply (inherited bg omitted)");
    // Reset outbox with its own paired profile and verify exact MAX_ASSETS + 3 succeeds.
    let root2 = tempfile::tempdir().unwrap();
    let mut store2 = Outbox::open(root2.path().join("client.sqlite3"), Box::new(FixtureCredentials)).unwrap();
    store2.configure("http://127.0.0.1:43127", "Artist").unwrap();
    let pair2 = store2.next().unwrap().unwrap();
    let profile2 = store2.status().profile.unwrap();
    store2.acknowledge(&pair2, &RpcResponse::Paired { participant: profile2.clone() }).unwrap();
    let mut view2 =
        Room::new(RoomId::new(&"1".repeat(32)).unwrap(), profile2.clone(), Mode::Animation { rotations: 1 }, None).unwrap().view(profile2.id).unwrap();
    view2.phase = Phase::Drawing;
    view2.epoch = 1;
    view2.assignment =
        Some(AssignmentView { assignment: Assignment { player: profile2.id, ..assignment }, submitted: false, reference: None, background: None });
    store2.update_poll(view2).unwrap();
    let submission2 = Submission { author: profile2.id, ..submission };
    submit(&mut store2, submission2, payloads, 1, false).unwrap();
    assert_eq!(store2.status().pending, photocraft_party::MAX_ASSETS + 4);
}

#[test]
fn room_ws_kick_is_scoped_to_kicked_room_and_does_not_poison_new_room() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Outbox::open(root.path().join("client.sqlite3"), Box::new(FixtureCredentials)).unwrap();
    store.configure("http://127.0.0.1:43127", "Guest").unwrap();
    let pair = store.next().unwrap().unwrap();
    let profile = store.status().profile.unwrap();
    store.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();

    let room_a = RoomId::new(&"1".repeat(32)).unwrap();
    let room_b = RoomId::new(&"2".repeat(32)).unwrap();
    let mut view_a = Room::new(room_a, profile.clone(), Mode::ExquisiteCorpse, None).unwrap().view(profile.id).unwrap();
    view_a.epoch = 3;
    store.update_poll(view_a).unwrap();

    let mut ws = RoomWsState::default();
    let mut force_poll = false;
    let mut next_network = Instant::now() + Duration::from_secs(60);
    let ws_room_a = photocraft_scene::world_protocol::RoomId::new(room_a.as_str()).unwrap();
    let keep = ws.apply_ws_event(
        &store.status(),
        crate::world_ws::WsEvent::Kicked { canvas: None, room: Some(ws_room_a), reason: "kicked".into() },
        &mut force_poll,
        &mut next_network,
    );
    assert!(!keep);
    assert!(force_poll);
    assert!(!ws.is_stopped_for_test(), "room-scoped kick must not permanently stop WS");
    assert!(ws.is_kicked_room_for_test(room_a, 3));

    // Leaving room_a clears kicked_room so joining room_b (or rejoining room_a) allows WS again.
    store.complete_removed_from_room(room_a).unwrap();
    let fence = Arc::new(AuthFence::default());
    let options = ClientOptions::default();
    let last_poll = Instant::now();
    assert!(!ws.sync_and_poll(&store, &options, &fence, fence.ticket(), 0, &last_poll, &mut force_poll, &mut next_network));
    assert!(!ws.is_kicked_room_for_test(room_a, 3));
    assert!(!ws.is_stopped_for_test());

    let view_b = Room::new(room_b, profile.clone(), Mode::ExquisiteCorpse, None).unwrap().view(profile.id).unwrap();
    store.update_poll(view_b).unwrap();
    assert!(!ws.sync_and_poll(&store, &options, &fence, fence.ticket(), 0, &last_poll, &mut force_poll, &mut next_network));
    assert!(!ws.is_kicked_room_for_test(room_b, 0));
    assert!(!ws.is_stopped_for_test());

    // Session-wide kick (room: None) does stop WS until account transition.
    let keep = ws.apply_ws_event(
        &store.status(),
        crate::world_ws::WsEvent::Kicked { canvas: None, room: None, reason: "session revoked".into() },
        &mut force_poll,
        &mut next_network,
    );
    assert!(!keep);
    assert!(ws.is_stopped_for_test());
}

#[test]
fn network_step_handles_kicked_poll_and_join_without_retry_loop() {
    use std::io::{Read, Write};
    fn serve_kicked_once() -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = br#"{"code":"kicked","message":"removed"}"#;
            let head = format!("HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });
        (endpoint, handle)
    }

    let root = tempfile::tempdir().unwrap();
    let (endpoint, server) = serve_kicked_once();
    let mut store = Outbox::open(root.path().join("client.sqlite3"), Box::new(FixtureCredentials)).unwrap();
    store.configure(&endpoint, "Guest").unwrap();
    let pair = store.next().unwrap().unwrap();
    let profile = store.status().profile.unwrap();
    store.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let room_id = RoomId::new(&"1".repeat(32)).unwrap();
    let view = Room::new(room_id, profile.clone(), Mode::ExquisiteCorpse, None).unwrap().view(profile.id).unwrap();
    store.update_poll(view).unwrap();
    store
        .enqueue(photocraft_party::protocol::Operation::Apply {
            room: room_id,
            expected_revision: 0,
            action: Box::new(photocraft_party::room::Action::Ready { ready: true }),
        })
        .unwrap();

    let transport = Transport::new(None).unwrap();
    let fence = AuthFence::default();
    let mut last_poll = Instant::now().checked_sub(Duration::from_secs(10)).unwrap_or_else(Instant::now);
    assert!(network_step(&mut store, &transport, &mut last_poll, &fence).unwrap().is_none());
    server.join().unwrap();
    let status = store.status();
    assert!(status.room.is_none());
    assert_eq!(status.pending, 0);
    assert!(!status.blocked);
    assert!(status.connected);
    assert!(status.error.is_none());
    assert_eq!(status.removed_notice.as_deref(), Some("You were removed by the host"));
    // A second network_step makes no HTTP call (server is already gone) and succeeds cleanly.
    last_poll = Instant::now().checked_sub(Duration::from_secs(10)).unwrap_or_else(Instant::now);
    assert!(network_step(&mut store, &transport, &mut last_poll, &fence).unwrap().is_none());

    // Now simulate Join rejected with "kicked": auto-retains without blocking.
    let root2 = tempfile::tempdir().unwrap();
    let (endpoint2, server2) = serve_kicked_once();
    let mut store2 = Outbox::open(root2.path().join("client.sqlite3"), Box::new(FixtureCredentials)).unwrap();
    store2.configure(&endpoint2, "Guest").unwrap();
    let pair2 = store2.next().unwrap().unwrap();
    let profile2 = store2.status().profile.unwrap();
    store2.acknowledge(&pair2, &RpcResponse::Paired { participant: profile2 }).unwrap();
    handle(&mut store2, ClientCommand::Join { room: room_id, invitation: "a".repeat(64) }).unwrap();
    assert!(network_step(&mut store2, &transport, &mut last_poll, &fence).unwrap().is_none());
    server2.join().unwrap();
    let status2 = store2.status();
    assert_eq!(status2.pending, 0);
    assert!(!status2.blocked);
    assert!(status2.error.is_none());
    assert_eq!(status2.removed_notice.as_deref(), Some("You were removed by the host"));
}
