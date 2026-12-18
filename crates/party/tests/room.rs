use photocraft_party::{
    Error,
    contracts::{
        AssetHash, AssetRef, AssignmentId, CheckpointId, CheckpointRef, DeviceId, GameId, MAX_ANIMATION_ROUNDS, MAX_ASSETS, MAX_ASSIGNMENTS, MAX_MESSAGE_BYTES,
        MAX_NOTE_BYTES, MAX_PLAYERS, MAX_ROOM_SNAPSHOT_BYTES, Mode, Participant, ParticipantId, ProjectId, ReplayId, ReplayRef, RoomId, Submission,
        SubmissionId, TRANSFER_GRACE_MS,
    },
    room::{Action, ApplyOutcome, Assignment, PauseReason, Phase, Reference, RevealedEntry, Room},
};

fn participant(n: u8) -> Participant {
    Participant {
        id: ParticipantId::new(&format!("{n:032x}")).unwrap(),
        device: DeviceId::new(&format!("{:032x}", u16::from(n) + 100)).unwrap(),
        display_name: format!("Player {n}"),
    }
}

fn send(room: &mut Room, actor: ParticipantId, now: u64, action: Action) -> ApplyOutcome {
    room.apply(actor, room.revision(), now, action).unwrap()
}

fn started(players: u8, mode: Mode, timer: Option<u64>) -> (Room, Vec<Participant>) {
    let members: Vec<_> = (1..=players).map(participant).collect();
    let host = members.first().unwrap().clone();
    let mut room = Room::new(RoomId::new(&format!("{:032x}", 1000)).unwrap(), host.clone(), mode, timer).unwrap();
    for member in members.iter().skip(1) {
        send(&mut room, member.id, 0, Action::Join { participant: member.clone() });
    }
    for member in &members {
        send(&mut room, member.id, 0, Action::Ready { ready: true });
    }
    let rounds = mode.rounds(usize::from(players)).unwrap();
    let projects = (0..u16::from(rounds) * u16::from(players)).map(|n| ProjectId::new(&format!("{:032x}", 2000 + n)).unwrap()).collect();
    send(&mut room, host.id, 0, Action::Start { game: GameId::new(&format!("{:032x}", 3000)).unwrap(), projects });
    (room, members)
}

fn submission(room: &Room, actor: ParticipantId) -> Submission {
    let assignment = room.view(actor).unwrap().assignment.unwrap().assignment;
    let n = 1 + u64::from(assignment.id.round) * MAX_PLAYERS as u64 + u64::from(assignment.id.chain);
    let asset = |offset| AssetRef { hash: AssetHash::new(&format!("{:064x}", n * 10 + offset)).unwrap(), bytes: 4 };
    let checkpoint = CheckpointRef { id: CheckpointId::new(&format!("{n:032x}")).unwrap(), asset: asset(1) };
    let image = asset(2);
    let seam = matches!(room.view(actor).unwrap().mode, Mode::ExquisiteCorpse).then(|| asset(3));
    let mut assets = vec![checkpoint.asset, image];
    assets.extend(seam);
    Submission {
        id: SubmissionId::new(&format!("{n:032x}")).unwrap(),
        assignment: assignment.id,
        author: actor,
        project: assignment.project,
        revision: 1,
        checkpoint,
        image,
        replay: ReplayRef {
            manifest: None,
            id: ReplayId::new(&format!("{n:032x}")).unwrap(),
            baseline: checkpoint,
            end_event: None,
            event_count: 0,
            duration_ms: 0,
        },
        assets,
        note: format!("private-note-{n}"),
        seam,
        extent: None,
        guide: None,
        background: None,
        foreground: None,
    }
}

fn submit(room: &mut Room, actor: ParticipantId, value: Submission) -> ApplyOutcome {
    let epoch = room.epoch();
    send(room, actor, 0, Action::Submit { epoch, submission: value })
}

#[test]
fn complete_two_and_three_player_schedules_for_both_modes() {
    for count in [2, 3] {
        for mode in [
            Mode::Animation { rotations: 1 },
            Mode::Animation { rotations: 2 },
            Mode::Animation { rotations: 3 },
            Mode::Animation { rotations: 4 },
            Mode::ExquisiteCorpse,
        ] {
            let (mut room, members) = started(count, mode, None);
            let rounds = mode.rounds(usize::from(count)).unwrap();
            for round in 0..rounds {
                for (index, member) in members.iter().enumerate() {
                    let view = room.view(member.id).unwrap();
                    assert_eq!(view.phase, Phase::Drawing);
                    assert!(view.reveal.is_empty());
                    let assignment = view.assignment.unwrap().assignment;
                    assert_eq!(assignment.id.round, round);
                    assert_eq!((usize::from(assignment.id.chain) + usize::from(round)) % usize::from(count), index);
                    let value = submission(&room, member.id);
                    submit(&mut room, member.id, value);
                }
            }
            assert_eq!(room.phase(), Phase::Reveal);
            for member in &members {
                let view = room.view(member.id).unwrap();
                assert_eq!(view.reveal.len(), usize::from(count) * usize::from(rounds));
                assert!(view.assignment.is_none());
                assert!(!serde_json::to_string(&view).unwrap().contains("private-note"));
            }
            assert_eq!(room.notes(members[0].id).unwrap().len(), usize::from(count) * usize::from(rounds));
            let bytes = room.snapshot_bytes().unwrap();
            assert_eq!(Room::from_snapshot(&bytes).unwrap(), room);
            send(&mut room, members[0].id, 0, Action::Archive);
            assert_eq!(room.phase(), Phase::Archived);
        }
    }
}

#[test]
fn corpse_two_players_intentionally_return_to_head_author() {
    let (mut room, members) = started(2, Mode::ExquisiteCorpse, None);
    let head = room.view(members[0].id).unwrap().assignment.unwrap().assignment.id.chain;
    for _ in 0..2 {
        for member in &members {
            let value = submission(&room, member.id);
            submit(&mut room, member.id, value);
        }
    }
    let legs = room.view(members[0].id).unwrap().assignment.unwrap().assignment;
    assert_eq!(head, legs.id.chain);
    assert_eq!(legs.id.round, 2);
}

#[test]
fn projections_authorize_only_current_rendered_reference() {
    for mode in [Mode::Animation { rotations: 2 }, Mode::ExquisiteCorpse] {
        let (mut room, members) = started(3, mode, None);
        let previous = submission(&room, members[0].id);
        assert!(!room.can_fetch(members[1].id, previous.image.hash));
        for member in &members {
            let value = submission(&room, member.id);
            submit(&mut room, member.id, value);
        }
        let view = room.view(members[1].id).unwrap();
        let reference = view.assignment.unwrap().reference.unwrap();
        match mode {
            Mode::Animation { .. } => {
                assert_eq!(reference, Reference::Animation { image: previous.image, note: previous.note.clone(), guide: None, foreground: None });
                assert!(room.can_fetch(members[1].id, previous.image.hash));
            }
            Mode::ExquisiteCorpse => {
                assert_eq!(reference, Reference::Seam { image: previous.seam.unwrap(), width: 1024, height: 24, source_height: Some(512) });
                assert!(room.can_fetch(members[1].id, previous.seam.unwrap().hash));
                assert!(!room.can_fetch(members[1].id, previous.image.hash));
                assert!(!serde_json::to_string(&room.view(members[1].id).unwrap()).unwrap().contains(&previous.note));
            }
        }
        assert!(!room.can_fetch(members[1].id, previous.checkpoint.asset.hash));
        assert!(!room.can_fetch(members[0].id, previous.image.hash)); // Prior local drafts are not party UI grants.
        assert!(!room.can_fetch(participant(9).id, previous.image.hash));
        assert_eq!(room.notes(members[0].id), Err(Error::Phase));
    }
}

#[test]
fn immutable_retry_survives_round_advance_and_changed_payload_conflicts() {
    let (mut room, members) = started(2, Mode::Animation { rotations: 1 }, None);
    let value = submission(&room, members[0].id);
    let initial_revision = room.revision();
    let epoch = room.epoch();
    let accepted = submit(&mut room, members[0].id, value.clone());
    let other = submission(&room, members[1].id);
    submit(&mut room, members[1].id, other);
    let before = room.clone();
    let retry = room.apply(members[0].id, initial_revision, 0, Action::Submit { epoch, submission: value.clone() }).unwrap();
    assert!(retry.duplicate);
    assert_eq!(retry.revision, accepted.revision);
    assert_eq!(room, before);
    let mut changed = value.clone();
    changed.revision += 1;
    assert_eq!(room.apply(members[0].id, room.revision(), 0, Action::Submit { epoch, submission: changed }), Err(Error::Conflict));
    assert_eq!(room.apply(members[1].id, room.revision(), 0, Action::Submit { epoch, submission: value }), Err(Error::Unauthorized));
    assert_eq!(room, before);
}

#[test]
fn invalid_phase_revision_owner_and_roster_leave_state_unchanged() {
    let (mut room, members) = started(2, Mode::ExquisiteCorpse, None);
    let before = room.clone();
    let value = submission(&room, members[0].id);
    let actions = [
        (members[0].id, room.revision() - 1, Action::Pause),
        (members[1].id, room.revision(), Action::Pause),
        (members[0].id, room.revision(), Action::Ready { ready: true }),
        // K2 permits an invited late arrival to wait. Impersonating that arrival remains invalid.
        (members[0].id, room.revision(), Action::Join { participant: participant(3) }),
        (members[0].id, room.revision(), Action::Submit { epoch: room.epoch() + 1, submission: value.clone() }),
        (members[1].id, room.revision(), Action::Submit { epoch: room.epoch(), submission: value }),
    ];
    for (actor, revision, action) in actions {
        assert!(room.apply(actor, revision, 0, action).is_err());
        assert_eq!(room, before);
    }
}

#[test]
fn disconnect_claim_skip_resume_and_reconnect_preserve_assignment() {
    let (mut room, members) = started(3, Mode::ExquisiteCorpse, Some(1000));
    let assignment = room.view(members[0].id).unwrap().assignment.unwrap().assignment;
    room.set_connected(members[0].id, false, 100).unwrap();
    assert_eq!(room.view(members[1].id).unwrap().paused, Some(PauseReason::Disconnected));
    let claim_revision = room.revision();
    send(&mut room, members[1].id, 100, Action::ClaimModerator);
    assert_eq!(room.apply(members[2].id, claim_revision, 100, Action::ClaimModerator), Err(Error::Conflict));
    assert_eq!(room.apply(members[1].id, room.revision(), 100, Action::Resume), Err(Error::Phase));
    room.set_connected(members[0].id, true, 200).unwrap();
    assert_eq!(room.view(members[0].id).unwrap().assignment.unwrap().assignment, assignment);
    send(&mut room, members[1].id, 200, Action::Resume);
    assert_eq!(room.view(members[0].id).unwrap().deadline_ms, Some(1100));
    room.set_connected(members[0].id, false, 300).unwrap();
    send(&mut room, members[1].id, 300, Action::Skip { participant: members[0].id, reason: "Player stepped away".into() });
    send(&mut room, members[1].id, 300, Action::Resume);
    assert!(room.view(members[1].id).unwrap().paused.is_none());
}

#[test]
fn timer_freeze_binds_manifest_then_grace_records_missing() {
    let (mut room, members) = started(2, Mode::Animation { rotations: 1 }, Some(1000));
    let value = submission(&room, members[0].id);
    assert!(!room.tick(999).unwrap());
    assert!(room.tick(1000).unwrap());
    assert_eq!(room.phase(), Phase::Transfer);
    let epoch = room.epoch();
    assert_eq!(room.apply(members[0].id, room.revision(), 1000, Action::Submit { epoch, submission: value.clone() }), Err(Error::Conflict));
    send(&mut room, members[0].id, 1000, Action::FreezeReport { epoch, submission: value.clone() });
    let mut changed = value.clone();
    changed.revision += 1;
    assert_eq!(room.apply(members[0].id, room.revision(), 1001, Action::Submit { epoch, submission: changed }), Err(Error::Conflict));
    send(&mut room, members[0].id, 1001, Action::Submit { epoch, submission: value });
    assert!(!room.tick(1000 + TRANSFER_GRACE_MS - 1).unwrap());
    assert!(room.tick(1000 + TRANSFER_GRACE_MS).unwrap());
    assert_eq!(room.phase(), Phase::Drawing);
    assert_eq!(room.epoch(), epoch + 1);
    let view = room.view(members[0].id).unwrap();
    assert_eq!(view.assignment.unwrap().reference, Some(Reference::Missing));
    assert!(Room::from_snapshot(&room.snapshot_bytes().unwrap()).is_ok());
}

#[test]
fn restart_pauses_and_rebases_timer_without_expiring_work() {
    let (mut room, members) = started(2, Mode::Animation { rotations: 1 }, Some(1000));
    room.tick(400).unwrap();
    let assignment = room.view(members[0].id).unwrap().assignment.unwrap().assignment;
    let snapshot = room.snapshot_bytes().unwrap();
    let mut recovered = Room::from_snapshot(&snapshot).unwrap();
    recovered.restart(0).unwrap();
    assert!(!recovered.tick(9000).unwrap());
    assert_eq!(recovered.view(members[0].id).unwrap().paused, Some(PauseReason::Restart));
    for member in &members {
        recovered.set_connected(member.id, true, 9000).unwrap();
    }
    send(&mut recovered, members[0].id, 9000, Action::Resume);
    assert_eq!(recovered.view(members[0].id).unwrap().deadline_ms, Some(9600));
    assert_eq!(recovered.view(members[0].id).unwrap().assignment.unwrap().assignment, assignment);
    assert_eq!(recovered.phase(), Phase::Drawing);
}

#[test]
fn explicit_end_archives_missing_work_without_inventing_images() {
    let (mut room, members) = started(2, Mode::ExquisiteCorpse, None);
    let value = submission(&room, members[0].id);
    submit(&mut room, members[0].id, value);
    send(&mut room, members[0].id, 0, Action::End { reason: "We stopped early".into() });
    let view = room.view(members[1].id).unwrap();
    assert_eq!(view.phase, Phase::Archived);
    assert_eq!(view.reveal.iter().filter(|entry| matches!(entry, RevealedEntry::Artwork { .. })).count(), 1);
    assert_eq!(view.reveal.iter().filter(|entry| matches!(entry, RevealedEntry::Missing { .. })).count(), 5);
    assert!(Room::from_snapshot(&room.snapshot_bytes().unwrap()).is_ok());
}

#[test]
fn malformed_snapshots_are_rejected_before_use() {
    let (room, _) = started(2, Mode::ExquisiteCorpse, None);
    let original: serde_json::Value = serde_json::from_slice(&room.snapshot_bytes().unwrap()).unwrap();
    for (key, value) in [
        ("schema_version", serde_json::json!(999)),
        ("round", serde_json::json!(200)),
        ("epoch", serde_json::json!(999)),
        ("members", serde_json::json!([])),
        ("assignments", serde_json::json!([])),
        ("phase", serde_json::json!("reveal")),
        ("deadline_ms", serde_json::json!(1000)),
    ] {
        let mut mutated = original.clone();
        mutated[key] = value;
        assert!(Room::from_snapshot(&serde_json::to_vec(&mutated).unwrap()).is_err(), "{key}");
    }
    assert!(Room::from_snapshot(b"{}").is_err());
    assert!(Room::from_snapshot(b"{truncated").is_err());
}

#[test]
fn clock_and_deadline_overflow_fail_atomically() {
    let (mut room, members) = started(2, Mode::Animation { rotations: 1 }, Some(1000));
    room.tick(10).unwrap();
    let before = room.clone();
    assert!(room.tick(9).is_err());
    assert!(room.apply(members[0].id, room.revision(), 9, Action::Pause).is_err());
    assert_eq!(room, before);
    assert!(room.tick(u64::MAX).is_err());
    assert_eq!(room, before);
}

#[test]
fn start_requires_ready_roster_and_fresh_unique_project_ids() {
    let host = participant(1);
    assert!(Room::new(RoomId::new(&format!("{:032x}", 1000)).unwrap(), host.clone(), Mode::Animation { rotations: 0 }, None).is_err());
    assert!(Room::new(RoomId::new(&format!("{:032x}", 1000)).unwrap(), host.clone(), Mode::ExquisiteCorpse, Some(0)).is_err());
    let mut room = Room::new(RoomId::new(&format!("{:032x}", 1000)).unwrap(), host.clone(), Mode::ExquisiteCorpse, None).unwrap();
    let game = GameId::new(&format!("{:032x}", 2)).unwrap();
    let project = ProjectId::new(&format!("{:032x}", 3)).unwrap();
    assert!(room.apply(host.id, room.revision(), 0, Action::Start { game, projects: vec![project; 6] }).is_err());
    let other = participant(2);
    send(&mut room, other.id, 0, Action::Join { participant: other.clone() });
    send(&mut room, host.id, 0, Action::Ready { ready: true });
    send(&mut room, other.id, 0, Action::Ready { ready: true });
    let before = room.clone();
    assert!(room.apply(host.id, room.revision(), 0, Action::Start { game, projects: vec![project; 6] }).is_err());
    assert_eq!(room, before);
}

#[test]
fn moderator_loss_at_reveal_does_not_strand_archive() {
    let (mut room, members) = started(2, Mode::Animation { rotations: 1 }, None);
    for _ in 0..2 {
        for member in &members {
            let value = submission(&room, member.id);
            submit(&mut room, member.id, value);
        }
    }
    assert_eq!(room.phase(), Phase::Reveal);
    room.set_connected(members[0].id, false, 0).unwrap();
    send(&mut room, members[1].id, 0, Action::ClaimModerator);
    send(&mut room, members[1].id, 0, Action::Archive);
    assert_eq!(room.phase(), Phase::Archived);
}

#[test]
fn largest_valid_room_snapshot_fits_its_separate_storage_budget() {
    let (mut room, members) = started(MAX_PLAYERS as u8, Mode::Animation { rotations: 4 }, None);
    for round in 0..MAX_ANIMATION_ROUNDS {
        for member in &members {
            let mut value = submission(&room, member.id);
            for n in 0..MAX_ASSETS - value.assets.len() {
                value.assets.push(AssetRef { hash: AssetHash::new(&format!("{:064x}", 100_000 + n)).unwrap(), bytes: 1 });
            }
            if round + 1 < MAX_ANIMATION_ROUNDS {
                value.guide = Some(AssetRef {
                    hash: AssetHash::new(&format!("{:064x}", 900_000 + u64::from(round) * 16 + u64::from(value.assignment.chain))).unwrap(),
                    bytes: 64,
                });
            }
            value.note = "n".repeat(MAX_NOTE_BYTES);
            submit(&mut room, member.id, value);
        }
    }
    let bytes = room.snapshot_bytes().unwrap();
    assert!(bytes.len() > MAX_MESSAGE_BYTES);
    assert!(bytes.len() < MAX_ROOM_SNAPSHOT_BYTES);
    assert_eq!(Room::from_snapshot(&bytes).unwrap(), room);
    let view = room.view(members[0].id).unwrap();
    assert_eq!(view.reveal.len(), MAX_ASSIGNMENTS);
    assert_eq!(room.notes(members[0].id).unwrap().len(), MAX_ASSIGNMENTS);
    assert!(serde_json::to_vec(&view).unwrap().len() <= photocraft_party::protocol::MAX_RESPONSE_BYTES);
    assert!(Room::from_snapshot(&vec![b' '; MAX_ROOM_SNAPSHOT_BYTES + 1]).is_err());
}

#[test]
fn archived_snapshot_cannot_invent_a_submitted_future_round() {
    let (mut room, members) = started(2, Mode::ExquisiteCorpse, None);
    let mut forged = submission(&room, members[0].id);
    send(&mut room, members[0].id, 0, Action::End { reason: "Ended before any drawing".into() });
    let mut snapshot: serde_json::Value = serde_json::from_slice(&room.snapshot_bytes().unwrap()).unwrap();
    let future: Assignment = serde_json::from_value(snapshot["assignments"][2].clone()).unwrap();
    forged.assignment = future.id;
    forged.author = future.player;
    forged.project = future.project;
    snapshot["entries"][2] = serde_json::json!({"kind": "submitted", "value": forged, "accepted_revision": room.revision()});
    assert!(Room::from_snapshot(&serde_json::to_vec(&snapshot).unwrap()).is_err());
}

#[test]
fn variable_height_corpse_submissions_validate_bounds_and_preserve_legacy_snapshots() {
    use photocraft_party::{CORPSE_DEFAULT_BAND_HEIGHT, CORPSE_MAX_BAND_HEIGHT, CORPSE_MIN_BAND_HEIGHT, CORPSE_WIDTH, ImageExtent};
    // 1. Complete 2-player game mixing short, default, and tall heights (plus legacy None).
    let (mut room, members) = started(2, Mode::ExquisiteCorpse, None);
    let heights = [[Some(CORPSE_MIN_BAND_HEIGHT), Some(CORPSE_MAX_BAND_HEIGHT)], [None, Some(768)], [Some(1200), Some(256)]];
    for (round, round_heights) in heights.iter().enumerate() {
        for (idx, member) in members.iter().enumerate() {
            let mut value = submission(&room, member.id);
            // Invalid dimensions must be rejected cleanly without advancing room state.
            for bad in [
                ImageExtent { width: CORPSE_WIDTH, height: 0 },
                ImageExtent { width: CORPSE_WIDTH, height: CORPSE_MIN_BAND_HEIGHT - 1 },
                ImageExtent { width: CORPSE_WIDTH, height: CORPSE_MAX_BAND_HEIGHT + 1 },
                ImageExtent { width: CORPSE_WIDTH - 1, height: CORPSE_DEFAULT_BAND_HEIGHT },
                ImageExtent { width: 1536, height: 1024 },
            ] {
                let mut invalid = value.clone();
                invalid.extent = Some(bad);
                let epoch = room.epoch();
                assert!(room.apply(member.id, room.revision(), 0, Action::Submit { epoch, submission: invalid }).is_err());
            }
            value.extent = round_heights[idx].map(|height| ImageExtent { width: CORPSE_WIDTH, height });
            let accepted = submit(&mut room, member.id, value.clone());
            assert!(!accepted.duplicate);
            // Exact retry is idempotent; retry with altered dimensions is a Conflict.
            let epoch = room.epoch();
            let dup = room.apply(member.id, room.revision(), 0, Action::Submit { epoch, submission: value.clone() }).unwrap();
            assert!(dup.duplicate);
            let mut altered = value;
            altered.extent = Some(ImageExtent { width: CORPSE_WIDTH, height: 600 });
            assert_eq!(room.apply(member.id, room.revision(), 0, Action::Submit { epoch, submission: altered }), Err(Error::Conflict));
            let _ = round;
        }
    }
    assert_eq!(room.phase(), Phase::Reveal);
    let restored = Room::from_snapshot(&room.snapshot_bytes().unwrap()).unwrap();
    assert_eq!(restored, room);
    let view = restored.view(members[0].id).unwrap();
    // Legacy None entry resolves to 512; explicit entries retain their committed heights.
    let mut resolved = std::collections::BTreeMap::new();
    for entry in &view.reveal {
        if let RevealedEntry::Artwork { assignment, extent, .. } = entry {
            resolved.insert((assignment.id.chain, assignment.id.round), (*extent, entry.resolved_extent(Mode::ExquisiteCorpse).unwrap()));
        }
    }
    assert_eq!(resolved[&(0, 0)], (Some(ImageExtent { width: 1024, height: 128 }), ImageExtent { width: 1024, height: 128 }));
    assert_eq!(resolved[&(1, 0)], (Some(ImageExtent { width: 1024, height: 2048 }), ImageExtent { width: 1024, height: 2048 }));
    assert_eq!(resolved[&(1, 1)], (None, ImageExtent { width: 1024, height: 512 }));
    assert_eq!(resolved[&(0, 1)], (Some(ImageExtent { width: 1024, height: 768 }), ImageExtent { width: 1024, height: 768 }));
    assert_eq!(resolved[&(0, 2)], (Some(ImageExtent { width: 1024, height: 1200 }), ImageExtent { width: 1024, height: 1200 }));
    assert_eq!(resolved[&(1, 2)], (Some(ImageExtent { width: 1024, height: 256 }), ImageExtent { width: 1024, height: 256 }));

    // 2. Animation mode still strictly enforces fixed 1536 × 1024 dimensions.
    let (mut anim, anim_members) = started(2, Mode::Animation { rotations: 1 }, None);
    let mut bad_anim = submission(&anim, anim_members[0].id);
    bad_anim.extent = Some(ImageExtent { width: 1536, height: 768 });
    let epoch = anim.epoch();
    assert!(anim.apply(anim_members[0].id, anim.revision(), 0, Action::Submit { epoch, submission: bad_anim }).is_err());
}

#[test]
fn corpse_seam_reports_source_height_and_omits_when_none() {
    use photocraft_party::ImageExtent;
    let (mut room, members) = started(2, Mode::ExquisiteCorpse, None);
    let mut s0 = submission(&room, members[0].id);
    s0.extent = None; // Legacy/default resolves to 512.
    let mut s1 = submission(&room, members[1].id);
    s1.extent = Some(ImageExtent { width: 1024, height: 1536 });
    let seam0 = s0.seam.unwrap();
    let seam1 = s1.seam.unwrap();
    submit(&mut room, members[0].id, s0);
    submit(&mut room, members[1].id, s1);

    assert_eq!(
        room.view(members[1].id).unwrap().assignment.unwrap().reference,
        Some(Reference::Seam { image: seam0, width: 1024, height: 24, source_height: Some(512) })
    );
    assert_eq!(
        room.view(members[0].id).unwrap().assignment.unwrap().reference,
        Some(Reference::Seam { image: seam1, width: 1024, height: 24, source_height: Some(1536) })
    );
    let omitted = Reference::Seam { image: seam0, width: 1024, height: 24, source_height: None };
    let wire = serde_json::to_string(&omitted).unwrap();
    assert!(!wire.contains("source_height"));
    assert_eq!(serde_json::from_str::<Reference>(&wire).unwrap(), omitted);
}

fn guide_asset(n: u64) -> AssetRef {
    AssetRef { hash: AssetHash::new(&format!("{:064x}", 700_000 + n)).unwrap(), bytes: 128 }
}

#[test]
fn animation_guide_fetch_window_and_active_assets() {
    let shared_guide = guide_asset(1);
    let (mut room, members) = started(3, Mode::Animation { rotations: 1 }, Some(1000));
    let waiter = participant(4);
    send(&mut room, waiter.id, 0, Action::Join { participant: waiter.clone() });
    assert!(room.active_guide_assets().is_empty());

    // Round 0: m0 (chain 0) & m1 (chain 1) attach identical guide (tests dedup); m2 submits none.
    let mut r0_m0 = submission(&room, members[0].id);
    r0_m0.guide = Some(shared_guide);
    submit(&mut room, members[0].id, r0_m0);
    assert!(room.can_fetch(members[0].id, shared_guide.hash));
    assert!(!room.can_fetch(members[1].id, shared_guide.hash) && !room.can_fetch(waiter.id, shared_guide.hash));
    let mut r0_m1 = submission(&room, members[1].id);
    r0_m1.guide = Some(shared_guide);
    submit(&mut room, members[1].id, r0_m1);
    assert_eq!(room.active_guide_assets(), vec![shared_guide]);
    let r0_m2 = submission(&room, members[2].id);
    submit(&mut room, members[2].id, r0_m2);

    // Round 1: m1 (chain 0) & m2 (chain 1) see shared_guide; m0 (chain 2) sees None.
    assert!(matches!(room.view(members[1].id).unwrap().assignment.unwrap().reference, Some(Reference::Animation { guide: Some(g), .. }) if g == shared_guide));
    assert!(matches!(room.view(members[0].id).unwrap().assignment.unwrap().reference, Some(Reference::Animation { guide: None, .. })));
    assert!(room.can_fetch(members[1].id, shared_guide.hash) && room.can_fetch(members[2].id, shared_guide.hash));
    assert!(!room.can_fetch(members[0].id, shared_guide.hash) && !room.can_fetch(waiter.id, shared_guide.hash));

    // Transfer preserves guide window; FreezeReport-only guides are excluded from active_guide_assets until Submit.
    assert!(room.tick(1000).unwrap());
    assert!(room.can_fetch(members[1].id, shared_guide.hash));
    let g_r1 = guide_asset(2);
    let mut r1_m0 = submission(&room, members[0].id);
    r1_m0.guide = Some(g_r1);
    let epoch = room.epoch();
    send(&mut room, members[0].id, 1000, Action::FreezeReport { epoch, submission: r1_m0.clone() });
    assert_eq!(room.active_guide_assets(), vec![shared_guide]);
    send(&mut room, members[0].id, 1000, Action::Submit { epoch, submission: r1_m0 });
    assert_eq!(room.active_guide_assets(), vec![shared_guide, g_r1]);
    for m in [&members[1], &members[2]] {
        let s = submission(&room, m.id);
        send(&mut room, m.id, 1000, Action::FreezeReport { epoch, submission: s.clone() });
        send(&mut room, m.id, 1000, Action::Submit { epoch, submission: s });
    }

    // Round 2 (final): r0 guide expired; r1 guide (chain 2 -> m1) visible only to m1.
    assert_eq!(room.active_guide_assets(), vec![g_r1]);
    assert!(members.iter().all(|m| !room.can_fetch(m.id, shared_guide.hash)));
    assert!(room.can_fetch(members[1].id, g_r1.hash) && !room.can_fetch(members[0].id, g_r1.hash) && !room.can_fetch(members[2].id, g_r1.hash));

    let final_epoch = room.epoch();
    for m in &members {
        let s = submission(&room, m.id);
        send(&mut room, m.id, 1000, Action::Submit { epoch: final_epoch, submission: s });
    }
    assert_eq!(room.phase(), Phase::Reveal);
    assert!(room.active_guide_assets().is_empty());
    let reveal_json = serde_json::to_string(&room.view(members[0].id).unwrap()).unwrap();
    assert!(!reveal_json.contains(shared_guide.hash.as_str()) && !reveal_json.contains(g_r1.hash.as_str()));
    assert!(members.iter().all(|m| !room.can_fetch(m.id, shared_guide.hash) && !room.can_fetch(m.id, g_r1.hash)));
    send(&mut room, members[0].id, 1000, Action::Archive);
    assert!(room.active_guide_assets().is_empty() && !room.can_fetch(members[1].id, g_r1.hash));
}

#[test]
fn animation_guide_rejects_final_round_corpse_and_corrupt_snapshot() {
    let (mut room, members) = started(2, Mode::Animation { rotations: 1 }, Some(1000));
    for m in &members {
        let s = submission(&room, m.id);
        submit(&mut room, m.id, s);
    }
    // Now on round 1 (final round for 2 players × 1 rotation).
    let mut bad_final = submission(&room, members[0].id);
    bad_final.guide = Some(guide_asset(9));
    let epoch = room.epoch();
    assert_eq!(
        room.apply(members[0].id, room.revision(), 0, Action::Submit { epoch, submission: bad_final.clone() }),
        Err(Error::Invalid("guide asset is not permitted on the final round"))
    );
    assert!(room.tick(1000).unwrap());
    assert_eq!(
        room.apply(members[0].id, room.revision(), 1000, Action::FreezeReport { epoch, submission: bad_final }),
        Err(Error::Invalid("guide asset is not permitted on the final round"))
    );
    for m in &members {
        let s = submission(&room, m.id);
        send(&mut room, m.id, 1000, Action::FreezeReport { epoch, submission: s.clone() });
        send(&mut room, m.id, 1000, Action::Submit { epoch, submission: s });
    }
    let mut bad_snap: serde_json::Value = serde_json::from_slice(&room.snapshot_bytes().unwrap()).unwrap();
    if let Some(entry) = bad_snap["entries"].as_array_mut().unwrap().iter_mut().find(|e| e["value"]["assignment"]["round"] == 1) {
        entry["value"]["guide"] = serde_json::to_value(guide_asset(9)).unwrap();
    }
    assert!(Room::from_snapshot(&serde_json::to_vec(&bad_snap).unwrap()).is_err());

    // Exquisite Corpse rejects guides on Submit, FreezeReport, and snapshot restore.
    let (mut corpse, cm) = started(2, Mode::ExquisiteCorpse, Some(1000));
    let mut bad_corpse = submission(&corpse, cm[0].id);
    bad_corpse.guide = Some(guide_asset(3));
    let epoch = corpse.epoch();
    assert_eq!(
        corpse.apply(cm[0].id, corpse.revision(), 0, Action::Submit { epoch, submission: bad_corpse.clone() }),
        Err(Error::Invalid("guide asset is only permitted in animation mode"))
    );
    assert!(corpse.tick(1000).unwrap());
    assert_eq!(
        corpse.apply(cm[0].id, corpse.revision(), 1000, Action::FreezeReport { epoch, submission: bad_corpse }),
        Err(Error::Invalid("guide asset is only permitted in animation mode"))
    );
}

#[test]
fn player_cap_eight_and_corpse_three_distinct_authors() {
    let mut lobby = Room::new(RoomId::new(&format!("{:032x}", 900)).unwrap(), participant(1), Mode::ExquisiteCorpse, None).unwrap();
    for n in 2..=(MAX_PLAYERS as u8) {
        let p = participant(n);
        send(&mut lobby, p.id, 0, Action::Join { participant: p });
    }
    let ninth = participant(MAX_PLAYERS as u8 + 1);
    assert_eq!(lobby.apply(ninth.id, lobby.revision(), 0, Action::Join { participant: ninth }), Err(Error::Limit("players")));

    for count in 3..=(MAX_PLAYERS as u8) {
        let (mut room, members) = started(count, Mode::ExquisiteCorpse, None);
        for _ in 0..3 {
            for member in &members {
                let s = submission(&room, member.id);
                submit(&mut room, member.id, s);
            }
        }
        assert_eq!(room.phase(), Phase::Reveal);
        let view = room.view(members[0].id).unwrap();
        assert_eq!(view.reveal.len(), usize::from(count) * 3);
        let mut authors_by_chain = vec![std::collections::BTreeSet::new(); usize::from(count)];
        for entry in &view.reveal {
            let RevealedEntry::Artwork { assignment, .. } = entry else { panic!("expected artwork") };
            authors_by_chain[usize::from(assignment.id.chain)].insert(assignment.player);
        }
        for authors in authors_by_chain {
            assert_eq!(authors.len(), 3, "every creature must have 3 distinct authors for N={count}");
        }
    }

    // 8-player Animation single rotation completes cleanly across 8 rounds / 64 assignments.
    let (mut anim, members) = started(MAX_PLAYERS as u8, Mode::Animation { rotations: 1 }, None);
    for round in 0..8u8 {
        for (idx, member) in members.iter().enumerate() {
            let a = anim.view(member.id).unwrap().assignment.unwrap().assignment;
            assert_eq!(a.id, AssignmentId { game: a.id.game, chain: ((8 + idx - usize::from(round)) % 8) as u8, round });
            let s = submission(&anim, member.id);
            submit(&mut anim, member.id, s);
        }
    }
    assert_eq!(anim.phase(), Phase::Reveal);
    assert_eq!(anim.view(members[0].id).unwrap().reveal.len(), 64);
}

fn submit_plain_except(room: &mut Room, members: &[Participant], skip: &[ParticipantId]) {
    for member in members {
        if !skip.contains(&member.id) {
            let value = submission(room, member.id);
            submit(room, member.id, value);
        }
    }
}

fn assert_none_can_fetch(room: &Room, members: &[Participant], hash: AssetHash) {
    assert!(members.iter().all(|m| !room.can_fetch(m.id, hash)));
}

fn setup_chain0_bg0_after_skip() -> (Room, Vec<Participant>, AssetRef, AssetRef) {
    let (mut room, members) = started(3, Mode::Animation { rotations: 2 }, Some(1000));
    let bg0 = guide_asset(101);
    let fg0 = guide_asset(102);
    let mut r0_m0 = submission(&room, members[0].id);
    r0_m0.background = Some(bg0);
    r0_m0.foreground = Some(fg0);
    submit(&mut room, members[0].id, r0_m0);
    submit_plain_except(&mut room, &members, &[members[0].id]);
    send(&mut room, members[0].id, 0, Action::Skip { participant: members[1].id, reason: "Away".into() });
    submit_plain_except(&mut room, &members, &[members[1].id]);
    (room, members, bg0, fg0)
}

#[test]
fn animation_background_carry_forward_skip_and_privacy() {
    let (mut room, members) = started(3, Mode::Animation { rotations: 2 }, Some(1000));
    let waiter = participant(4);
    send(&mut room, waiter.id, 0, Action::Join { participant: waiter.clone() });
    let (bg0, fg0, r0_m0_guide) = (guide_asset(101), guide_asset(102), guide_asset(106));
    assert!(room.active_layer_assets().is_empty());

    // Round 0: m0 (chain 0) sets bg0 + fg0; m1/m2 stay blank.
    assert_eq!(room.view(members[0].id).unwrap().assignment.unwrap().background, None);
    let mut r0_m0 = submission(&room, members[0].id);
    r0_m0.background = Some(bg0);
    r0_m0.foreground = Some(fg0);
    r0_m0.guide = Some(r0_m0_guide);
    let (r0_m0_img, r0_m0_note) = (r0_m0.image, r0_m0.note.clone());
    submit(&mut room, members[0].id, r0_m0);
    assert!(room.can_fetch(members[0].id, bg0.hash) && room.can_fetch(members[0].id, fg0.hash));
    assert_none_can_fetch(&room, &[members[1].clone(), members[2].clone(), waiter.clone()], bg0.hash);
    assert_none_can_fetch(&room, &[members[1].clone(), members[2].clone(), waiter.clone()], fg0.hash);
    assert_eq!(room.active_layer_assets(), vec![bg0, fg0]);
    submit_plain_except(&mut room, &members, &[members[0].id]);

    // Round 1: m1 gets chain 0 -> inherits bg0 and sees fg0; other chains get None.
    let r1_m1 = room.view(members[1].id).unwrap().assignment.unwrap();
    assert_eq!(r1_m1.background, Some(bg0));
    assert_eq!(r1_m1.reference, Some(Reference::Animation { image: r0_m0_img, note: r0_m0_note, guide: Some(r0_m0_guide), foreground: Some(fg0) }));
    assert_eq!(room.view(members[0].id).unwrap().assignment.unwrap().background, None);
    assert_eq!(room.view(members[2].id).unwrap().assignment.unwrap().background, None);
    assert!(room.can_fetch(members[1].id, bg0.hash) && room.can_fetch(members[1].id, fg0.hash));
    assert_none_can_fetch(&room, &[members[0].clone(), members[2].clone(), waiter.clone()], bg0.hash);
    assert!(!room.can_fetch(members[0].id, fg0.hash));

    // Skip m1 on round 1 -> round 2 m2 sees Reference::Missing yet STILL carries forward bg0 only.
    send(&mut room, members[0].id, 0, Action::Skip { participant: members[1].id, reason: "Away".into() });
    submit_plain_except(&mut room, &members, &[members[1].id]);
    let r2_m2 = room.view(members[2].id).unwrap().assignment.unwrap();
    assert_eq!((r2_m2.reference, r2_m2.background), (Some(Reference::Missing), Some(bg0)));
    assert!(room.can_fetch(members[2].id, bg0.hash));
    for forbidden in [r0_m0_img.hash, fg0.hash, r0_m0_guide.hash] {
        assert!(!room.can_fetch(members[2].id, forbidden));
    }
    assert!(room.active_layer_assets().contains(&bg0) && !room.active_layer_assets().contains(&fg0));
    assert_none_can_fetch(&room, &[members[0].clone(), members[1].clone(), waiter], bg0.hash);

    // Snapshot round-trip preserves inherited background across skipped round.
    let restored = Room::from_snapshot(&room.snapshot_bytes().unwrap()).unwrap();
    assert_eq!(restored.view(members[2].id).unwrap().assignment.unwrap().background, Some(bg0));
}

#[test]
fn animation_background_forward_only_edit_clear_reveal_and_final_round() {
    let (mut room, members, bg0, fg0) = setup_chain0_bg0_after_skip();
    let (bg1, fg1, fg2) = (guide_asset(103), guide_asset(104), guide_asset(105));

    // Round 2: m2 edits background to bg1 + fg1 (forward-only).
    let mut s_r2_m2 = submission(&room, members[2].id);
    s_r2_m2.background = Some(bg1);
    s_r2_m2.foreground = Some(fg1);
    submit(&mut room, members[2].id, s_r2_m2);
    submit_plain_except(&mut room, &members, &[members[2].id]);

    // Round 3: m0 inherits bg1 + fg1 (not bg0), while round 0 snapshot retains bg0.
    let r3_m0 = room.view(members[0].id).unwrap().assignment.unwrap();
    assert_eq!(r3_m0.background, Some(bg1));
    assert!(matches!(r3_m0.reference, Some(Reference::Animation { foreground: Some(fg), .. }) if fg == fg1));
    assert!(room.can_fetch(members[0].id, bg1.hash) && room.can_fetch(members[0].id, fg1.hash));
    assert_none_can_fetch(&room, &members, bg0.hash);
    assert!(!room.active_layer_assets().contains(&bg0));
    let snap_val: serde_json::Value = serde_json::from_slice(&room.snapshot_bytes().unwrap()).unwrap();
    let r0_entry =
        snap_val["entries"].as_array().unwrap().iter().find(|e| e["value"]["assignment"]["chain"] == 0 && e["value"]["assignment"]["round"] == 0).unwrap();
    assert_eq!(r0_entry["value"]["background"]["hash"], bg0.hash.as_str());

    // Round 3: m0 clears background back to None -> round 4 m1 sees None and cannot fetch bg1.
    let mut s_r3_m0 = submission(&room, members[0].id);
    s_r3_m0.background = None;
    s_r3_m0.foreground = Some(fg2);
    submit(&mut room, members[0].id, s_r3_m0);
    submit_plain_except(&mut room, &members, &[members[0].id]);
    let r4_m1 = room.view(members[1].id).unwrap().assignment.unwrap();
    assert_eq!(r4_m1.background, None);
    assert!(matches!(r4_m1.reference, Some(Reference::Animation { foreground: Some(fg), .. }) if fg == fg2));
    assert_none_can_fetch(&room, &members, bg1.hash);
    assert!(room.can_fetch(members[1].id, fg2.hash));

    // Finish rounds 4 & 5 -> Reveal & Archive drop all active layer assets and never leak them.
    submit_plain_except(&mut room, &members, &[]);
    submit_plain_except(&mut room, &members, &[]);
    assert_eq!(room.phase(), Phase::Reveal);
    assert!(room.active_layer_assets().is_empty());
    let reveal_json = serde_json::to_string(&room.view(members[0].id).unwrap()).unwrap();
    for secret in [bg0, fg0, bg1, fg1, fg2] {
        assert!(!reveal_json.contains(secret.hash.as_str()));
        assert_none_can_fetch(&room, &members, secret.hash);
    }
    send(&mut room, members[0].id, 0, Action::Archive);
    assert!(room.active_layer_assets().is_empty());

    // Final-round Animation submissions may still carry background/foreground (unlike guide).
    let (mut short, sm) = started(2, Mode::Animation { rotations: 1 }, None);
    submit_plain_except(&mut short, &sm, &[]);
    let mut final_sub = submission(&short, sm[0].id);
    final_sub.background = Some(bg0);
    final_sub.foreground = Some(fg0);
    submit(&mut short, sm[0].id, final_sub);
}

#[test]
fn corpse_rejects_animation_background_and_foreground_everywhere_and_old_snapshot_compat() {
    let (mut corpse, cm) = started(2, Mode::ExquisiteCorpse, Some(1000));
    let epoch = corpse.epoch();
    for is_bg in [true, false] {
        let mut bad = submission(&corpse, cm[0].id);
        if is_bg {
            bad.background = Some(guide_asset(201));
        } else {
            bad.foreground = Some(guide_asset(202));
        }
        assert!(corpse.apply(cm[0].id, corpse.revision(), 0, Action::Submit { epoch, submission: bad }).is_err());
    }
    assert!(corpse.tick(1000).unwrap());
    for is_bg in [true, false] {
        let mut bad = submission(&corpse, cm[0].id);
        if is_bg {
            bad.background = Some(guide_asset(201));
        } else {
            bad.foreground = Some(guide_asset(202));
        }
        assert!(corpse.apply(cm[0].id, corpse.revision(), 1000, Action::FreezeReport { epoch, submission: bad }).is_err());
    }
    let clean = submission(&corpse, cm[0].id);
    send(&mut corpse, cm[0].id, 1000, Action::FreezeReport { epoch, submission: clean.clone() });
    let snap = corpse.snapshot_bytes().unwrap();
    // Corrupt frozen entry in snapshot with background -> rejected.
    let mut bad_snap: serde_json::Value = serde_json::from_slice(&snap).unwrap();
    if let Some(obj) = bad_snap["frozen"].as_array_mut().and_then(|a| a.first_mut()) {
        obj["background"] = serde_json::to_value(guide_asset(201)).unwrap();
    }
    assert!(Room::from_snapshot(&serde_json::to_vec(&bad_snap).unwrap()).is_err());

    // Stored protocol compatibility: PROTOCOL_VERSION stays 4, decode_stored accepts 1..=4.
    assert_eq!(photocraft_party::protocol::PROTOCOL_VERSION, 4);
    let view_wire = serde_json::to_string(&corpse.view(cm[0].id).unwrap()).unwrap();
    assert!(!view_wire.contains("\"background\"") && !view_wire.contains("\"foreground\""));
    for ver in 1..=4u16 {
        let mut req_val = serde_json::json!({
            "protocol_version": ver,
            "request_id": format!("{:032x}", 999),
            "operation": { "kind": "poll", "room": corpse.id(), "after_revision": 0 }
        });
        assert!(photocraft_party::protocol::RpcRequest::decode_stored(&serde_json::to_vec(&req_val).unwrap()).is_ok());
        req_val["protocol_version"] = serde_json::json!(ver);
    }
}
