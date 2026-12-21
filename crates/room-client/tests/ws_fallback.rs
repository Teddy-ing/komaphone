#![cfg(not(target_arch = "wasm32"))]
//! End-to-end loopback tests for WebSocket push wakeups, presence streaming,
//! polling suppression, and automatic HTTP fallback on WS drop.
use futures_util::{SinkExt, StreamExt};
use photocraft_party::{
    Mode, RoomId,
    protocol::{Operation, RpcRequest, RpcResponse},
    room::Room,
};
use photocraft_room_client::{
    ClientEvent, ClientOptions, CredentialStore, Outbox, Result, Worker,
    world_worker::{Command, Event, WorldAccess, WorldWorker},
};
use photocraft_scene::{
    CanvasId, OwnerId, Point, RegionKey, Srgba, Stroke, StrokeId, Wide, coordinates,
    shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState},
    world_protocol::{self as wire, Action, CanvasSummary, Response, WsClientFrame, WsServerFrame},
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_tungstenite::tungstenite::{
    handshake::server::{ErrorResponse, Request as WsReq, Response as WsResp},
    protocol::Message,
};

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

async fn read_http_head_and_body(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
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

struct WorldMockServer {
    endpoint: String,
    world: Arc<Mutex<WorldState>>,
    info_calls: Arc<AtomicUsize>,
    http_presence_calls: Arc<AtomicUsize>,
    ws_reject_503: Arc<AtomicBool>,
    ws_connections: Arc<AtomicUsize>,
    ws_presence_seen: Arc<AtomicUsize>,
    ws_subscribed: Arc<AtomicBool>,
    push_tx: mpsc::UnboundedSender<WsServerFrame>,
    drop_ws_tx: mpsc::UnboundedSender<()>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WorldMockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn spawn_world_mock_server(canvas: CanvasId, owner: OwnerId) -> WorldMockServer {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let world = Arc::new(Mutex::new(WorldState::new(canvas, owner, "Shared WS".into()).unwrap()));
    let info_calls = Arc::new(AtomicUsize::new(0));
    let http_presence_calls = Arc::new(AtomicUsize::new(0));
    let ws_reject_503 = Arc::new(AtomicBool::new(false));
    let ws_connections = Arc::new(AtomicUsize::new(0));
    let ws_presence_seen = Arc::new(AtomicUsize::new(0));
    let ws_subscribed = Arc::new(AtomicBool::new(false));
    let (push_tx, push_rx) = mpsc::unbounded_channel::<WsServerFrame>();
    let push_rx = Arc::new(tokio::sync::Mutex::new(push_rx));
    let (drop_ws_tx, drop_ws_rx) = mpsc::unbounded_channel::<()>();
    let drop_ws_rx = Arc::new(tokio::sync::Mutex::new(drop_ws_rx));
    let stop = Arc::new(AtomicBool::new(false));

    let srv_world = Arc::clone(&world);
    let srv_info = Arc::clone(&info_calls);
    let srv_http_pres = Arc::clone(&http_presence_calls);
    let srv_503 = Arc::clone(&ws_reject_503);
    let srv_ws_conns = Arc::clone(&ws_connections);
    let srv_ws_pres = Arc::clone(&ws_presence_seen);
    let srv_ws_sub = Arc::clone(&ws_subscribed);
    let srv_stop = Arc::clone(&stop);

    let thread = std::thread::spawn(move || {
        rt.block_on(async move {
            let stream_id = OpId::new(&hex(555)).unwrap();
            while !srv_stop.load(Ordering::Acquire) {
                let Ok(Ok((mut tcp, _))) = tokio::time::timeout(Duration::from_millis(20), listener.accept()).await else {
                    continue;
                };
                let mut peek = [0u8; 64];
                let Ok(n) = tcp.peek(&mut peek).await else { continue };
                if String::from_utf8_lossy(&peek[..n]).starts_with("GET /v1/ws") {
                    if srv_503.load(Ordering::Acquire) {
                        let _ = read_http_head_and_body(&mut tcp).await;
                        let _ = tcp.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        continue;
                    }
                    let srv_ws_conns = Arc::clone(&srv_ws_conns);
                    let srv_ws_pres = Arc::clone(&srv_ws_pres);
                    let srv_ws_sub = Arc::clone(&srv_ws_sub);
                    let push_rx = Arc::clone(&push_rx);
                    let drop_ws_rx = Arc::clone(&drop_ws_rx);
                    let srv_stop = Arc::clone(&srv_stop);
                    tokio::spawn(async move {
                        let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(
                            tcp,
                            #[allow(clippy::result_large_err)]
                            |req: &WsReq, resp: WsResp| -> std::result::Result<WsResp, ErrorResponse> {
                                assert!(req.headers().get("authorization").is_some());
                                Ok(resp)
                            },
                        )
                        .await
                        else {
                            return;
                        };
                        srv_ws_conns.fetch_add(1, Ordering::SeqCst);
                        let mut push_rx = push_rx.lock().await;
                        let mut drop_ws_rx = drop_ws_rx.lock().await;
                        loop {
                            if srv_stop.load(Ordering::Acquire) || drop_ws_rx.try_recv().is_ok() {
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
                                    if let Ok(frame) = WsClientFrame::decode(txt.as_bytes()) {
                                        match frame {
                                            WsClientFrame::SubscribeCanvas { canvas: c, epoch } => {
                                                srv_ws_sub.store(true, Ordering::Release);
                                                let ack = serde_json::to_string(&WsServerFrame::SubscribedCanvas { canvas: c, epoch, revision: 0 }).unwrap();
                                                let _ = ws.send(Message::Text(ack.into())).await;
                                            }
                                            WsClientFrame::Presence { .. } => {
                                                srv_ws_pres.fetch_add(1, Ordering::SeqCst);
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                Ok(Some(Ok(Message::Ping(p)))) => {
                                    let _ = ws.send(Message::Pong(p)).await;
                                }
                                Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => break,
                                Ok(Some(Ok(_))) | Err(_) => {}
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
                        srv_info.fetch_add(1, Ordering::SeqCst);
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
                    Action::PresenceOpen { canvas: c, epoch, nonce } => {
                        srv_http_pres.fetch_add(1, Ordering::SeqCst);
                        Response::PresenceReady { canvas: c, epoch, nonce, stream: stream_id }
                    }
                    Action::PresenceUpdate { canvas: c, stream, serial, .. } => {
                        srv_http_pres.fetch_add(1, Ordering::SeqCst);
                        Response::PresenceSnapshot { canvas: c, stream, observation: serial, peers: vec![] }
                    }
                    Action::PresenceRead { canvas: c, stream } => {
                        srv_http_pres.fetch_add(1, Ordering::SeqCst);
                        Response::PresenceSnapshot { canvas: c, stream, observation: 1, peers: vec![] }
                    }
                    other => panic!("unexpected action: {other:?}"),
                };
                let resp_bytes = serde_json::to_vec(&resp).unwrap();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp_bytes.len());
                let _ = tcp.write_all(head.as_bytes()).await;
                let _ = tcp.write_all(&resp_bytes).await;
            }
        });
    });

    WorldMockServer {
        endpoint,
        world,
        info_calls,
        http_presence_calls,
        ws_reject_503,
        ws_connections,
        ws_presence_seen,
        ws_subscribed,
        push_tx,
        drop_ws_tx,
        stop,
        thread: Some(thread),
    }
}

fn wait_world(worker: &WorldWorker, timeout: Duration, mut pred: impl FnMut(Event) -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        while let Ok(ev) = worker.poll() {
            if pred(ev) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("WorldWorker timed out waiting for condition");
}

#[test]
fn world_worker_ws_suppresses_500ms_info_polls_wakes_on_revision_streams_presence_and_falls_back_to_http_on_drop() {
    let root = tempfile::tempdir().unwrap();
    let mut room = Outbox::open(root.path().join("room.db"), Box::new(MemCredentials::default())).unwrap();
    room.configure("http://127.0.0.1:43127", "WS World User").unwrap();
    let pair = room.next().unwrap().unwrap();
    let profile = room.status().profile.unwrap();
    room.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let owner = OwnerId::new(profile.id.as_str()).unwrap();
    let peer_owner = OwnerId::new(&hex(99)).unwrap();
    let peer_device = DeviceId::new(&hex(98)).unwrap();
    let canvas = CanvasId::new(&hex(1)).unwrap();

    let srv = spawn_world_mock_server(canvas, owner);
    let mut room = Outbox::open(root.path().join("room2.db"), Box::new(MemCredentials::default())).unwrap();
    room.configure(&srv.endpoint, "WS World User").unwrap();
    let pair = room.next().unwrap().unwrap();
    let profile = room.status().profile.unwrap();
    room.acknowledge(&pair, &RpcResponse::Paired { participant: profile }).unwrap();

    let worker = WorldWorker::start(root.path().join("world.db"), None).unwrap();
    worker.send(Command::Access(WorldAccess::from_room(&room).unwrap())).unwrap();
    worker.send(Command::Open(canvas)).unwrap();

    wait_world(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::State { .. }));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !srv.ws_subscribed.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(srv.ws_subscribed.load(Ordering::Acquire));
    // Give the client loop a brief moment to ingest SubscribedCanvas before sampling baseline.
    std::thread::sleep(Duration::from_millis(80));

    // 1. Verify 500ms HTTP Action::Info polling is suppressed while WS is healthy.
    let baseline_info = srv.info_calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(1150));
    assert_eq!(srv.info_calls.load(Ordering::SeqCst), baseline_info, "expected zero 500ms Info polls while WS is healthy");

    // 2. Append revision 1 on server & push CanvasRevision over WS -> < 200ms wakeup & sync!
    let stroke_id = StrokeId::new(&hex(700)).unwrap();
    {
        let mut w = srv.world.lock().unwrap();
        let stroke = Stroke {
            id: stroke_id,
            canvas,
            owner: peer_owner,
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[0.0, 0.0], [5.0, 5.0]],
            width: 3.0,
            color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            preserve_alpha: false,
            layer: 0,
            brush: None,
            samples: None,
        };
        w.apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&hex(701)).unwrap(),
                canvas,
                author: peer_owner,
                device: peer_device,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke },
            },
        })
        .unwrap();
    }
    let push_start = Instant::now();
    srv.push_tx.send(WsServerFrame::CanvasRevision { canvas, revision: 1, epoch: 1 }).unwrap();
    wait_world(&worker, Duration::from_secs(2), |ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 1));
    assert!(push_start.elapsed() < Duration::from_millis(400), "WS revision wakeup too slow: {:?}", push_start.elapsed());

    // 3. Send presence over WS and verify CanvasPresence arrives with committed-stroke dedup.
    let _ = worker
        .presence(Action::Presence {
            canvas,
            epoch: 1,
            camera: coordinates::home(canvas),
            preview: vec![],
            cursor: Some(Point { x: Wide(5), y: Wide(6) }),
            active_layer: 0,
            stroke: None,
        })
        .unwrap();
    let committed_style = wire::PreviewStyle {
        id: stroke_id,
        anchor: RegionKey::default(),
        width: 3.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 0,
        brush: None,
        samples: None,
    };
    srv.push_tx
        .send(WsServerFrame::CanvasPresence {
            canvas,
            peers: vec![wire::Peer {
                profile: peer_owner,
                device: peer_device,
                camera: coordinates::home(canvas),
                preview: vec![[0.0, 0.0], [5.0, 5.0]],
                cursor: Some(Point { x: Wide(10), y: Wide(20) }),
                active_layer: 0,
                stroke: Some(committed_style),
                expires_at_ms: 999_999,
            }],
        })
        .unwrap();
    wait_world(&worker, Duration::from_secs(2), |ev| match ev {
        Event::Response { sequence: 0, response: Response::Peers { peers } } if peers.len() == 1 => {
            assert!(peers[0].stroke.is_none(), "committed stroke must be stripped from WS presence");
            assert!(peers[0].preview.is_empty());
            true
        }
        _ => false,
    });
    assert!(srv.ws_presence_seen.load(Ordering::SeqCst) >= 1);
    assert_eq!(srv.http_presence_calls.load(Ordering::SeqCst), 0);

    // 4. Drop WS and temporarily fail reconnects with 503 -> verify automatic fallback to HTTP 500ms Info & HTTP Presence!
    srv.ws_reject_503.store(true, Ordering::Release);
    srv.drop_ws_tx.send(()).unwrap();
    let after_drop_info = srv.info_calls.load(Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && srv.info_calls.load(Ordering::SeqCst) < after_drop_info + 2 {
        while worker.poll().is_ok() {}
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(srv.info_calls.load(Ordering::SeqCst) >= after_drop_info + 2, "HTTP 500ms fallback Info polling did not resume on WS drop");

    worker
        .presence(Action::Presence {
            canvas,
            epoch: 1,
            camera: coordinates::home(canvas),
            preview: vec![],
            cursor: Some(Point { x: Wide(1), y: Wide(2) }),
            active_layer: 0,
            stroke: None,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && srv.http_presence_calls.load(Ordering::SeqCst) == 0 {
        while worker.poll().is_ok() {}
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(srv.http_presence_calls.load(Ordering::SeqCst) >= 1, "HTTP presence fallback did not activate while WS was down");

    // 5. Re-enable WS -> auto-reconnects!
    srv.ws_reject_503.store(false, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && srv.ws_connections.load(Ordering::SeqCst) < 2 {
        while worker.poll().is_ok() {}
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(srv.ws_connections.load(Ordering::SeqCst) >= 2);

    drop(worker);
    drop(srv);
}

#[test]
fn room_worker_ws_wakes_immediately_on_room_revision_and_falls_back_to_http_on_drop() {
    let root = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let db_path = root.path().join("rooms.sqlite3");
    let creds = MemCredentials::default();
    let mut store = Outbox::open(&db_path, Box::new(creds.clone())).unwrap();
    store.configure(&endpoint, "Party Host").unwrap();
    let pair = store.next().unwrap().unwrap();
    let profile = store.status().profile.unwrap();
    store.acknowledge(&pair, &RpcResponse::Paired { participant: profile.clone() }).unwrap();
    let room_id = RoomId::new(&hex(42)).unwrap();
    let room_state = Arc::new(Mutex::new(Room::new(room_id, profile.clone(), Mode::Animation { rotations: 1 }, None).unwrap()));
    store.update_poll(room_state.lock().unwrap().view(profile.id).unwrap()).unwrap();
    drop(store);

    let poll_calls = Arc::new(AtomicUsize::new(0));
    let ws_subscribed = Arc::new(AtomicBool::new(false));
    let ws_reject_503 = Arc::new(AtomicBool::new(false));
    let (push_tx, push_rx) = mpsc::unbounded_channel::<WsServerFrame>();
    let push_rx = Arc::new(tokio::sync::Mutex::new(push_rx));
    let (drop_ws_tx, drop_ws_rx) = mpsc::unbounded_channel::<()>();
    let drop_ws_rx = Arc::new(tokio::sync::Mutex::new(drop_ws_rx));
    let stop = Arc::new(AtomicBool::new(false));

    let srv_room = Arc::clone(&room_state);
    let srv_polls = Arc::clone(&poll_calls);
    let srv_ws_sub = Arc::clone(&ws_subscribed);
    let srv_503 = Arc::clone(&ws_reject_503);
    let srv_stop = Arc::clone(&stop);
    let srv_profile_id = profile.id;

    let server_thread = std::thread::spawn(move || {
        rt.block_on(async move {
            while !srv_stop.load(Ordering::Acquire) {
                let Ok(Ok((mut tcp, _))) = tokio::time::timeout(Duration::from_millis(20), listener.accept()).await else {
                    continue;
                };
                let mut peek = [0u8; 64];
                let Ok(n) = tcp.peek(&mut peek).await else { continue };
                if String::from_utf8_lossy(&peek[..n]).starts_with("GET /v1/ws") {
                    if srv_503.load(Ordering::Acquire) {
                        let _ = read_http_head_and_body(&mut tcp).await;
                        let _ = tcp.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        continue;
                    }
                    let srv_ws_sub = Arc::clone(&srv_ws_sub);
                    let push_rx = Arc::clone(&push_rx);
                    let drop_ws_rx = Arc::clone(&drop_ws_rx);
                    let srv_stop = Arc::clone(&srv_stop);
                    tokio::spawn(async move {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else { return };
                        let mut push_rx = push_rx.lock().await;
                        let mut drop_ws_rx = drop_ws_rx.lock().await;
                        loop {
                            if srv_stop.load(Ordering::Acquire) {
                                break;
                            }
                            if drop_ws_rx.try_recv().is_ok() {
                                drop(ws);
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
                                    if let Ok(WsClientFrame::SubscribeRoom { room, epoch }) = WsClientFrame::decode(txt.as_bytes()) {
                                        srv_ws_sub.store(true, Ordering::Release);
                                        let ack = serde_json::to_string(&WsServerFrame::SubscribedRoom { room, epoch, revision: 0 }).unwrap();
                                        let _ = ws.send(Message::Text(ack.into())).await;
                                    }
                                }
                                Ok(Some(Ok(Message::Ping(p)))) => {
                                    let _ = ws.send(Message::Pong(p)).await;
                                }
                                Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => break,
                                Ok(Some(Ok(_))) | Err(_) => {}
                            }
                        }
                    });
                    continue;
                }

                let Some((_headers, body)) = read_http_head_and_body(&mut tcp).await else { continue };
                let req = RpcRequest::decode(&body).unwrap();
                let resp = match req.operation {
                    Operation::Poll { .. } => {
                        srv_polls.fetch_add(1, Ordering::SeqCst);
                        let view = srv_room.lock().unwrap().view(srv_profile_id).unwrap();
                        RpcResponse::Room { view: Box::new(view), outcome: None }
                    }
                    other => panic!(
                        "unexpected party op: {}",
                        serde_json::to_string(&RpcRequest {
                            protocol_version: photocraft_party::protocol::PROTOCOL_VERSION,
                            request_id: req.request_id,
                            operation: other,
                        })
                        .unwrap()
                    ),
                };
                let resp_bytes = serde_json::to_vec(&resp).unwrap();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp_bytes.len());
                let _ = tcp.write_all(head.as_bytes()).await;
                let _ = tcp.write_all(&resp_bytes).await;
            }
        });
    });

    let worker = Worker::start_with_credentials(db_path, ClientOptions::default(), Box::new(creds)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !ws_subscribed.load(Ordering::Acquire) {
        while worker.poll().is_ok() {}
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ws_subscribed.load(Ordering::Acquire));

    // Verify 250ms HTTP Operation::Poll is suppressed while WS is healthy.
    let baseline_polls = poll_calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(750));
    assert_eq!(poll_calls.load(Ordering::SeqCst), baseline_polls, "expected zero 250ms HTTP Polls while room WS is healthy");

    // Advance room on server (guest joins -> rev becomes 1) and push RoomRevision.
    {
        let mut r = room_state.lock().unwrap();
        let guest = photocraft_party::Participant {
            id: photocraft_party::ParticipantId::new(&hex(77)).unwrap(),
            device: photocraft_party::DeviceId::new(&hex(78)).unwrap(),
            display_name: "Guest".into(),
        };
        r.apply(guest.id, 0, 0, photocraft_party::room::Action::Join { participant: guest }).unwrap();
    }
    let ws_room_id = photocraft_scene::world_protocol::RoomId::new(room_id.as_str()).unwrap();
    let push_start = Instant::now();
    push_tx.send(WsServerFrame::RoomRevision { room: ws_room_id, revision: 1, epoch: 0 }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_rev1 = false;
    while Instant::now() < deadline {
        while let Ok(ev) = worker.poll() {
            if let ClientEvent::Status { status, .. } = ev
                && status.room.as_ref().is_some_and(|r| r.revision == 1)
            {
                saw_rev1 = true;
            }
        }
        if saw_rev1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_rev1);
    assert!(push_start.elapsed() < Duration::from_millis(350), "room WS wakeup too slow: {:?}", push_start.elapsed());

    // Drop WS & reject reconnect -> 250ms HTTP polling resumes automatically.
    ws_reject_503.store(true, Ordering::Release);
    drop_ws_tx.send(()).unwrap();
    let after_drop = poll_calls.load(Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && poll_calls.load(Ordering::SeqCst) < after_drop + 2 {
        while worker.poll().is_ok() {}
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(poll_calls.load(Ordering::SeqCst) >= after_drop + 2, "HTTP 250ms fallback Poll did not resume on WS drop");

    drop(worker);
    stop.store(true, Ordering::Release);
    server_thread.join().unwrap();
}
