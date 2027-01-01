use super::*;
use photocraft_scene::shared::{AcceptedOp, WorldOp};
fn hex(n: u32) -> String {
    format!("{n:032x}")
}
fn profile(n: u32) -> OwnerId {
    OwnerId::new(&hex(n)).unwrap()
}
fn device(n: u32) -> DeviceId {
    DeviceId::new(&hex(n)).unwrap()
}
fn fixture() -> WorldState {
    WorldState::new(CanvasId::new(&hex(1)).unwrap(), profile(10), "Synthetic history".into()).unwrap()
}
fn add(world: &mut WorldState, writer: u32, author: u32, id: u32) {
    let stroke = Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
        canvas: world.canvas,
        owner: profile(author),
        revision: 0,
        anchor: Default::default(),
        points: vec![[0., 0.]],
        width: 4.,
        color: Srgba { rgba: [0., 0., 0., 1.] },
        erase: false,
        brush: None,
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    apply(world, writer, author, Edit::AddStroke { stroke });
}
fn apply(world: &mut WorldState, writer: u32, author: u32, action: Edit) {
    world
        .apply(&AcceptedOp {
            revision: world.revision + 1,
            op: WorldOp {
                id: OpId::new(&hex(1000 + world.revision as u32)).unwrap(),
                canvas: world.canvas,
                author: profile(author),
                device: device(writer),
                sequence: world.next_sequence(device(writer)).unwrap(),
                authority_epoch: 1,
                action,
            },
        })
        .unwrap();
}
fn target(world: &WorldState, redo: bool) -> Option<StrokeId> {
    match history_target(world, profile(10), device(20), redo) {
        Some(Target::Stroke(id, _)) => Some(id),
        _ => None,
    }
}

#[test]
fn undo_redo_selection_is_device_local_and_new_drawing_invalidates_old_redo() {
    let mut world = fixture();
    add(&mut world, 20, 10, 100);
    add(&mut world, 20, 10, 101);
    add(&mut world, 21, 10, 102);
    add(&mut world, 22, 11, 103);
    let first = StrokeId::new(&hex(100)).unwrap();
    let second = StrokeId::new(&hex(101)).unwrap();
    assert_eq!(target(&world, false), Some(second));
    apply(&mut world, 20, 10, Edit::SetStrokeVisible { stroke: second, visible: false });
    assert_eq!(target(&world, true), Some(second));
    assert_eq!(target(&world, false), Some(first));
    apply(&mut world, 20, 10, Edit::SetStrokeVisible { stroke: first, visible: false });
    assert_eq!(target(&world, true), Some(first));
    apply(&mut world, 20, 10, Edit::SetStrokeVisible { stroke: first, visible: true });
    assert_eq!(target(&world, true), Some(second));
    assert_eq!(target(&world, false), Some(first));
    add(&mut world, 20, 10, 104);
    assert!(target(&world, true).is_none());
    assert!(world.strokes.get(&StrokeId::new(&hex(102)).unwrap()).unwrap().visible);
    assert!(world.strokes.get(&StrokeId::new(&hex(103)).unwrap()).unwrap().visible);
}
#[test]
fn parameter_preflight_rejects_large_arrays_deep_nesting_and_unknown_fields() {
    assert!(parse::<Name>(&json!({"name":"ok","author":"spoof"})).is_err());
    assert!(parse::<Draw>(&json!({"points":vec![[0,0];photocraft_scene::MAX_POINTS+1]})).is_err());
    let mut deep = json!({});
    for _ in 0..26 {
        deep = json!([deep]);
    }
    assert!(parse::<Name>(&deep).is_err());
    assert!(parse::<Name>(&json!({"name":"x".repeat(8193)})).is_err());
}

#[test]
fn tour_cancel_survives_concurrent_deletion_of_the_playing_route() {
    use photocraft_scene::shared::{Tour, TourId, TourStop, tours::TourPlayback};
    let world = fixture();
    let tour = Tour {
        id: TourId::new(&hex(500)).unwrap(),
        canvas: world.canvas,
        name: "Deleted route".into(),
        revision: 1,
        stops: vec![TourStop { camera: photocraft_scene::coordinates::home(world.canvas), travel_ms: 0, pause_ms: 1000, target: None }],
    };
    let mut session = Session::new();
    let world = std::sync::Arc::new(world);
    session.worlds.active = Some(crate::worlds::Canvas {
        info: wire::CanvasSummary {
            canvas: world.canvas,
            owner: world.owner,
            name: world.name.clone(),
            import_origin: None,
            initial_name: world.name.clone(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: world.clone(),
        display: world.clone(),
        pending: 0,
        notice: None,
        viewer: crate::worlds::Viewer {
            camera: photocraft_scene::coordinates::home(world.canvas),
            bookmarks: vec![],
            review: None,
            hidden_layers: 0,
            active_layer: 0,
        },
    });
    session.worlds.tour_playback = Some(TourPlayback::new(&tour).unwrap());
    // The route has already disappeared from the active scene. Cancellation is
    // a local playback action and must not require its old source to exist.
    assert!(world.tours.is_empty());
    let command = playback::specs().into_iter().find(|spec| spec.id == "komaphone.world.tour.control").unwrap();
    let result = (command.run)(&mut session, &json!({"state":"cancel"})).unwrap();
    assert_eq!(result, json!({"cancelled":true}));
    assert!(session.worlds.tour_playback.is_none());
}

#[test]
fn imported_stroke_copy_keeps_archive_credit_without_live_people_lookup() {
    let mut source = fixture();
    add(&mut source, 20, 10, 100);
    let mut imported = source.import_to(CanvasId::new(&hex(501)).unwrap(), profile(11)).unwrap();
    let stroke_id = *imported.strokes.keys().next().unwrap();
    let mut session = Session::new();
    let world = std::sync::Arc::new(imported.clone());
    session.worlds.active = Some(crate::worlds::Canvas {
        info: wire::CanvasSummary {
            canvas: world.canvas,
            owner: world.owner,
            name: world.name.clone(),
            initial_name: world.replay_to(0).unwrap().name,
            import_origin: world.import_origin.clone(),
            revision: world.revision,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: world.clone(),
        display: world.clone(),
        pending: 0,
        notice: None,
        viewer: crate::worlds::Viewer {
            camera: photocraft_scene::coordinates::home(world.canvas),
            bookmarks: vec![],
            review: None,
            hidden_layers: 0,
            active_layer: 0,
        },
    });
    assert!(session.worlds.people.is_empty());
    let copy = stroke_copy::specs().into_iter().find(|spec| spec.id == "komaphone.world.stroke.copy").unwrap();
    (copy.run)(&mut session, &json!({"stroke":stroke_id})).unwrap();
    let (frozen, id, credit) = session.worlds.stroke_copy_source.as_ref().unwrap();
    assert_eq!(credit.profile, source.owner);
    let action = frozen
        .copy_stroke(
            *id,
            credit.clone(),
            photocraft_scene::shared::StrokeCopyTarget {
                canvas: imported.canvas,
                id: StrokeId::new(&hex(502)).unwrap(),
                owner: imported.owner,
                anchor: Default::default(),
                offset: [10., 10.],
                scale: 1.,
            },
        )
        .unwrap();
    apply(&mut imported, 30, 11, action);
    let pasted = imported.strokes.get(&StrokeId::new(&hex(502)).unwrap()).unwrap();
    assert_eq!(pasted.stroke.owner, profile(11));
    assert_eq!(pasted.provenance.as_ref().unwrap().author.profile, source.owner);
    assert_eq!(world.revision, 1);
}

#[test]
fn undo_redo_enabled_reflects_history_target_and_rapid_clicks_target_distinct_strokes() {
    let root = tempfile::tempdir().unwrap();
    let mut world = fixture();
    add(&mut world, 20, 10, 100);
    add(&mut world, 20, 10, 101);
    add(&mut world, 20, 10, 102);

    let mut session = Session::new();
    session.enable_worlds(root.path().join("world.db"), Default::default()).unwrap();
    session.worlds.account = Some(crate::worlds::Account { endpoint: "https://localhost:43195".into(), profile: profile(10), device: device(20) });
    session.worlds.selected = Some(world.canvas);
    let world_canvas = world.canvas;
    let world_arc = std::sync::Arc::new(world);
    session.worlds.active = Some(crate::worlds::Canvas {
        info: wire::CanvasSummary {
            canvas: world_arc.canvas,
            owner: world_arc.owner,
            name: world_arc.name.clone(),
            import_origin: None,
            initial_name: world_arc.name.clone(),
            revision: world_arc.revision,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: world_arc.clone(),
        display: world_arc,
        pending: 0,
        notice: None,
        viewer: crate::worlds::Viewer {
            camera: photocraft_scene::coordinates::home(world_canvas),
            bookmarks: vec![],
            review: None,
            hidden_layers: 0,
            active_layer: 0,
        },
    });

    let specs = specs();
    let undo_spec = specs.iter().find(|s| s.id == "komaphone.world.undo").unwrap();
    let redo_spec = specs.iter().find(|s| s.id == "komaphone.world.redo").unwrap();

    // Initially undo is enabled and redo is disabled.
    assert!((undo_spec.enabled)(&session).is_ok());
    assert!((redo_spec.enabled)(&session).is_err());

    // 3 rapid Undo clicks before any worker Event::State returns must target 3 distinct strokes (102, 101, 100)!
    for _ in 0..3 {
        (undo_spec.run)(&mut session, &json!({})).unwrap();
    }
    assert!(session.worlds.busy());
    for id_num in [100, 101, 102] {
        let sid = StrokeId::new(&hex(id_num)).unwrap();
        assert!(!session.worlds.active.as_ref().unwrap().display.strokes[&sid].visible, "stroke {id_num} must be optimistically hidden");
    }
    assert!((undo_spec.enabled)(&session).is_err(), "no visible strokes remain to undo");
    assert!((redo_spec.enabled)(&session).is_ok(), "hidden strokes are now ready to redo");

    // 3 rapid Redo clicks restore all 3 strokes in LIFO order.
    for _ in 0..3 {
        (redo_spec.run)(&mut session, &json!({})).unwrap();
    }
    for id_num in [100, 101, 102] {
        let sid = StrokeId::new(&hex(id_num)).unwrap();
        assert!(session.worlds.active.as_ref().unwrap().display.strokes[&sid].visible, "stroke {id_num} must be optimistically restored");
    }
    assert!((undo_spec.enabled)(&session).is_ok());
    assert!((redo_spec.enabled)(&session).is_err());
}

#[test]
fn accept_and_preview_invite_commands_validate_both_short_codes_and_full_tokens() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::new();
    session.enable_worlds(root.path().join("world.db"), Default::default()).unwrap();
    session.worlds.account = Some(crate::worlds::Account { endpoint: "https://localhost:43195".into(), profile: profile(10), device: device(20) });

    let specs = specs();
    let preview = specs.iter().find(|s| s.id == "komaphone.world.previewInvite").unwrap();
    let cancel = specs.iter().find(|s| s.id == "komaphone.world.previewInvite.cancel").unwrap();
    let accept = specs.iter().find(|s| s.id == "komaphone.world.accept").unwrap();

    assert!((preview.run)(&mut session, &json!({"code_or_token": "ABCD-EFGH"})).is_ok());
    assert!((preview.run)(&mut session, &json!({"code_or_token": ""})).is_err());
    assert!((preview.run)(&mut session, &json!({"code_or_token": "ABCD\0EFGH"})).is_err());
    assert!((preview.run)(&mut session, &json!({"code_or_token": "A".repeat(600)})).is_err());

    assert!((accept.run)(&mut session, &json!({"code_or_token": "ABCD-EFGH"})).is_ok());
    assert!((accept.run)(&mut session, &json!({"canvas": hex(1), "id": hex(2), "secret": "a".repeat(64)})).is_ok());
    assert!((accept.run)(&mut session, &json!({"code_or_token": ""})).is_err());

    session.worlds.invite_preview = Some(crate::worlds::InvitePreview {
        canvas: CanvasId::new(&hex(1)).unwrap(),
        invite: OpId::new(&hex(2)).unwrap(),
        name: "Canvas".into(),
        owner_label: "Owner".into(),
        member_count: 1,
        expires_at_ms: 99999,
        code_or_token: "ABCD-EFGH".into(),
        endpoint: None,
    });
    assert!((cancel.run)(&mut session, &json!({})).is_ok());
    assert!(session.worlds.invite_preview.is_none());
}

#[test]
fn perf10_history_availability_cache_matches_uncached_across_edits_locks_and_remote() {
    use photocraft_scene::shared::LayerBlendMode;

    let root = tempfile::tempdir().unwrap();
    let mut session = Session::new();
    session.enable_worlds(root.path().join("perf10_world.db"), Default::default()).unwrap();
    session.worlds.account = Some(crate::worlds::Account { endpoint: "https://localhost:43195".into(), profile: profile(10), device: device(20) });

    let mut world = fixture();
    let canvas_id = world.canvas;
    add(&mut world, 20, 10, 200);
    let install = |session: &mut Session, world: &WorldState| {
        let arc = std::sync::Arc::new(world.clone());
        session.worlds.active = Some(crate::worlds::Canvas {
            info: wire::CanvasSummary {
                canvas: world.canvas,
                owner: world.owner,
                name: world.name.clone(),
                import_origin: None,
                initial_name: world.name.clone(),
                revision: world.revision,
                epoch: 1,
                updated_ms: 0,
            },
            canonical: arc.clone(),
            display: arc,
            pending: 0,
            notice: None,
            viewer: crate::worlds::Viewer {
                camera: photocraft_scene::coordinates::home(canvas_id),
                bookmarks: Vec::new(),
                review: None,
                active_layer: 0,
                hidden_layers: 0,
            },
        });
    };
    let assert_matches_uncached = |session: &Session, world: &WorldState| {
        let exp_u = eval_history_target(world, history_target(world, profile(10), device(20), false), false);
        let exp_r = eval_history_target(world, history_target(world, profile(10), device(20), true), true);
        assert_eq!(can_undo(session), exp_u);
        assert_eq!(can_redo(session), exp_r);
    };

    install(&mut session, &world);
    assert_matches_uncached(&session, &world);
    let misses_after_first = session.worlds.history_availability_cache_misses();
    assert_eq!(misses_after_first, 1, "first (can_undo, can_redo) pair should miss once and serve both");

    // 50 repeated frame checks must incur ZERO additional cache misses.
    for _ in 0..50 {
        assert_eq!(can_undo(&session), Ok(()));
        assert!(can_redo(&session).is_err());
    }
    assert_eq!(session.worlds.history_availability_cache_misses(), misses_after_first, "repeated UI frames must hit memoized history cache");

    // Undo stroke 200 -> cache invalidates immediately.
    let s200 = StrokeId::new(&hex(200)).unwrap();
    apply(&mut world, 20, 10, Edit::SetStrokeVisible { stroke: s200, visible: false });
    install(&mut session, &world);
    assert_matches_uncached(&session, &world);
    assert!(can_undo(&session).is_err());
    assert_eq!(can_redo(&session), Ok(()));
    assert_eq!(session.worlds.history_availability_cache_misses(), misses_after_first + 1);

    // Lock layer 0 -> redo now returns exact locked-layer disabled reason!
    let rev0 = world.layers_revision;
    apply(
        &mut world,
        20,
        10,
        Edit::UpdateLayer {
            expected_revision: rev0,
            layer: 0,
            name: "Layer 1".into(),
            opacity: 1.0,
            blend_mode: LayerBlendMode::Normal,
            locked: true,
            lock_alpha: false,
        },
    );
    install(&mut session, &world);
    assert_matches_uncached(&session, &world);
    assert_eq!(can_redo(&session), Err("Layer is locked — unlock it to undo or redo edits on this layer".into()));

    // Unlock layer 0 -> redo becomes available again.
    let rev1 = world.layers_revision;
    apply(
        &mut world,
        20,
        10,
        Edit::UpdateLayer {
            expected_revision: rev1,
            layer: 0,
            name: "Layer 1".into(),
            opacity: 1.0,
            blend_mode: LayerBlendMode::Normal,
            locked: false,
            lock_alpha: false,
        },
    );
    install(&mut session, &world);
    assert_matches_uncached(&session, &world);
    assert_eq!(can_redo(&session), Ok(()));

    // Remote edit from another author/device leaves our redo available and matches uncached.
    add(&mut world, 22, 11, 201);
    install(&mut session, &world);
    assert_matches_uncached(&session, &world);
    assert_eq!(can_redo(&session), Ok(()));

    // New local draw invalidates redo and enables undo.
    add(&mut world, 20, 10, 202);
    install(&mut session, &world);
    assert_matches_uncached(&session, &world);
    assert_eq!(can_undo(&session), Ok(()));
    assert!(can_redo(&session).is_err());

    // Checkpoint epoch reset at identical revision/base_revision/layers_revision/lengths/last_op_id
    // must miss cache solely due to `epoch` (no cross-epoch aliasing).
    let mut w_ep1 = fixture();
    add(&mut w_ep1, 20, 10, 203);
    let ckpt_ep1 = WorldState::from_checkpoint(w_ep1.to_checkpoint()).unwrap();
    let mut w_ep2 = fixture();
    add(&mut w_ep2, 22, 11, 203);
    let ckpt_ep2 = WorldState::from_checkpoint(w_ep2.to_checkpoint()).unwrap();
    assert_eq!(ckpt_ep1.revision, ckpt_ep2.revision);
    assert_eq!(ckpt_ep1.base_revision(), ckpt_ep2.base_revision());
    assert_eq!(ckpt_ep1.layers_revision, ckpt_ep2.layers_revision);
    assert_eq!(ckpt_ep1.strokes.len(), ckpt_ep2.strokes.len());
    assert_eq!(ckpt_ep1.event_at(ckpt_ep1.revision).map(|e| e.op.id), ckpt_ep2.event_at(ckpt_ep2.revision).map(|e| e.op.id));

    install(&mut session, &ckpt_ep1);
    assert_matches_uncached(&session, &ckpt_ep1);
    assert_eq!(can_undo(&session), Ok(()));
    let misses_before_epoch = session.worlds.history_availability_cache_misses();

    let ep2_arc = std::sync::Arc::new(ckpt_ep2.clone());
    if let Some(active) = session.worlds.active.as_mut() {
        active.info.epoch = 2;
        active.info.revision = ckpt_ep2.revision;
        active.canonical = ep2_arc.clone();
        active.display = ep2_arc;
    }
    assert_matches_uncached(&session, &ckpt_ep2);
    assert!(can_undo(&session).is_err(), "epoch 2 checkpoint with only remote stroke must not alias epoch 1 can_undo=Ok");
    assert_eq!(session.worlds.history_availability_cache_misses(), misses_before_epoch + 1);
}

#[test]
fn rsup03_review_begin_at_caught_up_head_skips_full_history_backfill_while_unreviewed_triggers_it() {
    use photocraft_scene::shared::review::ReviewState;

    let root = tempfile::tempdir().unwrap();
    let mut session = Session::new();
    session.enable_worlds(root.path().join("rsup03_world.db"), Default::default()).unwrap();
    session.worlds.account = Some(crate::worlds::Account { endpoint: "https://localhost:43195".into(), profile: profile(10), device: device(20) });

    let mut full = fixture();
    add(&mut full, 20, 10, 300);
    let ckpt = std::sync::Arc::new(WorldState::from_checkpoint(full.to_checkpoint()).unwrap());
    assert!(!ckpt.has_full_history(), "checkpointed canvas must require history backfill for non-empty review");
    let canvas_id = ckpt.canvas;

    let specs = specs();
    let begin_spec = specs.iter().find(|s| s.id == "komaphone.world.review.begin").unwrap();
    let cancel_spec = specs.iter().find(|s| s.id == "komaphone.world.review.control").unwrap();

    // Case 1: Caught-up (reviewed_revision == head == 1) -> total_revisions() == 0 -> ZERO history backfill!
    let caught_up_review = ReviewState::first_visit(canvas_id, profile(10), ckpt.revision).unwrap();
    session.worlds.active = Some(crate::worlds::Canvas {
        info: wire::CanvasSummary {
            canvas: canvas_id,
            owner: ckpt.owner,
            name: ckpt.name.clone(),
            import_origin: None,
            initial_name: ckpt.name.clone(),
            revision: ckpt.revision,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: ckpt.clone(),
        display: ckpt.clone(),
        pending: 0,
        notice: None,
        viewer: crate::worlds::Viewer {
            camera: photocraft_scene::coordinates::home(canvas_id),
            bookmarks: Vec::new(),
            review: Some(caught_up_review),
            active_layer: 0,
            hidden_layers: 0,
        },
    });
    (begin_spec.run)(&mut session, &json!({})).unwrap();
    assert!(!session.worlds.world_history_loading(canvas_id), "0/0 caught-up review must NOT trigger history backfill");

    // Case 2: Unreviewed (reviewed_revision == 0 < head == 1) -> total_revisions() == 1 -> triggers history backfill normally!
    (cancel_spec.run)(&mut session, &json!({"state": "cancel"})).unwrap();
    session.worlds.active.as_mut().unwrap().viewer.review = Some(ReviewState::first_visit(canvas_id, profile(10), 0).unwrap());
    (begin_spec.run)(&mut session, &json!({})).unwrap();
    assert!(session.worlds.world_history_loading(canvas_id), "unreviewed canvas must trigger history backfill on review.begin");
}

#[test]
fn rsup04_review_begin_full_covers_caught_up_partial_empty_backfill_and_invalid_params() {
    use photocraft_scene::shared::review::ReviewState;

    let root = tempfile::tempdir().unwrap();
    let mut session = Session::new();
    session.enable_worlds(root.path().join("rsup04_world.db"), Default::default()).unwrap();
    session.worlds.account = Some(crate::worlds::Account { endpoint: "https://localhost:43195".into(), profile: profile(10), device: device(20) });

    let mut full = fixture();
    for i in 0..10 {
        add(&mut full, 20, 10, 400 + i);
    }
    let ckpt = std::sync::Arc::new(WorldState::from_checkpoint(full.to_checkpoint()).unwrap());
    assert_eq!(ckpt.revision, 10);
    assert!(!ckpt.has_full_history(), "checkpointed canvas must trigger history backfill on beginFull");
    let canvas_id = ckpt.canvas;

    let install_world = |session: &mut Session, world: &std::sync::Arc<WorldState>, review: ReviewState| {
        session.worlds.active = Some(crate::worlds::Canvas {
            info: wire::CanvasSummary {
                canvas: world.canvas,
                owner: world.owner,
                name: world.name.clone(),
                import_origin: None,
                initial_name: world.name.clone(),
                revision: world.revision,
                epoch: 1,
                updated_ms: 0,
            },
            canonical: std::sync::Arc::clone(world),
            display: std::sync::Arc::clone(world),
            pending: 0,
            notice: None,
            viewer: crate::worlds::Viewer {
                camera: photocraft_scene::coordinates::home(world.canvas),
                bookmarks: Vec::new(),
                review: Some(review),
                active_layer: 0,
                hidden_layers: 0,
            },
        });
    };

    // 1. Caught up (reviewed_revision == head == 10): beginFull replays 0 -> 10, triggers backfill,
    // keeps reviewed_revision == 10, and disables markSeen while caught up.
    let caught_up = ReviewState::first_visit(canvas_id, profile(10), 10).unwrap();
    install_world(&mut session, &ckpt, caught_up);
    assert!(session.is_enabled("komaphone.world.review.beginFull"));
    assert!(!session.is_enabled("komaphone.world.review.markSeen"));

    session.execute("komaphone.world.review.beginFull", json!({})).unwrap();
    {
        let rev = session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap();
        let iv = rev.interval.as_ref().unwrap();
        assert_eq!((iv.start_exclusive, iv.end_inclusive, iv.position), (0, 10, 0));
        assert_eq!(rev.reviewed_revision, 10);
    }
    assert!(session.worlds.world_history_loading(canvas_id), "beginFull on checkpointed canvas must trigger history backfill");
    assert!(!session.is_enabled("komaphone.world.review.beginFull"), "beginFull disabled while review already active");
    assert!(!session.is_enabled("komaphone.world.review.markSeen"), "markSeen disabled when already seen through interval.end_inclusive");
    assert!(session.execute("komaphone.world.review.markSeen", json!({})).is_err());
    assert_eq!(session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().reviewed_revision, 10);

    session.execute("komaphone.world.review.control", json!({"state": "cancel"})).unwrap();
    {
        let rev = session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap();
        assert!(rev.interval.is_none());
        assert_eq!(rev.reviewed_revision, 10);
    }

    // 2. Partially reviewed (reviewed_revision == 5, head == 10): cancel keeps watermark at 5,
    // while markSeen advances monotonically to 10.
    let full_arc = std::sync::Arc::new(full);
    let mut partial = ReviewState::first_visit(canvas_id, profile(10), 0).unwrap();
    partial.begin(5).unwrap();
    partial.mark_seen(5).unwrap();
    install_world(&mut session, &full_arc, partial);

    session.execute("komaphone.world.review.beginFull", json!({})).unwrap();
    {
        let rev = session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap();
        let iv = rev.interval.as_ref().unwrap();
        assert_eq!((iv.start_exclusive, iv.end_inclusive, iv.position), (0, 10, 0));
        assert_eq!(rev.reviewed_revision, 5);
    }
    assert!(session.is_enabled("komaphone.world.review.markSeen"), "markSeen enabled when reviewed_revision (5) < end_inclusive (10)");

    session.execute("komaphone.world.review.control", json!({"state": "cancel"})).unwrap();
    assert_eq!(session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().reviewed_revision, 5);

    session.execute("komaphone.world.review.beginFull", json!({})).unwrap();
    session.execute("komaphone.world.review.markSeen", json!({})).unwrap();
    {
        let rev = session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap();
        assert!(rev.interval.is_none());
        assert_eq!(rev.reviewed_revision, 10);
    }

    // 3. Empty canvas (available == 0): gracefully disabled and returns Err without panicking.
    let empty_world = std::sync::Arc::new(fixture());
    let empty_review = ReviewState::first_visit(empty_world.canvas, profile(10), 0).unwrap();
    install_world(&mut session, &empty_world, empty_review);
    assert!(!session.is_enabled("komaphone.world.review.beginFull"));
    assert!(session.execute("komaphone.world.review.beginFull", json!({})).is_err());
    let begin_full_spec = specs().into_iter().find(|s| s.id == "komaphone.world.review.beginFull").unwrap();
    assert!((begin_full_spec.run)(&mut session, &json!({})).is_err());

    // 4. Invalid JSON params return Err (never panic) even on a valid non-empty canvas.
    let ready = ReviewState::first_visit(full_arc.canvas, profile(10), 10).unwrap();
    install_world(&mut session, &full_arc, ready);
    for bad in [json!({"unexpected": true}), json!({"revision": 0}), json!([1, 2]), json!("bad"), json!(42)] {
        assert!(session.execute("komaphone.world.review.beginFull", bad.clone()).is_err(), "execute must reject {bad}");
        assert!((begin_full_spec.run)(&mut session, &bad).is_err(), "direct run must reject {bad}");
    }
    assert!(session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().interval.is_none());
}
