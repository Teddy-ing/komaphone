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
    let events = RoomEvents { tx: _events, ticket: worker.auth_fence.ticket(), fence: Arc::clone(&worker.auth_fence), status: Arc::clone(&worker.status) };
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
    view.assignment = Some(AssignmentView { assignment: assignment.clone(), submitted: false, reference: None });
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
    view.assignment = Some(AssignmentView { assignment: assignment.clone(), submitted: false, reference: None });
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
    };
    for bad_local in [0, 35, 119, 121] {
        assert!(submit(&mut store, keyframed.clone(), Vec::new(), bad_local, true).is_err(), "accepted bad local_revision {bad_local}");
        assert_eq!(store.status().pending, 0);
    }
    submit(&mut store, keyframed, Vec::new(), 120, true).unwrap();
    assert_eq!(store.status().pending, 2);
}
