//! Batch 7 #2 (local username + password login & admin-issued password reset)
//! and #3 (`PEER_TTL_MS = 6_000`) end-to-end integration tests.
use photocraft_party::protocol::{Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse};
use photocraft_party::{DeviceId, Mode, Participant, ParticipantId, RequestId};
use photocraft_room_client::hosted_auth::{self, Client as AuthClient, GOOGLE_CLIENT_ID, LocalLoginOptions, LocalRegisterOptions, LocalResetOptions};
use photocraft_scene::shared::{DeviceId as SceneDeviceId, Edit, OpId, WorldOp};
use photocraft_scene::world_protocol::{Action, Request as WorldRequest, Response as WorldResponse, VERSION as WORLD_VERSION};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId};
use photocraft_sync::identity::google::GoogleVerifier;
use photocraft_sync::identity::local::{LOCAL_ISSUER, LocalAuthRates};
use photocraft_sync::identity::wire::Request as AuthWireRequest;
use photocraft_sync::{Store, StoreOptions, server, ws};
use reqwest::StatusCode;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn hex32(n: u128) -> String {
    format!("{n:032x}")
}
fn hex64(n: u128) -> String {
    format!("{n:064x}")
}
fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex32(n)).unwrap()
}
fn req_id(n: u128) -> RequestId {
    RequestId::new(&hex32(n)).unwrap()
}
fn sync_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_photocraft-sync"))
}
fn now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap()
}
fn run_content_receipt(db_path: &Path) -> Value {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
    let script = repo_root.join("scripts/komaphone/k65-deploy/content-receipt.py");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let out = Command::new(python).arg(&script).arg("--database").arg(db_path).output().unwrap();
    assert!(
        out.status.success(),
        "content-receipt.py failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn assert_local_subjects_and_no_raw_secrets(path: &Path, alice: ParticipantId, bob: ParticipantId, secrets: &[&str]) {
    let conn = Connection::open(path).unwrap();
    let (sub_a, stored_user, disp_user, hash_a): (String, String, String, String) = conn
        .query_row(
            "SELECT ia.subject, lc.username, lc.username_display, lc.password_hash \
             FROM local_credentials lc JOIN identity_accounts ia ON ia.profile = lc.profile \
             WHERE lc.profile = ?1 AND ia.issuer = ?2",
            rusqlite::params![alice.as_str(), LOCAL_ISSUER],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    let sub_b: String = conn
        .query_row("SELECT subject FROM identity_accounts WHERE profile = ?1 AND issuer = ?2", rusqlite::params![bob.as_str(), LOCAL_ISSUER], |r| r.get(0))
        .unwrap();
    assert_eq!(sub_a.len(), 64);
    assert!(sub_a.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert_ne!(sub_a, sub_b);
    assert_ne!(sub_a, stored_user);
    assert_ne!(sub_a, alice.as_str());
    assert_eq!(stored_user, "alice_01");
    assert_eq!(disp_user, "Alice_01");
    assert!(hash_a.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
    let g_count: i64 = conn.query_row("SELECT count(*) FROM identity_accounts WHERE issuer='https://accounts.google.com'", [], |r| r.get(0)).unwrap();
    assert_eq!(g_count, 1);
    drop(conn);
    let raw_db = std::fs::read(path).unwrap();
    for secret in secrets {
        assert!(!raw_db.windows(secret.len()).any(|w| w == secret.as_bytes()), "raw secret persisted in SQLite");
    }
}

fn assert_local_login_and_revocation(path: &Path, expected: photocraft_sync::identity::AuthContext, pw: &str, proof1: &str) -> Store {
    let mut store = Store::open(path, StoreOptions { hosted: true, ..Default::default() }, 200).unwrap();
    let s1_re = store.identity_local_login("ALICE_01", pw, dev(1), proof1, 200).unwrap();
    assert_eq!(s1_re.context, expected);
    assert!(store.identity_local_login("alice_01", pw, dev(1), &hex64(888), 200).is_err());
    let s1_dev2 = store.identity_local_login("alice_01", pw, dev(3), &hex64(3), 200).unwrap();
    assert_eq!(s1_dev2.context.profile, expected.profile);
    assert_eq!(s1_dev2.context.device, dev(3));
    assert!(store.identity_local_login("alice_01", "wrong-password-1234", dev(1), proof1, 200).is_err());
    assert!(store.identity_local_login("nonexistent", pw, dev(1), proof1, 200).is_err());
    store.identity_revoke_profile(expected.profile).unwrap();
    assert!(store.identity_authenticate(s1_re.token(), 200).is_err());
    assert!(store.identity_local_login("alice_01", pw, dev(1), proof1, 200).is_err());
    assert!(store.identity_create_password_reset("alice_01", 60_000, 200).is_err());
    store.identity_admit_profile(expected.profile).unwrap();
    assert!(store.identity_authenticate(s1_re.token(), 200).is_err(), "old revoked session must stay revoked");
    assert!(store.identity_local_login("alice_01", pw, dev(1), proof1, 200).is_ok());
    store
}

#[test]
fn local_registration_login_admission_gating_and_google_coexistence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("service.sqlite3");
    let mut store = Store::open(&path, StoreOptions { hosted: true, ..Default::default() }, 100).unwrap();

    // Seed a Google-backed profile directly to verify coexistence & isolation.
    let google_profile = ParticipantId::new(&hex32(900)).unwrap();
    let google_adm = store.identity_create_admission(60_000, 100).unwrap();
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute("INSERT INTO identity_profiles(profile) VALUES(?1)", [google_profile.as_str()]).unwrap();
        conn.execute("INSERT INTO hosted_profiles(profile,label) VALUES(?1,'Google User')", [google_profile.as_str()]).unwrap();
        conn.execute(
            "INSERT INTO identity_accounts(issuer,subject,profile) VALUES('https://accounts.google.com','google-sub-900',?1)",
            [google_profile.as_str()],
        )
        .unwrap();
    }

    let pw = "correct-horse-battery-staple";
    let proof1 = hex64(1);
    // Invalid admission is rejected.
    assert!(store.identity_local_register("Alice", pw, dev(1), &proof1, &hex64(9999), "Alice", 100).is_err());
    // Expired admission is rejected.
    let expired_adm = store.identity_create_admission(50, 100).unwrap();
    assert!(store.identity_local_register("Alice", pw, dev(1), &proof1, &expired_adm, "Alice", 150).is_err());
    // Legacy pairing proof cannot bypass single-use admission.
    assert!(store.identity_local_register("Alice", pw, dev(1), &proof1, &proof1, "Alice", 100).is_err());

    // Valid admission creates a local profile under `urn:komaphone:local` with opaque random subject.
    let adm_alice = store.identity_create_admission(60_000, 100).unwrap();
    let s1 = store.identity_local_register("  Alice_01 ", pw, dev(1), &proof1, &adm_alice, "Alice", 100).unwrap();
    assert_eq!(s1.device_credential(), proof1);
    assert_ne!(s1.context.profile, google_profile);
    assert_eq!(store.identity_authenticate(s1.token(), 100).unwrap(), s1.context);

    // Reusing Alice's admission fails.
    assert!(store.identity_local_register("bob", pw, dev(2), &hex64(2), &adm_alice, "Bob", 100).is_err());

    // Duplicate normalized username fails with Conflict WITHOUT consuming Bob's admission!
    let adm_bob = store.identity_create_admission(60_000, 100).unwrap();
    let dup = store.identity_local_register("ALICE_01", pw, dev(2), &hex64(2), &adm_bob, "Bob", 100).unwrap_err();
    assert!(matches!(dup, photocraft_sync::Error::Domain(photocraft_party::Error::Conflict)));

    // Device collision fails WITHOUT consuming Bob's admission!
    assert!(store.identity_local_register("bob", pw, dev(1), &hex64(2), &adm_bob, "Bob", 100).is_err());

    // Bob's admission is still valid and enrolls cleanly with a distinct opaque subject.
    let sb = store.identity_local_register("bob", pw, dev(2), &hex64(2), &adm_bob, "Bob", 100).unwrap();
    assert_ne!(sb.context.profile, s1.context.profile);

    // Verify `identity_accounts` issuer & stable opaque subjects and zero plaintext secrets on disk.
    drop(store);
    assert_local_subjects_and_no_raw_secrets(
        &path,
        s1.context.profile,
        sb.context.profile,
        &[pw, s1.token(), sb.token(), &proof1, &adm_alice, &adm_bob, &google_adm],
    );
    let mut store = assert_local_login_and_revocation(&path, s1.context, pw, &proof1);

    // Admin password reset rejects Google-only profile and unknown user.
    assert!(store.identity_create_password_reset(google_profile.as_str(), 60_000, 200).is_err());
    assert!(store.identity_create_password_reset("nobody", 60_000, 200).is_err());
}

#[test]
fn admin_password_reset_cli_redeem_revokes_sessions_and_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    let now = now_ms();
    let mut store = Store::open(&db_path, StoreOptions { hosted: true, ..Default::default() }, now).unwrap();
    let adm = store.identity_create_admission(60_000, now).unwrap();
    let old_pw = "old-password-very-secure-1";
    let new_pw = "new-password-very-secure-2";
    let s1 = store.identity_local_register("alice", old_pw, dev(1), &hex64(1), &adm, "Alice", now).unwrap();
    let s2 = store.identity_local_login("alice", old_pw, dev(2), &hex64(2), now).unwrap();

    // Seed a party room and a shared canvas with a stroke owned by Alice.
    let RpcResponse::Room { view, .. } = store
        .execute(
            Some(s1.token()),
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: req_id(10),
                operation: Operation::Create { mode: Mode::Animation { rotations: 1 }, timer_ms: None },
            },
            now,
        )
        .unwrap()
    else {
        panic!("room")
    };
    let canvas = CanvasId::new(&hex32(50)).unwrap();
    store.world_execute(s1.token(), &WorldRequest { version: WORLD_VERSION, action: Action::Create { canvas, name: "Alice World".into() } }, now).unwrap();
    let stroke = Stroke {
        id: StrokeId::new(&hex32(51)).unwrap(),
        canvas,
        owner: OwnerId::new(s1.context.profile.as_str()).unwrap(),
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0], [10.0, 10.0]],
        width: 2.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    };
    let op = WorldOp {
        id: OpId::new(&hex32(52)).unwrap(),
        canvas,
        author: OwnerId::new(s1.context.profile.as_str()).unwrap(),
        device: SceneDeviceId::new(dev(1).as_str()).unwrap(),
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke },
    };
    store.world_execute(s1.token(), &WorldRequest { version: WORLD_VERSION, action: Action::Append { operation: op } }, now).unwrap();
    // Seed a Google-only profile to prove CLI rejects it.
    let google_pid = hex32(777);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("INSERT INTO identity_profiles(profile) VALUES(?1)", [&google_pid]).unwrap();
        conn.execute("INSERT INTO hosted_profiles(profile,label) VALUES(?1,'G')", [&google_pid]).unwrap();
        conn.execute("INSERT INTO identity_accounts(issuer,subject,profile) VALUES('https://accounts.google.com','gsub',?1)", [&google_pid]).unwrap();
    }
    drop(store);

    // Authority lock blocks CLI password reset.
    let lock = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.path().join("service.lock")).unwrap();
    lock.try_lock().unwrap();
    let locked = sync_bin().arg("--data-dir").arg(dir.path()).args(["--create-password-reset", "alice"]).output().unwrap();
    assert!(!locked.status.success());
    assert!(locked.stdout.is_empty());
    drop(lock);

    // Invalid reset hours & Google-only target rejected.
    for bad in [
        vec!["--create-password-reset", "alice", "--reset-hours", "0"],
        vec!["--create-password-reset", "alice", "--reset-hours", "25"],
        vec!["--create-password-reset", &google_pid],
    ] {
        let out = sync_bin().arg("--data-dir").arg(dir.path()).args(bad).output().unwrap();
        assert!(!out.status.success());
    }

    // Mint first token via CLI (case-insensitive username), then second token via profile ID -> first is revoked!
    let out1 = sync_bin().arg("--data-dir").arg(dir.path()).args(["--create-password-reset", "ALICE", "--reset-hours", "2"]).output().unwrap();
    assert!(out1.status.success(), "{}", String::from_utf8_lossy(&out1.stderr));
    let j1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    let tok1 = j1["reset_token"].as_str().unwrap().to_owned();
    assert_eq!(j1["username"], "alice");
    assert_eq!(j1["profile"], s1.context.profile.as_str());

    let out2 =
        sync_bin().arg("--data-dir").arg(dir.path()).args(["--create-password-reset", s1.context.profile.as_str(), "--reset-hours", "1"]).output().unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let j2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    let tok2 = j2["reset_token"].as_str().unwrap().to_owned();
    let exp2 = j2["expires_at_ms"].as_u64().unwrap();
    assert_ne!(tok1, tok2);

    // Raw reset tokens are never stored in SQLite.
    let raw = std::fs::read(&db_path).unwrap();
    assert!(!raw.windows(tok1.len()).any(|w| w == tok1.as_bytes()));
    assert!(!raw.windows(tok2.len()).any(|w| w == tok2.as_bytes()));

    let mut store = Store::open(&db_path, StoreOptions { hosted: true, ..Default::default() }, now + 1_000).unwrap();
    // Superseded tok1, wrong username, and expired time are rejected.
    assert!(store.identity_local_reset_password("alice", &tok1, new_pw, now + 1_000).is_err());
    assert!(store.identity_local_reset_password("bob", &tok2, new_pw, now + 1_000).is_err());
    assert!(store.identity_local_reset_password("alice", &tok2, new_pw, exp2).is_err());

    // Valid redeem rotates hash, revokes ALL prior sessions, and consumes tok2 (single-use).
    let reset_profile = store.identity_local_reset_password("ALICE", &tok2, new_pw, now + 1_000).unwrap();
    assert_eq!(reset_profile, s1.context.profile);
    assert!(store.identity_local_reset_password("alice", &tok2, "another-password-1234", now + 1_001).is_err());
    assert!(store.identity_authenticate(s1.token(), now + 1_001).is_err());
    assert!(store.identity_authenticate(s2.token(), now + 1_001).is_err());
    assert!(store.identity_local_login("alice", old_pw, dev(1), &hex64(1), now + 1_001).is_err());

    // Sign in with new password reuses device 1 and sees preserved room & canvas!
    let s3 = store.identity_local_login("alice", new_pw, dev(1), &hex64(1), now + 1_002).unwrap();
    assert_eq!(s3.context, s1.context);
    let RpcResponse::Room { view: polled, .. } = store
        .execute(
            Some(s3.token()),
            &RpcRequest { protocol_version: PROTOCOL_VERSION, request_id: req_id(11), operation: Operation::Poll { room: view.id, after_revision: 0 } },
            now + 1_002,
        )
        .unwrap()
    else {
        panic!("room poll")
    };
    assert_eq!(polled.id, view.id);
    let WorldResponse::Canvas { info } =
        store.world_execute(s3.token(), &WorldRequest { version: WORLD_VERSION, action: Action::Info { canvas } }, now + 1_002).unwrap()
    else {
        panic!("canvas info")
    };
    assert_eq!(info.revision, 1);

    // Restore quarantine revokes any pending reset token.
    let pending = store.identity_create_password_reset("alice", 60_000, now + 2_000).unwrap();
    store.identity_invalidate_restored_access().unwrap();
    store.identity_admit_profile(s1.context.profile).unwrap();
    assert!(store.identity_local_reset_password("alice", pending.token(), "third-password-12345", now + 2_001).is_err());
}

#[tokio::test]
async fn http_local_auth_config_rate_limit_ws_kick_and_room_client_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    let now = now_ms();
    let mut store = Store::open(&db_path, StoreOptions { hosted: true, ..Default::default() }, now).unwrap();
    let admission = store.identity_create_admission(3_600_000, now).unwrap();
    drop(store);

    let google = GoogleVerifier::new(GOOGLE_CLIENT_ID).unwrap();
    let service = server::spawn_hosted("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default(), google).await.unwrap();
    let endpoint = format!("http://{}", service.address);

    // `/v1/auth/config` exposes additive `local_password_enabled: true` with `no-store`.
    let http = reqwest::Client::new();
    let cfg_resp = http.get(format!("{endpoint}/v1/auth/config")).send().await.unwrap();
    assert_eq!(cfg_resp.status(), StatusCode::OK);
    assert_eq!(cfg_resp.headers()["cache-control"], "no-store");
    let cfg_json: Value = cfg_resp.json().await.unwrap();
    assert_eq!(cfg_json["protocol_version"], 1);
    assert_eq!(cfg_json["hosted"], true);
    assert_eq!(cfg_json["client_id"], GOOGLE_CLIENT_ID);
    assert_eq!(cfg_json["local_password_enabled"], true);

    // `hosted_auth::Client::new(None)` works end-to-end without `google-desktop-client.json`!
    let ep_clone = endpoint.clone();
    let adm_clone = admission.clone();
    let session = tokio::task::spawn_blocking(move || {
        let client = AuthClient::new(None).unwrap();
        let cfg = client.configuration(&ep_clone).unwrap();
        assert!(cfg.local_password_enabled);
        let cancel = AtomicBool::new(false);
        let reg = client
            .local_register(
                LocalRegisterOptions {
                    endpoint: ep_clone.clone(),
                    device: dev(1),
                    device_proof: hex64(1),
                    username: "Cara_Draw".into(),
                    password: "cara-initial-passphrase".into(),
                    admission: adm_clone,
                    label: "Cara".into(),
                },
                &cancel,
            )
            .unwrap();
        let logged = client
            .local_sign_in(
                LocalLoginOptions {
                    endpoint: ep_clone,
                    device: dev(1),
                    device_proof: hex64(1),
                    username: "cara_draw".into(),
                    password: "cara-initial-passphrase".into(),
                },
                &cancel,
            )
            .unwrap();
        assert_eq!(logged.profile, reg.profile);
        logged
    })
    .await
    .unwrap();

    // Unknown user and wrong password return identical HTTP status & JSON fault body.
    let wrong_pw = http
        .post(format!("{endpoint}/v1/auth"))
        .header("x-forwarded-for", "198.51.100.1")
        .json(&json!({"action":"local_login","username":"cara_draw","password":"wrong-passphrase-123","device":hex32(1),"device_proof":hex64(1)}))
        .send()
        .await
        .unwrap();
    let wrong_status = wrong_pw.status();
    let wrong_body: Value = wrong_pw.json().await.unwrap();
    let unknown = http
        .post(format!("{endpoint}/v1/auth"))
        .header("x-forwarded-for", "198.51.100.2")
        .json(&json!({"action":"local_login","username":"no_such_user","password":"wrong-passphrase-123","device":hex32(1),"device_proof":hex64(1)}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_status, StatusCode::FORBIDDEN);
    assert_eq!(unknown.status(), wrong_status);
    assert_eq!(unknown.json::<Value>().await.unwrap(), wrong_body);

    // Rate-limit backoff triggers HTTP 429 on repeated failed logins for the same username.
    for _ in 0..4 {
        let r = http
            .post(format!("{endpoint}/v1/auth"))
            .header("x-forwarded-for", "198.51.100.3")
            .json(&json!({"action":"local_login","username":"cara_draw","password":"wrong-passphrase-123","device":hex32(1),"device_proof":hex64(1)}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }
    let throttled = http
        .post(format!("{endpoint}/v1/auth"))
        .header("x-forwarded-for", "198.51.100.4")
        .json(&json!({"action":"local_login","username":"cara_draw","password":"cara-initial-passphrase","device":hex32(1),"device_proof":hex64(1)}))
        .send()
        .await
        .unwrap();
    assert_eq!(throttled.status(), StatusCode::TOO_MANY_REQUESTS);

    // Connect a raw WebSocket with Cara's session, then restart & test password reset via CLI + HTTP WS kick.
    service.shutdown().await.unwrap();
    let reset_out = sync_bin().arg("--data-dir").arg(dir.path()).args(["--create-password-reset", "cara_draw"]).output().unwrap();
    assert!(reset_out.status.success());
    let reset_tok = serde_json::from_slice::<Value>(&reset_out.stdout).unwrap()["reset_token"].as_str().unwrap().to_owned();

    let service =
        server::spawn_hosted("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default(), GoogleVerifier::new(GOOGLE_CLIENT_ID).unwrap()).await.unwrap();
    let endpoint = format!("http://{}", service.address);
    let mut ws_stream = tokio::net::TcpStream::connect(service.address).await.unwrap();
    let upgrade = format!(
        "GET /v1/ws HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nAuthorization: Bearer {}\r\n\r\n",
        service.address, session.token
    );
    ws_stream.write_all(upgrade.as_bytes()).await.unwrap();
    let mut hdr = [0u8; 512];
    let n = ws_stream.read(&mut hdr).await.unwrap();
    assert!(String::from_utf8_lossy(&hdr[..n]).starts_with("HTTP/1.1 101"));

    // Redeem reset via `hosted_auth::Client::local_reset_password` -> kicks WS and revokes old session!
    let ep_clone = endpoint.clone();
    let rtok = reset_tok.clone();
    tokio::task::spawn_blocking(move || {
        let client = AuthClient::new(None).unwrap();
        let cancel = AtomicBool::new(false);
        client
            .local_reset_password(
                LocalResetOptions {
                    endpoint: ep_clone.clone(),
                    username: "cara_draw".into(),
                    reset_token: rtok,
                    new_password: "cara-rotated-passphrase".into(),
                },
                &cancel,
            )
            .unwrap();
        client
            .local_sign_in(
                LocalLoginOptions {
                    endpoint: ep_clone,
                    device: dev(1),
                    device_proof: hex64(1),
                    username: "cara_draw".into(),
                    password: "cara-rotated-passphrase".into(),
                },
                &cancel,
            )
            .unwrap()
    })
    .await
    .unwrap();

    // Old WS connection receives kick/close frame instead of staying silently open.
    let mut tail = [0u8; 512];
    let k = tokio::time::timeout(std::time::Duration::from_secs(3), ws_stream.read(&mut tail)).await.unwrap().unwrap();
    assert!(k == 0 || String::from_utf8_lossy(&tail[..k]).contains("revoked") || tail[0] == 0x88);
    // Old session HTTP RPC fails with 401.
    let old_rpc = http
        .post(format!("{endpoint}/v1/rpc"))
        .bearer_auth(&session.token)
        .json(&RpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: req_id(1),
            operation: Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None },
        })
        .send()
        .await
        .unwrap();
    assert_eq!(old_rpc.status(), StatusCode::UNAUTHORIZED);
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn schema8_to_schema9_migration_backup_receipt_rollback_and_426() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("service.sqlite3");
    let now = 1_000;
    {
        let mut store = Store::open(&db_path, StoreOptions::default(), now).unwrap();
        let tok = hex64(1);
        store
            .execute(
                None,
                &RpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: req_id(1),
                    operation: Operation::Pair {
                        participant: Participant { id: ParticipantId::new(&hex32(1)).unwrap(), device: dev(1), display_name: "Alice".into() },
                        credential: tok.clone(),
                    },
                },
                now,
            )
            .unwrap();
        store
            .execute(
                Some(&tok),
                &RpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: req_id(2),
                    operation: Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None },
                },
                now,
            )
            .unwrap();
        let canvas = CanvasId::new(&hex32(99)).unwrap();
        store.world_execute(&tok, &WorldRequest { version: WORLD_VERSION, action: Action::Create { canvas, name: "Pre-S9".into() } }, now).unwrap();
    }
    // Downgrade to authentic Schema 8.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE local_password_resets; DROP TABLE local_credentials; PRAGMA user_version=8;").unwrap();
    }
    let s8_baseline = run_content_receipt(&db_path);
    assert_eq!(s8_baseline["tables"].as_object().unwrap().len(), 22);

    // Reopen -> creates verified `.before-schema9-<UTC>.sqlite3` backup and migrates to Schema 9.
    {
        let _store = Store::open(&db_path, StoreOptions::default(), 2_000).unwrap();
    }
    let backups: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".before-schema9-"))
        .collect();
    assert_eq!(backups.len(), 1);
    {
        let bconn = Connection::open(&backups[0]).unwrap();
        assert_eq!(bconn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 8);
        assert_eq!(bconn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 8);
        let conn = Connection::open(&db_path).unwrap();
        assert_eq!(conn.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0)).unwrap(), 9);
        assert_eq!(conn.query_row::<u32, _, _>("SELECT version FROM world_schema", [], |r| r.get(0)).unwrap(), 8);
    }
    let backup_receipt = run_content_receipt(&backups[0]);
    let s9_receipt = run_content_receipt(&db_path);
    assert_eq!(s9_receipt["tables"].as_object().unwrap().len(), 24);
    for (table, expected) in backup_receipt["tables"].as_object().unwrap() {
        assert_eq!(s9_receipt["tables"].get(table), Some(expected), "Schema 8->9 altered `{table}`");
    }

    // Reopening migrated Schema 9 DB must NOT create a second backup.
    {
        let _store = Store::open(&db_path, StoreOptions::default(), 3_000).unwrap();
    }
    let backup_count =
        std::fs::read_dir(dir.path()).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().contains(".before-schema9-")).count();
    assert_eq!(backup_count, 1);

    // Rollback drill matches `.before-schema9-*` baseline bit-for-bit.
    let rollback = dir.path().join("rollback-s8.sqlite3");
    Store::copy_verified(&backups[0], &rollback).unwrap();
    assert_eq!(run_content_receipt(&rollback), backup_receipt);

    // Older wire protocols still return HTTP 426 Upgrade Required.
    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), &db_path, StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::new();
    let old_party = http
        .post(format!("http://{}/v1/rpc", svc.address))
        .bearer_auth(hex64(1))
        .json(&json!({"protocol_version":3,"request_id":hex32(77),"operation":{"kind":"disconnect","room":hex32(1)}}))
        .send()
        .await
        .unwrap();
    assert_eq!(old_party.status(), StatusCode::UPGRADE_REQUIRED);
    let old_world = http
        .post(format!("http://{}/v1/canvas", svc.address))
        .bearer_auth(hex64(1))
        .json(&json!({"version":6,"action":{"kind":"identity"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(old_world.status(), StatusCode::UPGRADE_REQUIRED);
    svc.shutdown().await.unwrap();

    // Future schema 10 is rejected cleanly.
    let future = dir.path().join("future-s10.sqlite3");
    Store::copy_verified(&db_path, &future).unwrap();
    {
        let conn = Connection::open(&future).unwrap();
        conn.pragma_update(None, "user_version", 10).unwrap();
    }
    assert!(matches!(Store::open(&future, StoreOptions::default(), 4_000), Err(photocraft_sync::Error::Schema)));
}

#[test]
fn secret_redaction_and_peer_ttl_constants() {
    assert_eq!(ws::PEER_TTL_MS, 6_000);
    let pw = "secret-password-marker-xyz";
    let tok = hex64(42);
    let reg = AuthWireRequest::LocalRegister {
        username: "secret_user".into(),
        password: pw.into(),
        device: dev(1),
        device_proof: tok.clone(),
        admission: tok.clone(),
        label: "Alice".into(),
    };
    let login = AuthWireRequest::LocalLogin { username: "secret_user".into(), password: pw.into(), device: dev(1), device_proof: tok.clone() };
    let reset = AuthWireRequest::LocalResetPassword { username: "secret_user".into(), reset_token: tok.clone(), new_password: pw.into() };
    for dbg in [format!("{reg:?}"), format!("{login:?}"), format!("{reset:?}")] {
        for marker in [pw, &tok, "secret_user"] {
            assert!(!dbg.contains(marker), "Debug leaked `{marker}`: {dbg}");
        }
        assert!(dbg.contains("<redacted>"));
    }
    let rates = LocalAuthRates::default();
    assert!(format!("{rates:?}").contains("LocalAuthRates"));

    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path().join("service.sqlite3"), StoreOptions { hosted: true, ..Default::default() }, 100).unwrap();
    let adm = store.identity_create_admission(60_000, 100).unwrap();
    let sess = store.identity_local_register("alice", pw, dev(1), &tok, &adm, "Alice", 100).unwrap();
    let sdbg = format!("{sess:?}");
    assert!(!sdbg.contains(sess.token()));
    assert!(!sdbg.contains(sess.device_credential()));
    assert!(sdbg.contains("<redacted>"));
    let rst = store.identity_create_password_reset("alice", 60_000, 100).unwrap();
    let rdbg = format!("{rst:?}");
    assert!(!rdbg.contains(rst.token()));
    assert!(rdbg.contains("<redacted>"));
    let _ = hosted_auth::SERVICE_ENDPOINT;
}
