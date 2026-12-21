//! S-04a (`Action::AppendBatch`) server integration tests:
//! - 50 rapid undos committed atomically in 1 single-SQLite-transaction batch
//! - Idempotent full and partial batch retries via `prior_receipt`
//! - Atomic rollback on mid-batch `layer_locked`, `lock_alpha`, `conflict`, bad sequence, and un-uploaded `AddPatch`
//! - Single WS `CanvasRevision` notification at `last_rev`, per-op `world_presence.committed` scrub, and single checkpoint trigger when crossing `CHECKPOINT_STRIDE`.
use std::net::SocketAddr;
use std::time::Duration;

use image::ImageEncoder;
use photocraft_party::protocol::{Operation, PROTOCOL_VERSION, RpcRequest};
use photocraft_party::{DeviceId as PartyDeviceId, Participant, ParticipantId, RequestId};
use photocraft_scene::shared::media::AssetHash;
use photocraft_scene::shared::{DeviceId, Edit, LayerBlendMode, OpId, PatchId, PatchKind, RasterPatch, WorldOp};
use photocraft_scene::world_protocol::{Action, MAX_APPEND_BATCH, PreviewStyle, Request, Response, VERSION, WsClientFrame, WsServerFrame};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates};
use photocraft_sync::{Store, StoreOptions, server};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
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
    CanvasId::new(&hex(50_000 + n)).unwrap()
}

fn op_id(n: u128) -> OpId {
    OpId::new(&hex(90_000 + n)).unwrap()
}

fn stroke_id(n: u128) -> StrokeId {
    StrokeId::new(&hex(200_000 + n)).unwrap()
}

fn make_stroke(c: CanvasId, author: u128, id_num: u128, layer: u8, erase: bool, preserve_alpha: bool) -> Stroke {
    Stroke {
        id: stroke_id(id_num),
        canvas: c,
        owner: owner(author),
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[1.0, 2.0], [10.0, 14.0]],
        width: 4.0,
        color: Srgba { rgba: [0.2, 0.5, 0.8, 1.0] },
        erase,
        preserve_alpha,
        layer,
        brush: None,
        samples: None,
    }
}

fn make_op(c: CanvasId, actor: u128, id_num: u128, sequence: u64, action: Edit) -> WorldOp {
    WorldOp { id: op_id(id_num), canvas: c, author: owner(actor), device: device(actor), sequence, authority_epoch: 1, action }
}

fn make_gray_png(w: u32, h: u32) -> (Vec<u8>, AssetHash) {
    let pixels = vec![255_u8; (w as usize) * (h as usize)];
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out).write_image(&pixels, w, h, image::ExtendedColorType::L8).unwrap();
    let hash = AssetHash::new(&format!("{:x}", Sha256::digest(&out))).unwrap();
    (out, hash)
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
    let secret = format!("{:064x}", 700_000 + inv_num);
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
        let mask = [0x12_u8, 0x34, 0x56, 0x78];
        out.extend_from_slice(&mask);
        for (idx, b) in payload.iter().enumerate() {
            out.push(b ^ mask[idx % 4]);
        }
        write_all(&self.stream, &out).await.unwrap();
    }

    async fn ensure_bytes(&mut self, needed: usize, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while self.buf.len() < needed {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return false;
            }
            match tokio::time::timeout(rem, read_more(&self.stream, &mut self.buf)).await {
                Ok(Ok(0)) => return false,
                Ok(Ok(_)) => {}
                _ => return false,
            }
        }
        true
    }

    async fn recv_frame(&mut self, timeout: Duration) -> Option<WsServerFrame> {
        loop {
            if !self.ensure_bytes(2, timeout).await {
                return None;
            }
            let b0 = self.buf[0];
            let b1 = self.buf[1];
            let opcode = b0 & 0x0f;
            let masked = (b1 & 0x80) != 0;
            let mut len = usize::from(b1 & 0x7f);
            let mut offset = 2;
            if len == 126 {
                if !self.ensure_bytes(offset + 2, timeout).await {
                    return None;
                }
                len = usize::from(u16::from_be_bytes([self.buf[offset], self.buf[offset + 1]]));
                offset += 2;
            } else if len == 127 {
                if !self.ensure_bytes(offset + 8, timeout).await {
                    return None;
                }
                len = u64::from_be_bytes(self.buf[offset..offset + 8].try_into().unwrap()) as usize;
                offset += 8;
            }
            if masked {
                offset += 4;
            }
            if !self.ensure_bytes(offset + len, timeout).await {
                return None;
            }
            let mut payload = self.buf[offset..offset + len].to_vec();
            if masked {
                let mask = &self.buf[offset - 4..offset];
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            self.buf.drain(..offset + len);
            if opcode == 0x1 {
                return Some(WsServerFrame::decode(&payload).unwrap());
            }
            if opcode == 0x8 {
                return None;
            }
        }
    }
}

#[tokio::test]
async fn fifty_rapid_undos_in_one_batch_plus_full_and_partial_idempotent_retries() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("service.sqlite3");
    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db, StoreOptions::default()).await.unwrap();
    let addr = svc.address;
    let client = reqwest::Client::new();

    pair_http(&client, addr, 1, "Alice").await;
    pair_http(&client, addr, 2, "Bob").await;
    let c = canvas(1);
    world_ok(&client, addr, 1, Action::Create { canvas: c, name: "Batch Undo".into() }).await;
    invite_and_accept(&client, addr, c, 1, 2, 1).await;

    // 1. Add 50 strokes in a single AppendBatch (rev 1..=50).
    let add_ops: Vec<WorldOp> =
        (1..=50_u64).map(|seq| make_op(c, 1, u128::from(seq), seq, Edit::AddStroke { stroke: make_stroke(c, 1, u128::from(seq), 0, false, false) })).collect();
    let Response::AcceptedBatch { events: added } = world_ok(&client, addr, 1, Action::AppendBatch { operations: add_ops.clone() }).await else {
        panic!("expected AcceptedBatch");
    };
    assert_eq!(added.len(), 50);
    assert_eq!(added.first().unwrap().revision, 1);
    assert_eq!(added.last().unwrap().revision, 50);

    // 2. Undo all 50 strokes in ONE AppendBatch (rev 51..=100).
    let undo_ops: Vec<WorldOp> = (1..=50_u64)
        .map(|idx| {
            let seq = 50 + idx;
            make_op(c, 1, u128::from(seq), seq, Edit::SetStrokeVisible { stroke: stroke_id(u128::from(51 - idx)), visible: false })
        })
        .collect();
    let Response::AcceptedBatch { events: undone } = world_ok(&client, addr, 1, Action::AppendBatch { operations: undo_ops.clone() }).await else {
        panic!("expected AcceptedBatch");
    };
    assert_eq!(undone.len(), 50);
    assert_eq!(undone.first().unwrap().revision, 51);
    assert_eq!(undone.last().unwrap().revision, 100);

    // 3. Peer Bob commits rev 101.
    let bob_op = make_op(c, 2, 999, 1, Edit::AddStroke { stroke: make_stroke(c, 2, 999, 0, false, false) });
    let Response::Accepted { event: bob_ev } = world_ok(&client, addr, 2, Action::Append { operation: bob_op }).await else {
        panic!("expected Accepted");
    };
    assert_eq!(bob_ev.revision, 101);

    // 4. Full idempotent retry of the 50-op undo batch returns exact original receipts (rev 51..=100) without advancing head.
    let Response::AcceptedBatch { events: retried } = world_ok(&client, addr, 1, Action::AppendBatch { operations: undo_ops.clone() }).await else {
        panic!("expected AcceptedBatch");
    };
    assert_eq!(retried, undone);
    let Response::Canvas { info } = world_ok(&client, addr, 1, Action::Info { canvas: c }).await else {
        panic!("expected Canvas");
    };
    assert_eq!(info.revision, 101);

    // 5. Partial retry: ops 96..=100 (already committed at rev 96..=100) + 5 fresh redo ops 101..=105.
    let mut partial = undo_ops[45..50].to_vec();
    for i in 0..5_u64 {
        let seq = 101 + i;
        partial.push(make_op(c, 1, u128::from(seq), seq, Edit::SetStrokeVisible { stroke: stroke_id(u128::from(1 + i)), visible: true }));
    }
    let Response::AcceptedBatch { events: partial_res } = world_ok(&client, addr, 1, Action::AppendBatch { operations: partial }).await else {
        panic!("expected AcceptedBatch");
    };
    assert_eq!(partial_res.len(), 10);
    assert_eq!(&partial_res[0..5], &undone[45..50], "already-committed prefix must return prior receipts");
    let new_revs: Vec<u64> = partial_res[5..10].iter().map(|e| e.revision).collect();
    assert_eq!(new_revs, vec![102, 103, 104, 105, 106], "new suffix must commit seamlessly after Bob's rev 101");

    // 6. Restart & verify storage integrity (`Store::open` runs full `worlds::verify`).
    svc.shutdown().await.unwrap();
    let _reopened = Store::open(&db, StoreOptions::default(), 1_000).unwrap();
}

#[tokio::test]
async fn atomic_rollback_on_mid_batch_layer_locked_conflict_bad_seq_and_missing_patch_blob() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("service.sqlite3");
    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db, StoreOptions::default()).await.unwrap();
    let addr = svc.address;
    let client = reqwest::Client::new();

    pair_http(&client, addr, 1, "Alice").await;
    let c = canvas(2);
    world_ok(&client, addr, 1, Action::Create { canvas: c, name: "Atomic Rollback".into() }).await;

    // Lock layer 1 (full lock) and alpha-lock layer 2.
    let setup_ops = vec![
        make_op(
            c,
            1,
            1,
            1,
            Edit::UpdateLayer {
                layer: 1,
                name: "Locked".into(),
                opacity: 1.0,
                locked: true,
                blend_mode: LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: 0,
            },
        ),
        make_op(
            c,
            1,
            2,
            2,
            Edit::UpdateLayer {
                layer: 2,
                name: "AlphaLocked".into(),
                opacity: 1.0,
                locked: false,
                blend_mode: LayerBlendMode::Normal,
                lock_alpha: true,
                expected_revision: 1,
            },
        ),
        make_op(c, 1, 3, 3, Edit::AddStroke { stroke: make_stroke(c, 1, 10, 0, false, false) }),
    ];
    let Response::AcceptedBatch { events } = world_ok(&client, addr, 1, Action::AppendBatch { operations: setup_ops }).await else {
        panic!("expected AcceptedBatch");
    };
    assert_eq!(events.len(), 3);
    assert_eq!(events.last().unwrap().revision, 3);

    // A. Mid-batch full layer_locked (ops 4, 5 valid on L0; op 6 targets locked L1) -> 409 layer_locked + full rollback!
    let bad_locked = vec![
        make_op(c, 1, 4, 4, Edit::AddStroke { stroke: make_stroke(c, 1, 11, 0, false, false) }),
        make_op(c, 1, 5, 5, Edit::AddStroke { stroke: make_stroke(c, 1, 12, 0, false, false) }),
        make_op(c, 1, 6, 6, Edit::AddStroke { stroke: make_stroke(c, 1, 13, 1, false, false) }),
    ];
    let (status, body) = world_raw(&client, addr, 1, Action::AppendBatch { operations: bad_locked }).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "layer_locked");

    // Verify zero partial commits: revision is still 3.
    let Response::Canvas { info } = world_ok(&client, addr, 1, Action::Info { canvas: c }).await else {
        panic!("expected Canvas");
    };
    assert_eq!(info.revision, 3);

    // B. Mid-batch lock_alpha violation (op 4 valid on L0; op 5 non-preserve_alpha on alpha-locked L2) -> 409 layer_locked + full rollback!
    let bad_alpha = vec![
        make_op(c, 1, 104, 4, Edit::AddStroke { stroke: make_stroke(c, 1, 111, 0, false, false) }),
        make_op(c, 1, 105, 5, Edit::AddStroke { stroke: make_stroke(c, 1, 112, 2, false, false) }),
    ];
    let (status, body) = world_raw(&client, addr, 1, Action::AppendBatch { operations: bad_alpha }).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "layer_locked");

    // C. Mid-batch conflict (op 4 valid; op 5 reuses existing stroke_id(10)) -> 409 conflict + full rollback!
    let bad_conflict = vec![
        make_op(c, 1, 204, 4, Edit::AddStroke { stroke: make_stroke(c, 1, 211, 0, false, false) }),
        make_op(c, 1, 205, 5, Edit::AddStroke { stroke: make_stroke(c, 1, 10, 0, false, false) }),
    ];
    let (status, body) = world_raw(&client, addr, 1, Action::AppendBatch { operations: bad_conflict }).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "conflict");

    // D. Bad sequence (starts at seq 5 instead of expected 4) -> 400 invalid + full rollback!
    let bad_seq = vec![
        make_op(c, 1, 305, 5, Edit::AddStroke { stroke: make_stroke(c, 1, 311, 0, false, false) }),
        make_op(c, 1, 306, 6, Edit::AddStroke { stroke: make_stroke(c, 1, 312, 0, false, false) }),
    ];
    let (status, body) = world_raw(&client, addr, 1, Action::AppendBatch { operations: bad_seq }).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid");

    // E. Mid-batch AddPatch whose blob has NOT been uploaded -> 400 invalid + full rollback!
    let (mask_png, mask_hash) = make_gray_png(4, 4);
    let patch = RasterPatch {
        id: PatchId::new(&hex(400)).unwrap(),
        canvas: c,
        owner: owner(1),
        layer: 2,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 8.0,
        height: 8.0,
        pixel_w: 4,
        pixel_h: 4,
        kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
        preserve_alpha: true,
    };
    let batch_with_patch = vec![
        make_op(c, 1, 404, 4, Edit::AddStroke { stroke: make_stroke(c, 1, 411, 0, false, false) }),
        make_op(c, 1, 405, 5, Edit::AddPatch { patch: Box::new(patch) }),
    ];
    let (status, body) = world_raw(&client, addr, 1, Action::AppendBatch { operations: batch_with_patch.clone() }).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid");

    // Revision is STILL 3 across all four rolled-back batches!
    let Response::Canvas { info } = world_ok(&client, addr, 1, Action::Info { canvas: c }).await else {
        panic!("expected Canvas");
    };
    assert_eq!(info.revision, 3);

    // Upload the patch blob, then the exact same batch succeeds atomically (rev 4, 5)!
    world_ok(&client, addr, 1, Action::UploadPatchChunk { canvas: c, hash: mask_hash, total_bytes: mask_png.len() as u64, offset: 0, bytes: mask_png }).await;
    let Response::AcceptedBatch { events: ok_events } = world_ok(&client, addr, 1, Action::AppendBatch { operations: batch_with_patch }).await else {
        panic!("expected AcceptedBatch");
    };
    assert_eq!(ok_events.len(), 2);
    assert_eq!(ok_events[0].revision, 4);
    assert_eq!(ok_events[1].revision, 5);

    // F. Oversized batch (> MAX_APPEND_BATCH = 64) rejected with 413 limit.
    let too_many: Vec<WorldOp> = (0..=MAX_APPEND_BATCH)
        .map(|i| {
            let seq = 6 + i as u64;
            make_op(c, 1, 600 + u128::from(seq), seq, Edit::AddStroke { stroke: make_stroke(c, 1, 600 + u128::from(seq), 0, false, false) })
        })
        .collect();
    let (status, body) = world_raw(&client, addr, 1, Action::AppendBatch { operations: too_many }).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["code"], "limit");

    svc.shutdown().await.unwrap();
    let _reopened = Store::open(&db, StoreOptions::default(), 2_000).unwrap();
}

#[tokio::test]
async fn batch_emits_single_ws_notify_scrubs_presence_and_triggers_checkpoint_at_stride() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("service.sqlite3");
    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db, StoreOptions::default()).await.unwrap();
    let addr = svc.address;
    let client = reqwest::Client::new();

    pair_http(&client, addr, 1, "Alice").await;
    pair_http(&client, addr, 2, "Bob").await;
    let c = canvas(3);
    world_ok(&client, addr, 1, Action::Create { canvas: c, name: "Batch WS & Checkpoint".into() }).await;
    invite_and_accept(&client, addr, c, 1, 2, 1).await;

    // Advance canvas to revision 509 using 8 batches of 64 + 1 batch of 61 (509 < CHECKPOINT_STRIDE = 512).
    let mut next_seq = 1_u64;
    while next_seq <= 509 {
        let count = (510 - next_seq).min(64);
        let ops: Vec<WorldOp> = (0..count)
            .map(|i| {
                let seq = next_seq + i;
                make_op(c, 1, u128::from(seq), seq, Edit::AddStroke { stroke: make_stroke(c, 1, u128::from(seq), 0, false, false) })
            })
            .collect();
        let Response::AcceptedBatch { events } = world_ok(&client, addr, 1, Action::AppendBatch { operations: ops }).await else {
            panic!("expected AcceptedBatch");
        };
        assert_eq!(events.len(), count as usize);
        next_seq += count;
    }

    // No checkpoint yet at rev 509.
    let Response::CheckpointMeta { checkpoint } = world_ok(&client, addr, 1, Action::CheckpointMeta { canvas: c }).await else {
        panic!("expected CheckpointMeta");
    };
    assert!(checkpoint.is_none());

    // Subscribe Bob via WS before the stride-crossing batch.
    let mut bob_ws = WsClient::connect(addr, &token(2)).await;
    bob_ws.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    let sub = bob_ws.recv_frame(Duration::from_secs(3)).await.unwrap();
    assert_eq!(sub, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 509 });

    // Alice publishes a live preview for stroke 512 (which will commit inside the upcoming batch).
    let preview_sid = stroke_id(512);
    let Response::PresenceReady { stream, .. } = world_ok(&client, addr, 1, Action::PresenceOpen { canvas: c, epoch: 1, nonce: op_id(888_001) }).await else {
        panic!("expected PresenceReady");
    };
    let preview_style = PreviewStyle {
        id: preview_sid,
        anchor: RegionKey::default(),
        width: 4.0,
        color: Srgba { rgba: [0.2, 0.5, 0.8, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 3,
        preserve_alpha: false,
    };
    world_ok(
        &client,
        addr,
        1,
        Action::PresenceUpdate {
            canvas: c,
            epoch: 1,
            stream,
            serial: 1,
            camera: coordinates::home(c),
            preview: vec![[1.0, 2.0]],
            cursor: None,
            stroke: Some(preview_style.clone()),
            active_layer: 3,
        },
    )
    .await;
    // Drain Bob's CanvasPresence from Alice's HTTP presence update.
    let _ = bob_ws.recv_frame(Duration::from_secs(2)).await;

    // Submit a 7-op batch spanning revisions 510..=516 (crossing CHECKPOINT_STRIDE = 512!).
    let stride_ops: Vec<WorldOp> = (510..=516_u64)
        .map(|seq| make_op(c, 1, u128::from(seq), seq, Edit::AddStroke { stroke: make_stroke(c, 1, u128::from(seq), 3, false, false) }))
        .collect();
    let Response::AcceptedBatch { events } = world_ok(&client, addr, 1, Action::AppendBatch { operations: stride_ops }).await else {
        panic!("expected AcceptedBatch");
    };
    assert_eq!(events.last().unwrap().revision, 516);

    // Bob MUST receive EXACTLY ONE CanvasRevision frame with revision == 516 (last_rev).
    let rev_frame = bob_ws.recv_frame(Duration::from_secs(3)).await.unwrap();
    assert_eq!(rev_frame, WsServerFrame::CanvasRevision { canvas: c, revision: 516, epoch: 1 });
    assert!(bob_ws.recv_frame(Duration::from_millis(200)).await.is_none(), "batch commit must emit only ONE CanvasRevision notification, not one per op");

    // Replaying stroke 512's preview in PresenceUpdate must be scrubbed (world_presence.committed ran per op),
    // while active_layer == 3 is preserved!
    let Response::PresenceSnapshot { peers, .. } = world_ok(
        &client,
        addr,
        1,
        Action::PresenceUpdate {
            canvas: c,
            epoch: 1,
            stream,
            serial: 2,
            camera: coordinates::home(c),
            preview: vec![[1.0, 2.0]],
            cursor: None,
            stroke: Some(preview_style),
            active_layer: 3,
        },
    )
    .await
    else {
        panic!("expected PresenceSnapshot");
    };
    assert_eq!(peers.len(), 1);
    assert!(peers[0].stroke.is_none(), "committed batch stroke preview must be scrubbed");
    assert_eq!(peers[0].active_layer, 3);

    // Background checkpoint worker publishes checkpoint at head rev 516!
    let start = tokio::time::Instant::now();
    let published = loop {
        let Response::CheckpointMeta { checkpoint } = world_ok(&client, addr, 1, Action::CheckpointMeta { canvas: c }).await else {
            panic!("expected CheckpointMeta");
        };
        if let Some(ckpt) = checkpoint {
            break ckpt;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for background checkpoint at rev 516");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(published.revision, 516);

    svc.shutdown().await.unwrap();
}
