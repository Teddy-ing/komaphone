//! Native authenticated WebSocket client for real-time shared-canvas & party-room push notifications.
//! Runs on a single-threaded Tokio runtime off the UI thread; falls back to HTTP polling on drop.
use crate::worker::fence::AuthFence;
use crate::{Error, Result, normalize_endpoint};
use photocraft_party::protocol::validate_secret;
use photocraft_scene::{
    CanvasId,
    world_protocol::{self as wire, RoomId, WsClientFrame},
};
use std::{
    collections::VecDeque,
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};
use tokio::sync::watch;

mod loop_task;
#[cfg(test)]
mod tests;

use loop_task::{TaskContext, parse_certificates, run_ws_loop};

pub(crate) const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
pub(crate) const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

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
pub(super) struct SharedState {
    pub(super) desired_canvas: Option<(CanvasId, u64)>,
    pub(super) desired_room: Option<(RoomId, u64)>,
    pub(super) confirmed_canvas: Option<(CanvasId, u64)>,
    pub(super) confirmed_room: Option<(RoomId, u64)>,
    pub(super) pending_presence: Option<WsClientFrame>,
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
