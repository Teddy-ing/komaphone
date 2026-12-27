use crate::{ClientStatus, CredentialStore, Error, FreezePin, Invitation, Outbox, Result, Transport, WindowsCredentials};
use photocraft_party::protocol::Operation;
use photocraft_party::room::Action;
use photocraft_party::{AssetHash, GameId, Mode, RequestId, RoomId, Submission};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::time::{Duration, Instant};
pub(crate) mod fence;
use fence::{AuthFence, Priority, Stamped};

#[cfg(test)]
mod account_tests;
mod dispatch;
#[cfg(test)]
mod tests;
#[cfg(test)]
use dispatch::network_step;
use dispatch::{RoomWsState, handle, network_step_with_ws};

const ROOM_HTTP_POLL_FALLBACK: Duration = Duration::from_millis(250);
const ROOM_HTTP_POLL_WS_SAFETY_NET: Duration = Duration::from_secs(30);

/// Background requests have no Debug implementation because invitations are capabilities.
pub enum ClientCommand {
    SignIn {
        endpoint: String,
        display_name: String,
        admission: Option<String>,
    },
    LocalRegister {
        endpoint: String,
        username: String,
        password: String,
        display_name: String,
        admission: String,
    },
    LocalSignIn {
        endpoint: String,
        username: String,
        password: String,
    },
    LocalResetPassword {
        endpoint: String,
        username: String,
        reset_token: String,
        new_password: String,
    },
    CheckAuthConfig {
        endpoint: String,
    },
    Relocate {
        endpoint: String,
        display_name: String,
    },
    CompleteRelocation {
        id: RequestId,
    },
    CancelSignIn,
    SignOut,
    SelectAccount {
        slot: Option<String>,
    },
    /// In-process credential handoff; never serialized or exposed through status.
    WorldAccess,
    Connect {
        endpoint: String,
        display_name: String,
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
        expires_in_ms: u64,
        uses: u8,
    },
    Revoke {
        invitation_id: RequestId,
    },
    Action(Box<Action>),
    Start,
    /// Byte objects must include every manifest reference that is not already uploaded.
    /// This API does not turn an unsaved editor document into a durable submission.
    Submit {
        submission: Box<Submission>,
        assets: Vec<Vec<u8>>,
        local_revision: u64,
        freeze: bool,
    },
    /// Explicitly queue one bounded protocol operation for headless integration/automation.
    Enqueue(Operation),
    Disconnect,
    Retry,
    RetainRejected,
    DismissRemovedNotice,
    PinFreeze(FreezePin),
    SaveNote(crate::NoteDraft),
    SaveReveal(crate::RevealPosition),
    Notes,
    History {
        room: RoomId,
        after_revision: u64,
    },
    DownloadGame {
        room: RoomId,
        game: GameId,
        timestamp: String,
    },
    CancelDownload,
    GameNotes {
        room: RoomId,
        game: GameId,
    },
    ImageAck {
        room: RoomId,
        hash: AssetHash,
    },
}

pub enum ClientEvent {
    RelocationReady {
        handled_sequence: u64,
        relocation: crate::AccountRelocation,
        access: crate::world_worker::WorldAccess,
    },
    /// A locally constructed Google authorization URL, never a serialized status field.
    OpenBrowser {
        handled_sequence: u64,
        url: String,
    },
    AuthConfig {
        endpoint: String,
        local_password_enabled: bool,
    },
    WorldAccess {
        handled_sequence: u64,
        access: Option<crate::world_worker::WorldAccess>,
    },
    Status {
        handled_sequence: u64,
        status: Box<ClientStatus>,
    },
    Invitation(Invitation),
    Image {
        room: RoomId,
        asset: photocraft_party::AssetRef,
        bytes: std::sync::Arc<Vec<u8>>,
    },
    Notes {
        room: RoomId,
        game: GameId,
        epoch: u64,
        notes: Vec<(photocraft_party::AssignmentId, String)>,
    },
    MediaError(String),
    History {
        room: RoomId,
        games: Vec<photocraft_party::protocol::ArchivedGameSummary>,
        next_revision: Option<u64>,
    },
    Gallery(Box<photocraft_party::gallery::GalleryBundle>),
    GalleryProgress {
        received: u64,
        total: u64,
        waiting: bool,
    },
    GalleryError(String),
    GalleryNotes {
        game: GameId,
        notes: Vec<(photocraft_party::AssignmentId, String)>,
    },
}

#[derive(Default)]
pub struct ClientOptions {
    pub trusted_certificate_pem: Option<Vec<u8>>,
}

impl ClientOptions {
    /// Optional private CA trust is explicit and bounded; certificate verification stays on.
    pub fn from_environment() -> Result<Self> {
        let Some(path) = crate::env::trusted_cert_path() else { return Ok(Self::default()) };
        Self::with_trusted_certificate_file(std::path::Path::new(&path))
    }
    pub fn with_trusted_certificate_file(path: &std::path::Path) -> Result<Self> {
        use std::io::Read;
        let file = std::fs::File::open(path).map_err(|e| Error::Invalid(format!("Cannot open KOMAPHONE_TRUSTED_CERT: {e}")))?;
        if !file.metadata().map_err(|e| Error::Invalid(e.to_string()))?.is_file() {
            return Err(Error::Invalid("KOMAPHONE_TRUSTED_CERT must be a PEM file".into()));
        }
        let mut bytes = Vec::new();
        file.take(65_537).read_to_end(&mut bytes).map_err(|e| Error::Invalid(format!("Cannot read KOMAPHONE_TRUSTED_CERT: {e}")))?;
        if bytes.is_empty() || bytes.len() > 65_536 {
            return Err(Error::Invalid("KOMAPHONE_TRUSTED_CERT must contain 1â€“65536 bytes".into()));
        }
        let _ = Transport::new(Some(&bytes))?;
        Ok(Self { trusted_certificate_pem: Some(bytes) })
    }
}

pub struct Worker {
    alive: Arc<AtomicBool>,
    tx: SyncSender<CommandEnvelope>,
    rx: Receiver<Stamped<ClientEvent>>,
    sequence: AtomicU64,
    login_cancel: Arc<AtomicBool>,
    canceled_through: Arc<AtomicU64>,
    auth_fence: Arc<AuthFence>,
    priority: Arc<Priority<CommandEnvelope>>,
    completion: Arc<Priority<CommandEnvelope>>,
    signout_requested: Arc<AtomicBool>,
    status: Arc<Priority<Stamped<ClientEvent>>>,
    wakeup: crate::WakeupNotifier,
}
struct RoomControl {
    login_cancel: Arc<AtomicBool>,
    auth_fence: Arc<AuthFence>,
    priority: Arc<Priority<CommandEnvelope>>,
    completion: Arc<Priority<CommandEnvelope>>,
    signout_requested: Arc<AtomicBool>,
    status: Arc<Priority<Stamped<ClientEvent>>>,
    wakeup: crate::WakeupNotifier,
}
struct CommandEnvelope {
    sequence: u64,
    ticket: u64,
    command: ClientCommand,
}
impl Worker {
    pub fn start(database: PathBuf, options: ClientOptions) -> Result<Self> {
        Self::start_with_credentials(database, options, Box::new(WindowsCredentials))
    }
    pub fn start_with_credentials(database: PathBuf, options: ClientOptions, credentials: Box<dyn CredentialStore>) -> Result<Self> {
        let (tx, commands) = mpsc::sync_channel(8);
        let (events, rx) = mpsc::sync_channel(8);
        let login_cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&login_cancel);
        let canceled_through = Arc::new(AtomicU64::new(0));
        let completion = Arc::new(Priority::default());
        let worker_completion = Arc::clone(&completion);
        let auth_fence = Arc::new(AuthFence::default());
        let priority = Arc::new(Priority::default());
        let worker_fence = Arc::clone(&auth_fence);
        let worker_priority = Arc::clone(&priority);
        let signout_requested = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let running = Arc::clone(&alive);
        let status = Arc::new(Priority::default());
        let wakeup = crate::WakeupNotifier::default();
        let exit_wakeup = wakeup.clone();
        let control = RoomControl {
            login_cancel: cancel_worker,
            auth_fence: worker_fence,
            priority: worker_priority,
            completion: worker_completion,
            signout_requested: Arc::clone(&signout_requested),
            status: Arc::clone(&status),
            wakeup: wakeup.clone(),
        };
        std::thread::Builder::new()
            .name("komaphone-rooms".into())
            .spawn(move || {
                run(database, options, credentials, commands, events, control);
                running.store(false, Ordering::Release);
                exit_wakeup.wake();
            })
            .map_err(|e| Error::Storage(format!("Cannot start room worker: {e}")))?;
        Ok(Self {
            tx,
            rx,
            sequence: AtomicU64::new(1),
            login_cancel,
            canceled_through,
            auth_fence,
            priority,
            completion,
            signout_requested,
            status,
            alive,
            wakeup,
        })
    }
    pub fn set_wakeup(&self, wakeup: crate::WakeupCallback) {
        self.wakeup.set(Some(wakeup));
        if !self.alive.load(Ordering::Acquire) {
            self.wakeup.wake();
        }
    }
    pub fn pause_authenticated(&self) {
        self.auth_fence.pause();
        self.login_cancel.store(true, Ordering::Release);
    }
    pub fn send(&self, command: ClientCommand) -> Result<u64> {
        if !self.alive.load(Ordering::Acquire) {
            self.pause_authenticated();
            return Err(Error::Unavailable);
        }
        let sequence = self.sequence.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| value.checked_add(1)).map_err(|_| Error::Busy)?;
        let transition = matches!(
            command,
            ClientCommand::CancelSignIn
                | ClientCommand::SignOut
                | ClientCommand::SelectAccount { .. }
                | ClientCommand::SignIn { .. }
                | ClientCommand::LocalRegister { .. }
                | ClientCommand::LocalSignIn { .. }
                | ClientCommand::LocalResetPassword { .. }
                | ClientCommand::Relocate { .. }
                | ClientCommand::Connect { .. }
                | ClientCommand::Disconnect
        );
        if transition {
            if matches!(command, ClientCommand::SignOut) {
                self.signout_requested.store(true, Ordering::Release);
            }
            self.canceled_through.fetch_max(sequence, Ordering::AcqRel);
            self.pause_authenticated();
        }
        let envelope = CommandEnvelope { sequence, ticket: self.auth_fence.ticket(), command };
        if transition {
            self.priority.put(envelope);
        } else if matches!(envelope.command, ClientCommand::CompleteRelocation { .. }) {
            self.completion.put(envelope);
        } else {
            self.tx.try_send(envelope).map_err(|_| Error::Busy)?;
        }
        Ok(sequence)
    }
    pub fn poll(&self) -> std::result::Result<ClientEvent, TryRecvError> {
        loop {
            let stamped = self.status.take().map(Ok).unwrap_or_else(|| self.rx.try_recv())?;
            if self.auth_fence.current(stamped.ticket)
                && (!self.auth_fence.paused()
                    || matches!(
                        stamped.value,
                        ClientEvent::Status { .. }
                            | ClientEvent::OpenBrowser { .. }
                            | ClientEvent::AuthConfig { .. }
                            | ClientEvent::RelocationReady { .. }
                            | ClientEvent::WorldAccess { access: None, .. }
                    ))
            {
                return Ok(stamped.value);
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.canceled_through.store(u64::MAX, Ordering::Release);
        self.login_cancel.store(true, Ordering::Release);
        self.auth_fence.stop();
    }
}

#[allow(
    clippy::cognitive_complexity,
    reason = "The coordinator keeps command authorization and account transition ordering explicit in one bounded event loop"
)]
fn run(
    database: PathBuf,
    options: ClientOptions,
    credentials: Box<dyn CredentialStore>,
    commands: Receiver<CommandEnvelope>,
    event_tx: SyncSender<Stamped<ClientEvent>>,
    control: RoomControl,
) {
    let RoomControl { login_cancel, auth_fence, priority, completion, signout_requested, status, wakeup } = control;
    let mut events =
        RoomEvents { tx: event_tx, ticket: auth_fence.ticket(), fence: Arc::clone(&auth_fence), status, wakeup, last_status: std::cell::RefCell::new(None) };
    let opened =
        Outbox::open(database, credentials).and_then(|store| Transport::new(options.trusted_certificate_pem.as_deref()).map(|transport| (store, transport)));
    let (mut store, transport) = match opened {
        Ok(value) => value,
        Err(error) => {
            let _ = events.try_send(ClientEvent::Status {
                handled_sequence: 0,
                status: Box::new(ClientStatus { error: Some(error.to_string()), ..ClientStatus::default() }),
            });
            return;
        }
    };
    let mut handled_sequence = 0;
    let mut downloads = crate::download::Downloads::default();
    let mut gallery = crate::gallery_download::Downloads::default();
    let mut pending_notes = None;
    let mut pending_media = std::collections::VecDeque::new();
    let mut pending_access = None;
    let mut pending_relocation = store
        .relocation_access()
        .ok()
        .flatten()
        .map(|(relocation, access)| (0, relocation, access.with_auth_fence(Arc::clone(&auth_fence), events.ticket, true)));
    publish(&store, &events, handled_sequence);
    let mut pending_invitation = store.invitation().ok().flatten();
    let mut next_network = Instant::now();
    let mut failures = 0u32;
    let mut last_poll = Instant::now().checked_sub(Duration::from_secs(1)).unwrap_or_else(Instant::now);
    let mut observed_ticket = auth_fence.ticket();
    let mut relocation_ticket = pending_relocation.as_ref().map(|_| observed_ticket);
    let mut room_ws = RoomWsState::default();
    let mut force_room_poll = false;
    let mut room_http_polls = 0u32;
    let mut observed_room: Option<RoomId> = None;
    loop {
        let ticket = auth_fence.ticket();
        if auth_fence.stopped() {
            // A process close fences old responses but preserves a resumable
            // session. A preceding explicit account action must remain paused.
            room_ws.clear(true);
            finish_shutdown(&mut store, &options, &auth_fence, &signout_requested);
            break;
        }
        if ticket >> 1 != observed_ticket >> 1 {
            observed_ticket = ticket;
            events.ticket = ticket;
            room_ws.clear(true);
            force_room_poll = false;
            room_http_polls = 0;
            observed_room = None;
            gallery.cancel();
            downloads = crate::download::Downloads::default();
            pending_notes = None;
            pending_invitation = None;
            pending_access = None;
            pending_relocation = None;
            relocation_ticket = None;
            pending_media.clear();
            let _ = store.stop_polling();
        }
        if let Some((handled_sequence, relocation, access)) = pending_relocation.take()
            && let Err(mpsc::TrySendError::Full(ClientEvent::RelocationReady { handled_sequence, relocation, access })) =
                events.try_send(ClientEvent::RelocationReady { handled_sequence, relocation, access })
        {
            pending_relocation = Some((handled_sequence, relocation, access));
        }
        if let Some((handled_sequence, access)) = pending_access.take()
            && let Err(mpsc::TrySendError::Full(ClientEvent::WorldAccess { handled_sequence, access })) =
                events.try_send(ClientEvent::WorldAccess { handled_sequence, access })
        {
            pending_access = Some((handled_sequence, access));
        }
        if store.status().invitation_id.is_none() {
            pending_invitation = None;
        }
        if let Some(invitation) = pending_invitation.take()
            && let Err(mpsc::TrySendError::Full(ClientEvent::Invitation(invitation))) = events.try_send(ClientEvent::Invitation(invitation))
        {
            pending_invitation = Some(invitation);
        }
        let cmd_wait = if room_ws.client.is_some() { Duration::from_millis(5) } else { Duration::from_millis(50) };
        match priority.take().or_else(|| completion.take()).map(Ok).unwrap_or_else(|| commands.recv_timeout(cmd_wait)) {
            Ok(envelope) => {
                if !auth_fence.current(envelope.ticket) {
                    continue;
                }
                if observed_ticket >> 1 != envelope.ticket >> 1 {
                    room_ws.clear(true);
                    force_room_poll = false;
                    room_http_polls = 0;
                    observed_room = None;
                    gallery.cancel();
                    downloads = crate::download::Downloads::default();
                    pending_notes = None;
                    pending_invitation = None;
                    pending_access = None;
                    pending_relocation = None;
                    relocation_ticket = None;
                    pending_media.clear();
                    let _ = store.stop_polling();
                }
                observed_ticket = envelope.ticket;
                events.ticket = envelope.ticket;
                let transport = transport.with_auth_fence(Arc::clone(&auth_fence), envelope.ticket);
                let cleanup = consume_signout(&mut store, &options, &signout_requested);
                let result = if let Err(error) = cleanup {
                    Err(error)
                } else if !auth_fence.current(envelope.ticket) {
                    continue;
                } else {
                    match envelope.command {
                        command @ (ClientCommand::SignIn { .. } | ClientCommand::Relocate { .. }) => {
                            let (endpoint, display_name, admission, relocating) = match command {
                                ClientCommand::SignIn { endpoint, display_name, admission } => {
                                    (endpoint, display_name, admission, store.status().relocation.is_some())
                                }
                                ClientCommand::Relocate { endpoint, display_name } => (endpoint, display_name, None, true),
                                _ => {
                                    continue;
                                }
                            };
                            gallery.cancel();
                            downloads = crate::download::Downloads::default();
                            pending_notes = None;
                            pending_invitation = None;
                            pending_access = None;
                            pending_relocation = None;
                            login_cancel.store(false, Ordering::Release);
                            let result = (|| {
                                if !auth_fence.current(envelope.ticket) {
                                    return Err(Error::Invalid("Sign-in canceled; local drawings are unchanged".into()));
                                }
                                let login = if relocating {
                                    store.prepare_hosted_relocation(&endpoint, &display_name)?
                                } else {
                                    store.prepare_hosted_login(&endpoint, &display_name, admission)?
                                };
                                publish(&store, &events, envelope.sequence);
                                let client = crate::hosted_auth::Client::from_installed_app(options.trusted_certificate_pem.as_deref())?;
                                let session = client.sign_in(login, &login_cancel, |url| {
                                    events.try_send(ClientEvent::OpenBrowser { handled_sequence: envelope.sequence, url: url.into() }).map_err(|_| Error::Busy)
                                })?;
                                if login_cancel.load(Ordering::Acquire) {
                                    let _ = client.revoke(&endpoint, &session.token);
                                    return Err(Error::Invalid("Sign-in canceled; local drawings are unchanged".into()));
                                }
                                let installed =
                                    if relocating { store.stage_hosted_relocation(&session) } else { store.install_hosted_session(&endpoint, &session) };
                                if installed.is_err() {
                                    let _ = client.revoke(&endpoint, &session.token);
                                }
                                installed?;
                                if login_cancel.load(Ordering::Acquire) || !auth_fence.current(envelope.ticket) {
                                    let _ = store.sign_out_local();
                                    let _ = client.revoke(&endpoint, &session.token);
                                    return Err(Error::Invalid("Sign-in canceled; local drawings are unchanged".into()));
                                }
                                if relocating {
                                    relocation_ticket = Some(envelope.ticket);
                                    pending_relocation = store.relocation_access()?.map(|(relocation, access)| {
                                        (envelope.sequence, relocation, access.with_auth_fence(Arc::clone(&auth_fence), envelope.ticket, true))
                                    });
                                } else if !auth_fence.resume(envelope.ticket) {
                                    let _ = store.sign_out_local();
                                    let _ = client.revoke(&endpoint, &session.token);
                                    return Err(Error::Invalid("Sign-in superseded by a newer account action".into()));
                                }
                                Ok(())
                            })();
                            if result.is_err() {
                                let _ = store.cancel_hosted_login();
                            }
                            result
                        }
                        ClientCommand::LocalRegister { endpoint, username, mut password, display_name, mut admission } => {
                            use zeroize::Zeroize as _;
                            room_ws.clear(true);
                            gallery.cancel();
                            downloads = crate::download::Downloads::default();
                            pending_notes = None;
                            pending_invitation = None;
                            pending_access = None;
                            pending_relocation = None;
                            login_cancel.store(false, Ordering::Release);
                            let result = run_local_session_auth(
                                &mut store,
                                &options,
                                &events,
                                &auth_fence,
                                &login_cancel,
                                envelope.sequence,
                                envelope.ticket,
                                &endpoint,
                                &display_name,
                                Some(admission.clone()),
                                |client, login, cancel| {
                                    client.local_register(
                                        crate::hosted_auth::LocalRegisterOptions {
                                            endpoint: login.endpoint,
                                            device: login.device,
                                            device_proof: login.device_proof,
                                            username,
                                            password: std::mem::take(&mut password),
                                            admission: std::mem::take(&mut admission),
                                            label: login.label,
                                        },
                                        cancel,
                                    )
                                },
                            );
                            password.zeroize();
                            admission.zeroize();
                            result
                        }
                        ClientCommand::LocalSignIn { endpoint, username, mut password } => {
                            use zeroize::Zeroize as _;
                            room_ws.clear(true);
                            gallery.cancel();
                            downloads = crate::download::Downloads::default();
                            pending_notes = None;
                            pending_invitation = None;
                            pending_access = None;
                            pending_relocation = None;
                            login_cancel.store(false, Ordering::Release);
                            let result = run_local_session_auth(
                                &mut store,
                                &options,
                                &events,
                                &auth_fence,
                                &login_cancel,
                                envelope.sequence,
                                envelope.ticket,
                                &endpoint,
                                "Komaphone player",
                                None,
                                |client, login, cancel| {
                                    client.local_sign_in(
                                        crate::hosted_auth::LocalLoginOptions {
                                            endpoint: login.endpoint,
                                            device: login.device,
                                            device_proof: login.device_proof,
                                            username,
                                            password: std::mem::take(&mut password),
                                        },
                                        cancel,
                                    )
                                },
                            );
                            password.zeroize();
                            result
                        }
                        ClientCommand::LocalResetPassword { endpoint, username, mut reset_token, mut new_password } => {
                            use zeroize::Zeroize as _;
                            room_ws.clear(true);
                            gallery.cancel();
                            downloads = crate::download::Downloads::default();
                            pending_notes = None;
                            pending_invitation = None;
                            pending_access = Some((envelope.sequence, None));
                            pending_relocation = None;
                            login_cancel.store(false, Ordering::Release);
                            let result = (|| {
                                if !auth_fence.current(envelope.ticket) {
                                    return Err(Error::Invalid("Password reset canceled; local drawings are unchanged".into()));
                                }
                                let client = crate::hosted_auth::Client::new(options.trusted_certificate_pem.as_deref())?;
                                client.local_reset_password(
                                    crate::hosted_auth::LocalResetOptions {
                                        endpoint,
                                        username,
                                        reset_token: std::mem::take(&mut reset_token),
                                        new_password: std::mem::take(&mut new_password),
                                    },
                                    &login_cancel,
                                )?;
                                let _ = store.sign_out_local();
                                store.set_notice("Password reset complete. Sign in with your new password.")
                            })();
                            reset_token.zeroize();
                            new_password.zeroize();
                            result
                        }
                        ClientCommand::CheckAuthConfig { endpoint } => {
                            if let Ok(client) = crate::hosted_auth::Client::new(options.trusted_certificate_pem.as_deref())
                                && let Ok(cfg) = client.configuration(&endpoint)
                            {
                                let _ = events.try_send(ClientEvent::AuthConfig { endpoint, local_password_enabled: cfg.local_password_enabled });
                            }
                            Ok(())
                        }
                        ClientCommand::CancelSignIn => {
                            let revocation = store.session_for_revocation().ok().flatten();
                            let result = store.cancel_hosted_login();
                            if let Some((endpoint, token)) = revocation
                                && let Ok(client) = crate::hosted_auth::Client::new(options.trusted_certificate_pem.as_deref())
                            {
                                let _ = client.revoke(&endpoint, &token);
                            }
                            result
                        }
                        ClientCommand::CompleteRelocation { id } => {
                            let result = if relocation_ticket.is_some_and(|ticket| ticket >> 1 == envelope.ticket >> 1) {
                                store.complete_hosted_relocation(id)
                            } else {
                                Err(Error::Invalid("Service move acknowledgment was superseded by an account action; sign in to resume".into()))
                            };
                            result.and_then(|()| activate_completed_relocation(&mut store, &options, &auth_fence, envelope.ticket))
                        }
                        ClientCommand::SignOut => {
                            room_ws.clear(true);
                            force_room_poll = false;
                            room_http_polls = 0;
                            observed_room = None;
                            let revocation = store.session_for_revocation().ok().flatten();
                            let result = store.sign_out_local();
                            publish(&store, &events, envelope.sequence);
                            gallery.cancel();
                            downloads = crate::download::Downloads::default();
                            pending_notes = None;
                            pending_invitation = None;
                            pending_access = Some((envelope.sequence, None));
                            pending_relocation = None;
                            if let Some((endpoint, token)) = revocation
                                && let Ok(client) = crate::hosted_auth::Client::new(options.trusted_certificate_pem.as_deref())
                            {
                                let _ = client.revoke(&endpoint, &token);
                            }
                            result
                        }
                        ClientCommand::SelectAccount { slot } => {
                            room_ws.clear(true);
                            force_room_poll = false;
                            room_http_polls = 0;
                            observed_room = None;
                            let previous_slot = store.status().account_slot;
                            let revocation = store.session_for_revocation().ok().flatten();

                            let result = store.select_account(slot.as_deref());
                            if result.is_ok() {
                                gallery.cancel();
                                downloads = crate::download::Downloads::default();
                                pending_notes = None;
                                pending_invitation = None;
                                pending_access = Some((envelope.sequence, None));
                                publish(&store, &events, envelope.sequence);
                                if previous_slot != store.status().account_slot
                                    && let Some((endpoint, token)) = revocation
                                    && let Ok(client) = crate::hosted_auth::Client::new(options.trusted_certificate_pem.as_deref())
                                {
                                    let _ = client.revoke(&endpoint, &token);
                                }
                            }
                            result
                        }
                        ClientCommand::WorldAccess => {
                            if store.status().relocation.is_some() {
                                store.relocation_access().map(|ready| {
                                    pending_relocation = ready.filter(|_| relocation_ticket.is_some_and(|ticket| ticket >> 1 == envelope.ticket >> 1)).map(
                                        |(relocation, access)| {
                                            (envelope.sequence, relocation, access.with_auth_fence(Arc::clone(&auth_fence), envelope.ticket, true))
                                        },
                                    );
                                })
                            } else {
                                crate::world_worker::WorldAccess::from_room(&store).map(|access| {
                                    pending_access =
                                        Some((envelope.sequence, access.map(|access| access.with_auth_fence(Arc::clone(&auth_fence), envelope.ticket, false))))
                                })
                            }
                        }
                        ClientCommand::Notes => match crate::download::notes(&store, &transport) {
                            Ok(event) => {
                                pending_notes = Some(event);
                                Ok(())
                            }
                            Err(Error::Rejected { ref code, .. }) if code == "kicked" => {
                                if let Some(room) = store.status().room.map(|r| r.id) {
                                    match store.complete_removed_from_room(room) {
                                        Ok(true) => {
                                            downloads = crate::download::Downloads::default();
                                            room_ws.clear(false);
                                            Ok(())
                                        }
                                        Ok(false) => Err(Error::Rejected { code: "kicked".into(), message: "You were removed by the host".into() }),
                                        Err(error) => Err(error),
                                    }
                                } else {
                                    Err(Error::Rejected { code: "kicked".into(), message: "You were removed by the host".into() })
                                }
                            }
                            Err(error) => Err(error),
                        },
                        ClientCommand::History { room, after_revision } => {
                            crate::gallery_download::history(&store, &transport, room, after_revision).map(|event| pending_notes = Some(event))
                        }
                        ClientCommand::DownloadGame { room, game, timestamp } => gallery.start(&store, room, game, timestamp),
                        ClientCommand::CancelDownload => {
                            gallery.cancel();
                            Ok(())
                        }
                        ClientCommand::GameNotes { room, game } => {
                            crate::gallery_download::notes(&store, &transport, room, game).map(|event| pending_notes = Some(event))
                        }
                        ClientCommand::ImageAck { room, hash } => {
                            downloads.acknowledge(room, hash);
                            Ok(())
                        }
                        ClientCommand::Connect { endpoint, display_name } => {
                            room_ws.clear(true);
                            room_http_polls = 0;
                            observed_room = None;
                            let result = store.configure(&endpoint, &display_name);
                            if result.is_ok() && !auth_fence.resume(envelope.ticket) {
                                let _ = store.stop_polling();
                            }
                            result
                        }
                        command => {
                            if auth_fence.paused()
                                && !matches!(command, ClientCommand::Disconnect | ClientCommand::CancelDownload | ClientCommand::DismissRemovedNotice)
                            {
                                Err(Error::Invalid("Account network work is paused; sign in or reconnect explicitly".into()))
                            } else {
                                handle(&mut store, command)
                            }
                        }
                    }
                };
                if let Err(error) = result
                    && !auth_fence.stopped()
                {
                    let _ = store.mark_error(&error, None, false);
                }
                handled_sequence = handled_sequence.max(envelope.sequence);
                next_network = Instant::now();
                publish(&store, &events, handled_sequence);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                room_ws.clear(true);
                finish_shutdown(&mut store, &options, &auth_fence, &signout_requested);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // A queued cancellation/sign-out takes priority over starting another
        // authenticated download or outbox request. An already in-flight request
        // may finish, but cannot authorize a subsequent old-account request.
        if auth_fence.paused() || !auth_fence.current(events.ticket) {
            room_ws.clear(false);
            continue;
        }
        let ws_room_healthy = room_ws.is_subscribed(&store, &auth_fence, events.ticket);
        let transport = transport.with_auth_fence(Arc::clone(&auth_fence), events.ticket);
        if let Some(event) = pending_notes.take()
            && let Err(mpsc::TrySendError::Full(event)) = events.try_send(event)
        {
            pending_notes = Some(event);
        }
        if pending_media.is_empty() {
            let (media_tx, media_rx) = mpsc::sync_channel(8);
            if let Err(error) = downloads.step(&store, &transport, &media_tx) {
                if matches!(&error, Error::Rejected { code, .. } if code == "kicked")
                    && let Some(room) = store.status().room.map(|r| r.id)
                    && store.complete_removed_from_room(room).unwrap_or(false)
                {
                    downloads = crate::download::Downloads::default();
                    room_ws.clear(false);
                    pending_media.retain(|ev| !matches!(ev, ClientEvent::Image { .. } | ClientEvent::Notes { .. }));
                    publish(&store, &events, handled_sequence);
                } else {
                    let _ = events.try_send(ClientEvent::MediaError(error.to_string()));
                }
            }
            if auth_fence.allowed(events.ticket) {
                gallery.step(&store, &transport, &media_tx);
            }
            while let Ok(event) = media_rx.try_recv() {
                pending_media.push_back(event);
            }
        }
        while let Some(event) = pending_media.pop_front() {
            if let Err(mpsc::TrySendError::Full(event)) = events.try_send(event) {
                pending_media.push_front(event);
                break;
            }
        }
        let current_room = store.status().room.map(|r| r.id);
        if current_room != observed_room {
            observed_room = current_room;
            room_http_polls = 0;
        }
        let poll_interval = if ws_room_healthy { ROOM_HTTP_POLL_WS_SAFETY_NET } else { ROOM_HTTP_POLL_FALLBACK };
        if Instant::now() >= next_network {
            let mut polled = false;
            match network_step_with_ws(&mut store, &transport, &mut last_poll, poll_interval, &mut force_room_poll, &mut polled, &auth_fence) {
                Ok(invitation) => {
                    if polled {
                        room_http_polls = room_http_polls.saturating_add(1);
                    }
                    failures = 0;
                    if let Some(invitation) = invitation {
                        pending_invitation = Some(invitation);
                    }
                    let status = store.status();
                    let delay = if status.pending > 0 && !status.blocked {
                        10
                    } else if ws_room_healthy {
                        1000
                    } else if status.room.is_some() {
                        250
                    } else {
                        1000
                    };
                    next_network = Instant::now() + Duration::from_millis(delay);
                }
                Err(error) => {
                    if auth_fence.stopped() {
                        continue;
                    }
                    failures = failures.saturating_add(1).min(5);
                    let _ = store.mark_error(&error, None, false);
                    next_network = Instant::now() + Duration::from_millis(250 * (1u64 << failures));
                }
            }
            publish_if_changed(&store, &events, handled_sequence);
        }
        let _ = room_ws.sync_and_poll(&store, &options, &auth_fence, events.ticket, room_http_polls, &last_poll, &mut force_room_poll, &mut next_network);
    }
}

struct RoomEvents {
    tx: SyncSender<Stamped<ClientEvent>>,
    ticket: u64,
    fence: Arc<AuthFence>,
    status: Arc<Priority<Stamped<ClientEvent>>>,
    wakeup: crate::WakeupNotifier,
    last_status: std::cell::RefCell<Option<(u64, u64, ClientStatus)>>,
}
fn finish_shutdown(store: &mut Outbox, options: &ClientOptions, fence: &AuthFence, signout_requested: &AtomicBool) {
    let _ = consume_signout(store, options, signout_requested);
    if fence.pause_requested() {
        let _ = store.stop_polling();
    }
}
impl RoomEvents {
    #[allow(clippy::result_large_err, reason = "Match SyncSender ownership semantics without allocating on each bounded event handoff")]
    fn try_send(&self, value: ClientEvent) -> std::result::Result<(), mpsc::TrySendError<ClientEvent>> {
        if matches!(value, ClientEvent::Status { .. }) {
            self.status.put(Stamped { ticket: self.ticket, value });
            self.wakeup.wake();
            return Ok(());
        }
        match self.tx.try_send(Stamped { ticket: self.ticket, value }) {
            Ok(()) => {
                self.wakeup.wake();
                Ok(())
            }
            Err(error) => Err(match error {
                mpsc::TrySendError::Full(value) => mpsc::TrySendError::Full(value.value),
                mpsc::TrySendError::Disconnected(value) => mpsc::TrySendError::Disconnected(value.value),
            }),
        }
    }
}
fn sign_out_and_revoke(store: &mut Outbox, options: &ClientOptions) -> Result<()> {
    let revocation = store.session_for_revocation().ok().flatten();
    let result = store.sign_out_local();
    if let Some((endpoint, token)) = revocation
        && let Ok(client) = crate::hosted_auth::Client::new(options.trusted_certificate_pem.as_deref())
    {
        let _ = client.revoke(&endpoint, &token);
    }
    result
}
fn consume_signout(store: &mut Outbox, options: &ClientOptions, requested: &AtomicBool) -> Result<()> {
    if requested.swap(false, Ordering::AcqRel) { sign_out_and_revoke(store, options) } else { Ok(()) }
}

/// Runs only after the relocation transaction commits. A pause during that
/// commit must win before the worker may start using the destination session.
fn activate_completed_relocation(store: &mut Outbox, options: &ClientOptions, fence: &AuthFence, ticket: u64) -> Result<()> {
    if fence.resume(ticket) {
        return Ok(());
    }
    let _ = sign_out_and_revoke(store, options);
    Err(Error::Invalid("Service move completion was canceled by an account action".into()))
}

#[allow(clippy::too_many_arguments)]
fn run_local_session_auth(
    store: &mut Outbox,
    options: &ClientOptions,
    events: &RoomEvents,
    auth_fence: &AuthFence,
    login_cancel: &AtomicBool,
    sequence: u64,
    ticket: u64,
    endpoint: &str,
    display_name: &str,
    admission: Option<String>,
    authenticate: impl FnOnce(&crate::hosted_auth::Client, crate::hosted_auth::LoginOptions, &AtomicBool) -> Result<crate::hosted_auth::Session>,
) -> Result<()> {
    let result = (|| {
        if !auth_fence.current(ticket) {
            return Err(Error::Invalid("Sign-in canceled; local drawings are unchanged".into()));
        }
        let login = store.prepare_hosted_login(endpoint, display_name, admission)?;
        publish(store, events, sequence);
        let client = crate::hosted_auth::Client::new(options.trusted_certificate_pem.as_deref())?;
        let session = authenticate(&client, login, login_cancel)?;
        if login_cancel.load(Ordering::Acquire) {
            let _ = client.revoke(endpoint, &session.token);
            return Err(Error::Invalid("Sign-in canceled; local drawings are unchanged".into()));
        }
        let installed = store.install_hosted_session(endpoint, &session);
        if installed.is_err() {
            let _ = client.revoke(endpoint, &session.token);
        }
        installed?;
        if login_cancel.load(Ordering::Acquire) || !auth_fence.current(ticket) {
            let _ = store.sign_out_local();
            let _ = client.revoke(endpoint, &session.token);
            return Err(Error::Invalid("Sign-in canceled; local drawings are unchanged".into()));
        }
        if !auth_fence.resume(ticket) {
            let _ = store.sign_out_local();
            let _ = client.revoke(endpoint, &session.token);
            return Err(Error::Invalid("Sign-in superseded by a newer account action".into()));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = store.cancel_hosted_login();
    }
    result
}

fn build_status(store: &Outbox, events: &RoomEvents) -> ClientStatus {
    let mut status = store.status();
    if events.fence.paused() {
        status.connected = false;
        status.paired = false;
        status.signed_in = false;
        status.polling = false;
        status.room = None;
        status.invitation_id = None;
        status.freeze_pin = None;
        status.note_draft = None;
        status.reveal_position = None;
        status.game_drafts = None;
        status.submission_project = None;
        status.removed_notice = None;
    }
    status
}

fn publish(store: &Outbox, events: &RoomEvents, handled_sequence: u64) {
    let status = build_status(store, events);
    *events.last_status.borrow_mut() = Some((events.ticket, handled_sequence, status.clone()));
    let _ = events.try_send(ClientEvent::Status { handled_sequence, status: Box::new(status) });
}

fn publish_if_changed(store: &Outbox, events: &RoomEvents, handled_sequence: u64) {
    let status = build_status(store, events);
    let unchanged = events.last_status.borrow().as_ref().is_some_and(|(t, seq, prev)| *t == events.ticket && *seq == handled_sequence && *prev == status);
    if unchanged {
        return;
    }
    *events.last_status.borrow_mut() = Some((events.ticket, handled_sequence, status.clone()));
    let _ = events.try_send(ClientEvent::Status { handled_sequence, status: Box::new(status) });
}

#[cfg(test)]
mod wakeup_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct NullCredentials;
    impl CredentialStore for NullCredentials {
        fn get(&self, _: &str, _: &str) -> Result<Option<String>> {
            Ok(None)
        }
        fn set(&self, _: &str, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn remove(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn room_worker_invokes_wakeup_on_events_and_is_silent_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let worker = Worker::start_with_credentials(dir.path().join("rooms.sqlite3"), ClientOptions::default(), Box::new(NullCredentials)).unwrap();
        let wakes = Arc::new(AtomicUsize::new(0));
        let (sig_tx, sig_rx) = mpsc::sync_channel::<()>(16);
        let wakes_cb = Arc::clone(&wakes);
        worker.set_wakeup(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::Relaxed);
            let _ = sig_tx.try_send(());
        }));

        // Trigger an immediate command so the worker emits a fresh status event after wakeup is installed.
        let _ = worker.send(ClientCommand::SignOut).unwrap();
        sig_rx.recv_timeout(Duration::from_secs(2)).expect("RoomWorker must invoke wakeup callback immediately on events");
        assert!(wakes.load(Ordering::Relaxed) >= 1);

        // Drain all resulting events and settle briefly, then confirm the 1000 ms idle network
        // cadence emits zero spurious wakeups while status is unchanged.
        let settle_deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < settle_deadline {
            while worker.poll().is_ok() {}
            while sig_rx.try_recv().is_ok() {}
            std::thread::sleep(Duration::from_millis(10));
        }
        let baseline = wakes.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(1250));
        assert_eq!(wakes.load(Ordering::Relaxed), baseline, "idle RoomWorker must emit 0 spurious wakeups across its 1000 ms loop");
        assert!(matches!(worker.poll(), Err(TryRecvError::Empty)), "idle RoomWorker must not emit unchanged duplicate ClientEvent::Status");

        // Sending a new command wakes the UI immediately again.
        let _ = worker.send(ClientCommand::WorldAccess).unwrap();
        sig_rx.recv_timeout(Duration::from_secs(2)).expect("RoomWorker must wake UI immediately on follow-up event");
        assert!(wakes.load(Ordering::Relaxed) > baseline);
    }
}
