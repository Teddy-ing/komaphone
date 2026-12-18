//! Stable room commands shared by native UI and control automation. None enters Actions,
//! the drawing journal or replay: invitation capabilities must never be recorded there.
use crate::cmd::komaphone_params::{empty, fields, text, u64_range};
use crate::commands::{CommandSpec, always};
use crate::{EngineError, Result, Session};
use photocraft_party::room::{Action, Phase, RoomView};
use photocraft_party::{Mode, ParticipantId, RequestId, RoomId};
use serde_json::{Value, json};

fn available(session: &Session) -> std::result::Result<(), String> {
    if session.rooms.available() { Ok(()) } else { Err("Private rooms require Windows room storage".into()) }
}
fn idle(session: &Session) -> std::result::Result<(), String> {
    available(session)?;
    if session.rooms.busy() {
        return Err("Wait for pending room work or resolve its error".into());
    }
    if !session.rooms.status.paired {
        return Err("Connect your profile to the service first".into());
    }
    Ok(())
}
fn room(session: &Session) -> std::result::Result<&RoomView, String> {
    idle(session)?;
    session.rooms.status.room.as_ref().ok_or_else(|| "Create or join a room first".into())
}
fn member(session: &Session) -> std::result::Result<&RoomView, String> {
    let room = room(session)?;
    let actor = session.rooms.status.profile.as_ref().map(|p| p.id);
    if !room.members.iter().any(|m| Some(m.participant.id) == actor) {
        return Err("Waiting for the next game".into());
    }
    Ok(room)
}
fn moderator(session: &Session) -> std::result::Result<&RoomView, String> {
    let room = member(session)?;
    if session.rooms.status.profile.as_ref().map(|p| p.id) != Some(room.moderator) {
        return Err("Only the moderator can do this".into());
    }
    Ok(room)
}
fn lobby_member(session: &Session) -> std::result::Result<(), String> {
    if member(session)?.phase != Phase::Lobby {
        return Err("Available in the lobby".into());
    }
    Ok(())
}
fn lobby_host(session: &Session) -> std::result::Result<(), String> {
    if moderator(session)?.phase != Phase::Lobby {
        return Err("Available in the lobby".into());
    }
    Ok(())
}
fn active_host(session: &Session) -> std::result::Result<(), String> {
    if !matches!(moderator(session)?.phase, Phase::Drawing | Phase::Transfer) {
        return Err("Available during an active game".into());
    }
    Ok(())
}
fn assignment(session: &Session) -> std::result::Result<&RoomView, String> {
    let room = member(session)?;
    if !matches!(room.phase, Phase::Drawing | Phase::Transfer) || room.assignment.as_ref().is_none_or(|a| a.submitted) {
        return Err("No editable assignment is available".into());
    }
    Ok(room)
}
fn can_open(session: &Session) -> std::result::Result<(), String> {
    let room = assignment(session)?;
    if room.phase != Phase::Drawing {
        return Err("The timer has frozen this drawing".into());
    }
    if !session.local_projects.available() || session.local_projects.loading() {
        return Err("Wait for local drawing storage".into());
    }
    if matches!(room.mode, Mode::Animation { .. })
        && let Some(assigned) = room.assignment.as_ref()
        && let Some(bg) = assigned.background
        && !session.local_project_exists(assigned.assignment.project)
        && session.rooms.media.png(bg.hash).is_none()
    {
        return Err("Loading the inherited background…".into());
    }
    Ok(())
}
fn can_submit(session: &Session) -> std::result::Result<(), String> {
    let room = assignment(session)?;
    let doc = session.active().ok_or_else(|| "Open the assigned drawing".to_string())?;
    let project = session.local_projects.status(doc.doc.id).project;
    if !session.local_document_saved(doc.doc.id) || project != room.assignment.as_ref().map(|a| a.assignment.project) {
        return Err("Open the assigned drawing and wait for its local save".into());
    }
    Ok(())
}
fn mode(params: &Value) -> Result<Mode> {
    let mode: Mode = serde_json::from_value(params.get("mode").cloned().unwrap_or_else(|| json!({"kind":"animation","rotations":2})))
        .map_err(|_| EngineError::Other("Mode must be animation with 1..4 rotations or exquisite_corpse".into()))?;
    mode.validate().map_err(|e| EngineError::Other(e.to_string()))?;
    Ok(mode)
}
fn timer(params: &Value) -> Result<Option<u64>> {
    u64_range(params, "timer_ms", 1..=photocraft_party::MAX_TIMER_MS, true, "Timer must be null (untimed) or 1..3600000 milliseconds")
}
fn action(session: &mut Session, value: Action) -> Result<Value> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        session.room_request(photocraft_room_client::ClientCommand::Action(Box::new(value)))?;
        Ok(json!({"queued":true,"accepted":false}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, value);
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn request(session: &mut Session, command: photocraft_room_client::ClientCommand) -> Result<Value> {
    session.room_request(command)?;
    Ok(json!({"queued":true,"accepted":false}))
}

fn connect(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["endpoint", "display_name"], "room")?;
    let endpoint = text(params, "endpoint", 2048)?;
    let display_name = text(params, "display_name", 96)?;
    photocraft_party::contracts::validate_label(display_name, 96, false).map_err(|e| EngineError::Other(e.to_string()))?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let endpoint = photocraft_room_client::normalize_endpoint(endpoint).map_err(|e| EngineError::Other(e.to_string()))?;
        request(session, photocraft_room_client::ClientCommand::Connect { endpoint, display_name: display_name.into() })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, endpoint);
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}
fn create(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["mode", "timer_ms"], "room")?;
    let (mode, timer_ms) = (mode(params)?, timer(params)?);
    #[cfg(not(target_arch = "wasm32"))]
    {
        request(session, photocraft_room_client::ClientCommand::Create { mode, timer_ms })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, mode, timer_ms);
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}
fn join(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["room", "invitation"], "room")?;
    let room = RoomId::new(text(params, "room", 32)?).map_err(|e| EngineError::Other(e.to_string()))?;
    let invitation = text(params, "invitation", 64)?;
    photocraft_party::protocol::validate_secret(invitation).map_err(|_| EngineError::Other("A valid private invitation is required".into()))?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        request(session, photocraft_room_client::ClientCommand::Join { room, invitation: invitation.into() })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, room);
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}
fn invite(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["expires_in_ms", "uses"], "room")?;
    let expires_in_ms =
        u64_range(params, "expires_in_ms", 1_000..=86_400_000, false, "Invitation lifetime must be 1 second through 24 hours")?.unwrap_or(3_600_000);
    let max_uses = photocraft_party::MAX_PLAYERS.saturating_sub(1) as u64;
    let err_msg = format!("Invitation must allow 1 to {max_uses} friends");
    let uses = u64_range(params, "uses", 1..=max_uses, false, &err_msg)?.unwrap_or(max_uses) as u8;
    #[cfg(not(target_arch = "wasm32"))]
    {
        request(session, photocraft_room_client::ClientCommand::Invite { expires_in_ms, uses })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, expires_in_ms, uses);
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}
fn revoke(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["invitation_id"], "room")?;
    let invitation_id = RequestId::new(text(params, "invitation_id", 32)?).map_err(|e| EngineError::Other(e.to_string()))?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        request(session, photocraft_room_client::ClientCommand::Revoke { invitation_id })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, invitation_id);
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}
fn invitation(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &[], "room")?;
    session.poll_rooms();
    let room = session.rooms.status.room.as_ref().ok_or_else(|| EngineError::Other("No current room".into()))?;
    if session.rooms.status.profile.as_ref().map(|p| p.id) != Some(room.moderator) {
        return Err(EngineError::Other("Only the moderator can share this invitation".into()));
    }
    let invite =
        session.rooms.invitation().filter(|invite| invite.room == room.id).ok_or_else(|| EngineError::Other("Create a private invitation first".into()))?;
    Ok(json!({"room":invite.room,"invitation_id":invite.id,"invitation":invite.secret,"expires_at_ms":invite.expires_at_ms}))
}
fn start(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &[], "room")?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        request(session, photocraft_room_client::ClientCommand::Start)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = session;
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}
fn open_draft(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &[], "room")?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        session.open_room_draft()?;
        Ok(json!({"queued":true,"accepted":false}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = session;
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}
fn submit_draft(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["note"], "room")?;
    let note = match params.get("note") {
        None => String::new(),
        Some(value) => value
            .as_str()
            .filter(|s| s.len() <= photocraft_party::MAX_NOTE_BYTES)
            .ok_or_else(|| EngineError::Other("Note must be at most 1024 UTF-8 bytes".into()))?
            .to_string(),
    };
    photocraft_party::contracts::validate_label(&note, photocraft_party::MAX_NOTE_BYTES, true).map_err(|e| EngineError::Other(e.to_string()))?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        session.submit_room_draft(note)?;
        Ok(json!({"queued":true,"accepted":false}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, note);
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}
fn native_simple(session: &mut Session, params: &Value, kind: &str) -> Result<Value> {
    fields(params, &[], "room")?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let command = match kind {
            "disconnect" => photocraft_room_client::ClientCommand::Disconnect,
            "retry" => photocraft_room_client::ClientCommand::Retry,
            "retain" => photocraft_room_client::ClientCommand::RetainRejected,
            _ => return Err(EngineError::Other("Unknown room action".into())),
        };
        request(session, command)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, kind);
        Err(EngineError::Other("Private rooms require Windows".into()))
    }
}

fn spec(id: &'static str, label: &'static str, params: &'static str, run: fn(&mut Session, &Value) -> Result<Value>) -> CommandSpec {
    CommandSpec { id, label, menu: &[], shortcut: None, params, enabled: available, run, journal: false }
}
pub fn specs() -> Vec<CommandSpec> {
    let mut specs = vec![
        spec("komaphone.room.connect", "Connect to private service", r#"{"endpoint":string,"display_name":string}"#, connect),
        spec("komaphone.room.create", "Create private room", r#"{"mode":{"kind":"animation","rotations":2},"timer_ms":null}"#, create),
        spec("komaphone.room.join", "Join private room", r#"{"room":id,"invitation":secret}"#, join),
        spec("komaphone.room.invite", "Create invitation", r#"{"expires_in_ms":3600000,"uses":7}"#, invite),
        spec("komaphone.room.invitation", "Copy private invitation", "{}", invitation),
        spec("komaphone.room.revoke", "Revoke invitation", r#"{"invitation_id":id}"#, revoke),
        spec("komaphone.room.start", "Start game", "{}", start),
        spec("komaphone.room.openDraft", "Open assigned drawing", "{}", open_draft),
        spec("komaphone.room.submit", "Submit saved assignment", r#"{"note":string?}"#, submit_draft),
        spec("komaphone.room.ready", "Ready", r#"{"ready":bool}"#, |s, p| {
            fields(p, &["ready"], "room")?;
            let ready = p.get("ready").and_then(Value::as_bool).ok_or_else(|| EngineError::Other("ready must be true or false".into()))?;
            action(s, Action::Ready { ready })
        }),
        spec("komaphone.room.options", "Room options", r#"{"mode":object,"timer_ms":null|milliseconds}"#, |s, p| {
            fields(p, &["mode", "timer_ms"], "room")?;
            action(s, Action::SetOptions { mode: mode(p)?, timer_ms: timer(p)? })
        }),
        spec("komaphone.room.pause", "Pause game", "{}", |s, p| {
            fields(p, &[], "room")?;
            action(s, Action::Pause)
        }),
        spec("komaphone.room.resume", "Resume game", "{}", |s, p| {
            fields(p, &[], "room")?;
            action(s, Action::Resume)
        }),
        spec("komaphone.room.claim", "Claim moderation", "{}", |s, p| {
            fields(p, &[], "room")?;
            action(s, Action::ClaimModerator)
        }),
        spec("komaphone.room.archive", "Archive game", "{}", |s, p| {
            fields(p, &[], "room")?;
            action(s, Action::Archive)
        }),
        spec("komaphone.room.leave", "Leave room", "{}", |s, p| {
            fields(p, &[], "room")?;
            action(s, Action::Leave)
        }),
        spec("komaphone.room.next", "Next game", "{}", |s, p| {
            fields(p, &[], "room")?;
            action(s, Action::NextGame)
        }),
        spec("komaphone.room.skip", "Skip missing player", r#"{"participant":id,"reason":string}"#, |s, p| {
            fields(p, &["participant", "reason"], "room")?;
            let participant = ParticipantId::new(text(p, "participant", 32)?).map_err(|e| EngineError::Other(e.to_string()))?;
            action(s, Action::Skip { participant, reason: text(p, "reason", 256)?.into() })
        }),
        spec("komaphone.room.kick", "Remove player from room", r#"{"participant":id}"#, |s, p| {
            fields(p, &["participant"], "room")?;
            let participant = ParticipantId::new(text(p, "participant", 32)?).map_err(|e| EngineError::Other(e.to_string()))?;
            if s.rooms.status.profile.as_ref().map(|profile| profile.id) == Some(participant) {
                return Err(EngineError::Other("You cannot remove yourself; use Leave room instead".into()));
            }
            if let Some(view) = s.rooms.status.room.as_ref()
                && view.phase != Phase::Lobby
                && view.members.iter().any(|m| m.participant.id == participant)
            {
                return Err(EngineError::Other("Only waiting participants can be removed during an active game".into()));
            }
            action(s, Action::Kick { participant })
        }),
        spec("komaphone.room.end", "End incomplete game", r#"{"reason":string}"#, |s, p| {
            fields(p, &["reason"], "room")?;
            action(s, Action::End { reason: text(p, "reason", 256)?.into() })
        }),
        spec("komaphone.room.disconnect", "Disconnect", "{}", |s, p| native_simple(s, p, "disconnect")),
        spec("komaphone.room.retry", "Retry pending room work", "{}", |s, p| native_simple(s, p, "retry")),
        spec("komaphone.room.retainRejected", "Keep rejected work and refresh", "{}", |s, p| native_simple(s, p, "retain")),
        spec("komaphone.room.dismissError", "Dismiss submission notice", "{}", |s, p| {
            fields(p, &[], "room")?;
            s.rooms.clear_submission_error();
            Ok(json!({"cleared":true}))
        }),
        spec("komaphone.room.dismissRemoved", "Dismiss removal notice", "{}", |s, p| {
            empty(p, "room")?;
            let had_notice = s.rooms.status.removed_notice.take().is_some();
            if s.rooms.status.notice.as_deref() == Some("You were removed by the host") {
                s.rooms.status.notice = None;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if s.rooms.available() && had_notice {
                let _ = s.room_request(photocraft_room_client::ClientCommand::DismissRemovedNotice)?;
            }
            Ok(json!({"cleared":had_notice}))
        }),
    ];
    specs.push(CommandSpec {
        id: "komaphone.room.status",
        label: "Private room status",
        menu: &[],
        shortcut: None,
        params: "{}",
        enabled: always,
        run: |s, p| {
            fields(p, &[], "room")?;
            s.poll_rooms();
            Ok(json!({"available":s.rooms.available(),"busy":s.rooms.busy(),"submissionError":s.rooms.submission_error(),"status":s.rooms.status}))
        },
        journal: false,
    });
    for command in &mut specs {
        command.enabled = match command.id {
            "komaphone.room.status" | "komaphone.room.dismissRemoved" => always,
            "komaphone.room.dismissError" => |s| {
                if s.rooms.submission_error().is_some() { Ok(()) } else { Err("No submission notice to dismiss".into()) }
            },
            "komaphone.room.create" | "komaphone.room.join" => idle,
            "komaphone.room.ready" => lobby_member,
            "komaphone.room.options" => lobby_host,
            "komaphone.room.start" => |s| {
                lobby_host(s)?;
                let room = moderator(s)?;
                if !(2..=photocraft_party::MAX_PLAYERS).contains(&room.members.len()) || room.members.iter().any(|m| !m.ready || !m.connected) {
                    return Err(format!("2–{} connected players must be ready", photocraft_party::MAX_PLAYERS));
                }
                Ok(())
            },
            "komaphone.room.invite" | "komaphone.room.revoke" => |s| moderator(s).map(|_| ()),
            "komaphone.room.invitation" => |s| {
                available(s)?;
                let room = s.rooms.status.room.as_ref().ok_or_else(|| "No current room".to_string())?;
                if s.rooms.status.profile.as_ref().map(|p| p.id) != Some(room.moderator) || s.rooms.invitation().is_none_or(|invite| invite.room != room.id) {
                    return Err("No current moderator invitation".into());
                }
                Ok(())
            },
            "komaphone.room.openDraft" => can_open,
            "komaphone.room.submit" => can_submit,
            "komaphone.room.pause" => |s| {
                active_host(s)?;
                if moderator(s)?.paused.is_some() {
                    return Err("The game is already paused".into());
                }
                Ok(())
            },
            "komaphone.room.resume" => |s| {
                active_host(s)?;
                let room = moderator(s)?;
                if room.paused.is_none() {
                    return Err("The game is not paused".into());
                }
                // A disconnected player's current turn may already be submitted or
                // explicitly skipped. Only the authority sees those other outcomes.
                Ok(())
            },
            "komaphone.room.claim" => |s| {
                let room = member(s)?;
                if room.members.iter().any(|m| m.participant.id == room.moderator && m.connected) {
                    return Err("The moderator is still connected".into());
                }
                Ok(())
            },
            "komaphone.room.kick" => |s| {
                let room = moderator(s)?;
                let actor = s.rooms.status.profile.as_ref().map(|p| p.id);
                if !room.members.iter().any(|m| Some(m.participant.id) == actor && m.connected) {
                    return Err("Only a connected moderator can remove players".into());
                }
                let has_target = if room.phase == Phase::Lobby {
                    room.members.iter().any(|m| Some(m.participant.id) != actor) || !room.waiting.is_empty()
                } else {
                    !room.waiting.is_empty()
                };
                if !has_target {
                    return Err(if room.phase == Phase::Lobby {
                        "No other participant to remove".into()
                    } else {
                        "Only waiting participants can be removed during an active game".into()
                    });
                }
                Ok(())
            },
            "komaphone.room.skip" | "komaphone.room.end" => active_host,
            "komaphone.room.archive" => |s| {
                if moderator(s)?.phase != Phase::Reveal {
                    return Err("Available after reveal".into());
                }
                Ok(())
            },
            "komaphone.room.next" => |s| {
                if !matches!(moderator(s)?.phase, Phase::Reveal | Phase::Archived) {
                    return Err("Finish this game first".into());
                }
                Ok(())
            },
            "komaphone.room.leave" => |s| room(s).map(|_| ()),
            _ => available,
        };
    }
    specs
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn room_commands_reject_bad_params_without_journaling_secrets() {
        let mut session = Session::new();
        for command in specs() {
            assert!(!command.journal);
            for params in [json!([]), json!(false), json!({"unexpected":true})] {
                assert!(session.execute(command.id, params).is_err());
            }
        }
        assert!(session.execute("komaphone.room.join", json!({"room":"a".repeat(32),"invitation":"b".repeat(64)})).is_err());
        assert!(session.journal.is_empty());
        assert_eq!(session.execute("komaphone.room.status", json!({})).unwrap()["available"], false);
        assert!(!serde_json::to_string(&session.rooms.status).unwrap().contains(&"b".repeat(64)));
    }

    #[test]
    fn max_gallery_chain_matches_party_max_players() {
        assert_eq!(usize::from(photocraft_scene::shared::media::MAX_GALLERY_CHAIN), photocraft_party::MAX_PLAYERS);
    }

    #[test]
    fn kick_dismiss_removed_and_invite_uses_enforce_batch6_rules() {
        use photocraft_party::room::{MemberView, RoomView};
        use photocraft_party::{DeviceId, Participant};

        let person = |n: u8| Participant {
            id: ParticipantId::new(&format!("{n:032x}")).unwrap(),
            device: DeviceId::new(&format!("{:032x}", n + 100)).unwrap(),
            display_name: format!("Player {n}"),
        };
        let host = person(1);
        let guest = person(2);
        let waiter = person(3);

        let mut session = Session::new();
        // dismissRemoved is a safe no-op even when unconfigured or without a notice.
        assert_eq!(session.execute("komaphone.room.dismissRemoved", json!({})).unwrap()["cleared"], false);
        assert!(session.execute("komaphone.room.dismissRemoved", json!({"extra": 1})).is_err());

        session.rooms.status.removed_notice = Some("You were removed by the host".into());
        session.rooms.status.notice = Some("You were removed by the host".into());
        assert_eq!(session.execute("komaphone.room.dismissRemoved", json!({})).unwrap()["cleared"], true);
        assert!(session.rooms.status.removed_notice.is_none());
        assert!(session.rooms.status.notice.is_none());

        #[cfg(not(target_arch = "wasm32"))]
        {
            let dir = tempfile::tempdir().unwrap();
            session.enable_rooms(dir.path().join("rooms.sqlite3"), Default::default()).unwrap();
            session.rooms.status.paired = true;
            session.rooms.status.connected = true;
            session.rooms.status.profile = Some(host.clone());
            session.rooms.status.room = Some(RoomView {
                id: RoomId::new(&"1".repeat(32)).unwrap(),
                revision: 1,
                epoch: 0,
                phase: Phase::Lobby,
                round: 0,
                mode: Mode::ExquisiteCorpse,
                timer_ms: None,
                moderator: host.id,
                members: vec![MemberView { participant: host.clone(), connected: true, ready: false }],
                waiting: vec![],
                paused: None,
                deadline_ms: None,
                assignment: None,
                reveal: vec![],
            });
            // Solo host cannot kick anyone.
            assert!(!session.is_enabled("komaphone.room.kick"));
            // Invite allows up to MAX_PLAYERS - 1 (7), rejects 8 and 0.
            assert!(session.execute("komaphone.room.invite", json!({"uses": 8})).is_err());
            assert!(session.execute("komaphone.room.invite", json!({"uses": 0})).is_err());

            // Add guest -> kick enabled; self-kick rejected; bad params rejected.
            session.rooms.status.room.as_mut().unwrap().members.push(MemberView { participant: guest.clone(), connected: true, ready: false });
            assert!(session.is_enabled("komaphone.room.kick"));
            assert!(session.execute("komaphone.room.kick", json!({"participant": host.id.as_str()})).is_err());
            assert!(session.execute("komaphone.room.kick", json!({"participant": "not-hex"})).is_err());
            assert!(session.execute("komaphone.room.kick", json!({})).is_err());

            // Non-host cannot kick.
            session.rooms.status.profile = Some(guest.clone());
            assert!(!session.is_enabled("komaphone.room.kick"));
            session.rooms.status.profile = Some(host.clone());

            // Disconnected host cannot kick.
            session.rooms.status.room.as_mut().unwrap().members[0].connected = false;
            assert!(!session.is_enabled("komaphone.room.kick"));
            session.rooms.status.room.as_mut().unwrap().members[0].connected = true;

            // Mid-round: disabled without waiting users, enabled when a waiting user is present.
            session.rooms.status.room.as_mut().unwrap().phase = Phase::Drawing;
            assert!(!session.is_enabled("komaphone.room.kick"));
            session.rooms.status.room.as_mut().unwrap().waiting.push(MemberView { participant: waiter.clone(), connected: true, ready: false });
            assert!(session.is_enabled("komaphone.room.kick"));
            // Valid kick queues cleanly (and does not enter journal).
            session.rooms.status.room.as_mut().unwrap().phase = Phase::Lobby;
            assert_eq!(session.execute("komaphone.room.kick", json!({"participant": guest.id.as_str()})).unwrap()["queued"], true);
            assert!(session.journal.is_empty());
        }
    }
}
