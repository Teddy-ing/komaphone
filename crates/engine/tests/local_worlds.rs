//! End-to-end Engine Seam tests for unlimited on-PC Local Canvases, mode switching,
//! shared-only command gating (`HIC-12`), remote sign-in/sign-out isolation,
//! offline exports/archive restore, local thumbnails, and lossless `Copy to Local`.
#![cfg(not(target_arch = "wasm32"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use photocraft_engine::worlds::{Account, Canvas, Viewer, WorldMode};
use photocraft_engine::{Session, world_flood_fill, world_media};
use photocraft_room_client::local_world;
use photocraft_scene::{
    Bookmark, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId,
    shared::{
        AcceptedOp, DeviceId, Edit, LayerBlendMode, MediaId, OpId, PatchId, PatchKind, RasterPatch, SourceId, Tour, TourId, TourStop, WorldOp, WorldState,
        media::{MediaFrame, MediaPlacement, MediaSource, Provenance},
    },
    world_protocol as wire,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn hex(n: u32) -> String {
    format!("{n:032x}")
}

fn until(session: &mut Session, timeout: Duration, mut pred: impl FnMut(&mut Session) -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        session.poll_worlds();
        if pred(session) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    session.poll_worlds();
    assert!(pred(session), "condition did not settle within {timeout:?} (error={:?}, notice={:?})", session.worlds.error, session.worlds.notice);
}

fn exec(session: &mut Session, id: &str, params: Value) -> Value {
    session.execute(id, params).unwrap_or_else(|e| panic!("command {id} failed: {e}"))
}

fn verify_local_drawing_and_review(session: &mut Session, local_dir: &std::path::Path, canvas_id: CanvasId) -> TourId {
    let box_stroke = StrokeId::new(&hex(101)).unwrap();
    exec(
        session,
        "komaphone.world.stroke",
        json!({
            "canvas": canvas_id,
            "id": box_stroke,
            "anchor": RegionKey::default(),
            "points": [[-40.0, -40.0], [40.0, -40.0], [40.0, 40.0], [-40.0, 40.0], [-40.0, -40.0]],
            "width": 8.0,
            "color": {"rgba": [0.0, 0.0, 0.0, 1.0]},
            "layer": 0
        }),
    );
    until(session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && s.worlds.active.as_ref().unwrap().canonical.revision >= 1);

    // 8-layer management: rename, opacity, blend mode, reorder, active & hidden layer.
    exec(session, "komaphone.world.updateLayer", json!({"layer": 1, "name": "Color Fills", "opacity": 0.8, "blend_mode": "multiply"}));
    exec(session, "komaphone.world.reorderLayers", json!({"layer": 1, "direction": "up"}));
    exec(session, "komaphone.world.setActiveLayer", json!({"layer": 1}));
    exec(session, "komaphone.world.setLayerHidden", json!({"layer": 3, "hidden": true}));
    until(session, Duration::from_secs(5), |s| {
        let active = s.worlds.active.as_ref().unwrap();
        !s.worlds.busy() && active.canonical.layers[1].name == "Color Fills" && active.canonical.layers[1].blend_mode == LayerBlendMode::Multiply
    });
    assert_eq!(session.worlds.active.as_ref().unwrap().viewer.active_layer, 1);
    assert_eq!(session.worlds.active.as_ref().unwrap().viewer.hidden_layers, 1u8 << 3);

    // Paint bucket flood fill (`AddPatch` + persisted PNG mask blob in blobs/<hash>.bin).
    let fill_res = exec(
        session,
        "komaphone.world.paintBucket",
        json!({
            "x": 64,
            "y": 64,
            "width": 128,
            "height": 128,
            "color": {"rgba": [1.0, 0.0, 0.0, 1.0]},
            "sampleAllLayers": true,
            "layer": 1
        }),
    );
    assert_eq!(fill_res["filled"], true);
    let patch_id = PatchId::new(fill_res["patch"].as_str().unwrap()).unwrap();
    until(session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && s.worlds.active.as_ref().unwrap().canonical.patches.contains_key(&patch_id));

    let patch_assets = session.worlds.active.as_ref().unwrap().canonical.patches[&patch_id].patch.typed_assets();
    assert!(!patch_assets.is_empty());
    for (hash, _, _) in &patch_assets {
        let bpath = local_world::blob_path(local_dir, canvas_id, *hash);
        assert!(bpath.is_file(), "expected local patch blob at {}", bpath.display());
    }

    // Undo & redo the paint bucket fill.
    exec(session, "komaphone.world.undo", json!({}));
    until(session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && !s.worlds.active.as_ref().unwrap().canonical.patches[&patch_id].visible);
    exec(session, "komaphone.world.redo", json!({}));
    until(session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && s.worlds.active.as_ref().unwrap().canonical.patches[&patch_id].visible);

    // Stroke copy & paste offline (without remote people directory).
    exec(session, "komaphone.world.stroke.copy", json!({"stroke": box_stroke}));
    exec(session, "komaphone.world.stroke.paste", json!({"anchor": RegionKey::default(), "offset": [120.0, 0.0], "scale": 0.5, "layer": 0}));
    until(session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && s.worlds.active.as_ref().unwrap().canonical.strokes.len() == 2);

    // Rename canvas, bookmarks, tour, catch-up review.
    exec(session, "komaphone.world.rename", json!({"canvas": canvas_id, "name": "Offline Masterpiece"}));
    exec(session, "komaphone.world.bookmark", json!({"name": "Center"}));
    exec(session, "komaphone.world.go", json!({"name": "Center"}));
    let tour_id = TourId::new(&hex(555)).unwrap();
    exec(
        session,
        "komaphone.world.tour.put",
        json!({
            "id": tour_id,
            "name": "Quick Tour",
            "stops": [
                {"camera": photocraft_scene::coordinates::home(canvas_id), "travel_ms": 0, "pause_ms": 200},
                {"camera": photocraft_scene::coordinates::home(canvas_id), "travel_ms": 200, "pause_ms": 200}
            ]
        }),
    );
    until(session, Duration::from_secs(5), |s| {
        let active = s.worlds.active.as_ref().unwrap();
        !s.worlds.busy() && active.info.name == "Offline Masterpiece" && active.canonical.tours.contains_key(&tour_id)
    });
    exec(session, "komaphone.world.tour.play", json!({"id": tour_id}));
    exec(session, "komaphone.world.tour.control", json!({"state": "cancel"}));

    exec(session, "komaphone.world.review.begin", json!({}));
    exec(session, "komaphone.world.review.scrub", json!({"revision": 1}));
    let changes = exec(session, "komaphone.world.review.changes", json!({"after": 0, "include_own": true}));
    assert!(!changes["changes"].as_array().unwrap().is_empty());
    exec(session, "komaphone.world.review.markSeen", json!({}));
    until(session, Duration::from_secs(5), |s| !s.worlds.busy());
    tour_id
}

fn verify_local_exports_and_restore(
    session: &mut Session,
    local_dir: &std::path::Path,
    export_dir: &std::path::Path,
    canvas_id: CanvasId,
    tour_id: TourId,
) -> CanvasId {
    let thumb_path = local_world::thumb_path(local_dir, canvas_id);
    until(session, Duration::from_secs(5), |s| {
        let _ = s.world_thumbnail(canvas_id);
        thumb_path.is_file() && s.world_thumbnail(canvas_id).ok().flatten().is_some_and(|t| t.revision > 0)
    });
    let thumb = session.world_thumbnail(canvas_id).unwrap().unwrap();
    assert!(thumb.rgba.as_chunks::<4>().0.iter().any(|px| px[0] > 200 && px[1] < 80 && px[2] < 80), "thumbnail must show red fill");

    let png_path = export_dir.join("local-view.png");
    exec(session, "komaphone.world.export", json!({"format": "png", "path": png_path.to_str().unwrap(), "width": 128, "height": 128}));
    until(session, Duration::from_secs(10), |s| s.worlds.assets.export.as_ref().is_some_and(|e| !e.busy));
    assert!(png_path.is_file(), "PNG export failed: {:?}", session.worlds.assets.export);
    let exported_png = image::open(&png_path).unwrap().into_rgba8();
    assert!(exported_png.pixels().any(|p| p.0[0] > 200 && p.0[1] < 80 && p.0[2] < 80), "PNG export must include flood fill");

    let gif_path = export_dir.join("local-tour.gif");
    exec(session, "komaphone.world.export", json!({"format": "gif", "path": gif_path.to_str().unwrap(), "tour": tour_id, "width": 64, "height": 64, "fps": 4}));
    until(session, Duration::from_secs(10), |s| s.worlds.assets.export.as_ref().is_some_and(|e| !e.busy));
    assert!(gif_path.is_file(), "GIF export failed: {:?}", session.worlds.assets.export);

    let archive_path = export_dir.join("local-archive");
    exec(session, "komaphone.world.export", json!({"format": "archive", "path": archive_path.to_str().unwrap()}));
    until(session, Duration::from_secs(10), |s| s.worlds.assets.export.as_ref().is_some_and(|e| !e.busy));
    assert!(archive_path.join("world.json").is_file(), "Archive export failed: {:?}", session.worlds.assets.export);

    let restore_res = exec(session, "komaphone.world.restore", json!({"path": archive_path.to_str().unwrap()}));
    let restored_id = CanvasId::new(restore_res["canvas"].as_str().unwrap()).unwrap();
    until(session, Duration::from_secs(10), |s| s.worlds.assets.export.as_ref().is_some_and(|e| !e.busy));
    assert!(session.worlds.assets.export.as_ref().unwrap().message.contains("Restored local canvas"), "Restore failed: {:?}", session.worlds.assets.export);
    assert!(session.worlds.items.iter().any(|i| i.canvas == restored_id), "Restored canvas must appear in Local catalog");
    exec(session, "komaphone.world.open", json!({"canvas": restored_id}));
    until(session, Duration::from_secs(5), |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == restored_id));
    let restored = session.worlds.active.as_ref().unwrap();
    assert_eq!(restored.canonical.strokes.len(), 2);
    assert_eq!(restored.canonical.patches.len(), 1);
    assert!(restored.canonical.import_origin.is_some());
    restored_id
}

fn verify_local_trash_and_purge(session: &mut Session, local_dir: &std::path::Path, restored_id: CanvasId) {
    assert!(session.execute("komaphone.world.purge", json!({"canvas": restored_id})).is_err(), "cannot purge active local canvas");
    exec(session, "komaphone.world.delete", json!({"canvas": restored_id, "expected_epoch": 1}));
    until(session, Duration::from_secs(5), |s| s.worlds.active.is_none() && s.worlds.trash.iter().any(|t| t.canvas == restored_id));

    let trash_epoch = session.worlds.trash.iter().find(|t| t.canvas == restored_id).unwrap().owner_epoch;
    exec(session, "komaphone.world.undelete", json!({"canvas": restored_id, "expected_epoch": trash_epoch}));
    until(session, Duration::from_secs(5), |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == restored_id));

    let restored_epoch = session.worlds.active.as_ref().unwrap().info.epoch;
    exec(session, "komaphone.world.delete", json!({"canvas": restored_id, "expected_epoch": restored_epoch}));
    until(session, Duration::from_secs(5), |s| s.worlds.active.is_none() && s.worlds.trash.iter().any(|t| t.canvas == restored_id));
    let dir_before_purge = local_world::canvas_dir(local_dir, restored_id);
    assert!(dir_before_purge.is_dir());
    exec(session, "komaphone.world.purge", json!({"canvas": restored_id}));
    until(session, Duration::from_secs(5), |s| !s.worlds.trash.iter().any(|t| t.canvas == restored_id));
    assert!(!dir_before_purge.exists(), "purged local canvas directory must be removed from disk");
}

#[test]
fn local_canvas_offline_full_e2e_lifecycle() {
    let root = tempfile::tempdir().unwrap();
    let local_dir = root.path().join("local-canvases");
    let export_dir = root.path().join("exports");
    std::fs::create_dir_all(&export_dir).unwrap();

    // 1. Offline Session: ONLY enable_local_worlds (no remote service, no sign-in).
    let mut session = Session::new();
    session.enable_local_worlds(local_dir.clone()).unwrap();
    assert!(!session.worlds.connected());
    assert!(session.worlds.local_available());
    assert!(session.worlds.local_account.is_some());
    assert_eq!(session.worlds.mode, WorldMode::Shared);

    // Switch to Local mode offline.
    let mode_res = exec(&mut session, "komaphone.world.mode", json!({"mode": "local"}));
    assert_eq!(mode_res["mode"], "local");
    assert_eq!(mode_res["changed"], true);
    assert!(session.worlds.is_local());
    assert!(session.worlds.ready());
    assert!(!session.worlds.connected());
    assert_eq!(session.worlds.active_account(), session.worlds.local_account.as_ref());

    // 2. Create Local Canvas -> auto-opens (and drains pending open request so `requests_pending` stays 0).
    let created = exec(&mut session, "komaphone.world.create", json!({"name": "Offline Sketch"}));
    let canvas_id = CanvasId::new(created["canvas"].as_str().unwrap()).unwrap();
    until(&mut session, Duration::from_secs(5), |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == canvas_id));
    assert_eq!(session.worlds.requests_pending(), 0, "local_open must not leak pending Info entries in worlds.requests");

    // 3–12. Full drawing, layers, fill, undo/redo, review, thumbnail, exports, restore, trash/purge.
    let tour_id = verify_local_drawing_and_review(&mut session, &local_dir, canvas_id);
    let restored_id = verify_local_exports_and_restore(&mut session, &local_dir, &export_dir, canvas_id, tour_id);
    verify_local_trash_and_purge(&mut session, &local_dir, restored_id);

    // 13. Cold restart verifies original canvas + thumbnail survive offline on PC.
    drop(session);
    let mut cold = Session::new();
    cold.enable_local_worlds(local_dir.clone()).unwrap();
    exec(&mut cold, "komaphone.world.mode", json!({"mode": "local"}));
    until(&mut cold, Duration::from_secs(5), |s| s.worlds.items.iter().any(|i| i.canvas == canvas_id));
    assert!(!cold.worlds.items.iter().any(|i| i.canvas == restored_id));
    // PERF-05: disk cache lookup runs asynchronously on the thumbnail worker (no UI-thread disk I/O),
    // returning None on the initial cold call and delivering the persisted thumb.bin upon poll.
    assert!(cold.world_thumbnail(canvas_id).unwrap().is_none(), "cold world_thumbnail must not block synchronously on disk I/O");
    until(&mut cold, Duration::from_secs(5), |s| s.world_thumbnail(canvas_id).ok().flatten().is_some_and(|t| t.revision > 0));
    let cached_thumb = cold.world_thumbnail(canvas_id).unwrap().expect("persisted thumb.bin must load asynchronously after cold restart");
    assert!(cached_thumb.revision > 0);
}

#[test]
fn shared_only_commands_are_gated_in_local_mode_and_bad_params_return_err() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::new();
    session.enable_local_worlds(root.path().join("local")).unwrap();
    exec(&mut session, "komaphone.world.mode", json!({"mode": "local"}));
    let created = exec(&mut session, "komaphone.world.create", json!({"name": "Gated Local"}));
    let canvas_id = CanvasId::new(created["canvas"].as_str().unwrap()).unwrap();
    until(&mut session, Duration::from_secs(5), |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == canvas_id));

    let shared_only = [
        ("komaphone.world.people", json!({})),
        ("komaphone.world.members", json!({})),
        ("komaphone.world.invite", json!({"recipient": hex(99)})),
        ("komaphone.world.previewInvite", json!({"code_or_token": "ABCD-EFGH"})),
        ("komaphone.world.accept", json!({"code_or_token": "ABCD-EFGH"})),
        ("komaphone.world.remove", json!({"member": hex(99)})),
        ("komaphone.world.leave", json!({})),
        ("komaphone.world.peers", json!({})),
        ("komaphone.world.presence", json!({"camera": photocraft_scene::coordinates::home(canvas_id), "preview": []})),
        ("komaphone.world.recovery", json!({})),
        ("komaphone.world.recovery.resume", json!({"canvas": canvas_id})),
        ("komaphone.world.remix.prepare", json!({"room": hex(1), "game": hex(2), "chain": 0})),
        ("komaphone.world.copyToLocal", json!({"canvas": canvas_id})),
    ];
    for (cmd_id, params) in shared_only {
        assert!(!session.is_enabled(cmd_id), "{cmd_id} must be disabled in Local mode");
        assert!(session.execute(cmd_id, params).is_err(), "{cmd_id} must return Err in Local mode");
    }

    // Invalid params on new commands must fail gracefully without panicking.
    for (cmd_id, bad) in [
        ("komaphone.world.mode", json!({})),
        ("komaphone.world.mode", json!({"mode": "cloud"})),
        ("komaphone.world.mode", json!({"mode": "local", "extra": true})),
        ("komaphone.world.purge", json!({})),
        ("komaphone.world.purge", json!({"canvas": "not-a-hex-id"})),
        ("komaphone.world.purge", json!({"canvas": hex(9999)})),
        ("komaphone.world.copyToLocal", json!({})),
        ("komaphone.world.copyToLocal", json!({"canvas": "bad"})),
        ("komaphone.world.copyToLocal.cancel", json!({"extra": 1})),
        ("komaphone.world.copyToLocal.cancel", json!({})),
    ] {
        assert!(session.execute(cmd_id, bad).is_err(), "{cmd_id} should reject invalid params");
    }

    // Switching to Shared mode makes purge rejected in Shared mode too.
    exec(&mut session, "komaphone.world.mode", json!({"mode": "shared"}));
    assert!(!session.is_enabled("komaphone.world.purge"));
    assert!(session.execute("komaphone.world.purge", json!({"canvas": canvas_id})).is_err());
}

#[test]
fn remote_sign_in_and_sign_out_never_interrupt_an_open_local_canvas() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::new();
    session.enable_worlds(root.path().join("world-queue.sqlite3"), Default::default()).unwrap();
    session.enable_local_worlds(root.path().join("local-canvases")).unwrap();

    // Open a Local Canvas while signed out.
    exec(&mut session, "komaphone.world.mode", json!({"mode": "local"}));
    let created = exec(&mut session, "komaphone.world.create", json!({"name": "Uninterrupted"}));
    let canvas_id = CanvasId::new(created["canvas"].as_str().unwrap()).unwrap();
    until(&mut session, Duration::from_secs(5), |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == canvas_id));

    let s1 = StrokeId::new(&hex(201)).unwrap();
    exec(
        &mut session,
        "komaphone.world.stroke",
        json!({
            "canvas": canvas_id,
            "id": s1,
            "anchor": RegionKey::default(),
            "points": [[0.0, 0.0], [20.0, 20.0]],
            "width": 5.0,
            "color": {"rgba": [0.1, 0.2, 0.3, 1.0]}
        }),
    );
    until(&mut session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && s.worlds.active.as_ref().unwrap().canonical.strokes.contains_key(&s1));
    let activation_before = session.worlds.activation;

    // Simulate Google sign-in + sign-out via rooms worker (which calls suspend_world_access + world_access).
    let remote_owner = OwnerId::new(&hex(801)).unwrap();
    let remote_dev = DeviceId::new(&hex(802)).unwrap();
    session.worlds.account = Some(Account { endpoint: "https://example.invalid".into(), profile: remote_owner, device: remote_dev });
    assert!(session.worlds.connected());
    assert!(session.worlds.is_local());
    assert_eq!(session.worlds.active_account(), session.worlds.local_account.as_ref());

    // Simulate sign-out clearing remote access while drawing Local Canvas!
    session.worlds.account = None;
    session.poll_worlds();
    assert!(!session.worlds.connected());
    assert!(session.worlds.is_local());
    assert_eq!(session.worlds.activation, activation_before);
    assert_eq!(session.worlds.active.as_ref().unwrap().info.canvas, canvas_id);
    assert!(session.worlds.error.is_none());

    // Drawing another stroke immediately after remote sign-out commits cleanly on PC!
    let s2 = StrokeId::new(&hex(202)).unwrap();
    exec(
        &mut session,
        "komaphone.world.stroke",
        json!({
            "canvas": canvas_id,
            "id": s2,
            "anchor": RegionKey::default(),
            "points": [[30.0, 0.0], [60.0, 10.0]],
            "width": 6.0,
            "color": {"rgba": [0.8, 0.1, 0.1, 1.0]}
        }),
    );
    until(&mut session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && s.worlds.active.as_ref().unwrap().canonical.strokes.contains_key(&s2));
    assert_eq!(session.worlds.active.as_ref().unwrap().canonical.strokes.len(), 2);

    // Switch to Shared while signed out (allowed so UI shows sign-in prompt), then switch back to Local.
    exec(&mut session, "komaphone.world.mode", json!({"mode": "shared"}));
    assert!(!session.worlds.is_local());
    assert!(!session.worlds.connected());
    assert!(session.worlds.active.is_none());

    exec(&mut session, "komaphone.world.mode", json!({"mode": "local"}));
    exec(&mut session, "komaphone.world.open", json!({"canvas": canvas_id}));
    until(&mut session, Duration::from_secs(5), |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == canvas_id));
    assert_eq!(session.worlds.active.as_ref().unwrap().canonical.strokes.len(), 2);
}

#[test]
fn copy_to_local_is_lossless_preserves_patches_layers_tours_bookmarks_and_undo() {
    let root = tempfile::tempdir().unwrap();
    let local_dir = root.path().join("local-canvases");
    let mut session = Session::new();
    session.enable_worlds(root.path().join("world-queue.sqlite3"), Default::default()).unwrap();
    session.enable_local_worlds(local_dir.clone()).unwrap();

    let remote_owner = OwnerId::new(&hex(901)).unwrap();
    let remote_dev = DeviceId::new(&hex(902)).unwrap();
    let src_canvas = CanvasId::new(&hex(903)).unwrap();
    let remote_account = Account { endpoint: "https://example.invalid".into(), profile: remote_owner, device: remote_dev };

    // Build a rich solo Shared Canvas containing stroke + layer blend mode + flood-fill RasterPatch + placed media + Tour.
    let mut world = WorldState::new(src_canvas, remote_owner, "Shared Master".into()).unwrap();
    let stroke_id = StrokeId::new(&hex(910)).unwrap();
    let stroke = Stroke {
        id: stroke_id,
        canvas: src_canvas,
        owner: remote_owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[-30.0, -30.0], [30.0, 30.0]],
        width: 10.0,
        color: Srgba { rgba: [0.0, 0.2, 0.9, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 2,
        preserve_alpha: false,
    };
    let (mask_png, mask_hash) = world_flood_fill::encode_gray8_png(&[255u8; 16], 4, 4).unwrap();
    let patch_id = PatchId::new(&hex(911)).unwrap();
    let patch = RasterPatch {
        id: patch_id,
        canvas: src_canvas,
        owner: remote_owner,
        layer: 1,
        anchor: RegionKey::default(),
        offset: [-10.0, -10.0],
        width: 20.0,
        height: 20.0,
        pixel_w: 4,
        pixel_h: 4,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.0, 0.8, 0.2, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
        preserve_alpha: false,
    };
    let media_png = world_media::encode_png(&world_media::WorldImage { width: 2, height: 2, pixels: vec![[1.0, 0.5, 0.0, 1.0]; 4] }).unwrap();
    let media_hash = world_media::media_asset_hash(&media_png).unwrap();
    let media_id = MediaId::new(&hex(912)).unwrap();
    let media = MediaPlacement {
        id: media_id,
        canvas: src_canvas,
        owner: remote_owner,
        anchor: RegionKey::default(),
        offset: [20.0, 20.0],
        width: 16.0,
        height: 16.0,
        frames: vec![MediaFrame { hash: media_hash, byte_len: media_png.len() as u64, width: 2, height: 2, duration_ms: 100 }],
        looping: false,
        provenance: Provenance {
            source: MediaSource::Gallery { entry: SourceId::new(&hex(913)).unwrap(), room: None, game: None, chain: 0, frame: None },
            source_revision: 1,
            artifact_hash: media_hash,
            authors: vec![photocraft_scene::shared::media::Credit { profile: remote_owner, label: "Artist".into() }],
        },
        layer: 0,
        preserve_alpha: false,
    };
    let tour_id = TourId::new(&hex(914)).unwrap();
    let tour = Tour {
        id: tour_id,
        canvas: src_canvas,
        name: "Vista".into(),
        revision: 0,
        stops: vec![TourStop { camera: photocraft_scene::coordinates::home(src_canvas), travel_ms: 0, pause_ms: 500, target: Some(stroke_id) }],
    };

    for (idx, action) in [
        Edit::AddStroke { stroke },
        Edit::UpdateLayer {
            layer: 2,
            name: "Blue Ink".into(),
            opacity: 0.9,
            locked: false,
            blend_mode: LayerBlendMode::Overlay,
            lock_alpha: false,
            expected_revision: 0,
        },
        Edit::AddPatch { patch: Box::new(patch) },
        Edit::PlaceMedia { media: Box::new(media) },
        Edit::PutTour { tour, expected_revision: 0 },
    ]
    .into_iter()
    .enumerate()
    {
        let rev = (idx + 1) as u64;
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(950 + idx as u32)).unwrap(),
                    canvas: src_canvas,
                    author: remote_owner,
                    device: remote_dev,
                    sequence: rev,
                    authority_epoch: 1,
                    action,
                },
            })
            .unwrap();
    }
    let original_hash = world.canonical_hash().unwrap();
    let world_arc = Arc::new(world);

    // Mount as open Shared Canvas + write verified media/patch PNGs into the scoped world_assets cache
    // (the exact cache populated by FetchMedia chunk downloads; white-box FetchMedia chunk test lives in worlds::local::tests).
    let scope_key = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(serde_json::to_vec(&(&remote_account, src_canvas)).unwrap()))
    };
    let scoped_cache = root.path().join("world-queue.media").join(scope_key);
    std::fs::create_dir_all(&scoped_cache).unwrap();
    std::fs::write(scoped_cache.join(format!("{}.png", mask_hash.as_str())), &mask_png).unwrap();
    std::fs::write(scoped_cache.join(format!("{}.png", media_hash.as_str())), &media_png).unwrap();

    session.worlds.account = Some(remote_account.clone());
    let summary = wire::CanvasSummary {
        canvas: src_canvas,
        owner: remote_owner,
        name: "Shared Master".into(),
        import_origin: None,
        initial_name: "Shared Master".into(),
        revision: world_arc.revision,
        epoch: 1,
        updated_ms: 1000,
    };
    session.worlds.items = vec![summary.clone()];
    session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world_arc),
        display: Arc::clone(&world_arc),
        pending: 0,
        viewer: Viewer {
            camera: photocraft_scene::coordinates::home(src_canvas),
            bookmarks: vec![Bookmark { name: "Origin".into(), camera: photocraft_scene::coordinates::home(src_canvas) }],
            review: None,
            hidden_layers: 0b0000_0010,
            active_layer: 2,
        },
        notice: None,
    });

    // 1. Solo Copy to Local with custom name!
    let copy_res = exec(&mut session, "komaphone.world.copyToLocal", json!({"canvas": src_canvas, "name": "PC Solo Copy"}));
    let local_canvas = CanvasId::new(copy_res["local_canvas"].as_str().unwrap()).unwrap();
    assert_eq!(copy_res["name"], "PC Solo Copy");

    until(&mut session, Duration::from_secs(10), |s| s.worlds.copy_to_local.as_ref().is_some_and(|st| !st.busy));
    let done = session.worlds.copy_to_local.as_ref().unwrap().done.clone().expect("solo copyToLocal must complete cleanly");
    assert_eq!(done.source_canvas, src_canvas);
    assert_eq!(done.local_canvas, local_canvas);
    assert_eq!(done.name, "PC Solo Copy");

    // Original Shared Canvas stays 100% untouched!
    assert_eq!(session.worlds.active.as_ref().unwrap().canonical.canonical_hash().unwrap(), original_hash);
    assert_eq!(session.worlds.active.as_ref().unwrap().info.canvas, src_canvas);

    // Pre-generated `thumb.bin` and both verified blobs exist inside `<local_root>/canvases/<aa>/<local_canvas>/`!
    assert!(local_world::thumb_path(&local_dir, local_canvas).is_file());
    assert_eq!(local_world::read_blob(&local_dir, local_canvas, mask_hash).unwrap().as_deref(), Some(mask_png.as_slice()));
    assert_eq!(local_world::read_blob(&local_dir, local_canvas, media_hash).unwrap().as_deref(), Some(media_png.as_slice()));

    // Same-tick switch to Local mode + open copied canvas!
    exec(&mut session, "komaphone.world.mode", json!({"mode": "local"}));
    exec(&mut session, "komaphone.world.open", json!({"canvas": local_canvas}));
    until(&mut session, Duration::from_secs(5), |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == local_canvas));
    {
        let local = session.worlds.active.as_ref().unwrap();
        let local_owner = session.worlds.local_account.as_ref().unwrap().profile;
        assert_eq!(local.info.name, "PC Solo Copy");
        assert_eq!(local.info.owner, local_owner);
        assert!(local.canonical.import_origin.is_none(), "solo copy must remap cleanly without ImportOrigin");
        assert_eq!(local.canonical.strokes.len(), 1);
        assert_eq!(local.canonical.patches.len(), 1);
        assert_eq!(local.canonical.media.len(), 1);
        assert_eq!(local.canonical.tours.len(), 1);
        assert_eq!(local.canonical.layers[2].name, "Blue Ink");
        assert_eq!(local.canonical.layers[2].blend_mode, LayerBlendMode::Overlay);
        assert_eq!(local.viewer.bookmarks.len(), 1);
        assert_eq!(local.viewer.bookmarks[0].name, "Origin");
        assert_eq!(local.viewer.bookmarks[0].camera.canvas, local_canvas);
        assert_eq!(local.viewer.camera.canvas, local_canvas);
        assert_eq!(local.viewer.hidden_layers, 0b0000_0010);
        assert_eq!(local.viewer.active_layer, 2);
    }

    // Local Undo & Redo work seamlessly on the solo copied artwork!
    exec(&mut session, "komaphone.world.undo", json!({}));
    until(&mut session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && !s.worlds.active.as_ref().unwrap().canonical.media[&media_id].visible);
    exec(&mut session, "komaphone.world.redo", json!({}));
    until(&mut session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && s.worlds.active.as_ref().unwrap().canonical.media[&media_id].visible);

    // 2. Multi-author Shared Canvas copyToLocal preserves ImportOrigin attribution!
    exec(&mut session, "komaphone.world.mode", json!({"mode": "shared"}));
    session.worlds.clear_copy_to_local();
    let friend = OwnerId::new(&hex(920)).unwrap();
    let friend_dev = DeviceId::new(&hex(921)).unwrap();
    let multi_canvas = CanvasId::new(&hex(922)).unwrap();
    let mut multi = WorldState::new(multi_canvas, remote_owner, "Collab Canvas".into()).unwrap();
    let s_mine = Stroke {
        id: StrokeId::new(&hex(923)).unwrap(),
        canvas: multi_canvas,
        owner: remote_owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0], [10.0, 10.0]],
        width: 4.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let s_friend = Stroke { id: StrokeId::new(&hex(924)).unwrap(), owner: friend, ..s_mine.clone() };
    multi
        .apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&hex(960)).unwrap(),
                canvas: multi_canvas,
                author: remote_owner,
                device: remote_dev,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: s_mine },
            },
        })
        .unwrap();
    multi
        .apply(&AcceptedOp {
            revision: 2,
            op: WorldOp {
                id: OpId::new(&hex(961)).unwrap(),
                canvas: multi_canvas,
                author: friend,
                device: friend_dev,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: s_friend },
            },
        })
        .unwrap();
    let multi_arc = Arc::new(multi);
    let multi_summary = wire::CanvasSummary {
        canvas: multi_canvas,
        owner: remote_owner,
        name: "Collab Canvas".into(),
        import_origin: None,
        initial_name: "Collab Canvas".into(),
        revision: multi_arc.revision,
        epoch: 1,
        updated_ms: 2000,
    };
    session.worlds.account = Some(remote_account);
    session.worlds.items = vec![multi_summary.clone()];
    session.worlds.active = Some(Canvas {
        info: multi_summary,
        canonical: Arc::clone(&multi_arc),
        display: Arc::clone(&multi_arc),
        pending: 0,
        viewer: Viewer { camera: photocraft_scene::coordinates::home(multi_canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });

    let multi_copy = exec(&mut session, "komaphone.world.copyToLocal", json!({"canvas": multi_canvas}));
    let multi_local_id = CanvasId::new(multi_copy["local_canvas"].as_str().unwrap()).unwrap();
    until(&mut session, Duration::from_secs(10), |s| s.worlds.copy_to_local.as_ref().is_some_and(|st| !st.busy));
    let multi_done = session.worlds.copy_to_local.as_ref().unwrap().done.clone().expect("multi-author copyToLocal must succeed");
    assert_eq!(multi_done.local_canvas, multi_local_id);

    exec(&mut session, "komaphone.world.mode", json!({"mode": "local"}));
    exec(&mut session, "komaphone.world.open", json!({"canvas": multi_local_id}));
    until(&mut session, Duration::from_secs(5), |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == multi_local_id));
    let copied_multi = session.worlds.active.as_ref().unwrap();
    let origin = copied_multi.canonical.import_origin.as_ref().expect("multi-author copy must preserve ImportOrigin");
    assert_eq!(origin.source_canvas, multi_canvas);
    assert_eq!(origin.actors.len(), 2);
    assert_eq!(copied_multi.canonical.strokes.len(), 2);
}

#[test]
fn local_thumbnails_persist_per_canvas_without_256_eviction_and_reload_cold() {
    let root = tempfile::tempdir().unwrap();
    let local_dir = root.path().join("local-canvases");
    let mut session = Session::new();
    session.enable_local_worlds(local_dir.clone()).unwrap();
    exec(&mut session, "komaphone.world.mode", json!({"mode": "local"}));

    // Create 36 Local Canvases (> 32 RAM LRU cap) with ink and verify all 36 render & persist `thumb.bin`.
    let mut ids = Vec::new();
    for idx in 1..=36u32 {
        let created = exec(&mut session, "komaphone.world.create", json!({"name": format!("Thumb {idx}")}));
        let cid = CanvasId::new(created["canvas"].as_str().unwrap()).unwrap();
        until(&mut session, Duration::from_secs(5), |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == cid));
        exec(
            &mut session,
            "komaphone.world.stroke",
            json!({
                "canvas": cid,
                "anchor": RegionKey::default(),
                "points": [[-20.0, 0.0], [20.0, 0.0]],
                "width": 12.0,
                "color": {"rgba": [0.9, 0.1, 0.1, 1.0]}
            }),
        );
        until(&mut session, Duration::from_secs(5), |s| !s.worlds.has_pending_edits() && s.worlds.active.as_ref().unwrap().canonical.revision == 1);
        ids.push(cid);
    }

    for &cid in &ids {
        let tpath = local_world::thumb_path(&local_dir, cid);
        until(&mut session, Duration::from_secs(5), |s| {
            let _ = s.world_thumbnail(cid);
            tpath.is_file() && s.world_thumbnail(cid).ok().flatten().is_some_and(|t| t.revision == 1)
        });
    }

    // All 36 `thumb.bin` files exist simultaneously on disk (zero eviction) and reload asynchronously on cold start (PERF-05).
    drop(session);
    let mut cold = Session::new();
    cold.enable_local_worlds(local_dir.clone()).unwrap();
    exec(&mut cold, "komaphone.world.mode", json!({"mode": "local"}));
    until(&mut cold, Duration::from_secs(5), |s| s.worlds.items.len() == 36);
    for &cid in &ids {
        assert!(local_world::thumb_path(&local_dir, cid).is_file());
        assert!(cold.world_thumbnail(cid).unwrap().is_none(), "cold local thumb.bin must not block UI thread synchronously");
        until(&mut cold, Duration::from_secs(5), |s| s.world_thumbnail(cid).ok().flatten().is_some_and(|t| t.revision == 1));
        let hit = cold.world_thumbnail(cid).unwrap().expect("cold local thumb.bin must hit asynchronously from disk");
        assert_eq!(hit.revision, 1);
    }
}
