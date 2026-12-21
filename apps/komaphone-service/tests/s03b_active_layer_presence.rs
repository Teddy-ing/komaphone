//! S-03b (`wire::Peer::active_layer`) service integration tests:
//! - WS and HTTP `active_layer` broadcast across peers (`CanvasPresence`, `Peers`, `PresenceSnapshot`)
//! - `active_layer` preserved across stroke commit (`Presence::committed` + WS committed-stroke scrub)
//! - Out-of-range `active_layer >= LAYER_COUNT` rejected on both HTTP and WS boundaries.
use std::net::SocketAddr;
use std::time::Duration;

use photocraft_party::protocol::{Operation, PROTOCOL_VERSION, RpcRequest};
use photocraft_party::{DeviceId as PartyDeviceId, Participant, ParticipantId, RequestId};
use photocraft_scene::shared::{DeviceId, Edit, OpId, WorldOp};
use photocraft_scene::world_protocol::{Action, PreviewStyle, Request, Response, VERSION, WsClientFrame, WsServerFrame};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates};
use photocraft_sync::{StoreOptions, server};
use reqwest::StatusCode;
use tokio::net::TcpStream;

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
    DeviceId::new(&hex(10_000 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(60_000 + n)).unwrap()
}

fn op_id(n: u128) -> OpId {
    OpId::new(&hex(70_000 + n)).unwrap()
}

async fn pair_http(client: &reqwest::Client, addr: SocketAddr, n: u128, name: &str) {
    let req = RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: RequestId::new(&hex(1_000_000 + n)).unwrap(),
        operation: Operation::Pair {
            participant: Participant {
                id: ParticipantId::new(&hex(n)).unwrap(),
                device: PartyDeviceId::new(&hex(10_000 + n)).unwrap(),
                display_name: name.into(),
            },
            credential: token(n),
        },
    };
    let resp = client.post(format!("http://{addr}/v1/rpc")).json(&req).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

async fn world_raw(client: &reqwest::Client, addr: SocketAddr, actor: u128, action: Action) -> (StatusCode, serde_json::Value) {
    let resp = client.post(format!("http://{addr}/v1/canvas")).bearer_auth(token(actor)).json(&Request { version: VERSION, action }).send().await.unwrap();
    let status = resp.status();
    let val: serde_json::Value = resp.json().await.unwrap();
    (status, val)
}

async fn world_ok(client: &reqwest::Client, addr: SocketAddr, actor: u128, action: Action) -> Response {
    let resp = client.post(format!("http://{addr}/v1/canvas")).bearer_auth(token(actor)).json(&Request { version: VERSION, action }).send().await.unwrap();
    let status = resp.status();
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(status, StatusCode::OK, "expected 200 OK, got {status}: {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

async fn invite_and_accept(client: &reqwest::Client, addr: SocketAddr, c: CanvasId, inviter: u128, invitee: u128, inv_num: u128) {
    let secret = format!("{:064x}", 800_000 + inv_num);
    let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap();
    let Response::Invited { id, .. } = world_ok(
        client,
        addr,
        inviter,
        Action::Invite { canvas: c, id: op_id(500_000 + inv_num), recipient: owner(invitee), secret: secret.clone(), expires_at_ms: now_ms + 60_000 },
    )
    .await
    else {
        panic!("expected Invited");
    };
    let Response::Canvas { .. } = world_ok(client, addr, invitee, Action::Accept { canvas: c, id, secret }).await else {
        panic!("expected Canvas");
    };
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

#[derive(Debug)]
enum WsEvent {
    Frame(WsServerFrame),
    Close(Option<(u16, String)>),
    Eof,
}

struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl WsClient {
    async fn connect(addr: SocketAddr, bearer: &str) -> Self {
        let stream = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /v1/ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nAuthorization: Bearer {bearer}\r\n\r\n"
        );
        write_all(&stream, req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = tokio::time::timeout(Duration::from_secs(5), read_more(&stream, &mut buf)).await.unwrap().unwrap();
            assert!(n > 0);
        };
        let head = String::from_utf8_lossy(&buf[..header_end]);
        assert!(head.starts_with("HTTP/1.1 101"), "unexpected handshake: {head}");
        let rest = buf.split_off(header_end);
        Self { stream, buf: rest }
    }

    async fn send_client_frame(&self, frame: &WsClientFrame) {
        let payload = serde_json::to_vec(frame).unwrap();
        let mut out = Vec::with_capacity(14 + payload.len());
        out.push(0x81);
        let len = payload.len();
        if len < 126 {
            out.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            out.push(0x80 | 126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = [0x42_u8, 0x13, 0x37, 0x99];
        out.extend_from_slice(&mask);
        for (idx, b) in payload.iter().enumerate() {
            out.push(b ^ mask[idx % 4]);
        }
        write_all(&self.stream, &out).await.unwrap();
    }

    async fn ensure_bytes(&mut self, needed: usize) -> bool {
        while self.buf.len() < needed {
            match tokio::time::timeout(Duration::from_secs(3), read_more(&self.stream, &mut self.buf)).await {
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
                0x1 => return WsEvent::Frame(WsServerFrame::decode(&payload).unwrap()),
                0x8 => {
                    if payload.len() >= 2 {
                        let code = u16::from_be_bytes([payload[0], payload[1]]);
                        let reason = String::from_utf8_lossy(&payload[2..]).into_owned();
                        return WsEvent::Close(Some((code, reason)));
                    }
                    return WsEvent::Close(None);
                }
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn active_layer_broadcasts_over_ws_and_http_survives_stroke_commit_and_rejects_out_of_range() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("service.sqlite3");
    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db, StoreOptions::default()).await.unwrap();
    let addr = svc.address;
    let client = reqwest::Client::new();

    pair_http(&client, addr, 1, "Alice").await;
    pair_http(&client, addr, 2, "Bob").await;
    let c = canvas(1);
    world_ok(&client, addr, 1, Action::Create { canvas: c, name: "Presence Active Layer".into() }).await;
    invite_and_accept(&client, addr, c, 1, 2, 1).await;

    // Connect Alice & Bob over WS and subscribe to canvas.
    let mut alice_ws = WsClient::connect(addr, &token(1)).await;
    let mut bob_ws = WsClient::connect(addr, &token(2)).await;
    alice_ws.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    bob_ws.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert!(matches!(alice_ws.recv_event().await, WsEvent::Frame(WsServerFrame::SubscribedCanvas { .. })));
    assert!(matches!(bob_ws.recv_event().await, WsEvent::Frame(WsServerFrame::SubscribedCanvas { .. })));

    // 1. Alice sends WS presence on active_layer = 5 with a live stroke preview on layer 5.
    let sid = StrokeId::new(&hex(42)).unwrap();
    let style = PreviewStyle {
        id: sid,
        anchor: RegionKey::default(),
        width: 3.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 5,
        preserve_alpha: false,
    };
    alice_ws
        .send_client_frame(&WsClientFrame::Presence {
            canvas: c,
            epoch: 1,
            camera: coordinates::home(c),
            preview: vec![[1.0, 2.0]],
            cursor: Some(Default::default()),
            stroke: Some(style.clone()),
            active_layer: 5,
        })
        .await;

    // Bob receives WS CanvasPresence with Alice's active_layer == 5.
    let WsEvent::Frame(WsServerFrame::CanvasPresence { canvas: got_c, peers }) = bob_ws.recv_event().await else {
        panic!("expected CanvasPresence");
    };
    assert_eq!(got_c, c);
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].profile, owner(1));
    assert_eq!(peers[0].active_layer, 5);
    assert_eq!(peers[0].stroke.as_ref().map(|s| s.id), Some(sid));

    // HTTP Peers also sees Alice's WS active_layer == 5.
    let Response::Peers { peers: http_peers } = world_ok(&client, addr, 2, Action::Peers { canvas: c }).await else {
        panic!("expected Peers");
    };
    assert_eq!(http_peers.len(), 1);
    assert_eq!(http_peers[0].active_layer, 5);

    // 2. Alice commits stroke `sid` durably -> replaying the same WS presence scrubs `stroke`/`preview`
    //    while preserving `active_layer == 5`!
    let commit_op = WorldOp {
        id: op_id(1),
        canvas: c,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke {
            stroke: Stroke {
                id: sid,
                canvas: c,
                owner: owner(1),
                revision: 0,
                anchor: RegionKey::default(),
                points: vec![[1.0, 2.0]],
                width: 3.0,
                color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                erase: false,
                preserve_alpha: false,
                layer: 5,
                brush: None,
                samples: None,
            },
        },
    };
    world_ok(&client, addr, 1, Action::Append { operation: commit_op }).await;
    assert!(matches!(bob_ws.recv_event().await, WsEvent::Frame(WsServerFrame::CanvasRevision { revision: 1, .. })));

    alice_ws
        .send_client_frame(&WsClientFrame::Presence {
            canvas: c,
            epoch: 1,
            camera: coordinates::home(c),
            preview: vec![[1.0, 2.0]],
            cursor: Some(Default::default()),
            stroke: Some(style),
            active_layer: 5,
        })
        .await;
    let WsEvent::Frame(WsServerFrame::CanvasPresence { peers, .. }) = bob_ws.recv_event().await else {
        panic!("expected CanvasPresence after commit");
    };
    assert_eq!(peers.len(), 1);
    assert!(peers[0].stroke.is_none(), "committed stroke must be scrubbed");
    assert!(peers[0].preview.is_empty());
    assert_eq!(peers[0].active_layer, 5, "active_layer must be preserved across stroke commit");

    // 3. Bob publishes active_layer = 3 via HTTP PresenceOpen + PresenceUpdate; both HTTP and Alice's WS receive it.
    let Response::PresenceReady { stream, .. } = world_ok(&client, addr, 2, Action::PresenceOpen { canvas: c, epoch: 1, nonce: op_id(2) }).await else {
        panic!("expected PresenceReady");
    };
    let Response::PresenceSnapshot { peers: snap_peers, .. } = world_ok(
        &client,
        addr,
        2,
        Action::PresenceUpdate {
            canvas: c,
            epoch: 1,
            stream,
            serial: 1,
            camera: coordinates::home(c),
            preview: vec![],
            cursor: None,
            stroke: None,
            active_layer: 3,
        },
    )
    .await
    else {
        panic!("expected PresenceSnapshot");
    };
    let bob_in_snap = snap_peers.iter().find(|p| p.profile == owner(2)).unwrap();
    assert_eq!(bob_in_snap.active_layer, 3);

    // Drain Alice's CanvasRevision (rev 1) then verify CanvasPresence includes Bob's active_layer == 3.
    let ws_peers = loop {
        match alice_ws.recv_event().await {
            WsEvent::Frame(WsServerFrame::CanvasPresence { peers, .. }) => break peers,
            WsEvent::Frame(WsServerFrame::CanvasRevision { .. }) => continue,
            other => panic!("unexpected frame on Alice WS: {other:?}"),
        }
    };
    assert_eq!(ws_peers.iter().find(|p| p.profile == owner(2)).unwrap().active_layer, 3);

    // 4. Out-of-range active_layer (>= 8) rejected on HTTP Presence, HTTP PresenceUpdate, and WS Presence!
    let (status, body) = world_raw(
        &client,
        addr,
        2,
        Action::PresenceUpdate {
            canvas: c,
            epoch: 1,
            stream,
            serial: 2,
            camera: coordinates::home(c),
            preview: vec![],
            cursor: None,
            stroke: None,
            active_layer: 8,
        },
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid");

    let (status, body) = world_raw(
        &client,
        addr,
        1,
        Action::Presence { canvas: c, epoch: 1, camera: coordinates::home(c), preview: vec![], cursor: None, stroke: None, active_layer: 255 },
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid");

    alice_ws
        .send_client_frame(&WsClientFrame::Presence {
            canvas: c,
            epoch: 1,
            camera: coordinates::home(c),
            preview: vec![],
            cursor: None,
            stroke: None,
            active_layer: 8,
        })
        .await;
    match alice_ws.recv_event().await {
        WsEvent::Close(Some((code, _))) => assert_eq!(code, 1008),
        WsEvent::Eof => {}
        other => panic!("expected WS close(1008) on out-of-range active_layer, got {other:?}"),
    }

    svc.shutdown().await.unwrap();
}
