//! Versioned private-service wire contract. Credentials never belong in URLs or logs.
use crate::{
    Error, Result,
    contracts::{AssetHash, AssetRef, AssignmentId, GameId, MAX_MESSAGE_BYTES, MAX_ROOM_SNAPSHOT_BYTES, Mode, Participant, RequestId, RoomId, decode_bounded},
    room::{Action, ApplyOutcome, RoomView},
};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 4;
pub const MIN_STORED_PROTOCOL_VERSION: u16 = 1;
pub const MAX_LEGACY_ARRAY_UPLOAD_VERSION: u16 = 2;
pub const CHUNK_BYTES: usize = 32 * 1024;
pub const MAX_RESPONSE_BYTES: usize = MAX_ROOM_SNAPSHOT_BYTES + MAX_MESSAGE_BYTES;

// Deliberately no Debug: pairing and invitation operations contain secrets.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcRequest {
    pub protocol_version: u16,
    pub request_id: RequestId,
    pub operation: Operation,
}
impl RpcRequest {
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let request: Self = decode_bounded(bytes)?;
        if request.protocol_version != PROTOCOL_VERSION {
            return Err(Error::Version(request.protocol_version));
        }
        Ok(request)
    }

    /// Decodes a locally stored client outbox request written by a compatible prior
    /// protocol version (`MIN_STORED_PROTOCOL_VERSION..=PROTOCOL_VERSION`). Wire
    /// transport boundaries must continue using strict [`Self::decode`].
    pub fn decode_stored(bytes: &[u8]) -> Result<Self> {
        match decode_bounded::<Self>(bytes) {
            Ok(request) => {
                if !(MIN_STORED_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&request.protocol_version) {
                    return Err(Error::Version(request.protocol_version));
                }
                Ok(request)
            }
            Err(original_err) => {
                if let Ok(legacy) = decode_bounded::<LegacyUploadRequest>(bytes) {
                    if !(MIN_STORED_PROTOCOL_VERSION..=MAX_LEGACY_ARRAY_UPLOAD_VERSION).contains(&legacy.protocol_version) {
                        return Err(Error::Version(legacy.protocol_version));
                    }
                    let LegacyUploadOperation::Upload { room, hash, total, offset, bytes, finish } = legacy.operation;
                    if bytes.len() > CHUNK_BYTES {
                        return Err(Error::Limit("upload chunk"));
                    }
                    return Ok(Self {
                        protocol_version: legacy.protocol_version,
                        request_id: legacy.request_id,
                        operation: Operation::Upload { room, hash, total, offset, bytes, finish },
                    });
                }
                Err(original_err)
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Pair {
        participant: Participant,
        credential: String,
    },
    Create {
        mode: Mode,
        timer_ms: Option<u64>,
    },
    Join {
        room: RoomId,
        invitation: String,
    },
    Invite {
        room: RoomId,
        secret: String,
        expires_in_ms: u64,
        uses: u8,
    },
    RevokeInvite {
        room: RoomId,
        invitation_id: RequestId,
    },
    Poll {
        room: RoomId,
        after_revision: u64,
    },
    Apply {
        room: RoomId,
        expected_revision: u64,
        action: Box<Action>,
    },
    Disconnect {
        room: RoomId,
    },
    Upload {
        room: RoomId,
        hash: AssetHash,
        total: u64,
        offset: u64,
        #[serde(with = "serde_chunk_b64")]
        bytes: Vec<u8>,
        finish: bool,
    },
    Fetch {
        room: RoomId,
        hash: AssetHash,
        offset: u64,
    },
    Notes {
        room: RoomId,
    },
    History {
        room: RoomId,
        after_revision: u64,
    },
    Game {
        room: RoomId,
        game: GameId,
    },
    GameFetch {
        room: RoomId,
        game: GameId,
        revision: u64,
        hash: AssetHash,
        offset: u64,
    },
    GameNotes {
        room: RoomId,
        game: GameId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchivedGameSummary {
    pub game: GameId,
    pub revision: u64,
    pub mode: Mode,
    pub complete: bool,
    pub authors: Vec<Participant>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RpcResponse {
    Paired {
        participant: Participant,
    },
    Room {
        view: Box<RoomView>,
        outcome: Option<ApplyOutcome>,
    },
    Invitation {
        id: RequestId,
        expires_at_ms: u64,
    },
    Revoked,
    Disconnected,
    Uploaded {
        asset: Option<AssetRef>,
        next_offset: u64,
    },
    AssetChunk {
        #[serde(with = "serde_chunk_b64")]
        bytes: Vec<u8>,
        total: u64,
    },
    Notes {
        notes: Vec<(AssignmentId, String)>,
    },
    History {
        games: Vec<ArchivedGameSummary>,
        next_revision: Option<u64>,
    },
    Game {
        view: Box<RoomView>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fault {
    pub code: String,
    pub message: String,
}

/// A 256-bit capability, generated from OS randomness by native adapters.
pub fn validate_secret(secret: &str) -> Result<()> {
    AssetHash::new(secret).map(|_| ())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyUploadRequest {
    protocol_version: u16,
    request_id: RequestId,
    operation: LegacyUploadOperation,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum LegacyUploadOperation {
    Upload { room: RoomId, hash: AssetHash, total: u64, offset: u64, bytes: Vec<u8>, finish: bool },
}

mod serde_chunk_b64 {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        serializer.serialize_str(&encoded)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(deserializer)?;
        let max_b64_len = super::CHUNK_BYTES.div_ceil(3).saturating_mul(4);
        if s.len() > max_b64_len {
            return Err(serde::de::Error::custom("asset chunk exceeds maximum size"));
        }
        let decoded = base64::engine::general_purpose::STANDARD.decode(&s).map_err(serde::de::Error::custom)?;
        if decoded.len() > super::CHUNK_BYTES {
            return Err(serde::de::Error::custom("asset chunk exceeds maximum size"));
        }
        Ok(decoded)
    }
}
