#![cfg(not(target_arch = "wasm32"))]
use photocraft_party::protocol::{Operation, RpcResponse};
use photocraft_party::room::{Action, Room};
use photocraft_party::{Mode, RoomId};
use photocraft_room_client::{CredentialStore, Error, Outbox, Result, Transport, normalize_endpoint};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct MemoryCredentials(Arc<Mutex<BTreeMap<(String, String), String>>>);
impl CredentialStore for MemoryCredentials {
    fn get(&self, ns: &str, key: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(&(ns.into(), key.into())).cloned())
    }
    fn set(&self, ns: &str, key: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert((ns.into(), key.into()), value.into());
        Ok(())
    }
    fn remove(&self, ns: &str, key: &str) -> Result<()> {
        self.0.lock().unwrap().remove(&(ns.into(), key.into()));
        Ok(())
    }
}

fn paired(path: &std::path::Path, credentials: MemoryCredentials) -> Outbox {
    let mut store = Outbox::open(path, Box::new(credentials)).unwrap();
    store.configure("http://127.0.0.1:43127", "Player").unwrap();
    let request = store.next().unwrap().unwrap();
    let Operation::Pair { participant, .. } = &request.operation else { panic!("pair") };
    store.acknowledge(&request, &RpcResponse::Paired { participant: participant.clone() }).unwrap();
    store
}

#[test]
fn http_is_numeric_loopback_only_and_urls_cannot_contain_secrets() {
    for input in ["http://127.0.0.1:43127", "http://[::1]:43127/", "https://private.example:43127"] {
        assert!(normalize_endpoint(input).is_ok(), "{input}");
    }
    for input in [
        "http://localhost:43127",
        "http://192.168.1.2",
        "http://example.com",
        "file:///a",
        "https://user:secret@example.com",
        "https://example.com/x",
        "https://example.com/?token=secret",
        "https://example.com/#secret",
    ] {
        assert!(normalize_endpoint(input).is_err(), "{input}");
    }
}

#[test]
fn pairing_and_exact_pending_operation_survive_restart_without_plaintext_secrets() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    let credentials = MemoryCredentials::default();
    let mut store = Outbox::open(&path, Box::new(credentials.clone())).unwrap();
    store.configure("http://127.0.0.1:43127", "Player").unwrap();
    let expected = store.next().unwrap().unwrap();
    let secret = store.credential().unwrap();
    let profile = store.status().profile;
    assert_eq!(store.status().pending, 1);
    drop(store);
    let mut reopened = Outbox::open(&path, Box::new(credentials)).unwrap();
    let actual = reopened.next().unwrap().unwrap();
    assert!(expected == actual);
    assert_eq!(profile, reopened.status().profile);
    assert!(!reopened.status().connected);
    let bytes = std::fs::read(&path).unwrap();
    assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
    assert!(!serde_json::to_string(&reopened.status()).unwrap().contains(&secret));
    let Operation::Pair { participant, .. } = &actual.operation else { panic!("pair") };
    reopened.acknowledge(&actual, &RpcResponse::Paired { participant: participant.clone() }).unwrap();
    assert_eq!(reopened.status().pending, 0);
    assert!(reopened.status().paired);
}

#[test]
fn rejected_invitation_is_retained_with_its_exact_identity_and_credential_reference() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    let vault = MemoryCredentials::default();
    let mut store = paired(&path, vault.clone());
    let room = RoomId::new(&"a".repeat(32)).unwrap();
    let secret = "b".repeat(64);
    let id = store.enqueue(Operation::Join { room, invitation: secret.clone() }).unwrap();
    let original = store.next().unwrap().unwrap();
    store.mark_error(&Error::Rejected { code: "unauthorized".into(), message: "Denied".into() }, Some(id), true).unwrap();
    assert!(store.status().blocked);
    drop(store);
    let mut store = Outbox::open(&path, Box::new(vault)).unwrap();
    assert_eq!(store.status().pending, 1);
    store.retry().unwrap();
    assert!(original == store.next().unwrap().unwrap());
    store.mark_error(&Error::Invalid("Rejected".into()), Some(id), true).unwrap();
    store.enqueue(Operation::Apply { room, expected_revision: 0, action: Box::new(Action::Ready { ready: true }) }).unwrap();
    store.retain_rejected().unwrap();
    assert_eq!(store.status().pending, 0);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(db.query_row("SELECT COUNT(*) FROM outbox WHERE retained=1", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    assert!(!std::fs::read(&path).unwrap().windows(secret.len()).any(|w| w == secret.as_bytes()));
}

#[test]
fn acknowledgment_and_authorized_room_view_commit_together() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    let vault = MemoryCredentials::default();
    let mut store = paired(&path, vault.clone());
    let profile = store.status().profile.unwrap();
    let room = Room::new(RoomId::new(&"a".repeat(32)).unwrap(), profile.clone(), Mode::Animation { rotations: 2 }, None).unwrap();
    store.enqueue(Operation::Create { mode: Mode::Animation { rotations: 2 }, timer_ms: None }).unwrap();
    let request = store.next().unwrap().unwrap();
    let view = room.view(profile.id).unwrap();
    store.acknowledge(&request, &RpcResponse::Room { view: Box::new(view.clone()), outcome: None }).unwrap();
    drop(store);
    let store = Outbox::open(&path, Box::new(vault)).unwrap();
    assert_eq!(store.status().room, Some(view));
    assert_eq!(store.status().pending, 0);
}

#[test]
fn disconnected_leave_ack_clears_lobby_membership_keeps_connection_active_and_allows_rejoin() {
    use photocraft_party::{DeviceId, Participant, ParticipantId};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    let vault = MemoryCredentials::default();
    let mut store = paired(&path, vault.clone());
    let profile = store.status().profile.unwrap();
    let guest =
        Participant { id: ParticipantId::new(&"2".repeat(32)).unwrap(), device: DeviceId::new(&"3".repeat(32)).unwrap(), display_name: "Friend".into() };
    let mut room = Room::new(RoomId::new(&"1".repeat(32)).unwrap(), profile.clone(), Mode::Animation { rotations: 2 }, None).unwrap();
    room.apply(guest.id, room.revision(), 0, Action::Join { participant: guest }).unwrap();
    store.update_poll(room.view(profile.id).unwrap()).unwrap();
    let invite_id = store.enqueue(Operation::Invite { room: room.id(), secret: "4".repeat(64), expires_in_ms: 1000, uses: 1 }).unwrap();
    store.acknowledge(&store.next().unwrap().unwrap(), &RpcResponse::Invitation { id: invite_id, expires_at_ms: 1000 }).unwrap();
    assert!(store.invitation().unwrap().is_some());
    store.enqueue(Operation::Apply { room: room.id(), expected_revision: room.revision(), action: Box::new(Action::Leave) }).unwrap();
    let leave = store.next().unwrap().unwrap();
    room.apply(profile.id, room.revision(), 0, Action::Leave).unwrap();
    store.acknowledge(&leave, &RpcResponse::Disconnected).unwrap();
    assert_eq!(store.status().pending, 0);
    assert!(store.status().room.is_none());
    assert!(store.invitation().unwrap().is_none());
    assert!(store.active());
    assert!(store.status().polling);
    assert!(store.status().connected);
    drop(store);
    let mut store = Outbox::open(&path, Box::new(vault)).unwrap();
    assert_eq!(store.status().pending, 0);
    assert!(store.status().room.is_none());
    assert!(store.status().paired);
    assert!(store.active());
    assert!(store.status().polling);
    assert!(!store.status().connected);
    assert_eq!(store.status().profile, Some(profile.clone()));
    store.enqueue(Operation::Join { room: room.id(), invitation: "5".repeat(64) }).unwrap();
    room.apply(profile.id, room.revision(), 0, Action::Join { participant: profile.clone() }).unwrap();
    store.acknowledge(&store.next().unwrap().unwrap(), &RpcResponse::Room { view: Box::new(room.view(profile.id).unwrap()), outcome: None }).unwrap();
    assert_eq!(store.status().pending, 0);
    assert!(store.active());
    assert!(store.status().polling);
    assert!(store.status().connected);
    assert_eq!(store.status().room.as_ref().map(|view| view.id), Some(room.id()));
}

#[test]
fn temporary_disconnect_retains_assignment_while_room_leave_departs_all_phases_and_persists_across_reopen_and_relogin() {
    use photocraft_party::room::Phase;
    use photocraft_party::{DeviceId, GameId, Participant, ParticipantId, ProjectId};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    let vault = MemoryCredentials::default();
    let endpoint = "https://private.example:43127";
    let mut store = Outbox::open(&path, Box::new(vault.clone())).unwrap();
    let login = store.prepare_hosted_login(endpoint, "Host", None).unwrap();
    let profile_id = ParticipantId::new(&"1".repeat(32)).unwrap();
    let now_ms = u64::try_from(chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).timestamp_millis()).unwrap();
    store
        .install_hosted_session(
            endpoint,
            &photocraft_room_client::hosted_auth::Session {
                profile: profile_id,
                device: login.device,
                label: login.label,
                token: "a".repeat(64),
                device_credential: login.device_proof.clone(),
                expires_at_ms: now_ms + 3_600_000,
            },
        )
        .unwrap();
    let profile = store.status().profile.unwrap();
    let guest =
        Participant { id: ParticipantId::new(&"2".repeat(32)).unwrap(), device: DeviceId::new(&"3".repeat(32)).unwrap(), display_name: "Friend".into() };

    // 1. Solo lobby leave clears room without pausing account polling or canvas access.
    let solo = Room::new(RoomId::new(&"9".repeat(32)).unwrap(), profile.clone(), Mode::ExquisiteCorpse, None).unwrap();
    store.update_poll(solo.view(profile.id).unwrap()).unwrap();
    store.enqueue(Operation::Apply { room: solo.id(), expected_revision: solo.revision(), action: Box::new(Action::Leave) }).unwrap();
    store.acknowledge(&store.next().unwrap().unwrap(), &RpcResponse::Disconnected).unwrap();
    assert!(store.status().room.is_none());
    assert!(store.active() && store.status().polling);
    assert!(photocraft_room_client::world_worker::WorldAccess::from_room(&store).unwrap().is_some());

    // 2. Intentional temporary disconnect during an active game keeps room + assignment paused for Reconnect.
    let mut room = Room::new(RoomId::new(&"1".repeat(32)).unwrap(), profile.clone(), Mode::Animation { rotations: 1 }, None).unwrap();
    room.apply(guest.id, room.revision(), 0, Action::Join { participant: guest.clone() }).unwrap();
    for actor in [profile.id, guest.id] {
        room.apply(actor, room.revision(), 0, Action::Ready { ready: true }).unwrap();
    }
    room.apply(
        profile.id,
        room.revision(),
        0,
        Action::Start { game: GameId::new(&"4".repeat(32)).unwrap(), projects: (10..14).map(|n| ProjectId::new(&format!("{n:032x}")).unwrap()).collect() },
    )
    .unwrap();
    let before = room.view(profile.id).unwrap();
    store.update_poll(before.clone()).unwrap();
    let assigned_id = before.assignment.as_ref().unwrap().assignment.id;
    store.save_note(photocraft_room_client::NoteDraft { assignment: assigned_id, note: "Keep this handoff note".into() }).unwrap();
    store.enqueue(Operation::Disconnect { room: room.id() }).unwrap();
    store.stop_polling().unwrap();
    let disconnect = store.next().unwrap().unwrap();
    store.acknowledge(&disconnect, &RpcResponse::Disconnected).unwrap();
    assert!(!store.active() && !store.status().polling);
    assert_eq!(store.status().room.as_ref().and_then(|view| view.assignment.clone()), before.assignment);
    drop(store);
    let mut store = Outbox::open(&path, Box::new(vault.clone())).unwrap();
    assert!(!store.active() && !store.status().polling);
    assert_eq!(store.status().room.as_ref().and_then(|view| view.assignment.clone()), before.assignment);
    store.retry().unwrap();
    assert!(store.active() && store.status().polling);

    // 3. Explicit Leave in active, revealed, and archived phases departs the room while preserving notes,
    //    and stays departed across restart AND sign-out / sign-in.
    for phase in [Phase::Drawing, Phase::Reveal, Phase::Archived] {
        let mut view = before.clone();
        view.phase = phase;
        if matches!(phase, Phase::Reveal | Phase::Archived) {
            view.assignment = None;
        }
        store.update_poll(view).unwrap();
        store.enqueue(Operation::Apply { room: room.id(), expected_revision: before.revision, action: Box::new(Action::Leave) }).unwrap();
        store.acknowledge(&store.next().unwrap().unwrap(), &RpcResponse::Disconnected).unwrap();
        assert!(store.status().room.is_none(), "{phase:?}");
        assert!(store.active() && store.status().polling, "{phase:?}");
    }
    assert_eq!(store.saved_note(endpoint, room.id(), assigned_id).unwrap().unwrap().note, "Keep this handoff note");

    // Sign out and sign back in: must NOT resurrect the departed room.
    store.sign_out_local().unwrap();
    assert!(!store.status().signed_in && store.status().room.is_none());
    let relogin = store.prepare_hosted_login(endpoint, "Host", None).unwrap();
    store
        .install_hosted_session(
            endpoint,
            &photocraft_room_client::hosted_auth::Session {
                profile: profile.id,
                device: relogin.device,
                label: relogin.label,
                token: "b".repeat(64),
                device_credential: relogin.device_proof,
                expires_at_ms: now_ms + 7_200_000,
            },
        )
        .unwrap();
    assert!(store.status().signed_in && store.active() && store.status().room.is_none());
    drop(store);
    let reopened = Outbox::open(&path, Box::new(vault)).unwrap();
    assert!(reopened.status().signed_in && reopened.active() && reopened.status().room.is_none());
    assert_eq!(reopened.saved_note(endpoint, room.id(), assigned_id).unwrap().unwrap().note, "Keep this handoff note");
}

#[test]
fn disconnected_ack_cannot_accept_an_unrelated_room_action() {
    let root = tempfile::tempdir().unwrap();
    let mut store = paired(&root.path().join("rooms.sqlite3"), MemoryCredentials::default());
    store
        .enqueue(Operation::Apply { room: RoomId::new(&"1".repeat(32)).unwrap(), expected_revision: 0, action: Box::new(Action::Ready { ready: true }) })
        .unwrap();
    let request = store.next().unwrap().unwrap();
    assert!(store.acknowledge(&request, &RpcResponse::Disconnected).is_err());
    assert_eq!(store.status().pending, 1);
    assert!(request == store.next().unwrap().unwrap());
}

#[test]
fn wrong_acknowledgment_never_drops_pending_work() {
    let root = tempfile::tempdir().unwrap();
    let mut store = paired(&root.path().join("rooms.sqlite3"), MemoryCredentials::default());
    store.enqueue(Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None }).unwrap();
    let request = store.next().unwrap().unwrap();
    assert!(store.acknowledge(&request, &RpcResponse::Revoked).is_err());
    assert_eq!(store.status().pending, 1);
    assert!(request == store.next().unwrap().unwrap());
}

#[test]
fn corrupted_pending_request_is_reported_without_sending_or_overwriting_it() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    let vault = MemoryCredentials::default();
    let mut store = paired(&path, vault.clone());
    store.enqueue(Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None }).unwrap();
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute("UPDATE outbox SET body=x'7b7d'", []).unwrap();
    drop(db);
    assert!(Outbox::open(&path, Box::new(vault)).is_err());
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(db.query_row("SELECT body FROM outbox", [], |row| row.get::<_, Vec<u8>>(0)).unwrap(), b"{}");
}

#[test]
fn future_database_schema_is_preserved() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    drop(paired(&path, MemoryCredentials::default()));
    let db = rusqlite::Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 99).unwrap();
    drop(db);
    let before = std::fs::read(&path).unwrap();
    assert!(Outbox::open(&path, Box::new(MemoryCredentials::default())).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn byte_limit_failure_keeps_previously_durable_outbox() {
    let root = tempfile::tempdir().unwrap();
    let mut store = paired(&root.path().join("rooms.sqlite3"), MemoryCredentials::default());
    let room = RoomId::new(&"a".repeat(32)).unwrap();
    store.enqueue(Operation::Apply { room, expected_revision: 0, action: Box::new(Action::Ready { ready: true }) }).unwrap();
    let first = store.next().unwrap().unwrap();
    assert!(store.enqueue(Operation::Apply { room, expected_revision: 0, action: Box::new(Action::End { reason: "x".repeat(300_000) }) }).is_err());
    assert_eq!(store.status().pending, 1);
    assert!(first == store.next().unwrap().unwrap());
}

fn one_response(response: String) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(stream) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("Test listener did not accept a request: {error}"),
            }
        };
        // Windows may inherit the listener's nonblocking mode on accept. The
        // accept loop is bounded separately; request IO must wait for bytes with
        // deadlines instead of racing the client's first write with WouldBlock.
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        stream.set_write_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut bytes = [0u8; 8192];
        let _ = stream.read(&mut bytes).unwrap();
        stream.write_all(response.as_bytes()).unwrap();
    });
    (endpoint, handle)
}

#[test]
fn transport_never_follows_redirects_or_echoes_remote_secret_errors() {
    let root = tempfile::tempdir().unwrap();
    let mut store = paired(&root.path().join("rooms.sqlite3"), MemoryCredentials::default());
    store.enqueue(Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None }).unwrap();
    let request = store.next().unwrap().unwrap();
    let credential = store.credential().unwrap();
    let transport = Transport::new(None).unwrap();
    let body = format!(r#"{{"code":"unauthorized","message":"{credential}"}}"#);
    let (endpoint, handle) = one_response(format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    let error = transport.call(&endpoint, &credential, &request).unwrap_err();
    assert!(!error.to_string().contains(&credential));
    handle.join().unwrap();
    let (endpoint, handle) =
        one_response("HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into());
    assert!(matches!(transport.call(&endpoint, &credential, &request), Err(Error::Rejected { .. })));
    handle.join().unwrap();
}

#[test]
fn oversized_service_response_is_rejected_before_allocation() {
    let root = tempfile::tempdir().unwrap();
    let store = paired(&root.path().join("rooms.sqlite3"), MemoryCredentials::default());
    let request = photocraft_party::protocol::RpcRequest {
        protocol_version: photocraft_party::protocol::PROTOCOL_VERSION,
        request_id: photocraft_party::RequestId::new(&"a".repeat(32)).unwrap(),
        operation: Operation::Poll { room: RoomId::new(&"b".repeat(32)).unwrap(), after_revision: 0 },
    };
    let (endpoint, handle) = one_response("HTTP/1.1 200 OK\r\nContent-Length: 999999999999\r\nConnection: close\r\n\r\n".into());
    assert!(Transport::new(None).unwrap().call(&endpoint, &store.credential().unwrap(), &request).is_err());
    handle.join().unwrap();
}

#[cfg(windows)]
#[test]
fn real_windows_credential_manager_round_trip_and_cleanup() {
    let vault = photocraft_room_client::WindowsCredentials;
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).unwrap();
    let namespace = format!("test-{}", random.iter().map(|v| format!("{v:02x}")).collect::<String>());
    let secret = "c".repeat(64);
    vault.set(&namespace, "roundtrip", &secret).unwrap();
    let read = photocraft_room_client::WindowsCredentials.get(&namespace, "roundtrip").unwrap();
    let result = read.as_deref() == Some(&secret);
    vault.remove(&namespace, "roundtrip").unwrap();
    assert!(result);
    assert!(vault.get(&namespace, "roundtrip").unwrap().is_none());
}

#[test]
fn transfer_freeze_is_prepended_once_and_survives_client_restart() {
    use photocraft_party::room::{Assignment, AssignmentView, Phase};
    use photocraft_party::{AssetHash, AssetRef, AssignmentId, CheckpointId, CheckpointRef, GameId, ProjectId, ReplayId, ReplayRef, Submission, SubmissionId};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    let vault = MemoryCredentials::default();
    let mut store = paired(&path, vault.clone());
    let profile = store.status().profile.unwrap();
    let room = Room::new(RoomId::new(&"a".repeat(32)).unwrap(), profile.clone(), Mode::Animation { rotations: 1 }, Some(1000)).unwrap();
    let mut view = room.view(profile.id).unwrap();
    view.phase = Phase::Transfer;
    view.epoch = 3;
    view.revision = 7;
    let assigned = Assignment {
        id: AssignmentId { game: GameId::new(&"b".repeat(32)).unwrap(), chain: 0, round: 0 },
        player: profile.id,
        project: ProjectId::new(&"c".repeat(32)).unwrap(),
    };
    view.assignment = Some(AssignmentView { assignment: assigned.clone(), submitted: false, reference: None, background: None });
    let checkpoint_asset = AssetRef { hash: AssetHash::new(&"d".repeat(64)).unwrap(), bytes: 4 };
    let image = AssetRef { hash: AssetHash::new(&"e".repeat(64)).unwrap(), bytes: 4 };
    let checkpoint = CheckpointRef { id: CheckpointId::new(&"f".repeat(32)).unwrap(), asset: checkpoint_asset };
    let submission = Submission {
        id: SubmissionId::new(&"1".repeat(32)).unwrap(),
        assignment: assigned.id,
        author: profile.id,
        project: assigned.project,
        revision: 2,
        image,
        checkpoint,
        replay: ReplayRef {
            id: ReplayId::new(&"2".repeat(32)).unwrap(),
            manifest: None,
            baseline: checkpoint,
            end_event: None,
            event_count: 0,
            duration_ms: 0,
        },
        assets: vec![checkpoint_asset, image],
        note: String::new(),
        seam: None,
        extent: None,
        guide: None,
        background: None,
        foreground: None,
    };
    store.update_poll(view.clone()).unwrap();
    let pin = photocraft_room_client::FreezePin { room: view.id, epoch: view.epoch, assignment: assigned.id, project: assigned.project, revision: 2 };
    store.pin_freeze(pin.clone()).unwrap();
    assert!(store.status().submission_project.is_none());
    drop(store);
    let mut store = Outbox::open(&path, Box::new(vault.clone())).unwrap();
    assert_eq!(store.status().freeze_pin, Some(pin.clone()), "first deadline revision survives reopening before heavy preparation");
    assert!(store.pin_freeze(photocraft_room_client::FreezePin { revision: 3, ..pin }).is_err());
    let submit_id = store
        .enqueue(Operation::Apply {
            room: view.id,
            expected_revision: 5,
            action: Box::new(Action::Submit { epoch: view.epoch, submission: submission.clone() }),
        })
        .unwrap();
    assert_eq!(store.status().submission_project, Some(assigned.project));
    store.mark_error(&Error::Rejected { code: "phase".into(), message: "The timer froze".into() }, Some(submit_id), true).unwrap();
    store.update_poll(view.clone()).unwrap();
    store.ensure_transfer_freeze().unwrap();
    assert!(!store.status().blocked);
    assert_eq!(store.status().pending, 2);
    let freeze = store.next().unwrap().unwrap();
    assert!(
        matches!(&freeze.operation,Operation::Apply {action,..} if matches!(action.as_ref(),Action::FreezeReport {submission:record,..} if record == &submission))
    );
    store.ensure_transfer_freeze().unwrap();
    assert_eq!(store.status().pending, 2);
    store.acknowledge(&freeze, &RpcResponse::Room { view: Box::new(view), outcome: None }).unwrap();
    drop(store);
    let mut store = Outbox::open(&path, Box::new(vault)).unwrap();
    store.ensure_transfer_freeze().unwrap();
    assert_eq!(store.status().pending, 1);
    assert_eq!(store.next().unwrap().unwrap().request_id, submit_id);
    assert_eq!(store.status().submission_project, Some(assigned.project));
}

#[test]
fn pending_room_metadata_does_not_mark_a_drawing_as_submitted() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    let vault = MemoryCredentials::default();
    let mut store = paired(&path, vault.clone());
    store.enqueue(Operation::Apply { room: RoomId::new(&"a".repeat(32)).unwrap(), expected_revision: 0, action: Box::new(Action::Pause) }).unwrap();
    assert!(store.status().submission_project.is_none());
    drop(store);
    let store = Outbox::open(path, Box::new(vault)).unwrap();
    assert_eq!(store.status().pending, 1);
    assert!(store.status().submission_project.is_none());
}

#[test]
fn worker_recovers_stale_paused_and_rejected_leave_requests_and_joins_another_room() {
    use photocraft_party::protocol::RpcRequest;
    use photocraft_party::room::Phase;
    use photocraft_party::{DeviceId, Participant, ParticipantId};
    use photocraft_room_client::{ClientCommand, ClientEvent, ClientOptions, Worker};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let host = Participant { id: ParticipantId::new(&"1".repeat(32)).unwrap(), device: DeviceId::new(&"2".repeat(32)).unwrap(), display_name: "Host".into() };
    let laptop =
        Participant { id: ParticipantId::new(&"3".repeat(32)).unwrap(), device: DeviceId::new(&"4".repeat(32)).unwrap(), display_name: "Laptop".into() };
    let old_room_id = RoomId::new(&"a".repeat(32)).unwrap();
    let new_room_id = RoomId::new(&"b".repeat(32)).unwrap();

    let mut old_room = Room::new(old_room_id, host.clone(), Mode::Animation { rotations: 1 }, None).unwrap();
    old_room.apply(laptop.id, old_room.revision(), 0, Action::Join { participant: laptop.clone() }).unwrap();
    let mut old_view = old_room.view(laptop.id).unwrap();
    old_view.phase = Phase::Reveal;
    old_view.revision = 86;
    old_view.members[0].connected = false;

    let mut new_room = Room::new(new_room_id, host, Mode::ExquisiteCorpse, None).unwrap();
    new_room.apply(laptop.id, new_room.revision(), 0, Action::Join { participant: laptop.clone() }).unwrap();
    let new_view = new_room.view(laptop.id).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::clone(&stop);
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ServerMode {
        AcceptCurrentRevision(u64),
        ConflictOnceThenAccept(u64),
        UnauthorizedAlreadyLeft,
        RejectPhasePermanently,
    }
    let mode = Arc::new(Mutex::new(ServerMode::AcceptCurrentRevision(100)));
    let server_mode = Arc::clone(&mode);
    let old_view_server = old_view.clone();
    let new_view_server = new_view.clone();

    let server = std::thread::spawn(move || {
        while !server_stop.load(Ordering::Acquire) {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("fixture accept failed: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 2048];
            let req: Option<RpcRequest> = loop {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break None;
                }
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(split) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&buffer[..split]);
                    if headers.starts_with("GET ") {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        break None;
                    }
                    let len = headers
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                        .unwrap();
                    if buffer.len() >= split + 4 + len {
                        break Some(RpcRequest::decode(&buffer[split + 4..split + 4 + len]).unwrap());
                    }
                }
            };
            let Some(req) = req else { continue };
            let current_mode = *server_mode.lock().unwrap();
            let (http_status, body) = match (&req.operation, current_mode) {
                (Operation::Join { room, .. }, _) if *room == new_room_id => {
                    (200, serde_json::to_vec(&RpcResponse::Room { view: Box::new(new_view_server.clone()), outcome: None }).unwrap())
                }
                (Operation::Poll { room, .. }, _) if *room == new_room_id => {
                    (200, serde_json::to_vec(&RpcResponse::Room { view: Box::new(new_view_server.clone()), outcome: None }).unwrap())
                }
                (Operation::Poll { room, .. }, ServerMode::UnauthorizedAlreadyLeft) if *room == old_room_id => {
                    (403, br#"{"code":"unauthorized","message":"not a member"}"#.to_vec())
                }
                (Operation::Poll { room, .. }, ServerMode::AcceptCurrentRevision(rev) | ServerMode::ConflictOnceThenAccept(rev)) if *room == old_room_id => {
                    let mut v = old_view_server.clone();
                    v.revision = rev;
                    (200, serde_json::to_vec(&RpcResponse::Room { view: Box::new(v), outcome: None }).unwrap())
                }
                (Operation::Poll { room, .. }, ServerMode::RejectPhasePermanently) if *room == old_room_id => {
                    let mut v = old_view_server.clone();
                    v.revision = 120;
                    (200, serde_json::to_vec(&RpcResponse::Room { view: Box::new(v), outcome: None }).unwrap())
                }
                (Operation::Apply { room, expected_revision, action }, ServerMode::AcceptCurrentRevision(rev))
                    if *room == old_room_id && matches!(action.as_ref(), Action::Leave) =>
                {
                    if *expected_revision == rev {
                        (200, serde_json::to_vec(&RpcResponse::Disconnected).unwrap())
                    } else {
                        (409, br#"{"code":"conflict","message":"stale revision"}"#.to_vec())
                    }
                }
                (Operation::Apply { room, expected_revision, action }, ServerMode::ConflictOnceThenAccept(rev))
                    if *room == old_room_id && matches!(action.as_ref(), Action::Leave) =>
                {
                    if *expected_revision < rev {
                        *server_mode.lock().unwrap() = ServerMode::AcceptCurrentRevision(rev);
                        (409, br#"{"code":"conflict","message":"concurrent revision bump"}"#.to_vec())
                    } else {
                        (200, serde_json::to_vec(&RpcResponse::Disconnected).unwrap())
                    }
                }
                (Operation::Apply { room, action, .. }, ServerMode::UnauthorizedAlreadyLeft)
                    if *room == old_room_id && matches!(action.as_ref(), Action::Leave) =>
                {
                    (403, br#"{"code":"unauthorized","message":"not a member"}"#.to_vec())
                }
                (Operation::Apply { room, action, .. }, ServerMode::RejectPhasePermanently)
                    if *room == old_room_id && matches!(action.as_ref(), Action::Leave) =>
                {
                    (409, br#"{"code":"phase","message":"rejected for test"}"#.to_vec())
                }
                _ => panic!("unexpected fixture operation"),
            };
            let reason = match http_status {
                200 => "OK",
                403 => "Forbidden",
                409 => "Conflict",
                _ => "Error",
            };
            write!(stream, "HTTP/1.1 {http_status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
                .unwrap();
            stream.write_all(&body).unwrap();
        }
    });

    let wait_status = |worker: &Worker, pred: &dyn Fn(&photocraft_room_client::ClientStatus) -> bool| -> photocraft_room_client::ClientStatus {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(ClientEvent::Status { status, .. }) = worker.poll()
                && pred(&status)
            {
                return *status;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for expected worker status");
    };

    // Case A: Exact observed Laptop loop — reopened paused Reveal room with stale queued Leave (expected_revision 86 vs server 100),
    //         clicking Reconnect (Retry) refreshes Leave to 100, retains old row, departs room without pausing, and joins new room!
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("rooms.sqlite3");
    let vault = MemoryCredentials::default();
    let mut store = Outbox::open(&path, Box::new(vault.clone())).unwrap();
    let login = store.prepare_hosted_login(&endpoint, "Laptop", None).unwrap();
    let now_ms = u64::try_from(chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).timestamp_millis()).unwrap();
    store
        .install_hosted_session(
            &endpoint,
            &photocraft_room_client::hosted_auth::Session {
                profile: laptop.id,
                device: login.device,
                label: login.label,
                token: "c".repeat(64),
                device_credential: login.device_proof,
                expires_at_ms: now_ms + 3_600_000,
            },
        )
        .unwrap();
    store.update_poll(old_view.clone()).unwrap();
    store.stop_polling().unwrap();
    store.enqueue(Operation::Apply { room: old_room_id, expected_revision: 86, action: Box::new(Action::Leave) }).unwrap();
    drop(store);

    let worker = Worker::start_with_credentials(path.clone(), ClientOptions::default(), Box::new(vault.clone())).unwrap();
    let initial = wait_status(&worker, &|s| !s.polling && s.pending == 1 && s.room.as_ref().map(|r| r.id) == Some(old_room_id));
    assert!(!initial.blocked);
    worker.send(ClientCommand::Retry).unwrap();
    let departed = wait_status(&worker, &|s| s.room.is_none() && s.pending == 0 && s.polling && s.connected && !s.blocked);
    assert!(departed.error.is_none());
    worker.send(ClientCommand::Join { room: new_room_id, invitation: "d".repeat(64) }).unwrap();
    let joined = wait_status(&worker, &|s| s.room.as_ref().map(|r| r.id) == Some(new_room_id) && s.pending == 0 && s.polling && s.connected);
    assert_eq!(joined.room.unwrap().id, new_room_id);
    drop(worker);

    let retained_count: i64 = rusqlite::Connection::open(&path).unwrap().query_row("SELECT COUNT(*) FROM outbox WHERE retained=1", [], |r| r.get(0)).unwrap();
    assert_eq!(retained_count, 1, "superseded stale Leave remains retained for audit");

    // Case B: Sub-250ms concurrent revision bump on Leave (409 conflict) auto-polls, refreshes, and departs cleanly.
    let mut store = Outbox::open(&path, Box::new(vault.clone())).unwrap();
    let mut stale_view = old_view.clone();
    stale_view.revision = 100;
    store.update_poll(stale_view).unwrap();
    drop(store);
    *mode.lock().unwrap() = ServerMode::ConflictOnceThenAccept(105);
    let worker = Worker::start_with_credentials(path.clone(), ClientOptions::default(), Box::new(vault.clone())).unwrap();
    wait_status(&worker, &|s| s.room.as_ref().map(|r| r.id) == Some(old_room_id));
    worker.send(ClientCommand::Action(Box::new(Action::Leave))).unwrap();
    wait_status(&worker, &|s| s.room.is_none() && s.pending == 0 && s.polling && !s.blocked);
    drop(worker);

    // Case C: Already-removed room (403 unauthorized on Poll/Leave) completes departure cleanly.
    let mut store = Outbox::open(&path, Box::new(vault.clone())).unwrap();
    store.update_poll(old_view.clone()).unwrap();
    drop(store);
    *mode.lock().unwrap() = ServerMode::UnauthorizedAlreadyLeft;
    let worker = Worker::start_with_credentials(path.clone(), ClientOptions::default(), Box::new(vault.clone())).unwrap();
    wait_status(&worker, &|s| s.room.as_ref().map(|r| r.id) == Some(old_room_id));
    worker.send(ClientCommand::Action(Box::new(Action::Leave))).unwrap();
    wait_status(&worker, &|s| s.room.is_none() && s.pending == 0 && s.polling && !s.blocked && s.error.is_none());
    drop(worker);

    // Case D: Permanent non-conflict rejection exposes blocked state, and RetainRejected retains the record and exits the stuck room.
    let mut store = Outbox::open(&path, Box::new(vault.clone())).unwrap();
    let mut current_view = old_view;
    current_view.revision = 120;
    store.update_poll(current_view).unwrap();
    drop(store);
    *mode.lock().unwrap() = ServerMode::RejectPhasePermanently;
    let worker = Worker::start_with_credentials(path.clone(), ClientOptions::default(), Box::new(vault.clone())).unwrap();
    wait_status(&worker, &|s| s.room.as_ref().map(|r| r.id) == Some(old_room_id));
    worker.send(ClientCommand::Action(Box::new(Action::Leave))).unwrap();
    wait_status(&worker, &|s| s.blocked && s.pending == 1);
    worker.send(ClientCommand::RetainRejected).unwrap();
    wait_status(&worker, &|s| s.room.is_none() && s.pending == 0 && !s.blocked && s.polling && s.error.is_none());
    drop(worker);

    stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(endpoint.strip_prefix("http://").unwrap());
    server.join().unwrap();
}

#[test]
fn legacy_v1_retained_and_pending_outbox_rows_open_upgrade_and_preserve_audit() {
    use photocraft_party::{
        RequestId,
        protocol::{PROTOCOL_VERSION, RpcRequest},
    };
    use photocraft_room_client::{ClientEvent, ClientOptions, Worker};
    use sha2::{Digest, Sha256};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rooms.sqlite3");
    let vault = MemoryCredentials::default();
    let mut store = paired(&path, vault.clone());
    let profile = store.status().profile.unwrap();
    let room_id = RoomId::new("a9f543c2bc7ce7bc22ec44552f1dc7e7").unwrap();
    let room = Room::new(room_id, profile.clone(), Mode::ExquisiteCorpse, None).unwrap();
    store.update_poll(room.view(profile.id).unwrap()).unwrap();
    drop(store);

    // Inject a retained v1 rejected audit row (matching pre-QOL-007 k65-hosted profiles)
    // and an unsent pending v1 Leave row.
    let retained_v1 = RpcRequest {
        protocol_version: 1,
        request_id: RequestId::new("4bda8028a8aaa9b5a1a82a34bf60734c").unwrap(),
        operation: Operation::Apply { room: room_id, expected_revision: 3, action: Box::new(Action::Leave) },
    };
    let retained_body = serde_json::to_vec(&retained_v1).unwrap();
    let retained_digest = format!("{:x}", Sha256::digest(&retained_body));
    let pending_v1 = RpcRequest {
        protocol_version: 1,
        request_id: RequestId::new("5cdb9139b9bbb0c6b2b93b450171845d").unwrap(),
        operation: Operation::Apply { room: room_id, expected_revision: 1, action: Box::new(Action::Leave) },
    };
    let pending_body = serde_json::to_vec(&pending_v1).unwrap();
    let pending_digest = format!("{:x}", Sha256::digest(&pending_body));
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute(
            "INSERT INTO outbox(seq,request_id,body,digest,secret_key,rejected,retained) VALUES(6,?1,?2,?3,NULL,?4,1)",
            rusqlite::params![retained_v1.request_id.as_str(), &retained_body, &retained_digest, "conflict: retained local work is unchanged"],
        )
        .unwrap();
        db.execute(
            "INSERT INTO outbox(seq,request_id,body,digest,secret_key,rejected,retained) VALUES(7,?1,?2,?3,NULL,NULL,0)",
            rusqlite::params![pending_v1.request_id.as_str(), &pending_body, &pending_digest],
        )
        .unwrap();
    }

    // Reopening Outbox succeeds without mutating the historical retained v1 audit row,
    // and upgrades the pending v1 request to PROTOCOL_VERSION in memory for wire send + ack.
    let mut reopened = Outbox::open(&path, Box::new(vault.clone())).unwrap();
    assert_eq!(reopened.status().pending, 1);
    let next = reopened.next().unwrap().expect("pending legacy v1 request");
    assert_eq!(next.protocol_version, PROTOCOL_VERSION);
    assert_eq!(next.request_id, pending_v1.request_id);
    assert!(next.operation == pending_v1.operation);
    reopened.acknowledge(&next, &RpcResponse::Disconnected).unwrap();
    assert_eq!(reopened.status().pending, 0);
    assert!(reopened.status().room.is_none());
    drop(reopened);

    // Retained v1 audit bytes and digest remain byte-identical on disk.
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        let (stored_body, stored_digest): (Vec<u8>, String) =
            db.query_row("SELECT body,digest FROM outbox WHERE seq=6 AND retained=1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(stored_body, retained_body);
        assert_eq!(stored_digest, retained_digest);
    }

    // Starting the background Worker on the DB with a retained v1 audit row stays alive and publishes status.
    let worker = Worker::start_with_credentials(path.clone(), ClientOptions::default(), Box::new(vault.clone())).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut saw_status = false;
    while std::time::Instant::now() < deadline {
        match worker.poll() {
            Ok(ClientEvent::Status { status, .. }) => {
                assert!(status.error.is_none(), "unexpected startup error: {:?}", status.error);
                saw_status = true;
                break;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::TryRecvError::Empty) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => panic!("room worker stopped on retained v1 outbox row"),
        }
    }
    assert!(saw_status, "worker should publish healthy startup status");
    drop(worker);

    // Future or zero protocol versions stored in outbox must still be rejected.
    for bad_version in [0u16, PROTOCOL_VERSION + 1] {
        let bad_dir = tempfile::tempdir().unwrap();
        let bad_path = bad_dir.path().join("bad.sqlite3");
        std::fs::copy(&path, &bad_path).unwrap();
        let bad_req = RpcRequest {
            protocol_version: bad_version,
            request_id: RequestId::new("6dec0240c0ccc1d7c3ca4c561282956e").unwrap(),
            operation: Operation::Apply { room: room_id, expected_revision: 1, action: Box::new(Action::Leave) },
        };
        let bad_body = serde_json::to_vec(&bad_req).unwrap();
        let bad_digest = format!("{:x}", Sha256::digest(&bad_body));
        let db = rusqlite::Connection::open(&bad_path).unwrap();
        db.execute(
            "INSERT INTO outbox(seq,request_id,body,digest,secret_key,rejected,retained) VALUES(9,?1,?2,?3,NULL,NULL,1)",
            rusqlite::params![bad_req.request_id.as_str(), &bad_body, &bad_digest],
        )
        .unwrap();
        drop(db);
        assert!(Outbox::open(&bad_path, Box::new(vault.clone())).is_err(), "bad version {bad_version} must be rejected");
    }
}
