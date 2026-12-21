//! Wave 3 Gate 2 Challenger Probes:
//! 1. Schema 6 -> 7 migration (with OIDC accounts, multi-device sessions, rooms, worlds,
//!    events, grants, invites), automatic `.before-schema7-*` backup, `content-receipt.py`,
//!    rollback preservation, and HTTP 426 on wire v5 / party v2.
//! 2. `profile_prefs` monotonic-max `reviewed_revision` (clamped to `canvas.revision`),
//!    LWW bookmarks across two devices on the same OIDC profile, and world isolation.
//! 3. 8-char invite security (non-recipient 403, per-profile & per-IP >10/min 429 rate limit,
//!    PreviewInvite 0-use invariant, AcceptCode live `CanvasMembersChanged` WS push without
//!    `chain_hash` drift, and synchronous `Remove` WS kick).

use std::{
    net::SocketAddr,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use photocraft_party::{
    DeviceId as PartyDevice, Mode, Participant, ParticipantId, RequestId,
    protocol::{Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse},
};
use photocraft_scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{DeviceId, Edit, OpId, WorldOp},
    world_protocol::{Action, PrefBookmark, Request, Response, VERSION, WsClientFrame, WsServerFrame},
};
use photocraft_sync::{
    Store, StoreOptions,
    server::{self},
};
use reqwest::StatusCode;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn token(n: u128) -> String {
    format!("{n:064x}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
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

fn pair(store: &mut Store, n: u128, label: &str) {
    let participant = Participant { id: ParticipantId::new(&hex(n)).unwrap(), device: PartyDevice::new(&hex(10_000 + n)).unwrap(), display_name: label.into() };
    store
        .execute(
            None,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(SEQ.fetch_add(1, Ordering::Relaxed) as u128)).unwrap(),
                operation: Operation::Pair { participant, credential: token(n) },
            },
            100,
        )
        .unwrap();
}

/// Inserts an OIDC account (`identity_accounts`) and an extra active device + expiring
/// session (`identity_devices`, `identity_sessions`) directly into the SQLite authority so
/// multi-device OIDC behavior can be tested end-to-end without bypassing production auth.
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

fn make_stroke(c: CanvasId, author: u128, id_num: u128) -> Stroke {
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
        layer: 0,
        brush: None,
        samples: None,
    }
}

async fn post_world(client: &reqwest::Client, addr: SocketAddr, bearer: &str, xff: Option<&str>, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    let mut req = client.post(format!("http://{addr}/v1/canvas")).bearer_auth(bearer).json(&body);
    if let Some(ip) = xff {
        req = req.header("x-forwarded-for", ip);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status();
    let json = resp.json::<serde_json::Value>().await.unwrap();
    (status, json)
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
    Text(String),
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
                0x9 => self.send_raw_frame(0xA, &payload).await,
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
}

#[tokio::test]
async fn probe_1_schema6_to_7_migration_backup_receipt_rollback_and_http_426() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");

    let mut store = Store::open(&db_path, StoreOptions::default(), 1_000).unwrap();
    pair(&mut store, 1, "Alice OIDC");
    pair(&mut store, 2, "Bob Guest");
    pair(&mut store, 3, "Carol Removed");

    // Party room.
    let RpcResponse::Room { view: room_view, .. } = store
        .execute(
            Some(&token(1)),
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(900_001)).unwrap(),
                operation: Operation::Create { mode: Mode::Animation { rotations: 2 }, timer_ms: None },
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected room");
    };

    // Canvas + 2 events + active grant (Alice, Bob) + revoked grant (Carol, epoch=2) + pending & accepted invites.
    let c = canvas(101);
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Create { canvas: c, name: "Probe1 Canvas".into() } }, 1_000).unwrap();
    for rev in 1..=2_u64 {
        let op = WorldOp {
            id: OpId::new(&hex(910_000 + u128::from(rev))).unwrap(),
            canvas: c,
            author: owner(1),
            device: device(1),
            sequence: rev,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: make_stroke(c, 1, 920_000 + u128::from(rev)) },
        };
        store.world_execute(&token(1), &Request { version: VERSION, action: Action::Append { operation: op } }, 1_000 + rev).unwrap();
    }
    let inv_carol = OpId::new(&hex(930_001)).unwrap();
    let secret_carol = token(930_001);
    store
        .world_execute(
            &token(1),
            &Request {
                version: VERSION,
                action: Action::Invite { canvas: c, id: inv_carol, recipient: owner(3), secret: secret_carol.clone(), expires_at_ms: 900_000 },
            },
            1_010,
        )
        .unwrap();
    store.world_execute(&token(3), &Request { version: VERSION, action: Action::Accept { canvas: c, id: inv_carol, secret: secret_carol } }, 1_011).unwrap();
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Remove { canvas: c, member: owner(3) } }, 1_012).unwrap();

    let inv_bob = OpId::new(&hex(930_002)).unwrap();
    let secret_bob = token(930_002);
    store
        .world_execute(
            &token(1),
            &Request {
                version: VERSION,
                action: Action::Invite { canvas: c, id: inv_bob, recipient: owner(2), secret: secret_bob.clone(), expires_at_ms: 900_000 },
            },
            1_013,
        )
        .unwrap();
    drop(store);

    // Populate OIDC account + secondary device + expiring session on Alice.
    let alice_sess_tok = token(888_001);
    seed_oidc_device_session(&db_path, 1, "google-sub-alice", 99, &alice_sess_tok, 9_999_999_999_000);

    // Downgrade fixture to authentic Schema 6.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF;
             DROP TABLE IF EXISTS local_password_resets;
             DROP TABLE IF EXISTS local_credentials;
             DROP TABLE IF EXISTS world_canvas_blobs;
             DROP TABLE IF EXISTS world_patch_staging;
             DROP TABLE IF EXISTS world_patches_idx;
             DROP TABLE IF EXISTS world_object_layers;
             DROP TABLE IF EXISTS world_layers_state;
             DROP TABLE profile_prefs;
             DROP INDEX IF EXISTS world_invites_short_code_idx;
             CREATE TABLE world_invites_v6(canvas TEXT NOT NULL REFERENCES worlds(id), id TEXT NOT NULL, recipient TEXT NOT NULL, verifier TEXT NOT NULL, expires INTEGER NOT NULL, status INTEGER NOT NULL CHECK(status IN (0,1,2)), PRIMARY KEY(canvas,id));
             INSERT INTO world_invites_v6 SELECT canvas,id,recipient,verifier,expires,status FROM world_invites;
             DROP TABLE world_invites;
             ALTER TABLE world_invites_v6 RENAME TO world_invites;
             CREATE TABLE world_meta_v6(canvas TEXT PRIMARY KEY REFERENCES worlds(id), schema_ver INTEGER NOT NULL CHECK(schema_ver IN (1, 2)), metadata_revision INTEGER NOT NULL CHECK(metadata_revision >= 0), chain_hash TEXT NOT NULL, limits_json BLOB NOT NULL, stroke_count INTEGER NOT NULL CHECK(stroke_count >= 0), point_count INTEGER NOT NULL CHECK(point_count >= 0), media_count INTEGER NOT NULL CHECK(media_count >= 0), media_frame_count INTEGER NOT NULL CHECK(media_frame_count >= 0), tour_count INTEGER NOT NULL CHECK(tour_count >= 0));
             INSERT INTO world_meta_v6 SELECT canvas,schema_ver,metadata_revision,chain_hash,limits_json,stroke_count,point_count,media_count,media_frame_count,tour_count FROM world_meta;
             DROP TABLE world_meta;
             ALTER TABLE world_meta_v6 RENAME TO world_meta;
             DROP TABLE world_schema;
             CREATE TABLE world_schema(version INTEGER NOT NULL CHECK(version=6));
             INSERT INTO world_schema VALUES(6);
             PRAGMA user_version=6;",
        )
        .unwrap();
    }

    // Open under Wave 3 Store::open -> creates `.before-schema7-*` backup and migrates to Schema 7.
    let mut migrated = Store::open(&db_path, StoreOptions::default(), 5_000).unwrap();

    let backups: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".before-schema7-"))
        .collect();
    assert_eq!(backups.len(), 1, "must create exactly one .before-schema7-* backup");

    // Verify backup matches Schema 6.
    {
        let backup_conn = Connection::open(&backups[0]).unwrap();
        assert_eq!(backup_conn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 6);
        assert_eq!(backup_conn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 6);
        let acct_count: i64 = backup_conn.query_row("SELECT count(*) FROM identity_accounts WHERE subject='google-sub-alice'", [], |r| r.get(0)).unwrap();
        assert_eq!(acct_count, 1);
    }

    // Verify migrated DB has user_version=9, world_schema=8, and 100% preserved OIDC, devices, rooms, worlds, grants, invites.
    {
        let conn = Connection::open(&db_path).unwrap();
        assert_eq!(conn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 9);
        assert_eq!(conn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 8);
        let sub_prof: String = conn
            .query_row("SELECT profile FROM identity_accounts WHERE issuer='https://accounts.google.com' AND subject='google-sub-alice'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sub_prof, hex(1));
        let carol_grant: (i64, u8) = conn
            .query_row("SELECT epoch, active FROM world_members WHERE canvas=?1 AND profile=?2", params![c.as_str(), hex(3)], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(carol_grant, (2, 0));
    }

    // OIDC extra device session still authenticates cleanly.
    let ctx = migrated.identity_authenticate(&alice_sess_tok, 5_100).unwrap();
    assert_eq!(ctx.profile.as_str(), hex(1));
    assert_eq!(ctx.device.as_str(), hex(10_099));

    // Room still polls cleanly.
    let RpcResponse::Room { view: loaded_room, .. } = migrated
        .execute(
            Some(&token(1)),
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(900_002)).unwrap(),
                operation: Operation::Poll { room: room_view.id, after_revision: 0 },
            },
            5_100,
        )
        .unwrap()
    else {
        panic!("expected room poll");
    };
    assert_eq!(loaded_room.id, room_view.id);

    // Legacy Schema-6 invite for Bob still accepts via (canvas, id, secret).
    let Response::Canvas { info } =
        migrated.world_execute(&token(2), &Request { version: VERSION, action: Action::Accept { canvas: c, id: inv_bob, secret: secret_bob } }, 5_200).unwrap()
    else {
        panic!("expected Canvas");
    };
    assert_eq!(info.revision, 2);
    drop(migrated);

    // Run `scripts/komaphone/k65-deploy/content-receipt.py` on both the migrated Schema 7 DB and Schema 6 backup!
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
    let script = repo_root.join("scripts/komaphone/k65-deploy/content-receipt.py");
    let python = if cfg!(windows) { "python" } else { "python3" };
    for target_db in [&db_path, &backups[0]] {
        let out = Command::new(python).arg(&script).arg("--database").arg(target_db).output().unwrap();
        assert!(
            out.status.success(),
            "content-receipt.py failed on {}: stdout={}, stderr={}",
            target_db.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let entry = parsed["canvases"].as_array().unwrap().iter().find(|item| item["canvas"].as_str() == Some(c.as_str())).unwrap();
        assert_eq!(entry["revision"].as_u64(), Some(2));
        assert_eq!(entry["stroke_count"].as_u64(), Some(2));
    }

    // Rollback drill: copy verified backup to a separate file and verify it opens cleanly too.
    let rollback_db = dir.path().join("rollback.sqlite3");
    Store::copy_verified(&backups[0], &rollback_db).unwrap();
    let rollback_conn = Connection::open(&rollback_db).unwrap();
    assert_eq!(rollback_conn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 6);
    drop(rollback_conn);

    // Spawn HTTP server on migrated DB and verify HTTP 426 Upgrade Required on wire v5 (world) & v2 (party).
    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::new();

    let (status_v5, body_v5) =
        post_world(&http, svc.address, &alice_sess_tok, None, serde_json::json!({ "version": 5, "action": { "kind": "list", "after": null, "limit": 10 } }))
            .await;
    assert_eq!(status_v5, StatusCode::UPGRADE_REQUIRED, "world wire v5 must return HTTP 426, got {body_v5}");
    assert_eq!(body_v5["code"], "version");

    let resp_v2 = http
        .post(format!("http://{}/v1/rpc", svc.address))
        .bearer_auth(token(1))
        .json(&serde_json::json!({
            "protocol_version": 2,
            "request_id": hex(999_001),
            "operation": { "kind": "poll", "room": room_view.id, "after_revision": 0 }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_v2.status(), StatusCode::UPGRADE_REQUIRED, "party wire v2 must return HTTP 426");

    svc.shutdown().await.unwrap();
}

#[tokio::test]
async fn probe_2_profile_prefs_monotonic_max_across_two_devices_and_world_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    let mut store = Store::open(&db_path, StoreOptions::default(), 1_000).unwrap();
    pair(&mut store, 1, "Alice");
    let c = canvas(201);
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Create { canvas: c, name: "Multi-Device Prefs".into() } }, 1_000).unwrap();
    for rev in 1..=15_u64 {
        let op = WorldOp {
            id: OpId::new(&hex(940_000 + u128::from(rev))).unwrap(),
            canvas: c,
            author: owner(1),
            device: device(1),
            sequence: rev,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: make_stroke(c, 1, 950_000 + u128::from(rev)) },
        };
        store.world_execute(&token(1), &Request { version: VERSION, action: Action::Append { operation: op } }, 1_000 + rev).unwrap();
    }
    drop(store);

    let (chain_hash_before, rev_before, events_before): (String, i64, i64) = {
        let conn = Connection::open(&db_path).unwrap();
        let (h, r): (String, i64) =
            conn.query_row("SELECT hash, revision FROM worlds WHERE id=?1", [c.as_str()], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        let ev: i64 = conn.query_row("SELECT count(*) FROM world_events WHERE canvas=?1", [c.as_str()], |row| row.get(0)).unwrap();
        (h, r, ev)
    };
    assert_eq!(rev_before, 15);
    assert_eq!(events_before, 15);

    let tok_dev1 = token(777_001);
    let tok_dev2 = token(777_002);
    let far_future = chrono::Utc::now().timestamp_millis() + 86_400_000;
    seed_oidc_device_session(&db_path, 1, "google-alice-prefs", 201, &tok_dev1, far_future);
    seed_oidc_device_session(&db_path, 1, "google-alice-prefs", 202, &tok_dev2, far_future);

    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::new();

    let bm1 = PrefBookmark { name: "Corner 1".into(), camera: coordinates::home(c) };
    let bm_stale = PrefBookmark { name: "Stale Spot".into(), camera: coordinates::home(c) };
    let bm2 = PrefBookmark { name: "Corner 2".into(), camera: coordinates::home(c) };

    // Device 1 pushes reviewed_revision = 12 + bookmark bm1 @ 1000.
    let (st, v1) = post_world(
        &http,
        svc.address,
        &tok_dev1,
        None,
        serde_json::to_value(Request {
            version: VERSION,
            action: Action::PutPrefs { canvas: c, reviewed_revision: 12, bookmarks: Some(vec![bm1.clone()]), bookmarks_updated_ms: 1000 },
        })
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let Response::Prefs { canvas: rc, reviewed_revision, bookmarks, bookmarks_updated_ms } = serde_json::from_value(v1).unwrap() else {
        panic!("expected Prefs");
    };
    assert_eq!((rc, reviewed_revision, bookmarks, bookmarks_updated_ms), (c, 12, vec![bm1.clone()], 1000));

    // Device 2 on the same profile pushes stale reviewed_revision = 8 and older bookmark @ 500.
    let (st, v2) = post_world(
        &http,
        svc.address,
        &tok_dev2,
        None,
        serde_json::to_value(Request {
            version: VERSION,
            action: Action::PutPrefs { canvas: c, reviewed_revision: 8, bookmarks: Some(vec![bm_stale]), bookmarks_updated_ms: 500 },
        })
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let Response::Prefs { canvas: rc, reviewed_revision, bookmarks, bookmarks_updated_ms } = serde_json::from_value(v2).unwrap() else {
        panic!("expected Prefs");
    };
    assert_eq!((rc, reviewed_revision, bookmarks, bookmarks_updated_ms), (c, 12, vec![bm1.clone()], 1000));

    // Device 2 pushes reviewed_revision = 9999 (> canvas.revision 15) -> clamped to min(9999, 15) = 15!
    let (st, v3) = post_world(
        &http,
        svc.address,
        &tok_dev2,
        None,
        serde_json::to_value(Request {
            version: VERSION,
            action: Action::PutPrefs { canvas: c, reviewed_revision: 9999, bookmarks: None, bookmarks_updated_ms: 0 },
        })
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let Response::Prefs { canvas: rc, reviewed_revision, bookmarks, bookmarks_updated_ms } = serde_json::from_value(v3).unwrap() else {
        panic!("expected Prefs");
    };
    assert_eq!((rc, reviewed_revision, bookmarks, bookmarks_updated_ms), (c, 15, vec![bm1.clone()], 1000));

    // Device 1 reads GetPrefs and also pushes newer bookmarks @ 2000 while sending stale reviewed_revision = 4 -> keeps 15!
    let (st, v4) = post_world(
        &http,
        svc.address,
        &tok_dev1,
        None,
        serde_json::to_value(Request {
            version: VERSION,
            action: Action::PutPrefs { canvas: c, reviewed_revision: 4, bookmarks: Some(vec![bm1.clone(), bm2.clone()]), bookmarks_updated_ms: 2000 },
        })
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let Response::Prefs { canvas: rc, reviewed_revision, bookmarks, bookmarks_updated_ms } = serde_json::from_value(v4).unwrap() else {
        panic!("expected Prefs");
    };
    assert_eq!((rc, reviewed_revision, bookmarks, bookmarks_updated_ms), (c, 15, vec![bm1, bm2], 2000));

    svc.shutdown().await.unwrap();

    // Verify world_events, world.revision, metadata_revision, and chain_hash are 100% untouched.
    let conn = Connection::open(&db_path).unwrap();
    let (hash_after, rev_after): (String, i64) =
        conn.query_row("SELECT hash, revision FROM worlds WHERE id=?1", [c.as_str()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    let meta: (String, i64) =
        conn.query_row("SELECT chain_hash, metadata_revision FROM world_meta WHERE canvas=?1", [c.as_str()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    let events_after: i64 = conn.query_row("SELECT count(*) FROM world_events WHERE canvas=?1", [c.as_str()], |r| r.get(0)).unwrap();
    assert_eq!(hash_after, chain_hash_before);
    assert_eq!(meta.0, chain_hash_before);
    assert_eq!(meta.1, 0);
    assert_eq!(rev_after, 15);
    assert_eq!(events_after, 15);
}

#[tokio::test]
async fn probe_3_short_invite_security_rate_limit_live_refresh_and_sync_kick() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    let mut store = Store::open(&db_path, StoreOptions::default(), 1_000).unwrap();
    pair(&mut store, 1, "Alice Owner");
    pair(&mut store, 2, "Bob Recipient");
    pair(&mut store, 3, "Eve NonRecipient");
    let c = canvas(301);
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Create { canvas: c, name: "Invite Live Canvas".into() } }, 1_000).unwrap();
    let op1 = WorldOp {
        id: OpId::new(&hex(960_001)).unwrap(),
        canvas: c,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c, 1, 970_001) },
    };
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Append { operation: op1 } }, 1_001).unwrap();
    drop(store);

    let (chain_before, rev_before): (String, i64) = {
        let conn = Connection::open(&db_path).unwrap();
        conn.query_row("SELECT hash, revision FROM worlds WHERE id=?1", [c.as_str()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    };

    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::new();

    // Owner connects WS and subscribes to canvas.
    let mut ws_owner = WsClient::connect(svc.address, &token(1)).await;
    ws_owner.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert!(matches!(ws_owner.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: sc, epoch: 1, revision: 1 } if sc == c));

    // Owner generates 8-char invite for Bob.
    let inv_id = OpId::new(&hex(980_001)).unwrap();
    let future_exp = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap() + 300_000;
    let (st, inv_json) = post_world(
        &http,
        svc.address,
        &token(1),
        Some("198.51.100.1"),
        serde_json::to_value(Request {
            version: VERSION,
            action: Action::Invite { canvas: c, id: inv_id, recipient: owner(2), secret: token(980_001), expires_at_ms: future_exp },
        })
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let Response::Invited { short_code: Some(code), .. } = serde_json::from_value(inv_json).unwrap() else {
        panic!("expected short_code");
    };

    // Non-recipient (Eve) gets 403 Forbidden on both PreviewInvite and AcceptCode.
    let (st_prev, _) = post_world(
        &http,
        svc.address,
        &token(3),
        Some("198.51.100.3"),
        serde_json::to_value(Request { version: VERSION, action: Action::PreviewInvite { code_or_token: code.clone() } }).unwrap(),
    )
    .await;
    assert_eq!(st_prev, StatusCode::FORBIDDEN);
    let (st_acc, _) = post_world(
        &http,
        svc.address,
        &token(3),
        Some("198.51.100.3"),
        serde_json::to_value(Request { version: VERSION, action: Action::AcceptCode { code_or_token: code.clone() } }).unwrap(),
    )
    .await;
    assert_eq!(st_acc, StatusCode::FORBIDDEN);

    // Brute-force >10 failures/min from Eve hits HTTP 429 Too Many Requests (`busy`).
    // We already logged 2 failures for Eve on 198.51.100.3; send 8 more failures (total 10), then 11th -> 429!
    for i in 0..8 {
        let (st_bf, _) = post_world(
            &http,
            svc.address,
            &token(3),
            Some("198.51.100.3"),
            serde_json::to_value(Request { version: VERSION, action: Action::PreviewInvite { code_or_token: format!("ZZZZ-ZZZ{i}") } }).unwrap(),
        )
        .await;
        assert_eq!(st_bf, StatusCode::FORBIDDEN);
    }
    let (st_429, body_429) = post_world(
        &http,
        svc.address,
        &token(3),
        Some("198.51.100.3"),
        serde_json::to_value(Request { version: VERSION, action: Action::PreviewInvite { code_or_token: code.clone() } }).unwrap(),
    )
    .await;
    assert_eq!(st_429, StatusCode::TOO_MANY_REQUESTS, "expected 429 on 11th failed invite attempt, got {body_429}");
    assert_eq!(body_429["code"], "busy");

    // Intended recipient (Bob, from his own IP) previews invite -> 0 uses consumed, still not a member!
    let (st_bob_prev, prev_json) = post_world(
        &http,
        svc.address,
        &token(2),
        Some("198.51.100.2"),
        serde_json::to_value(Request { version: VERSION, action: Action::PreviewInvite { code_or_token: code.replace('-', "").to_lowercase() } }).unwrap(),
    )
    .await;
    assert_eq!(st_bob_prev, StatusCode::OK);
    let Response::InvitePreview { canvas: pc, member_count, .. } = serde_json::from_value(prev_json).unwrap() else {
        panic!("expected InvitePreview");
    };
    assert_eq!(pc, c);
    assert_eq!(member_count, 1);

    let (st_bob_info_before, _) = post_world(
        &http,
        svc.address,
        &token(2),
        Some("198.51.100.2"),
        serde_json::to_value(Request { version: VERSION, action: Action::Info { canvas: c } }).unwrap(),
    )
    .await;
    assert_eq!(st_bob_info_before, StatusCode::FORBIDDEN, "PreviewInvite must NOT join Bob");

    // Bob calls AcceptCode -> joins canvas AND pushes CanvasMembersChanged to Alice's WS!
    let (st_bob_join, join_json) = post_world(
        &http,
        svc.address,
        &token(2),
        Some("198.51.100.2"),
        serde_json::to_value(Request { version: VERSION, action: Action::AcceptCode { code_or_token: code } }).unwrap(),
    )
    .await;
    assert_eq!(st_bob_join, StatusCode::OK);
    let Response::Canvas { info: joined_info } = serde_json::from_value(join_json).unwrap() else {
        panic!("expected Canvas");
    };
    assert_eq!(joined_info.revision as i64, rev_before);

    let pushed = tokio::time::timeout(Duration::from_secs(2), ws_owner.recv_server_frame()).await.unwrap();
    assert_eq!(pushed, WsServerFrame::CanvasMembersChanged { canvas: c });

    // Bob connects WS and subscribes.
    let mut ws_bob = WsClient::connect(svc.address, &token(2)).await;
    ws_bob.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: joined_info.epoch }).await;
    assert!(matches!(ws_bob.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: sc, .. } if sc == c));

    // Owner removes Bob -> Bob's WS is kicked synchronously, and Alice receives CanvasMembersChanged.
    let (st_rm, _) = post_world(
        &http,
        svc.address,
        &token(1),
        Some("198.51.100.1"),
        serde_json::to_value(Request { version: VERSION, action: Action::Remove { canvas: c, member: owner(2) } }).unwrap(),
    )
    .await;
    assert_eq!(st_rm, StatusCode::OK);

    let kick_frame = tokio::time::timeout(Duration::from_secs(2), ws_bob.recv_server_frame()).await.unwrap();
    assert!(matches!(kick_frame, WsServerFrame::Kicked { canvas: Some(kc), .. } if kc == c), "expected Kicked, got {kick_frame:?}");
    let close_ev = tokio::time::timeout(Duration::from_secs(2), ws_bob.recv_event()).await.unwrap();
    assert!(matches!(close_ev, WsEvent::Close(Some((1008, _))) | WsEvent::Eof), "expected WS close 1008 after kick, got {close_ev:?}");

    let owner_after_rm = tokio::time::timeout(Duration::from_secs(2), ws_owner.recv_server_frame()).await.unwrap();
    assert_eq!(owner_after_rm, WsServerFrame::CanvasMembersChanged { canvas: c });

    // Bob's subsequent HTTP Info fails with 403.
    let (st_bob_after, _) = post_world(
        &http,
        svc.address,
        &token(2),
        Some("198.51.100.2"),
        serde_json::to_value(Request { version: VERSION, action: Action::Info { canvas: c } }).unwrap(),
    )
    .await;
    assert_eq!(st_bob_after, StatusCode::FORBIDDEN);

    svc.shutdown().await.unwrap();

    // Verify canonical revision, metadata_revision, and chain_hash remained 100% invariant across invite/accept/remove!
    let conn = Connection::open(&db_path).unwrap();
    let (chain_after, rev_after): (String, i64) =
        conn.query_row("SELECT hash, revision FROM worlds WHERE id=?1", [c.as_str()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    let (meta_chain, meta_rev): (String, i64) =
        conn.query_row("SELECT chain_hash, metadata_revision FROM world_meta WHERE canvas=?1", [c.as_str()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(chain_after, chain_before);
    assert_eq!(meta_chain, chain_before);
    assert_eq!(rev_after, rev_before);
    assert_eq!(meta_rev, 0);
}
