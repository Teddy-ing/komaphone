//! v0.22.0 Gate 2 Adversarial Challenger Regression Probes (Service + Live WS + Real WorldWorker E2E):
//! - Probe 1: Realistic populated Schema 7 -> 8 migration, automatic `.before-schema8-*` backup,
//!   `content-receipt.py` 17-table verbatim preservation + populated Schema 8 receipt, wire v6 HTTP 426
//!   (`code: "version"`) while party v3 stays 200 OK, and rollback drill from `.before-schema8-*.sqlite3`.
//! - Probe 2: Layer lock blocking ALL write/visibility ops (`AddStroke`, `CopyStroke` including cross-layer
//!   paste, `PlaceMedia`, `AddPatch`, `SetStrokeVisible`, `SetMediaVisible`, `SetPatchVisible`) for BOTH
//!   owner and non-owner editors with HTTP 409 (`code: "layer_locked"`), unlock restoring editing, live
//!   `/v1/ws` `CanvasRevision` convergence for shared `UpdateLayer` (opacity/name/lock) & `ReorderLayers`,
//!   and stale `expected_revision` HTTP 409 (`code: "conflict"`).
//! - Probe 3D: Adversarial malformed patch uploads (garbage bytes, truncated PNG, 2049x10 oversized PNG,
//!   byte-length mismatch, SHA-256 mismatch single & multi-chunk, wrong color type RGBA8/Gray8/RGB8,
//!   asset/mask dimension mismatch, cross-canvas `FetchMedia` & `AddPatch` reference theft) with zero
//!   panics and full startup `Store::open` verify integrity.
//! - Probe 3E: Offline crash/restart recovery against a LIVE `photocraft_sync::server`: enqueue BOTH a
//!   multi-chunk `Blend` patch AND a `Fill` patch while offline -> drop/restart `WorldWorker`/`WorldOutbox`
//!   -> reconnect -> chunked `UploadPatchChunk` + `AddPatch` commit -> second connected peer `WorldWorker`
//!   fetches all 3 patch blobs via `FetchMedia` and decodes them cleanly.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use image::ImageEncoder;
use photocraft_doc::{Color, ColorMode, Document, SampleType, Size};
use photocraft_party::{
    AssetHash as PartyHash, AssetRef, CheckpointId, CheckpointRef, DeviceId as PartyDevice, GameId, ImageExtent, Mode, Participant, ParticipantId, ProjectId,
    ReplayId, ReplayRef, RequestId, RoomId, Submission, SubmissionId,
    protocol::{CHUNK_BYTES, Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse},
    room::{Action as RoomAction, Phase, RoomView},
};
use photocraft_room_client::{
    CredentialStore, Outbox,
    world_worker::{Command as WorkerCmd, Event as WorkerEvent, WorldAccess, WorldWorker},
};
use photocraft_scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{
        DeviceId, Edit, MediaId, OpId, PatchId, PatchKind, RasterPatch, SourceId, StrokeCopyTarget, Tour, TourId, TourStop, WorldOp, WorldState,
        media::{AssetHash, Credit, MediaPlacement},
    },
    world_protocol::{Action, GameMediaSource, MAX_MEDIA_CHUNK_BYTES, PrefBookmark, Request, Response, VERSION, WsClientFrame, WsServerFrame},
};
use photocraft_sync::{Store, StoreOptions, server};
use reqwest::StatusCode;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u128 {
    u128::from(SEQ.fetch_add(1, Ordering::Relaxed))
}

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn token(n: u128) -> String {
    format!("{n:064x}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn sha256_asset(bytes: &[u8]) -> AssetHash {
    AssetHash::new(&sha256_hex(bytes)).unwrap()
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(n)).unwrap()
}

fn device(n: u128) -> DeviceId {
    DeviceId::new(&hex(10_000 + n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex(20_000 + n)).unwrap()
}

fn make_rgba_png(w: u32, h: u32, seed_start: u32) -> Vec<u8> {
    let mut pixels = vec![0_u8; (w as usize) * (h as usize) * 4];
    let mut seed = seed_start;
    for b in &mut pixels {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (seed >> 24) as u8;
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out).write_image(&pixels, w, h, image::ExtendedColorType::Rgba8).unwrap();
    out
}

fn make_gray_png(w: u32, h: u32, seed_start: u32) -> Vec<u8> {
    let mut pixels = vec![0_u8; (w as usize) * (h as usize)];
    let mut seed = seed_start;
    for b in &mut pixels {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (seed >> 24) as u8;
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out).write_image(&pixels, w, h, image::ExtendedColorType::L8).unwrap();
    out
}

fn make_rgb8_png(w: u32, h: u32) -> Vec<u8> {
    let pixels = vec![120_u8; (w as usize) * (h as usize) * 3];
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out).write_image(&pixels, w, h, image::ExtendedColorType::Rgb8).unwrap();
    out
}

fn make_stroke(c: CanvasId, author: u128, id_num: u128, layer: u8) -> Stroke {
    Stroke {
        id: StrokeId::new(&hex(id_num)).unwrap(),
        canvas: c,
        owner: owner(author),
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[10.0, 20.0], [30.0, 40.0]],
        width: 5.0,
        color: Srgba { rgba: [0.2, 0.4, 0.8, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer,
        brush: None,
        samples: None,
    }
}

fn pair_store(store: &mut Store, n: u128, label: &str) {
    let participant = Participant { id: ParticipantId::new(&hex(n)).unwrap(), device: PartyDevice::new(&hex(10_000 + n)).unwrap(), display_name: label.into() };
    store
        .execute(
            None,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(1_000_000 + next_id())).unwrap(),
                operation: Operation::Pair { participant, credential: token(n) },
            },
            100,
        )
        .unwrap();
}

fn seed_oidc_device_session(db_path: &std::path::Path, profile_id: u128, oidc_sub: &str, dev_id: u128, session_secret: &str, expires_ms: i64) {
    let conn = Connection::open(db_path).unwrap();
    let prof = hex(profile_id);
    let dev = hex(10_000 + dev_id);
    let dev_verifier = sha256_hex(format!("dev-cred-{dev_id}").as_bytes());
    let sess_verifier = sha256_hex(session_secret.as_bytes());
    conn.execute("INSERT OR IGNORE INTO identity_accounts(issuer,subject,profile) VALUES('https://accounts.google.com', ?1, ?2)", params![oidc_sub, prof])
        .unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO identity_devices(device,profile,verifier,revoked,legacy_disabled) VALUES(?1,?2,?3,0,1)",
        params![dev, prof, dev_verifier],
    )
    .unwrap();
    conn.execute("INSERT INTO identity_sessions(verifier,device,expires,revoked) VALUES(?1,?2,?3,0)", params![sess_verifier, dev, expires_ms]).unwrap();
}

fn run_party_game_and_archive(store: &mut Store) -> (RoomId, GameId) {
    let call = |store: &mut Store, actor: u128, op: Operation| -> RpcResponse {
        store
            .execute(
                Some(&token(actor)),
                &RpcRequest { protocol_version: PROTOCOL_VERSION, request_id: RequestId::new(&hex(2_000_000 + next_id())).unwrap(), operation: op },
                1_000,
            )
            .unwrap()
    };
    let get_room = |resp: RpcResponse| -> RoomView {
        match resp {
            RpcResponse::Room { view, .. } | RpcResponse::Game { view } => *view,
            other => panic!("expected room/game, got {other:?}"),
        }
    };
    let room_id = get_room(call(store, 1, Operation::Create { mode: Mode::Animation { rotations: 1 }, timer_ms: None })).id;
    let invite_secret = token(500_050);
    call(store, 1, Operation::Invite { room: room_id, secret: invite_secret.clone(), expires_in_ms: 60_000, uses: 1 });
    call(store, 2, Operation::Join { room: room_id, invitation: invite_secret });

    let do_action = |store: &mut Store, actor: u128, act: RoomAction| -> RoomView {
        let rev = get_room(call(store, actor, Operation::Poll { room: room_id, after_revision: 0 })).revision;
        get_room(call(store, actor, Operation::Apply { room: room_id, expected_revision: rev, action: Box::new(act) }))
    };
    do_action(store, 1, RoomAction::Ready { ready: true });
    do_action(store, 2, RoomAction::Ready { ready: true });
    let game_id = GameId::new(&hex(2_500_001)).unwrap();
    let projects: Vec<_> = (0..4_u128).map(|i| ProjectId::new(&hex(2_600_000 + i)).unwrap()).collect();
    do_action(store, 1, RoomAction::Start { game: game_id, projects });

    for _round in 0..2 {
        for actor in [1_u128, 2_u128] {
            let view = get_room(call(store, actor, Operation::Poll { room: room_id, after_revision: 0 }));
            let assignment = view.assignment.unwrap().assignment;
            let (width, height) = (1536, 1024);
            let doc = Document::with_background(
                "Challenger Party Frame",
                Size::new(width, height),
                ColorMode::Rgb,
                SampleType::U8,
                Color::rgb(actor as f32 / 3.0, (f32::from(assignment.id.round) + 1.0) / 3.0, 0.5),
            );
            let native = photocraft_format::save_to_bytes(&doc, &Default::default()).unwrap();
            let mut rendered = photocraft_compose::flatten(&doc);
            photocraft_party::canonical_color::to_srgb(&doc, &mut rendered.px).unwrap();
            let rendered = rendered.to_rgba8();
            let png = photocraft_sync::encode_png(width, height, &rendered.pixels).unwrap();

            let mut upload = |bytes: &[u8]| -> AssetRef {
                let asset = AssetRef { hash: PartyHash::new(&sha256_hex(bytes)).unwrap(), bytes: bytes.len() as u64 };
                for (idx, part) in bytes.chunks(CHUNK_BYTES).enumerate() {
                    let offset = (idx * CHUNK_BYTES) as u64;
                    call(
                        store,
                        actor,
                        Operation::Upload {
                            room: room_id,
                            hash: asset.hash,
                            total: asset.bytes,
                            offset,
                            bytes: part.to_vec(),
                            finish: offset + part.len() as u64 == asset.bytes,
                        },
                    );
                }
                asset
            };
            let ckpt_asset = upload(&native);
            let img_asset = upload(&png);
            let checkpoint = CheckpointRef { id: CheckpointId::new(&hex(2_700_000 + next_id())).unwrap(), asset: ckpt_asset };
            let submission = Submission {
                id: SubmissionId::new(&hex(2_800_000 + next_id())).unwrap(),
                assignment: assignment.id,
                author: ParticipantId::new(&hex(actor)).unwrap(),
                project: assignment.project,
                revision: 1,
                image: img_asset,
                checkpoint,
                replay: ReplayRef {
                    id: ReplayId::new(&hex(2_900_000 + next_id())).unwrap(),
                    manifest: None,
                    baseline: checkpoint,
                    end_event: None,
                    event_count: 0,
                    duration_ms: 0,
                },
                assets: vec![ckpt_asset, img_asset],
                note: "probe1 note".into(),
                seam: None,
                extent: Some(ImageExtent { width, height }),
                guide: None,
                background: None,
                foreground: None,
            };
            do_action(store, actor, RoomAction::Submit { epoch: view.epoch, submission });
        }
    }
    let revealed = get_room(call(store, 1, Operation::Poll { room: room_id, after_revision: 0 }));
    assert_eq!(revealed.phase, Phase::Reveal);
    let archived = do_action(store, 1, RoomAction::NextGame);
    assert_eq!(archived.phase, Phase::Lobby);
    (room_id, game_id)
}

fn run_content_receipt(db_path: &std::path::Path) -> serde_json::Value {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
    let script = repo_root.join("scripts/komaphone/k65-deploy/content-receipt.py");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let out = Command::new(python).arg(&script).arg("--database").arg(db_path).output().unwrap();
    assert!(
        out.status.success(),
        "content-receipt.py failed on {}: stdout={}, stderr={}",
        db_path.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

async fn post_world(client: &reqwest::Client, addr: SocketAddr, bearer: &str, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    let resp = client.post(format!("http://{addr}/v1/canvas")).bearer_auth(bearer).json(&body).send().await.unwrap();
    let status = resp.status();
    let bytes = resp.bytes().await.unwrap();
    let json = serde_json::from_slice::<serde_json::Value>(&bytes)
        .unwrap_or_else(|e| panic!("non-json response ({status}): {e}: {}", String::from_utf8_lossy(&bytes)));
    (status, json)
}

async fn world_ok(client: &reqwest::Client, addr: SocketAddr, actor: u128, action: Action) -> Response {
    let (status, val) = post_world(client, addr, &token(actor), serde_json::to_value(Request { version: VERSION, action }).unwrap()).await;
    assert_eq!(status, StatusCode::OK, "expected 200 OK, got {status}: {val}");
    serde_json::from_value(val).unwrap()
}

async fn world_err(client: &reqwest::Client, addr: SocketAddr, actor: u128, action: Action) -> (StatusCode, serde_json::Value) {
    post_world(client, addr, &token(actor), serde_json::to_value(Request { version: VERSION, action }).unwrap()).await
}

async fn upload_patch_blob(client: &reqwest::Client, addr: SocketAddr, actor: u128, c: CanvasId, bytes: &[u8]) -> AssetHash {
    let hash = sha256_asset(bytes);
    let total = bytes.len() as u64;
    let mut offset = 0_u64;
    while offset < total {
        let start = offset as usize;
        let end = (start + MAX_MEDIA_CHUNK_BYTES).min(bytes.len());
        let Response::PatchChunk { complete, received_bytes } =
            world_ok(client, addr, actor, Action::UploadPatchChunk { canvas: c, hash, total_bytes: total, offset, bytes: bytes[start..end].to_vec() }).await
        else {
            panic!("expected PatchChunk");
        };
        offset = received_bytes;
        assert_eq!(complete, offset == total);
    }
    hash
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
            assert!(n > 0, "unexpected EOF during WS handshake");
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let status: u16 = head.lines().next().unwrap_or("").split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        assert_eq!(status, 101, "expected 101 Switching Protocols, got {head}");
        Self { stream, buf: buf.split_off(header_end) }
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

    async fn recv_server_frame(&mut self) -> WsServerFrame {
        loop {
            assert!(self.ensure_bytes(2).await, "unexpected WS EOF");
            let b0 = self.buf[0];
            let b1 = self.buf[1];
            let opcode = b0 & 0x0f;
            let masked = (b1 & 0x80) != 0;
            let mut len = usize::from(b1 & 0x7f);
            let mut offset = 2;
            if len == 126 {
                assert!(self.ensure_bytes(offset + 2).await);
                len = usize::from(u16::from_be_bytes([self.buf[offset], self.buf[offset + 1]]));
                offset += 2;
            } else if len == 127 {
                assert!(self.ensure_bytes(offset + 8).await);
                len = u64::from_be_bytes(self.buf[offset..offset + 8].try_into().unwrap()) as usize;
                offset += 8;
            }
            if masked {
                offset += 4;
            }
            assert!(self.ensure_bytes(offset + len).await);
            let mut payload = self.buf[offset..offset + len].to_vec();
            if masked {
                let mask = &self.buf[offset - 4..offset];
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            self.buf.drain(..offset + len);
            match opcode {
                0x1 => return WsServerFrame::decode(&payload).unwrap(),
                0x9 => self.send_raw_frame(0xA, &payload).await,
                other => panic!("unexpected WS opcode {other}"),
            }
        }
    }
}

#[derive(Default, Clone)]
struct MemCredentials(Arc<Mutex<BTreeMap<(String, String), String>>>);
impl CredentialStore for MemCredentials {
    fn get(&self, n: &str, k: &str) -> photocraft_room_client::Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(&(n.into(), k.into())).cloned())
    }
    fn set(&self, n: &str, k: &str, s: &str) -> photocraft_room_client::Result<()> {
        self.0.lock().unwrap().insert((n.into(), k.into()), s.into());
        Ok(())
    }
    fn remove(&self, n: &str, k: &str) -> photocraft_room_client::Result<()> {
        self.0.lock().unwrap().remove(&(n.into(), k.into()));
        Ok(())
    }
}

/// Probe 1: Realistic populated Schema 7 -> 8 migration, automatic `.before-schema8-*` backup,
/// `content-receipt.py` verification before/after/populated-Schema8/rollback, and wire v6 HTTP 426.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_1_schema7_to_8_migration_backup_receipt_wire_v6_426_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");

    let mut store = Store::open(&db_path, StoreOptions::default(), 1_000).unwrap();
    for (n, label) in [(1_u128, "Alice Owner"), (2, "Bob Editor"), (3, "Carol Invited"), (4, "Dave Removed")] {
        pair_store(&mut store, n, label);
    }

    // 1. Real completed + archived party game (populates rooms, archives, objects, receipts) + second active room.
    let (archived_room, archived_game) = run_party_game_and_archive(&mut store);
    let RpcResponse::Room { view: active_room, .. } = store
        .execute(
            Some(&token(1)),
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(3_000_001)).unwrap(),
                operation: Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None },
            },
            1_050,
        )
        .unwrap()
    else {
        panic!("expected active room");
    };

    // 2. Two canvases with multi-author strokes, placed media from archived game, tours, invites, removed grant, profile_prefs.
    let c1 = canvas(101);
    let c2 = canvas(102);
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Create { canvas: c1, name: "Canvas Alpha".into() } }, 1_100).unwrap();
    store.world_execute(&token(2), &Request { version: VERSION, action: Action::Create { canvas: c2, name: "Canvas Beta".into() } }, 1_100).unwrap();

    // Invite & accept Bob on c1; invite & remove Dave on c1; leave pending short-code invite for Carol on c1.
    let inv_bob = OpId::new(&hex(3_100_001)).unwrap();
    let sec_bob = token(3_100_001);
    store
        .world_execute(
            &token(1),
            &Request {
                version: VERSION,
                action: Action::Invite { canvas: c1, id: inv_bob, recipient: owner(2), secret: sec_bob.clone(), expires_at_ms: 900_000 },
            },
            1_110,
        )
        .unwrap();
    store.world_execute(&token(2), &Request { version: VERSION, action: Action::Accept { canvas: c1, id: inv_bob, secret: sec_bob } }, 1_111).unwrap();

    let inv_dave = OpId::new(&hex(3_100_002)).unwrap();
    let sec_dave = token(3_100_002);
    store
        .world_execute(
            &token(1),
            &Request {
                version: VERSION,
                action: Action::Invite { canvas: c1, id: inv_dave, recipient: owner(4), secret: sec_dave.clone(), expires_at_ms: 900_000 },
            },
            1_112,
        )
        .unwrap();
    store.world_execute(&token(4), &Request { version: VERSION, action: Action::Accept { canvas: c1, id: inv_dave, secret: sec_dave } }, 1_113).unwrap();
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Remove { canvas: c1, member: owner(4) } }, 1_114).unwrap();

    let inv_carol = OpId::new(&hex(3_100_003)).unwrap();
    let sec_carol = token(3_100_003);
    let wall_now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let invite_future_ms = wall_now_ms + 86_400_000;
    let Response::Invited { short_code: Some(carol_code), .. } = store
        .world_execute(
            &token(1),
            &Request {
                version: VERSION,
                action: Action::Invite { canvas: c1, id: inv_carol, recipient: owner(3), secret: sec_carol, expires_at_ms: invite_future_ms },
            },
            wall_now_ms,
        )
        .unwrap()
    else {
        panic!("expected short_code for Carol");
    };

    // Multi-author strokes on c1 (Alice + Bob) and stroke on c2 (Bob).
    let op_a1 = WorldOp {
        id: OpId::new(&hex(3_200_001)).unwrap(),
        canvas: c1,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c1, 1, 3_300_001, 0) },
    };
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Append { operation: op_a1 } }, 1_120).unwrap();

    let op_b1 = WorldOp {
        id: OpId::new(&hex(3_200_002)).unwrap(),
        canvas: c1,
        author: owner(2),
        device: device(2),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c1, 2, 3_300_002, 0) },
    };
    store.world_execute(&token(2), &Request { version: VERSION, action: Action::Append { operation: op_b1 } }, 1_121).unwrap();

    // Placed media on c1 from the archived party game.
    let media_src = GameMediaSource {
        room: SourceId::new(archived_room.as_str()).unwrap(),
        game: SourceId::new(archived_game.as_str()).unwrap(),
        chain: 0,
        frame: Some(0),
        fps: 6,
        looping: false,
    };
    let Response::MediaPrepared { media: prepared_media } =
        store.world_execute(&token(1), &Request { version: VERSION, action: Action::PrepareGameMedia { canvas: c1, source: media_src } }, 1_125).unwrap()
    else {
        panic!("expected MediaPrepared");
    };
    let media_op = WorldOp {
        id: OpId::new(&hex(3_200_003)).unwrap(),
        canvas: c1,
        author: owner(1),
        device: device(1),
        sequence: 2,
        authority_epoch: 1,
        action: Edit::PlaceMedia {
            media: Box::new(MediaPlacement {
                id: MediaId::new(&hex(3_400_001)).unwrap(),
                canvas: c1,
                owner: owner(1),
                layer: 0,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [20.0, 20.0],
                width: 300.0,
                height: 200.0,
                frames: prepared_media.frames.clone(),
                looping: prepared_media.looping,
                provenance: prepared_media.provenance.clone(),
            }),
        },
    };
    store
        .world_execute(
            &token(1),
            &Request { version: VERSION, action: Action::RemixGame { operation: media_op, room: SourceId::new(archived_room.as_str()).unwrap() } },
            1_126,
        )
        .unwrap();

    // Tour on c1.
    let tour_op = WorldOp {
        id: OpId::new(&hex(3_200_004)).unwrap(),
        canvas: c1,
        author: owner(1),
        device: device(1),
        sequence: 3,
        authority_epoch: 1,
        action: Edit::PutTour {
            tour: Tour {
                id: TourId::new(&hex(3_500_001)).unwrap(),
                canvas: c1,
                name: "Overview Tour".into(),
                revision: 0,
                stops: vec![
                    TourStop { camera: coordinates::home(c1), travel_ms: 0, pause_ms: 500, target: None },
                    TourStop { camera: coordinates::home(c1), travel_ms: 500, pause_ms: 500, target: None },
                ],
            },
            expected_revision: 0,
        },
    };
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Append { operation: tour_op } }, 1_130).unwrap();

    // Stroke on c2.
    let op_c2 = WorldOp {
        id: OpId::new(&hex(3_200_005)).unwrap(),
        canvas: c2,
        author: owner(2),
        device: device(2),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c2, 2, 3_300_003, 0) },
    };
    store.world_execute(&token(2), &Request { version: VERSION, action: Action::Append { operation: op_c2 } }, 1_135).unwrap();

    // profile_prefs on c1 for Alice.
    let bm = PrefBookmark { name: "Home Spot".into(), camera: coordinates::home(c1) };
    store
        .world_execute(
            &token(1),
            &Request {
                version: VERSION,
                action: Action::PutPrefs { canvas: c1, reviewed_revision: 3, bookmarks: Some(vec![bm]), bookmarks_updated_ms: 1_140 },
            },
            1_140,
        )
        .unwrap();
    drop(store);

    // Seed OIDC account, secondary device, and active hosted session for Alice.
    let alice_oidc_session = token(9_000_001);
    let far_future = chrono::Utc::now().timestamp_millis() + 86_400_000;
    seed_oidc_device_session(&db_path, 1, "google-sub-probe1-alice", 77, &alice_oidc_session, far_future);

    // Downgrade fixture to authentic Schema 7 (remove 5 Schema 8 tables, restore CHECK(schema_ver IN (1, 2)), set version=7).
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF;
             DROP TABLE IF EXISTS local_password_resets;
             DROP TABLE IF EXISTS local_credentials;
             DROP TABLE world_canvas_blobs;
             DROP TABLE world_patch_staging;
             DROP TABLE world_patches_idx;
             DROP TABLE world_object_layers;
             DROP TABLE world_layers_state;
             CREATE TABLE world_meta_v7(
                 canvas TEXT PRIMARY KEY REFERENCES worlds(id),
                 schema_ver INTEGER NOT NULL CHECK(schema_ver IN (1, 2)),
                 metadata_revision INTEGER NOT NULL CHECK(metadata_revision >= 0),
                 chain_hash TEXT NOT NULL,
                 limits_json BLOB NOT NULL,
                 stroke_count INTEGER NOT NULL CHECK(stroke_count >= 0),
                 point_count INTEGER NOT NULL CHECK(point_count >= 0),
                 media_count INTEGER NOT NULL CHECK(media_count >= 0),
                 media_frame_count INTEGER NOT NULL CHECK(media_frame_count >= 0),
                 tour_count INTEGER NOT NULL CHECK(tour_count >= 0),
                 updated_ms INTEGER NOT NULL DEFAULT 0 CHECK(updated_ms >= 0)
             );
             INSERT INTO world_meta_v7 SELECT canvas,schema_ver,metadata_revision,chain_hash,limits_json,stroke_count,point_count,media_count,media_frame_count,tour_count,updated_ms FROM world_meta;
             DROP TABLE world_meta;
             ALTER TABLE world_meta_v7 RENAME TO world_meta;
             CREATE TABLE world_checkpoints_v7(
                 canvas TEXT NOT NULL REFERENCES worlds(id),
                 revision INTEGER NOT NULL CHECK(revision > 0),
                 schema_ver INTEGER NOT NULL CHECK(schema_ver IN (1, 2)),
                 chain_hash TEXT NOT NULL,
                 state_hash TEXT NOT NULL,
                 compressed_sha256 TEXT NOT NULL,
                 compressed_bytes INTEGER NOT NULL CHECK(compressed_bytes > 0),
                 uncompressed_bytes INTEGER NOT NULL CHECK(uncompressed_bytes > 0),
                 body_zlib BLOB NOT NULL,
                 PRIMARY KEY(canvas, revision)
             );
             INSERT INTO world_checkpoints_v7 SELECT canvas,revision,schema_ver,chain_hash,state_hash,compressed_sha256,compressed_bytes,uncompressed_bytes,body_zlib FROM world_checkpoints;
             DROP TABLE world_checkpoints;
             ALTER TABLE world_checkpoints_v7 RENAME TO world_checkpoints;
             DROP TABLE world_schema;
             CREATE TABLE world_schema(version INTEGER NOT NULL CHECK(version=7));
             INSERT INTO world_schema VALUES(7);
             PRAGMA user_version=7;",
        )
        .unwrap();
    }

    // 3. Baseline `content-receipt.py` on Schema 7 DB BEFORE migration (and save a pre-open snapshot to verify `Room::restart`).
    let pre_s7_copy = dir.path().join("pre-open-s7.sqlite3");
    Store::copy_verified(&db_path, &pre_s7_copy).unwrap();
    let s7_receipt = run_content_receipt(&db_path);
    let s7_tables = s7_receipt["tables"].as_object().unwrap();
    assert_eq!(s7_tables.len(), 17, "Schema 7 receipt must cover all 17 content tables");
    assert_eq!(s7_receipt["canvases"].as_array().unwrap().len(), 2);
    assert_eq!(s7_receipt["games"].as_array().unwrap().len(), 1);

    // 4. Open via `Store::open` -> verify automatic `.before-schema8-<UTC>.sqlite3` backup + Schema 8 migration.
    let migrated = Store::open(&db_path, StoreOptions::default(), 5_000).unwrap();
    drop(migrated);

    let backups: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".before-schema8-"))
        .collect();
    assert_eq!(backups.len(), 1, "expected exactly one automatic .before-schema8-<UTC>.sqlite3 backup");

    // Verify backup is authentic Schema 7.
    {
        let bconn = Connection::open(&backups[0]).unwrap();
        assert_eq!(bconn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 7);
        assert_eq!(bconn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 7);
    }

    // 5. Run `content-receipt.py` on Schema 8 DB AND on the automatic Schema 7 backup:
    //    - Against the pre-open Schema 7 baseline: ALL 16 non-room tables match bit-for-bit, and `rooms` matches
    //      the exact deterministic `Room::restart` transition (`revision += 1`, members disconnected, zero art loss).
    //    - Against the `.before-schema8-*` backup taken right before `migrate_v8`: ALL 17/17 shared tables match
    //      100% bit-for-bit verbatim!
    let backup_receipt = run_content_receipt(&backups[0]);
    let s8_receipt = run_content_receipt(&db_path);
    let s8_tables = s8_receipt["tables"].as_object().unwrap();
    assert_eq!(s8_tables.len(), 24, "Schema 9 receipt must cover 22 shared tables + 2 Schema 9 local auth tables");
    for (table, expected_digest) in backup_receipt["tables"].as_object().unwrap() {
        assert_eq!(s8_tables.get(table), Some(expected_digest), "migrate_v8 altered shared table `{table}` relative to .before-schema8 backup!");
    }
    for (table, expected_digest) in s7_tables {
        if table == "rooms" {
            assert_eq!(s8_tables.get("rooms").and_then(|v| v["rows"].as_u64()), expected_digest["rows"].as_u64());
        } else {
            assert_eq!(s8_tables.get(table), Some(expected_digest), "Schema 7->8 migration altered shared table `{table}`!");
        }
    }
    // Validate exact `Room::restart` transition on every row in `rooms` against the pre-open Schema 7 DB.
    {
        let old_conn = Connection::open(&pre_s7_copy).unwrap();
        let new_conn = Connection::open(&db_path).unwrap();
        let mut old_stmt = old_conn.prepare("SELECT id,snapshot FROM rooms ORDER BY id").unwrap();
        let mut new_stmt = new_conn.prepare("SELECT id,snapshot FROM rooms ORDER BY id").unwrap();
        let old_rows: Vec<(String, Vec<u8>)> = old_stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
        let new_rows: Vec<(String, Vec<u8>)> = new_stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
        assert_eq!(old_rows.len(), new_rows.len());
        for ((oid, obody), (nid, nbody)) in old_rows.iter().zip(new_rows.iter()) {
            assert_eq!(oid, nid);
            let mut expected: serde_json::Value = serde_json::from_slice(obody).unwrap();
            let actual: serde_json::Value = serde_json::from_slice(nbody).unwrap();
            expected["revision"] = serde_json::json!(expected["revision"].as_u64().unwrap() + 1);
            expected["last_now_ms"] = actual["last_now_ms"].clone();
            for arr_key in ["members", "waiting"] {
                if let Some(arr) = expected[arr_key].as_array_mut() {
                    for m in arr {
                        m["connected"] = serde_json::json!(false);
                    }
                }
            }
            if matches!(expected["phase"].as_str(), Some("drawing" | "transfer")) {
                expected["paused"] = serde_json::json!("restart");
            }
            assert_eq!(actual, expected, "rooms row `{oid}` diverged beyond exact Room::restart transition");
        }
    }
    assert_eq!(s8_receipt["games"], s7_receipt["games"], "Schema 7->8 altered party games!");
    assert_eq!(s8_receipt["complete_objects"], s7_receipt["complete_objects"]);
    assert_eq!(s8_receipt["complete_object_bytes"], s7_receipt["complete_object_bytes"]);
    assert_eq!(s8_receipt["canvases"].as_array().unwrap().len(), s7_receipt["canvases"].as_array().unwrap().len());
    for (c7, c8) in s7_receipt["canvases"].as_array().unwrap().iter().zip(s8_receipt["canvases"].as_array().unwrap().iter()) {
        for (k, v) in c7.as_object().unwrap() {
            assert_eq!(c8.get(k), Some(v), "canvas field `{k}` differed after Schema 7->8 migration");
        }
        assert_eq!(c8["patch_count"].as_u64(), Some(0));
    }

    // 6. Rollback drill from `.before-schema8-*.sqlite3` -> valid Schema 7 whose `content-receipt.py` == backup baseline!
    let rollback_db = dir.path().join("rollback-s7.sqlite3");
    Store::copy_verified(&backups[0], &rollback_db).unwrap();
    {
        let rconn = Connection::open(&rollback_db).unwrap();
        assert_eq!(rconn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 7);
        assert_eq!(rconn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 7);
    }
    let rollback_receipt = run_content_receipt(&rollback_db);
    assert_eq!(rollback_receipt, backup_receipt, "rollback DB content-receipt.py must match .before-schema8 Schema 7 baseline 100%");

    // 7. Spawn LIVE server on migrated Schema 8 DB:
    //    - Wire v6 `/v1/canvas` -> HTTP 426 Upgrade Required (`code: "version"`)
    //    - Party `/v1/rpc` v3 -> HTTP 200 OK
    //    - OIDC session, pending Carol short-code invite, AND new Schema 8 creative writes (layer 3 stroke + Blend/Fill patches)
    //      ALL succeed, and `content-receipt.py` STILL passes on the newly populated Schema 8 DB!
    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::new();

    let (st_v6, body_v6) = post_world(&http, svc.address, &alice_oidc_session, serde_json::json!({ "version": 6, "action": { "kind": "identity" } })).await;
    assert_eq!(st_v6, StatusCode::UPGRADE_REQUIRED, "wire v6 must return HTTP 426, got {body_v6}");
    assert_eq!(body_v6["code"], "version");

    let party_resp = http
        .post(format!("http://{}/v1/rpc", svc.address))
        .bearer_auth(token(1))
        .json(&RpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: RequestId::new(&hex(3_900_001)).unwrap(),
            operation: Operation::Poll { room: active_room.id, after_revision: 0 },
        })
        .send()
        .await
        .unwrap();
    assert_eq!(party_resp.status(), StatusCode::OK, "party /v1/rpc v3 must remain 200 OK");

    // Carol accepts her pre-migration Schema 7 short-code invite cleanly!
    let Response::Canvas { info: carol_info } = world_ok(&http, svc.address, 3, Action::AcceptCode { code_or_token: carol_code }).await else {
        panic!("expected Canvas");
    };
    assert_eq!(carol_info.canvas, c1);
    assert_eq!(carol_info.revision, 4);

    // Populate real Schema 8 rows (`world_object_layers` kind=0, `world_canvas_blobs` color_type=0 & 1, `world_patches_idx`, `world_layers_state`)!
    let s_l3 = WorldOp {
        id: OpId::new(&hex(3_910_001)).unwrap(),
        canvas: c1,
        author: owner(1),
        device: device(1),
        sequence: 4,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c1, 1, 3_920_001, 3) },
    };
    world_ok(&http, svc.address, 1, Action::Append { operation: s_l3 }).await;

    let rgba_png = make_rgba_png(32, 32, 41);
    let mask_png = make_gray_png(32, 32, 42);
    let rgba_hash = upload_patch_blob(&http, svc.address, 1, c1, &rgba_png).await;
    let mask_hash = upload_patch_blob(&http, svc.address, 1, c1, &mask_png).await;
    let patch_op = WorldOp {
        id: OpId::new(&hex(3_910_002)).unwrap(),
        canvas: c1,
        author: owner(1),
        device: device(1),
        sequence: 5,
        authority_epoch: 1,
        action: Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: PatchId::new(&hex(3_930_001)).unwrap(),
                canvas: c1,
                owner: owner(1),
                layer: 2,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [0.0, 0.0],
                width: 32.0,
                height: 32.0,
                pixel_w: 32,
                pixel_h: 32,
                kind: PatchKind::Blend { asset: rgba_hash, byte_len: rgba_png.len() as u64, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
            }),
        },
    };
    world_ok(&http, svc.address, 1, Action::Append { operation: patch_op }).await;
    svc.shutdown().await.unwrap();

    // Critical check: `content-receipt.py` MUST PASS on a REAL populated Schema 8 DB (with strokes on layers 1..7 + RGBA8/Gray8 patch blobs)!
    let populated_s8_receipt = run_content_receipt(&db_path);
    let c1_entry = populated_s8_receipt["canvases"].as_array().unwrap().iter().find(|e| e["canvas"].as_str() == Some(c1.as_str())).unwrap();
    assert_eq!(c1_entry["patch_count"].as_u64(), Some(1));
    assert_eq!(c1_entry["stroke_count"].as_u64(), Some(3));
}

/// Probe 2 (Server + Live WS): Layer locks block ALL 7 write/visibility ops for BOTH owner and non-owner
/// editors (`409 layer_locked`), cross-layer `CopyStroke` paste works onto unlocked layers & blocks onto
/// locked layers, unlocking restores editing, and shared Opacity/Reorder sync live over `/v1/ws` while
/// rejecting stale `expected_revision` with HTTP 409 (`code: "conflict"`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_2_server_layer_locks_cross_layer_copy_and_ws_convergence() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");

    let (archived_room, archived_game) = {
        let mut store = Store::open(&db_path, StoreOptions::default(), 1_000).unwrap();
        pair_store(&mut store, 1, "Alice Owner");
        pair_store(&mut store, 2, "Bob Editor");
        run_party_game_and_archive(&mut store)
    };

    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::new();

    let c = canvas(201);
    world_ok(&http, svc.address, 1, Action::Create { canvas: c, name: "Layer Lock & WS".into() }).await;
    let inv_id = OpId::new(&hex(4_000_001)).unwrap();
    let inv_sec = token(4_000_001);
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    world_ok(&http, svc.address, 1, Action::Invite { canvas: c, id: inv_id, recipient: owner(2), secret: inv_sec.clone(), expires_at_ms: now_ms + 60_000 })
        .await;
    world_ok(&http, svc.address, 2, Action::Accept { canvas: c, id: inv_id, secret: inv_sec }).await;

    // Connect BOTH Alice and Bob to `/v1/ws` and subscribe to canvas `c`.
    let mut ws_alice = WsClient::connect(svc.address, &token(1)).await;
    let mut ws_bob = WsClient::connect(svc.address, &token(2)).await;
    ws_alice.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    ws_bob.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert!(matches!(ws_alice.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: sc, revision: 0, .. } if sc == c));
    assert!(matches!(ws_bob.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: sc, revision: 0, .. } if sc == c));

    let seq_a = std::cell::Cell::new(0_u64);
    let seq_b = std::cell::Cell::new(0_u64);
    let next_seq = |actor: u128| -> u64 {
        if actor == 1 {
            let v = seq_a.get() + 1;
            seq_a.set(v);
            v
        } else {
            let v = seq_b.get() + 1;
            seq_b.set(v);
            v
        }
    };

    // Prepare game media + patch blobs on canvas `c`.
    let media_src = GameMediaSource {
        room: SourceId::new(archived_room.as_str()).unwrap(),
        game: SourceId::new(archived_game.as_str()).unwrap(),
        chain: 0,
        frame: Some(0),
        fps: 6,
        looping: false,
    };
    let Response::MediaPrepared { media: prep_a } = world_ok(&http, svc.address, 1, Action::PrepareGameMedia { canvas: c, source: media_src.clone() }).await
    else {
        panic!("expected MediaPrepared");
    };
    let Response::MediaPrepared { media: prep_b } = world_ok(&http, svc.address, 2, Action::PrepareGameMedia { canvas: c, source: media_src }).await else {
        panic!("expected MediaPrepared");
    };

    let fill_mask = make_gray_png(16, 16, 55);
    let fill_hash = upload_patch_blob(&http, svc.address, 1, c, &fill_mask).await;
    let fill_hash_b = upload_patch_blob(&http, svc.address, 2, c, &fill_mask).await;
    assert_eq!(fill_hash, fill_hash_b);

    // Seed Layer 2 with a stroke, media, and patch from BOTH Alice (owner) and Bob (non-owner) BEFORE locking Layer 2.
    let s_a_l2 = StrokeId::new(&hex(4_100_001)).unwrap();
    let s_b_l2 = StrokeId::new(&hex(4_100_002)).unwrap();
    let m_a_l2 = MediaId::new(&hex(4_200_001)).unwrap();
    let m_b_l2 = MediaId::new(&hex(4_200_002)).unwrap();
    let p_a_l2 = PatchId::new(&hex(4_300_001)).unwrap();
    let p_b_l2 = PatchId::new(&hex(4_300_002)).unwrap();

    for (actor, sid_v, mid_v, pid_v, prep) in [(1_u128, s_a_l2, m_a_l2, p_a_l2, &prep_a), (2_u128, s_b_l2, m_b_l2, p_b_l2, &prep_b)] {
        let mut st = make_stroke(c, actor, 4_100_000 + actor, 2);
        st.id = sid_v;
        let op_s = WorldOp {
            id: OpId::new(&hex(4_400_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: next_seq(actor),
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: st },
        };
        world_ok(&http, svc.address, actor, Action::Append { operation: op_s }).await;

        let op_m = WorldOp {
            id: OpId::new(&hex(4_400_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: next_seq(actor),
            authority_epoch: 1,
            action: Edit::PlaceMedia {
                media: Box::new(MediaPlacement {
                    id: mid_v,
                    canvas: c,
                    owner: owner(actor),
                    layer: 2,
                    preserve_alpha: false,
                    anchor: RegionKey::default(),
                    offset: [10.0, 10.0],
                    width: 64.0,
                    height: 64.0,
                    frames: prep.frames.clone(),
                    looping: prep.looping,
                    provenance: prep.provenance.clone(),
                }),
            },
        };
        world_ok(&http, svc.address, actor, Action::RemixGame { operation: op_m, room: SourceId::new(archived_room.as_str()).unwrap() }).await;

        let op_p = WorldOp {
            id: OpId::new(&hex(4_400_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: next_seq(actor),
            authority_epoch: 1,
            action: Edit::AddPatch {
                patch: Box::new(RasterPatch {
                    id: pid_v,
                    canvas: c,
                    owner: owner(actor),
                    layer: 2,
                    preserve_alpha: false,
                    anchor: RegionKey::default(),
                    offset: [0.0, 0.0],
                    width: 16.0,
                    height: 16.0,
                    pixel_w: 16,
                    pixel_h: 16,
                    kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.2, 0.2, 1.0] }, mask_asset: fill_hash, mask_byte_len: fill_mask.len() as u64 },
                }),
            },
        };
        world_ok(&http, svc.address, actor, Action::Append { operation: op_p }).await;
    }

    // Drain initial 6 WS CanvasRevision frames (rev 1..=6).
    for rev in 1..=6_u64 {
        assert_eq!(ws_alice.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: rev, epoch: 1 });
        assert_eq!(ws_bob.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: rev, epoch: 1 });
    }

    // Build current canonical world state locally to construct valid CopyStroke operations.
    let Response::Events { events: evs, .. } = world_ok(&http, svc.address, 1, Action::Events { canvas: c, after: 0, through: None, limit: 64 }).await else {
        panic!("expected Events");
    };
    let mut snap = WorldState::new(c, owner(1), "Layer Lock & WS".into()).unwrap();
    for ev in &evs {
        snap.apply(ev).unwrap();
    }
    assert_eq!(snap.revision, 6);

    // Bob (non-owner editor) locks Layer 2 via UpdateLayer -> live WS push to BOTH Alice and Bob!
    let lock_op = WorldOp {
        id: OpId::new(&hex(4_500_001)).unwrap(),
        canvas: c,
        author: owner(2),
        device: device(2),
        sequence: next_seq(2),
        authority_epoch: 1,
        action: Edit::UpdateLayer {
            layer: 2,
            name: "Inks".into(),
            opacity: 0.75,
            locked: true,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: 0,
        },
    };
    world_ok(&http, svc.address, 2, Action::Append { operation: lock_op }).await;
    assert_eq!(ws_alice.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 7, epoch: 1 });
    assert_eq!(ws_bob.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 7, epoch: 1 });

    // Stale expected_revision (0 instead of 7) on UpdateLayer and ReorderLayers MUST return HTTP 409 `conflict`!
    let stale_update = WorldOp {
        id: OpId::new(&hex(4_500_002)).unwrap(),
        canvas: c,
        author: owner(1),
        device: device(1),
        sequence: seq_a.get() + 1,
        authority_epoch: 1,
        action: Edit::UpdateLayer {
            layer: 2,
            name: "Stale".into(),
            opacity: 0.5,
            locked: true,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: 0,
        },
    };
    let (st_cu, body_cu) = world_err(&http, svc.address, 1, Action::Append { operation: stale_update }).await;
    assert_eq!(st_cu, StatusCode::CONFLICT, "stale UpdateLayer must return 409 conflict: {body_cu}");
    assert_eq!(body_cu["code"], "conflict");

    let stale_reorder = WorldOp {
        id: OpId::new(&hex(4_500_003)).unwrap(),
        canvas: c,
        author: owner(1),
        device: device(1),
        sequence: seq_a.get() + 1,
        authority_epoch: 1,
        action: Edit::ReorderLayers { order: [7, 6, 5, 4, 3, 2, 1, 0], expected_revision: 0 },
    };
    let (st_cr, body_cr) = world_err(&http, svc.address, 1, Action::Append { operation: stale_reorder }).await;
    assert_eq!(st_cr, StatusCode::CONFLICT, "stale ReorderLayers must return 409 conflict: {body_cr}");
    assert_eq!(body_cr["code"], "conflict");

    // Fresh ReorderLayers with expected_revision = 7 succeeds and pushes live WS CanvasRevision 8!
    let fresh_reorder = WorldOp {
        id: OpId::new(&hex(4_500_004)).unwrap(),
        canvas: c,
        author: owner(1),
        device: device(1),
        sequence: next_seq(1),
        authority_epoch: 1,
        action: Edit::ReorderLayers { order: [0, 2, 1, 3, 4, 5, 6, 7], expected_revision: 7 },
    };
    world_ok(&http, svc.address, 1, Action::Append { operation: fresh_reorder }).await;
    assert_eq!(ws_alice.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 8, epoch: 1 });
    assert_eq!(ws_bob.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 8, epoch: 1 });

    // Layer 2 is now LOCKED: verify ALL 7 ops fail with HTTP 409 (`code: "layer_locked"`) for BOTH owner (Alice) AND non-owner (Bob)!
    for (actor, sid_v, mid_v, pid_v, prep, cur_seq) in
        [(1_u128, s_a_l2, m_a_l2, p_a_l2, &prep_a, seq_a.get()), (2_u128, s_b_l2, m_b_l2, p_b_l2, &prep_b, seq_b.get())]
    {
        // 1. AddStroke on locked layer 2
        let op = WorldOp {
            id: OpId::new(&hex(4_600_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: cur_seq + 1,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: make_stroke(c, actor, 4_700_000 + next_id(), 2) },
        };
        let (st, body) = world_err(&http, svc.address, actor, Action::Append { operation: op }).await;
        assert_eq!((st, body["code"].as_str()), (StatusCode::CONFLICT, Some("layer_locked")), "AddStroke actor={actor}: {body}");

        // 2. CopyStroke onto locked layer 2
        let credit = Credit { profile: owner(1), label: "Alice Owner".into() };
        let copy_edit = snap
            .copy_stroke(
                s_a_l2,
                credit,
                StrokeCopyTarget {
                    canvas: c,
                    id: StrokeId::new(&hex(4_700_000 + next_id())).unwrap(),
                    owner: owner(actor),
                    anchor: RegionKey::default(),
                    offset: [5.0, 5.0],
                    scale: 1.0,
                },
            )
            .unwrap();
        let op_copy = WorldOp {
            id: OpId::new(&hex(4_600_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: cur_seq + 1,
            authority_epoch: 1,
            action: copy_edit,
        };
        let (st, body) = world_err(&http, svc.address, actor, Action::RemixStroke { operation: op_copy }).await;
        assert_eq!((st, body["code"].as_str()), (StatusCode::CONFLICT, Some("layer_locked")), "CopyStroke actor={actor}: {body}");

        // 3. PlaceMedia on locked layer 2
        let op_media = WorldOp {
            id: OpId::new(&hex(4_600_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: cur_seq + 1,
            authority_epoch: 1,
            action: Edit::PlaceMedia {
                media: Box::new(MediaPlacement {
                    id: MediaId::new(&hex(4_700_000 + next_id())).unwrap(),
                    canvas: c,
                    owner: owner(actor),
                    layer: 2,
                    preserve_alpha: false,
                    anchor: RegionKey::default(),
                    offset: [15.0, 15.0],
                    width: 64.0,
                    height: 64.0,
                    frames: prep.frames.clone(),
                    looping: prep.looping,
                    provenance: prep.provenance.clone(),
                }),
            },
        };
        let (st, body) =
            world_err(&http, svc.address, actor, Action::RemixGame { operation: op_media, room: SourceId::new(archived_room.as_str()).unwrap() }).await;
        assert_eq!((st, body["code"].as_str()), (StatusCode::CONFLICT, Some("layer_locked")), "PlaceMedia actor={actor}: {body}");

        // 4. AddPatch on locked layer 2
        let op_patch = WorldOp {
            id: OpId::new(&hex(4_600_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: cur_seq + 1,
            authority_epoch: 1,
            action: Edit::AddPatch {
                patch: Box::new(RasterPatch {
                    id: PatchId::new(&hex(4_700_000 + next_id())).unwrap(),
                    canvas: c,
                    owner: owner(actor),
                    layer: 2,
                    preserve_alpha: false,
                    anchor: RegionKey::default(),
                    offset: [0.0, 0.0],
                    width: 16.0,
                    height: 16.0,
                    pixel_w: 16,
                    pixel_h: 16,
                    kind: PatchKind::Fill { color: Srgba { rgba: [0.2, 1.0, 0.2, 1.0] }, mask_asset: fill_hash, mask_byte_len: fill_mask.len() as u64 },
                }),
            },
        };
        let (st, body) = world_err(&http, svc.address, actor, Action::Append { operation: op_patch }).await;
        assert_eq!((st, body["code"].as_str()), (StatusCode::CONFLICT, Some("layer_locked")), "AddPatch actor={actor}: {body}");

        // 5. SetStrokeVisible on locked layer 2
        let op_sv = WorldOp {
            id: OpId::new(&hex(4_600_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: cur_seq + 1,
            authority_epoch: 1,
            action: Edit::SetStrokeVisible { stroke: sid_v, visible: false },
        };
        let (st, body) = world_err(&http, svc.address, actor, Action::Append { operation: op_sv }).await;
        assert_eq!((st, body["code"].as_str()), (StatusCode::CONFLICT, Some("layer_locked")), "SetStrokeVisible actor={actor}: {body}");

        // 6. SetMediaVisible on locked layer 2
        let op_mv = WorldOp {
            id: OpId::new(&hex(4_600_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: cur_seq + 1,
            authority_epoch: 1,
            action: Edit::SetMediaVisible { media: mid_v, visible: false },
        };
        let (st, body) = world_err(&http, svc.address, actor, Action::Append { operation: op_mv }).await;
        assert_eq!((st, body["code"].as_str()), (StatusCode::CONFLICT, Some("layer_locked")), "SetMediaVisible actor={actor}: {body}");

        // 7. SetPatchVisible on locked layer 2
        let op_pv = WorldOp {
            id: OpId::new(&hex(4_600_000 + next_id())).unwrap(),
            canvas: c,
            author: owner(actor),
            device: device(actor),
            sequence: cur_seq + 1,
            authority_epoch: 1,
            action: Edit::SetPatchVisible { patch: pid_v, visible: false },
        };
        let (st, body) = world_err(&http, svc.address, actor, Action::Append { operation: op_pv }).await;
        assert_eq!((st, body["code"].as_str()), (StatusCode::CONFLICT, Some("layer_locked")), "SetPatchVisible actor={actor}: {body}");
    }

    // Cross-layer CopyStroke paste: copying from LOCKED layer 2 onto UNLOCKED layer 4 MUST SUCCEED!
    let mut cross_copy = snap
        .copy_stroke(
            s_a_l2,
            Credit { profile: owner(1), label: "Alice Owner".into() },
            StrokeCopyTarget {
                canvas: c,
                id: StrokeId::new(&hex(4_750_001)).unwrap(),
                owner: owner(2),
                anchor: RegionKey::default(),
                offset: [12.0, 12.0],
                scale: 1.0,
            },
        )
        .unwrap();
    if let Edit::CopyStroke { stroke, .. } = &mut cross_copy {
        stroke.layer = 4;
    }
    let op_cross = WorldOp {
        id: OpId::new(&hex(4_750_002)).unwrap(),
        canvas: c,
        author: owner(2),
        device: device(2),
        sequence: next_seq(2),
        authority_epoch: 1,
        action: cross_copy,
    };
    world_ok(&http, svc.address, 2, Action::RemixStroke { operation: op_cross }).await;
    assert_eq!(ws_alice.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 9, epoch: 1 });
    assert_eq!(ws_bob.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 9, epoch: 1 });

    // Unlock Layer 2 -> editing on Layer 2 is immediately restored for BOTH owner and non-owner!
    let unlock_op = WorldOp {
        id: OpId::new(&hex(4_800_001)).unwrap(),
        canvas: c,
        author: owner(1),
        device: device(1),
        sequence: next_seq(1),
        authority_epoch: 1,
        action: Edit::UpdateLayer {
            layer: 2,
            name: "Inks".into(),
            opacity: 0.75,
            locked: false,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: 8,
        },
    };
    world_ok(&http, svc.address, 1, Action::Append { operation: unlock_op }).await;
    assert_eq!(ws_alice.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 10, epoch: 1 });
    assert_eq!(ws_bob.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 10, epoch: 1 });

    let restored_stroke = WorldOp {
        id: OpId::new(&hex(4_800_002)).unwrap(),
        canvas: c,
        author: owner(2),
        device: device(2),
        sequence: next_seq(2),
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c, 2, 4_800_003, 2) },
    };
    world_ok(&http, svc.address, 2, Action::Append { operation: restored_stroke }).await;
    assert_eq!(ws_alice.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 11, epoch: 1 });
    assert_eq!(ws_bob.recv_server_frame().await, WsServerFrame::CanvasRevision { canvas: c, revision: 11, epoch: 1 });

    // Verify deterministic convergence across both peers via Events replay.
    let mut w_a = WorldState::new(c, owner(1), "Layer Lock & WS".into()).unwrap();
    let mut w_b = WorldState::new(c, owner(1), "Layer Lock & WS".into()).unwrap();
    let Response::Events { events: ev_a, .. } = world_ok(&http, svc.address, 1, Action::Events { canvas: c, after: 0, through: None, limit: 64 }).await else {
        panic!("expected Events");
    };
    let Response::Events { events: ev_b, .. } = world_ok(&http, svc.address, 2, Action::Events { canvas: c, after: 0, through: None, limit: 64 }).await else {
        panic!("expected Events");
    };
    for ev in &ev_a {
        w_a.apply(ev).unwrap();
    }
    for ev in &ev_b {
        w_b.apply(ev).unwrap();
    }
    assert_eq!(w_a.canonical_hash().unwrap(), w_b.canonical_hash().unwrap());
    assert_eq!(w_a.layer_order, [0, 2, 1, 3, 4, 5, 6, 7]);
    assert!((w_a.layers[2].opacity - 0.75).abs() < 1e-6);
    assert!(!w_a.layers[2].locked);
    assert_eq!(w_a.strokes[&StrokeId::new(&hex(4_750_001)).unwrap()].stroke.layer, 4);

    svc.shutdown().await.unwrap();
    // Reopen verifies 100% SQLite integrity including world_object_layers for the cross-layer copied stroke!
    let _reopened = Store::open(&db_path, StoreOptions::default(), 9_000).unwrap();
}

/// Probe 3D: Adversarial malformed uploads, oversized PNGs, byte-length/SHA-256 mismatches, wrong color
/// types, asset/mask dimension mismatch, and cross-canvas blob fetch & reference theft.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_3_adversarial_patch_uploads_and_cross_canvas_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    {
        let mut store = Store::open(&db_path, StoreOptions::default(), 1_000).unwrap();
        pair_store(&mut store, 1, "Alice");
        pair_store(&mut store, 2, "Bob");
    }

    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::new();

    let ca = canvas(301);
    let cb = canvas(302);
    world_ok(&http, svc.address, 1, Action::Create { canvas: ca, name: "Canvas A".into() }).await;
    world_ok(&http, svc.address, 2, Action::Create { canvas: cb, name: "Canvas B".into() }).await;
    // Also give Alice a second canvas (cc) where Alice IS owner so we test same-owner cross-canvas blob reference theft too!
    let cc = canvas(303);
    world_ok(&http, svc.address, 1, Action::Create { canvas: cc, name: "Canvas C".into() }).await;

    // 1. Malformed PNG bytes (garbage + truncated PNG header) -> rejected cleanly!
    for bad_png in [b"not a png at all 1234567890".to_vec(), b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec()] {
        let h = sha256_asset(&bad_png);
        let (st, body) =
            world_err(&http, svc.address, 1, Action::UploadPatchChunk { canvas: ca, hash: h, total_bytes: bad_png.len() as u64, offset: 0, bytes: bad_png })
                .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "malformed PNG must be rejected: {body}");
        assert_eq!(body["code"], "invalid");
    }

    // 2. Oversized 2049x10 PNG -> rejected cleanly!
    let oversized_png = make_gray_png(2049, 10, 7);
    let oversized_hash = sha256_asset(&oversized_png);
    let (st_over, body_over) = world_err(
        &http,
        svc.address,
        1,
        Action::UploadPatchChunk { canvas: ca, hash: oversized_hash, total_bytes: oversized_png.len() as u64, offset: 0, bytes: oversized_png },
    )
    .await;
    assert_eq!(st_over, StatusCode::BAD_REQUEST, "2049x10 oversized PNG must be rejected: {body_over}");
    assert_eq!(body_over["code"], "invalid");

    // 3. Unsupported RGB8 (3-channel) PNG -> rejected cleanly!
    let rgb8_png = make_rgb8_png(16, 16);
    let rgb8_hash = sha256_asset(&rgb8_png);
    let (st_rgb, body_rgb) = world_err(
        &http,
        svc.address,
        1,
        Action::UploadPatchChunk { canvas: ca, hash: rgb8_hash, total_bytes: rgb8_png.len() as u64, offset: 0, bytes: rgb8_png },
    )
    .await;
    assert_eq!(st_rgb, StatusCode::BAD_REQUEST, "RGB8 PNG must be rejected: {body_rgb}");
    assert_eq!(body_rgb["code"], "invalid");

    // 4. SHA-256 mismatch (single-chunk AND multi-chunk)!
    let valid_rgba = make_rgba_png(32, 32, 11);
    let wrong_hash = AssetHash::new(&"f".repeat(64)).unwrap();
    let (st_sha1, body_sha1) = world_err(
        &http,
        svc.address,
        1,
        Action::UploadPatchChunk { canvas: ca, hash: wrong_hash, total_bytes: valid_rgba.len() as u64, offset: 0, bytes: valid_rgba.clone() },
    )
    .await;
    assert_eq!(st_sha1, StatusCode::BAD_REQUEST, "single-chunk SHA-256 mismatch must fail: {body_sha1}");

    let big_rgba = make_rgba_png(128, 128, 99);
    assert!(big_rgba.len() > MAX_MEDIA_CHUNK_BYTES);
    let bad_multi_hash = AssetHash::new(&"e".repeat(64)).unwrap();
    let total_big = big_rgba.len() as u64;
    let mut off = 0_u64;
    let mut last_status = StatusCode::OK;
    while off < total_big {
        let start = off as usize;
        let end = (start + MAX_MEDIA_CHUNK_BYTES).min(big_rgba.len());
        let is_final = end == big_rgba.len();
        let (st, body) = world_err(
            &http,
            svc.address,
            1,
            Action::UploadPatchChunk { canvas: ca, hash: bad_multi_hash, total_bytes: total_big, offset: off, bytes: big_rgba[start..end].to_vec() },
        )
        .await;
        last_status = st;
        if is_final {
            assert_eq!(st, StatusCode::BAD_REQUEST, "multi-chunk final SHA-256 mismatch must fail: {body}");
            assert_eq!(body["code"], "invalid");
        } else {
            assert_eq!(st, StatusCode::OK);
        }
        off = end as u64;
    }
    assert_eq!(last_status, StatusCode::BAD_REQUEST);

    // 5. Byte-length mismatch during chunk upload (offset + len > total_bytes) AND in AddPatch descriptor!
    let (st_bounds, _) = world_err(
        &http,
        svc.address,
        1,
        Action::UploadPatchChunk {
            canvas: ca,
            hash: sha256_asset(&valid_rgba),
            total_bytes: (valid_rgba.len() - 1) as u64,
            offset: 0,
            bytes: valid_rgba.clone(),
        },
    )
    .await;
    assert_eq!(st_bounds, StatusCode::PAYLOAD_TOO_LARGE);

    // Upload valid 32x32 RGBA8, valid 32x32 Gray8, and valid 16x16 Gray8 to Canvas A.
    let rgba32_png = make_rgba_png(32, 32, 101);
    let gray32_png = make_gray_png(32, 32, 102);
    let gray16_png = make_gray_png(16, 16, 103);
    let rgba32_h = upload_patch_blob(&http, svc.address, 1, ca, &rgba32_png).await;
    let gray32_h = upload_patch_blob(&http, svc.address, 1, ca, &gray32_png).await;
    let gray16_h = upload_patch_blob(&http, svc.address, 1, ca, &gray16_png).await;

    // 5b. Declared byte_len mismatch in AddPatch -> rejected!
    let bad_len_op = WorldOp {
        id: OpId::new(&hex(5_100_001)).unwrap(),
        canvas: ca,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: PatchId::new(&hex(5_200_001)).unwrap(),
                canvas: ca,
                owner: owner(1),
                layer: 0,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [0.0, 0.0],
                width: 32.0,
                height: 32.0,
                pixel_w: 32,
                pixel_h: 32,
                kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: gray32_h, mask_byte_len: gray32_png.len() as u64 + 1 },
            }),
        },
    };
    let (st_bl, body_bl) = world_err(&http, svc.address, 1, Action::Append { operation: bad_len_op }).await;
    assert_eq!(st_bl, StatusCode::BAD_REQUEST, "byte_len mismatch must fail: {body_bl}");

    // 6. Wrong color type:
    //    - RGBA8 supplied for Fill.mask_asset -> rejected!
    //    - RGBA8 supplied for Blend.mask_asset (and Gray8 for Blend.asset) -> rejected!
    let wrong_fill_role = WorldOp {
        id: OpId::new(&hex(5_100_002)).unwrap(),
        canvas: ca,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: PatchId::new(&hex(5_200_002)).unwrap(),
                canvas: ca,
                owner: owner(1),
                layer: 0,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [0.0, 0.0],
                width: 32.0,
                height: 32.0,
                pixel_w: 32,
                pixel_h: 32,
                kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: rgba32_h, mask_byte_len: rgba32_png.len() as u64 },
            }),
        },
    };
    let (st_wfr, body_wfr) = world_err(&http, svc.address, 1, Action::Append { operation: wrong_fill_role }).await;
    assert_eq!(st_wfr, StatusCode::BAD_REQUEST, "RGBA8 as Fill.mask_asset must fail: {body_wfr}");

    let swapped_blend_roles = WorldOp {
        id: OpId::new(&hex(5_100_003)).unwrap(),
        canvas: ca,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: PatchId::new(&hex(5_200_003)).unwrap(),
                canvas: ca,
                owner: owner(1),
                layer: 0,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [0.0, 0.0],
                width: 32.0,
                height: 32.0,
                pixel_w: 32,
                pixel_h: 32,
                kind: PatchKind::Blend { asset: gray32_h, byte_len: gray32_png.len() as u64, mask_asset: rgba32_h, mask_byte_len: rgba32_png.len() as u64 },
            }),
        },
    };
    let (st_sbr, body_sbr) = world_err(&http, svc.address, 1, Action::Append { operation: swapped_blend_roles }).await;
    assert_eq!(st_sbr, StatusCode::BAD_REQUEST, "Gray8 as Blend.asset / RGBA8 as Blend.mask_asset must fail: {body_sbr}");

    // 7. Dimension mismatch between Blend.asset (32x32) and Blend.mask_asset (16x16) -> rejected!
    let dim_mismatch = WorldOp {
        id: OpId::new(&hex(5_100_004)).unwrap(),
        canvas: ca,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: PatchId::new(&hex(5_200_004)).unwrap(),
                canvas: ca,
                owner: owner(1),
                layer: 0,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [0.0, 0.0],
                width: 32.0,
                height: 32.0,
                pixel_w: 32,
                pixel_h: 32,
                kind: PatchKind::Blend { asset: rgba32_h, byte_len: rgba32_png.len() as u64, mask_asset: gray16_h, mask_byte_len: gray16_png.len() as u64 },
            }),
        },
    };
    let (st_dm, body_dm) = world_err(&http, svc.address, 1, Action::Append { operation: dim_mismatch }).await;
    assert_eq!(st_dm, StatusCode::BAD_REQUEST, "asset/mask dimension mismatch must fail: {body_dm}");

    // 8. Cross-canvas blob fetch & reference theft:
    //    - Bob (non-member of ca) trying FetchMedia on ca -> 403 unauthorized
    //    - Bob trying FetchMedia on cb using ca's blob hash -> 403 unauthorized
    //    - Alice (owner of BOTH ca and cc!) trying FetchMedia on cc for blob uploaded only to ca -> 403 unauthorized
    //    - Alice trying AddPatch on cc referencing blob uploaded only to ca -> 400 invalid (not authorized for cc!)
    let (st_f1, _) = world_err(&http, svc.address, 2, Action::FetchMedia { canvas: ca, hash: rgba32_h, offset: 0 }).await;
    assert_eq!(st_f1, StatusCode::FORBIDDEN);
    let (st_f2, _) = world_err(&http, svc.address, 2, Action::FetchMedia { canvas: cb, hash: rgba32_h, offset: 0 }).await;
    assert_eq!(st_f2, StatusCode::FORBIDDEN);
    let (st_f3, _) = world_err(&http, svc.address, 1, Action::FetchMedia { canvas: cc, hash: rgba32_h, offset: 0 }).await;
    assert_eq!(st_f3, StatusCode::FORBIDDEN);

    let cross_canvas_ref = WorldOp {
        id: OpId::new(&hex(5_100_005)).unwrap(),
        canvas: cc,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: PatchId::new(&hex(5_200_005)).unwrap(),
                canvas: cc,
                owner: owner(1),
                layer: 0,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [0.0, 0.0],
                width: 32.0,
                height: 32.0,
                pixel_w: 32,
                pixel_h: 32,
                kind: PatchKind::Fill { color: Srgba { rgba: [0.0, 0.5, 1.0, 1.0] }, mask_asset: gray32_h, mask_byte_len: gray32_png.len() as u64 },
            }),
        },
    };
    let (st_xref, body_xref) = world_err(&http, svc.address, 1, Action::Append { operation: cross_canvas_ref }).await;
    assert_eq!(st_xref, StatusCode::BAD_REQUEST, "cross-canvas blob reference theft must fail: {body_xref}");

    // Bob attempting cross-canvas reference theft on cb too!
    let bob_xref = WorldOp {
        id: OpId::new(&hex(5_100_006)).unwrap(),
        canvas: cb,
        author: owner(2),
        device: device(2),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: PatchId::new(&hex(5_200_006)).unwrap(),
                canvas: cb,
                owner: owner(2),
                layer: 0,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [0.0, 0.0],
                width: 32.0,
                height: 32.0,
                pixel_w: 32,
                pixel_h: 32,
                kind: PatchKind::Fill { color: Srgba { rgba: [0.0, 0.5, 1.0, 1.0] }, mask_asset: gray32_h, mask_byte_len: gray32_png.len() as u64 },
            }),
        },
    };
    let (st_bxref, _) = world_err(&http, svc.address, 2, Action::Append { operation: bob_xref }).await;
    assert_eq!(st_bxref, StatusCode::BAD_REQUEST);

    svc.shutdown().await.unwrap();
    // Startup verify MUST pass cleanly with zero DB corruption after all adversarial probes!
    let _verified = Store::open(&db_path, StoreOptions::default(), 9_000).unwrap();
}

/// Probe 3E: Offline crash/restart recovery of BOTH a multi-chunk `Blend` patch AND a `Fill` patch
/// against a LIVE `photocraft_sync::server` behind an offline-toggle TCP relay, with a second connected
/// peer `WorldWorker` fetching all patch blobs over real `FetchMedia`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probe_3e_offline_blend_and_fill_restart_recovery_against_live_server() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let backend_addr = svc.address;

    // Transparent TCP relay allowing deterministic offline toggle without losing port binding.
    let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay_listener.local_addr().unwrap();
    let endpoint = format!("http://{relay_addr}");
    let offline = Arc::new(AtomicBool::new(false));
    let stop_relay = Arc::new(AtomicBool::new(false));
    let relay_offline = Arc::clone(&offline);
    let relay_stop = Arc::clone(&stop_relay);
    let relay_task = tokio::spawn(async move {
        while !relay_stop.load(Ordering::Acquire) {
            let Ok(Ok((mut inbound, _))) = tokio::time::timeout(Duration::from_millis(25), relay_listener.accept()).await else {
                continue;
            };
            if relay_offline.load(Ordering::Acquire) {
                drop(inbound);
                continue;
            }
            let off_flag = Arc::clone(&relay_offline);
            tokio::spawn(async move {
                if off_flag.load(Ordering::Acquire) {
                    return;
                }
                if let Ok(mut outbound) = TcpStream::connect(backend_addr).await {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                }
            });
        }
    });

    // Pair Alice and Bob via real Outbox + Transport against the live server!
    let http = reqwest::Client::new();
    let (_room_a, access_a, owner_a, cred_a) = {
        let ep = endpoint.clone();
        let dp = dir.path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let mut room = Outbox::open(dp.join("Alice_room.db"), Box::new(MemCredentials::default())).unwrap();
            room.configure(&ep, "Alice").unwrap();
            let pair_req = room.next().unwrap().unwrap();
            let Operation::Pair { ref credential, .. } = pair_req.operation else { panic!("expected Pair") };
            let cred = credential.clone();
            let resp = reqwest::blocking::Client::new().post(format!("http://{backend_addr}/v1/rpc")).json(&pair_req).send().unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let rpc_resp: RpcResponse = resp.json().unwrap();
            room.acknowledge(&pair_req, &rpc_resp).unwrap();
            let access = WorldAccess::from_room(&room).unwrap().unwrap();
            let prof = access.scope().profile;
            (room, access, prof, cred)
        })
        .await
        .unwrap()
    };
    let (_room_b, access_b, owner_b, cred_b) = {
        let ep = endpoint.clone();
        let dp = dir.path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let mut room = Outbox::open(dp.join("Bob_room.db"), Box::new(MemCredentials::default())).unwrap();
            room.configure(&ep, "Bob").unwrap();
            let pair_req = room.next().unwrap().unwrap();
            let Operation::Pair { ref credential, .. } = pair_req.operation else { panic!("expected Pair") };
            let cred = credential.clone();
            let resp = reqwest::blocking::Client::new().post(format!("http://{backend_addr}/v1/rpc")).json(&pair_req).send().unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let rpc_resp: RpcResponse = resp.json().unwrap();
            room.acknowledge(&pair_req, &rpc_resp).unwrap();
            let access = WorldAccess::from_room(&room).unwrap().unwrap();
            let prof = access.scope().profile;
            (room, access, prof, cred)
        })
        .await
        .unwrap()
    };

    // Create canvas and invite/accept Bob on live server.
    let c = canvas(350);
    let (st, _) = post_world(
        &http,
        backend_addr,
        &cred_a,
        serde_json::to_value(Request { version: VERSION, action: Action::Create { canvas: c, name: "Offline Recovery Live".into() } }).unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let inv_id = OpId::new(&hex(6_000_001)).unwrap();
    let inv_sec = token(6_000_001);
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let (st, _) = post_world(
        &http,
        backend_addr,
        &cred_a,
        serde_json::to_value(Request {
            version: VERSION,
            action: Action::Invite { canvas: c, id: inv_id, recipient: owner_b, secret: inv_sec.clone(), expires_at_ms: now_ms + 60_000 },
        })
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = post_world(
        &http,
        backend_addr,
        &cred_b,
        serde_json::to_value(Request { version: VERSION, action: Action::Accept { canvas: c, id: inv_id, secret: inv_sec } }).unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Run blocking WorldWorker choreography on a blocking thread so async server & relay progress smoothly.
    let world_db_a = dir.path().join("world_a.db");
    let world_db_b = dir.path().join("world_b.db");
    let off_ctl = Arc::clone(&offline);
    tokio::task::spawn_blocking(move || {
        let wait_ev = |w: &WorldWorker, timeout: Duration, mut pred: Box<dyn FnMut(&WorkerEvent) -> bool>| -> WorkerEvent {
            let start = Instant::now();
            while start.elapsed() < timeout {
                while let Ok(ev) = w.poll() {
                    if pred(&ev) {
                        return ev;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("WorldWorker timed out");
        };

        // 1. Alice opens canvas online so durable grant is cached.
        let worker_a = WorldWorker::start(world_db_a.clone(), None).unwrap();
        worker_a.send(WorkerCmd::Access(Some(access_a.copy_for_worker()))).unwrap();
        wait_ev(&worker_a, Duration::from_secs(5), Box::new(|ev| matches!(ev, WorkerEvent::Activated { scope: Some(_), .. })));
        worker_a.send(WorkerCmd::Open(c)).unwrap();
        wait_ev(&worker_a, Duration::from_secs(5), Box::new(|ev| matches!(ev, WorkerEvent::State { canonical, .. } if canonical.revision == 0)));

        // 2. Peer Bob ALSO opens canvas online and stays connected.
        let worker_b = WorldWorker::start(world_db_b, None).unwrap();
        worker_b.send(WorkerCmd::Access(Some(access_b))).unwrap();
        wait_ev(&worker_b, Duration::from_secs(5), Box::new(|ev| matches!(ev, WorkerEvent::Activated { scope: Some(_), .. })));
        worker_b.send(WorkerCmd::Open(c)).unwrap();
        wait_ev(&worker_b, Duration::from_secs(5), Box::new(|ev| matches!(ev, WorkerEvent::State { canonical, .. } if canonical.revision == 0)));

        // 3. Sever network! Alice enqueues BOTH a multi-chunk Blend patch (> 32 KiB) AND a Fill patch while offline!
        off_ctl.store(true, Ordering::Release);

        let blend_rgba = make_rgba_png(128, 128, 701);
        assert!(blend_rgba.len() > MAX_MEDIA_CHUNK_BYTES, "Blend RGBA PNG must span multiple chunks ({} bytes)", blend_rgba.len());
        let blend_mask = make_gray_png(128, 128, 702);
        let fill_mask = make_gray_png(48, 48, 703);

        let blend_rgba_h = sha256_asset(&blend_rgba);
        let blend_mask_h = sha256_asset(&blend_mask);
        let fill_mask_h = sha256_asset(&fill_mask);

        let blend_id = PatchId::new(&hex(6_100_001)).unwrap();
        let fill_id = PatchId::new(&hex(6_100_002)).unwrap();
        let blend_patch = RasterPatch {
            id: blend_id,
            canvas: c,
            owner: owner_a,
            layer: 1,
            preserve_alpha: false,
            anchor: RegionKey::default(),
            offset: [-32.0, -32.0],
            width: 128.0,
            height: 128.0,
            pixel_w: 128,
            pixel_h: 128,
            kind: PatchKind::Blend { asset: blend_rgba_h, byte_len: blend_rgba.len() as u64, mask_asset: blend_mask_h, mask_byte_len: blend_mask.len() as u64 },
        };
        let fill_patch = RasterPatch {
            id: fill_id,
            canvas: c,
            owner: owner_a,
            layer: 2,
            preserve_alpha: false,
            anchor: RegionKey::default(),
            offset: [10.0, 10.0],
            width: 48.0,
            height: 48.0,
            pixel_w: 48,
            pixel_h: 48,
            kind: PatchKind::Fill { color: Srgba { rgba: [0.1, 0.8, 0.3, 1.0] }, mask_asset: fill_mask_h, mask_byte_len: fill_mask.len() as u64 },
        };

        let s1 = worker_a.add_patch(c, blend_patch, vec![(blend_rgba_h, blend_rgba.clone()), (blend_mask_h, blend_mask.clone())]).unwrap();
        wait_ev(&worker_a, Duration::from_secs(5), Box::new(move |ev| matches!(ev, WorkerEvent::Saved { sequence, .. } if *sequence == s1)));
        let s2 = worker_a.add_patch(c, fill_patch, vec![(fill_mask_h, fill_mask.clone())]).unwrap();
        wait_ev(&worker_a, Duration::from_secs(5), Box::new(move |ev| matches!(ev, WorkerEvent::Saved { sequence, .. } if *sequence == s2)));

        // 4. Drop & restart Alice's WorldWorker/WorldOutbox while STILL offline!
        drop(worker_a);
        let worker_a2 = WorldWorker::start(world_db_a, None).unwrap();
        worker_a2.send(WorkerCmd::Access(Some(access_a))).unwrap();
        wait_ev(&worker_a2, Duration::from_secs(5), Box::new(|ev| matches!(ev, WorkerEvent::Activated { scope: Some(_), .. })));
        worker_a2.send(WorkerCmd::Open(c)).unwrap();
        let reopened = wait_ev(&worker_a2, Duration::from_secs(5), Box::new(|ev| matches!(ev, WorkerEvent::State { .. })));
        let WorkerEvent::State { display, pending, .. } = reopened else { panic!("expected State") };
        assert_eq!(pending, 2, "both offline Blend and Fill ops must survive restart");
        assert!(display.patches.contains_key(&blend_id));
        assert!(display.patches.contains_key(&fill_id));
        assert_eq!(worker_a2.cached_patch_blob(c, blend_rgba_h).as_deref(), Some(&blend_rgba));
        assert_eq!(worker_a2.cached_patch_blob(c, blend_mask_h).as_deref(), Some(&blend_mask));
        assert_eq!(worker_a2.cached_patch_blob(c, fill_mask_h).as_deref(), Some(&fill_mask));

        // 5. Reconnect live server -> Alice uploads all 3 blobs chunked and commits BOTH AddPatch ops!
        off_ctl.store(false, Ordering::Release);
        worker_a2.send(WorkerCmd::Retry).unwrap();
        wait_ev(
            &worker_a2,
            Duration::from_secs(12),
            Box::new(move |ev| {
                matches!(
                    ev,
                    WorkerEvent::State { canonical, pending: 0, .. }
                        if canonical.revision == 2 && canonical.patches.contains_key(&blend_id) && canonical.patches.contains_key(&fill_id)
                )
            }),
        );

        // 6. Connected peer Bob automatically syncs rev 2 AND fetches all 3 patch PNG blobs from live server!
        worker_b.send(WorkerCmd::Retry).unwrap();
        let mut bob_rev2 = false;
        let mut got_br = false;
        let mut got_bm = false;
        let mut got_fm = false;
        let deadline = Instant::now() + Duration::from_secs(12);
        while !(bob_rev2 && got_br && got_bm && got_fm) && Instant::now() < deadline {
            while let Ok(ev) = worker_b.poll() {
                match ev {
                    WorkerEvent::State { canonical, .. }
                        if canonical.revision >= 2 && canonical.patches.contains_key(&blend_id) && canonical.patches.contains_key(&fill_id) =>
                    {
                        bob_rev2 = true;
                    }
                    WorkerEvent::PatchBlob { hash, bytes, .. } => {
                        if hash == blend_rgba_h {
                            assert_eq!(*bytes, blend_rgba);
                            got_br = true;
                        } else if hash == blend_mask_h {
                            assert_eq!(*bytes, blend_mask);
                            got_bm = true;
                        } else if hash == fill_mask_h {
                            assert_eq!(*bytes, fill_mask);
                            got_fm = true;
                        }
                    }
                    _ => {}
                }
            }
            if !got_br && worker_b.cached_patch_blob(c, blend_rgba_h).as_deref() == Some(&blend_rgba) {
                got_br = true;
            }
            if !got_bm && worker_b.cached_patch_blob(c, blend_mask_h).as_deref() == Some(&blend_mask) {
                got_bm = true;
            }
            if !got_fm && worker_b.cached_patch_blob(c, fill_mask_h).as_deref() == Some(&fill_mask) {
                got_fm = true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(bob_rev2, "peer Bob must receive both committed Blend and Fill patches");
        assert!(got_br && got_bm && got_fm, "peer Bob must download all 3 patch PNG blobs (got br={got_br} bm={got_bm} fm={got_fm})");

        // Verify all 3 fetched blobs decode cleanly as valid RGBA8 / Gray8 PNGs!
        assert_eq!(image::load_from_memory(&blend_rgba).unwrap().to_rgba8().dimensions(), (128, 128));
        assert_eq!(image::load_from_memory(&blend_mask).unwrap().to_luma8().dimensions(), (128, 128));
        assert_eq!(image::load_from_memory(&fill_mask).unwrap().to_luma8().dimensions(), (48, 48));

        drop(worker_a2);
        drop(worker_b);
    })
    .await
    .unwrap();

    stop_relay.store(true, Ordering::Release);
    let _ = relay_task.await;
    svc.shutdown().await.unwrap();

    // Verify DB passes startup `Store::open` verify AND `content-receipt.py`!
    let _verified = Store::open(&db_path, StoreOptions::default(), 9_000).unwrap();
    let rec = run_content_receipt(&db_path);
    let entry = rec["canvases"].as_array().unwrap().iter().find(|e| e["canvas"].as_str() == Some(c.as_str())).unwrap();
    assert_eq!(entry["patch_count"].as_u64(), Some(2));
}
