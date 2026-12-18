use std::collections::{BTreeMap, BTreeSet};

use photocraft_party::gallery::{GalleryBundle, GalleryContent, MAX_GALLERY_BYTES, MAX_GALLERY_MANIFEST_BYTES};
use photocraft_party::{AssetHash, AssetRef, AssignmentId, ProjectId};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::super::{DraftPreference, GalleryInfo, GalleryKind, MAX_GALLERY_ENTRIES, MAX_STORED_OBJECTS};
use super::{CHUNK_BYTES, MAX_GALLERY_NOTES_BYTES, MAX_METADATA_BYTES, StoredEntry, digest, invalid, json_bytes, sql, valid_timestamp};
use crate::{Error, Result};

pub(super) fn validate_info(info: &GalleryInfo) -> Result<()> {
    photocraft_party::validate_label(&info.title, 96, false).map_err(invalid)?;
    valid_timestamp(&info.created_at)?;
    valid_timestamp(&info.updated_at)?;
    if info.authors.len() > photocraft_party::MAX_PLAYERS
        || info.bytes > MAX_GALLERY_BYTES
        || info.imported_from == Some(info.id)
        || !(1..=24).contains(&info.fps)
        || info.source_projects.len() > 8
        || info.source_projects.windows(2).any(|pair| pair.first() >= pair.get(1))
        || (info.kind != GalleryKind::Project && !info.source_projects.is_empty())
        || (info.kind == GalleryKind::Project
            && !info.source_projects.is_empty()
            && (!info.source_projects.contains(&info.id) || info.imported_from.is_some_and(|source| !info.source_projects.contains(&source))))
    {
        return Err(invalid("metadata bounds"));
    }
    let mut authors = BTreeSet::new();
    for author in &info.authors {
        author.validate().map_err(invalid)?;
        if !authors.insert(author.id) {
            return Err(invalid("duplicate author"));
        }
    }
    Ok(())
}

pub(super) fn validate_preference(preference: &DraftPreference) -> Result<()> {
    if let Some(title) = &preference.title {
        photocraft_party::validate_label(title, 96, false).map_err(invalid)?;
    }
    if preference.fps.is_some_and(|fps| !(1..=24).contains(&fps)) {
        return Err(invalid("draft frame rate must be 1 through 24"));
    }
    Ok(())
}

pub(super) fn read_preferences(db: &Connection) -> Result<Vec<DraftPreference>> {
    let mut query =
        db.prepare("SELECT substr(id,1,33),substr(info,1,1025),substr(info_hash,1,65) FROM draft_preferences ORDER BY id LIMIT 1025").map_err(sql)?;
    let rows = query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, String>(2)?))).map_err(sql)?;
    let mut preferences = Vec::new();
    for row in rows {
        let (id, bytes, hash) = row.map_err(sql)?;
        if preferences.len() >= MAX_GALLERY_ENTRIES || bytes.len() > 1024 || digest(&bytes) != hash {
            return Err(Error::Corrupt("draft preference bounds or checksum".into()));
        }
        let preference: DraftPreference = serde_json::from_slice(&bytes).map_err(invalid)?;
        validate_preference(&preference)?;
        if preference.id.as_str() != id {
            return Err(Error::Corrupt("draft preference identity".into()));
        }
        preferences.push(preference);
    }
    Ok(preferences)
}

pub(super) fn write_preference(db: &Connection, preference: &DraftPreference) -> Result<()> {
    validate_preference(preference)?;
    let bytes = json_bytes(preference, 1024)?;
    db.execute(
        "INSERT INTO draft_preferences(id,info,info_hash) VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET info=excluded.info,info_hash=excluded.info_hash",
        params![preference.id.as_str(), bytes, digest(&bytes)],
    )
    .map_err(sql)?;
    Ok(())
}

fn read_notes(db: &Connection, id: ProjectId) -> Result<Vec<(AssignmentId, String)>> {
    let record: Option<(Vec<u8>, String)> = db
        .query_row(
            "SELECT substr(body,1,?2),substr(hash,1,65) FROM gallery_notes WHERE entry=?1",
            params![id.as_str(), (MAX_GALLERY_NOTES_BYTES + 1) as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql)?;
    let Some((bytes, hash)) = record else { return Ok(Vec::new()) };
    if bytes.len() > MAX_GALLERY_NOTES_BYTES || digest(&bytes) != hash {
        return Err(Error::Corrupt("gallery notes checksum".into()));
    }
    serde_json::from_slice(&bytes).map_err(invalid)
}

pub(super) fn write_notes(db: &Connection, id: ProjectId, notes: &[(AssignmentId, String)]) -> Result<()> {
    let bytes = json_bytes(&notes, MAX_GALLERY_NOTES_BYTES)?;
    db.execute(
        "INSERT INTO gallery_notes(entry,body,hash) VALUES(?1,?2,?3) ON CONFLICT(entry) DO UPDATE SET body=excluded.body,hash=excluded.hash",
        params![id.as_str(), bytes, digest(&bytes)],
    )
    .map_err(sql)?;
    Ok(())
}

/// Reopen every unique checkpoint before acknowledging an archive. Hash validity
/// alone does not prove compressed native documents are readable within budgets.
pub(super) fn validate_native(bundle: &GalleryBundle) -> Result<()> {
    bundle.validate().map_err(invalid)?;
    let mut native = BTreeSet::new();
    let mut replays = Vec::new();
    let mut game_mode = None;
    let mut expected_final_sizes = BTreeMap::new();
    match &bundle.manifest.content {
        GalleryContent::Project { checkpoint, replay, .. } => {
            native.insert(checkpoint.hash);
            if let Some(replay) = replay {
                replays.push((**replay).clone());
            }
        }
        GalleryContent::Game { room } => {
            game_mode = Some(room.mode);
            for entry in &room.reveal {
                if let photocraft_party::room::RevealedEntry::Artwork { checkpoint, replay, .. } = entry {
                    let extent = entry.resolved_extent(room.mode).map_err(invalid)?;
                    let size = photocraft_doc::Size { width: extent.width, height: extent.height };
                    if expected_final_sizes.insert(checkpoint.asset.hash, size).is_some_and(|prev| prev != size) {
                        return Err(invalid("conflicting game checkpoint dimensions"));
                    }
                    native.insert(checkpoint.asset.hash);
                    native.insert(replay.baseline.asset.hash);
                    if let Some(manifest) = replay.manifest {
                        let bytes = bundle.object(manifest).map_err(invalid)?;
                        let artifact: photocraft_party::replay_artifact::ReplayArtifact = serde_json::from_slice(bytes).map_err(invalid)?;
                        replays.push(artifact);
                    }
                }
            }
        }
    }
    let mut lookup = bundle.objects.iter().map(|(hash, bytes)| (*hash, bytes.as_slice())).collect::<BTreeMap<_, _>>();
    for replay in &replays {
        for step in &replay.steps {
            native.insert(step.checkpoint.asset.hash);
        }
        for pack in &replay.packs {
            let bytes = bundle.object(*pack).map_err(invalid)?;
            for (asset, bytes) in photocraft_party::replay_artifact::unpack_checkpoints(bytes).map_err(invalid)? {
                if let Some(existing) = lookup.insert(asset.hash, bytes)
                    && existing != bytes
                {
                    return Err(invalid("conflicting replay checkpoint"));
                }
            }
        }
    }
    let options = photocraft_format::LoadOptions {
        max_manifest_bytes: 8 * 1024 * 1024,
        max_blob_bytes: 64 * 1024 * 1024,
        max_total_bytes: 512 * 1024 * 1024,
        max_canvas_side: 8192,
        max_canvas_pixels: 16_777_216,
        ..photocraft_format::LoadOptions::default()
    };
    for hash in native {
        let bytes = lookup.get(&hash).ok_or_else(|| invalid("replay checkpoint is unavailable"))?;
        let document = photocraft_format::load_from_bytes_with(bytes, &options).map_err(|error| invalid(format!("unreadable native checkpoint: {error}")))?;
        if document.layer_count() > 4096 {
            return Err(invalid("native checkpoint exceeds 4096 layers"));
        }
        if let Some(mode) = game_mode {
            mode.validate_extent(photocraft_party::ImageExtent { width: document.size.width, height: document.size.height })
                .map_err(|_| invalid("game checkpoint dimensions do not match the assigned drawing"))?;
        }
        if expected_final_sizes.get(&hash).is_some_and(|expected| document.size != *expected) {
            return Err(invalid("game checkpoint dimensions do not match the assigned drawing"));
        }
    }
    Ok(())
}

pub(super) fn existing_entry(db: &Connection, id: ProjectId) -> Result<Option<StoredEntry>> {
    let row: Option<(Vec<u8>, String, Vec<u8>, String)> = db
        .query_row(
            "SELECT substr(manifest,1,?2),substr(manifest_hash,1,65),substr(info,1,16385),substr(info_hash,1,65) FROM entries WHERE id=?1",
            params![id.as_str(), (MAX_GALLERY_MANIFEST_BYTES + 1) as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sql)?;
    let Some((manifest, manifest_hash, info, info_hash)) = row else { return Ok(None) };
    if manifest.len() > MAX_GALLERY_MANIFEST_BYTES || info.len() > 16 * 1024 || digest(&manifest) != manifest_hash || digest(&info) != info_hash {
        return Err(Error::Corrupt("gallery manifest or metadata checksum".into()));
    }
    let mut entry = StoredEntry {
        manifest: serde_json::from_slice(&manifest).map_err(invalid)?,
        info: serde_json::from_slice(&info).map_err(invalid)?,
        notes: read_notes(db, id)?,
    };
    entry.validate()?;
    entry.hydrate_sources();
    if entry.manifest.id != id {
        return Err(Error::Corrupt("gallery entry identity".into()));
    }
    Ok(Some(entry))
}

pub(super) fn all_entries(db: &Connection) -> Result<Vec<StoredEntry>> {
    let mut query = db.prepare("SELECT substr(id,1,33) FROM entries ORDER BY id LIMIT ?1").map_err(sql)?;
    let rows = query.query_map([(MAX_GALLERY_ENTRIES + 1) as i64], |row| row.get::<_, String>(0)).map_err(sql)?;
    let mut result = Vec::new();
    let mut bytes = 0usize;
    for row in rows {
        if result.len() >= MAX_GALLERY_ENTRIES {
            return Err(invalid("gallery entry limit"));
        }
        let id = ProjectId::new(&row.map_err(sql)?).map_err(invalid)?;
        let entry = existing_entry(db, id)?.ok_or(Error::NotFound)?;
        bytes = bytes.saturating_add(json_bytes(&entry, MAX_METADATA_BYTES)?.len());
        // Metadata alone cannot consume the full archive's memory budget.
        if bytes > MAX_GALLERY_BYTES as usize {
            return Err(invalid("backup metadata exceeds 512 MiB; export projects individually"));
        }
        result.push(entry);
    }
    Ok(result)
}

pub(super) fn find_imported_copy(db: &Connection, source: &StoredEntry) -> Result<Option<GalleryInfo>> {
    let canonical = json_bytes(&source.manifest, MAX_GALLERY_MANIFEST_BYTES)?;
    let origin = source.info.imported_from.unwrap_or(source.manifest.id);
    let mut query = db.prepare("SELECT substr(id,1,33),substr(info,1,16385),substr(info_hash,1,65) FROM entries ORDER BY id LIMIT 1025").map_err(sql)?;
    let rows = query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, String>(2)?))).map_err(sql)?;
    for (index, row) in rows.enumerate() {
        if index >= MAX_GALLERY_ENTRIES {
            return Err(invalid("gallery entry limit"));
        }
        let (id, bytes, hash) = row.map_err(sql)?;
        if bytes.len() > 16 * 1024 || digest(&bytes) != hash {
            return Err(Error::Corrupt("gallery metadata checksum".into()));
        }
        let info: GalleryInfo = serde_json::from_slice(&bytes).map_err(invalid)?;
        validate_info(&info)?;
        if info.id.as_str() != id {
            return Err(Error::Corrupt("gallery entry identity".into()));
        }
        if info.imported_from == Some(origin) {
            let mut candidate = existing_entry(db, info.id)?.ok_or(Error::NotFound)?;
            candidate.manifest.id = source.manifest.id;
            if json_bytes(&candidate.manifest, MAX_GALLERY_MANIFEST_BYTES)? == canonical {
                return Ok(Some(candidate.info));
            }
        }
    }
    Ok(None)
}

pub(super) fn check_entry_capacity(db: &Connection, additional: usize) -> Result<()> {
    let count: u32 = db.query_row("SELECT count(*) FROM entries", [], |row| row.get(0)).map_err(sql)?;
    if u64::from(count).saturating_add(additional as u64) > MAX_GALLERY_ENTRIES as u64 {
        return Err(invalid("gallery entry limit reached; originals remain retained"));
    }
    Ok(())
}

pub(super) fn store_entry(db: &Connection, entry: &StoredEntry) -> Result<()> {
    entry.validate()?;
    let manifest = json_bytes(&entry.manifest, MAX_GALLERY_MANIFEST_BYTES)?;
    let info = json_bytes(&entry.info, 16 * 1024)?;
    db.execute(
        "INSERT INTO entries(id,manifest,manifest_hash,info,info_hash) VALUES(?1,?2,?3,?4,?5)",
        params![entry.manifest.id.as_str(), manifest, digest(&manifest), info, digest(&info)],
    )
    .map_err(sql)?;
    for asset in entry.manifest.required_assets().map_err(invalid)? {
        let bytes: Option<i64> = db.query_row("SELECT bytes FROM objects WHERE hash=?1", [asset.hash.as_str()], |row| row.get(0)).optional().map_err(sql)?;
        if bytes != Some(asset.bytes as i64) {
            return Err(invalid("missing or mismatched gallery dependency"));
        }
        db.execute("INSERT INTO refs(entry,hash) VALUES(?1,?2)", params![entry.manifest.id.as_str(), asset.hash.as_str()]).map_err(sql)?;
    }
    write_notes(db, entry.manifest.id, &entry.notes)?;
    Ok(())
}

pub(super) fn store_object(db: &Connection, asset: AssetRef, bytes: &[u8]) -> Result<()> {
    asset.validate().map_err(invalid)?;
    if bytes.len() as u64 != asset.bytes || digest(bytes) != asset.hash.as_str() {
        return Err(invalid("object checksum or length"));
    }
    let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM objects WHERE hash=?1)", [asset.hash.as_str()], |row| row.get(0)).map_err(sql)?;
    if exists {
        return verify_existing_object(db, asset, bytes);
    }
    let count: u32 = db.query_row("SELECT count(*) FROM objects", [], |row| row.get(0)).map_err(sql)?;
    if u64::from(count) >= MAX_STORED_OBJECTS as u64 {
        return Err(invalid("gallery object limit reached; originals remain retained"));
    }
    db.execute("INSERT INTO objects(hash,bytes) VALUES(?1,?2)", params![asset.hash.as_str(), asset.bytes as i64]).map_err(sql)?;
    let mut query = db.prepare("INSERT INTO chunks(hash,ordinal,data) VALUES(?1,?2,?3)").map_err(sql)?;
    for (index, chunk) in bytes.chunks(CHUNK_BYTES).enumerate() {
        query.execute(params![asset.hash.as_str(), index as i64, chunk]).map_err(sql)?;
    }
    Ok(())
}

pub(super) fn db_object_bytes(db: &Connection, hash: AssetHash) -> Result<Option<i64>> {
    db.query_row("SELECT bytes FROM objects WHERE hash=?1", [hash.as_str()], |row| row.get(0)).optional().map_err(sql)
}

pub(super) fn gc_unreferenced_objects(db: &Connection) -> Result<()> {
    db.execute_batch(
        "DELETE FROM chunks WHERE hash IN (
            SELECT hash FROM objects WHERE hash NOT IN (SELECT hash FROM refs)
         );
         DELETE FROM objects WHERE hash NOT IN (SELECT hash FROM refs);",
    )
    .map_err(sql)
}

pub(super) fn verify_existing_object(db: &Connection, asset: AssetRef, bytes: &[u8]) -> Result<()> {
    if read_object(db, asset)? != bytes {
        return Err(Error::Corrupt("existing gallery object differs from its checksum".into()));
    }
    Ok(())
}

pub(super) fn stream_object(db: &Connection, asset: AssetRef, mut consume: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    asset.validate().map_err(invalid)?;
    let actual: Option<i64> = db.query_row("SELECT bytes FROM objects WHERE hash=?1", [asset.hash.as_str()], |row| row.get(0)).optional().map_err(sql)?;
    if actual != Some(asset.bytes as i64) {
        return Err(Error::Corrupt("missing gallery object or invalid length".into()));
    }
    let mut query = db.prepare("SELECT ordinal,substr(data,1,65537) FROM chunks WHERE hash=?1 ORDER BY ordinal LIMIT 1025").map_err(sql)?;
    let rows = query.query_map([asset.hash.as_str()], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))).map_err(sql)?;
    let mut total = 0u64;
    let mut checksum = Sha256::new();
    for (count, row) in rows.enumerate() {
        let (ordinal, bytes) = row.map_err(sql)?;
        if ordinal != count as i64 || bytes.is_empty() || bytes.len() > CHUNK_BYTES || total.saturating_add(bytes.len() as u64) > asset.bytes {
            return Err(Error::Corrupt("gallery object chunks are missing or invalid".into()));
        }
        total += bytes.len() as u64;
        checksum.update(&bytes);
        consume(&bytes)?;
    }
    if total != asset.bytes || format!("{:x}", checksum.finalize()) != asset.hash.as_str() {
        return Err(Error::Corrupt("gallery object checksum".into()));
    }
    Ok(())
}

fn read_object(db: &Connection, asset: AssetRef) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream_object(db, asset, |chunk| {
        bytes.try_reserve(chunk.len()).map_err(|_| invalid("not enough memory to open gallery object"))?;
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(bytes)
}

pub(super) fn load_bundle(db: &Connection, id: ProjectId) -> Result<GalleryBundle> {
    let entry = existing_entry(db, id)?.ok_or(Error::NotFound)?;
    let mut objects = BTreeMap::new();
    let mut total = 0u64;
    for asset in entry.manifest.required_assets().map_err(invalid)? {
        total = total.saturating_add(asset.bytes);
        if total > MAX_GALLERY_BYTES {
            return Err(invalid("gallery bundle exceeds memory limit"));
        }
        objects.insert(asset.hash, read_object(db, asset)?);
    }
    let mut manifest = entry.manifest;
    manifest.title = entry.info.title;
    manifest.updated_at = entry.info.updated_at;
    manifest.fps = entry.info.fps;
    manifest.looping = entry.info.looping;
    manifest.notes = entry.notes;
    let bundle = GalleryBundle { manifest, objects };
    validate_native(&bundle)?;
    Ok(bundle)
}
