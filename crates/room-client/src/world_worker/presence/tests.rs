use super::super::{Command, Edit, tests::fixture};
use super::*;
use std::sync::mpsc::{self, Receiver};
fn channels() -> (Vec<SyncSender<Job>>, Vec<Receiver<Job>>) {
    (0..SLOTS).map(|_| mpsc::sync_channel(1)).unzip()
}
fn response(job: Job, result: Result<Response>) -> Reply {
    Reply { generation: job.generation, sequence: job.sequence, action: job.action, result }
}
fn next(receivers: &[Receiver<Job>]) -> (usize, Job) {
    receivers.iter().enumerate().find_map(|(slot, rx)| rx.try_recv().ok().map(|job| (slot, job))).unwrap()
}
fn sample(canvas: CanvasId, x: f64) -> Action {
    Action::Presence {
        canvas,
        epoch: 1,
        camera: photocraft_scene::coordinates::home(canvas),
        cursor: None,
        preview: vec![[x, 20.0]],
        stroke: Some(wire::PreviewStyle {
            id: StrokeId::new(&"a".repeat(32)).unwrap(),
            anchor: Default::default(),
            width: 3.0,
            color: photocraft_scene::Srgba { rgba: [0., 0., 0., 1.] },
            erase: false,
            layer: 0,
            brush: None,
            samples: None,
            preserve_alpha: false,
        }),
        active_layer: 0,
    }
}
fn ready(state: &mut Coordinator, senders: &[SyncSender<Job>], receivers: &[Receiver<Job>], now: Instant) {
    if state.presence.pending.is_empty() {
        state.presence_enqueue(0, Action::Peers { canvas: state.selected.unwrap() });
    }
    state.schedule_presence(senders, now).unwrap();
    let (slot, job) = next(receivers);
    let Action::PresenceOpen { canvas, epoch, nonce } = job.action.clone() else { panic!("expected stream negotiation") };
    let stream = OpId::new(&"b".repeat(32)).unwrap();
    state.presence_reply(slot, response(job, Ok(Response::PresenceReady { canvas, epoch, nonce, stream })), now);
    state.presence.pending.retain(|(sequence, _)| *sequence != 0);
}
fn snapshot(job: Job, observation: u64) -> Reply {
    let (canvas, stream) = match job.action {
        Action::PresenceUpdate { canvas, stream, .. } | Action::PresenceRead { canvas, stream } => (canvas, stream),
        _ => panic!("expected ordered presence"),
    };
    response(job, Ok(Response::PresenceSnapshot { canvas, stream, observation, peers: vec![] }))
}
fn dispatch(state: &mut Coordinator, senders: &[SyncSender<Job>], receivers: &[Receiver<Job>], sequence: u64, action: Action, at: Instant) -> (usize, Job) {
    state.command(sequence, Command::Request(action)).unwrap();
    state.schedule_presence(senders, at).unwrap();
    next(receivers)
}
#[test]
fn three_physical_slots_latest_waiting_actions_and_every_receipt_are_bounded() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, receivers) = channels();
    ready(&mut state, &senders, &receivers, now);
    let mut held = Vec::new();
    for n in 1..=3 {
        held.push(dispatch(&mut state, &senders, &receivers, n, sample(canvas, n as f64), now + CADENCE * n as u32));
    }
    for n in 4..=100 {
        state.command(n, Command::Request(sample(canvas, n as f64))).unwrap();
    }
    for n in 101..=120 {
        state.command(n, Command::Request(Action::Peers { canvas })).unwrap();
    }
    assert_eq!(state.presence.slots.iter().flatten().count(), 3);
    assert_eq!(state.presence.pending.len(), 2);
    state.schedule_presence(&senders, now + Duration::from_secs(1)).unwrap();
    assert!(receivers.iter().all(|rx| rx.try_recv().is_err()));
    let (slot, job) = held.remove(0);
    state.presence_reply(slot, snapshot(job, 1), now + Duration::from_secs(1));
    state.schedule_presence(&senders, now + Duration::from_secs(1)).unwrap();
    let latest = next(&receivers);
    assert_eq!(latest.1.sequence, 100);
    assert!(matches!(&latest.1.action,Action::PresenceUpdate {serial:4,preview,..} if preview==&vec![[100.,20.]]));
    held.push(latest);
    for (slot, job) in held {
        state.presence_reply(slot, snapshot(job, 2), now + Duration::from_secs(1));
    }
    state.schedule_presence(&senders, now + Duration::from_secs(2)).unwrap();
    let (slot, job) = next(&receivers);
    assert_eq!(job.sequence, 120);
    state.presence_reply(slot, snapshot(job, 3), now + Duration::from_secs(2));
    let mut receipts = state
        .outbound
        .iter()
        .filter_map(|event| match event {
            Event::Response { sequence, .. } | Event::PresenceDropped { sequence } => Some(*sequence),
            _ => None,
        })
        .collect::<Vec<_>>();
    receipts.sort_unstable();
    assert_eq!(receipts, (1..=120).collect::<Vec<_>>());
}
#[test]
fn snapshot_recency_uses_service_observation_not_dispatch_or_completion_order() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, receivers) = channels();
    ready(&mut state, &senders, &receivers, now);
    let a = dispatch(&mut state, &senders, &receivers, 10, sample(canvas, 1.), now + CADENCE);
    let b = dispatch(&mut state, &senders, &receivers, 11, sample(canvas, 2.), now + CADENCE * 2);
    let c = dispatch(&mut state, &senders, &receivers, 12, Action::Peers { canvas }, now + CADENCE * 3);
    state.presence_reply(b.0, snapshot(b.1, 3), now);
    state.presence_reply(c.0, snapshot(c.1, 2), now);
    // Earlier-dispatched request arrived at the service last, so its snapshot is newest.
    state.presence_reply(a.0, snapshot(a.1, 4), now);
    assert_eq!(state.presence.stream.as_ref().unwrap().observation, 4);
    assert_eq!(
        state
            .outbound
            .iter()
            .filter_map(|e| match e {
                Event::Response { sequence, .. } => Some(*sequence),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![11, 10]
    );
    assert!(state.outbound.iter().any(|e| matches!(e, Event::PresenceDropped { sequence: 12 })));
}
#[test]
fn delayed_error_cannot_back_off_after_a_newer_success_or_cross_streams() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, receivers) = channels();
    ready(&mut state, &senders, &receivers, now);
    let a = dispatch(&mut state, &senders, &receivers, 10, sample(canvas, 1.), now + CADENCE);
    let b = dispatch(&mut state, &senders, &receivers, 11, sample(canvas, 2.), now + CADENCE * 2);
    state.presence_reply(b.0, snapshot(b.1, 1), now);
    state.presence_reply(a.0, response(a.1, Err(Error::Unavailable)), now);
    assert!(state.presence.retry_after.is_none());
    let a = dispatch(&mut state, &senders, &receivers, 12, sample(canvas, 3.), now + CADENCE * 3);
    let b = dispatch(&mut state, &senders, &receivers, 13, sample(canvas, 4.), now + CADENCE * 4);
    state.presence_reply(a.0, response(a.1, Err(Error::Rejected { code: "presence_stream".into(), message: "expired".into() })), now);
    assert!(state.presence.stream.is_none());
    ready(&mut state, &senders, &receivers, now + CADENCE * 5);
    // The fake negotiation must issue a different token, just as the service does.
    state.presence.stream.as_mut().unwrap().id = OpId::new(&"c".repeat(32)).unwrap();
    state.presence_reply(b.0, response(b.1, Err(Error::Rejected { code: "session".into(), message: "old".into() })), now);
    assert!(!state.presence.paused);
    assert!(state.presence.stream.is_some());
}
#[test]
fn canvas_a_b_a_and_account_switch_retire_old_requests_without_crossing_scope() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, receivers) = channels();
    ready(&mut state, &senders, &receivers, now);
    let old = dispatch(&mut state, &senders, &receivers, 10, sample(canvas, 1.), now + CADENCE);
    state.command(11, Command::Request(sample(canvas, 2.))).unwrap();
    let other = CanvasId::new(&"d".repeat(32)).unwrap();
    state.command(12, Command::Open(other)).unwrap();
    state.command(13, Command::Open(canvas)).unwrap();
    state.presence_reply(old.0, snapshot(old.1, 900), now);
    assert!(state.presence.stream.is_none());
    assert!(!state.outbound.iter().any(|e| matches!(e, Event::Response { .. })));
    ready(&mut state, &senders, &receivers, now + CADENCE * 2);
    let old = dispatch(&mut state, &senders, &receivers, 14, sample(canvas, 3.), now + CADENCE * 3);
    state.access(15, None).unwrap();
    state.presence_reply(old.0, response(old.1, Err(Error::Rejected { code: "session".into(), message: "old".into() })), now);
    assert!(!state.presence.paused);
    assert!(state.presence.slots.iter().all(Option::is_none));
}
#[test]
fn shared_cadence_stays_below_rate_bucket_and_does_not_catch_up_in_bursts() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, receivers) = channels();
    ready(&mut state, &senders, &receivers, now);
    let mut times = vec![0];
    let mut observation = 0;
    for ms in 1..60_000u64 {
        state.presence_enqueue(ms, sample(canvas, 0.));
        let at = now + Duration::from_millis(ms);
        state.schedule_presence(&senders, at).unwrap();
        for (slot, rx) in receivers.iter().enumerate() {
            if let Ok(job) = rx.try_recv() {
                observation += 1;
                times.push(ms);
                state.presence_reply(slot, snapshot(job, observation), at);
            }
        }
        state.outbound.clear();
    }
    assert!(times.len() <= 1154);
    assert!(times.windows(2).all(|pair| pair[1] - pair[0] >= 52));
    state.presence_enqueue(60_001, sample(canvas, 0.));
    state.schedule_presence(&senders, now + Duration::from_secs(120)).unwrap();
    let (slot, job) = next(&receivers);
    state.presence_reply(slot, snapshot(job, observation + 1), now);
    state.presence_enqueue(60_002, sample(canvas, 0.));
    state.schedule_presence(&senders, now + Duration::from_secs(120)).unwrap();
    assert!(receivers.iter().all(|rx| rx.try_recv().is_err()));
}
#[test]
fn all_presence_slots_held_do_not_block_local_durability_and_commit_retains_queued_preview_without_128_stall() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, receivers) = channels();
    ready(&mut state, &senders, &receivers, now);
    for n in 1..=3 {
        let _ = dispatch(&mut state, &senders, &receivers, n, sample(canvas, 1.), now + CADENCE * n as u32);
    }
    state.presence_enqueue(4, sample(canvas, 2.));
    let Action::Presence { stroke: Some(style), preview, .. } = sample(canvas, 2.) else { panic!() };
    let stroke = photocraft_scene::Stroke {
        id: style.id,
        canvas,
        owner: state.access.as_ref().unwrap().scope.profile,
        revision: 0,
        anchor: style.anchor,
        points: preview,
        width: style.width,
        color: style.color,
        erase: false,
        layer: style.layer,
        brush: style.brush,
        samples: style.samples,
        preserve_alpha: style.preserve_alpha,
    };
    let start = Instant::now();
    state.command(5, Command::Edit { canvas, action: Edit::AddStroke { stroke: stroke.clone() } }).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    let operation = state
        .outbound
        .iter()
        .find_map(|e| match e {
            Event::Saved { sequence: 5, operation } => Some(operation.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(state.queue.pending(state.lease().unwrap(), 10).unwrap().len(), 1);
    state.presence_committed(&operation, 1);
    // Queued preview is retained so remote peers still observe it until durable Append arrives.
    assert!(matches!(&state.presence.pending.front().unwrap().1, Action::Presence { stroke: Some(s), preview, .. } if s.id == style.id && !preview.is_empty()));

    // Committing > COMPLETED_LIMIT (128) strokes rotates the FIFO without stalling presence scheduling.
    for idx in 1..=140_u32 {
        let mut s = stroke.clone();
        s.id = StrokeId::new(&format!("{:032x}", 1000 + idx)).unwrap();
        let op = super::super::WorldOp {
            id: OpId::new(&format!("{:032x}", 2000 + idx)).unwrap(),
            canvas,
            author: operation.author,
            device: operation.device,
            sequence: u64::from(idx) + 1,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: s },
        };
        state.presence_committed(&op, u64::from(idx) + 1);
    }
    assert_eq!(state.presence.completed.len(), COMPLETED_LIMIT);
    // Free a physical slot and confirm schedule_presence is NOT stalled after 128+ commits.
    let (slot, job) = (
        0,
        Flight {
            scope: state.presence.scope,
            generation: state.generation,
            canvas,
            epoch: 1,
            sequence: Some(1),
            dispatch: 1,
            stream: Some(state.presence.stream.as_ref().unwrap().id),
            action: sample(canvas, 1.),
        },
    );
    let stream_id = state.presence.stream.as_ref().unwrap().id;
    state.presence.slots[slot] = Some(job);
    let dummy_reply = Reply {
        generation: state.generation,
        sequence: 1,
        action: Action::PresenceRead { canvas, stream: stream_id },
        result: Ok(Response::PresenceSnapshot { canvas, stream: stream_id, observation: 1, peers: vec![] }),
    };
    state.presence_reply(slot, dummy_reply, now + CADENCE * 5);
    state.schedule_presence(&senders, now + CADENCE * 6).unwrap();
    let (_sent_slot, sent_job) = next(&receivers);
    assert!(matches!(sent_job.action, Action::PresenceUpdate { .. }));
}
#[test]
fn membership_denial_coalesces_verification_and_session_denial_pauses_without_revoking_edits() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, receivers) = channels();
    ready(&mut state, &senders, &receivers, now);
    let a = dispatch(&mut state, &senders, &receivers, 10, sample(canvas, 1.), now + CADENCE);
    let b = dispatch(&mut state, &senders, &receivers, 11, sample(canvas, 2.), now + CADENCE * 2);
    for (slot, job) in [a, b] {
        state.presence_reply(slot, response(job, Err(Error::Rejected { code: "unauthorized".into(), message: "denied".into() })), now);
    }
    assert!(state.presence.paused);
    assert_eq!(state.requests.iter().filter(|(_, a)| matches!(a, Action::Info { .. })).count(), 1);
    assert!(state.queue.cached_grant(state.lease().unwrap(), canvas).unwrap().is_some());
    state.presence_verified(canvas);
    assert!(!state.presence.paused);
    ready(&mut state, &senders, &receivers, now + CADENCE * 3);
    let a = dispatch(&mut state, &senders, &receivers, 12, sample(canvas, 3.), now + CADENCE * 4);
    state.presence_reply(a.0, response(a.1, Err(Error::Rejected { code: "session".into(), message: "expired".into() })), now);
    assert!(state.presence.paused);
    assert!(state.queue.cached_grant(state.lease().unwrap(), canvas).unwrap().is_some());
}
#[test]
fn malformed_snapshot_does_not_advance_observation_or_emit_unvalidated_peers() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, receivers) = channels();
    ready(&mut state, &senders, &receivers, now);
    let a = dispatch(&mut state, &senders, &receivers, 10, sample(canvas, 1.), now + CADENCE);
    let mut reply = snapshot(a.1, 999);
    if let Ok(Response::PresenceSnapshot { canvas, .. }) = &mut reply.result {
        *canvas = CanvasId::new(&"d".repeat(32)).unwrap();
    }
    state.presence_reply(a.0, reply, now);
    assert_eq!(state.presence.stream.as_ref().unwrap().observation, 0);
    assert!(!state.outbound.iter().any(|e| matches!(e, Event::Response { .. })));
}

#[test]
fn ws_presence_enforces_cadence_and_broadcasts_sequence_zero() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, _receivers) = channels();
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    state.ws = Some(super::super::WsSlot::TestSubscribed { canvas, epoch: 1, sent: std::sync::Arc::clone(&sent) });

    // Send first WS presence at t=0 -> dispatches immediately.
    state.presence_enqueue(41, sample(canvas, 1.0));
    state.schedule_presence(&senders, now).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 1);

    // Enqueue another WS presence within CADENCE (52 ms) -> must be held until CADENCE elapses.
    state.presence_enqueue(42, sample(canvas, 2.0));
    state.schedule_presence(&senders, now + Duration::from_millis(20)).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 1, "WS presence send must respect 52 ms CADENCE");

    // Once CADENCE elapses, the queued WS presence dispatches.
    state.schedule_presence(&senders, now + CADENCE).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 2, "WS presence should dispatch after CADENCE elapses");

    // Server-pushed CanvasPresence must emit sequence 0 (never tagged with outbound ws_presence_seq)
    // so Session's evicted_presence_seq watermark cannot silently drop live remote peers.
    let peer = wire::Peer {
        profile: state.access.as_ref().unwrap().scope.profile,
        device: photocraft_scene::shared::DeviceId::new(&"e".repeat(32)).unwrap(),
        camera: photocraft_scene::coordinates::home(canvas),
        preview: vec![],
        cursor: None,
        stroke: None,
        expires_at_ms: 5000,
        active_layer: 0,
    };
    state.outbound.clear();
    state.ws_presence_received(canvas, vec![peer]);
    let seqs: Vec<u64> = state
        .outbound
        .iter()
        .filter_map(|ev| match ev {
            Event::Response { sequence, response: Response::Peers { peers } } if peers.len() == 1 => Some(*sequence),
            _ => None,
        })
        .collect();
    assert_eq!(seqs, vec![0], "WS CanvasPresence broadcasts must emit sequence 0");
}

#[test]
fn ws_presence_emits_dropped_and_sends_idle_heartbeat_without_stale_preview() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, _receivers) = channels();
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    state.ws = Some(super::super::WsSlot::TestSubscribed { canvas, epoch: 1, sent: std::sync::Arc::clone(&sent) });

    // Send a WS presence with non-zero sequence and active preview stroke.
    state.presence_enqueue(77, sample(canvas, 12.0));
    state.schedule_presence(&senders, now).unwrap();
    assert!(state.outbound.iter().any(|e| matches!(e, Event::PresenceDropped { sequence: 77 })), "WS send path must release non-zero presence sequence");
    assert_eq!(sent.lock().unwrap().len(), 1);

    // Before HEARTBEAT_INTERVAL elapses, idle poll sends nothing.
    state.schedule_presence(&senders, now + HEARTBEAT_INTERVAL - Duration::from_millis(10)).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 1);

    // Once HEARTBEAT_INTERVAL elapses while idle, emit autonomous heartbeat with empty preview & no stroke.
    state.schedule_presence(&senders, now + HEARTBEAT_INTERVAL).unwrap();
    let frames = sent.lock().unwrap().clone();
    assert_eq!(frames.len(), 2, "idle WS presence heartbeat must fire after HEARTBEAT_INTERVAL");
    match &frames[1] {
        wire::WsClientFrame::Presence { canvas: c, epoch, preview, stroke, .. } => {
            assert_eq!(*c, canvas);
            assert_eq!(*epoch, 1);
            assert!(preview.is_empty(), "idle heartbeat must not resend stale stroke preview");
            assert!(stroke.is_none(), "idle heartbeat must not resend stale stroke style");
        }
        other => panic!("expected Presence heartbeat frame, got {other:?}"),
    }

    // Invalidating presence clears cached state so no heartbeat fires afterwards.
    state.invalidate_presence().unwrap();
    state.schedule_presence(&senders, now + HEARTBEAT_INTERVAL * 3).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 2);
}

#[test]
fn ws_idle_heartbeat_preserves_active_layer_and_save_view_broadcasts_immediately() {
    let (_root, mut state, canvas) = fixture();
    let now = Instant::now();
    let (senders, receivers) = channels();
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    state.ws = Some(super::super::WsSlot::TestSubscribed { canvas, epoch: 1, sent: std::sync::Arc::clone(&sent) });

    let camera = photocraft_scene::coordinates::home(canvas);
    let cursor = Some(photocraft_scene::Point { x: photocraft_scene::Wide(1234), y: photocraft_scene::Wide(-5678) });
    state.presence_enqueue(50, Action::Presence { canvas, epoch: 1, camera: camera.clone(), preview: vec![], cursor, stroke: None, active_layer: 4 });
    state.schedule_presence(&senders, now).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 1);
    assert!(matches!(
        &sent.lock().unwrap()[0],
        wire::WsClientFrame::Presence { active_layer: 4, cursor: got_cursor, .. } if *got_cursor == cursor
    ));

    // Idle heartbeat after 750ms preserves active_layer = 4 (does not reset to 0).
    let t_hb = now + HEARTBEAT_INTERVAL;
    state.schedule_presence(&senders, t_hb).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 2);
    assert!(matches!(
        &sent.lock().unwrap()[1],
        wire::WsClientFrame::Presence { active_layer: 4, camera: got_cam, cursor: got_cursor, preview, stroke, .. }
            if *got_cam == camera && *got_cursor == cursor && preview.is_empty() && stroke.is_none()
    ));

    // SaveView with a new active_layer (6) clears last_ws_sent so the very next cadence-eligible
    // tick broadcasts immediately (well before HEARTBEAT_INTERVAL) while preserving camera & cursor.
    let save_state = crate::world_queue::ViewerState {
        camera: camera.clone(),
        bookmarks: vec![],
        review: None,
        bookmarks_updated_ms: 0,
        prefs_dirty: false,
        hidden_layers: 0,
        active_layer: 6,
    };
    state.command(51, Command::SaveView { canvas, state: save_state.clone() }).unwrap();
    let t_switch = t_hb + CADENCE;
    state.schedule_presence(&senders, t_switch).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 3, "SaveView active_layer change must trigger immediate WS broadcast");
    assert!(matches!(
        &sent.lock().unwrap()[2],
        wire::WsClientFrame::Presence { active_layer: 6, camera: got_cam, cursor: got_cursor, preview, stroke, .. }
            if *got_cam == camera && *got_cursor == cursor && preview.is_empty() && stroke.is_none()
    ));

    // Repeating SaveView with unchanged active_layer (6) must NOT force an extra broadcast before HEARTBEAT_INTERVAL.
    state.command(52, Command::SaveView { canvas, state: save_state }).unwrap();
    state.schedule_presence(&senders, t_switch + CADENCE).unwrap();
    assert_eq!(sent.lock().unwrap().len(), 3);

    // HTTP fallback PresenceUpdate also forwards active_layer cleanly.
    state.ws = None;
    let t_http = t_switch + HEARTBEAT_INTERVAL;
    ready(&mut state, &senders, &receivers, t_http);
    let (_slot, job) = dispatch(
        &mut state,
        &senders,
        &receivers,
        53,
        Action::Presence { canvas, epoch: 1, camera, preview: vec![], cursor, stroke: None, active_layer: 7 },
        t_http + CADENCE,
    );
    assert!(matches!(job.action, Action::PresenceUpdate { active_layer: 7, .. }));
}

#[test]
fn perf12_ws_presence_suppresses_redundant_empty_echoes_but_preserves_transitions_and_ttl() {
    let (_root, mut state, canvas) = fixture();
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    state.ws = Some(super::super::WsSlot::TestSubscribed { canvas, epoch: 1, sent });

    let peer_events = |outbound: &std::collections::VecDeque<Event>| -> Vec<(u64, usize)> {
        outbound
            .iter()
            .filter_map(|ev| match ev {
                Event::Response { sequence, response: Response::Peers { peers } } => Some((*sequence, peers.len())),
                _ => None,
            })
            .collect()
    };

    // 1. Initial empty WS broadcast on (canvas, epoch) emits once to establish empty state.
    state.outbound.clear();
    state.ws_presence_received(canvas, vec![]);
    assert_eq!(peer_events(&state.outbound), vec![(0, 0)]);

    // 2. Repeated empty WS presence echoes on the same (canvas, epoch) with no pending ws_peers_seq emit 0 events.
    state.outbound.clear();
    state.ws_presence_received(canvas, vec![]);
    state.ws_presence_received(canvas, vec![]);
    assert!(peer_events(&state.outbound).is_empty(), "redundant empty -> empty echoes must not emit Response::Peers");

    // 3. Explicit pending ws_peers_seq still delivers even when empty -> empty.
    state.presence.ws_peers_seq = Some(88);
    state.ws_presence_received(canvas, vec![]);
    assert_eq!(peer_events(&state.outbound), vec![(88, 0), (0, 0)]);

    // 4. Non-empty stationary peers MUST still emit on every broadcast so remote peer TTL never expires.
    let peer = wire::Peer {
        profile: state.access.as_ref().unwrap().scope.profile,
        device: photocraft_scene::shared::DeviceId::new(&"f".repeat(32)).unwrap(),
        camera: photocraft_scene::coordinates::home(canvas),
        preview: vec![],
        cursor: None,
        stroke: None,
        expires_at_ms: 5000,
        active_layer: 0,
    };
    state.outbound.clear();
    state.ws_presence_received(canvas, vec![peer.clone()]);
    state.ws_presence_received(canvas, vec![peer]);
    assert_eq!(peer_events(&state.outbound), vec![(0, 1), (0, 1)], "non-empty peers must emit every broadcast for TTL refresh");

    // 5. Transition non-empty -> empty MUST emit immediately, then subsequent empty echoes suppress again.
    state.outbound.clear();
    state.ws_presence_received(canvas, vec![]);
    assert_eq!(peer_events(&state.outbound), vec![(0, 0)], "non-empty -> empty transition must emit immediately");
    state.outbound.clear();
    state.ws_presence_received(canvas, vec![]);
    assert!(peer_events(&state.outbound).is_empty(), "subsequent empty echo after transition must suppress");
}
