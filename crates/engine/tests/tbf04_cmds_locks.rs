#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! TBF-04 engine command & `HIC-12` lock enforcement tests:
//! - `komaphone.world.updateLayer` (`blend_mode`, `lock_alpha`, field merging, blend change while locked)
//! - `lock_alpha` enforcement across `stroke`, `addPatch`, `world_commit_trusted_patch`, `paintBucket`,
//!   `stroke.paste` (`CopyStroke`), and `remix.place` / `remix.paste` (`PlaceMedia`)
//! - Per-device `undo` / `redo` unblocked under `lock_alpha`, still blocked under full `locked`.
use std::sync::Arc;

use base64::Engine;
use photocraft_engine::Session;
use photocraft_engine::world_flood_fill::encode_gray8_png;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaSource, Provenance};
use photocraft_scene::shared::patch::{PatchKind, RasterPatch};
use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, LayerBlendMode, MediaId, OpId, PatchId, WorldOp, WorldState};
use photocraft_scene::world_protocol as wire;
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates};
use serde_json::json;

fn hex(n: u128) -> String {
    format!("{n:032x}")
}
fn cid(n: u128) -> CanvasId {
    CanvasId::new(&hex(n)).unwrap()
}
fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(10 + n)).unwrap()
}
fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex(100 + n)).unwrap()
}
fn sid(n: u128) -> StrokeId {
    StrokeId::new(&hex(1_000 + n)).unwrap()
}
fn pid(n: u128) -> PatchId {
    PatchId::new(&hex(2_000 + n)).unwrap()
}
fn mid(n: u128) -> MediaId {
    MediaId::new(&hex(3_000 + n)).unwrap()
}

fn setup_session(root: &tempfile::TempDir, canvas: CanvasId, profile: OwnerId, device: DeviceId) -> Session {
    let mut s = Session::new();
    s.enable_worlds(root.path().join("worlds.sqlite3"), Default::default()).unwrap();
    let world = Arc::new(WorldState::new(canvas, profile, "TBF04 Lock Suite".into()).unwrap());
    s.worlds.account = Some(Account { endpoint: "http://127.0.0.1:1".into(), profile, device });
    s.world_open(canvas).unwrap();
    s.worlds.active = Some(Canvas {
        info: wire::CanvasSummary {
            canvas,
            owner: profile,
            name: world.name.clone(),
            initial_name: world.name.clone(),
            revision: 0,
            epoch: 1,
            import_origin: None,
            updated_ms: 0,
        },
        canonical: Arc::clone(&world),
        display: world,
        pending: 0,
        viewer: Viewer { camera: coordinates::home(canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });
    s
}

fn append_world_edit(world: &mut WorldState, writer: u128, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(writer)).unwrap();
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex(50_000 + u128::from(rev))).unwrap(),
                canvas: world.canvas,
                author: owner(writer),
                device: dev(writer),
                sequence: seq,
                authority_epoch: 1,
                action,
            },
        })
        .unwrap();
}

#[test]
fn update_layer_merges_blend_mode_and_lock_alpha_and_allows_blend_change_while_locked() {
    let tmp = tempfile::tempdir().unwrap();
    let canvas = cid(1);
    let profile = owner(0);
    let device = dev(0);
    let mut s = setup_session(&tmp, canvas, profile, device);

    // Set blend_mode = multiply & lock_alpha = true on Layer 1.
    s.execute("komaphone.world.updateLayer", json!({"layer": 1, "blend_mode": "multiply", "lock_alpha": true})).unwrap();
    let l1 = &s.worlds.active.as_ref().unwrap().display.layers[1];
    assert_eq!(l1.blend_mode, LayerBlendMode::Multiply);
    assert!(l1.lock_alpha);
    assert!(!l1.locked);
    assert_eq!(l1.opacity, 1.0);

    // Update opacity alone -> preserves blend_mode & lock_alpha.
    s.execute("komaphone.world.updateLayer", json!({"layer": 1, "opacity": 0.6})).unwrap();
    let l1 = &s.worlds.active.as_ref().unwrap().display.layers[1];
    assert_eq!(l1.blend_mode, LayerBlendMode::Multiply);
    assert!(l1.lock_alpha);
    assert!((l1.opacity - 0.6).abs() < 1e-6);

    // Full lock Layer 1, then change blend_mode -> allowed!
    s.execute("komaphone.world.updateLayer", json!({"layer": 1, "locked": true})).unwrap();
    s.execute("komaphone.world.updateLayer", json!({"layer": 1, "blend_mode": "luminosity"})).unwrap();
    let l1 = &s.worlds.active.as_ref().unwrap().display.layers[1];
    assert!(l1.locked);
    assert_eq!(l1.blend_mode, LayerBlendMode::Luminosity);
    assert!(l1.lock_alpha);
}

#[test]
fn stroke_add_patch_and_trusted_patch_enforce_lock_alpha_and_keep_undo_redo_unblocked() {
    let tmp = tempfile::tempdir().unwrap();
    let canvas = cid(2);
    let profile = owner(0);
    let device = dev(0);
    let mut s = setup_session(&tmp, canvas, profile, device);

    // Enable Alpha Lock on Layer 2.
    s.execute("komaphone.world.updateLayer", json!({"layer": 2, "lock_alpha": true})).unwrap();

    // 1. Stroke: erase rejected, explicit preserve_alpha: false rejected, omitted auto-stamps true.
    let err_erase = s
        .execute(
            "komaphone.world.stroke",
            json!({
                "canvas": canvas,
                "anchor": RegionKey::default(),
                "points": [[0.0, 0.0], [10.0, 10.0]],
                "width": 6.0,
                "color": {"rgba": [1.0, 0.0, 0.0, 1.0]},
                "erase": true,
                "layer": 2
            }),
        )
        .unwrap_err()
        .to_string();
    assert!(err_erase.contains("Transparent pixels are locked"), "{err_erase}");

    let err_false = s
        .execute(
            "komaphone.world.stroke",
            json!({
                "canvas": canvas,
                "anchor": RegionKey::default(),
                "points": [[0.0, 0.0], [10.0, 10.0]],
                "width": 6.0,
                "color": {"rgba": [1.0, 0.0, 0.0, 1.0]},
                "layer": 2,
                "preserve_alpha": false
            }),
        )
        .unwrap_err()
        .to_string();
    assert!(err_false.contains("Transparent pixels are locked"), "{err_false}");

    let stroke_id = sid(1);
    s.execute(
        "komaphone.world.stroke",
        json!({
            "canvas": canvas,
            "id": stroke_id,
            "anchor": RegionKey::default(),
            "points": [[0.0, 0.0], [10.0, 10.0]],
            "width": 6.0,
            "color": {"rgba": [1.0, 0.0, 0.0, 1.0]},
            "layer": 2
        }),
    )
    .unwrap();
    assert!(s.worlds.active.as_ref().unwrap().display.strokes[&stroke_id].stroke.preserve_alpha);

    // 2. addPatch: explicit `"preserve_alpha": false` rejected; omitted auto-stamps true!
    let (mask_png, mask_hash) = encode_gray8_png(&[255u8; 16], 4, 4).unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&mask_png);
    let patch_false_json = json!({
        "patch": {
            "id": pid(1),
            "canvas": canvas,
            "owner": profile,
            "layer": 2,
            "anchor": RegionKey::default(),
            "offset": [0.0, 0.0],
            "width": 8.0,
            "height": 8.0,
            "pixel_w": 4,
            "pixel_h": 4,
            "kind": {"kind": "fill", "color": {"rgba": [0.0, 1.0, 0.0, 1.0]}, "mask_asset": mask_hash, "mask_byte_len": mask_png.len()},
            "preserve_alpha": false
        },
        "blobs": [{"hash": mask_hash, "png_b64": b64}]
    });
    let err_patch_false = s.execute("komaphone.world.addPatch", patch_false_json).unwrap_err().to_string();
    assert!(err_patch_false.contains("Transparent pixels are locked"), "{err_patch_false}");

    let patch_id = pid(2);
    let patch_omitted_json = json!({
        "patch": {
            "id": patch_id,
            "canvas": canvas,
            "owner": profile,
            "layer": 2,
            "anchor": RegionKey::default(),
            "offset": [0.0, 0.0],
            "width": 8.0,
            "height": 8.0,
            "pixel_w": 4,
            "pixel_h": 4,
            "kind": {"kind": "fill", "color": {"rgba": [0.0, 1.0, 0.0, 1.0]}, "mask_asset": mask_hash, "mask_byte_len": mask_png.len()}
        },
        "blobs": [{"hash": mask_hash, "png_b64": b64}]
    });
    s.execute("komaphone.world.addPatch", patch_omitted_json).unwrap();
    assert!(s.worlds.active.as_ref().unwrap().display.patches[&patch_id].patch.preserve_alpha);

    // 3. world_commit_trusted_patch: rejects preserve_alpha == false on alpha-locked layer, accepts true.
    let trusted_bad = RasterPatch {
        id: pid(3),
        canvas,
        owner: profile,
        layer: 2,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 8.0,
        height: 8.0,
        pixel_w: 4,
        pixel_h: 4,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.0, 0.0, 1.0, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
        preserve_alpha: false,
    };
    let err_trusted = s.world_commit_trusted_patch(canvas, trusted_bad.clone(), vec![(mask_hash, mask_png.clone())]).unwrap_err().to_string();
    assert!(err_trusted.contains("Transparent pixels are locked"), "{err_trusted}");

    let mut trusted_ok = trusted_bad;
    trusted_ok.id = pid(4);
    trusted_ok.preserve_alpha = true;
    s.world_commit_trusted_patch(canvas, trusted_ok, vec![(mask_hash, mask_png)]).unwrap();
    assert!(s.worlds.active.as_ref().unwrap().display.patches[&pid(4)].patch.preserve_alpha);

    // 4. Undo & Redo are UNBLOCKED on an alpha-locked layer!
    s.execute("komaphone.world.undo", json!({})).unwrap();
    assert!(!s.worlds.active.as_ref().unwrap().display.patches[&pid(4)].visible);
    s.execute("komaphone.world.redo", json!({})).unwrap();
    assert!(s.worlds.active.as_ref().unwrap().display.patches[&pid(4)].visible);

    // Full layer lock STILL blocks undo/redo.
    s.execute("komaphone.world.updateLayer", json!({"layer": 2, "locked": true})).unwrap();
    assert!(s.execute("komaphone.world.undo", json!({})).is_err());

    // Unlocking alpha lock still allows preserve_alpha: true commits (in-flight stroke race safety).
    s.execute("komaphone.world.updateLayer", json!({"layer": 2, "locked": false, "lock_alpha": false})).unwrap();
    let unlocked_pa = sid(2);
    s.execute(
        "komaphone.world.stroke",
        json!({
            "canvas": canvas,
            "id": unlocked_pa,
            "anchor": RegionKey::default(),
            "points": [[1.0, 1.0], [5.0, 5.0]],
            "width": 4.0,
            "color": {"rgba": [0.2, 0.3, 0.4, 1.0]},
            "layer": 2,
            "preserve_alpha": true
        }),
    )
    .unwrap();
    assert!(s.worlds.active.as_ref().unwrap().display.strokes[&unlocked_pa].stroke.preserve_alpha);
}

#[test]
fn copy_stroke_and_place_media_enforce_lock_alpha() {
    let tmp = tempfile::tempdir().unwrap();
    let canvas = cid(3);
    let profile = owner(0);
    let device = dev(0);
    let mut s = setup_session(&tmp, canvas, profile, device);

    let paint_sid = sid(10);
    let erase_sid = sid(11);
    let media_hash = AssetHash::new(&"b".repeat(64)).unwrap();
    let source_mid = mid(1);
    {
        let active = s.worlds.active.as_mut().unwrap();
        let w = Arc::make_mut(&mut active.display);
        append_world_edit(
            w,
            0,
            Edit::AddStroke {
                stroke: Stroke {
                    id: paint_sid,
                    canvas,
                    owner: profile,
                    revision: 0,
                    anchor: RegionKey::default(),
                    points: vec![[0.0, 0.0], [20.0, 20.0]],
                    width: 4.0,
                    color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                    erase: false,
                    preserve_alpha: false,
                    layer: 0,
                    brush: None,
                    samples: None,
                },
            },
        );
        append_world_edit(
            w,
            0,
            Edit::AddStroke {
                stroke: Stroke {
                    id: erase_sid,
                    canvas,
                    owner: profile,
                    revision: 0,
                    anchor: RegionKey::default(),
                    points: vec![[0.0, 0.0], [10.0, 10.0]],
                    width: 8.0,
                    color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                    erase: true,
                    preserve_alpha: false,
                    layer: 0,
                    brush: None,
                    samples: None,
                },
            },
        );
        append_world_edit(
            w,
            0,
            Edit::PlaceMedia {
                media: Box::new(photocraft_scene::shared::MediaPlacement {
                    id: source_mid,
                    canvas,
                    owner: profile,
                    layer: 0,
                    anchor: RegionKey::default(),
                    offset: [0.0, 0.0],
                    width: 16.0,
                    height: 16.0,
                    frames: vec![MediaFrame { hash: media_hash, byte_len: 32, width: 4, height: 4, duration_ms: 100 }],
                    looping: false,
                    provenance: Provenance {
                        source: MediaSource::Canvas { canvas: cid(99), media: mid(99) },
                        source_revision: 1,
                        artifact_hash: media_hash,
                        authors: vec![Credit { profile, label: "Artist".into() }],
                    },
                    preserve_alpha: false,
                }),
            },
        );
        active.canonical = Arc::clone(&active.display);
    }
    s.worlds.people = vec![wire::Person { profile, display_name: "Artist".into() }];
    s.execute("komaphone.world.updateLayer", json!({"layer": 3, "lock_alpha": true})).unwrap();

    // 1. Copy & paste a normal stroke onto alpha-locked Layer 3: explicit false rejected, omitted auto-stamps true.
    s.execute("komaphone.world.stroke.copy", json!({"stroke": paint_sid})).unwrap();
    let err_false = s
        .execute(
            "komaphone.world.stroke.paste",
            json!({"anchor": RegionKey::default(), "offset": [1.0, 1.0], "scale": 1.0, "layer": 3, "preserve_alpha": false}),
        )
        .unwrap_err()
        .to_string();
    assert!(err_false.contains("Transparent pixels are locked"), "{err_false}");

    let pasted_sid = sid(12);
    s.execute("komaphone.world.stroke.paste", json!({"id": pasted_sid, "anchor": RegionKey::default(), "offset": [1.0, 1.0], "scale": 1.0, "layer": 3}))
        .unwrap();
    // Note: CopyStroke is not optimistically applied to display; check command succeeded and verified by stroke_copy rules.

    // 2. Copy & paste an ERASE stroke onto alpha-locked Layer 3 -> rejected!
    s.execute("komaphone.world.stroke.copy", json!({"stroke": erase_sid})).unwrap();
    let err_erase = s
        .execute("komaphone.world.stroke.paste", json!({"anchor": RegionKey::default(), "offset": [1.0, 1.0], "scale": 1.0, "layer": 3}))
        .unwrap_err()
        .to_string();
    assert!(err_erase.contains("Transparent pixels are locked"), "{err_erase}");

    // 3. Copy & paste media (`remix.paste`) onto alpha-locked Layer 3: explicit false rejected, omitted succeeds!
    s.execute("komaphone.world.remix.copy", json!({"media": source_mid})).unwrap();
    let err_media_false = s
        .execute(
            "komaphone.world.remix.paste",
            json!({"anchor": RegionKey::default(), "offset": [0.0, 0.0], "width": 16.0, "height": 16.0, "layer": 3, "preserve_alpha": false}),
        )
        .unwrap_err()
        .to_string();
    assert!(err_media_false.contains("Transparent pixels are locked"), "{err_media_false}");

    s.execute(
        "komaphone.world.remix.paste",
        json!({"id": mid(2), "anchor": RegionKey::default(), "offset": [0.0, 0.0], "width": 16.0, "height": 16.0, "layer": 3}),
    )
    .unwrap();
}

#[test]
fn paint_bucket_enforces_lock_alpha_seed_check_and_stamps_preserve_alpha() {
    let tmp = tempfile::tempdir().unwrap();
    let canvas = cid(4);
    let profile = owner(0);
    let device = dev(0);
    let mut s = setup_session(&tmp, canvas, profile, device);

    // Paint a solid red stroke blob centered at (0, 0) (which maps to screen center (32, 32) on a 64x64 viewport) on Layer 1,
    // and a closed black box on Layer 0 so sampleAllLayers=true sees a closed white area outside the red blob.
    {
        let active = s.worlds.active.as_mut().unwrap();
        let w = Arc::make_mut(&mut active.display);
        append_world_edit(
            w,
            0,
            Edit::AddStroke {
                stroke: Stroke {
                    id: sid(20),
                    canvas,
                    owner: profile,
                    revision: 0,
                    anchor: RegionKey::default(),
                    points: vec![[-24.0, -24.0], [24.0, -24.0], [24.0, 24.0], [-24.0, 24.0], [-24.0, -24.0]],
                    width: 4.0,
                    color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                    erase: false,
                    preserve_alpha: false,
                    layer: 0,
                    brush: None,
                    samples: None,
                },
            },
        );
        append_world_edit(
            w,
            0,
            Edit::AddStroke {
                stroke: Stroke {
                    id: sid(21),
                    canvas,
                    owner: profile,
                    revision: 0,
                    anchor: RegionKey::default(),
                    points: vec![[0.0, 0.0], [0.5, 0.5]],
                    width: 16.0,
                    color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
                    erase: false,
                    preserve_alpha: false,
                    layer: 1,
                    brush: None,
                    samples: None,
                },
            },
        );
    }

    s.execute("komaphone.world.updateLayer", json!({"layer": 1, "lock_alpha": true})).unwrap();

    // 1. Clicking transparent pixel on Layer 1 (e.g. (14, 14) inside L0's box, outside L1's blob) fails cleanly
    //    both for active-layer AND sampleAllLayers=true!
    for sample_all in [false, true] {
        let err = s
            .execute("komaphone.world.paintBucket", json!({"x": 14, "y": 14, "width": 64, "height": 64, "layer": 1, "sampleAllLayers": sample_all}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Transparent pixels are locked"), "sampleAllLayers={sample_all}: {err}");
    }

    // 2. Clicking inside Layer 1's painted red blob at (32, 32) succeeds for both sample modes,
    //    keeps bbox tightly clipped to the inked blob even with `expand: 2`, and stamps `preserve_alpha = true`!
    for sample_all in [false, true] {
        let res = s
            .execute(
                "komaphone.world.paintBucket",
                json!({
                    "x": 32,
                    "y": 32,
                    "width": 64,
                    "height": 64,
                    "color": {"rgba": [0.0, 0.2, 1.0, 1.0]},
                    "expand": 2,
                    "layer": 1,
                    "sampleAllLayers": sample_all
                }),
            )
            .unwrap();
        assert_eq!(res["filled"], true, "sampleAllLayers={sample_all}");
        let bbox: [u32; 4] = serde_json::from_value(res["bbox"].clone()).unwrap();
        assert!(bbox[0] >= 22 && bbox[1] >= 22 && bbox[2] <= 43 && bbox[3] <= 43, "sampleAllLayers={sample_all}: bbox must stay tight to blob: {bbox:?}");
        let patch_id: PatchId = serde_json::from_value(res["patch"].clone()).unwrap();
        let committed = &s.worlds.active.as_ref().unwrap().display.patches[&patch_id];
        assert!(committed.patch.preserve_alpha, "sampleAllLayers={sample_all}: paintBucket on alpha-locked layer must stamp preserve_alpha = true");
    }
}
