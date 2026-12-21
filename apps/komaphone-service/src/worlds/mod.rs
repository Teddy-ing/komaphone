//! Per-canvas membership and durable event authority. Uses the room service's single SQLite writer.
use photocraft_party::Error as Domain;
use photocraft_scene::shared::{AcceptedOp, DeviceId, WorldState};
use photocraft_scene::world_protocol::{self as wire, Action, CanvasSummary, Request, Response};
use photocraft_scene::{CanvasId, OwnerId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::store::{digest, read_u64};
use crate::{Error, Result, SaveStage, Store};

mod archive_import;
mod media;
mod patch;
mod prefs;
mod presence;
pub(crate) use presence::Presence;
mod restore;
mod storage;
pub(crate) use storage::{MAX_CHECKPOINT_BACKLOG, build_prepared_checkpoint_from_path, publish_prepared_checkpoint};
pub use storage::{PendingCheckpointJob, PreparedCheckpoint};
mod stroke_copy;
mod trash;

const MAX_INVITE_FAILURES_PER_MINUTE: u32 = 10;
const MAX_INVITE_FAILURE_TRACKED: usize = 4096;

pub(crate) fn scan_pending_checkpoints(db: &Connection) -> Result<Vec<PendingCheckpointJob>> {
    storage::scan_pending_checkpoints(db, MAX_CHECKPOINT_BACKLOG)
}

const MAX_STATE_BYTES: usize = 32 * 1024 * 1024;
pub(super) const MAX_EVENT_BYTES: usize = wire::MAX_REQUEST_BYTES + 1024;
pub(super) const MAX_INVITE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Deployment bounds, distinct from party rosters and invited-versus-online capacity.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub canvases: u32,
    pub members_per_canvas: u32,
    pub invitations_per_canvas: u32,
    pub presence_connections: u32,
}
impl Default for Limits {
    fn default() -> Self {
        Self { canvases: 1024, members_per_canvas: 4096, invitations_per_canvas: 4096, presence_connections: 256 }
    }
}
impl Limits {
    pub(crate) fn validate(self) -> Result<()> {
        if !(1..=16384).contains(&self.canvases)
            || !(1..=65536).contains(&self.members_per_canvas)
            || !(1..=65536).contains(&self.invitations_per_canvas)
            || !(1..=4096).contains(&self.presence_connections)
        {
            return Err(Error::Invalid("canvas service limits"));
        }
        Ok(())
    }
}

mod dispatch;
mod invites;
mod migrations;
pub(in crate::worlds) use dispatch::{append_authorized, prior_receipt};
pub(crate) use migrations::{initialize, verify};

pub(super) fn denied<T>() -> Result<T> {
    Err(Domain::Unauthorized.into())
}
pub(super) fn scene_error(error: impl std::fmt::Display) -> Error {
    // Remote data never supplies error strings containing bearer material.
    let _ = error;
    Domain::Conflict.into()
}
pub(super) fn grant(db: &Connection, canvas: CanvasId, profile: OwnerId) -> Result<u64> {
    trash::require_live(db, canvas)?;
    member_epoch(db, canvas, profile)
}
pub(super) fn member_epoch(db: &Connection, canvas: CanvasId, profile: OwnerId) -> Result<u64> {
    db.query_row("SELECT epoch FROM world_members WHERE canvas=?1 AND profile=?2 AND active=1", params![canvas.as_str(), profile.as_str()], |r| read_u64(r, 0))
        .optional()?
        .ok_or_else(|| Domain::Unauthorized.into())
}

pub(super) fn summary(db: &Connection, canvas: CanvasId, profile: OwnerId) -> Result<CanvasSummary> {
    let epoch = grant(db, canvas, profile)?;
    let (owner, name, initial_name, revision, updated_ms): (String, String, String, u64, u64) = db.query_row(
        "SELECT CAST(substr(CAST(w.owner AS BLOB),1,33) AS TEXT),\
                CAST(substr(CAST(w.name AS BLOB),1,97) AS TEXT),\
                CAST(substr(CAST(w.initial_name AS BLOB),1,97) AS TEXT),\
                w.revision,\
                m.updated_ms \
         FROM worlds w JOIN world_meta m ON m.canvas=w.id WHERE w.id=?1",
        [canvas.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, read_u64(r, 3)?, read_u64(r, 4)?)),
    )?;
    photocraft_scene::validate_name(&name).map_err(|_| Error::Storage)?;
    photocraft_scene::validate_name(&initial_name).map_err(|_| Error::Storage)?;
    let import_origin = archive_import::origin(db, canvas)?;
    if import_origin.as_ref().is_some_and(|origin| revision < origin.source_revision) {
        return Err(Error::Storage);
    }
    Ok(CanvasSummary { canvas, owner: OwnerId::new(&owner).map_err(scene_error)?, name, initial_name, revision, epoch, import_origin, updated_ms })
}
pub(super) fn require_owner(db: &Connection, canvas: CanvasId, profile: OwnerId) -> Result<CanvasSummary> {
    let info = summary(db, canvas, profile)?;
    if info.owner != profile {
        return denied();
    }
    Ok(info)
}
pub(super) fn page(limit: u32) -> Result<u32> {
    if !(1..=wire::MAX_PAGE).contains(&limit) {
        return Err(Error::Invalid("canvas page size"));
    }
    Ok(limit)
}
pub(super) fn legacy_state(db: &Connection, canvas: CanvasId) -> Result<WorldState> {
    let (body, hash): (Vec<u8>, String) = db.query_row(
        "SELECT substr(CAST(state AS BLOB),1,?2),CAST(substr(CAST(hash AS BLOB),1,65) AS TEXT) FROM worlds WHERE id=?1",
        params![canvas.as_str(), (MAX_STATE_BYTES + 1) as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if body.len() > MAX_STATE_BYTES || digest(&body) != hash {
        return Err(Error::Storage);
    }
    Ok(serde_json::from_slice(&body)?)
}

/// Callers cap both BLOB and text projections in SQL before reading this row.
pub(super) fn read_event(row: &rusqlite::Row<'_>, canvas: CanvasId) -> Result<(AcceptedOp, usize)> {
    let raw: Vec<u8> = row.get(0)?;
    let hash: String = row.get(1)?;
    let revision = read_u64(row, 2)?;
    let id: String = row.get(3)?;
    let bytes = storage::decode_event_body(&raw)?;
    if hash.len() != 64 || digest(&bytes) != hash {
        return Err(Error::Storage);
    }
    let event: AcceptedOp = serde_json::from_slice(&bytes)?;
    if event.revision != revision || event.op.id.as_str() != id || event.op.canvas != canvas {
        return Err(Error::Storage);
    }
    event.op.validate().map_err(|_| Error::Storage)?;
    Ok((event, bytes.len()))
}

impl Store {
    pub fn world_execute(&mut self, credential: &str, request: &Request, now: u64) -> Result<Response> {
        self.world_execute_observed(credential, request, now, self.options.world_limits, |_| {})
    }
    pub fn world_execute_observed(
        &mut self,
        credential: &str,
        request: &Request,
        now: u64,
        limits: Limits,
        mut observe: impl FnMut(SaveStage),
    ) -> Result<Response> {
        limits.validate()?;
        if request.version != wire::VERSION {
            return Err(Domain::Version(request.version).into());
        }
        if serde_json::to_vec(request)?.len() > wire::MAX_REQUEST_BYTES {
            return Err(Domain::Limit("canvas request").into());
        }
        let auth = self.identity_authenticate(credential, now).map_err(|error| match error {
            Error::Domain(Domain::Unauthorized) => Error::Session,
            other => other,
        })?;
        let profile = OwnerId::new(auth.profile.as_str()).map_err(scene_error)?;
        let device = DeviceId::new(auth.device.as_str()).map_err(scene_error)?;
        self.ws_hub.cache_authenticated_device(device, profile);
        if matches!(
            request.action,
            Action::Presence { .. } | Action::Peers { .. } | Action::PresenceOpen { .. } | Action::PresenceUpdate { .. } | Action::PresenceRead { .. }
        ) {
            let response = self.world_presence_request(profile, device, &request.action, now, limits)?;
            if serde_json::to_vec(&response)?.len() > wire::MAX_RESPONSE_BYTES {
                return Err(Domain::Limit("canvas presence response; reduce concurrent presence").into());
            }
            return Ok(response);
        }
        let is_invite_lookup = matches!(request.action, Action::PreviewInvite { .. } | Action::Accept { .. } | Action::AcceptCode { .. });
        let minute = now / 60_000;
        if is_invite_lookup {
            self.invite_failures.retain(|_, (old_min, _)| *old_min == minute);
            if self.invite_failures.get(&profile).is_some_and(|(m, count)| *m == minute && *count >= MAX_INVITE_FAILURES_PER_MINUTE) {
                return Err(Error::Busy);
            }
        }
        let pre_active = match &request.action {
            Action::Accept { canvas, .. } => {
                self.db
                    .query_row("SELECT active FROM world_members WHERE canvas=?1 AND profile=?2", params![canvas.as_str(), profile.as_str()], |r| {
                        r.get::<_, i64>(0)
                    })
                    .optional()?
                    .unwrap_or(0)
                    == 1
            }
            Action::AcceptCode { code_or_token } => {
                invites::resolve_invite_row(&self.db, code_or_token)
                    .ok()
                    .flatten()
                    .and_then(|row| {
                        self.db
                            .query_row("SELECT active FROM world_members WHERE canvas=?1 AND profile=?2", params![row.canvas, profile.as_str()], |r| {
                                r.get::<_, i64>(0)
                            })
                            .optional()
                            .ok()
                            .flatten()
                    })
                    .unwrap_or(0)
                    == 1
            }
            _ => false,
        };
        let tx = self.db.transaction()?;
        let response = match dispatch::dispatch(&tx, profile, device, &request.action, now, limits) {
            Ok(response) => response,
            Err(error) => {
                if is_invite_lookup && matches!(error, Error::Domain(Domain::Unauthorized) | Error::Invalid(_)) {
                    if !self.invite_failures.contains_key(&profile)
                        && self.invite_failures.len() >= MAX_INVITE_FAILURE_TRACKED
                        && let Some(evict) = self.invite_failures.keys().next().copied()
                    {
                        self.invite_failures.remove(&evict);
                    }
                    let entry = self.invite_failures.entry(profile).or_insert((minute, 0));
                    entry.1 = entry.1.saturating_add(1);
                }
                return Err(error);
            }
        };
        if serde_json::to_vec(&response)?.len() > wire::MAX_RESPONSE_BYTES {
            return Err(Domain::Limit("canvas response; use a smaller page").into());
        }
        let queued_ckpt = match &response {
            Response::Accepted { event } if event.revision > 0 && event.revision.is_multiple_of(storage::CHECKPOINT_STRIDE) => {
                storage::pending_job_at_head(&tx, event.op.canvas, event.revision)?
            }
            Response::AcceptedBatch { events } if events.iter().any(|e| e.revision > 0 && e.revision.is_multiple_of(storage::CHECKPOINT_STRIDE)) => {
                if let Some(last) = events.last() {
                    storage::pending_job_at_head(&tx, last.op.canvas, last.revision)?
                } else {
                    None
                }
            }
            _ => None,
        };
        let post_epoch = match &request.action {
            Action::Delete { canvas, .. } => {
                tx.query_row("SELECT owner_epoch FROM world_trash WHERE canvas=?1", [canvas.as_str()], |r| read_u64(r, 0)).optional()?
            }
            Action::Remove { canvas, member } => tx
                .query_row("SELECT epoch FROM world_members WHERE canvas=?1 AND profile=?2", params![canvas.as_str(), member.as_str()], |r| read_u64(r, 0))
                .optional()?,
            Action::Leave { canvas } => tx
                .query_row("SELECT epoch FROM world_members WHERE canvas=?1 AND profile=?2", params![canvas.as_str(), profile.as_str()], |r| read_u64(r, 0))
                .optional()?,
            _ => None,
        };
        tx.cache_flush()?;
        observe(SaveStage::BeforeCommit);
        tx.commit()?;
        observe(SaveStage::AfterCommit);
        if let Some(job) = queued_ckpt {
            self.queue_pending_checkpoint(job);
        }
        match &request.action {
            Action::Delete { canvas, .. } => {
                self.world_presence.remove_canvas(*canvas);
                self.pending_checkpoints.remove(canvas);
                self.ws_hub.invalidate_canvas(*canvas);
                self.ws_hub.kick_canvas_all(*canvas, post_epoch.unwrap_or(2));
            }
            Action::Remove { canvas, member } => {
                self.world_presence.remove_member(*canvas, *member);
                self.ws_hub.invalidate_canvas_member(*canvas, *member);
                self.ws_hub.kick_canvas_member(*canvas, *member, post_epoch.unwrap_or(1));
                self.ws_hub.notify_canvas_members_changed(*canvas);
            }
            Action::Leave { canvas } => {
                self.world_presence.remove_member(*canvas, profile);
                self.ws_hub.invalidate_canvas_member(*canvas, profile);
                self.ws_hub.kick_canvas_member(*canvas, profile, post_epoch.unwrap_or(1));
                self.ws_hub.notify_canvas_members_changed(*canvas);
            }
            Action::RestoreOriginal { .. } => {
                if let Response::Canvas { info } = &response {
                    self.ws_hub.invalidate_canvas(info.canvas);
                }
            }
            Action::Accept { .. } | Action::AcceptCode { .. } => {
                if let Response::Canvas { info } = &response {
                    self.ws_hub.cache_canvas_member_if_present(info.canvas, profile, info.epoch, info.revision);
                    if !pre_active {
                        self.ws_hub.notify_canvas_members_changed(info.canvas);
                    }
                }
            }
            Action::Create { .. } | Action::ImportCommit { .. } | Action::RestoreCopy { .. } => {
                if let Response::Canvas { info } = &response {
                    self.ws_hub.cache_canvas_new(info.canvas, profile, info.epoch, info.revision);
                }
            }
            _ => {}
        }
        match &response {
            Response::Accepted { event } => {
                self.world_presence.committed(&event.op);
                self.ws_hub.update_canvas_revision(event.op.canvas, event.revision);
                self.ws_hub.notify_canvas_revision(event.op.canvas, event.revision);
            }
            Response::AcceptedBatch { events } => {
                for event in events {
                    self.world_presence.committed(&event.op);
                }
                if let Some(last) = events.last() {
                    self.ws_hub.update_canvas_revision(last.op.canvas, last.revision);
                    self.ws_hub.notify_canvas_revision(last.op.canvas, last.revision);
                }
            }
            _ => {}
        }
        Ok(response)
    }
}
