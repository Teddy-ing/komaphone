use super::loop_task::ws_config;
use super::*;
use futures_util::{SinkExt, StreamExt};
use photocraft_scene::world_protocol::{MAX_WS_FRAME_BYTES, WsServerFrame};
use photocraft_scene::{OwnerId, Point, Wide, coordinates};
use std::sync::atomic::AtomicUsize;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::{Message, frame::coding::CloseCode};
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
                    active_layer: 0,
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
        active_layer: 0,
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

#[test]
fn ws_client_public_tls_connect_does_not_panic_and_sends_tls_client_hello() {
    use std::io::Read;

    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = std_listener.local_addr().unwrap();
    let endpoint = format!("https://{addr}");
    let saw_tls_hello = Arc::new(AtomicBool::new(false));
    let saw_tls_hello_srv = Arc::clone(&saw_tls_hello);

    let srv = std::thread::spawn(move || {
        let (mut stream, _) = std_listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut prefix = [0u8; 2];
        if stream.read_exact(&mut prefix).is_ok() && prefix[0] == 0x16 && prefix[1] == 0x03 {
            saw_tls_hello_srv.store(true, Ordering::SeqCst);
        }
    });

    let client = WsClient::start(WsConnectConfig {
        endpoint,
        credential: "a".repeat(64),
        trusted_certificate_pem: None,
        auth: test_auth(),
        on_wake: Arc::new(|| {}),
        keepalive_interval: KEEPALIVE_INTERVAL,
        read_idle_timeout: READ_IDLE_TIMEOUT,
    })
    .unwrap();

    srv.join().unwrap();
    assert!(saw_tls_hello.load(Ordering::SeqCst), "public https:// WebSocket client must initialize TLS without panicking and send a TLS ClientHello");
    drop(client);
}
