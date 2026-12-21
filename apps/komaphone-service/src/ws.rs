//! Authenticated WebSocket hub for live shared-canvas presence, revision push, and epoch kick.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use photocraft_party::room::RoomView;
use photocraft_scene::{
    Camera, CanvasId, OwnerId, Point, StrokeId,
    shared::{DeviceId, Edit, WorldOp},
    world_protocol::{self as wire, MAX_WS_FRAME_BYTES, MAX_WS_PEERS, PreviewStyle, RoomId, WsClientFrame, WsServerFrame},
};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::{Notify, oneshot};

use crate::{Error, Result, store::read_u64};

pub const MAX_WS_PER_PROFILE: usize = 8;
pub const MAX_WS_OUTBOUND_FRAMES: usize = 64;
pub const WS_PING_INTERVAL: Duration = Duration::from_secs(20);
pub const WS_READ_DEADLINE: Duration = Duration::from_secs(45);

const MAX_CACHED_PROFILES: usize = 4096;
const MAX_CACHED_DEVICES: usize = 8192;
const MAX_CACHED_CANVASES: usize = 4096;
const MAX_CACHED_ROOMS: usize = 256;
pub const PEER_TTL_MS: u64 = 6_000;
const MAX_COMPLETED_STROKES: usize = 128;

#[derive(Clone)]
pub(crate) struct Clock {
    start: Instant,
    origin: u64,
}

impl Clock {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self { start: Instant::now(), origin: u64::try_from(chrono::Utc::now().timestamp_millis()).map_err(|_| Error::Invalid("service clock"))? })
    }

    pub(crate) fn now(&self) -> u64 {
        self.origin.saturating_add(u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX))
    }
}

pub(crate) enum VerifyRequest {
    Canvas { profile: OwnerId, device: DeviceId, canvas: CanvasId, epoch: u64, reply: oneshot::Sender<Result<u64>> },
    Room { profile: OwnerId, device: DeviceId, room: RoomId, epoch: u64, reply: oneshot::Sender<Result<(u64, u64)>> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresenceGrant {
    Allowed,
    Denied,
    CacheMiss,
}

#[derive(Clone, Debug)]
struct KickSignal {
    canvas: Option<CanvasId>,
    room: Option<RoomId>,
    reason: String,
}

struct OutboundState {
    kicked: Option<KickSignal>,
    closed_slow: bool,
    durable: VecDeque<WsServerFrame>,
    presence: HashMap<CanvasId, WsServerFrame>,
    presence_order: VecDeque<CanvasId>,
}

impl OutboundState {
    fn new() -> Self {
        Self { kicked: None, closed_slow: false, durable: VecDeque::new(), presence: HashMap::new(), presence_order: VecDeque::new() }
    }

    fn total_len(&self) -> usize {
        self.durable.len().saturating_add(self.presence.len())
    }

    fn evict_one_presence(&mut self) -> bool {
        while let Some(oldest) = self.presence_order.pop_front() {
            if self.presence.remove(&oldest).is_some() {
                return true;
            }
        }
        false
    }
}

struct OutboundQueue {
    state: Mutex<OutboundState>,
    notify: Notify,
    alive: AtomicBool,
}

impl OutboundQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(OutboundState::new()), notify: Notify::new(), alive: AtomicBool::new(true) })
    }

    fn has_pending(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.kicked.is_some() || guard.closed_slow || !guard.durable.is_empty() || !guard.presence.is_empty()
    }

    fn push_durable(&self, frame: WsServerFrame) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.kicked.is_some() || guard.closed_slow {
            return;
        }
        while guard.total_len() >= MAX_WS_OUTBOUND_FRAMES {
            if !guard.evict_one_presence() {
                guard.closed_slow = true;
                self.notify.notify_one();
                return;
            }
        }
        guard.durable.push_back(frame);
        self.notify.notify_one();
    }

    fn push_presence(&self, canvas: CanvasId, frame: WsServerFrame) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.kicked.is_some() || guard.closed_slow {
            return;
        }
        if let std::collections::hash_map::Entry::Occupied(mut entry) = guard.presence.entry(canvas) {
            entry.insert(frame);
            self.notify.notify_one();
            return;
        }
        if guard.total_len() >= MAX_WS_OUTBOUND_FRAMES && !guard.evict_one_presence() {
            // Consumer has 64 unread durable/control frames; drop ephemeral presence without blocking.
            return;
        }
        guard.presence.insert(canvas, frame);
        guard.presence_order.push_back(canvas);
        self.notify.notify_one();
    }

    fn trigger_kick(&self, signal: KickSignal) {
        self.alive.store(false, Ordering::Release);
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.kicked.is_none() {
            guard.kicked = Some(signal);
        }
        // Zero post-revocation frames may ever be delivered.
        guard.durable.clear();
        guard.presence.clear();
        guard.presence_order.clear();
        self.notify.notify_one();
    }
}

struct ConnEntry {
    profile: OwnerId,
    device: DeviceId,
    token_digest: String,
    canvases: HashMap<CanvasId, u64>,
    rooms: HashMap<RoomId, u64>,
    tx: Arc<OutboundQueue>,
}

#[derive(Clone, Copy)]
struct CachedDevice {
    profile: OwnerId,
    active: bool,
}

#[derive(Clone)]
struct CachedCanvas {
    trashed: bool,
    revision: u64,
    members: HashMap<OwnerId, u64>,
}

#[derive(Clone)]
struct CachedRoom {
    epoch: u64,
    revision: u64,
    members: HashSet<OwnerId>,
}

#[derive(Clone)]
struct PeerEntry {
    profile: OwnerId,
    epoch: u64,
    peer: wire::Peer,
}

struct HubState {
    next_conn_id: u64,
    connections: HashMap<u64, ConnEntry>,
    by_profile: HashMap<OwnerId, HashSet<u64>>,
    by_device: HashMap<DeviceId, HashSet<u64>>,
    by_canvas: HashMap<CanvasId, HashSet<u64>>,
    by_room: HashMap<RoomId, HashSet<u64>>,
    ws_peers: HashMap<(CanvasId, DeviceId), PeerEntry>,
    http_peers: HashMap<(CanvasId, DeviceId), PeerEntry>,
    committed_strokes: HashMap<CanvasId, VecDeque<StrokeId>>,
    devices: HashMap<DeviceId, CachedDevice>,
    revoked_profiles: HashSet<OwnerId>,
    profile_labels: HashMap<OwnerId, String>,
    canvases: HashMap<CanvasId, CachedCanvas>,
    rooms: HashMap<RoomId, CachedRoom>,
}

impl HubState {
    fn new() -> Self {
        Self {
            next_conn_id: 1,
            connections: HashMap::new(),
            by_profile: HashMap::new(),
            by_device: HashMap::new(),
            by_canvas: HashMap::new(),
            by_room: HashMap::new(),
            ws_peers: HashMap::new(),
            http_peers: HashMap::new(),
            committed_strokes: HashMap::new(),
            devices: HashMap::new(),
            revoked_profiles: HashSet::new(),
            profile_labels: HashMap::new(),
            canvases: HashMap::new(),
            rooms: HashMap::new(),
        }
    }

    fn detach_connection(&mut self, conn_id: u64) -> Option<ConnEntry> {
        let entry = self.connections.remove(&conn_id)?;
        if let Some(set) = self.by_profile.get_mut(&entry.profile) {
            set.remove(&conn_id);
            if set.is_empty() {
                self.by_profile.remove(&entry.profile);
            }
        }
        if let Some(set) = self.by_device.get_mut(&entry.device) {
            set.remove(&conn_id);
            if set.is_empty() {
                self.by_device.remove(&entry.device);
            }
        }
        for canvas in entry.canvases.keys() {
            if let Some(set) = self.by_canvas.get_mut(canvas) {
                set.remove(&conn_id);
                if set.is_empty() {
                    self.by_canvas.remove(canvas);
                }
            }
        }
        for room in entry.rooms.keys() {
            if let Some(set) = self.by_room.get_mut(room) {
                set.remove(&conn_id);
                if set.is_empty() {
                    self.by_room.remove(room);
                }
            }
        }
        Some(entry)
    }

    fn kick_connection_ids(&mut self, ids: Vec<u64>, signal: KickSignal) {
        for conn_id in ids {
            if let Some(entry) = self.detach_connection(conn_id) {
                entry.tx.trigger_kick(signal.clone());
            }
        }
    }

    fn cache_device(&mut self, device: DeviceId, profile: OwnerId, active: bool) {
        if !self.devices.contains_key(&device)
            && self.devices.len() >= MAX_CACHED_DEVICES
            && let Some(evict) = self.devices.keys().next().copied()
        {
            self.devices.remove(&evict);
        }
        self.devices.insert(device, CachedDevice { profile, active });
        if active {
            self.revoked_profiles.remove(&profile);
        }
    }

    fn cache_canvas(&mut self, canvas: CanvasId, info: CachedCanvas) {
        if !self.canvases.contains_key(&canvas)
            && self.canvases.len() >= MAX_CACHED_CANVASES
            && let Some(evict) = self.canvases.keys().next().copied()
        {
            self.canvases.remove(&evict);
        }
        self.canvases.insert(canvas, info);
    }

    fn cache_room_entry(&mut self, room: RoomId, info: CachedRoom) {
        if !self.rooms.contains_key(&room)
            && self.rooms.len() >= MAX_CACHED_ROOMS
            && let Some(evict) = self.rooms.keys().next().copied()
        {
            self.rooms.remove(&evict);
        }
        self.rooms.insert(room, info);
    }

    fn prune_ws_peers(&mut self, now_ms: u64) {
        self.ws_peers.retain(|_, entry| entry.peer.expires_at_ms > now_ms);
        self.http_peers.retain(|_, entry| entry.peer.expires_at_ms > now_ms);
    }

    fn collect_authorized_peers(&self, canvas: CanvasId, now_ms: u64) -> Vec<wire::Peer> {
        let Some(cached_canvas) = self.canvases.get(&canvas) else {
            return Vec::new();
        };
        if cached_canvas.trashed {
            return Vec::new();
        }
        let mut by_device: HashMap<DeviceId, &PeerEntry> = HashMap::new();
        for ((scope, device), entry) in self.http_peers.iter().chain(self.ws_peers.iter()) {
            if *scope != canvas || entry.peer.expires_at_ms <= now_ms {
                continue;
            }
            if self.revoked_profiles.contains(&entry.profile) {
                continue;
            }
            let device_ok = self.devices.get(device).is_some_and(|d| d.active && d.profile == entry.profile);
            if !device_ok {
                continue;
            }
            if cached_canvas.members.get(&entry.profile) != Some(&entry.epoch) {
                continue;
            }
            match by_device.get(device) {
                Some(existing) if existing.peer.expires_at_ms >= entry.peer.expires_at_ms => {}
                _ => {
                    by_device.insert(*device, entry);
                }
            }
        }
        let mut peers: Vec<wire::Peer> = by_device.into_values().map(|e| e.peer.clone()).collect();
        peers.sort_by(|a, b| a.profile.cmp(&b.profile).then_with(|| a.device.cmp(&b.device)));
        peers.truncate(MAX_WS_PEERS);
        peers
    }
}

/// Shared WebSocket subscriber hub, bounded presence fanout, and in-memory grant cache.
pub struct WsHub {
    inner: Mutex<HubState>,
    #[cfg(test)]
    cache_miss_queries: std::sync::atomic::AtomicUsize,
}

impl Default for WsHub {
    fn default() -> Self {
        Self::new()
    }
}

impl WsHub {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HubState::new()),
            #[cfg(test)]
            cache_miss_queries: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn cache_miss_queries(&self) -> usize {
        self.cache_miss_queries.load(Ordering::Relaxed)
    }

    pub fn can_accept(&self, profile: OwnerId) -> bool {
        let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.revoked_profiles.contains(&profile) {
            return false;
        }
        guard.by_profile.get(&profile).map_or(0, HashSet::len) < MAX_WS_PER_PROFILE
    }

    pub fn active_connection_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).connections.len()
    }

    fn register(&self, profile: OwnerId, device: DeviceId, token_digest: String) -> Result<(u64, Arc<OutboundQueue>)> {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.revoked_profiles.contains(&profile) {
            return Err(Error::Session);
        }
        if guard.by_profile.get(&profile).map_or(0, HashSet::len) >= MAX_WS_PER_PROFILE {
            return Err(Error::Busy);
        }
        let conn_id = guard.next_conn_id;
        guard.next_conn_id = guard.next_conn_id.saturating_add(1);
        let tx = OutboundQueue::new();
        guard.connections.insert(conn_id, ConnEntry { profile, device, token_digest, canvases: HashMap::new(), rooms: HashMap::new(), tx: Arc::clone(&tx) });
        guard.by_profile.entry(profile).or_default().insert(conn_id);
        guard.by_device.entry(device).or_default().insert(conn_id);
        Ok((conn_id, tx))
    }

    fn unregister(&self, conn_id: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.detach_connection(conn_id) {
            entry.tx.alive.store(false, Ordering::Release);
            if !guard.by_device.contains_key(&entry.device) {
                guard.ws_peers.retain(|(_, dev), _| *dev != entry.device);
            } else {
                for canvas in entry.canvases.keys() {
                    let still_subscribed = guard
                        .by_device
                        .get(&entry.device)
                        .is_some_and(|ids| ids.iter().any(|id| guard.connections.get(id).is_some_and(|c| c.canvases.contains_key(canvas))));
                    if !still_subscribed {
                        guard.ws_peers.remove(&(*canvas, entry.device));
                    }
                }
            }
        }
    }

    fn subscribe_canvas(&self, conn_id: u64, canvas: CanvasId, epoch: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.connections.get_mut(&conn_id) {
            entry.canvases.insert(canvas, epoch);
            guard.by_canvas.entry(canvas).or_default().insert(conn_id);
        }
    }

    fn unsubscribe_canvas(&self, conn_id: u64, canvas: CanvasId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let device = if let Some(entry) = guard.connections.get_mut(&conn_id) {
            entry.canvases.remove(&canvas);
            Some(entry.device)
        } else {
            None
        };
        if let Some(set) = guard.by_canvas.get_mut(&canvas) {
            set.remove(&conn_id);
            if set.is_empty() {
                guard.by_canvas.remove(&canvas);
            }
        }
        if let Some(device) = device {
            let still_subscribed = guard
                .by_device
                .get(&device)
                .is_some_and(|ids| ids.iter().any(|id| guard.connections.get(id).is_some_and(|c| c.canvases.contains_key(&canvas))));
            if !still_subscribed {
                guard.ws_peers.remove(&(canvas, device));
            }
        }
    }

    fn subscribe_room(&self, conn_id: u64, room: RoomId, epoch: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.connections.get_mut(&conn_id) {
            entry.rooms.insert(room, epoch);
            guard.by_room.entry(room).or_default().insert(conn_id);
        }
    }

    fn unsubscribe_room(&self, conn_id: u64, room: RoomId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.connections.get_mut(&conn_id) {
            entry.rooms.remove(&room);
        }
        if let Some(set) = guard.by_room.get_mut(&room) {
            set.remove(&conn_id);
            if set.is_empty() {
                guard.by_room.remove(&room);
            }
        }
    }

    pub(crate) fn cache_authenticated_device(&self, device: DeviceId, profile: OwnerId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cache_device(device, profile, true);
    }

    pub(crate) fn cache_profile_label(&self, profile: OwnerId, label: String) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.profile_labels.contains_key(&profile)
            && guard.profile_labels.len() >= MAX_CACHED_PROFILES
            && let Some(evict) = guard.profile_labels.keys().next().copied()
        {
            guard.profile_labels.remove(&evict);
        }
        guard.profile_labels.insert(profile, label);
    }

    pub(crate) fn cached_profile_label(&self, profile: OwnerId) -> Option<String> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).profile_labels.get(&profile).cloned()
    }

    pub(crate) fn cache_canvas_new(&self, canvas: CanvasId, owner: OwnerId, epoch: u64, revision: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut members = HashMap::new();
        members.insert(owner, epoch);
        guard.cache_canvas(canvas, CachedCanvas { trashed: false, revision, members });
    }

    pub(crate) fn cache_canvas_member_if_present(&self, canvas: CanvasId, profile: OwnerId, epoch: u64, revision: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.canvases.get_mut(&canvas) {
            existing.trashed = false;
            existing.revision = revision;
            existing.members.insert(profile, epoch);
        }
    }

    pub(crate) fn update_canvas_revision(&self, canvas: CanvasId, revision: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.canvases.get_mut(&canvas)
            && revision > existing.revision
        {
            existing.revision = revision;
        }
    }

    pub(crate) fn invalidate_canvas_member(&self, canvas: CanvasId, member: OwnerId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.canvases.get_mut(&canvas) {
            existing.members.remove(&member);
        }
        guard.ws_peers.retain(|(c, _), entry| *c != canvas || entry.profile != member);
        guard.http_peers.retain(|(c, _), entry| *c != canvas || entry.profile != member);
    }

    pub(crate) fn invalidate_canvas(&self, canvas: CanvasId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.canvases.remove(&canvas);
        guard.ws_peers.retain(|(c, _), _| *c != canvas);
        guard.http_peers.retain(|(c, _), _| *c != canvas);
    }

    pub(crate) fn cache_room(&self, view: &RoomView) {
        let Ok(room_id) = RoomId::new(view.id.as_str()) else {
            return;
        };
        let mut members = HashSet::new();
        for m in view.members.iter().chain(view.waiting.iter()) {
            if let Ok(owner) = OwnerId::new(m.participant.id.as_str()) {
                members.insert(owner);
            }
        }
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cache_room_entry(room_id, CachedRoom { epoch: view.epoch, revision: view.revision, members });
    }

    pub(crate) fn invalidate_room_member(&self, room: photocraft_party::RoomId, member: photocraft_party::ParticipantId, revision: u64, epoch: u64) {
        let (Ok(room_id), Ok(owner)) = (RoomId::new(room.as_str()), OwnerId::new(member.as_str())) else {
            return;
        };
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.rooms.get_mut(&room_id) {
            existing.revision = revision;
            existing.epoch = epoch;
            existing.members.remove(&owner);
        }
    }

    pub(crate) fn admit_profile(&self, profile: OwnerId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.revoked_profiles.remove(&profile);
    }

    pub(crate) fn refresh_canvas_auth(&self, db: &Connection, canvas: CanvasId) -> Result<u64> {
        #[cfg(test)]
        self.cache_miss_queries.fetch_add(1, Ordering::Relaxed);
        let trashed: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM world_trash WHERE canvas=?1)", [canvas.as_str()], |r| r.get(0))?;
        let revision: Option<u64> = db.query_row("SELECT revision FROM worlds WHERE id=?1", [canvas.as_str()], |r| read_u64(r, 0)).optional()?;
        let Some(revision) = revision else {
            return Err(photocraft_party::Error::Unauthorized.into());
        };
        let mut members = HashMap::new();
        let mut stmt = db.prepare("SELECT CAST(substr(CAST(profile AS BLOB),1,33) AS TEXT), epoch FROM world_members WHERE canvas=?1 AND active=1")?;
        let mut rows = stmt.query([canvas.as_str()])?;
        while let Some(row) = rows.next()? {
            let profile_str: String = row.get(0)?;
            let epoch = read_u64(row, 1)?;
            if let Ok(profile) = OwnerId::new(&profile_str) {
                members.insert(profile, epoch);
            }
        }
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cache_canvas(canvas, CachedCanvas { trashed, revision, members });
        Ok(revision)
    }

    pub(crate) fn ensure_canvas_cached(&self, db: &Connection, canvas: CanvasId) -> Result<()> {
        {
            let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.canvases.contains_key(&canvas) {
                return Ok(());
            }
        }
        let _ = self.refresh_canvas_auth(db, canvas)?;
        Ok(())
    }

    pub(crate) fn cached_canvas_grant(&self, db: &Connection, canvas: CanvasId, profile: OwnerId) -> Result<u64> {
        self.ensure_canvas_cached(db, canvas)?;
        let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cached) = guard.canvases.get(&canvas) else {
            return Err(photocraft_party::Error::Unauthorized.into());
        };
        if cached.trashed || guard.revoked_profiles.contains(&profile) {
            return Err(photocraft_party::Error::Unauthorized.into());
        }
        cached.members.get(&profile).copied().ok_or_else(|| photocraft_party::Error::Unauthorized.into())
    }

    pub(crate) fn is_device_active_cached(&self, db: &Connection, device: DeviceId, profile: OwnerId) -> Result<bool> {
        {
            let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.revoked_profiles.contains(&profile) {
                return Ok(false);
            }
            if let Some(cached) = guard.devices.get(&device) {
                return Ok(cached.active && cached.profile == profile);
            }
        }
        #[cfg(test)]
        self.cache_miss_queries.fetch_add(1, Ordering::Relaxed);
        let active: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM identity_devices WHERE device=?1 AND profile=?2 AND revoked=0)",
            params![device.as_str(), profile.as_str()],
            |row| row.get(0),
        )?;
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cache_device(device, profile, active);
        Ok(active)
    }

    pub(crate) fn cached_canvas_member_epoch(&self, canvas: CanvasId, profile: OwnerId) -> Option<u64> {
        let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = guard.canvases.get(&canvas)?;
        if cached.trashed || guard.revoked_profiles.contains(&profile) {
            return None;
        }
        cached.members.get(&profile).copied()
    }

    pub(crate) fn check_ws_presence_grant(&self, conn_id: u64, profile: OwnerId, device: DeviceId, canvas: CanvasId, epoch: u64) -> PresenceGrant {
        let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = guard.connections.get(&conn_id) else {
            return PresenceGrant::Denied;
        };
        if entry.profile != profile || entry.device != device || entry.canvases.get(&canvas) != Some(&epoch) {
            return PresenceGrant::Denied;
        }
        if guard.revoked_profiles.contains(&profile) {
            return PresenceGrant::Denied;
        }
        let Some(dev) = guard.devices.get(&device) else {
            return PresenceGrant::CacheMiss;
        };
        if !dev.active || dev.profile != profile {
            return PresenceGrant::Denied;
        }
        let Some(cached_canvas) = guard.canvases.get(&canvas) else {
            return PresenceGrant::CacheMiss;
        };
        if cached_canvas.trashed {
            return PresenceGrant::Denied;
        }
        match cached_canvas.members.get(&profile) {
            Some(&current) if current == epoch => PresenceGrant::Allowed,
            _ => PresenceGrant::Denied,
        }
    }

    pub(crate) fn record_committed_stroke(&self, operation: &WorldOp) {
        let (Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. }) = &operation.action else {
            return;
        };
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let fifo = guard.committed_strokes.entry(operation.canvas).or_default();
        if !fifo.contains(&stroke.id) {
            if fifo.len() >= MAX_COMPLETED_STROKES {
                fifo.pop_front();
            }
            fifo.push_back(stroke.id);
        }
    }

    pub(crate) fn set_http_peer_and_fanout(&self, canvas: CanvasId, device: DeviceId, profile: OwnerId, epoch: u64, peer: wire::Peer, now_ms: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.prune_ws_peers(now_ms);
        guard.http_peers.insert((canvas, device), PeerEntry { profile, epoch, peer });
        let peers = guard.collect_authorized_peers(canvas, now_ms);
        let targets = collect_canvas_targets(&guard, canvas, None);
        drop(guard);
        fanout_presence(canvas, peers, targets);
    }

    pub(crate) fn remove_http_canvas(&self, canvas: CanvasId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.http_peers.retain(|(c, _), _| *c != canvas);
        guard.ws_peers.retain(|(c, _), _| *c != canvas);
    }

    pub(crate) fn remove_http_member(&self, canvas: CanvasId, profile: OwnerId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.http_peers.retain(|(c, _), e| *c != canvas || e.profile != profile);
        guard.ws_peers.retain(|(c, _), e| *c != canvas || e.profile != profile);
    }

    pub(crate) fn active_ws_peers(&self, canvas: CanvasId, now_ms: u64) -> Vec<wire::Peer> {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.prune_ws_peers(now_ms);
        let Some(cached_canvas) = guard.canvases.get(&canvas) else {
            return Vec::new();
        };
        if cached_canvas.trashed {
            return Vec::new();
        }
        let mut peers = Vec::new();
        for ((scope, device), entry) in &guard.ws_peers {
            if *scope != canvas || entry.peer.expires_at_ms <= now_ms {
                continue;
            }
            if guard.revoked_profiles.contains(&entry.profile) {
                continue;
            }
            if !guard.devices.get(device).is_some_and(|d| d.active && d.profile == entry.profile) {
                continue;
            }
            if cached_canvas.members.get(&entry.profile) == Some(&entry.epoch) {
                peers.push(entry.peer.clone());
            }
        }
        peers
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_ws_presence(
        &self,
        origin_conn_id: u64,
        profile: OwnerId,
        device: DeviceId,
        canvas: CanvasId,
        epoch: u64,
        camera: Camera,
        mut preview: Vec<[f64; 2]>,
        cursor: Option<Point>,
        mut stroke: Option<PreviewStyle>,
        active_layer: u8,
        now_ms: u64,
    ) -> Result<()> {
        if usize::from(active_layer) >= photocraft_scene::LAYER_COUNT {
            return Err(Error::Invalid("presence active layer"));
        }
        if let Some(style) = &stroke {
            let candidate = photocraft_scene::Stroke {
                id: style.id,
                canvas,
                owner: profile,
                revision: 0,
                anchor: style.anchor,
                points: preview.clone(),
                width: style.width,
                color: style.color,
                erase: style.erase,
                brush: style.brush.clone(),
                samples: style.samples.clone(),
                layer: style.layer,
                preserve_alpha: style.preserve_alpha,
            };
            candidate.validate_preview().map_err(|_| Error::Invalid("presence stroke preview"))?;
        } else if !preview.is_empty() {
            return Err(Error::Invalid("preview points require a stable stroke identity/style"));
        }

        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard
            .connections
            .get(&origin_conn_id)
            .is_some_and(|entry| entry.profile == profile && entry.device == device && entry.canvases.get(&canvas) == Some(&epoch))
        {
            return Err(photocraft_party::Error::Unauthorized.into());
        }
        guard.prune_ws_peers(now_ms);
        if let Some(style) = &stroke
            && guard.committed_strokes.get(&canvas).is_some_and(|fifo| fifo.contains(&style.id))
        {
            stroke = None;
            preview.clear();
        }
        let peer = wire::Peer { profile, device, camera, preview, cursor, stroke, expires_at_ms: now_ms.saturating_add(PEER_TTL_MS), active_layer };
        guard.ws_peers.insert((canvas, device), PeerEntry { profile, epoch, peer });
        let peers = guard.collect_authorized_peers(canvas, now_ms);
        let targets = collect_canvas_targets(&guard, canvas, Some(origin_conn_id));
        drop(guard);
        fanout_presence(canvas, peers, targets);
        Ok(())
    }

    /// Push `CanvasRevision` to all connections currently subscribed to `canvas`.
    pub fn notify_canvas_revision(&self, canvas: CanvasId, revision: u64) {
        let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(conn_ids) = guard.by_canvas.get(&canvas) else {
            return;
        };
        let mut targets = Vec::with_capacity(conn_ids.len());
        for conn_id in conn_ids {
            if let Some(entry) = guard.connections.get(conn_id)
                && let Some(&epoch) = entry.canvases.get(&canvas)
            {
                targets.push((Arc::clone(&entry.tx), epoch));
            }
        }
        drop(guard);
        for (tx, epoch) in targets {
            tx.push_durable(WsServerFrame::CanvasRevision { canvas, revision, epoch });
        }
    }

    /// Push `CanvasMembersChanged` to all connections currently subscribed to `canvas`
    /// without mutating canonical `WorldState.revision` or `metadata_revision`.
    pub fn notify_canvas_members_changed(&self, canvas: CanvasId) {
        let guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(conn_ids) = guard.by_canvas.get(&canvas) else {
            return;
        };
        let mut targets = Vec::with_capacity(conn_ids.len());
        for conn_id in conn_ids {
            if let Some(entry) = guard.connections.get(conn_id)
                && entry.canvases.contains_key(&canvas)
            {
                targets.push(Arc::clone(&entry.tx));
            }
        }
        drop(guard);
        for tx in targets {
            tx.push_durable(WsServerFrame::CanvasMembersChanged { canvas });
        }
    }

    /// Push `RoomRevision` to all connections currently subscribed to `room`.
    pub fn notify_room_revision(&self, room: photocraft_party::RoomId, revision: u64, epoch: u64) {
        let Ok(room_id) = RoomId::new(room.as_str()) else {
            return;
        };
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.rooms.get_mut(&room_id) {
            cached.revision = revision;
            cached.epoch = epoch;
        }
        let Some(conn_ids) = guard.by_room.get(&room_id) else {
            return;
        };
        let mut targets = Vec::with_capacity(conn_ids.len());
        for conn_id in conn_ids {
            if let Some(entry) = guard.connections.get(conn_id) {
                targets.push(Arc::clone(&entry.tx));
            }
        }
        drop(guard);
        for tx in targets {
            tx.push_durable(WsServerFrame::RoomRevision { room: room_id, revision, epoch });
        }
    }

    /// Synchronously kick any WS connections of `target_profile` subscribed to `canvas` (with old epoch < `new_epoch`).
    pub fn kick_canvas_member(&self, canvas: CanvasId, target_profile: OwnerId, new_epoch: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.canvases.get_mut(&canvas) {
            cached.members.remove(&target_profile);
        }
        guard.ws_peers.retain(|(c, _), e| *c != canvas || e.profile != target_profile);
        guard.http_peers.retain(|(c, _), e| *c != canvas || e.profile != target_profile);
        let ids: Vec<u64> = guard
            .by_canvas
            .get(&canvas)
            .map(|set| {
                set.iter()
                    .copied()
                    .filter(|conn_id| {
                        guard
                            .connections
                            .get(conn_id)
                            .is_some_and(|entry| entry.profile == target_profile && entry.canvases.get(&canvas).is_some_and(|&ep| ep <= new_epoch))
                    })
                    .collect()
            })
            .unwrap_or_default();
        guard.kick_connection_ids(ids, KickSignal { canvas: Some(canvas), room: None, reason: "revoked".into() });
    }

    /// Synchronously kick all WS subscribers on `canvas` (e.g. canvas deletion / epoch bump).
    pub fn kick_canvas_all(&self, canvas: CanvasId, new_epoch: u64) {
        let _ = new_epoch;
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.canvases.remove(&canvas);
        guard.ws_peers.retain(|(c, _), _| *c != canvas);
        guard.http_peers.retain(|(c, _), _| *c != canvas);
        let ids: Vec<u64> = guard.by_canvas.get(&canvas).map(|set| set.iter().copied().collect()).unwrap_or_default();
        guard.kick_connection_ids(ids, KickSignal { canvas: Some(canvas), room: None, reason: "revoked".into() });
    }

    /// Synchronously kick a specific `(profile, device)` across all WS connections.
    pub fn kick_device(&self, profile: OwnerId, device: DeviceId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cache_device(device, profile, false);
        guard.ws_peers.retain(|(_, d), _| *d != device);
        guard.http_peers.retain(|(_, d), _| *d != device);
        let ids: Vec<u64> = guard
            .by_device
            .get(&device)
            .map(|set| set.iter().copied().filter(|id| guard.connections.get(id).is_some_and(|c| c.profile == profile)).collect())
            .unwrap_or_default();
        guard.kick_connection_ids(ids, KickSignal { canvas: None, room: None, reason: "revoked".into() });
    }

    pub(crate) fn kick_device_str(&self, device_str: &str) {
        let Ok(device) = DeviceId::new(device_str) else {
            return;
        };
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.devices.get_mut(&device) {
            cached.active = false;
        }
        guard.ws_peers.retain(|(_, d), _| *d != device);
        guard.http_peers.retain(|(_, d), _| *d != device);
        let ids: Vec<u64> = guard.by_device.get(&device).map(|set| set.iter().copied().collect()).unwrap_or_default();
        guard.kick_connection_ids(ids, KickSignal { canvas: None, room: None, reason: "revoked".into() });
    }

    /// Synchronously kick all WS connections belonging to `profile` (e.g. OIDC profile lock / revocation).
    pub fn kick_profile(&self, profile: OwnerId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.revoked_profiles.insert(profile);
        for dev in guard.devices.values_mut() {
            if dev.profile == profile {
                dev.active = false;
            }
        }
        guard.ws_peers.retain(|_, entry| entry.profile != profile);
        guard.http_peers.retain(|_, entry| entry.profile != profile);
        let ids: Vec<u64> = guard.by_profile.get(&profile).map(|set| set.iter().copied().collect()).unwrap_or_default();
        guard.kick_connection_ids(ids, KickSignal { canvas: None, room: None, reason: "revoked".into() });
    }

    /// Synchronously disconnect all active WS sessions for `profile` and drop ephemeral presence
    /// without marking the profile or its devices permanently revoked (e.g. after password reset).
    pub fn kick_profile_sessions(&self, profile: OwnerId) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.ws_peers.retain(|_, entry| entry.profile != profile);
        guard.http_peers.retain(|_, entry| entry.profile != profile);
        let ids: Vec<u64> = guard.by_profile.get(&profile).map(|set| set.iter().copied().collect()).unwrap_or_default();
        guard.kick_connection_ids(ids, KickSignal { canvas: None, room: None, reason: "revoked".into() });
    }

    /// Synchronously kick any WS connections authenticated with the revoked session token digest.
    pub(crate) fn kick_token_digest(&self, token_digest: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ids: Vec<u64> = guard.connections.iter().filter(|(_, entry)| entry.token_digest == token_digest).map(|(id, _)| *id).collect();
        guard.kick_connection_ids(ids, KickSignal { canvas: None, room: None, reason: "revoked".into() });
    }

    /// Synchronously kick a party room member from WS subscriptions on `room` with reason `"revoked"`.
    pub fn kick_room_member(&self, room: photocraft_party::RoomId, participant: photocraft_party::ParticipantId, new_epoch: u64) {
        self.kick_room_member_with_reason(room, participant, new_epoch, "revoked");
    }

    /// Synchronously kick a party room member from WS subscriptions on `room` with an explicit reason
    /// (e.g. `"revoked"` on leave, `"kicked"` on host removal).
    pub fn kick_room_member_with_reason(&self, room: photocraft_party::RoomId, participant: photocraft_party::ParticipantId, new_epoch: u64, reason: &str) {
        let _ = new_epoch;
        let (Ok(room_id), Ok(owner)) = (RoomId::new(room.as_str()), OwnerId::new(participant.as_str())) else {
            return;
        };
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.rooms.get_mut(&room_id) {
            cached.members.remove(&owner);
        }
        let ids: Vec<u64> = guard
            .by_room
            .get(&room_id)
            .map(|set| set.iter().copied().filter(|id| guard.connections.get(id).is_some_and(|c| c.profile == owner)).collect())
            .unwrap_or_default();
        guard.kick_connection_ids(ids, KickSignal { canvas: None, room: Some(room_id), reason: reason.to_owned() });
    }

    /// Synchronously kick every WS connection and clear all in-memory caches (e.g. restore quarantine).
    pub fn kick_all(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.devices.clear();
        guard.revoked_profiles.clear();
        guard.profile_labels.clear();
        guard.canvases.clear();
        guard.rooms.clear();
        guard.ws_peers.clear();
        guard.http_peers.clear();
        guard.committed_strokes.clear();
        let ids: Vec<u64> = guard.connections.keys().copied().collect();
        guard.kick_connection_ids(ids, KickSignal { canvas: None, room: None, reason: "revoked".into() });
    }
}

fn collect_canvas_targets(guard: &HubState, canvas: CanvasId, exclude_conn_id: Option<u64>) -> Vec<Arc<OutboundQueue>> {
    let Some(conn_ids) = guard.by_canvas.get(&canvas) else {
        return Vec::new();
    };
    let mut targets = Vec::with_capacity(conn_ids.len());
    for conn_id in conn_ids {
        if exclude_conn_id == Some(*conn_id) {
            continue;
        }
        if let Some(entry) = guard.connections.get(conn_id)
            && entry.canvases.contains_key(&canvas)
        {
            targets.push(Arc::clone(&entry.tx));
        }
    }
    targets
}

fn fanout_presence(canvas: CanvasId, mut peers: Vec<wire::Peer>, targets: Vec<Arc<OutboundQueue>>) {
    if targets.is_empty() {
        return;
    }
    peers.truncate(MAX_WS_PEERS);
    // Guarantee serialized CanvasPresence fits inside MAX_WS_FRAME_BYTES.
    let frame = loop {
        let candidate = WsServerFrame::CanvasPresence { canvas, peers: peers.clone() };
        match serde_json::to_vec(&candidate) {
            Ok(bytes) if bytes.len() <= MAX_WS_FRAME_BYTES => break candidate,
            _ if !peers.is_empty() => {
                let half = peers.len() / 2;
                peers.truncate(half);
            }
            _ => return,
        }
    };
    for tx in targets {
        tx.push_presence(canvas, frame.clone());
    }
}

pub(crate) async fn serve_socket(
    mut socket: WebSocket,
    hub: Arc<WsHub>,
    verify_tx: tokio::sync::mpsc::Sender<VerifyRequest>,
    clock: Clock,
    profile: OwnerId,
    device: DeviceId,
    token_digest: String,
) {
    let (conn_id, outbound) = match hub.register(profile, device, token_digest) {
        Ok(pair) => pair,
        Err(_) => {
            let _ = socket.send(Message::Close(Some(CloseFrame { code: 1008, reason: "connection limit".into() }))).await;
            return;
        }
    };

    let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
    // First tick fires immediately; consume it so first Ping goes after 20s.
    ping_interval.tick().await;
    let mut last_rx = Instant::now();

    loop {
        if outbound.has_pending() && !drain_outbound(&mut socket, &outbound).await {
            break;
        }
        let deadline = tokio::time::sleep_until(tokio::time::Instant::from_std(last_rx + WS_READ_DEADLINE));
        tokio::pin!(deadline);

        tokio::select! {
            _ = &mut deadline => {
                let _ = socket.send(Message::Close(Some(CloseFrame { code: 1001, reason: "keepalive timeout".into() }))).await;
                break;
            }
            _ = ping_interval.tick() => {
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
            _ = outbound.notify.notified() => {
                if !drain_outbound(&mut socket, &outbound).await {
                    break;
                }
            }
            inbound = socket.recv() => {
                match inbound {
                    Some(Ok(Message::Ping(payload))) => {
                        last_rx = Instant::now();
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        break;
                    }
                    Some(Ok(Message::Text(text))) => {
                        last_rx = Instant::now();
                        if !handle_client_bytes(&mut socket, &hub, &verify_tx, &outbound, &clock, conn_id, profile, device, text.as_bytes()).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        last_rx = Instant::now();
                        if !handle_client_bytes(&mut socket, &hub, &verify_tx, &outbound, &clock, conn_id, profile, device, &bytes).await {
                            break;
                        }
                    }
                }
            }
        }
    }

    hub.unregister(conn_id);
}

async fn drain_outbound(socket: &mut WebSocket, outbound: &OutboundQueue) -> bool {
    let (kicked, closed_slow, frames) = {
        let mut guard = outbound.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(kick) = guard.kicked.take() {
            (Some(kick), false, Vec::new())
        } else if guard.closed_slow {
            (None, true, Vec::new())
        } else {
            let mut batch = Vec::with_capacity(guard.durable.len() + guard.presence.len());
            while let Some(frame) = guard.durable.pop_front() {
                batch.push(frame);
            }
            while let Some(canvas) = guard.presence_order.pop_front() {
                if let Some(frame) = guard.presence.remove(&canvas) {
                    batch.push(frame);
                }
            }
            (None, false, batch)
        }
    };

    if let Some(kick) = kicked {
        if let Ok(json) = serde_json::to_string(&WsServerFrame::Kicked { canvas: kick.canvas, room: kick.room, reason: kick.reason })
            && json.len() <= MAX_WS_FRAME_BYTES
        {
            let _ = socket.send(Message::Text(json.into())).await;
        }
        let _ = socket.send(Message::Close(Some(CloseFrame { code: 1008, reason: "revoked".into() }))).await;
        return false;
    }

    if closed_slow {
        let _ = socket.send(Message::Close(Some(CloseFrame { code: 1008, reason: "slow consumer".into() }))).await;
        return false;
    }

    for frame in frames {
        // Re-check before every send in case a synchronous kick fired while awaiting socket write.
        let preempted = {
            let mut guard = outbound.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.kicked.take()
        };
        if let Some(kick) = preempted {
            if let Ok(json) = serde_json::to_string(&WsServerFrame::Kicked { canvas: kick.canvas, room: kick.room, reason: kick.reason })
                && json.len() <= MAX_WS_FRAME_BYTES
            {
                let _ = socket.send(Message::Text(json.into())).await;
            }
            let _ = socket.send(Message::Close(Some(CloseFrame { code: 1008, reason: "revoked".into() }))).await;
            return false;
        }
        let Ok(json) = serde_json::to_string(&frame) else {
            continue;
        };
        if json.len() > MAX_WS_FRAME_BYTES {
            continue;
        }
        if socket.send(Message::Text(json.into())).await.is_err() {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn handle_client_bytes(
    socket: &mut WebSocket,
    hub: &Arc<WsHub>,
    verify_tx: &tokio::sync::mpsc::Sender<VerifyRequest>,
    outbound: &OutboundQueue,
    clock: &Clock,
    conn_id: u64,
    profile: OwnerId,
    device: DeviceId,
    bytes: &[u8],
) -> bool {
    if bytes.len() > MAX_WS_FRAME_BYTES {
        let _ = socket.send(Message::Close(Some(CloseFrame { code: 1009, reason: "frame too large".into() }))).await;
        return false;
    }
    let frame = match WsClientFrame::decode(bytes) {
        Ok(frame) => frame,
        Err(_) => {
            let _ = socket.send(Message::Close(Some(CloseFrame { code: 1008, reason: "invalid frame".into() }))).await;
            return false;
        }
    };

    match frame {
        WsClientFrame::Ping { seq } => {
            outbound.push_durable(WsServerFrame::Pong { seq });
            true
        }
        WsClientFrame::SubscribeCanvas { canvas, epoch } => match verify_canvas_with_authority(verify_tx, profile, device, canvas, epoch).await {
            Ok(revision) => {
                hub.subscribe_canvas(conn_id, canvas, epoch);
                outbound.push_durable(WsServerFrame::SubscribedCanvas { canvas, epoch, revision });
                let peers = {
                    let mut guard = hub.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let now_ms = clock.now();
                    guard.prune_ws_peers(now_ms);
                    guard.collect_authorized_peers(canvas, now_ms)
                };
                if !peers.is_empty() {
                    outbound.push_presence(canvas, WsServerFrame::CanvasPresence { canvas, peers });
                }
                true
            }
            Err(_) => {
                hub.unsubscribe_canvas(conn_id, canvas);
                send_kick_and_close(socket, Some(canvas), None, "revoked").await;
                false
            }
        },
        WsClientFrame::UnsubscribeCanvas { canvas } => {
            hub.unsubscribe_canvas(conn_id, canvas);
            true
        }
        WsClientFrame::SubscribeRoom { room, epoch } => match verify_room_with_authority(verify_tx, profile, device, room, epoch).await {
            Ok((room_epoch, revision)) => {
                hub.subscribe_room(conn_id, room, room_epoch);
                outbound.push_durable(WsServerFrame::SubscribedRoom { room, epoch: room_epoch, revision });
                true
            }
            Err(err) => {
                hub.unsubscribe_room(conn_id, room);
                let reason = if matches!(err, Error::Domain(photocraft_party::Error::Kicked)) { "kicked" } else { "revoked" };
                send_kick_and_close(socket, None, Some(room), reason).await;
                false
            }
        },
        WsClientFrame::UnsubscribeRoom { room } => {
            hub.unsubscribe_room(conn_id, room);
            true
        }
        WsClientFrame::Presence { canvas, epoch, camera, preview, cursor, stroke, active_layer } => {
            let grant = match hub.check_ws_presence_grant(conn_id, profile, device, canvas, epoch) {
                PresenceGrant::Allowed => Ok(()),
                PresenceGrant::Denied => Err(()),
                PresenceGrant::CacheMiss => verify_canvas_with_authority(verify_tx, profile, device, canvas, epoch).await.map(|_| ()).map_err(|_| ()),
            };
            if grant.is_err() {
                hub.unsubscribe_canvas(conn_id, canvas);
                send_kick_and_close(socket, Some(canvas), None, "revoked").await;
                return false;
            }
            if hub.publish_ws_presence(conn_id, profile, device, canvas, epoch, camera, preview, cursor, stroke, active_layer, clock.now()).is_err() {
                hub.unsubscribe_canvas(conn_id, canvas);
                send_kick_and_close(socket, Some(canvas), None, "revoked").await;
                return false;
            }
            true
        }
    }
}

async fn send_kick_and_close(socket: &mut WebSocket, canvas: Option<CanvasId>, room: Option<RoomId>, reason: &str) {
    if let Ok(json) = serde_json::to_string(&WsServerFrame::Kicked { canvas, room, reason: reason.to_owned() })
        && json.len() <= MAX_WS_FRAME_BYTES
    {
        let _ = socket.send(Message::Text(json.into())).await;
    }
    let _ = socket.send(Message::Close(Some(CloseFrame { code: 1008, reason: reason.into() }))).await;
}

async fn verify_canvas_with_authority(
    verify_tx: &tokio::sync::mpsc::Sender<VerifyRequest>,
    profile: OwnerId,
    device: DeviceId,
    canvas: CanvasId,
    epoch: u64,
) -> Result<u64> {
    let (reply, rx) = oneshot::channel();
    verify_tx.send(VerifyRequest::Canvas { profile, device, canvas, epoch, reply }).await.map_err(|_| Error::Busy)?;
    match tokio::time::timeout(Duration::from_secs(10), rx).await {
        Ok(Ok(result)) => result,
        _ => Err(Error::Busy),
    }
}

async fn verify_room_with_authority(
    verify_tx: &tokio::sync::mpsc::Sender<VerifyRequest>,
    profile: OwnerId,
    device: DeviceId,
    room: RoomId,
    epoch: u64,
) -> Result<(u64, u64)> {
    let (reply, rx) = oneshot::channel();
    verify_tx.send(VerifyRequest::Room { profile, device, room, epoch, reply }).await.map_err(|_| Error::Busy)?;
    match tokio::time::timeout(Duration::from_secs(10), rx).await {
        Ok(Ok(result)) => result,
        _ => Err(Error::Busy),
    }
}
