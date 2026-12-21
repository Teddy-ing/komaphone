//! Stored schema and wire compatibility contract tests for shared-canvas state,
//! checkpoints, operations, and bounded `world_protocol` actions.
use photocraft_scene::shared::media::AssetHash;
use photocraft_scene::shared::{
    AcceptedOp, DeviceId, Edit, OpId, SHARED_SCHEMA, SHARED_SCHEMA_BRUSH, SHARED_SCHEMA_CREATIVE, WorldCheckpoint, WorldOp, WorldState,
};
use photocraft_scene::world_protocol::{self as wire, Action, CheckpointRef, PreviewStyle, Request};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId};
use serde_json::json;

fn hex32(n: u128) -> String {
    format!("{n:032x}")
}

fn hex64(byte: u8) -> String {
    format!("{byte:02x}").repeat(32)
}

#[test]
fn stored_world_state_and_checkpoint_deserialize_across_all_schemas_1_to_3() {
    let canvas_id = hex32(1);
    let owner_id = hex32(2);
    let device_id = hex32(3);
    let stroke_id = hex32(4);
    let op_id = hex32(5);

    for schema in [SHARED_SCHEMA, SHARED_SCHEMA_BRUSH, SHARED_SCHEMA_CREATIVE] {
        // Legacy JSON omits schema-v3 fields (`layers`, `layer_order`, `layers_revision`, `patches`, `import_origin`, `base_revision`)
        // and omits brush-v2 / creative stroke fields (`brush`, `samples`, `layer`).
        let legacy_stroke = json!({
            "id": stroke_id,
            "canvas": canvas_id,
            "owner": owner_id,
            "revision": 0,
            "anchor": RegionKey::default(),
            "points": [[0.0, 0.0], [16.0, 16.0]],
            "width": 4.0,
            "color": Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
            "erase": false
        });
        let legacy_shared_stroke = json!({
            "stroke": legacy_stroke,
            "device": device_id,
            "created_revision": 1,
            "changed_revision": 1,
            "visible": true
        });
        let legacy_event = json!({
            "revision": 1,
            "op": {
                "id": op_id,
                "canvas": canvas_id,
                "author": owner_id,
                "device": device_id,
                "sequence": 1,
                "authority_epoch": 1,
                "action": {
                    "kind": "add_stroke",
                    "stroke": legacy_stroke
                }
            }
        });

        let state_json = json!({
            "schema": schema,
            "canvas": canvas_id,
            "owner": owner_id,
            "name": "Compat Canvas",
            "initial_name": "Compat Canvas",
            "revision": 1,
            "metadata_revision": 0,
            "strokes": { &stroke_id: legacy_shared_stroke },
            "tours": {},
            "media": {},
            "limits": {
                "max_operations": 65536,
                "max_strokes": 16384,
                "max_points": 2097152,
                "max_tours": 64,
                "max_media": 64,
                "max_media_frames": 1024,
                "max_patches": 16384
            },
            "points": 2,
            "media_frames": 0,
            "sequences": { &device_id: 1 },
            "device_authors": { &device_id: owner_id },
            "receipts": { &op_id: 0 },
            "events": [legacy_event],
            "tour_revisions": {}
        });
        let state: WorldState = serde_json::from_value(state_json).unwrap_or_else(|e| panic!("WorldState schema {schema} decode failed: {e}"));
        assert_eq!(state.schema, schema);
        assert_eq!(state.revision, 1);
        assert_eq!(state.strokes.len(), 1);
        assert!(state.patches.is_empty());
        assert!(state.import_origin.is_none());
        assert_eq!(state.layers_revision, 0);
        assert!(state.canonical_hash().is_ok());

        let ckpt_json = json!({
            "schema": schema,
            "canvas": canvas_id,
            "owner": owner_id,
            "name": "Compat Canvas",
            "initial_name": "Compat Canvas",
            "revision": 1,
            "metadata_revision": 0,
            "strokes": { &stroke_id: legacy_shared_stroke },
            "tours": {},
            "media": {},
            "limits": {
                "max_operations": 65536,
                "max_strokes": 16384,
                "max_points": 2097152,
                "max_tours": 64,
                "max_media": 64,
                "max_media_frames": 1024,
                "max_patches": 16384
            },
            "points": 2,
            "media_frames": 0,
            "sequences": { &device_id: 1 },
            "device_authors": { &device_id: owner_id },
            "tour_revisions": {}
        });
        let ckpt: WorldCheckpoint = serde_json::from_value(ckpt_json).unwrap_or_else(|e| panic!("WorldCheckpoint schema {schema} decode failed: {e}"));
        assert_eq!(ckpt.schema, schema);
        ckpt.validate().unwrap_or_else(|e| panic!("WorldCheckpoint schema {schema} validate failed: {e}"));
    }

    for invalid_schema in [0u32, SHARED_SCHEMA_CREATIVE + 1, u32::MAX] {
        let mut state = WorldState::new(CanvasId::new(&canvas_id).unwrap(), OwnerId::new(&owner_id).unwrap(), "Bad".into()).unwrap();
        state.schema = invalid_schema;
        let bytes = serde_json::to_vec(&state).unwrap();
        let bad: WorldState = serde_json::from_slice(&bytes).unwrap();
        let ckpt = WorldCheckpoint {
            schema: bad.schema,
            canvas: bad.canvas,
            owner: bad.owner,
            name: bad.name.clone(),
            initial_name: bad.name.clone(),
            revision: 0,
            metadata_revision: 0,
            strokes: Default::default(),
            tours: Default::default(),
            media: Default::default(),
            layers: bad.layers.clone(),
            layer_order: bad.layer_order,
            layers_revision: 0,
            patches: Default::default(),
            import_origin: None,
            limits: Default::default(),
            points: 0,
            media_frames: 0,
            sequences: Default::default(),
            device_authors: Default::default(),
            tour_revisions: Default::default(),
        };
        assert!(ckpt.validate().is_err(), "schema {invalid_schema} must fail validation");
    }
}

#[test]
fn checkpoint_ref_and_preview_style_preserve_schema_and_legacy_defaults() {
    let canvas = CanvasId::new(&hex32(10)).unwrap();
    let hash = AssetHash::new(&hex64(0xab)).unwrap();
    for schema_ver in SHARED_SCHEMA..=SHARED_SCHEMA_CREATIVE {
        let ckpt_ref = CheckpointRef {
            canvas,
            revision: 128,
            schema_ver,
            chain_hash: hash,
            state_hash: hash,
            compressed_sha256: hash,
            compressed_bytes: 1024,
            uncompressed_bytes: 4096,
        };
        assert!(ckpt_ref.validate().is_ok(), "schema_ver {schema_ver} must validate");
    }
    for invalid_ver in [0u32, SHARED_SCHEMA_CREATIVE + 1] {
        let ckpt_ref = CheckpointRef {
            canvas,
            revision: 128,
            schema_ver: invalid_ver,
            chain_hash: hash,
            state_hash: hash,
            compressed_sha256: hash,
            compressed_bytes: 1024,
            uncompressed_bytes: 4096,
        };
        assert!(ckpt_ref.validate().is_err(), "schema_ver {invalid_ver} must fail");
    }

    let preview_legacy = json!({
        "id": hex32(20),
        "anchor": RegionKey::default(),
        "width": 3.5,
        "color": Srgba { rgba: [0.5, 0.5, 0.5, 1.0] },
        "erase": false
    });
    let style: PreviewStyle = serde_json::from_value(preview_legacy).unwrap();
    assert!(style.brush.is_none());
    assert!(style.samples.is_none());
    assert_eq!(style.layer, 0);
}

#[test]
fn world_protocol_request_matrix_and_action_debug_secret_redaction() {
    let canvas = CanvasId::new(&hex32(1)).unwrap();
    let owner = OwnerId::new(&hex32(2)).unwrap();
    let device = DeviceId::new(&hex32(3)).unwrap();
    let op_id = OpId::new(&hex32(4)).unwrap();
    let stroke_id = StrokeId::new(&hex32(5)).unwrap();

    let stroke = Stroke {
        id: stroke_id,
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[0.0, 0.0], [8.0, 8.0]],
        width: 3.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let op = WorldOp { id: op_id, canvas, author: owner, device, sequence: 1, authority_epoch: 1, action: Edit::AddStroke { stroke } };
    let accepted = AcceptedOp { revision: 1, op: op.clone() };
    let accepted_raw = serde_json::to_vec(&accepted).unwrap();
    let decoded_accepted: AcceptedOp = serde_json::from_slice(&accepted_raw).unwrap();
    assert_eq!(decoded_accepted, accepted);

    let secret = "top-secret-invite-bearer-token-value";
    let invite_code = "ABCD-2345";
    let actions = [
        Action::Create { canvas, name: "Studio".into() },
        Action::List { after: None, limit: 32 },
        Action::Append { operation: op.clone() },
        Action::AppendBatch { operations: vec![op] },
        Action::CheckpointMeta { canvas },
        Action::Presence {
            canvas,
            epoch: 1,
            camera: photocraft_scene::coordinates::home(canvas),
            preview: vec![],
            cursor: None,
            stroke: None,
            active_layer: 2,
        },
        Action::Invite { canvas, id: op_id, recipient: owner, secret: secret.into(), expires_at_ms: 999_999 },
        Action::PreviewInvite { code_or_token: invite_code.into() },
        Action::Accept { canvas, id: op_id, secret: secret.into() },
        Action::AcceptCode { code_or_token: invite_code.into() },
    ];

    for action in actions {
        let dbg = format!("{action:?}");
        assert!(!dbg.contains(secret), "Debug leaked invite secret: {dbg}");
        assert!(!dbg.contains(invite_code), "Debug leaked invite code: {dbg}");

        let req = Request { version: wire::VERSION, action };
        let encoded = serde_json::to_vec(&req).unwrap();
        let decoded: Request = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.version, wire::VERSION);
    }

    // Legacy / future protocol versions preserve explicit version tag in Request envelope for service rejection.
    for version in [0u16, 1, wire::VERSION.saturating_sub(1), wire::VERSION + 1] {
        let raw = serde_json::to_vec(&json!({
            "version": version,
            "action": {"kind": "identity"}
        }))
        .unwrap();
        let req: Request = serde_json::from_slice(&raw).unwrap();
        assert_eq!(req.version, version);
    }
}

#[test]
fn append_batch_bounds_validation() {
    use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance};
    use photocraft_scene::shared::{MediaId, StrokeProvenance};
    use photocraft_scene::world_protocol::{MAX_APPEND_BATCH, Response};

    let canvas = CanvasId::new(&hex32(101)).unwrap();
    let other_canvas = CanvasId::new(&hex32(102)).unwrap();
    let owner = OwnerId::new(&hex32(103)).unwrap();
    let other_owner = OwnerId::new(&hex32(104)).unwrap();
    let device = DeviceId::new(&hex32(105)).unwrap();
    let other_device = DeviceId::new(&hex32(106)).unwrap();

    let mk_stroke_op = |n: u64, seq: u64| {
        let stroke = Stroke {
            id: StrokeId::new(&hex32(1000 + u128::from(n))).unwrap(),
            canvas,
            owner,
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[0.0, 0.0], [5.0, 5.0]],
            width: 3.0,
            color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 0,
            preserve_alpha: false,
        };
        WorldOp {
            id: OpId::new(&hex32(2000 + u128::from(n))).unwrap(),
            canvas,
            author: owner,
            device,
            sequence: seq,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke },
        }
    };

    // Valid batch of 1 and MAX_APPEND_BATCH consecutive ops round-trips & decodes.
    for count in [1usize, MAX_APPEND_BATCH] {
        let ops: Vec<WorldOp> = (0..count).map(|i| mk_stroke_op(i as u64 + 1, i as u64 + 1)).collect();
        let req = Request { version: wire::VERSION, action: Action::AppendBatch { operations: ops.clone() } };
        let encoded = serde_json::to_vec(&req).unwrap();
        let decoded = Request::decode(&encoded).unwrap();
        assert!(matches!(decoded.action, Action::AppendBatch { ref operations } if operations.len() == count));
        let dbg = format!("{:?}", decoded.action);
        assert!(dbg.contains("AppendBatch"), "{dbg}");
    }

    // Response::AcceptedBatch round-trips with kind="accepted_batch".
    let ev = AcceptedOp { revision: 1, op: mk_stroke_op(1, 1) };
    let resp = Response::AcceptedBatch { events: vec![ev] };
    let resp_json = serde_json::to_string(&resp).unwrap();
    assert!(resp_json.contains("\"kind\":\"accepted_batch\""), "{resp_json}");
    let decoded_resp: Response = serde_json::from_str(&resp_json).unwrap();
    assert!(matches!(decoded_resp, Response::AcceptedBatch { events } if events.len() == 1));

    // Empty batch rejected.
    let empty_req = serde_json::to_vec(&Request { version: wire::VERSION, action: Action::AppendBatch { operations: vec![] } }).unwrap();
    assert!(Request::decode(&empty_req).is_err());

    // Batch exceeding MAX_APPEND_BATCH rejected.
    let too_many: Vec<WorldOp> = (0..=MAX_APPEND_BATCH).map(|i| mk_stroke_op(i as u64 + 1, i as u64 + 1)).collect();
    let over_req = serde_json::to_vec(&Request { version: wire::VERSION, action: Action::AppendBatch { operations: too_many } }).unwrap();
    assert!(Request::decode(&over_req).is_err());

    // Non-uniform canvas / author / device / authority_epoch rejected.
    let mut bad_canvas = vec![mk_stroke_op(1, 1), mk_stroke_op(2, 2)];
    bad_canvas[1].canvas = other_canvas;
    assert!(wire::validate_append_batch(&bad_canvas).is_err());

    let mut bad_author = vec![mk_stroke_op(1, 1), mk_stroke_op(2, 2)];
    bad_author[1].author = other_owner;
    assert!(wire::validate_append_batch(&bad_author).is_err());

    let mut bad_device = vec![mk_stroke_op(1, 1), mk_stroke_op(2, 2)];
    bad_device[1].device = other_device;
    assert!(wire::validate_append_batch(&bad_device).is_err());

    let mut bad_epoch = vec![mk_stroke_op(1, 1), mk_stroke_op(2, 2)];
    bad_epoch[1].authority_epoch = 2;
    assert!(wire::validate_append_batch(&bad_epoch).is_err());

    // Non-consecutive sequences rejected (gap, duplicate, reversed).
    assert!(wire::validate_append_batch(&[mk_stroke_op(1, 1), mk_stroke_op(2, 3)]).is_err());
    assert!(wire::validate_append_batch(&[mk_stroke_op(1, 1), mk_stroke_op(2, 1)]).is_err());
    assert!(wire::validate_append_batch(&[mk_stroke_op(1, 2), mk_stroke_op(2, 1)]).is_err());

    // Duplicate OpId rejected.
    let mut dup_id = vec![mk_stroke_op(1, 1), mk_stroke_op(2, 2)];
    dup_id[1].id = dup_id[0].id;
    assert!(wire::validate_append_batch(&dup_id).is_err());

    // PlaceMedia & CopyStroke rejected inside AppendBatch.
    let media_op = WorldOp {
        id: OpId::new(&hex32(3001)).unwrap(),
        canvas,
        author: owner,
        device,
        sequence: 1,
        authority_epoch: 1,
        action: Edit::PlaceMedia {
            media: Box::new(MediaPlacement {
                id: MediaId::new(&hex32(3002)).unwrap(),
                canvas,
                owner,
                layer: 0,
                anchor: RegionKey::default(),
                offset: [0.0, 0.0],
                width: 10.0,
                height: 10.0,
                frames: vec![MediaFrame { hash: AssetHash::new(&hex64(0x11)).unwrap(), byte_len: 128, width: 10, height: 10, duration_ms: 100 }],
                looping: false,
                provenance: Provenance {
                    source: MediaSource::Canvas { canvas: other_canvas, media: MediaId::new(&hex32(3003)).unwrap() },
                    source_revision: 1,
                    artifact_hash: AssetHash::new(&hex64(0x22)).unwrap(),
                    authors: vec![Credit { profile: owner, label: "Artist".into() }],
                },
                preserve_alpha: false,
            }),
        },
    };
    assert!(wire::validate_append_batch(&[media_op]).is_err());

    let copy_op = WorldOp {
        id: OpId::new(&hex32(3004)).unwrap(),
        canvas,
        author: owner,
        device,
        sequence: 1,
        authority_epoch: 1,
        action: Edit::CopyStroke {
            stroke: match mk_stroke_op(10, 1).action {
                Edit::AddStroke { stroke } => stroke,
                _ => unreachable!(),
            },
            provenance: Box::new(StrokeProvenance {
                canvas: other_canvas,
                stroke: StrokeId::new(&hex32(3005)).unwrap(),
                source_revision: 1,
                artifact_hash: AssetHash::new(&hex64(0x33)).unwrap(),
                author: Credit { profile: owner, label: "Artist".into() },
                offset: [0.0, 0.0],
                scale: 1.0,
            }),
        },
    };
    assert!(wire::validate_append_batch(&[copy_op]).is_err());

    // Invalid op inside batch (erase && preserve_alpha) rejected.
    let mut invalid_op = mk_stroke_op(20, 1);
    if let Edit::AddStroke { stroke } = &mut invalid_op.action {
        stroke.erase = true;
        stroke.preserve_alpha = true;
    }
    assert!(wire::validate_append_batch(&[invalid_op]).is_err());
}

#[test]
fn presence_active_layer_bounds_validation() {
    use photocraft_scene::world_protocol::{Peer, WsClientFrame, WsServerFrame};

    let canvas = CanvasId::new(&hex32(101)).unwrap();
    let owner = OwnerId::new(&hex32(103)).unwrap();
    let device = DeviceId::new(&hex32(105)).unwrap();

    // Presence active_layer: 0 omitted, 0..=7 accepted, >= 8 rejected across HTTP and WS.
    let cam = photocraft_scene::coordinates::home(canvas);
    let pres0 = Action::Presence { canvas, epoch: 1, camera: cam.clone(), preview: vec![], cursor: None, stroke: None, active_layer: 0 };
    assert!(!serde_json::to_string(&pres0).unwrap().contains("active_layer"));
    let req_ok = Request {
        version: wire::VERSION,
        action: Action::Presence { canvas, epoch: 1, camera: cam.clone(), preview: vec![], cursor: None, stroke: None, active_layer: 7 },
    };
    assert!(Request::decode(&serde_json::to_vec(&req_ok).unwrap()).is_ok());

    let req_bad = Request {
        version: wire::VERSION,
        action: Action::Presence { canvas, epoch: 1, camera: cam.clone(), preview: vec![], cursor: None, stroke: None, active_layer: 8 },
    };
    assert!(Request::decode(&serde_json::to_vec(&req_bad).unwrap()).is_err());

    let upd_bad = Request {
        version: wire::VERSION,
        action: Action::PresenceUpdate {
            canvas,
            epoch: 1,
            stream: OpId::new(&hex32(4001)).unwrap(),
            serial: 1,
            camera: cam.clone(),
            preview: vec![],
            cursor: None,
            stroke: None,
            active_layer: 8,
        },
    };
    assert!(Request::decode(&serde_json::to_vec(&upd_bad).unwrap()).is_err());

    let ws_bad = WsClientFrame::Presence { canvas, epoch: 1, camera: cam.clone(), preview: vec![], cursor: None, stroke: None, active_layer: 8 };
    assert!(WsClientFrame::decode(&serde_json::to_vec(&ws_bad).unwrap()).is_err());

    let server_bad = WsServerFrame::CanvasPresence {
        canvas,
        peers: vec![Peer { profile: owner, device, camera: cam.clone(), preview: vec![], cursor: None, stroke: None, expires_at_ms: 1000, active_layer: 8 }],
    };
    assert!(WsServerFrame::decode(&serde_json::to_vec(&server_bad).unwrap()).is_err());

    // PreviewStyle with erase && preserve_alpha rejected in presence validation.
    let bad_style = PreviewStyle {
        id: StrokeId::new(&hex32(4002)).unwrap(),
        anchor: RegionKey::default(),
        width: 4.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: true,
        brush: None,
        samples: None,
        layer: 0,
        preserve_alpha: true,
    };
    let ws_bad_style =
        WsClientFrame::Presence { canvas, epoch: 1, camera: cam, preview: vec![[0.0, 0.0]], cursor: None, stroke: Some(bad_style), active_layer: 0 };
    assert!(WsClientFrame::decode(&serde_json::to_vec(&ws_bad_style).unwrap()).is_err());
}
