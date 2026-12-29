#![cfg(not(target_arch = "wasm32"))]

use photocraft_room_client::{
    local_world::{
        LOCAL_CHECKPOINT_STRIDE, LocalCommand, LocalEvent, LocalWorldWorker, blob_path, canvas_dir, load_canvas_state, load_canvas_state_full,
        prepare_copy_world, read_blob, thumb_path, write_file_atomic,
    },
    world_queue::ViewerState,
};
use photocraft_scene::{
    Bookmark, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates, sha256_hex,
    shared::{AcceptedOp, DeviceId, Edit, OpId, PatchId, PatchKind, RasterPatch, ReviewState, WorldOp, WorldState, media::AssetHash},
};
use std::{
    fs::OpenOptions,
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::TryRecvError,
    },
    time::{Duration, Instant},
};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn cid(n: u128) -> CanvasId {
    CanvasId::new(&hex(n)).unwrap()
}

fn make_stroke(canvas: CanvasId, owner: OwnerId, id: u128) -> Stroke {
    Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0], [10.0, 15.0], [25.0, 5.0]],
        width: 3.5,
        color: Srgba { rgba: [0.2, 0.4, 0.9, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 0,
        preserve_alpha: false,
    }
}

fn recv(worker: &LocalWorldWorker) -> LocalEvent {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match worker.poll() {
            Ok(ev) => return ev,
            Err(TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "timed out waiting for LocalWorldWorker event");
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(TryRecvError::Disconnected) => panic!("LocalWorldWorker disconnected"),
        }
    }
}

fn expect_canvas(worker: &LocalWorldWorker) -> (u64, photocraft_scene::world_protocol::CanvasSummary) {
    match recv(worker) {
        LocalEvent::Canvas { sequence, info } => (sequence, info),
        other => panic!("expected Canvas, got {:?}", std::mem::discriminant(&other)),
    }
}

fn expect_canvases(worker: &LocalWorldWorker) -> Vec<photocraft_scene::world_protocol::CanvasSummary> {
    match recv(worker) {
        LocalEvent::Canvases { items, .. } => items,
        other => panic!("expected Canvases, got {:?}", std::mem::discriminant(&other)),
    }
}

fn expect_trash(worker: &LocalWorldWorker) -> Vec<photocraft_scene::world_protocol::TrashedCanvas> {
    match recv(worker) {
        LocalEvent::Trash { items, .. } => items,
        other => panic!("expected Trash, got {:?}", std::mem::discriminant(&other)),
    }
}

fn expect_state(worker: &LocalWorldWorker) -> (photocraft_scene::world_protocol::CanvasSummary, Arc<WorldState>, Arc<WorldState>, Option<ViewerState>) {
    match recv(worker) {
        LocalEvent::State { info, canonical, display, view } => (info, canonical, display, view),
        other => panic!("expected State, got {:?}", std::mem::discriminant(&other)),
    }
}

fn expect_saved(worker: &LocalWorldWorker) -> (u64, WorldOp) {
    match recv(worker) {
        LocalEvent::Saved { sequence, operation } => (sequence, operation),
        other => panic!("expected Saved, got {:?}", std::mem::discriminant(&other)),
    }
}

fn expect_error(worker: &LocalWorldWorker, expected_seq: u64) {
    match recv(worker) {
        LocalEvent::Error { sequence, .. } => assert_eq!(sequence, expected_seq),
        other => panic!("expected Error, got {:?}", std::mem::discriminant(&other)),
    }
}

fn expect_deleted(worker: &LocalWorldWorker, expected_seq: u64, expected_canvas: CanvasId) {
    match recv(worker) {
        LocalEvent::Deleted { sequence, canvas } => {
            assert_eq!(sequence, expected_seq);
            assert_eq!(canvas, expected_canvas);
        }
        other => panic!("expected Deleted, got {:?}", std::mem::discriminant(&other)),
    }
}

fn expect_purged(worker: &LocalWorldWorker, expected_seq: u64, expected_canvas: CanvasId) {
    match recv(worker) {
        LocalEvent::Purged { sequence, canvas } => {
            assert_eq!(sequence, expected_seq);
            assert_eq!(canvas, expected_canvas);
        }
        other => panic!("expected Purged, got {:?}", std::mem::discriminant(&other)),
    }
}

fn populate_crud_canvas(root: &std::path::Path, canvas: CanvasId, mask_hash: AssetHash, mask_png: &[u8]) -> OwnerId {
    let wakeups = Arc::new(AtomicUsize::new(0));
    let worker = LocalWorldWorker::start(root.to_path_buf()).unwrap();
    let w = Arc::clone(&wakeups);
    worker.set_wakeup(Arc::new(move || {
        w.fetch_add(1, Ordering::Relaxed);
    }));
    let (profile, _) = worker.identity();

    let create_seq = worker.send(LocalCommand::Create { canvas, name: "Sketchbook 1".into() }).unwrap();
    let (seq, info) = expect_canvas(&worker);
    assert_eq!(seq, create_seq);
    assert_eq!(info.canvas, canvas);
    assert_eq!(info.name, "Sketchbook 1");
    assert_eq!(info.revision, 0);
    assert_eq!(info.epoch, 1);

    let _ = worker.send(LocalCommand::Open(canvas)).unwrap();
    let _ = expect_state(&worker);

    let op_id = OpId::new(&hex(9001)).unwrap();
    let s_seq = worker.edit_with_id(canvas, op_id, Edit::AddStroke { stroke: make_stroke(canvas, profile, 1) }).unwrap();
    let (saved_seq, op) = expect_saved(&worker);
    assert_eq!(saved_seq, s_seq);
    assert_eq!(op.id, op_id);
    let _ = expect_state(&worker);

    let patch = RasterPatch {
        id: PatchId::new(&hex(501)).unwrap(),
        canvas,
        owner: profile,
        layer: 0,
        anchor: RegionKey::default(),
        offset: [10.0, 20.0],
        width: 64.0,
        height: 64.0,
        pixel_w: 64,
        pixel_h: 64,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.9, 0.2, 0.1, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
        preserve_alpha: false,
    };
    let p_seq = worker.add_patch(canvas, patch, vec![(mask_hash, mask_png.to_vec())]).unwrap();
    assert_eq!(expect_saved(&worker).0, p_seq);
    let _ = expect_state(&worker);
    assert_eq!(worker.cached_patch_blob(canvas, mask_hash).as_deref().map(Vec::as_slice), Some(mask_png));
    assert!(blob_path(root, canvas, mask_hash).is_file());

    let _ = worker.send(LocalCommand::Edit { canvas, action: Edit::Rename { name: "Final Illustration".into(), expected_revision: 0 } }).unwrap();
    let _ = expect_saved(&worker);
    let _ = expect_state(&worker);

    let view = ViewerState {
        camera: coordinates::home(canvas),
        bookmarks: vec![Bookmark { name: "Detail".into(), camera: coordinates::home(canvas) }],
        review: ReviewState::first_visit(canvas, profile, 3).ok(),
        bookmarks_updated_ms: 1234,
        prefs_dirty: false,
        hidden_layers: 0b0000_0010,
        active_layer: 3,
    };
    let v_seq = worker.save_view(canvas, view).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::ViewSaved { sequence, canvas: c } if sequence == v_seq && c == canvas));

    write_file_atomic(&thumb_path(root, canvas), b"local-thumb-bytes").unwrap();
    assert!(wakeups.load(Ordering::Relaxed) > 0);
    profile
}

#[test]
fn crud_view_persistence_and_patch_blobs_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-canvases");
    let canvas = cid(1);
    let mask_png = b"synthetic-flood-fill-mask-payload-bytes-0123456789".to_vec();
    let mask_hash = AssetHash::new(&sha256_hex(&mask_png)).unwrap();

    let profile = populate_crud_canvas(&root, canvas, mask_hash, &mask_png);

    let worker2 = LocalWorldWorker::start(root.clone()).unwrap();
    assert_eq!(worker2.identity().0, profile);

    let _ = worker2.send(LocalCommand::List).unwrap();
    let items = expect_canvases(&worker2);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].canvas, canvas);
    assert_eq!(items[0].name, "Final Illustration");
    assert_eq!(items[0].initial_name, "Sketchbook 1");
    assert_eq!(items[0].revision, 3);

    let _ = worker2.send(LocalCommand::Open(canvas)).unwrap();
    let (info, canonical, display, view) = expect_state(&worker2);
    assert_eq!(info.revision, 3);
    assert_eq!(canonical.strokes.len(), 1);
    assert_eq!(canonical.patches.len(), 1);
    assert_eq!(display.name, "Final Illustration");
    let view = view.expect("saved view.json must reload");
    assert_eq!(view.bookmarks.len(), 1);
    assert_eq!(view.hidden_layers, 0b0000_0010);
    assert_eq!(view.active_layer, 3);

    let r_seq = worker2.read_patch_blob(canvas, mask_hash).unwrap();
    match recv(&worker2) {
        LocalEvent::PatchBlob { sequence, canvas: c, hash, bytes } => {
            assert_eq!(sequence, r_seq);
            assert_eq!(c, canvas);
            assert_eq!(hash, mask_hash);
            assert_eq!(bytes.as_slice(), mask_png.as_slice());
        }
        other => panic!("expected PatchBlob, got {:?}", std::mem::discriminant(&other)),
    }
    assert_eq!(read_blob(&root, canvas, mask_hash).unwrap().as_deref(), Some(mask_png.as_slice()));
    assert_eq!(std::fs::read(thumb_path(&root, canvas)).unwrap(), b"local-thumb-bytes");
}

#[test]
fn crash_recovery_on_truncated_events_log_tail_preserves_earlier_strokes_and_reconciles_index() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("crash-recovery");
    let canvas = cid(42);

    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let (profile, _) = worker.identity();
    let _ = worker.send(LocalCommand::Create { canvas, name: "CrashSafe".into() }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Canvas { .. }));
    let _ = worker.send(LocalCommand::Open(canvas)).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::State { .. }));

    for i in 1..=5u128 {
        let _ = worker.send(LocalCommand::Edit { canvas, action: Edit::AddStroke { stroke: make_stroke(canvas, profile, i) } }).unwrap();
        assert!(matches!(recv(&worker), LocalEvent::Saved { .. }));
        assert!(matches!(recv(&worker), LocalEvent::State { .. }));
    }
    drop(worker);

    let log_path = canvas_dir(&root, canvas).join("events.log");
    let original_bytes = std::fs::read(&log_path).unwrap();

    // Case 1: Truncated partial header (7 trailing bytes).
    {
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(b"KLE1\x99\x00\x00").unwrap();
    }
    let w2 = LocalWorldWorker::start(root.clone()).unwrap();
    let _ = w2.send(LocalCommand::Open(canvas)).unwrap();
    match recv(&w2) {
        LocalEvent::State { canonical, .. } => {
            assert_eq!(canonical.revision, 5);
            assert_eq!(canonical.strokes.len(), 5);
        }
        other => panic!("expected State, got {:?}", std::mem::discriminant(&other)),
    }
    assert_eq!(std::fs::read(&log_path).unwrap(), original_bytes);

    // Drawing stroke 6 after tail repair must succeed and persist cleanly!
    let _ = w2.send(LocalCommand::Edit { canvas, action: Edit::AddStroke { stroke: make_stroke(canvas, profile, 6) } }).unwrap();
    assert!(matches!(recv(&w2), LocalEvent::Saved { .. }));
    assert!(matches!(recv(&w2), LocalEvent::State { .. }));
    drop(w2);

    // Case 2: Trailing complete-length frame with corrupted checksum (power loss mid-flush).
    let after_six = std::fs::read(&log_path).unwrap();
    {
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(b"KLE1").unwrap();
        f.write_all(&12u32.to_le_bytes()).unwrap();
        f.write_all(&[0x11u8; 32]).unwrap();
        f.write_all(b"corrupt-tail").unwrap();
    }
    let w3 = LocalWorldWorker::start(root.clone()).unwrap();
    let _ = w3.send(LocalCommand::Open(canvas)).unwrap();
    match recv(&w3) {
        LocalEvent::State { canonical, .. } => {
            assert_eq!(canonical.revision, 6);
            assert_eq!(canonical.strokes.len(), 6);
        }
        other => panic!("expected State, got {:?}", std::mem::discriminant(&other)),
    }
    assert_eq!(std::fs::read(&log_path).unwrap(), after_six);
}

#[test]
fn checkpoint_compaction_fast_open_and_full_history_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("compaction");
    let canvas = cid(99);
    let total_strokes = LOCAL_CHECKPOINT_STRIDE + 12;

    {
        let worker = LocalWorldWorker::start(root.clone()).unwrap();
        let (profile, _) = worker.identity();
        let _ = worker.send(LocalCommand::Create { canvas, name: "BigHistory".into() }).unwrap();
        assert!(matches!(recv(&worker), LocalEvent::Canvas { .. }));
        let _ = worker.send(LocalCommand::Open(canvas)).unwrap();
        assert!(matches!(recv(&worker), LocalEvent::State { .. }));

        for i in 1..=total_strokes {
            let _ = worker.send(LocalCommand::Edit { canvas, action: Edit::AddStroke { stroke: make_stroke(canvas, profile, u128::from(i)) } }).unwrap();
            assert!(matches!(recv(&worker), LocalEvent::Saved { .. }));
            assert!(matches!(recv(&worker), LocalEvent::State { .. }));
        }
        // Wait for background checkpoint writer to finish on Drop.
    }

    // Fast read-only loader uses checkpoint.kz1 (base_revision == LOCAL_CHECKPOINT_STRIDE) + 12 tail events.
    let fast = load_canvas_state(&root, canvas).unwrap();
    assert_eq!(fast.revision, total_strokes);
    assert_eq!(fast.strokes.len(), total_strokes as usize);
    assert_eq!(fast.base_revision(), LOCAL_CHECKPOINT_STRIDE);
    assert!(!fast.has_full_history());

    // Full read-only loader replays from revision 0 through all events.
    let full = load_canvas_state_full(&root, canvas).unwrap();
    assert_eq!(full.revision, total_strokes);
    assert_eq!(full.strokes.len(), total_strokes as usize);
    assert!(full.has_full_history());
    assert_eq!(full.replay_to(10).unwrap().strokes.len(), 10);

    // Worker Open fast-loads, then LoadFullHistory switches to base_revision == 0!
    let worker2 = LocalWorldWorker::start(root.clone()).unwrap();
    let _ = worker2.send(LocalCommand::Open(canvas)).unwrap();
    match recv(&worker2) {
        LocalEvent::State { canonical, .. } => {
            assert_eq!(canonical.revision, total_strokes);
            assert_eq!(canonical.base_revision(), LOCAL_CHECKPOINT_STRIDE);
        }
        other => panic!("expected fast-loaded State, got {:?}", std::mem::discriminant(&other)),
    }

    let _ = worker2.load_full_history(canvas).unwrap();
    match recv(&worker2) {
        LocalEvent::State { canonical, .. } => {
            assert_eq!(canonical.revision, total_strokes);
            assert!(canonical.has_full_history());
            assert_eq!(canonical.replay_to(1).unwrap().strokes.len(), 1);
        }
        other => panic!("expected full-history State, got {:?}", std::mem::discriminant(&other)),
    }

    // Explicit Compact writes a checkpoint at latest revision (`total_strokes`).
    let _ = worker2.compact(canvas).unwrap();
    let _ = worker2.send(LocalCommand::List).unwrap();
    assert!(matches!(recv(&worker2), LocalEvent::Canvases { .. }));
    let fast2 = load_canvas_state(&root, canvas).unwrap();
    assert_eq!(fast2.base_revision(), total_strokes);
    assert_eq!(fast2.revision, total_strokes);
}

#[test]
fn trash_restore_and_permanent_purge_enforce_safety_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("trash-lifecycle");
    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let canvas = cid(333);

    let _ = worker.send(LocalCommand::Create { canvas, name: "Temporary".into() }).unwrap();
    let _ = expect_canvas(&worker);
    assert!(canvas_dir(&root, canvas).is_dir());

    // Cannot permanently purge an active (non-trashed) canvas!
    let bad_purge = worker.send(LocalCommand::PurgeTrashed { canvas }).unwrap();
    expect_error(&worker, bad_purge);
    assert!(canvas_dir(&root, canvas).is_dir());

    // Stale expected_epoch on Delete is rejected.
    let bad_del = worker.send(LocalCommand::Delete { canvas, expected_epoch: 99 }).unwrap();
    expect_error(&worker, bad_del);

    // Delete (move to Trash) keeps files on disk.
    let del_seq = worker.send(LocalCommand::Delete { canvas, expected_epoch: 1 }).unwrap();
    expect_deleted(&worker, del_seq, canvas);
    assert!(canvas_dir(&root, canvas).is_dir());

    let _ = worker.send(LocalCommand::Trash).unwrap();
    let trashed = expect_trash(&worker);
    assert_eq!(trashed.len(), 1);
    assert_eq!(trashed[0].canvas, canvas);
    let owner_epoch = trashed[0].owner_epoch;
    assert_eq!(owner_epoch, 2);

    // Restore from Trash restores active canvas with incremented epoch.
    let rest_seq = worker.send(LocalCommand::RestoreOriginal { canvas, expected_epoch: owner_epoch }).unwrap();
    let (got_seq, info) = expect_canvas(&worker);
    assert_eq!(got_seq, rest_seq);
    assert_eq!(info.canvas, canvas);
    assert_eq!(info.epoch, 3);

    // Delete again, then Permanently Purge from disk!
    let del2 = worker.send(LocalCommand::Delete { canvas, expected_epoch: info.epoch }).unwrap();
    expect_deleted(&worker, del2, canvas);

    let purge_seq = worker.send(LocalCommand::PurgeTrashed { canvas }).unwrap();
    expect_purged(&worker, purge_seq, canvas);
    assert!(!canvas_dir(&root, canvas).exists(), "purged local canvas directory must be removed from disk");

    let _ = worker.send(LocalCommand::Trash).unwrap();
    assert!(expect_trash(&worker).is_empty());
}

#[test]
fn copy_to_local_import_canvas_preserves_strokes_patches_view_and_thumb_atomically() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("copy-to-local");
    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let (local_profile, local_device) = worker.identity();

    let remote_owner = OwnerId::new(&hex(8888)).unwrap();
    let remote_dev = DeviceId::new(&hex(8889)).unwrap();
    let src_canvas = cid(700);
    let dst_canvas = cid(701);

    let mask_bytes = b"copy-to-local-fill-mask-bytes-999".to_vec();
    let mask_hash = AssetHash::new(&sha256_hex(&mask_bytes)).unwrap();

    let mut shared = WorldState::new(src_canvas, remote_owner, "Cloud Drawing".into()).unwrap();
    shared
        .apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&hex(5001)).unwrap(),
                canvas: src_canvas,
                author: remote_owner,
                device: remote_dev,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: make_stroke(src_canvas, remote_owner, 1) },
            },
        })
        .unwrap();
    let patch = RasterPatch {
        id: PatchId::new(&hex(5002)).unwrap(),
        canvas: src_canvas,
        owner: remote_owner,
        layer: 0,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 32.0,
        height: 32.0,
        pixel_w: 32,
        pixel_h: 32,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.0, 0.8, 0.3, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_bytes.len() as u64 },
        preserve_alpha: false,
    };
    shared
        .apply(&AcceptedOp {
            revision: 2,
            op: WorldOp {
                id: OpId::new(&hex(5003)).unwrap(),
                canvas: src_canvas,
                author: remote_owner,
                device: remote_dev,
                sequence: 2,
                authority_epoch: 1,
                action: Edit::AddPatch { patch: Box::new(patch) },
            },
        })
        .unwrap();

    let shared_view = ViewerState {
        camera: coordinates::home(src_canvas),
        bookmarks: vec![Bookmark { name: "Hero".into(), camera: coordinates::home(src_canvas) }],
        review: ReviewState::first_visit(src_canvas, remote_owner, 2).ok(),
        bookmarks_updated_ms: 55,
        prefs_dirty: false,
        hidden_layers: 0,
        active_layer: 1,
    };

    let (local_world, local_view) =
        prepare_copy_world(&shared, dst_canvas, local_profile, local_device, Some(remote_owner), Some("Cloud Drawing (Local)".into()), Some(&shared_view))
            .unwrap();

    let imp_seq = worker
        .send(LocalCommand::ImportCanvas {
            world: Box::new(local_world),
            view: local_view,
            blobs: vec![(mask_hash, mask_bytes.clone())],
            thumb: Some(b"copied-thumb-bin".to_vec()),
        })
        .unwrap();
    match recv(&worker) {
        LocalEvent::Canvas { sequence, info } => {
            assert_eq!(sequence, imp_seq);
            assert_eq!(info.canvas, dst_canvas);
            assert_eq!(info.name, "Cloud Drawing (Local)");
            assert_eq!(info.revision, 3);
        }
        other => panic!("expected imported Canvas, got {:?}", std::mem::discriminant(&other)),
    }

    // Reopen and undo stroke 1 (proving solo identity remap keeps undo/redo working).
    let _ = worker.send(LocalCommand::Open(dst_canvas)).unwrap();
    match recv(&worker) {
        LocalEvent::State { canonical, view, .. } => {
            assert_eq!(canonical.strokes.len(), 1);
            assert_eq!(canonical.patches.len(), 1);
            assert_eq!(view.unwrap().bookmarks[0].name, "Hero");
        }
        other => panic!("expected State, got {:?}", std::mem::discriminant(&other)),
    }
    assert_eq!(read_blob(&root, dst_canvas, mask_hash).unwrap().as_deref(), Some(mask_bytes.as_slice()));
    assert_eq!(std::fs::read(thumb_path(&root, dst_canvas)).unwrap(), b"copied-thumb-bin");

    let _ = worker
        .send(LocalCommand::Edit { canvas: dst_canvas, action: Edit::SetStrokeVisible { stroke: StrokeId::new(&hex(1)).unwrap(), visible: false } })
        .unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Saved { .. }));
    match recv(&worker) {
        LocalEvent::State { canonical, .. } => assert!(!canonical.strokes[&StrokeId::new(&hex(1)).unwrap()].visible),
        other => panic!("expected State, got {:?}", std::mem::discriminant(&other)),
    }
}

#[test]
fn scale_test_1550_local_canvases_list_open_draw_and_reopen_without_quota() {
    const TOTAL: u128 = 1550;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("scale-1550");

    // Seed 1,550 canvases directly in the catalog + on-disk sharded directories via LocalWorldWorker::Create
    // in bounded batches so we exercise the real production creation path and 2-hex sharding end-to-end.
    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let (profile, _) = worker.identity();
    for start in (1..=TOTAL).step_by(64) {
        let end = (start + 63).min(TOTAL);
        for i in start..=end {
            let _ = worker.send(LocalCommand::Create { canvas: cid(i), name: format!("Canvas {i:04}") }).unwrap();
        }
        for _ in start..=end {
            assert!(matches!(recv(&worker), LocalEvent::Canvas { .. }));
        }
    }

    // Measure uncapped listing of all 1,550 canvases!
    let list_started = Instant::now();
    let _ = worker.send(LocalCommand::List).unwrap();
    let items = match recv(&worker) {
        LocalEvent::Canvases { items, .. } => items,
        other => panic!("expected Canvases, got {:?}", std::mem::discriminant(&other)),
    };
    let list_elapsed = list_started.elapsed();
    assert_eq!(items.len(), TOTAL as usize, "all 1,550 canvases must be listed with zero cap");
    assert!(list_elapsed < Duration::from_secs(2), "listing 1,550 canvases took too long: {list_elapsed:?}");

    // Open canvas #1,550, draw on it, and reopen after worker restart!
    let target = cid(TOTAL);
    let _ = worker.send(LocalCommand::Open(target)).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::State { .. }));
    let _ = worker.send(LocalCommand::Edit { canvas: target, action: Edit::AddStroke { stroke: make_stroke(target, profile, 1) } }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Saved { .. }));
    assert!(matches!(recv(&worker), LocalEvent::State { .. }));
    drop(worker);

    // Restart worker, verify all 1,550 canvases list instantly and canvas #1,550 has its stroke.
    let worker2 = LocalWorldWorker::start(root).unwrap();
    let list2_started = Instant::now();
    let _ = worker2.send(LocalCommand::List).unwrap();
    match recv(&worker2) {
        LocalEvent::Canvases { items, .. } => {
            assert_eq!(items.len(), TOTAL as usize);
            assert_eq!(items[0].canvas, target, "most recently edited canvas should sort first");
        }
        other => panic!("expected Canvases, got {:?}", std::mem::discriminant(&other)),
    }
    assert!(list2_started.elapsed() < Duration::from_secs(2));

    let _ = worker2.send(LocalCommand::Open(target)).unwrap();
    match recv(&worker2) {
        LocalEvent::State { info, canonical, .. } => {
            assert_eq!(info.revision, 1);
            assert_eq!(canonical.strokes.len(), 1);
        }
        other => panic!("expected State, got {:?}", std::mem::discriminant(&other)),
    }
}

#[test]
fn deep_windows_long_path_canonicalization_supports_over_260_chars() {
    let tmp = tempfile::tempdir().unwrap();
    // Build a deeply nested uncanonicalized root so canvas files & blobs exceed Windows' 260-char MAX_PATH (`HIC-13`).
    let mut root = tmp.path().to_path_buf();
    for i in 0..6 {
        root = root.join(format!("komaphone_long_path_segment_{i:02}_abcdefghijklmno"));
    }
    let canvas = cid(0xDEAD_BEEF);
    let mask_png = b"long-path-patch-mask-bytes-0123456789".to_vec();
    let mask_hash = AssetHash::new(&sha256_hex(&mask_png)).unwrap();

    let uncanonical_thumb = thumb_path(&root, canvas);
    let uncanonical_blob = blob_path(&root, canvas, mask_hash);
    assert!(
        uncanonical_thumb.as_os_str().len() > 270 && uncanonical_blob.as_os_str().len() > 320,
        "test paths must exceed 260 chars to verify HIC-13 canonicalization: thumb={}, blob={}",
        uncanonical_thumb.as_os_str().len(),
        uncanonical_blob.as_os_str().len()
    );

    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let (profile, _) = worker.identity();
    let _ = worker.send(LocalCommand::Create { canvas, name: "DeepPath".into() }).unwrap();
    let _ = expect_canvas(&worker);
    let _ = worker.send(LocalCommand::Open(canvas)).unwrap();
    let _ = expect_state(&worker);
    let _ = worker.send(LocalCommand::Edit { canvas, action: Edit::AddStroke { stroke: make_stroke(canvas, profile, 1) } }).unwrap();
    let _ = expect_saved(&worker);
    let _ = expect_state(&worker);

    let patch = RasterPatch {
        id: PatchId::new(&hex(710)).unwrap(),
        canvas,
        owner: profile,
        layer: 0,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 16.0,
        height: 16.0,
        pixel_w: 16,
        pixel_h: 16,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.2, 0.6, 0.9, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
        preserve_alpha: false,
    };
    let _ = worker.add_patch(canvas, patch, vec![(mask_hash, mask_png.clone())]).unwrap();
    let _ = expect_saved(&worker);
    let _ = expect_state(&worker);

    let view = ViewerState {
        camera: coordinates::home(canvas),
        bookmarks: vec![],
        review: ReviewState::first_visit(canvas, profile, 2).ok(),
        bookmarks_updated_ms: 0,
        prefs_dirty: false,
        hidden_layers: 0,
        active_layer: 0,
    };
    let _ = worker.save_view(canvas, view).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::ViewSaved { .. }));

    // Exercise direct public helpers using the UNCANONICALIZED `root` (not `worker.root()`).
    write_file_atomic(&thumb_path(&root, canvas), b"long-path-thumb").unwrap();
    drop(worker);

    assert_eq!(read_blob(&root, canvas, mask_hash).unwrap().as_deref(), Some(mask_png.as_slice()));
    let loaded = load_canvas_state(&root, canvas).unwrap();
    assert_eq!(loaded.revision, 2);
    assert_eq!(loaded.strokes.len(), 1);
    assert_eq!(loaded.patches.len(), 1);
    let full = load_canvas_state_full(&root, canvas).unwrap();
    assert_eq!(full.revision, 2);
    assert!(full.has_full_history());
}

#[test]
fn open_reconciles_stale_sqlite_index_when_events_log_is_ahead_after_crash() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("reconcile");
    let canvas = cid(812);

    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let (profile, _) = worker.identity();
    let _ = worker.send(LocalCommand::Create { canvas, name: "BeforeCrash".into() }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Canvas { .. }));
    let _ = worker.send(LocalCommand::Open(canvas)).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::State { .. }));
    for i in 1..=4u128 {
        let _ = worker.send(LocalCommand::Edit { canvas, action: Edit::AddStroke { stroke: make_stroke(canvas, profile, i) } }).unwrap();
        assert!(matches!(recv(&worker), LocalEvent::Saved { .. }));
        assert!(matches!(recv(&worker), LocalEvent::State { .. }));
    }
    let _ = worker.send(LocalCommand::Edit { canvas, action: Edit::Rename { name: "AfterCrashRename".into(), expected_revision: 0 } }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Saved { .. }));
    assert!(matches!(recv(&worker), LocalEvent::State { .. }));
    drop(worker);

    // Simulate a crash right after `events.log` sync and BEFORE `index.sqlite3` updated past rev 2.
    {
        let (conn, _) = photocraft_sqlite::open_and_harden(root.join("index.sqlite3"), false, None).unwrap();
        conn.execute("UPDATE canvases SET revision = 2, name = 'BeforeCrash', name_lower = 'beforecrash' WHERE canvas = ?1", [canvas.as_str()]).unwrap();
    }

    let worker2 = LocalWorldWorker::start(root).unwrap();
    let _ = worker2.send(LocalCommand::Open(canvas)).unwrap();
    match recv(&worker2) {
        LocalEvent::State { info, canonical, .. } => {
            assert_eq!(canonical.revision, 5);
            assert_eq!(info.revision, 5);
            assert_eq!(info.name, "AfterCrashRename");
        }
        other => panic!("expected reconciled State, got {:?}", std::mem::discriminant(&other)),
    }
    let _ = worker2.send(LocalCommand::List).unwrap();
    match recv(&worker2) {
        LocalEvent::Canvases { items, .. } => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].revision, 5);
            assert_eq!(items[0].name, "AfterCrashRename");
        }
        other => panic!("expected Canvases, got {:?}", std::mem::discriminant(&other)),
    }
}

#[test]
fn archive_import_preserves_import_origin_and_allows_subsequent_local_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("archive-import");
    let worker = LocalWorldWorker::start(root.clone()).unwrap();
    let (local_profile, _) = worker.identity();

    let orig_owner = OwnerId::new(&hex(6001)).unwrap();
    let orig_dev = DeviceId::new(&hex(6002)).unwrap();
    let orig_peer = OwnerId::new(&hex(6003)).unwrap();
    let orig_peer_dev = DeviceId::new(&hex(6004)).unwrap();
    let archive_src = cid(6010);
    let restored_id = cid(6011);

    let mut archive_world = WorldState::new(archive_src, orig_owner, "Archive Piece".into()).unwrap();
    archive_world
        .apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&hex(6101)).unwrap(),
                canvas: archive_src,
                author: orig_owner,
                device: orig_dev,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: make_stroke(archive_src, orig_owner, 1) },
            },
        })
        .unwrap();
    archive_world
        .apply(&AcceptedOp {
            revision: 2,
            op: WorldOp {
                id: OpId::new(&hex(6102)).unwrap(),
                canvas: archive_src,
                author: orig_peer,
                device: orig_peer_dev,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: make_stroke(archive_src, orig_peer, 2) },
            },
        })
        .unwrap();

    let imported = archive_world.import_to(restored_id, local_profile).unwrap();
    assert!(imported.import_origin.is_some());

    let seq = worker.send(LocalCommand::ImportCanvas { world: Box::new(imported), view: None, blobs: vec![], thumb: None }).unwrap();
    match recv(&worker) {
        LocalEvent::Canvas { sequence, info } => {
            assert_eq!(sequence, seq);
            assert_eq!(info.canvas, restored_id);
            assert!(info.import_origin.is_some());
            assert_eq!(info.revision, 2);
        }
        other => panic!("expected Canvas, got {:?}", std::mem::discriminant(&other)),
    }

    let _ = worker.send(LocalCommand::Open(restored_id)).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::State { .. }));

    // New local stroke on top of imported archive prefix succeeds and can be undone locally.
    let new_stroke = make_stroke(restored_id, local_profile, 999);
    let _ = worker.send(LocalCommand::Edit { canvas: restored_id, action: Edit::AddStroke { stroke: new_stroke.clone() } }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Saved { .. }));
    match recv(&worker) {
        LocalEvent::State { canonical, .. } => {
            assert_eq!(canonical.revision, 3);
            assert_eq!(canonical.strokes.len(), 3);
        }
        other => panic!("expected State, got {:?}", std::mem::discriminant(&other)),
    }

    let _ = worker.send(LocalCommand::Edit { canvas: restored_id, action: Edit::SetStrokeVisible { stroke: new_stroke.id, visible: false } }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Saved { .. }));
    match recv(&worker) {
        LocalEvent::State { canonical, .. } => assert!(!canonical.strokes[&new_stroke.id].visible),
        other => panic!("expected State, got {:?}", std::mem::discriminant(&other)),
    }
}

#[test]
fn rejects_duplicate_ids_missing_blobs_wrong_owner_and_unopened_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("rejections");
    let worker = LocalWorldWorker::start(root).unwrap();
    let (profile, _) = worker.identity();
    let c = cid(900);

    // Edit on unopened canvas fails cleanly.
    let s1 = worker.send(LocalCommand::Edit { canvas: c, action: Edit::AddStroke { stroke: make_stroke(c, profile, 1) } }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Error { sequence, .. } if sequence == s1));

    // Create + duplicate Create fails cleanly.
    let _ = worker.send(LocalCommand::Create { canvas: c, name: "Original".into() }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Canvas { .. }));
    let dup = worker.send(LocalCommand::Create { canvas: c, name: "Dup".into() }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Error { sequence, .. } if sequence == dup));

    // Move to Trash; creating with same ID while in Trash must STILL fail cleanly!
    let _ = worker.send(LocalCommand::Delete { canvas: c, expected_epoch: 1 }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Deleted { .. }));
    let dup_trash = worker.send(LocalCommand::Create { canvas: c, name: "DupInTrash".into() }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Error { sequence, .. } if sequence == dup_trash));

    // ImportCanvas with wrong owner must fail cleanly.
    let foreign_owner = OwnerId::new(&hex(7777)).unwrap();
    let foreign_world = WorldState::new(cid(901), foreign_owner, "Foreign".into()).unwrap();
    let bad_owner = worker.send(LocalCommand::ImportCanvas { world: Box::new(foreign_world), view: None, blobs: vec![], thumb: None }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Error { sequence, .. } if sequence == bad_owner));

    // ImportCanvas missing a required patch blob must fail cleanly without leaving orphan dir.
    let c_missing = cid(902);
    let mask_bytes = b"missing-blob-bytes".to_vec();
    let mask_hash = AssetHash::new(&sha256_hex(&mask_bytes)).unwrap();
    let mut patch_world = WorldState::new(c_missing, profile, "MissingBlob".into()).unwrap();
    let patch = RasterPatch {
        id: PatchId::new(&hex(903)).unwrap(),
        canvas: c_missing,
        owner: profile,
        layer: 0,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 16.0,
        height: 16.0,
        pixel_w: 16,
        pixel_h: 16,
        kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_bytes.len() as u64 },
        preserve_alpha: false,
    };
    patch_world
        .apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&hex(904)).unwrap(),
                canvas: c_missing,
                author: profile,
                device: worker.identity().1,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddPatch { patch: Box::new(patch) },
            },
        })
        .unwrap();
    let bad_import = worker.send(LocalCommand::ImportCanvas { world: Box::new(patch_world), view: None, blobs: vec![], thumb: None }).unwrap();
    assert!(matches!(recv(&worker), LocalEvent::Error { sequence, .. } if sequence == bad_import));
    assert!(!canvas_dir(worker.root(), c_missing).exists());
}
