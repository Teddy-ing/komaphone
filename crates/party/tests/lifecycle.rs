//! K2 lifecycle regressions, independent of the service and UI implementation.
use photocraft_party::{
    AssetHash, AssetRef, CheckpointId, CheckpointRef, DeviceId, Error, GameId, MAX_BLOCKED_INVITES_PER_MEMBER, MAX_KICKED_MEMBERS, MAX_MESSAGE_BYTES,
    MAX_PLAYERS, MAX_TIMER_MS, Mode, Participant, ParticipantId, ProjectId, ReplayId, ReplayRef, RequestId, RoomId, Submission, SubmissionId,
    room::{Action, PauseReason, Phase, Room},
};

fn participant(n: u16) -> Participant {
    Participant {
        id: ParticipantId::new(&format!("{n:032x}")).unwrap(),
        device: DeviceId::new(&format!("{:032x}", n + 100)).unwrap(),
        display_name: format!("Player {n}"),
    }
}

fn apply(room: &mut Room, actor: ParticipantId, action: Action) {
    room.apply(actor, room.revision(), 0, action).unwrap();
}

fn lobby() -> (Room, Participant, Participant) {
    let host = participant(1);
    let guest = participant(2);
    let mut room = Room::new(RoomId::new(&format!("{:032x}", 1000)).unwrap(), host.clone(), Mode::Animation { rotations: 2 }, None).unwrap();
    apply(&mut room, guest.id, Action::Join { participant: guest.clone() });
    (room, host, guest)
}

fn start(room: &mut Room, host: ParticipantId, game_number: u16) {
    let members = room.view(host).unwrap().members;
    for member in &members {
        apply(room, member.participant.id, Action::Ready { ready: true });
    }
    let count = usize::from(room.view(host).unwrap().mode.rounds(members.len()).unwrap()) * members.len();
    let projects = (0..count).map(|n| ProjectId::new(&format!("{:032x}", usize::from(game_number) * 100 + n)).unwrap()).collect();
    apply(room, host, Action::Start { game: GameId::new(&format!("{game_number:032x}")).unwrap(), projects });
}

fn submission(room: &Room, author: ParticipantId) -> Submission {
    let assignment = room.view(author).unwrap().assignment.unwrap().assignment;
    let asset = |n| AssetRef { hash: AssetHash::new(&format!("{n:064x}")).unwrap(), bytes: 4 };
    let checkpoint = CheckpointRef { id: CheckpointId::new(&format!("{:032x}", 50)).unwrap(), asset: asset(1) };
    Submission {
        id: SubmissionId::new(&format!("{:032x}", 60 + u16::from(assignment.id.round) * MAX_PLAYERS as u16 + u16::from(assignment.id.chain))).unwrap(),
        assignment: assignment.id,
        author,
        project: assignment.project,
        revision: 1,
        image: asset(2),
        checkpoint,
        replay: ReplayRef {
            id: ReplayId::new(&format!("{:032x}", 70)).unwrap(),
            baseline: checkpoint,
            end_event: None,
            event_count: 0,
            duration_ms: 0,
            manifest: None,
        },
        assets: vec![asset(1), asset(2)],
        note: "Private prior frame note".into(),
        seam: None,
        extent: None,
        guide: None,
        background: None,
        foreground: None,
    }
}

#[test]
fn changed_options_clear_consent_and_invalid_options_are_transactional() {
    let (mut room, host, guest) = lobby();
    for member in [&host, &guest] {
        apply(&mut room, member.id, Action::Ready { ready: true });
    }
    let before = room.clone();
    assert_eq!(room.apply(guest.id, room.revision(), 0, Action::SetOptions { mode: Mode::ExquisiteCorpse, timer_ms: None }), Err(Error::Unauthorized));
    for timer_ms in [Some(0), Some(MAX_TIMER_MS + 1)] {
        assert!(room.apply(host.id, room.revision(), 0, Action::SetOptions { mode: Mode::ExquisiteCorpse, timer_ms }).is_err());
        assert_eq!(room, before);
    }
    apply(&mut room, host.id, Action::SetOptions { mode: Mode::ExquisiteCorpse, timer_ms: Some(60_000) });
    let view = room.view(host.id).unwrap();
    assert_eq!(view.mode, Mode::ExquisiteCorpse);
    assert_eq!(view.timer_ms, Some(60_000));
    assert!(view.members.iter().all(|m| !m.ready));
    assert_eq!(Room::from_snapshot(&room.snapshot_bytes().unwrap()).unwrap(), room);
    start(&mut room, host.id, 200);
    let before = room.clone();
    assert_eq!(room.apply(host.id, room.revision(), 0, Action::SetOptions { mode: Mode::Animation { rotations: 1 }, timer_ms: None }), Err(Error::Phase));
    assert_eq!(room, before);
}

#[test]
fn late_arrival_waits_without_receiving_or_disrupting_active_game() {
    let (mut room, host, guest) = lobby();
    start(&mut room, host.id, 200);
    let initial_assignment = room.view(guest.id).unwrap().assignment;
    let value = submission(&room, host.id);
    let epoch = room.epoch();
    apply(&mut room, host.id, Action::Submit { epoch, submission: value.clone() });
    let waiting = participant(3);
    apply(&mut room, waiting.id, Action::Join { participant: waiting.clone() });
    let view = room.view(waiting.id).unwrap();
    assert_eq!(view.members.len(), 2);
    assert_eq!(view.waiting.len(), 1);
    assert!(view.assignment.is_none() && view.reveal.is_empty());
    let payload = serde_json::to_string(&view).unwrap();
    for hidden in [value.image.hash.as_str(), value.checkpoint.asset.hash.as_str(), &value.note] {
        assert!(!payload.contains(hidden));
    }
    assert!(!room.can_fetch(waiting.id, value.image.hash));
    assert_eq!(room.notes(waiting.id), Err(Error::Unauthorized));
    for action in [Action::Ready { ready: true }, Action::ClaimModerator, Action::Pause, Action::NextGame] {
        assert_eq!(room.apply(waiting.id, room.revision(), 0, action), Err(Error::Phase));
    }
    room.set_connected(waiting.id, false, 0).unwrap();
    assert_eq!(room.view(host.id).unwrap().paused, None);
    assert_eq!(room.view(guest.id).unwrap().assignment, initial_assignment);
    room.set_connected(waiting.id, true, 0).unwrap();
    apply(&mut room, host.id, Action::End { reason: "Retain this incomplete game".into() });
    assert!(!room.view(host.id).unwrap().reveal.is_empty());
    assert!(room.view(waiting.id).unwrap().reveal.is_empty());
    assert!(!room.can_fetch(waiting.id, value.checkpoint.asset.hash));
    assert_eq!(Room::from_snapshot(&room.snapshot_bytes().unwrap()).unwrap(), room);
}

#[test]
fn next_game_promotes_waiting_player_and_rejects_old_assignment() {
    let (mut room, host, _) = lobby();
    start(&mut room, host.id, 200);
    let old = submission(&room, host.id);
    let waiting = participant(3);
    apply(&mut room, waiting.id, Action::Join { participant: waiting.clone() });
    apply(&mut room, host.id, Action::End { reason: "Start another game".into() });
    let archived = room.snapshot_bytes().unwrap();
    let terminal_revision = room.revision();
    apply(&mut room, host.id, Action::NextGame);
    let view = room.view(host.id).unwrap();
    assert_eq!(view.phase, Phase::Lobby);
    assert_eq!(view.revision, terminal_revision + 1);
    assert_eq!(view.members.len(), 3);
    assert!(view.waiting.is_empty() && view.reveal.is_empty() && view.assignment.is_none());
    assert!(view.members.iter().all(|member| !member.ready));
    assert_eq!(Room::from_snapshot(&room.snapshot_bytes().unwrap()).unwrap(), room);
    assert_eq!(Room::from_snapshot(&archived).unwrap().phase(), Phase::Archived);
    start(&mut room, host.id, 201);
    assert!(room.view(waiting.id).unwrap().assignment.is_some());
    let before = room.clone();
    assert_eq!(room.apply(host.id, room.revision(), 0, Action::Submit { epoch: room.epoch(), submission: old }), Err(Error::Unauthorized));
    assert_eq!(room, before);
}

#[test]
fn leave_rejoins_lobby_but_active_roster_and_assignment_stay_frozen() {
    let (mut room, host, guest) = lobby();
    apply(&mut room, guest.id, Action::Leave);
    assert_eq!(room.view(host.id).unwrap().members.len(), 1);
    assert_eq!(room.view(guest.id), Err(Error::Unauthorized));
    apply(&mut room, guest.id, Action::Join { participant: guest.clone() });
    start(&mut room, host.id, 200);
    let before_assignment = room.view(guest.id).unwrap().assignment;
    apply(&mut room, guest.id, Action::Leave);
    let view = room.view(host.id).unwrap();
    assert_eq!(view.members.len(), 2);
    assert_eq!(view.paused, Some(PauseReason::Disconnected));
    assert_eq!(room.apply(guest.id, room.revision(), 0, Action::Join { participant: guest.clone() }), Err(Error::Conflict));
    room.set_connected(guest.id, true, 0).unwrap();
    assert_eq!(room.view(guest.id).unwrap().assignment, before_assignment);
    apply(&mut room, host.id, Action::Resume);
    assert_eq!(room.view(host.id).unwrap().paused, None);
}

#[test]
fn lobby_host_leave_transfers_role_and_last_member_room_is_recoverable() {
    let (mut room, host, guest) = lobby();
    apply(&mut room, host.id, Action::Leave);
    assert_eq!(room.view(guest.id).unwrap().moderator, guest.id);
    apply(&mut room, guest.id, Action::Leave);
    let view = room.view(guest.id).unwrap();
    assert_eq!(view.members.len(), 1);
    assert!(!view.members[0].connected);
    let bytes = room.snapshot_bytes().unwrap();
    let mut reopened = Room::from_snapshot(&bytes).unwrap();
    reopened.restart(0).unwrap();
    reopened.set_connected(guest.id, true, 0).unwrap();
    assert!(reopened.view(guest.id).unwrap().members[0].connected);
}

#[test]
fn waiting_leave_frees_slot_without_changing_frozen_roster() {
    let (mut room, host, _) = lobby();
    start(&mut room, host.id, 200);
    let mut waiting = Vec::new();
    for n in 3..=(MAX_PLAYERS as u16) {
        let p = participant(n);
        apply(&mut room, p.id, Action::Join { participant: p.clone() });
        waiting.push(p);
    }
    let overflow = participant(MAX_PLAYERS as u16 + 1);
    assert_eq!(room.apply(overflow.id, room.revision(), 0, Action::Join { participant: overflow.clone() }), Err(Error::Limit("players")));
    let departing = waiting.remove(0);
    apply(&mut room, departing.id, Action::Leave);
    assert_eq!(room.view(departing.id), Err(Error::Unauthorized));
    apply(&mut room, overflow.id, Action::Join { participant: overflow.clone() });
    let view = room.view(host.id).unwrap();
    assert_eq!(view.members.len(), 2);
    assert_eq!(view.waiting.len(), MAX_PLAYERS - 2);
    assert_eq!(view.waiting.last().unwrap().participant.id, overflow.id);
}

#[test]
fn old_snapshots_default_waiting_and_forged_membership_is_rejected() {
    let (room, host, _) = lobby();
    let mut state: serde_json::Value = serde_json::from_slice(&room.snapshot_bytes().unwrap()).unwrap();
    state.as_object_mut().unwrap().remove("waiting");
    assert_eq!(Room::from_snapshot(&serde_json::to_vec(&state).unwrap()).unwrap(), room);
    let duplicate = state["members"][0].clone();
    state["waiting"] = serde_json::json!([duplicate]);
    assert!(Room::from_snapshot(&serde_json::to_vec(&state).unwrap()).is_err());
    state["waiting"] = serde_json::json!([]);
    state["schema_version"] = serde_json::json!(999);
    assert_eq!(Room::from_snapshot(&serde_json::to_vec(&state).unwrap()), Err(Error::Version(999)));
    assert_eq!(room.view(host.id).unwrap().phase, Phase::Lobby);
}

#[test]
fn archived_game_recovers_moderation_once_after_host_disconnect() {
    let (mut room, host, guest) = lobby();
    let third = participant(3);
    apply(&mut room, third.id, Action::Join { participant: third.clone() });
    start(&mut room, host.id, 200);
    apply(&mut room, host.id, Action::End { reason: "Keep completed portions".into() });
    room.set_connected(host.id, false, 0).unwrap();
    let contested_revision = room.revision();
    room.apply(guest.id, contested_revision, 0, Action::ClaimModerator).unwrap();
    assert_eq!(room.apply(third.id, contested_revision, 0, Action::ClaimModerator), Err(Error::Conflict));
    assert_eq!(room.view(guest.id).unwrap().moderator, guest.id);
    apply(&mut room, guest.id, Action::NextGame);
    assert_eq!(room.phase(), Phase::Lobby);
    assert_eq!(Room::from_snapshot(&room.snapshot_bytes().unwrap()).unwrap(), room);
}

#[test]
fn simultaneous_submissions_share_base_revision_without_advancing_twice() {
    for count in [2, 3] {
        let (mut room, host, guest) = lobby();
        let mut players = vec![host.clone(), guest];
        if count == 3 {
            let third = participant(3);
            apply(&mut room, third.id, Action::Join { participant: third.clone() });
            players.push(third);
        }
        start(&mut room, host.id, 200);
        let base = room.revision();
        let epoch = room.epoch();
        let values: Vec<_> = players.iter().map(|p| submission(&room, p.id)).collect();
        let mut accepted = Vec::new();
        for value in values.iter().rev() {
            accepted.push(room.apply(value.author, base, 0, Action::Submit { epoch, submission: value.clone() }).unwrap());
        }
        assert_eq!(room.view(host.id).unwrap().round, 1);
        assert_eq!(room.revision(), base + u64::try_from(count).unwrap());
        let stable = room.clone();
        for (value, original) in values.iter().rev().zip(accepted) {
            let duplicate = room.apply(value.author, base, 0, Action::Submit { epoch, submission: value.clone() }).unwrap();
            assert!(duplicate.duplicate);
            assert_eq!(duplicate.revision, original.revision);
        }
        let current = submission(&room, host.id);
        assert_eq!(room.apply(host.id, base, 0, Action::Submit { epoch, submission: current.clone() }), Err(Error::Phase));
        assert_eq!(room.apply(host.id, room.revision() + 1, 0, Action::Submit { epoch: room.epoch(), submission: current }), Err(Error::Conflict));
        assert_eq!(room, stable);
    }
}

#[test]
fn simultaneous_freeze_manifests_preserve_exact_payload_and_metadata_cas() {
    let (mut room, host, guest) = lobby();
    apply(&mut room, host.id, Action::SetOptions { mode: Mode::Animation { rotations: 1 }, timer_ms: Some(1000) });
    start(&mut room, host.id, 200);
    room.tick(1000).unwrap();
    let base = room.revision();
    let epoch = room.epoch();
    let values = [submission(&room, host.id), submission(&room, guest.id)];
    for value in &values {
        room.apply(value.author, base, 1000, Action::FreezeReport { epoch, submission: value.clone() }).unwrap();
    }
    assert_eq!(room.apply(host.id, base, 1000, Action::Pause), Err(Error::Conflict), "Metadata still needs current revision");
    let mut changed = values[0].clone();
    changed.revision += 1;
    assert_eq!(room.apply(host.id, base, 1000, Action::Submit { epoch, submission: changed }), Err(Error::Conflict));
    for value in values {
        room.apply(value.author, base, 1000, Action::Submit { epoch, submission: value }).unwrap();
    }
    assert_eq!(room.view(host.id).unwrap().round, 1);
    assert_eq!(room.phase(), Phase::Drawing);
    assert_eq!(Room::from_snapshot(&room.snapshot_bytes().unwrap()).unwrap(), room);
}

fn req_id(n: u64) -> RequestId {
    RequestId::new(&format!("{n:032x}")).unwrap()
}

#[test]
fn kick_enforces_moderator_guards_and_lobby_removal() {
    let (mut room, host, guest) = lobby();
    let outsider = participant(99);
    let snap: serde_json::Value = serde_json::from_slice(&room.snapshot_bytes().unwrap()).unwrap();
    assert!(!serde_json::to_string(&snap).unwrap().contains("\"kicked\""));
    assert_eq!(room.view(outsider.id), Err(Error::Unauthorized));

    // Non-host, self-kick, disconnected host, and unknown targets are rejected transactionally.
    assert_eq!(room.apply(guest.id, room.revision(), 0, Action::Kick { participant: host.id }), Err(Error::Unauthorized));
    assert_eq!(room.apply(host.id, room.revision(), 0, Action::Kick { participant: host.id }), Err(Error::Invalid("cannot kick yourself")));
    assert_eq!(room.apply(host.id, room.revision(), 0, Action::Kick { participant: outsider.id }), Err(Error::Unauthorized));
    room.set_connected(host.id, false, 0).unwrap();
    assert_eq!(room.apply(host.id, room.revision(), 0, Action::Kick { participant: guest.id }), Err(Error::Unauthorized));
    room.set_connected(host.id, true, 0).unwrap();

    // Disconnected lobby member can be kicked by the connected host.
    room.set_connected(guest.id, false, 0).unwrap();
    let rev_before = room.revision();
    apply(&mut room, host.id, Action::Kick { participant: guest.id });
    assert_eq!(room.revision(), rev_before + 1);
    assert!(room.is_kicked(guest.id));
    assert!(!room.is_kicked(outsider.id));
    assert_eq!(room.view(host.id).unwrap().members.len(), 1);
    assert_eq!(room.view(guest.id), Err(Error::Kicked));
    assert_eq!(room.notes(guest.id), Err(Error::Kicked));
    assert_eq!(room.apply(guest.id, room.revision(), 0, Action::Ready { ready: true }), Err(Error::Kicked));
    assert_eq!(room.set_connected(guest.id, true, 0), Err(Error::Kicked));
    assert!(!room.can_fetch(guest.id, AssetHash::new(&"1".repeat(64)).unwrap()));
    assert_eq!(room.apply(host.id, room.revision(), 0, Action::Kick { participant: guest.id }), Err(Error::Conflict));
}

#[test]
fn kick_invite_blocking_prune_and_phase_rules() {
    let (mut room, host, guest) = lobby();
    let outsider = participant(99);
    apply(&mut room, host.id, Action::Kick { participant: guest.id });

    // Recording blocked invite IDs deduplicates, does not bump revision, and enforces bounds.
    let (inv1, inv2, inv3) = (req_id(10), req_id(20), req_id(30));
    assert_eq!(room.record_kicked_invites(outsider.id, &[inv1]), Err(Error::Invalid("participant is not kicked")));
    let rev_after_kick = room.revision();
    room.record_kicked_invites(guest.id, &[inv1, inv2, inv1]).unwrap();
    assert_eq!(room.revision(), rev_after_kick);
    assert!(room.is_invite_blocked_for(guest.id, inv1) && room.is_invite_blocked_for(guest.id, inv2));
    assert!(!room.is_invite_blocked_for(guest.id, inv3) && !room.is_invite_blocked_for(outsider.id, inv1));
    let too_many: Vec<_> = (1..=(MAX_BLOCKED_INVITES_PER_MEMBER as u64 + 1)).map(|n| req_id(1000 + n)).collect();
    let snap_before_limit = room.snapshot_bytes().unwrap();
    assert_eq!(room.record_kicked_invites(guest.id, &too_many), Err(Error::Limit("blocked invitations")));
    assert_eq!(room.snapshot_bytes().unwrap(), snap_before_limit);

    // Pruning drops expired/revoked invite IDs while preserving `is_kicked` status.
    room.prune_kicked_invites(&[inv2]);
    assert!(!room.is_invite_blocked_for(guest.id, inv1) && room.is_invite_blocked_for(guest.id, inv2));
    room.prune_kicked_invites(&[]);
    assert!(!room.is_invite_blocked_for(guest.id, inv2) && room.is_kicked(guest.id));
    assert_eq!(room.view(guest.id), Err(Error::Kicked));

    // Non-empty `kicked` round-trips across snapshot and restart; fresh Join clears it.
    room.record_kicked_invites(guest.id, &[inv1]).unwrap();
    let mut restored = Room::from_snapshot(&room.snapshot_bytes().unwrap()).unwrap();
    assert_eq!(restored, room);
    restored.restart(50).unwrap();
    assert!(restored.is_kicked(guest.id) && restored.is_invite_blocked_for(guest.id, inv1));
    apply(&mut room, guest.id, Action::Join { participant: guest.clone() });
    assert!(!room.is_kicked(guest.id) && !room.is_invite_blocked_for(guest.id, inv1));
    assert!(room.view(guest.id).is_ok());

    // Mid-round & Archived: active member fails with Phase; waiting member succeeds; NextGame keeps `kicked`.
    let waiter = participant(3);
    start(&mut room, host.id, 200);
    apply(&mut room, waiter.id, Action::Join { participant: waiter.clone() });
    assert_eq!(room.apply(waiter.id, room.revision(), 0, Action::Kick { participant: guest.id }), Err(Error::Phase));
    assert_eq!(room.apply(host.id, room.revision(), 0, Action::Kick { participant: guest.id }), Err(Error::Phase));
    let before_assignments = room.view(guest.id).unwrap().assignment;
    apply(&mut room, host.id, Action::Kick { participant: waiter.id });
    assert!(room.view(host.id).unwrap().waiting.is_empty());
    assert_eq!(room.view(guest.id).unwrap().assignment, before_assignments);
    assert_eq!(room.view(waiter.id), Err(Error::Kicked));

    apply(&mut room, host.id, Action::End { reason: "Done".into() });
    assert_eq!(room.apply(host.id, room.revision(), 0, Action::Kick { participant: guest.id }), Err(Error::Phase));
    apply(&mut room, host.id, Action::NextGame);
    assert!(room.is_kicked(waiter.id));
    apply(&mut room, host.id, Action::Kick { participant: guest.id });
    assert!(room.is_kicked(guest.id));
}

#[test]
fn validate_state_rejects_corrupt_kicked_snapshots_and_restart_is_byte_identical_when_empty() {
    let (room, host, guest) = lobby();
    let mut legacy: serde_json::Value = serde_json::from_slice(&room.snapshot_bytes().unwrap()).unwrap();
    assert!(legacy.get("kicked").is_none());
    let mut restarted = Room::from_snapshot(&serde_json::to_vec(&legacy).unwrap()).unwrap();
    restarted.restart(123).unwrap();
    let after: serde_json::Value = serde_json::from_slice(&restarted.snapshot_bytes().unwrap()).unwrap();
    assert!(after.get("kicked").is_none());
    let mut expected = legacy.clone();
    expected["revision"] = serde_json::json!(expected["revision"].as_u64().unwrap() + 1);
    expected["last_now_ms"] = serde_json::json!(123);
    for m in expected["members"].as_array_mut().unwrap() {
        m["connected"] = serde_json::json!(false);
    }
    assert_eq!(after, expected);

    // Overlaps active member or moderator.
    for id in [host.id, guest.id] {
        let mut bad = legacy.clone();
        bad["kicked"] = serde_json::json!([{"participant": id}]);
        assert!(Room::from_snapshot(&serde_json::to_vec(&bad).unwrap()).is_err());
    }
    // Duplicate kicked participant.
    let kicked = participant(50).id;
    let mut dup = legacy.clone();
    dup["kicked"] = serde_json::json!([{"participant": kicked}, {"participant": kicked}]);
    assert_eq!(Room::from_snapshot(&serde_json::to_vec(&dup).unwrap()), Err(Error::Conflict));
    // Duplicate blocked invite.
    let inv = req_id(7);
    let mut dup_inv = legacy.clone();
    dup_inv["kicked"] = serde_json::json!([{"participant": kicked, "blocked_invites": [inv, inv]}]);
    assert_eq!(Room::from_snapshot(&serde_json::to_vec(&dup_inv).unwrap()), Err(Error::Conflict));
    // Too many blocked invites.
    let over_inv: Vec<_> = (1..=(MAX_BLOCKED_INVITES_PER_MEMBER as u64 + 1)).map(req_id).collect();
    let mut bad_inv = legacy.clone();
    bad_inv["kicked"] = serde_json::json!([{"participant": kicked, "blocked_invites": over_inv}]);
    assert_eq!(Room::from_snapshot(&serde_json::to_vec(&bad_inv).unwrap()), Err(Error::Limit("blocked invitations")));
    // Too many kicked members.
    let over_kicked: Vec<_> = (1..=(MAX_KICKED_MEMBERS as u16 + 1)).map(|n| serde_json::json!({"participant": participant(1000 + n).id})).collect();
    legacy["kicked"] = serde_json::json!(over_kicked);
    assert_eq!(Room::from_snapshot(&serde_json::to_vec(&legacy).unwrap()), Err(Error::Limit("kicked members")));

    // Max 8-player × 4-rotation Start payload fits well under MAX_MESSAGE_BYTES.
    let projects: Vec<_> = (0..256).map(|n| ProjectId::new(&format!("{:032x}", 1 + n)).unwrap()).collect();
    let start_json = serde_json::to_vec(&Action::Start { game: GameId::new(&format!("{:032x}", 1)).unwrap(), projects }).unwrap();
    assert!(start_json.len() < MAX_MESSAGE_BYTES);
}
