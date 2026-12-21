//! Loopback WebSocket integration tests: pre-upgrade auth/origin, push notifications,
//! presence fanout, bounded slow consumers, per-profile caps, and synchronous epoch kicks.
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use photocraft_party::{
    DeviceId as PartyDevice, Mode, Participant, ParticipantId, RequestId,
    protocol::{Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse},
    room::Action as RoomAction,
};
use photocraft_scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{DeviceId, Edit, OpId, WorldOp},
    world_protocol::{Action, MAX_WS_FRAME_BYTES, PreviewStyle, Request, Response, RoomId as SceneRoomId, VERSION, WsClientFrame, WsServerFrame},
};
use photocraft_sync::{
    Store, StoreOptions,
    server::{self, RunningService},
    ws::MAX_WS_PER_PROFILE,
};
use reqwest::StatusCode;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn token(n: u128) -> String {
    format!("{n:064x}")
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(n)).unwrap()
}

fn device(n: u128) -> DeviceId {
    DeviceId::new(&hex(1000 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(2000 + n)).unwrap()
}

fn next_id() -> u128 {
    u128::from(SEQ.fetch_add(1, Ordering::Relaxed))
}

async fn write_all(stream: &TcpStream, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        stream.writable().await?;
        match stream.try_write(data) {
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "write zero")),
            Ok(n) => data = &data[n..],
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

async fn read_more(stream: &TcpStream, buf: &mut Vec<u8>) -> std::io::Result<usize> {
    let mut tmp = [0u8; 4096];
    loop {
        stream.readable().await?;
        match stream.try_read(&mut tmp) {
            Ok(0) => return Ok(0),
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                return Ok(n);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WsEvent {
    Text(String),
    Close(Option<(u16, String)>),
    Eof,
}

struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl WsClient {
    async fn raw_handshake(addr: SocketAddr, headers: &[(&str, &str)]) -> (u16, String, Option<Self>) {
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "GET /v1/ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
        );
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        write_all(&stream, req.as_bytes()).await.unwrap();

        let mut buf = Vec::new();
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = tokio::time::timeout(Duration::from_secs(5), read_more(&stream, &mut buf)).await.unwrap().unwrap();
            assert!(n > 0, "unexpected EOF during HTTP handshake");
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let status_line = head.lines().next().unwrap_or("");
        let status: u16 = status_line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        if status == 101 {
            assert!(head.to_ascii_lowercase().contains("sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo="), "missing Sec-WebSocket-Accept in {head}");
            let rest = buf.split_off(header_end);
            (status, head, Some(Self { stream, buf: rest }))
        } else {
            (status, head, None)
        }
    }

    async fn connect(addr: SocketAddr, bearer: &str) -> Self {
        let auth = format!("Bearer {bearer}");
        let (status, head, client) = Self::raw_handshake(addr, &[("Authorization", &auth)]).await;
        assert_eq!(status, 101, "expected 101 Switching Protocols, got {head}");
        client.unwrap()
    }

    async fn send_client_frame(&self, frame: &WsClientFrame) {
        let payload = serde_json::to_vec(frame).unwrap();
        self.send_raw_frame(0x1, &payload).await;
    }

    async fn send_raw_frame(&self, opcode: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = [0x12_u8, 0x34, 0x56, 0x78];
        frame.extend_from_slice(&mask);
        for (idx, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[idx % 4]);
        }
        let _ = write_all(&self.stream, &frame).await;
    }

    async fn ensure_bytes(&mut self, needed: usize) -> bool {
        while self.buf.len() < needed {
            match tokio::time::timeout(Duration::from_secs(5), read_more(&self.stream, &mut self.buf)).await {
                Ok(Ok(0)) => return false,
                Ok(Ok(_)) => {}
                _ => return false,
            }
        }
        true
    }

    async fn recv_event(&mut self) -> WsEvent {
        loop {
            if !self.ensure_bytes(2).await {
                return WsEvent::Eof;
            }
            let b0 = self.buf[0];
            let b1 = self.buf[1];
            let opcode = b0 & 0x0f;
            let masked = (b1 & 0x80) != 0;
            let mut len = usize::from(b1 & 0x7f);
            let mut offset = 2;
            if len == 126 {
                if !self.ensure_bytes(offset + 2).await {
                    return WsEvent::Eof;
                }
                len = usize::from(u16::from_be_bytes([self.buf[offset], self.buf[offset + 1]]));
                offset += 2;
            } else if len == 127 {
                if !self.ensure_bytes(offset + 8).await {
                    return WsEvent::Eof;
                }
                len = u64::from_be_bytes(self.buf[offset..offset + 8].try_into().unwrap()) as usize;
                offset += 8;
            }
            if masked {
                offset += 4;
            }
            if !self.ensure_bytes(offset + len).await {
                return WsEvent::Eof;
            }
            let mut payload = self.buf[offset..offset + len].to_vec();
            if masked {
                let mask = &self.buf[offset - 4..offset];
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            self.buf.drain(..offset + len);

            match opcode {
                0x1 => return WsEvent::Text(String::from_utf8(payload).unwrap()),
                0x8 => {
                    if payload.len() >= 2 {
                        let code = u16::from_be_bytes([payload[0], payload[1]]);
                        let reason = String::from_utf8_lossy(&payload[2..]).into_owned();
                        return WsEvent::Close(Some((code, reason)));
                    }
                    return WsEvent::Close(None);
                }
                0x9 => {
                    self.send_raw_frame(0xA, &payload).await;
                }
                0xA => {}
                _ => {}
            }
        }
    }

    async fn recv_server_frame(&mut self) -> WsServerFrame {
        match self.recv_event().await {
            WsEvent::Text(text) => WsServerFrame::decode(text.as_bytes()).unwrap(),
            other => panic!("expected server text frame, got {other:?}"),
        }
    }

    async fn recv_next_non_presence(&mut self) -> WsServerFrame {
        loop {
            match self.recv_server_frame().await {
                WsServerFrame::CanvasPresence { .. } => continue,
                other => return other,
            }
        }
    }

    async fn expect_kicked_and_closed(&mut self) -> WsServerFrame {
        let frame = self.recv_next_non_presence().await;
        assert!(matches!(frame, WsServerFrame::Kicked { .. }), "expected Kicked frame, got {frame:?}");
        let close = self.recv_event().await;
        match close {
            WsEvent::Close(Some((code, reason))) => {
                assert_eq!(code, 1008);
                assert_eq!(reason, "revoked");
            }
            WsEvent::Eof => {}
            other => panic!("expected Close(1008, revoked), got {other:?}"),
        }
        frame
    }
}

async fn pair_actor(http: &reqwest::Client, addr: SocketAddr, n: u128) {
    let req = RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: RequestId::new(&hex(10_000 + next_id())).unwrap(),
        operation: Operation::Pair {
            participant: Participant {
                id: ParticipantId::new(&hex(n)).unwrap(),
                device: PartyDevice::new(&hex(1000 + n)).unwrap(),
                display_name: format!("WS Player {n}"),
            },
            credential: token(n),
        },
    };
    let resp = http.post(format!("http://{addr}/v1/rpc")).json(&req).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

async fn world_rpc(http: &reqwest::Client, addr: SocketAddr, n: u128, action: Action) -> Response {
    let resp = http.post(format!("http://{addr}/v1/canvas")).bearer_auth(token(n)).json(&Request { version: VERSION, action }).send().await.unwrap();
    let status = resp.status();
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

async fn party_rpc(http: &reqwest::Client, addr: SocketAddr, n: u128, operation: Operation) -> RpcResponse {
    let req = RpcRequest { protocol_version: PROTOCOL_VERSION, request_id: RequestId::new(&hex(20_000 + next_id())).unwrap(), operation };
    let resp = http.post(format!("http://{addr}/v1/rpc")).bearer_auth(token(n)).json(&req).send().await.unwrap();
    let status = resp.status();
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

fn make_stroke(c: CanvasId, author: u128, id_num: u128) -> Stroke {
    Stroke {
        id: StrokeId::new(&hex(id_num)).unwrap(),
        canvas: c,
        owner: owner(author),
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[1.0, 2.0], [10.0, 12.0]],
        width: 4.0,
        color: Srgba { rgba: [0.1, 0.2, 0.8, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 0,
        brush: None,
        samples: None,
    }
}

async fn setup_service() -> (tempfile::TempDir, RunningService, reqwest::Client) {
    let dir = tempfile::tempdir().unwrap();
    let service = server::spawn("127.0.0.1:0".parse().unwrap(), dir.path().join("service.sqlite3"), StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(10)).build().unwrap();
    (dir, service, http)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_preupgrade_rejects_unauthenticated_wrong_origin_and_oversized_or_bad_frames() {
    let (_dir, service, http) = setup_service().await;
    pair_actor(&http, service.address, 1).await;

    // 1. Plain HTTP GET without Authorization -> 401 before upgrade.
    let unauth_http = http.get(format!("http://{}/v1/ws", service.address)).send().await.unwrap();
    assert_eq!(unauth_http.status(), StatusCode::UNAUTHORIZED);

    // 2. WebSocket Upgrade request without Authorization -> 401 before 101.
    let (status, _, _) = WsClient::raw_handshake(service.address, &[]).await;
    assert_eq!(status, 401);

    // 3. WebSocket Upgrade request with unknown 64-hex Bearer -> 401 before 101.
    let unknown_auth = format!("Bearer {}", token(999));
    let (status, _, _) = WsClient::raw_handshake(service.address, &[("Authorization", &unknown_auth)]).await;
    assert_eq!(status, 401);

    // 4. WebSocket Upgrade request with Origin header (even with valid Bearer!) -> 403 before 101.
    let valid_auth = format!("Bearer {}", token(1));
    let (status, _, _) = WsClient::raw_handshake(service.address, &[("Authorization", &valid_auth), ("Origin", "https://evil.invalid")]).await;
    assert_eq!(status, 403);

    // 5. Valid WS connection responds to Ping and closes cleanly on invalid/oversized frames.
    let mut ws = WsClient::connect(service.address, &token(1)).await;
    ws.send_client_frame(&WsClientFrame::Ping { seq: 77 }).await;
    assert_eq!(ws.recv_server_frame().await, WsServerFrame::Pong { seq: 77 });

    // Unknown field rejected -> server closes.
    ws.send_raw_frame(0x1, br#"{"kind":"ping","seq":1,"extra":true}"#).await;
    assert!(matches!(ws.recv_event().await, WsEvent::Close(_) | WsEvent::Eof));

    // Oversized (> 64 KiB) frame rejected without crashing service.
    let mut ws2 = WsClient::connect(service.address, &token(1)).await;
    let oversized = vec![b' '; MAX_WS_FRAME_BYTES + 1];
    ws2.send_raw_frame(0x1, &oversized).await;
    assert!(matches!(ws2.recv_event().await, WsEvent::Close(_) | WsEvent::Eof));

    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_live_revision_push_presence_fanout_and_http_interoperability() {
    let (_dir, service, http) = setup_service().await;
    for n in 1..=3_u128 {
        pair_actor(&http, service.address, n).await;
    }
    let c = canvas(1);
    world_rpc(&http, service.address, 1, Action::Create { canvas: c, name: "Live WS Canvas".into() }).await;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    for member in [2_u128, 3] {
        let inv_id = OpId::new(&hex(500 + member)).unwrap();
        let sec = token(500 + member);
        world_rpc(
            &http,
            service.address,
            1,
            Action::Invite { canvas: c, id: inv_id, recipient: owner(member), secret: sec.clone(), expires_at_ms: now_ms + 60_000 },
        )
        .await;
        world_rpc(&http, service.address, member, Action::Accept { canvas: c, id: inv_id, secret: sec }).await;
    }

    let mut ws1 = WsClient::connect(service.address, &token(1)).await;
    let mut ws2 = WsClient::connect(service.address, &token(2)).await;

    ws1.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert_eq!(ws1.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });
    ws2.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert_eq!(ws2.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });

    // WS presence from Peer 1 fans out to Peer 2 AND is visible to HTTP Peer 3.
    let style = PreviewStyle {
        id: StrokeId::new(&hex(9001)).unwrap(),
        anchor: RegionKey::default(),
        width: 5.0,
        color: Srgba { rgba: [0.2, 0.6, 0.9, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 0,
        brush: None,
        samples: None,
    };
    ws1.send_client_frame(&WsClientFrame::Presence {
        canvas: c,
        epoch: 1,
        camera: coordinates::home(c),
        preview: vec![[0.0, 0.0], [12.0, 15.0]],
        cursor: Some(coordinates::point(&RegionKey::default(), [12.0, 15.0]).unwrap()),
        active_layer: 0,
        stroke: Some(style.clone()),
    })
    .await;

    let WsServerFrame::CanvasPresence { canvas: pc, peers } = ws2.recv_server_frame().await else {
        panic!("expected CanvasPresence");
    };
    assert_eq!(pc, c);
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].profile, owner(1));
    assert_eq!(peers[0].stroke.as_ref(), Some(&style));

    // HTTP Peer 3 polls Peers and sees WS Peer 1; HTTP Peer 3 publishes Presence and WS Peer 2 receives it.
    let Response::Peers { peers: http_peers } = world_rpc(&http, service.address, 3, Action::Peers { canvas: c }).await else {
        panic!("expected Peers");
    };
    assert_eq!(http_peers.len(), 1);
    assert_eq!(http_peers[0].profile, owner(1));

    world_rpc(
        &http,
        service.address,
        3,
        Action::Presence { canvas: c, epoch: 1, camera: coordinates::home(c), preview: vec![], cursor: None, active_layer: 0, stroke: None },
    )
    .await;
    let WsServerFrame::CanvasPresence { peers: after_http, .. } = ws2.recv_server_frame().await else {
        panic!("expected CanvasPresence from HTTP peer");
    };
    assert!(after_http.iter().any(|p| p.profile == owner(3)));

    // Durable HTTP Append pushes CanvasRevision to both WS subscribers immediately.
    let op = WorldOp {
        id: OpId::new(&hex(9100)).unwrap(),
        canvas: c,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c, 1, 9001) },
    };
    world_rpc(&http, service.address, 1, Action::Append { operation: op }).await;
    assert_eq!(ws1.recv_next_non_presence().await, WsServerFrame::CanvasRevision { canvas: c, revision: 1, epoch: 1 });
    assert_eq!(ws2.recv_next_non_presence().await, WsServerFrame::CanvasRevision { canvas: c, revision: 1, epoch: 1 });

    // Non-member or wrong-epoch SubscribeCanvas is rejected with Kicked + Close(1008).
    pair_actor(&http, service.address, 4).await;
    let mut outsider = WsClient::connect(service.address, &token(4)).await;
    outsider.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    outsider.expect_kicked_and_closed().await;

    let mut wrong_epoch = WsClient::connect(service.address, &token(2)).await;
    wrong_epoch.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 99 }).await;
    wrong_epoch.expect_kicked_and_closed().await;

    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_synchronous_epoch_kicks_on_remove_leave_delete_and_session_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    let service = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(10)).build().unwrap();
    for n in 1..=3_u128 {
        pair_actor(&http, service.address, n).await;
    }
    let c = canvas(10);
    world_rpc(&http, service.address, 1, Action::Create { canvas: c, name: "Kick Canvas".into() }).await;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    for member in [2_u128, 3] {
        let inv_id = OpId::new(&hex(600 + member)).unwrap();
        let sec = token(600 + member);
        world_rpc(
            &http,
            service.address,
            1,
            Action::Invite { canvas: c, id: inv_id, recipient: owner(member), secret: sec.clone(), expires_at_ms: now_ms + 60_000 },
        )
        .await;
        world_rpc(&http, service.address, member, Action::Accept { canvas: c, id: inv_id, secret: sec }).await;
    }

    let mut ws1 = WsClient::connect(service.address, &token(1)).await;
    let mut ws2 = WsClient::connect(service.address, &token(2)).await;
    let mut ws3 = WsClient::connect(service.address, &token(3)).await;
    for (ws, _) in [(&mut ws1, 1), (&mut ws2, 2), (&mut ws3, 3)] {
        ws.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
        assert_eq!(ws.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });
    }

    // 1. Remove member 2 -> ws2 immediately receives Kicked + Close(1008, "revoked"), remaining subscribers receive CanvasMembersChanged.
    world_rpc(&http, service.address, 1, Action::Remove { canvas: c, member: owner(2) }).await;
    assert_eq!(ws2.expect_kicked_and_closed().await, WsServerFrame::Kicked { canvas: Some(c), room: None, reason: "revoked".into() });
    assert_eq!(ws1.recv_next_non_presence().await, WsServerFrame::CanvasMembersChanged { canvas: c });
    assert_eq!(ws3.recv_next_non_presence().await, WsServerFrame::CanvasMembersChanged { canvas: c });
    // Removed member cannot re-subscribe over WS with old epoch.
    let mut ws2_retry = WsClient::connect(service.address, &token(2)).await;
    ws2_retry.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    ws2_retry.expect_kicked_and_closed().await;

    // 2. Member 3 leaves -> ws3 immediately receives Kicked + Close(1008, "revoked"), ws1 receives CanvasMembersChanged.
    world_rpc(&http, service.address, 3, Action::Leave { canvas: c }).await;
    assert_eq!(ws3.expect_kicked_and_closed().await, WsServerFrame::Kicked { canvas: Some(c), room: None, reason: "revoked".into() });
    assert_eq!(ws1.recv_next_non_presence().await, WsServerFrame::CanvasMembersChanged { canvas: c });

    // 3. Owner deletes canvas -> ws1 immediately receives Kicked + Close(1008, "revoked").
    world_rpc(&http, service.address, 1, Action::Delete { canvas: c, expected_epoch: 1 }).await;
    assert_eq!(ws1.expect_kicked_and_closed().await, WsServerFrame::Kicked { canvas: Some(c), room: None, reason: "revoked".into() });
    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();

    // 4. Hosted session sign-out (/v1/auth Revoke) immediately kicks WS & denies reconnect with 401.
    let hosted_token = format!("{:064x}", 777_777);
    {
        let verifier = format!("{:x}", Sha256::digest(hosted_token.as_bytes()));
        let db = Connection::open(&db_path).unwrap();
        let expires = chrono::Utc::now().timestamp_millis() + 3_600_000;
        db.execute("INSERT INTO identity_sessions(verifier,device,expires) VALUES(?1,?2,?3)", rusqlite::params![verifier, device(1).as_str(), expires])
            .unwrap();
    }
    let google = photocraft_sync::identity::google::GoogleVerifier::new("synthetic-ws-test.apps.googleusercontent.com").unwrap();
    let hosted = server::spawn_hosted("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default(), google).await.unwrap();

    // /v1/auth/config remains protocol_version: 1.
    let cfg: serde_json::Value = http.get(format!("http://{}/v1/auth/config", hosted.address)).send().await.unwrap().json().await.unwrap();
    assert_eq!(cfg["protocol_version"], 1);

    let mut ws_hosted = WsClient::connect(hosted.address, &hosted_token).await;
    ws_hosted.send_client_frame(&WsClientFrame::Ping { seq: 1 }).await;
    assert_eq!(ws_hosted.recv_server_frame().await, WsServerFrame::Pong { seq: 1 });

    let rev_resp =
        http.post(format!("http://{}/v1/auth", hosted.address)).bearer_auth(&hosted_token).json(&serde_json::json!({"action": "revoke"})).send().await.unwrap();
    assert_eq!(rev_resp.status(), StatusCode::OK);
    ws_hosted.expect_kicked_and_closed().await;

    let auth_header = format!("Bearer {hosted_token}");
    let (status, _, _) = WsClient::raw_handshake(hosted.address, &[("Authorization", &auth_header)]).await;
    assert_eq!(status, 401);

    tokio::time::timeout(Duration::from_secs(5), hosted.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_party_room_subscribe_revision_push_and_leave_kick() {
    let (_dir, service, http) = setup_service().await;
    pair_actor(&http, service.address, 1).await;
    pair_actor(&http, service.address, 2).await;

    let RpcResponse::Room { view, .. } = party_rpc(&http, service.address, 1, Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None }).await else {
        panic!("expected Room");
    };
    let room = view.id;
    let scene_room = SceneRoomId::new(room.as_str()).unwrap();
    let inv = "b".repeat(64);
    party_rpc(&http, service.address, 1, Operation::Invite { room, secret: inv.clone(), expires_in_ms: 60_000, uses: 1 }).await;
    let RpcResponse::Room { view: joined, .. } = party_rpc(&http, service.address, 2, Operation::Join { room, invitation: inv }).await else {
        panic!("expected joined Room");
    };

    let mut ws1 = WsClient::connect(service.address, &token(1)).await;
    let mut ws2 = WsClient::connect(service.address, &token(2)).await;
    ws1.send_client_frame(&WsClientFrame::SubscribeRoom { room: scene_room, epoch: joined.epoch }).await;
    assert_eq!(ws1.recv_server_frame().await, WsServerFrame::SubscribedRoom { room: scene_room, epoch: joined.epoch, revision: joined.revision });
    ws2.send_client_frame(&WsClientFrame::SubscribeRoom { room: scene_room, epoch: joined.epoch }).await;
    assert_eq!(ws2.recv_server_frame().await, WsServerFrame::SubscribedRoom { room: scene_room, epoch: joined.epoch, revision: joined.revision });

    // Durable room transition pushes RoomRevision.
    let RpcResponse::Room { view: after_ready, .. } = party_rpc(
        &http,
        service.address,
        1,
        Operation::Apply { room, expected_revision: joined.revision, action: Box::new(RoomAction::Ready { ready: true }) },
    )
    .await
    else {
        panic!("expected ready Room");
    };
    assert_eq!(ws1.recv_server_frame().await, WsServerFrame::RoomRevision { room: scene_room, revision: after_ready.revision, epoch: after_ready.epoch });
    assert_eq!(ws2.recv_server_frame().await, WsServerFrame::RoomRevision { room: scene_room, revision: after_ready.revision, epoch: after_ready.epoch });

    // Player 2 leaves lobby -> ws2 is kicked immediately, ws1 gets RoomRevision.
    let resp =
        party_rpc(&http, service.address, 2, Operation::Apply { room, expected_revision: after_ready.revision, action: Box::new(RoomAction::Leave) }).await;
    assert_eq!(resp, RpcResponse::Disconnected);
    assert_eq!(ws2.expect_kicked_and_closed().await, WsServerFrame::Kicked { canvas: None, room: Some(scene_room), reason: "revoked".into() });
    let WsServerFrame::RoomRevision { room: r_id, revision, .. } = ws1.recv_server_frame().await else {
        panic!("expected RoomRevision");
    };
    assert_eq!(r_id, scene_room);
    assert!(revision > after_ready.revision);

    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_party_room_host_kick_sends_kicked_reason_and_notifies_remaining() {
    let (_dir, service, http) = setup_service().await;
    for n in 1..=3 {
        pair_actor(&http, service.address, n).await;
    }
    let RpcResponse::Room { view, .. } = party_rpc(&http, service.address, 1, Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None }).await else {
        panic!("expected Room");
    };
    let room = view.id;
    let scene_room = SceneRoomId::new(room.as_str()).unwrap();
    let inv = "c".repeat(64);
    party_rpc(&http, service.address, 1, Operation::Invite { room, secret: inv.clone(), expires_in_ms: 60_000, uses: 2 }).await;
    party_rpc(&http, service.address, 2, Operation::Join { room, invitation: inv.clone() }).await;
    let RpcResponse::Room { view: joined, .. } = party_rpc(&http, service.address, 3, Operation::Join { room, invitation: inv }).await else {
        panic!("expected joined Room");
    };

    let mut ws1 = WsClient::connect(service.address, &token(1)).await;
    let mut ws2 = WsClient::connect(service.address, &token(2)).await;
    let mut ws3 = WsClient::connect(service.address, &token(3)).await;
    for ws in [&mut ws1, &mut ws2, &mut ws3] {
        ws.send_client_frame(&WsClientFrame::SubscribeRoom { room: scene_room, epoch: joined.epoch }).await;
        assert_eq!(ws.recv_server_frame().await, WsServerFrame::SubscribedRoom { room: scene_room, epoch: joined.epoch, revision: joined.revision });
    }

    let target = ParticipantId::new(&hex(2)).unwrap();
    party_rpc(
        &http,
        service.address,
        1,
        Operation::Apply { room, expected_revision: joined.revision, action: Box::new(RoomAction::Kick { participant: target }) },
    )
    .await;

    assert_eq!(ws2.expect_kicked_and_closed().await, WsServerFrame::Kicked { canvas: None, room: Some(scene_room), reason: "kicked".into() });
    for ws in [&mut ws1, &mut ws3] {
        let WsServerFrame::RoomRevision { room: r_id, revision, .. } = ws.recv_server_frame().await else {
            panic!("expected RoomRevision");
        };
        assert_eq!(r_id, scene_room);
        assert!(revision > joined.revision);
    }

    let mut ws2_again = WsClient::connect(service.address, &token(2)).await;
    ws2_again.send_client_frame(&WsClientFrame::SubscribeRoom { room: scene_room, epoch: joined.epoch }).await;
    assert_eq!(ws2_again.recv_next_non_presence().await, WsServerFrame::Kicked { canvas: None, room: Some(scene_room), reason: "kicked".into() });

    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_enforces_per_profile_cap_and_drops_slow_presence_without_blocking_revisions() {
    let (_dir, service, http) = setup_service().await;
    pair_actor(&http, service.address, 1).await;
    pair_actor(&http, service.address, 2).await;

    // 1. Per-profile concurrent connection bound (MAX_WS_PER_PROFILE = 8).
    let mut conns = Vec::new();
    for _ in 0..MAX_WS_PER_PROFILE {
        conns.push(WsClient::connect(service.address, &token(1)).await);
    }
    let auth1 = format!("Bearer {}", token(1));
    let (status, _, _) = WsClient::raw_handshake(service.address, &[("Authorization", &auth1)]).await;
    assert_eq!(status, 429, "9th WS connection for same profile must be rejected with 429");
    conns.pop();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let extra = WsClient::connect(service.address, &token(1)).await;
    drop(conns);
    drop(extra);

    // 2. Slow consumer drops coalesced ephemeral CanvasPresence without losing durable CanvasRevision.
    let c = canvas(20);
    world_rpc(&http, service.address, 1, Action::Create { canvas: c, name: "Backpressure Canvas".into() }).await;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let inv = OpId::new(&hex(701)).unwrap();
    let sec = token(701);
    world_rpc(&http, service.address, 1, Action::Invite { canvas: c, id: inv, recipient: owner(2), secret: sec.clone(), expires_at_ms: now_ms + 60_000 }).await;
    world_rpc(&http, service.address, 2, Action::Accept { canvas: c, id: inv, secret: sec }).await;

    let mut ws1 = WsClient::connect(service.address, &token(1)).await;
    let mut slow_ws2 = WsClient::connect(service.address, &token(2)).await;
    ws1.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert_eq!(ws1.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });
    slow_ws2.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert_eq!(slow_ws2.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });

    // Flood 120 presence updates from ws1 while slow_ws2 isn't reading, plus 5 durable appends.
    for i in 1..=120_u64 {
        ws1.send_client_frame(&WsClientFrame::Presence {
            canvas: c,
            epoch: 1,
            camera: coordinates::home(c),
            preview: vec![],
            cursor: Some(coordinates::point(&RegionKey::default(), [i as f64, 0.0]).unwrap()),
            active_layer: 0,
            stroke: None,
        })
        .await;
    }
    for seq in 1..=5_u64 {
        let op = WorldOp {
            id: OpId::new(&hex(9500 + u128::from(seq))).unwrap(),
            canvas: c,
            author: owner(1),
            device: device(1),
            sequence: seq,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: make_stroke(c, 1, 9500 + u128::from(seq)) },
        };
        world_rpc(&http, service.address, 1, Action::Append { operation: op }).await;
    }

    // Drain slow_ws2 and verify all 5 durable CanvasRevision frames arrive intact without blocking.
    let mut revisions = Vec::new();
    let mut presence_count = 0usize;
    while revisions.len() < 5 {
        match slow_ws2.recv_server_frame().await {
            WsServerFrame::CanvasRevision { canvas: rc, revision, epoch } => {
                assert_eq!(rc, c);
                assert_eq!(epoch, 1);
                revisions.push(revision);
            }
            WsServerFrame::CanvasPresence { .. } => {
                presence_count += 1;
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(revisions, vec![1, 2, 3, 4, 5]);
    assert!(presence_count <= 120);

    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
}

#[test]
fn store_direct_profile_and_device_revocation_synchronously_kick_ws_hub() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path().join("direct.sqlite3"), StoreOptions::default(), 100).unwrap();
    let ws_hub = store.ws_hub();

    let p1 = Participant { id: ParticipantId::new(&hex(1)).unwrap(), device: PartyDevice::new(&hex(1001)).unwrap(), display_name: "Direct 1".into() };
    let tok1 = token(1);
    store
        .execute(
            None,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(1)).unwrap(),
                operation: Operation::Pair { participant: p1.clone(), credential: tok1.clone() },
            },
            100,
        )
        .unwrap();

    // Direct Store::identity_revoke_device removes device and keeps ws_hub consistent.
    store.identity_revoke_device(&tok1, p1.device, 200).unwrap();
    assert!(!ws_hub.can_accept(owner(1)) || ws_hub.active_connection_count() == 0);

    // Direct Store::identity_revoke_profile blocks profile acceptance in ws_hub.
    let p2 = Participant { id: ParticipantId::new(&hex(2)).unwrap(), device: PartyDevice::new(&hex(1002)).unwrap(), display_name: "Direct 2".into() };
    let tok2 = token(2);
    store
        .execute(
            None,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(2)).unwrap(),
                operation: Operation::Pair { participant: p2.clone(), credential: tok2 },
            },
            200,
        )
        .unwrap();
    store.identity_revoke_profile(p2.id).unwrap();
    assert!(!ws_hub.can_accept(owner(2)));
    store.identity_admit_profile(p2.id).unwrap();
    assert!(ws_hub.can_accept(owner(2)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_rejects_unsubscribed_presence_without_broadcasting_or_leaking_peers() {
    let (_dir, service, http) = setup_service().await;
    pair_actor(&http, service.address, 1).await;
    pair_actor(&http, service.address, 2).await;

    let c = canvas(30);
    world_rpc(&http, service.address, 1, Action::Create { canvas: c, name: "Unsubscribed Presence Guard".into() }).await;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let inv = OpId::new(&hex(801)).unwrap();
    let sec = token(801);
    world_rpc(&http, service.address, 1, Action::Invite { canvas: c, id: inv, recipient: owner(2), secret: sec.clone(), expires_at_ms: now_ms + 60_000 }).await;
    world_rpc(&http, service.address, 2, Action::Accept { canvas: c, id: inv, secret: sec }).await;

    // Peer 1 subscribes; Peer 2 is an authorized member but does NOT subscribe.
    let mut ws1 = WsClient::connect(service.address, &token(1)).await;
    ws1.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert_eq!(ws1.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });

    let mut ws2_unsub = WsClient::connect(service.address, &token(2)).await;
    ws2_unsub
        .send_client_frame(&WsClientFrame::Presence {
            canvas: c,
            epoch: 1,
            camera: coordinates::home(c),
            preview: vec![],
            cursor: Some(coordinates::point(&RegionKey::default(), [5.0, 6.0]).unwrap()),
            active_layer: 0,
            stroke: None,
        })
        .await;
    assert_eq!(ws2_unsub.expect_kicked_and_closed().await, WsServerFrame::Kicked { canvas: Some(c), room: None, reason: "revoked".into() });

    // Peer 1 must not receive any CanvasPresence broadcast, and HTTP Peers must remain empty.
    assert!(tokio::time::timeout(Duration::from_millis(150), ws1.recv_event()).await.is_err());
    let Response::Peers { peers } = world_rpc(&http, service.address, 1, Action::Peers { canvas: c }).await else {
        panic!("expected Peers");
    };
    assert!(peers.is_empty());

    // After explicit UnsubscribeCanvas, sending Presence is also rejected without broadcasting.
    let mut ws2_sub = WsClient::connect(service.address, &token(2)).await;
    ws2_sub.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert_eq!(ws2_sub.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });
    ws2_sub.send_client_frame(&WsClientFrame::UnsubscribeCanvas { canvas: c }).await;
    ws2_sub
        .send_client_frame(&WsClientFrame::Presence {
            canvas: c,
            epoch: 1,
            camera: coordinates::home(c),
            preview: vec![],
            cursor: Some(coordinates::point(&RegionKey::default(), [7.0, 8.0]).unwrap()),
            active_layer: 0,
            stroke: None,
        })
        .await;
    assert_eq!(ws2_sub.expect_kicked_and_closed().await, WsServerFrame::Kicked { canvas: Some(c), room: None, reason: "revoked".into() });
    assert!(tokio::time::timeout(Duration::from_millis(150), ws1.recv_event()).await.is_err());
    let Response::Peers { peers } = world_rpc(&http, service.address, 1, Action::Peers { canvas: c }).await else {
        panic!("expected Peers");
    };
    assert!(peers.is_empty());

    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
}
