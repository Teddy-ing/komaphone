use photocraft_scene::{CanvasId, OwnerId};
use rusqlite::{Connection, params};

use super::{MAX_EVENT_BYTES, archive_import, legacy_state, media, member_epoch, patch, prefs, read_event, storage, trash};
use crate::store::{read_u64, sql_int};
use crate::{Error, Result};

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
            storage::migrate_v6(db, path)?;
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
    tx.execute_batch(storage::TABLES)?;
    tx.execute_batch("ALTER TABLE world_meta ADD COLUMN updated_ms INTEGER NOT NULL DEFAULT 0;")?;
    tx.execute_batch(prefs::TABLES)?;
    tx.execute_batch(patch::TABLES)?;
    tx.pragma_update(None, "user_version", 8)?;
    tx.commit()?;
    Ok(())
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
    if !photocraft_sqlite::column_exists(&tx, "world_invites", "short_code_verifier")? {
        tx.execute_batch("ALTER TABLE world_invites ADD COLUMN short_code_verifier TEXT;")?;
    }
    tx.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS world_invites_short_code_idx ON world_invites(short_code_verifier) WHERE short_code_verifier IS NOT NULL;",
    )?;
    if !photocraft_sqlite::column_exists(&tx, "world_meta", "updated_ms")? {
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
        if !photocraft_sqlite::column_exists(db, "world_invites", "short_code_verifier")? || !photocraft_sqlite::column_exists(db, "world_meta", "updated_ms")?
        {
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
        return storage::verify_v6(db, is_v8);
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
