//! Local party presentation commands share authorization with the native UI.
use crate::cmd::komaphone_params::{empty, fields};
use crate::commands::{CommandSpec, always};
use crate::{EngineError, Result, Session};
use serde_json::{Value, json};

fn member(session: &Session) -> std::result::Result<(), String> {
    let room = session.rooms.status.room.as_ref().ok_or("Join a private room first")?;
    if !room.members.iter().any(|m| Some(m.participant.id) == session.rooms.status.profile.as_ref().map(|p| p.id)) {
        return Err("Waiting participants cannot open this game's artwork".into());
    }
    Ok(())
}
fn revealed(session: &Session) -> std::result::Result<(), String> {
    member(session)?;
    if session
        .rooms
        .status
        .room
        .as_ref()
        .is_none_or(|r| r.reveal.is_empty() || !matches!(r.phase, photocraft_party::room::Phase::Reveal | photocraft_party::room::Phase::Archived))
    {
        return Err("Finish the game before opening its reveal".into());
    }
    Ok(())
}
fn copy(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &[], "game")?;
    let room = session.rooms.status.room.as_ref().ok_or_else(|| EngineError::Other("No room".into()))?;
    let actor = session.rooms.status.profile.as_ref().ok_or_else(|| EngineError::Other("No profile".into()))?.id;
    let reference = crate::rooms::animation::previous_reference(room, actor)?.ok_or_else(|| EngineError::Other("No previous frame".into()))?;
    let asset = reference.copy_source();
    let bytes = session.rooms.media.png(asset.hash).ok_or_else(|| EngineError::Other("The previous frame is still loading; retry when visible".into()))?;
    let layer = crate::rooms::animation::copy_previous_frame(session, &bytes)?;
    Ok(json!({"layer":layer.0}))
}
fn set_corpse_segment_height(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["height", "allowCrop"], "game")?;
    let raw_height = params.get("height").and_then(Value::as_u64).ok_or_else(|| EngineError::Other("height must be a positive integer in pixels".into()))?;
    let height = u32::try_from(raw_height).map_err(|_| {
        EngineError::Other(format!("Segment height must be between {} and {} px", crate::rooms::corpse::MIN_BAND_HEIGHT, crate::rooms::corpse::MAX_BAND_HEIGHT))
    })?;
    let allow_crop = match params.get("allowCrop") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(EngineError::Other("allowCrop must be true or false".into())),
    };
    crate::rooms::corpse::resize_segment_height(session, height, allow_crop)
}
fn save_note(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["note"], "game")?;
    let note = params.get("note").and_then(Value::as_str).ok_or_else(|| EngineError::Other("note must be text".into()))?;
    photocraft_party::validate_label(note, photocraft_party::MAX_NOTE_BYTES, true).map_err(|e| EngineError::Other(e.to_string()))?;
    let assignment = session.rooms.status.room.as_ref().and_then(|r| r.assignment.as_ref()).ok_or_else(|| EngineError::Other("No active assignment".into()))?;
    if assignment.submitted
        || Some(assignment.assignment.player) != session.rooms.status.profile.as_ref().map(|profile| profile.id)
        || session.rooms.status.room.as_ref().is_none_or(|r| r.phase != photocraft_party::room::Phase::Drawing)
        || session.rooms.submission_project() == Some(assignment.assignment.project)
        || session.local_projects.preparing_room
    {
        return Err(EngineError::Other("This assignment's handoff note is frozen for submission".into()));
    }
    let draft = photocraft_room_client::NoteDraft { assignment: assignment.assignment.id, note: note.into() };
    #[cfg(not(target_arch = "wasm32"))]
    {
        session.room_request(photocraft_room_client::ClientCommand::SaveNote(draft))?;
        Ok(json!({"queued":true,"saved":false}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = draft;
        Err(EngineError::Other("Private rooms require the native app".into()))
    }
}
fn save_reveal(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["game", "chain", "frame", "fps", "looping", "visible_parts"], "game")?;
    let position: photocraft_room_client::RevealPosition =
        serde_json::from_value(params.clone()).map_err(|_| EngineError::Other("Invalid reveal position".into()))?;
    let room = session.rooms.status.room.as_ref().ok_or_else(|| EngineError::Other("No revealed game".into()))?;
    let valid_game = room.reveal.iter().any(|entry| match entry {
        photocraft_party::room::RevealedEntry::Artwork { assignment, .. } | photocraft_party::room::RevealedEntry::Missing { assignment, .. } => {
            assignment.id.game == position.game
        }
    });
    if !valid_game
        || usize::from(position.chain) >= room.members.len()
        || position.frame >= room.mode.rounds(room.members.len()).map_err(|e| EngineError::Other(e.to_string()))?
        || !(1..=24).contains(&position.fps)
        || !(1..=3).contains(&position.visible_parts)
    {
        return Err(EngineError::Other("Reveal position is outside this revealed game".into()));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        session.room_request(photocraft_room_client::ClientCommand::SaveReveal(position))?;
        Ok(json!({"queued":true,"saved":false}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, position);
        Err(EngineError::Other("Private rooms require the native app".into()))
    }
}
fn notes(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &[], "game")?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        session.room_request(photocraft_room_client::ClientCommand::Notes)?;
        Ok(json!({"queued":true}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = session;
        Err(EngineError::Other("Private rooms require the native app".into()))
    }
}
fn set_guide_mode(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["enabled"], "game")?;
    let enabled = match params.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => return Err(EngineError::Other("enabled must be true or false".into())),
    };
    let editing = session.set_animation_guide_mode(enabled)?;
    Ok(json!({"editing": editing, "visible": session.animation_guide_visible()}))
}
fn set_guide_visible(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["visible"], "game")?;
    let visible = params.get("visible").and_then(Value::as_bool).ok_or_else(|| EngineError::Other("visible must be true or false".into()))?;
    let visible = session.set_animation_guide_visible(visible)?;
    Ok(json!({"visible": visible, "editing": session.animation_guide_editing()}))
}
fn clear_guide(session: &mut Session, params: &Value) -> Result<Value> {
    empty(params, "game")?;
    let cleared = session.clear_animation_guide()?;
    Ok(json!({"cleared": cleared}))
}
pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            id: "komaphone.animation.copyPrevious",
            label: "Copy previous frame",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: crate::rooms::animation::can_copy_previous,
            run: copy,
            journal: true,
        },
        CommandSpec {
            id: "komaphone.animation.setGuideMode",
            label: "Toggle Animation guide layer editing",
            menu: &[],
            shortcut: None,
            params: r#"{"enabled":bool?}"#,
            enabled: |s| {
                if s.animation_guide_editing() || s.animation_guide_eligible() {
                    Ok(())
                } else if s.animation_guide_is_final_round() {
                    Err("Guide layer is unavailable on the final Animation round".into())
                } else {
                    Err("Guide layer is available during an active Animation drawing round".into())
                }
            },
            run: set_guide_mode,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.animation.setGuideVisible",
            label: "Show or hide Animation guide layer",
            menu: &[],
            shortcut: None,
            params: r#"{"visible":bool}"#,
            enabled: |s| {
                if s.animation_guide_doc().is_some() || s.animation_guide_eligible() {
                    Ok(())
                } else {
                    Err("Guide layer is available during an active Animation drawing round".into())
                }
            },
            run: set_guide_visible,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.animation.clearGuide",
            label: "Clear Animation guide layer",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: |s| {
                if s.animation_guide_eligible() && s.animation_guide_has_content() {
                    Ok(())
                } else if !s.animation_guide_eligible() {
                    Err("Guide layer is available during an active Animation drawing round".into())
                } else {
                    Err("Guide layer is already empty".into())
                }
            },
            run: clear_guide,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.corpse.setSegmentHeight",
            label: "Resize Exquisite Corpse segment height",
            menu: &[],
            shortcut: None,
            params: r#"{"height":integer,"allowCrop":bool?}"#,
            enabled: crate::rooms::corpse::can_resize_segment,
            run: set_corpse_segment_height,
            journal: true,
        },
        CommandSpec {
            id: "komaphone.room.setNote",
            label: "Save handoff note locally",
            menu: &[],
            shortcut: None,
            params: r#"{"note":string}"#,
            enabled: member,
            run: save_note,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.reveal.position",
            label: "Remember reveal position",
            menu: &[],
            shortcut: None,
            params: r#"{"game":id,"chain":integer,"frame":integer,"fps":integer,"looping":bool,"visible_parts":integer}"#,
            enabled: revealed,
            run: save_reveal,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.reveal.notes",
            label: "Open handoff notes",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: revealed,
            run: notes,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.room.mediaStatus",
            label: "Authorized room image cache",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: always,
            journal: false,
            run: |session, params| {
                fields(params, &[], "game")?;
                session.poll_rooms();
                session.rooms.media.reconcile(&session.rooms.status);
                let allowed = session
                    .rooms
                    .status
                    .room
                    .as_ref()
                    .zip(session.rooms.status.profile.as_ref())
                    .map(|(room, actor)| photocraft_room_client::media::images(room, actor.id))
                    .unwrap_or_default();
                Ok(
                    json!({"allowed":allowed,"cached":session.rooms.media.cached_hashes().collect::<Vec<_>>(),"error":session.rooms.media.error,"notes":session.rooms.media.notes}),
                )
            },
        },
    ]
}
