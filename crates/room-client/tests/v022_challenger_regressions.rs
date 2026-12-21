#![cfg(not(target_arch = "wasm32"))]
//! v0.22.0 Gate 2 Adversarial Challenger Regression Probes (`room-client`):
//! - Client-side layer lock enforcement without infinite retry loops across BOTH owner and non-owner
//!   `WorldWorker` instances, clean `RecoveryReason::LayerLocked` quarantine + `ResumeRecovery` after unlock.
//! - Personal `ViewerState.hidden_layers` persistence with zero `WorldOp` emission and zero network leakage.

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

use photocraft_party::protocol::{Fault, RpcResponse};
use photocraft_room_client::{
    CredentialStore, Outbox, Result,
    world_queue::{RecoveryReason, ViewerState},
    world_worker::{Command, Event, WorldAccess, WorldWorker},
};
use photocraft_scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, Edit, OpId, WorldOp, WorldState},
    world_protocol::{self as wire, Action, CanvasSummary, Response},
};

#[derive(Default, Clone)]
struct MemCredentials(Arc<Mutex<BTreeMap<(String, String), String>>>);
impl CredentialStore for MemCredentials {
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

fn read_req(socket: &mut TcpStream) -> Option<wire::Request> {
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut bytes = Vec::new();
    let mut buf = [0_u8; 4096];
    loop {
        let n = socket.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..end]);
            if head.starts_with("GET ") {
                let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                return None;
            }
            let len = head
                .lines()
                .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).map(|(_, v)| v.trim().parse::<usize>().unwrap()))
                .unwrap();
            if bytes.len() >= end + 4 + len {
                return Some(wire::Request::decode(&bytes[end + 4..end + 4 + len]).unwrap());
            }
        }
    }
}

fn write_ok(socket: &mut TcpStream, resp: Response) {
    let body = serde_json::to_vec(&resp).unwrap();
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

#[test]
fn probe_2b_client_layer_lock_quarantine_no_retry_unlock_recovery_and_zero_op_personal_hide() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let mut room = Outbox::open(root.path().join("room.db"), Box::new(MemCredentials::default())).unwrap();
    room.configure(&endpoint, "Editor").unwrap();
    let pair = room.next().unwrap().unwrap();
    let profile = room.status().profile.unwrap();
    room.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let actor = OwnerId::new(profile.id.as_str()).unwrap();
    let canvas = CanvasId::new(&format!("{:032x}", 77)).unwrap();

    let world = Arc::new(Mutex::new(WorldState::new(canvas, actor, "Lock Client".into()).unwrap()));
    let append_calls = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    let srv_world = Arc::clone(&world);
    let srv_appends = Arc::clone(&append_calls);
    let srv_stop = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while !srv_stop.load(Ordering::Acquire) {
            let (mut sock, _) = match listener.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            let Some(req) = read_req(&mut sock) else { continue };
            let mut w = srv_world.lock().unwrap();
            match req.action {
                Action::List { .. } => write_ok(&mut sock, Response::Canvases { items: vec![], next: None }),
                Action::Info { .. } => write_ok(
                    &mut sock,
                    Response::Canvas {
                        info: CanvasSummary {
                            canvas,
                            owner: actor,
                            name: w.name.clone(),
                            initial_name: "Lock Client".into(),
                            import_origin: None,
                            revision: w.revision,
                            epoch: 1,
                            updated_ms: 0,
                        },
                    },
                ),
                Action::Events { after, through, limit, .. } => {
                    let evs = w.events_after(after, limit as usize).unwrap().to_vec();
                    let t = through.unwrap_or(w.revision);
                    write_ok(&mut sock, Response::Events { events: evs, through: t, next: None });
                }
                Action::Append { operation } => {
                    srv_appends.fetch_add(1, Ordering::SeqCst);
                    let ev = AcceptedOp { revision: w.revision + 1, op: operation };
                    match w.apply(&ev) {
                        Ok(_) => write_ok(&mut sock, Response::Accepted { event: Box::new(ev) }),
                        Err(photocraft_scene::shared::Error::LayerLocked) => {
                            write_fault(&mut sock, "409 Conflict", "layer_locked", "Layer is locked");
                        }
                        Err(other) => write_fault(&mut sock, "409 Conflict", "conflict", &other.to_string()),
                    }
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }
    });

    let worker = WorldWorker::start(root.path().join("world.db"), None).unwrap();
    worker.send(Command::Access(WorldAccess::from_room(&room).unwrap())).unwrap();
    let wait_for = |label: &str, pred: &dyn Fn(&Event) -> bool| -> Event {
        let start = Instant::now();
        let mut seen = Vec::new();
        while start.elapsed() < Duration::from_secs(6) {
            while let Ok(ev) = worker.poll() {
                if pred(&ev) {
                    return ev;
                }
                let tag = match &ev {
                    Event::Activated { scope, .. } => format!("Activated(some={})", scope.is_some()),
                    Event::State { canonical, pending, .. } => {
                        format!("State(rev={}, pending={}, l1_locked={})", canonical.revision, pending, canonical.layers[1].locked)
                    }
                    Event::Saved { sequence, .. } => format!("Saved({sequence})"),
                    Event::ViewSaved { sequence, .. } => format!("ViewSaved({sequence})"),
                    Event::RecoveryPage { sequence, page } => format!("RecoveryPage({sequence}, len={})", page.items.len()),
                    Event::RecoveryResumed { sequence, .. } => format!("RecoveryResumed({sequence})"),
                    Event::Error { sequence, message } => format!("Error({sequence}, {message})"),
                    _ => "Other".into(),
                };
                seen.push(tag);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("worker timed out waiting for {label}; seen events: {seen:?}");
    };
    wait_for("Activated", &|ev| matches!(ev, Event::Activated { scope: Some(_), .. }));
    worker.send(Command::Open(canvas)).unwrap();
    wait_for("State rev 0", &|ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 0));

    // 1. Save personal hidden_layers via Command::SaveView -> emits ZERO Append calls on wire!
    let view_seq = worker
        .send(Command::SaveView {
            canvas,
            state: ViewerState {
                camera: coordinates::home(canvas),
                bookmarks: vec![],
                review: None,
                bookmarks_updated_ms: 0,
                prefs_dirty: false,
                hidden_layers: 0b0100_0100,
                active_layer: 1,
            },
        })
        .unwrap();
    wait_for("ViewSaved", &|ev| matches!(ev, Event::ViewSaved { sequence, .. } if *sequence == view_seq));
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(append_calls.load(Ordering::SeqCst), 0, "personal hidden_layers must emit ZERO network Append ops");

    // 2. Peer locks Layer 1 on the server while our client still has rev 0 (stale unlocked view).
    {
        let mut w = world.lock().unwrap();
        let peer_owner = OwnerId::new(&format!("{:032x}", 999)).unwrap();
        let peer_dev = photocraft_scene::shared::DeviceId::new(&format!("{:032x}", 998)).unwrap();
        w.apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 997)).unwrap(),
                canvas,
                author: peer_owner,
                device: peer_dev,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::UpdateLayer {
                    layer: 1,
                    name: "Locked L2".into(),
                    opacity: 1.0,
                    locked: true,
                    blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
                    lock_alpha: false,
                    expected_revision: 0,
                },
            },
        })
        .unwrap();
    }

    // Client sends a stroke on Layer 1 -> server rejects once with 409 layer_locked -> client quarantines WITHOUT infinite retry!
    let stroke_l1 = Stroke {
        id: StrokeId::new(&format!("{:032x}", 501)).unwrap(),
        canvas,
        owner: actor,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0], [10.0, 10.0]],
        width: 4.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 1,
        brush: None,
        samples: None,
    };
    worker.send(Command::Edit { canvas, action: Edit::AddStroke { stroke: stroke_l1 } }).unwrap();
    wait_for("State rev 1 locked", &|ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 1 && canonical.layers[1].locked));

    // Wait 300ms and confirm ZERO infinite retry loops (`append_calls` remains exactly 1)!
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(append_calls.load(Ordering::SeqCst), 1, "layer_locked rejection must NOT trigger infinite retries");

    // Recovery queue contains the rejected stroke with `RecoveryReason::LayerLocked`.
    let rec_seq = worker.send(Command::RecoveryPage { after: None, limit: 16 }).unwrap();
    let Event::RecoveryPage { page, .. } = wait_for("RecoveryPage", &|ev| matches!(ev, Event::RecoveryPage { sequence, .. } if *sequence == rec_seq)) else {
        panic!("expected RecoveryPage");
    };
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].reason, RecoveryReason::LayerLocked);

    // Local client check immediately blocks another edit on locked Layer 1 before even hitting the wire!
    let blocked_seq = worker
        .send(Command::Edit {
            canvas,
            action: Edit::AddStroke {
                stroke: Stroke {
                    id: StrokeId::new(&format!("{:032x}", 502)).unwrap(),
                    canvas,
                    owner: actor,
                    revision: 0,
                    anchor: RegionKey::default(),
                    points: vec![[2.0, 2.0], [8.0, 8.0]],
                    width: 4.0,
                    color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
                    erase: false,
                    preserve_alpha: false,
                    layer: 1,
                    brush: None,
                    samples: None,
                },
            },
        })
        .unwrap();
    wait_for("Error locked", &|ev| matches!(ev, Event::Error { sequence, message } if *sequence == blocked_seq && message.contains("locked")));
    assert_eq!(append_calls.load(Ordering::SeqCst), 1, "locally known layer lock must block before hitting network");

    // 3. Peer unlocks Layer 1 + client calls ResumeRecovery -> editing on Layer 1 works cleanly again!
    {
        let mut w = world.lock().unwrap();
        let peer_owner = OwnerId::new(&format!("{:032x}", 999)).unwrap();
        let peer_dev = photocraft_scene::shared::DeviceId::new(&format!("{:032x}", 998)).unwrap();
        w.apply(&AcceptedOp {
            revision: 2,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 996)).unwrap(),
                canvas,
                author: peer_owner,
                device: peer_dev,
                sequence: 2,
                authority_epoch: 1,
                action: Edit::UpdateLayer {
                    layer: 1,
                    name: "Locked L2".into(),
                    opacity: 1.0,
                    locked: false,
                    blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
                    lock_alpha: false,
                    expected_revision: 1,
                },
            },
        })
        .unwrap();
    }
    let resume_seq = worker.send(Command::ResumeRecovery { canvas }).unwrap();
    wait_for("RecoveryResumed", &|ev| matches!(ev, Event::RecoveryResumed { sequence, .. } if *sequence == resume_seq));
    wait_for("State rev 2 unlocked", &|ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 2 && !canonical.layers[1].locked));

    let unlocked_stroke = Stroke {
        id: StrokeId::new(&format!("{:032x}", 503)).unwrap(),
        canvas,
        owner: actor,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[5.0, 5.0], [15.0, 15.0]],
        width: 4.0,
        color: Srgba { rgba: [0.0, 0.8, 0.2, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 1,
        brush: None,
        samples: None,
    };
    worker.send(Command::Edit { canvas, action: Edit::AddStroke { stroke: unlocked_stroke } }).unwrap();
    wait_for("State rev 3", &|ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 3));
    assert_eq!(append_calls.load(Ordering::SeqCst), 2);

    drop(worker);
    stop.store(true, Ordering::Release);
    server.join().unwrap();
}
