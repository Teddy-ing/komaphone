//! Transient ordered presence; never part of the durable world or its event sequence.
use super::Limits;
use crate::{Error, Result, Store};
use photocraft_party::Error as Domain;
use photocraft_scene::shared::{DeviceId, Edit, OpId, WorldOp};
use photocraft_scene::world_protocol::{self as wire, Action, Response};
use photocraft_scene::{CanvasId, OwnerId, StrokeId};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

pub(crate) const PEER_TTL_MS: u64 = 6_000;
const LEASE_TTL_MS: u64 = 30_000;
const MAX_COMPLETED: usize = 128;
type Key = (CanvasId, DeviceId);

#[derive(Default)]
pub(crate) struct Presence {
    // One entry per connection, including leases whose visible peer has expired.
    connections: BTreeMap<Key, Connection>,
    ws_hub: Arc<crate::ws::WsHub>,
}
struct Connection {
    profile: OwnerId,
    epoch: u64,
    peer: Option<wire::Peer>,
    lease: Option<Lease>,
}
struct Lease {
    nonce: OpId,
    stream: OpId,
    serial: u64,
    observation: u64,
    expires_at_ms: u64,
    completed: VecDeque<StrokeId>,
}

impl Presence {
    pub(crate) fn with_hub(ws_hub: Arc<crate::ws::WsHub>) -> Self {
        Self { connections: BTreeMap::new(), ws_hub }
    }
    pub(super) fn remove_canvas(&mut self, canvas: CanvasId) {
        self.connections.retain(|(scope, _), _| *scope != canvas);
        self.ws_hub.remove_http_canvas(canvas);
    }
    pub(super) fn remove_member(&mut self, canvas: CanvasId, profile: OwnerId) {
        self.connections.retain(|(scope, _), connection| *scope != canvas || connection.profile != profile);
        self.ws_hub.remove_http_member(canvas, profile);
    }
    pub(crate) fn remove_profile(&mut self, profile: OwnerId) {
        self.connections.retain(|_, connection| connection.profile != profile);
    }
    pub(crate) fn clear(&mut self) {
        self.connections.clear();
    }
    pub(crate) fn remove_device(&mut self, device: &str) {
        self.connections.retain(|(_, id), _| id.as_str() != device);
        self.ws_hub.kick_device_str(device);
    }
    pub(super) fn committed(&mut self, operation: &WorldOp) {
        self.ws_hub.record_committed_stroke(operation);
        let (Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. }) = &operation.action else { return };
        for ((canvas, device), connection) in &mut self.connections {
            if *canvas != operation.canvas {
                continue;
            }
            let matching = connection.peer.as_ref().is_some_and(|peer| peer.stroke.as_ref().is_some_and(|style| style.id == stroke.id));
            if (*device == operation.device || matching)
                && let Some(lease) = &mut connection.lease
                && !lease.completed.contains(&stroke.id)
            {
                if lease.completed.len() >= MAX_COMPLETED {
                    lease.completed.pop_front();
                }
                lease.completed.push_back(stroke.id);
            }
        }
    }
    fn prune(&mut self, now: u64) {
        self.connections.retain(|_, connection| {
            if connection.peer.as_ref().is_some_and(|peer| peer.expires_at_ms <= now) {
                connection.peer = None;
            }
            if connection.lease.as_ref().is_some_and(|lease| lease.expires_at_ms <= now) {
                connection.lease = None;
            }
            connection.peer.is_some() || connection.lease.is_some()
        });
    }
    fn capacity(&self, key: Key, limits: Limits) -> Result<()> {
        if !self.connections.contains_key(&key) && self.connections.len() >= limits.presence_connections as usize {
            return Err(Domain::Limit("concurrent presence connections").into());
        }
        Ok(())
    }
    fn lease(&self, key: Key, profile: OwnerId, epoch: u64, stream: OpId, now: u64) -> Result<&Lease> {
        self.connections
            .get(&key)
            .filter(|connection| connection.profile == profile && connection.epoch == epoch)
            .and_then(|connection| connection.lease.as_ref())
            .filter(|lease| lease.stream == stream && lease.expires_at_ms > now)
            .ok_or(Error::PresenceStream)
    }
}

fn random_stream() -> Result<OpId> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| Error::Storage)?;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    OpId::new(&hex).map_err(|_| Error::Storage)
}
fn peer(profile: OwnerId, device: DeviceId, action: &Action, now: u64) -> Result<wire::Peer> {
    let (Action::Presence { canvas, camera, preview, cursor, stroke, active_layer, .. }
    | Action::PresenceUpdate { canvas, camera, preview, cursor, stroke, active_layer, .. }) = action
    else {
        return Err(Error::Invalid("presence sample"));
    };
    if usize::from(*active_layer) >= photocraft_scene::LAYER_COUNT {
        return Err(Error::Invalid("presence active layer"));
    }
    if camera.canvas != *canvas || preview.len() > wire::MAX_PREVIEW_POINTS || preview.iter().flatten().any(|n| !n.is_finite() || n.abs() > 8192.0) {
        return Err(Error::Invalid("canvas presence"));
    }
    photocraft_scene::coordinates::center(camera).map_err(|_| Error::Invalid("presence camera"))?;
    if let Some(cursor) = cursor {
        photocraft_scene::coordinates::validate_point(*cursor).map_err(|_| Error::Invalid("presence cursor"))?;
    }
    if let Some(style) = stroke {
        let candidate = photocraft_scene::Stroke {
            id: style.id,
            canvas: *canvas,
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
    Ok(wire::Peer {
        profile,
        device,
        camera: camera.clone(),
        preview: preview.clone(),
        cursor: *cursor,
        stroke: stroke.clone(),
        expires_at_ms: now.saturating_add(PEER_TTL_MS),
        active_layer: *active_layer,
    })
}

impl Store {
    pub(super) fn world_presence_request(&mut self, profile: OwnerId, device: DeviceId, action: &Action, now: u64, limits: Limits) -> Result<Response> {
        let canvas = match action {
            Action::Presence { canvas, .. }
            | Action::Peers { canvas }
            | Action::PresenceOpen { canvas, .. }
            | Action::PresenceUpdate { canvas, .. }
            | Action::PresenceRead { canvas, .. } => *canvas,
            _ => return Err(Error::Invalid("presence action")),
        };
        // Authentication already checked the device. Current membership/epoch precedes all
        // transient mutation and stream errors, including expired or guessed stream tokens.
        let epoch = self.ws_hub.cached_canvas_grant(&self.db, canvas, profile)?;
        if let Action::Presence { epoch: requested, .. } | Action::PresenceOpen { epoch: requested, .. } | Action::PresenceUpdate { epoch: requested, .. } =
            action
            && *requested != epoch
        {
            return Err(Domain::Unauthorized.into());
        }
        let key = (canvas, device);
        match action {
            Action::PresenceOpen { nonce, .. } => {
                if let Some(lease) = self
                    .world_presence
                    .connections
                    .get(&key)
                    .filter(|entry| entry.profile == profile && entry.epoch == epoch)
                    .and_then(|entry| entry.lease.as_ref())
                    .filter(|lease| lease.expires_at_ms > now && lease.nonce == *nonce)
                {
                    return Ok(Response::PresenceReady { canvas, epoch, nonce: *nonce, stream: lease.stream });
                }
                let stream = random_stream()?;
                self.world_presence.prune(now);
                self.world_presence.capacity(key, limits)?;
                self.world_presence.connections.insert(
                    key,
                    Connection {
                        profile,
                        epoch,
                        peer: None,
                        lease: Some(Lease {
                            nonce: *nonce,
                            stream,
                            serial: 0,
                            observation: 0,
                            expires_at_ms: now.saturating_add(LEASE_TTL_MS),
                            completed: VecDeque::new(),
                        }),
                    },
                );
                Ok(Response::PresenceReady { canvas, epoch, nonce: *nonce, stream })
            }
            Action::PresenceUpdate { stream, serial, .. } => {
                let lease = self.world_presence.lease(key, profile, epoch, *stream, now)?;
                if *serial == 0 {
                    return Err(Error::Invalid("presence serial must be positive"));
                }
                let observation = lease.observation.checked_add(1).ok_or(Error::PresenceStream)?;
                let newer = *serial > lease.serial;
                let mut sample = peer(profile, device, action, now)?;
                if sample.stroke.as_ref().is_some_and(|style| lease.completed.contains(&style.id)) {
                    sample.stroke = None;
                    sample.preview.clear();
                }
                self.world_presence.prune(now);
                if newer {
                    let connection = self.world_presence.connections.get_mut(&key).ok_or(Error::PresenceStream)?;
                    let lease = connection.lease.as_mut().ok_or(Error::PresenceStream)?;
                    lease.serial = *serial;
                    lease.expires_at_ms = now.saturating_add(LEASE_TTL_MS);
                    connection.peer = Some(sample.clone());
                    self.ws_hub.set_http_peer_and_fanout(canvas, device, profile, epoch, sample, now);
                }
                self.presence_snapshot(key, *stream, observation, now)
            }
            Action::PresenceRead { stream, .. } => {
                let observation = self.world_presence.lease(key, profile, epoch, *stream, now)?.observation.checked_add(1).ok_or(Error::PresenceStream)?;
                self.world_presence.prune(now);
                self.presence_snapshot(key, *stream, observation, now)
            }
            Action::Presence { .. } => {
                let sample = peer(profile, device, action, now)?;
                if self.world_presence.connections.get(&key).and_then(|entry| entry.lease.as_ref()).is_some_and(|lease| lease.expires_at_ms > now) {
                    return Err(Error::PresenceStream);
                }
                self.world_presence.prune(now);
                self.world_presence.capacity(key, limits)?;
                self.world_presence.connections.insert(key, Connection { profile, epoch, peer: Some(sample.clone()), lease: None });
                self.ws_hub.set_http_peer_and_fanout(canvas, device, profile, epoch, sample, now);
                Ok(Response::Peers { peers: self.presence_peers(canvas, now)? })
            }
            Action::Peers { .. } => {
                self.world_presence.prune(now);
                Ok(Response::Peers { peers: self.presence_peers(canvas, now)? })
            }
            _ => Err(Error::Invalid("presence action")),
        }
    }
    fn presence_peers(&self, canvas: CanvasId, now: u64) -> Result<Vec<wire::Peer>> {
        match self.ws_hub.ensure_canvas_cached(&self.db, canvas) {
            Ok(()) => {}
            Err(Error::Domain(Domain::Unauthorized)) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        }
        let mut by_device: HashMap<DeviceId, wire::Peer> = HashMap::new();
        for ((scope, device), connection) in &self.world_presence.connections {
            if *scope != canvas {
                continue;
            }
            let Some(peer) = connection.peer.as_ref().filter(|peer| peer.expires_at_ms > now) else { continue };
            if !self.ws_hub.is_device_active_cached(&self.db, *device, connection.profile)? {
                continue;
            }
            if self.ws_hub.cached_canvas_member_epoch(canvas, connection.profile) == Some(connection.epoch) {
                by_device.insert(*device, peer.clone());
            }
        }
        for ws_peer in self.ws_hub.active_ws_peers(canvas, now) {
            match by_device.get(&ws_peer.device) {
                Some(existing) if existing.expires_at_ms >= ws_peer.expires_at_ms => {}
                _ => {
                    by_device.insert(ws_peer.device, ws_peer);
                }
            }
        }
        let mut peers: Vec<wire::Peer> = by_device.into_values().collect();
        peers.sort_by(|a, b| a.profile.cmp(&b.profile).then_with(|| a.device.cmp(&b.device)));
        Ok(peers)
    }
    fn presence_snapshot(&mut self, key: Key, stream: OpId, observation: u64, now: u64) -> Result<Response> {
        let peers = self.presence_peers(key.0, now)?;
        let lease = self.world_presence.connections.get_mut(&key).and_then(|entry| entry.lease.as_mut()).ok_or(Error::PresenceStream)?;
        lease.observation = observation;
        Ok(Response::PresenceSnapshot { canvas: key.0, stream, observation, peers })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_party::{
        DeviceId as PartyDevice, Participant, ParticipantId, RequestId,
        protocol::{Operation, RpcRequest},
    };
    use photocraft_scene::{Srgba, coordinates};

    fn fixture() -> (tempfile::TempDir, Store, String, OwnerId, DeviceId, CanvasId) {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::open(root.path().join("service.db"), Default::default(), 0).unwrap();
        let profile = OwnerId::new(&format!("{:032x}", 1)).unwrap();
        let device = DeviceId::new(&format!("{:032x}", 2)).unwrap();
        let canvas = CanvasId::new(&format!("{:032x}", 3)).unwrap();
        let token = format!("{:064x}", 1000);
        store
            .execute(
                None,
                &RpcRequest {
                    protocol_version: photocraft_party::protocol::PROTOCOL_VERSION,
                    request_id: RequestId::new(profile.as_str()).unwrap(),
                    operation: Operation::Pair {
                        participant: Participant {
                            id: ParticipantId::new(profile.as_str()).unwrap(),
                            device: PartyDevice::new(device.as_str()).unwrap(),
                            display_name: "Synthetic".into(),
                        },
                        credential: token.clone(),
                    },
                },
                100,
            )
            .unwrap();
        store
            .world_execute(&token, &wire::Request { version: wire::VERSION, action: Action::Create { canvas, name: "Bounded presence".into() } }, 100)
            .unwrap();
        (root, store, token, profile, device, canvas)
    }

    #[test]
    fn observation_exhaustion_does_not_wrap_or_mutate_a_sample_and_fresh_nonce_recovers() {
        let (_root, mut store, token, profile, device, canvas) = fixture();
        let nonce = OpId::new(&format!("{:032x}", 4)).unwrap();
        let ready = store.world_presence_request(profile, device, &Action::PresenceOpen { canvas, epoch: 1, nonce }, 100, Limits::default()).unwrap();
        let Response::PresenceReady { stream, .. } = ready else { panic!() };
        store.world_presence.connections.get_mut(&(canvas, device)).unwrap().lease.as_mut().unwrap().observation = u64::MAX;
        let action = Action::PresenceUpdate {
            canvas,
            epoch: 1,
            stream,
            serial: u64::MAX,
            camera: coordinates::home(canvas),
            preview: vec![],
            cursor: None,
            stroke: None,
            active_layer: 0,
        };
        assert!(matches!(store.world_execute(&token, &wire::Request { version: wire::VERSION, action }, 101), Err(Error::PresenceStream)));
        let connection = &store.world_presence.connections[&(canvas, device)];
        assert!(connection.peer.is_none());
        assert_eq!(connection.lease.as_ref().unwrap().serial, 0);
        let next = OpId::new(&format!("{:032x}", 5)).unwrap();
        let Response::PresenceReady { stream: fresh, .. } =
            store.world_presence_request(profile, device, &Action::PresenceOpen { canvas, epoch: 1, nonce: next }, 102, Limits::default()).unwrap()
        else {
            panic!()
        };
        assert_ne!(fresh, stream);
    }

    #[test]
    fn aggregate_snapshot_byte_limit_is_explicit_and_authorization_still_precedes_it() {
        let (_root, mut store, token, profile, device, canvas) = fixture();
        // Populate 512 valid device-bound samples directly so the regression exercises the
        // aggregate response bound without hundreds of unrelated durable setup requests.
        let tx = store.db.transaction().unwrap();
        for n in 10..522 {
            tx.execute(
                "INSERT INTO identity_devices(device,profile,verifier) VALUES (?1,?2,?3)",
                rusqlite::params![format!("{n:032x}"), profile.as_str(), format!("{n:064x}")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        for n in 10..522 {
            let other = DeviceId::new(&format!("{n:032x}")).unwrap();
            let action = Action::Presence {
                canvas,
                epoch: 1,
                camera: coordinates::home(canvas),
                preview: vec![[8191.123456789012, -8191.123456789012]; wire::MAX_PREVIEW_POINTS],
                cursor: None,
                stroke: Some(wire::PreviewStyle {
                    id: StrokeId::new(&format!("{n:032x}")).unwrap(),
                    anchor: Default::default(),
                    width: 1.,
                    color: Srgba { rgba: [0., 0., 0., 1.] },
                    erase: false,
                    brush: None,
                    samples: None,
                    layer: 0,
                    preserve_alpha: false,
                }),
                active_layer: 0,
            };
            let sample = peer(profile, other, &action, 100).unwrap();
            store.world_presence.connections.insert((canvas, other), Connection { profile, epoch: 1, peer: Some(sample), lease: None });
        }
        let nonce = OpId::new(&format!("{:032x}", 4)).unwrap();
        let Response::PresenceReady { stream, .. } = store
            .world_presence_request(
                profile,
                device,
                &Action::PresenceOpen { canvas, epoch: 1, nonce },
                100,
                Limits { presence_connections: 1024, ..Limits::default() },
            )
            .unwrap()
        else {
            panic!()
        };
        for action in [Action::Peers { canvas }, Action::PresenceRead { canvas, stream }] {
            assert!(matches!(store.world_execute(&token, &wire::Request { version: wire::VERSION, action }, 101), Err(Error::Domain(Domain::Limit(_)))));
        }
        assert!(matches!(
            store.world_execute(&format!("{:064x}", 9999), &wire::Request { version: wire::VERSION, action: Action::Peers { canvas } }, 101),
            Err(Error::Session)
        ));
        let Response::Canvas { info } = store.world_execute(&token, &wire::Request { version: wire::VERSION, action: Action::Info { canvas } }, 101).unwrap()
        else {
            panic!()
        };
        assert_eq!(info.revision, 0);
    }

    #[test]
    fn committed_retains_peer_stroke_preview_and_rotates_fifo_without_dropping_connection() {
        let (_root, mut store, token, profile, device, canvas) = fixture();
        let nonce = OpId::new(&format!("{:032x}", 4)).unwrap();
        let Response::PresenceReady { stream, .. } =
            store.world_presence_request(profile, device, &Action::PresenceOpen { canvas, epoch: 1, nonce }, 100, Limits::default()).unwrap()
        else {
            panic!()
        };
        let first_stroke = StrokeId::new(&format!("{:032x}", 500)).unwrap();
        let update = Action::PresenceUpdate {
            canvas,
            epoch: 1,
            stream,
            serial: 1,
            camera: coordinates::home(canvas),
            preview: vec![[1.0, 2.0], [3.0, 4.0]],
            cursor: Some(Default::default()),
            stroke: Some(wire::PreviewStyle {
                id: first_stroke,
                anchor: Default::default(),
                width: 3.0,
                color: Srgba { rgba: [0., 0., 0., 1.] },
                erase: false,
                brush: None,
                samples: None,
                layer: 0,
                preserve_alpha: false,
            }),
            active_layer: 0,
        };
        store.world_execute(&token, &wire::Request { version: wire::VERSION, action: update }, 101).unwrap();

        let make_op = |seq: u64, stroke_id: StrokeId| WorldOp {
            id: OpId::new(&format!("{:032x}", 10_000 + seq)).unwrap(),
            canvas,
            author: profile,
            device,
            sequence: seq,
            authority_epoch: 1,
            action: Edit::AddStroke {
                stroke: photocraft_scene::Stroke {
                    id: stroke_id,
                    canvas,
                    owner: profile,
                    revision: 0,
                    anchor: Default::default(),
                    points: vec![[1.0, 2.0], [3.0, 4.0]],
                    width: 3.0,
                    color: Srgba { rgba: [0., 0., 0., 1.] },
                    erase: false,
                    brush: None,
                    samples: None,
                    layer: 0,
                    preserve_alpha: false,
                },
            },
        };

        store.world_execute(&token, &wire::Request { version: wire::VERSION, action: Action::Append { operation: make_op(1, first_stroke) } }, 102).unwrap();
        // Peer stroke preview remains visible until TTL or a newer presence update replaces it.
        let Response::PresenceSnapshot { peers, .. } =
            store.world_execute(&token, &wire::Request { version: wire::VERSION, action: Action::PresenceRead { canvas, stream } }, 103).unwrap()
        else {
            panic!()
        };
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].stroke.as_ref().map(|s| s.id), Some(first_stroke));
        assert_eq!(peers[0].preview, vec![[1.0, 2.0], [3.0, 4.0]]);

        // Replaying the committed stroke ID on a newer serial still deduplicates via completed FIFO.
        let replay = Action::PresenceUpdate {
            canvas,
            epoch: 1,
            stream,
            serial: 2,
            camera: coordinates::home(canvas),
            preview: vec![[1.0, 2.0]],
            cursor: Some(Default::default()),
            stroke: Some(wire::PreviewStyle {
                id: first_stroke,
                anchor: Default::default(),
                width: 3.0,
                color: Srgba { rgba: [0., 0., 0., 1.] },
                erase: false,
                brush: None,
                samples: None,
                layer: 0,
                preserve_alpha: false,
            }),
            active_layer: 0,
        };
        let Response::PresenceSnapshot { peers, .. } = store.world_execute(&token, &wire::Request { version: wire::VERSION, action: replay }, 104).unwrap()
        else {
            panic!()
        };
        assert!(peers[0].stroke.is_none());

        // Committing > MAX_COMPLETED (128) strokes must rotate FIFO without dropping the connection.
        for seq in 2..=140_u64 {
            let sid = StrokeId::new(&format!("{:032x}", 500 + seq)).unwrap();
            store.world_execute(&token, &wire::Request { version: wire::VERSION, action: Action::Append { operation: make_op(seq, sid) } }, 105 + seq).unwrap();
        }
        let next_stroke = StrokeId::new(&format!("{:032x}", 999)).unwrap();
        let after = Action::PresenceUpdate {
            canvas,
            epoch: 1,
            stream,
            serial: 3,
            camera: coordinates::home(canvas),
            preview: vec![[5.0, 6.0]],
            cursor: Some(Default::default()),
            stroke: Some(wire::PreviewStyle {
                id: next_stroke,
                anchor: Default::default(),
                width: 3.0,
                color: Srgba { rgba: [0., 0., 0., 1.] },
                erase: false,
                brush: None,
                samples: None,
                layer: 0,
                preserve_alpha: false,
            }),
            active_layer: 0,
        };
        let Response::PresenceSnapshot { peers, .. } = store.world_execute(&token, &wire::Request { version: wire::VERSION, action: after }, 300).unwrap()
        else {
            panic!()
        };
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].stroke.as_ref().map(|s| s.id), Some(next_stroke));
    }

    #[test]
    fn presence_peers_eliminates_per_peer_sqlite_queries_after_cache_warmup() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::open(root.path().join("service.db"), Default::default(), 0).unwrap();
        let canvas = CanvasId::new(&format!("{:032x}", 50)).unwrap();
        let mut tokens = Vec::new();
        for n in 1..=16_u16 {
            let profile = OwnerId::new(&format!("{n:032x}")).unwrap();
            let device = DeviceId::new(&format!("{:032x}", 1000 + n)).unwrap();
            let tok = format!("{:064x}", 2000 + n);
            store
                .execute(
                    None,
                    &RpcRequest {
                        protocol_version: photocraft_party::protocol::PROTOCOL_VERSION,
                        request_id: RequestId::new(&format!("{:032x}", 3000 + n)).unwrap(),
                        operation: Operation::Pair {
                            participant: Participant {
                                id: ParticipantId::new(profile.as_str()).unwrap(),
                                device: PartyDevice::new(device.as_str()).unwrap(),
                                display_name: format!("Peer {n}"),
                            },
                            credential: tok.clone(),
                        },
                    },
                    100,
                )
                .unwrap();
            tokens.push((profile, device, tok));
        }
        store
            .world_execute(&tokens[0].2, &wire::Request { version: wire::VERSION, action: Action::Create { canvas, name: "Cached presence".into() } }, 100)
            .unwrap();
        for (idx, (profile, _, _)) in tokens.iter().enumerate().skip(1) {
            let inv_id = OpId::new(&format!("{:032x}", 4000 + idx)).unwrap();
            let sec = format!("{:064x}", 5000 + idx);
            store
                .world_execute(
                    &tokens[0].2,
                    &wire::Request {
                        version: wire::VERSION,
                        action: Action::Invite { canvas, id: inv_id, recipient: *profile, secret: sec.clone(), expires_at_ms: 100_000 },
                    },
                    100,
                )
                .unwrap();
            store
                .world_execute(&tokens[idx].2, &wire::Request { version: wire::VERSION, action: Action::Accept { canvas, id: inv_id, secret: sec } }, 100)
                .unwrap();
        }
        // First presence tick warms canvas & device caches.
        for (idx, (_, _, tok)) in tokens.iter().enumerate() {
            let action = Action::Presence { canvas, epoch: 1, camera: coordinates::home(canvas), preview: vec![], cursor: None, stroke: None, active_layer: 0 };
            store.world_execute(tok, &wire::Request { version: wire::VERSION, action }, 200 + idx as u64).unwrap();
        }
        let misses_after_warmup = store.ws_hub.cache_miss_queries();
        // Subsequent ticks across all 16 peers must execute ZERO per-peer SQLite queries.
        for tick in 0..10_u64 {
            for (_, _, tok) in &tokens {
                let action =
                    Action::Presence { canvas, epoch: 1, camera: coordinates::home(canvas), preview: vec![], cursor: None, stroke: None, active_layer: 0 };
                let Response::Peers { peers } = store.world_execute(tok, &wire::Request { version: wire::VERSION, action }, 300 + tick).unwrap() else {
                    panic!("peers")
                };
                assert_eq!(peers.len(), 16);
            }
        }
        assert_eq!(store.ws_hub.cache_miss_queries(), misses_after_warmup);
        // Removing a member invalidates cleanly in memory without per-peer SQLite queries for remaining peers.
        store.world_execute(&tokens[0].2, &wire::Request { version: wire::VERSION, action: Action::Remove { canvas, member: tokens[15].0 } }, 400).unwrap();
        let Response::Peers { peers } =
            store.world_execute(&tokens[0].2, &wire::Request { version: wire::VERSION, action: Action::Peers { canvas } }, 401).unwrap()
        else {
            panic!("peers")
        };
        assert_eq!(peers.len(), 15);
        assert!(!peers.iter().any(|p| p.profile == tokens[15].0));
        assert_eq!(store.ws_hub.cache_miss_queries(), misses_after_warmup);
    }
}
