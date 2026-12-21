#![cfg(not(target_arch = "wasm32"))]
//! Creative-suite `WorldWorker` & `WorldOutbox` integration tests:
//! - Offline multi-chunk `AddPatch` durability across restart + optimistic local `cached_patch_blob`
//! - Reconnect automatic chunked `UploadPatchChunk` -> `Append(AddPatch)`
//! - Remote peer automatic `FetchMedia` patch blob prefetch, `Event::PatchBlob`, and offline reload
//! - `layer_locked` rejection -> `RecoveryReason::LayerLocked` quarantine, `Info` refresh, zero infinite retries
//! - `ViewerState` local-only `hidden_layers` & `active_layer` persistence across restart.
use photocraft_party::protocol::{Fault, RpcResponse};
use photocraft_room_client::{
    CredentialStore, Outbox, Result,
    world_queue::{RecoveryReason, ViewerState},
    world_worker::{Command, Event, WorldAccess, WorldWorker},
};
use photocraft_scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId, Edit, OpId, PatchId, PatchKind, RasterPatch, WorldOp, WorldState, media::AssetHash},
    world_protocol::{self as wire, Action, CanvasSummary, MAX_MEDIA_CHUNK_BYTES, Response},
};
use sha2::{Digest, Sha256};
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

fn sha256_asset(bytes: &[u8]) -> AssetHash {
    AssetHash::new(&format!("{:x}", Sha256::digest(bytes))).unwrap()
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

struct MockServerState {
    world: WorldState,
    blobs: BTreeMap<AssetHash, Vec<u8>>,
    staging: BTreeMap<AssetHash, Vec<u8>>,
    upload_chunks: usize,
    append_calls: usize,
    fetch_calls: usize,
}

#[test]
fn offline_patch_outbox_survives_restart_uploads_in_chunks_and_peer_fetches_blobs() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let mut room_a = Outbox::open(root.path().join("room_a.db"), Box::new(Credentials::default())).unwrap();
    room_a.configure(&endpoint, "Alice").unwrap();
    let pair_a = room_a.next().unwrap().unwrap();
    let profile_a = room_a.status().profile.unwrap();
    room_a.acknowledge(&pair_a, &RpcResponse::Paired { participant: profile_a.clone() }).unwrap();
    let owner_a = OwnerId::new(profile_a.id.as_str()).unwrap();

    let mut room_b = Outbox::open(root.path().join("room_b.db"), Box::new(Credentials::default())).unwrap();
    room_b.configure(&endpoint, "Bob").unwrap();
    let pair_b = room_b.next().unwrap().unwrap();
    let profile_b = room_b.status().profile.unwrap();
    room_b.acknowledge(&pair_b, &RpcResponse::Paired { participant: profile_b.clone() }).unwrap();

    let canvas = CanvasId::new(&format!("{:032x}", 1)).unwrap();
    let offline = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(MockServerState {
        world: WorldState::new(canvas, owner_a, "Offline Patches".into()).unwrap(),
        blobs: BTreeMap::new(),
        staging: BTreeMap::new(),
        upload_chunks: 0,
        append_calls: 0,
        fetch_calls: 0,
    }));

    let srv_state = Arc::clone(&state);
    let srv_offline = Arc::clone(&offline);
    let srv_stop = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while !srv_stop.load(Ordering::Acquire) {
            let (mut socket, _) = match listener.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            if srv_offline.load(Ordering::Acquire) {
                drop(socket);
                continue;
            }
            let Some(req) = read_request(&mut socket) else { continue };
            let mut st = srv_state.lock().unwrap();
            match req.action {
                Action::List { .. } => write_ok(&mut socket, Response::Canvases { items: vec![], next: None }),
                Action::Info { .. } => write_ok(
                    &mut socket,
                    Response::Canvas {
                        info: CanvasSummary {
                            canvas,
                            owner: owner_a,
                            name: st.world.name.clone(),
                            initial_name: "Offline Patches".into(),
                            import_origin: None,
                            revision: st.world.revision,
                            epoch: 1,
                            updated_ms: 0,
                        },
                    },
                ),
                Action::Events { after, through, limit, .. } => {
                    let evs = st.world.events_after(after, limit as usize).unwrap().to_vec();
                    let t = through.unwrap_or(st.world.revision);
                    write_ok(&mut socket, Response::Events { events: evs, through: t, next: None });
                }
                Action::UploadPatchChunk { hash, total_bytes, offset, bytes, .. } => {
                    st.upload_chunks += 1;
                    let entry = st.staging.entry(hash).or_default();
                    assert_eq!(entry.len() as u64, offset, "chunks must stream in order");
                    entry.extend_from_slice(&bytes);
                    let received = entry.len() as u64;
                    let complete = received == total_bytes;
                    if complete {
                        let data = st.staging.remove(&hash).unwrap();
                        assert_eq!(sha256_asset(&data), hash);
                        st.blobs.insert(hash, data);
                    }
                    write_ok(&mut socket, Response::PatchChunk { complete, received_bytes: received });
                }
                Action::Append { operation } => {
                    st.append_calls += 1;
                    if let Edit::AddPatch { patch } = &operation.action {
                        for (h, len) in patch.asset_hashes() {
                            assert_eq!(st.blobs.get(&h).map(|b| b.len() as u64), Some(len), "patch blob must be uploaded BEFORE Append");
                        }
                    }
                    let ev = AcceptedOp { revision: st.world.revision + 1, op: operation };
                    st.world.apply(&ev).unwrap();
                    write_ok(&mut socket, Response::Accepted { event: Box::new(ev) });
                }
                Action::FetchMedia { hash, offset, .. } => {
                    st.fetch_calls += 1;
                    let blob = st.blobs.get(&hash).expect("requested patch blob must exist");
                    let start = offset as usize;
                    let end = (start + MAX_MEDIA_CHUNK_BYTES).min(blob.len());
                    write_ok(&mut socket, Response::MediaChunk { bytes: blob[start..end].to_vec(), total: blob.len() as u64 });
                }
                other => panic!("unexpected mock action: {other:?}"),
            }
        }
    });

    // 1. Alice opens canvas online, receives grant.
    let db_a = root.path().join("world_a.db");
    let worker_a = WorldWorker::start(db_a.clone(), None).unwrap();
    worker_a.send(Command::Access(WorldAccess::from_room(&room_a).unwrap())).unwrap();
    wait_for(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { scope: Some(_), .. }));
    worker_a.send(Command::Open(canvas)).unwrap();
    wait_for(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 0));

    // 2. Take server offline -> Alice creates a multi-chunk (> 32 KiB) Blend patch + saves local layer ViewerState!
    offline.store(true, Ordering::Release);
    let rgba_bytes: Vec<u8> = (0..50_000_usize).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
    let mask_bytes: Vec<u8> = (0..10_000_usize).map(|i| ((i * 17 + 3) & 0xff) as u8).collect();
    let rgba_hash = sha256_asset(&rgba_bytes);
    let mask_hash = sha256_asset(&mask_bytes);
    let patch_id = PatchId::new(&format!("{:032x}", 9001)).unwrap();
    let patch = RasterPatch {
        id: patch_id,
        canvas,
        owner: owner_a,
        layer: 3,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [5.0, 10.0],
        width: 128.0,
        height: 128.0,
        pixel_w: 128,
        pixel_h: 128,
        kind: PatchKind::Blend { asset: rgba_hash, byte_len: rgba_bytes.len() as u64, mask_asset: mask_hash, mask_byte_len: mask_bytes.len() as u64 },
    };

    let save_seq = worker_a.add_patch(canvas, patch.clone(), vec![(rgba_hash, rgba_bytes.clone()), (mask_hash, mask_bytes.clone())]).unwrap();
    wait_for_including_errors(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::Saved { sequence, .. } if *sequence == save_seq));

    // Optimistic local blob cache returns BOTH blobs immediately while offline!
    assert_eq!(worker_a.cached_patch_blob(canvas, rgba_hash).as_deref(), Some(&rgba_bytes));
    assert_eq!(worker_a.cached_patch_blob(canvas, mask_hash).as_deref(), Some(&mask_bytes));

    // Save local-only hidden_layers & active_layer in ViewerState.
    let view_seq = worker_a
        .send(Command::SaveView {
            canvas,
            state: ViewerState {
                camera: coordinates::home(canvas),
                bookmarks: vec![],
                review: None,
                bookmarks_updated_ms: 0,
                prefs_dirty: false,
                hidden_layers: 0b0000_0101,
                active_layer: 3,
            },
        })
        .unwrap();
    wait_for_including_errors(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::ViewSaved { sequence, .. } if *sequence == view_seq));

    // 3. Restart Alice's WorldWorker completely while STILL offline!
    drop(worker_a);
    let worker_a2 = WorldWorker::start(db_a, None).unwrap();
    worker_a2.send(Command::Access(WorldAccess::from_room(&room_a).unwrap())).unwrap();
    wait_for_including_errors(&worker_a2, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { scope: Some(_), .. }));
    worker_a2.send(Command::Open(canvas)).unwrap();
    let reopened_state = wait_for_including_errors(&worker_a2, Duration::from_secs(5), |ev| matches!(ev, Event::State { .. }));
    let Event::State { display, pending, view, .. } = reopened_state else { panic!("expected State") };
    assert_eq!(pending, 1, "pending patch op must survive restart");
    assert!(display.patches.contains_key(&patch_id), "optimistic patch must appear in display state after offline restart");
    let view = view.expect("viewer state must survive restart");
    assert_eq!(view.hidden_layers, 0b0000_0101);
    assert_eq!(view.active_layer, 3);
    assert_eq!(worker_a2.cached_patch_blob(canvas, rgba_hash).as_deref(), Some(&rgba_bytes), "RGBA patch blob must survive restart offline");
    assert_eq!(worker_a2.cached_patch_blob(canvas, mask_hash).as_deref(), Some(&mask_bytes), "mask patch blob must survive restart offline");

    // 4. Reconnect -> automatically uploads multi-chunk blobs (3 chunks total) then commits AddPatch!
    offline.store(false, Ordering::Release);
    worker_a2.send(Command::Retry).unwrap();
    wait_for_including_errors(
        &worker_a2,
        Duration::from_secs(8),
        |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 1 && canonical.patches.contains_key(&patch_id)),
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(st.upload_chunks, 3, "50 KiB (2 chunks) + 10 KiB (1 chunk) = 3 UploadPatchChunk calls");
        assert_eq!(st.append_calls, 1);
        assert!(st.world.patches.contains_key(&patch_id));
    }

    // Also test layer update, reorder, and patch visibility via WorldWorker convenience methods!
    worker_a2
        .update_layer(
            canvas,
            photocraft_scene::shared::WorldLayer {
                id: 3,
                name: "Paint".into(),
                opacity: 0.8,
                locked: false,
                blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
                lock_alpha: false,
            },
            0,
        )
        .unwrap();
    wait_for(
        &worker_a2,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 2 && canonical.layers[3].name == "Paint"),
    );
    worker_a2.reorder_layers(canvas, [7, 6, 5, 4, 3, 2, 1, 0], 2).unwrap();
    wait_for(
        &worker_a2,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 3 && canonical.layer_order == [7, 6, 5, 4, 3, 2, 1, 0]),
    );
    worker_a2.set_patch_visible(canvas, patch_id, false).unwrap();
    wait_for(
        &worker_a2,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 4 && !canonical.patches[&patch_id].visible),
    );
    drop(worker_a2);

    // 5. Remote peer Bob opens canvas -> automatically fetches missing patch blobs via FetchMedia!
    let db_b = root.path().join("world_b.db");
    let worker_b = WorldWorker::start(db_b.clone(), None).unwrap();
    worker_b.send(Command::Access(WorldAccess::from_room(&room_b).unwrap())).unwrap();
    wait_for(&worker_b, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { scope: Some(_), .. }));
    worker_b.send(Command::Open(canvas)).unwrap();

    let mut got_rgba = false;
    let mut got_mask = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while (!got_rgba || !got_mask) && Instant::now() < deadline {
        while let Ok(ev) = worker_b.poll() {
            if let Event::PatchBlob { hash, bytes, .. } = ev {
                if hash == rgba_hash {
                    assert_eq!(*bytes, rgba_bytes);
                    got_rgba = true;
                } else if hash == mask_hash {
                    assert_eq!(*bytes, mask_bytes);
                    got_mask = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(got_rgba && got_mask, "remote peer must automatically download all canonical patch blobs");
    assert_eq!(worker_b.cached_patch_blob(canvas, rgba_hash).as_deref(), Some(&rgba_bytes));
    assert_eq!(worker_b.cached_patch_blob(canvas, mask_hash).as_deref(), Some(&mask_bytes));
    let fetches_before_restart = state.lock().unwrap().fetch_calls;
    assert!(fetches_before_restart >= 3, "50 KiB (2 chunks) + 10 KiB (1 chunk) fetched over FetchMedia");

    // 6. Restart Bob offline -> read_patch_blob serves straight from local SQLite with ZERO network calls!
    drop(worker_b);
    offline.store(true, Ordering::Release);
    let worker_b2 = WorldWorker::start(db_b, None).unwrap();
    worker_b2.send(Command::Access(WorldAccess::from_room(&room_b).unwrap())).unwrap();
    wait_for_including_errors(&worker_b2, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { scope: Some(_), .. }));
    let read_seq = worker_b2.read_patch_blob(canvas, rgba_hash).unwrap();
    let blob_ev = wait_for_including_errors(&worker_b2, Duration::from_secs(5), |ev| matches!(ev, Event::PatchBlob { sequence, .. } if *sequence == read_seq));
    let Event::PatchBlob { bytes, .. } = blob_ev else { panic!("expected PatchBlob") };
    assert_eq!(*bytes, rgba_bytes);
    assert_eq!(state.lock().unwrap().fetch_calls, fetches_before_restart, "offline cached patch read must make zero HTTP calls");

    drop(worker_b2);
    stop.store(true, Ordering::Release);
    server.join().unwrap();
}

#[test]
fn layer_locked_quarantines_without_infinite_retry_and_enforces_local_lock_after_refresh() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let mut room = Outbox::open(root.path().join("room.db"), Box::new(Credentials::default())).unwrap();
    room.configure(&endpoint, "Alice").unwrap();
    let pair = room.next().unwrap().unwrap();
    let profile = room.status().profile.unwrap();
    room.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let owner = OwnerId::new(profile.id.as_str()).unwrap();
    let peer_owner = OwnerId::new(&format!("{:032x}", 88)).unwrap();
    let peer_device = DeviceId::new(&format!("{:032x}", 89)).unwrap();
    let canvas = CanvasId::new(&format!("{:032x}", 2)).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let append_attempts = Arc::new(AtomicUsize::new(0));
    let world = Arc::new(Mutex::new(WorldState::new(canvas, owner, "Locked Test".into()).unwrap()));

    let srv_world = Arc::clone(&world);
    let srv_stop = Arc::clone(&stop);
    let srv_attempts = Arc::clone(&append_attempts);
    let server = std::thread::spawn(move || {
        while !srv_stop.load(Ordering::Acquire) {
            let (mut socket, _) = match listener.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            let Some(req) = read_request(&mut socket) else { continue };
            let mut w = srv_world.lock().unwrap();
            match req.action {
                Action::List { .. } => write_ok(&mut socket, Response::Canvases { items: vec![], next: None }),
                Action::Info { .. } => write_ok(
                    &mut socket,
                    Response::Canvas {
                        info: CanvasSummary {
                            canvas,
                            owner,
                            name: w.name.clone(),
                            initial_name: "Locked Test".into(),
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
                    write_ok(&mut socket, Response::Events { events: evs, through: t, next: None });
                }
                Action::Append { operation } => {
                    srv_attempts.fetch_add(1, Ordering::SeqCst);
                    let ev = AcceptedOp { revision: w.revision + 1, op: operation };
                    match w.apply(&ev) {
                        Ok(_) => write_ok(&mut socket, Response::Accepted { event: Box::new(ev) }),
                        Err(photocraft_scene::shared::Error::LayerLocked) => {
                            write_fault(&mut socket, "409 Conflict", "layer_locked", "Layer is locked");
                        }
                        Err(err) => write_fault(&mut socket, "400 Bad Request", "invalid", &err.to_string()),
                    }
                }
                other => panic!("unexpected mock action: {other:?}"),
            }
        }
    });

    let worker = WorldWorker::start(root.path().join("world.db"), None).unwrap();
    worker.send(Command::Access(WorldAccess::from_room(&room).unwrap())).unwrap();
    wait_for(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { scope: Some(_), .. }));
    worker.send(Command::Open(canvas)).unwrap();
    wait_for(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 0));

    // Peer locks layer 2 on the server before Alice refreshes!
    {
        let mut w = world.lock().unwrap();
        w.apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 555)).unwrap(),
                canvas,
                author: peer_owner,
                device: peer_device,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::UpdateLayer {
                    layer: 2,
                    name: "Locked Layer".into(),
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

    // Alice draws on layer 2 (stale local state thinks layer 2 is unlocked).
    let stroke = Stroke {
        id: StrokeId::new(&format!("{:032x}", 701)).unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[1.0, 1.0], [10.0, 10.0]],
        width: 4.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 2,
        brush: None,
        samples: None,
    };
    worker.send(Command::Edit { canvas, action: Edit::AddStroke { stroke: stroke.clone() } }).unwrap();

    // Expect clear `layer_locked` error AND refreshed state where canonical.layers[2].locked == true!
    let mut saw_error = false;
    let mut saw_refreshed = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while (!saw_error || !saw_refreshed) && Instant::now() < deadline {
        while let Ok(ev) = worker.poll() {
            match ev {
                Event::Error { message, .. } if message.contains("layer_locked") => saw_error = true,
                Event::State { canonical, pending: 0, .. } if canonical.revision == 1 && canonical.layers[2].locked => saw_refreshed = true,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_error, "must surface clear layer_locked error");
    assert!(saw_refreshed, "must refresh canvas state showing locked layer");

    // Verify zero infinite retries: sleep briefly and confirm Append was attempted exactly ONCE!
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(append_attempts.load(Ordering::SeqCst), 1, "layer_locked must not infinite-retry");

    // Recovery page retains the quarantined stroke with RecoveryReason::LayerLocked!
    let rec_seq = worker.send(Command::RecoveryPage { after: None, limit: 10 }).unwrap();
    let rec_ev = wait_for_including_errors(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::RecoveryPage { sequence, .. } if *sequence == rec_seq));
    let Event::RecoveryPage { page, .. } = rec_ev else { panic!("expected RecoveryPage") };
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].reason, RecoveryReason::LayerLocked);

    // Resume recovery cleanly, then confirm a fresh edit targeting locked layer 2 is rejected locally!
    let resume_seq = worker.send(Command::ResumeRecovery { canvas }).unwrap();
    wait_for_including_errors(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::RecoveryResumed { sequence, .. } if *sequence == resume_seq));

    let blocked_seq = worker
        .send(Command::Edit { canvas, action: Edit::AddStroke { stroke: Stroke { id: StrokeId::new(&format!("{:032x}", 702)).unwrap(), ..stroke } } })
        .unwrap();
    let blocked_ev = wait_for_including_errors(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Error { sequence, .. } if *sequence == blocked_seq));
    assert!(matches!(blocked_ev, Event::Error { message, .. } if message.contains("layer_locked")));
    assert_eq!(append_attempts.load(Ordering::SeqCst), 1, "locally locked edit must not hit network");

    drop(worker);
    stop.store(true, Ordering::Release);
    server.join().unwrap();
}
