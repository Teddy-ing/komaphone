use super::*;
use photocraft_scene::shared::{
    AcceptedOp, MediaId,
    media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance},
};

pub(super) fn fixture() -> (tempfile::TempDir, Coordinator, CanvasId) {
    let root = tempfile::tempdir().unwrap();
    let mut queue = WorldOutbox::open(root.path().join("queue.db")).unwrap();
    let scope =
        WorldScope::new("https://service.invalid", OwnerId::new(&format!("{:032x}", 1)).unwrap(), DeviceId::new(&format!("{:032x}", 2)).unwrap()).unwrap();
    let canvas = CanvasId::new(&format!("{:032x}", 3)).unwrap();
    let lease = queue.activate(scope.clone()).unwrap();
    queue.grant(&lease, canvas, 1, 1).unwrap();
    let world = WorldState::new(canvas, scope.profile, "Original".into()).unwrap();
    queue.save_snapshot(&lease, &world).unwrap();
    let info = wire::CanvasSummary {
        canvas,
        owner: scope.profile,
        name: world.name.clone(),
        import_origin: None,
        initial_name: world.name.clone(),
        revision: 0,
        epoch: 1,
        updated_ms: 0,
    };
    let mut replicas = BTreeMap::new();
    replicas.insert(canvas, WorldReplica::open(info, Some(world)).unwrap());
    let now = Instant::now();
    (
        root,
        Coordinator {
            auth_fence: Arc::new(AuthFence::default()),
            auth_ticket: 0,
            queue,
            access: Some(WorldAccess { auth: None, scope, credential: "test-only-secret".into() }),
            lease: Some(lease),
            generation: 1,
            replicas,
            pending_cache: HashMap::new(),
            single_op_remaining: HashMap::new(),
            checkpoint_transfers: BTreeMap::new(),
            verifying_checkpoints: BTreeMap::new(),
            history_backfills: BTreeMap::new(),
            ckpt_jobs_out: VecDeque::new(),
            selected: Some(canvas),
            requests: VecDeque::new(),
            recovery_resume: BTreeMap::new(),
            outbound: VecDeque::new(),
            inflight: false,
            next_poll: now,
            network_after: now,
            retry_failures: 0,
            retry_jitter_seq: 0,
            cached_directory: None,
            directory_start: None,
            directory_scan: None,
            presence: presence::Lane::default(),
            ws: None,
            ws_stopped: false,
            patch_cache: Arc::new(Mutex::new(patch::PatchBlobCache::default())),
            patch_lane: patch::PatchTransferLane::default(),
            ui_wakeup: crate::WakeupNotifier::default(),
        },
        canvas,
    )
}
#[test]
fn opening_partial_import_cache_still_requests_authoritative_info() {
    use photocraft_scene::shared::{OpId, WorldOp};
    let (_root, mut state, canvas) = fixture();
    let lease = state.lease().unwrap().clone();
    let mut source = state.queue.load_snapshot(&lease, canvas).unwrap().unwrap();
    source
        .apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&format!("{:032x}", 90)).unwrap(),
                canvas,
                author: source.owner,
                device: lease.scope().device,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::Rename { name: "Imported title".into(), expected_revision: 0 },
            },
        })
        .unwrap();
    let target = CanvasId::new(&format!("{:032x}", 91)).unwrap();
    let imported = source.import_to(target, lease.scope().profile).unwrap();
    let partial = imported.replay_to(0).unwrap();
    state.queue.grant(&lease, target, 1, 1).unwrap();
    state.queue.save_snapshot(&lease, &partial).unwrap();
    state.command(77, Command::Open(target)).unwrap();
    assert!(state.requests.iter().any(|(sequence, action)| *sequence == 77 && matches!(action, Action::Info {canvas} if *canvas == target)));
    assert!(!state.replicas.contains_key(&target));
    assert_eq!(state.queue.load_snapshot(&lease, target).unwrap().unwrap().canonical_hash().unwrap(), partial.canonical_hash().unwrap());
}

fn media(state: &Coordinator, canvas: CanvasId) -> Edit {
    let owner = state.lease().unwrap().scope().profile;
    let hash = AssetHash::new(&"1".repeat(64)).unwrap();
    Edit::PlaceMedia {
        media: Box::new(MediaPlacement {
            id: MediaId::new(&format!("{:032x}", 10)).unwrap(),
            canvas,
            owner,
            layer: 0,
            anchor: Default::default(),
            offset: [0., 0.],
            width: 10.,
            height: 10.,
            frames: vec![MediaFrame { hash, byte_len: 10, width: 1, height: 1, duration_ms: 100 }],
            looping: false,
            provenance: Provenance {
                source: MediaSource::Canvas { canvas: CanvasId::new(&format!("{:032x}", 20)).unwrap(), media: MediaId::new(&format!("{:032x}", 21)).unwrap() },
                source_revision: 1,
                artifact_hash: hash,
                authors: vec![Credit { profile: owner, label: "Original author".into() }],
            },
            preserve_alpha: false,
        }),
    }
}
fn info_reply(state: &Coordinator, canvas: CanvasId, sequence: u64) -> Reply {
    Reply {
        generation: state.generation,
        sequence,
        action: Action::Info { canvas },
        result: Ok(Response::Canvas { info: state.replicas[&canvas].info().clone() }),
    }
}
#[test]
fn wrong_canvas_accept_response_cannot_install_a_replica_or_cached_grant() {
    let (_root, mut state, canvas) = fixture();
    let foreign = CanvasId::new(&format!("{:032x}", 999)).unwrap();
    let mut info = state.replicas[&canvas].info().clone();
    info.canvas = foreign;
    let response = Reply {
        generation: state.generation,
        sequence: 17,
        action: Action::Accept { canvas, id: OpId::new(&format!("{:032x}", 998)).unwrap(), secret: "synthetic-invitation".into() },
        result: Ok(Response::Canvas { info }),
    };
    assert!(state.reply(response).is_err());
    assert!(!state.replicas.contains_key(&foreign));
    assert!(state.queue.cached_grant(state.lease().unwrap(), foreign).unwrap().is_none());
    assert!(state.outbound.is_empty());
}

fn rejected_source(state: &mut Coordinator, canvas: CanvasId) -> WorldOp {
    state.command(1, Command::Edit { canvas, action: media(state, canvas) }).unwrap();
    let lease = state.lease().unwrap().clone();
    let original = state.queue.pending(&lease, 1).unwrap()[0].operation.clone();
    let action = upload_action(original.clone()).unwrap();
    assert!(matches!(action, Action::RemixCanvas { .. }));
    assert!(
        state
            .reply(Reply {
                generation: state.generation,
                sequence: 0,
                action,
                result: Err(Error::Rejected { code: "unauthorized".into(), message: "source access removed".into() })
            })
            .is_err()
    );
    original
}

#[test]
fn source_only_remix_revocation_keeps_destination_and_requires_explicit_fresh_catchup_to_resume() {
    let (_root, mut state, canvas) = fixture();
    let original = rejected_source(&mut state, canvas);
    let lease = state.lease().unwrap().clone();
    assert!(state.replicas.contains_key(&canvas));
    assert!(!state.outbound.iter().any(|event| matches!(event, Event::Revoked { .. })));
    assert_eq!(state.queue.recovery(&lease, 10).unwrap()[0].operation, original);
    assert_eq!(state.queue.recovery(&lease, 10).unwrap()[0].reason, RecoveryReason::Conflict);
    state.reply(info_reply(&state, canvas, 0)).unwrap();
    assert_eq!(state.queue.cached_grant(&lease, canvas).unwrap(), None);
    state.command(88, Command::RecoveryPage { after: None, limit: 1 }).unwrap();
    assert!(state.outbound.iter().any(|event| matches!(event,Event::RecoveryPage{sequence:88,page} if page.items.len()==1)));
    state.command(99, Command::ResumeRecovery { canvas }).unwrap();
    state.reply(info_reply(&state, canvas, 0)).unwrap();
    assert!(!state.outbound.iter().any(|event| matches!(event, Event::RecoveryResumed { .. })));
    let mut accepted = original.clone();
    accepted.id = OpId::new(&format!("{:032x}", 99)).unwrap();
    accepted.action = Edit::Rename { name: "Accepted elsewhere".into(), expected_revision: 0 };
    let event = AcceptedOp { revision: 1, op: accepted };
    let mut fresh = state.replicas[&canvas].info().clone();
    fresh.revision = 1;
    fresh.name = "Accepted elsewhere".into();
    state.reply(Reply { generation: state.generation, sequence: 99, action: Action::Info { canvas }, result: Ok(Response::Canvas { info: fresh }) }).unwrap();
    assert!(!state.outbound.iter().any(|event| matches!(event, Event::RecoveryResumed { .. })));
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 0,
            action: Action::Events { canvas, after: 0, through: Some(1), limit: 128 },
            result: Ok(Response::Events { events: vec![event], through: 1, next: None }),
        })
        .unwrap();
    assert!(state.outbound.iter().any(|event| matches!(event,Event::RecoveryResumed{sequence:99,canvas:got} if *got==canvas)));
    assert_eq!(state.queue.cached_grant(&lease, canvas).unwrap(), Some((1, 2)));
    assert_eq!(state.queue.recovery(&lease, 10).unwrap()[0].operation, original);
    let fresh = state.queue.enqueue(&lease, canvas, Edit::Rename { name: "Explicit new edit".into(), expected_revision: 1 }).unwrap();
    assert_eq!(fresh.sequence, 2);
    assert_ne!(fresh.id, original.id);
}

#[test]
fn independent_destination_denial_revokes_and_account_switch_discards_pending_resume() {
    let (_root, mut state, canvas) = fixture();
    rejected_source(&mut state, canvas);
    let lease = state.lease().unwrap().clone();
    assert!(
        state
            .reply(Reply {
                generation: state.generation,
                sequence: 0,
                action: Action::Info { canvas },
                result: Err(Error::Rejected { code: "unauthorized".into(), message: "destination removed".into() })
            })
            .is_err()
    );
    assert!(state.outbound.iter().any(|event| matches!(event,Event::Revoked{canvas:got} if *got==canvas)));
    assert!(state.queue.resume_after_recovery(&lease, canvas, 1, 1).is_err());
    let (_root, mut state, canvas) = fixture();
    rejected_source(&mut state, canvas);
    state.command(99, Command::ResumeRecovery { canvas }).unwrap();
    let stale = info_reply(&state, canvas, 99);
    state.access(1000, None).unwrap();
    state.reply(stale).unwrap();
    assert!(state.recovery_resume.is_empty());
    assert!(!state.outbound.iter().any(|event| matches!(event, Event::RecoveryResumed { .. })));
}

#[test]
fn duplicate_access_ack_preserves_saved_view_and_operation_receipts() {
    let (_root, mut state, canvas) = fixture();
    state.command(10, Command::Edit { canvas, action: Edit::Rename { name: "Saved locally".into(), expected_revision: 0 } }).unwrap();
    state
        .command(
            11,
            Command::SaveView {
                canvas,
                state: ViewerState {
                    camera: photocraft_scene::coordinates::home(canvas),
                    bookmarks: vec![],
                    review: None,
                    bookmarks_updated_ms: 0,
                    prefs_dirty: false,
                    hidden_layers: 0,
                    active_layer: 0,
                },
            },
        )
        .unwrap();
    let generation = state.generation;
    let access = state.access.as_ref().unwrap().copy_for_worker();
    state.command(12, Command::Access(Some(access))).unwrap();
    assert_eq!(state.generation, generation);
    assert!(state.outbound.iter().any(|event| matches!(event, Event::Saved { sequence: 10, .. })));
    assert!(state.outbound.iter().any(|event| matches!(event, Event::ViewSaved { sequence: 11, .. })));
    assert!(state.outbound.iter().any(|event| matches!(event, Event::Activated { sequence: 12, scope: Some(_) })));
    assert_eq!(state.queue.pending(state.lease().unwrap(), 10).unwrap().len(), 1);
}

#[test]
fn activation_ack_identifies_each_requested_switch_even_when_returning_to_previous_account() {
    let (_root, mut state, _) = fixture();
    let first = state.access.as_ref().unwrap().copy_for_worker();
    let scope =
        WorldScope::new(&first.scope.endpoint, OwnerId::new(&format!("{:032x}", 91)).unwrap(), DeviceId::new(&format!("{:032x}", 92)).unwrap()).unwrap();
    let second = WorldAccess { auth: None, scope: scope.clone(), credential: "another-synthetic-session".into() };
    state.command(20, Command::Access(Some(first.copy_for_worker()))).unwrap();
    let buffered = state.outbound.pop_back().unwrap();
    state.command(21, Command::Access(Some(second))).unwrap();
    let middle = state.outbound.pop_front().unwrap();
    state.command(22, Command::Access(Some(first.copy_for_worker()))).unwrap();
    assert!(matches!(buffered, Event::Activated { sequence: 20, scope: Some(value) } if value == first.scope));
    assert!(matches!(middle, Event::Activated { sequence: 21, scope: Some(value) } if value == scope));
    assert!(matches!(state.outbound.pop_front().unwrap(), Event::Activated { sequence: 22, scope: Some(value) } if value == first.scope));
}

fn directory_item(state: &Coordinator, number: u64) -> wire::CanvasSummary {
    wire::CanvasSummary {
        canvas: CanvasId::new(&format!("{number:032x}")).unwrap(),
        owner: state.lease().unwrap().scope().profile,
        name: format!("Canvas {number}"),
        import_origin: None,
        initial_name: format!("Canvas {number}"),
        epoch: 1,
        revision: 0,
        updated_ms: 0,
    }
}
fn directory_reply(state: &Coordinator, sequence: u64, after: Option<CanvasId>, items: Vec<wire::CanvasSummary>, next: Option<CanvasId>) -> Reply {
    Reply { generation: state.generation, sequence, action: Action::List { after, limit: 128 }, result: Ok(Response::Canvases { items, next }) }
}
fn directory_first(state: &mut Coordinator, sequence: u64) -> CanvasId {
    let item = directory_item(state, 6);
    let cursor = item.canvas;
    state.command(sequence, Command::Request(Action::List { after: None, limit: 128 })).unwrap();
    state.reply(directory_reply(state, sequence, None, vec![item], Some(cursor))).unwrap();
    cursor
}

#[test]
fn complete_directory_removal_survives_offline_restart_without_deleting_original_art_or_operations() {
    let (root, mut state, canvas) = fixture();
    let lease = state.lease().unwrap().clone();
    let scope = lease.scope().clone();
    let before = state.queue.load_snapshot(&lease, canvas).unwrap().unwrap().canonical_hash().unwrap();
    let original = state.queue.enqueue(&lease, canvas, Edit::Rename { name: "Unsent original".into(), expected_revision: 0 }).unwrap();
    let cursor = directory_first(&mut state, 100);
    assert!(state.queue.cached_grant(&lease, canvas).unwrap().is_some(), "A partial list cannot revoke a grant");
    assert_eq!(state.queue.pending(&lease, 10).unwrap()[0].operation, original);
    state.command(101, Command::Request(Action::List { after: Some(cursor), limit: 128 })).unwrap();
    let last = directory_item(&state, 7);
    state.reply(directory_reply(&state, 101, Some(cursor), vec![last], None)).unwrap();
    assert!(state.selected.is_none());
    assert!(!state.replicas.contains_key(&canvas));
    assert!(state.outbound.iter().any(|event| matches!(event, Event::Revoked {canvas: id} if *id == canvas)));
    drop(state);
    let mut queue = WorldOutbox::open(root.path().join("queue.db")).unwrap();
    let lease = queue.activate(scope.clone()).unwrap();
    assert!(queue.cached_summaries(&lease, None, 128).unwrap().items.is_empty());
    assert!(queue.cached_grant(&lease, canvas).unwrap().is_none());
    assert_eq!(queue.load_snapshot(&lease, canvas).unwrap().unwrap().canonical_hash().unwrap(), before);
    assert_eq!(queue.recovery(&lease, 10).unwrap()[0].operation, original);
    assert_eq!(queue.recovery(&lease, 10).unwrap()[0].reason, RecoveryReason::AccessRemoved);
    assert!(queue.grant(&lease, canvas, 1, 1).is_err());
    queue.grant(&lease, canvas, 2, 1).unwrap();
    assert_eq!(queue.cached_summaries(&lease, None, 128).unwrap().items[0].epoch, 2);
    let new = queue.enqueue(&lease, canvas, Edit::Rename { name: "New invitation".into(), expected_revision: 0 }).unwrap();
    assert_eq!(new.authority_epoch, 2);
    assert_ne!(new.id, original.id);
    assert_eq!(queue.recovery(&lease, 10).unwrap()[0].operation, original);
    let foreign = WorldScope::new(&scope.endpoint, OwnerId::new(&format!("{:032x}", 900)).unwrap(), scope.device).unwrap();
    let other = queue.activate(foreign).unwrap();
    assert!(queue.cached_summaries(&other, None, 128).unwrap().items.is_empty());
}

#[test]
fn failed_malformed_and_interleaved_directory_pages_never_revoke_saved_access() {
    for mode in 0..4 {
        let (_root, mut state, canvas) = fixture();
        let lease = state.lease().unwrap().clone();
        let cursor = directory_first(&mut state, 100);
        state.command(101, Command::Request(Action::List { after: Some(cursor), limit: 128 })).unwrap();
        match mode {
            0 => {
                let mut reply = directory_reply(&state, 101, Some(cursor), vec![], None);
                reply.result = Err(Error::Unavailable);
                assert!(state.reply(reply).is_err());
            }
            1 => {
                let repeated = directory_item(&state, 6);
                assert!(state.reply(directory_reply(&state, 101, Some(cursor), vec![repeated], None)).is_err());
            }
            2 => {
                state.command(102, Command::Request(Action::List { after: None, limit: 128 })).unwrap();
                state.reply(directory_reply(&state, 101, Some(cursor), vec![], None)).unwrap();
            }
            _ => {
                let mut reply = directory_reply(&state, 101, Some(cursor), vec![], None);
                reply.result = Ok(Response::Done);
                assert!(state.reply(reply).is_err());
            }
        }
        assert!(state.queue.cached_grant(&lease, canvas).unwrap().is_some());
        assert_eq!(state.queue.cached_summaries(&lease, None, 128).unwrap().items.len(), 1);
        assert!(!state.outbound.iter().any(|event| matches!(event, Event::Revoked { .. })));
    }
}

#[test]
fn directory_scan_cannot_revoke_new_or_independently_refreshed_grants_or_cross_accounts() {
    let (_root, mut state, canvas) = fixture();
    let lease = state.lease().unwrap().clone();
    let cursor = directory_first(&mut state, 100);
    state.queue.grant(&lease, canvas, 2, 1).unwrap();
    let newer = directory_item(&state, 8);
    state.queue.grant(&lease, newer.canvas, 1, 1).unwrap();
    state.command(101, Command::Request(Action::List { after: Some(cursor), limit: 128 })).unwrap();
    state.reply(directory_reply(&state, 101, Some(cursor), vec![], None)).unwrap();
    assert_eq!(state.queue.cached_grant(&lease, canvas).unwrap(), Some((2, 1)));
    assert_eq!(state.queue.cached_grant(&lease, newer.canvas).unwrap(), Some((1, 1)));

    let cursor = directory_first(&mut state, 102);
    // A fresh same-epoch authenticated Info is newer evidence than an older
    // paginated directory prefix, so it removes this candidate from the scan.
    state.directory_refreshed(canvas);
    state.command(103, Command::Request(Action::List { after: Some(cursor), limit: 128 })).unwrap();
    state.reply(directory_reply(&state, 103, Some(cursor), vec![], None)).unwrap();
    assert_eq!(state.queue.cached_grant(&lease, canvas).unwrap(), Some((2, 1)));

    let cursor = directory_first(&mut state, 104);
    state.command(105, Command::Request(Action::List { after: Some(cursor), limit: 128 })).unwrap();
    let old = directory_reply(&state, 105, Some(cursor), vec![], None);
    let access = state.access.as_ref().unwrap().copy_for_worker();
    state.access(106, None).unwrap();
    state.reply(old).unwrap();
    state.access(107, Some(access)).unwrap();
    assert_eq!(state.queue.cached_grant(state.lease().unwrap(), canvas).unwrap(), Some((2, 1)));
}

#[test]
fn account_pause_bypasses_full_queue_and_preserves_durable_receipts() {
    let (tx, commands) = mpsc::sync_channel(1);
    let (events, rx) = mpsc::sync_channel(4);
    let worker = WorldWorker {
        alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        tx,
        rx,
        sequence: AtomicU64::new(1),
        _join: std::thread::spawn(|| {}),
        auth_fence: Arc::new(AuthFence::default()),
        priority: Arc::new(Priority::default()),
        presence_slot: Arc::new(Mutex::new(None)),
        wakeup: Arc::new(Wakeup::default()),
        ui_wakeup: crate::WakeupNotifier::default(),
        patch_cache: Arc::new(Mutex::new(patch::PatchBlobCache::default())),
    };
    worker.send(Command::Retry).unwrap();
    let old = worker.auth_fence.ticket();
    assert!(matches!(worker.send(Command::Retry), Err(Error::Busy)));
    let sequence = worker.send(Command::Access(None)).unwrap();
    assert!(worker.auth_fence.paused());
    assert!(!worker.auth_fence.allowed(old));
    assert_eq!(worker.priority.take().unwrap().sequence, sequence);
    assert_eq!(commands.try_recv().unwrap().ticket, old);
    let canvas = CanvasId::new(&"1".repeat(32)).unwrap();
    assert!(events.try_send(Stamped { ticket: old, value: Event::CachedCanvases { items: vec![] } }).is_ok());
    assert!(events.try_send(Stamped { ticket: old, value: Event::ViewSaved { sequence: 1, canvas } }).is_ok());
    assert!(matches!(worker.poll().unwrap(), Event::ViewSaved { sequence: 1, .. }));
    assert!(matches!(worker.poll(), Err(TryRecvError::Empty)));
    worker.send(Command::Retry).unwrap();
    assert!(worker.auth_fence.paused(), "Retry cannot restore account authorization");
}

#[test]
fn paused_access_cannot_activate_or_schedule_queued_http() {
    let (_root, mut state, canvas) = fixture();
    let fence = Arc::new(AuthFence::default());
    let access = state.access.as_ref().unwrap().copy_for_worker().with_auth_fence(Arc::clone(&fence), 0, false);
    let copy = access.copy_for_worker();
    fence.pause();
    assert!(state.access(2, Some(copy)).is_err());
    assert!(access.verify_identity(None).is_err());
    assert!(access.thumbnail_reader(None).unwrap().scene(state.replicas[&canvas].info(), &mut || true).is_err());
    state.auth_fence.pause();
    let (sender, jobs) = mpsc::sync_channel(1);
    state.schedule(&sender).unwrap();
    state.schedule_presence(&[sender], Instant::now()).unwrap();
    assert!(jobs.try_recv().is_err());
}

#[test]
fn switching_accounts_retains_saved_local_operation_acknowledgments() {
    let (_root, mut state, canvas) = fixture();
    state.command(10, Command::Edit { canvas, action: Edit::Rename { name: "Kept locally".into(), expected_revision: 0 } }).unwrap();
    state.access(11, None).unwrap();
    assert!(state.outbound.iter().any(|event| matches!(event, Event::Saved { sequence: 10, .. })));
    assert!(!state.outbound.iter().any(|event| matches!(event, Event::State { .. })));
}

fn test_stroke(canvas: CanvasId, owner: OwnerId, n: u128) -> photocraft_scene::Stroke {
    photocraft_scene::Stroke {
        id: photocraft_scene::StrokeId::new(&format!("{n:032x}")).unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: Default::default(),
        points: vec![[1.0, 2.0], [3.0, 4.0]],
        width: 3.0,
        color: photocraft_scene::Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        layer: 0,
        brush: None,
        samples: None,
        preserve_alpha: false,
    }
}

#[test]
fn edit_succeeds_while_catchup_is_incomplete_and_still_guards_partial_import_or_missing_grant() {
    let (_root, mut state, canvas) = fixture();
    let owner = state.lease().unwrap().scope().profile;
    // Simulate server advancing ahead of cached snapshot so !replica.complete().
    let mut ahead = state.replicas[&canvas].info().clone();
    ahead.revision = 5;
    state.replicas.get_mut(&canvas).unwrap().update_info(ahead).unwrap();
    assert!(!state.replicas[&canvas].complete());

    // Local Edit must succeed while catch-up is incomplete!
    state.command(10, Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, 501) } }).unwrap();
    assert!(state.outbound.iter().any(|e| matches!(e, Event::Saved { sequence: 10, .. })));
    assert!(state.outbound.iter().any(|e| matches!(e, Event::State { pending: 1, display, .. } if display.strokes.len() == 1)));

    // Missing cached grant must still block Edit cleanly.
    let no_grant = CanvasId::new(&format!("{:032x}", 888)).unwrap();
    let world_no_grant = WorldState::new(no_grant, owner, "NoGrant".into()).unwrap();
    let info_no_grant = wire::CanvasSummary {
        canvas: no_grant,
        owner,
        name: "NoGrant".into(),
        initial_name: "NoGrant".into(),
        revision: 0,
        epoch: 1,
        import_origin: None,
        updated_ms: 0,
    };
    state.replicas.insert(no_grant, WorldReplica::open(info_no_grant, Some(world_no_grant)).unwrap());
    state.selected = Some(no_grant);
    assert!(state.command(11, Command::Edit { canvas: no_grant, action: Edit::AddStroke { stroke: test_stroke(no_grant, owner, 502) } }).is_err());

    // Incomplete import_origin must still block Edit cleanly.
    let lease = state.lease().unwrap().clone();
    let mut src = state.queue.load_snapshot(&lease, canvas).unwrap().unwrap();
    src.apply(&AcceptedOp {
        revision: 1,
        op: WorldOp {
            id: OpId::new(&format!("{:032x}", 700)).unwrap(),
            canvas,
            author: owner,
            device: lease.scope().device,
            sequence: 1,
            authority_epoch: 1,
            action: Edit::Rename { name: "Imported".into(), expected_revision: 0 },
        },
    })
    .unwrap();
    let target = CanvasId::new(&format!("{:032x}", 701)).unwrap();
    let imported = src.import_to(target, owner).unwrap();
    let partial = imported.replay_to(0).unwrap();
    state.queue.grant(&lease, target, 1, 1).unwrap();
    let target_info = wire::CanvasSummary {
        canvas: target,
        owner,
        name: partial.name.clone(),
        initial_name: partial.initial_name().to_owned(),
        revision: 1,
        epoch: 1,
        import_origin: partial.import_origin.clone(),
        updated_ms: 0,
    };
    state.replicas.insert(target, WorldReplica::open(target_info, Some(partial)).unwrap());
    state.selected = Some(target);
    assert!(state.command(12, Command::Edit { canvas: target, action: Edit::AddStroke { stroke: test_stroke(target, owner, 503) } }).is_err());
}

#[test]
fn rapid_presence_calls_coalesce_without_blocking_edit_and_disconnected_maps_to_unavailable() {
    let (tx, commands) = mpsc::sync_channel(1);
    let (_events, rx) = mpsc::sync_channel(4);
    let worker = WorldWorker {
        alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        tx,
        rx,
        sequence: AtomicU64::new(1),
        _join: std::thread::spawn(|| {}),
        auth_fence: Arc::new(AuthFence::default()),
        priority: Arc::new(Priority::default()),
        presence_slot: Arc::new(Mutex::new(None)),
        wakeup: Arc::new(Wakeup::default()),
        ui_wakeup: crate::WakeupNotifier::default(),
        patch_cache: Arc::new(Mutex::new(patch::PatchBlobCache::default())),
    };
    let canvas = CanvasId::new(&"1".repeat(32)).unwrap();
    let owner = OwnerId::new(&"2".repeat(32)).unwrap();
    for i in 0..1000_u32 {
        let action = Action::Presence {
            canvas,
            epoch: 1,
            camera: photocraft_scene::coordinates::home(canvas),
            preview: vec![[f64::from(i), 1.0]],
            cursor: Some(Default::default()),
            stroke: None,
            active_layer: 0,
        };
        worker.presence(action).unwrap();
    }
    // 1000 presence calls leave the durable command channel completely free for Command::Edit!
    worker.send(Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, 1) } }).unwrap();
    assert!(matches!(commands.try_recv().unwrap().command, Command::Edit { .. }));
    // Only the latest presence sample was retained in the 1-slot coalescing lane.
    let latest = take_presence(&worker.presence_slot).unwrap();
    assert!(matches!(latest.action, Action::Presence { preview, .. } if preview == vec![[999.0, 1.0]]));

    // Dropping the command receiver causes WorldWorker::send to return Error::Unavailable (not Busy).
    drop(commands);
    assert!(matches!(worker.send(Command::Retry), Err(Error::Unavailable)));
}

#[test]
fn contiguous_ack_skips_extra_info_rtt_while_noncontiguous_still_requests_info() {
    let (_root, mut state, canvas) = fixture();
    let owner = state.lease().unwrap().scope().profile;
    // 1. Contiguous ACK: rev 0 -> 1 must NOT enqueue Action::Info.
    state.command(10, Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, 1) } }).unwrap();
    let lease = state.lease().unwrap().clone();
    let op1 = state.pending_cache[&canvas][0].clone();
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 0,
            action: Action::Append { operation: op1.clone() },
            result: Ok(Response::Accepted { event: Box::new(AcceptedOp { revision: 1, op: op1 }) }),
        })
        .unwrap();
    assert!(!state.requests.iter().any(|(_, a)| matches!(a, Action::Info { .. })));
    assert!(state.pending_cache[&canvas].is_empty());

    // 2. Non-contiguous ACK: rev 1 -> 3 (peer event at rev 2) MUST enqueue Action::Info.
    state.command(11, Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, 2) } }).unwrap();
    let op2 = state.pending_cache[&canvas][0].clone();
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 0,
            action: Action::Append { operation: op2.clone() },
            result: Ok(Response::Accepted { event: Box::new(AcceptedOp { revision: 3, op: op2 }) }),
        })
        .unwrap();
    assert!(state.requests.iter().any(|(_, a)| matches!(a, Action::Info { canvas: c } if *c == canvas)));
    let _ = lease;
}

#[test]
fn pending_cache_stays_consistent_across_enqueue_ack_and_restart() {
    let (root, mut state, canvas) = fixture();
    let lease = state.lease().unwrap().clone();
    let scope = lease.scope().clone();
    let owner = scope.profile;
    for i in 1..=5_u128 {
        state.command(i as u64, Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, i) } }).unwrap();
    }
    assert_eq!(state.pending_cache[&canvas].len(), 5);
    let op1 = state.pending_cache[&canvas][0].clone();
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 0,
            action: Action::Append { operation: op1.clone() },
            result: Ok(Response::Accepted { event: Box::new(AcceptedOp { revision: 1, op: op1 }) }),
        })
        .unwrap();
    assert_eq!(state.pending_cache[&canvas].len(), 4);
    assert!(matches!(state.outbound.back(), Some(Event::State { pending: 4, .. })));
    drop(state);

    // Reopen queue and seed fresh Coordinator via Command::Open(canvas).
    let mut queue = WorldOutbox::open(root.path().join("queue.db")).unwrap();
    let lease = queue.activate(scope.clone()).unwrap();
    let mut reopened = Coordinator {
        auth_fence: Arc::new(AuthFence::default()),
        auth_ticket: 0,
        queue,
        access: Some(WorldAccess { auth: None, scope, credential: "test-only-secret".into() }),
        lease: Some(lease),
        generation: 1,
        replicas: BTreeMap::new(),
        pending_cache: HashMap::new(),
        single_op_remaining: HashMap::new(),
        checkpoint_transfers: BTreeMap::new(),
        verifying_checkpoints: BTreeMap::new(),
        history_backfills: BTreeMap::new(),
        ckpt_jobs_out: VecDeque::new(),
        selected: None,
        requests: VecDeque::new(),
        recovery_resume: BTreeMap::new(),
        outbound: VecDeque::new(),
        inflight: false,
        next_poll: Instant::now(),
        network_after: Instant::now(),
        retry_failures: 0,
        retry_jitter_seq: 0,
        cached_directory: None,
        directory_start: None,
        directory_scan: None,
        presence: presence::Lane::default(),
        ws: None,
        ws_stopped: false,
        patch_cache: Arc::new(Mutex::new(patch::PatchBlobCache::default())),
        patch_lane: patch::PatchTransferLane::default(),
        ui_wakeup: crate::WakeupNotifier::default(),
    };
    reopened.command(100, Command::Open(canvas)).unwrap();
    assert_eq!(reopened.pending_cache[&canvas].len(), 4);
    assert!(matches!(
        reopened.outbound.iter().find(|e| matches!(e, Event::State { .. })),
        Some(Event::State { pending: 4, display, .. }) if display.strokes.len() == 5
    ));
}

#[test]
fn directory_pagination_allows_updated_ms_desc_and_name_order_even_when_canvas_id_decreases() {
    let (_root, mut state, canvas) = fixture();
    let owner = state.lease().unwrap().scope().profile;
    let item_hi = wire::CanvasSummary {
        canvas: CanvasId::new(&format!("{:032x}", 50)).unwrap(),
        owner,
        name: "Recent Alpha".into(),
        import_origin: None,
        initial_name: "Recent Alpha".into(),
        revision: 0,
        epoch: 1,
        updated_ms: 900,
    };
    let item_lo = wire::CanvasSummary {
        canvas: CanvasId::new(&format!("{:032x}", 10)).unwrap(),
        owner,
        name: "Older Beta".into(),
        import_origin: None,
        initial_name: "Older Beta".into(),
        revision: 0,
        epoch: 1,
        updated_ms: 500,
    };
    let item_fixture = wire::CanvasSummary {
        canvas,
        owner,
        name: "Original".into(),
        import_origin: None,
        initial_name: "Original".into(),
        revision: 0,
        epoch: 1,
        updated_ms: 100,
    };
    state.command(1, Command::Request(Action::List { after: None, limit: 1 })).unwrap();
    state.reply(directory_reply(&state, 1, None, vec![item_hi.clone()], Some(item_hi.canvas))).unwrap();
    state.command(2, Command::Request(Action::List { after: Some(item_hi.canvas), limit: 2 })).unwrap();
    // item_lo.canvas < item_hi.canvas, which v5 rejected, must succeed under v6 updated_ms DESC order!
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 2,
            action: Action::List { after: Some(item_hi.canvas), limit: 2 },
            result: Ok(Response::Canvases { items: vec![item_lo, item_fixture], next: None }),
        })
        .unwrap();
    assert!(!state.outbound.iter().any(|e| matches!(e, Event::Revoked { .. })));
    assert!(state.replicas.contains_key(&canvas));
}

#[test]
fn accept_code_installs_replica_and_grant() {
    let (_root, mut state, _) = fixture();
    let invited_canvas = CanvasId::new(&format!("{:032x}", 777)).unwrap();
    let owner = OwnerId::new(&format!("{:032x}", 888)).unwrap();
    let info = wire::CanvasSummary {
        canvas: invited_canvas,
        owner,
        name: "Short Invite Canvas".into(),
        import_origin: None,
        initial_name: "Short Invite Canvas".into(),
        revision: 0,
        epoch: 1,
        updated_ms: 1234,
    };
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 55,
            action: Action::AcceptCode { code_or_token: "ABCD-EFGH".into() },
            result: Ok(Response::Canvas { info }),
        })
        .unwrap();
    assert!(state.replicas.contains_key(&invited_canvas));
    assert_eq!(state.queue.cached_grant(state.lease().unwrap(), invited_canvas).unwrap(), Some((1, 1)));
}

#[test]
fn append_preempts_background_get_prefs_and_fetch_media() {
    use photocraft_scene::{
        RegionKey, Srgba,
        shared::{PatchId, PatchKind, RasterPatch},
    };

    let (_root, mut state, canvas) = fixture();
    let owner = state.lease().unwrap().scope().profile;
    let other_canvas = CanvasId::new(&format!("{:032x}", 444)).unwrap();
    let bg_hash1 = AssetHash::new(&"a".repeat(64)).unwrap();
    let bg_hash2 = AssetHash::new(&"b".repeat(64)).unwrap();
    let active_hash = AssetHash::new(&"c".repeat(64)).unwrap();

    // Seed background housekeeping ahead of interactive mutations.
    state.command(1, Command::Request(Action::GetPrefs { canvas })).unwrap();
    state.command(2, Command::Request(Action::List { after: None, limit: 128 })).unwrap();
    state.command(3, Command::Request(Action::FetchMedia { canvas: other_canvas, hash: bg_hash1, offset: 0 })).unwrap();
    state.requests.push_back((4, Action::Info { canvas: other_canvas }));
    assert!(state.patch_lane.enqueue_download(0, other_canvas, bg_hash2, false));

    // User queues an interactive stroke on the active canvas.
    state.command(10, Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, 101) } }).unwrap();
    let (sender, jobs) = mpsc::sync_channel(4);
    state.schedule(&sender).unwrap();
    let job1 = jobs.try_recv().expect("Append must be scheduled immediately");
    assert!(matches!(job1.action, Action::Append { ref operation } if operation.canvas == canvas), "expected Append, got {:?}", job1.action);

    // Acknowledge Append and verify active-canvas UploadPatchChunk also preempts background work.
    assert!(matches!(job1.action, Action::Append { .. }));
    let Action::Append { operation: op1 } = job1.action else {
        return;
    };
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 0,
            action: Action::Append { operation: op1.clone() },
            result: Ok(Response::Accepted { event: Box::new(AcceptedOp { revision: 1, op: op1 }) }),
        })
        .unwrap();

    let blob = vec![7u8; 32];
    let patch_hash = AssetHash::new(&patch::sha256_hex(&blob)).unwrap();
    let patch = RasterPatch {
        id: PatchId::new(&format!("{:032x}", 202)).unwrap(),
        canvas,
        owner,
        layer: 0,
        anchor: RegionKey::default(),
        offset: [0.0, 0.0],
        width: 4.0,
        height: 4.0,
        pixel_w: 2,
        pixel_h: 2,
        kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: patch_hash, mask_byte_len: blob.len() as u64 },
        preserve_alpha: false,
    };
    state.command(11, Command::AddPatch { canvas, patch: Box::new(patch), blobs: vec![(patch_hash, blob.clone())] }).unwrap();
    state.schedule(&sender).unwrap();
    let job2 = jobs.try_recv().expect("UploadPatchChunk must preempt background requests");
    assert!(
        matches!(job2.action, Action::UploadPatchChunk { canvas: c, hash, .. } if c == canvas && hash == patch_hash),
        "expected UploadPatchChunk, got {:?}",
        job2.action
    );
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 0,
            action: job2.action,
            result: Ok(Response::PatchChunk { complete: true, received_bytes: blob.len() as u64 }),
        })
        .unwrap();

    // Upload the AddPatch op itself while a non-active FetchMedia transfer is parked mid-download.
    state.patch_lane.active_download =
        Some(patch::PatchDownloadState { canvas: other_canvas, hash: bg_hash2, sequences: Vec::new(), bytes: vec![1, 2, 3], expected_total: Some(128) });
    state.schedule(&sender).unwrap();
    let job3 = jobs.try_recv().expect("AddPatch Append must preempt stalled non-active active_download");
    assert!(matches!(job3.action, Action::Append { .. }), "expected Append for AddPatch, got {:?}", job3.action);
    let Action::Append { operation: op2 } = job3.action else {
        return;
    };
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 0,
            action: Action::Append { operation: op2.clone() },
            result: Ok(Response::Accepted { event: Box::new(AcceptedOp { revision: 2, op: op2 }) }),
        })
        .unwrap();

    // Explicit active-canvas ReadPatchBlob preempts background GetPrefs/List and non-active active_download.
    state.command(12, Command::ReadPatchBlob { canvas, hash: active_hash }).unwrap();
    state.schedule(&sender).unwrap();
    let job4 = jobs.try_recv().expect("Active ReadPatchBlob must preempt GetPrefs/List");
    assert!(
        matches!(job4.action, Action::FetchMedia { canvas: c, hash, offset: 0 } if c == canvas && hash == active_hash),
        "expected active FetchMedia, got {:?}",
        job4.action
    );
    assert!(
        state
            .reply(Reply {
                generation: state.generation,
                sequence: 12,
                action: job4.action,
                result: Err(Error::Rejected { code: "invalid".into(), message: "skip".into() }),
            })
            .is_err()
    );

    // Once interactive work is empty, background housekeeping drains cleanly.
    state.network_after = Instant::now();
    state.schedule(&sender).unwrap();
    let job5 = jobs.try_recv().expect("Background GetPrefs should drain after interactive queue");
    assert!(matches!(job5.action, Action::GetPrefs { canvas: c } if c == canvas), "expected GetPrefs, got {:?}", job5.action);
}

#[test]
fn transient_error_uses_jittered_250ms_500ms_2s_backoff_and_409_still_quarantines() {
    let (_root, mut state, canvas) = fixture();
    let owner = state.lease().unwrap().scope().profile;
    let lease = state.lease().unwrap().clone();

    state.command(10, Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, 1) } }).unwrap();
    let (sender, jobs) = mpsc::sync_channel(4);

    let expected_ranges = [
        (Duration::from_millis(200), Duration::from_millis(300)),
        (Duration::from_millis(400), Duration::from_millis(600)),
        (Duration::from_millis(1600), Duration::from_millis(2400)),
        (Duration::from_millis(1600), Duration::from_millis(2400)),
    ];

    let mut op1_saved = None;
    for (idx, (min_d, max_d)) in expected_ranges.into_iter().enumerate() {
        state.network_after = Instant::now();
        state.schedule(&sender).unwrap();
        let job = jobs.try_recv().expect("pending Append must schedule when cooldown elapsed");
        assert!(matches!(job.action, Action::Append { .. }), "expected Append, got {:?}", job.action);
        let Action::Append { ref operation } = job.action else {
            return;
        };
        op1_saved = Some(operation.clone());

        let before = Instant::now();
        let err = state.reply(Reply { generation: state.generation, sequence: job.sequence, action: job.action, result: Err(Error::Unavailable) });
        assert!(matches!(err, Err(Error::Unavailable)));
        let cooldown = state.network_after.saturating_duration_since(before);
        assert!(
            cooldown >= min_d && cooldown <= max_d.saturating_add(Duration::from_millis(25)),
            "attempt {idx} cooldown {cooldown:?} outside expected [{min_d:?}, {max_d:?}]"
        );
        // While still inside cooldown window, schedule() must not emit a job.
        state.schedule(&sender).unwrap();
        assert!(jobs.try_recv().is_err(), "schedule must respect active backoff cooldown");
    }

    // Any successful reply resets backoff back to 250ms (±20%).
    let op1 = op1_saved.unwrap();
    state
        .reply(Reply {
            generation: state.generation,
            sequence: 0,
            action: Action::Append { operation: op1.clone() },
            result: Ok(Response::Accepted { event: Box::new(AcceptedOp { revision: 1, op: op1 }) }),
        })
        .unwrap();
    assert_eq!(state.retry_failures, 0);

    state.command(11, Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, 2) } }).unwrap();
    state.network_after = Instant::now();
    state.schedule(&sender).unwrap();
    let job_reset = jobs.try_recv().unwrap();
    let before_reset = Instant::now();
    assert!(
        state
            .reply(Reply { generation: state.generation, sequence: job_reset.sequence, action: job_reset.action.clone(), result: Err(Error::Unavailable) })
            .is_err()
    );
    let reset_cooldown = state.network_after.saturating_duration_since(before_reset);
    assert!(
        reset_cooldown >= Duration::from_millis(200) && reset_cooldown <= Duration::from_millis(325),
        "post-success backoff must reset to 250ms (±20%), got {reset_cooldown:?}"
    );

    // Terminal 409 Conflict / sequence mismatch quarantines immediately with no retry loop.
    state.network_after = Instant::now();
    state.schedule(&sender).unwrap();
    let conflict_job = jobs.try_recv().unwrap();
    assert!(matches!(conflict_job.action, Action::Append { .. }));
    let Action::Append { operation: op2 } = conflict_job.action.clone() else {
        return;
    };
    let conflict_err = state.reply(Reply {
        generation: state.generation,
        sequence: conflict_job.sequence,
        action: conflict_job.action,
        result: Err(Error::Rejected { code: "conflict".into(), message: "409 sequence mismatch".into() }),
    });
    assert!(matches!(conflict_err, Err(Error::Rejected { ref code, .. }) if code == "conflict"));
    assert!(state.queue.pending(&lease, 10).unwrap().is_empty(), "409 must quarantine op out of pending");
    let recovered = state.queue.recovery(&lease, 10).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].operation, op2);
    assert_eq!(recovered[0].reason, RecoveryReason::Conflict);
    assert!(state.requests.iter().any(|(_, a)| matches!(a, Action::Info { canvas: c } if *c == canvas)));

    // Terminal AccessRemoved (unauthorized) revokes and quarantines without retry loop.
    state.reply(info_reply(&state, canvas, 0)).unwrap();
    state.requests.clear();
    let err = state.reply(Reply {
        generation: state.generation,
        sequence: 0,
        action: Action::Info { canvas },
        result: Err(Error::Rejected { code: "unauthorized".into(), message: "AccessRemoved".into() }),
    });
    assert!(matches!(err, Err(Error::Rejected { ref code, .. }) if code == "unauthorized"));
    assert!(state.outbound.iter().any(|ev| matches!(ev, Event::Revoked { canvas: c } if *c == canvas)));
    assert!(!state.replicas.contains_key(&canvas));
}

#[test]
fn batch_assembly_respects_count_byte_cap_and_remix_or_patch_boundaries() {
    use photocraft_scene::shared::{PatchId, PatchKind, RasterPatch};

    let (_root, mut state, canvas) = fixture();
    let owner = state.lease().unwrap().scope().profile;
    let lease = state.lease().unwrap().clone();

    // 1. 1 pending op emits Action::Append; 2 pending ops emit Action::AppendBatch.
    state.command(1, Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, 1) } }).unwrap();
    let plan1 = state.next_pending_upload_work(&lease).unwrap();
    assert!(matches!(plan1.ready, Some((0, Action::Append { .. }))));

    state.command(2, Command::Edit { canvas, action: Edit::AddStroke { stroke: test_stroke(canvas, owner, 2) } }).unwrap();
    let plan2 = state.next_pending_upload_work(&lease).unwrap();
    assert!(matches!(plan2.ready, Some((0, Action::AppendBatch { ref operations })) if operations.len() == 2));

    // 2. PlaceMedia stops batch assembly before the media op (so batch stays len 2, not 3).
    state.command(3, Command::Edit { canvas, action: media(&state, canvas) }).unwrap();
    let plan3 = state.next_pending_upload_work(&lease).unwrap();
    assert!(matches!(plan3.ready, Some((0, Action::AppendBatch { ref operations })) if operations.len() == 2));

    // 3. Un-uploaded AddPatch blob stops batch assembly before the AddPatch op.
    let (_root2, mut state2, canvas2) = fixture();
    let owner2 = state2.lease().unwrap().scope().profile;
    let lease2 = state2.lease().unwrap().clone();
    state2.command(1, Command::Edit { canvas: canvas2, action: Edit::AddStroke { stroke: test_stroke(canvas2, owner2, 10) } }).unwrap();
    state2.command(2, Command::Edit { canvas: canvas2, action: Edit::AddStroke { stroke: test_stroke(canvas2, owner2, 11) } }).unwrap();
    let png = vec![1_u8, 2, 3, 4];
    let hash = AssetHash::new(&patch::sha256_hex(&png)).unwrap();
    let patch_obj = RasterPatch {
        id: PatchId::new(&format!("{:032x}", 88)).unwrap(),
        canvas: canvas2,
        owner: owner2,
        layer: 0,
        anchor: Default::default(),
        offset: [0.0, 0.0],
        width: 4.0,
        height: 4.0,
        pixel_w: 1,
        pixel_h: 1,
        kind: PatchKind::Fill { color: photocraft_scene::Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: hash, mask_byte_len: png.len() as u64 },
        preserve_alpha: false,
    };
    state2.command(3, Command::AddPatch { canvas: canvas2, patch: Box::new(patch_obj), blobs: vec![(hash, png)] }).unwrap();
    let plan_patch = state2.next_pending_upload_work(&lease2).unwrap();
    assert!(matches!(plan_patch.ready, Some((0, Action::AppendBatch { ref operations })) if operations.len() == 2));

    // 4. MAX_APPEND_BATCH_BYTES (512 KiB) splits large strokes cleanly below 512 KiB.
    let (_root3, mut state3, canvas3) = fixture();
    let owner3 = state3.lease().unwrap().scope().profile;
    let lease3 = state3.lease().unwrap().clone();
    // Each stroke has 6,000 points (~150 KiB JSON), so at most 3 fit under 512 KiB even with 6 queued.
    for i in 1..=6_u128 {
        let mut big = test_stroke(canvas3, owner3, 500 + i);
        big.points = (0..6_000).map(|k| [f64::from(k) * 0.01, f64::from(k) * 0.02]).collect();
        state3.command(i as u64, Command::Edit { canvas: canvas3, action: Edit::AddStroke { stroke: big } }).unwrap();
    }
    let plan_big = state3.next_pending_upload_work(&lease3).unwrap();
    let Some((0, Action::AppendBatch { operations })) = plan_big.ready else {
        panic!("expected AppendBatch for large strokes");
    };
    assert!(operations.len() >= 2 && operations.len() < 6, "expected byte-capped batch between 2 and 5, got {}", operations.len());
    let wire_len = serde_json::to_vec(&wire::Request { version: wire::VERSION, action: Action::AppendBatch { operations } }).unwrap().len();
    assert!(wire_len <= MAX_APPEND_BATCH_BYTES + 128, "wire batch size {wire_len} must respect MAX_APPEND_BATCH_BYTES");

    // 5. External Command::Request(Action::AppendBatch { .. }) is blocked.
    let op = state3.pending_cache[&canvas3][0].clone();
    assert!(state3.command(99, Command::Request(Action::AppendBatch { operations: vec![op] })).is_err());
}

#[test]
fn world_worker_invokes_wakeup_on_outbound_events_and_keeps_background_cadence() {
    use std::sync::atomic::AtomicUsize;

    // 1. Real background WorldWorker invokes wakeup immediately on outbound events.
    let dir = tempfile::tempdir().unwrap();
    let worker = WorldWorker::start(dir.path().join("world-queue.sqlite3"), None).unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let (sig_tx, sig_rx) = mpsc::sync_channel::<()>(16);
    let wakes_cb = Arc::clone(&wakes);
    worker.set_wakeup(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::Relaxed);
        let _ = sig_tx.try_send(());
    }));
    let seq = worker.send(Command::Access(None)).unwrap();
    sig_rx.recv_timeout(Duration::from_secs(2)).expect("WorldWorker must invoke wakeup immediately on Command::Access");
    assert!(wakes.load(Ordering::Relaxed) >= 1);
    let mut saw_activated = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(Event::Activated { sequence, scope: None }) = worker.poll()
            && sequence == seq
        {
            saw_activated = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_activated, "expected Event::Activated after wakeup");

    // 2. Coordinator::flush_outbound fires wakeup once per non-empty flush and zero times when empty.
    let (_root, mut state, canvas) = fixture();
    let flush_wakes = Arc::new(AtomicUsize::new(0));
    let flush_wakes_cb = Arc::clone(&flush_wakes);
    state.ui_wakeup.set(Some(Arc::new(move || {
        flush_wakes_cb.fetch_add(1, Ordering::Relaxed);
    })));
    let (tx, rx) = mpsc::sync_channel::<Stamped<Event>>(16);
    state.outbound.clear();
    assert!(state.flush_outbound(&tx));
    assert_eq!(flush_wakes.load(Ordering::Relaxed), 0, "empty flush must not invoke UI wakeup");
    state.outbound.push_back(Event::Response { sequence: 0, response: Response::Peers { peers: vec![] } });
    assert!(state.flush_outbound(&tx));
    assert_eq!(flush_wakes.load(Ordering::Relaxed), 1, "outbound peers flush must invoke UI wakeup once");
    assert!(matches!(rx.try_recv().unwrap().value, Event::Response { sequence: 0, response: Response::Peers { .. } }));
    assert_eq!(state.selected, Some(canvas));

    // 3. Autonomous background HTTP fallback (500 ms) and WS safety-net (30 s) cadence remain intact.
    assert_eq!(HTTP_POLL_FALLBACK, Duration::from_millis(500));
    assert_eq!(HTTP_POLL_WS_SAFETY_NET, Duration::from_secs(30));
}
