use photocraft_party::Error as Domain;
use photocraft_scene::world_protocol::{self as wire, Response};
use photocraft_scene::{CanvasId, OwnerId};
use rusqlite::{Connection, OptionalExtension, params};

use super::{Limits, denied, scene_error, summary, trash};
use crate::store::{digest, read_u64};
use crate::{Error, Result};

pub(super) fn generate_unique_short_invite(db: &Connection) -> Result<(String, String)> {
    for _ in 0..8 {
        let mut entropy = [0u8; 16];
        getrandom::fill(&mut entropy).map_err(|_| Error::Storage)?;
        let canonical = wire::short_invite_code_from_bytes(&entropy);
        let verifier = digest(canonical.as_bytes());
        let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM world_invites WHERE short_code_verifier=?1)", [&verifier], |r| r.get(0))?;
        if !exists {
            let formatted = wire::format_short_invite_code(&canonical).map_err(scene_error)?;
            return Ok((formatted, verifier));
        }
    }
    Err(Error::Storage)
}

pub(super) struct InviteRow {
    pub(super) canvas: String,
    invite: String,
    recipient: String,
    expires: u64,
    status: u8,
}

pub(super) fn resolve_invite_row(db: &Connection, code_or_token: &str) -> Result<Option<InviteRow>> {
    let trimmed = code_or_token.trim();
    if trimmed.is_empty() || code_or_token.len() > wire::MAX_INVITE_CODE_OR_TOKEN_BYTES || code_or_token.chars().any(char::is_control) {
        return Ok(None);
    }

    if let Ok(canonical) = wire::normalize_short_invite_code(trimmed) {
        let sc_verifier = digest(canonical.as_bytes());
        return Ok(db
            .query_row(
                "SELECT CAST(substr(CAST(canvas AS BLOB),1,33) AS TEXT),\
                        CAST(substr(CAST(id AS BLOB),1,33) AS TEXT),\
                        CAST(substr(CAST(recipient AS BLOB),1,33) AS TEXT),\
                        expires,status \
                 FROM world_invites WHERE short_code_verifier=?1",
                [sc_verifier],
                |r| Ok(InviteRow { canvas: r.get(0)?, invite: r.get(1)?, recipient: r.get(2)?, expires: read_u64(r, 3)?, status: r.get(4)? }),
            )
            .optional()?);
    }

    let mut parts = trimmed.split(':');
    let (Some(c_str), Some(i_str), Some(secret), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Ok(None);
    };
    let (Ok(canvas), Ok(invite_id), Ok(())) =
        (CanvasId::new(c_str), photocraft_scene::shared::OpId::new(i_str), photocraft_party::protocol::validate_secret(secret))
    else {
        return Ok(None);
    };
    let found: Option<(String, String, u64, u8)> = db
        .query_row(
            "SELECT CAST(substr(CAST(recipient AS BLOB),1,33) AS TEXT),\
                    CAST(substr(CAST(verifier AS BLOB),1,65) AS TEXT),\
                    expires,status \
             FROM world_invites WHERE canvas=?1 AND id=?2",
            params![canvas.as_str(), invite_id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, read_u64(r, 2)?, r.get(3)?)),
        )
        .optional()?;
    Ok(match found {
        Some((who, hash, expiry, status)) if hash == digest(secret.as_bytes()) => {
            Some(InviteRow { canvas: canvas.as_str().to_owned(), invite: invite_id.as_str().to_owned(), recipient: who, expires: expiry, status })
        }
        _ => None,
    })
}

pub(super) fn preview_invite(db: &Connection, profile: OwnerId, code_or_token: &str, now: u64) -> Result<Response> {
    let Some(row) = resolve_invite_row(db, code_or_token)? else {
        return denied();
    };
    if row.recipient != profile.as_str() || row.status != 0 || row.expires <= now {
        return denied();
    }
    let canvas = CanvasId::new(&row.canvas).map_err(|_| Error::Storage)?;
    let invite = photocraft_scene::shared::OpId::new(&row.invite).map_err(|_| Error::Storage)?;
    trash::require_live(db, canvas)?;

    let (owner_str, name): (String, String) = db.query_row(
        "SELECT CAST(substr(CAST(owner AS BLOB),1,33) AS TEXT),\
                CAST(substr(CAST(name AS BLOB),1,97) AS TEXT) \
         FROM worlds WHERE id=?1",
        [canvas.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    photocraft_scene::validate_name(&name).map_err(|_| Error::Storage)?;
    let owner_label = crate::identity::hosted::profile_label(db, &owner_str)?;
    let member_count: u32 = db.query_row("SELECT count(*) FROM world_members WHERE canvas=?1 AND active=1", [canvas.as_str()], |r| r.get(0))?;

    Ok(Response::InvitePreview { canvas, invite, name, owner_label, member_count, expires_at_ms: row.expires })
}

pub(super) fn accept_invite_by_code(db: &Connection, profile: OwnerId, code_or_token: &str, now: u64, limits: Limits) -> Result<Response> {
    let Some(row) = resolve_invite_row(db, code_or_token)? else {
        return denied();
    };
    let canvas = CanvasId::new(&row.canvas).map_err(|_| Error::Storage)?;
    let id = photocraft_scene::shared::OpId::new(&row.invite).map_err(|_| Error::Storage)?;
    trash::require_live(db, canvas)?;
    if row.recipient != profile.as_str() || row.expires <= now || !matches!(row.status, 0 | 1) {
        return denied();
    }
    if row.status == 1 {
        return Ok(Response::Canvas { info: summary(db, canvas, profile)? });
    }
    let count: u32 = db.query_row("SELECT count(*) FROM world_members WHERE canvas=?1 AND active=1", [canvas.as_str()], |r| r.get(0))?;
    if count >= limits.members_per_canvas {
        return Err(Domain::Limit("canvas members").into());
    }
    db.execute("INSERT INTO world_members VALUES(?1,?2,1,1) ON CONFLICT(canvas,profile) DO UPDATE SET active=1", params![canvas.as_str(), profile.as_str()])?;
    db.execute("UPDATE world_invites SET status=1 WHERE canvas=?1 AND id=?2", params![canvas.as_str(), id.as_str()])?;
    Ok(Response::Canvas { info: summary(db, canvas, profile)? })
}
