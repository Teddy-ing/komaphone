//! Bounded hosted-login messages. Secret-bearing values redact secrets in `Debug`.
use super::local::{HashedPassword, LoginLookup, NormalizedUsername};
use super::{IssuedSession, VerifiedLogin};
use photocraft_party::{DeviceId, ParticipantId, RequestId};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const MAX_REQUEST_BYTES: usize = 20 * 1024;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Begin {
        device: DeviceId,
    },
    Finish {
        transaction: RequestId,
        id_token: String,
        device_proof: String,
        #[serde(default)]
        admission: Option<String>,
        label: String,
    },
    Cancel {
        transaction: RequestId,
        nonce: String,
    },
    Revoke,
    LocalRegister {
        username: String,
        password: String,
        device: DeviceId,
        device_proof: String,
        admission: String,
        label: String,
    },
    LocalLogin {
        username: String,
        password: String,
        device: DeviceId,
        device_proof: String,
    },
    LocalResetPassword {
        username: String,
        reset_token: String,
        new_password: String,
    },
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Begin { device } => f.debug_struct("Begin").field("device", device).finish(),
            Self::Finish { transaction, admission, label, .. } => f
                .debug_struct("Finish")
                .field("transaction", transaction)
                .field("id_token", &"<redacted>")
                .field("device_proof", &"<redacted>")
                .field("admission", &admission.as_ref().map(|_| "<redacted>"))
                .field("label", label)
                .finish(),
            Self::Cancel { transaction, .. } => f.debug_struct("Cancel").field("transaction", transaction).field("nonce", &"<redacted>").finish(),
            Self::Revoke => f.write_str("Revoke"),
            Self::LocalRegister { device, label, .. } => f
                .debug_struct("LocalRegister")
                .field("username", &"<redacted>")
                .field("password", &"<redacted>")
                .field("device", device)
                .field("device_proof", &"<redacted>")
                .field("admission", &"<redacted>")
                .field("label", label)
                .finish(),
            Self::LocalLogin { device, .. } => f
                .debug_struct("LocalLogin")
                .field("username", &"<redacted>")
                .field("password", &"<redacted>")
                .field("device", device)
                .field("device_proof", &"<redacted>")
                .finish(),
            Self::LocalResetPassword { .. } => f
                .debug_struct("LocalResetPassword")
                .field("username", &"<redacted>")
                .field("reset_token", &"<redacted>")
                .field("new_password", &"<redacted>")
                .finish(),
        }
    }
}

pub(crate) enum VerifiedRequest {
    Begin {
        device: DeviceId,
    },
    Finish {
        verified: VerifiedLogin,
        device_proof: String,
        admission: Option<String>,
        label: String,
    },
    Cancel {
        transaction: RequestId,
        nonce: String,
    },
    Revoke,
    LocalRegisterPreflight {
        username: String,
        device: DeviceId,
        device_proof: String,
        admission: String,
        label: String,
    },
    LocalRegisterCommit {
        username: NormalizedUsername,
        password_hash: HashedPassword,
        device: DeviceId,
        device_proof: String,
        admission: String,
        label: String,
    },
    LocalLoginLookup {
        canonical_username: String,
    },
    LocalLoginCommit {
        profile: ParticipantId,
        device: DeviceId,
        device_proof: String,
    },
    LocalResetPreflight {
        canonical_username: String,
        reset_token: String,
    },
    LocalResetCommit {
        canonical_username: String,
        reset_token: String,
        new_hash: HashedPassword,
    },
}

pub(crate) enum IdentityOutcome {
    Public(Response),
    RegisterPreflight(NormalizedUsername),
    LoginLookup(Option<LoginLookup>),
    ResetPreflight,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Challenge { transaction: RequestId, nonce: String, expires_at_ms: u64, client_id: String },
    Session { profile: ParticipantId, device: DeviceId, label: String, token: String, device_credential: String, expires_at_ms: u64 },
    Done,
}
impl Response {
    pub(crate) fn session(value: IssuedSession, label: String) -> Self {
        Self::Session {
            profile: value.context.profile,
            device: value.context.device,
            label,
            token: value.token,
            device_credential: value.device_credential,
            expires_at_ms: value.expires_at_ms,
        }
    }
}
impl crate::Store {
    pub(crate) fn identity_execute(&mut self, request: VerifiedRequest, credential: Option<&str>, client_id: &str, now: u64) -> crate::Result<IdentityOutcome> {
        match request {
            VerifiedRequest::Begin { device } => {
                let login = self.identity_begin_login(device, now)?;
                Ok(IdentityOutcome::Public(Response::Challenge {
                    transaction: login.id,
                    nonce: login.nonce,
                    expires_at_ms: login.expires_at_ms,
                    client_id: client_id.into(),
                }))
            }
            VerifiedRequest::Finish { verified, device_proof, admission, label } => {
                let session = self.identity_finish_admitted_login(verified, Some(&device_proof), admission.as_deref(), &label, now)?;
                let label = self.identity_participant(session.context)?.display_name;
                Ok(IdentityOutcome::Public(Response::session(session, label)))
            }
            VerifiedRequest::Cancel { transaction, nonce } => {
                self.identity_cancel_login(transaction, &nonce)?;
                Ok(IdentityOutcome::Public(Response::Done))
            }
            VerifiedRequest::Revoke => {
                self.identity_revoke_session(credential.ok_or_else(super::denied)?, now)?;
                Ok(IdentityOutcome::Public(Response::Done))
            }
            VerifiedRequest::LocalRegisterPreflight { username, device, device_proof, admission, label } => {
                let normalized = self.identity_local_register_preflight(&username, device, &device_proof, &admission, &label, now)?;
                Ok(IdentityOutcome::RegisterPreflight(normalized))
            }
            VerifiedRequest::LocalRegisterCommit { username, password_hash, device, device_proof, admission, label } => {
                let session = self.identity_local_register_commit(&username, &password_hash, device, &device_proof, &admission, &label, now)?;
                let label = self.identity_participant(session.context)?.display_name;
                Ok(IdentityOutcome::Public(Response::session(session, label)))
            }
            VerifiedRequest::LocalLoginLookup { canonical_username } => {
                let found = self.identity_local_login_lookup(&canonical_username)?;
                Ok(IdentityOutcome::LoginLookup(found))
            }
            VerifiedRequest::LocalLoginCommit { profile, device, device_proof } => {
                let session = self.identity_local_login_commit(profile, device, &device_proof, now)?;
                let label = self.identity_participant(session.context)?.display_name;
                Ok(IdentityOutcome::Public(Response::session(session, label)))
            }
            VerifiedRequest::LocalResetPreflight { canonical_username, reset_token } => {
                let _ = self.identity_local_reset_preflight(&canonical_username, &reset_token, now)?;
                Ok(IdentityOutcome::ResetPreflight)
            }
            VerifiedRequest::LocalResetCommit { canonical_username, reset_token, new_hash } => {
                let _ = self.identity_local_reset_commit(&canonical_username, &reset_token, &new_hash, now)?;
                Ok(IdentityOutcome::Public(Response::Done))
            }
        }
    }
}
