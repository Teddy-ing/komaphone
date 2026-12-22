#![cfg(not(target_arch = "wasm32"))]

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use photocraft_color::BlendMode;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_engine::{
    Session,
    paint::presets,
    scene::LAYER_COUNT,
    scene::shared::media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance},
    scene::shared::{AcceptedOp, DeviceId, Edit, MediaId, OpId, SharedStroke, SourceId, WorldOp, WorldState},
    scene::spatial::{TILE_APRON, TILE_PHYSICAL, TileKey, WorldRect, select_target_lod},
    scene::world_protocol::{self as wire, Action, CanvasSummary, Peer, PreviewStyle, Response},
    scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates},
    world_brush::{LiveTileBrush, to_stroke_brush},
    world_media::{WorldRenderer, render_view, rgba8},
    world_tiles::{
        DirtyLog, LayerTileComposeParams, LayerTileKey, RgbaFrame, SceneDirtyDelta, ScopeKey, TileBudget, TileComposeParams, WorldSceneIndex, WorldTileManager,
        compose_world_layer_tile, compose_world_tile, flatten_layer_tiles_cpu,
    },
};
use photocraft_party::protocol::RpcResponse;
use photocraft_room_client::world_worker::{Command, Event, WorldAccess, WorldWorker};
use photocraft_room_client::{CredentialStore, Outbox};

fn flatten_world_layers(world: &WorldState, tile: TileKey, hidden_layers: u8, layer_bufs: &[Option<&[u8]>; LAYER_COUNT]) -> Vec<u8> {
    let mut stack = Vec::new();
    for &l in &world.layer_order {
        if (hidden_layers & (1u8 << l)) != 0 {
            continue;
        }
        let meta = &world.layers[usize::from(l)];
        if meta.opacity <= 0.0 {
            continue;
        }
        if let Some(px) = layer_bufs[usize::from(l)] {
            stack.push((meta.blend_mode, meta.opacity, px));
        }
    }
    flatten_layer_tiles_cpu(tile, &stack, false)
}

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn cid(n: u128) -> CanvasId {
    CanvasId::new(&hex(n)).unwrap()
}

fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(n)).unwrap()
}

fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex(n)).unwrap()
}

fn sid(n: u128) -> StrokeId {
    StrokeId::new(&hex(n)).unwrap()
}

fn opid(n: u128) -> OpId {
    OpId::new(&hex(n)).unwrap()
}

#[derive(Default, Clone)]
struct TestCredentials(Arc<Mutex<BTreeMap<(String, String), String>>>);

impl CredentialStore for TestCredentials {
    fn get(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(&(namespace.into(), key.into())).cloned())
    }
    fn set(&self, namespace: &str, key: &str, secret: &str) -> photocraft_room_client::Result<()> {
        self.0.lock().unwrap().insert((namespace.into(), key.into()), secret.into());
        Ok(())
    }
    fn remove(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<()> {
        self.0.lock().unwrap().remove(&(namespace.into(), key.into()));
        Ok(())
    }
}

fn make_access(root: &std::path::Path, name: &str, endpoint: &str) -> (WorldAccess, String, OwnerId, DeviceId) {
    let mut room = Outbox::open(root.join(format!("{name}.db")), Box::new(TestCredentials::default())).unwrap();
    room.configure(endpoint, name).unwrap();
    let pair = room.next().unwrap().unwrap();
    let photocraft_party::protocol::Operation::Pair { credential, .. } = &pair.operation else {
        panic!("expected Pair operation");
    };
    let cred = credential.clone();
    let participant = room.status().profile.unwrap();
    room.acknowledge(&pair, &RpcResponse::Paired { participant: participant.clone() }).unwrap();
    let access = WorldAccess::from_room(&room).unwrap().unwrap();
    let profile = access.scope().profile;
    let device = access.scope().device;
    (access, cred, profile, device)
}

fn read_world_request(socket: &mut TcpStream) -> Option<(Option<String>, wire::Request)> {
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let n = socket.read(&mut buffer).unwrap();
        if n == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..n]);
        assert!(bytes.len() < wire::MAX_REQUEST_BYTES + 8192);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let header = String::from_utf8_lossy(&bytes[..end]);
            if header.lines().next().is_some_and(|line| line.starts_with("GET /v1/ws")) {
                let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                return None;
            }
            let auth =
                header.lines().find_map(|line| line.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("authorization")).map(|(_, v)| v.trim().to_owned()));
            let length = header
                .lines()
                .find_map(|line| {
                    line.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).map(|(_, v)| v.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            if bytes.len() >= end + 4 + length {
                let req = wire::Request::decode(&bytes[end + 4..end + 4 + length]).unwrap();
                return Some((auth, req));
            }
        }
    }
}

fn write_world_response(socket: &mut TcpStream, response: &Response) {
    let body = serde_json::to_vec(response).unwrap();
    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = socket.write_all(head.as_bytes());
    let _ = socket.write_all(&body);
}

fn simple_stroke(canvas: CanvasId, owner_id: OwnerId, stroke_id: StrokeId, points: Vec<[f64; 2]>, color: [f32; 4], width: f64, erase: bool) -> Stroke {
    Stroke {
        id: stroke_id,
        canvas,
        owner: owner_id,
        revision: 0,
        anchor: RegionKey::default(),
        points,
        width,
        color: Srgba { rgba: color },
        erase,
        preserve_alpha: false,
        brush: None,
        samples: None,
        layer: 0,
    }
}

fn wait_worker(worker: &WorldWorker, timeout: Duration, mut cond: impl FnMut(Event) -> bool) {
    let start = Instant::now();
    loop {
        while let Ok(ev) = worker.poll() {
            if let Event::Error { ref message, .. } = ev {
                panic!("unexpected WorldWorker Event::Error: {message}");
            }
            if cond(ev) {
                return;
            }
        }
        assert!(start.elapsed() < timeout, "WorldWorker timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct ServerPresence {
    stream: OpId,
    profile: OwnerId,
    device: DeviceId,
    serial: u64,
    observation: u64,
    peer: Option<Peer>,
    completed: VecDeque<StrokeId>,
}

struct LoopbackWorldState {
    world: WorldState,
    peers: BTreeMap<DeviceId, ServerPresence>,
    next_stream_num: u128,
    delay_events_ms: u64,
    delay_presence_ms: u64,
    hold_events: bool,
    events_calls: usize,
    presence_updates: usize,
}

#[test]
fn probe_1_loopback_presence_flood_during_incomplete_catchup_and_over_130_strokes() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let (access_a, cred_a, owner_a, dev_a) = make_access(root.path(), "client_a", &endpoint);
    let (_access_b, _cred_b, owner_b, dev_b) = make_access(root.path(), "client_b", &endpoint);
    let canvas = cid(0x101);

    let mut initial_world = WorldState::new(canvas, owner_a, "Stress Canvas".into()).unwrap();
    let s0 = simple_stroke(canvas, owner_a, sid(1), vec![[0.0, 0.0], [10.0, 10.0]], [0.0, 0.0, 0.0, 1.0], 4.0, false);
    initial_world
        .apply(&AcceptedOp {
            revision: 1,
            op: WorldOp { id: opid(1), canvas, author: owner_a, device: dev_a, sequence: 1, authority_epoch: 1, action: Edit::AddStroke { stroke: s0 } },
        })
        .unwrap();

    let state = Arc::new(Mutex::new(LoopbackWorldState {
        world: initial_world,
        peers: BTreeMap::new(),
        next_stream_num: 1,
        delay_events_ms: 0,
        delay_presence_ms: 0,
        hold_events: false,
        events_calls: 0,
        presence_updates: 0,
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let auth_map = Arc::new(Mutex::new(BTreeMap::from([(format!("Bearer {cred_a}"), (owner_a, dev_a)), ("Bearer peer_b".to_owned(), (owner_b, dev_b))])));

    let server_state = Arc::clone(&state);
    let server_stop = Arc::clone(&stop);
    let server_auth = Arc::clone(&auth_map);
    let server = std::thread::spawn(move || {
        let mut workers = Vec::new();
        while !server_stop.load(Ordering::Acquire) {
            let (mut socket, _) = match listener.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            let st = Arc::clone(&server_state);
            let am = Arc::clone(&server_auth);
            let st_stop = Arc::clone(&server_stop);
            workers.push(std::thread::spawn(move || {
                let Some((auth, req)) = read_world_request(&mut socket) else {
                    return;
                };
                let (actor_owner, actor_dev) = *am.lock().unwrap().get(auth.as_deref().unwrap_or("")).unwrap();
                let resp = match req.action {
                    Action::List { .. } => Response::Canvases { items: vec![], next: None },
                    Action::Info { .. } => {
                        let g = st.lock().unwrap();
                        Response::Canvas {
                            info: CanvasSummary {
                                canvas,
                                owner: g.world.owner,
                                name: g.world.name.clone(),
                                import_origin: None,
                                initial_name: g.world.name.clone(),
                                revision: g.world.revision,
                                epoch: 1,
                                updated_ms: 0,
                            },
                        }
                    }
                    Action::Events { after, through, limit, .. } => {
                        loop {
                            let (hold, delay) = {
                                let g = st.lock().unwrap();
                                (g.hold_events, g.delay_events_ms)
                            };
                            if !hold || st_stop.load(Ordering::Acquire) {
                                if delay > 0 {
                                    std::thread::sleep(Duration::from_millis(delay));
                                }
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        let mut g = st.lock().unwrap();
                        g.events_calls += 1;
                        let events = g.world.events_after(after, limit as usize).unwrap().to_vec();
                        Response::Events { events, through: through.unwrap_or(g.world.revision), next: None }
                    }
                    Action::Append { operation } => {
                        let mut g = st.lock().unwrap();
                        let rev = g.world.revision + 1;
                        let event = AcceptedOp { revision: rev, op: operation.clone() };
                        g.world.apply(&event).unwrap();
                        if let Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } = &operation.action {
                            for sp in g.peers.values_mut() {
                                if sp.device == operation.device && !sp.completed.contains(&stroke.id) {
                                    if sp.completed.len() >= 128 {
                                        sp.completed.pop_front();
                                    }
                                    sp.completed.push_back(stroke.id);
                                }
                            }
                        }
                        Response::Accepted { event: Box::new(event) }
                    }
                    Action::PresenceOpen { canvas: c, epoch, nonce } => {
                        let mut g = st.lock().unwrap();
                        let stream = opid(0xAA00 + g.next_stream_num);
                        g.next_stream_num += 1;
                        g.peers.insert(
                            actor_dev,
                            ServerPresence {
                                stream,
                                profile: actor_owner,
                                device: actor_dev,
                                serial: 0,
                                observation: 0,
                                peer: None,
                                completed: VecDeque::new(),
                            },
                        );
                        Response::PresenceReady { canvas: c, epoch, nonce, stream }
                    }
                    Action::PresenceUpdate { canvas: c, stream, serial, camera, preview, cursor, active_layer, stroke, .. } => {
                        let delay = st.lock().unwrap().delay_presence_ms;
                        if delay > 0 {
                            std::thread::sleep(Duration::from_millis(delay));
                        }
                        let mut g = st.lock().unwrap();
                        g.presence_updates += 1;
                        let entry = g.peers.get_mut(&actor_dev).unwrap();
                        assert_eq!(entry.stream, stream);
                        entry.observation += 1;
                        let obs = entry.observation;
                        if serial > entry.serial {
                            entry.serial = serial;
                            let mut st_opt = stroke;
                            let mut pv = preview;
                            if st_opt.as_ref().is_some_and(|s| entry.completed.contains(&s.id)) {
                                st_opt = None;
                                pv.clear();
                            }
                            entry.peer = Some(Peer {
                                profile: entry.profile,
                                device: entry.device,
                                camera,
                                preview: pv,
                                cursor,
                                active_layer,
                                stroke: st_opt,
                                expires_at_ms: u64::MAX / 2,
                            });
                        }
                        let peers = g.peers.values().filter_map(|p| p.peer.clone()).collect();
                        Response::PresenceSnapshot { canvas: c, stream, observation: obs, peers }
                    }
                    Action::PresenceRead { canvas: c, stream } => {
                        let mut g = st.lock().unwrap();
                        let entry = g.peers.get_mut(&actor_dev).unwrap();
                        assert_eq!(entry.stream, stream);
                        entry.observation += 1;
                        let obs = entry.observation;
                        let peers = g.peers.values().filter_map(|p| p.peer.clone()).collect();
                        Response::PresenceSnapshot { canvas: c, stream, observation: obs, peers }
                    }
                    other => panic!("unexpected action in probe_1: {other:?}"),
                };
                write_world_response(&mut socket, &resp);
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let worker = WorldWorker::start(root.path().join("world_a.db"), None).unwrap();
    worker.send(Command::Access(Some(access_a))).unwrap();
    wait_worker(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { scope: Some(_), .. }));

    // Open and sync rev 1 so local snapshot + grant exist.
    worker.send(Command::Open(canvas)).unwrap();
    wait_worker(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 1));

    // Peer B actively appends strokes 2..=5 on the server, and we hold Action::Events so Client A's
    // WorldReplica becomes `!complete()` (info.revision == 5, accepted.revision == 1).
    {
        let mut g = state.lock().unwrap();
        g.hold_events = true;
        for i in 2..=5_u128 {
            let seq = g.world.next_sequence(dev_b).unwrap();
            let sb = simple_stroke(canvas, owner_b, sid(100 + i), vec![[i as f64, 0.0]], [0.0, 0.0, 1.0, 1.0], 4.0, false);
            g.world
                .apply(&AcceptedOp {
                    revision: i as u64,
                    op: WorldOp {
                        id: opid(100 + i),
                        canvas,
                        author: owner_b,
                        device: dev_b,
                        sequence: seq,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke: sb },
                    },
                })
                .unwrap();
        }
    }

    // Trigger Info poll so worker sees revision = 5 while Events is held -> replica.complete() == false!
    worker.send(Command::Request(Action::Info { canvas })).unwrap();
    let wait_events = Instant::now();
    while state.lock().unwrap().events_calls == 0 && wait_events.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(5));
    }

    // Flood 1000 rapid presence calls concurrently with Command::Edit while !complete()!
    for i in 0..1000_u32 {
        worker
            .presence(Action::Presence {
                canvas,
                epoch: 1,
                camera: coordinates::home(canvas),
                preview: vec![[f64::from(i), 2.0]],
                cursor: Some(Default::default()),
                active_layer: 0,
                stroke: Some(PreviewStyle {
                    id: sid(500),
                    anchor: RegionKey::default(),
                    width: 4.0,
                    color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
                    erase: false,
                    preserve_alpha: false,
                    brush: None,
                    samples: None,
                    layer: 0,
                }),
            })
            .expect("presence flood must never return Busy");
    }

    let edit_seq = worker
        .send(Command::Edit {
            canvas,
            action: Edit::AddStroke { stroke: simple_stroke(canvas, owner_a, sid(500), vec![[20.0, 20.0]], [1.0, 0.0, 0.0, 1.0], 6.0, false) },
        })
        .expect("Command::Edit must succeed without Busy or lockout while !complete()");

    wait_worker(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::Saved { sequence, .. } if sequence == edit_seq));

    // Release Events so Client A catches up and commits the pending edit cleanly.
    state.lock().unwrap().hold_events = false;
    wait_worker(&worker, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, pending: 0, .. } if canonical.revision == 6));

    // Now commit >130 sequential strokes (135 strokes) interspersed with live stroke presence previews,
    // verifying no `commit_wait` stall or dropped peer connection after 128 strokes!
    let mut post_128_presence_responses = 0usize;
    for k in 1..=135_u128 {
        let stroke_id = sid(1000 + k);
        let preview_seq = worker
            .presence(Action::Presence {
                canvas,
                epoch: 1,
                camera: coordinates::home(canvas),
                preview: vec![[k as f64, 5.0], [k as f64 + 1.0, 6.0]],
                cursor: None,
                active_layer: 0,
                stroke: Some(PreviewStyle {
                    id: stroke_id,
                    anchor: RegionKey::default(),
                    width: 4.0,
                    color: Srgba { rgba: [0.0, 0.5, 0.0, 1.0] },
                    erase: false,
                    preserve_alpha: false,
                    brush: None,
                    samples: None,
                    layer: 0,
                }),
            })
            .unwrap();
        let seq = worker
            .send(Command::Edit {
                canvas,
                action: Edit::AddStroke { stroke: simple_stroke(canvas, owner_a, stroke_id, vec![[k as f64, 5.0]], [0.0, 0.5, 0.0, 1.0], 4.0, false) },
            })
            .unwrap();
        let target_rev = 6 + k as u64;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_saved = false;
        let mut got_state = false;
        while !(got_saved && got_state) {
            assert!(Instant::now() < deadline, "timed out on stroke {k}");
            while let Ok(ev) = worker.poll() {
                match ev {
                    Event::Error { message, .. } => panic!("error on stroke {k}: {message}"),
                    Event::Saved { sequence, .. } if sequence == seq => got_saved = true,
                    Event::State { canonical, pending: 0, .. } if canonical.revision >= target_rev => got_state = true,
                    Event::Response { sequence, response: Response::Peers { .. } } if k > 128 && sequence == preview_seq => {
                        post_128_presence_responses += 1;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        if k > 128 {
            // Wait up to 150ms for presence response to confirm presence lane is NOT stalled at 128!
            let p_seq = worker
                .presence(Action::Presence {
                    canvas,
                    epoch: 1,
                    camera: coordinates::home(canvas),
                    preview: vec![],
                    cursor: Some(Default::default()),
                    active_layer: 0,
                    stroke: None,
                })
                .unwrap();
            let p_deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < p_deadline {
                let mut got = false;
                while let Ok(ev) = worker.poll() {
                    if let Event::Response { sequence, response: Response::Peers { .. } } = ev
                        && sequence == p_seq
                    {
                        post_128_presence_responses += 1;
                        got = true;
                    }
                }
                if got {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
    assert!(post_128_presence_responses >= 5, "presence stalled after 128 strokes (got {post_128_presence_responses} responses)");

    stop.store(true, Ordering::Release);
    drop(worker);
    server.join().unwrap();
}

#[test]
fn probe_1b_simulated_100ms_rtt_presence_and_commit_continuity() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());

    let (access_a, cred_a, owner_a, dev_a) = make_access(root.path(), "peer_a", &endpoint);
    let (access_b, cred_b, owner_b, dev_b) = make_access(root.path(), "peer_b", &endpoint);
    let canvas = cid(0x202);
    let world = WorldState::new(canvas, owner_a, "100ms RTT".into()).unwrap();

    let state = Arc::new(Mutex::new(LoopbackWorldState {
        world,
        peers: BTreeMap::new(),
        next_stream_num: 1,
        delay_events_ms: 100, // 100ms RTT on Events
        delay_presence_ms: 50,
        hold_events: false,
        events_calls: 0,
        presence_updates: 0,
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let auth_map = Arc::new(Mutex::new(BTreeMap::from([(format!("Bearer {cred_a}"), (owner_a, dev_a)), (format!("Bearer {cred_b}"), (owner_b, dev_b))])));

    let server_state = Arc::clone(&state);
    let server_stop = Arc::clone(&stop);
    let server_auth = Arc::clone(&auth_map);
    let server = std::thread::spawn(move || {
        let mut workers = Vec::new();
        while !server_stop.load(Ordering::Acquire) {
            let (mut socket, _) = match listener.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            let st = Arc::clone(&server_state);
            let am = Arc::clone(&server_auth);
            workers.push(std::thread::spawn(move || {
                let Some((auth, req)) = read_world_request(&mut socket) else {
                    return;
                };
                let (actor_owner, actor_dev) = *am.lock().unwrap().get(auth.as_deref().unwrap_or("")).unwrap();
                let resp = match req.action {
                    Action::List { .. } => Response::Canvases { items: vec![], next: None },
                    Action::Info { .. } => {
                        std::thread::sleep(Duration::from_millis(50));
                        let g = st.lock().unwrap();
                        Response::Canvas {
                            info: CanvasSummary {
                                canvas,
                                owner: g.world.owner,
                                name: g.world.name.clone(),
                                import_origin: None,
                                initial_name: g.world.name.clone(),
                                revision: g.world.revision,
                                epoch: 1,
                                updated_ms: 0,
                            },
                        }
                    }
                    Action::Events { after, through, limit, .. } => {
                        let delay = st.lock().unwrap().delay_events_ms;
                        std::thread::sleep(Duration::from_millis(delay));
                        let g = st.lock().unwrap();
                        Response::Events {
                            events: g.world.events_after(after, limit as usize).unwrap().to_vec(),
                            through: through.unwrap_or(g.world.revision),
                            next: None,
                        }
                    }
                    Action::Append { operation } => {
                        std::thread::sleep(Duration::from_millis(50));
                        let mut g = st.lock().unwrap();
                        let rev = g.world.revision + 1;
                        let event = AcceptedOp { revision: rev, op: operation.clone() };
                        g.world.apply(&event).unwrap();
                        // Match server Presence::committed contract: do NOT blank peer.stroke/preview!
                        if let Edit::AddStroke { stroke } = &operation.action {
                            for sp in g.peers.values_mut() {
                                if sp.device == operation.device && !sp.completed.contains(&stroke.id) {
                                    if sp.completed.len() >= 128 {
                                        sp.completed.pop_front();
                                    }
                                    sp.completed.push_back(stroke.id);
                                }
                            }
                        }
                        Response::Accepted { event: Box::new(event) }
                    }
                    Action::PresenceOpen { canvas: c, epoch, nonce } => {
                        let mut g = st.lock().unwrap();
                        let stream = opid(0xBB00 + g.next_stream_num);
                        g.next_stream_num += 1;
                        g.peers.insert(
                            actor_dev,
                            ServerPresence {
                                stream,
                                profile: actor_owner,
                                device: actor_dev,
                                serial: 0,
                                observation: 0,
                                peer: None,
                                completed: VecDeque::new(),
                            },
                        );
                        Response::PresenceReady { canvas: c, epoch, nonce, stream }
                    }
                    Action::PresenceUpdate { canvas: c, stream, serial, camera, preview, cursor, active_layer, stroke, .. } => {
                        std::thread::sleep(Duration::from_millis(50));
                        let mut g = st.lock().unwrap();
                        let entry = g.peers.get_mut(&actor_dev).unwrap();
                        entry.observation += 1;
                        let obs = entry.observation;
                        if serial > entry.serial {
                            entry.serial = serial;
                            let mut st_opt = stroke;
                            let mut pv = preview;
                            if st_opt.as_ref().is_some_and(|s| entry.completed.contains(&s.id)) {
                                st_opt = None;
                                pv.clear();
                            }
                            entry.peer = Some(Peer {
                                profile: entry.profile,
                                device: entry.device,
                                camera,
                                preview: pv,
                                cursor,
                                active_layer,
                                stroke: st_opt,
                                expires_at_ms: u64::MAX / 2,
                            });
                        }
                        let peers = g.peers.values().filter_map(|p| p.peer.clone()).collect();
                        Response::PresenceSnapshot { canvas: c, stream, observation: obs, peers }
                    }
                    Action::PresenceRead { canvas: c, stream } => {
                        std::thread::sleep(Duration::from_millis(50));
                        let mut g = st.lock().unwrap();
                        let entry = g.peers.get_mut(&actor_dev).unwrap();
                        entry.observation += 1;
                        let obs = entry.observation;
                        let peers = g.peers.values().filter_map(|p| p.peer.clone()).collect();
                        Response::PresenceSnapshot { canvas: c, stream, observation: obs, peers }
                    }
                    other => panic!("unexpected action in probe_1b: {other:?}"),
                };
                write_world_response(&mut socket, &resp);
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let worker_a = WorldWorker::start(root.path().join("wa.db"), None).unwrap();
    let worker_b = WorldWorker::start(root.path().join("wb.db"), None).unwrap();
    worker_a.send(Command::Access(Some(access_a))).unwrap();
    worker_b.send(Command::Access(Some(access_b))).unwrap();
    wait_worker(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { scope: Some(_), .. }));
    wait_worker(&worker_b, Duration::from_secs(5), |ev| matches!(ev, Event::Activated { scope: Some(_), .. }));
    worker_a.send(Command::Open(canvas)).unwrap();
    worker_b.send(Command::Open(canvas)).unwrap();
    wait_worker(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::State { .. }));
    wait_worker(&worker_b, Duration::from_secs(5), |ev| matches!(ev, Event::State { .. }));

    // Peer B engine state mirrors Session::worlds retention + deduplication.
    let mut peer_b_session = Session::new();
    peer_b_session.worlds.account = Some(Account { endpoint: endpoint.clone(), profile: owner_b, device: dev_b });
    let empty_world = Arc::new(WorldState::new(canvas, owner_a, "100ms RTT".into()).unwrap());
    peer_b_session.worlds.active = Some(Canvas {
        info: CanvasSummary {
            canvas,
            owner: owner_a,
            name: "100ms RTT".into(),
            import_origin: None,
            initial_name: "100ms RTT".into(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: empty_world.clone(),
        display: empty_world,
        pending: 0,
        viewer: Viewer { camera: coordinates::home(canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });

    let s1 = sid(0x777);
    // 1. Peer A streams S1 live preview.
    worker_a
        .presence(Action::Presence {
            canvas,
            epoch: 1,
            camera: coordinates::home(canvas),
            preview: vec![[10.0, 10.0], [30.0, 30.0]],
            cursor: Some(Default::default()),
            active_layer: 0,
            stroke: Some(PreviewStyle {
                id: s1,
                anchor: RegionKey::default(),
                width: 6.0,
                color: Srgba { rgba: [0.9, 0.1, 0.1, 1.0] },
                erase: false,
                preserve_alpha: false,
                brush: None,
                samples: None,
                layer: 0,
            }),
        })
        .unwrap();

    // Wait until Peer B observes S1 via PresenceRead.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_live = false;
    while !saw_live {
        assert!(Instant::now() < deadline, "Peer B never received Peer A's live stroke preview");
        let _ = worker_b.presence(Action::Peers { canvas });
        while let Ok(ev) = worker_b.poll() {
            if let Event::Response { response: Response::Peers { peers }, .. } = ev {
                peer_b_session.worlds.retain_peer_previews(canvas, &peers);
                peer_b_session.worlds.peers = peers;
                if peer_b_session.worlds.peers.iter().any(|p| p.stroke.as_ref().is_some_and(|s| s.id == s1)) {
                    saw_live = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // 2. Peer A commits S1 AND immediately sends Presence { stroke: None } (clearing draft)
    //    while Events on Peer B are delayed 100ms!
    worker_a
        .send(Command::Edit {
            canvas,
            action: Edit::AddStroke { stroke: simple_stroke(canvas, owner_a, s1, vec![[10.0, 10.0], [30.0, 30.0]], [0.9, 0.1, 0.1, 1.0], 6.0, false) },
        })
        .unwrap();
    wait_worker(&worker_a, Duration::from_secs(5), |ev| matches!(ev, Event::State { canonical, .. } if canonical.revision == 1));
    worker_a
        .presence(Action::Presence {
            canvas,
            epoch: 1,
            camera: coordinates::home(canvas),
            preview: vec![],
            cursor: Some(Default::default()),
            active_layer: 0,
            stroke: None,
        })
        .unwrap();

    // Peer B polls Peers + Info/Events until durable S1 arrives: MUST have 0 blank gap frames!
    let mut saw_none_before_durable = false;
    let mut durable_arrived = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !durable_arrived {
        assert!(Instant::now() < deadline, "Peer B never received durable Event::State for S1");
        let _ = worker_b.presence(Action::Peers { canvas });
        let _ = worker_b.send(Command::Request(Action::Info { canvas }));
        while let Ok(ev) = worker_b.poll() {
            match ev {
                Event::Response { response: Response::Peers { peers }, .. } => {
                    peer_b_session.worlds.retain_peer_previews(canvas, &peers);
                    peer_b_session.worlds.peers = peers;
                    let in_live_peers = peer_b_session.worlds.peers.iter().any(|p| p.stroke.as_ref().is_some_and(|s| s.id == s1));
                    let in_retained = peer_b_session.worlds.retained_peer_previews.contains_key(&(canvas, dev_a, s1));
                    let in_durable = peer_b_session.worlds.active.as_ref().unwrap().display.strokes.contains_key(&s1);
                    if !in_live_peers && !in_durable {
                        saw_none_before_durable = true;
                    }
                    assert!(in_live_peers || in_retained || in_durable, "0 blank frame gap invariant violated for StrokeId {s1:?}");
                }
                Event::State { info, canonical, display, pending, .. } if display.strokes.contains_key(&s1) => {
                    let active = peer_b_session.worlds.active.as_mut().unwrap();
                    active.info = info;
                    active.canonical = canonical;
                    active.display = display;
                    active.pending = pending;
                    peer_b_session.worlds.prune_retained_peer_previews();
                    durable_arrived = true;
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(saw_none_before_durable || durable_arrived);
    // EW-07: durable `Event::State` alone does NOT drop `retained_peer_previews` (avoiding blink while
    // the tile renderer prepares the new scene); pruning happens once the rendered scene contains S1.
    assert!(peer_b_session.worlds.active.as_ref().unwrap().display.strokes.contains_key(&s1));
    assert!(peer_b_session.worlds.retained_peer_previews.contains_key(&(canvas, dev_a, s1)));
    peer_b_session.worlds.prune_rendered_peer_previews(|c, id| c == canvas && id == s1);
    assert!(!peer_b_session.worlds.retained_peer_previews.contains_key(&(canvas, dev_a, s1)));

    stop.store(true, Ordering::Release);
    drop(worker_a);
    drop(worker_b);
    server.join().unwrap();
}

#[test]
fn probe_2a_shared_paper_differential_across_device_orders_blends_eraser_and_undo_redo() {
    let all = presets::builtin();
    let make_brush_stroke =
        |id: u128, writer: u128, color: [f32; 4], opacity: f32, erase: bool, behind: bool, mode: BlendMode, pts: Vec<[f64; 2]>, width: f32| {
            let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
            b.size = width;
            b.color = color;
            b.opacity = opacity;
            b.erase = erase;
            b.behind = behind;
            b.mode = mode;
            let sb = to_stroke_brush(&b, 1.0, false).unwrap();
            Stroke {
                id: sid(id),
                canvas: cid(1),
                owner: owner(10 + writer),
                revision: 0,
                anchor: RegionKey::default(),
                points: pts,
                width: f64::from(width),
                color: Srgba { rgba: color },
                erase,
                preserve_alpha: false,
                brush: Some(Box::new(sb)),
                samples: None,
                layer: 0,
            }
        };

    let push = |world: &mut WorldState, writer: u128, action: Edit| {
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(100 + writer)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: opid(50_000 + u128::from(rev)),
                    canvas: world.canvas,
                    author: owner(10 + writer),
                    device: dev(100 + writer),
                    sequence: seq,
                    authority_epoch: 1,
                    action,
                },
            })
            .unwrap();
    };

    for (dev_a, dev_b) in [(1u128, 99u128), (99u128, 1u128)] {
        let mut world = WorldState::new(cid(1), owner(10), "Shared Paper Differential".into()).unwrap();

        // Interleaved 25% and 50% opacity strokes + Behind + Multiply + >=8 Normal strokes (for DynamicSplitCache bands) + shared eraser!
        push(
            &mut world,
            dev_a,
            Edit::AddStroke {
                stroke: make_brush_stroke(1, dev_a, [1.0, 0.0, 0.0, 1.0], 0.25, false, false, BlendMode::Normal, vec![[20.0, 50.0], [110.0, 50.0]], 28.0),
            },
        );
        push(
            &mut world,
            dev_b,
            Edit::AddStroke {
                stroke: make_brush_stroke(2, dev_b, [0.0, 0.0, 1.0, 1.0], 0.50, false, false, BlendMode::Normal, vec![[65.0, 15.0], [65.0, 95.0]], 28.0),
            },
        );
        push(
            &mut world,
            dev_a,
            Edit::AddStroke {
                stroke: make_brush_stroke(3, dev_a, [0.0, 0.9, 0.1, 1.0], 0.50, false, true, BlendMode::Normal, vec![[30.0, 30.0], [90.0, 70.0]], 22.0),
            },
        );
        push(
            &mut world,
            dev_b,
            Edit::AddStroke {
                stroke: make_brush_stroke(4, dev_b, [0.9, 0.7, 0.1, 0.8], 0.80, false, false, BlendMode::Multiply, vec![[40.0, 25.0], [85.0, 75.0]], 20.0),
            },
        );
        for k in 0..9_u128 {
            push(
                &mut world,
                dev_a,
                Edit::AddStroke {
                    stroke: make_brush_stroke(
                        10 + k,
                        dev_a,
                        [0.2, 0.4, 0.8, 1.0],
                        0.25,
                        false,
                        false,
                        BlendMode::Normal,
                        vec![[25.0, 20.0 + k as f64 * 5.0], [45.0, 20.0 + k as f64 * 5.0]],
                        8.0,
                    ),
                },
            );
        }
        // Shared eraser by dev_b erasing across all prior strokes, including Band 0 + Band 1!
        let erase_id = sid(50);
        push(
            &mut world,
            dev_b,
            Edit::AddStroke { stroke: make_brush_stroke(50, dev_b, [0.0; 4], 1.0, true, false, BlendMode::Normal, vec![[65.0, 50.0]], 20.0) },
        );

        let view = Viewport { camera: coordinates::home(cid(1)), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let tile = TileKey::new(lod, 0, 0).unwrap();

        let check_parity = |w: &WorldState, label: &str| {
            let idx = Arc::new(WorldSceneIndex::new(w).unwrap());
            let mut no_media = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
            let params = TileComposeParams {
                index: &idx,
                tile,
                scope_gen: 1,
                validated_seq: w.revision,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                hidden_layers: 0,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            };
            let uncached = compose_world_tile(&params, &mut no_media).unwrap();
            let l0 = compose_world_layer_tile(
                &LayerTileComposeParams {
                    index: &idx,
                    key: LayerTileKey::new(tile, 0),
                    scope_gen: 1,
                    validated_seq: w.revision,
                    elapsed_ms: 0,
                    previews: &[],
                    live_brush: None,
                    live_blend: None,
                    patch_assets: None,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                &mut no_media,
            )
            .unwrap();
            let mut layer_slices: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
            layer_slices[0] = l0.rgba8.as_deref();
            let flattened = flatten_world_layers(w, tile, 0, &layer_slices);
            let max_flat_d = uncached.rgba8.iter().zip(&flattened).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
            assert!(max_flat_d <= 2, "{label}: per-layer compose + flatten diverged from oracle by {max_flat_d}/255");

            let exported = rgba8(&render_view(w, &view, 0, &mut |_| Err(photocraft_engine::EngineError::Other("no media".into()))).unwrap()).unwrap();
            for y in 15..95 {
                for x in 15..110 {
                    let exp_off = ((128 + y) * 256 + (128 + x)) * 4;
                    let tile_off = ((y + TILE_APRON as usize) * TILE_PHYSICAL as usize + (x + TILE_APRON as usize)) * 4;
                    for c in 0..4 {
                        assert!(
                            exported[exp_off + c].abs_diff(uncached.rgba8[tile_off + c]) <= 1,
                            "{label}: WorldRenderer vs compose_world_tile mismatch at ({x},{y}) ch {c}: {} vs {}",
                            exported[exp_off + c],
                            uncached.rgba8[tile_off + c]
                        );
                    }
                }
            }
        };

        check_parity(&world, "after shared erase");
        // Verify white paper at (65, 50)
        let center_export = rgba8(&render_view(&world, &view, 0, &mut |_| Err(photocraft_engine::EngineError::Other("no media".into()))).unwrap()).unwrap();
        let center_off = ((128 + 50) * 256 + (128 + 65)) * 4;
        assert_eq!(&center_export[center_off..center_off + 4], &[255, 255, 255, 255]);

        // Test live per-layer parity (`render_live_layer_tiles_nonblocking`) for BOTH Normal 50% stroke and Erase stroke!
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(
            ScopeKey::new(1, "https://fast-path.invalid", owner(10 + dev_a).as_str(), dev(100 + dev_a).as_str(), cid(1), None),
            Arc::new(WorldSceneIndex::new(&world).unwrap()),
        );
        mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, 0), 0, &mut |_| Ok(None)).unwrap();

        for live_stroke in [
            make_brush_stroke(901, dev_a, [0.1, 0.8, 0.2, 1.0], 0.50, false, false, BlendMode::Normal, vec![[50.0, 40.0], [80.0, 60.0]], 16.0),
            make_brush_stroke(902, dev_a, [0.0; 4], 1.0, true, false, BlendMode::Normal, vec![[20.0, 50.0], [50.0, 50.0]], 16.0),
        ] {
            let preview = SharedStroke {
                stroke: live_stroke.clone(),
                device: dev(100 + dev_a),
                provenance: None,
                visible: true,
                created_revision: 999,
                changed_revision: 999,
            };
            let mut lb = LiveTileBrush::new(&live_stroke, lod).unwrap();
            lb.prepare_tiles(&[tile]).unwrap();
            let raster_arg = lb.get_prepared_tile(tile).map(|(_, r)| (live_stroke.id, r));
            let live_res = mgr
                .render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, raster_arg)], live_stroke.id, 0, std::slice::from_ref(&preview), &mut |_| Ok(None))
                .unwrap();
            let oracle = compose_world_tile(
                &TileComposeParams {
                    index: mgr.scene().unwrap(),
                    tile,
                    scope_gen: 1,
                    validated_seq: world.revision,
                    elapsed_ms: 0,
                    previews: std::slice::from_ref(&preview),
                    live_brush: None,
                    live_blend: None,
                    hidden_layers: 0,
                    patch_assets: None,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                &mut |_| Ok(None),
            )
            .unwrap();
            let mut layer_slices: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
            layer_slices[0] = live_res[0].1.rgba8.as_deref();
            let flattened = flatten_world_layers(&world, tile, 0, &layer_slices);
            let max_d = flattened.iter().zip(&oracle.rgba8).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
            assert!(max_d <= 2, "Per-layer live compose diverged from full chronological compose by {max_d}/255");
        }

        // Undo shared eraser -> restores all underlying marks; Redo shared eraser -> erases again!
        push(&mut world, dev_b, Edit::SetStrokeVisible { stroke: erase_id, visible: false });
        check_parity(&world, "after undo shared erase");
        let after_undo_export = rgba8(&render_view(&world, &view, 0, &mut |_| Err(photocraft_engine::EngineError::Other("no media".into()))).unwrap()).unwrap();
        assert_ne!(&after_undo_export[center_off..center_off + 4], &[255, 255, 255, 255]);

        push(&mut world, dev_b, Edit::SetStrokeVisible { stroke: erase_id, visible: true });
        check_parity(&world, "after redo shared erase");
        let after_redo_export = rgba8(&render_view(&world, &view, 0, &mut |_| Err(photocraft_engine::EngineError::Other("no media".into()))).unwrap()).unwrap();
        assert_eq!(&after_redo_export[center_off..center_off + 4], &[255, 255, 255, 255]);
    }
}

#[test]
fn probe_2b_benchmark_fast_path_a_lower_vs_higher_device_id() {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = 18.0;
    let mut world = WorldState::new(cid(2), owner(1), "Perf Parity".into()).unwrap();
    let dev_low = 1_u128;
    let dev_high = 999_u128;

    for i in 0..200_u128 {
        let writer = if i % 2 == 0 { dev_low } else { dev_high };
        b.color = if writer == dev_low { [0.8, 0.2, 0.2, 1.0] } else { [0.2, 0.2, 0.8, 1.0] };
        let sb = to_stroke_brush(&b, 1.0, false).unwrap();
        let st = Stroke {
            id: sid(1000 + i),
            canvas: world.canvas,
            owner: owner(10 + writer),
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[10.0 + (i % 20) as f64 * 4.0, 20.0], [30.0 + (i % 20) as f64 * 4.0, 90.0]],
            width: 18.0,
            color: Srgba { rgba: b.color },
            erase: false,
            preserve_alpha: false,
            brush: Some(Box::new(sb)),
            samples: None,
            layer: 0,
        };
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(100 + writer)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: opid(10_000 + i),
                    canvas: world.canvas,
                    author: owner(10 + writer),
                    device: dev(100 + writer),
                    sequence: seq,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke: st },
                },
            })
            .unwrap();
    }

    let view = Viewport { camera: coordinates::home(world.canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();
    let index = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut bench_author = |writer: u128| -> (f64, f64) {
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(
            ScopeKey::new(1, "https://bench.invalid", owner(10 + writer).as_str(), dev(100 + writer).as_str(), world.canvas, None),
            Arc::clone(&index),
        );
        mgr.render_static_layer_tile_blocking(LayerTileKey::new(tile, 0), 0, &mut |_| Ok(None)).unwrap();

        b.color = [0.1, 0.9, 0.2, 1.0];
        let sb = to_stroke_brush(&b, 1.0, false).unwrap();
        let stroke_id = sid(90_000 + writer);
        let mut live_stroke = Stroke {
            id: stroke_id,
            canvas: world.canvas,
            owner: owner(10 + writer),
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[20.0, 20.0]],
            width: 18.0,
            color: Srgba { rgba: b.color },
            erase: false,
            preserve_alpha: false,
            brush: Some(Box::new(sb)),
            samples: None,
            layer: 0,
        };
        let mut lb = LiveTileBrush::new(&live_stroke, lod).unwrap();
        let mut times_ms = Vec::with_capacity(50);
        for step in 1..=50_usize {
            live_stroke.points.push([20.0 + step as f64 * 1.5, 20.0 + step as f64]);
            let preview = SharedStroke {
                stroke: live_stroke.clone(),
                device: dev(100 + writer),
                provenance: None,
                visible: true,
                created_revision: 500,
                changed_revision: 500,
            };
            let t0 = Instant::now();
            lb.sync_points(&live_stroke.points, None).unwrap();
            lb.prepare_tiles(&[tile]).unwrap();
            let arg = lb.get_prepared_tile(tile).map(|(_, r)| (stroke_id, r));
            let res = mgr.render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, arg)], stroke_id, 0, &[preview], &mut |_| Ok(None)).unwrap();
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(res.len(), 1);
            times_ms.push(dt);
        }
        times_ms.sort_by(|a, b| a.total_cmp(b));
        let p50 = times_ms[times_ms.len() / 2];
        let p95 = times_ms[((times_ms.len() - 1) as f64 * 0.95).round() as usize];
        (p50, p95)
    };

    let (low_p50, low_p95) = bench_author(dev_low);
    let (high_p50, high_p95) = bench_author(dev_high);
    eprintln!("FastPathA benchmark (200 committed strokes): dev_low p50={low_p50:.3}ms p95={low_p95:.3}ms | dev_high p50={high_p50:.3}ms p95={high_p95:.3}ms");
    assert!(low_p95 <= 33.0, "dev_low p95 exceeded 33ms: {low_p95:.3}ms");
    assert!(high_p95 <= 33.0, "dev_high p95 exceeded 33ms: {high_p95:.3}ms");
}

#[test]
fn probe_3a_wide_brush_over_35_tiles_live_handoff_no_eviction_seam_mismatch() {
    let mut world = WorldState::new(cid(3), owner(1), "Wide Handoff".into()).unwrap();
    let view = Viewport { camera: coordinates::home(world.canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://handoff.invalid", owner(1).as_str(), dev(1).as_str(), world.canvas, None), idx);

    // Record 42 distinct tiles (> 35 tiles) in live_handoff for stroke_1 (red background).
    let s1 = sid(1);
    let tiles: Vec<TileKey> = (0..42_i128).map(|i| TileKey::new(lod, i, 0).unwrap()).collect();
    mgr.set_active_stroke_tiles(tiles.iter().map(|&t| LayerTileKey::new(t, 0)).collect());
    let byte_len = (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize;
    let red_tile = Arc::new([200u8, 20, 20, 255].into_iter().cycle().take(byte_len).collect::<Vec<u8>>());
    let seq = mgr.layer_edit_seq(0);
    for &t in &tiles {
        mgr.record_live_layer_handoff(LayerTileKey::new(t, 0), s1, seq, Arc::clone(&red_tile));
    }

    // Now start stroke_2 (blue dot in corner) BEFORE stroke_1's static tiles finish (cpu_cache is empty!).
    // Every single one of the 42 tiles MUST hit live_handoff (red base, NOT pure white [255;4]!).
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = 10.0;
    b.color = [0.0, 0.0, 1.0, 1.0];
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let s2 = Stroke {
        id: sid(2),
        canvas: world.canvas,
        owner: owner(1),
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[5.0, 5.0]],
        width: 10.0,
        color: Srgba { rgba: [0.0, 0.0, 1.0, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: Some(Box::new(sb)),
        samples: None,
        layer: 0,
    };
    let p2 = SharedStroke { stroke: s2.clone(), device: dev(1), provenance: None, visible: true, created_revision: 2, changed_revision: 2 };
    let items: Vec<_> = tiles.iter().map(|&t| (t, 0u64, false, None)).collect();
    let out = mgr.render_live_layer_tiles_nonblocking(0, &items, s2.id, 0, &[p2], &mut |_| Ok(None)).unwrap();
    assert_eq!(out.len(), 42);
    for (tile, res) in out {
        // Sample pixel at (130, 130) inside tile (away from (5,5) blue dot): MUST be red [200, 20, 20, 255], never empty [0, 0, 0, 0]!
        let off = (130 * TILE_PHYSICAL as usize + 130) * 4;
        let rgba = res.rgba8.as_deref().expect("handoff tile must remain non-empty");
        assert_eq!(&rgba[off..off + 4], &[200, 20, 20, 255], "tile {tile:?} evicted from live_handoff causing seam mismatch");
    }
    let _ = &mut world;
}

#[test]
fn probe_3b_thumbnail_off_home_faint_white_vs_dark_contrast() {
    let root = tempfile::tempdir().unwrap();
    let (access, _, profile, _) = make_access(root.path(), "thumb", "https://example.invalid");
    let mut world = WorldState::new(cid(4), profile, "Thumb Framing".into()).unwrap();
    let mut push = |id: u128, pts: Vec<[f64; 2]>, rgba: [f32; 4], erase: bool| {
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(1)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: opid(20_000 + id),
                    canvas: world.canvas,
                    author: profile,
                    device: dev(1),
                    sequence: seq,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke: simple_stroke(world.canvas, profile, sid(id), pts, rgba, 30.0, erase) },
                },
            })
            .unwrap();
    };

    // Faint white at origin + eraser far away -> must NOT trap framing at (0,0)!
    push(1, vec![[0.0, 0.0], [100.0, 0.0]], [1.0, 1.0, 1.0, 1.0], false);
    push(2, vec![[0.0, 50.0], [100.0, 50.0]], [0.99, 0.99, 0.99, 1.0], false);
    push(3, vec![[-8000.0, -8000.0]], [0.0, 0.0, 0.0, 1.0], true);
    // Low-opacity dark stroke far off-home at (5000, -5000) (well outside 640x400 home view):
    // max_channel_dist * alpha = 1.0 * 0.15 > 0.02!
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = 30.0;
    b.color = [0.0, 0.0, 0.0, 1.0];
    b.opacity = 0.15;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let dark_low_op = Stroke {
        id: sid(4),
        canvas: world.canvas,
        owner: profile,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[4900.0, -5000.0], [5100.0, -5000.0]],
        width: 30.0,
        color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        preserve_alpha: false,
        brush: Some(Box::new(sb)),
        samples: None,
        layer: 0,
    };
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(1)).unwrap();
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: opid(20_004),
                canvas: world.canvas,
                author: profile,
                device: dev(1),
                sequence: seq,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: dark_low_op },
            },
        })
        .unwrap();

    let mut session = Session::new();
    session.enable_worlds(root.path().join("world.db"), Default::default()).unwrap();
    session.thumbnail_access(Some(&access));

    let info_rev4 = CanvasSummary {
        canvas: world.canvas,
        owner: profile,
        name: "Thumb Framing".into(),
        import_origin: None,
        initial_name: "Thumb Framing".into(),
        revision: world.revision,
        epoch: 1,
        updated_ms: 0,
    };
    session.worlds.items = vec![info_rev4.clone()];
    session.thumbnail_catalog_changed();
    let world_arc = Arc::new(world.clone());
    session.worlds.active = Some(Canvas {
        info: info_rev4.clone(),
        canonical: Arc::clone(&world_arc),
        display: Arc::clone(&world_arc),
        pending: 0,
        viewer: Viewer { camera: coordinates::home(world.canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let thumb = loop {
        let _ = session.world_thumbnail(world.canvas).unwrap();
        session.poll_world_thumbnails();
        if let Some(t) = session.world_thumbnail(world.canvas).unwrap() {
            break t;
        }
        assert!(Instant::now() < deadline, "timed out waiting for off-home thumbnail");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!((thumb.width, thumb.height), (160, 100));
    assert_eq!(thumb.revision, world.revision);
    assert!(
        thumb.rgba.as_chunks::<4>().0.iter().any(|p| p[0] < 235 && p[1] < 235 && p[2] < 235),
        "off-home low-opacity dark stroke should be visible in 160x100 thumbnail despite faint white strokes at home"
    );

    // Burst observe() debouncing + stale Rev 0 must NEVER overwrite non-blank Rev > 0 thumbnail.
    for r in (world.revision + 1)..=(world.revision + 10) {
        let mut info = info_rev4.clone();
        info.revision = r;
        session.thumbnail_observe(&info, Arc::clone(&world_arc));
    }
    let stale_rev0 = CanvasSummary { revision: 0, ..info_rev4.clone() };
    session.thumbnail_observe(&stale_rev0, Arc::clone(&world_arc));
    session.poll_world_thumbnails();
    let kept = session.world_thumbnail(world.canvas).unwrap().expect("non-blank thumbnail must remain present during burst observe and rev-0 guard");
    assert!(kept.revision >= world.revision, "thumbnail reverted to blank/stale revision {}", kept.revision);

    // Also verify WorldRenderer at off-home renders the low-opacity dark stroke cleanly over white.
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let off_home_cam = coordinates::target(world.canvas, coordinates::point(&RegionKey::default(), [5000.0, -5000.0]).unwrap(), 0, 1.0).unwrap();
    let img = renderer.render(&Viewport { camera: off_home_cam, width: 640, height: 400 }, 0, &mut |_| Ok(vec![])).unwrap();
    let px = rgba8(&img).unwrap();
    assert!(px.as_chunks::<4>().0.iter().any(|p| p[0] < 230 && p[1] < 230 && p[2] < 230));
    let _ = (
        AssetHash::new(&"a".repeat(64)).unwrap(),
        Credit { profile: owner(1), label: "x".into() },
        MediaPlacement {
            id: MediaId::new(&hex(1)).unwrap(),
            canvas: world.canvas,
            owner: owner(1),
            anchor: RegionKey::default(),
            offset: [0.0, 0.0],
            width: 10.0,
            height: 10.0,
            looping: false,
            preserve_alpha: false,
            frames: vec![],
            provenance: Provenance {
                source: MediaSource::Gallery { entry: SourceId::new(&hex(1)).unwrap(), room: None, game: None, chain: 0, frame: None },
                source_revision: 1,
                artifact_hash: AssetHash::new(&"a".repeat(64)).unwrap(),
                authors: vec![],
            },
            layer: 0,
        },
    );
}

#[test]
fn probe_3c_eraser_over_live_handoff_before_commit_must_erase_handoff_ink() {
    let world = WorldState::new(cid(5), owner(1), "Erase Handoff".into()).unwrap();
    let view = Viewport { camera: coordinates::home(world.canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();
    let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    mgr.set_scope(ScopeKey::new(1, "https://erase-handoff.invalid", owner(1).as_str(), dev(1).as_str(), world.canvas, None), idx);

    // Stroke 1 painted red across the tile and was recorded in live_handoff before WorldSceneIndex updated.
    let s1 = sid(1);
    let byte_len = (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize;
    let red_tile = Arc::new([220u8, 20, 20, 255].into_iter().cycle().take(byte_len).collect::<Vec<u8>>());
    mgr.record_live_layer_handoff(LayerTileKey::new(tile, 0), s1, mgr.layer_edit_seq(0), red_tile);

    // Immediately start Stroke 2 (Eraser) at (50, 50) BEFORE Stroke 1 commits to WorldSceneIndex!
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = 30.0;
    b.erase = true;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    let s2 = Stroke {
        id: sid(2),
        canvas: world.canvas,
        owner: owner(1),
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[50.0, 50.0]],
        width: 30.0,
        color: Srgba { rgba: [0.0; 4] },
        erase: true,
        preserve_alpha: false,
        brush: Some(Box::new(sb)),
        samples: None,
        layer: 0,
    };
    let p2 = SharedStroke { stroke: s2.clone(), device: dev(1), provenance: None, visible: true, created_revision: 2, changed_revision: 2 };
    let mut lb = LiveTileBrush::new(&s2, lod).unwrap();
    lb.prepare_tiles(&[tile]).unwrap();
    let arg = lb.get_prepared_tile(tile).map(|(_, r)| (s2.id, r));
    let out = mgr.render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, arg)], s2.id, 0, &[p2], &mut |_| Ok(None)).unwrap();

    // At (50, 50), the eraser MUST erase the red live_handoff pixels back to transparent [0, 0, 0, 0]
    // on Layer 0 (which flattens to pure white [255, 255, 255, 255] over paper)!
    let off = ((50 + TILE_APRON as usize) * TILE_PHYSICAL as usize + (50 + TILE_APRON as usize)) * 4;
    let rgba = out[0].1.rgba8.as_deref().expect("erased red tile still has red outside eraser circle");
    let center = &rgba[off..off + 4];
    assert_eq!(center, &[0, 0, 0, 0], "live eraser on live_handoff tile failed to erase pre-commit ink: got {center:?}");
    let mut layer_slices: [Option<&[u8]>; LAYER_COUNT] = [None; LAYER_COUNT];
    layer_slices[0] = Some(rgba);
    let flat = flatten_world_layers(&world, tile, 0, &layer_slices);
    assert_eq!(&flat[off..off + 4], &[255, 255, 255, 255]);
}

#[test]
fn probe_3d_dirty_log_burst_scope_isolation_and_handoff_invalidation() {
    // 1. DirtyLog rapid bursts: Some(rect1) + Some(rect2) + invalidate_all() -> dirty_rects_since returns Some then None.
    let mut log = DirtyLog::default();
    let t_origin = TileKey::new(0, 0, 0).unwrap();
    let t_far = TileKey::new(0, 100, 100).unwrap();
    let r1 = t_origin.physical_rect();
    let r2 = WorldRect { min_x: r1.max_x + 10_000, min_y: r1.max_y + 10_000, max_x: r1.max_x + 20_000, max_y: r1.max_y + 20_000 };
    let seq0 = log.current_seq();
    let seq1 = log.push_rect(r1);
    let seq2 = log.push_rect(r2);
    assert!(seq1 > seq0 && seq2 > seq1);
    assert!(!log.is_tile_valid(t_origin, seq0), "origin should be invalidated by r1");
    assert!(log.is_tile_valid(t_far, seq0), "far tile unaffected by r1/r2 must remain valid");
    let rects = log.dirty_rects_since(seq0).expect("incremental rects must be Some before full invalidation");
    assert_eq!(rects.len(), 2);
    let seq_full = log.invalidate_all();
    assert!(log.dirty_rects_since(seq1).is_none(), "since_seq before full_invalidation_seq must return None");
    assert!(!log.is_tile_valid(t_far, seq2), "all tiles predating full_invalidation_seq must be invalid");
    assert!(log.is_tile_valid(t_far, seq_full));

    // 2. Scope isolation: account/canvas/review scope switch purges live_handoff & split_cache immediately,
    //    and update_scene(Some(rects)) drops stale live_handoff when same_history_prefix == false (undo visibility false).
    let mut world = WorldState::new(cid(6), owner(1), "Scope Iso".into()).unwrap();
    let s1 = sid(1);
    let st1 = simple_stroke(world.canvas, owner(1), s1, vec![[10.0, 10.0], [80.0, 80.0]], [0.9, 0.1, 0.1, 1.0], 20.0, false);
    let seq = world.next_sequence(dev(1)).unwrap();
    world
        .apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: opid(1),
                canvas: world.canvas,
                author: owner(1),
                device: dev(1),
                sequence: seq,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: st1 },
            },
        })
        .unwrap();
    let idx1 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let view = Viewport { camera: coordinates::home(world.canvas), width: 256, height: 256 };
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();

    let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
    let scope_live = ScopeKey::new(1, "https://scope.invalid", owner(1).as_str(), dev(1).as_str(), world.canvas, None);
    let scope_review = ScopeKey::new(1, "https://scope.invalid", owner(1).as_str(), dev(1).as_str(), world.canvas, Some(1));
    mgr.set_scope(scope_live.clone(), Arc::clone(&idx1));

    let byte_len = (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize;
    let red = Arc::new([220u8, 20, 20, 255].into_iter().cycle().take(byte_len).collect::<Vec<u8>>());
    mgr.record_live_layer_handoff(LayerTileKey::new(tile, 0), s1, mgr.layer_edit_seq(0), red);

    // Switching live -> review scope must purge live_handoff cleanly.
    mgr.set_scope(scope_review, Arc::clone(&idx1));
    let out_review = mgr.render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, None)], sid(99), 0, &[], &mut |_| Ok(None)).unwrap();
    let off = (120 * TILE_PHYSICAL as usize + 120) * 4;
    let review_px = out_review[0].1.rgba8.as_deref().map_or([0, 0, 0, 0], |b| [b[off], b[off + 1], b[off + 2], b[off + 3]]);
    assert_eq!(review_px, [0, 0, 0, 0], "review scope inherited live_handoff from live scope");

    // Re-enter live scope, record handoff, then undo visibility -> update_scene(&delta) invalidates stale handoff!
    mgr.set_scope(scope_live, idx1);
    let red2 = Arc::new([220u8, 20, 20, 255].into_iter().cycle().take(byte_len).collect::<Vec<u8>>());
    mgr.record_live_layer_handoff(LayerTileKey::new(tile, 0), s1, mgr.layer_edit_seq(0), red2);
    let seq2 = world.next_sequence(dev(1)).unwrap();
    world
        .apply(&AcceptedOp {
            revision: 2,
            op: WorldOp {
                id: opid(2),
                canvas: world.canvas,
                author: owner(1),
                device: dev(1),
                sequence: seq2,
                authority_epoch: 1,
                action: Edit::SetStrokeVisible { stroke: s1, visible: false },
            },
        })
        .unwrap();
    let idx2 = Arc::new(WorldSceneIndex::new(&world).unwrap());
    mgr.update_scene(idx2, &SceneDirtyDelta::from_rect(0, tile.physical_rect()));
    let out_undone = mgr.render_live_layer_tiles_nonblocking(0, &[(tile, 0, false, None)], sid(100), 0, &[], &mut |_| Ok(None)).unwrap();
    let undone_px = out_undone[0].1.rgba8.as_deref().map_or([0, 0, 0, 0], |b| [b[off], b[off + 1], b[off + 2], b[off + 3]]);
    assert_eq!(undone_px, [0, 0, 0, 0], "undone stroke remained in live_handoff after update_scene");
}
