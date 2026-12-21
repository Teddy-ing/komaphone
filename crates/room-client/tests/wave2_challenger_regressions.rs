#![cfg(not(target_arch = "wasm32"))]
//! Wave 2 Gate empirical challenger probes for `room-client`, `party`, and `scene`.

use flate2::{Compression, write::GzEncoder};
use futures_util::{SinkExt, StreamExt};
use photocraft_party::{
    AssetHash, AssetRef, Mode, RequestId, RoomId,
    protocol::{CHUNK_BYTES, MAX_RESPONSE_BYTES as PARTY_MAX_RESPONSE_BYTES, Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse},
    room::Room,
};
use photocraft_room_client::{
    CredentialStore, Error, Outbox, Result, Transport,
    world_worker::{Command, Event, WorldAccess, WorldWorker},
};
use photocraft_scene::{
    CanvasId, OwnerId, Point, RegionKey, Srgba, Stroke, StrokeId, Wide, coordinates,
    shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState, archive_import::MAX_CHUNK_BYTES},
    world_protocol::{
        self as wire, Action, CanvasSummary, MAX_CHECKPOINT_CHUNK_BYTES, MAX_MEDIA_CHUNK_BYTES, MAX_RESPONSE_BYTES as WORLD_MAX_RESPONSE_BYTES, Request,
        Response, WsClientFrame, WsServerFrame,
    },
};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener as TokioTcpListener;
use tokio_tungstenite::tungstenite::protocol::Message;

#[derive(Default, Clone)]
struct MemCredentials(Arc<Mutex<BTreeMap<(String, String), String>>>);

impl CredentialStore for MemCredentials {
    fn get(&self, ns: &str, key: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(&(ns.into(), key.into())).cloned())
    }
    fn set(&self, ns: &str, key: &str, val: &str) -> Result<()> {
        self.0.lock().unwrap().insert((ns.into(), key.into()), val.into());
        Ok(())
    }
    fn remove(&self, ns: &str, key: &str) -> Result<()> {
        self.0.lock().unwrap().remove(&(ns.into(), key.into()));
        Ok(())
    }
}

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn serve_http_once(body: Vec<u8>, headers: &[(&str, &str)]) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let extra: Vec<(String, String)> = headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        let (body_start, content_len) = loop {
            let n = stream.read(&mut chunk).unwrap();
            assert_ne!(n, 0);
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdr = std::str::from_utf8(&buf[..pos]).unwrap();
                let len = hdr
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                break (pos + 4, len);
            }
        };
        while buf.len() < body_start + content_len {
            let n = stream.read(&mut chunk).unwrap();
            assert_ne!(n, 0);
            buf.extend_from_slice(&chunk[..n]);
        }
        let mut head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
        for (k, v) in extra {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&body);
    });
    (endpoint, handle)
}

#[test]
fn probe_oversized_serde_b64_and_16mib_gzip_zip_bomb_rejected_cleanly() {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;

    // 1. Party Upload / AssetChunk: CHUNK_BYTES + 1 = 32769 bytes (same 43692 b64 char len as 32768!)
    let over_party_b64_exact_len = b64.encode(vec![0xAA; CHUNK_BYTES + 1]);
    assert_eq!(over_party_b64_exact_len.len(), b64.encode(vec![0xAA; CHUNK_BYTES]).len());
    let over_upload = serde_json::json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": hex(1),
        "operation": {
            "kind": "upload",
            "room": hex(2),
            "hash": "3".repeat(64),
            "total": CHUNK_BYTES + 1,
            "offset": 0,
            "bytes": over_party_b64_exact_len,
            "finish": true
        }
    });
    assert!(RpcRequest::decode(&serde_json::to_vec(&over_upload).unwrap()).is_err());

    // Huge base64 string (not even valid base64, well past max_b64_len) -> rejected immediately before base64::decode
    let huge_b64 = "A".repeat(200_000);
    let huge_asset_chunk = serde_json::json!({
        "kind": "asset_chunk",
        "bytes": huge_b64,
        "total": 1
    });
    assert!(serde_json::from_slice::<RpcResponse>(&serde_json::to_vec(&huge_asset_chunk).unwrap()).is_err());

    // 2. Scene ImportChunk (MAX_CHUNK_BYTES = 65536) & MediaChunk (MAX_MEDIA_CHUNK_BYTES = 32768) & CheckpointChunk (MAX_CHECKPOINT_CHUNK_BYTES = 1 MiB)
    let over_import_b64 = b64.encode(vec![0xBB; MAX_CHUNK_BYTES + 1]);
    assert_eq!(over_import_b64.len(), b64.encode(vec![0xBB; MAX_CHUNK_BYTES]).len());
    let over_import = serde_json::json!({
        "version": wire::VERSION,
        "action": {
            "kind": "import_chunk",
            "id": hex(1),
            "object": { "kind": "manifest" },
            "offset": 0,
            "bytes": over_import_b64
        }
    });
    assert!(Request::decode(&serde_json::to_vec(&over_import).unwrap()).is_err());

    let over_media_b64 = b64.encode(vec![0xCC; MAX_MEDIA_CHUNK_BYTES + 1]);
    let over_media = serde_json::json!({
        "kind": "media_chunk",
        "bytes": over_media_b64,
        "total": 1
    });
    assert!(serde_json::from_slice::<Response>(&serde_json::to_vec(&over_media).unwrap()).is_err());

    let over_ckpt_b64 = "A".repeat((MAX_CHECKPOINT_CHUNK_BYTES as usize).div_ceil(3) * 4 + 4);
    let over_ckpt = serde_json::json!({
        "kind": "checkpoint_chunk",
        "revision": 1,
        "compressed_sha256": "4".repeat(64),
        "offset": 0,
        "bytes": over_ckpt_b64,
        "total": 1
    });
    assert!(serde_json::from_slice::<Response>(&serde_json::to_vec(&over_ckpt).unwrap()).is_err());

    // 3. 16 MiB gzip zip-bomb compressed to < 32 KiB -> rejected by Transport::call_world and Transport::call without OOM/panic
    let transport = Transport::new(None).unwrap();
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&vec![b' '; 16 * 1024 * 1024]).unwrap();
    let bomb = enc.finish().unwrap();
    assert!(bomb.len() < 32 * 1024, "compressed bomb len: {}", bomb.len());

    let (ep1, h1) = serve_http_once(bomb.clone(), &[("Content-Encoding", "gzip")]);
    let err1 = transport.call_world(&ep1, &"a".repeat(64), &Request { version: wire::VERSION, action: Action::Identity {} }).unwrap_err();
    h1.join().unwrap();
    assert!(matches!(err1, Error::Invalid(ref m) if m.contains("byte limit")), "unexpected world bomb error: {err1:?}");

    let (ep2, h2) = serve_http_once(bomb, &[("Content-Encoding", "gzip")]);
    let err2 = transport
        .call(
            &ep2,
            &"a".repeat(64),
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(1)).unwrap(),
                operation: Operation::Poll { room: RoomId::new(&hex(2)).unwrap(), after_revision: 0 },
            },
        )
        .unwrap_err();
    h2.join().unwrap();
    assert!(matches!(err2, Error::Invalid(ref m) if m.contains("byte limit")), "unexpected party bomb error: {err2:?}");
    assert!(std::hint::black_box(PARTY_MAX_RESPONSE_BYTES) > WORLD_MAX_RESPONSE_BYTES);
}

#[test]
fn probe_sqlite_v1_v2_and_v3_upload_rows_open_decode_and_upgrade_to_current() {
    let png_bytes = vec![137_u8, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13];
    let asset_hash = AssetHash::new(&format!("{:x}", Sha256::digest(&png_bytes))).unwrap();

    for stored_proto in [1_u16, 2_u16, 3_u16] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("rooms.sqlite3");
        let creds = MemCredentials::default();

        // Bootstrap an Outbox, pair it, then inject a real legacy v1/v2 Upload row with raw JSON integer array bytes.
        let mut store = Outbox::open(&db_path, Box::new(creds.clone())).unwrap();
        store.configure("http://127.0.0.1:43127", "Legacy Player").unwrap();
        let pair_req = store.next().unwrap().unwrap();
        let Operation::Pair { participant, .. } = &pair_req.operation else { panic!() };
        store.acknowledge(&pair_req, &RpcResponse::Paired { participant: participant.clone() }).unwrap();
        let room_id = RoomId::new(&hex(88)).unwrap();
        let room = Room::new(room_id, participant.clone(), Mode::ExquisiteCorpse, None).unwrap();
        store.update_poll(room.view(participant.id).unwrap()).unwrap();
        drop(store);

        let upload_req_id = RequestId::new(&hex(100 + u128::from(stored_proto))).unwrap();
        let legacy_upload = if stored_proto <= 2 {
            serde_json::json!({
                "protocol_version": stored_proto,
                "request_id": upload_req_id.as_str(),
                "operation": {
                    "kind": "upload",
                    "room": room_id.as_str(),
                    "hash": asset_hash.as_str(),
                    "total": png_bytes.len(),
                    "offset": 0,
                    "bytes": png_bytes,
                    "finish": true
                }
            })
        } else {
            let mut val = serde_json::to_value(&RpcRequest {
                protocol_version: stored_proto,
                request_id: upload_req_id,
                operation: Operation::Upload {
                    room: room_id,
                    hash: asset_hash,
                    total: png_bytes.len() as u64,
                    offset: 0,
                    bytes: png_bytes.clone(),
                    finish: true,
                },
            })
            .unwrap();
            val["protocol_version"] = serde_json::json!(stored_proto);
            val
        };
        let legacy_body = serde_json::to_vec(&legacy_upload).unwrap();
        let legacy_digest = format!("{:x}", Sha256::digest(&legacy_body));

        {
            let db = Connection::open(&db_path).unwrap();
            if stored_proto == 1 {
                // Simulate a v1 rooms.sqlite3 user_version = 1 + schema = 1 in SavedState.
                let (state_blob, _): (Vec<u8>, String) = db.query_row("SELECT body, digest FROM state WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
                let mut state_val: serde_json::Value = serde_json::from_slice(&state_blob).unwrap();
                state_val["schema"] = serde_json::json!(1);
                let new_state = serde_json::to_vec(&state_val).unwrap();
                let new_digest = format!("{:x}", Sha256::digest(&new_state));
                db.execute("UPDATE state SET body=?1, digest=?2 WHERE id=1", rusqlite::params![&new_state, &new_digest]).unwrap();
                db.pragma_update(None, "user_version", 1).unwrap();
            }
            db.execute(
                "INSERT INTO outbox(seq,request_id,body,digest,secret_key,rejected,retained) VALUES(99,?1,?2,?3,NULL,NULL,0)",
                rusqlite::params![upload_req_id.as_str(), &legacy_body, &legacy_digest],
            )
            .unwrap();
        }

        let mut reopened = Outbox::open(&db_path, Box::new(creds)).unwrap();
        if stored_proto == 1 {
            // Confirm v1 pre-migration backup was created.
            let backups: Vec<_> =
                std::fs::read_dir(dir.path()).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().contains(".pre-hosted-v1-")).collect();
            assert_eq!(backups.len(), 1, "expected v1 pre-migration backup");
        }
        assert_eq!(reopened.status().pending, 1);
        let next = reopened.next().unwrap().expect("upgraded v1/v2 Upload row");
        assert_eq!(next.protocol_version, PROTOCOL_VERSION);
        assert_eq!(next.request_id, upload_req_id);
        assert!(matches!(&next.operation, Operation::Upload { bytes, .. } if bytes == &png_bytes));

        // Verify re-serialized wire payload uses base64 (not JSON array) and decodes strictly as v3.
        let wire_bytes = serde_json::to_vec(&next).unwrap();
        assert!(!std::str::from_utf8(&wire_bytes).unwrap().contains("[137,80"));
        assert!(RpcRequest::decode(&wire_bytes).unwrap() == next);

        reopened
            .acknowledge(
                &next,
                &RpcResponse::Uploaded { asset: Some(AssetRef { hash: asset_hash, bytes: png_bytes.len() as u64 }), next_offset: png_bytes.len() as u64 },
            )
            .unwrap();
        assert_eq!(reopened.status().pending, 0);
    }
}

async fn read_http_head_and_body(stream: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let (split, content_len, headers) = loop {
        let n = stream.read_buf(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdr = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let len = hdr
                .lines()
                .find_map(|line| {
                    line.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            break (pos + 4, len, hdr);
        }
    };
    while buf.len() < split + content_len {
        let n = stream.read_buf(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
    }
    Some((headers, buf[split..split + content_len].to_vec()))
}

#[test]
fn probe_world_worker_commits_edits_and_receives_events_across_repeated_ws_drops_404s_and_reconnects() {
    let root = tempfile::tempdir().unwrap();
    let peer_owner = OwnerId::new(&hex(99)).unwrap();
    let peer_device = DeviceId::new(&hex(98)).unwrap();
    let canvas = CanvasId::new(&hex(1)).unwrap();

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let listener = rt.block_on(TokioTcpListener::bind("127.0.0.1:0")).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let mut room2 = Outbox::open(root.path().join("room2.db"), Box::new(MemCredentials::default())).unwrap();
    room2.configure(&endpoint, "Fallback Tester").unwrap();
    let pair2 = room2.next().unwrap().unwrap();
    let profile2 = room2.status().profile.unwrap();
    room2.acknowledge(&pair2, &RpcResponse::Paired { participant: profile2.clone() }).unwrap();
    let owner = OwnerId::new(profile2.id.as_str()).unwrap();

    let world = Arc::new(Mutex::new(WorldState::new(canvas, owner, "Fallback".into()).unwrap()));
    // Mode: 0 = healthy WS, 1 = 503, 2 = 404
    let ws_mode = Arc::new(AtomicUsize::new(0));
    let ws_connections = Arc::new(AtomicUsize::new(0));
    let (drop_ws_tx, drop_ws_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let drop_ws_rx = Arc::new(tokio::sync::Mutex::new(drop_ws_rx));
    let (_push_tx, push_rx) = tokio::sync::mpsc::unbounded_channel::<WsServerFrame>();
    let push_rx = Arc::new(tokio::sync::Mutex::new(push_rx));
    let stop = Arc::new(AtomicBool::new(false));
    let stream_id = OpId::new(&hex(555)).unwrap();

    let srv_world = Arc::clone(&world);
    let srv_mode = Arc::clone(&ws_mode);
    let srv_conns = Arc::clone(&ws_connections);
    let srv_drop = Arc::clone(&drop_ws_rx);
    let srv_push = Arc::clone(&push_rx);
    let srv_stop = Arc::clone(&stop);

    let srv_thread = std::thread::spawn(move || {
        rt.block_on(async move {
            while !srv_stop.load(Ordering::Acquire) {
                let Ok(Ok((mut tcp, _))) = tokio::time::timeout(Duration::from_millis(20), listener.accept()).await else {
                    continue;
                };
                let mut peek = [0u8; 64];
                let Ok(n) = tcp.peek(&mut peek).await else { continue };
                if String::from_utf8_lossy(&peek[..n]).starts_with("GET /v1/ws") {
                    let mode = srv_mode.load(Ordering::Acquire);
                    if mode == 1 {
                        let _ = read_http_head_and_body(&mut tcp).await;
                        let _ = tcp.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        continue;
                    } else if mode == 2 {
                        let _ = read_http_head_and_body(&mut tcp).await;
                        let _ = tcp.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        continue;
                    }
                    let srv_conns = Arc::clone(&srv_conns);
                    let srv_drop = Arc::clone(&srv_drop);
                    let srv_push = Arc::clone(&srv_push);
                    let srv_stop = Arc::clone(&srv_stop);
                    let srv_world = Arc::clone(&srv_world);
                    tokio::spawn(async move {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else { return };
                        srv_conns.fetch_add(1, Ordering::SeqCst);
                        let mut drop_rx = srv_drop.lock().await;
                        let mut push_rx = srv_push.lock().await;
                        loop {
                            if srv_stop.load(Ordering::Acquire) || drop_rx.try_recv().is_ok() {
                                break;
                            }
                            while let Ok(frame) = push_rx.try_recv() {
                                let txt = serde_json::to_string(&frame).unwrap();
                                if ws.send(Message::Text(txt.into())).await.is_err() {
                                    return;
                                }
                            }
                            match tokio::time::timeout(Duration::from_millis(10), ws.next()).await {
                                Ok(Some(Ok(Message::Text(txt)))) => {
                                    if let Ok(WsClientFrame::SubscribeCanvas { canvas: c, epoch }) = WsClientFrame::decode(txt.as_bytes()) {
                                        let rev = srv_world.lock().unwrap().revision;
                                        let ack = serde_json::to_string(&WsServerFrame::SubscribedCanvas { canvas: c, epoch, revision: rev }).unwrap();
                                        let _ = ws.send(Message::Text(ack.into())).await;
                                    }
                                }
                                Ok(Some(Ok(Message::Ping(p)))) => {
                                    let _ = ws.send(Message::Pong(p)).await;
                                }
                                Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => break,
                                _ => {}
                            }
                        }
                    });
                    continue;
                }

                let Some((_headers, body)) = read_http_head_and_body(&mut tcp).await else { continue };
                let req = wire::Request::decode(&body).unwrap();
                let resp = match req.action {
                    Action::List { .. } => Response::Canvases { items: vec![], next: None },
                    Action::Info { .. } => {
                        let w = srv_world.lock().unwrap();
                        Response::Canvas {
                            info: CanvasSummary {
                                canvas,
                                owner,
                                name: w.name.clone(),
                                initial_name: w.initial_name().to_owned(),
                                revision: w.revision,
                                epoch: 1,
                                import_origin: None,
                                updated_ms: 0,
                            },
                        }
                    }
                    Action::Events { after, through, limit, .. } => {
                        let w = srv_world.lock().unwrap();
                        Response::Events { events: w.events_after(after, limit as usize).unwrap().to_vec(), through: through.unwrap_or(w.revision), next: None }
                    }
                    Action::Append { operation } => {
                        let mut w = srv_world.lock().unwrap();
                        let rev = w.revision + 1;
                        let accepted = AcceptedOp { revision: rev, op: operation };
                        w.apply(&accepted).unwrap();
                        Response::Accepted { event: Box::new(accepted) }
                    }
                    Action::PresenceOpen { canvas: c, epoch, nonce } => Response::PresenceReady { canvas: c, epoch, nonce, stream: stream_id },
                    Action::PresenceUpdate { canvas: c, stream, serial, .. } => Response::PresenceSnapshot {
                        canvas: c,
                        stream,
                        observation: serial,
                        peers: vec![wire::Peer {
                            profile: peer_owner,
                            device: peer_device,
                            camera: coordinates::home(c),
                            preview: vec![],
                            cursor: Some(Point { x: Wide(55), y: Wide(66) }),
                            active_layer: 0,
                            stroke: None,
                            expires_at_ms: 999_999,
                        }],
                    },
                    Action::PresenceRead { canvas: c, stream } => Response::PresenceSnapshot { canvas: c, stream, observation: 1, peers: vec![] },
                    other => panic!("unexpected action: {other:?}"),
                };
                let resp_bytes = serde_json::to_vec(&resp).unwrap();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp_bytes.len());
                let _ = tcp.write_all(head.as_bytes()).await;
                let _ = tcp.write_all(&resp_bytes).await;
            }
        });
    });

    let worker = WorldWorker::start(root.path().join("world.db"), None).unwrap();
    worker.send(Command::Access(WorldAccess::from_room(&room2).unwrap())).unwrap();
    worker.send(Command::Open(canvas)).unwrap();

    let wait_for = |pred: &dyn Fn(&Event) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            while let Ok(ev) = worker.poll() {
                if let Event::Error { ref message, .. } = ev {
                    eprintln!("WorldWorker Error event: {message}");
                }
                if pred(&ev) {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for WorldWorker event");
    };

    wait_for(&|ev| matches!(ev, Event::State { .. }));
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && ws_connections.load(Ordering::SeqCst) < 1 {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(ws_connections.load(Ordering::SeqCst), 1);

    // Phase 1: Drop WS with 503, commit edit, receive peer event & presence via HTTP fallback.
    ws_mode.store(1, Ordering::Release);
    drop_ws_tx.send(()).unwrap();
    let s1 = Stroke {
        id: StrokeId::new(&hex(301)).unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0], [10.0, 10.0]],
        width: 3.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 0,
        brush: None,
        samples: None,
    };
    worker.send(Command::Edit { canvas, action: Edit::AddStroke { stroke: s1 } }).unwrap();
    wait_for(&|ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 1));

    // Peer commits rev 2 while WS is down -> HTTP fallback polls Info + Events.
    {
        let mut w = world.lock().unwrap();
        w.apply(&AcceptedOp {
            revision: 2,
            op: WorldOp {
                id: OpId::new(&hex(302)).unwrap(),
                canvas,
                author: peer_owner,
                device: peer_device,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke {
                    stroke: Stroke {
                        id: StrokeId::new(&hex(302)).unwrap(),
                        canvas,
                        owner: peer_owner,
                        revision: 0,
                        anchor: RegionKey::default(),
                        points: vec![[1.0, 1.0], [2.0, 2.0]],
                        width: 2.0,
                        color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
                        erase: false,
                        preserve_alpha: false,
                        layer: 0,
                        brush: None,
                        samples: None,
                    },
                },
            },
        })
        .unwrap();
    }
    wait_for(&|ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 2));

    // HTTP fallback presence works while WS is down.
    worker
        .presence(Action::Presence { canvas, epoch: 1, camera: coordinates::home(canvas), preview: vec![], cursor: None, active_layer: 0, stroke: None })
        .unwrap();
    wait_for(&|ev| matches!(ev, Event::Response { response: Response::Peers { peers }, .. } if peers.len() == 1 && peers[0].profile == peer_owner));

    // Phase 2: Reconnect WS.
    ws_mode.store(0, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && ws_connections.load(Ordering::SeqCst) < 2 {
        while worker.poll().is_ok() {}
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ws_connections.load(Ordering::SeqCst) >= 2, "WS must reconnect after 503 clears");

    // Phase 3: Drop WS & return 404 on /v1/ws -> WorldWorker falls back to HTTP cleanly and keeps committing edits & receiving peer events!
    ws_mode.store(2, Ordering::Release);
    drop_ws_tx.send(()).unwrap();
    std::thread::sleep(Duration::from_millis(400));

    let s3 = Stroke {
        id: StrokeId::new(&hex(303)).unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[3.0, 3.0], [4.0, 4.0]],
        width: 3.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 0,
        brush: None,
        samples: None,
    };
    worker.send(Command::Edit { canvas, action: Edit::AddStroke { stroke: s3 } }).unwrap();
    wait_for(&|ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 3));

    drop(worker);
    stop.store(true, Ordering::Release);
    srv_thread.join().unwrap();
}

#[test]
fn probe_world_worker_recovers_ws_on_second_canvas_after_canvas_scoped_kick() {
    let root = tempfile::tempdir().unwrap();
    let canvas1 = CanvasId::new(&hex(11)).unwrap();
    let canvas2 = CanvasId::new(&hex(12)).unwrap();

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let listener = rt.block_on(TokioTcpListener::bind("127.0.0.1:0")).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let mut room = Outbox::open(root.path().join("room.db"), Box::new(MemCredentials::default())).unwrap();
    room.configure(&endpoint, "Kick Switcher").unwrap();
    let pair = room.next().unwrap().unwrap();
    let profile = room.status().profile.unwrap();
    room.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let owner = OwnerId::new(profile.id.as_str()).unwrap();

    let c1_revoked = Arc::new(AtomicBool::new(false));
    let c2_ws_subscribed = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let (kick_tx, kick_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let kick_rx = Arc::new(tokio::sync::Mutex::new(kick_rx));

    let srv_c1_rev = Arc::clone(&c1_revoked);
    let srv_c2_sub = Arc::clone(&c2_ws_subscribed);
    let srv_stop = Arc::clone(&stop);
    let srv_kick = Arc::clone(&kick_rx);

    let srv_thread = std::thread::spawn(move || {
        rt.block_on(async move {
            while !srv_stop.load(Ordering::Acquire) {
                let Ok(Ok((mut tcp, _))) = tokio::time::timeout(Duration::from_millis(20), listener.accept()).await else {
                    continue;
                };
                let mut peek = [0u8; 64];
                let Ok(n) = tcp.peek(&mut peek).await else { continue };
                if String::from_utf8_lossy(&peek[..n]).starts_with("GET /v1/ws") {
                    let srv_c2_sub = Arc::clone(&srv_c2_sub);
                    let srv_stop = Arc::clone(&srv_stop);
                    let srv_kick = Arc::clone(&srv_kick);
                    tokio::spawn(async move {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else { return };
                        let mut kick_rx = srv_kick.lock().await;
                        loop {
                            if srv_stop.load(Ordering::Acquire) {
                                break;
                            }
                            if kick_rx.try_recv().is_ok() {
                                let k = serde_json::to_string(&WsServerFrame::Kicked { canvas: Some(canvas1), room: None, reason: "revoked".into() }).unwrap();
                                let _ = ws.send(Message::Text(k.into())).await;
                                let _ = ws
                                    .close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                                        code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
                                        reason: "revoked".into(),
                                    }))
                                    .await;
                                break;
                            }
                            match tokio::time::timeout(Duration::from_millis(10), ws.next()).await {
                                Ok(Some(Ok(Message::Text(txt)))) => {
                                    if let Ok(WsClientFrame::SubscribeCanvas { canvas, epoch }) = WsClientFrame::decode(txt.as_bytes()) {
                                        if canvas == canvas2 {
                                            srv_c2_sub.store(true, Ordering::Release);
                                        }
                                        let ack = serde_json::to_string(&WsServerFrame::SubscribedCanvas { canvas, epoch, revision: 0 }).unwrap();
                                        let _ = ws.send(Message::Text(ack.into())).await;
                                    }
                                }
                                Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => break,
                                _ => {}
                            }
                        }
                    });
                    continue;
                }

                let Some((_headers, body)) = read_http_head_and_body(&mut tcp).await else { continue };
                let req = wire::Request::decode(&body).unwrap();
                match req.action {
                    Action::List { .. } => {
                        let bytes = serde_json::to_vec(&Response::Canvases { items: vec![], next: None }).unwrap();
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                        let _ = tcp.write_all(head.as_bytes()).await;
                        let _ = tcp.write_all(&bytes).await;
                    }
                    Action::Info { canvas } => {
                        if canvas == canvas1 && srv_c1_rev.load(Ordering::Acquire) {
                            let bytes =
                                serde_json::to_vec(&photocraft_party::protocol::Fault { code: "unauthorized".into(), message: "removed".into() }).unwrap();
                            let head = format!(
                                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bytes.len()
                            );
                            let _ = tcp.write_all(head.as_bytes()).await;
                            let _ = tcp.write_all(&bytes).await;
                        } else {
                            let bytes = serde_json::to_vec(&Response::Canvas {
                                info: CanvasSummary {
                                    canvas,
                                    owner,
                                    name: "Canvas".into(),
                                    initial_name: "Canvas".into(),
                                    revision: 0,
                                    epoch: 1,
                                    import_origin: None,
                                    updated_ms: 0,
                                },
                            })
                            .unwrap();
                            let head =
                                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                            let _ = tcp.write_all(head.as_bytes()).await;
                            let _ = tcp.write_all(&bytes).await;
                        }
                    }
                    other => panic!("unexpected action: {other:?}"),
                }
            }
        });
    });

    let worker = WorldWorker::start(root.path().join("world.db"), None).unwrap();
    worker.send(Command::Access(WorldAccess::from_room(&room).unwrap())).unwrap();
    worker.send(Command::Open(canvas1)).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut opened1 = false;
    while Instant::now() < deadline && !opened1 {
        while let Ok(ev) = worker.poll() {
            if matches!(ev, Event::State { info, .. } if info.canvas == canvas1) {
                opened1 = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(opened1);
    std::thread::sleep(Duration::from_millis(100));

    // Canvas 1 membership is revoked -> server sends Kicked{canvas: Some(canvas1)} & Close(1008).
    c1_revoked.store(true, Ordering::Release);
    kick_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_revoked = false;
    while Instant::now() < deadline && !saw_revoked {
        while let Ok(ev) = worker.poll() {
            if matches!(ev, Event::Revoked { canvas } if canvas == canvas1) {
                saw_revoked = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_revoked);

    // Now user opens Canvas 2 (which they still own/have access to) -> WS should subscribe to Canvas 2!
    worker.send(Command::Open(canvas2)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut opened2 = false;
    while Instant::now() < deadline {
        while let Ok(ev) = worker.poll() {
            if matches!(ev, Event::State { info, .. } if info.canvas == canvas2) {
                opened2 = true;
            }
        }
        if opened2 && c2_ws_subscribed.load(Ordering::Acquire) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(opened2);
    assert!(
        c2_ws_subscribed.load(Ordering::Acquire),
        "WorldWorker permanently disabled WS (ws_stopped = true) after a canvas-scoped Kicked on canvas1, starving canvas2 of WS push!"
    );

    drop(worker);
    stop.store(true, Ordering::Release);
    srv_thread.join().unwrap();
}
