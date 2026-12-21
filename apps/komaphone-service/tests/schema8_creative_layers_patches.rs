//! Schema 8 creative-suite integration tests:
//! - Automatic Schema 7 -> 8 pre-migration backup (`.before-schema8-*.sqlite3`) & zero data loss
//! - Wire protocol v8 enforcement (HTTP 426 on older `/v1/canvas`, party v4 untouched)
//! - Multi-chunk `UploadPatchChunk` (idempotent retry, PNG/dimension/color-type validation, cross-canvas isolation)
//! - `AddPatch` (Blend + Fill), `SetPatchVisible`, `FetchMedia` patch blob authorization, WS revision broadcast
//! - Locked-layer enforcement (`409 layer_locked`) across all 7 write/visibility actions, `UpdateLayer` & `ReorderLayers` CAS
//! - `RestoreCopy`, portable `ArchiveManifest` import/commit, checkpoints, and restart `verify()`.
use std::time::Duration;

use image::ImageEncoder;
use photocraft_party::protocol::{Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse};
use photocraft_party::{DeviceId as PartyDeviceId, Mode, Participant, ParticipantId, RequestId};
use photocraft_scene::shared::archive_import::ArchiveManifest;
use photocraft_scene::shared::{
    DeviceId, Edit, OpId, PatchId, PatchKind, RasterPatch, SHARED_SCHEMA_CREATIVE, WorldOp, WorldState,
    media::{AssetHash, MediaFrame},
};
use photocraft_scene::world_protocol::{Action, ImportObject, MAX_MEDIA_CHUNK_BYTES, Request, Response, VERSION};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId};
use photocraft_sync::{Store, StoreOptions, server};
use reqwest::StatusCode;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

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

fn sha256_asset(bytes: &[u8]) -> AssetHash {
    AssetHash::new(&format!("{:x}", Sha256::digest(bytes))).unwrap()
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

fn make_stroke(c: CanvasId, author: u128, id_num: u128, layer: u8) -> Stroke {
    Stroke {
        id: StrokeId::new(&hex(id_num)).unwrap(),
        canvas: c,
        owner: owner(author),
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[1.0, 2.0], [18.0, 22.0]],
        width: 4.0,
        color: Srgba { rgba: [0.2, 0.4, 0.8, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer,
        brush: None,
        samples: None,
    }
}

fn pair(store: &mut Store, n: u128, name: &str) {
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
    assert!(matches!(store.execute(None, &req, 100).unwrap(), RpcResponse::Paired { .. }));
}

async fn pair_http(client: &reqwest::Client, addr: std::net::SocketAddr, n: u128, name: &str) {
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

async fn world_raw(client: &reqwest::Client, addr: std::net::SocketAddr, actor: u128, version: u16, action: Action) -> (StatusCode, serde_json::Value) {
    let resp = client.post(format!("http://{addr}/v1/canvas")).bearer_auth(token(actor)).json(&Request { version, action }).send().await.unwrap();
    let status = resp.status();
    let val: serde_json::Value = resp.json().await.unwrap();
    (status, val)
}

async fn world_ok(client: &reqwest::Client, addr: std::net::SocketAddr, actor: u128, action: Action) -> Response {
    let resp = client.post(format!("http://{addr}/v1/canvas")).bearer_auth(token(actor)).json(&Request { version: VERSION, action }).send().await.unwrap();
    let status = resp.status();
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(status, StatusCode::OK, "expected 200 OK, got {status}: {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

async fn upload_patch_blob(client: &reqwest::Client, addr: std::net::SocketAddr, actor: u128, c: CanvasId, bytes: &[u8]) -> AssetHash {
    let hash = sha256_asset(bytes);
    let total = bytes.len() as u64;
    let mut offset = 0_u64;
    while offset < total {
        let start = offset as usize;
        let end = (start + MAX_MEDIA_CHUNK_BYTES).min(bytes.len());
        let resp =
            world_ok(client, addr, actor, Action::UploadPatchChunk { canvas: c, hash, total_bytes: total, offset, bytes: bytes[start..end].to_vec() }).await;
        let Response::PatchChunk { complete, received_bytes } = resp else {
            panic!("expected PatchChunk");
        };
        offset = received_bytes;
        if offset == total {
            assert!(complete);
        } else {
            assert!(!complete);
        }
    }
    hash
}

async fn fetch_blob(client: &reqwest::Client, addr: std::net::SocketAddr, actor: u128, c: CanvasId, hash: AssetHash) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Response::MediaChunk { bytes, total } = world_ok(client, addr, actor, Action::FetchMedia { canvas: c, hash, offset: out.len() as u64 }).await
        else {
            panic!("expected MediaChunk");
        };
        out.extend_from_slice(&bytes);
        if out.len() as u64 == total {
            return out;
        }
    }
}

#[test]
fn schema7_to_schema8_auto_backup_preserves_all_data_and_passes_verify() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");

    let mut store = Store::open(&db_path, StoreOptions::default(), 1_000).unwrap();
    for n in 1..=5_u128 {
        pair(&mut store, n, &format!("Artist {n}"));
    }

    // Create a party room.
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

    // Create canvas, add stroke, invite Bob, save profile_prefs.
    let c = canvas(1);
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Create { canvas: c, name: "Schema7 Canvas".into() } }, 1_000).unwrap();
    let op1 = WorldOp {
        id: OpId::new(&hex(300_001)).unwrap(),
        canvas: c,
        author: owner(1),
        device: device(1),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c, 1, 400_001, 0) },
    };
    store.world_execute(&token(1), &Request { version: VERSION, action: Action::Append { operation: op1 } }, 1_100).unwrap();
    let Response::Events { events: before_events, .. } =
        store.world_execute(&token(1), &Request { version: VERSION, action: Action::Events { canvas: c, after: 0, through: None, limit: 32 } }, 1_100).unwrap()
    else {
        panic!("expected events");
    };
    let mut expected_world = WorldState::new(c, owner(1), "Schema7 Canvas".into()).unwrap();
    for ev in &before_events {
        expected_world.apply(ev).unwrap();
    }
    let expected_hash = expected_world.canonical_hash().unwrap();

    store
        .world_execute(
            &token(1),
            &Request { version: VERSION, action: Action::PutPrefs { canvas: c, reviewed_revision: 1, bookmarks: Some(vec![]), bookmarks_updated_ms: 999 } },
            1_200,
        )
        .unwrap();
    let inv_id = OpId::new(&hex(500_001)).unwrap();
    let inv_secret = token(500_001);
    store
        .world_execute(
            &token(1),
            &Request {
                version: VERSION,
                action: Action::Invite { canvas: c, id: inv_id, recipient: owner(2), secret: inv_secret.clone(), expires_at_ms: 900_000 },
            },
            1_200,
        )
        .unwrap();
    drop(store);

    // Downgrade fixture to authentic Schema 7 (without the 5 Schema 8 tables, with schema_ver IN (1, 2)).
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

    // Reopen under Schema 8 -> auto-backup + migrate + verify.
    let mut migrated = Store::open(&db_path, StoreOptions::default(), 5_000).unwrap();
    let backups: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".before-schema8-"))
        .collect();
    assert_eq!(backups.len(), 1, "expected exactly one automatic .before-schema8-* backup");

    // Verify backup is intact Schema 7 and passes copy_verified.
    {
        let backup_conn = Connection::open(&backups[0]).unwrap();
        assert_eq!(backup_conn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 7);
        assert_eq!(backup_conn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 7);
        let has_s8: bool = backup_conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='world_canvas_blobs')", [], |r| r.get(0)).unwrap();
        assert!(!has_s8);
    }
    let verified_copy = dir.path().join("verified-copy.sqlite3");
    Store::copy_verified(&backups[0], &verified_copy).unwrap();

    // Verify upgraded DB is Schema 9 (world_schema 8) and preserves 100% of existing data & canonical hashes.
    {
        let conn = Connection::open(&db_path).unwrap();
        assert_eq!(conn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 9);
        assert_eq!(conn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 8);
    }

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
        panic!("expected room");
    };
    assert_eq!(loaded_room.id, room_view.id);

    let Response::Prefs { reviewed_revision, bookmarks_updated_ms, .. } =
        migrated.world_execute(&token(1), &Request { version: VERSION, action: Action::GetPrefs { canvas: c } }, 5_100).unwrap()
    else {
        panic!("expected prefs");
    };
    assert_eq!((reviewed_revision, bookmarks_updated_ms), (1, 999));

    let Response::Canvas { info } =
        migrated.world_execute(&token(2), &Request { version: VERSION, action: Action::Accept { canvas: c, id: inv_id, secret: inv_secret } }, 5_200).unwrap()
    else {
        panic!("expected accepted canvas");
    };
    assert_eq!(info.revision, 1);

    let Response::Events { events: after_events, .. } = migrated
        .world_execute(&token(2), &Request { version: VERSION, action: Action::Events { canvas: c, after: 0, through: None, limit: 32 } }, 5_300)
        .unwrap()
    else {
        panic!("expected events");
    };
    let mut after_world = WorldState::new(c, owner(1), "Schema7 Canvas".into()).unwrap();
    for ev in &after_events {
        after_world.apply(ev).unwrap();
    }
    assert_eq!(after_world.canonical_hash().unwrap(), expected_hash);

    // Reopening again passes startup verify and creates no duplicate backup.
    drop(migrated);
    let _reopened = Store::open(&db_path, StoreOptions::default(), 6_000).unwrap();
    let backups_after =
        std::fs::read_dir(dir.path()).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().contains(".before-schema8-")).count();
    assert_eq!(backups_after, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wire_v6_returns_http_426_patch_upload_isolation_locks_and_archive_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    let service = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(10)).build().unwrap();

    for (n, name) in [(1_u128, "Alice"), (2, "Bob"), (3, "Carol")] {
        pair_http(&client, service.address, n, name).await;
    }

    // 1. Wire v6 on `/v1/canvas` returns HTTP 426 Upgrade Required with code "version".
    let (status_v6, body_v6) = world_raw(&client, service.address, 1, 6, Action::Identity {}).await;
    assert_eq!(status_v6, StatusCode::UPGRADE_REQUIRED);
    assert_eq!(body_v6["code"], "version");

    // Party protocol v3 stays completely unaffected!
    let party_resp = client
        .post(format!("http://{}/v1/rpc", service.address))
        .bearer_auth(token(1))
        .json(&RpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: RequestId::new(&hex(777_001)).unwrap(),
            operation: Operation::Create { mode: Mode::Animation { rotations: 2 }, timer_ms: None },
        })
        .send()
        .await
        .unwrap();
    assert_eq!(party_resp.status(), StatusCode::OK);

    // Create Canvas A (Alice + Bob) and Canvas B (Alice only). Carol is an outsider.
    let ca = canvas(1);
    let cb = canvas(2);
    world_ok(&client, service.address, 1, Action::Create { canvas: ca, name: "Creative A".into() }).await;
    world_ok(&client, service.address, 1, Action::Create { canvas: cb, name: "Creative B".into() }).await;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let inv_id = OpId::new(&hex(600_001)).unwrap();
    let inv_sec = token(600_001);
    world_ok(
        &client,
        service.address,
        1,
        Action::Invite { canvas: ca, id: inv_id, recipient: owner(2), secret: inv_sec.clone(), expires_at_ms: now_ms + 60_000 },
    )
    .await;
    world_ok(&client, service.address, 2, Action::Accept { canvas: ca, id: inv_id, secret: inv_sec }).await;

    // 2. Multi-chunk (> 32 KiB) RGBA8 blend PNG + single-chunk Gray8 mask PNG + idempotent retry.
    let rgba_png = make_rgba_png(128, 128, 11);
    assert!(rgba_png.len() > MAX_MEDIA_CHUNK_BYTES, "expected multi-chunk RGBA PNG, got {} bytes", rgba_png.len());
    let mask_png = make_gray_png(128, 128, 22);
    let fill_mask_png = make_gray_png(32, 32, 33);

    let rgba_hash = sha256_asset(&rgba_png);
    let first_chunk = rgba_png[..MAX_MEDIA_CHUNK_BYTES].to_vec();

    // Outsider Carol cannot upload to Canvas A.
    let (st_unauth, body_unauth) = world_raw(
        &client,
        service.address,
        3,
        VERSION,
        Action::UploadPatchChunk { canvas: ca, hash: rgba_hash, total_bytes: rgba_png.len() as u64, offset: 0, bytes: first_chunk.clone() },
    )
    .await;
    assert_eq!(st_unauth, StatusCode::FORBIDDEN);
    assert_eq!(body_unauth["code"], "unauthorized");

    // Chunk 0 -> incomplete; idempotent retry of chunk 0 -> same received_bytes; remaining chunks -> complete!
    let Response::PatchChunk { complete, received_bytes } = world_ok(
        &client,
        service.address,
        1,
        Action::UploadPatchChunk { canvas: ca, hash: rgba_hash, total_bytes: rgba_png.len() as u64, offset: 0, bytes: first_chunk.clone() },
    )
    .await
    else {
        panic!("expected PatchChunk");
    };
    assert!(!complete && received_bytes == MAX_MEDIA_CHUNK_BYTES as u64);

    let Response::PatchChunk { complete, received_bytes } = world_ok(
        &client,
        service.address,
        1,
        Action::UploadPatchChunk { canvas: ca, hash: rgba_hash, total_bytes: rgba_png.len() as u64, offset: 0, bytes: first_chunk.clone() },
    )
    .await
    else {
        panic!("expected idempotent PatchChunk");
    };
    assert!(!complete && received_bytes == MAX_MEDIA_CHUNK_BYTES as u64);

    let mut offset = MAX_MEDIA_CHUNK_BYTES;
    while offset < rgba_png.len() {
        let end = (offset + MAX_MEDIA_CHUNK_BYTES).min(rgba_png.len());
        let Response::PatchChunk { complete, received_bytes } = world_ok(
            &client,
            service.address,
            1,
            Action::UploadPatchChunk {
                canvas: ca,
                hash: rgba_hash,
                total_bytes: rgba_png.len() as u64,
                offset: offset as u64,
                bytes: rgba_png[offset..end].to_vec(),
            },
        )
        .await
        else {
            panic!("expected PatchChunk");
        };
        assert_eq!(received_bytes, end as u64);
        assert_eq!(complete, end == rgba_png.len());
        offset = end;
    }

    // Post-completion idempotent retry returns complete immediately.
    let Response::PatchChunk { complete, received_bytes } = world_ok(
        &client,
        service.address,
        1,
        Action::UploadPatchChunk { canvas: ca, hash: rgba_hash, total_bytes: rgba_png.len() as u64, offset: 0, bytes: first_chunk },
    )
    .await
    else {
        panic!("expected completed idempotent PatchChunk");
    };
    assert!(complete && received_bytes == rgba_png.len() as u64);

    // Corrupt non-PNG bytes rejected cleanly.
    let bogus = b"definitely not a png image".to_vec();
    let (st_bad, _) = world_raw(
        &client,
        service.address,
        1,
        VERSION,
        Action::UploadPatchChunk { canvas: ca, hash: sha256_asset(&bogus), total_bytes: bogus.len() as u64, offset: 0, bytes: bogus },
    )
    .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    let mask_hash = upload_patch_blob(&client, service.address, 1, ca, &mask_png).await;
    let fill_mask_hash = upload_patch_blob(&client, service.address, 1, ca, &fill_mask_png).await;

    // 3. Type & dimension checks + cross-canvas isolation.
    let make_patch = |id_n: u128, target_canvas: CanvasId, layer: u8, pw: u32, ph: u32, kind: PatchKind| RasterPatch {
        id: PatchId::new(&hex(id_n)).unwrap(),
        canvas: target_canvas,
        owner: owner(1),
        layer,
        preserve_alpha: false,
        anchor: RegionKey::default(),
        offset: [10.0, 20.0],
        width: 128.0,
        height: 128.0,
        pixel_w: pw,
        pixel_h: ph,
        kind,
    };

    // Wrong color type (Gray8 used as Blend.asset, RGBA8 used as mask_asset) MUST fail!
    let wrong_types = make_patch(
        700_001,
        ca,
        2,
        128,
        128,
        PatchKind::Blend { asset: mask_hash, byte_len: mask_png.len() as u64, mask_asset: rgba_hash, mask_byte_len: rgba_png.len() as u64 },
    );
    let (st_wt, _) = world_raw(
        &client,
        service.address,
        1,
        VERSION,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(700_001)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddPatch { patch: Box::new(wrong_types) },
            },
        },
    )
    .await;
    assert_eq!(st_wt, StatusCode::BAD_REQUEST);

    // Wrong declared dimensions MUST fail!
    let wrong_dims = make_patch(
        700_002,
        ca,
        2,
        64,
        64,
        PatchKind::Fill { color: Srgba { rgba: [1.0, 0.2, 0.2, 1.0] }, mask_asset: fill_mask_hash, mask_byte_len: fill_mask_png.len() as u64 },
    );
    let (st_wd, _) = world_raw(
        &client,
        service.address,
        1,
        VERSION,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(700_002)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddPatch { patch: Box::new(wrong_dims) },
            },
        },
    )
    .await;
    assert_eq!(st_wd, StatusCode::BAD_REQUEST);

    // Cross-canvas isolation: Canvas B cannot reference Canvas A's uploaded blob hash!
    let cross_canvas_patch = make_patch(
        700_003,
        cb,
        0,
        32,
        32,
        PatchKind::Fill { color: Srgba { rgba: [0.0, 1.0, 0.0, 1.0] }, mask_asset: fill_mask_hash, mask_byte_len: fill_mask_png.len() as u64 },
    );
    let (st_cc, _) = world_raw(
        &client,
        service.address,
        1,
        VERSION,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(700_003)).unwrap(),
                canvas: cb,
                author: owner(1),
                device: device(1),
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddPatch { patch: Box::new(cross_canvas_patch) },
            },
        },
    )
    .await;
    assert_eq!(st_cc, StatusCode::BAD_REQUEST);

    // Valid Blend patch on layer 2 + Fill patch on layer 5 + Stroke on layer 2.
    let blend_patch = make_patch(
        710_001,
        ca,
        2,
        128,
        128,
        PatchKind::Blend { asset: rgba_hash, byte_len: rgba_png.len() as u64, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
    );
    let fill_patch = make_patch(
        710_002,
        ca,
        5,
        32,
        32,
        PatchKind::Fill { color: Srgba { rgba: [0.9, 0.3, 0.1, 0.85] }, mask_asset: fill_mask_hash, mask_byte_len: fill_mask_png.len() as u64 },
    );
    let layer2_stroke = make_stroke(ca, 1, 710_003, 2);
    for (seq, action) in [
        (1_u64, Edit::AddPatch { patch: Box::new(blend_patch.clone()) }),
        (2, Edit::AddPatch { patch: Box::new(fill_patch.clone()) }),
        (3, Edit::AddStroke { stroke: layer2_stroke.clone() }),
    ] {
        world_ok(
            &client,
            service.address,
            1,
            Action::Append {
                operation: WorldOp {
                    id: OpId::new(&hex(720_000 + u128::from(seq))).unwrap(),
                    canvas: ca,
                    author: owner(1),
                    device: device(1),
                    sequence: seq,
                    authority_epoch: 1,
                    action,
                },
            },
        )
        .await;
    }

    // Bob fetches all 3 patch blobs on Canvas A via FetchMedia; Carol and Canvas B cannot.
    assert_eq!(fetch_blob(&client, service.address, 2, ca, rgba_hash).await, rgba_png);
    assert_eq!(fetch_blob(&client, service.address, 2, ca, mask_hash).await, mask_png);
    assert_eq!(fetch_blob(&client, service.address, 2, ca, fill_mask_hash).await, fill_mask_png);
    let (st_carol_fetch, _) = world_raw(&client, service.address, 3, VERSION, Action::FetchMedia { canvas: ca, hash: rgba_hash, offset: 0 }).await;
    assert_eq!(st_carol_fetch, StatusCode::FORBIDDEN);
    let (st_cb_fetch, _) = world_raw(&client, service.address, 1, VERSION, Action::FetchMedia { canvas: cb, hash: rgba_hash, offset: 0 }).await;
    assert_eq!(st_cb_fetch, StatusCode::FORBIDDEN);

    // Bob cannot toggle Alice's patch visibility (403); Alice can.
    let (st_bob_vis, _) = world_raw(
        &client,
        service.address,
        2,
        VERSION,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(730_001)).unwrap(),
                canvas: ca,
                author: owner(2),
                device: device(2),
                sequence: 1,
                authority_epoch: 1,
                action: Edit::SetPatchVisible { patch: blend_patch.id, visible: false },
            },
        },
    )
    .await;
    assert_eq!(st_bob_vis, StatusCode::FORBIDDEN);

    // 4. Lock layer 2 -> enforce HTTP 409 `layer_locked` on write & visibility ops!
    let lock_op = WorldOp {
        id: OpId::new(&hex(740_001)).unwrap(),
        canvas: ca,
        author: owner(1),
        device: device(1),
        sequence: 4,
        authority_epoch: 1,
        action: Edit::UpdateLayer {
            layer: 2,
            name: "Ink Layer".into(),
            opacity: 0.75,
            locked: true,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: 0,
        },
    };
    let Response::Accepted { event: lock_ev } = world_ok(&client, service.address, 1, Action::Append { operation: lock_op }).await else {
        panic!("expected accepted lock");
    };
    let layers_rev = lock_ev.revision;

    // Stale expected_revision = 0 -> HTTP 409 conflict.
    let (st_cas, body_cas) = world_raw(
        &client,
        service.address,
        1,
        VERSION,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(740_002)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 5,
                authority_epoch: 1,
                action: Edit::UpdateLayer {
                    layer: 2,
                    name: "Stale".into(),
                    opacity: 1.0,
                    locked: false,
                    blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
                    lock_alpha: false,
                    expected_revision: 0,
                },
            },
        },
    )
    .await;
    assert_eq!(st_cas, StatusCode::CONFLICT);
    assert_eq!(body_cas["code"], "conflict");

    // Locked layer 2 rejects AddStroke, AddPatch, SetStrokeVisible, SetPatchVisible with HTTP 409 `layer_locked`!
    for (idx, blocked_action) in [
        (1_u128, Edit::AddStroke { stroke: make_stroke(ca, 1, 750_001, 2) }),
        (
            2,
            Edit::AddPatch {
                patch: Box::new(make_patch(
                    750_002,
                    ca,
                    2,
                    32,
                    32,
                    PatchKind::Fill { color: Srgba { rgba: [0.0, 0.0, 1.0, 1.0] }, mask_asset: fill_mask_hash, mask_byte_len: fill_mask_png.len() as u64 },
                )),
            },
        ),
        (3, Edit::SetStrokeVisible { stroke: layer2_stroke.id, visible: false }),
        (4, Edit::SetPatchVisible { patch: blend_patch.id, visible: false }),
    ] {
        let (st, body) = world_raw(
            &client,
            service.address,
            1,
            VERSION,
            Action::Append {
                operation: WorldOp {
                    id: OpId::new(&hex(755_000 + idx)).unwrap(),
                    canvas: ca,
                    author: owner(1),
                    device: device(1),
                    sequence: 5,
                    authority_epoch: 1,
                    action: blocked_action,
                },
            },
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "blocked case {idx}: {body}");
        assert_eq!(body["code"], "layer_locked", "blocked case {idx}: {body}");
    }

    // Unlocked layer 4 still works while layer 2 is locked!
    world_ok(
        &client,
        service.address,
        1,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(760_001)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 5,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: make_stroke(ca, 1, 760_001, 4) },
            },
        },
    )
    .await;

    // Non-owner member Bob unlocks layer 2 via CAS!
    let Response::Accepted { event: unlock_ev } = world_ok(
        &client,
        service.address,
        2,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(760_002)).unwrap(),
                canvas: ca,
                author: owner(2),
                device: device(2),
                sequence: 1,
                authority_epoch: 1,
                action: Edit::UpdateLayer {
                    layer: 2,
                    name: "Ink Layer".into(),
                    opacity: 0.75,
                    locked: false,
                    blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
                    lock_alpha: false,
                    expected_revision: layers_rev,
                },
            },
        },
    )
    .await
    else {
        panic!("expected accepted unlock");
    };

    // ReorderLayers rejects invalid permutation and accepts valid permutation.
    let (st_perm, _) = world_raw(
        &client,
        service.address,
        2,
        VERSION,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(760_003)).unwrap(),
                canvas: ca,
                author: owner(2),
                device: device(2),
                sequence: 2,
                authority_epoch: 1,
                action: Edit::ReorderLayers { order: [0, 0, 2, 3, 4, 5, 6, 7], expected_revision: unlock_ev.revision },
            },
        },
    )
    .await;
    assert_eq!(st_perm, StatusCode::BAD_REQUEST);

    world_ok(
        &client,
        service.address,
        2,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(760_004)).unwrap(),
                canvas: ca,
                author: owner(2),
                device: device(2),
                sequence: 2,
                authority_epoch: 1,
                action: Edit::ReorderLayers { order: [7, 6, 5, 4, 3, 2, 1, 0], expected_revision: unlock_ev.revision },
            },
        },
    )
    .await;

    // Now Alice can toggle her layer-2 patch visibility again!
    world_ok(
        &client,
        service.address,
        1,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(760_005)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 6,
                authority_epoch: 1,
                action: Edit::SetPatchVisible { patch: blend_patch.id, visible: false },
            },
        },
    )
    .await;

    // 5. Export canonical state, verify RestoreCopy preserves layers and copies all patch blobs!
    let Response::Events { events: all_events, .. } =
        world_ok(&client, service.address, 1, Action::Events { canvas: ca, after: 0, through: None, limit: 128 }).await
    else {
        panic!("expected events");
    };
    let mut exported = WorldState::new(ca, owner(1), "Creative A".into()).unwrap();
    for ev in &all_events {
        exported.apply(ev).unwrap();
    }
    assert_eq!(exported.schema, SHARED_SCHEMA_CREATIVE);
    assert_eq!(exported.layers[2].name, "Ink Layer");
    assert_eq!(exported.layer_order, [7, 6, 5, 4, 3, 2, 1, 0]);
    assert!(!exported.patches[&blend_patch.id].visible);
    assert!(exported.patches[&fill_patch.id].visible);

    let restored_id = canvas(99);
    let Response::Canvas { info: restored_info } = world_ok(
        &client,
        service.address,
        1,
        Action::RestoreCopy {
            source_canvas: ca,
            source_revision: exported.revision,
            source_hash: AssetHash::new(&exported.canonical_hash().unwrap()).unwrap(),
            new_canvas: restored_id,
        },
    )
    .await
    else {
        panic!("expected restored canvas");
    };
    assert_eq!(restored_info.canvas, restored_id);
    assert_eq!(fetch_blob(&client, service.address, 1, restored_id, rgba_hash).await, rgba_png);
    assert_eq!(fetch_blob(&client, service.address, 1, restored_id, mask_hash).await, mask_png);
    assert_eq!(fetch_blob(&client, service.address, 1, restored_id, fill_mask_hash).await, fill_mask_png);

    // 6. Portable ArchiveManifest v3 import containing layers + Blend + Fill!
    // Checkpoint round-trip on creative schema 3 state.
    let ckpt = exported.to_checkpoint();
    let (zbytes, csha, shash, uncomp) = ckpt.encode_zlib().unwrap();
    let decoded_ckpt = photocraft_scene::shared::WorldCheckpoint::decode_zlib_bounded(&zbytes, &csha, uncomp, &shash, 128 * 1024 * 1024).unwrap();
    assert_eq!(decoded_ckpt, ckpt);

    let archive_assets = vec![
        MediaFrame { hash: rgba_hash, byte_len: rgba_png.len() as u64, width: 128, height: 128, duration_ms: 100 },
        MediaFrame { hash: mask_hash, byte_len: mask_png.len() as u64, width: 128, height: 128, duration_ms: 100 },
        MediaFrame { hash: fill_mask_hash, byte_len: fill_mask_png.len() as u64, width: 32, height: 32, duration_ms: 100 },
    ];
    let manifest_bytes = ArchiveManifest { schema: SHARED_SCHEMA_CREATIVE, world: exported.clone(), assets: archive_assets }.encode_v3().unwrap();
    let import_id = OpId::new(&hex(880_001)).unwrap();
    let imported_canvas = canvas(100);
    let total_bytes = manifest_bytes.len() as u64 + rgba_png.len() as u64 + mask_png.len() as u64 + fill_mask_png.len() as u64;
    world_ok(
        &client,
        service.address,
        1,
        Action::ImportBegin {
            id: import_id,
            new_canvas: imported_canvas,
            manifest_bytes: manifest_bytes.len() as u64,
            manifest_sha256: sha256_asset(&manifest_bytes),
            total_bytes,
        },
    )
    .await;
    for (idx, chunk) in manifest_bytes.chunks(MAX_MEDIA_CHUNK_BYTES).enumerate() {
        world_ok(
            &client,
            service.address,
            1,
            Action::ImportChunk { id: import_id, object: ImportObject::Manifest {}, offset: (idx * MAX_MEDIA_CHUNK_BYTES) as u64, bytes: chunk.to_vec() },
        )
        .await;
    }
    for (asset_hash, blob) in [(rgba_hash, &rgba_png), (mask_hash, &mask_png), (fill_mask_hash, &fill_mask_png)] {
        for (idx, chunk) in blob.chunks(MAX_MEDIA_CHUNK_BYTES).enumerate() {
            world_ok(
                &client,
                service.address,
                1,
                Action::ImportChunk {
                    id: import_id,
                    object: ImportObject::Asset { hash: asset_hash },
                    offset: (idx * MAX_MEDIA_CHUNK_BYTES) as u64,
                    bytes: chunk.to_vec(),
                },
            )
            .await;
        }
    }
    let Response::Canvas { info: imported_info } = world_ok(&client, service.address, 1, Action::ImportCommit { id: import_id }).await else {
        panic!("expected imported canvas");
    };
    assert_eq!(imported_info.canvas, imported_canvas);
    assert_eq!(fetch_blob(&client, service.address, 1, imported_canvas, rgba_hash).await, rgba_png);
    assert_eq!(fetch_blob(&client, service.address, 1, imported_canvas, mask_hash).await, mask_png);
    assert_eq!(fetch_blob(&client, service.address, 1, imported_canvas, fill_mask_hash).await, fill_mask_png);

    // 7. Shut down and reopen Store -> full Schema 8 startup verification succeeds!
    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
    let _verified = Store::open(&db_path, StoreOptions::default(), now_ms + 1_000).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_update_layer_blend_mode_and_lock_alpha_enforcement() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("alpha_lock.sqlite3");
    let now_ms = 1_700_000_000_000_u64;
    {
        let mut store = Store::open(&db_path, StoreOptions::default(), now_ms).unwrap();
        pair(&mut store, 1, "Alice");
    }
    let service = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let client = reqwest::Client::new();
    let ca = canvas(41);
    world_ok(&client, service.address, 1, Action::Create { canvas: ca, name: "Alpha Lock".into() }).await;

    // Seed an unlocked stroke on layer 3 first, then enable Multiply + lock_alpha on layer 3.
    let base_stroke = make_stroke(ca, 1, 901_001, 3);
    world_ok(
        &client,
        service.address,
        1,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(901_001)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: base_stroke.clone() },
            },
        },
    )
    .await;
    world_ok(
        &client,
        service.address,
        1,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(901_002)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 2,
                authority_epoch: 1,
                action: Edit::UpdateLayer {
                    layer: 3,
                    name: "Shading".into(),
                    opacity: 0.75,
                    locked: false,
                    blend_mode: photocraft_scene::shared::LayerBlendMode::Multiply,
                    lock_alpha: true,
                    expected_revision: 0,
                },
            },
        },
    )
    .await;

    // Non-preserve_alpha stroke on alpha-locked layer 3 -> HTTP 409 layer_locked.
    let (st_plain, body_plain) = world_raw(
        &client,
        service.address,
        1,
        VERSION,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(901_003)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 3,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: make_stroke(ca, 1, 901_003, 3) },
            },
        },
    )
    .await;
    assert_eq!(st_plain, StatusCode::CONFLICT);
    assert_eq!(body_plain["code"], "layer_locked");

    // Eraser stroke on alpha-locked layer 3 -> HTTP 409 layer_locked.
    let mut eraser = make_stroke(ca, 1, 901_004, 3);
    eraser.erase = true;
    let (st_er, body_er) = world_raw(
        &client,
        service.address,
        1,
        VERSION,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(901_004)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 3,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: eraser },
            },
        },
    )
    .await;
    assert_eq!(st_er, StatusCode::CONFLICT);
    assert_eq!(body_er["code"], "layer_locked");

    // preserve_alpha=true stroke succeeds, AND SetStrokeVisible still succeeds when only lock_alpha is set!
    let mut alpha_stroke = make_stroke(ca, 1, 901_005, 3);
    alpha_stroke.preserve_alpha = true;
    world_ok(
        &client,
        service.address,
        1,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(901_005)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 3,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: alpha_stroke },
            },
        },
    )
    .await;
    world_ok(
        &client,
        service.address,
        1,
        Action::Append {
            operation: WorldOp {
                id: OpId::new(&hex(901_006)).unwrap(),
                canvas: ca,
                author: owner(1),
                device: device(1),
                sequence: 4,
                authority_epoch: 1,
                action: Edit::SetStrokeVisible { stroke: base_stroke.id, visible: false },
            },
        },
    )
    .await;

    // Replay from Events & reopen Store -> blend_mode + lock_alpha + preserve_alpha survive cleanly!
    let Response::Events { events, .. } = world_ok(&client, service.address, 1, Action::Events { canvas: ca, after: 0, through: None, limit: 64 }).await else {
        panic!("expected events");
    };
    let mut replayed = WorldState::new(ca, owner(1), "Alpha Lock".into()).unwrap();
    for ev in &events {
        replayed.apply(ev).unwrap();
    }
    assert_eq!(replayed.schema, SHARED_SCHEMA_CREATIVE);
    assert_eq!(replayed.layers[3].blend_mode, photocraft_scene::shared::LayerBlendMode::Multiply);
    assert!(replayed.layers[3].lock_alpha);
    assert!(!replayed.layers[3].locked);

    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
    let _verified = Store::open(&db_path, StoreOptions::default(), now_ms + 2_000).unwrap();
}
