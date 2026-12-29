use super::{SharedState, WsAuth, WsEvent};
use crate::{Error, Result};
use futures_util::{
    SinkExt, StreamExt,
    future::{Either, select},
};
use photocraft_scene::{
    CanvasId,
    world_protocol::{MAX_WS_FRAME_BYTES, RoomId, WsClientFrame, WsServerFrame},
};
use std::{
    collections::VecDeque,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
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

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
const AUTH_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_INBOUND_EVENTS: usize = 256;

pub(super) struct TaskContext {
    pub(super) ws_url: String,
    pub(super) http_url: String,
    pub(super) is_tls: bool,
    pub(super) credential: String,
    pub(super) trusted_certificate_pem: Option<Vec<u8>>,
    pub(super) auth: WsAuth,
    pub(super) on_wake: Arc<dyn Fn() + Send + Sync>,
    pub(super) keepalive_interval: Duration,
    pub(super) read_idle_timeout: Duration,
    pub(super) shared: Arc<Mutex<SharedState>>,
    pub(super) connected: Arc<AtomicBool>,
    pub(super) shutdown: Arc<AtomicBool>,
    pub(super) shutdown_rx: watch::Receiver<bool>,
    pub(super) cmd_rx: watch::Receiver<u64>,
    pub(super) events: Arc<Mutex<VecDeque<WsEvent>>>,
}

impl TaskContext {
    fn should_stop(&self) -> bool {
        self.shutdown.load(Ordering::Acquire) || !self.auth.allowed()
    }

    pub(super) fn push_and_wake(&self, event: WsEvent) {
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

pub(super) fn parse_certificates(pem: &[u8]) -> Result<Vec<reqwest::Certificate>> {
    if pem.len() > 64 * 1024 {
        return Err(Error::Invalid("Trusted certificate exceeds 64 KiB".into()));
    }
    let certificates = reqwest::Certificate::from_pem_bundle(pem).map_err(|_| Error::Invalid("Invalid trusted service certificate".into()))?;
    if certificates.is_empty() || certificates.len() > 8 {
        return Err(Error::Invalid("Trusted certificate file must contain 1â€“8 certificates".into()));
    }
    Ok(certificates)
}

pub(super) fn ws_config() -> WebSocketConfig {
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
    if ctx.is_tls {
        return connect_with_tls(ctx, ctx.trusted_certificate_pem.as_deref()).await;
    }

    let Ok(mut request) = ctx.ws_url.as_str().into_client_request() else {
        return ConnectOutcome::Fatal { status: None, message: "Invalid WebSocket service address".into() };
    };
    let Ok(auth_header) = HeaderValue::from_str(&format!("Bearer {}", ctx.credential)) else {
        return ConnectOutcome::Fatal { status: None, message: "Stored credential is invalid".into() };
    };
    request.headers_mut().insert(tokio_tungstenite::tungstenite::http::header::AUTHORIZATION, auth_header);

    let Ok(attempt) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async_tls_with_config(request, Some(ws_config()), false, Some(Connector::Plain))).await
    else {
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

/// Connects all `wss://` sessions via `reqwest` HTTP/1.1 upgrade so TLS always uses
/// `reqwest`'s explicit `aws-lc-rs` CryptoProvider and platform verifier (plus optional
/// private CA roots) instead of `tokio-tungstenite`'s process-default `ClientConfig::builder()`,
/// which panics when workspace feature unification enables both `aws-lc-rs` and `ring`.
async fn connect_with_tls(ctx: &TaskContext, trusted_certificate_pem: Option<&[u8]>) -> ConnectOutcome {
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().http1_only().connect_timeout(Duration::from_secs(5));
    if let Some(pem) = trusted_certificate_pem {
        let Ok(certs) = parse_certificates(pem) else {
            return ConnectOutcome::Fatal { status: None, message: "Invalid trusted service certificate".into() };
        };
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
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
        && response.headers().get_all(reqwest::header::CONNECTION).iter().any(|v| v.to_str().ok().is_some_and(|s| s.to_ascii_lowercase().contains("upgrade")))
        && response.headers().get("Sec-WebSocket-Accept").and_then(|v| v.to_str().ok()).is_some_and(|v| v.trim() == expected_accept);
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

pub(super) async fn run_ws_loop(mut ctx: TaskContext) {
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
