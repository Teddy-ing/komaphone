//! Persistent local `(OwnerId, DeviceId)` identity stored atomically in `<local_root>/identity.json`.
use super::fs_util::{identity_path, read_file_bounded, write_file_atomic};
use crate::{Error, Result};
use photocraft_scene::{OwnerId, shared::DeviceId};
use serde::{Deserialize, Serialize};
use std::path::Path;

const IDENTITY_SCHEMA: u32 = 1;
const MAX_IDENTITY_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedIdentity {
    schema: u32,
    profile: OwnerId,
    device: DeviceId,
}

pub(super) fn load_or_create_identity(root: &Path) -> Result<(OwnerId, DeviceId)> {
    let path = identity_path(root);
    if let Some(bytes) = read_file_bounded(&path, MAX_IDENTITY_BYTES)? {
        let saved: SavedIdentity = serde_json::from_slice(&bytes)
            .map_err(|_| Error::Storage("Local canvas identity.json is invalid; preserve local-canvases data for recovery".into()))?;
        if saved.schema != IDENTITY_SCHEMA {
            return Err(Error::Storage("Unsupported local canvas identity schema; preserve local-canvases data and upgrade".into()));
        }
        return Ok((saved.profile, saved.device));
    }

    let profile = OwnerId::new(&crate::store::random_hex(16)?).map_err(|e| Error::Invalid(e.to_string()))?;
    let device = DeviceId::new(&crate::store::random_hex(16)?).map_err(|e| Error::Invalid(e.to_string()))?;
    let saved = SavedIdentity { schema: IDENTITY_SCHEMA, profile, device };
    let json = serde_json::to_vec_pretty(&saved).map_err(|_| Error::Invalid("Cannot encode local identity".into()))?;
    write_file_atomic(&path, &json)?;
    Ok((profile, device))
}
