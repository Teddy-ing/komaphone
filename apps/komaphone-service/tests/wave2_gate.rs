//! Wave 2 Gate acceptance & measurement suite:
//! 1. Multi-client `WorldWorker` loopback over `RunningService` `/v1/ws` + HTTP fallback + synchronous epoch kick.
//! 2. Exact wire byte-size & HTTP `gzip` egress reduction measurements (60-72%+ target).
//! 3. Simulated 100ms RTT (50ms each way) WS presence & `CanvasRevision` push latency (`p50`, `p95`, `max`).
use std::{
    collections::BTreeMap,
    io::Write as _,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use flate2::{Compression, write::GzEncoder};
use photocraft_party::{
    AssetHash, DeviceId as PartyDevice, Participant, ParticipantId, RequestId, RoomId,
    protocol::{CHUNK_BYTES, Operation, PROTOCOL_VERSION, RpcRequest, RpcResponse},
};
use photocraft_room_client::{
    CredentialStore, Outbox, Result as ClientResult, Transport,
    world_worker::{Command, Event, WorldAccess, WorldWorker},
};
use photocraft_scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, media::AssetHash as SceneAssetHash},
    world_protocol::{Action, MAX_MEDIA_CHUNK_BYTES, PreviewStyle, Request, Response, VERSION, WsClientFrame, WsServerFrame},
};
use photocraft_sync::{
    StoreOptions,
    server::{self, RunningService},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{mpsc, watch},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_num() -> u128 {
    u128::from(NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

fn hex32(n: u128) -> String {
    format!("{n:032x}")
}

fn token64(n: u128) -> String {
    format!("{n:064x}")
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex32(n)).unwrap()
}

fn canvas(n: u128) -> CanvasId {
    CanvasId::new(&hex32(20_000 + n)).unwrap()
}

fn make_stroke(c: CanvasId, author: OwnerId, id_num: u128, point_count: usize) -> Stroke {
    let mut points = Vec::with_capacity(point_count);
    for i in 0..point_count {
        let t = i as f64;
        points.push([t * 6.5, (t * 0.45).sin() * 24.0 + t * 1.5]);
    }
    Stroke {
        id: StrokeId::new(&hex32(id_num)).unwrap(),
        canvas: c,
        owner: author,
        revision: 0,
        anchor: RegionKey::default(),
        points,
        width: 4.5,
        color: Srgba { rgba: [0.18, 0.42, 0.85, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 0,
        brush: None,
        samples: None,
    }
}

#[derive(Default, Clone)]
struct MemCredentials(Arc<Mutex<BTreeMap<(String, String), String>>>);

impl CredentialStore for MemCredentials {
    fn get(&self, ns: &str, key: &str) -> ClientResult<Option<String>> {
        Ok(self.0.lock().unwrap().get(&(ns.into(), key.into())).cloned())
    }

    fn set(&self, ns: &str, key: &str, value: &str) -> ClientResult<()> {
        self.0.lock().unwrap().insert((ns.into(), key.into()), value.into());
        Ok(())
    }

    fn remove(&self, ns: &str, key: &str) -> ClientResult<()> {
        self.0.lock().unwrap().remove(&(ns.into(), key.into()));
        Ok(())
    }
}

fn pair_outbox(root: &std::path::Path, filename: &str, endpoint: &str, display_name: &str) -> (Outbox, WorldAccess, OwnerId, String) {
    let mut outbox = Outbox::open(root.join(filename), Box::new(MemCredentials::default())).unwrap();
    outbox.configure(endpoint, display_name).unwrap();
    let req = outbox.next().unwrap().unwrap();
    let resp = Transport::new(None).unwrap().call(endpoint, "", &req).unwrap();
    outbox.acknowledge(&req, &resp).unwrap();
    let access = WorldAccess::from_room(&outbox).unwrap().unwrap();
    let profile = outbox.status().profile.unwrap();
    let oid = OwnerId::new(profile.id.as_str()).unwrap();
    let cred = outbox.credential().unwrap();
    (outbox, access, oid, cred)
}

async fn read_half(r: &OwnedReadHalf, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        r.readable().await?;
        match r.try_read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            res => return res,
        }
    }
}

async fn write_half(w: &OwnedWriteHalf, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        w.writable().await?;
        match w.try_write(data) {
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "write zero")),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

async fn read_plain(s: &TcpStream, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        s.readable().await?;
        match s.try_read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            res => return res,
        }
    }
}

async fn write_plain(s: &TcpStream, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        s.writable().await?;
        match s.try_write(data) {
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "write zero")),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn count_needles(tail: &mut Vec<u8>, chunk: &[u8], info_calls: &AtomicUsize, presence_calls: &AtomicUsize) {
    tail.extend_from_slice(chunk);
    let info_pat = br#""kind":"info""#;
    let pres_pat = br#""kind":"presence_"#;
    for win in tail.windows(info_pat.len()) {
        if win == info_pat {
            info_calls.fetch_add(1, Ordering::SeqCst);
        }
    }
    for win in tail.windows(pres_pat.len()) {
        if win == pres_pat {
            presence_calls.fetch_add(1, Ordering::SeqCst);
        }
    }
    const KEEP: usize = 32;
    if tail.len() > KEEP {
        let drop_n = tail.len() - KEEP;
        tail.drain(..drop_n);
    }
}

struct ProxyMetrics {
    upstream: SocketAddr,
    ws_reject_503: AtomicBool,
    ws_upgrades: AtomicUsize,
    http_info_calls: AtomicUsize,
    http_presence_calls: AtomicUsize,
    one_way_delay: Duration,
    drop_ws_tx: watch::Sender<u64>,
}

struct TcpProxy {
    addr: SocketAddr,
    metrics: Arc<ProxyMetrics>,
    stop_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl TcpProxy {
    async fn spawn(upstream: SocketAddr, one_way_delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (drop_ws_tx, _) = watch::channel(0u64);
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let metrics = Arc::new(ProxyMetrics {
            upstream,
            ws_reject_503: AtomicBool::new(false),
            ws_upgrades: AtomicUsize::new(0),
            http_info_calls: AtomicUsize::new(0),
            http_presence_calls: AtomicUsize::new(0),
            one_way_delay,
            drop_ws_tx,
        });
        let m = Arc::clone(&metrics);
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = stop_rx.changed() => break,
                    res = listener.accept() => res,
                };
                let Ok((client, _)) = accepted else { break };
                let _ = client.set_nodelay(true);
                let conn_metrics = Arc::clone(&m);
                let conn_stop = stop_rx.clone();
                tokio::spawn(async move {
                    handle_proxy_conn(client, conn_metrics, conn_stop).await;
                });
            }
        });
        Self { addr, metrics, stop_tx, task }
    }

    fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn drop_all_ws(&self) {
        self.metrics.drop_ws_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    async fn shutdown(self) {
        let _ = self.stop_tx.send(true);
        let _ = self.task.await;
    }
}

async fn wait_opt_drop(rx: &mut Option<watch::Receiver<u64>>) {
    match rx {
        Some(r) => {
            let _ = r.changed().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn relay_half(
    r: OwnedReadHalf,
    w: OwnedWriteHalf,
    delay: Duration,
    mut drop_rx: Option<watch::Receiver<u64>>,
    mut stop_rx: watch::Receiver<bool>,
    inspect: Option<Arc<ProxyMetrics>>,
) {
    if delay.is_zero() {
        let mut buf = [0u8; 8192];
        let mut tail = Vec::new();
        loop {
            let n = tokio::select! {
                _ = stop_rx.changed() => break,
                _ = wait_opt_drop(&mut drop_rx) => break,
                res = read_half(&r, &mut buf) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                },
            };
            if let Some(m) = &inspect {
                count_needles(&mut tail, &buf[..n], &m.http_info_calls, &m.http_presence_calls);
            }
            if write_half(&w, &buf[..n]).await.is_err() {
                break;
            }
        }
        return;
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let writer_drop = drop_rx.clone();
    let writer_stop = stop_rx.clone();
    let writer = tokio::spawn(async move {
        let mut w_drop = writer_drop;
        let mut w_stop = writer_stop;
        while let Some((release_at, data)) = tokio::select! {
            _ = w_stop.changed() => None,
            _ = wait_opt_drop(&mut w_drop) => None,
            msg = rx.recv() => msg,
        } {
            let rem = release_at.saturating_duration_since(Instant::now());
            if !rem.is_zero() {
                tokio::select! {
                    _ = w_stop.changed() => break,
                    _ = wait_opt_drop(&mut w_drop) => break,
                    _ = tokio::time::sleep(rem) => {}
                }
            }
            if write_half(&w, &data).await.is_err() {
                break;
            }
        }
    });

    let mut buf = [0u8; 8192];
    let mut tail = Vec::new();
    loop {
        let n = tokio::select! {
            _ = stop_rx.changed() => break,
            _ = wait_opt_drop(&mut drop_rx) => break,
            res = read_half(&r, &mut buf) => match res {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            },
        };
        if let Some(m) = &inspect {
            count_needles(&mut tail, &buf[..n], &m.http_info_calls, &m.http_presence_calls);
        }
        if tx.send((Instant::now() + delay, buf[..n].to_vec())).is_err() {
            break;
        }
    }
    drop(tx);
    let _ = writer.await;
}

async fn handle_proxy_conn(client: TcpStream, metrics: Arc<ProxyMetrics>, stop_rx: watch::Receiver<bool>) {
    let mut initial = [0u8; 4096];
    let n = match read_plain(&client, &mut initial).await {
        Ok(0) | Err(_) => return,
        Ok(n) => n,
    };
    let head_preview = String::from_utf8_lossy(&initial[..n]);
    let is_ws = head_preview.starts_with("GET /v1/ws");
    if is_ws && metrics.ws_reject_503.load(Ordering::Acquire) {
        let _ = write_plain(&client, b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        return;
    }

    let Ok(upstream) = TcpStream::connect(metrics.upstream).await else { return };
    let _ = upstream.set_nodelay(true);

    if is_ws {
        metrics.ws_upgrades.fetch_add(1, Ordering::SeqCst);
    }

    if !metrics.one_way_delay.is_zero() {
        tokio::time::sleep(metrics.one_way_delay).await;
    }
    if write_plain(&upstream, &initial[..n]).await.is_err() {
        return;
    }

    let (cr, cw) = client.into_split();
    let (ur, uw) = upstream.into_split();

    let mut tail = Vec::new();
    if !is_ws {
        count_needles(&mut tail, &initial[..n], &metrics.http_info_calls, &metrics.http_presence_calls);
    }

    let drop_rx_a = is_ws.then(|| metrics.drop_ws_tx.subscribe());
    let drop_rx_b = is_ws.then(|| metrics.drop_ws_tx.subscribe());
    let delay = metrics.one_way_delay;

    let t1 = tokio::spawn(relay_half(cr, uw, delay, drop_rx_a, stop_rx.clone(), (!is_ws).then(|| Arc::clone(&metrics))));
    let t2 = tokio::spawn(relay_half(ur, cw, delay, drop_rx_b, stop_rx, None));
    let _ = tokio::join!(t1, t2);
}

#[derive(Debug, PartialEq, Eq)]
enum RawWsEvent {
    Text(String),
    Close(Option<(u16, String)>),
    Eof,
}

struct RawWsClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl RawWsClient {
    async fn connect(addr: SocketAddr, bearer: &str) -> Self {
        let stream = TcpStream::connect(addr).await.unwrap();
        let _ = stream.set_nodelay(true);
        let req = format!(
            "GET /v1/ws HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {bearer}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        write_plain(&stream, req.as_bytes()).await.unwrap();

        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = tokio::time::timeout(Duration::from_secs(5), read_plain(&stream, &mut tmp)).await.unwrap().unwrap();
            assert!(n > 0, "unexpected EOF in WS handshake");
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..header_end]);
        assert!(head.starts_with("HTTP/1.1 101"), "expected 101, got {head}");
        let rest = buf.split_off(header_end);
        Self { stream, buf: rest }
    }

    async fn send_client_frame(&self, frame: &WsClientFrame) {
        let payload = serde_json::to_vec(frame).unwrap();
        self.send_raw_frame(0x1, &payload).await;
    }

    async fn send_raw_frame(&self, opcode: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = [0x11_u8, 0x22, 0x33, 0x44];
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        let _ = write_plain(&self.stream, &frame).await;
    }

    async fn ensure_bytes(&mut self, needed: usize) -> bool {
        let mut tmp = [0u8; 4096];
        while self.buf.len() < needed {
            match tokio::time::timeout(Duration::from_secs(5), read_plain(&self.stream, &mut tmp)).await {
                Ok(Ok(0)) => return false,
                Ok(Ok(n)) => self.buf.extend_from_slice(&tmp[..n]),
                _ => return false,
            }
        }
        true
    }

    async fn recv_event(&mut self) -> RawWsEvent {
        loop {
            if !self.ensure_bytes(2).await {
                return RawWsEvent::Eof;
            }
            let opcode = self.buf[0] & 0x0f;
            let b1 = self.buf[1];
            let masked = (b1 & 0x80) != 0;
            let mut len = usize::from(b1 & 0x7f);
            let mut offset = 2;
            if len == 126 {
                if !self.ensure_bytes(offset + 2).await {
                    return RawWsEvent::Eof;
                }
                len = usize::from(u16::from_be_bytes([self.buf[offset], self.buf[offset + 1]]));
                offset += 2;
            } else if len == 127 {
                if !self.ensure_bytes(offset + 8).await {
                    return RawWsEvent::Eof;
                }
                len = u64::from_be_bytes(self.buf[offset..offset + 8].try_into().unwrap()) as usize;
                offset += 8;
            }
            if masked {
                offset += 4;
            }
            if !self.ensure_bytes(offset + len).await {
                return RawWsEvent::Eof;
            }
            let mut payload = self.buf[offset..offset + len].to_vec();
            if masked {
                let mask = &self.buf[offset - 4..offset];
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            self.buf.drain(..offset + len);

            match opcode {
                0x1 => return RawWsEvent::Text(String::from_utf8(payload).unwrap()),
                0x8 => {
                    if payload.len() >= 2 {
                        let code = u16::from_be_bytes([payload[0], payload[1]]);
                        let reason = String::from_utf8_lossy(&payload[2..]).into_owned();
                        return RawWsEvent::Close(Some((code, reason)));
                    }
                    return RawWsEvent::Close(None);
                }
                0x9 => self.send_raw_frame(0xA, &payload).await,
                _ => {}
            }
        }
    }

    async fn recv_server_frame(&mut self) -> WsServerFrame {
        match self.recv_event().await {
            RawWsEvent::Text(text) => WsServerFrame::decode(text.as_bytes()).unwrap(),
            other => panic!("expected server text frame, got {other:?}"),
        }
    }

    async fn expect_kicked_and_closed(&mut self) -> WsServerFrame {
        loop {
            match self.recv_server_frame().await {
                WsServerFrame::CanvasPresence { .. } => continue,
                frame => {
                    assert!(matches!(frame, WsServerFrame::Kicked { .. }), "expected Kicked, got {frame:?}");
                    match self.recv_event().await {
                        RawWsEvent::Close(Some((code, reason))) => {
                            assert_eq!(code, 1008);
                            assert_eq!(reason, "revoked");
                        }
                        RawWsEvent::Eof => {}
                        other => panic!("expected Close(1008, revoked), got {other:?}"),
                    }
                    return frame;
                }
            }
        }
    }
}

fn wait_world(worker: &WorldWorker, timeout: Duration, mut pred: impl FnMut(Event) -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        while let Ok(ev) = worker.poll() {
            if pred(ev) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("WorldWorker timed out waiting for expected event");
}

fn wait_condition(timeout: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for condition");
}

fn realistic_png_chunk_32k() -> Vec<u8> {
    // Generate a textured 256x256 RGBA artwork PNG via photocraft-sync's encoder,
    // then take a realistic 32 KiB slice of the encoded PNG bytes.
    let width = 256u32;
    let height = 256u32;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    for y in 0..height {
        for x in 0..width {
            let idx = ((y * width + x) * 4) as usize;
            let wave = ((x.wrapping_mul(37) ^ y.wrapping_mul(73)).wrapping_add((x * y) % 251)) as u8;
            rgba[idx] = (x as u8).wrapping_add(wave >> 1);
            rgba[idx + 1] = (y as u8).wrapping_add(wave >> 2);
            rgba[idx + 2] = wave;
            rgba[idx + 3] = 255;
        }
    }
    let png = photocraft_sync::encode_png(width, height, &rgba).unwrap();
    assert!(png.len() >= CHUNK_BYTES, "expected textured PNG >= 32 KiB, got {}", png.len());
    png[..CHUNK_BYTES].to_vec()
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap()
}

fn reduction_pct(baseline: usize, compressed: usize) -> f64 {
    100.0 * (baseline as f64 - compressed as f64) / (baseline as f64)
}

fn percentile_ms(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[test]
fn wave2_loopback_multi_client_ws_fallback_and_epoch_kick() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    let root = tempfile::tempdir().unwrap();
    let (service, proxy) = rt.block_on(async {
        let service: RunningService =
            server::spawn("127.0.0.1:0".parse().unwrap(), root.path().join("service.sqlite3"), StoreOptions::default()).await.unwrap();
        let proxy = TcpProxy::spawn(service.address, Duration::ZERO).await;
        (service, proxy)
    });
    let endpoint = proxy.endpoint();

    let (_outbox_a, access_a, owner_a, cred_a) = pair_outbox(root.path(), "room_a.db", &endpoint, "Owner A");
    let (_outbox_b, access_b, owner_b, cred_b) = pair_outbox(root.path(), "room_b.db", &endpoint, "Peer B");

    let c = canvas(1);
    let transport = Transport::new(None).unwrap();
    transport.call_world(&endpoint, &cred_a, &Request { version: VERSION, action: Action::Create { canvas: c, name: "Wave 2 Loopback".into() } }).unwrap();
    let inv_id = OpId::new(&hex32(next_num())).unwrap();
    let inv_secret = token64(next_num());
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    transport
        .call_world(
            &endpoint,
            &cred_a,
            &Request {
                version: VERSION,
                action: Action::Invite { canvas: c, id: inv_id, recipient: owner_b, secret: inv_secret.clone(), expires_at_ms: now_ms + 120_000 },
            },
        )
        .unwrap();
    transport.call_world(&endpoint, &cred_b, &Request { version: VERSION, action: Action::Accept { canvas: c, id: inv_id, secret: inv_secret } }).unwrap();

    let worker_a = WorldWorker::start(root.path().join("world_a.db"), None).unwrap();
    let worker_b = WorldWorker::start(root.path().join("world_b.db"), None).unwrap();
    worker_a.send(Command::Access(Some(access_a))).unwrap();
    worker_b.send(Command::Access(Some(access_b))).unwrap();
    worker_a.send(Command::Open(c)).unwrap();
    worker_b.send(Command::Open(c)).unwrap();

    wait_world(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::State { .. }));
    wait_world(&worker_b, Duration::from_secs(5), |ev| matches!(ev, Event::State { .. }));
    wait_condition(Duration::from_secs(5), || {
        while worker_a.poll().is_ok() {}
        while worker_b.poll().is_ok() {}
        proxy.metrics.ws_upgrades.load(Ordering::SeqCst) >= 2
    });
    std::thread::sleep(Duration::from_millis(120));

    // 1. Live WS presence + concurrent drawing + WS CanvasRevision push (no HTTP presence calls).
    let http_pres_base = proxy.metrics.http_presence_calls.load(Ordering::SeqCst);
    let style = PreviewStyle {
        id: StrokeId::new(&hex32(next_num())).unwrap(),
        anchor: RegionKey::default(),
        width: 5.0,
        color: Srgba { rgba: [0.2, 0.7, 0.4, 1.0] },
        erase: false,
        preserve_alpha: false,
        layer: 0,
        brush: None,
        samples: None,
    };
    worker_a
        .presence(Action::Presence {
            canvas: c,
            epoch: 1,
            camera: coordinates::home(c),
            preview: vec![[1.0, 2.0], [18.0, 24.0]],
            cursor: Some(coordinates::point(&RegionKey::default(), [18.0, 24.0]).unwrap()),
            active_layer: 0,
            stroke: Some(style),
        })
        .unwrap();
    wait_world(
        &worker_b,
        Duration::from_secs(3),
        |ev| matches!(ev, Event::Response { response: Response::Peers { peers }, .. } if peers.iter().any(|p| p.profile == owner_a && p.stroke.is_some())),
    );
    assert_eq!(proxy.metrics.http_presence_calls.load(Ordering::SeqCst), http_pres_base, "WS presence must not use HTTP presence");

    let s_a1 = make_stroke(c, owner_a, next_num(), 4);
    let s_b1 = make_stroke(c, owner_b, next_num(), 4);
    worker_a.send(Command::Edit { canvas: c, action: Edit::AddStroke { stroke: s_a1 } }).unwrap();
    worker_b.send(Command::Edit { canvas: c, action: Edit::AddStroke { stroke: s_b1 } }).unwrap();
    wait_world(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 2));
    wait_world(&worker_b, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 2));

    // 2. Kill WS transport mid-session -> seamless HTTP fallback drawing + presence, then WS auto-reconnect.
    proxy.metrics.ws_reject_503.store(true, Ordering::Release);
    proxy.drop_all_ws();
    std::thread::sleep(Duration::from_millis(80));
    let info_before_drop = proxy.metrics.http_info_calls.load(Ordering::SeqCst);

    worker_a
        .presence(Action::Presence {
            canvas: c,
            epoch: 1,
            camera: coordinates::home(c),
            preview: vec![],
            cursor: Some(coordinates::point(&RegionKey::default(), [30.0, 40.0]).unwrap()),
            active_layer: 0,
            stroke: None,
        })
        .unwrap();
    let s_a2 = make_stroke(c, owner_a, next_num(), 4);
    let s_b2 = make_stroke(c, owner_b, next_num(), 4);
    worker_a.send(Command::Edit { canvas: c, action: Edit::AddStroke { stroke: s_a2 } }).unwrap();
    worker_b.send(Command::Edit { canvas: c, action: Edit::AddStroke { stroke: s_b2 } }).unwrap();
    wait_world(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 4));
    wait_world(&worker_b, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 4));
    wait_condition(Duration::from_secs(3), || {
        while worker_a.poll().is_ok() {}
        while worker_b.poll().is_ok() {}
        proxy.metrics.http_presence_calls.load(Ordering::SeqCst) > http_pres_base && proxy.metrics.http_info_calls.load(Ordering::SeqCst) > info_before_drop
    });

    // Re-enable WS -> both workers auto-reconnect and continue syncing via WS push.
    let upgrades_before_reconnect = proxy.metrics.ws_upgrades.load(Ordering::SeqCst);
    proxy.metrics.ws_reject_503.store(false, Ordering::Release);
    wait_condition(Duration::from_secs(8), || {
        while worker_a.poll().is_ok() {}
        while worker_b.poll().is_ok() {}
        proxy.metrics.ws_upgrades.load(Ordering::SeqCst) >= upgrades_before_reconnect + 2
    });
    std::thread::sleep(Duration::from_millis(80));

    let s_a3 = make_stroke(c, owner_a, next_num(), 4);
    worker_a.send(Command::Edit { canvas: c, action: Edit::AddStroke { stroke: s_a3 } }).unwrap();
    wait_world(&worker_b, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 5));

    // 3. Owner Remove synchronously kicks Peer B's WS (Kicked + Close 1008) and denies subsequent reconnect.
    let mut ws_b_inspect = rt.block_on(async {
        let mut ws = RawWsClient::connect(service.address, &cred_b).await;
        ws.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
        assert_eq!(ws.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 5 });
        ws
    });

    transport.call_world(&endpoint, &cred_a, &Request { version: VERSION, action: Action::Remove { canvas: c, member: owner_b } }).unwrap();

    rt.block_on(async {
        let kicked = ws_b_inspect.expect_kicked_and_closed().await;
        assert_eq!(kicked, WsServerFrame::Kicked { canvas: Some(c), room: None, reason: "revoked".into() });
    });
    wait_world(&worker_b, Duration::from_secs(5), |ev| matches!(ev, Event::Revoked { canvas: rc } if rc == c));

    rt.block_on(async {
        let mut ws_b_retry = RawWsClient::connect(service.address, &cred_b).await;
        ws_b_retry.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
        ws_b_retry.expect_kicked_and_closed().await;
    });

    drop(worker_a);
    drop(worker_b);
    rt.block_on(async {
        proxy.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
    });
}

#[test]
fn wave2_gzip_and_compact_chunk_egress_reduction() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let root = tempfile::tempdir().unwrap();
    let chunk = realistic_png_chunk_32k();
    let chunk_hash = AssetHash::new(&format!("{:x}", Sha256::digest(&chunk))).unwrap();
    let scene_chunk_hash = SceneAssetHash::new(chunk_hash.as_str()).unwrap();
    let room = RoomId::new(&hex32(55)).unwrap();
    let req_id = RequestId::new(&hex32(56)).unwrap();
    let op_id = OpId::new(&hex32(57)).unwrap();
    let c = canvas(99);
    let author = owner(1);
    let dev = DeviceId::new(&hex32(101)).unwrap();

    // 1. Party Upload (32 KiB PNG/raster): legacy JSON integer array vs v3 serde_b64 + gzip.
    let upload_legacy = serde_json::to_vec(&json!({
        "protocol_version": 2,
        "request_id": req_id.as_str(),
        "operation": {
            "kind": "upload",
            "room": room.as_str(),
            "hash": chunk_hash.as_str(),
            "total": CHUNK_BYTES as u64,
            "offset": 0,
            "bytes": &chunk,
            "finish": true,
        }
    }))
    .unwrap();
    let upload_v3 = serde_json::to_vec(&RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: req_id,
        operation: Operation::Upload { room, hash: chunk_hash, total: CHUNK_BYTES as u64, offset: 0, bytes: chunk.clone(), finish: true },
    })
    .unwrap();
    let upload_v3_gz = gzip_bytes(&upload_v3);
    let upload_raw_red = reduction_pct(upload_legacy.len(), upload_v3.len());
    let upload_gz_red = reduction_pct(upload_legacy.len(), upload_v3_gz.len());

    // 2. Party AssetChunk (32 KiB): legacy JSON integer array vs v3 serde_b64 + gzip.
    let asset_legacy = serde_json::to_vec(&json!({
        "kind": "asset_chunk",
        "bytes": &chunk,
        "total": CHUNK_BYTES as u64,
    }))
    .unwrap();
    let asset_v3_resp = RpcResponse::AssetChunk { bytes: chunk.clone(), total: CHUNK_BYTES as u64 };
    let asset_v3 = serde_json::to_vec(&asset_v3_resp).unwrap();
    let asset_v3_gz = gzip_bytes(&asset_v3);
    let asset_raw_red = reduction_pct(asset_legacy.len(), asset_v3.len());
    let asset_gz_red = reduction_pct(asset_legacy.len(), asset_v3_gz.len());

    // 3. World MediaChunk (32 KiB): legacy JSON integer array vs v5 serde_b64 + gzip.
    let media_legacy = serde_json::to_vec(&json!({
        "kind": "media_chunk",
        "bytes": &chunk,
        "total": MAX_MEDIA_CHUNK_BYTES as u64,
    }))
    .unwrap();
    let media_v5_resp = Response::MediaChunk { bytes: chunk.clone(), total: MAX_MEDIA_CHUNK_BYTES as u64 };
    let media_v5 = serde_json::to_vec(&media_v5_resp).unwrap();
    let media_v5_gz = gzip_bytes(&media_v5);
    let media_raw_red = reduction_pct(media_legacy.len(), media_v5.len());
    let media_gz_red = reduction_pct(media_legacy.len(), media_v5_gz.len());

    // 4. World ImportChunk (32 KiB): legacy JSON integer array vs v5 serde_b64 + gzip.
    let import_legacy = serde_json::to_vec(&json!({
        "version": 4,
        "action": {
            "kind": "import_chunk",
            "id": op_id.as_str(),
            "object": { "kind": "manifest" },
            "offset": 0,
            "bytes": &chunk,
        }
    }))
    .unwrap();
    let import_v5 = serde_json::to_vec(&Request {
        version: VERSION,
        action: Action::ImportChunk { id: op_id, object: photocraft_scene::world_protocol::ImportObject::Manifest {}, offset: 0, bytes: chunk.clone() },
    })
    .unwrap();
    let import_v5_gz = gzip_bytes(&import_v5);
    let import_raw_red = reduction_pct(import_legacy.len(), import_v5.len());
    let import_gz_red = reduction_pct(import_legacy.len(), import_v5_gz.len());

    // 5. 50-stroke Events response: uncompressed JSON vs gzip over HTTP.
    let mut events = Vec::with_capacity(50);
    for i in 1..=50_u64 {
        let stroke = make_stroke(c, author, 50_000 + u128::from(i), 24);
        events.push(AcceptedOp {
            revision: i,
            op: WorldOp {
                id: OpId::new(&hex32(60_000 + u128::from(i))).unwrap(),
                canvas: c,
                author,
                device: dev,
                sequence: i,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke },
            },
        });
    }
    let events_resp = Response::Events { events, through: 50, next: None };
    let events_raw = serde_json::to_vec(&events_resp).unwrap();
    let events_gz = gzip_bytes(&events_raw);
    let events_gz_red = reduction_pct(events_raw.len(), events_gz.len());

    // Verify real HTTP Transport round-trip with gzip Content-Encoding on AssetChunk, MediaChunk, and 50-stroke Events.
    let serve_gz = |gz_body: Vec<u8>| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let (split, len) = loop {
                let n = stream.read(&mut tmp).unwrap();
                assert_ne!(n, 0);
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let hdr = std::str::from_utf8(&buf[..pos]).unwrap();
                    assert!(hdr.to_ascii_lowercase().contains("accept-encoding:") && hdr.to_ascii_lowercase().contains("gzip"));
                    let len = hdr
                        .lines()
                        .find_map(|l| {
                            l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    break (pos + 4, len);
                }
            };
            while buf.len() < split + len {
                let n = stream.read(&mut tmp).unwrap();
                assert_ne!(n, 0);
                buf.extend_from_slice(&tmp[..n]);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                gz_body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&gz_body).unwrap();
            gz_body.len()
        });
        (format!("http://{addr}"), handle)
    };

    let transport = Transport::new(None).unwrap();
    let cred = token64(777);

    let (ep_asset, h_asset) = serve_gz(asset_v3_gz.clone());
    let got_asset = transport
        .call(
            &ep_asset,
            &cred,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: RequestId::new(&hex32(1)).unwrap(),
                operation: Operation::Fetch { room, hash: chunk_hash, offset: 0 },
            },
        )
        .unwrap();
    let wire_asset_gz = h_asset.join().unwrap();
    assert_eq!(got_asset, asset_v3_resp);

    let (ep_media, h_media) = serve_gz(media_v5_gz.clone());
    let got_media = transport
        .call_world(&ep_media, &cred, &Request { version: VERSION, action: Action::FetchMedia { canvas: c, hash: scene_chunk_hash, offset: 0 } })
        .unwrap();
    let wire_media_gz = h_media.join().unwrap();
    assert!(matches!(got_media, Response::MediaChunk { bytes, .. } if bytes == chunk));

    let (ep_events, h_events) = serve_gz(events_gz.clone());
    let got_events = transport
        .call_world(&ep_events, &cred, &Request { version: VERSION, action: Action::Events { canvas: c, after: 0, through: None, limit: 50 } })
        .unwrap();
    let wire_events_gz = h_events.join().unwrap();
    assert!(matches!(got_events, Response::Events { events, through: 50, .. } if events.len() == 50));

    // Also confirm real RunningService returns HTTP 426 Upgrade Required on legacy v4/v2 requests.
    rt.block_on(async {
        let service = server::spawn("127.0.0.1:0".parse().unwrap(), root.path().join("v426.sqlite3"), StoreOptions::default()).await.unwrap();
        let http = reqwest::Client::new();
        let legacy_world_body = serde_json::to_vec(&json!({"version": 4, "action": {"kind": "identity"}})).unwrap();
        let legacy_world = http
            .post(format!("http://{}/v1/canvas", service.address))
            .bearer_auth(&cred)
            .body(legacy_world_body)
            .header("content-type", "application/json")
            .send()
            .await
            .unwrap();
        assert_eq!(legacy_world.status(), reqwest::StatusCode::UPGRADE_REQUIRED);
        let legacy_party_body = serde_json::to_vec(&json!({
            "protocol_version": 2,
            "request_id": req_id.as_str(),
            "operation": { "kind": "poll", "room": room.as_str(), "after_revision": 0 }
        }))
        .unwrap();
        let legacy_party = http
            .post(format!("http://{}/v1/rpc", service.address))
            .bearer_auth(&cred)
            .body(legacy_party_body)
            .header("content-type", "application/json")
            .send()
            .await
            .unwrap();
        assert_eq!(legacy_party.status(), reqwest::StatusCode::UPGRADE_REQUIRED);
        service.shutdown().await.unwrap();
    });

    println!(
        "WAVE2_EGRESS_REPORT:\n  \
         Upload (32 KiB PNG/raster): baseline={} B -> serde_b64={} B ({:.2}% raw reduction), gzip={} B ({:.2}% gzip reduction)\n  \
         AssetChunk (32 KiB):        baseline={} B -> serde_b64={} B ({:.2}% raw reduction), wire_gzip={} B ({:.2}% gzip reduction)\n  \
         MediaChunk (32 KiB):        baseline={} B -> serde_b64={} B ({:.2}% raw reduction), wire_gzip={} B ({:.2}% gzip reduction)\n  \
         ImportChunk (32 KiB):       baseline={} B -> serde_b64={} B ({:.2}% raw reduction), gzip={} B ({:.2}% gzip reduction)\n  \
         Events (50 strokes):        baseline={} B -> wire_gzip={} B ({:.2}% gzip reduction)",
        upload_legacy.len(),
        upload_v3.len(),
        upload_raw_red,
        upload_v3_gz.len(),
        upload_gz_red,
        asset_legacy.len(),
        asset_v3.len(),
        asset_raw_red,
        wire_asset_gz,
        asset_gz_red,
        media_legacy.len(),
        media_v5.len(),
        media_raw_red,
        wire_media_gz,
        media_gz_red,
        import_legacy.len(),
        import_v5.len(),
        import_raw_red,
        import_v5_gz.len(),
        import_gz_red,
        events_raw.len(),
        wire_events_gz,
        events_gz_red,
    );

    assert!(upload_raw_red >= 60.0 && upload_gz_red >= 60.0);
    assert!(asset_raw_red >= 60.0 && asset_gz_red >= 60.0);
    assert!(media_raw_red >= 60.0 && media_gz_red >= 60.0);
    assert!(import_raw_red >= 60.0 && import_gz_red >= 60.0);
    assert!(events_gz_red >= 60.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wave2_simulated_rtt_ws_presence_and_revision_latency() {
    let root = tempfile::tempdir().unwrap();
    let service = server::spawn("127.0.0.1:0".parse().unwrap(), root.path().join("rtt.sqlite3"), StoreOptions::default()).await.unwrap();
    let proxy = TcpProxy::spawn(service.address, Duration::from_millis(50)).await;
    let endpoint = proxy.endpoint();
    let http = reqwest::Client::new();

    // Pair Owner 1 and Member 2 directly against service, then drive WS + Append through 100ms RTT proxy.
    for n in [1_u128, 2] {
        let req = RpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: RequestId::new(&hex32(next_num())).unwrap(),
            operation: Operation::Pair {
                participant: Participant {
                    id: ParticipantId::new(&hex32(n)).unwrap(),
                    device: PartyDevice::new(&hex32(1000 + n)).unwrap(),
                    display_name: format!("RTT Player {n}"),
                },
                credential: token64(n),
            },
        };
        let r = http.post(format!("http://{}/v1/rpc", service.address)).json(&req).send().await.unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::OK);
    }

    let c = canvas(77);
    let r = http
        .post(format!("http://{}/v1/canvas", service.address))
        .bearer_auth(token64(1))
        .json(&Request { version: VERSION, action: Action::Create { canvas: c, name: "RTT Canvas".into() } })
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::OK);

    let inv_id = OpId::new(&hex32(next_num())).unwrap();
    let inv_secret = token64(next_num());
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let r = http
        .post(format!("http://{}/v1/canvas", service.address))
        .bearer_auth(token64(1))
        .json(&Request {
            version: VERSION,
            action: Action::Invite { canvas: c, id: inv_id, recipient: owner(2), secret: inv_secret.clone(), expires_at_ms: now_ms + 120_000 },
        })
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let r = http
        .post(format!("http://{}/v1/canvas", service.address))
        .bearer_auth(token64(2))
        .json(&Request { version: VERSION, action: Action::Accept { canvas: c, id: inv_id, secret: inv_secret } })
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::OK);

    let mut ws1 = RawWsClient::connect(proxy.addr, &token64(1)).await;
    let mut ws2 = RawWsClient::connect(proxy.addr, &token64(2)).await;
    ws1.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert_eq!(ws1.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });
    ws2.send_client_frame(&WsClientFrame::SubscribeCanvas { canvas: c, epoch: 1 }).await;
    assert_eq!(ws2.recv_server_frame().await, WsServerFrame::SubscribedCanvas { canvas: c, epoch: 1, revision: 0 });

    const TRIALS: usize = 12;
    let mut presence_ms = Vec::with_capacity(TRIALS);
    let mut revision_ms = Vec::with_capacity(TRIALS);

    // Warm up 1 presence + 1 revision frame.
    ws1.send_client_frame(&WsClientFrame::Presence {
        canvas: c,
        epoch: 1,
        camera: coordinates::home(c),
        preview: vec![],
        cursor: Some(coordinates::point(&RegionKey::default(), [1.0, 1.0]).unwrap()),
        active_layer: 0,
        stroke: None,
    })
    .await;
    let _ = ws2.recv_server_frame().await;

    for i in 1..=TRIALS {
        let t_pres = Instant::now();
        ws1.send_client_frame(&WsClientFrame::Presence {
            canvas: c,
            epoch: 1,
            camera: coordinates::home(c),
            preview: vec![],
            cursor: Some(coordinates::point(&RegionKey::default(), [i as f64 * 5.0, 2.0]).unwrap()),
            active_layer: 0,
            stroke: None,
        })
        .await;
        match ws2.recv_server_frame().await {
            WsServerFrame::CanvasPresence { canvas: pc, peers } if pc == c && peers.iter().any(|p| p.profile == owner(1)) => {}
            other => panic!("expected CanvasPresence, got {other:?}"),
        }
        presence_ms.push(t_pres.elapsed().as_secs_f64() * 1000.0);

        let seq = i as u64;
        let op = WorldOp {
            id: OpId::new(&hex32(next_num())).unwrap(),
            canvas: c,
            author: owner(1),
            device: DeviceId::new(&hex32(1001)).unwrap(),
            sequence: seq,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: make_stroke(c, owner(1), next_num(), 4) },
        };
        let t_rev = Instant::now();
        let resp = http
            .post(format!("{endpoint}/v1/canvas"))
            .bearer_auth(token64(1))
            .json(&Request { version: VERSION, action: Action::Append { operation: op } })
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        loop {
            match ws2.recv_server_frame().await {
                WsServerFrame::CanvasPresence { .. } => continue,
                WsServerFrame::CanvasRevision { canvas: rc, revision, epoch: 1 } if rc == c && revision == seq => break,
                other => panic!("expected CanvasRevision {seq}, got {other:?}"),
            }
        }
        revision_ms.push(t_rev.elapsed().as_secs_f64() * 1000.0);
    }

    presence_ms.sort_by(|a, b| a.total_cmp(b));
    revision_ms.sort_by(|a, b| a.total_cmp(b));
    let pres_p50 = percentile_ms(&presence_ms, 0.50);
    let pres_p95 = percentile_ms(&presence_ms, 0.95);
    let pres_max = presence_ms.last().copied().unwrap_or(0.0);
    let rev_p50 = percentile_ms(&revision_ms, 0.50);
    let rev_p95 = percentile_ms(&revision_ms, 0.95);
    let rev_max = revision_ms.last().copied().unwrap_or(0.0);

    println!(
        "WAVE2_RTT_100MS_REPORT (50ms each way, {TRIALS} trials):\n  \
         WS CanvasPresence fanout: p50={pres_p50:.2} ms, p95={pres_p95:.2} ms, max={pres_max:.2} ms\n  \
         WS CanvasRevision push:   p50={rev_p50:.2} ms, p95={rev_p95:.2} ms, max={rev_max:.2} ms"
    );

    assert!(pres_p50 >= 90.0, "expected >= 90ms simulated RTT on presence, got {pres_p50:.2} ms");
    assert!(rev_p50 >= 90.0, "expected >= 90ms simulated RTT on revision push, got {rev_p50:.2} ms");
    assert!(pres_p95 < 250.0, "presence p95 exceeded 250ms: {pres_p95:.2} ms");
    assert!(rev_p95 < 250.0, "revision push p95 exceeded 250ms: {rev_p95:.2} ms");

    proxy.shutdown().await;
    tokio::time::timeout(Duration::from_secs(5), service.shutdown()).await.unwrap().unwrap();
}
