use super::*;
use photocraft_scene::{
    Bookmark, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{
        LayerBlendMode, MediaId, PatchId, PatchKind, ReviewState, Tour, TourStop,
        media::{Credit, MediaFrame, MediaPlacement, MediaSource, Provenance},
    },
};
use std::fs::OpenOptions;
use std::io::Write;
use std::time::Instant;

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn cid(n: u128) -> CanvasId {
    CanvasId::new(&hex(n)).unwrap()
}

fn oid(n: u128) -> OwnerId {
    OwnerId::new(&hex(n)).unwrap()
}

fn did(n: u128) -> DeviceId {
    DeviceId::new(&hex(n)).unwrap()
}

fn sid(n: u128) -> StrokeId {
    StrokeId::new(&hex(n)).unwrap()
}

fn make_stroke(canvas: CanvasId, owner: OwnerId, id: u128, layer: u8, preserve_alpha: bool) -> Stroke {
    Stroke {
        id: sid(id),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0], [12.0, 8.0], [24.0, 16.0]],
        width: 4.0,
        color: Srgba { rgba: [0.1, 0.2, 0.8, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer,
        preserve_alpha,
    }
}

fn recv_event(worker: &LocalWorldWorker) -> LocalEvent {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match worker.poll() {
            Ok(ev) => return ev,
            Err(TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "timed out waiting for LocalWorldWorker event");
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(TryRecvError::Disconnected) => panic!("LocalWorldWorker disconnected unexpectedly"),
        }
    }
}

#[test]
fn identity_persists_atomically_and_rejects_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-canvases");
    let id1 = {
        let w = LocalWorldWorker::start(root.clone()).unwrap();
        assert!(root.join("identity.json").is_file());
        assert!(root.join("index.sqlite3").is_file());
        w.identity()
    };
    let id2 = {
        let w = LocalWorldWorker::start(root.clone()).unwrap();
        w.identity()
    };
    assert_eq!(id1, id2);

    // Corrupt identity.json must fail rather than silently regenerating a new identity.
    std::fs::write(root.join("identity.json"), b"{not valid json").unwrap();
    assert!(LocalWorldWorker::start(root).is_err());
}

#[test]
fn index_enforces_durability_pragmas_and_rejects_foreign_db() {
    let tmp = tempfile::tempdir().unwrap();
    let foreign_root = tmp.path().join("foreign");
    std::fs::create_dir_all(&foreign_root).unwrap();
    let foreign_db = foreign_root.join("index.sqlite3");
    {
        let conn = rusqlite::Connection::open(&foreign_db).unwrap();
        conn.execute("CREATE TABLE personal(x TEXT)", []).unwrap();
    }
    let before = std::fs::read(&foreign_db).unwrap();
    assert!(LocalWorldWorker::start(foreign_root).is_err());
    assert_eq!(std::fs::read(&foreign_db).unwrap(), before, "foreign database must remain untouched");

    let good_root = tmp.path().join("good");
    let worker = LocalWorldWorker::start(good_root.clone()).unwrap();
    drop(worker);
    let conn = photocraft_sqlite::open_read_only(good_root.join("index.sqlite3"), Some(1000)).unwrap();
    let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0)).unwrap();
    assert_eq!(journal.to_lowercase(), "delete");
    let app_id: i64 = conn.pragma_query_value(None, "application_id", |r| r.get(0)).unwrap();
    assert_eq!(app_id, 0x4b4c_5749);
    let max_pages: u64 = conn.pragma_query_value(None, "max_page_count", |r| photocraft_sqlite::read_u64(r, 0)).unwrap();
    // No 512 MiB quota applied (SQLite default max_page_count is ~1 billion+ pages).
    assert!(max_pages > 100_000_000, "local index must not apply a 512 MiB quota, got max_page_count={max_pages}");
}

#[test]
fn sharded_paths_and_atomic_write_work_under_nested_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let c = CanvasId::new("ab1234567890abcdef1234567890abcd").unwrap();
    let hash = AssetHash::new(&"e".repeat(64)).unwrap();

    let dir = canvas_dir(tmp.path(), c);
    assert!(dir.ends_with(Path::new("canvases").join("ab").join(c.as_str())));
    assert_eq!(thumb_path(tmp.path(), c), dir.join("thumb.bin"));
    assert_eq!(blob_path(tmp.path(), c, hash), dir.join("blobs").join(format!("{}.bin", hash.as_str())));

    let target = thumb_path(tmp.path(), c);
    write_file_atomic(&target, b"thumb-v1").unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"thumb-v1");
    write_file_atomic(&target, b"thumb-v2-updated").unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"thumb-v2-updated");
}

#[test]
fn layer_locks_and_alpha_lock_enforced_in_local_worker_preflight() {
    let tmp = tempfile::tempdir().unwrap();
    let worker = LocalWorldWorker::start(tmp.path().to_path_buf()).unwrap();
    let (profile, _) = worker.identity();
    let canvas = cid(10);

    let _ = worker.send(LocalCommand::Create { canvas, name: "Locks".into() }).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Canvas { .. }));
    let _ = worker.send(LocalCommand::Open(canvas)).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));

    // Lock layer 1 fully.
    let _ = worker
        .send(LocalCommand::Edit {
            canvas,
            action: Edit::UpdateLayer {
                layer: 1,
                name: "Locked".into(),
                opacity: 1.0,
                locked: true,
                blend_mode: LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: 0,
            },
        })
        .unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Saved { .. }));
    assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));

    // Adding a stroke on locked layer 1 must be rejected cleanly.
    let seq = worker.send(LocalCommand::Edit { canvas, action: Edit::AddStroke { stroke: make_stroke(canvas, profile, 1, 1, false) } }).unwrap();
    match recv_event(&worker) {
        LocalEvent::Error { sequence, message } => {
            assert_eq!(sequence, seq);
            assert!(message.to_ascii_lowercase().contains("locked"), "unexpected error: {message}");
        }
        other => panic!("expected layer_locked error, got {:?}", std::mem::discriminant(&other)),
    }

    // Adding a patch on locked layer 1 must also be rejected cleanly (`HIC-12`).
    let mask_bytes = b"fake-mask-png-bytes".to_vec();
    let mask_hash = AssetHash::new(&sha256_hex(&mask_bytes)).unwrap();
    let patch = RasterPatch {
        id: PatchId::new(&hex(2)).unwrap(),
        canvas,
        owner: profile,
        layer: 1,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 16.0,
        height: 16.0,
        pixel_w: 16,
        pixel_h: 16,
        kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_bytes.len() as u64 },
        preserve_alpha: false,
    };
    let seq2 = worker.add_patch(canvas, patch.clone(), vec![(mask_hash, mask_bytes.clone())]).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Error { sequence, .. } if sequence == seq2));

    // Switch layer 1 to unlocked + alpha-locked: non-preserve_alpha fails, preserve_alpha succeeds.
    let _ = worker
        .send(LocalCommand::Edit {
            canvas,
            action: Edit::UpdateLayer {
                layer: 1,
                name: "AlphaLocked".into(),
                opacity: 1.0,
                locked: false,
                blend_mode: LayerBlendMode::Multiply,
                lock_alpha: true,
                expected_revision: 1,
            },
        })
        .unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Saved { .. }));
    assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));

    let seq3 = worker.send(LocalCommand::Edit { canvas, action: Edit::AddStroke { stroke: make_stroke(canvas, profile, 3, 1, false) } }).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Error { sequence, .. } if sequence == seq3));

    let _ = worker.send(LocalCommand::Edit { canvas, action: Edit::AddStroke { stroke: make_stroke(canvas, profile, 4, 1, true) } }).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Saved { .. }));
    assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));
}

#[test]
fn prepare_copy_world_remaps_solo_owner_and_preserves_multi_author_import_origin() {
    let remote_owner = oid(100);
    let remote_dev_a = did(101);
    let remote_dev_b = did(102);
    let remote_peer = oid(200);
    let remote_peer_dev = did(201);
    let local_profile = oid(300);
    let local_device = did(301);
    let src_canvas = cid(400);
    let dst_solo = cid(401);
    let dst_multi = cid(402);

    // 1. Solo canvas with two devices, a stroke, a tour, and a viewer bookmark.
    let mut solo = WorldState::new(src_canvas, remote_owner, "Solo Original".into()).unwrap();
    let s1 = make_stroke(src_canvas, remote_owner, 1, 0, false);
    solo.apply(&AcceptedOp {
        revision: 1,
        op: WorldOp {
            id: OpId::new(&hex(1001)).unwrap(),
            canvas: src_canvas,
            author: remote_owner,
            device: remote_dev_a,
            sequence: 1,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: s1.clone() },
        },
    })
    .unwrap();
    let s2 = make_stroke(src_canvas, remote_owner, 2, 0, false);
    solo.apply(&AcceptedOp {
        revision: 2,
        op: WorldOp {
            id: OpId::new(&hex(1002)).unwrap(),
            canvas: src_canvas,
            author: remote_owner,
            device: remote_dev_b,
            sequence: 1,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: s2 },
        },
    })
    .unwrap();
    let tour = Tour {
        id: photocraft_scene::shared::TourId::new(&hex(55)).unwrap(),
        canvas: src_canvas,
        name: "Overview".into(),
        revision: 0,
        stops: vec![
            TourStop { camera: coordinates::home(src_canvas), travel_ms: 0, pause_ms: 500, target: Some(s1.id) },
            TourStop { camera: coordinates::home(src_canvas), travel_ms: 500, pause_ms: 250, target: None },
        ],
    };
    solo.apply(&AcceptedOp {
        revision: 3,
        op: WorldOp {
            id: OpId::new(&hex(1003)).unwrap(),
            canvas: src_canvas,
            author: remote_owner,
            device: remote_dev_a,
            sequence: 2,
            authority_epoch: 1,
            action: Edit::PutTour { tour, expected_revision: 0 },
        },
    })
    .unwrap();

    let src_view = ViewerState {
        camera: coordinates::home(src_canvas),
        bookmarks: vec![Bookmark { name: "Spot".into(), camera: coordinates::home(src_canvas) }],
        review: ReviewState::first_visit(src_canvas, remote_owner, 3).ok(),
        bookmarks_updated_ms: 42,
        prefs_dirty: true,
        hidden_layers: 0b100,
        active_layer: 2,
    };

    let (copied_solo, copied_view) =
        prepare_copy_world(&solo, dst_solo, local_profile, local_device, Some(remote_owner), Some("Solo Local Copy".into()), Some(&src_view)).unwrap();
    assert!(copied_solo.import_origin.is_none());
    assert_eq!(copied_solo.owner, local_profile);
    assert_eq!(copied_solo.name, "Solo Local Copy");
    assert_eq!(copied_solo.revision, 4); // 3 ops + 1 Rename
    // Both strokes now belong to (local_profile, local_device) so undo/redo works immediately!
    for st in copied_solo.strokes.values() {
        assert_eq!(st.stroke.owner, local_profile);
        assert_eq!(st.device, local_device);
        assert_eq!(st.stroke.canvas, dst_solo);
    }
    let copied_view = copied_view.unwrap();
    assert_eq!(copied_view.camera.canvas, dst_solo);
    assert_eq!(copied_view.bookmarks[0].camera.canvas, dst_solo);
    assert_eq!(copied_view.hidden_layers, 0b100);
    assert_eq!(copied_view.active_layer, 2);
    assert!(!copied_view.prefs_dirty);

    // Verify undo (`SetStrokeVisible(false)`) works on a remapped stroke!
    let mut undo_test = copied_solo.clone();
    let next_seq = undo_test.next_sequence(local_device).unwrap();
    undo_test
        .apply(&AcceptedOp {
            revision: undo_test.revision + 1,
            op: WorldOp {
                id: OpId::new(&hex(1999)).unwrap(),
                canvas: dst_solo,
                author: local_profile,
                device: local_device,
                sequence: next_seq,
                authority_epoch: 1,
                action: Edit::SetStrokeVisible { stroke: s1.id, visible: false },
            },
        })
        .unwrap();
    assert!(!undo_test.strokes[&s1.id].visible);

    // 2. Multi-author canvas preserves `ImportOrigin` attribution.
    let mut multi = solo;
    let peer_stroke = make_stroke(src_canvas, remote_peer, 9, 0, false);
    multi
        .apply(&AcceptedOp {
            revision: 4,
            op: WorldOp {
                id: OpId::new(&hex(1004)).unwrap(),
                canvas: src_canvas,
                author: remote_peer,
                device: remote_peer_dev,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: peer_stroke },
            },
        })
        .unwrap();
    let (copied_multi, _) = prepare_copy_world(&multi, dst_multi, local_profile, local_device, Some(remote_owner), Some("Team Copy".into()), None).unwrap();
    assert!(copied_multi.import_origin.is_some());
    assert_eq!(copied_multi.owner, local_profile);
    assert_eq!(copied_multi.name, "Team Copy");
    assert_eq!(copied_multi.strokes.len(), 3);
}

#[test]
fn events_log_detects_mid_log_corruption_while_recovering_torn_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let c = cid(55);
    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let (profile, _) = worker.identity();
    let _ = worker.send(LocalCommand::Create { canvas: c, name: "CrashTest".into() }).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Canvas { .. }));
    let _ = worker.send(LocalCommand::Open(c)).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));
    for i in 1..=3u128 {
        let _ = worker.send(LocalCommand::Edit { canvas: c, action: Edit::AddStroke { stroke: make_stroke(c, profile, i, 0, false) } }).unwrap();
        assert!(matches!(recv_event(&worker), LocalEvent::Saved { .. }));
        assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));
    }
    drop(worker);

    let log_path = fs_util::events_log_path(&root, c);
    let clean_bytes = std::fs::read(&log_path).unwrap();

    // Append a torn tail (valid magic + header promising 200 bytes, only 15 bytes present).
    {
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(b"KLE1").unwrap();
        f.write_all(&200u32.to_le_bytes()).unwrap();
        f.write_all(&[0xAAu8; 32]).unwrap();
        f.write_all(&[0xBBu8; 15]).unwrap();
    }

    // Read-only loader tolerates torn tail without mutating file.
    let ro = load_canvas_state(&root, c).unwrap();
    assert_eq!(ro.revision, 3);
    assert!(std::fs::read(&log_path).unwrap().len() > clean_bytes.len());

    // Opening in LocalWorldWorker truncates torn tail back to exact clean length!
    let worker2 = LocalWorldWorker::start(root.clone()).unwrap();
    let _ = worker2.send(LocalCommand::Open(c)).unwrap();
    match recv_event(&worker2) {
        LocalEvent::State { canonical, .. } => assert_eq!(canonical.revision, 3),
        other => panic!("expected State, got {:?}", std::mem::discriminant(&other)),
    }
    assert_eq!(std::fs::read(&log_path).unwrap(), clean_bytes);
    drop(worker2);

    // Now corrupt a byte in the MIDDLE of frame 1 (followed by frames 2 and 3) -> MUST error, not truncate!
    let mut corrupted = clean_bytes;
    corrupted[42] ^= 0xFF;
    std::fs::write(&log_path, &corrupted).unwrap();
    assert!(load_canvas_state(&root, c).is_err());
}

#[test]
fn fetch_media_serves_chunked_verified_blobs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let (profile, _) = worker.identity();
    let c = cid(77);

    let _ = worker.send(LocalCommand::Create { canvas: c, name: "MediaChunks".into() }).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Canvas { .. }));

    // Write a 70 KiB blob (> 2x MAX_MEDIA_CHUNK_BYTES = 32 KiB) directly via ImportCanvas with MediaPlacement.
    let big_blob: Vec<u8> = (0..(70 * 1024usize)).map(|i| (i % 251) as u8).collect();
    let blob_hash = AssetHash::new(&sha256_hex(&big_blob)).unwrap();
    let c2 = cid(78);
    let mut world = WorldState::new(c2, profile, "WithMedia".into()).unwrap();
    let media = MediaPlacement {
        id: MediaId::new(&hex(99)).unwrap(),
        canvas: c2,
        owner: profile,
        layer: 0,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 100.0,
        height: 100.0,
        frames: vec![MediaFrame { hash: blob_hash, byte_len: big_blob.len() as u64, width: 16, height: 16, duration_ms: 100 }],
        looping: false,
        provenance: Provenance {
            source: MediaSource::Canvas { canvas: c, media: MediaId::new(&hex(98)).unwrap() },
            source_revision: 1,
            artifact_hash: blob_hash,
            authors: vec![Credit { profile, label: "Local".into() }],
        },
        preserve_alpha: false,
    };
    world
        .apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&hex(7001)).unwrap(),
                canvas: c2,
                author: profile,
                device: worker.identity().1,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::PlaceMedia { media: Box::new(media) },
            },
        })
        .unwrap();

    let _ = worker.send(LocalCommand::ImportCanvas { world: Box::new(world), view: None, blobs: vec![(blob_hash, big_blob.clone())], thumb: None }).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Canvas { .. }));

    let mut collected = Vec::new();
    let mut offset = 0u64;
    while collected.len() < big_blob.len() {
        let seq = worker.send(LocalCommand::FetchMedia { canvas: c2, hash: blob_hash, offset }).unwrap();
        match recv_event(&worker) {
            LocalEvent::MediaChunk { sequence, bytes, total } => {
                assert_eq!(sequence, seq);
                assert_eq!(total, big_blob.len() as u64);
                assert!(!bytes.is_empty() && bytes.len() <= wire::MAX_MEDIA_CHUNK_BYTES);
                offset += bytes.len() as u64;
                collected.extend_from_slice(&bytes);
            }
            other => panic!("expected MediaChunk, got {:?}", std::mem::discriminant(&other)),
        }
    }
    assert_eq!(collected, big_blob);
}

#[test]
fn corrupted_mid_log_payload_len_errors_without_truncating_later_frames() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let c = cid(56);
    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let (profile, _) = worker.identity();
    let _ = worker.send(LocalCommand::Create { canvas: c, name: "MidLenCorrupt".into() }).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::Canvas { .. }));
    let _ = worker.send(LocalCommand::Open(c)).unwrap();
    assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));
    for i in 1..=3u128 {
        let _ = worker.send(LocalCommand::Edit { canvas: c, action: Edit::AddStroke { stroke: make_stroke(c, profile, i, 0, false) } }).unwrap();
        assert!(matches!(recv_event(&worker), LocalEvent::Saved { .. }));
        assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));
    }
    drop(worker);

    let log_path = fs_util::events_log_path(&root, c);
    let mut bytes = std::fs::read(&log_path).unwrap();
    // Corrupt frame 1's payload_len (bytes 4..8) to a value larger than file_len (<= MAX_EVENT_BYTES)
    // while valid KLE1 frames 2 and 3 still follow!
    let bogus_len = (bytes.len() as u32).saturating_add(500);
    bytes[4..8].copy_from_slice(&bogus_len.to_le_bytes());
    std::fs::write(&log_path, &bytes).unwrap();

    // Read-only loader must reject, not treat as torn tail.
    assert!(load_canvas_state(&root, c).is_err());

    // Opening in LocalWorldWorker must return Error and preserve events.log verbatim (ZERO truncation).
    let worker2 = LocalWorldWorker::start(root).unwrap();
    let seq = worker2.send(LocalCommand::Open(c)).unwrap();
    assert!(matches!(recv_event(&worker2), LocalEvent::Error { sequence, .. } if sequence == seq));
    assert_eq!(std::fs::read(&log_path).unwrap(), bytes, "mid-log payload_len corruption must never truncate events.log");
}

#[test]
fn missing_events_log_errors_when_checkpoint_has_positive_log_offset() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let c = cid(57);
    {
        let worker = LocalWorldWorker::start(root.clone()).unwrap();
        let (profile, _) = worker.identity();
        let _ = worker.send(LocalCommand::Create { canvas: c, name: "MissingLog".into() }).unwrap();
        assert!(matches!(recv_event(&worker), LocalEvent::Canvas { .. }));
        let _ = worker.send(LocalCommand::Open(c)).unwrap();
        assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));
        for i in 1..=LOCAL_CHECKPOINT_STRIDE {
            let _ =
                worker.send(LocalCommand::Edit { canvas: c, action: Edit::AddStroke { stroke: make_stroke(c, profile, u128::from(i), 0, false) } }).unwrap();
            assert!(matches!(recv_event(&worker), LocalEvent::Saved { .. }));
            assert!(matches!(recv_event(&worker), LocalEvent::State { .. }));
        }
        let _ = worker.compact(c).unwrap();
        let _ = worker.send(LocalCommand::List).unwrap();
        assert!(matches!(recv_event(&worker), LocalEvent::Canvases { .. }));
    }

    let log_path = fs_util::events_log_path(&root, c);
    std::fs::remove_file(&log_path).unwrap();

    assert!(load_canvas_state(&root, c).is_err());
    assert!(load_canvas_state_full(&root, c).is_err());

    let worker2 = LocalWorldWorker::start(root).unwrap();
    let seq = worker2.send(LocalCommand::Open(c)).unwrap();
    assert!(matches!(recv_event(&worker2), LocalEvent::Error { sequence, .. } if sequence == seq));
    assert!(!log_path.exists(), "failed open must not recreate a bogus events.log at offset 0");
}
