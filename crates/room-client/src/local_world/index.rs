//! Metadata-only SQLite catalog (`index.sqlite3`) for unlimited per-canvas local storage.
//! Opened strictly via `photocraft_sqlite::open_and_harden_checked` (`HIC-04`) with NO size quota.
use crate::{Error, Result};
use photocraft_scene::{CanvasId, OwnerId, shared::ImportOrigin, world_protocol as wire};
use photocraft_sqlite::{read_u64, sql_int};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::Path;

const APPLICATION_ID: u32 = 0x4b4c_5749; // "KLWI"
const SCHEMA: u32 = 1;
const MAX_IMPORT_ORIGIN_BYTES: usize = 65_536;

const TABLES: &str = "
CREATE TABLE canvases(
    canvas TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    name TEXT NOT NULL,
    name_lower TEXT NOT NULL,
    initial_name TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 0),
    epoch INTEGER NOT NULL CHECK(epoch > 0),
    updated_ms INTEGER NOT NULL CHECK(updated_ms >= 0),
    import_origin_json BLOB
);
CREATE INDEX canvases_sort ON canvases(updated_ms DESC, name_lower ASC, canvas ASC);
CREATE TABLE trash(
    canvas TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    name TEXT NOT NULL,
    initial_name TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 0),
    owner_epoch INTEGER NOT NULL CHECK(owner_epoch > 0),
    updated_ms INTEGER NOT NULL CHECK(updated_ms >= 0),
    deleted_at_ms INTEGER NOT NULL CHECK(deleted_at_ms >= 0),
    import_origin_json BLOB
);
CREATE INDEX trash_sort ON trash(canvas ASC);
";

fn sql(err: rusqlite::Error) -> Error {
    Error::Storage(err.to_string())
}

fn sqlite_err(err: photocraft_sqlite::Error) -> Error {
    match err {
        photocraft_sqlite::Error::Sqlite(e) => sql(e),
        photocraft_sqlite::Error::Io(e) => Error::Storage(e.to_string()),
        photocraft_sqlite::Error::Durability(_) => Error::Storage("Required local catalog SQLite durability is unavailable".into()),
        photocraft_sqlite::Error::Corrupt(_) => Error::Storage("Local catalog SQLite integrity failed; preserve local-canvases data".into()),
        photocraft_sqlite::Error::QuotaExceeded => Error::Storage("Local catalog SQLite quota error".into()),
        photocraft_sqlite::Error::Invalid(msg) => Error::Invalid(msg.into()),
    }
}

fn integer(value: u64) -> Result<i64> {
    sql_int(value).map_err(|_| Error::Invalid("Local canvas revision, epoch, or timestamp overflow".into()))
}

fn encode_import_origin(origin: Option<&ImportOrigin>) -> Result<Option<Vec<u8>>> {
    let Some(origin) = origin else {
        return Ok(None);
    };
    let bytes = serde_json::to_vec(origin).map_err(|_| Error::Invalid("Cannot encode local canvas import origin".into()))?;
    if bytes.len() > MAX_IMPORT_ORIGIN_BYTES {
        return Err(Error::Invalid("Local canvas import origin exceeds size bound".into()));
    }
    Ok(Some(bytes))
}

fn decode_import_origin(canvas: CanvasId, owner: OwnerId, raw: Option<Vec<u8>>) -> Result<Option<Box<ImportOrigin>>> {
    let Some(bytes) = raw else {
        return Ok(None);
    };
    if bytes.len() > MAX_IMPORT_ORIGIN_BYTES {
        return Err(Error::Storage("Saved local canvas import origin exceeds size bound".into()));
    }
    let origin: ImportOrigin = serde_json::from_slice(&bytes).map_err(|_| Error::Storage("Saved local canvas import origin is invalid".into()))?;
    origin.validate(canvas, owner).map_err(|e| Error::Storage(e.to_string()))?;
    Ok(Some(Box::new(origin)))
}

struct RawCanvasRow {
    canvas: String,
    owner: String,
    name: String,
    initial_name: String,
    revision: u64,
    epoch: u64,
    updated_ms: u64,
    import_origin_raw: Option<Vec<u8>>,
}

fn parse_canvas_row(row: RawCanvasRow) -> Result<wire::CanvasSummary> {
    let canvas = CanvasId::new(&row.canvas).map_err(|_| Error::Storage("Invalid canvas id in local index".into()))?;
    let owner = OwnerId::new(&row.owner).map_err(|_| Error::Storage("Invalid owner id in local index".into()))?;
    photocraft_scene::validate_name(&row.name).map_err(|e| Error::Storage(e.to_string()))?;
    photocraft_scene::validate_name(&row.initial_name).map_err(|e| Error::Storage(e.to_string()))?;
    if row.epoch == 0 {
        return Err(Error::Storage("Invalid epoch in local index".into()));
    }
    let import_origin = decode_import_origin(canvas, owner, row.import_origin_raw)?;
    Ok(wire::CanvasSummary {
        canvas,
        owner,
        name: row.name,
        initial_name: row.initial_name,
        revision: row.revision,
        epoch: row.epoch,
        import_origin,
        updated_ms: row.updated_ms,
    })
}

pub(super) struct LocalIndex {
    db: Connection,
}

impl LocalIndex {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let (mut db, header) = photocraft_sqlite::open_and_harden_checked(path, true, None, sqlite_err, |header| {
            if (header.user_version != 0 && (header.user_version != SCHEMA || header.application_id != APPLICATION_ID))
                || (header.user_version == 0 && header.application_id != 0)
            {
                return Err(Error::Storage("Unsupported local-canvases index database; preserve local-canvases and upgrade".into()));
            }
            if header.user_version == 0 && header.all_table_count != 0 {
                return Err(Error::Storage("Existing index.sqlite3 is not a Komaphone local canvas catalog".into()));
            }
            Ok(())
        })?;
        // Intentionally NO `apply_quota`: local canvas catalog is uncapped (~200 bytes/canvas).
        photocraft_sqlite::quick_check(&db).map_err(sqlite_err)?;

        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        if header.user_version == 0 {
            tx.execute_batch(TABLES).map_err(sql)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID).map_err(sql)?;
            tx.pragma_update(None, "user_version", SCHEMA).map_err(sql)?;
        } else {
            let count: u32 =
                tx.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('canvases','trash')", [], |r| r.get(0)).map_err(sql)?;
            if count != 2 {
                return Err(Error::Storage("Local canvas catalog tables are missing; preserve local-canvases data".into()));
            }
        }
        tx.commit().map_err(sql)?;
        Ok(Self { db })
    }

    pub(super) fn exists_anywhere(&self, canvas: CanvasId) -> Result<bool> {
        let active: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM canvases WHERE canvas=?1)", [canvas.as_str()], |r| r.get(0)).map_err(sql)?;
        if active {
            return Ok(true);
        }
        self.db.query_row("SELECT EXISTS(SELECT 1 FROM trash WHERE canvas=?1)", [canvas.as_str()], |r| r.get(0)).map_err(sql)
    }

    pub(super) fn insert_canvas(&mut self, info: &wire::CanvasSummary) -> Result<()> {
        photocraft_scene::validate_name(&info.name).map_err(|e| Error::Invalid(e.to_string()))?;
        photocraft_scene::validate_name(&info.initial_name).map_err(|e| Error::Invalid(e.to_string()))?;
        if info.epoch == 0 {
            return Err(Error::Invalid("Local canvas epoch must be positive".into()));
        }
        let origin_json = encode_import_origin(info.import_origin.as_deref())?;
        let name_lower = info.name.to_ascii_lowercase();
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let active_dup: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM canvases WHERE canvas=?1)", [info.canvas.as_str()], |r| r.get(0)).map_err(sql)?;
        let trash_dup: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM trash WHERE canvas=?1)", [info.canvas.as_str()], |r| r.get(0)).map_err(sql)?;
        if active_dup || trash_dup {
            return Err(Error::Rejected { code: "conflict".into(), message: "A local canvas with that identity already exists".into() });
        }
        tx.execute(
            "INSERT INTO canvases(canvas,owner,name,name_lower,initial_name,revision,epoch,updated_ms,import_origin_json) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                info.canvas.as_str(),
                info.owner.as_str(),
                &info.name,
                &name_lower,
                &info.initial_name,
                integer(info.revision)?,
                integer(info.epoch)?,
                integer(info.updated_ms)?,
                origin_json,
            ],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    pub(super) fn get_canvas(&self, canvas: CanvasId) -> Result<Option<wire::CanvasSummary>> {
        let row: Option<RawCanvasRow> = self
            .db
            .query_row(
                "SELECT canvas,owner,name,initial_name,revision,epoch,updated_ms,\
                        CASE WHEN import_origin_json IS NULL THEN NULL ELSE substr(CAST(import_origin_json AS BLOB),1,?2) END \
                 FROM canvases WHERE canvas=?1",
                params![canvas.as_str(), (MAX_IMPORT_ORIGIN_BYTES + 1) as i64],
                |r| {
                    Ok(RawCanvasRow {
                        canvas: r.get(0)?,
                        owner: r.get(1)?,
                        name: r.get(2)?,
                        initial_name: r.get(3)?,
                        revision: read_u64(r, 4)?,
                        epoch: read_u64(r, 5)?,
                        updated_ms: read_u64(r, 6)?,
                        import_origin_raw: r.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(sql)?;
        row.map(parse_canvas_row).transpose()
    }

    pub(super) fn update_canvas_head(&mut self, canvas: CanvasId, name: &str, revision: u64, updated_ms: u64) -> Result<wire::CanvasSummary> {
        photocraft_scene::validate_name(name).map_err(|e| Error::Invalid(e.to_string()))?;
        let name_lower = name.to_ascii_lowercase();
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let updated = tx
            .execute(
                "UPDATE canvases SET name=?2,name_lower=?3,revision=?4,updated_ms=?5 WHERE canvas=?1",
                params![canvas.as_str(), name, &name_lower, integer(revision)?, integer(updated_ms)?],
            )
            .map_err(sql)?;
        if updated == 0 {
            return Err(Error::Invalid("Local canvas is no longer active".into()));
        }
        let row: RawCanvasRow = tx
            .query_row(
                "SELECT canvas,owner,name,initial_name,revision,epoch,updated_ms,\
                        CASE WHEN import_origin_json IS NULL THEN NULL ELSE substr(CAST(import_origin_json AS BLOB),1,?2) END \
                 FROM canvases WHERE canvas=?1",
                params![canvas.as_str(), (MAX_IMPORT_ORIGIN_BYTES + 1) as i64],
                |r| {
                    Ok(RawCanvasRow {
                        canvas: r.get(0)?,
                        owner: r.get(1)?,
                        name: r.get(2)?,
                        initial_name: r.get(3)?,
                        revision: read_u64(r, 4)?,
                        epoch: read_u64(r, 5)?,
                        updated_ms: read_u64(r, 6)?,
                        import_origin_raw: r.get(7)?,
                    })
                },
            )
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        parse_canvas_row(row)
    }

    /// Uncapped listing of all active local canvases ordered by `(updated_ms DESC, name_lower ASC, canvas ASC)`.
    pub(super) fn list_canvases(&self) -> Result<Vec<wire::CanvasSummary>> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT canvas,owner,name,initial_name,revision,epoch,updated_ms,\
                        CASE WHEN import_origin_json IS NULL THEN NULL ELSE substr(CAST(import_origin_json AS BLOB),1,?1) END \
                 FROM canvases ORDER BY updated_ms DESC, name_lower ASC, canvas ASC",
            )
            .map_err(sql)?;
        let rows = stmt
            .query_map([(MAX_IMPORT_ORIGIN_BYTES + 1) as i64], |r| {
                Ok(RawCanvasRow {
                    canvas: r.get(0)?,
                    owner: r.get(1)?,
                    name: r.get(2)?,
                    initial_name: r.get(3)?,
                    revision: read_u64(r, 4)?,
                    epoch: read_u64(r, 5)?,
                    updated_ms: read_u64(r, 6)?,
                    import_origin_raw: r.get(7)?,
                })
            })
            .map_err(sql)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(parse_canvas_row(row.map_err(sql)?)?);
        }
        Ok(out)
    }

    /// Uncapped listing of all trashed local canvases ordered by `canvas ASC`.
    pub(super) fn list_trash(&self) -> Result<Vec<wire::TrashedCanvas>> {
        let mut stmt = self.db.prepare("SELECT canvas,name,revision,deleted_at_ms,owner_epoch FROM trash ORDER BY canvas ASC").map_err(sql)?;
        let rows =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, read_u64(r, 2)?, read_u64(r, 3)?, read_u64(r, 4)?))).map_err(sql)?;
        let mut out = Vec::new();
        for row in rows {
            let (c, name, revision, deleted_at_ms, owner_epoch) = row.map_err(sql)?;
            let canvas = CanvasId::new(&c).map_err(|_| Error::Storage("Invalid trashed canvas id in local index".into()))?;
            photocraft_scene::validate_name(&name).map_err(|e| Error::Storage(e.to_string()))?;
            if owner_epoch == 0 {
                return Err(Error::Storage("Invalid owner epoch in local trash index".into()));
            }
            out.push(wire::TrashedCanvas { canvas, name, revision, deleted_at_ms, owner_epoch });
        }
        Ok(out)
    }

    pub(super) fn move_to_trash(&mut self, canvas: CanvasId, expected_epoch: u64, deleted_at_ms: u64) -> Result<wire::TrashedCanvas> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        type Raw = (String, String, String, u64, u64, u64, Option<Vec<u8>>);
        let row: Option<Raw> = tx
            .query_row(
                "SELECT owner,name,initial_name,revision,epoch,updated_ms,\
                        CASE WHEN import_origin_json IS NULL THEN NULL ELSE substr(CAST(import_origin_json AS BLOB),1,?2) END \
                 FROM canvases WHERE canvas=?1",
                params![canvas.as_str(), (MAX_IMPORT_ORIGIN_BYTES + 1) as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, read_u64(r, 3)?, read_u64(r, 4)?, read_u64(r, 5)?, r.get(6)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((owner, name, initial_name, revision, epoch, updated_ms, origin)) = row else {
            return Err(Error::Invalid("Local canvas not found".into()));
        };
        if epoch != expected_epoch {
            return Err(Error::Rejected { code: "conflict".into(), message: "Local canvas changed before moving to Trash; refresh and retry".into() });
        }
        let owner_epoch = epoch.checked_add(1).ok_or_else(|| Error::Invalid("Local canvas epoch exhausted".into()))?;
        tx.execute(
            "INSERT INTO trash(canvas,owner,name,initial_name,revision,owner_epoch,updated_ms,deleted_at_ms,import_origin_json) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                canvas.as_str(),
                &owner,
                &name,
                &initial_name,
                integer(revision)?,
                integer(owner_epoch)?,
                integer(updated_ms)?,
                integer(deleted_at_ms)?,
                origin,
            ],
        )
        .map_err(sql)?;
        tx.execute("DELETE FROM canvases WHERE canvas=?1", [canvas.as_str()]).map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(wire::TrashedCanvas { canvas, name, revision, deleted_at_ms, owner_epoch })
    }

    pub(super) fn restore_from_trash(&mut self, canvas: CanvasId, expected_epoch: u64, updated_ms: u64) -> Result<wire::CanvasSummary> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        type Raw = (String, String, String, u64, u64, Option<Vec<u8>>);
        let row: Option<Raw> = tx
            .query_row(
                "SELECT owner,name,initial_name,revision,owner_epoch,\
                        CASE WHEN import_origin_json IS NULL THEN NULL ELSE substr(CAST(import_origin_json AS BLOB),1,?2) END \
                 FROM trash WHERE canvas=?1",
                params![canvas.as_str(), (MAX_IMPORT_ORIGIN_BYTES + 1) as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, read_u64(r, 3)?, read_u64(r, 4)?, r.get(5)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((owner, name, initial_name, revision, owner_epoch, origin)) = row else {
            return Err(Error::Invalid("Trashed local canvas not found".into()));
        };
        if owner_epoch != expected_epoch {
            return Err(Error::Rejected { code: "conflict".into(), message: "Trashed canvas changed before restore; refresh Trash and retry".into() });
        }
        let next_epoch = owner_epoch.checked_add(1).ok_or_else(|| Error::Invalid("Local canvas epoch exhausted".into()))?;
        let name_lower = name.to_ascii_lowercase();
        let summary = parse_canvas_row(RawCanvasRow {
            canvas: canvas.as_str().to_owned(),
            owner: owner.clone(),
            name: name.clone(),
            initial_name: initial_name.clone(),
            revision,
            epoch: next_epoch,
            updated_ms,
            import_origin_raw: origin.clone(),
        })?;
        tx.execute(
            "INSERT INTO canvases(canvas,owner,name,name_lower,initial_name,revision,epoch,updated_ms,import_origin_json) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![canvas.as_str(), &owner, &name, &name_lower, &initial_name, integer(revision)?, integer(next_epoch)?, integer(updated_ms)?, origin,],
        )
        .map_err(sql)?;
        tx.execute("DELETE FROM trash WHERE canvas=?1", [canvas.as_str()]).map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(summary)
    }

    pub(super) fn ensure_trashed_not_active(&self, canvas: CanvasId) -> Result<()> {
        let active: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM canvases WHERE canvas=?1)", [canvas.as_str()], |r| r.get(0)).map_err(sql)?;
        if active {
            return Err(Error::Invalid("Move the local canvas to Trash before permanently deleting it".into()));
        }
        let trashed: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM trash WHERE canvas=?1)", [canvas.as_str()], |r| r.get(0)).map_err(sql)?;
        if !trashed {
            return Err(Error::Invalid("Trashed local canvas not found".into()));
        }
        Ok(())
    }

    pub(super) fn delete_trashed_row(&mut self, canvas: CanvasId) -> Result<()> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        tx.execute("DELETE FROM trash WHERE canvas=?1", [canvas.as_str()]).map_err(sql)?;
        tx.commit().map_err(sql)
    }
}
