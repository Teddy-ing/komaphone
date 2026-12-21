use photocraft_party::Error as Domain;
use photocraft_scene::shared::{DeviceId, Edit, WorldOp, WorldState};
use photocraft_scene::world_protocol::{self as wire, Action, Member, Response};
use photocraft_scene::{CanvasId, OwnerId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::invites::{accept_invite_by_code, generate_unique_short_invite, preview_invite};
use super::{
    Limits, MAX_EVENT_BYTES, MAX_INVITE_MS, archive_import, denied, grant, media, page, patch, prefs, read_event, require_owner, restore, scene_error, storage,
    stroke_copy, summary, trash,
};
use crate::store::{digest, read_u64, sql_int};
use crate::{Error, Result};

pub(super) fn dispatch(db: &Transaction<'_>, profile: OwnerId, device: DeviceId, action: &Action, now: u64, limits: Limits) -> Result<Response> {
    match action {
        Action::Identity {} => Ok(Response::Identity { profile, device }),
        Action::ImportBegin { id, new_canvas, manifest_sha256, manifest_bytes, total_bytes } => {
            archive_import::begin(db, profile, device, *id, *new_canvas, *manifest_sha256, *manifest_bytes, *total_bytes, now)
        }
        Action::ImportChunk { id, object, offset, bytes } => archive_import::chunk(db, profile, device, *id, object, *offset, bytes, now),
        Action::ImportCommit { id } => {
            let was_committed: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM world_import_receipts WHERE id=?1)", [id.as_str()], |r| r.get(0))?;
            let response = archive_import::commit(db, profile, device, *id, now, limits)?;
            if !was_committed && let Response::Canvas { info } = &response {
                storage::touch_updated_ms(db, info.canvas, now)?;
                return Ok(Response::Canvas { info: summary(db, info.canvas, profile)? });
            }
            Ok(response)
        }
        Action::ImportCancel { id } => archive_import::cancel(db, profile, device, *id),
        Action::Trash { after, limit } => trash::list(db, profile, *after, *limit),
        Action::Delete { canvas, expected_epoch } => trash::delete(db, profile, *canvas, *expected_epoch, now),
        Action::RestoreOriginal { canvas, expected_epoch } => {
            let _ = trash::restore(db, profile, *canvas, *expected_epoch)?;
            storage::touch_updated_ms(db, *canvas, now)?;
            Ok(Response::Canvas { info: summary(db, *canvas, profile)? })
        }
        Action::RestoreCopy { source_canvas, source_revision, source_hash, new_canvas } => {
            let existed: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM worlds WHERE id=?1)", [new_canvas.as_str()], |r| r.get(0))?;
            let response = restore::copy(db, profile, *source_canvas, *source_revision, *source_hash, *new_canvas, limits)?;
            if !existed && let Response::Canvas { info } = &response {
                storage::touch_updated_ms(db, info.canvas, now)?;
                return Ok(Response::Canvas { info: summary(db, info.canvas, profile)? });
            }
            Ok(response)
        }
        Action::PrepareGameMedia { canvas, source } => media::prepare(db, profile, *canvas, source),
        Action::RemixGame { operation, room } => {
            let resp = media::remix_game(db, profile, device, operation, *room)?;
            if let Response::Accepted { ref event } = resp {
                storage::touch_updated_ms(db, event.op.canvas, now)?;
            }
            Ok(resp)
        }
        Action::RemixCanvas { operation, source_canvas, source_media } => {
            let resp = media::remix_canvas(db, profile, device, operation, *source_canvas, *source_media)?;
            if let Response::Accepted { ref event } = resp {
                storage::touch_updated_ms(db, event.op.canvas, now)?;
            }
            Ok(resp)
        }
        Action::RemixStroke { operation } => {
            let resp = stroke_copy::copy(db, profile, device, operation)?;
            if let Response::Accepted { ref event } = resp {
                storage::touch_updated_ms(db, event.op.canvas, now)?;
            }
            Ok(resp)
        }
        Action::FetchMedia { canvas, hash, offset } => media::fetch(db, profile, *canvas, *hash, *offset),
        Action::UploadPatchChunk { canvas, hash, total_bytes, offset, bytes } => {
            patch::upload_chunk(db, profile, device, *canvas, *hash, *total_bytes, *offset, bytes, now)
        }
        Action::People { after, limit } => {
            let limit = page(*limit)?;
            let mut stmt = db.prepare(
                "SELECT CAST(substr(CAST(profile AS BLOB),1,33) AS TEXT),CAST(substr(CAST(label AS BLOB),1,97) AS TEXT) FROM hosted_profiles WHERE revoked=0 AND profile>?1 ORDER BY profile LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![after.as_ref().map_or("", OwnerId::as_str), limit + 1], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut items = Vec::new();
            for (profile, display_name) in rows.iter().take(limit as usize) {
                photocraft_party::validate_label(display_name, photocraft_party::MAX_NAME_BYTES, false).map_err(|_| Error::Storage)?;
                items.push(wire::Person { profile: OwnerId::new(profile).map_err(scene_error)?, display_name: display_name.clone() });
            }
            let next = if rows.len() > limit as usize { items.last().map(|p| p.profile) } else { None };
            Ok(Response::People { items, next })
        }
        Action::Create { canvas, name } => {
            photocraft_scene::validate_name(name).map_err(|_| Error::Invalid("canvas name"))?;
            if db.query_row("SELECT 1 FROM worlds WHERE id=?1", [canvas.as_str()], |r| r.get::<_, u8>(0)).optional()?.is_some() {
                let info = require_owner(db, *canvas, profile)?;
                if info.name != *name {
                    return Err(Domain::Conflict.into());
                }
                return Ok(Response::Canvas { info });
            }
            let count: u32 = db.query_row("SELECT count(*) FROM worlds", [], |r| r.get(0))?;
            if count >= limits.canvases {
                return Err(Domain::Limit("canvas count").into());
            }
            let world = WorldState::new(*canvas, profile, name.clone()).map_err(scene_error)?;
            storage::insert_world(db, &world)?;
            storage::touch_updated_ms(db, *canvas, now)?;
            Ok(Response::Canvas { info: summary(db, *canvas, profile)? })
        }
        Action::List { after, limit } => {
            let limit = page(*limit)?;
            let ids: Vec<String> = if let Some(after_id) = after {
                let cursor: Option<(u64, String)> = db
                    .query_row(
                        "SELECT m.updated_ms, CAST(substr(CAST(w.name AS BLOB),1,97) AS TEXT) \
                         FROM worlds w JOIN world_meta m ON m.canvas=w.id WHERE w.id=?1",
                        [after_id.as_str()],
                        |r| Ok((read_u64(r, 0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((after_ms, after_name)) = cursor else {
                    return Ok(Response::Canvases { items: Vec::new(), next: None });
                };
                let mut stmt = db.prepare(
                    "SELECT CAST(substr(CAST(w.id AS BLOB),1,33) AS TEXT) \
                     FROM world_members wm \
                     JOIN worlds w ON w.id=wm.canvas \
                     JOIN world_meta m ON m.canvas=w.id \
                     WHERE wm.profile=?1 AND wm.active=1 \
                       AND NOT EXISTS(SELECT 1 FROM world_trash t WHERE t.canvas=wm.canvas) \
                       AND (m.updated_ms < ?2 OR (m.updated_ms = ?2 AND (w.name > ?3 COLLATE NOCASE OR (w.name = ?3 COLLATE NOCASE AND w.id > ?4)))) \
                     ORDER BY m.updated_ms DESC, w.name COLLATE NOCASE ASC, w.id ASC \
                     LIMIT ?5",
                )?;
                stmt.query_map(params![profile.as_str(), sql_int(after_ms)?, after_name, after_id.as_str(), limit + 1], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            } else {
                let mut stmt = db.prepare(
                    "SELECT CAST(substr(CAST(w.id AS BLOB),1,33) AS TEXT) \
                     FROM world_members wm \
                     JOIN worlds w ON w.id=wm.canvas \
                     JOIN world_meta m ON m.canvas=w.id \
                     WHERE wm.profile=?1 AND wm.active=1 \
                       AND NOT EXISTS(SELECT 1 FROM world_trash t WHERE t.canvas=wm.canvas) \
                     ORDER BY m.updated_ms DESC, w.name COLLATE NOCASE ASC, w.id ASC \
                     LIMIT ?2",
                )?;
                stmt.query_map(params![profile.as_str(), limit + 1], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?
            };
            let mut items = Vec::new();
            for id in ids.iter().take(limit as usize) {
                items.push(summary(db, CanvasId::new(id).map_err(scene_error)?, profile)?);
            }
            let next = if ids.len() > limit as usize { items.last().map(|i| i.canvas) } else { None };
            Ok(Response::Canvases { items, next })
        }
        Action::Info { canvas } => Ok(Response::Canvas { info: summary(db, *canvas, profile)? }),
        Action::Members { canvas, after, limit } => {
            let info = summary(db, *canvas, profile)?;
            let limit = page(*limit)?;
            let mut stmt = db.prepare("SELECT CAST(substr(CAST(profile AS BLOB),1,33) AS TEXT) FROM world_members WHERE canvas=?1 AND active=1 AND profile>?2 ORDER BY profile LIMIT ?3")?;
            let ids = stmt
                .query_map(params![canvas.as_str(), after.as_ref().map_or("", OwnerId::as_str), limit + 1], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut items = Vec::new();
            for id in ids.iter().take(limit as usize) {
                let profile = OwnerId::new(id).map_err(scene_error)?;
                items.push(Member { profile, owner: profile == info.owner });
            }
            let next = if ids.len() > limit as usize { items.last().map(|i| i.profile) } else { None };
            Ok(Response::Members { items, next })
        }
        Action::Invite { canvas, id, recipient, secret, expires_at_ms } => {
            require_owner(db, *canvas, profile)?;
            photocraft_party::protocol::validate_secret(secret)?;
            if *recipient == profile || *expires_at_ms <= now || expires_at_ms.saturating_sub(now) > MAX_INVITE_MS {
                return Err(Error::Invalid("canvas invitation recipient/expiry"));
            }
            let old: Option<(String, String, u64, u8)> = db
                .query_row(
                    "SELECT CAST(substr(CAST(recipient AS BLOB),1,33) AS TEXT),CAST(substr(CAST(verifier AS BLOB),1,65) AS TEXT),expires,status FROM world_invites WHERE canvas=?1 AND id=?2",
                    params![canvas.as_str(), id.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?, read_u64(r, 2)?, r.get(3)?)),
                )
                .optional()?;
            let short_code = if let Some((who, hash, expiry, status)) = old {
                if who != recipient.as_str() || hash != digest(secret.as_bytes()) || expiry != *expires_at_ms || status != 0 {
                    return Err(Domain::Conflict.into());
                }
                None
            } else {
                let count: u32 = db.query_row("SELECT count(*) FROM world_invites WHERE canvas=?1", [canvas.as_str()], |r| r.get(0))?;
                if count >= limits.invitations_per_canvas {
                    return Err(Domain::Limit("retained canvas invitations").into());
                }
                let (formatted, sc_verifier) = generate_unique_short_invite(db)?;
                db.execute(
                    "INSERT INTO world_invites(canvas,id,recipient,verifier,expires,status,short_code_verifier) VALUES(?1,?2,?3,?4,?5,0,?6)",
                    params![canvas.as_str(), id.as_str(), recipient.as_str(), digest(secret.as_bytes()), sql_int(*expires_at_ms)?, sc_verifier],
                )?;
                Some(formatted)
            };
            Ok(Response::Invited { id: *id, expires_at_ms: *expires_at_ms, short_code })
        }
        Action::CancelInvite { canvas, id } => {
            require_owner(db, *canvas, profile)?;
            db.execute("UPDATE world_invites SET status=2 WHERE canvas=?1 AND id=?2", params![canvas.as_str(), id.as_str()])?;
            Ok(Response::Done)
        }
        Action::PreviewInvite { code_or_token } => preview_invite(db, profile, code_or_token, now),
        Action::Accept { canvas, id, secret } => {
            trash::require_live(db, *canvas)?;
            photocraft_party::protocol::validate_secret(secret).map_err(|_| Error::Invalid("invitation secret"))?;
            let old: Option<(String, String, u64, u8)> = db
                .query_row(
                    "SELECT CAST(substr(CAST(recipient AS BLOB),1,33) AS TEXT),\
                            CAST(substr(CAST(verifier AS BLOB),1,65) AS TEXT),\
                            expires,status \
                     FROM world_invites WHERE canvas=?1 AND id=?2",
                    params![canvas.as_str(), id.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?, read_u64(r, 2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((who, hash, expiry, status)) = old else {
                return denied();
            };
            if who != profile.as_str() || hash != digest(secret.as_bytes()) || expiry <= now || !matches!(status, 0 | 1) {
                return denied();
            }
            if status == 1 {
                return Ok(Response::Canvas { info: summary(db, *canvas, profile)? });
            }
            let count: u32 = db.query_row("SELECT count(*) FROM world_members WHERE canvas=?1 AND active=1", [canvas.as_str()], |r| r.get(0))?;
            if count >= limits.members_per_canvas {
                return Err(Domain::Limit("canvas members").into());
            }
            // Membership epochs are retained after removal. A fresh invitation cannot reactivate an old queue.
            db.execute(
                "INSERT INTO world_members VALUES(?1,?2,1,1) ON CONFLICT(canvas,profile) DO UPDATE SET active=1",
                params![canvas.as_str(), profile.as_str()],
            )?;
            db.execute("UPDATE world_invites SET status=1 WHERE canvas=?1 AND id=?2", params![canvas.as_str(), id.as_str()])?;
            Ok(Response::Canvas { info: summary(db, *canvas, profile)? })
        }
        Action::AcceptCode { code_or_token } => accept_invite_by_code(db, profile, code_or_token, now, limits),
        Action::GetPrefs { canvas } => prefs::get(db, profile, *canvas),
        Action::PutPrefs { canvas, reviewed_revision, bookmarks, bookmarks_updated_ms } => {
            prefs::put(db, profile, *canvas, *reviewed_revision, bookmarks.as_deref(), *bookmarks_updated_ms, now)
        }
        Action::Remove { canvas, member } => {
            let info = require_owner(db, *canvas, profile)?;
            if *member == info.owner {
                return Err(Error::Invalid("canvas owner cannot leave; use recoverable canvas deletion"));
            }
            revoke(db, *canvas, *member)?;
            Ok(Response::Done)
        }
        Action::Leave { canvas } => {
            let info = summary(db, *canvas, profile)?;
            if profile == info.owner {
                return Err(Error::Invalid("canvas owner cannot leave"));
            }
            revoke(db, *canvas, profile)?;
            Ok(Response::Done)
        }
        Action::Append { operation } => {
            require_writer_access(db, profile, device, operation)?;
            if matches!(operation.action, Edit::PlaceMedia { .. } | Edit::CopyStroke { .. }) {
                return Err(Error::Invalid("copied artwork requires verified source authorization"));
            }
            if matches!(operation.action, Edit::Rename { .. }) {
                require_owner(db, operation.canvas, profile)?;
            }
            storage::append_authorized_v6(db, operation, now)
        }
        Action::AppendBatch { operations } => {
            wire::validate_append_batch(operations).map_err(|err| match err {
                photocraft_scene::Error::Limit(_) => Domain::Limit("canvas operation/history capacity; retain local work").into(),
                _ => Error::Invalid("append batch"),
            })?;
            let first = operations.first().ok_or(Error::Invalid("empty append batch"))?;
            require_writer_access(db, profile, device, first)?;
            let mut events = Vec::with_capacity(operations.len());
            for operation in operations {
                if matches!(operation.action, Edit::PlaceMedia { .. } | Edit::CopyStroke { .. }) {
                    return Err(Error::Invalid("copied artwork requires verified source authorization"));
                }
                if matches!(operation.action, Edit::Rename { .. }) {
                    require_owner(db, operation.canvas, profile)?;
                }
                let Response::Accepted { event } = storage::append_authorized_v6(db, operation, now)? else {
                    return Err(Error::Storage);
                };
                events.push(*event);
            }
            Ok(Response::AcceptedBatch { events })
        }
        Action::Events { canvas, after, through, limit } => {
            let info = summary(db, *canvas, profile)?;
            let through = through.unwrap_or(info.revision);
            if *after > through || through > info.revision {
                return Err(Error::Invalid("canvas event interval"));
            }
            let limit = page(*limit)?;
            let mut stmt = db.prepare("SELECT substr(CAST(body AS BLOB),1,?5),CAST(substr(CAST(hash AS BLOB),1,65) AS TEXT),revision,CAST(substr(CAST(id AS BLOB),1,33) AS TEXT) FROM world_events WHERE canvas=?1 AND revision>?2 AND revision<=?3 ORDER BY revision LIMIT ?4")?;
            let mut rows = stmt.query(params![canvas.as_str(), sql_int(*after)?, sql_int(through)?, limit, (MAX_EVENT_BYTES + 1) as i64])?;
            let mut events = Vec::new();
            let mut used = 1024;
            let mut last = *after;
            let mut byte_limited = false;
            while let Some(row) = rows.next()? {
                let (event, bytes) = read_event(row, *canvas)?;
                if event.revision != last.checked_add(1).ok_or(Error::Storage)? {
                    return Err(Error::Storage);
                }
                if used + bytes > wire::MAX_RESPONSE_BYTES - 1024 {
                    byte_limited = true;
                    break;
                }
                used += bytes;
                last = event.revision;
                events.push(event);
            }
            if last < through && (events.is_empty() || (!byte_limited && events.len() < limit as usize)) {
                return Err(Error::Storage);
            }
            Ok(Response::Events { events, through, next: (last < through).then_some(last) })
        }
        Action::CheckpointMeta { canvas } => storage::checkpoint_meta(db, profile, *canvas),
        Action::CheckpointChunk { canvas, revision, compressed_sha256, offset, len } => {
            storage::checkpoint_chunk(db, profile, *canvas, *revision, *compressed_sha256, *offset, *len)
        }
        Action::Presence { .. } | Action::Peers { .. } | Action::PresenceOpen { .. } | Action::PresenceUpdate { .. } | Action::PresenceRead { .. } => {
            Err(Error::Invalid("presence requires the live service channel"))
        }
    }
}

fn require_writer_access(db: &Connection, profile: OwnerId, device: DeviceId, operation: &WorldOp) -> Result<()> {
    let epoch = grant(db, operation.canvas, profile)?;
    if operation.author != profile || operation.device != device || operation.authority_epoch != epoch {
        return denied();
    }
    Ok(())
}

fn revoke(db: &Connection, canvas: CanvasId, member: OwnerId) -> Result<()> {
    let epoch = db
        .query_row("SELECT epoch FROM world_members WHERE canvas=?1 AND profile=?2 AND active=1", params![canvas.as_str(), member.as_str()], |row| {
            read_u64(row, 0)
        })
        .optional()?;
    if let Some(epoch) = epoch {
        let next = epoch.checked_add(1).filter(|value| *value <= i64::MAX as u64).ok_or(Domain::Limit("canvas membership epoch"))?;
        db.execute(
            "UPDATE world_members SET active=0,epoch=?3 WHERE canvas=?1 AND profile=?2 AND active=1",
            params![canvas.as_str(), member.as_str(), sql_int(next)?],
        )?;
    }
    db.execute("UPDATE world_invites SET status=2 WHERE canvas=?1 AND recipient=?2", params![canvas.as_str(), member.as_str()])?;
    Ok(())
}

/// Caller has already checked the current destination grant and any source authority.
pub(super) fn prior_receipt(db: &Connection, operation: &WorldOp) -> Result<Option<Response>> {
    let mut statement = db.prepare("SELECT substr(CAST(body AS BLOB),1,?3),CAST(substr(CAST(hash AS BLOB),1,65) AS TEXT),revision,CAST(substr(CAST(id AS BLOB),1,33) AS TEXT) FROM world_events WHERE canvas=?1 AND id=?2")?;
    let mut rows = statement.query(params![operation.canvas.as_str(), operation.id.as_str(), (MAX_EVENT_BYTES + 1) as i64])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let (event, _) = read_event(row, operation.canvas)?;
    if event.op != *operation {
        return Err(Domain::Conflict.into());
    }
    Ok(Some(Response::Accepted { event: Box::new(event) }))
}

pub(super) fn append_authorized(db: &Connection, operation: &WorldOp) -> Result<Response> {
    storage::append_authorized_v6(db, operation, 0)
}
