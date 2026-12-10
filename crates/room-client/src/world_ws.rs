//! Native authenticated WebSocket client for real-time shared-canvas & party-room push notifications.
//! Runs on a single-threaded Tokio runtime off the UI thread; falls back to HTTP polling on drop.
use crate::worker::fence::AuthFence;
use crate::{Error, Result, normalize_endpoint};
use futures_util::{
    SinkExt, StreamExt,
    future::{Either, select},
};
use photocraft_party::protocol::validate_secret;
use photocraft_scene::{
    CanvasId,
    world_protocol::{self as wire, MAX_WS_FRAME_BYTES, RoomId, WsClientFrame, WsServerFrame},
};
use std::{
    collections::VecDeque,
    fmt,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::watch,
    time::{Instant, Interval, MissedTickBehavior},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{
        Error as WsError,
        client::IntoClientRequest,
        handshake::{client::generate_key, derive_accept_key},
        http::HeaderValue,
        protocol::{Message, Role, WebSocketConfig, frame::coding::CloseCode},
    },
};

pub(crate) const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
pub(crate) const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
const AUTH_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_INBOUND_EVENTS: usize = 256;

#[derive(Clone)]
pub(crate) struct WsAuth {
    pub(crate) fence: Arc<AuthFence>,
    pub(crate) ticket: u64,
    pub(crate) parent: Option<(Arc<AuthFence>, u64, bool)>,
}

impl WsAuth {
    pub(crate) fn allowed(&self) -> bool {
        self.fence.allowed(self.ticket)
            && self.parent.as_ref().is_none_or(
                |(parent, ticket, allow_paused)| {
                    if *allow_paused { parent.current(*ticket) && !parent.stopped() } else { parent.allowed(*ticket) }
                },
            )
    }
}

pub(crate) struct WsConnectConfig {
    pub(crate) endpoint: String,
    pub(crate) credential: String,
    pub(crate) trusted_certificate_pem: Option<Vec<u8>>,
    pub(crate) auth: WsAuth,
    pub(crate) on_wake: Arc<dyn Fn() + Send + Sync>,
    pub(crate) keepalive_interval: Duration,
    pub(crate) read_idle_timeout: Duration,
}

impl fmt::Debug for WsConnectConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsConnectConfig").field("endpoint", &self.endpoint).field("has_trusted_certificate", &self.trusted_certificate_pem.is_some()).finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum WsEvent {
    Connected,
    Disconnected,
    SubscribedCanvas { canvas: CanvasId, epoch: u64, revision: u64 },
    SubscribedRoom { room: RoomId, epoch: u64, revision: u64 },
    CanvasRevision { canvas: CanvasId, revision: u64, epoch: u64 },
    CanvasMembersChanged { canvas: CanvasId },
    CanvasPresence { canvas: CanvasId, peers: Vec<wire::Peer> },
    RoomRevision { room: RoomId, revision: u64, epoch: u64 },
    Kicked { canvas: Option<CanvasId>, room: Option<RoomId>, reason: String },
    Fatal { status: Option<u16>, message: String },
}

#[derive(Default)]
struct SharedState {
    desired_canvas: Option<(CanvasId, u64)>,
    desired_room: Option<(RoomId, u64)>,
    confirmed_canvas: Option<(CanvasId, u64)>,
    confirmed_room: Option<(RoomId, u64)>,
    pending_presence: Option<WsClientFrame>,
}

pub(crate) struct WsClient {
    shared: Arc<Mutex<SharedState>>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    cmd_tx: watch::Sender<u64>,
    events: Arc<Mutex<VecDeque<WsEvent>>>,
    join: Option<JoinHandle<()>>,
}

impl WsClient {
    pub(crate) fn start(config: WsConnectConfig) -> Result<Self> {
        let normalized_endpoint = normalize_endpoint(&config.endpoint)?;
        validate_secret(&config.credential).map_err(|_| Error::Credentials("Stored credential is invalid".into()))?;
        let (ws_url, http_url, is_tls) = build_ws_urls(&normalized_endpoint)?;
        if let Some(pem) = &config.trusted_certificate_pem {
            let _ = parse_certificates(pem)?;
        }

        let shared = Arc::new(Mutex::new(SharedState::default()));
        let connected = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (cmd_tx, cmd_rx) = watch::channel(0u64);
        let events = Arc::new(Mutex::new(VecDeque::new()));

        let ctx = TaskContext {
            ws_url,
            http_url,
            is_tls,
            credential: config.credential,
            trusted_certificate_pem: config.trusted_certificate_pem,
            auth: config.auth,
            on_wake: config.on_wake,
            keepalive_interval: config.keepalive_interval,
            read_idle_timeout: config.read_idle_timeout,
            shared: Arc::clone(&shared),
            connected: Arc::clone(&connected),
            shutdown: Arc::clone(&shutdown),
            shutdown_rx,
            cmd_rx,
            events: Arc::clone(&events),
        };

        let join = std::thread::Builder::new()
            .name("komaphone-ws".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    ctx.push_and_wake(WsEvent::Fatal { status: None, message: "Cannot initialize WebSocket runtime".into() });
                    return;
                };
                runtime.block_on(run_ws_loop(ctx));
            })
            .map_err(|e| Error::Storage(format!("Cannot start WebSocket client: {e}")))?;

        Ok(Self { shared, connected, shutdown, shutdown_tx, cmd_tx, events, join: Some(join) })
    }

    pub(crate) fn set_canvas(&self, target: Option<(CanvasId, u64)>) {
        let changed = {
            let mut guard = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.desired_canvas == target {
                false
            } else {
                guard.desired_canvas = target;
                guard.confirmed_canvas = None;
                true
            }
        };
        if changed {
            self.cmd_tx.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    pub(crate) fn set_room(&self, target: Option<(RoomId, u64)>) {
        let changed = {
            let mut guard = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.desired_room == target {
                false
            } else {
                guard.desired_room = target;
                guard.confirmed_room = None;
                true
            }
        };
        if changed {
            self.cmd_tx.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    pub(crate) fn send_presence(&self, frame: WsClientFrame) {
        {
            let mut guard = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.pending_presence = Some(frame);
        }
        self.cmd_tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub(crate) fn is_canvas_subscribed(&self, canvas: CanvasId, epoch: u64) -> bool {
        if !self.connected.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.desired_canvas == Some((canvas, epoch)) && guard.confirmed_canvas == Some((canvas, epoch))
    }

    pub(crate) fn is_room_subscribed(&self, room: RoomId, epoch: u64) -> bool {
        if !self.connected.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.desired_room == Some((room, epoch)) && guard.confirmed_room == Some((room, epoch))
    }

    pub(crate) fn poll(&self) -> Option<WsEvent> {
        self.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pop_front()
    }
}

impl Drop for WsClient {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.connected.store(false, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        self.cmd_tx.send_modify(|n| *n = n.wrapping_add(1));
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct TaskContext {
    ws_url: String,
    http_url: String,
    is_tls: bool,
    credential: String,
    trusted_certificate_pem: Option<Vec<u8>>,
    auth: WsAuth,
    on_wake: Arc<dyn Fn() + Send + Sync>,
    keepalive_interval: Duration,
    read_idle_timeout: Duration,
    shared: Arc<Mutex<SharedState>>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    shutdown_rx: watch::Receiver<bool>,
    cmd_rx: watch::Receiver<u64>,
    events: Arc<Mutex<VecDeque<WsEvent>>>,
}

impl TaskContext {
    fn should_stop(&self) -> bool {
        self.shutdown.load(Ordering::Acquire) || !self.auth.allowed()
    }

    fn push_and_wake(&self, event: WsEvent) {
        push_event(&self.events, event);
        (self.on_wake)();
    }

    fn mark_disconnected(&self, notify: bool) {
        let was_connected = self.connected.swap(false, Ordering::AcqRel);
        {
            let mut guard = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.confirmed_canvas = None;
            guard.confirmed_room = None;
            guard.pending_presence = None;
        }
        if notify && was_connected {
            self.push_and_wake(WsEvent::Disconnected);
        }
    }
}

fn push_event(queue: &Mutex<VecDeque<WsEvent>>, event: WsEvent) {
    let mut guard = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match &event {
        WsEvent::CanvasPresence { canvas, .. } => {
            guard.retain(|existing| !matches!(existing, WsEvent::CanvasPresence { canvas: c, .. } if c == canvas));
        }
        WsEvent::CanvasMembersChanged { canvas }
            if guard.iter().any(|existing| matches!(existing, WsEvent::CanvasMembersChanged { canvas: c } if c == canvas)) =>
        {
            return;
        }
        WsEvent::CanvasRevision { canvas, revision, epoch } => {
            if guard
                .iter()
                .any(|existing| matches!(existing, WsEvent::CanvasRevision { canvas: c, revision: r, epoch: e } if c == canvas && e == epoch && r >= revision))
            {
                return;
            }
            guard.retain(|existing| !matches!(existing, WsEvent::CanvasRevision { canvas: c, epoch: e, .. } if c == canvas && e == epoch));
        }
        WsEvent::RoomRevision { room, revision, epoch } => {
            if guard
                .iter()
                .any(|existing| matches!(existing, WsEvent::RoomRevision { room: r, revision: rev, epoch: e } if r == room && e == epoch && rev >= revision))
            {
                return;
            }
            guard.retain(|existing| !matches!(existing, WsEvent::RoomRevision { room: r, epoch: e, .. } if r == room && e == epoch));
        }
        _ => {}
    }
    if guard.len() >= MAX_INBOUND_EVENTS {
        if let Some(idx) = guard.iter().position(|e| matches!(e, WsEvent::CanvasPresence { .. })) {
            guard.remove(idx);
        } else {
            let _ = guard.pop_front();
        }
    }
    guard.push_back(event);
}

pub(crate) fn build_ws_urls(endpoint: &str) -> Result<(String, String, bool)> {
    let normalized = normalize_endpoint(endpoint)?;
    if let Some(rest) = normalized.strip_prefix("https://") {
        Ok((format!("wss://{rest}/v1/ws"), format!("{normalized}/v1/ws"), true))
    } else if let Some(rest) = normalized.strip_prefix("http://") {
        Ok((format!("ws://{rest}/v1/ws"), format!("{normalized}/v1/ws"), false))
    } else {
        Err(Error::Invalid("Service address must use HTTPS or loopback HTTP".into()))
    }
}

fn parse_certificates(pem: &[u8]) -> Result<Vec<reqwest::Certificate>> {
    if pem.len() > 64 * 1024 {
        return Err(Error::Invalid("Trusted certificate exceeds 64 KiB".into()));
    }
    let certificates = reqwest::Certificate::from_pem_bundle(pem).map_err(|_| Error::Invalid("Invalid trusted service certificate".into()))?;
    if certificates.is_empty() || certificates.len() > 8 {
        return Err(Error::Invalid("Trusted certificate file must contain 1–8 certificates".into()));
    }
    Ok(certificates)
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_FRAME_BYTES))
        .max_frame_size(Some(MAX_WS_FRAME_BYTES))
        .read_buffer_size(64 * 1024)
        .write_buffer_size(0)
}

enum WsStream {
    Direct(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    Upgraded(Box<WebSocketStream<reqwest::Upgraded>>),
}

impl WsStream {
    async fn next_message(&mut self) -> Option<std::result::Result<Message, WsError>> {
        match self {
            Self::Direct(stream) => stream.next().await,
            Self::Upgraded(stream) => stream.next().await,
        }
    }

    async fn send_message(&mut self, msg: Message) -> std::result::Result<(), WsError> {
        match self {
            Self::Direct(stream) => stream.send(msg).await,
            Self::Upgraded(stream) => stream.send(msg).await,
        }
    }

    async fn close(&mut self) -> std::result::Result<(), WsError> {
        match self {
            Self::Direct(stream) => WebSocketStream::close(stream, None).await,
            Self::Upgraded(stream) => WebSocketStream::close(stream, None).await,
        }
    }
}

enum ConnectOutcome {
    Connected(Box<WsStream>),
    Retryable,
    Unsupported,
    Fatal { status: Option<u16>, message: String },
}

fn fatal_status_message(status: u16) -> Option<String> {
    match status {
        401 | 403 => Some("WebSocket authentication was rejected; sign in or check canvas access".into()),
        426 => Some("The service uses an incompatible protocol; upgrade before reconnecting".into()),
        _ => None,
    }
}

async fn connect_once(ctx: &TaskContext) -> ConnectOutcome {
    if ctx.is_tls
        && let Some(pem) = &ctx.trusted_certificate_pem
    {
        return connect_with_custom_tls(ctx, pem).await;
    }

    let Ok(mut request) = ctx.ws_url.as_str().into_client_request() else {
        return ConnectOutcome::Fatal { status: None, message: "Invalid WebSocket service address".into() };
    };
    let Ok(auth_header) = HeaderValue::from_str(&format!("Bearer {}", ctx.credential)) else {
        return ConnectOutcome::Fatal { status: None, message: "Stored credential is invalid".into() };
    };
    request.headers_mut().insert(tokio_tungstenite::tungstenite::http::header::AUTHORIZATION, auth_header);

    let connector = if ctx.is_tls { None } else { Some(Connector::Plain) };
    let Ok(attempt) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async_tls_with_config(request, Some(ws_config()), false, connector)).await else {
        return ConnectOutcome::Retryable;
    };
    match attempt {
        Ok((stream, _)) => ConnectOutcome::Connected(Box::new(WsStream::Direct(Box::new(stream)))),
        Err(WsError::Http(response)) => {
            let status = response.status().as_u16();
            if matches!(status, 404 | 405 | 501) {
                ConnectOutcome::Unsupported
            } else if let Some(message) = fatal_status_message(status) {
                ConnectOutcome::Fatal { status: Some(status), message }
            } else {
                ConnectOutcome::Retryable
            }
        }
        Err(_) => ConnectOutcome::Retryable,
    }
}

async fn connect_with_custom_tls(ctx: &TaskContext, pem: &[u8]) -> ConnectOutcome {
    let Ok(certs) = parse_certificates(pem) else {
        return ConnectOutcome::Fatal { status: None, message: "Invalid trusted service certificate".into() };
    };
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().http1_only().connect_timeout(Duration::from_secs(5));
    for cert in certs {
        builder = builder.add_root_certificate(cert);
    }
    let Ok(client) = builder.build() else {
        return ConnectOutcome::Retryable;
    };

    let key = generate_key();
    let expected_accept = derive_accept_key(key.as_bytes());
    let req = client
        .get(&ctx.http_url)
        .bearer_auth(&ctx.credential)
        .header(reqwest::header::CONNECTION, "Upgrade")
        .header(reqwest::header::UPGRADE, "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", &key);

    let Ok(Ok(response)) = tokio::time::timeout(CONNECT_TIMEOUT, req.send()).await else {
        return ConnectOutcome::Retryable;
    };
    let status = response.status().as_u16();
    if matches!(status, 404 | 405 | 501) {
        return ConnectOutcome::Unsupported;
    }
    if let Some(message) = fatal_status_message(status) {
        return ConnectOutcome::Fatal { status: Some(status), message };
    }
    if status != 101 {
        return ConnectOutcome::Retryable;
    }

    let valid_headers = response.headers().get(reqwest::header::UPGRADE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        && response.headers().get(reqwest::header::CONNECTION).and_then(|v| v.to_str().ok()).is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"))
        && response.headers().get("Sec-WebSocket-Accept").and_then(|v| v.to_str().ok()).is_some_and(|v| v == expected_accept);
    if !valid_headers {
        return ConnectOutcome::Retryable;
    }

    let Ok(Ok(upgraded)) = tokio::time::timeout(CONNECT_TIMEOUT, response.upgrade()).await else {
        return ConnectOutcome::Retryable;
    };
    let stream = WebSocketStream::from_raw_socket(upgraded, Role::Client, Some(ws_config())).await;
    ConnectOutcome::Connected(Box::new(WsStream::Upgraded(Box::new(stream))))
}

fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.min(6);
    let base_ms = INITIAL_BACKOFF.as_millis().saturating_mul(1u128 << shift).min(MAX_BACKOFF.as_millis()) as u64;
    let mut entropy = [0u8; 2];
    let jitter_pct = if getrandom::fill(&mut entropy).is_ok() { 75 + u64::from(u16::from_le_bytes(entropy) % 26) } else { 100 };
    let jittered_ms = base_ms.saturating_mul(jitter_pct) / 100;
    Duration::from_millis(jittered_ms.clamp(INITIAL_BACKOFF.as_millis() as u64, MAX_BACKOFF.as_millis() as u64))
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

async fn wait_backoff(ctx: &mut TaskContext, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    let mut auth_tick = tokio::time::interval(AUTH_POLL_INTERVAL);
    auth_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        if ctx.should_stop() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let wait_step = deadline.saturating_duration_since(now).min(AUTH_POLL_INTERVAL);
        let stopped = {
            let stop_fut = pin!(wait_shutdown(&mut ctx.shutdown_rx));
            let sleep_fut = pin!(tokio::time::sleep(wait_step));
            let tick_fut = pin!(auth_tick.tick());
            let inner = pin!(select(sleep_fut, tick_fut));
            matches!(select(stop_fut, inner).await, Either::Left(_))
        };
        if stopped {
            return false;
        }
    }
}

async fn run_ws_loop(mut ctx: TaskContext) {
    let mut attempt = 0u32;
    loop {
        if ctx.should_stop() {
            break;
        }
        let outcome = {
            let mut stop_rx = ctx.shutdown_rx.clone();
            let stop_fut = pin!(wait_shutdown(&mut stop_rx));
            let conn_fut = pin!(connect_once(&ctx));
            match select(stop_fut, conn_fut).await {
                Either::Left(_) => None,
                Either::Right((outcome, _)) => Some(outcome),
            }
        };
        let Some(outcome) = outcome else {
            break;
        };
        match outcome {
            ConnectOutcome::Connected(stream) => {
                attempt = 0;
                ctx.connected.store(true, Ordering::Release);
                ctx.push_and_wake(WsEvent::Connected);
                let stop_permanent = run_connected(&mut ctx, *stream).await;
                ctx.mark_disconnected(!stop_permanent);
                if stop_permanent || ctx.should_stop() {
                    break;
                }
            }
            ConnectOutcome::Unsupported => {
                ctx.mark_disconnected(true);
                break;
            }
            ConnectOutcome::Fatal { status, message } => {
                ctx.mark_disconnected(false);
                ctx.push_and_wake(WsEvent::Fatal { status, message });
                break;
            }
            ConnectOutcome::Retryable => {
                ctx.mark_disconnected(true);
            }
        }
        let delay = backoff_delay(attempt);
        attempt = attempt.saturating_add(1);
        if !wait_backoff(&mut ctx, delay).await {
            break;
        }
    }
}

async fn send_client_frame(stream: &mut WsStream, frame: &WsClientFrame) -> std::result::Result<(), ()> {
    let Ok(encoded) = serde_json::to_string(frame) else {
        return Ok(());
    };
    if encoded.len() > MAX_WS_FRAME_BYTES {
        return Ok(());
    }
    stream.send_message(Message::Text(encoded.into())).await.map_err(|_| ())
}

async fn sync_subscriptions(
    ctx: &TaskContext,
    stream: &mut WsStream,
    sent_canvas: &mut Option<(CanvasId, u64)>,
    sent_room: &mut Option<(RoomId, u64)>,
) -> std::result::Result<(), ()> {
    let (desired_canvas, desired_room, presence) = {
        let mut guard = ctx.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard.desired_canvas, guard.desired_room, guard.pending_presence.take())
    };

    if desired_canvas != *sent_canvas {
        if let Some((old_canvas, _)) = *sent_canvas
            && desired_canvas.is_none_or(|(new_canvas, _)| new_canvas != old_canvas)
        {
            send_client_frame(stream, &WsClientFrame::UnsubscribeCanvas { canvas: old_canvas }).await?;
        }
        if let Some((canvas, epoch)) = desired_canvas {
            send_client_frame(stream, &WsClientFrame::SubscribeCanvas { canvas, epoch }).await?;
        }
        *sent_canvas = desired_canvas;
    }

    if desired_room != *sent_room {
        if let Some((old_room, _)) = *sent_room
            && desired_room.is_none_or(|(new_room, _)| new_room != old_room)
        {
            send_client_frame(stream, &WsClientFrame::UnsubscribeRoom { room: old_room }).await?;
        }
        if let Some((room, epoch)) = desired_room {
            send_client_frame(stream, &WsClientFrame::SubscribeRoom { room, epoch }).await?;
        }
        *sent_room = desired_room;
    }

    if let Some(frame) = presence {
        let matches_sub = match &frame {
            WsClientFrame::Presence { canvas, epoch, .. } => *sent_canvas == Some((*canvas, *epoch)),
            _ => true,
        };
        if matches_sub {
            send_client_frame(stream, &frame).await?;
        }
    }

    Ok(())
}

enum InboundDisposition {
    Continue,
    Reconnect,
    FatalStop,
}

fn handle_server_frame(ctx: &TaskContext, raw: &[u8]) -> InboundDisposition {
    if raw.len() > MAX_WS_FRAME_BYTES {
        return InboundDisposition::Reconnect;
    }
    let Ok(frame) = WsServerFrame::decode(raw) else {
        return InboundDisposition::Continue;
    };
    match frame {
        WsServerFrame::SubscribedCanvas { canvas, epoch, revision } => {
            let matches_desired = {
                let mut guard = ctx.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.desired_canvas == Some((canvas, epoch)) {
                    guard.confirmed_canvas = Some((canvas, epoch));
                    true
                } else {
                    false
                }
            };
            if matches_desired {
                ctx.push_and_wake(WsEvent::SubscribedCanvas { canvas, epoch, revision });
            }
        }
        WsServerFrame::SubscribedRoom { room, epoch, revision } => {
            let matches_desired = {
                let mut guard = ctx.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.desired_room == Some((room, epoch)) {
                    guard.confirmed_room = Some((room, epoch));
                    true
                } else {
                    false
                }
            };
            if matches_desired {
                ctx.push_and_wake(WsEvent::SubscribedRoom { room, epoch, revision });
            }
        }
        WsServerFrame::CanvasRevision { canvas, revision, epoch } => {
            ctx.push_and_wake(WsEvent::CanvasRevision { canvas, revision, epoch });
        }
        WsServerFrame::CanvasMembersChanged { canvas } => {
            ctx.push_and_wake(WsEvent::CanvasMembersChanged { canvas });
        }
        WsServerFrame::CanvasPresence { canvas, peers } => {
            ctx.push_and_wake(WsEvent::CanvasPresence { canvas, peers });
        }
        WsServerFrame::RoomRevision { room, revision, epoch } => {
            ctx.push_and_wake(WsEvent::RoomRevision { room, revision, epoch });
        }
        WsServerFrame::Kicked { canvas, room, reason } => {
            {
                let mut guard = ctx.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if canvas.is_none_or(|c| guard.confirmed_canvas.is_some_and(|(cur, _)| cur == c)) {
                    guard.confirmed_canvas = None;
                }
                if room.is_none_or(|r| guard.confirmed_room.is_some_and(|(cur, _)| cur == r)) {
                    guard.confirmed_room = None;
                }
            }
            ctx.push_and_wake(WsEvent::Kicked { canvas, room, reason });
            return InboundDisposition::FatalStop;
        }
        WsServerFrame::Pong { .. } => {}
    }
    InboundDisposition::Continue
}

enum ControlEvent {
    Shutdown,
    Command,
    Keepalive,
    AuthTick,
}

async fn wait_control(
    shutdown_rx: &mut watch::Receiver<bool>,
    cmd_rx: &mut watch::Receiver<u64>,
    keepalive_tick: &mut Interval,
    auth_tick: &mut Interval,
) -> ControlEvent {
    let f_stop = pin!(wait_shutdown(shutdown_rx));
    let f_cmd = pin!(cmd_rx.changed());
    let f_keep = pin!(keepalive_tick.tick());
    let f_auth = pin!(auth_tick.tick());
    let left = pin!(select(f_stop, f_cmd));
    let right = pin!(select(f_keep, f_auth));
    match select(left, right).await {
        Either::Left((Either::Left(_), _)) => ControlEvent::Shutdown,
        Either::Left((Either::Right(_), _)) => ControlEvent::Command,
        Either::Right((Either::Left(_), _)) => ControlEvent::Keepalive,
        Either::Right((Either::Right(_), _)) => ControlEvent::AuthTick,
    }
}

async fn run_connected(ctx: &mut TaskContext, mut stream: WsStream) -> bool {
    let mut sent_canvas = None;
    let mut sent_room = None;
    let _ = ctx.cmd_rx.borrow_and_update();
    if sync_subscriptions(ctx, &mut stream, &mut sent_canvas, &mut sent_room).await.is_err() {
        return false;
    }

    let mut last_rx = Instant::now();
    let keepalive_period = ctx.keepalive_interval.max(Duration::from_millis(20));
    let mut keepalive_tick = tokio::time::interval_at(Instant::now() + keepalive_period, keepalive_period);
    keepalive_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut auth_tick = tokio::time::interval(AUTH_POLL_INTERVAL);
    auth_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        if ctx.should_stop() {
            let _ = stream.close().await;
            return true;
        }
        let next = {
            let mut shutdown_rx = ctx.shutdown_rx.clone();
            let mut cmd_rx = ctx.cmd_rx.clone();
            let msg_fut = pin!(stream.next_message());
            let ctrl_fut = pin!(wait_control(&mut shutdown_rx, &mut cmd_rx, &mut keepalive_tick, &mut auth_tick));
            match select(msg_fut, ctrl_fut).await {
                Either::Left((inbound, _)) => Either::Left(inbound),
                Either::Right((ctrl, _)) => {
                    let _ = *ctx.cmd_rx.borrow_and_update();
                    Either::Right(ctrl)
                }
            }
        };
        match next {
            Either::Right(ControlEvent::Shutdown) => {
                let _ = stream.close().await;
                return true;
            }
            Either::Right(ControlEvent::Command) => {
                if sync_subscriptions(ctx, &mut stream, &mut sent_canvas, &mut sent_room).await.is_err() {
                    return false;
                }
            }
            Either::Right(ControlEvent::AuthTick) => {
                if ctx.should_stop() {
                    let _ = stream.close().await;
                    return true;
                }
            }
            Either::Right(ControlEvent::Keepalive) => {
                if last_rx.elapsed() >= ctx.read_idle_timeout {
                    let _ = stream.close().await;
                    return false;
                }
                if stream.send_message(Message::Ping(Vec::new().into())).await.is_err() {
                    return false;
                }
            }
            Either::Left(inbound) => match inbound {
                Some(Ok(Message::Text(text))) => {
                    last_rx = Instant::now();
                    match handle_server_frame(ctx, text.as_bytes()) {
                        InboundDisposition::Continue => {}
                        InboundDisposition::Reconnect => return false,
                        InboundDisposition::FatalStop => {
                            let _ = stream.close().await;
                            return true;
                        }
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    last_rx = Instant::now();
                    match handle_server_frame(ctx, &bytes) {
                        InboundDisposition::Continue => {}
                        InboundDisposition::Reconnect => return false,
                        InboundDisposition::FatalStop => {
                            let _ = stream.close().await;
                            return true;
                        }
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    last_rx = Instant::now();
                    if stream.send_message(Message::Pong(payload)).await.is_err() {
                        return false;
                    }
                }
                Some(Ok(Message::Pong(_))) => {
                    last_rx = Instant::now();
                }
                Some(Ok(Message::Close(frame))) => {
                    if let Some(close) = frame
                        && close.code == CloseCode::Policy
                    {
                        let reason = if close.reason.is_empty() { "WebSocket access revoked".to_owned() } else { close.reason.to_string() };
                        ctx.push_and_wake(WsEvent::Fatal { status: Some(403), message: reason });
                        return true;
                    }
                    return false;
                }
                Some(Ok(Message::Frame(_))) => {}
                Some(Err(_)) | None => return false,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_scene::{OwnerId, Point, Wide, coordinates};
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{
        accept_hdr_async_with_config,
        tungstenite::{
            handshake::server::{ErrorResponse, Request as ServerRequest, Response as ServerResponse},
            protocol::CloseFrame,
        },
    };

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }

    fn test_auth() -> WsAuth {
        let fence = Arc::new(AuthFence::default());
        let ticket = fence.ticket();
        WsAuth { fence, ticket, parent: None }
    }

    #[test]
    fn url_conversion_rejects_non_loopback_http_and_never_exposes_credential_in_debug() {
        assert_eq!(build_ws_urls("https://sync.example.com").unwrap().0, "wss://sync.example.com/v1/ws");
        assert_eq!(build_ws_urls("http://127.0.0.1:43127/").unwrap().0, "ws://127.0.0.1:43127/v1/ws");
        assert!(build_ws_urls("http://example.com").is_err());

        let secret = "b".repeat(64);
        let cfg = WsConnectConfig {
            endpoint: "https://sync.example.com".into(),
            credential: secret.clone(),
            trusted_certificate_pem: None,
            auth: test_auth(),
            on_wake: Arc::new(|| {}),
            keepalive_interval: KEEPALIVE_INTERVAL,
            read_idle_timeout: READ_IDLE_TIMEOUT,
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(&secret));
    }

    #[test]
    fn ws_client_authenticates_subscribes_exchanges_presence_and_wakes_on_revision() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://{addr}");
        let secret = "c".repeat(64);
        let canvas = CanvasId::new(&hex(1)).unwrap();
        let peer_profile = OwnerId::new(&hex(2)).unwrap();
        let peer_device = photocraft_scene::shared::DeviceId::new(&hex(3)).unwrap();
        let seen_auth = Arc::new(Mutex::new(None));
        let seen_auth_srv = Arc::clone(&seen_auth);
        let seen_presence = Arc::new(Mutex::new(None));
        let seen_presence_srv = Arc::clone(&seen_presence);

        let server_join = std::thread::spawn(move || {
            rt.block_on(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = accept_hdr_async_with_config(
                    tcp,
                    #[allow(clippy::result_large_err)]
                    |req: &ServerRequest, resp: ServerResponse| -> std::result::Result<ServerResponse, ErrorResponse> {
                        let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_owned);
                        *seen_auth_srv.lock().unwrap() = auth;
                        Ok(resp)
                    },
                    Some(ws_config()),
                )
                .await
                .unwrap();

                // Expect SubscribeCanvas
                let sub = loop {
                    match ws.next().await.unwrap().unwrap() {
                        Message::Text(txt) => break WsClientFrame::decode(txt.as_bytes()).unwrap(),
                        Message::Ping(p) => ws.send(Message::Pong(p)).await.unwrap(),
                        _ => {}
                    }
                };
                assert_eq!(sub, WsClientFrame::SubscribeCanvas { canvas, epoch: 1 });
                let ack = serde_json::to_string(&WsServerFrame::SubscribedCanvas { canvas, epoch: 1, revision: 4 }).unwrap();
                ws.send(Message::Text(ack.into())).await.unwrap();

                // Push revision + members changed + presence
                let rev = serde_json::to_string(&WsServerFrame::CanvasRevision { canvas, revision: 5, epoch: 1 }).unwrap();
                ws.send(Message::Text(rev.into())).await.unwrap();
                let members_changed = serde_json::to_string(&WsServerFrame::CanvasMembersChanged { canvas }).unwrap();
                ws.send(Message::Text(members_changed.into())).await.unwrap();
                let peer_frame = WsServerFrame::CanvasPresence {
                    canvas,
                    peers: vec![wire::Peer {
                        profile: peer_profile,
                        device: peer_device,
                        camera: coordinates::home(canvas),
                        preview: vec![],
                        cursor: Some(Point { x: Wide(12), y: Wide(34) }),
                        stroke: None,
                        expires_at_ms: 99_999,
                    }],
                };
                ws.send(Message::Text(serde_json::to_string(&peer_frame).unwrap().into())).await.unwrap();

                // Wait for outbound client Presence
                loop {
                    match ws.next().await.unwrap().unwrap() {
                        Message::Text(txt) => {
                            let frame = WsClientFrame::decode(txt.as_bytes()).unwrap();
                            if matches!(frame, WsClientFrame::Presence { .. }) {
                                *seen_presence_srv.lock().unwrap() = Some(frame);
                                break;
                            }
                        }
                        Message::Ping(p) => ws.send(Message::Pong(p)).await.unwrap(),
                        _ => {}
                    }
                }
            });
        });

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let client = WsClient::start(WsConnectConfig {
            endpoint,
            credential: secret.clone(),
            trusted_certificate_pem: None,
            auth: test_auth(),
            on_wake: Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            }),
            keepalive_interval: KEEPALIVE_INTERVAL,
            read_idle_timeout: READ_IDLE_TIMEOUT,
        })
        .unwrap();
        client.set_canvas(Some((canvas, 1)));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_sub = false;
        let mut saw_rev = false;
        let mut saw_members = false;
        let mut saw_peers = false;
        while std::time::Instant::now() < deadline && !(saw_sub && saw_rev && saw_members && saw_peers) {
            while let Some(ev) = client.poll() {
                match ev {
                    WsEvent::SubscribedCanvas { canvas: c, epoch: 1, revision: 4 } if c == canvas => saw_sub = true,
                    WsEvent::CanvasRevision { canvas: c, revision: 5, epoch: 1 } if c == canvas => saw_rev = true,
                    WsEvent::CanvasMembersChanged { canvas: c } if c == canvas => saw_members = true,
                    WsEvent::CanvasPresence { canvas: c, peers } if c == canvas && peers.len() == 1 => saw_peers = true,
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_sub && saw_rev && saw_members && saw_peers);
        assert!(client.is_canvas_subscribed(canvas, 1));
        assert!(wakes.load(Ordering::Relaxed) >= 3);
        assert_eq!(seen_auth.lock().unwrap().as_deref(), Some(format!("Bearer {secret}").as_str()));

        let expected_cursor = Point { x: Wide(9), y: Wide(8) };
        client.send_presence(WsClientFrame::Presence {
            canvas,
            epoch: 1,
            camera: coordinates::home(canvas),
            preview: vec![],
            cursor: Some(expected_cursor),
            stroke: None,
        });
        server_join.join().unwrap();
        assert!(matches!(seen_presence.lock().unwrap().as_ref(), Some(WsClientFrame::Presence { cursor: Some(pt), .. }) if *pt == expected_cursor));
    }

    #[test]
    fn ws_client_stops_immediately_on_401_403_426_and_1008_without_retries() {
        for status_line in ["401 Unauthorized", "403 Forbidden", "426 Upgrade Required"] {
            let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", std_listener.local_addr().unwrap());
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_srv = Arc::clone(&attempts);
            let line = status_line.to_owned();
            let srv = std::thread::spawn(move || {
                use std::io::{Read, Write};
                let (mut stream, _) = std_listener.accept().unwrap();
                attempts_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let resp = format!("HTTP/1.1 {line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(resp.as_bytes());
            });

            let client = WsClient::start(WsConnectConfig {
                endpoint,
                credential: "d".repeat(64),
                trusted_certificate_pem: None,
                auth: test_auth(),
                on_wake: Arc::new(|| {}),
                keepalive_interval: KEEPALIVE_INTERVAL,
                read_idle_timeout: READ_IDLE_TIMEOUT,
            })
            .unwrap();

            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut fatal = None;
            while std::time::Instant::now() < deadline {
                if let Some(WsEvent::Fatal { status, .. }) = client.poll() {
                    fatal = status;
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(fatal.is_some(), "expected Fatal event for {status_line}");
            std::thread::sleep(Duration::from_millis(350));
            assert_eq!(attempts.load(Ordering::SeqCst), 1, "must not retry after {status_line}");
            srv.join().unwrap();
        }

        // Also test Close 1008 Policy Violation stops immediately without reconnect.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let connections_srv = Arc::clone(&connections);
        let srv = std::thread::spawn(move || {
            rt.block_on(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                connections_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                ws.close(Some(CloseFrame { code: CloseCode::Policy, reason: "revoked".into() })).await.unwrap();
            });
        });
        let client = WsClient::start(WsConnectConfig {
            endpoint,
            credential: "e".repeat(64),
            trusted_certificate_pem: None,
            auth: test_auth(),
            on_wake: Arc::new(|| {}),
            keepalive_interval: KEEPALIVE_INTERVAL,
            read_idle_timeout: READ_IDLE_TIMEOUT,
        })
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_fatal = false;
        while std::time::Instant::now() < deadline {
            if matches!(client.poll(), Some(WsEvent::Fatal { status: Some(403), .. })) {
                saw_fatal = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_fatal);
        std::thread::sleep(Duration::from_millis(350));
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        srv.join().unwrap();
    }

    #[test]
    fn canvas_scoped_kick_emits_kicked_without_fatal_so_caller_can_switch_canvases() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let canvas = CanvasId::new(&hex(21)).unwrap();

        let srv = std::thread::spawn(move || {
            rt.block_on(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                // Wait for SubscribeCanvas so the client has finished its initial handshake & command flush.
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(txt) = msg
                        && matches!(WsClientFrame::decode(txt.as_bytes()), Ok(WsClientFrame::SubscribeCanvas { .. }))
                    {
                        break;
                    }
                }
                let kicked = serde_json::to_string(&WsServerFrame::Kicked { canvas: Some(canvas), room: None, reason: "revoked".into() }).unwrap();
                ws.send(Message::Text(kicked.into())).await.unwrap();
                let _ = ws.close(Some(CloseFrame { code: CloseCode::Policy, reason: "revoked".into() })).await;
                while ws.next().await.is_some() {}
            });
        });

        let client = WsClient::start(WsConnectConfig {
            endpoint,
            credential: "1".repeat(64),
            trusted_certificate_pem: None,
            auth: test_auth(),
            on_wake: Arc::new(|| {}),
            keepalive_interval: KEEPALIVE_INTERVAL,
            read_idle_timeout: READ_IDLE_TIMEOUT,
        })
        .unwrap();
        client.set_canvas(Some((canvas, 1)));

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_kicked = false;
        let mut saw_fatal = false;
        let mut seen_events = Vec::new();
        while std::time::Instant::now() < deadline {
            while let Some(ev) = client.poll() {
                seen_events.push(format!("{ev:?}"));
                match ev {
                    WsEvent::Kicked { canvas: Some(c), room: None, .. } if c == canvas => saw_kicked = true,
                    WsEvent::Fatal { .. } => saw_fatal = true,
                    _ => {}
                }
            }
            if saw_kicked {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_kicked, "expected Kicked, saw events: {seen_events:?}");
        assert!(!saw_fatal, "unexpected Fatal, saw events: {seen_events:?}");
        srv.join().unwrap();
    }

    #[test]
    fn ws_client_reconnects_on_idle_timeout_and_rejects_oversized_frames() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let canvas = CanvasId::new(&hex(7)).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let connections_srv = Arc::clone(&connections);

        let srv = std::thread::spawn(move || {
            rt.block_on(async move {
                // Connection 1: send oversized frame (> MAX_WS_FRAME_BYTES) -> client must reject & reconnect
                let (tcp1, _) = listener.accept().await.unwrap();
                connections_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws1 = tokio_tungstenite::accept_async(tcp1).await.unwrap();
                let oversized = "x".repeat(MAX_WS_FRAME_BYTES + 128);
                let _ = ws1.send(Message::Text(oversized.into())).await;
                drop(ws1);

                // Connection 2: go silent until client idle-timeout disconnects, then accept Connection 3
                let (tcp2, _) = listener.accept().await.unwrap();
                connections_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws2 = tokio_tungstenite::accept_async(tcp2).await.unwrap();
                let _ = tokio::time::timeout(Duration::from_millis(400), ws2.next()).await;
                drop(ws2);

                // Connection 3: subscribe cleanly and hold open until client disconnects
                let (tcp3, _) = listener.accept().await.unwrap();
                connections_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws3 = tokio_tungstenite::accept_async(tcp3).await.unwrap();
                while let Some(Ok(msg)) = ws3.next().await {
                    if let Message::Text(txt) = msg
                        && matches!(WsClientFrame::decode(txt.as_bytes()), Ok(WsClientFrame::SubscribeCanvas { .. }))
                    {
                        let ack = serde_json::to_string(&WsServerFrame::SubscribedCanvas { canvas, epoch: 1, revision: 1 }).unwrap();
                        ws3.send(Message::Text(ack.into())).await.unwrap();
                        break;
                    }
                }
                while let Some(Ok(_)) = ws3.next().await {}
            });
        });

        let client = WsClient::start(WsConnectConfig {
            endpoint,
            credential: "f".repeat(64),
            trusted_certificate_pem: None,
            auth: test_auth(),
            on_wake: Arc::new(|| {}),
            keepalive_interval: Duration::from_millis(300),
            read_idle_timeout: Duration::from_millis(120),
        })
        .unwrap();
        client.set_canvas(Some((canvas, 1)));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !client.is_canvas_subscribed(canvas, 1) {
            while client.poll().is_some() {}
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(client.is_canvas_subscribed(canvas, 1));
        assert!(connections.load(Ordering::SeqCst) >= 3);
        srv.join().unwrap();
    }
}
