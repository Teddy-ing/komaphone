//! Per-profile canvas preferences (`reviewed_revision` monotonic-max and LWW `bookmarks`).
//! Stored strictly outside `world_events` and canonical `WorldState`.
use photocraft_scene::world_protocol::{self as wire, PrefBookmark, Response};
use photocraft_scene::{CanvasId, OwnerId};
use rusqlite::{Connection, OptionalExtension, params};

use super::{grant, scene_error, summary};
use crate::store::{read_u64, sql_int};
use crate::{Error, Result};

pub(super) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS profile_prefs (
    profile TEXT NOT NULL REFERENCES identity_profiles(profile),
    canvas TEXT NOT NULL REFERENCES worlds(id),
    reviewed_revision INTEGER NOT NULL DEFAULT 0 CHECK(reviewed_revision >= 0),
    bookmarks_json TEXT NOT NULL DEFAULT '[]',
    bookmarks_updated_ms INTEGER NOT NULL DEFAULT 0 CHECK(bookmarks_updated_ms >= 0),
    updated_ms INTEGER NOT NULL DEFAULT 0 CHECK(updated_ms >= 0),
    PRIMARY KEY (profile, canvas)
) STRICT;
";

struct StoredPrefs {
    reviewed_revision: u64,
    bookmarks: Vec<PrefBookmark>,
    bookmarks_updated_ms: u64,
}

fn load(db: &Connection, profile: OwnerId, canvas: CanvasId) -> Result<Option<StoredPrefs>> {
    let row: Option<(u64, String, u64)> = db
        .query_row(
            "SELECT reviewed_revision, CAST(substr(CAST(bookmarks_json AS BLOB), 1, ?3) AS TEXT), bookmarks_updated_ms \
             FROM profile_prefs WHERE profile=?1 AND canvas=?2",
            params![profile.as_str(), canvas.as_str(), (wire::MAX_PREF_BOOKMARKS_BYTES + 1) as i64],
            |r| Ok((read_u64(r, 0)?, r.get(1)?, read_u64(r, 2)?)),
        )
        .optional()?;
    let Some((reviewed_revision, bookmarks_json, bookmarks_updated_ms)) = row else {
        return Ok(None);
    };
    if bookmarks_json.len() > wire::MAX_PREF_BOOKMARKS_BYTES {
        return Err(Error::Storage);
    }
    let bookmarks: Vec<PrefBookmark> = serde_json::from_str(&bookmarks_json).map_err(|_| Error::Storage)?;
    wire::validate_pref_bookmarks(canvas, &bookmarks).map_err(|_| Error::Storage)?;
    Ok(Some(StoredPrefs { reviewed_revision, bookmarks, bookmarks_updated_ms }))
}

pub(super) fn get(db: &Connection, profile: OwnerId, canvas: CanvasId) -> Result<Response> {
    grant(db, canvas, profile)?;
    match load(db, profile, canvas)? {
        Some(stored) => Ok(Response::Prefs {
            canvas,
            reviewed_revision: stored.reviewed_revision,
            bookmarks: stored.bookmarks,
            bookmarks_updated_ms: stored.bookmarks_updated_ms,
        }),
        None => Ok(Response::Prefs { canvas, reviewed_revision: 0, bookmarks: Vec::new(), bookmarks_updated_ms: 0 }),
    }
}

pub(super) fn put(
    db: &Connection,
    profile: OwnerId,
    canvas: CanvasId,
    reviewed_revision: u64,
    bookmarks: Option<&[PrefBookmark]>,
    bookmarks_updated_ms: u64,
    now_ms: u64,
) -> Result<Response> {
    let info = summary(db, canvas, profile)?;
    if reviewed_revision > i64::MAX as u64 || bookmarks_updated_ms > i64::MAX as u64 {
        return Err(Error::Invalid("profile preferences bounds"));
    }
    if let Some(incoming) = bookmarks {
        wire::validate_pref_bookmarks(canvas, incoming).map_err(scene_error)?;
    }

    let existing = load(db, profile, canvas)?;
    let clamped_incoming = reviewed_revision.min(info.revision);
    let new_reviewed = existing.as_ref().map_or(0, |e| e.reviewed_revision).max(clamped_incoming);

    let (final_bookmarks, final_bm_updated_ms) = match (existing, bookmarks) {
        (Some(prev), None) => (prev.bookmarks, prev.bookmarks_updated_ms),
        (None, None) => (Vec::new(), 0),
        (Some(prev), Some(_)) if bookmarks_updated_ms < prev.bookmarks_updated_ms => (prev.bookmarks, prev.bookmarks_updated_ms),
        (_, Some(incoming)) => (incoming.to_vec(), bookmarks_updated_ms),
    };

    let bookmarks_json = serde_json::to_string(&final_bookmarks)?;
    if bookmarks_json.len() > wire::MAX_PREF_BOOKMARKS_BYTES {
        return Err(Error::Invalid("canvas bookmarks bytes"));
    }
    db.execute(
        "INSERT INTO profile_prefs(profile, canvas, reviewed_revision, bookmarks_json, bookmarks_updated_ms, updated_ms) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT(profile, canvas) DO UPDATE SET \
             reviewed_revision=excluded.reviewed_revision, \
             bookmarks_json=excluded.bookmarks_json, \
             bookmarks_updated_ms=excluded.bookmarks_updated_ms, \
             updated_ms=excluded.updated_ms",
        params![profile.as_str(), canvas.as_str(), sql_int(new_reviewed)?, bookmarks_json, sql_int(final_bm_updated_ms)?, sql_int(now_ms)?,],
    )?;

    Ok(Response::Prefs { canvas, reviewed_revision: new_reviewed, bookmarks: final_bookmarks, bookmarks_updated_ms: final_bm_updated_ms })
}

pub(super) fn verify(db: &Connection) -> Result<()> {
    let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='profile_prefs')", [], |r| r.get(0))?;
    if !exists {
        return Err(Error::Schema);
    }
    let orphans: u64 = db.query_row(
        "SELECT count(*) FROM profile_prefs pp \
         LEFT JOIN identity_profiles p ON p.profile=pp.profile \
         LEFT JOIN worlds w ON w.id=pp.canvas \
         WHERE p.profile IS NULL OR w.id IS NULL \
            OR typeof(pp.reviewed_revision)!='integer' OR pp.reviewed_revision<0 \
            OR typeof(pp.bookmarks_updated_ms)!='integer' OR pp.bookmarks_updated_ms<0 \
            OR typeof(pp.updated_ms)!='integer' OR pp.updated_ms<0 \
            OR typeof(pp.bookmarks_json)!='text'",
        [],
        |r| read_u64(r, 0),
    )?;
    if orphans != 0 {
        return Err(Error::Storage);
    }
    let mut stmt = db.prepare(
        "SELECT CAST(substr(CAST(profile AS BLOB),1,33) AS TEXT), \
                CAST(substr(CAST(canvas AS BLOB),1,33) AS TEXT), \
                CAST(substr(CAST(bookmarks_json AS BLOB),1,?1) AS TEXT) \
         FROM profile_prefs",
    )?;
    let mut rows = stmt.query([sql_int((wire::MAX_PREF_BOOKMARKS_BYTES + 1) as u64)?])?;
    while let Some(row) = rows.next()? {
        let profile_str: String = row.get(0)?;
        let canvas_str: String = row.get(1)?;
        let bookmarks_json: String = row.get(2)?;
        OwnerId::new(&profile_str).map_err(|_| Error::Storage)?;
        let canvas = CanvasId::new(&canvas_str).map_err(|_| Error::Storage)?;
        if bookmarks_json.len() > wire::MAX_PREF_BOOKMARKS_BYTES {
            return Err(Error::Storage);
        }
        let bookmarks: Vec<PrefBookmark> = serde_json::from_str(&bookmarks_json).map_err(|_| Error::Storage)?;
        wire::validate_pref_bookmarks(canvas, &bookmarks).map_err(|_| Error::Storage)?;
    }
    Ok(())
}
