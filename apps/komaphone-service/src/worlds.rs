//! Per-canvas membership and durable event authority. Uses the room service's single SQLite writer.
use photocraft_party::Error as Domain;
use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, WorldOp, WorldState};
use photocraft_scene::world_protocol::{self as wire, Action, CanvasSummary, Member, Request, Response};
use photocraft_scene::{CanvasId, OwnerId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::store::{digest, read_u64, sql_int};
use crate::{Error, Result, SaveStage, Store};

mod archive_import;
mod media;
mod patch;
mod prefs;
mod presence;
pub(crate) use presence::Presence;
mod restore;
mod storage_v6;
pub(crate) use storage_v6::{MAX_CHECKPOINT_BACKLOG, build_prepared_checkpoint_from_path, publish_prepared_checkpoint};
pub use storage_v6::{PendingCheckpointJob, PreparedCheckpoint};
mod stroke_copy;
mod trash;

const MAX_INVITE_FAILURES_PER_MINUTE: u32 = 10;
const MAX_INVITE_FAILURE_TRACKED: usize = 4096;

pub(crate) fn scan_pending_checkpoints(db: &Connection) -> Result<Vec<PendingCheckpointJob>> {
    storage_v6::scan_pending_checkpoints(db, MAX_CHECKPOINT_BACKLOG)
}

const MAX_STATE_BYTES: usize = 32 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = wire::MAX_REQUEST_BYTES + 1024;
const MAX_INVITE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Deployment bounds, distinct from party rosters and invited-versus-online capacity.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub canvases: u32,
    pub members_per_canvas: u32,
    pub invitations_per_canvas: u32,
    pub presence_connections: u32,
}
impl Default for Limits {
    fn default() -> Self {
        Self { canvases: 1024, members_per_canvas: 4096, invitations_per_canvas: 4096, presence_connections: 256 }
    }
}
impl Limits {
    pub(crate) fn validate(self) -> Result<()> {
        if !(1..=16384).contains(&self.canvases)
            || !(1..=65536).contains(&self.members_per_canvas)
            || !(1..=65536).contains(&self.invitations_per_canvas)
            || !(1..=4096).contains(&self.presence_connections)
        {
            return Err(Error::Invalid("canvas service limits"));
        }
        Ok(())
    }
}

pub(crate) fn initialize(db: &Connection, path: &std::path::Path, now_ms: u64) -> Result<()> {
    let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='world_schema')", [], |r| r.get(0))?;
    if exists {
        verify(db)?;
        let mut version: u32 = db.query_row("SELECT version FROM world_schema", [], |r| r.get(0))?;
        if version == 1 {
            let mut random = [0u8; 16];
            getrandom::fill(&mut random).map_err(|_| Error::Storage)?;
            let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
            let mut name = path.file_name().ok_or(Error::Invalid("canvas migration database path"))?.to_os_string();
            name.push(format!(".before-world-v2-{suffix}.sqlite3"));
            crate::backup::copy(db, &path.with_file_name(name))?;
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(
                "DROP TABLE world_schema; CREATE TABLE world_schema(version INTEGER NOT NULL CHECK(version=2)); INSERT INTO world_schema VALUES(2);",
            )?;
            tx.execute_batch(media::TABLES)?;
            verify(&tx)?;
            tx.commit()?;
            version = 2;
        }
        if version == 2 {
            trash::migrate(db, path)?;
            version = 3;
        }
        if version == 3 {
            archive_import::migrate(db, path)?;
            version = 4;
        }
        if version == 4 {
            migrate_v5(db, path)?;
            version = 5;
        }
        if version == 5 {
            storage_v6::migrate_v6(db, path)?;
            version = 6;
        }
        if version == 6 {
            migrate_v7(db, path, now_ms)?;
            version = 7;
        }
        if version == 7 {
            migrate_v8(db, path)?;
            version = 8;
        }
        if version == 8 {
            let user_ver: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if user_ver != 8 {
                db.pragma_update(None, "user_version", 8)?;
            }
        }
        return Ok(());
    }
    let partial: u32 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN ('worlds','world_members','world_invites','world_events','world_media_sources','world_blobs','world_trash','world_imports','world_import_assets','world_import_receipts','world_import_origins','world_meta','world_devices','world_strokes_idx','world_media_idx','world_tours_idx','world_checkpoints','profile_prefs','world_layers_state','world_object_layers','world_patches_idx','world_patch_staging','world_canvas_blobs')",
        [],
        |r| r.get(0),
    )?;
    if partial != 0 {
        return Err(Error::Schema);
    }
    let tx = db.unchecked_transaction()?;
    tx.execute_batch("CREATE TABLE world_schema(version INTEGER NOT NULL CHECK(version=8)); INSERT INTO world_schema VALUES(8);
        CREATE TABLE worlds(id TEXT PRIMARY KEY, owner TEXT NOT NULL REFERENCES identity_profiles(profile), name TEXT NOT NULL, initial_name TEXT NOT NULL, revision INTEGER NOT NULL, state BLOB NOT NULL, hash TEXT NOT NULL);
        CREATE TABLE world_members(canvas TEXT NOT NULL REFERENCES worlds(id), profile TEXT NOT NULL REFERENCES identity_profiles(profile), epoch INTEGER NOT NULL CHECK(epoch>0), active INTEGER NOT NULL CHECK(active IN (0,1)), PRIMARY KEY(canvas,profile));
        CREATE INDEX world_member_list ON world_members(profile,active,canvas);
        CREATE TABLE world_invites(canvas TEXT NOT NULL REFERENCES worlds(id), id TEXT NOT NULL, recipient TEXT NOT NULL, verifier TEXT NOT NULL, expires INTEGER NOT NULL, status INTEGER NOT NULL CHECK(status IN (0,1,2)), short_code_verifier TEXT, PRIMARY KEY(canvas,id));
        CREATE UNIQUE INDEX world_invites_short_code_idx ON world_invites(short_code_verifier) WHERE short_code_verifier IS NOT NULL;
        CREATE TABLE world_events(canvas TEXT NOT NULL REFERENCES worlds(id), revision INTEGER NOT NULL, id TEXT NOT NULL, body BLOB NOT NULL, hash TEXT NOT NULL, PRIMARY KEY(canvas,revision), UNIQUE(canvas,id));")?;
    tx.execute_batch(media::TABLES)?;
    tx.execute_batch(trash::TABLES)?;
    tx.execute_batch(archive_import::TABLES)?;
    tx.execute_batch(storage_v6::TABLES)?;
    tx.execute_batch("ALTER TABLE world_meta ADD COLUMN updated_ms INTEGER NOT NULL DEFAULT 0;")?;
    tx.execute_batch(prefs::TABLES)?;
    tx.execute_batch(patch::TABLES)?;
    tx.pragma_update(None, "user_version", 8)?;
    tx.commit()?;
    Ok(())
}

fn column_exists(db: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = db.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_v7(db: &Connection, path: &std::path::Path, now_ms: u64) -> Result<()> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let file_name = path.file_name().ok_or(Error::Invalid("canvas migration database path"))?;
    let mut name = file_name.to_os_string();
    name.push(format!(".before-schema7-{stamp}.sqlite3"));
    let mut backup_path = path.with_file_name(&name);
    if backup_path.try_exists()? {
        let mut random = [0u8; 4];
        getrandom::fill(&mut random).map_err(|_| Error::Storage)?;
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let mut alt = file_name.to_os_string();
        alt.push(format!(".before-schema7-{stamp}-{suffix}.sqlite3"));
        backup_path = path.with_file_name(alt);
    }
    crate::backup::copy(db, &backup_path)?;

    let tx = db.unchecked_transaction()?;
    tx.execute_batch(prefs::TABLES)?;
    if !column_exists(&tx, "world_invites", "short_code_verifier")? {
        tx.execute_batch("ALTER TABLE world_invites ADD COLUMN short_code_verifier TEXT;")?;
    }
    tx.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS world_invites_short_code_idx ON world_invites(short_code_verifier) WHERE short_code_verifier IS NOT NULL;",
    )?;
    if !column_exists(&tx, "world_meta", "updated_ms")? {
        tx.execute_batch("ALTER TABLE world_meta ADD COLUMN updated_ms INTEGER NOT NULL DEFAULT 0;")?;
    }
    tx.execute(
        "UPDATE world_meta SET updated_ms = COALESCE((SELECT CASE WHEN w.revision > 0 THEN ?1 ELSE 0 END FROM worlds w WHERE w.id = world_meta.canvas), 0) WHERE updated_ms = 0",
        params![sql_int(now_ms)?],
    )?;
    tx.execute_batch("DROP TABLE world_schema; CREATE TABLE world_schema(version INTEGER NOT NULL CHECK(version=7)); INSERT INTO world_schema VALUES(7);")?;
    tx.pragma_update(None, "user_version", 7)?;
    verify(&tx)?;
    tx.commit()?;
    Ok(())
}

fn migrate_v8(db: &Connection, path: &std::path::Path) -> Result<()> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let file_name = path.file_name().ok_or(Error::Invalid("canvas migration database path"))?;
    let mut name = file_name.to_os_string();
    name.push(format!(".before-schema8-{stamp}.sqlite3"));
    let mut backup_path = path.with_file_name(&name);
    if backup_path.try_exists()? {
        let mut random = [0u8; 4];
        getrandom::fill(&mut random).map_err(|_| Error::Storage)?;
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let mut alt = file_name.to_os_string();
        alt.push(format!(".before-schema8-{stamp}-{suffix}.sqlite3"));
        backup_path = path.with_file_name(alt);
    }
    crate::backup::copy(db, &backup_path)?;

    let tx = db.unchecked_transaction()?;
    // Widen `schema_ver` CHECK(1, 2) -> CHECK(1, 2, 3) on `world_meta` and `world_checkpoints`
    // while preserving every existing column and row bit-identically.
    tx.execute_batch(
        "CREATE TABLE world_meta_v8(
            canvas TEXT PRIMARY KEY REFERENCES worlds(id),
            schema_ver INTEGER NOT NULL CHECK(schema_ver IN (1, 2, 3)),
            metadata_revision INTEGER NOT NULL CHECK(metadata_revision >= 0),
            chain_hash TEXT NOT NULL,
            limits_json BLOB NOT NULL,
            stroke_count INTEGER NOT NULL CHECK(stroke_count >= 0),
            point_count INTEGER NOT NULL CHECK(point_count >= 0),
            media_count INTEGER NOT NULL CHECK(media_count >= 0),
            media_frame_count INTEGER NOT NULL CHECK(media_frame_count >= 0),
            tour_count INTEGER NOT NULL CHECK(tour_count >= 0),
            updated_ms INTEGER NOT NULL DEFAULT 0
        );
        INSERT INTO world_meta_v8(canvas,schema_ver,metadata_revision,chain_hash,limits_json,stroke_count,point_count,media_count,media_frame_count,tour_count,updated_ms)
            SELECT canvas,schema_ver,metadata_revision,chain_hash,limits_json,stroke_count,point_count,media_count,media_frame_count,tour_count,updated_ms FROM world_meta;
        DROP TABLE world_meta;
        ALTER TABLE world_meta_v8 RENAME TO world_meta;

        CREATE TABLE world_checkpoints_v8(
            canvas TEXT NOT NULL REFERENCES worlds(id),
            revision INTEGER NOT NULL CHECK(revision > 0),
            schema_ver INTEGER NOT NULL CHECK(schema_ver IN (1, 2, 3)),
            chain_hash TEXT NOT NULL,
            state_hash TEXT NOT NULL,
            compressed_sha256 TEXT NOT NULL,
            compressed_bytes INTEGER NOT NULL CHECK(compressed_bytes > 0),
            uncompressed_bytes INTEGER NOT NULL CHECK(uncompressed_bytes > 0),
            body_zlib BLOB NOT NULL,
            PRIMARY KEY(canvas, revision)
        );
        INSERT INTO world_checkpoints_v8(canvas,revision,schema_ver,chain_hash,state_hash,compressed_sha256,compressed_bytes,uncompressed_bytes,body_zlib)
            SELECT canvas,revision,schema_ver,chain_hash,state_hash,compressed_sha256,compressed_bytes,uncompressed_bytes,body_zlib FROM world_checkpoints;
        DROP TABLE world_checkpoints;
        ALTER TABLE world_checkpoints_v8 RENAME TO world_checkpoints;",
    )?;
    tx.execute_batch(patch::TABLES)?;
    tx.execute_batch("DROP TABLE world_schema; CREATE TABLE world_schema(version INTEGER NOT NULL CHECK(version=8)); INSERT INTO world_schema VALUES(8);")?;
    tx.pragma_update(None, "user_version", 8)?;
    verify(&tx)?;
    tx.commit()?;
    Ok(())
}

fn migrate_v5(db: &Connection, path: &std::path::Path) -> Result<()> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|_| Error::Storage)?;
    let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let mut name = path.file_name().ok_or(Error::Invalid("canvas migration path"))?.to_os_string();
    name.push(format!(".before-world-v5-{suffix}.sqlite3"));
    crate::backup::copy(db, &path.with_file_name(name))?;
    let tx = db.unchecked_transaction()?;
    tx.execute_batch("DROP TABLE world_schema; CREATE TABLE world_schema(version INTEGER NOT NULL CHECK(version=5)); INSERT INTO world_schema VALUES(5);")?;
    tx.pragma_update(None, "user_version", 5)?;
    verify(&tx)?;
    tx.commit()?;
    Ok(())
}

/// Backups and fresh restores validate both canonical checkpoints and the full accepted event stream.
pub(crate) fn verify(db: &Connection) -> Result<()> {
    let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='world_schema')", [], |r| r.get(0))?;
    if !exists {
        let partial: u32 = db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('worlds','world_members','world_invites','world_events','world_media_sources','world_blobs','world_trash','world_imports','world_import_assets','world_import_receipts','world_import_origins','world_meta','world_devices','world_strokes_idx','world_media_idx','world_tours_idx','world_checkpoints','profile_prefs','world_layers_state','world_object_layers','world_patches_idx','world_patch_staging','world_canvas_blobs')",
            [],
            |r| r.get(0),
        )?;
        return if partial == 0 { Ok(()) } else { Err(Error::Schema) };
    }
    let versions: Vec<u32> = db.prepare("SELECT version FROM world_schema LIMIT 2")?.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    if !matches!(versions.as_slice(), [1] | [2] | [3] | [4] | [5] | [6] | [7] | [8]) {
        return Err(Error::Schema);
    }
    let media_tables: u32 = db.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('world_media_sources','world_blobs')", [], |r| r.get(0))?;
    if (versions == [1] && media_tables != 0) || (versions != [1] && media_tables != 2) {
        return Err(Error::Schema);
    }
    if versions != [1] {
        media::verify(db)?;
    }
    let trash_tables: u32 = db.query_row("SELECT count(*) FROM sqlite_master WHERE name='world_trash'", [], |r| r.get(0))?;
    let has_trash = matches!(versions.as_slice(), [3] | [4] | [5] | [6] | [7] | [8]);
    if (has_trash && trash_tables != 1) || (!has_trash && trash_tables != 0) {
        return Err(Error::Schema);
    }
    if has_trash {
        trash::verify(db)?;
    }
    let import_tables: u32 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN ('world_imports','world_import_assets','world_import_receipts','world_import_origins')",
        [],
        |r| r.get(0),
    )?;
    let has_imports = matches!(versions.as_slice(), [4] | [5] | [6] | [7] | [8]);
    if (has_imports && import_tables != 4) || (!has_imports && import_tables != 0) {
        return Err(Error::Schema);
    }
    if has_imports {
        archive_import::verify(db)?;
    }
    let v6_tables: u32 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN ('world_meta','world_devices','world_strokes_idx','world_media_idx','world_tours_idx','world_checkpoints')",
        [],
        |r| r.get(0),
    )?;
    let is_v6_plus = matches!(versions.as_slice(), [6] | [7] | [8]);
    if (is_v6_plus && v6_tables != 6) || (!is_v6_plus && v6_tables != 0) {
        return Err(Error::Schema);
    }
    let v8_tables: u32 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN ('world_layers_state','world_object_layers','world_patches_idx','world_patch_staging','world_canvas_blobs')",
        [],
        |r| r.get(0),
    )?;
    let is_v8 = versions == [8];
    if (is_v8 && v8_tables != 5) || (!is_v8 && v8_tables != 0) {
        return Err(Error::Schema);
    }
    let invalid:u64=db.query_row("SELECT count(*) FROM world_members m LEFT JOIN worlds w ON w.id=m.canvas LEFT JOIN identity_profiles p ON p.profile=m.profile WHERE w.id IS NULL OR p.profile IS NULL OR typeof(m.epoch)!='integer' OR m.epoch<1 OR m.active NOT IN (0,1)",[],|r|read_u64(r,0))?;
    if invalid != 0 {
        return Err(Error::Storage);
    }
    let invalid_events: u64 = db.query_row(
        "SELECT count(*) FROM world_events e LEFT JOIN worlds w ON w.id=e.canvas WHERE w.id IS NULL OR typeof(e.revision)!='integer' OR e.revision<1",
        [],
        |r| read_u64(r, 0),
    )?;
    let invalid_invites: u64 = db.query_row("SELECT count(*) FROM world_invites i LEFT JOIN worlds w ON w.id=i.canvas WHERE w.id IS NULL OR i.status NOT IN (0,1,2) OR typeof(i.expires)!='integer' OR i.expires<1 OR length(CAST(i.id AS BLOB))!=32 OR i.id GLOB '*[^0-9a-f]*' OR instr(i.id,char(0))>0 OR length(CAST(i.recipient AS BLOB))!=32 OR i.recipient GLOB '*[^0-9a-f]*' OR instr(i.recipient,char(0))>0 OR length(CAST(i.verifier AS BLOB))!=64 OR i.verifier GLOB '*[^0-9a-f]*' OR instr(i.verifier,char(0))>0", [], |r| read_u64(r,0))?;
    let canvas_count: u64 = db.query_row("SELECT count(*) FROM worlds", [], |r| read_u64(r, 0))?;
    if invalid_events != 0 || invalid_invites != 0 || canvas_count > 16384 {
        return Err(Error::Storage);
    }
    if matches!(versions.as_slice(), [7] | [8]) {
        if !column_exists(db, "world_invites", "short_code_verifier")? || !column_exists(db, "world_meta", "updated_ms")? {
            return Err(Error::Schema);
        }
        let invalid_short_codes: u64 = db.query_row(
            "SELECT count(*) FROM world_invites WHERE short_code_verifier IS NOT NULL AND (typeof(short_code_verifier)!='text' OR length(CAST(short_code_verifier AS BLOB))!=64 OR short_code_verifier GLOB '*[^0-9a-f]*' OR instr(short_code_verifier,char(0))>0)",
            [],
            |r| read_u64(r, 0),
        )?;
        let invalid_updated: u64 =
            db.query_row("SELECT count(*) FROM world_meta WHERE typeof(updated_ms)!='integer' OR updated_ms<0", [], |r| read_u64(r, 0))?;
        if invalid_short_codes != 0 || invalid_updated != 0 {
            return Err(Error::Storage);
        }
        prefs::verify(db)?;
    }
    if is_v8 {
        patch::verify(db)?;
    }
    if is_v6_plus {
        return storage_v6::verify_v6(db, is_v8);
    }
    let mut stmt = db.prepare("SELECT CAST(substr(CAST(id AS BLOB),1,33) AS TEXT),CAST(substr(CAST(owner AS BLOB),1,33) AS TEXT),CAST(substr(CAST(name AS BLOB),1,97) AS TEXT),revision,CAST(substr(CAST(initial_name AS BLOB),1,97) AS TEXT) FROM worlds ORDER BY id")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let owner: String = row.get(1)?;
        let name: String = row.get(2)?;
        let revision: u64 = read_u64(row, 3)?;
        let initial_name: String = row.get(4)?;
        photocraft_scene::validate_name(&initial_name).map_err(|_| Error::Storage)?;
        let id = CanvasId::new(&id).map_err(|_| Error::Storage)?;
        let owner = OwnerId::new(&owner).map_err(|_| Error::Storage)?;
        let world = legacy_state(db, id)?;
        world.validate().map_err(|_| Error::Storage)?;
        if world.import_origin.as_ref().is_some_and(|origin| world.revision < origin.source_revision) {
            return Err(Error::Storage);
        }
        if has_imports && world.import_origin != archive_import::origin(db, id)? {
            return Err(Error::Storage);
        }
        if versions != [5] && world.schema != photocraft_scene::shared::SHARED_SCHEMA {
            return Err(Error::Schema);
        }
        if versions != [1] {
            media::verify_world(db, &world)?;
        } else if !world.media.is_empty() {
            return Err(Error::Storage);
        }
        if world.canvas != id
            || world.owner != owner
            || world.name != name
            || world.revision != revision
            || member_epoch(db, id, owner).is_err()
            || world.replay_to(0).map_err(|_| Error::Storage)?.name != initial_name
        {
            return Err(Error::Storage);
        }
        let mut events = db.prepare("SELECT substr(CAST(body AS BLOB),1,?2),CAST(substr(CAST(hash AS BLOB),1,65) AS TEXT),revision,CAST(substr(CAST(id AS BLOB),1,33) AS TEXT) FROM world_events WHERE canvas=?1 ORDER BY revision")?;
        let mut events = events.query(params![id.as_str(), (MAX_EVENT_BYTES + 1) as i64])?;
        let mut count = 0;
        while let Some(row) = events.next()? {
            let (event, _) = read_event(row, id)?;
            if world.receipt(event.op.id) != Some(&event) || event.revision != count + 1 {
                return Err(Error::Storage);
            }
            count += 1;
        }
        if count != revision {
            return Err(Error::Storage);
        }
    }
    Ok(())
}

fn denied<T>() -> Result<T> {
    Err(Domain::Unauthorized.into())
}
fn scene_error(error: impl std::fmt::Display) -> Error {
    // Remote data never supplies error strings containing bearer material.
    let _ = error;
    Domain::Conflict.into()
}
fn grant(db: &Connection, canvas: CanvasId, profile: OwnerId) -> Result<u64> {
    trash::require_live(db, canvas)?;
    member_epoch(db, canvas, profile)
}
fn member_epoch(db: &Connection, canvas: CanvasId, profile: OwnerId) -> Result<u64> {
    db.query_row("SELECT epoch FROM world_members WHERE canvas=?1 AND profile=?2 AND active=1", params![canvas.as_str(), profile.as_str()], |r| read_u64(r, 0))
        .optional()?
        .ok_or_else(|| Domain::Unauthorized.into())
}

fn summary(db: &Connection, canvas: CanvasId, profile: OwnerId) -> Result<CanvasSummary> {
    let epoch = grant(db, canvas, profile)?;
    let (owner, name, initial_name, revision, updated_ms): (String, String, String, u64, u64) = db.query_row(
        "SELECT CAST(substr(CAST(w.owner AS BLOB),1,33) AS TEXT),\
                CAST(substr(CAST(w.name AS BLOB),1,97) AS TEXT),\
                CAST(substr(CAST(w.initial_name AS BLOB),1,97) AS TEXT),\
                w.revision,\
                m.updated_ms \
         FROM worlds w JOIN world_meta m ON m.canvas=w.id WHERE w.id=?1",
        [canvas.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, read_u64(r, 3)?, read_u64(r, 4)?)),
    )?;
    photocraft_scene::validate_name(&name).map_err(|_| Error::Storage)?;
    photocraft_scene::validate_name(&initial_name).map_err(|_| Error::Storage)?;
    let import_origin = archive_import::origin(db, canvas)?;
    if import_origin.as_ref().is_some_and(|origin| revision < origin.source_revision) {
        return Err(Error::Storage);
    }
    Ok(CanvasSummary { canvas, owner: OwnerId::new(&owner).map_err(scene_error)?, name, initial_name, revision, epoch, import_origin, updated_ms })
}
fn require_owner(db: &Connection, canvas: CanvasId, profile: OwnerId) -> Result<CanvasSummary> {
    let info = summary(db, canvas, profile)?;
    if info.owner != profile {
        return denied();
    }
    Ok(info)
}
fn page(limit: u32) -> Result<u32> {
    if !(1..=wire::MAX_PAGE).contains(&limit) {
        return Err(Error::Invalid("canvas page size"));
    }
    Ok(limit)
}
fn legacy_state(db: &Connection, canvas: CanvasId) -> Result<WorldState> {
    let (body, hash): (Vec<u8>, String) = db.query_row(
        "SELECT substr(CAST(state AS BLOB),1,?2),CAST(substr(CAST(hash AS BLOB),1,65) AS TEXT) FROM worlds WHERE id=?1",
        params![canvas.as_str(), (MAX_STATE_BYTES + 1) as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if body.len() > MAX_STATE_BYTES || digest(&body) != hash {
        return Err(Error::Storage);
    }
    Ok(serde_json::from_slice(&body)?)
}

/// Callers cap both BLOB and text projections in SQL before reading this row.
fn read_event(row: &rusqlite::Row<'_>, canvas: CanvasId) -> Result<(AcceptedOp, usize)> {
    let raw: Vec<u8> = row.get(0)?;
    let hash: String = row.get(1)?;
    let revision = read_u64(row, 2)?;
    let id: String = row.get(3)?;
    let bytes = storage_v6::decode_event_body(&raw)?;
    if hash.len() != 64 || digest(&bytes) != hash {
        return Err(Error::Storage);
    }
    let event: AcceptedOp = serde_json::from_slice(&bytes)?;
    if event.revision != revision || event.op.id.as_str() != id || event.op.canvas != canvas {
        return Err(Error::Storage);
    }
    event.op.validate().map_err(|_| Error::Storage)?;
    Ok((event, bytes.len()))
}

impl Store {
    pub fn world_execute(&mut self, credential: &str, request: &Request, now: u64) -> Result<Response> {
        self.world_execute_observed(credential, request, now, self.options.world_limits, |_| {})
    }
    pub fn world_execute_observed(
        &mut self,
        credential: &str,
        request: &Request,
        now: u64,
        limits: Limits,
        mut observe: impl FnMut(SaveStage),
    ) -> Result<Response> {
        limits.validate()?;
        if request.version != wire::VERSION {
            return Err(Domain::Version(request.version).into());
        }
        if serde_json::to_vec(request)?.len() > wire::MAX_REQUEST_BYTES {
            return Err(Domain::Limit("canvas request").into());
        }
        let auth = self.identity_authenticate(credential, now).map_err(|error| match error {
            Error::Domain(Domain::Unauthorized) => Error::Session,
            other => other,
        })?;
        let profile = OwnerId::new(auth.profile.as_str()).map_err(scene_error)?;
        let device = DeviceId::new(auth.device.as_str()).map_err(scene_error)?;
        self.ws_hub.cache_authenticated_device(device, profile);
        if matches!(
            request.action,
            Action::Presence { .. } | Action::Peers { .. } | Action::PresenceOpen { .. } | Action::PresenceUpdate { .. } | Action::PresenceRead { .. }
        ) {
            let response = self.world_presence_request(profile, device, &request.action, now, limits)?;
            if serde_json::to_vec(&response)?.len() > wire::MAX_RESPONSE_BYTES {
                return Err(Domain::Limit("canvas presence response; reduce concurrent presence").into());
            }
            return Ok(response);
        }
        let is_invite_lookup = matches!(request.action, Action::PreviewInvite { .. } | Action::Accept { .. } | Action::AcceptCode { .. });
        let minute = now / 60_000;
        if is_invite_lookup {
            self.invite_failures.retain(|_, (old_min, _)| *old_min == minute);
            if self.invite_failures.get(&profile).is_some_and(|(m, count)| *m == minute && *count >= MAX_INVITE_FAILURES_PER_MINUTE) {
                return Err(Error::Busy);
            }
        }
        let pre_active = match &request.action {
            Action::Accept { canvas, .. } => {
                self.db
                    .query_row("SELECT active FROM world_members WHERE canvas=?1 AND profile=?2", params![canvas.as_str(), profile.as_str()], |r| {
                        r.get::<_, i64>(0)
                    })
                    .optional()?
                    .unwrap_or(0)
                    == 1
            }
            Action::AcceptCode { code_or_token } => {
                resolve_invite_row(&self.db, code_or_token)
                    .ok()
                    .flatten()
                    .and_then(|row| {
                        self.db
                            .query_row("SELECT active FROM world_members WHERE canvas=?1 AND profile=?2", params![row.canvas, profile.as_str()], |r| {
                                r.get::<_, i64>(0)
                            })
                            .optional()
                            .ok()
                            .flatten()
                    })
                    .unwrap_or(0)
                    == 1
            }
            _ => false,
        };
        let tx = self.db.transaction()?;
        let response = match dispatch(&tx, profile, device, &request.action, now, limits) {
            Ok(response) => response,
            Err(error) => {
                if is_invite_lookup && matches!(error, Error::Domain(Domain::Unauthorized) | Error::Invalid(_)) {
                    if !self.invite_failures.contains_key(&profile)
                        && self.invite_failures.len() >= MAX_INVITE_FAILURE_TRACKED
                        && let Some(evict) = self.invite_failures.keys().next().copied()
                    {
                        self.invite_failures.remove(&evict);
                    }
                    let entry = self.invite_failures.entry(profile).or_insert((minute, 0));
                    entry.1 = entry.1.saturating_add(1);
                }
                return Err(error);
            }
        };
        if serde_json::to_vec(&response)?.len() > wire::MAX_RESPONSE_BYTES {
            return Err(Domain::Limit("canvas response; use a smaller page").into());
        }
        let queued_ckpt = if let Response::Accepted { event } = &response
            && event.revision > 0
            && event.revision.is_multiple_of(storage_v6::CHECKPOINT_STRIDE)
        {
            storage_v6::pending_job_at_head(&tx, event.op.canvas, event.revision)?
        } else {
            None
        };
        let post_epoch = match &request.action {
            Action::Delete { canvas, .. } => {
                tx.query_row("SELECT owner_epoch FROM world_trash WHERE canvas=?1", [canvas.as_str()], |r| read_u64(r, 0)).optional()?
            }
            Action::Remove { canvas, member } => tx
                .query_row("SELECT epoch FROM world_members WHERE canvas=?1 AND profile=?2", params![canvas.as_str(), member.as_str()], |r| read_u64(r, 0))
                .optional()?,
            Action::Leave { canvas } => tx
                .query_row("SELECT epoch FROM world_members WHERE canvas=?1 AND profile=?2", params![canvas.as_str(), profile.as_str()], |r| read_u64(r, 0))
                .optional()?,
            _ => None,
        };
        tx.cache_flush()?;
        observe(SaveStage::BeforeCommit);
        tx.commit()?;
        observe(SaveStage::AfterCommit);
        if let Some(job) = queued_ckpt {
            self.queue_pending_checkpoint(job);
        }
        match &request.action {
            Action::Delete { canvas, .. } => {
                self.world_presence.remove_canvas(*canvas);
                self.pending_checkpoints.remove(canvas);
                self.ws_hub.invalidate_canvas(*canvas);
                self.ws_hub.kick_canvas_all(*canvas, post_epoch.unwrap_or(2));
            }
            Action::Remove { canvas, member } => {
                self.world_presence.remove_member(*canvas, *member);
                self.ws_hub.invalidate_canvas_member(*canvas, *member);
                self.ws_hub.kick_canvas_member(*canvas, *member, post_epoch.unwrap_or(1));
                self.ws_hub.notify_canvas_members_changed(*canvas);
            }
            Action::Leave { canvas } => {
                self.world_presence.remove_member(*canvas, profile);
                self.ws_hub.invalidate_canvas_member(*canvas, profile);
                self.ws_hub.kick_canvas_member(*canvas, profile, post_epoch.unwrap_or(1));
                self.ws_hub.notify_canvas_members_changed(*canvas);
            }
            Action::RestoreOriginal { .. } => {
                if let Response::Canvas { info } = &response {
                    self.ws_hub.invalidate_canvas(info.canvas);
                }
            }
            Action::Accept { .. } | Action::AcceptCode { .. } => {
                if let Response::Canvas { info } = &response {
                    self.ws_hub.cache_canvas_member_if_present(info.canvas, profile, info.epoch, info.revision);
                    if !pre_active {
                        self.ws_hub.notify_canvas_members_changed(info.canvas);
                    }
                }
            }
            Action::Create { .. } | Action::ImportCommit { .. } | Action::RestoreCopy { .. } => {
                if let Response::Canvas { info } = &response {
                    self.ws_hub.cache_canvas_new(info.canvas, profile, info.epoch, info.revision);
                }
            }
            _ => {}
        }
        if let Response::Accepted { event } = &response {
            self.world_presence.committed(&event.op);
            self.ws_hub.update_canvas_revision(event.op.canvas, event.revision);
            self.ws_hub.notify_canvas_revision(event.op.canvas, event.revision);
        }
        Ok(response)
    }
}

fn dispatch(db: &Transaction<'_>, profile: OwnerId, device: DeviceId, action: &Action, now: u64, limits: Limits) -> Result<Response> {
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
                storage_v6::touch_updated_ms(db, info.canvas, now)?;
                return Ok(Response::Canvas { info: summary(db, info.canvas, profile)? });
            }
            Ok(response)
        }
        Action::ImportCancel { id } => archive_import::cancel(db, profile, device, *id),
        Action::Trash { after, limit } => trash::list(db, profile, *after, *limit),
        Action::Delete { canvas, expected_epoch } => trash::delete(db, profile, *canvas, *expected_epoch, now),
        Action::RestoreOriginal { canvas, expected_epoch } => {
            let _ = trash::restore(db, profile, *canvas, *expected_epoch)?;
            storage_v6::touch_updated_ms(db, *canvas, now)?;
            Ok(Response::Canvas { info: summary(db, *canvas, profile)? })
        }
        Action::RestoreCopy { source_canvas, source_revision, source_hash, new_canvas } => {
            let existed: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM worlds WHERE id=?1)", [new_canvas.as_str()], |r| r.get(0))?;
            let response = restore::copy(db, profile, *source_canvas, *source_revision, *source_hash, *new_canvas, limits)?;
            if !existed && let Response::Canvas { info } = &response {
                storage_v6::touch_updated_ms(db, info.canvas, now)?;
                return Ok(Response::Canvas { info: summary(db, info.canvas, profile)? });
            }
            Ok(response)
        }
        Action::PrepareGameMedia { canvas, source } => media::prepare(db, profile, *canvas, source),
        Action::RemixGame { operation, room } => {
            let resp = media::remix_game(db, profile, device, operation, *room)?;
            if let Response::Accepted { ref event } = resp {
                storage_v6::touch_updated_ms(db, event.op.canvas, now)?;
            }
            Ok(resp)
        }
        Action::RemixCanvas { operation, source_canvas, source_media } => {
            let resp = media::remix_canvas(db, profile, device, operation, *source_canvas, *source_media)?;
            if let Response::Accepted { ref event } = resp {
                storage_v6::touch_updated_ms(db, event.op.canvas, now)?;
            }
            Ok(resp)
        }
        Action::RemixStroke { operation } => {
            let resp = stroke_copy::copy(db, profile, device, operation)?;
            if let Response::Accepted { ref event } = resp {
                storage_v6::touch_updated_ms(db, event.op.canvas, now)?;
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
            storage_v6::insert_world(db, &world)?;
            storage_v6::touch_updated_ms(db, *canvas, now)?;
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
            let epoch = grant(db, operation.canvas, profile)?;
            if operation.author != profile || operation.device != device || operation.authority_epoch != epoch {
                return denied();
            }
            if matches!(operation.action, Edit::PlaceMedia { .. } | Edit::CopyStroke { .. }) {
                return Err(Error::Invalid("copied artwork requires verified source authorization"));
            }
            if matches!(operation.action, Edit::Rename { .. }) {
                require_owner(db, operation.canvas, profile)?;
            }
            storage_v6::append_authorized_v6(db, operation, now)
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
        Action::CheckpointMeta { canvas } => storage_v6::checkpoint_meta(db, profile, *canvas),
        Action::CheckpointChunk { canvas, revision, compressed_sha256, offset, len } => {
            storage_v6::checkpoint_chunk(db, profile, *canvas, *revision, *compressed_sha256, *offset, *len)
        }
        Action::Presence { .. } | Action::Peers { .. } | Action::PresenceOpen { .. } | Action::PresenceUpdate { .. } | Action::PresenceRead { .. } => {
            Err(Error::Invalid("presence requires the live service channel"))
        }
    }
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
fn prior_receipt(db: &Connection, operation: &WorldOp) -> Result<Option<Response>> {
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

fn append_authorized(db: &Connection, operation: &WorldOp) -> Result<Response> {
    storage_v6::append_authorized_v6(db, operation, 0)
}

fn generate_unique_short_invite(db: &Connection) -> Result<(String, String)> {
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

struct InviteRow {
    canvas: String,
    invite: String,
    recipient: String,
    expires: u64,
    status: u8,
}

fn resolve_invite_row(db: &Connection, code_or_token: &str) -> Result<Option<InviteRow>> {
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

fn preview_invite(db: &Connection, profile: OwnerId, code_or_token: &str, now: u64) -> Result<Response> {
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

fn accept_invite_by_code(db: &Connection, profile: OwnerId, code_or_token: &str, now: u64, limits: Limits) -> Result<Response> {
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
