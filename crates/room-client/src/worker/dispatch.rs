#[cfg(test)]
use super::ROOM_HTTP_POLL_FALLBACK;
use super::fence::AuthFence;
use super::{ClientCommand, ClientOptions};
use crate::store::random_hex;
use crate::{Error, Invitation, Outbox, Result, Transport};
use photocraft_party::contracts::{MAX_ASSET_BYTES, MAX_PROJECT_BYTES};
use photocraft_party::protocol::{CHUNK_BYTES, Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse};
use photocraft_party::room::Action;
use photocraft_party::{AssetHash, GameId, ProjectId, RequestId, RoomId, Submission};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn room_and_revision(store: &Outbox) -> Result<(RoomId, u64)> {
    let status = store.status();
    if status.pending > 0 {
        return Err(Error::Busy);
    }
    status.room.map(|room| (room.id, room.revision)).ok_or_else(|| Error::Invalid("Create or join a room first".into()))
}

pub(super) fn handle(store: &mut Outbox, command: ClientCommand) -> Result<()> {
    match command {
        ClientCommand::SignIn { .. }
        | ClientCommand::LocalRegister { .. }
        | ClientCommand::LocalSignIn { .. }
        | ClientCommand::LocalResetPassword { .. }
        | ClientCommand::CheckAuthConfig { .. }
        | ClientCommand::Relocate { .. }
        | ClientCommand::CompleteRelocation { .. }
        | ClientCommand::CancelSignIn
        | ClientCommand::SignOut
        | ClientCommand::SelectAccount { .. } => Err(Error::Invalid("Account actions require the native sign-in worker".into())),
        ClientCommand::WorldAccess => Err(Error::Invalid("Credential handoff requires the native account worker".into())),
        ClientCommand::Connect { endpoint, display_name } => store.configure(&endpoint, &display_name),
        ClientCommand::Create { mode, timer_ms } => {
            mode.validate().map_err(|e| Error::Invalid(e.to_string()))?;
            if store.status().pending > 0 {
                return Err(Error::Busy);
            }
            store.enqueue(Operation::Create { mode, timer_ms })?;
            store.resume_for_room_action()
        }
        ClientCommand::Join { room, invitation } => {
            if store.status().pending > 0 {
                return Err(Error::Busy);
            }
            store.enqueue(Operation::Join { room, invitation })?;
            store.resume_for_room_action()
        }
        ClientCommand::Invite { expires_in_ms, uses } => {
            let (room, _) = room_and_revision(store)?;
            store.enqueue(Operation::Invite { room, secret: random_hex(32)?, expires_in_ms, uses }).map(|_| ())
        }
        ClientCommand::Revoke { invitation_id } => {
            let (room, _) = room_and_revision(store)?;
            store.enqueue(Operation::RevokeInvite { room, invitation_id }).map(|_| ())
        }
        ClientCommand::Action(action) => {
            let is_leave = matches!(action.as_ref(), Action::Leave);
            let (room, expected_revision) = room_and_revision(store)?;
            store.enqueue(Operation::Apply { room, expected_revision, action })?;
            if is_leave {
                store.resume_for_room_action()?;
            }
            Ok(())
        }
        ClientCommand::Start => start(store),
        ClientCommand::Submit { submission, assets, local_revision, freeze } => submit(store, *submission, assets, local_revision, freeze),
        ClientCommand::Enqueue(operation) => store.enqueue(operation).map(|_| ()),
        ClientCommand::Disconnect => {
            let status = store.status();
            if let Some(room) = status.room {
                store.enqueue(Operation::Disconnect { room: room.id })?;
            }
            // Stop heartbeats immediately, even if the endpoint is unavailable. Pending
            // disconnect is retained for the next explicit reconnect.
            store.stop_polling()
        }
        ClientCommand::Retry => store.retry(),
        ClientCommand::RetainRejected => store.retain_rejected(),
        ClientCommand::DismissRemovedNotice => store.dismiss_removed_notice(),
        ClientCommand::PinFreeze(pin) => store.pin_freeze(pin),
        ClientCommand::SaveNote(note) => store.save_note(note),
        ClientCommand::SaveReveal(position) => store.save_reveal_position(position),
        ClientCommand::Notes => Err(Error::Invalid("Notes require an authenticated service request".into())),
        ClientCommand::History { .. } | ClientCommand::DownloadGame { .. } | ClientCommand::CancelDownload | ClientCommand::GameNotes { .. } => {
            Err(Error::Invalid("Gallery downloads require an authenticated service request".into()))
        }
        ClientCommand::ImageAck { .. } => Ok(()),
    }
}

fn start(store: &mut Outbox) -> Result<()> {
    let (room, expected_revision) = room_and_revision(store)?;
    let view = store.status().room.ok_or_else(|| Error::Invalid("Room is unavailable".into()))?;
    let rounds = view.mode.rounds(view.members.len()).map_err(|e| Error::Invalid(e.to_string()))?;
    let count = usize::from(rounds).saturating_mul(view.members.len());
    if count > photocraft_party::MAX_ASSIGNMENTS {
        return Err(Error::Invalid("Room assignment limit exceeded".into()));
    }
    let projects = (0..count).map(|_| ProjectId::new(&random_hex(16)?).map_err(|e| Error::Invalid(e.to_string()))).collect::<Result<Vec<_>>>()?;
    let game = GameId::new(&random_hex(16)?).map_err(|e| Error::Invalid(e.to_string()))?;
    store.enqueue(Operation::Apply { room, expected_revision, action: Box::new(Action::Start { game, projects }) }).map(|_| ())
}

pub(super) fn submit(store: &mut Outbox, submission: Submission, assets: Vec<Vec<u8>>, local_revision: u64, freeze: bool) -> Result<()> {
    submission.validate().map_err(|e| Error::Invalid(e.to_string()))?;
    if local_revision == 0 || submission.revision > local_revision {
        return Err(Error::Invalid("Submission replay steps cannot exceed the durable local revision".into()));
    }
    let (room, expected_revision) = room_and_revision(store)?;
    let status = store.status();
    let view = status.room.ok_or_else(|| Error::Invalid("Room is unavailable".into()))?;
    submission.resolved_extent(view.mode).map_err(|e| Error::Invalid(e.to_string()))?;
    let assignment = view.assignment.as_ref().ok_or_else(|| Error::Invalid("No assignment is available".into()))?;
    if status.profile.as_ref().map(|p| p.id) != Some(submission.author)
        || assignment.assignment.id != submission.assignment
        || assignment.assignment.project != submission.project
        || assignment.submitted
    {
        return Err(Error::Invalid("Submission must use the current player's durable assigned project".into()));
    }
    if status.freeze_pin.as_ref().is_some_and(|pin| {
        pin.room == room
            && pin.epoch == view.epoch
            && pin.assignment == submission.assignment
            && pin.project == submission.project
            && pin.revision != local_revision
    }) {
        return Err(Error::Invalid("This deadline already pinned a different acknowledged revision; submit the first pinned revision".into()));
    }
    let total = assets.iter().map(|bytes| bytes.len() as u64).fold(0u64, u64::saturating_add);
    let max_objects = photocraft_party::MAX_ASSETS
        .saturating_add(usize::from(submission.guide.is_some()))
        .saturating_add(usize::from(submission.background.is_some()))
        .saturating_add(usize::from(submission.foreground.is_some()));
    if total > MAX_PROJECT_BYTES || assets.len() > max_objects {
        return Err(Error::Invalid("Submission asset budget exceeded; the local draft is retained".into()));
    }
    let mut operations = Vec::new();
    if freeze {
        operations.push(Operation::Apply {
            room,
            expected_revision,
            action: Box::new(Action::FreezeReport { epoch: view.epoch, submission: submission.clone() }),
        });
    }
    for bytes in assets {
        if bytes.is_empty() || bytes.len() as u64 > MAX_ASSET_BYTES {
            return Err(Error::Invalid("Submission object must be 1 byte through 64 MiB".into()));
        }
        let hash = AssetHash::new(&format!("{:x}", Sha256::digest(&bytes))).map_err(|e| Error::Invalid(e.to_string()))?;
        let total = bytes.len() as u64;
        for (index, chunk) in bytes.chunks(CHUNK_BYTES).enumerate() {
            let offset = index.saturating_mul(CHUNK_BYTES) as u64;
            operations.push(Operation::Upload { room, hash, total, offset, bytes: chunk.to_vec(), finish: offset.saturating_add(chunk.len() as u64) == total });
            if operations.len() > 8190 {
                return Err(Error::Busy);
            }
        }
    }
    operations.push(Operation::Apply {
        room,
        expected_revision: expected_revision.saturating_add(u64::from(freeze)),
        action: Box::new(Action::Submit { epoch: view.epoch, submission }),
    });
    store.enqueue_batch(operations).map(|_| ())
}

#[derive(Default)]
pub(super) struct RoomWsState {
    pub(super) client: Option<crate::world_ws::WsClient>,
    scope: Option<(u64, String)>,
    kicked_room: Option<(photocraft_scene::world_protocol::RoomId, u64)>,
    stopped: bool,
}

impl RoomWsState {
    pub(super) fn clear(&mut self, reset_stopped: bool) {
        self.client = None;
        self.scope = None;
        if reset_stopped {
            self.kicked_room = None;
            self.stopped = false;
        }
    }

    pub(super) fn is_subscribed(&self, store: &Outbox, fence: &AuthFence, ticket: u64) -> bool {
        if fence.paused() || !fence.allowed(ticket) || !store.active() {
            return false;
        }
        let status = store.status();
        if !status.paired {
            return false;
        }
        let Some(room) = status.room.as_ref() else {
            return false;
        };
        let Some(id) = photocraft_scene::world_protocol::RoomId::new(room.id.as_str()).ok() else {
            return false;
        };
        self.client.as_ref().is_some_and(|client| client.is_room_subscribed(id, room.epoch))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync_and_poll(
        &mut self,
        store: &Outbox,
        options: &ClientOptions,
        fence: &Arc<AuthFence>,
        ticket: u64,
        room_http_polls: u32,
        last_poll: &Instant,
        force_poll: &mut bool,
        next_network: &mut Instant,
    ) -> bool {
        if fence.paused() || !fence.allowed(ticket) || !store.active() {
            self.clear(false);
            return false;
        }
        let status = store.status();
        if !status.paired || status.room.is_none() {
            self.clear(false);
            self.kicked_room = None;
            return false;
        }
        let Some(endpoint) = status.endpoint.as_ref() else {
            self.clear(false);
            return false;
        };
        if self.scope.as_ref().is_some_and(|(t, ep)| *t != (ticket >> 1) || ep != endpoint) {
            self.clear(true);
        }
        let desired = status.room.as_ref().and_then(|room| photocraft_scene::world_protocol::RoomId::new(room.id.as_str()).ok().map(|id| (id, room.epoch)));
        if self.kicked_room.is_some() && self.kicked_room != desired {
            self.kicked_room = None;
        }
        if self.client.is_none()
            && !self.stopped
            && self.kicked_room != desired
            && status.pending == 0
            && !status.blocked
            && room_http_polls >= 2
            && last_poll.elapsed() >= Duration::from_millis(200)
            && let Ok(credential) = store.credential()
        {
            let cfg = crate::world_ws::WsConnectConfig {
                endpoint: endpoint.clone(),
                credential,
                trusted_certificate_pem: options.trusted_certificate_pem.clone(),
                auth: crate::world_ws::WsAuth { fence: Arc::clone(fence), ticket, parent: None },
                on_wake: Arc::new(|| {}),
                keepalive_interval: crate::world_ws::KEEPALIVE_INTERVAL,
                read_idle_timeout: crate::world_ws::READ_IDLE_TIMEOUT,
            };
            match crate::world_ws::WsClient::start(cfg) {
                Ok(client) => {
                    self.client = Some(client);
                    self.scope = Some((ticket >> 1, endpoint.clone()));
                }
                Err(_) => {
                    self.stopped = true;
                }
            }
        }
        let mut events = Vec::new();
        if let Some(client) = &self.client {
            client.set_room(desired);
            while let Some(ev) = client.poll() {
                events.push(ev);
            }
        }
        for ev in events {
            if !self.apply_ws_event(&status, ev, force_poll, next_network) {
                return false;
            }
        }
        self.client.as_ref().is_some_and(|client| desired.is_some_and(|(id, epoch)| client.is_room_subscribed(id, epoch)))
    }

    pub(super) fn apply_ws_event(
        &mut self,
        status: &crate::ClientStatus,
        ev: crate::world_ws::WsEvent,
        force_poll: &mut bool,
        next_network: &mut Instant,
    ) -> bool {
        match ev {
            crate::world_ws::WsEvent::SubscribedRoom { room, epoch, revision } | crate::world_ws::WsEvent::RoomRevision { room, revision, epoch }
                if status.room.as_ref().is_some_and(|r| r.id.as_str() == room.as_str() && (r.revision < revision || r.epoch != epoch)) =>
            {
                *force_poll = true;
                *next_network = Instant::now();
            }
            crate::world_ws::WsEvent::SubscribedRoom { .. } | crate::world_ws::WsEvent::RoomRevision { .. } => {}
            crate::world_ws::WsEvent::Kicked { room, .. } => {
                self.clear(false);
                if let Some(kicked_id) = room {
                    let kicked_epoch = status.room.as_ref().filter(|r| r.id.as_str() == kicked_id.as_str()).map_or(0, |r| r.epoch);
                    self.kicked_room = Some((kicked_id, kicked_epoch));
                    if status.room.as_ref().is_some_and(|r| r.id.as_str() == kicked_id.as_str()) {
                        *force_poll = true;
                        *next_network = Instant::now();
                    }
                } else {
                    self.stopped = true;
                    *force_poll = true;
                    *next_network = Instant::now();
                }
                return false;
            }
            crate::world_ws::WsEvent::Fatal { .. } => {
                self.clear(false);
                self.stopped = true;
                *next_network = Instant::now();
                return false;
            }
            crate::world_ws::WsEvent::Disconnected => {
                *next_network = Instant::now();
            }
            _ => {}
        }
        true
    }

    #[cfg(test)]
    pub(super) fn is_stopped_for_test(&self) -> bool {
        self.stopped
    }

    #[cfg(test)]
    pub(super) fn is_kicked_room_for_test(&self, room: RoomId, epoch: u64) -> bool {
        self.kicked_room.is_some_and(|(id, e)| id.as_str() == room.as_str() && e == epoch)
    }
}

#[cfg(test)]
pub(super) fn network_step(store: &mut Outbox, transport: &Transport, last_poll: &mut Instant, fence: &AuthFence) -> Result<Option<Invitation>> {
    let mut force_poll = false;
    let mut polled = false;
    network_step_with_ws(store, transport, last_poll, ROOM_HTTP_POLL_FALLBACK, &mut force_poll, &mut polled, fence)
}

pub(super) fn network_step_with_ws(
    store: &mut Outbox,
    transport: &Transport,
    last_poll: &mut Instant,
    poll_interval: Duration,
    force_poll: &mut bool,
    polled: &mut bool,
    fence: &AuthFence,
) -> Result<Option<Invitation>> {
    if !store.active() {
        return Ok(None);
    }
    let status = store.status();
    let Some(endpoint) = status.endpoint else { return Ok(None) };
    let credential = store.credential()?;
    let should_poll = *force_poll || last_poll.elapsed() >= poll_interval;
    if store.active()
        && status.paired
        && should_poll
        && let Some(room) = status.room.as_ref()
    {
        let request = RpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: RequestId::new(&random_hex(16)?).map_err(|e| Error::Invalid(e.to_string()))?,
            operation: Operation::Poll { room: room.id, after_revision: room.revision },
        };
        match transport.call(&endpoint, &credential, &request) {
            Ok(RpcResponse::Room { view, .. }) if view.id == room.id => {
                let revision = view.revision;
                store.update_poll(*view)?;
                let _ = store.refresh_pending_leave(room.id, revision, false)?;
                *polled = true;
            }
            Ok(_) => return Err(Error::Invalid("Service returned the wrong room view".into())),
            Err(Error::Rejected { code, .. }) if code == "kicked" && store.complete_removed_from_room(room.id)? => {
                *force_poll = false;
                *last_poll = Instant::now();
                *polled = true;
                return Ok(None);
            }
            Err(Error::Rejected { code, .. }) if code == "unauthorized" && store.complete_already_left(room.id)? => {
                *force_poll = false;
                *last_poll = Instant::now();
                *polled = true;
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        *force_poll = false;
        *last_poll = Instant::now();
    }
    store.ensure_transfer_freeze()?;
    if !store.status().blocked
        && let Some(room) = store.status().room.as_ref()
    {
        let _ = store.refresh_pending_leave(room.id, room.revision, false)?;
    }
    if !store.status().blocked
        && let Some(request) = store.next()?
    {
        match transport.call(&endpoint, &credential, &request) {
            Ok(response) => {
                store.acknowledge(&request, &response)?;
                if matches!(response, RpcResponse::Invitation { .. }) {
                    return store.invitation();
                }
            }
            Err(error) => {
                if fence.stopped() {
                    return Err(error);
                }
                if matches!(&error, Error::Rejected { code, .. } if code == "kicked") {
                    match &request.operation {
                        Operation::Join { .. } if store.complete_kicked_join(request.request_id)? => return Ok(None),
                        Operation::Apply { room, .. }
                        | Operation::Upload { room, .. }
                        | Operation::Fetch { room, .. }
                        | Operation::Notes { room, .. }
                        | Operation::Invite { room, .. }
                        | Operation::RevokeInvite { room, .. }
                        | Operation::Poll { room, .. }
                        | Operation::Disconnect { room, .. }
                            if store.complete_removed_from_room(*room)? =>
                        {
                            return Ok(None);
                        }
                        _ => {}
                    }
                }
                if let Operation::Apply { room, action, .. } = &request.operation
                    && matches!(action.as_ref(), Action::Leave)
                    && matches!(&error, Error::Rejected { code, .. } if matches!(code.as_str(), "conflict" | "unauthorized"))
                {
                    let poll = RpcRequest {
                        protocol_version: PROTOCOL_VERSION,
                        request_id: RequestId::new(&random_hex(16)?).map_err(|e| Error::Invalid(e.to_string()))?,
                        operation: Operation::Poll { room: *room, after_revision: 0 },
                    };
                    match transport.call(&endpoint, &credential, &poll) {
                        Ok(RpcResponse::Room { view, .. }) if view.id == *room => {
                            *last_poll = Instant::now();
                            let revision = view.revision;
                            store.update_poll(*view)?;
                            if store.refresh_pending_leave(*room, revision, true)?
                                && let Some(rebound) = store.next()?
                            {
                                match transport.call(&endpoint, &credential, &rebound) {
                                    Ok(response) => {
                                        store.acknowledge(&rebound, &response)?;
                                        return Ok(None);
                                    }
                                    Err(retry_error) => {
                                        if fence.stopped() {
                                            return Err(retry_error);
                                        }
                                        if matches!(&retry_error, Error::Rejected { code, .. } if code == "kicked")
                                            && store.complete_removed_from_room(*room)?
                                        {
                                            return Ok(None);
                                        }
                                        let permanent = !matches!(retry_error, Error::Unavailable)
                                            && !matches!(
                                                &retry_error,
                                                Error::Rejected { code, .. } if matches!(code.as_str(), "busy" | "storage" | "account_changed")
                                            );
                                        store.mark_error(&retry_error, Some(rebound.request_id), permanent)?;
                                        return Err(retry_error);
                                    }
                                }
                            }
                        }
                        Err(Error::Rejected { code, .. }) if code == "kicked" && store.complete_removed_from_room(*room)? => {
                            *last_poll = Instant::now();
                            return Ok(None);
                        }
                        Err(Error::Rejected { code, .. }) if code == "unauthorized" && store.complete_already_left(*room)? => {
                            *last_poll = Instant::now();
                            return Ok(None);
                        }
                        _ => {}
                    }
                }
                let permanent = !matches!(error, Error::Unavailable)
                    && !matches!(&error, Error::Rejected { code, .. } if matches!(code.as_str(), "busy" | "storage"|"account_changed"));
                store.mark_error(&error, Some(request.request_id), permanent)?;
                return Err(error);
            }
        }
    }
    Ok(None)
}
