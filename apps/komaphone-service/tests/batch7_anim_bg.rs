//! Batch 7 party service integration tests: persistent Animation background & foreground
//! validation, SHA-256 deduplication (including `image == background` when foreground is blank),
//! cross-chain/player ownership isolation, skipped-round carry-forward, forward-only immutability,
//! Corpse rejection, and startup dependency verification across skipped rounds and archival.
use std::sync::atomic::{AtomicU64, Ordering};

use image::ImageEncoder as _;
use photocraft_doc::{Color, ColorMode, Document, SampleType, Size};
use photocraft_party::{
    ANIMATION_HEIGHT, ANIMATION_WIDTH, AssetHash, AssetRef, CORPSE_DEFAULT_BAND_HEIGHT, CORPSE_SEAM_HEIGHT, CORPSE_WIDTH, CheckpointId, CheckpointRef,
    DeviceId, Error as DomainError, GameId, Mode, Participant, ParticipantId, ProjectId, ReplayId, ReplayRef, RequestId, RoomId, Submission, SubmissionId,
    protocol::{CHUNK_BYTES, Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse},
    room::{Action, Phase, Reference, RevealedEntry, RoomView},
};
use photocraft_sync::{Error, Store, StoreOptions, encode_png};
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
    format!("{:064x}", u64::from(n) + 20_000)
}

fn person(n: u8) -> Participant {
    Participant {
        id: ParticipantId::new(&hex(u64::from(n))).unwrap(),
        device: DeviceId::new(&hex(u64::from(n) + 2_000)).unwrap(),
        display_name: format!("Batch7 Player {n}"),
    }
}

fn req(operation: Operation) -> RpcRequest {
    RpcRequest { protocol_version: PROTOCOL_VERSION, request_id: RequestId::new(&hex(next_id())).unwrap(), operation }
}

fn sha_asset(bytes: &[u8]) -> AssetRef {
    AssetRef { hash: AssetHash::new(&format!("{:x}", Sha256::digest(bytes))).unwrap(), bytes: bytes.len() as u64 }
}

fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    encode_png(width, height, &rgba.repeat((width as usize) * (height as usize))).unwrap()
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

    fn object_count(&self, hash: &AssetHash) -> i64 {
        Connection::open(self.db_path()).unwrap().query_row("SELECT count(*) FROM objects WHERE hash=?1 AND complete=1", [hash.as_str()], |r| r.get(0)).unwrap()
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

    fn try_submit(&mut self, n: u8, room: RoomId, submission: Submission) -> photocraft_sync::Result<RpcResponse> {
        let view = self.poll(n, room);
        self.call(n, Operation::Apply { room, expected_revision: view.revision, action: Box::new(Action::Submit { epoch: view.epoch, submission }) })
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

    fn start_room(&mut self, players: u8, mode: Mode, game_num: u64) -> RoomId {
        for n in 1..=players {
            self.pair(n);
        }
        let room = self.ok_room(1, Operation::Create { mode, timer_ms: None }).id;
        let inv = format!("{:064x}", 500 + game_num);
        self.call(1, Operation::Invite { room, secret: inv.clone(), expires_in_ms: 60_000, uses: players - 1 }).unwrap();
        for n in 2..=players {
            self.ok_room(n, Operation::Join { room, invitation: inv.clone() });
        }
        for n in 1..=players {
            self.apply(n, room, Action::Ready { ready: true });
        }
        let rounds = mode.rounds(usize::from(players)).unwrap();
        let projects = (0..(usize::from(rounds) * usize::from(players))).map(|i| ProjectId::new(&hex(game_num * 10_000 + i as u64)).unwrap()).collect();
        self.apply(1, room, Action::Start { game: GameId::new(&hex(game_num)).unwrap(), projects });
        room
    }

    #[allow(clippy::too_many_arguments)]
    fn make_submission(
        &mut self,
        n: u8,
        room: RoomId,
        mode: Mode,
        fill: Color,
        upload_image: bool,
        background: Option<AssetRef>,
        foreground: Option<AssetRef>,
    ) -> Submission {
        let assignment = self.poll(n, room).assignment.unwrap().assignment;
        let (width, height) = match mode {
            Mode::Animation { .. } => (ANIMATION_WIDTH, ANIMATION_HEIGHT),
            Mode::ExquisiteCorpse => (CORPSE_WIDTH, CORPSE_DEFAULT_BAND_HEIGHT),
        };
        let doc = Document::with_background("batch7 fixture", Size::new(width, height), ColorMode::Rgb, SampleType::U8, fill);
        let native = photocraft_format::save_to_bytes(&doc, &Default::default()).unwrap();
        let rendered = photocraft_compose::flatten(&doc).to_rgba8();
        let img_png = encode_png(width, height, &rendered.pixels).unwrap();
        let ckpt_asset = self.upload(n, room, &native);
        let image = if upload_image { self.upload(n, room, &img_png) } else { sha_asset(&img_png) };
        let seam = if mode == Mode::ExquisiteCorpse {
            let start = ((height - CORPSE_SEAM_HEIGHT) * width * 4) as usize;
            Some(self.upload(n, room, &encode_png(width, CORPSE_SEAM_HEIGHT, &rendered.pixels[start..]).unwrap()))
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
            note: String::new(),
            seam,
            extent: None,
            guide: None,
            background,
            foreground,
        }
    }
}

#[test]
fn animation_background_and_foreground_validation_and_corpse_rejection() {
    let mut f = Fixture::new();
    let mode = Mode::Animation { rotations: 1 };
    let room = f.start_room(2, mode, 1);

    let canonical = solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [40, 90, 140, 255]);
    // Trailing junk bytes -> rejected.
    let mut trailing = canonical.clone();
    trailing.extend_from_slice(b"junk");
    let trailing_ref = f.upload(1, room, &trailing);
    // Non-canonical compression (fast encoder) -> rejected if bytes differ from canonical.
    let mut fast = Vec::new();
    image::codecs::png::PngEncoder::new_with_quality(&mut fast, image::codecs::png::CompressionType::Fast, image::codecs::png::FilterType::NoFilter)
        .write_image(
            &[40u8, 90, 140, 255].repeat((ANIMATION_WIDTH * ANIMATION_HEIGHT) as usize),
            ANIMATION_WIDTH,
            ANIMATION_HEIGHT,
            image::ExtendedColorType::Rgba8,
        )
        .unwrap();
    let fast_ref = f.upload(1, room, &fast);
    // Wrong dimensions -> rejected.
    let wrong_dim_ref = f.upload(1, room, &solid_png(64, 64, [40, 90, 140, 255]));
    // Grayscale L8 -> rejected.
    let mut gray = Vec::new();
    image::codecs::png::PngEncoder::new(&mut gray)
        .write_image(&vec![128u8; (ANIMATION_WIDTH * ANIMATION_HEIGHT) as usize], ANIMATION_WIDTH, ANIMATION_HEIGHT, image::ExtendedColorType::L8)
        .unwrap();
    let gray_ref = f.upload(1, room, &gray);
    // Missing asset -> rejected.
    let missing_ref = sha_asset(b"not uploaded");
    // Stolen asset owned by player 2 -> rejected (Unauthorized).
    let p2_secret = f.upload(2, room, &solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [200, 10, 10, 255]));

    for bad_ref in [trailing_ref, wrong_dim_ref, gray_ref] {
        let s_bg = f.make_submission(1, room, mode, Color::WHITE, true, Some(bad_ref), None);
        assert!(matches!(f.try_submit(1, room, s_bg), Err(Error::Domain(DomainError::Invalid(_)))));
        let s_fg = f.make_submission(1, room, mode, Color::WHITE, true, None, Some(bad_ref));
        assert!(matches!(f.try_submit(1, room, s_fg), Err(Error::Domain(DomainError::Invalid(_)))));
    }
    if fast != canonical {
        let s_bg = f.make_submission(1, room, mode, Color::WHITE, true, Some(fast_ref), None);
        assert!(matches!(f.try_submit(1, room, s_bg), Err(Error::Domain(DomainError::Invalid(_)))));
        let s_fg = f.make_submission(1, room, mode, Color::WHITE, true, None, Some(fast_ref));
        assert!(matches!(f.try_submit(1, room, s_fg), Err(Error::Domain(DomainError::Invalid(_)))));
    }
    let s_missing = f.make_submission(1, room, mode, Color::WHITE, true, Some(missing_ref), None);
    assert!(matches!(f.try_submit(1, room, s_missing), Err(Error::Domain(DomainError::Invalid("missing complete asset")))));
    let s_stolen_bg = f.make_submission(1, room, mode, Color::WHITE, true, Some(p2_secret), None);
    assert!(matches!(f.try_submit(1, room, s_stolen_bg), Err(Error::Domain(DomainError::Unauthorized))));
    let s_stolen_fg = f.make_submission(1, room, mode, Color::WHITE, true, None, Some(p2_secret));
    assert!(matches!(f.try_submit(1, room, s_stolen_fg), Err(Error::Domain(DomainError::Unauthorized))));

    // Exquisite Corpse rejects both background and foreground even with valid canonical PNGs.
    let mut fc = Fixture::new();
    let croom = fc.start_room(2, Mode::ExquisiteCorpse, 2);
    let ok_png = fc.upload(1, croom, &canonical);
    let c_bg = fc.make_submission(1, croom, Mode::ExquisiteCorpse, Color::WHITE, true, Some(ok_png), None);
    assert!(matches!(fc.try_submit(1, croom, c_bg), Err(Error::Domain(DomainError::Invalid(_)))));
    let c_fg = fc.make_submission(1, croom, Mode::ExquisiteCorpse, Color::WHITE, true, None, Some(ok_png));
    assert!(matches!(fc.try_submit(1, croom, c_fg), Err(Error::Domain(DomainError::Invalid(_)))));
}

fn submit_plain(f: &mut Fixture, room: RoomId, mode: Mode, players: &[u8]) {
    for &p in players {
        let s = f.make_submission(p, room, mode, Color::WHITE, true, None, None);
        f.try_submit(p, room, s).unwrap();
    }
}

fn assert_fetch_unauthorized(f: &mut Fixture, room: RoomId, player: u8, hash: AssetHash) {
    assert!(matches!(f.call(player, Operation::Fetch { room, hash, offset: 0 }), Err(Error::Domain(DomainError::Unauthorized))));
}

fn assert_submit_unauthorized(f: &mut Fixture, room: RoomId, player: u8, submission: Submission) {
    assert!(matches!(f.try_submit(player, room, submission), Err(Error::Domain(DomainError::Unauthorized))));
}

fn assert_backup_dependency(f: &Fixture, name: &str, delete_ok: &[AssetHash], delete_fail: Option<AssetHash>) {
    let path = f.dir.path().join(name);
    f.store.backup(&path).unwrap();
    Store::open(&path, StoreOptions::default(), f.now).unwrap();
    let conn = Connection::open(&path).unwrap();
    for hash in delete_ok {
        conn.execute("DELETE FROM objects WHERE hash=?1", [hash.as_str()]).unwrap();
    }
    Store::open(&path, StoreOptions::default(), f.now).unwrap();
    if let Some(hash) = delete_fail {
        conn.execute("DELETE FROM objects WHERE hash=?1", [hash.as_str()]).unwrap();
        assert!(Store::open(&path, StoreOptions::default(), f.now).is_err());
    }
}

#[test]
fn animation_background_dedup_skip_carry_forward_isolation_and_startup_verify() {
    let mut f = Fixture::new();
    let mode = Mode::Animation { rotations: 2 };
    let room = f.start_room(3, mode, 10);

    // Round 0: Player 1 sets bg0 (green) as both image (blank foreground) & background + fg0.
    // Player 3 sets bg_p3 (blue) on chain 2 to test cross-chain isolation.
    let bg0_color = Color::rgb(0.0, 1.0, 0.0);
    let bg0_bytes = solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [0, 255, 0, 255]);
    let fg0_bytes = solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [255, 0, 0, 128]);
    let bg0 = f.upload(1, room, &bg0_bytes);
    let fg0 = f.upload(1, room, &fg0_bytes);
    let bg_p3 = f.upload(3, room, &solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [0, 0, 255, 255]));
    assert_eq!(f.object_count(&bg0.hash), 1);

    let s_r0_p1 = f.make_submission(1, room, mode, bg0_color, true, Some(bg0), Some(fg0));
    assert_eq!(s_r0_p1.image, bg0);
    let r0_p1_image = s_r0_p1.image;
    f.try_submit(1, room, s_r0_p1).unwrap();
    assert_eq!(f.fetch_all(1, room, bg0), bg0_bytes);
    assert_fetch_unauthorized(&mut f, room, 2, bg0.hash);
    assert_fetch_unauthorized(&mut f, room, 2, fg0.hash);
    submit_plain(&mut f, room, mode, &[2]);
    let s_r0_p3 = f.make_submission(3, room, mode, Color::WHITE, true, Some(bg_p3), None);
    f.try_submit(3, room, s_r0_p3).unwrap();

    // Round 1: player 2 gets chain 0 -> inherits bg0 & fg0; strict ownership blocks fg0 & cross-chain bg_p3.
    let v_r1_p2 = f.poll(2, room).assignment.unwrap();
    assert_eq!(v_r1_p2.background, Some(bg0));
    assert!(matches!(v_r1_p2.reference, Some(Reference::Animation { foreground: Some(fg), .. }) if fg == fg0));
    assert_eq!((f.fetch_all(2, room, bg0), f.fetch_all(2, room, fg0)), (bg0_bytes.clone(), fg0_bytes));
    assert_fetch_unauthorized(&mut f, room, 3, bg0.hash);
    let bad_fg = f.make_submission(2, room, mode, Color::WHITE, true, Some(bg0), Some(fg0));
    assert_submit_unauthorized(&mut f, room, 2, bad_fg);
    let bad_bg = f.make_submission(2, room, mode, Color::WHITE, true, Some(bg_p3), None);
    assert_submit_unauthorized(&mut f, room, 2, bad_bg);
    assert_backup_dependency(&f, "r1.sqlite3", &[], Some(fg0.hash));

    // Skip player 2 on round 1; player 1 reuses bg_p3 on chain 2 without uploading.
    f.apply(1, room, Action::Skip { participant: person(2).id, reason: "Away".into() });
    let fg1_p1 = f.upload(1, room, &solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [12, 34, 56, 255]));
    let s_r1_p1 = f.make_submission(1, room, mode, Color::WHITE, true, Some(bg_p3), Some(fg1_p1));
    f.try_submit(1, room, s_r1_p1).unwrap();
    assert_eq!(f.object_count(&bg_p3.hash), 1, "inherited bg_p3 must not be duplicated");
    submit_plain(&mut f, room, mode, &[3]);

    // Round 2: player 3 gets chain 0 -> Reference::Missing yet background == Some(bg0); fg0 expired.
    let v_r2_p3 = f.poll(3, room).assignment.unwrap();
    assert_eq!((v_r2_p3.reference, v_r2_p3.background), (Some(Reference::Missing), Some(bg0)));
    assert_eq!(f.fetch_all(3, room, bg0), bg0_bytes);
    assert_fetch_unauthorized(&mut f, room, 3, fg0.hash);
    assert_backup_dependency(&f, "r2.sqlite3", &[fg0.hash], Some(bg0.hash));

    // Player 3 submits with `image == bg0` AND `background == Some(bg0)` WITHOUT uploading bg0.
    let blank_fg = f.upload(3, room, &solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [0, 0, 0, 0]));
    let s_r2_p3 = f.make_submission(3, room, mode, bg0_color, false, Some(bg0), Some(blank_fg));
    assert_eq!(s_r2_p3.image, bg0);
    f.try_submit(3, room, s_r2_p3).unwrap();
    assert_eq!(f.object_count(&bg0.hash), 1, "inherited bg0 (and matching image) must not be duplicated");
    submit_plain(&mut f, room, mode, &[1, 2]);

    // Round 3: player 1 edits chain 0 background to bg1 (yellow); round 4 player 2 reuses bg1 without upload.
    let bg1 = f.upload(1, room, &solid_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, [255, 255, 0, 255]));
    let s_r3_p1 = f.make_submission(1, room, mode, Color::WHITE, true, Some(bg1), None);
    f.try_submit(1, room, s_r3_p1).unwrap();
    submit_plain(&mut f, room, mode, &[2, 3]);
    assert_eq!(f.poll(2, room).assignment.unwrap().background, Some(bg1));
    let s_r4_p2 = f.make_submission(2, room, mode, Color::WHITE, true, Some(bg1), None);
    f.try_submit(2, room, s_r4_p2).unwrap();
    assert_eq!(f.object_count(&bg1.hash), 1, "inherited bg1 must not be duplicated");
    submit_plain(&mut f, room, mode, &[1, 3]);
    submit_plain(&mut f, room, mode, &[1, 2, 3]);

    // Reveal retains round 0's original green image and never exposes non-image layer assets; Archive drops deps.
    let revealed = f.poll(1, room);
    assert_eq!(revealed.phase, Phase::Reveal);
    let r0_reveal = revealed.reveal.iter().find_map(|e| match e {
        RevealedEntry::Artwork { assignment, image, .. } if assignment.id.chain == 0 && assignment.id.round == 0 => Some(*image),
        _ => None,
    });
    assert_eq!(r0_reveal, Some(r0_p1_image));
    assert!(
        revealed.reveal.iter().all(|e| !matches!(e, RevealedEntry::Artwork { assets, .. } if assets.iter().any(|a| a.hash == bg1.hash || a.hash == fg0.hash)))
    );
    f.apply(1, room, Action::Archive);
    assert_fetch_unauthorized(&mut f, room, 1, bg1.hash);
    assert_backup_dependency(&f, "archived.sqlite3", &[bg1.hash, fg0.hash], None);
}
