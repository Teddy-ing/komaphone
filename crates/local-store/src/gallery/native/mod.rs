use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use photocraft_party::gallery::{GalleryBundle, GalleryContent, GalleryManifest, MAX_GALLERY_BYTES, MAX_GALLERY_MANIFEST_BYTES};
use photocraft_party::{AssetHash, AssetRef, AssignmentId, Mode, ProjectId};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::io::Write;

use super::{DraftPreference, GALLERY_STORE_SCHEMA, GalleryInfo, GalleryKind, MAX_GALLERY_ENTRIES};
use crate::{Error, Result, StoreOptions, Usage, fresh_project_id};

mod archive;
mod objects;

use archive::{ArchiveReader, atomic_write, open_archive, write_database};
pub use archive::{decode_archive, encode_archive, read_archive, write_archive};
use objects::{
    all_entries, check_entry_capacity, db_object_bytes, existing_entry, find_imported_copy, gc_unreferenced_objects, load_bundle, read_preferences,
    store_entry, store_object, validate_info, validate_native, verify_existing_object, write_notes, write_preference,
};

const APPLICATION_ID: u32 = 0x4b47414c;
pub(super) const CHUNK_BYTES: usize = 64 * 1024;
pub(super) const MAX_GALLERY_NOTES_BYTES: usize = 2 * 1024 * 1024;
pub(super) const MAX_METADATA_BYTES: usize = MAX_GALLERY_MANIFEST_BYTES + MAX_GALLERY_NOTES_BYTES + 128 * 1024;
pub(super) const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub(super) const ARCHIVE_MAGIC: &[u8; 8] = b"KOMAAR1\0";
pub(super) const BACKUP_MAGIC: &[u8; 8] = b"KOMABK1\0";
pub(super) const FOOTER: &[u8; 8] = b"KOMAEND1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GalleryStage {
    BeforeCommit,
    AfterCommit,
}

pub struct GalleryStore {
    db: Connection,
    options: StoreOptions,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredEntry {
    pub(super) manifest: GalleryManifest,
    pub(super) info: GalleryInfo,
    #[serde(default)]
    pub(super) notes: Vec<(AssignmentId, String)>,
}

pub(super) fn sql(error: rusqlite::Error) -> Error {
    match &error {
        rusqlite::Error::SqliteFailure(code, _) if code.extended_code & 0xff == 13 => Error::Full,
        _ => Error::Storage(format!("Gallery: {error}")),
    }
}
pub(super) fn invalid(error: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("Gallery: {error}"))
}
pub(super) fn io(error: impl std::fmt::Display) -> Error {
    Error::Storage(format!("Gallery archive: {error}"))
}
fn sqlite_err(error: photocraft_sqlite::Error) -> Error {
    match error {
        photocraft_sqlite::Error::Sqlite(err) => sql(err),
        photocraft_sqlite::Error::QuotaExceeded => Error::Full,
        photocraft_sqlite::Error::Io(err) => io(err),
        photocraft_sqlite::Error::Durability(_) => io("durable SQLite settings were not enabled"),
        photocraft_sqlite::Error::Corrupt(msg) => Error::Corrupt(msg),
        photocraft_sqlite::Error::Invalid(msg) => invalid(msg),
    }
}
pub(super) use photocraft_scene::sha256_hex as digest;
fn timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
pub(super) fn valid_timestamp(value: &str) -> Result<()> {
    chrono::DateTime::parse_from_rfc3339(value).map_err(|_| invalid("invalid calendar timestamp"))?;
    Ok(())
}
fn checked_manifest(manifest: &GalleryManifest) -> Result<()> {
    manifest.validate().map_err(invalid)?;
    valid_timestamp(&manifest.created_at)?;
    valid_timestamp(&manifest.updated_at)
}

pub(super) fn summary(manifest: &GalleryManifest) -> Result<GalleryInfo> {
    checked_manifest(manifest)?;
    let (kind, complete) = match &manifest.content {
        GalleryContent::Project { .. } => (GalleryKind::Project, true),
        GalleryContent::Game { room } => (
            match room.mode {
                Mode::Animation { .. } => GalleryKind::Animation,
                Mode::ExquisiteCorpse => GalleryKind::ExquisiteCorpse,
            },
            room.reveal.iter().all(|entry| matches!(entry, photocraft_party::room::RevealedEntry::Artwork { .. })),
        ),
    };
    let bytes = manifest.required_assets().map_err(invalid)?.iter().try_fold(0u64, |sum, asset| {
        sum.checked_add(asset.bytes).filter(|sum| *sum <= MAX_GALLERY_BYTES).ok_or_else(|| invalid("bundle bytes exceed limit"))
    })?;
    Ok(GalleryInfo {
        id: manifest.id,
        title: manifest.title.clone(),
        kind,
        authors: manifest.authors.clone(),
        complete,
        favorite: false,
        trashed: false,
        created_at: manifest.created_at.clone(),
        updated_at: manifest.updated_at.clone(),
        bytes,
        imported_from: None,
        game: manifest.game(),
        fps: manifest.fps,
        looping: manifest.looping,
        source_projects: source_projects(manifest, None),
    })
}

fn source_projects(manifest: &GalleryManifest, imported_from: Option<ProjectId>) -> Vec<ProjectId> {
    let mut sources = manifest.source_projects();
    if matches!(manifest.content, GalleryContent::Project { .. }) {
        sources.extend(imported_from);
    }
    sources.sort();
    sources.dedup();
    sources
}

impl StoredEntry {
    pub(super) fn hydrate_sources(&mut self) {
        self.info.source_projects = source_projects(&self.manifest, self.info.imported_from);
    }

    pub(super) fn validate(&self) -> Result<()> {
        let expected = summary(&self.manifest)?;
        validate_info(&self.info)?;
        let mut with_notes = self.manifest.clone();
        with_notes.notes = self.notes.clone();
        with_notes.validate().map_err(invalid)?;
        photocraft_party::validate_label(&self.info.title, 96, false).map_err(invalid)?;
        valid_timestamp(&self.info.updated_at)?;
        if self.info.id != expected.id
            || self.info.kind != expected.kind
            || self.info.authors != expected.authors
            || self.info.complete != expected.complete
            || self.info.created_at != expected.created_at
            || self.info.bytes != expected.bytes
            || self.info.game != expected.game
            || self.info.imported_from == Some(self.info.id)
            || (!self.info.source_projects.is_empty() && self.info.source_projects != source_projects(&self.manifest, self.info.imported_from))
        {
            return Err(invalid("metadata does not match its original"));
        }
        Ok(())
    }
}

pub(super) struct BoundedBytes {
    pub(super) bytes: Vec<u8>,
    pub(super) limit: usize,
}
impl Write for BoundedBytes {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(data.len()) > self.limit {
            return Err(std::io::Error::other("encoded record exceeds its limit"));
        }
        self.bytes.try_reserve(data.len()).map_err(|_| std::io::Error::other("not enough memory for gallery record"))?;
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
pub(super) fn json_bytes(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let mut writer = BoundedBytes { bytes: Vec::new(), limit };
    serde_json::to_writer(&mut writer, value).map_err(invalid)?;
    Ok(writer.bytes)
}

impl GalleryStore {
    pub fn open(path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        let path = path.as_ref();
        if !(64 * 1024..=MAX_ARCHIVE_BYTES).contains(&options.quota_bytes) {
            return Err(invalid("quota must be 64 KiB through 64 GiB"));
        }
        let (mut db, header) = photocraft_sqlite::open_and_harden_checked(path, false, None, sqlite_err, |header| {
            if header.user_version != 0 && header.user_version != GALLERY_STORE_SCHEMA {
                return Err(Error::Version(header.user_version));
            }
            if header.application_id != 0 && header.application_id != APPLICATION_ID {
                return Err(invalid("database belongs to another application; original preserved"));
            }
            if header.user_version == 0 && header.table_count != 0 {
                return Err(invalid("unversioned nonempty database; original preserved"));
            }
            Ok(())
        })?;
        photocraft_sqlite::apply_quota(&db, header.page_size, options.quota_bytes, true).map_err(sqlite_err)?;
        if header.user_version == 0 {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
            tx.execute_batch(
                "CREATE TABLE entries(id TEXT PRIMARY KEY, manifest BLOB NOT NULL, manifest_hash TEXT NOT NULL, info BLOB NOT NULL, info_hash TEXT NOT NULL);
                CREATE TABLE objects(hash TEXT PRIMARY KEY, bytes INTEGER NOT NULL);
                CREATE TABLE chunks(hash TEXT NOT NULL REFERENCES objects(hash), ordinal INTEGER NOT NULL, data BLOB NOT NULL, PRIMARY KEY(hash,ordinal));
                CREATE TABLE refs(entry TEXT NOT NULL REFERENCES entries(id), hash TEXT NOT NULL REFERENCES objects(hash), PRIMARY KEY(entry,hash));
                CREATE TABLE draft_preferences(id TEXT PRIMARY KEY, info BLOB NOT NULL, info_hash TEXT NOT NULL);",
            )
            .map_err(sql)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID).map_err(sql)?;
            tx.pragma_update(None, "user_version", GALLERY_STORE_SCHEMA).map_err(sql)?;
            tx.commit().map_err(sql)?;
        }
        // Additive schema-1 extension: earlier K4 development stores had no notes.
        // Missing note rows mean the viewer never explicitly downloaded notes.
        db.execute_batch("CREATE TABLE IF NOT EXISTS gallery_notes(entry TEXT PRIMARY KEY REFERENCES entries(id), body BLOB NOT NULL, hash TEXT NOT NULL)")
            .map_err(sql)?;
        Ok(Self { db, options })
    }

    pub fn usage(&self) -> Result<Usage> {
        Ok(Usage { stored_bytes: photocraft_sqlite::database_bytes(&self.db).map_err(sqlite_err)?, quota_bytes: self.options.quota_bytes })
    }

    pub fn list(&self, include_trash: bool) -> Result<Vec<GalleryInfo>> {
        let mut query = self.db.prepare("SELECT substr(id,1,33),substr(info,1,16385),substr(info_hash,1,65) FROM entries ORDER BY id LIMIT ?1").map_err(sql)?;
        let rows = query
            .query_map([(MAX_GALLERY_ENTRIES + 1) as i64], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, String>(2)?)))
            .map_err(sql)?;
        let mut result = Vec::new();
        let mut count = 0usize;
        for row in rows {
            count += 1;
            if count > MAX_GALLERY_ENTRIES {
                return Err(invalid("gallery entry limit exceeded"));
            }
            let (id, bytes, hash) = row.map_err(sql)?;
            if bytes.len() > 16 * 1024 || digest(&bytes) != hash {
                return Err(Error::Corrupt("gallery metadata checksum".into()));
            }
            let mut info: GalleryInfo = serde_json::from_slice(&bytes).map_err(invalid)?;
            validate_info(&info)?;
            if info.id.as_str() != id {
                return Err(Error::Corrupt("gallery entry identity".into()));
            }
            if info.kind == GalleryKind::Project && info.source_projects.is_empty() {
                // Older K4 metadata predates the source cache. Read only its
                // bounded manifest/notes, never artwork blobs, to restore it.
                info = existing_entry(&self.db, info.id)?.ok_or(Error::NotFound)?.info;
            }
            if include_trash || !info.trashed {
                result.push(info);
            }
        }
        result.sort_by(|left, right| {
            chrono::DateTime::parse_from_rfc3339(&right.updated_at)
                .ok()
                .cmp(&chrono::DateTime::parse_from_rfc3339(&left.updated_at).ok())
                .then(left.id.cmp(&right.id))
        });
        Ok(result)
    }

    pub fn insert(&mut self, bundle: &GalleryBundle) -> Result<GalleryInfo> {
        self.insert_observed(bundle, |_| {})
    }

    /// Explicitly save or update a user-authored solo project in the permanent Saved gallery.
    /// Immutable Game entries can never be overwritten through this path.
    pub fn save_project(&mut self, bundle: &GalleryBundle, explicit_title: Option<&str>) -> Result<GalleryInfo> {
        if !matches!(bundle.manifest.content, GalleryContent::Project { .. }) {
            return Err(invalid("only drawings/projects can be updated via save_project"));
        }
        if let Some(title) = explicit_title {
            photocraft_party::validate_label(title, 96, false).map_err(invalid)?;
        }
        validate_native(bundle)?;
        let now = timestamp();
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let (entry, replaced) = if let Some(existing) = existing_entry(&tx, bundle.manifest.id)? {
            if existing.info.kind != GalleryKind::Project {
                return Err(Error::Conflict);
            }
            let mut manifest = bundle.manifest.clone();
            manifest.notes.clear();
            manifest.created_at = existing.manifest.created_at.clone();
            manifest.updated_at = now.clone();
            manifest.title = explicit_title.map(str::to_owned).unwrap_or_else(|| existing.info.title.clone());
            manifest.fps = existing.info.fps;
            manifest.looping = existing.info.looping;
            let mut info = summary(&manifest)?;
            info.favorite = existing.info.favorite;
            info.trashed = false;
            info.imported_from = existing.info.imported_from;
            info.source_projects = source_projects(&manifest, info.imported_from);
            (StoredEntry { manifest, info, notes: Vec::new() }, true)
        } else {
            check_entry_capacity(&tx, 1)?;
            let mut manifest = bundle.manifest.clone();
            manifest.notes.clear();
            if let Some(title) = explicit_title {
                manifest.title = title.into();
            }
            manifest.updated_at = now.clone();
            let info = summary(&manifest)?;
            (StoredEntry { manifest, info, notes: Vec::new() }, false)
        };
        entry.validate()?;
        for (hash, bytes) in &bundle.objects {
            store_object(&tx, AssetRef { hash: *hash, bytes: bytes.len() as u64 }, bytes)?;
        }
        if replaced {
            let manifest_bytes = json_bytes(&entry.manifest, MAX_GALLERY_MANIFEST_BYTES)?;
            let info_bytes = json_bytes(&entry.info, 16 * 1024)?;
            tx.execute(
                "UPDATE entries SET manifest=?1,manifest_hash=?2,info=?3,info_hash=?4 WHERE id=?5",
                params![manifest_bytes, digest(&manifest_bytes), info_bytes, digest(&info_bytes), entry.manifest.id.as_str()],
            )
            .map_err(sql)?;
            tx.execute("DELETE FROM refs WHERE entry=?1", [entry.manifest.id.as_str()]).map_err(sql)?;
            for asset in entry.manifest.required_assets().map_err(invalid)? {
                let bytes: Option<i64> = db_object_bytes(&tx, asset.hash)?;
                if bytes != Some(asset.bytes as i64) {
                    return Err(invalid("missing or mismatched gallery dependency"));
                }
                tx.execute("INSERT INTO refs(entry,hash) VALUES(?1,?2)", params![entry.manifest.id.as_str(), asset.hash.as_str()]).map_err(sql)?;
            }
            gc_unreferenced_objects(&tx)?;
        } else {
            store_entry(&tx, &entry)?;
        }
        tx.commit().map_err(sql)?;
        if replaced {
            let _ = self.db.execute_batch("VACUUM;");
        }
        Ok(entry.info)
    }

    /// Permanently delete a single gallery entry that has already been moved to Trash.
    /// Preserves objects still referenced by other entries (e.g. remixes or siblings).
    pub fn delete_entry(&mut self, id: ProjectId) -> Result<bool> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let Some(existing) = existing_entry(&tx, id)? else {
            return Ok(false);
        };
        if !existing.info.trashed {
            return Err(invalid("move this item to Trash before deleting it permanently"));
        }
        tx.execute("DELETE FROM gallery_notes WHERE entry=?1", [id.as_str()]).map_err(sql)?;
        tx.execute("DELETE FROM refs WHERE entry=?1", [id.as_str()]).map_err(sql)?;
        let removed = tx.execute("DELETE FROM entries WHERE id=?1", [id.as_str()]).map_err(sql)? > 0;
        if removed {
            gc_unreferenced_objects(&tx)?;
        }
        tx.commit().map_err(sql)?;
        if removed {
            let _ = self.db.execute_batch("VACUUM;");
        }
        Ok(removed)
    }

    /// Permanently delete all currently trashed entries and reclaim unreferenced objects.
    pub fn delete_trashed_entries(&mut self) -> Result<Vec<ProjectId>> {
        let trashed: Vec<ProjectId> = self.list(true)?.into_iter().filter(|info| info.trashed).map(|info| info.id).collect();
        if trashed.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let mut deleted = Vec::new();
        for id in trashed {
            let Some(existing) = existing_entry(&tx, id)? else { continue };
            if !existing.info.trashed {
                continue;
            }
            tx.execute("DELETE FROM gallery_notes WHERE entry=?1", [id.as_str()]).map_err(sql)?;
            tx.execute("DELETE FROM refs WHERE entry=?1", [id.as_str()]).map_err(sql)?;
            if tx.execute("DELETE FROM entries WHERE id=?1", [id.as_str()]).map_err(sql)? > 0 {
                deleted.push(id);
            }
        }
        if !deleted.is_empty() {
            gc_unreferenced_objects(&tx)?;
        }
        tx.commit().map_err(sql)?;
        if !deleted.is_empty() {
            let _ = self.db.execute_batch("VACUUM;");
        }
        Ok(deleted)
    }

    /// Remove any draft preference row once a draft has been permanently deleted or promoted.
    pub fn remove_draft_preference(&mut self, id: ProjectId) -> Result<()> {
        self.remove_draft_preferences(&[id])
    }

    pub fn remove_draft_preferences(&mut self, ids: &[ProjectId]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        for id in ids {
            tx.execute("DELETE FROM draft_preferences WHERE id=?1", [id.as_str()]).map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    /// Assignment draft IDs whose submitted artwork is already durably preserved inside
    /// a non-trashed Completed game in `gallery.sqlite3`.
    pub fn covered_game_projects(&self) -> Result<BTreeSet<ProjectId>> {
        let mut covered = BTreeSet::new();
        for info in self.list(false)? {
            if info.kind == GalleryKind::Project {
                continue;
            }
            let Some(entry) = existing_entry(&self.db, info.id)? else { continue };
            if let GalleryContent::Game { room } = entry.manifest.content {
                for reveal in room.reveal {
                    if let photocraft_party::room::RevealedEntry::Artwork { assignment, .. } = reveal {
                        covered.insert(assignment.project);
                    }
                }
            }
        }
        Ok(covered)
    }

    /// Final `.pcraft` checkpoint hashes for non-trashed Saved projects in `gallery.sqlite3`,
    /// read from metadata only (never decoding artwork blobs).
    pub fn saved_project_checkpoints(&self) -> Result<BTreeMap<ProjectId, AssetHash>> {
        let mut result = BTreeMap::new();
        for info in self.list(false)? {
            if info.kind != GalleryKind::Project {
                continue;
            }
            let Some(entry) = existing_entry(&self.db, info.id)? else { continue };
            if let GalleryContent::Project { checkpoint, .. } = entry.manifest.content {
                result.insert(info.id, checkpoint.hash);
            }
        }
        Ok(result)
    }

    pub fn insert_observed(&mut self, bundle: &GalleryBundle, mut observe: impl FnMut(GalleryStage)) -> Result<GalleryInfo> {
        validate_native(bundle)?;
        let mut entry = StoredEntry { manifest: bundle.manifest.clone(), info: summary(&bundle.manifest)?, notes: bundle.manifest.notes.clone() };
        entry.manifest.notes.clear();
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        if let Some(existing) = existing_entry(&tx, entry.manifest.id)? {
            if json_bytes(&existing.manifest, MAX_GALLERY_MANIFEST_BYTES)? != json_bytes(&entry.manifest, MAX_GALLERY_MANIFEST_BYTES)? {
                return Err(Error::Conflict);
            }
            // A successful retry never hides a corrupted original.
            load_bundle(&tx, entry.manifest.id)?.validate().map_err(invalid)?;
            return Ok(existing.info);
        }
        check_entry_capacity(&tx, 1)?;
        for (hash, bytes) in &bundle.objects {
            store_object(&tx, AssetRef { hash: *hash, bytes: bytes.len() as u64 }, bytes)?;
        }
        store_entry(&tx, &entry)?;
        observe(GalleryStage::BeforeCommit);
        tx.commit().map_err(sql)?;
        observe(GalleryStage::AfterCommit);
        Ok(entry.info)
    }

    pub fn load(&self, id: ProjectId) -> Result<GalleryBundle> {
        load_bundle(&self.db, id)
    }

    pub fn draft_preferences(&self) -> Result<Vec<DraftPreference>> {
        read_preferences(&self.db)
    }

    pub fn update_draft(&mut self, id: ProjectId, title: Option<&str>, favorite: Option<bool>, trashed: Option<bool>) -> Result<()> {
        if let Some(title) = title {
            photocraft_party::validate_label(title, 96, false).map_err(invalid)?;
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let preferences = read_preferences(&tx)?;
        let mut preference = preferences.iter().find(|preference| preference.id == id).cloned().unwrap_or(DraftPreference {
            id,
            title: None,
            favorite: false,
            trashed: false,
            fps: None,
            looping: None,
        });
        if preferences.len() >= MAX_GALLERY_ENTRIES && !preferences.iter().any(|preference| preference.id == id) {
            return Err(invalid("draft preference limit reached"));
        }
        if let Some(title) = title {
            preference.title = Some(title.into());
        }
        if let Some(favorite) = favorite {
            preference.favorite = favorite;
        }
        if let Some(trashed) = trashed {
            preference.trashed = trashed;
        }
        write_preference(&tx, &preference)?;
        tx.commit().map_err(sql)
    }

    pub fn update(&mut self, id: ProjectId, title: Option<&str>, favorite: Option<bool>, trashed: Option<bool>) -> Result<GalleryInfo> {
        if let Some(title) = title {
            photocraft_party::validate_label(title, 96, false).map_err(invalid)?;
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let mut entry = existing_entry(&tx, id)?.ok_or(Error::NotFound)?;
        if let Some(title) = title {
            entry.info.title = title.into();
        }
        if let Some(favorite) = favorite {
            entry.info.favorite = favorite;
        }
        if let Some(trashed) = trashed {
            entry.info.trashed = trashed;
        }
        entry.info.updated_at = timestamp();
        entry.validate()?;
        let bytes = json_bytes(&entry.info, 16 * 1024)?;
        tx.execute("UPDATE entries SET info=?1,info_hash=?2 WHERE id=?3", params![bytes, digest(&bytes), id.as_str()]).map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(entry.info)
    }

    pub fn set_draft_playback(&mut self, id: ProjectId, fps: u8, looping: bool) -> Result<()> {
        if !(1..=24).contains(&fps) {
            return Err(invalid("frame rate must be 1 through 24"));
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let preferences = read_preferences(&tx)?;
        let mut preference = preferences.iter().find(|preference| preference.id == id).cloned().unwrap_or(DraftPreference {
            id,
            title: None,
            favorite: false,
            trashed: false,
            fps: None,
            looping: None,
        });
        if preferences.len() >= MAX_GALLERY_ENTRIES && !preferences.iter().any(|preference| preference.id == id) {
            return Err(invalid("draft preference limit reached"));
        }
        preference.fps = Some(fps);
        preference.looping = Some(looping);
        write_preference(&tx, &preference)?;
        tx.commit().map_err(sql)
    }

    pub fn set_playback(&mut self, id: ProjectId, fps: u8, looping: bool) -> Result<GalleryInfo> {
        if !(1..=24).contains(&fps) {
            return Err(invalid("frame rate must be 1 through 24"));
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let mut entry = existing_entry(&tx, id)?.ok_or(Error::NotFound)?;
        entry.info.fps = fps;
        entry.info.looping = looping;
        entry.info.updated_at = timestamp();
        entry.validate()?;
        let bytes = json_bytes(&entry.info, 16 * 1024)?;
        tx.execute("UPDATE entries SET info=?1,info_hash=?2 WHERE id=?3", params![bytes, digest(&bytes), id.as_str()]).map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(entry.info)
    }

    pub fn set_notes(&mut self, id: ProjectId, notes: &[(AssignmentId, String)]) -> Result<()> {
        if notes.len() > photocraft_party::MAX_ASSIGNMENTS {
            return Err(invalid("too many handoff notes"));
        }
        for (_, note) in notes {
            photocraft_party::validate_label(note, photocraft_party::MAX_NOTE_BYTES, true).map_err(invalid)?;
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let mut entry = existing_entry(&tx, id)?.ok_or(Error::NotFound)?;
        entry.notes = notes.to_vec();
        entry.validate()?;
        write_notes(&tx, id, &entry.notes)?;
        tx.commit().map_err(sql)
    }

    pub fn export_archive(&mut self, id: ProjectId, path: impl AsRef<Path>) -> Result<()> {
        let tx = self.db.transaction().map_err(sql)?;
        let entry = existing_entry(&tx, id)?.ok_or(Error::NotFound)?;
        // Validate all replay dependencies before producing a portable result.
        load_bundle(&tx, id)?;
        atomic_write(path.as_ref(), |file| write_database(&tx, file, false, &[entry], &[]))?;
        tx.commit().map_err(sql)
    }

    pub fn import_archive(&mut self, path: impl AsRef<Path>) -> Result<GalleryInfo> {
        self.import_archive_checked(path, |_| Ok(()))
    }

    /// Validate the exact objects held in the importing transaction, avoiding a
    /// check-then-reopen race when an engine additionally verifies rendered pixels.
    pub fn import_archive_checked(&mut self, path: impl AsRef<Path>, mut validate: impl FnMut(&GalleryBundle) -> Result<()>) -> Result<GalleryInfo> {
        let file = open_archive(path.as_ref())?;
        let mut reader = ArchiveReader::new(file);
        let mut entries = reader.entries(false)?;
        reader.preferences(false)?;
        let mut entry = entries.pop().ok_or_else(|| invalid("empty archive"))?;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        if let Some(existing) = existing_entry(&tx, entry.manifest.id)? {
            if json_bytes(&existing.manifest, MAX_GALLERY_MANIFEST_BYTES)? == json_bytes(&entry.manifest, MAX_GALLERY_MANIFEST_BYTES)? {
                reader.objects(&[entry], |asset, bytes| verify_existing_object(&tx, asset, bytes))?;
                validate(&load_bundle(&tx, existing.manifest.id)?)?;
                return Ok(existing.info);
            }
            if let Some(imported) = find_imported_copy(&tx, &entry)? {
                reader.objects(std::slice::from_ref(&entry), |asset, bytes| verify_existing_object(&tx, asset, bytes))?;
                validate(&load_bundle(&tx, imported.id)?)?;
                return Ok(imported);
            }
            let original = entry.info.imported_from.unwrap_or(entry.manifest.id);
            entry.manifest.id = fresh_project_id()?;
            entry.info.id = entry.manifest.id;
            entry.info.imported_from = Some(original);
            entry.hydrate_sources();
        }
        check_entry_capacity(&tx, 1)?;
        reader.objects(std::slice::from_ref(&entry), |asset, bytes| store_object(&tx, asset, bytes))?;
        store_entry(&tx, &entry)?;
        validate(&load_bundle(&tx, entry.manifest.id)?)?;
        tx.commit().map_err(sql)?;
        Ok(entry.info)
    }

    /// Includes originals, shared blobs, names, favorites, and recoverable trash.
    /// Credentials and local writer identities are deliberately outside this store.
    pub fn backup(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let tx = self.db.transaction().map_err(sql)?;
        let entries = all_entries(&tx)?;
        let preferences = read_preferences(&tx)?;
        for entry in &entries {
            load_bundle(&tx, entry.manifest.id)?;
        }
        atomic_write(path.as_ref(), |file| write_database(&tx, file, true, &entries, &preferences))?;
        tx.commit().map_err(sql)
    }

    /// Restore only to an empty gallery. One transaction prevents partial imports.
    pub fn restore_backup(&mut self, path: impl AsRef<Path>) -> Result<Vec<GalleryInfo>> {
        self.restore_backup_checked(path, |_| Ok(()))
    }

    pub fn restore_backup_checked(&mut self, path: impl AsRef<Path>, mut validate: impl FnMut(&GalleryBundle) -> Result<()>) -> Result<Vec<GalleryInfo>> {
        let file = open_archive(path.as_ref())?;
        let mut reader = ArchiveReader::new(file);
        let entries = reader.entries(true)?;
        let preferences = reader.preferences(true)?;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let count: u32 = tx.query_row("SELECT count(*) FROM entries", [], |row| row.get(0)).map_err(sql)?;
        if count != 0 || !read_preferences(&tx)?.is_empty() {
            return Err(invalid("restore requires a fresh empty gallery; existing originals were not replaced"));
        }
        reader.objects(&entries, |asset, bytes| store_object(&tx, asset, bytes))?;
        for entry in &entries {
            store_entry(&tx, entry)?;
        }
        for preference in preferences {
            write_preference(&tx, &preference)?;
        }
        for entry in &entries {
            validate(&load_bundle(&tx, entry.manifest.id)?)?;
        }
        tx.commit().map_err(sql)?;
        Ok(entries.into_iter().map(|entry| entry.info).collect())
    }
}

#[cfg(test)]
mod durability_tests {
    use super::*;

    #[test]
    fn gallery_store_open_applies_durability_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let store = GalleryStore::open(dir.path().join("gallery.sqlite3"), StoreOptions::default()).unwrap();
        photocraft_sqlite::verify_durability_pragmas(&store.db).unwrap();
    }
}
