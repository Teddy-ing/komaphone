//! Bounded HTTP front end and serial database worker.
use crate::{Error, Result, Store, StoreOptions, ws};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{FromRequestParts as _, Request, State, WebSocketUpgrade},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use photocraft_party::protocol::{Fault, MAX_RESPONSE_BYTES, Operation, RpcRequest, RpcResponse};
use photocraft_party::{Error as DomainError, MAX_MESSAGE_BYTES};
use std::{
    collections::BTreeMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, oneshot};

const QUEUE: usize = 32;
struct Job {
    credential: Option<String>,
    request: ServiceRequest,
    reply: oneshot::Sender<Result<ServiceResponse>>,
}
enum ServiceRequest {
    Room(RpcRequest),
    World(Box<photocraft_scene::world_protocol::Request>),
    Identity(crate::identity::wire::VerifiedRequest),
    WsAuth,
    WsVerifyCanvas { profile: photocraft_scene::OwnerId, device: photocraft_scene::shared::DeviceId, canvas: photocraft_scene::CanvasId, epoch: u64 },
    WsVerifyRoom { profile: photocraft_scene::OwnerId, device: photocraft_scene::shared::DeviceId, room: photocraft_scene::world_protocol::RoomId, epoch: u64 },
}
enum ServiceResponse {
    Room(RpcResponse),
    World(photocraft_scene::world_protocol::Response),
    Identity(crate::identity::wire::IdentityOutcome),
    WsAuth(crate::identity::AuthContext),
    WsVerifyCanvas(u64),
    WsVerifyRoom(u64, u64),
}
#[derive(Clone)]
struct Shared {
    sender: mpsc::SyncSender<Job>,
    semaphore: Arc<Semaphore>,
    password_hash_semaphore: Arc<Semaphore>,
    clock: Clock,
    rates: Arc<Mutex<Rates>>,
    google: Option<crate::identity::google::GoogleVerifier>,
    ws_hub: Arc<ws::WsHub>,
    verify_tx: tokio::sync::mpsc::Sender<ws::VerifyRequest>,
}
type Clock = ws::Clock;
const MAX_INVITE_IP_FAILURES_PER_MINUTE: u32 = 10;
const MAX_INVITE_IP_TRACKED: usize = 4096;

#[derive(Default)]
struct Rates {
    entries: BTreeMap<(String, u8), (u64, u32)>,
    invite_ip_failures: BTreeMap<IpAddr, (u64, u32)>,
    local_auth: crate::identity::local::LocalAuthRates,
}
impl Rates {
    fn invite_ip_allowed(&mut self, ip: IpAddr, now: u64) -> bool {
        let minute = now / 60000;
        self.invite_ip_failures.retain(|_, (old, _)| *old == minute);
        self.invite_ip_failures.get(&ip).is_none_or(|(m, count)| *m != minute || *count < MAX_INVITE_IP_FAILURES_PER_MINUTE)
    }
    fn record_invite_ip_failure(&mut self, ip: IpAddr, now: u64) {
        let minute = now / 60000;
        self.invite_ip_failures.retain(|_, (old, _)| *old == minute);
        if !self.invite_ip_failures.contains_key(&ip)
            && self.invite_ip_failures.len() >= MAX_INVITE_IP_TRACKED
            && let Some(evict) = self.invite_ip_failures.keys().next().copied()
        {
            self.invite_ip_failures.remove(&evict);
        }
        let counter = self.invite_ip_failures.entry(ip).or_insert((minute, 0));
        counter.1 = counter.1.saturating_add(1);
    }
    fn allow(&mut self, principal: &str, op: &Operation, now: u64) -> bool {
        let (kind, limit) = match op {
            Operation::Pair { .. } => (0, 32),
            Operation::Invite { .. } | Operation::Join { .. } => (1, 128),
            Operation::Upload { .. } | Operation::Fetch { .. } | Operation::GameFetch { .. } => (2, 20000),
            Operation::Poll { .. } | Operation::History { .. } | Operation::Game { .. } | Operation::GameNotes { .. } => (3, 20000),
            _ => (4, 2048),
        };
        let minute = now / 60000;
        self.entries.retain(|_, (old, _)| *old == minute);
        let key = (crate::store::digest(principal.as_bytes()), kind);
        if !self.entries.contains_key(&key) && self.entries.len() >= 1024 {
            return false;
        }
        let counter = self.entries.entry(key).or_insert((minute, 0));
        counter.1 = counter.1.saturating_add(1);
        counter.1 <= limit
    }
}

/// A real TCP listener and database worker, usable by isolated integration clients.
pub struct RunningService {
    pub address: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<Result<()>>,
}
impl RunningService {
    pub async fn shutdown(mut self) -> Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.task.await.map_err(|_| Error::Storage)?
    }
}

pub async fn spawn(bind: SocketAddr, data_file: impl AsRef<Path>, options: StoreOptions) -> Result<RunningService> {
    if !bind.ip().is_loopback() {
        return Err(Error::Invalid("unencrypted listener must be loopback; TLS is required for private-network access"));
    }
    let clock = Clock::new()?;
    let store = Store::open(data_file, options, clock.now())?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let address = listener.local_addr()?;
    let (stop, shutdown) = oneshot::channel();
    if options.hosted {
        return Err(Error::Invalid("hosted mode requires Google verifier"));
    }
    let task = tokio::spawn(serve(listener, store, clock, None, async {
        let _ = shutdown.await;
    }));
    Ok(RunningService { address, stop: Some(stop), task })
}

/// Public hosted deployment binds only behind the trusted HTTPS reverse proxy.
pub async fn spawn_hosted(
    bind: SocketAddr,
    data_file: impl AsRef<Path>,
    mut options: StoreOptions,
    google: crate::identity::google::GoogleVerifier,
) -> Result<RunningService> {
    if !bind.ip().is_loopback() {
        return Err(Error::Invalid("hosted listener must be loopback behind the HTTPS proxy"));
    }
    options.hosted = true;
    let _ = tokio::task::spawn_blocking(crate::identity::local::warm_dummy_hash).await;
    let clock = Clock::new()?;
    let store = Store::open(data_file, options, clock.now())?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let address = listener.local_addr()?;
    let (stop, shutdown) = oneshot::channel();
    let task = tokio::spawn(serve(listener, store, clock, Some(google), async {
        let _ = shutdown.await;
    }));
    Ok(RunningService { address, stop: Some(stop), task })
}

/// Native encrypted route. Callers choose a private interface/firewall; binding it is
/// deliberately separate from the loopback-only plaintext development API.
pub async fn spawn_tls(bind: SocketAddr, data_file: impl AsRef<Path>, options: StoreOptions, tls: crate::tls::TlsConfig) -> Result<RunningService> {
    let clock = Clock::new()?;
    let store = Store::open(data_file, options, clock.now())?;
    let tcp = tokio::net::TcpListener::bind(bind).await?;
    let address = tcp.local_addr()?;
    let listener = crate::tls::TlsListener::new(tcp, tls);
    let (stop, shutdown) = oneshot::channel();
    if options.hosted {
        return Err(Error::Invalid("hosted mode requires Google verifier"));
    }
    let task = tokio::spawn(serve(listener, store, clock, None, async {
        let _ = shutdown.await;
    }));
    Ok(RunningService { address, stop: Some(stop), task })
}

#[derive(Default)]
struct CheckpointQueueState {
    pending: BTreeMap<photocraft_scene::CanvasId, crate::worlds::PendingCheckpointJob>,
    closed: bool,
}

impl CheckpointQueueState {
    fn push(&mut self, job: crate::worlds::PendingCheckpointJob) {
        if let Some(existing) = self.pending.get_mut(&job.canvas) {
            if job.target_revision >= existing.target_revision {
                *existing = job;
            }
            return;
        }
        if self.pending.len() >= crate::worlds::MAX_CHECKPOINT_BACKLOG
            && let Some(oldest) = self.pending.iter().min_by_key(|(_, j)| j.target_revision).map(|(c, _)| *c)
        {
            self.pending.remove(&oldest);
        }
        self.pending.insert(job.canvas, job);
    }
}

fn spawn_checkpoint_worker(
    db_path: PathBuf,
    queue: Arc<(Mutex<CheckpointQueueState>, Condvar)>,
    prepared_tx: mpsc::SyncSender<crate::worlds::PreparedCheckpoint>,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new().name("komaphone-checkpoint".into()).spawn(move || {
        loop {
            let job = {
                let mut guard = queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                while guard.pending.is_empty() && !guard.closed {
                    guard = queue.1.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if guard.closed {
                    return;
                }
                let next_canvas = guard.pending.iter().min_by_key(|(_, j)| j.target_revision).map(|(c, _)| *c);
                let Some(canvas) = next_canvas else { continue };
                guard.pending.remove(&canvas)
            };
            let Some(job) = job else { continue };
            let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Store::prepare_checkpoint_from_path(&db_path, &job)))
                .ok()
                .and_then(Result::ok)
                .flatten();
            if let Some(prepared) = prepared
                && prepared_tx.send(prepared).is_err()
            {
                return;
            }
        }
    })
}

#[derive(Clone, Copy)]
struct PeerAddr(SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>> for PeerAddr {
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Self(*stream.remote_addr())
    }
}

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, crate::tls::TlsListener>> for PeerAddr {
    fn connect_info(stream: axum::serve::IncomingStream<'_, crate::tls::TlsListener>) -> Self {
        Self(*stream.remote_addr())
    }
}

async fn serve<L>(
    listener: L,
    mut store: Store,
    clock: Clock,
    google: Option<crate::identity::google::GoogleVerifier>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()>
where
    L: axum::serve::Listener<Addr = SocketAddr>,
    for<'a> PeerAddr: axum::extract::connect_info::Connected<axum::serve::IncomingStream<'a, L>>,
{
    let (sender, receiver) = mpsc::sync_channel::<Job>(QUEUE);
    let ckpt_queue = Arc::new((Mutex::new(CheckpointQueueState::default()), Condvar::new()));
    let (prepared_tx, prepared_rx) = mpsc::sync_channel::<crate::worlds::PreparedCheckpoint>(crate::worlds::MAX_CHECKPOINT_BACKLOG);
    let ckpt_worker = spawn_checkpoint_worker(store.db_path().to_path_buf(), Arc::clone(&ckpt_queue), prepared_tx)?;
    // Dispatch any catch-up checkpoints detected on Store::open immediately.
    {
        let initial = store.take_pending_checkpoints();
        if !initial.is_empty() {
            let mut guard = ckpt_queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for job in initial {
                guard.push(job);
            }
            ckpt_queue.1.notify_one();
        }
    }
    let ws_hub = store.ws_hub();
    let authority_ckpt_queue = Arc::clone(&ckpt_queue);
    let worker_clock = clock.clone();
    let client_id = google.as_ref().map(|g| g.client_id().to_owned());
    let worker = thread::Builder::new().name("komaphone-authority".into()).spawn(move || {
        let mut last_tick = Instant::now();
        loop {
            match receiver.recv_timeout(Duration::from_millis(20)) {
                Ok(job) => {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match job.request {
                        ServiceRequest::Room(request) => store.execute(job.credential.as_deref(), &request, worker_clock.now()).map(ServiceResponse::Room),
                        ServiceRequest::World(request) => store
                            .world_execute(job.credential.as_deref().ok_or(DomainError::Unauthorized)?, &request, worker_clock.now())
                            .map(ServiceResponse::World),
                        ServiceRequest::Identity(request) => {
                            let is_revoke = matches!(request, crate::identity::wire::VerifiedRequest::Revoke);
                            let pre_auth = if is_revoke {
                                job.credential.as_deref().and_then(|tok| store.identity_authenticate(tok, worker_clock.now()).ok())
                            } else {
                                None
                            };
                            let outcome = store.identity_execute(
                                request,
                                job.credential.as_deref(),
                                client_id.as_deref().ok_or(Error::Invalid("hosted login disabled"))?,
                                worker_clock.now(),
                            )?;
                            if is_revoke {
                                if let Some(tok) = job.credential.as_deref() {
                                    store.ws_hub.kick_token_digest(&crate::store::digest(tok.as_bytes()));
                                }
                                if let Some(auth) = pre_auth {
                                    if let (Ok(profile), Ok(device)) =
                                        (photocraft_scene::OwnerId::new(auth.profile.as_str()), photocraft_scene::shared::DeviceId::new(auth.device.as_str()))
                                    {
                                        store.ws_hub.kick_device(profile, device);
                                    }
                                    store.world_presence.remove_device(auth.device.as_str());
                                }
                            } else if let crate::identity::wire::IdentityOutcome::Public(crate::identity::wire::Response::Session {
                                profile,
                                device,
                                label,
                                ..
                            }) = &outcome
                                && let (Ok(owner), Ok(dev)) =
                                    (photocraft_scene::OwnerId::new(profile.as_str()), photocraft_scene::shared::DeviceId::new(device.as_str()))
                            {
                                store.ws_hub.cache_authenticated_device(dev, owner);
                                store.ws_hub.cache_profile_label(owner, label.clone());
                            }
                            Ok(ServiceResponse::Identity(outcome))
                        }
                        ServiceRequest::WsAuth => {
                            let token = job.credential.as_deref().ok_or(Error::Session)?;
                            let auth = store.identity_authenticate(token, worker_clock.now()).map_err(|error| match error {
                                Error::Domain(DomainError::Unauthorized) => Error::Session,
                                other => other,
                            })?;
                            if let (Ok(profile), Ok(device)) =
                                (photocraft_scene::OwnerId::new(auth.profile.as_str()), photocraft_scene::shared::DeviceId::new(auth.device.as_str()))
                            {
                                store.ws_hub.cache_authenticated_device(device, profile);
                            }
                            Ok(ServiceResponse::WsAuth(auth))
                        }
                        ServiceRequest::WsVerifyCanvas { profile, device, canvas, epoch } => {
                            store.ws_verify_canvas(profile, device, canvas, epoch).map(ServiceResponse::WsVerifyCanvas)
                        }
                        ServiceRequest::WsVerifyRoom { profile, device, room, epoch } => {
                            store.ws_verify_room(profile, device, room, epoch).map(|(ep, rev)| ServiceResponse::WsVerifyRoom(ep, rev))
                        }
                    }))
                    .unwrap_or(Err(Error::Storage));
                    let _ = job.reply.send(result);
                    let new_jobs = store.take_pending_checkpoints();
                    if !new_jobs.is_empty() {
                        let mut guard = authority_ckpt_queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        for ckpt_job in new_jobs {
                            guard.push(ckpt_job);
                        }
                        authority_ckpt_queue.1.notify_one();
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            // Publish at most one pre-compressed checkpoint per turn so incoming RPCs stay responsive.
            if let Ok(prepared) = prepared_rx.try_recv() {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.publish_prepared_checkpoint(&prepared)));
            }
            if last_tick.elapsed() >= Duration::from_millis(250) {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.tick(worker_clock.now()))).unwrap_or(Err(Error::Storage));
                if result.is_err() {
                    eprintln!("Komaphone service timer/storage update failed; local drafts remain authoritative until a successful commit.");
                }
                last_tick = Instant::now();
            }
        }
    })?;
    let (verify_tx, mut verify_rx) = tokio::sync::mpsc::channel::<ws::VerifyRequest>(128);
    let verify_sender = sender.clone();
    let verify_relay = tokio::spawn(async move {
        while let Some(req) = verify_rx.recv().await {
            let (svc_req, reply_kind) = match req {
                ws::VerifyRequest::Canvas { profile, device, canvas, epoch, reply } => {
                    (ServiceRequest::WsVerifyCanvas { profile, device, canvas, epoch }, VerifyReply::Canvas(reply))
                }
                ws::VerifyRequest::Room { profile, device, room, epoch, reply } => {
                    (ServiceRequest::WsVerifyRoom { profile, device, room, epoch }, VerifyReply::Room(reply))
                }
            };
            let (tx, rx) = oneshot::channel();
            let mut job = Some(Job { credential: None, request: svc_req, reply: tx });
            let mut dispatched = false;
            for _ in 0..250 {
                let Some(pending) = job.take() else { break };
                match verify_sender.try_send(pending) {
                    Ok(()) => {
                        dispatched = true;
                        break;
                    }
                    Err(mpsc::TrySendError::Full(returned)) => {
                        job = Some(returned);
                        tokio::time::sleep(Duration::from_millis(4)).await;
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
            if !dispatched {
                match reply_kind {
                    VerifyReply::Canvas(r) => {
                        let _ = r.send(Err(Error::Busy));
                    }
                    VerifyReply::Room(r) => {
                        let _ = r.send(Err(Error::Busy));
                    }
                }
                continue;
            }
            tokio::spawn(async move {
                let outcome = match tokio::time::timeout(Duration::from_secs(10), rx).await {
                    Ok(Ok(res)) => res,
                    _ => Err(Error::Busy),
                };
                match reply_kind {
                    VerifyReply::Canvas(r) => {
                        let _ = r.send(match outcome {
                            Ok(ServiceResponse::WsVerifyCanvas(rev)) => Ok(rev),
                            Err(e) => Err(e),
                            _ => Err(Error::Storage),
                        });
                    }
                    VerifyReply::Room(r) => {
                        let _ = r.send(match outcome {
                            Ok(ServiceResponse::WsVerifyRoom(ep, rev)) => Ok((ep, rev)),
                            Err(e) => Err(e),
                            _ => Err(Error::Storage),
                        });
                    }
                }
            });
        }
    });
    let hosted = google.is_some();
    let shutdown_hub = Arc::clone(&ws_hub);
    let shared = Shared {
        sender,
        semaphore: Arc::new(Semaphore::new(QUEUE)),
        password_hash_semaphore: Arc::new(Semaphore::new(crate::identity::local::MAX_CONCURRENT_PASSWORD_HASHES)),
        clock,
        rates: Arc::new(Mutex::new(Rates::default())),
        google,
        ws_hub,
        verify_tx,
    };
    let router = Router::new()
        .route("/v1/rpc", post(rpc))
        .route("/v1/canvas", post(world_rpc))
        .route("/v1/ws", get(ws_rpc))
        .route("/v1/auth", post(auth_rpc))
        .route("/v1/auth/config", get(auth_config))
        .route(
            "/health",
            get(move || async move {
                Json(serde_json::json!({"protocol_version":photocraft_party::protocol::PROTOCOL_VERSION,"service":"Komaphone","hosted":hosted}))
            }),
        )
        .with_state(shared);
    let result = axum::serve(listener, router.into_make_service_with_connect_info::<PeerAddr>())
        .with_graceful_shutdown(async move {
            shutdown.await;
            shutdown_hub.kick_all();
        })
        .await;
    verify_relay.abort();
    let _ = verify_relay.await;
    // Router has been dropped by serve; wake checkpoint worker, stop authority worker first
    // (dropping prepared_rx so checkpoint worker cannot block on send), then join checkpoint worker.
    {
        let mut guard = ckpt_queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.closed = true;
        ckpt_queue.1.notify_all();
    }
    worker.join().map_err(|_| Error::Storage)?;
    let _ = ckpt_worker.join();
    result.map_err(Error::Io)
}

async fn rpc(State(shared): State<Shared>, request: Request) -> Response {
    let Ok(_permit) = shared.semaphore.clone().try_acquire_owned() else {
        return fault(Error::Busy);
    };
    if request.headers().contains_key(header::ORIGIN) {
        return fault(DomainError::Unauthorized.into());
    }
    if request.headers().contains_key(header::CONTENT_ENCODING) {
        return fault(Error::Invalid("compressed request bodies are unsupported"));
    }
    let credential = match request.headers().get(header::AUTHORIZATION) {
        None => None,
        Some(value) => match value.to_str().ok().and_then(|v| v.strip_prefix("Bearer ")) {
            Some(value) if value.len() == 64 => Some(value.to_owned()),
            _ => return fault(DomainError::Unauthorized.into()),
        },
    };
    let bytes = match tokio::time::timeout(Duration::from_secs(10), to_bytes(request.into_body(), MAX_MESSAGE_BYTES)).await {
        Ok(Ok(bytes)) => bytes,
        _ => return fault(DomainError::Limit("request bytes or transfer time").into()),
    };
    let request = match RpcRequest::decode(&bytes) {
        Ok(request) => request,
        Err(error) => return fault(error.into()),
    };
    let now = shared.clock.now();
    let allowed =
        shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner).allow(credential.as_deref().unwrap_or("unpaired"), &request.operation, now);
    if !allowed {
        return fault(Error::Busy);
    }
    let (reply, receive) = oneshot::channel();
    if shared.sender.try_send(Job { credential, request: ServiceRequest::Room(request), reply }).is_err() {
        return fault(Error::Busy);
    }
    // Timeout does not cancel a committing operation; the exact request ID is safe to retry.
    match tokio::time::timeout(Duration::from_secs(30), receive).await {
        Ok(Ok(Ok(ServiceResponse::Room(response)))) => match serde_json::to_vec(&response) {
            Ok(bytes) if bytes.len() <= MAX_RESPONSE_BYTES => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
            _ => fault(DomainError::Limit("response; request a bounded asset chunk").into()),
        },
        Ok(Ok(Err(error))) => fault(error),
        _ => fault(Error::Busy),
    }
}

fn client_ip(request: &Request) -> IpAddr {
    let peer = request.extensions().get::<axum::extract::ConnectInfo<PeerAddr>>().map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |ci| ci.0.0.ip());
    if peer.is_loopback()
        && let Some(xff) = request.headers().get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(ip) = xff.split(',').rev().find_map(|part| part.trim().parse::<IpAddr>().ok())
    {
        return ip;
    }
    peer
}

async fn world_rpc(State(shared): State<Shared>, request: Request) -> Response {
    use photocraft_scene::world_protocol as wire;
    let Ok(_permit) = shared.semaphore.clone().try_acquire_owned() else { return fault(Error::Busy) };
    if request.headers().contains_key(header::ORIGIN) {
        return fault(DomainError::Unauthorized.into());
    }
    if request.headers().contains_key(header::CONTENT_ENCODING) {
        return fault(Error::Invalid("compressed request bodies are unsupported"));
    }
    let credential = match request.headers().get(header::AUTHORIZATION).and_then(|h| h.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")) {
        Some(value) if photocraft_party::protocol::validate_secret(value).is_ok() => value.to_owned(),
        _ => return fault(DomainError::Unauthorized.into()),
    };
    let ip = client_ip(&request);
    let bytes = match tokio::time::timeout(Duration::from_secs(10), to_bytes(request.into_body(), wire::MAX_REQUEST_BYTES)).await {
        Ok(Ok(bytes)) => bytes,
        _ => return fault(DomainError::Limit("canvas request size or transfer time").into()),
    };
    // The body is already bounded above. Keep malformed requests distinct from
    // a valid envelope using an unsupported version, so clients can offer the
    // existing upgrade/reconnect guidance instead of a generic invalid request.
    let request: wire::Request = match serde_json::from_slice(&bytes) {
        Ok(request) => request,
        Err(_) => return fault(Error::Invalid("canvas request")),
    };
    if request.version != wire::VERSION {
        return fault(DomainError::Version(request.version).into());
    }
    if let Err(err) = request.validate_bounds() {
        return fault(match err {
            photocraft_scene::Error::Limit(_) => DomainError::Limit("canvas request bounds").into(),
            _ => Error::Invalid("canvas request bounds"),
        });
    }
    let is_invite_lookup = matches!(request.action, wire::Action::PreviewInvite { .. } | wire::Action::Accept { .. } | wire::Action::AcceptCode { .. });
    if is_invite_lookup {
        let now = shared.clock.now();
        let allowed = shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner).invite_ip_allowed(ip, now);
        if !allowed {
            return fault(Error::Busy);
        }
    }
    // Presence has a distinct bucket so dropped previews cannot exhaust durable writes.
    // Chunked patch uploads use a dedicated transfer bucket so large patches never starve edits.
    let (kind, limit) = match request.action {
        wire::Action::Presence { .. }
        | wire::Action::Peers { .. }
        | wire::Action::PresenceOpen { .. }
        | wire::Action::PresenceUpdate { .. }
        | wire::Action::PresenceRead { .. } => (5, 1200),
        wire::Action::UploadPatchChunk { .. } => (9, 10000),
        _ => (6, 2048),
    };
    let allowed = {
        let mut rates = shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let minute = shared.clock.now() / 60000;
        rates.entries.retain(|_, (old, _)| *old == minute);
        let key = (crate::store::digest(credential.as_bytes()), kind);
        if !rates.entries.contains_key(&key) && rates.entries.len() >= 1024 {
            false
        } else {
            let counter = rates.entries.entry(key).or_insert((minute, 0));
            counter.1 = counter.1.saturating_add(1);
            counter.1 <= limit
        }
    };
    if !allowed {
        return fault(Error::Busy);
    }
    let (reply, receive) = oneshot::channel();
    if shared.sender.try_send(Job { credential: Some(credential), request: ServiceRequest::World(Box::new(request)), reply }).is_err() {
        return fault(Error::Busy);
    }
    match tokio::time::timeout(Duration::from_secs(30), receive).await {
        Ok(Ok(Ok(ServiceResponse::World(response)))) => match serde_json::to_vec(&response) {
            Ok(bytes) if bytes.len() <= wire::MAX_RESPONSE_BYTES => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
            _ => fault(DomainError::Limit("canvas response").into()),
        },
        Ok(Ok(Err(error))) => {
            if is_invite_lookup && matches!(error, Error::Domain(DomainError::Unauthorized) | Error::Invalid(_)) {
                let now = shared.clock.now();
                shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner).record_invite_ip_failure(ip, now);
            }
            fault(error)
        }
        _ => fault(Error::Busy),
    }
}

async fn auth_config(State(shared): State<Shared>) -> Response {
    let Some(google) = shared.google else {
        return fault(Error::Invalid("hosted login is not configured"));
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"protocol_version":1,"client_id":google.client_id(),"hosted":true,"local_password_enabled":true})),
    )
        .into_response()
}

async fn auth_rpc(State(shared): State<Shared>, request: Request) -> Response {
    use crate::identity::wire::{IdentityOutcome, Request as AuthRequest, VerifiedRequest};
    let Some(google) = &shared.google else {
        return fault(Error::Invalid("hosted login is not configured"));
    };
    let Ok(_permit) = shared.semaphore.clone().try_acquire_owned() else {
        return fault(Error::Busy);
    };
    if request.headers().contains_key(header::ORIGIN) || request.headers().contains_key(header::CONTENT_ENCODING) {
        return fault(DomainError::Unauthorized.into());
    }
    let ip = client_ip(&request);
    let allowed = {
        let mut rates = shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let minute = shared.clock.now() / 60000;
        rates.entries.retain(|_, (old, _)| *old == minute);
        let counter = rates.entries.entry(("hosted-auth".into(), 7)).or_insert((minute, 0));
        counter.1 = counter.1.saturating_add(1);
        counter.1 <= 120
    };
    if !allowed {
        return fault(Error::Busy);
    }
    let credential = match request.headers().get(header::AUTHORIZATION) {
        None => None,
        Some(value) => match value.to_str().ok().and_then(|s| s.strip_prefix("Bearer ")) {
            Some(value) if photocraft_party::protocol::validate_secret(value).is_ok() => Some(value.to_owned()),
            _ => return fault(DomainError::Unauthorized.into()),
        },
    };
    let bytes = match tokio::time::timeout(Duration::from_secs(10), to_bytes(request.into_body(), crate::identity::wire::MAX_REQUEST_BYTES)).await {
        Ok(Ok(bytes)) => bytes,
        _ => return fault(DomainError::Limit("login request bytes or transfer time").into()),
    };
    let parsed: AuthRequest = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(_) => return fault(Error::Invalid("login request")),
    };
    let verified = match parsed {
        AuthRequest::Begin { device } => VerifiedRequest::Begin { device },
        AuthRequest::Cancel { transaction, nonce } => VerifiedRequest::Cancel { transaction, nonce },
        AuthRequest::Revoke => VerifiedRequest::Revoke,
        AuthRequest::Finish { transaction, id_token, device_proof, admission, label } => {
            if photocraft_party::protocol::validate_secret(&device_proof).is_err()
                || admission.as_deref().is_some_and(|v| photocraft_party::protocol::validate_secret(v).is_err())
                || label.len() > 128
            {
                return fault(Error::Invalid("login credential or display label"));
            }
            match google.verify(transaction, &id_token, shared.clock.now()).await {
                Ok(verified) => VerifiedRequest::Finish { verified, device_proof, admission, label },
                Err(error) => return fault(error),
            }
        }
        AuthRequest::LocalRegister { username, password, device, device_proof, admission, label } => {
            return match auth_local_register(&shared, ip, username, password, device, device_proof, admission, label).await {
                Ok(response) => ([(header::CACHE_CONTROL, "no-store")], Json(response)).into_response(),
                Err(error) => fault(error),
            };
        }
        AuthRequest::LocalLogin { username, password, device, device_proof } => {
            return match auth_local_login(&shared, ip, username, password, device, device_proof).await {
                Ok(response) => ([(header::CACHE_CONTROL, "no-store")], Json(response)).into_response(),
                Err(error) => fault(error),
            };
        }
        AuthRequest::LocalResetPassword { username, reset_token, new_password } => {
            return match auth_local_reset(&shared, ip, username, reset_token, new_password).await {
                Ok(response) => ([(header::CACHE_CONTROL, "no-store")], Json(response)).into_response(),
                Err(error) => fault(error),
            };
        }
    };
    match dispatch_identity(&shared, credential, verified).await {
        Ok(IdentityOutcome::Public(response)) => ([(header::CACHE_CONTROL, "no-store")], Json(response)).into_response(),
        Ok(_) => fault(Error::Storage),
        Err(error) => fault(error),
    }
}

async fn dispatch_identity(
    shared: &Shared,
    credential: Option<String>,
    request: crate::identity::wire::VerifiedRequest,
) -> Result<crate::identity::wire::IdentityOutcome> {
    let (reply, receive) = oneshot::channel();
    if shared.sender.try_send(Job { credential, request: ServiceRequest::Identity(request), reply }).is_err() {
        return Err(Error::Busy);
    }
    match tokio::time::timeout(Duration::from_secs(30), receive).await {
        Ok(Ok(Ok(ServiceResponse::Identity(outcome)))) => Ok(outcome),
        Ok(Ok(Err(error))) => Err(error),
        Ok(Ok(_)) => Err(Error::Storage),
        _ => Err(Error::Busy),
    }
}

async fn run_password_hash(shared: &Shared, mut password: String) -> Result<crate::identity::local::HashedPassword> {
    use zeroize::Zeroize as _;
    let permit = tokio::time::timeout(Duration::from_secs(2), Arc::clone(&shared.password_hash_semaphore).acquire_owned()).await;
    let Ok(Ok(permit)) = permit else {
        password.zeroize();
        return Err(Error::Busy);
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = crate::identity::local::hash_password(&password);
        password.zeroize();
        result
    })
    .await
    .map_err(|_| Error::Storage)?
}

async fn run_password_verify(
    shared: &Shared,
    mut password: String,
    lookup: Option<crate::identity::local::LoginLookup>,
) -> Result<Option<photocraft_party::ParticipantId>> {
    use zeroize::Zeroize as _;
    let permit = tokio::time::timeout(Duration::from_secs(2), Arc::clone(&shared.password_hash_semaphore).acquire_owned()).await;
    let Ok(Ok(permit)) = permit else {
        password.zeroize();
        drop(lookup);
        return Err(Error::Busy);
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let matched = match &lookup {
            Some(found) if !found.revoked => crate::identity::local::verify_password(&password, found.password_hash()).then_some(found.profile),
            _ => {
                let _ = crate::identity::local::verify_password(&password, crate::identity::local::dummy_password_hash());
                None
            }
        };
        password.zeroize();
        drop(lookup);
        matched
    })
    .await
    .map_err(|_| Error::Storage)
}

fn check_local_rate(shared: &Shared, ip: IpAddr, canonical_username: Option<&str>) -> Result<()> {
    let now = shared.clock.now();
    let ok = shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner).local_auth.check_and_record_attempt(ip, canonical_username, now);
    if ok { Ok(()) } else { Err(Error::Busy) }
}

fn record_local_failure(shared: &Shared, ip: IpAddr, canonical_username: Option<&str>) {
    let now = shared.clock.now();
    shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner).local_auth.record_failure(ip, canonical_username, now);
}

#[allow(clippy::too_many_arguments)]
async fn auth_local_register(
    shared: &Shared,
    ip: IpAddr,
    username: String,
    mut password: String,
    device: photocraft_party::DeviceId,
    mut device_proof: String,
    mut admission: String,
    label: String,
) -> Result<crate::identity::wire::Response> {
    use crate::identity::wire::{IdentityOutcome, VerifiedRequest};
    use zeroize::Zeroize as _;
    let outcome = async {
        check_local_rate(shared, ip, None)?;
        let normalized = crate::identity::local::normalize_username(&username)?;
        crate::identity::local::validate_password(&password)?;
        if photocraft_party::protocol::validate_secret(&device_proof).is_err()
            || photocraft_party::protocol::validate_secret(&admission).is_err()
            || label.len() > 128
        {
            record_local_failure(shared, ip, None);
            return Err(Error::Invalid("login credential or display label"));
        }
        let preflight = dispatch_identity(
            shared,
            None,
            VerifiedRequest::LocalRegisterPreflight {
                username: normalized.display.clone(),
                device,
                device_proof: device_proof.clone(),
                admission: admission.clone(),
                label: label.clone(),
            },
        )
        .await;
        let normalized = match preflight {
            Ok(IdentityOutcome::RegisterPreflight(norm)) => norm,
            Ok(_) => return Err(Error::Storage),
            Err(error) => {
                if matches!(error, Error::Domain(DomainError::Unauthorized)) {
                    record_local_failure(shared, ip, None);
                }
                return Err(error);
            }
        };
        let password_hash = run_password_hash(shared, std::mem::take(&mut password)).await?;
        match dispatch_identity(
            shared,
            None,
            VerifiedRequest::LocalRegisterCommit {
                username: normalized,
                password_hash,
                device,
                device_proof: device_proof.clone(),
                admission: admission.clone(),
                label,
            },
        )
        .await
        {
            Ok(IdentityOutcome::Public(response)) => Ok(response),
            Ok(_) => Err(Error::Storage),
            Err(error) => {
                if matches!(error, Error::Domain(DomainError::Unauthorized)) {
                    record_local_failure(shared, ip, None);
                }
                Err(error)
            }
        }
    }
    .await;
    password.zeroize();
    device_proof.zeroize();
    admission.zeroize();
    outcome
}

async fn auth_local_login(
    shared: &Shared,
    ip: IpAddr,
    username: String,
    mut password: String,
    device: photocraft_party::DeviceId,
    mut device_proof: String,
) -> Result<crate::identity::wire::Response> {
    use crate::identity::wire::{IdentityOutcome, VerifiedRequest};
    use zeroize::Zeroize as _;
    let outcome = async {
        let normalized = match crate::identity::local::normalize_username(&username) {
            Ok(norm) => norm,
            Err(error) => {
                check_local_rate(shared, ip, None)?;
                record_local_failure(shared, ip, None);
                return Err(error);
            }
        };
        check_local_rate(shared, ip, Some(&normalized.canonical))?;
        if crate::identity::local::validate_password(&password).is_err() || photocraft_party::protocol::validate_secret(&device_proof).is_err() {
            record_local_failure(shared, ip, Some(&normalized.canonical));
            return Err(Error::Invalid("login credential"));
        }
        let lookup = match dispatch_identity(shared, None, VerifiedRequest::LocalLoginLookup { canonical_username: normalized.canonical.clone() }).await? {
            IdentityOutcome::LoginLookup(found) => found,
            _ => return Err(Error::Storage),
        };
        let verified_profile = run_password_verify(shared, std::mem::take(&mut password), lookup).await?;
        let Some(profile) = verified_profile else {
            record_local_failure(shared, ip, Some(&normalized.canonical));
            return Err(DomainError::Unauthorized.into());
        };
        match dispatch_identity(shared, None, VerifiedRequest::LocalLoginCommit { profile, device, device_proof: device_proof.clone() }).await {
            Ok(IdentityOutcome::Public(response)) => {
                shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner).local_auth.clear_username_failures(&normalized.canonical);
                Ok(response)
            }
            Ok(_) => Err(Error::Storage),
            Err(error) => {
                if matches!(error, Error::Domain(DomainError::Unauthorized)) {
                    record_local_failure(shared, ip, Some(&normalized.canonical));
                }
                Err(error)
            }
        }
    }
    .await;
    password.zeroize();
    device_proof.zeroize();
    outcome
}

async fn auth_local_reset(
    shared: &Shared,
    ip: IpAddr,
    username: String,
    mut reset_token: String,
    mut new_password: String,
) -> Result<crate::identity::wire::Response> {
    use crate::identity::wire::{IdentityOutcome, VerifiedRequest};
    use zeroize::Zeroize as _;
    let outcome = async {
        let normalized = match crate::identity::local::normalize_username(&username) {
            Ok(norm) => norm,
            Err(error) => {
                check_local_rate(shared, ip, None)?;
                record_local_failure(shared, ip, None);
                return Err(error);
            }
        };
        check_local_rate(shared, ip, Some(&normalized.canonical))?;
        crate::identity::local::validate_password(&new_password)?;
        if photocraft_party::protocol::validate_secret(&reset_token).is_err() {
            record_local_failure(shared, ip, Some(&normalized.canonical));
            return Err(DomainError::Unauthorized.into());
        }
        match dispatch_identity(
            shared,
            None,
            VerifiedRequest::LocalResetPreflight { canonical_username: normalized.canonical.clone(), reset_token: reset_token.clone() },
        )
        .await
        {
            Ok(IdentityOutcome::ResetPreflight) => {}
            Ok(_) => return Err(Error::Storage),
            Err(error) => {
                if matches!(error, Error::Domain(DomainError::Unauthorized)) {
                    record_local_failure(shared, ip, Some(&normalized.canonical));
                }
                return Err(error);
            }
        }
        let new_hash = run_password_hash(shared, std::mem::take(&mut new_password)).await?;
        match dispatch_identity(
            shared,
            None,
            VerifiedRequest::LocalResetCommit { canonical_username: normalized.canonical.clone(), reset_token: reset_token.clone(), new_hash },
        )
        .await
        {
            Ok(IdentityOutcome::Public(response)) => {
                shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner).local_auth.clear_username_failures(&normalized.canonical);
                Ok(response)
            }
            Ok(_) => Err(Error::Storage),
            Err(error) => {
                if matches!(error, Error::Domain(DomainError::Unauthorized)) {
                    record_local_failure(shared, ip, Some(&normalized.canonical));
                }
                Err(error)
            }
        }
    }
    .await;
    reset_token.zeroize();
    new_password.zeroize();
    outcome
}
enum VerifyReply {
    Canvas(oneshot::Sender<Result<u64>>),
    Room(oneshot::Sender<Result<(u64, u64)>>),
}

async fn ws_rpc(State(shared): State<Shared>, request: Request) -> Response {
    if request.headers().contains_key(header::ORIGIN) {
        return fault(DomainError::Unauthorized.into());
    }
    if request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| host.trim().is_empty() || host.chars().any(char::is_control))
    {
        return fault(DomainError::Unauthorized.into());
    }
    let credential = match request.headers().get(header::AUTHORIZATION).and_then(|h| h.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")) {
        Some(value) if photocraft_party::protocol::validate_secret(value).is_ok() => value.to_owned(),
        _ => return fault(Error::Session),
    };
    let allowed = {
        let mut rates = shared.rates.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let minute = shared.clock.now() / 60000;
        rates.entries.retain(|_, (old, _)| *old == minute);
        let key = (crate::store::digest(credential.as_bytes()), 8);
        if !rates.entries.contains_key(&key) && rates.entries.len() >= 1024 {
            false
        } else {
            let counter = rates.entries.entry(key).or_insert((minute, 0));
            counter.1 = counter.1.saturating_add(1);
            counter.1 <= 120
        }
    };
    if !allowed {
        return fault(Error::Busy);
    }

    let auth = {
        let Ok(_permit) = shared.semaphore.clone().try_acquire_owned() else {
            return fault(Error::Busy);
        };
        let (reply, receive) = oneshot::channel();
        if shared.sender.try_send(Job { credential: Some(credential.clone()), request: ServiceRequest::WsAuth, reply }).is_err() {
            return fault(Error::Busy);
        }
        match tokio::time::timeout(Duration::from_secs(10), receive).await {
            Ok(Ok(Ok(ServiceResponse::WsAuth(auth)))) => auth,
            Ok(Ok(Err(error))) => return fault(error),
            _ => return fault(Error::Busy),
        }
    };

    let Ok(profile) = photocraft_scene::OwnerId::new(auth.profile.as_str()) else {
        return fault(Error::Storage);
    };
    let Ok(device) = photocraft_scene::shared::DeviceId::new(auth.device.as_str()) else {
        return fault(Error::Storage);
    };
    if !shared.ws_hub.can_accept(profile) {
        return fault(Error::Busy);
    }

    let (mut parts, _body) = request.into_parts();
    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &shared).await {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };

    let hub = Arc::clone(&shared.ws_hub);
    let verify_tx = shared.verify_tx.clone();
    let clock = shared.clock.clone();
    let token_digest = crate::store::digest(credential.as_bytes());
    ws.max_message_size(photocraft_scene::world_protocol::MAX_WS_FRAME_BYTES)
        .max_frame_size(photocraft_scene::world_protocol::MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| ws::serve_socket(socket, hub, verify_tx, clock, profile, device, token_digest))
}

fn fault(error: Error) -> Response {
    let (status, code) = match &error {
        Error::Session => (StatusCode::UNAUTHORIZED, "session"),
        Error::PresenceStream => (StatusCode::CONFLICT, "presence_stream"),
        Error::LayerLocked | Error::LayerAlphaLocked => (StatusCode::CONFLICT, "layer_locked"),
        Error::Domain(DomainError::Unauthorized) => (StatusCode::FORBIDDEN, "unauthorized"),
        Error::Domain(DomainError::Kicked) => (StatusCode::FORBIDDEN, "kicked"),
        Error::Domain(DomainError::Conflict) => (StatusCode::CONFLICT, "conflict"),
        Error::Domain(DomainError::Phase) => (StatusCode::CONFLICT, "phase"),
        Error::Domain(DomainError::Version(_)) | Error::Schema => (StatusCode::UPGRADE_REQUIRED, "version"),
        Error::Domain(DomainError::Limit(_)) | Error::Full => (StatusCode::PAYLOAD_TOO_LARGE, "limit"),
        Error::Storage | Error::Io(_) => (StatusCode::SERVICE_UNAVAILABLE, "storage"),
        Error::Busy => (StatusCode::TOO_MANY_REQUESTS, "busy"),
        Error::IdentityProvider => (StatusCode::SERVICE_UNAVAILABLE, "identity_provider"),
        _ => (StatusCode::BAD_REQUEST, "invalid"),
    };
    (status, Json(Fault { code: code.into(), message: error.to_string() })).into_response()
}
