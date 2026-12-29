//! Nonblocking native room connection and durable outbox. The portable surface contains
//! presentation data only; sockets, credential storage and SQLite stay native-gated.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use photocraft_party::room::RoomView;
use photocraft_party::{AssignmentId, Participant, ProjectId, RequestId, RoomId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientStatus {
    pub endpoint: Option<String>,
    pub profile: Option<Participant>,
    pub room: Option<RoomView>,
    pub connected: bool,
    pub pending: usize,
    pub blocked: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_notice: Option<String>,
    pub invitation_id: Option<RequestId>,
    pub paired: bool,
    pub polling: bool,
    pub submission_project: Option<ProjectId>,
    pub freeze_pin: Option<FreezePin>,
    pub note_draft: Option<NoteDraft>,
    pub reveal_position: Option<RevealPosition>,
    pub game_drafts: Option<GameDrafts>,
    /// Hosted authentication state contains no credentials or provider tokens.
    pub hosted: bool,
    pub signing_in: bool,
    pub signed_in: bool,
    pub accounts: Vec<AccountSlot>,
    pub account_slot: Option<String>,
    pub relocation: Option<AccountRelocation>,
}

/// Locally remembered account labels only; private room/canvas views are excluded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountSlot {
    pub id: String,
    pub profile: Option<Participant>,
    pub endpoint: Option<String>,
}

/// A paused, explicit move to the same service authority at a new address.
/// No token or provider identity is serialized in this recovery journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountRelocation {
    pub id: RequestId,
    pub from_endpoint: String,
    pub to_endpoint: String,
    pub profile: photocraft_party::ParticipantId,
    pub device: photocraft_party::DeviceId,
}

/// Only this participant's authorized projects in the current game, never opponents' drafts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameDrafts {
    pub room: RoomId,
    pub game: photocraft_party::GameId,
    pub projects: Vec<ProjectId>,
}
impl ClientStatus {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn remember_game_draft(&mut self) -> Result<()> {
        let max_drawings = usize::from(photocraft_party::MAX_ANIMATION_ROUNDS);
        if self.game_drafts.as_ref().is_some_and(|drafts| {
            drafts.projects.len() > max_drawings || drafts.projects.iter().collect::<std::collections::BTreeSet<_>>().len() != drafts.projects.len()
        }) {
            return Err(Error::Invalid("Invalid saved assignment scope; preserve the client database".into()));
        }
        let Some(room) = &self.room else { return Ok(()) };
        if room.phase == photocraft_party::room::Phase::Lobby {
            self.game_drafts = None;
            return Ok(());
        }
        let Some(assignment) = &room.assignment else { return Ok(()) };
        if Some(assignment.assignment.player) != self.profile.as_ref().map(|profile| profile.id)
            || !room.members.iter().any(|member| member.participant.id == assignment.assignment.player)
        {
            return Err(Error::Invalid("The service assignment belongs to a different participant".into()));
        }
        let game = assignment.assignment.id.game;
        if self.game_drafts.as_ref().is_none_or(|drafts| drafts.game != game || drafts.room != room.id) {
            self.game_drafts = Some(GameDrafts { room: room.id, game, projects: Vec::new() });
        }
        if let Some(drafts) = &mut self.game_drafts
            && !drafts.projects.contains(&assignment.assignment.project)
        {
            if drafts.projects.len() >= max_drawings {
                return Err(Error::Invalid(format!("A game cannot assign more than {max_drawings} drawings per player")));
            }
            drafts.projects.push(assignment.assignment.project);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteDraft {
    pub assignment: AssignmentId,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevealPosition {
    pub game: photocraft_party::GameId,
    pub chain: u8,
    pub frame: u8,
    pub fps: u8,
    pub looping: bool,
    pub visible_parts: u8,
}

pub mod local_auth;
#[cfg(not(target_arch = "wasm32"))]
pub mod local_world;
pub mod media;
pub mod world_replica;
#[cfg(not(target_arch = "wasm32"))]
pub mod world_worker;

/// The first observed deadline pins an acknowledged local revision before heavy packing.
/// This is local durability, not a submission or service acceptance acknowledgment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreezePin {
    pub room: RoomId,
    pub epoch: u64,
    pub assignment: AssignmentId,
    pub project: ProjectId,
    pub revision: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("Room storage failed; pending work is retained: {0}")]
    Storage(String),
    #[error("Windows credentials are unavailable; reconnect after repairing Credential Manager: {0}")]
    Credentials(String),
    #[error("Service unavailable; local drawing remains saved and pending work will retry")]
    Unavailable,
    #[error("{code}: {message}")]
    Rejected { code: String, message: String },
    #[error("Room queue is full; wait for pending work or resolve its error")]
    Busy,
}
pub type Result<T> = std::result::Result<T, Error>;

/// Secrets are intentionally absent from ClientStatus and its serialized control view.
pub struct Invitation {
    pub room: RoomId,
    pub id: RequestId,
    pub secret: String,
    pub expires_at_ms: u64,
}

#[cfg(not(target_arch = "wasm32"))]
mod credentials;
#[cfg(not(target_arch = "wasm32"))]
mod download;
#[cfg(not(target_arch = "wasm32"))]
pub mod env;
#[cfg(not(target_arch = "wasm32"))]
mod gallery_download;
#[cfg(not(target_arch = "wasm32"))]
pub mod hosted_auth;
#[cfg(not(target_arch = "wasm32"))]
mod store;
#[cfg(not(target_arch = "wasm32"))]
mod transport;
#[cfg(not(target_arch = "wasm32"))]
mod worker;
#[cfg(not(target_arch = "wasm32"))]
pub mod world_queue;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod world_ws;
#[cfg(not(target_arch = "wasm32"))]
pub use credentials::{CredentialStore, WindowsCredentials};
#[cfg(not(target_arch = "wasm32"))]
pub use store::Outbox;
#[cfg(not(target_arch = "wasm32"))]
pub use transport::{Transport, normalize_endpoint};
#[cfg(not(target_arch = "wasm32"))]
pub use worker::{ClientCommand, ClientEvent, ClientOptions, Worker};

/// Lightweight, zero-dependency callback used by background workers to wake the UI event loop.
pub type WakeupCallback = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Thread-safe, deadlock-free slot holding an optional UI wakeup callback.
///
/// The internal mutex is only held briefly to clone or replace the callback `Arc`; the
/// callback itself is always invoked after releasing the lock.
#[derive(Clone, Default)]
pub struct WakeupNotifier {
    slot: std::sync::Arc<std::sync::Mutex<Option<WakeupCallback>>>,
}

impl WakeupNotifier {
    pub fn new(callback: WakeupCallback) -> Self {
        Self { slot: std::sync::Arc::new(std::sync::Mutex::new(Some(callback))) }
    }

    pub fn set(&self, callback: Option<WakeupCallback>) {
        *self.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = callback;
    }

    pub fn get(&self) -> Option<WakeupCallback> {
        self.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub fn is_set(&self) -> bool {
        self.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
    }

    pub fn wake(&self) {
        let cb = self.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(cb) = cb {
            cb();
        }
    }
}
