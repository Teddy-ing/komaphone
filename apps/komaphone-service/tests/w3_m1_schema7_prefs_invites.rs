//! Wave 3 Milestone 1 integration tests:
//! - Schema 6 -> 7 automatic pre-migration backup + data preservation
//! - `profile_prefs` monotonic-max `reviewed_revision` & LWW `bookmarks`
//! - 8-char Crockford invites, `PreviewInvite`, `AcceptCode`, recipient binding, revocation, and rate-limits
//! - `CanvasSummary.updated_ms` & recent-activity `Action::List` pagination
//! - `WsServerFrame::CanvasMembersChanged` & HTTP 426 on v5 wire requests
use std::{net::SocketAddr, time::Duration};

use photocraft_party::{
    DeviceId as PartyDevice, Mode, Participant, ParticipantId, RequestId,
    protocol::{Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse},
};
use photocraft_scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{DeviceId, Edit, OpId, WorldOp},
    world_protocol::{
        Action, MAX_PREF_BOOKMARKS, PrefBookmark, Request, Response, SHORT_INVITE_ALPHABET, SHORT_INVITE_LEN, VERSION, WsClientFrame, WsServerFrame,
    },
};
use photocraft_sync::{
    Error, Store, StoreOptions,
    server::{self},
};
use reqwest::StatusCode;
use rusqlite::Connection;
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
    CanvasId::new(&hex(20_000 + n)).unwrap()
}

fn pair(store: &mut Store, n: u128, label: &str) {
    let participant = Participant { id: ParticipantId::new(&hex(n)).unwrap(), device: PartyDevice::new(&hex(10_000 + n)).unwrap(), display_name: label.into() };
    store
        .execute(
            None,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(100_000 + n)).unwrap(),
                operation: Operation::Pair { participant, credential: token(n) },
            },
            100,
        )
        .unwrap();
}

fn call(store: &mut Store, n: u128, action: Action, now: u64) -> Response {
    store.world_execute(&token(n), &Request { version: VERSION, action }, now).unwrap()
}

fn make_stroke(c: CanvasId, author: u128, id_num: u128) -> Stroke {
    Stroke {
        id: StrokeId::new(&hex(id_num)).unwrap(),
        canvas: c,
        owner: owner(author),
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[1.0, 2.0], [12.0, 14.0]],
        width: 4.0,
        color: Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 0,
        brush: None,
        samples: None,
    }
}

#[test]
fn schema6_to_schema7_auto_backup_preserves_all_data_and_legacy_invites() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");

    let mut store = Store::open(&db_path, StoreOptions::default(), 1_000).unwrap();
    pair(&mut store, 1, "Alice");
    pair(&mut store, 2, "Bob");
    pair(&mut store, 3, "Carol");

    // Create a party room too.
    let RpcResponse::Room { view: room_view, .. } = store
        .execute(
            Some(&token(1)),
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(200_001)).unwrap(),
                operation: Operation::Create { mode: Mode::Animation { rotations: 2 }, timer_ms: None },
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected room");
    };

    // Create canvas, add stroke, and create an unaccepted invite.
    let c = canvas(1);
    call(&mut store, 1, Action::Create { canvas: c, name: "Migrated Canvas".into() }, 1_000);
    let op1 = WorldOp {
        id: OpId::new(&hex(300_001)).unwrap(),
        canvas: c,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c, 1, 400_001) },
    };
    call(&mut store, 1, Action::Append { operation: op1 }, 1_100);
    let inv_id = OpId::new(&hex(500_001)).unwrap();
    let inv_secret = token(500_001);
    call(&mut store, 1, Action::Invite { canvas: c, id: inv_id, recipient: owner(2), secret: inv_secret.clone(), expires_at_ms: 900_000 }, 1_200);
    drop(store);

    // Downgrade the fixture DB to authentic Schema 6 (without profile_prefs, short_code_verifier, or updated_ms).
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

    // Re-open with Wave 3 Store::open -> creates automatic .before-schema7-* backup and migrates to Schema 7.
    let mut migrated = Store::open(&db_path, StoreOptions::default(), 5_000).unwrap();

    let backups: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".before-schema7-"))
        .collect();
    assert_eq!(backups.len(), 1, "expected exactly one automatic .before-schema7-* backup");

    // Verify backup is valid Schema 6.
    {
        let backup_conn = Connection::open(&backups[0]).unwrap();
        assert_eq!(backup_conn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 6);
        assert_eq!(backup_conn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 6);
        let has_prefs: bool = backup_conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='profile_prefs')", [], |r| r.get(0)).unwrap();
        assert!(!has_prefs);
    }

    // Verify migrated DB is Schema 9 (world_schema 8, through Schema 7 & 8) and preserves rooms, events, and legacy Schema-6 invite.
    {
        let conn = Connection::open(&db_path).unwrap();
        assert_eq!(conn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 9);
        assert_eq!(conn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 8);
    }

    // Party room still accessible.
    let RpcResponse::Room { view: loaded_room, .. } = migrated
        .execute(
            Some(&token(1)),
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex(200_002)).unwrap(),
                operation: Operation::Poll { room: room_view.id, after_revision: 0 },
            },
            5_100,
        )
        .unwrap()
    else {
        panic!("expected room poll");
    };
    assert_eq!(loaded_room.id, room_view.id);

    // Legacy Schema-6 invite (short_code_verifier = NULL) still accepts via (canvas, id, secret).
    let Response::Canvas { info } = call(&mut migrated, 2, Action::Accept { canvas: c, id: inv_id, secret: inv_secret }, 5_200) else {
        panic!("expected Canvas");
    };
    assert_eq!(info.revision, 1);
    assert_eq!(info.updated_ms, 5_000);

    let Response::Events { events, .. } = call(&mut migrated, 2, Action::Events { canvas: c, after: 0, through: None, limit: 10 }, 5_300) else {
        panic!("expected Events");
    };
    assert_eq!(events.len(), 1);
}

#[test]
fn profile_prefs_monotonic_max_lww_bookmarks_and_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path().join("service.sqlite3"), StoreOptions::default(), 100).unwrap();
    pair(&mut store, 1, "Alice");
    pair(&mut store, 2, "Bob");

    let c = canvas(10);
    call(&mut store, 1, Action::Create { canvas: c, name: "Prefs Canvas".into() }, 100);
    for rev in 1..=5_u64 {
        let op = WorldOp {
            id: OpId::new(&hex(600_000 + u128::from(rev))).unwrap(),
            canvas: c,
            author: owner(1),
            device: device(1),
            sequence: rev,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: make_stroke(c, 1, 700_000 + u128::from(rev)) },
        };
        call(&mut store, 1, Action::Append { operation: op }, 100 + rev);
    }

    // Outsider cannot GetPrefs or PutPrefs.
    assert!(store.world_execute(&token(2), &Request { version: VERSION, action: Action::GetPrefs { canvas: c } }, 200).is_err());
    assert!(
        store
            .world_execute(
                &token(2),
                &Request { version: VERSION, action: Action::PutPrefs { canvas: c, reviewed_revision: 1, bookmarks: None, bookmarks_updated_ms: 0 } },
                200,
            )
            .is_err()
    );

    // Initial GetPrefs returns zeros.
    let Response::Prefs { reviewed_revision, bookmarks, bookmarks_updated_ms, .. } = call(&mut store, 1, Action::GetPrefs { canvas: c }, 200) else {
        panic!("expected Prefs");
    };
    assert_eq!((reviewed_revision, bookmarks.len(), bookmarks_updated_ms), (0, 0, 0));

    // Monotonic-max & clamping to canvas.revision (5).
    let bm1 = PrefBookmark { name: "Spot A".into(), camera: coordinates::home(c) };
    let Response::Prefs { reviewed_revision, bookmarks, bookmarks_updated_ms, .. } =
        call(&mut store, 1, Action::PutPrefs { canvas: c, reviewed_revision: 4, bookmarks: Some(vec![bm1.clone()]), bookmarks_updated_ms: 500 }, 300)
    else {
        panic!("expected Prefs");
    };
    assert_eq!(reviewed_revision, 4);
    assert_eq!(bookmarks, vec![bm1.clone()]);
    assert_eq!(bookmarks_updated_ms, 500);

    // Stale reviewed_revision (2) and stale bookmarks (updated_ms 200 < 500) must NOT regress.
    let bm_stale = PrefBookmark { name: "Stale".into(), camera: coordinates::home(c) };
    let Response::Prefs { reviewed_revision, bookmarks, bookmarks_updated_ms, .. } =
        call(&mut store, 1, Action::PutPrefs { canvas: c, reviewed_revision: 2, bookmarks: Some(vec![bm_stale]), bookmarks_updated_ms: 200 }, 350)
    else {
        panic!("expected Prefs");
    };
    assert_eq!(reviewed_revision, 4);
    assert_eq!(bookmarks, vec![bm1.clone()]);
    assert_eq!(bookmarks_updated_ms, 500);

    // Incoming reviewed_revision > canvas.revision is clamped to 5; bookmarks: None preserves existing bookmarks.
    let Response::Prefs { reviewed_revision, bookmarks, bookmarks_updated_ms, .. } =
        call(&mut store, 1, Action::PutPrefs { canvas: c, reviewed_revision: 999, bookmarks: None, bookmarks_updated_ms: 0 }, 400)
    else {
        panic!("expected Prefs");
    };
    assert_eq!(reviewed_revision, 5);
    assert_eq!(bookmarks, vec![bm1.clone()]);
    assert_eq!(bookmarks_updated_ms, 500);

    // Newer bookmarks overwrite cleanly.
    let bm2 = PrefBookmark { name: "Spot B".into(), camera: coordinates::home(c) };
    let Response::Prefs { reviewed_revision, bookmarks, bookmarks_updated_ms, .. } = call(
        &mut store,
        1,
        Action::PutPrefs { canvas: c, reviewed_revision: 3, bookmarks: Some(vec![bm1.clone(), bm2.clone()]), bookmarks_updated_ms: 900 },
        500,
    ) else {
        panic!("expected Prefs");
    };
    assert_eq!(reviewed_revision, 5);
    assert_eq!(bookmarks, vec![bm1, bm2]);
    assert_eq!(bookmarks_updated_ms, 900);

    // Canonical world revision and metadata_revision remain untouched.
    let Response::Canvas { info } = call(&mut store, 1, Action::Info { canvas: c }, 500) else { panic!("expected Canvas") };
    assert_eq!(info.revision, 5);

    // Over-limit bookmarks (> 128) or wrong-canvas bookmark rejected cleanly.
    assert!(
        store
            .world_execute(
                &token(1),
                &Request {
                    version: VERSION,
                    action: Action::PutPrefs {
                        canvas: c,
                        reviewed_revision: 5,
                        bookmarks: Some(vec![PrefBookmark { name: "X".into(), camera: coordinates::home(c) }; MAX_PREF_BOOKMARKS + 1]),
                        bookmarks_updated_ms: 1000,
                    },
                },
                600,
            )
            .is_err()
    );
    assert!(
        store
            .world_execute(
                &token(1),
                &Request {
                    version: VERSION,
                    action: Action::PutPrefs {
                        canvas: c,
                        reviewed_revision: 5,
                        bookmarks: Some(vec![PrefBookmark { name: "Wrong".into(), camera: coordinates::home(canvas(99)) }]),
                        bookmarks_updated_ms: 1000,
                    },
                },
                600,
            )
            .is_err()
    );
}

#[test]
fn short_invite_preview_recipient_binding_revoke_and_store_rate_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path().join("service.sqlite3"), StoreOptions::default(), 100).unwrap();
    pair(&mut store, 1, "Alice Owner");
    pair(&mut store, 2, "Bob Guest");
    pair(&mut store, 3, "Eve Stranger");

    let c = canvas(20);
    call(&mut store, 1, Action::Create { canvas: c, name: "Invite Canvas".into() }, 100);
    let inv1 = OpId::new(&hex(800_001)).unwrap();
    let Response::Invited { short_code, .. } =
        call(&mut store, 1, Action::Invite { canvas: c, id: inv1, recipient: owner(2), secret: token(800_001), expires_at_ms: 50_000 }, 100)
    else {
        panic!("expected Invited");
    };
    let code = short_code.expect("Invite must emit formatted short_code");
    assert_eq!(code.len(), SHORT_INVITE_LEN + 1);
    assert_eq!(code.as_bytes()[4], b'-');
    for ch in code.bytes().filter(|&b| b != b'-') {
        assert!(SHORT_INVITE_ALPHABET.contains(&ch));
    }

    // Wrong recipient cannot preview or accept.
    assert!(store.world_execute(&token(3), &Request { version: VERSION, action: Action::PreviewInvite { code_or_token: code.clone() } }, 200).is_err());
    assert!(store.world_execute(&token(3), &Request { version: VERSION, action: Action::AcceptCode { code_or_token: code.clone() } }, 200).is_err());

    // Intended recipient previews with normalized lowercase/no-dash code -> 0 uses consumed, not joined yet.
    let unformatted = format!("  {}  ", code.replace('-', "").to_ascii_lowercase());
    let Response::InvitePreview { canvas: pc, invite: pi, name, owner_label, member_count, expires_at_ms } =
        call(&mut store, 2, Action::PreviewInvite { code_or_token: unformatted.clone() }, 200)
    else {
        panic!("expected InvitePreview");
    };
    assert_eq!(pc, c);
    assert_eq!(pi, inv1);
    assert_eq!(name, "Invite Canvas");
    assert_eq!(owner_label, "Alice Owner");
    assert_eq!(member_count, 1);
    assert_eq!(expires_at_ms, 50_000);
    assert!(store.world_execute(&token(2), &Request { version: VERSION, action: Action::Info { canvas: c } }, 200).is_err());

    // Owner cancels invite -> preview and accept fail immediately.
    call(&mut store, 1, Action::CancelInvite { canvas: c, id: inv1 }, 300);
    assert!(store.world_execute(&token(2), &Request { version: VERSION, action: Action::PreviewInvite { code_or_token: code.clone() } }, 300).is_err());
    assert!(store.world_execute(&token(2), &Request { version: VERSION, action: Action::AcceptCode { code_or_token: code } }, 300).is_err());

    // Fresh invite -> expired fails; valid code joins; second preview fails; idempotent retry succeeds.
    let inv2 = OpId::new(&hex(800_002)).unwrap();
    let Response::Invited { short_code: Some(code2), .. } =
        call(&mut store, 1, Action::Invite { canvas: c, id: inv2, recipient: owner(2), secret: token(800_002), expires_at_ms: 50_000 }, 400)
    else {
        panic!("expected Invited");
    };
    assert!(store.world_execute(&token(2), &Request { version: VERSION, action: Action::PreviewInvite { code_or_token: code2.clone() } }, 50_000).is_err());
    let Response::Canvas { info } = call(&mut store, 2, Action::AcceptCode { code_or_token: code2.clone() }, 500) else {
        panic!("expected Canvas");
    };
    assert_eq!(info.canvas, c);
    assert!(store.world_execute(&token(2), &Request { version: VERSION, action: Action::PreviewInvite { code_or_token: code2.clone() } }, 501).is_err());
    let Response::Canvas { info: info_again } = call(&mut store, 2, Action::AcceptCode { code_or_token: code2 }, 502) else {
        panic!("expected idempotent Canvas");
    };
    assert_eq!(info_again.canvas, c);

    // Per-profile rate-limit (fresh minute window): 10 failed attempts -> 11th returns Error::Busy.
    for _ in 0..10 {
        let err = store
            .world_execute(&token(3), &Request { version: VERSION, action: Action::PreviewInvite { code_or_token: "2222-2222".into() } }, 60_600)
            .unwrap_err();
        assert!(!matches!(err, Error::Busy));
    }
    let limited =
        store.world_execute(&token(3), &Request { version: VERSION, action: Action::PreviewInvite { code_or_token: "2222-2222".into() } }, 60_600).unwrap_err();
    assert!(matches!(limited, Error::Busy));
}

#[test]
fn canvas_list_sorts_by_updated_ms_desc_and_name_with_consistent_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path().join("service.sqlite3"), StoreOptions::default(), 100).unwrap();
    pair(&mut store, 1, "Alice");

    let c_old = canvas(1);
    let c_mid_b = canvas(2);
    let c_mid_a = canvas(3);
    let c_new = canvas(4);
    call(&mut store, 1, Action::Create { canvas: c_old, name: "Zulu".into() }, 100);
    call(&mut store, 1, Action::Create { canvas: c_mid_b, name: "beta".into() }, 200);
    call(&mut store, 1, Action::Create { canvas: c_mid_a, name: "Alpha".into() }, 200);
    call(&mut store, 1, Action::Create { canvas: c_new, name: "Gamma".into() }, 300);

    // Append to c_old at t=400 -> becomes most recent.
    let op1 = WorldOp {
        id: OpId::new(&hex(900_001)).unwrap(),
        canvas: c_old,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c_old, 1, 900_001) },
    };
    call(&mut store, 1, Action::Append { operation: op1 }, 400);

    // Paginate limit=2 -> must yield [c_old (400), c_new (300)], then [c_mid_a (200, "Alpha"), c_mid_b (200, "beta")].
    let Response::Canvases { items: page1, next: next1 } = call(&mut store, 1, Action::List { after: None, limit: 2 }, 450) else {
        panic!("expected page1");
    };
    assert_eq!(page1.iter().map(|i| (i.canvas, i.updated_ms)).collect::<Vec<_>>(), vec![(c_old, 400), (c_new, 300)]);
    assert_eq!(next1, Some(c_new));

    let Response::Canvases { items: page2, next: next2 } = call(&mut store, 1, Action::List { after: next1, limit: 2 }, 450) else {
        panic!("expected page2");
    };
    assert_eq!(page2.iter().map(|i| (i.canvas, i.updated_ms)).collect::<Vec<_>>(), vec![(c_mid_a, 200), (c_mid_b, 200)]);
    assert!(next2.is_none());

    // Delete + RestoreOriginal at t=500 -> updates updated_ms to 500.
    call(&mut store, 1, Action::Delete { canvas: c_mid_b, expected_epoch: 1 }, 460);
    let Response::Canvas { info } = call(&mut store, 1, Action::RestoreOriginal { canvas: c_mid_b, expected_epoch: 2 }, 500) else {
        panic!("expected restored");
    };
    assert_eq!(info.updated_ms, 500);

    let Response::Canvases { items: all, .. } = call(&mut store, 1, Action::List { after: None, limit: 10 }, 500) else {
        panic!("expected all");
    };
    assert_eq!(all.iter().map(|i| i.canvas).collect::<Vec<_>>(), vec![c_mid_b, c_old, c_new, c_mid_a]);
}

async fn write_all(stream: &TcpStream, mut data: &[u8]) {
    while !data.is_empty() {
        stream.writable().await.unwrap();
        match stream.try_write(data) {
            Ok(n) => data = &data[n..],
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("write error: {e}"),
        }
    }
}

async fn read_more(stream: &TcpStream, buf: &mut Vec<u8>) -> usize {
    let mut tmp = [0u8; 4096];
    loop {
        stream.readable().await.unwrap();
        match stream.try_read(&mut tmp) {
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                return n;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("read error: {e}"),
        }
    }
}

struct SimpleWs {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl SimpleWs {
    async fn connect(addr: SocketAddr, bearer: &str) -> Self {
        let stream = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /v1/ws HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {bearer}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        write_all(&stream, req.as_bytes()).await;
        let mut buf = Vec::new();
        let end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = tokio::time::timeout(Duration::from_secs(5), read_more(&stream, &mut buf)).await.unwrap();
            assert!(n > 0);
        };
        assert!(String::from_utf8_lossy(&buf[..end]).starts_with("HTTP/1.1 101"));
        let rest = buf.split_off(end);
        Self { stream, buf: rest }
    }

    async fn send_frame(&self, frame: &WsClientFrame) {
        let payload = serde_json::to_vec(frame).unwrap();
        let mut raw = Vec::with_capacity(14 + payload.len());
        raw.push(0x81);
        assert!(payload.len() < 126);
        raw.push(0x80 | (payload.len() as u8));
        let mask = [0x11_u8, 0x22, 0x33, 0x44];
        raw.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            raw.push(b ^ mask[i % 4]);
        }
        write_all(&self.stream, &raw).await;
    }

    async fn recv_frame(&mut self) -> WsServerFrame {
        loop {
            while self.buf.len() < 2 {
                let n = tokio::time::timeout(Duration::from_secs(5), read_more(&self.stream, &mut self.buf)).await.unwrap();
                assert!(n > 0);
            }
            let opcode = self.buf[0] & 0x0f;
            let len = usize::from(self.buf[1] & 0x7f);
            assert!(len < 126);
            while self.buf.len() < 2 + len {
                let n = tokio::time::timeout(Duration::from_secs(5), read_more(&self.stream, &mut self.buf)).await.unwrap();
                assert!(n > 0);
            }
            let payload = self.buf[2..2 + len].to_vec();
            self.buf.drain(..2 + len);
            if opcode == 0x1 {
                return WsServerFrame::decode(&payload).unwrap();
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_426_on_v5_ip_rate_limit_429_and_ws_canvas_members_changed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    {
        let mut store = Store::open(&db_path, StoreOptions::default(), 100).unwrap();
        pair(&mut store, 1, "Alice");
        pair(&mut store, 2, "Bob");
        pair(&mut store, 3, "Carol");
    }
    let service = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap();
    let url = format!("http://{}/v1/canvas", service.address);

    // 1. Wire v5 receives HTTP 426 Upgrade Required.
    let old_req = serde_json::json!({"version": 5, "action": {"kind": "identity"}});
    let v5_resp = http.post(&url).bearer_auth(token(1)).json(&old_req).send().await.unwrap();
    assert_eq!(v5_resp.status(), StatusCode::UPGRADE_REQUIRED);

    // 2. Owner creates canvas, subscribes WS, invites Bob -> Bob accepts via short code -> Owner gets CanvasMembersChanged without revision bump.
    let c = canvas(50);
    let create_resp = http
        .post(&url)
        .bearer_auth(token(1))
        .json(&Request { version: VERSION, action: Action::Create { canvas: c, name: "Live Members".into() } })
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::OK);

    let mut ws1 = SimpleWs::connect(service.address, &token(1)).await;
    ws1.send_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert_eq!(ws1.recv_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });

    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let inv_id = OpId::new(&hex(950_001)).unwrap();
    let inv_resp: Response = http
        .post(&url)
        .bearer_auth(token(1))
        .json(&Request {
            version: VERSION,
            action: Action::Invite { canvas: c, id: inv_id, recipient: owner(2), secret: token(950_001), expires_at_ms: now_ms + 60_000 },
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let Response::Invited { short_code: Some(code), .. } = inv_resp else { panic!("expected short code") };

    let join_resp =
        http.post(&url).bearer_auth(token(2)).json(&Request { version: VERSION, action: Action::AcceptCode { code_or_token: code } }).send().await.unwrap();
    assert_eq!(join_resp.status(), StatusCode::OK);
    let Response::Canvas { info: joined_info } = join_resp.json().await.unwrap() else { panic!("expected Canvas") };
    assert_eq!(joined_info.revision, 0);
    assert_eq!(ws1.recv_frame().await, WsServerFrame::CanvasMembersChanged { canvas: c });

    // Bob leaves -> Owner gets CanvasMembersChanged again, revision remains 0.
    let leave_resp = http.post(&url).bearer_auth(token(2)).json(&Request { version: VERSION, action: Action::Leave { canvas: c } }).send().await.unwrap();
    assert_eq!(leave_resp.status(), StatusCode::OK);
    assert_eq!(ws1.recv_frame().await, WsServerFrame::CanvasMembersChanged { canvas: c });

    // 3. Per-IP rate limit across distinct profiles -> 11th failed invite lookup returns HTTP 429.
    for i in 0..10_u128 {
        let who = if i < 5 { 2 } else { 3 };
        let resp = http
            .post(&url)
            .bearer_auth(token(who))
            .json(&Request { version: VERSION, action: Action::PreviewInvite { code_or_token: "2222-2222".into() } })
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
    let throttled = http
        .post(&url)
        .bearer_auth(token(1))
        .json(&Request { version: VERSION, action: Action::PreviewInvite { code_or_token: "2222-2222".into() } })
        .send()
        .await
        .unwrap();
    assert_eq!(throttled.status(), StatusCode::TOO_MANY_REQUESTS);

    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
}
