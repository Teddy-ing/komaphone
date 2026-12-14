use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::Path;

use photocraft_party::gallery::{GalleryBundle, MAX_GALLERY_BYTES};
use photocraft_party::{AssetHash, AssetRef};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use super::super::{DraftPreference, MAX_GALLERY_ENTRIES, MAX_STORED_OBJECTS};
use super::objects::{stream_object, validate_native, validate_preference};
use super::{ARCHIVE_MAGIC, BACKUP_MAGIC, BoundedBytes, FOOTER, MAX_ARCHIVE_BYTES, MAX_METADATA_BYTES, StoredEntry, digest, invalid, io, json_bytes, summary};
use crate::{Result, fresh_project_id};

fn required_objects(entries: &[StoredEntry]) -> Result<BTreeMap<AssetHash, AssetRef>> {
    let mut objects = BTreeMap::new();
    let mut total = 0u64;
    for entry in entries {
        entry.validate()?;
        for asset in entry.manifest.required_assets().map_err(invalid)? {
            match objects.insert(asset.hash, asset) {
                Some(previous) if previous != asset => return Err(invalid("conflicting object length")),
                Some(_) => {}
                None => total = total.checked_add(asset.bytes).ok_or_else(|| invalid("archive size overflow"))?,
            }
            if objects.len() > MAX_STORED_OBJECTS || total > MAX_ARCHIVE_BYTES {
                return Err(invalid("archive exceeds object or byte limit"));
            }
        }
    }
    Ok(objects)
}

fn write_header(writer: &mut impl Write, backup: bool, entries: &[StoredEntry], preferences: &[DraftPreference]) -> Result<()> {
    if entries.len() > MAX_GALLERY_ENTRIES || (!backup && entries.len() != 1) {
        return Err(invalid("archive entry count"));
    }
    writer.write_all(if backup { BACKUP_MAGIC } else { ARCHIVE_MAGIC }).map_err(io)?;
    writer.write_all(&(entries.len() as u32).to_le_bytes()).map_err(io)?;
    for entry in entries {
        entry.validate()?;
        let bytes = json_bytes(entry, MAX_METADATA_BYTES)?;
        writer.write_all(&(bytes.len() as u64).to_le_bytes()).map_err(io)?;
        writer.write_all(&Sha256::digest(&bytes)).map_err(io)?;
        writer.write_all(&bytes).map_err(io)?;
    }
    if preferences.len() > MAX_GALLERY_ENTRIES || (!backup && !preferences.is_empty()) {
        return Err(invalid("archive preferences count"));
    }
    let preferences = json_bytes(&preferences, 1024 * 1024)?;
    writer.write_all(&(preferences.len() as u64).to_le_bytes()).map_err(io)?;
    writer.write_all(&Sha256::digest(&preferences)).map_err(io)?;
    writer.write_all(&preferences).map_err(io)?;
    Ok(())
}

pub(super) fn write_database(db: &Connection, writer: &mut impl Write, backup: bool, entries: &[StoredEntry], preferences: &[DraftPreference]) -> Result<()> {
    write_header(writer, backup, entries, preferences)?;
    let objects = required_objects(entries)?;
    writer.write_all(&(objects.len() as u32).to_le_bytes()).map_err(io)?;
    for asset in objects.values() {
        writer.write_all(asset.hash.as_str().as_bytes()).map_err(io)?;
        writer.write_all(&asset.bytes.to_le_bytes()).map_err(io)?;
        stream_object(db, *asset, |bytes| writer.write_all(bytes).map_err(io))?;
    }
    writer.write_all(FOOTER).map_err(io)
}

pub(super) struct ArchiveReader<R> {
    reader: R,
    read: u64,
}
impl<R: Read> ArchiveReader<R> {
    pub(super) fn new(reader: R) -> Self {
        Self { reader, read: 0 }
    }
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.exact(&mut bytes)?;
        Ok(bytes)
    }
    fn exact(&mut self, bytes: &mut [u8]) -> Result<()> {
        self.read = self.read.checked_add(bytes.len() as u64).filter(|value| *value <= MAX_ARCHIVE_BYTES).ok_or_else(|| invalid("archive byte limit"))?;
        self.reader.read_exact(bytes).map_err(|error| invalid(format!("truncated or unreadable archive: {error}")))
    }
    fn body(&mut self, length: u64, limit: u64) -> Result<Vec<u8>> {
        if length == 0 || length > limit {
            return Err(invalid("archive record length"));
        }
        let length = usize::try_from(length).map_err(invalid)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|_| invalid("not enough memory to read archive record"))?;
        bytes.resize(length, 0);
        self.exact(&mut bytes)?;
        Ok(bytes)
    }
    pub(super) fn entries(&mut self, backup: bool) -> Result<Vec<StoredEntry>> {
        let magic = self.take::<8>()?;
        if &magic != if backup { BACKUP_MAGIC } else { ARCHIVE_MAGIC } {
            return Err(invalid("unrecognized archive format/version"));
        }
        let count = u32::from_le_bytes(self.take::<4>()?) as usize;
        if count > MAX_GALLERY_ENTRIES || (!backup && count != 1) {
            return Err(invalid("archive entry count"));
        }
        let mut entries = Vec::new();
        let mut ids = BTreeSet::new();
        let mut total = 0usize;
        for _ in 0..count {
            let length = u64::from_le_bytes(self.take::<8>()?);
            let checksum = self.take::<32>()?;
            let bytes = self.body(length, MAX_METADATA_BYTES as u64)?;
            total = total.saturating_add(bytes.len());
            if total > MAX_GALLERY_BYTES as usize {
                return Err(invalid("archive metadata exceeds 512 MiB"));
            }
            if Sha256::digest(&bytes).as_slice() != checksum {
                return Err(invalid("archive manifest checksum"));
            }
            let mut entry: StoredEntry = serde_json::from_slice(&bytes).map_err(invalid)?;
            entry.validate()?;
            entry.hydrate_sources();
            if !ids.insert(entry.manifest.id) {
                return Err(invalid("duplicate archive identity"));
            }
            entries.push(entry);
        }
        Ok(entries)
    }
    pub(super) fn objects(&mut self, entries: &[StoredEntry], mut consume: impl FnMut(AssetRef, &[u8]) -> Result<()>) -> Result<()> {
        let mut required = required_objects(entries)?;
        let count = u32::from_le_bytes(self.take::<4>()?) as usize;
        if count != required.len() {
            return Err(invalid("archive object count/closure"));
        }
        for _ in 0..count {
            let hash = self.take::<64>()?;
            let hash = AssetHash::new(std::str::from_utf8(&hash).map_err(invalid)?).map_err(invalid)?;
            let length = u64::from_le_bytes(self.take::<8>()?);
            let asset = required.remove(&hash).ok_or_else(|| invalid("unknown or repeated archive object"))?;
            if length != asset.bytes {
                return Err(invalid("archive object length"));
            }
            let bytes = self.body(length, photocraft_party::MAX_ASSET_BYTES)?;
            if digest(&bytes) != hash.as_str() {
                return Err(invalid("archive object checksum"));
            }
            consume(asset, &bytes)?;
        }
        if !required.is_empty() || &self.take::<8>()? != FOOTER {
            return Err(invalid("missing archive dependencies or footer"));
        }
        let mut trailing = [0];
        if self.reader.read(&mut trailing).map_err(io)? != 0 {
            return Err(invalid("trailing archive bytes"));
        }
        Ok(())
    }

    pub(super) fn preferences(&mut self, backup: bool) -> Result<Vec<DraftPreference>> {
        let length = u64::from_le_bytes(self.take::<8>()?);
        let checksum = self.take::<32>()?;
        let bytes = self.body(length, 1024 * 1024)?;
        if Sha256::digest(&bytes).as_slice() != checksum {
            return Err(invalid("archive preferences checksum"));
        }
        let preferences: Vec<DraftPreference> = serde_json::from_slice(&bytes).map_err(invalid)?;
        if preferences.len() > MAX_GALLERY_ENTRIES || (!backup && !preferences.is_empty()) {
            return Err(invalid("archive preference count"));
        }
        let mut ids = BTreeSet::new();
        for preference in &preferences {
            validate_preference(preference)?;
            if !ids.insert(preference.id) {
                return Err(invalid("duplicate draft preference"));
            }
        }
        Ok(preferences)
    }
}

pub(super) fn open_archive(path: &Path) -> Result<File> {
    let file = File::open(path).map_err(io)?;
    if file.metadata().map_err(io)?.len() > MAX_ARCHIVE_BYTES {
        return Err(invalid("archive exceeds 64 GiB"));
    }
    Ok(file)
}

/// The final path is created atomically and never replaces an existing file.
/// A failed write leaves every original intact and removes only its own temp file.
pub(super) fn atomic_write(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    if path.exists() {
        return Err(io("destination already exists; choose a new filename"));
    }
    let temp = parent.join(format!(".komaphone-{}.tmp", fresh_project_id()?.as_str()));
    let mut file = OpenOptions::new().create_new(true).write(true).open(&temp).map_err(io)?;
    let result = (|| {
        write(&mut file)?;
        file.sync_all().map_err(io)?;
        drop(file);
        // Hard-link publication is atomic and fails if the target already exists.
        std::fs::hard_link(&temp, path).map_err(io)?;
        Ok(())
    })();
    let cleanup = std::fs::remove_file(&temp);
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(io(format!("export was created, but temporary-file cleanup failed: {error}"))),
        (Ok(()), Ok(())) => Ok(()),
    }
}

pub fn encode_archive(bundle: &GalleryBundle) -> Result<Vec<u8>> {
    validate_native(bundle)?;
    let entry = StoredEntry { manifest: bundle.manifest.clone(), info: summary(&bundle.manifest)?, notes: bundle.manifest.notes.clone() };
    let mut writer = BoundedBytes { bytes: Vec::new(), limit: MAX_GALLERY_BYTES as usize + MAX_METADATA_BYTES + 2 * 1024 * 1024 };
    write_bundle(&mut writer, bundle, entry)?;
    Ok(writer.bytes)
}

fn write_bundle(writer: &mut impl Write, bundle: &GalleryBundle, entry: StoredEntry) -> Result<()> {
    write_header(writer, false, &[entry], &[])?;
    writer.write_all(&(bundle.objects.len() as u32).to_le_bytes()).map_err(io)?;
    for (hash, bytes) in &bundle.objects {
        writer.write_all(hash.as_str().as_bytes()).map_err(io)?;
        writer.write_all(&(bytes.len() as u64).to_le_bytes()).map_err(io)?;
        writer.write_all(bytes).map_err(io)?;
    }
    writer.write_all(FOOTER).map_err(io)
}

pub fn decode_archive(bytes: &[u8]) -> Result<GalleryBundle> {
    read_bundle(Cursor::new(bytes))
}

fn read_bundle(reader: impl Read) -> Result<GalleryBundle> {
    let mut reader = ArchiveReader::new(reader);
    let mut entries = reader.entries(false)?;
    reader.preferences(false)?;
    let entry = entries.pop().ok_or_else(|| invalid("empty archive"))?;
    let mut objects = BTreeMap::new();
    reader.objects(std::slice::from_ref(&entry), |asset, bytes| {
        objects.insert(asset.hash, bytes.to_vec());
        Ok(())
    })?;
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

pub fn write_archive(bundle: &GalleryBundle, path: impl AsRef<Path>) -> Result<()> {
    validate_native(bundle)?;
    let entry = StoredEntry { manifest: bundle.manifest.clone(), info: summary(&bundle.manifest)?, notes: bundle.manifest.notes.clone() };
    atomic_write(path.as_ref(), |file| write_bundle(file, bundle, entry))
}

pub fn read_archive(path: impl AsRef<Path>) -> Result<GalleryBundle> {
    read_bundle(open_archive(path.as_ref())?)
}
