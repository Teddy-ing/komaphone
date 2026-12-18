//! Untrusted wire decoding and high-entropy credential shape, independently exercised.
use photocraft_party::{
    Error, MAX_MESSAGE_BYTES, RequestId,
    protocol::{
        CHUNK_BYTES, MAX_LEGACY_ARRAY_UPLOAD_VERSION, MIN_STORED_PROTOCOL_VERSION, Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse, validate_secret,
    },
};
use serde_json::json;

fn wire() -> serde_json::Value {
    json!({
        "protocol_version":PROTOCOL_VERSION,
        "request_id":"11111111111111111111111111111111",
        "operation":{"kind":"poll","room":"22222222222222222222222222222222","after_revision":0}
    })
}

#[test]
fn protocol_requires_exact_known_version_and_fields() {
    assert_eq!(PROTOCOL_VERSION, 4);
    assert_eq!(MIN_STORED_PROTOCOL_VERSION, 1);
    assert_eq!(MAX_LEGACY_ARRAY_UPLOAD_VERSION, 2);
    let mut value = wire();
    assert!(RpcRequest::decode(&serde_json::to_vec(&value).unwrap()).is_ok());
    // Legacy v1/v2/v3 clients and future unknown protocol versions receive explicit Version errors.
    for incompatible in [0u16, 1, 2, 3, PROTOCOL_VERSION + 1] {
        value["protocol_version"] = json!(incompatible);
        assert!(matches!(RpcRequest::decode(&serde_json::to_vec(&value).unwrap()), Err(Error::Version(v)) if v == incompatible));
    }
    // Stored client outbox entries written under v1/v2/v3 remain decodable locally while 0/future versions fail.
    for stored in [1u16, 2, 3, PROTOCOL_VERSION] {
        value["protocol_version"] = json!(stored);
        let decoded = RpcRequest::decode_stored(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(decoded.protocol_version, stored);
    }
    for bad_stored in [0u16, PROTOCOL_VERSION + 1, u16::MAX] {
        value["protocol_version"] = json!(bad_stored);
        assert!(matches!(RpcRequest::decode_stored(&serde_json::to_vec(&value).unwrap()), Err(Error::Version(v)) if v == bad_stored));
    }
    value["protocol_version"] = json!(PROTOCOL_VERSION);
    value["actor"] = json!("33333333333333333333333333333333");
    assert!(RpcRequest::decode(&serde_json::to_vec(&value).unwrap()).is_err(), "body cannot claim a principal");
    value.as_object_mut().unwrap().remove("actor");
    value["operation"]["actor"] = json!("33333333333333333333333333333333");
    assert!(RpcRequest::decode(&serde_json::to_vec(&value).unwrap()).is_err());
    value["operation"] = json!({"kind":"trusted_tick","now_ms":1});
    assert!(RpcRequest::decode(&serde_json::to_vec(&value).unwrap()).is_err(), "trusted clock must not be a client method");
}

#[test]
fn malformed_ids_types_and_oversize_bytes_fail_without_panicking() {
    for malformed in ["", "0", "00000000000000000000000000000000", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "éééééééééééééééé"] {
        let mut value = wire();
        value["request_id"] = json!(malformed);
        assert!(RpcRequest::decode(&serde_json::to_vec(&value).unwrap()).is_err());
    }
    for revision in [json!(-1), json!(1.5), json!("1"), json!(null)] {
        let mut value = wire();
        value["operation"]["after_revision"] = revision;
        assert!(RpcRequest::decode(&serde_json::to_vec(&value).unwrap()).is_err());
    }
    for bytes in [vec![b' '; MAX_MESSAGE_BYTES + 1], b"{\"protocol_version\":1".to_vec(), vec![0xff]] {
        let result = std::panic::catch_unwind(|| RpcRequest::decode(&bytes));
        assert!(result.is_ok());
        assert!(result.unwrap().is_err());
    }
}

#[test]
fn maximum_binary_chunk_fits_json_envelope_and_round_trips_exactly() {
    let request = RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: RequestId::new("11111111111111111111111111111111").unwrap(),
        operation: Operation::Upload {
            room: photocraft_party::RoomId::new("22222222222222222222222222222222").unwrap(),
            hash: photocraft_party::AssetHash::new(&"3".repeat(64)).unwrap(),
            total: CHUNK_BYTES as u64,
            offset: 0,
            bytes: vec![255; CHUNK_BYTES],
            finish: true,
        },
    };
    let bytes = serde_json::to_vec(&request).unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(!text.contains("[255,255"), "Upload must serialize as base64, not JSON integer array");
    // 32 KiB raw -> ~44 KB base64 JSON, well under 50% of the ~131 KB legacy JSON array size.
    assert!(bytes.len() < 48 * 1024, "unexpectedly large upload JSON: {} bytes", bytes.len());
    assert!(bytes.len() <= MAX_MESSAGE_BYTES);
    assert!(RpcRequest::decode(&bytes).unwrap() == request);

    let chunk_resp = RpcResponse::AssetChunk { bytes: vec![200; CHUNK_BYTES], total: CHUNK_BYTES as u64 };
    let resp_bytes = serde_json::to_vec(&chunk_resp).unwrap();
    assert!(!std::str::from_utf8(&resp_bytes).unwrap().contains("[200,200"));
    assert_eq!(serde_json::from_slice::<RpcResponse>(&resp_bytes).unwrap(), chunk_resp);

    // Oversized base64 Upload / AssetChunk payloads are rejected cleanly.
    let over_req = RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: RequestId::new("11111111111111111111111111111111").unwrap(),
        operation: Operation::Upload {
            room: photocraft_party::RoomId::new("22222222222222222222222222222222").unwrap(),
            hash: photocraft_party::AssetHash::new(&"3".repeat(64)).unwrap(),
            total: CHUNK_BYTES as u64 + 1,
            offset: 0,
            bytes: vec![255; CHUNK_BYTES + 1],
            finish: true,
        },
    };
    assert!(RpcRequest::decode(&serde_json::to_vec(&over_req).unwrap()).is_err());
    let over_resp = serde_json::to_vec(&RpcResponse::AssetChunk { bytes: vec![1; CHUNK_BYTES + 1], total: 1 }).unwrap();
    assert!(serde_json::from_slice::<RpcResponse>(&over_resp).is_err());
}

#[test]
fn decode_stored_reads_legacy_v1_v2_upload_arrays_while_wire_v3_requires_base64() {
    let png_header = vec![137_u8, 80, 78, 71, 13, 10, 26, 10];
    for legacy_version in [1u16, 2] {
        let legacy_json = json!({
            "protocol_version": legacy_version,
            "request_id": "11111111111111111111111111111111",
            "operation": {
                "kind": "upload",
                "room": "22222222222222222222222222222222",
                "hash": "3".repeat(64),
                "total": png_header.len(),
                "offset": 0,
                "bytes": png_header,
                "finish": true
            }
        });
        let raw = serde_json::to_vec(&legacy_json).unwrap();
        // Wire decoder must reject legacy versions AND raw integer arrays.
        assert!(RpcRequest::decode(&raw).is_err());
        // Outbox storage decoder must recover legacy v1/v2 Upload rows seamlessly.
        let decoded = RpcRequest::decode_stored(&raw).unwrap();
        assert_eq!(decoded.protocol_version, legacy_version);
        assert!(matches!(decoded.operation, Operation::Upload { ref bytes, .. } if bytes == &png_header));
    }

    // Wire v3 and v4 MUST NOT accept a raw integer array on either decode() or decode_stored().
    for version in [3u16, PROTOCOL_VERSION] {
        let array_json = json!({
            "protocol_version": version,
            "request_id": "11111111111111111111111111111111",
            "operation": {
                "kind": "upload",
                "room": "22222222222222222222222222222222",
                "hash": "3".repeat(64),
                "total": 4,
                "offset": 0,
                "bytes": [137, 80, 78, 71],
                "finish": true
            }
        });
        let array_raw = serde_json::to_vec(&array_json).unwrap();
        assert!(RpcRequest::decode(&array_raw).is_err(), "v{version} wire decode must reject raw array");
        assert!(RpcRequest::decode_stored(&array_raw).is_err(), "v{version} decode_stored must reject raw array");
    }

    // Legacy v1/v2 Upload row exceeding CHUNK_BYTES is rejected.
    let oversized_legacy = json!({
        "protocol_version": 2,
        "request_id": "11111111111111111111111111111111",
        "operation": {
            "kind": "upload",
            "room": "22222222222222222222222222222222",
            "hash": "3".repeat(64),
            "total": CHUNK_BYTES + 1,
            "offset": 0,
            "bytes": vec![1u8; CHUNK_BYTES + 1],
            "finish": true
        }
    });
    assert!(RpcRequest::decode_stored(&serde_json::to_vec(&oversized_legacy).unwrap()).is_err());
}

#[test]
fn stored_compatibility_matrix_across_all_protocol_versions() {
    let request_id = "11111111111111111111111111111111";
    let room_id = "22222222222222222222222222222222";
    let project_id = "33333333333333333333333333333333";
    let hash = "4".repeat(64);
    let sample_payload = b"KOMA_STORED_MATRIX_BYTES".to_vec();
    let sample_b64 = "S09NQV9TVE9SRURfTUFUUklYX0JZVEVT";

    let operations = [
        ("poll", json!({"kind": "poll", "room": room_id, "after_revision": 0})),
        ("create", json!({"kind": "create", "mode": serde_json::to_value(photocraft_party::Mode::Animation { rotations: 1 }).unwrap(), "timer_ms": null})),
        ("join", json!({"kind": "join", "room": room_id, "invitation": "5".repeat(64)})),
        ("revoke_invite", json!({"kind": "revoke_invite", "room": room_id, "invitation_id": request_id})),
        ("apply_kick", json!({"kind": "apply", "room": room_id, "expected_revision": 1, "action": {"kind": "kick", "participant": project_id}})),
        ("disconnect", json!({"kind": "disconnect", "room": room_id})),
        ("fetch", json!({"kind": "fetch", "room": room_id, "hash": hash, "offset": 0})),
        (
            "upload_b64",
            json!({
                "kind": "upload",
                "room": room_id,
                "hash": hash,
                "total": sample_payload.len(),
                "offset": 0,
                "bytes": sample_b64,
                "finish": true
            }),
        ),
        (
            "apply_submit_legacy_no_extent",
            json!({
                "kind": "apply",
                "room": room_id,
                "expected_revision": 1,
                "action": {
                    "kind": "submit",
                    "epoch": 1,
                    "submission": {
                        "id": "66666666666666666666666666666666",
                        "assignment": {"game": "77777777777777777777777777777777", "chain": 0, "round": 0},
                        "author": "88888888888888888888888888888888",
                        "project": project_id,
                        "revision": 1,
                        "image": {"hash": hash, "bytes": 4096},
                        "checkpoint": {"id": "99999999999999999999999999999999", "asset": {"hash": hash, "bytes": 4096}},
                        "replay": {
                            "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                            "baseline": {"id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "asset": {"hash": hash, "bytes": 4096}},
                            "end_event": "cccccccccccccccccccccccccccccccc",
                            "event_count": 1,
                            "duration_ms": 20
                        },
                        "assets": [{"hash": hash, "bytes": 4096}],
                        "note": "Follow the line",
                        "seam": null
                    }
                }
            }),
        ),
    ];

    for version in MIN_STORED_PROTOCOL_VERSION..=PROTOCOL_VERSION {
        for (name, op) in &operations {
            let raw = serde_json::to_vec(&json!({
                "protocol_version": version,
                "request_id": request_id,
                "operation": op,
            }))
            .unwrap();
            let stored = RpcRequest::decode_stored(&raw).unwrap_or_else(|e| panic!("v{version} {name} decode_stored failed: {e:?}"));
            assert_eq!(stored.protocol_version, version);
            if *name == "upload_b64" {
                assert!(matches!(stored.operation, Operation::Upload { ref bytes, .. } if bytes == &sample_payload));
            }
            if *name == "apply_submit_legacy_no_extent" {
                assert!(matches!(
                    stored.operation,
                    Operation::Apply { ref action, .. }
                        if matches!(**action, photocraft_party::room::Action::Submit { ref submission, .. } if submission.extent.is_none() && submission.guide.is_none())
                ));
            }

            let wire = RpcRequest::decode(&raw);
            if version == PROTOCOL_VERSION {
                assert!(wire.is_ok(), "v{version} {name} wire decode must succeed");
            } else {
                assert!(matches!(wire, Err(Error::Version(v)) if v == version), "v{version} {name} wire decode must reject legacy version");
            }
        }
    }
}

#[test]
fn legacy_upload_arrays_and_out_of_range_versions_matrix() {
    let request_id = "11111111111111111111111111111111";
    let room_id = "22222222222222222222222222222222";
    let hash = "4".repeat(64);
    let sample_payload = b"KOMA_STORED_MATRIX_BYTES".to_vec();

    // Legacy v1/v2 integer-array Upload decode_stored works while v3/v4 and wire decode reject it.
    for version in MIN_STORED_PROTOCOL_VERSION..=MAX_LEGACY_ARRAY_UPLOAD_VERSION {
        let raw = serde_json::to_vec(&json!({
            "protocol_version": version,
            "request_id": request_id,
            "operation": {
                "kind": "upload",
                "room": room_id,
                "hash": hash,
                "total": sample_payload.len(),
                "offset": 0,
                "bytes": sample_payload,
                "finish": true
            }
        }))
        .unwrap();
        let stored = RpcRequest::decode_stored(&raw).unwrap();
        assert_eq!(stored.protocol_version, version);
        assert!(matches!(stored.operation, Operation::Upload { ref bytes, .. } if bytes == &sample_payload));
        assert!(RpcRequest::decode(&raw).is_err());
    }
    for version in (MAX_LEGACY_ARRAY_UPLOAD_VERSION + 1)..=PROTOCOL_VERSION {
        let raw = serde_json::to_vec(&json!({
            "protocol_version": version,
            "request_id": request_id,
            "operation": {
                "kind": "upload",
                "room": room_id,
                "hash": hash,
                "total": sample_payload.len(),
                "offset": 0,
                "bytes": sample_payload,
                "finish": true
            }
        }))
        .unwrap();
        assert!(RpcRequest::decode(&raw).is_err());
        assert!(RpcRequest::decode_stored(&raw).is_err());
    }

    for out_of_range in [0u16, PROTOCOL_VERSION + 1, u16::MAX] {
        let raw = serde_json::to_vec(&json!({
            "protocol_version": out_of_range,
            "request_id": request_id,
            "operation": {"kind": "poll", "room": room_id, "after_revision": 0}
        }))
        .unwrap();
        assert!(matches!(RpcRequest::decode(&raw), Err(Error::Version(v)) if v == out_of_range));
        assert!(matches!(RpcRequest::decode_stored(&raw), Err(Error::Version(v)) if v == out_of_range));
    }
}

#[test]
fn secret_validation_rejects_short_zero_unicode_or_noncanonical_values() {
    assert!(validate_secret(&"1".repeat(64)).is_ok());
    for value in ["1".repeat(63), "1".repeat(65), "0".repeat(64), "A".repeat(64), "é".repeat(32), "g".repeat(64)] {
        assert!(validate_secret(&value).is_err());
    }
}
