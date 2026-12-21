use photocraft_scene::{
    CanvasId, LAYER_COUNT, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Wide, coordinates,
    shared::{
        AcceptedOp, DeviceId, Edit, Error, LayerBlendMode, Limits, MAX_PATCH_MASK_BYTES, MAX_PATCH_RGBA_BYTES, MAX_PATCH_SIDE, MediaId, MediaPlacement, OpId,
        PatchId, PatchKind, RasterPatch, SHARED_SCHEMA, SHARED_SCHEMA_BRUSH, SHARED_SCHEMA_CREATIVE, StrokeCopyTarget, WorldCheckpoint, WorldLayer, WorldOp,
        WorldState,
        archive_import::ArchiveManifest,
        default_layer_order, default_world_layers,
        media::{AssetHash, Credit, MediaFrame, MediaSource, Provenance},
        review::ReviewState,
        stroke_copy,
    },
    spatial::{media_world_rect, patch_world_rect},
    world_protocol::{Action, MAX_MEDIA_CHUNK_BYTES, PreviewStyle, Request, Response, VERSION, WsClientFrame},
};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn hash(n: u128) -> AssetHash {
    AssetHash::new(&format!("{n:064x}")).unwrap()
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

fn pid(n: u128) -> PatchId {
    PatchId::new(&hex(n)).unwrap()
}

fn opid(n: u128) -> OpId {
    OpId::new(&hex(n)).unwrap()
}

fn make_stroke(c: CanvasId, o: OwnerId, n: u128, layer: u8) -> Stroke {
    Stroke {
        id: sid(n),
        canvas: c,
        owner: o,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[10.0, 10.0], [40.0, 20.0]],
        width: 6.0,
        color: Srgba { rgba: [0.2, 0.4, 0.6, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer,
        preserve_alpha: false,
    }
}

fn make_media(c: CanvasId, o: OwnerId, n: u128, layer: u8) -> MediaPlacement {
    MediaPlacement {
        id: MediaId::new(&hex(n)).unwrap(),
        canvas: c,
        owner: o,
        layer,
        anchor: RegionKey { depth: 2, ..RegionKey::default() },
        offset: [4.0, 8.0],
        width: 64.0,
        height: 48.0,
        frames: vec![MediaFrame { hash: hash(900 + n), byte_len: 512, width: 64, height: 48, duration_ms: 1000 }],
        looping: false,
        provenance: Provenance {
            source: MediaSource::Canvas { canvas: cid(999), media: MediaId::new(&hex(999)).unwrap() },
            source_revision: 1,
            artifact_hash: hash(999),
            authors: vec![Credit { profile: o, label: "Artist".into() }],
        },
        preserve_alpha: false,
    }
}

fn make_blend_patch(c: CanvasId, o: OwnerId, n: u128, layer: u8) -> RasterPatch {
    RasterPatch {
        id: pid(n),
        canvas: c,
        owner: o,
        layer,
        anchor: RegionKey { depth: 3, x: Wide(1), y: Wide(-2) },
        offset: [12.0, 24.0],
        width: 128.0,
        height: 96.0,
        pixel_w: 128,
        pixel_h: 96,
        kind: PatchKind::Blend { asset: hash(1000 + n), byte_len: 4096, mask_asset: hash(2000 + n), mask_byte_len: 1024 },
        preserve_alpha: false,
    }
}

fn make_fill_patch(c: CanvasId, o: OwnerId, n: u128, layer: u8) -> RasterPatch {
    RasterPatch {
        id: pid(n),
        canvas: c,
        owner: o,
        layer,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 256.0,
        height: 256.0,
        pixel_w: 256,
        pixel_h: 256,
        kind: PatchKind::Fill { color: Srgba { rgba: [0.8, 0.2, 0.1, 0.75] }, mask_asset: hash(3000 + n), mask_byte_len: 2048 },
        preserve_alpha: false,
    }
}

fn apply_op(world: &mut WorldState, author: OwnerId, device: DeviceId, op_num: u128, action: Edit) -> Result<photocraft_scene::shared::Applied, Error> {
    let revision = world.revision + 1;
    let sequence = world.next_sequence(device)?;
    world.apply(&AcceptedOp { revision, op: WorldOp { id: opid(op_num), canvas: world.canvas, author, device, sequence, authority_epoch: 1, action } })
}

#[test]
fn legacy_schema1_and_schema2_json_omit_creative_fields_and_preserve_hashes() {
    let c = cid(1);
    let o = oid(2);
    let d = did(3);

    // Existing Limits JSON without `max_patches` deserializes cleanly and re-serializes identically.
    let legacy_limits_json = r#"{"max_operations":262144,"max_strokes":65536,"max_points":2097152,"max_tours":128,"max_media":1024,"max_media_frames":4096}"#;
    let limits: Limits = serde_json::from_str(legacy_limits_json).unwrap();
    assert_eq!(limits.max_patches, 16_384);
    assert_eq!(serde_json::to_string(&limits).unwrap(), legacy_limits_json);

    let mut world = WorldState::new(c, o, "Legacy".into()).unwrap();
    let s = make_stroke(c, o, 10, 0);
    let stroke_json = serde_json::to_string(&s).unwrap();
    assert!(!stroke_json.contains("\"layer\""), "layer=0 must be omitted: {stroke_json}");

    let m = make_media(c, o, 11, 0);
    let media_json = serde_json::to_string(&m).unwrap();
    assert!(!media_json.contains("\"layer\""), "media layer=0 must be omitted: {media_json}");

    apply_op(&mut world, o, d, 1, Edit::AddStroke { stroke: s }).unwrap();
    apply_op(&mut world, o, d, 2, Edit::PlaceMedia { media: Box::new(m) }).unwrap();
    assert_eq!(world.schema, SHARED_SCHEMA);

    let ckpt = world.to_checkpoint();
    let ckpt_json = serde_json::to_string(&ckpt).unwrap();
    for field in ["\"layers\"", "\"layer_order\"", "\"layers_revision\"", "\"patches\"", "\"max_patches\""] {
        assert!(!ckpt_json.contains(field), "legacy checkpoint must omit {field}: {ckpt_json}");
    }
    let decoded_ckpt: WorldCheckpoint = serde_json::from_str(&ckpt_json).unwrap();
    assert_eq!(decoded_ckpt, ckpt);
    assert_eq!(decoded_ckpt.state_hash().unwrap(), ckpt.state_hash().unwrap());
    assert_eq!(decoded_ckpt.layers, default_world_layers());
    assert_eq!(decoded_ckpt.layer_order, default_layer_order());
    assert_eq!(decoded_ckpt.layers_revision, 0);
    assert!(decoded_ckpt.patches.is_empty());

    let world_json = serde_json::to_string(&world).unwrap();
    for field in ["\"layers\"", "\"layer_order\"", "\"layers_revision\"", "\"patches\"", "\"max_patches\""] {
        assert!(!world_json.contains(field), "legacy world must omit {field}: {world_json}");
    }
    let decoded_world: WorldState = serde_json::from_str(&world_json).unwrap();
    assert_eq!(decoded_world, world);
    assert_eq!(decoded_world.canonical_hash().unwrap(), world.canonical_hash().unwrap());
}

#[test]
fn eight_layers_cas_reorder_and_strict_lock_rules_enforced_across_all_edits() {
    let c = cid(20);
    let alice = oid(21);
    let bob = oid(22);
    let dev_a = did(23);
    let dev_b = did(24);
    let mut world = WorldState::new(c, alice, "Layered Canvas".into()).unwrap();

    // Seed one stroke, one media, and one patch on layer 2 before locking it.
    let s2 = make_stroke(c, alice, 100, 2);
    let m2 = make_media(c, alice, 101, 2);
    let p2 = make_fill_patch(c, alice, 102, 2);
    apply_op(&mut world, alice, dev_a, 1, Edit::AddStroke { stroke: s2.clone() }).unwrap();
    assert_eq!(world.schema, SHARED_SCHEMA_CREATIVE);
    apply_op(&mut world, alice, dev_a, 2, Edit::PlaceMedia { media: Box::new(m2.clone()) }).unwrap();
    apply_op(&mut world, alice, dev_a, 3, Edit::AddPatch { patch: Box::new(p2.clone()) }).unwrap();

    // Seed a stroke on layer 0 to copy onto layer 2.
    let s0 = make_stroke(c, bob, 103, 0);
    apply_op(&mut world, bob, dev_b, 4, Edit::AddStroke { stroke: s0.clone() }).unwrap();

    // Bob (non-owner member) updates & locks layer 2.
    apply_op(
        &mut world,
        bob,
        dev_b,
        5,
        Edit::UpdateLayer {
            layer: 2,
            name: "Ink".into(),
            opacity: 0.75,
            locked: true,
            blend_mode: LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: 0,
        },
    )
    .unwrap();
    assert_eq!(world.layers_revision, 5);
    assert_eq!(world.layers[2], WorldLayer { id: 2, name: "Ink".into(), opacity: 0.75, locked: true, blend_mode: LayerBlendMode::Normal, lock_alpha: false });

    // Stale expected_revision conflicts.
    assert_eq!(
        apply_op(
            &mut world,
            alice,
            dev_a,
            6,
            Edit::UpdateLayer {
                layer: 2,
                name: "Stale".into(),
                opacity: 1.0,
                locked: false,
                blend_mode: LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: 0,
            }
        ),
        Err(Error::Conflict { current: 5 })
    );

    // Every mutating operation targeting locked layer 2 returns Error::LayerLocked.
    assert_eq!(apply_op(&mut world, alice, dev_a, 7, Edit::AddStroke { stroke: make_stroke(c, alice, 104, 2) }), Err(Error::LayerLocked));
    assert_eq!(apply_op(&mut world, alice, dev_a, 8, Edit::PlaceMedia { media: Box::new(make_media(c, alice, 105, 2)) }), Err(Error::LayerLocked));
    assert_eq!(apply_op(&mut world, alice, dev_a, 9, Edit::AddPatch { patch: Box::new(make_blend_patch(c, alice, 106, 2)) }), Err(Error::LayerLocked));
    assert_eq!(apply_op(&mut world, alice, dev_a, 10, Edit::SetStrokeVisible { stroke: s2.id, visible: false }), Err(Error::LayerLocked));
    assert_eq!(apply_op(&mut world, alice, dev_a, 11, Edit::SetMediaVisible { media: m2.id, visible: false }), Err(Error::LayerLocked));
    assert_eq!(apply_op(&mut world, alice, dev_a, 12, Edit::SetPatchVisible { patch: p2.id, visible: false }), Err(Error::LayerLocked));

    // CopyStroke targeting locked layer 2 is also rejected with LayerLocked.
    let copy_edit = stroke_copy(
        &world.strokes[&s2.id],
        c,
        Credit { profile: alice, label: "Alice".into() },
        StrokeCopyTarget { canvas: c, id: sid(107), owner: bob, anchor: RegionKey::default(), offset: [1.0, 1.0], scale: 1.0 },
    )
    .unwrap();
    assert_eq!(apply_op(&mut world, bob, dev_b, 13, copy_edit), Err(Error::LayerLocked));

    // Another unlocked layer (layer 5) remains freely editable.
    apply_op(&mut world, alice, dev_a, 14, Edit::AddStroke { stroke: make_stroke(c, alice, 108, 5) }).unwrap();

    // Permission check still beats LayerLocked when Bob tries to hide Alice's locked patch.
    assert_eq!(apply_op(&mut world, bob, dev_b, 15, Edit::SetPatchVisible { patch: p2.id, visible: false }), Err(Error::Permission));

    // ReorderLayers rejects non-permutations and stale revisions.
    assert!(apply_op(&mut world, alice, dev_a, 16, Edit::ReorderLayers { order: [0, 0, 2, 3, 4, 5, 6, 7], expected_revision: 5 }).is_err());
    assert!(apply_op(&mut world, alice, dev_a, 17, Edit::ReorderLayers { order: [0, 1, 2, 3, 4, 5, 6, 8], expected_revision: 5 }).is_err());
    assert_eq!(
        apply_op(&mut world, alice, dev_a, 18, Edit::ReorderLayers { order: [7, 6, 5, 4, 3, 2, 1, 0], expected_revision: 0 }),
        Err(Error::Conflict { current: 5 })
    );

    let reordered = [2, 0, 1, 3, 4, 5, 6, 7];
    apply_op(&mut world, alice, dev_a, 19, Edit::ReorderLayers { order: reordered, expected_revision: 5 }).unwrap();
    assert_eq!(world.layer_order, reordered);
    assert_eq!(world.layers_revision, 7);

    // Any member can unlock layer 2 using the current layers_revision (7).
    apply_op(
        &mut world,
        alice,
        dev_a,
        20,
        Edit::UpdateLayer {
            layer: 2,
            name: "Ink".into(),
            opacity: 0.75,
            locked: false,
            blend_mode: LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: 7,
        },
    )
    .unwrap();
    apply_op(&mut world, alice, dev_a, 21, Edit::SetPatchVisible { patch: p2.id, visible: false }).unwrap();
    assert!(!world.patches[&p2.id].visible);

    world.validate().unwrap();
}

#[test]
fn raster_patch_validation_bounds_and_spatial_rect() {
    let c = cid(40);
    let o = oid(41);

    // Patch validation & bounds.
    let blend = make_blend_patch(c, o, 200, 1);
    blend.validate().unwrap();
    assert_eq!(blend.asset_hashes(), vec![(hash(1200), 4096), (hash(2200), 1024)]);

    let fill = make_fill_patch(c, o, 201, 7);
    fill.validate().unwrap();
    assert_eq!(fill.asset_hashes(), vec![(hash(3201), 2048)]);

    // `patch_world_rect` matches `media_world_rect` for identical placement.
    let mut m = make_media(c, o, 202, 1);
    m.anchor = blend.anchor;
    m.offset = blend.offset;
    m.width = blend.width;
    m.height = blend.height;
    assert_eq!(patch_world_rect(&blend).unwrap(), media_world_rect(&m).unwrap());

    // Invalid patches rejected.
    let mut bad_layer = blend.clone();
    bad_layer.layer = LAYER_COUNT as u8;
    assert!(bad_layer.validate().is_err());

    let mut bad_side = blend.clone();
    bad_side.pixel_w = MAX_PATCH_SIDE + 1;
    assert!(bad_side.validate().is_err());

    let mut bad_rgba_len = blend.clone();
    bad_rgba_len.kind = PatchKind::Blend { asset: hash(1200), byte_len: MAX_PATCH_RGBA_BYTES + 1, mask_asset: hash(2200), mask_byte_len: 1024 };
    assert!(bad_rgba_len.validate().is_err());

    let mut bad_mask_len = fill.clone();
    bad_mask_len.kind = PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: hash(3201), mask_byte_len: MAX_PATCH_MASK_BYTES + 1 };
    assert!(bad_mask_len.validate().is_err());

    let mut same_hashes = blend.clone();
    same_hashes.kind = PatchKind::Blend { asset: hash(1200), byte_len: 1024, mask_asset: hash(1200), mask_byte_len: 1024 };
    assert!(same_hashes.validate().is_err());

    let mut nan_color = fill;
    nan_color.kind = PatchKind::Fill { color: Srgba { rgba: [f32::NAN, 0.0, 0.0, 1.0] }, mask_asset: hash(3201), mask_byte_len: 1024 };
    assert!(nan_color.validate().is_err());
}

#[test]
fn raster_patch_checkpoints_review_and_archives() {
    let c = cid(40);
    let o = oid(41);
    let d = did(42);
    let blend = make_blend_patch(c, o, 200, 1);
    let fill = make_fill_patch(c, o, 201, 7);

    // Build a creative-v3 world with blend + fill + layer edits + visibility toggle.
    let mut world = WorldState::new(c, o, "Creative World".into()).unwrap();
    apply_op(&mut world, o, d, 1, Edit::AddPatch { patch: Box::new(blend.clone()) }).unwrap();
    apply_op(&mut world, o, d, 2, Edit::AddPatch { patch: Box::new(fill.clone()) }).unwrap();
    apply_op(&mut world, o, d, 3, Edit::SetPatchVisible { patch: fill.id, visible: false }).unwrap();
    apply_op(
        &mut world,
        o,
        d,
        4,
        Edit::UpdateLayer {
            layer: 1,
            name: "Shading".into(),
            opacity: 0.5,
            locked: false,
            blend_mode: LayerBlendMode::Multiply,
            lock_alpha: true,
            expected_revision: 0,
        },
    )
    .unwrap();
    apply_op(&mut world, o, d, 5, Edit::ReorderLayers { order: [1, 0, 2, 3, 4, 5, 6, 7], expected_revision: 4 }).unwrap();
    assert_eq!(world.schema, SHARED_SCHEMA_CREATIVE);
    world.validate().unwrap();

    // Checkpoint round-trip preserves layers, order, layers_revision, and patches.
    let ckpt = world.to_checkpoint();
    let (zlib, comp_sha, state_sha, uncomp) = ckpt.encode_zlib().unwrap();
    let decoded_ckpt = WorldCheckpoint::decode_zlib_bounded(&zlib, &comp_sha, uncomp, &state_sha, 128 * 1024 * 1024).unwrap();
    assert_eq!(decoded_ckpt, ckpt);
    let from_ckpt = WorldState::from_checkpoint(decoded_ckpt).unwrap();
    assert_eq!(from_ckpt.patches, world.patches);
    assert_eq!(from_ckpt.layers, world.layers);
    assert_eq!(from_ckpt.layer_order, world.layer_order);
    assert_eq!(from_ckpt.layers_revision, world.layers_revision);
    from_ckpt.validate().unwrap();

    // Catch-up ReviewState tracks patch regions & replays layers/patches accurately.
    let mut review = ReviewState::first_visit(c, oid(99), 0).unwrap();
    review.begin(world.revision).unwrap();
    let changes = review.changes(&world, 0, 16, None, true).unwrap();
    assert_eq!(changes.changes.len(), 5);
    assert_eq!(changes.changes[0].region, Some(blend.anchor));
    assert_eq!(changes.changes[1].region, Some(fill.anchor));
    assert_eq!(changes.changes[2].region, Some(fill.anchor));
    assert_eq!(changes.changes[3].region, None);
    assert_eq!(changes.changes[4].region, None);
    review.scrub(2).unwrap();
    let at_rev2 = review.scene_at_position(&world).unwrap();
    assert!(at_rev2.patches[&fill.id].visible);
    assert_eq!(at_rev2.layers_revision, 0);

    // Archive manifest (both uncompressed schema 3 and v3 zlib) + import_to + copy_to.
    let assets: Vec<MediaFrame> = world
        .archive_asset_inventory()
        .unwrap()
        .into_iter()
        .map(|(asset_hash, (byte_len, width, height, _))| MediaFrame { hash: asset_hash, byte_len, width, height, duration_ms: 1000 })
        .collect();
    assert_eq!(assets.len(), 3);
    let manifest = ArchiveManifest { schema: 3, world: world.clone(), assets: assets.clone() };
    manifest.validate().unwrap();
    let raw_decoded = ArchiveManifest::decode(&serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert_eq!(raw_decoded.world, world);
    let v3_bytes = manifest.encode_v3().unwrap();
    let v3_decoded = ArchiveManifest::decode(&v3_bytes).unwrap();
    assert_eq!(v3_decoded.schema, SHARED_SCHEMA_CREATIVE);
    assert_eq!(v3_decoded.world, world);

    // Schema mismatch (claiming schema 2 for a schema 3 creative world) is rejected.
    assert!(ArchiveManifest { schema: SHARED_SCHEMA_BRUSH, world: world.clone(), assets }.validate().is_err());

    let imported = world.import_to(cid(41), oid(55)).unwrap();
    imported.validate().unwrap();
    assert_eq!(imported.patches.len(), 2);
    assert_eq!(imported.layers, world.layers);
    assert_eq!(imported.layer_order, world.layer_order);
    assert_eq!(imported.layers_revision, world.layers_revision);
    assert!(imported.patches.values().all(|p| p.patch.canvas == cid(41) && p.patch.id != blend.id && p.patch.id != fill.id));

    let copied = world.copy_to(cid(42)).unwrap();
    copied.validate().unwrap();
    assert_eq!(copied.patches.len(), 2);
    assert!(copied.patches.values().all(|p| p.patch.canvas == cid(42)));
}

#[test]
fn wire_v8_patch_upload_bounds_and_preview_layer() {
    assert_eq!(VERSION, 8);
    let c = cid(70);
    let h = hash(777);

    // Valid UploadPatchChunk round-trips via base64.
    let req = Request { version: VERSION, action: Action::UploadPatchChunk { canvas: c, hash: h, total_bytes: 1024, offset: 0, bytes: vec![0x42; 512] } };
    let encoded = serde_json::to_vec(&req).unwrap();
    let decoded = Request::decode(&encoded).unwrap();
    assert!(matches!(decoded.action, Action::UploadPatchChunk { total_bytes: 1024, offset: 0, ref bytes, .. } if bytes.len() == 512));

    // Rejects v6 and v7 wire requests.
    for old_ver in [6u16, 7] {
        let old = serde_json::to_vec(&Request { version: old_ver, action: Action::Identity {} }).unwrap();
        assert!(Request::decode(&old).is_err());
    }

    // Rejects empty, oversized chunk (> MAX_MEDIA_CHUNK_BYTES), oversized total (> MAX_PATCH_RGBA_BYTES), and offset overflow.
    for (total_bytes, offset, bytes) in [
        (0, 0, vec![1]),
        (100, 0, vec![]),
        (MAX_PATCH_RGBA_BYTES + 1, 0, vec![1]),
        (MAX_MEDIA_CHUNK_BYTES as u64 + 1, 0, vec![1; MAX_MEDIA_CHUNK_BYTES + 1]),
        (100, 90, vec![1; 20]),
        (100, u64::MAX, vec![1]),
    ] {
        let bad =
            serde_json::to_vec(&Request { version: VERSION, action: Action::UploadPatchChunk { canvas: c, hash: h, total_bytes, offset, bytes } }).unwrap();
        assert!(Request::decode(&bad).is_err());
    }

    // Response::PatchChunk round-trips.
    let resp = Response::PatchChunk { complete: true, received_bytes: 1024 };
    let decoded_resp: Response = serde_json::from_slice(&serde_json::to_vec(&resp).unwrap()).unwrap();
    assert!(matches!(decoded_resp, Response::PatchChunk { complete: true, received_bytes: 1024 }));

    // PreviewStyle omits layer=0, preserves non-zero layer, rejects layer>=8.
    let style0 = PreviewStyle {
        id: sid(80),
        anchor: RegionKey::default(),
        width: 4.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    assert!(!serde_json::to_string(&style0).unwrap().contains("\"layer\""));
    assert!(!serde_json::to_string(&style0).unwrap().contains("\"preserve_alpha\""));

    let mut style3 = style0.clone();
    style3.layer = 3;
    let frame_ok = WsClientFrame::Presence {
        canvas: c,
        epoch: 1,
        camera: coordinates::home(c),
        preview: vec![[1.0, 2.0]],
        cursor: None,
        stroke: Some(style3),
        active_layer: 3,
    };
    assert!(WsClientFrame::decode(&serde_json::to_vec(&frame_ok).unwrap()).is_ok());

    let mut style_bad = style0;
    style_bad.layer = 8;
    let frame_bad = WsClientFrame::Presence {
        canvas: c,
        epoch: 1,
        camera: coordinates::home(c),
        preview: vec![[1.0, 2.0]],
        cursor: None,
        stroke: Some(style_bad),
        active_layer: 0,
    };
    assert!(WsClientFrame::decode(&serde_json::to_vec(&frame_bad).unwrap()).is_err());
}

#[test]
fn layer_blend_mode_helpers_serde_and_legacy_decode_compat() {
    use std::collections::BTreeSet;

    assert_eq!(LayerBlendMode::default(), LayerBlendMode::Normal);
    assert_eq!(LayerBlendMode::ALL.len(), 16);
    assert!(LayerBlendMode::Normal.is_normal());
    assert_eq!(LayerBlendMode::Normal.short_badge(), "");

    let mut codes = BTreeSet::new();
    let mut labels = BTreeSet::new();
    let mut badges = BTreeSet::new();
    for (idx, mode) in LayerBlendMode::ALL.into_iter().enumerate() {
        assert_eq!(mode.as_u8() as usize, idx);
        assert!(codes.insert(mode.as_u8()));
        assert!(!mode.label().is_empty());
        assert!(labels.insert(mode.label()));
        if idx == 0 {
            assert!(mode.is_normal());
            assert!(mode.short_badge().is_empty());
        } else {
            assert!(!mode.is_normal());
            assert_eq!(mode.short_badge().len(), 3, "short badge for {mode:?}");
            assert!(badges.insert(mode.short_badge()));
        }
        let encoded = serde_json::to_string(&mode).unwrap();
        let decoded: LayerBlendMode = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, mode);
    }
    assert_eq!(serde_json::to_string(&LayerBlendMode::ColorDodge).unwrap(), "\"color_dodge\"");
    assert_eq!(serde_json::to_string(&LayerBlendMode::SoftLight).unwrap(), "\"soft_light\"");

    // Legacy WorldLayer JSON without `blend_mode` or `lock_alpha` decodes cleanly and re-serializes identically.
    let legacy_layer_json = r#"{"id":1,"name":"Ink","opacity":0.5,"locked":false}"#;
    let layer: WorldLayer = serde_json::from_str(legacy_layer_json).unwrap();
    assert_eq!(layer.blend_mode, LayerBlendMode::Normal);
    assert!(!layer.lock_alpha);
    assert_eq!(serde_json::to_string(&layer).unwrap(), legacy_layer_json);

    // Legacy Edit::UpdateLayer JSON without `blend_mode` or `lock_alpha` decodes cleanly and re-serializes identically.
    let legacy_edit_json = r#"{"kind":"update_layer","layer":1,"name":"Ink","opacity":0.5,"locked":false,"expected_revision":0}"#;
    let edit: Edit = serde_json::from_str(legacy_edit_json).unwrap();
    assert_eq!(serde_json::to_string(&edit).unwrap(), legacy_edit_json);

    // Legacy RasterPatch / MediaPlacement / Stroke omit `preserve_alpha` when false and decode legacy JSON without it.
    let c = cid(81);
    let o = oid(82);
    let p = make_fill_patch(c, o, 83, 0);
    let p_json = serde_json::to_string(&p).unwrap();
    assert!(!p_json.contains("preserve_alpha"), "{p_json}");
    let p_back: RasterPatch = serde_json::from_str(&p_json).unwrap();
    assert_eq!(p_back, p);

    let m = make_media(c, o, 84, 0);
    let m_json = serde_json::to_string(&m).unwrap();
    assert!(!m_json.contains("preserve_alpha"), "{m_json}");
    let m_back: MediaPlacement = serde_json::from_str(&m_json).unwrap();
    assert_eq!(m_back, m);

    let s = make_stroke(c, o, 85, 0);
    let s_json = serde_json::to_string(&s).unwrap();
    assert!(!s_json.contains("preserve_alpha"), "{s_json}");
    let s_back: Stroke = serde_json::from_str(&s_json).unwrap();
    assert_eq!(s_back, s);
}

#[test]
fn lock_alpha_enforcement_and_required_schema_in_world_state() {
    let c = cid(90);
    let alice = oid(91);
    let dev_a = did(92);
    let mut world = WorldState::new(c, alice, "Alpha Lock".into()).unwrap();

    // Stroke::validate rejects erase && preserve_alpha.
    let mut bad_erase = make_stroke(c, alice, 1, 0);
    bad_erase.erase = true;
    bad_erase.preserve_alpha = true;
    assert!(bad_erase.validate().is_err());

    // required_schema returns SHARED_SCHEMA_CREATIVE when preserve_alpha == true on layer 0.
    let mut pa_layer0 = make_stroke(c, alice, 2, 0);
    pa_layer0.preserve_alpha = true;
    let op_pa = WorldOp {
        id: opid(1),
        canvas: c,
        author: alice,
        device: dev_a,
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: pa_layer0.clone() },
    };
    assert_eq!(op_pa.required_schema(), SHARED_SCHEMA_CREATIVE);

    let plain_op = WorldOp {
        id: opid(2),
        canvas: c,
        author: alice,
        device: dev_a,
        sequence: 1,
        authority_epoch: 1,
        action: Edit::AddStroke { stroke: make_stroke(c, alice, 3, 0) },
    };
    assert_eq!(plain_op.required_schema(), SHARED_SCHEMA);

    // preserve_alpha == true is ALLOWED even when layer.lock_alpha == false, and bumps schema to 3.
    apply_op(&mut world, alice, dev_a, 10, Edit::AddStroke { stroke: pa_layer0.clone() }).unwrap();
    assert_eq!(world.schema, SHARED_SCHEMA_CREATIVE);
    world.validate().unwrap();

    // Enable Multiply + Alpha Lock on layer 0.
    apply_op(
        &mut world,
        alice,
        dev_a,
        11,
        Edit::UpdateLayer {
            layer: 0,
            name: "Color".into(),
            opacity: 0.9,
            locked: false,
            blend_mode: LayerBlendMode::Multiply,
            lock_alpha: true,
            expected_revision: 0,
        },
    )
    .unwrap();
    assert_eq!(world.layers[0].blend_mode, LayerBlendMode::Multiply);
    assert!(world.layers[0].lock_alpha);

    // On alpha-locked layer 0: non-preserving stroke/erase/copy/patch/media are rejected with LayerAlphaLocked.
    assert_eq!(apply_op(&mut world, alice, dev_a, 12, Edit::AddStroke { stroke: make_stroke(c, alice, 20, 0) }), Err(Error::LayerAlphaLocked));
    let mut erase_s = make_stroke(c, alice, 21, 0);
    erase_s.erase = true;
    assert_eq!(apply_op(&mut world, alice, dev_a, 13, Edit::AddStroke { stroke: erase_s }), Err(Error::LayerAlphaLocked));
    assert_eq!(apply_op(&mut world, alice, dev_a, 14, Edit::AddPatch { patch: Box::new(make_fill_patch(c, alice, 22, 0)) }), Err(Error::LayerAlphaLocked));
    assert_eq!(apply_op(&mut world, alice, dev_a, 15, Edit::PlaceMedia { media: Box::new(make_media(c, alice, 23, 0)) }), Err(Error::LayerAlphaLocked));

    // Seed a non-preserve_alpha stroke on layer 1 so we can test CopyStroke onto alpha-locked layer 0.
    let s1 = make_stroke(c, alice, 24, 1);
    apply_op(&mut world, alice, dev_a, 16, Edit::AddStroke { stroke: s1.clone() }).unwrap();
    let mut copy_bad = stroke_copy(
        &world.strokes[&s1.id],
        c,
        Credit { profile: alice, label: "Alice".into() },
        StrokeCopyTarget { canvas: c, id: sid(25), owner: alice, anchor: RegionKey::default(), offset: [1.0, 1.0], scale: 1.0 },
    )
    .unwrap();
    if let Edit::CopyStroke { stroke, .. } = &mut copy_bad {
        stroke.layer = 0;
        stroke.preserve_alpha = false;
    }
    assert_eq!(apply_op(&mut world, alice, dev_a, 17, copy_bad.clone()), Err(Error::LayerAlphaLocked));

    // With preserve_alpha == true, all 4 write types succeed on alpha-locked layer 0.
    if let Edit::CopyStroke { stroke, .. } = &mut copy_bad {
        stroke.preserve_alpha = true;
    }
    apply_op(&mut world, alice, dev_a, 18, copy_bad).unwrap();

    let mut ok_stroke = make_stroke(c, alice, 26, 0);
    ok_stroke.preserve_alpha = true;
    apply_op(&mut world, alice, dev_a, 19, Edit::AddStroke { stroke: ok_stroke.clone() }).unwrap();

    let mut ok_patch = make_fill_patch(c, alice, 27, 0);
    ok_patch.preserve_alpha = true;
    apply_op(&mut world, alice, dev_a, 20, Edit::AddPatch { patch: Box::new(ok_patch.clone()) }).unwrap();

    let mut ok_media = make_media(c, alice, 28, 0);
    ok_media.preserve_alpha = true;
    apply_op(&mut world, alice, dev_a, 21, Edit::PlaceMedia { media: Box::new(ok_media.clone()) }).unwrap();

    // Set*Visible (undo/redo) is NOT blocked by lock_alpha!
    apply_op(&mut world, alice, dev_a, 22, Edit::SetStrokeVisible { stroke: ok_stroke.id, visible: false }).unwrap();
    apply_op(&mut world, alice, dev_a, 23, Edit::SetPatchVisible { patch: ok_patch.id, visible: false }).unwrap();
    apply_op(&mut world, alice, dev_a, 24, Edit::SetMediaVisible { media: ok_media.id, visible: false }).unwrap();

    // Full layer lock overrides even preserve_alpha == true with Error::LayerLocked.
    let cur_layers_rev = world.layers_revision;
    apply_op(
        &mut world,
        alice,
        dev_a,
        25,
        Edit::UpdateLayer {
            layer: 0,
            name: "Color".into(),
            opacity: 0.9,
            locked: true,
            blend_mode: LayerBlendMode::Multiply,
            lock_alpha: true,
            expected_revision: cur_layers_rev,
        },
    )
    .unwrap();
    let mut blocked = make_stroke(c, alice, 29, 0);
    blocked.preserve_alpha = true;
    assert_eq!(apply_op(&mut world, alice, dev_a, 26, Edit::AddStroke { stroke: blocked }), Err(Error::LayerLocked));

    // Checkpoint round-trip preserves blend_mode, lock_alpha, and preserve_alpha across strokes/patches/media.
    world.validate().unwrap();
    let ckpt = world.to_checkpoint();
    ckpt.validate().unwrap();
    let (zlib, comp_sha, state_sha, uncomp) = ckpt.encode_zlib().unwrap();
    let decoded = WorldCheckpoint::decode_zlib_bounded(&zlib, &comp_sha, uncomp, &state_sha, 128 * 1024 * 1024).unwrap();
    assert_eq!(decoded, ckpt);
    assert_eq!(decoded.layers[0].blend_mode, LayerBlendMode::Multiply);
    assert!(decoded.layers[0].lock_alpha);
    assert!(decoded.strokes[&ok_stroke.id].stroke.preserve_alpha);
    assert!(decoded.patches[&ok_patch.id].patch.preserve_alpha);
    assert!(decoded.media[&ok_media.id].media.preserve_alpha);
}
