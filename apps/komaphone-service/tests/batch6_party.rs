//! Batch 6 party service integration tests: host-only kick & invite blocking, Corpse
//! `source_height`, Animation handoff guide validation/delivery/expiry, 8-player limits,
//! and `Operation::Upload` receipt non-exhaustion.
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicU64, Ordering},
};

use image::ImageEncoder as _;
use photocraft_doc::{Color, ColorMode, Document, SampleType, Size};
use photocraft_party::{
    ANIMATION_HEIGHT, ANIMATION_WIDTH, AssetHash, AssetRef, CORPSE_DEFAULT_BAND_HEIGHT, CORPSE_SEAM_HEIGHT, CORPSE_WIDTH, CheckpointId, CheckpointRef,
    DeviceId, Error as DomainError, GameId, ImageExtent, MAX_PLAYERS, Mode, Participant, ParticipantId, ProjectId, ReplayId, ReplayRef, RequestId, RoomId,
    Submission, SubmissionId,
    protocol::{CHUNK_BYTES, Fault, Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse},
    room::{Action, Phase, Reference, RevealedEntry, RoomView},
};
use photocraft_sync::{Error, Store, StoreOptions, encode_png, server};
use reqwest::StatusCode;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn hex(n: u64) -> String {
    format!("{n:032x}")
}

fn token(n: u8) -> String {
    format!("{:064x}", u64::from(n) + 10_000)
}

fn person(n: u8) -> Participant {
    Participant {
        id: ParticipantId::new(&hex(u64::from(n))).unwrap(),
        device: DeviceId::new(&hex(u64::from(n) + 1_000)).unwrap(),
        display_name: format!("Batch6 Player {n}"),
    }
}

fn req(operation: Operation) -> RpcRequest {
    RpcRequest { protocol_version: PROTOCOL_VERSION, request_id: RequestId::new(&hex(next_id())).unwrap(), operation }
}

fn sha_asset(bytes: &[u8]) -> AssetRef {
    AssetRef { hash: AssetHash::new(&format!("{:x}", Sha256::digest(bytes))).unwrap(), bytes: bytes.len() as u64 }
}

fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let pixels = rgba.repeat((width as usize) * (height as usize));
    encode_png(width, height, &pixels).unwrap()
}

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
    now: u64,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("service.sqlite3"), StoreOptions { heartbeat_timeout_ms: 60_000, ..Default::default() }, 0).unwrap();
        Self { dir, store, now: 1_000 }
    }

    fn db_path(&self) -> std::path::PathBuf {
        self.dir.path().join("service.sqlite3")
    }

    fn pair(&mut self, n: u8) {
        self.store.execute(None, &req(Operation::Pair { participant: person(n), credential: token(n) }), self.now).unwrap();
    }

    fn call(&mut self, n: u8, op: Operation) -> photocraft_sync::Result<RpcResponse> {
        let t = token(n);
        self.store.execute(Some(&t), &req(op), self.now)
    }

    fn ok_room(&mut self, n: u8, op: Operation) -> RoomView {
        match self.call(n, op).unwrap() {
            RpcResponse::Room { view, .. } => *view,
            other => panic!("expected Room, got {other:?}"),
        }
    }

    fn poll(&mut self, n: u8, room: RoomId) -> RoomView {
        self.ok_room(n, Operation::Poll { room, after_revision: 0 })
    }

    fn apply(&mut self, n: u8, room: RoomId, action: Action) -> RoomView {
        let rev = self.poll(n, room).revision;
        self.ok_room(n, Operation::Apply { room, expected_revision: rev, action: Box::new(action) })
    }

    fn upload(&mut self, n: u8, room: RoomId, bytes: &[u8]) -> AssetRef {
        let asset = sha_asset(bytes);
        let total = asset.bytes;
        for (idx, chunk) in bytes.chunks(CHUNK_BYTES).enumerate() {
            let offset = (idx * CHUNK_BYTES) as u64;
            let finish = offset + chunk.len() as u64 == total;
            self.call(n, Operation::Upload { room, hash: asset.hash, total, offset, bytes: chunk.to_vec(), finish }).unwrap();
        }
        asset
    }

    fn fetch_all(&mut self, n: u8, room: RoomId, asset: AssetRef) -> Vec<u8> {
        let mut out = Vec::new();
        while (out.len() as u64) < asset.bytes {
            let RpcResponse::AssetChunk { bytes, total } = self.call(n, Operation::Fetch { room, hash: asset.hash, offset: out.len() as u64 }).unwrap() else {
                panic!("expected AssetChunk");
            };
            assert_eq!(total, asset.bytes);
            out.extend_from_slice(&bytes);
        }
        out
    }

    fn start(&mut self, host: u8, room: RoomId, players: &[u8], game_num: u64, mode: Mode) -> GameId {
        for &p in players {
            self.apply(p, room, Action::Ready { ready: true });
        }
        let rounds = mode.rounds(players.len()).unwrap();
        let count = usize::from(rounds) * players.len();
        let projects = (0..count).map(|i| ProjectId::new(&hex(game_num * 10_000 + i as u64)).unwrap()).collect();
        let game = GameId::new(&hex(game_num)).unwrap();
        self.apply(host, room, Action::Start { game, projects });
        game
    }

    fn submit_plain_round(&mut self, room: RoomId, mode: Mode, players: &[u8], epoch: u64) {
        for &p in players {
            let s = self.make_submission(p, room, mode, None, None);
            self.apply(p, room, Action::Submit { epoch, submission: s });
        }
    }

    fn make_submission(&mut self, n: u8, room: RoomId, mode: Mode, extent: Option<ImageExtent>, guide: Option<AssetRef>) -> Submission {
        let assignment = self.poll(n, room).assignment.unwrap().assignment;
        let (width, height) = match (mode, extent) {
            (_, Some(e)) => (e.width, e.height),
            (Mode::Animation { .. }, None) => (ANIMATION_WIDTH, ANIMATION_HEIGHT),
            (Mode::ExquisiteCorpse, None) => (CORPSE_WIDTH, CORPSE_DEFAULT_BAND_HEIGHT),
        };
        let doc = Document::with_background("batch6 fixture", Size::new(width, height), ColorMode::Rgb, SampleType::U8, Color::WHITE);
        let native = photocraft_format::save_to_bytes(&doc, &Default::default()).unwrap();
        let rendered = photocraft_compose::flatten(&doc).to_rgba8();
        let img_png = encode_png(width, height, &rendered.pixels).unwrap();
        let ckpt_asset = self.upload(n, room, &native);
        let image = self.upload(n, room, &img_png);
        let seam = if mode == Mode::ExquisiteCorpse {
            let start = ((height - CORPSE_SEAM_HEIGHT) * width * 4) as usize;
            let seam_png = encode_png(width, CORPSE_SEAM_HEIGHT, &rendered.pixels[start..]).unwrap();
            Some(self.upload(n, room, &seam_png))
        } else {
            None
        };
        let mut assets = vec![ckpt_asset, image];
        assets.extend(seam);
        let checkpoint = CheckpointRef { id: CheckpointId::new(&hex(next_id())).unwrap(), asset: ckpt_asset };
        Submission {
            id: SubmissionId::new(&hex(next_id())).unwrap(),
            assignment: assignment.id,
            author: person(n).id,
            project: assignment.project,
            revision: 1,
            image,
            checkpoint,
            replay: ReplayRef {
                id: ReplayId::new(&hex(next_id())).unwrap(),
                manifest: None,
                baseline: checkpoint,
                end_event: None,
                event_count: 0,
                duration_ms: 0,
            },
            assets,
            note: format!("note-{n}"),
            seam,
            extent,
            guide,
            background: None,
            foreground: None,
        }
    }
}

async fn rpc_raw(http: &reqwest::Client, addr: SocketAddr, n: u8, request: &RpcRequest) -> (StatusCode, Vec<u8>) {
    let resp = http.post(format!("http://{addr}/v1/rpc")).bearer_auth(token(n)).json(request).send().await.unwrap();
    (resp.status(), resp.bytes().await.unwrap().to_vec())
}

async fn expect_fault(http: &reqwest::Client, addr: SocketAddr, n: u8, request: &RpcRequest, status: StatusCode, code: &str) {
    let (got_status, body) = rpc_raw(http, addr, n, request).await;
    assert_eq!(got_status, status, "body={}", String::from_utf8_lossy(&body));
    let fault: Fault = serde_json::from_slice(&body).unwrap();
    assert_eq!(fault.code, code);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kick_http_codes_stale_apply_receipt_and_outsider() {
    let dir = tempfile::tempdir().unwrap();
    let svc = server::spawn("127.0.0.1:0".parse().unwrap(), dir.path().join("service.sqlite3"), StoreOptions::default()).await.unwrap();
    let http = reqwest::Client::new();
    for n in [1u8, 2, 4] {
        let r = req(Operation::Pair { participant: person(n), credential: token(n) });
        assert_eq!(http.post(format!("http://{}/v1/rpc", svc.address)).json(&r).send().await.unwrap().status(), StatusCode::OK);
    }
    let (_, body) = rpc_raw(&http, svc.address, 1, &req(Operation::Create { mode: Mode::Animation { rotations: 1 }, timer_ms: None })).await;
    let RpcResponse::Room { view, .. } = serde_json::from_slice(&body).unwrap() else { panic!("room") };
    let room = view.id;
    let inv = "a".repeat(64);
    assert_eq!(rpc_raw(&http, svc.address, 1, &req(Operation::Invite { room, secret: inv.clone(), expires_in_ms: 60_000, uses: 2 })).await.0, StatusCode::OK);
    let join_req = req(Operation::Join { room, invitation: inv });
    let (st, join_body) = rpc_raw(&http, svc.address, 2, &join_req).await;
    assert_eq!(st, StatusCode::OK);
    let RpcResponse::Room { view: before, .. } = serde_json::from_slice(&join_body).unwrap() else { panic!("room") };

    let kick_req = req(Operation::Apply { room, expected_revision: before.revision, action: Box::new(Action::Kick { participant: person(2).id }) });
    let (st, kick_body) = rpc_raw(&http, svc.address, 1, &kick_req).await;
    assert_eq!(st, StatusCode::OK);
    let RpcResponse::Room { view: after, .. } = serde_json::from_slice(&kick_body).unwrap() else { panic!("room") };

    let dummy = sha_asset(b"hello");
    for kicked_req in [
        req(Operation::Poll { room, after_revision: 0 }),
        req(Operation::Apply { room, expected_revision: before.revision, action: Box::new(Action::Ready { ready: true }) }),
        req(Operation::Apply { room, expected_revision: after.revision, action: Box::new(Action::Ready { ready: true }) }),
        req(Operation::Upload { room, hash: dummy.hash, total: dummy.bytes, offset: 0, bytes: b"hello".to_vec(), finish: true }),
        req(Operation::Fetch { room, hash: dummy.hash, offset: 0 }),
        req(Operation::Notes { room }),
        req(Operation::Disconnect { room }),
        join_req,
    ] {
        expect_fault(&http, svc.address, 2, &kicked_req, StatusCode::FORBIDDEN, "kicked").await;
    }
    expect_fault(&http, svc.address, 4, &req(Operation::Poll { room, after_revision: 0 }), StatusCode::FORBIDDEN, "unauthorized").await;
    expect_fault(&http, svc.address, 4, &req(Operation::Fetch { room, hash: dummy.hash, offset: 0 }), StatusCode::FORBIDDEN, "unauthorized").await;
    svc.shutdown().await.unwrap();
}

#[test]
fn kick_invite_blocking_fresh_rejoin_and_archive_access() {
    let mut f = Fixture::new();
    for n in 1..=4 {
        f.pair(n);
    }
    let room = f.ok_room(1, Operation::Create { mode: Mode::Animation { rotations: 1 }, timer_ms: None }).id;
    let t0 = "1".repeat(64);
    f.call(1, Operation::Invite { room, secret: t0.clone(), expires_in_ms: 60_000, uses: 1 }).unwrap();
    f.ok_room(2, Operation::Join { room, invitation: t0 });
    let game1 = f.start(1, room, &[1, 2], 700, Mode::Animation { rotations: 1 });
    f.apply(1, room, Action::End { reason: "archive test".into() });
    f.apply(1, room, Action::NextGame);

    let t1 = "2".repeat(64);
    f.call(1, Operation::Invite { room, secret: t1.clone(), expires_in_ms: 60_000, uses: 2 }).unwrap();
    f.apply(1, room, Action::Kick { participant: person(2).id });

    // Reusing T1 returns Kicked without decrementing remaining uses.
    assert!(matches!(f.call(2, Operation::Join { room, invitation: t1.clone() }), Err(Error::Domain(DomainError::Kicked))));
    f.ok_room(3, Operation::Join { room, invitation: t1.clone() });
    f.ok_room(4, Operation::Join { room, invitation: t1 });

    // Frozen-roster archive remains accessible to kicked player 2.
    assert!(matches!(f.call(2, Operation::History { room, after_revision: 0 }), Ok(RpcResponse::History { games, .. }) if games.len() == 1));
    assert!(matches!(f.call(2, Operation::Game { room, game: game1 }), Ok(RpcResponse::Game { .. })));

    // Fresh invite T2 lets player 2 rejoin and clears kicked state.
    let t2 = "3".repeat(64);
    f.call(1, Operation::Invite { room, secret: t2.clone(), expires_in_ms: 60_000, uses: 1 }).unwrap();
    f.ok_room(2, Operation::Join { room, invitation: t2 });
    assert_eq!(f.poll(2, room).members.len(), 4);
}

#[test]
fn kick_phase_rules_mid_round_and_waiting() {
    let mut f = Fixture::new();
    for n in 1..=3 {
        f.pair(n);
    }
    let room = f.ok_room(1, Operation::Create { mode: Mode::Animation { rotations: 1 }, timer_ms: None }).id;
    let inv = "4".repeat(64);
    f.call(1, Operation::Invite { room, secret: inv.clone(), expires_in_ms: 60_000, uses: 2 }).unwrap();
    f.ok_room(2, Operation::Join { room, invitation: inv.clone() });
    f.start(1, room, &[1, 2], 800, Mode::Animation { rotations: 1 });
    f.ok_room(3, Operation::Join { room, invitation: inv });

    let rev = f.poll(1, room).revision;
    assert!(matches!(
        f.call(2, Operation::Apply { room, expected_revision: rev, action: Box::new(Action::Kick { participant: person(3).id }) }),
        Err(Error::Domain(DomainError::Unauthorized))
    ));
    assert!(matches!(
        f.call(1, Operation::Apply { room, expected_revision: rev, action: Box::new(Action::Kick { participant: person(1).id }) }),
        Err(Error::Domain(DomainError::Invalid(_)))
    ));
    assert!(matches!(
        f.call(1, Operation::Apply { room, expected_revision: rev, action: Box::new(Action::Kick { participant: person(2).id }) }),
        Err(Error::Domain(DomainError::Phase))
    ));
    f.apply(1, room, Action::Kick { participant: person(3).id });
    assert!(matches!(f.call(3, Operation::Poll { room, after_revision: 0 }), Err(Error::Domain(DomainError::Kicked))));

    f.apply(1, room, Action::End { reason: "done".into() });
    let archived_rev = f.poll(1, room).revision;
    assert!(matches!(
        f.call(1, Operation::Apply { room, expected_revision: archived_rev, action: Box::new(Action::Kick { participant: person(2).id }) }),
        Err(Error::Domain(DomainError::Phase))
    ));
    f.apply(1, room, Action::NextGame);
    assert!(matches!(f.call(3, Operation::Poll { room, after_revision: 0 }), Err(Error::Domain(DomainError::Kicked))));
    f.apply(1, room, Action::Kick { participant: person(2).id });
    assert!(matches!(f.call(2, Operation::Poll { room, after_revision: 0 }), Err(Error::Domain(DomainError::Kicked))));
}

#[test]
fn corpse_seam_source_height_default_and_custom_via_poll() {
    let mut f = Fixture::new();
    for n in 1..=2 {
        f.pair(n);
    }
    let room = f.ok_room(1, Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None }).id;
    let inv = "5".repeat(64);
    f.call(1, Operation::Invite { room, secret: inv.clone(), expires_in_ms: 60_000, uses: 1 }).unwrap();
    f.ok_room(2, Operation::Join { room, invitation: inv });
    f.start(1, room, &[1, 2], 900, Mode::ExquisiteCorpse);

    let s1 = f.make_submission(1, room, Mode::ExquisiteCorpse, None, None);
    let s2 = f.make_submission(2, room, Mode::ExquisiteCorpse, Some(ImageExtent { width: CORPSE_WIDTH, height: 896 }), None);
    let epoch = f.poll(1, room).epoch;
    f.apply(1, room, Action::Submit { epoch, submission: s1 });
    f.apply(2, room, Action::Submit { epoch, submission: s2 });

    assert!(matches!(f.poll(2, room).assignment.unwrap().reference, Some(Reference::Seam { width: 1024, height: 24, source_height: Some(512), .. })));
    assert!(matches!(f.poll(1, room).assignment.unwrap().reference, Some(Reference::Seam { width: 1024, height: 24, source_height: Some(896), .. })));
}

#[test]
fn animation_guide_rejects_invalid_and_unauthorized_uploads() {
    let mut f = Fixture::new();
    for n in 1..=2 {
        f.pair(n);
    }
    let room = f.ok_room(1, Operation::Create { mode: Mode::Animation { rotations: 2 }, timer_ms: None }).id;
    let inv = "6".repeat(64);
    f.call(1, Operation::Invite { room, secret: inv.clone(), expires_in_ms: 60_000, uses: 1 }).unwrap();
    f.ok_room(2, Operation::Join { room, invitation: inv });
    f.start(1, room, &[1, 2], 1_000, Mode::Animation { rotations: 2 });

    let canonical = solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [12, 34, 56, 200]);
    let mut trailing = canonical.clone();
    trailing.extend_from_slice(b"junk");
    let wrong_dim = solid_png(64, 64, [12, 34, 56, 200]);
    let mut fast_png = Vec::new();
    let raw = [12u8, 34, 56, 200].repeat((ANIMATION_WIDTH * ANIMATION_HEIGHT) as usize);
    image::codecs::png::PngEncoder::new_with_quality(&mut fast_png, image::codecs::png::CompressionType::Fast, image::codecs::png::FilterType::NoFilter)
        .write_image(&raw, ANIMATION_WIDTH, ANIMATION_HEIGHT, image::ExtendedColorType::Rgba8)
        .unwrap();

    let mut gray_png = Vec::new();
    let gray = vec![128u8; (ANIMATION_WIDTH * ANIMATION_HEIGHT) as usize];
    image::codecs::png::PngEncoder::new(&mut gray_png).write_image(&gray, ANIMATION_WIDTH, ANIMATION_HEIGHT, image::ExtendedColorType::L8).unwrap();

    for bad_bytes in [&trailing, &wrong_dim, &fast_png, &gray_png] {
        if bad_bytes == &canonical {
            continue;
        }
        let g = f.upload(1, room, bad_bytes);
        let sub = f.make_submission(1, room, Mode::Animation { rotations: 2 }, None, Some(g));
        let view = f.poll(1, room);
        assert!(
            f.call(1, Operation::Apply { room, expected_revision: view.revision, action: Box::new(Action::Submit { epoch: view.epoch, submission: sub }) })
                .is_err()
        );
    }

    // Missing asset & another player's asset are rejected.
    let missing = sha_asset(b"not uploaded");
    let sub_missing = f.make_submission(1, room, Mode::Animation { rotations: 2 }, None, Some(missing));
    let view = f.poll(1, room);
    assert!(
        f.call(1, Operation::Apply { room, expected_revision: view.revision, action: Box::new(Action::Submit { epoch: view.epoch, submission: sub_missing }) })
            .is_err()
    );

    let other_guide = f.upload(2, room, &canonical);
    let sub_stolen = f.make_submission(1, room, Mode::Animation { rotations: 2 }, None, Some(other_guide));
    let view = f.poll(1, room);
    assert!(matches!(
        f.call(1, Operation::Apply { room, expected_revision: view.revision, action: Box::new(Action::Submit { epoch: view.epoch, submission: sub_stolen }) }),
        Err(Error::Domain(DomainError::Unauthorized))
    ));

    // Exquisite Corpse rejects a valid canonical animation guide.
    let croom = f.ok_room(1, Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None }).id;
    let cinv = "7".repeat(64);
    f.call(1, Operation::Invite { room: croom, secret: cinv.clone(), expires_in_ms: 60_000, uses: 1 }).unwrap();
    f.ok_room(2, Operation::Join { room: croom, invitation: cinv });
    f.start(1, croom, &[1, 2], 1_001, Mode::ExquisiteCorpse);
    let cg = f.upload(1, croom, &canonical);
    let csub = f.make_submission(1, croom, Mode::ExquisiteCorpse, None, Some(cg));
    let cv = f.poll(1, croom);
    assert!(matches!(
        f.call(1, Operation::Apply { room: croom, expected_revision: cv.revision, action: Box::new(Action::Submit { epoch: cv.epoch, submission: csub }) }),
        Err(Error::Domain(DomainError::Invalid(_)))
    ));
}

#[test]
fn animation_guide_delivery_expiry_and_startup_dependencies() {
    let mut f = Fixture::new();
    for n in 1..=3 {
        f.pair(n);
    }
    let mode = Mode::Animation { rotations: 1 };
    let room = f.ok_room(1, Operation::Create { mode, timer_ms: None }).id;
    let inv = "8".repeat(64);
    f.call(1, Operation::Invite { room, secret: inv.clone(), expires_in_ms: 60_000, uses: 2 }).unwrap();
    f.ok_room(2, Operation::Join { room, invitation: inv.clone() });
    f.ok_room(3, Operation::Join { room, invitation: inv });
    f.start(1, room, &[1, 2, 3], 1_100, mode);

    let guide_bytes = solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [10, 20, 200, 128]);
    let guide = f.upload(1, room, &guide_bytes);
    let epoch0 = f.poll(1, room).epoch;
    let s1 = f.make_submission(1, room, mode, None, Some(guide));
    f.apply(1, room, Action::Submit { epoch: epoch0, submission: s1 });
    assert_eq!(f.fetch_all(1, room, guide), guide_bytes);
    assert!(matches!(f.call(2, Operation::Fetch { room, hash: guide.hash, offset: 0 }), Err(Error::Domain(DomainError::Unauthorized))));
    for p in [2u8, 3] {
        let s = f.make_submission(p, room, mode, None, None);
        f.apply(p, room, Action::Submit { epoch: epoch0, submission: s });
    }

    // Round 1: player 2 receives chain 0's guide; startup verify requires `guide` while active.
    assert!(matches!(f.poll(2, room).assignment.unwrap().reference, Some(Reference::Animation { guide: Some(g), .. }) if g == guide));
    assert_eq!(f.fetch_all(2, room, guide), guide_bytes);
    assert!(matches!(f.call(1, Operation::Fetch { room, hash: guide.hash, offset: 0 }), Err(Error::Domain(DomainError::Unauthorized))));
    let active_copy = f.dir.path().join("active-copy.sqlite3");
    f.store.backup(&active_copy).unwrap();
    assert!(Store::open(&active_copy, StoreOptions::default(), f.now).is_ok());
    Connection::open(&active_copy).unwrap().execute("DELETE FROM objects WHERE hash=?1", [guide.hash.as_str()]).unwrap();
    assert!(Store::open(&active_copy, StoreOptions::default(), f.now).is_err());

    let epoch1 = f.poll(1, room).epoch;
    f.submit_plain_round(room, mode, &[1, 2, 3], epoch1);

    // Round 2 (final): guide expired; final-round guide rejected.
    assert!(
        [1u8, 2, 3].iter().all(|&p| matches!(f.call(p, Operation::Fetch { room, hash: guide.hash, offset: 0 }), Err(Error::Domain(DomainError::Unauthorized))))
    );
    let final_view = f.poll(1, room);
    let bad_final = f.make_submission(1, room, mode, None, Some(guide));
    assert!(matches!(
        f.call(
            1,
            Operation::Apply {
                room,
                expected_revision: final_view.revision,
                action: Box::new(Action::Submit { epoch: final_view.epoch, submission: bad_final })
            }
        ),
        Err(Error::Domain(DomainError::Invalid(_)))
    ));
    f.submit_plain_round(room, mode, &[1, 2, 3], final_view.epoch);

    let revealed = f.poll(1, room);
    assert_eq!(revealed.phase, Phase::Reveal);
    assert!(revealed.reveal.iter().all(|e| !matches!(e, RevealedEntry::Artwork { assets, .. } if assets.iter().any(|a| a.hash == guide.hash))));
    f.apply(1, room, Action::Archive);
    assert!(matches!(f.call(2, Operation::Fetch { room, hash: guide.hash, offset: 0 }), Err(Error::Domain(DomainError::Unauthorized))));
    let archived_copy = f.dir.path().join("archived-copy.sqlite3");
    f.store.backup(&archived_copy).unwrap();
    Connection::open(&archived_copy).unwrap().execute("DELETE FROM objects WHERE hash=?1", [guide.hash.as_str()]).unwrap();
    assert!(Store::open(&archived_copy, StoreOptions::default(), f.now).is_ok());
}

#[test]
fn eight_player_room_invite_uses_and_upload_receipt_non_exhaustion() {
    let mut f = Fixture::new();
    for n in 1..=(MAX_PLAYERS as u8 + 1) {
        f.pair(n);
    }
    let room = f.ok_room(1, Operation::Create { mode: Mode::ExquisiteCorpse, timer_ms: None }).id;
    assert!(f.call(1, Operation::Invite { room, secret: "9".repeat(64), expires_in_ms: 60_000, uses: 0 }).is_err());
    assert!(f.call(1, Operation::Invite { room, secret: "a".repeat(64), expires_in_ms: 60_000, uses: MAX_PLAYERS as u8 }).is_err());
    let inv = "b".repeat(64);
    f.call(1, Operation::Invite { room, secret: inv.clone(), expires_in_ms: 60_000, uses: MAX_PLAYERS as u8 - 1 }).unwrap();
    for n in 2..=(MAX_PLAYERS as u8) {
        f.ok_room(n, Operation::Join { room, invitation: inv.clone() });
    }
    assert_eq!(f.poll(1, room).members.len(), MAX_PLAYERS);
    assert!(f.call(MAX_PLAYERS as u8 + 1, Operation::Join { room, invitation: inv }).is_err());

    let db_path = f.db_path();
    let receipt_count = || Connection::open(&db_path).unwrap().query_row("SELECT count(*) FROM receipts", [], |r| r.get::<_, i64>(0)).unwrap();
    let before = receipt_count();
    let payload = vec![0x5Au8; CHUNK_BYTES * 3 + 17];
    let asset = f.upload(1, room, &payload);
    // Retrying chunk 0 and final chunk remains idempotent without adding receipts.
    assert!(
        f.call(1, Operation::Upload { room, hash: asset.hash, total: asset.bytes, offset: 0, bytes: payload[..CHUNK_BYTES].to_vec(), finish: false }).is_ok()
    );
    let last_off = (CHUNK_BYTES * 3) as u64;
    let last = f
        .call(1, Operation::Upload { room, hash: asset.hash, total: asset.bytes, offset: last_off, bytes: payload[CHUNK_BYTES * 3..].to_vec(), finish: true })
        .unwrap();
    assert_eq!(last, RpcResponse::Uploaded { asset: Some(asset), next_offset: asset.bytes });
    assert_eq!(receipt_count(), before);
}
