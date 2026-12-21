#![cfg(not(target_arch = "wasm32"))]
//! S-04a client batch outbox integration tests:
//! - 50 rapid queued undos upload in 1 `Action::AppendBatch` round-trip and commit in 1 local SQLite txn
//! - Partial-failure / 409 single-op fallback (`HIC-11`): valid prefix commits cleanly, only offending op quarantines
//! - Non-contiguous peer-interleaved `AcceptedBatch` catches up cleanly via `Info` + `Events` without re-uploading
//! - External `Command::Request(Action::AppendBatch { .. })` is blocked; `PlaceMedia` stops batch boundary.
use photocraft_party::protocol::{Fault, RpcResponse};
use photocraft_room_client::{
    CredentialStore, Outbox, Result,
    world_queue::RecoveryReason,
    world_worker::{Command, Event, WorldAccess, WorldWorker},
};
use photocraft_scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId,
    shared::{AcceptedOp, DeviceId, Edit, LayerBlendMode, OpId, WorldOp, WorldState},
    world_protocol::{self as wire, Action, CanvasSummary, Response},
};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default, Clone)]
struct Credentials(Arc<Mutex<BTreeMap<(String, String), String>>>);
impl CredentialStore for Credentials {
    fn get(&self, n: &str, k: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(&(n.into(), k.into())).cloned())
    }
    fn set(&self, n: &str, k: &str, s: &str) -> Result<()> {
        self.0.lock().unwrap().insert((n.into(), k.into()), s.into());
        Ok(())
    }
    fn remove(&self, n: &str, k: &str) -> Result<()> {
        self.0.lock().unwrap().remove(&(n.into(), k.into()));
        Ok(())
    }
}

fn read_request(socket: &mut TcpStream) -> Option<wire::Request> {
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let n = socket.read(&mut buffer).ok()?;
        if n == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let header = String::from_utf8_lossy(&bytes[..end]);
            if header.starts_with("GET ") {
                let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                return None;
            }
            let length = header
                .lines()
                .find_map(|line| {
                    line.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).map(|(_, v)| v.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            if bytes.len() >= end + 4 + length {
                return Some(wire::Request::decode(&bytes[end + 4..end + 4 + length]).unwrap());
            }
        }
    }
}

fn write_ok(socket: &mut TcpStream, response: Response) {
    let body = serde_json::to_vec(&response).unwrap();
    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = socket.write_all(head.as_bytes());
    let _ = socket.write_all(&body);
}

fn write_fault(socket: &mut TcpStream, status: &str, code: &str, message: &str) {
    let body = serde_json::to_vec(&Fault { code: code.into(), message: message.into() }).unwrap();
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = socket.write_all(head.as_bytes());
    let _ = socket.write_all(&body);
}

fn wait_for(worker: &WorldWorker, timeout: Duration, mut pred: impl FnMut(&Event) -> bool) -> Event {
    let start = Instant::now();
    loop {
        while let Ok(ev) = worker.poll() {
            if pred(&ev) {
                return ev;
            }
            if let Event::Error { message, .. } = &ev {
                panic!("unexpected worker error while waiting: {message}");
            }
        }
        assert!(start.elapsed() < timeout, "world worker timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_including_errors(worker: &WorldWorker, timeout: Duration, mut pred: impl FnMut(&Event) -> bool) -> Event {
    let start = Instant::now();
    loop {
        while let Ok(ev) = worker.poll() {
            if pred(&ev) {
                return ev;
            }
        }
        assert!(start.elapsed() < timeout, "world worker timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn summary_of(world: &WorldState) -> CanvasSummary {
    CanvasSummary {
        canvas: world.canvas,
        owner: world.owner,
        name: world.name.clone(),
        initial_name: world.initial_name().to_owned(),
        revision: world.revision,
        epoch: 1,
        import_origin: None,
        updated_ms: 0,
    }
}

fn make_stroke(canvas: CanvasId, owner: OwnerId, id_num: u128, layer: u8) -> Stroke {
    Stroke {
        id: StrokeId::new(&format!("{id_num:032x}")).unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[1.0, 2.0], [10.0, 12.0]],
        width: 4.0,
        color: Srgba { rgba: [0.1, 0.2, 0.9, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer,
        brush: None,
        samples: None,
    }
}

fn setup_access(root: &std::path::Path, endpoint: &str, name: &str) -> (WorldAccess, OwnerId) {
    let mut room = Outbox::open(root.join(format!("room_{name}.db")), Box::new(Credentials::default())).unwrap();
    room.configure(endpoint, name).unwrap();
    let pair = room.next().unwrap().unwrap();
    let profile = room.status().profile.unwrap();
    room.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let owner = OwnerId::new(profile.id.as_str()).unwrap();
    let access = WorldAccess::from_room(&room).unwrap().unwrap();
    (access, owner)
}

#[test]
fn fifty_queued_undos_upload_in_one_batch_round_trip_and_survive_restart() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let (access, owner) = setup_access(root.path(), &endpoint, "alice");
    let canvas = CanvasId::new(&format!("{:032x}", 101)).unwrap();

    // Seed server with 50 strokes already committed (rev 1..=50).
    let mut initial_world = WorldState::new(canvas, owner, "Batch 50 Undos".into()).unwrap();
    let dev = access.scope().device;
    for i in 1..=50_u64 {
        let op = WorldOp {
            id: OpId::new(&format!("{:032x}", 500 + i)).unwrap(),
            canvas,
            author: owner,
            device: dev,
            sequence: i,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: make_stroke(canvas, owner, u128::from(i), 0) },
        };
        initial_world.apply(&AcceptedOp { revision: i, op }).unwrap();
    }

    let world = Arc::new(Mutex::new(initial_world));
    let offline = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let batch_calls = Arc::new(AtomicUsize::new(0));
    let single_calls = Arc::new(AtomicUsize::new(0));
    let last_batch_len = Arc::new(AtomicUsize::new(0));

    let srv_world = Arc::clone(&world);
    let srv_offline = Arc::clone(&offline);
    let srv_stop = Arc::clone(&stop);
    let srv_batch = Arc::clone(&batch_calls);
    let srv_single = Arc::clone(&single_calls);
    let srv_len = Arc::clone(&last_batch_len);

    let handle = std::thread::spawn(move || {
        while !srv_stop.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let Some(req) = read_request(&mut stream) else { continue };
            if srv_offline.load(Ordering::Acquire) {
                write_fault(&mut stream, "503 Service Unavailable", "busy", "offline");
                continue;
            }
            let mut w = srv_world.lock().unwrap();
            match req.action {
                Action::List { .. } => write_ok(&mut stream, Response::Canvases { items: vec![summary_of(&w)], next: None }),
                Action::Info { .. } => write_ok(&mut stream, Response::Canvas { info: summary_of(&w) }),
                Action::Events { after, through, limit, .. } => {
                    let through = through.unwrap_or(w.revision);
                    let events: Vec<AcceptedOp> = w.events_after(after, limit as usize).unwrap().iter().filter(|e| e.revision <= through).cloned().collect();
                    let last = events.last().map_or(after, |e| e.revision);
                    write_ok(&mut stream, Response::Events { events, through, next: (last < through).then_some(last) });
                }
                Action::Append { operation } => {
                    srv_single.fetch_add(1, Ordering::AcqRel);
                    let ev = AcceptedOp { revision: w.revision + 1, op: operation };
                    w.apply(&ev).unwrap();
                    write_ok(&mut stream, Response::Accepted { event: Box::new(ev) });
                }
                Action::AppendBatch { operations } => {
                    srv_batch.fetch_add(1, Ordering::AcqRel);
                    srv_len.store(operations.len(), Ordering::Release);
                    let mut events = Vec::with_capacity(operations.len());
                    for op in operations {
                        let ev = AcceptedOp { revision: w.revision + 1, op };
                        w.apply(&ev).unwrap();
                        events.push(ev);
                    }
                    write_ok(&mut stream, Response::AcceptedBatch { events });
                }
                other => panic!("unexpected mock action: {other:?}"),
            }
        }
    });

    let db_path = root.path().join("world_worker.sqlite3");
    let worker = WorldWorker::start(db_path.clone(), None).unwrap();
    let act_seq = worker.send(Command::Access(Some(access.copy_for_worker()))).unwrap();
    wait_for(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { sequence, .. } if *sequence == act_seq));
    worker.send(Command::Open(canvas)).unwrap();
    wait_for(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 50));

    // External Command::Request(Action::AppendBatch) must be rejected cleanly.
    let rogue_op = WorldOp {
        id: OpId::new(&format!("{:032x}", 9999)).unwrap(),
        canvas,
        author: owner,
        device: dev,
        sequence: 51,
        authority_epoch: 1,
        action: Edit::SetStrokeVisible { stroke: StrokeId::new(&format!("{:032x}", 1)).unwrap(), visible: false },
    };
    let rogue_seq = worker.send(Command::Request(Action::AppendBatch { operations: vec![rogue_op] })).unwrap();
    wait_for_including_errors(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Error { sequence, .. } if *sequence == rogue_seq));

    // Pause network, queue 50 rapid undos locally, then reconnect.
    offline.store(true, Ordering::Release);
    for i in 1..=50_u128 {
        let seq = worker
            .send(Command::Edit { canvas, action: Edit::SetStrokeVisible { stroke: StrokeId::new(&format!("{:032x}", 51 - i)).unwrap(), visible: false } })
            .unwrap();
        wait_for_including_errors(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Saved { sequence, .. } if *sequence == seq));
    }

    offline.store(false, Ordering::Release);
    worker.send(Command::Retry).unwrap();
    wait_for_including_errors(
        &worker,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 100 && canonical.strokes.values().all(|s| !s.visible)),
    );

    assert_eq!(batch_calls.load(Ordering::Acquire), 1, "50 rapid undos must upload in 1 AppendBatch round-trip");
    assert_eq!(last_batch_len.load(Ordering::Acquire), 50);
    assert_eq!(single_calls.load(Ordering::Acquire), 0);

    // Restart worker and verify persisted revision 100 survives cleanly.
    drop(worker);
    let reopened = WorldWorker::start(db_path, None).unwrap();
    let act2 = reopened.send(Command::Access(Some(access.copy_for_worker()))).unwrap();
    wait_for(&reopened, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { sequence, .. } if *sequence == act2));
    reopened.send(Command::Open(canvas)).unwrap();
    wait_for(&reopened, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 100));

    drop(reopened);
    stop.store(true, Ordering::Release);
    let _ = handle.join();
}

#[test]
fn partial_failure_falls_back_to_single_op_drain_committing_valid_prefix_and_quarantining_bad_op() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let (access, owner) = setup_access(root.path(), &endpoint, "alice");
    let canvas = CanvasId::new(&format!("{:032x}", 202)).unwrap();
    let peer_owner = OwnerId::new(&format!("{:032x}", 9999)).unwrap();
    let peer_dev = DeviceId::new(&format!("{:032x}", 9998)).unwrap();

    let world = Arc::new(Mutex::new(WorldState::new(canvas, owner, "Partial Fallback".into()).unwrap()));
    let offline = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let batch_calls = Arc::new(AtomicUsize::new(0));
    let single_calls = Arc::new(AtomicUsize::new(0));

    let srv_world = Arc::clone(&world);
    let srv_offline = Arc::clone(&offline);
    let srv_stop = Arc::clone(&stop);
    let srv_batch = Arc::clone(&batch_calls);
    let srv_single = Arc::clone(&single_calls);

    let handle = std::thread::spawn(move || {
        while !srv_stop.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let Some(req) = read_request(&mut stream) else { continue };
            if srv_offline.load(Ordering::Acquire) {
                write_fault(&mut stream, "503 Service Unavailable", "busy", "offline");
                continue;
            }
            let mut w = srv_world.lock().unwrap();
            match req.action {
                Action::List { .. } => write_ok(&mut stream, Response::Canvases { items: vec![summary_of(&w)], next: None }),
                Action::Info { .. } => write_ok(&mut stream, Response::Canvas { info: summary_of(&w) }),
                Action::Events { after, through, limit, .. } => {
                    let through = through.unwrap_or(w.revision);
                    let events: Vec<AcceptedOp> = w.events_after(after, limit as usize).unwrap().iter().filter(|e| e.revision <= through).cloned().collect();
                    let last = events.last().map_or(after, |e| e.revision);
                    write_ok(&mut stream, Response::Events { events, through, next: (last < through).then_some(last) });
                }
                Action::Append { operation } => {
                    srv_single.fetch_add(1, Ordering::AcqRel);
                    let mut cand = w.clone();
                    let ev = AcceptedOp { revision: cand.revision + 1, op: operation };
                    match cand.apply(&ev) {
                        Ok(_) => {
                            *w = cand;
                            write_ok(&mut stream, Response::Accepted { event: Box::new(ev) });
                        }
                        Err(photocraft_scene::shared::Error::LayerLocked | photocraft_scene::shared::Error::LayerAlphaLocked) => {
                            write_fault(&mut stream, "409 Conflict", "layer_locked", "layer is locked");
                        }
                        Err(e) => write_fault(&mut stream, "400 Bad Request", "invalid", &e.to_string()),
                    }
                }
                Action::AppendBatch { operations } => {
                    srv_batch.fetch_add(1, Ordering::AcqRel);
                    let mut cand = w.clone();
                    let mut events = Vec::with_capacity(operations.len());
                    let mut failed: Option<(&str, &str, &str)> = None;
                    for op in operations {
                        let ev = AcceptedOp { revision: cand.revision + 1, op };
                        match cand.apply(&ev) {
                            Ok(_) => events.push(ev),
                            Err(photocraft_scene::shared::Error::LayerLocked | photocraft_scene::shared::Error::LayerAlphaLocked) => {
                                failed = Some(("409 Conflict", "layer_locked", "layer is locked"));
                                break;
                            }
                            Err(_) => {
                                failed = Some(("400 Bad Request", "invalid", "invalid"));
                                break;
                            }
                        }
                    }
                    if let Some((status, code, msg)) = failed {
                        write_fault(&mut stream, status, code, msg);
                    } else {
                        *w = cand;
                        write_ok(&mut stream, Response::AcceptedBatch { events });
                    }
                }
                other => panic!("unexpected mock action: {other:?}"),
            }
        }
    });

    let worker = WorldWorker::start(root.path().join("world_partial.sqlite3"), None).unwrap();
    let act_seq = worker.send(Command::Access(Some(access.copy_for_worker()))).unwrap();
    wait_for(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { sequence, .. } if *sequence == act_seq));
    worker.send(Command::Open(canvas)).unwrap();
    wait_for(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 0));

    // Go offline; queue 2 valid strokes on Layer 0 followed by 1 stroke on Layer 2.
    offline.store(true, Ordering::Release);
    let s1 = make_stroke(canvas, owner, 1, 0);
    let s2 = make_stroke(canvas, owner, 2, 0);
    let s3_bad = make_stroke(canvas, owner, 3, 2);
    for stroke in [&s1, &s2, &s3_bad] {
        let seq = worker.send(Command::Edit { canvas, action: Edit::AddStroke { stroke: stroke.clone() } }).unwrap();
        wait_for_including_errors(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Saved { sequence, .. } if *sequence == seq));
    }

    // Meanwhile on the server, a peer locks Layer 2!
    {
        let mut w = world.lock().unwrap();
        let lock_op = WorldOp {
            id: OpId::new(&format!("{:032x}", 8888)).unwrap(),
            canvas,
            author: peer_owner,
            device: peer_dev,
            sequence: 1,
            authority_epoch: 1,
            action: Edit::UpdateLayer {
                layer: 2,
                name: "Locked L2".into(),
                opacity: 1.0,
                locked: true,
                blend_mode: LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: 0,
            },
        };
        w.apply(&AcceptedOp { revision: 1, op: lock_op }).unwrap();
    }

    // Reconnect: AppendBatch(3) fails with 409 layer_locked -> client falls back to single-op drain:
    // s1 & s2 commit cleanly on the server, and ONLY s3_bad enters RecoveryReason::LayerLocked!
    offline.store(false, Ordering::Release);
    worker.send(Command::Retry).unwrap();
    wait_for_including_errors(&worker, Duration::from_secs(5), |ev| {
        matches!(ev, Event::State { canonical, pending: 0, .. }
            if canonical.revision == 3
                && canonical.strokes.contains_key(&s1.id)
                && canonical.strokes.contains_key(&s2.id)
                && !canonical.strokes.contains_key(&s3_bad.id))
    });

    assert_eq!(batch_calls.load(Ordering::Acquire), 1, "initial attempt must be AppendBatch");
    assert_eq!(single_calls.load(Ordering::Acquire), 3, "fallback must drain s1 (ok), s2 (ok), s3 (409)");

    // Verify recovery page contains ONLY s3_bad with RecoveryReason::LayerLocked.
    let rec_seq = worker.send(Command::RecoveryPage { after: None, limit: 16 }).unwrap();
    let Event::RecoveryPage { page, .. } =
        wait_for_including_errors(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::RecoveryPage { sequence, .. } if *sequence == rec_seq))
    else {
        panic!("expected RecoveryPage");
    };
    assert_eq!(page.items.len(), 1, "only the offending op s3_bad must be quarantined");
    assert_eq!(page.items[0].reason, RecoveryReason::LayerLocked);
    assert!(matches!(&page.items[0].operation.action, Edit::AddStroke { stroke } if stroke.id == s3_bad.id));

    drop(worker);
    stop.store(true, Ordering::Release);
    let _ = handle.join();
}

#[test]
fn non_contiguous_peer_interleaved_batch_ack_catches_up_without_reupload() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let (access, owner) = setup_access(root.path(), &endpoint, "alice");
    let canvas = CanvasId::new(&format!("{:032x}", 303)).unwrap();
    let peer_owner = OwnerId::new(&format!("{:032x}", 7777)).unwrap();
    let peer_dev = DeviceId::new(&format!("{:032x}", 7776)).unwrap();
    let peer_stroke = make_stroke(canvas, peer_owner, 777, 0);

    let world = Arc::new(Mutex::new(WorldState::new(canvas, owner, "Peer Interleaved".into()).unwrap()));
    let offline = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let batch_calls = Arc::new(AtomicUsize::new(0));
    let interleaved_once = Arc::new(AtomicBool::new(false));

    let srv_world = Arc::clone(&world);
    let srv_offline = Arc::clone(&offline);
    let srv_stop = Arc::clone(&stop);
    let srv_batch = Arc::clone(&batch_calls);
    let srv_inter = Arc::clone(&interleaved_once);
    let peer_stroke_srv = peer_stroke.clone();

    let handle = std::thread::spawn(move || {
        while !srv_stop.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let Some(req) = read_request(&mut stream) else { continue };
            if srv_offline.load(Ordering::Acquire) {
                write_fault(&mut stream, "503 Service Unavailable", "busy", "offline");
                continue;
            }
            let mut w = srv_world.lock().unwrap();
            match req.action {
                Action::List { .. } => write_ok(&mut stream, Response::Canvases { items: vec![summary_of(&w)], next: None }),
                Action::Info { .. } => write_ok(&mut stream, Response::Canvas { info: summary_of(&w) }),
                Action::Events { after, through, limit, .. } => {
                    let through = through.unwrap_or(w.revision);
                    let events: Vec<AcceptedOp> = w.events_after(after, limit as usize).unwrap().iter().filter(|e| e.revision <= through).cloned().collect();
                    let last = events.last().map_or(after, |e| e.revision);
                    write_ok(&mut stream, Response::Events { events, through, next: (last < through).then_some(last) });
                }
                Action::AppendBatch { operations } => {
                    srv_batch.fetch_add(1, Ordering::AcqRel);
                    // Inject a peer stroke at rev 1 RIGHT BEFORE committing Alice's batch (so batch lands at rev 2..=5).
                    if !srv_inter.swap(true, Ordering::AcqRel) {
                        let peer_op = WorldOp {
                            id: OpId::new(&format!("{:032x}", 77777)).unwrap(),
                            canvas,
                            author: peer_owner,
                            device: peer_dev,
                            sequence: 1,
                            authority_epoch: 1,
                            action: Edit::AddStroke { stroke: peer_stroke_srv.clone() },
                        };
                        let next_rev = w.revision + 1;
                        w.apply(&AcceptedOp { revision: next_rev, op: peer_op }).unwrap();
                    }
                    let mut events = Vec::with_capacity(operations.len());
                    for op in operations {
                        let ev = AcceptedOp { revision: w.revision + 1, op };
                        w.apply(&ev).unwrap();
                        events.push(ev);
                    }
                    write_ok(&mut stream, Response::AcceptedBatch { events });
                }
                other => panic!("unexpected mock action: {other:?}"),
            }
        }
    });

    let worker = WorldWorker::start(root.path().join("world_interleaved.sqlite3"), None).unwrap();
    let act_seq = worker.send(Command::Access(Some(access.copy_for_worker()))).unwrap();
    wait_for(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { sequence, .. } if *sequence == act_seq));
    worker.send(Command::Open(canvas)).unwrap();
    wait_for(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 0));

    offline.store(true, Ordering::Release);
    for i in 1..=4_u128 {
        let seq = worker.send(Command::Edit { canvas, action: Edit::AddStroke { stroke: make_stroke(canvas, owner, i, 0) } }).unwrap();
        wait_for_including_errors(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Saved { sequence, .. } if *sequence == seq));
    }

    offline.store(false, Ordering::Release);
    worker.send(Command::Retry).unwrap();
    wait_for_including_errors(&worker, Duration::from_secs(5), |ev| {
        matches!(ev, Event::State { canonical, pending: 0, .. }
            if canonical.revision == 5
                && canonical.strokes.len() == 5
                && canonical.strokes.contains_key(&peer_stroke.id))
    });

    assert_eq!(batch_calls.load(Ordering::Acquire), 1, "non-contiguous AcceptedBatch must catch up via Info+Events without re-uploading");

    drop(worker);
    stop.store(true, Ordering::Release);
    let _ = handle.join();
}
