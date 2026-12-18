//! SQLite authority. All candidate state and receipts commit together.
use crate::{Error, Result, assets};
use photocraft_party::protocol::{Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse, validate_secret};
use photocraft_party::room::{Action, Room};
use photocraft_party::{Error as DomainError, Participant, ParticipantId, RequestId, RoomId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

const APPLICATION_ID: u32 = 0x4b504852;
const SCHEMA: u32 = 9;
const MAX_IDENTITIES: u64 = 256;
const MAX_ROOMS: u64 = 128;
const MAX_RECEIPTS: u64 = 65536;

#[derive(Clone, Copy, Debug)]
pub struct StoreOptions {
    /// Public hosted mode accepts verified, expiring sessions only.
    pub hosted: bool,
    pub quota_bytes: u64,
    pub heartbeat_timeout_ms: u64,
    pub world_limits: crate::worlds::Limits,
}
impl Default for StoreOptions {
    fn default() -> Self {
        Self { hosted: false, quota_bytes: 2 * 1024 * 1024 * 1024, heartbeat_timeout_ms: 5000, world_limits: Default::default() }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveStage {
    BeforeCommit,
    AfterCommit,
}

pub struct Store {
    pub(crate) db: Connection,
    pub(crate) db_path: PathBuf,
    pub(crate) options: StoreOptions,
    heartbeats: BTreeMap<(RoomId, ParticipantId), u64>,
    pub(crate) world_presence: crate::worlds::Presence,
    pub(crate) ws_hub: Arc<crate::ws::WsHub>,
    pub(crate) pending_checkpoints: BTreeMap<photocraft_scene::CanvasId, crate::worlds::PendingCheckpointJob>,
    pub(crate) invite_failures: BTreeMap<photocraft_scene::OwnerId, (u64, u32)>,
}

impl Store {
    /// Open an existing local data file without replacing unknown schemas or corrupt data.
    /// The caller supplies a deterministic clock; the production service uses UTC origin + Instant.
    pub fn open(path: impl AsRef<Path>, options: StoreOptions, now_ms: u64) -> Result<Self> {
        options.world_limits.validate()?;
        if options.quota_bytes < 64 * 1024 || options.quota_bytes > 16 * 1024 * 1024 * 1024 || !(100..=60000).contains(&options.heartbeat_timeout_ms) {
            return Err(Error::Invalid("store limits"));
        }
        let path = path.as_ref();
        let (mut db, header) = photocraft_sqlite::open_and_harden_checked(path, true, None, Error::from, |header| {
            if header.user_version > SCHEMA || (header.user_version != 0 && header.application_id != APPLICATION_ID) {
                return Err(Error::Schema);
            }
            if header.user_version == 0 && (header.all_table_count != 0 || header.application_id != 0) {
                return Err(Error::Schema);
            }
            Ok(())
        })?;
        photocraft_sqlite::apply_quota(&db, header.page_size, options.quota_bytes, true)?;
        let version = header.user_version;
        if version == 0 {
            initialize(&mut db)?;
        } else if version == 1 {
            crate::identity::migrate(&mut db, path)?;
        }
        photocraft_sqlite::quick_check(&db)?;
        let tx = db.transaction()?;
        crate::identity::verify(&tx)?;
        assets::verify_store(&tx)?;
        crate::archive::verify(&tx)?;
        for mut room in all_rooms(&tx)? {
            assets::verify_room_dependencies(&tx, &room)?;
            room.restart(now_ms)?;
            save_room(&tx, &room)?;
        }
        tx.commit()?;
        crate::identity::hosted::initialize(&mut db, path)?;
        // Hosted tables precede world-v4 so the global version barrier and the
        // import tables can commit together, including upgrades from v1/v2.
        crate::worlds::initialize(&db, path, now_ms)?;
        crate::identity::local::initialize(&mut db, path, version == 0)?;
        let startup_jobs = crate::worlds::scan_pending_checkpoints(&db)?;
        let mut pending_checkpoints = BTreeMap::new();
        for job in startup_jobs {
            pending_checkpoints.insert(job.canvas, job);
        }
        let ws_hub = Arc::new(crate::ws::WsHub::new());
        Ok(Self {
            db,
            db_path: path.to_path_buf(),
            options,
            heartbeats: BTreeMap::new(),
            world_presence: crate::worlds::Presence::with_hub(Arc::clone(&ws_hub)),
            ws_hub,
            pending_checkpoints,
            invite_failures: BTreeMap::new(),
        })
    }

    pub fn execute(&mut self, credential: Option<&str>, request: &RpcRequest, now_ms: u64) -> Result<RpcResponse> {
        self.execute_observed(credential, request, now_ms, |_| {})
    }
    pub fn execute_observed(&mut self, credential: Option<&str>, request: &RpcRequest, now_ms: u64, mut observe: impl FnMut(SaveStage)) -> Result<RpcResponse> {
        if request.protocol_version != PROTOCOL_VERSION {
            return Err(DomainError::Version(request.protocol_version).into());
        }
        let request_bytes = serde_json::to_vec(request)?;
        if request_bytes.len() > photocraft_party::MAX_MESSAGE_BYTES {
            return Err(DomainError::Limit("request bytes").into());
        }
        let authenticated = if matches!(request.operation, Operation::Pair { .. }) {
            if self.options.hosted {
                return Err(DomainError::Unauthorized.into());
            }
            None
        } else {
            let context = self.identity_authenticate(credential.ok_or(DomainError::Unauthorized)?, now_ms)?;
            Some(self.identity_participant(context)?)
        };
        let tx = self.db.transaction()?;
        let actor = match &request.operation {
            Operation::Pair { participant, credential } => {
                pair(&tx, participant, credential)?;
                participant.clone()
            }
            _ => authenticated.ok_or(DomainError::Unauthorized)?,
        };
        let digest = digest(&request_bytes);
        // `Operation::Upload` is excluded from `receipts` because `assets::upload` enforces
        // strict byte-for-byte idempotency on `UNIQUE(room, actor, hash)`; storing one receipt
        // per 32 KiB chunk would exhaust `MAX_RECEIPTS` during large 8-player games.
        let durable = !matches!(
            request.operation,
            Operation::Poll { .. }
                | Operation::Upload { .. }
                | Operation::Fetch { .. }
                | Operation::Notes { .. }
                | Operation::History { .. }
                | Operation::Game { .. }
                | Operation::GameFetch { .. }
                | Operation::GameNotes { .. }
        );
        if durable && let Some((prior_hash, response)) = receipt(&tx, actor.id, request.request_id)? {
            if prior_hash != digest {
                return Err(DomainError::Conflict.into());
            }
            let response: RpcResponse = serde_json::from_slice(&response)?;
            // Receipts preserve acceptance, never an obsolete reference grant or hidden projection.
            return if let RpcResponse::Room { view, outcome } = response { room_response(&load_room(&tx, view.id)?, actor.id, outcome) } else { Ok(response) };
        }
        let response = dispatch(&tx, &actor, request, now_ms)?;
        if durable {
            let count: u64 = tx.query_row("SELECT count(*) FROM receipts", [], |r| read_u64(r, 0))?;
            if count >= MAX_RECEIPTS {
                return Err(DomainError::Limit("retained receipts").into());
            }
            let response_bytes = serde_json::to_vec(&response)?;
            if response_bytes.len() > photocraft_party::protocol::MAX_RESPONSE_BYTES {
                return Err(DomainError::Limit("receipt response").into());
            }
            tx.execute(
                "INSERT INTO receipts(actor,id,hash,response) VALUES(?1,?2,?3,?4)",
                params![actor.id.as_str(), request.request_id.as_str(), digest, response_bytes],
            )?;
        }
        let leave_state = if let Operation::Apply { room, action, .. } = &request.operation
            && matches!(action.as_ref(), Action::Leave)
        {
            let updated = load_room(&tx, *room)?;
            Some((*room, updated.revision(), updated.epoch(), updated.view(actor.id).is_ok()))
        } else {
            None
        };
        let kicked_target = if let Operation::Apply { room, action, .. } = &request.operation
            && let Action::Kick { participant } = action.as_ref()
        {
            Some((*room, *participant))
        } else {
            None
        };
        tx.cache_flush()?;
        observe(SaveStage::BeforeCommit);
        tx.commit()?;
        observe(SaveStage::AfterCommit);
        if let Some((room_id, rev, ep, still_member)) = leave_state {
            if !still_member {
                self.ws_hub.invalidate_room_member(room_id, actor.id, rev, ep);
                self.ws_hub.kick_room_member(room_id, actor.id, ep);
            }
            self.ws_hub.notify_room_revision(room_id, rev, ep);
        } else if let RpcResponse::Room { view, outcome } = &response {
            if let Some((room_id, target)) = kicked_target {
                self.ws_hub.invalidate_room_member(room_id, target, view.revision, view.epoch);
                self.ws_hub.kick_room_member_with_reason(room_id, target, view.epoch, "kicked");
                self.heartbeats.remove(&(room_id, target));
            }
            self.ws_hub.cache_room(view);
            if matches!(request.operation, Operation::Join { .. }) || outcome.is_some_and(|o| !o.duplicate) {
                self.ws_hub.notify_room_revision(view.id, view.revision, view.epoch);
            }
        }
        if let Some(room) = room_target(&request.operation, &response) {
            if matches!(request.operation, Operation::Disconnect { .. }) {
                self.heartbeats.remove(&(room, actor.id));
            } else {
                self.heartbeats.insert((room, actor.id), now_ms);
            }
        }
        Ok(response)
    }

    /// Heartbeats are ephemeral. Disconnection/clock consequences are durably committed.
    pub fn tick(&mut self, now_ms: u64) -> Result<()> {
        let tx = self.db.transaction()?;
        let mut changed_rooms = Vec::new();
        for mut room in all_rooms(&tx)? {
            let before_rev = room.revision();
            for member in room.participants() {
                let seen = self.heartbeats.get(&(room.id(), member.id)).copied();
                if seen.is_none_or(|seen| now_ms.saturating_sub(seen) >= self.options.heartbeat_timeout_ms) {
                    room.set_connected(member.id, false, now_ms)?;
                }
            }
            room.tick(now_ms)?;
            save_room(&tx, &room)?;
            if room.revision() > before_rev {
                changed_rooms.push((room.id(), room.revision(), room.epoch()));
            }
        }
        tx.commit()?;
        for (room_id, rev, ep) in changed_rooms {
            self.ws_hub.notify_room_revision(room_id, rev, ep);
        }
        let _ = self.incremental_vacuum(64);
        Ok(())
    }

    pub fn ws_hub(&self) -> Arc<crate::ws::WsHub> {
        Arc::clone(&self.ws_hub)
    }

    pub(crate) fn ws_verify_canvas(
        &self,
        profile: photocraft_scene::OwnerId,
        device: photocraft_scene::shared::DeviceId,
        canvas: photocraft_scene::CanvasId,
        epoch: u64,
    ) -> Result<u64> {
        crate::identity::hosted::check_admission(&self.db, profile.as_str())?;
        let device_active: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM identity_devices WHERE device=?1 AND profile=?2 AND revoked=0)",
            params![device.as_str(), profile.as_str()],
            |r| r.get(0),
        )?;
        if !device_active {
            return Err(DomainError::Unauthorized.into());
        }
        self.ws_hub.cache_authenticated_device(device, profile);
        let revision = self.ws_hub.refresh_canvas_auth(&self.db, canvas)?;
        if self.ws_hub.cached_canvas_member_epoch(canvas, profile) != Some(epoch) {
            return Err(DomainError::Unauthorized.into());
        }
        Ok(revision)
    }

    pub(crate) fn ws_verify_room(
        &self,
        profile: photocraft_scene::OwnerId,
        device: photocraft_scene::shared::DeviceId,
        room: photocraft_scene::world_protocol::RoomId,
        epoch: u64,
    ) -> Result<(u64, u64)> {
        crate::identity::hosted::check_admission(&self.db, profile.as_str())?;
        let device_active: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM identity_devices WHERE device=?1 AND profile=?2 AND revoked=0)",
            params![device.as_str(), profile.as_str()],
            |r| r.get(0),
        )?;
        if !device_active {
            return Err(DomainError::Unauthorized.into());
        }
        self.ws_hub.cache_authenticated_device(device, profile);
        let party_room = RoomId::new(room.as_str())?;
        let party_actor = ParticipantId::new(profile.as_str())?;
        let tx = self.db.unchecked_transaction()?;
        let loaded = load_room(&tx, party_room)?;
        let view = loaded.view(party_actor)?;
        if view.epoch != epoch {
            return Err(DomainError::Unauthorized.into());
        }
        self.ws_hub.cache_room(&view);
        Ok((view.epoch, view.revision))
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn incremental_vacuum(&mut self, pages: u32) -> Result<()> {
        Ok(photocraft_sqlite::incremental_vacuum(&self.db, pages)?)
    }

    pub(crate) fn queue_pending_checkpoint(&mut self, job: crate::worlds::PendingCheckpointJob) {
        if let Some(existing) = self.pending_checkpoints.get_mut(&job.canvas) {
            if job.target_revision >= existing.target_revision {
                *existing = job;
            }
            return;
        }
        if self.pending_checkpoints.len() >= crate::worlds::MAX_CHECKPOINT_BACKLOG
            && let Some(oldest_canvas) = self.pending_checkpoints.iter().min_by_key(|(_, j)| j.target_revision).map(|(c, _)| *c)
        {
            self.pending_checkpoints.remove(&oldest_canvas);
        }
        self.pending_checkpoints.insert(job.canvas, job);
    }

    pub fn take_pending_checkpoints(&mut self) -> Vec<crate::worlds::PendingCheckpointJob> {
        std::mem::take(&mut self.pending_checkpoints).into_values().collect()
    }

    pub fn prepare_checkpoint_from_path(db_path: &Path, job: &crate::worlds::PendingCheckpointJob) -> Result<Option<crate::worlds::PreparedCheckpoint>> {
        crate::worlds::build_prepared_checkpoint_from_path(db_path, job)
    }

    pub fn publish_prepared_checkpoint(&mut self, prepared: &crate::worlds::PreparedCheckpoint) -> Result<bool> {
        let tx = self.db.transaction()?;
        let published = crate::worlds::publish_prepared_checkpoint(&tx, prepared)?;
        tx.commit()?;
        if published {
            let _ = self.incremental_vacuum(64);
        }
        Ok(published)
    }

    /// Synchronous helper for in-process callers/tests that do not run the HTTP `server::serve`
    /// background checkpoint worker. Reconstructs and publishes all queued checkpoints cleanly.
    pub fn flush_pending_checkpoints(&mut self) -> Result<usize> {
        let jobs = self.take_pending_checkpoints();
        let mut count = 0usize;
        for job in jobs {
            if let Some(prepared) = Self::prepare_checkpoint_from_path(&self.db_path, &job)?
                && self.publish_prepared_checkpoint(&prepared)?
            {
                count += 1;
            }
        }
        let _ = self.incremental_vacuum(1024);
        Ok(count)
    }

    /// Consistent SQLite backup, never a copy of an active database file.
    pub fn backup(&self, destination: impl AsRef<Path>) -> Result<()> {
        crate::backup::copy(&self.db, destination.as_ref())
    }

    /// Copy a consistent, verified backup or restore without modifying the source or
    /// replacing a destination. A service restore uses a fresh, stopped data directory.
    pub fn copy_verified(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
        let db = photocraft_sqlite::open_read_only(source, None)?;
        crate::backup::copy(&db, destination.as_ref())
    }
}

pub(crate) fn verify_database(db: &Connection) -> Result<()> {
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let app: u32 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
    if !(1..=SCHEMA).contains(&version) || app != APPLICATION_ID {
        return Err(Error::Schema);
    }
    photocraft_sqlite::quick_check(db)?;
    let tx = db.unchecked_transaction()?;
    if version >= 2 {
        crate::identity::verify(&tx)?;
        crate::identity::hosted::verify(&tx)?;
    }
    crate::identity::local::verify(&tx)?;
    assets::verify_store(&tx)?;
    for room in all_rooms(&tx)? {
        assets::verify_room_dependencies(&tx, &room)?;
    }
    crate::archive::verify(&tx)?;
    crate::worlds::verify(&tx)?;
    Ok(())
}

fn initialize(db: &mut Connection) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch("CREATE TABLE identities(actor TEXT PRIMARY KEY, device TEXT UNIQUE NOT NULL, label TEXT NOT NULL, verifier TEXT UNIQUE NOT NULL);
        CREATE TABLE rooms(id TEXT PRIMARY KEY,snapshot BLOB NOT NULL);
        CREATE TABLE archives(room TEXT NOT NULL,revision INTEGER NOT NULL,snapshot BLOB NOT NULL,PRIMARY KEY(room,revision));
        CREATE TABLE receipts(actor TEXT NOT NULL,id TEXT NOT NULL,hash TEXT NOT NULL,response BLOB NOT NULL,PRIMARY KEY(actor,id));
        CREATE TABLE invitations(id TEXT PRIMARY KEY,room TEXT NOT NULL,verifier TEXT UNIQUE NOT NULL,expires INTEGER NOT NULL,remaining INTEGER NOT NULL,revoked INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE objects(id INTEGER PRIMARY KEY,room TEXT NOT NULL,actor TEXT NOT NULL,hash TEXT NOT NULL,total INTEGER NOT NULL,received INTEGER NOT NULL,complete INTEGER NOT NULL,data BLOB NOT NULL,updated INTEGER NOT NULL,UNIQUE(room,actor,hash));")?;
    crate::identity::initialize(&tx)?;
    // Hosted initialization publishes version 3; world-v4 publishes the final
    // downgrade barrier atomically with its additional import tables.
    tx.pragma_update(None, "user_version", 2)?;
    tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    tx.commit()?;
    Ok(())
}
pub(crate) use photocraft_scene::sha256_hex as digest;
fn pair(tx: &Transaction<'_>, participant: &Participant, credential: &str) -> Result<()> {
    participant.validate()?;
    validate_secret(credential)?;
    let verifier = digest(credential.as_bytes());
    let prior: Option<(String, String, String)> = tx
        .query_row("SELECT device,label,verifier FROM identities WHERE actor=?1", [participant.id.as_str()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    if let Some((device, label, secret)) = prior {
        return if device == participant.device.as_str() && label == participant.display_name && secret == verifier {
            Ok(())
        } else {
            Err(DomainError::Unauthorized.into())
        };
    }
    let count: u64 = tx.query_row("SELECT count(*) FROM identities", [], |r| read_u64(r, 0))?;
    if count >= MAX_IDENTITIES {
        return Err(DomainError::Limit("paired identities").into());
    }
    let collision: bool =
        tx.query_row("SELECT EXISTS(SELECT 1 FROM identities WHERE device=?1 OR verifier=?2)", params![participant.device.as_str(), verifier], |r| r.get(0))?;
    if collision {
        return Err(DomainError::Unauthorized.into());
    }
    tx.execute(
        "INSERT INTO identities(actor,device,label,verifier) VALUES(?1,?2,?3,?4)",
        params![participant.id.as_str(), participant.device.as_str(), participant.display_name, verifier],
    )?;
    crate::identity::register_legacy(tx, participant)?;
    Ok(())
}
pub(crate) fn authenticate(tx: &Transaction<'_>, credential: Option<&str>) -> Result<Participant> {
    let token = credential.ok_or(DomainError::Unauthorized)?;
    validate_secret(token).map_err(|_| DomainError::Unauthorized)?;
    let found: Option<(String, String, String)> = tx
        .query_row("SELECT actor,device,label FROM identities WHERE verifier=?1", [digest(token.as_bytes())], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let (actor, device, display_name) = found.ok_or(DomainError::Unauthorized)?;
    Ok(Participant { id: ParticipantId::new(&actor)?, device: photocraft_party::DeviceId::new(&device)?, display_name })
}
fn receipt(tx: &Transaction<'_>, actor: ParticipantId, id: RequestId) -> Result<Option<(String, Vec<u8>)>> {
    let row: Option<(String, Vec<u8>, u64)> = tx
        .query_row(
            "SELECT substr(hash,1,65),substr(response,1,?3),length(response) FROM receipts WHERE actor=?1 AND id=?2",
            params![actor.as_str(), id.as_str(), photocraft_party::protocol::MAX_RESPONSE_BYTES as i64],
            |r| Ok((r.get(0)?, r.get(1)?, read_u64(r, 2)?)),
        )
        .optional()?;
    match row {
        Some((hash, bytes, length)) if hash.len() == 64 && length == bytes.len() as u64 => Ok(Some((hash, bytes))),
        Some(_) => Err(Error::Storage),
        None => Ok(None),
    }
}
pub(crate) fn load_room(tx: &Transaction<'_>, id: RoomId) -> Result<Room> {
    let found: Option<(Vec<u8>, u64)> = tx
        .query_row(
            "SELECT substr(snapshot,1,?2),length(snapshot) FROM rooms WHERE id=?1",
            params![id.as_str(), photocraft_party::MAX_ROOM_SNAPSHOT_BYTES as i64],
            |r| Ok((r.get(0)?, read_u64(r, 1)?)),
        )
        .optional()?;
    let (bytes, length) = found.ok_or(DomainError::Unauthorized)?;
    if length != bytes.len() as u64 {
        return Err(Error::Storage);
    }
    Ok(Room::from_snapshot(&bytes)?)
}
fn all_rooms(tx: &Transaction<'_>) -> Result<Vec<Room>> {
    let mut query = tx.prepare("SELECT substr(snapshot,1,?1),length(snapshot) FROM rooms LIMIT 129")?;
    let rows = query.query_map([photocraft_party::MAX_ROOM_SNAPSHOT_BYTES as i64], |r| Ok((r.get::<_, Vec<u8>>(0)?, read_u64(r, 1)?)))?;
    let mut rooms = Vec::new();
    for bytes in rows {
        let (bytes, length) = bytes?;
        if length != bytes.len() as u64 {
            return Err(Error::Storage);
        }
        rooms.push(Room::from_snapshot(&bytes)?);
    }
    if rooms.len() > MAX_ROOMS as usize {
        return Err(DomainError::Limit("stored rooms").into());
    }
    Ok(rooms)
}
pub(crate) fn save_room(tx: &Transaction<'_>, room: &Room) -> Result<()> {
    tx.execute(
        "INSERT INTO rooms(id,snapshot) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET snapshot=excluded.snapshot",
        params![room.id().as_str(), room.snapshot_bytes()?],
    )?;
    Ok(())
}
fn fresh_room() -> Result<RoomId> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| Error::Storage)?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(RoomId::new(&hex)?)
}
fn room_response(room: &Room, actor: ParticipantId, outcome: Option<photocraft_party::room::ApplyOutcome>) -> Result<RpcResponse> {
    Ok(RpcResponse::Room { view: Box::new(room.view(actor)?), outcome })
}
fn room_target(operation: &Operation, response: &RpcResponse) -> Option<RoomId> {
    match operation {
        Operation::Pair { .. } | Operation::History { .. } | Operation::Game { .. } | Operation::GameFetch { .. } | Operation::GameNotes { .. } => None,
        Operation::Create { .. } => {
            if let RpcResponse::Room { view, .. } = response {
                Some(view.id)
            } else {
                None
            }
        }
        Operation::Join { room, .. }
        | Operation::Invite { room, .. }
        | Operation::RevokeInvite { room, .. }
        | Operation::Poll { room, .. }
        | Operation::Apply { room, .. }
        | Operation::Disconnect { room }
        | Operation::Upload { room, .. }
        | Operation::Fetch { room, .. }
        | Operation::Notes { room } => Some(*room),
    }
}

fn dispatch(tx: &Transaction<'_>, actor: &Participant, request: &RpcRequest, now: u64) -> Result<RpcResponse> {
    match &request.operation {
        Operation::Pair { .. } => Ok(RpcResponse::Paired { participant: actor.clone() }),
        Operation::Create { mode, timer_ms } => {
            let count: u64 = tx.query_row("SELECT count(*) FROM rooms", [], |r| read_u64(r, 0))?;
            if count >= MAX_ROOMS {
                return Err(DomainError::Limit("rooms").into());
            }
            let room = Room::new(fresh_room()?, actor.clone(), *mode, *timer_ms)?;
            save_room(tx, &room)?;
            room_response(&room, actor.id, None)
        }
        Operation::Join { room, invitation } => join(tx, actor, *room, invitation, now),
        Operation::Invite { room, secret, expires_in_ms, uses } => invite(tx, actor.id, request.request_id, *room, (secret, *expires_in_ms, *uses), now),
        Operation::RevokeInvite { room, invitation_id } => {
            moderator(&load_room(tx, *room)?, actor.id)?;
            let changed = tx.execute("UPDATE invitations SET revoked=1 WHERE id=?1 AND room=?2", params![invitation_id.as_str(), room.as_str()])?;
            if changed != 1 {
                return Err(DomainError::Unauthorized.into());
            }
            Ok(RpcResponse::Revoked)
        }
        Operation::Poll { room, after_revision } => {
            let mut room = load_room(tx, *room)?;
            room.view(actor.id)?;
            if *after_revision > room.revision() {
                return Err(DomainError::Conflict.into());
            }
            room.set_connected(actor.id, true, now)?;
            save_room(tx, &room)?;
            room_response(&room, actor.id, None)
        }
        Operation::Apply { room, expected_revision, action } => apply(tx, actor.id, *room, *expected_revision, action, now),
        Operation::Disconnect { room } => {
            let mut room = load_room(tx, *room)?;
            room.set_connected(actor.id, false, now)?;
            save_room(tx, &room)?;
            Ok(RpcResponse::Disconnected)
        }
        Operation::Upload { room, hash, total, offset, bytes, finish } => {
            let domain = load_room(tx, *room)?;
            domain.view(actor.id)?;
            assets::upload(tx, (*room, actor.id, *hash), (*total, *offset, bytes, *finish), now)
        }
        Operation::Fetch { room, hash, offset } => {
            let domain = load_room(tx, *room)?;
            if !domain.can_fetch(actor.id, *hash) {
                return Err(if domain.is_kicked(actor.id) { DomainError::Kicked } else { DomainError::Unauthorized }.into());
            }
            assets::fetch(tx, *room, *hash, *offset)
        }
        Operation::Notes { room } => Ok(RpcResponse::Notes { notes: load_room(tx, *room)?.notes(actor.id)? }),
        Operation::History { room, after_revision } => crate::archive::history(tx, *room, actor.id, *after_revision),
        Operation::Game { room, game } => crate::archive::game(tx, *room, *game, actor.id),
        Operation::GameFetch { room, game, revision, hash, offset } => crate::archive::fetch(tx, *room, *game, actor.id, *revision, *hash, *offset),
        Operation::GameNotes { room, game } => crate::archive::notes(tx, *room, *game, actor.id),
    }
}
fn moderator(room: &Room, actor: ParticipantId) -> Result<()> {
    let view = room.view(actor)?;
    if view.moderator != actor || !view.members.iter().any(|m| m.participant.id == actor && m.connected) {
        return Err(DomainError::Unauthorized.into());
    }
    Ok(())
}
fn invite(tx: &Transaction<'_>, actor: ParticipantId, id: RequestId, room: RoomId, value: (&str, u64, u8), now: u64) -> Result<RpcResponse> {
    let (secret, duration, uses) = value;
    moderator(&load_room(tx, room)?, actor)?;
    validate_secret(secret)?;
    if !(1000..=24 * 60 * 60 * 1000).contains(&duration) || !(1..=(photocraft_party::MAX_PLAYERS as u8 - 1)).contains(&uses) {
        return Err(DomainError::Invalid("invitation bounds").into());
    }
    let count: u64 = tx.query_row("SELECT count(*) FROM invitations WHERE room=?1", [room.as_str()], |r| read_u64(r, 0))?;
    if count >= 128 {
        return Err(DomainError::Limit("invitations").into());
    }
    let expiry = now.checked_add(duration).ok_or(DomainError::Limit("invitation time"))?;
    let verifier = digest(secret.as_bytes());
    let collision: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM invitations WHERE verifier=?1)", [&verifier], |r| r.get(0))?;
    if collision {
        return Err(DomainError::Conflict.into());
    }
    tx.execute(
        "INSERT INTO invitations(id,room,verifier,expires,remaining) VALUES(?1,?2,?3,?4,?5)",
        params![id.as_str(), room.as_str(), verifier, sql_int(expiry)?, uses],
    )?;
    Ok(RpcResponse::Invitation { id, expires_at_ms: expiry })
}
fn join(tx: &Transaction<'_>, actor: &Participant, id: RoomId, secret: &str, now: u64) -> Result<RpcResponse> {
    validate_secret(secret).map_err(|_| DomainError::Unauthorized)?;
    let mut room = load_room(tx, id)?;
    let invite: Option<(String, u64, u8, bool)> = tx
        .query_row("SELECT id,expires,remaining,revoked FROM invitations WHERE room=?1 AND verifier=?2", params![id.as_str(), digest(secret.as_bytes())], |r| {
            Ok((r.get(0)?, read_u64(r, 1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let (invite, expiry, remaining, revoked) = invite.ok_or(DomainError::Unauthorized)?;
    if revoked || remaining == 0 || now >= expiry {
        return Err(DomainError::Unauthorized.into());
    }
    let invite_id = RequestId::new(&invite).map_err(|_| Error::Storage)?;
    if room.is_invite_blocked_for(actor.id, invite_id) {
        return Err(DomainError::Kicked.into());
    }
    let outcome = room.apply(actor.id, room.revision(), now, Action::Join { participant: actor.clone() })?;
    tx.execute("UPDATE invitations SET remaining=remaining-1 WHERE id=?1", [invite])?;
    save_room(tx, &room)?;
    room_response(&room, actor.id, Some(outcome))
}
fn apply(tx: &Transaction<'_>, actor: ParticipantId, id: RoomId, expected: u64, action: &Action, now: u64) -> Result<RpcResponse> {
    if matches!(action, Action::Join { .. }) {
        return Err(DomainError::Unauthorized.into());
    }
    let mut room = load_room(tx, id)?;
    if room.is_kicked(actor) {
        return Err(DomainError::Kicked.into());
    }
    if let Action::Start { game, projects } = action {
        check_archived_ids(tx, id, *game, projects)?;
    }
    let before = room.clone();
    let outcome = room.apply(actor, expected, now, action.clone())?;
    if !outcome.duplicate {
        match action {
            Action::Submit { submission, .. } => assets::validate_submission(tx, &before, submission)?,
            Action::Kick { participant } => {
                let live_ids = active_invitation_ids(tx, id, now)?;
                room.prune_kicked_invites(&live_ids);
                room.record_kicked_invites(*participant, &live_ids)?;
            }
            Action::NextGame => {
                let live_ids = active_invitation_ids(tx, id, now)?;
                room.prune_kicked_invites(&live_ids);
            }
            _ => {}
        }
    }
    if matches!(action, Action::NextGame) {
        let count: u64 = tx.query_row("SELECT count(*) FROM archives WHERE room=?1", [id.as_str()], |r| read_u64(r, 0))?;
        if count >= 256 {
            return Err(DomainError::Limit("archived games").into());
        }
        tx.execute(
            "INSERT INTO archives(room,revision,snapshot) VALUES(?1,?2,?3)",
            params![id.as_str(), sql_int(before.revision())?, before.snapshot_bytes()?],
        )?;
    }
    save_room(tx, &room)?;
    if matches!(action, Action::Leave) {
        return Ok(RpcResponse::Disconnected);
    }
    room_response(&room, actor, Some(outcome))
}
fn active_invitation_ids(tx: &Transaction<'_>, room: RoomId, now: u64) -> Result<Vec<RequestId>> {
    let mut query = tx.prepare("SELECT substr(id,1,33) FROM invitations WHERE room=?1 AND revoked=0 AND remaining>0 AND expires>?2 ORDER BY id LIMIT 129")?;
    let rows = query.query_map(params![room.as_str(), sql_int(now)?], |r| r.get::<_, String>(0))?;
    let mut ids = Vec::new();
    for row in rows {
        if ids.len() >= photocraft_party::MAX_BLOCKED_INVITES_PER_MEMBER {
            return Err(DomainError::Limit("invitations").into());
        }
        ids.push(RequestId::new(&row?).map_err(|_| Error::Storage)?);
    }
    Ok(ids)
}
fn check_archived_ids(tx: &Transaction<'_>, id: RoomId, game: photocraft_party::GameId, projects: &[photocraft_party::ProjectId]) -> Result<()> {
    use photocraft_party::room::RevealedEntry;
    let mut query = tx.prepare("SELECT substr(snapshot,1,?2),length(snapshot) FROM archives WHERE room=?1 LIMIT 257")?;
    let rows = query.query_map(params![id.as_str(), photocraft_party::MAX_ROOM_SNAPSHOT_BYTES as i64], |r| Ok((r.get::<_, Vec<u8>>(0)?, read_u64(r, 1)?)))?;
    for (index, row) in rows.enumerate() {
        if index >= 256 {
            return Err(DomainError::Limit("archived games").into());
        }
        let (bytes, length) = row?;
        if bytes.len() as u64 != length {
            return Err(Error::Storage);
        }
        let archived = Room::from_snapshot(&bytes)?;
        let viewer = archived.participants().first().ok_or(Error::Storage)?.id;
        for entry in archived.view(viewer)?.reveal {
            let assignment = match entry {
                RevealedEntry::Artwork { assignment, .. } | RevealedEntry::Missing { assignment, .. } => assignment,
            };
            if assignment.id.game == game || projects.contains(&assignment.project) {
                return Err(DomainError::Conflict.into());
            }
        }
    }
    Ok(())
}

pub(crate) use photocraft_sqlite::read_u64;
pub(crate) fn sql_int(value: u64) -> Result<i64> {
    Ok(photocraft_sqlite::sql_int(value)?)
}

#[cfg(test)]
mod durability_tests {
    use super::*;

    #[test]
    fn service_store_open_applies_durability_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("service.sqlite3"), StoreOptions::default(), 0).unwrap();
        photocraft_sqlite::verify_durability_pragmas(&store.db).unwrap();
    }
}
