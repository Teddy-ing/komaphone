//! Crash-safe filesystem and path helpers for per-canvas local storage.
//! Canonicalizes parent directories before atomic writes for >260-char Windows safety (`HIC-13`).
use crate::{Error, Result};
use photocraft_scene::{
    CanvasId, sha256_hex,
    shared::media::{AssetHash, MAX_FRAME_BYTES},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn io_err(context: &str, err: std::io::Error) -> Error {
    Error::Storage(format!("{context}: {err}"))
}

/// Create `dir` (and any missing ancestors) and canonicalize it for Windows >260-char path safety (`HIC-13`).
/// Walks up to the deepest existing ancestor and canonicalizes it first so Windows receives the `\\?\`
/// extended-length prefix before creating nested child directories.
pub(super) fn ensure_canonical_dir(dir: &Path) -> Result<PathBuf> {
    let mut missing = Vec::new();
    let mut cur = dir;
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => {
                cur = Path::new(".");
                break;
            }
        }
    }
    let mut canonical = if cur.exists() {
        fs::canonicalize(cur).map_err(|e| io_err("canonicalize local canvas ancestor directory", e))?
    } else {
        let cwd = std::env::current_dir().map_err(|e| io_err("resolve current directory", e))?;
        fs::canonicalize(&cwd).map_err(|e| io_err("canonicalize current directory", e))?.join(cur)
    };
    for seg in missing.into_iter().rev() {
        canonical.push(seg);
    }
    if !canonical.is_dir() {
        fs::create_dir_all(&canonical).map_err(|e| io_err("create local canvas directory", e))?;
    }
    fs::canonicalize(&canonical).map_err(|e| io_err("canonicalize local canvas directory", e))
}

/// Canonicalize `root` when it already exists on disk so joined long subpaths inherit
/// the Windows `\\?\` extended-length prefix (`HIC-13`).
pub(super) fn canonicalize_existing_root(root: &Path) -> PathBuf {
    fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// 2-hex-char sharded per-canvas directory: `<root>/canvases/<aa>/<canvas_id>`.
pub fn canvas_dir(root: &Path, canvas: CanvasId) -> PathBuf {
    let id = canvas.as_str();
    let shard = id.get(..2).unwrap_or("00");
    root.join("canvases").join(shard).join(id)
}

/// Per-canvas 160x100 thumbnail path: `<root>/canvases/<aa>/<canvas_id>/thumb.bin`.
pub fn thumb_path(root: &Path, canvas: CanvasId) -> PathBuf {
    canvas_dir(root, canvas).join("thumb.bin")
}

/// Content-addressed per-canvas blob path: `<root>/canvases/<aa>/<canvas_id>/blobs/<hash>.bin`.
pub fn blob_path(root: &Path, canvas: CanvasId, hash: AssetHash) -> PathBuf {
    canvas_dir(root, canvas).join("blobs").join(format!("{}.bin", hash.as_str()))
}

pub(super) fn checkpoint_path(root: &Path, canvas: CanvasId) -> PathBuf {
    canvas_dir(root, canvas).join("checkpoint.kz1")
}

pub(super) fn events_log_path(root: &Path, canvas: CanvasId) -> PathBuf {
    canvas_dir(root, canvas).join("events.log")
}

pub(super) fn view_path(root: &Path, canvas: CanvasId) -> PathBuf {
    canvas_dir(root, canvas).join("view.json")
}

pub(super) fn identity_path(root: &Path) -> PathBuf {
    root.join("identity.json")
}

pub(super) fn index_db_path(root: &Path) -> PathBuf {
    root.join("index.sqlite3")
}

pub(super) fn now_utc_ms() -> u64 {
    let now: chrono::DateTime<chrono::Utc> = std::time::SystemTime::now().into();
    u64::try_from(now.timestamp_millis()).unwrap_or(0)
}

pub(super) fn unique_temp_name(prefix: &str) -> String {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(".{prefix}.{}.{seq}.tmp", std::process::id())
}

/// Atomically write `bytes` to `path` via temp file in canonicalized parent + flush + `sync_all` + rename (`HIC-13`).
pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| Error::Invalid("Atomic write target has no parent directory".into()))?;
    let file_name = path.file_name().ok_or_else(|| Error::Invalid("Atomic write target has no file name".into()))?;
    let canonical_parent = ensure_canonical_dir(parent)?;
    let dest = canonical_parent.join(file_name);
    let tmp_name = unique_temp_name(&file_name.to_string_lossy());
    let tmp = canonical_parent.join(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        rename_with_retry(&tmp, &dest)
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(io_err("atomic file write", err));
    }
    Ok(())
}

pub(super) fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..4u32 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) if cfg!(windows) && err.kind() == std::io::ErrorKind::PermissionDenied && attempt < 3 => {
                last_err = Some(err);
                std::thread::sleep(Duration::from_millis(u64::from(attempt + 1) * 5));
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::PermissionDenied, "rename failed")))
}

/// Read a file up to `max_bytes`; returns `Ok(None)` if not found, `Err` if larger than `max_bytes`.
pub(super) fn read_file_bounded(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err("open local file", e)),
    };
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes).map_err(|e| io_err("read local file", e))?;
    if bytes.len() as u64 > max_bytes {
        return Err(Error::Invalid("Local file exceeds maximum byte bound".into()));
    }
    Ok(Some(bytes))
}

/// Persist a verified content-addressed blob atomically into `<dir>/blobs/<hash>.bin`.
pub(super) fn write_blob_in_dir(canvas_directory: &Path, hash: AssetHash, bytes: &[u8], max_bytes: u64) -> Result<()> {
    if bytes.is_empty() || bytes.len() as u64 > max_bytes {
        return Err(Error::Invalid("Local canvas asset byte length exceeds limit".into()));
    }
    if sha256_hex(bytes) != hash.as_str() {
        return Err(Error::Invalid("Local canvas asset bytes do not match declared SHA-256".into()));
    }
    let blobs_dir = ensure_canonical_dir(&canvas_directory.join("blobs"))?;
    let dest = blobs_dir.join(format!("{}.bin", hash.as_str()));
    if let Some(existing) = read_file_bounded(&dest, max_bytes)?
        && existing.len() == bytes.len()
        && sha256_hex(&existing) == hash.as_str()
    {
        return Ok(());
    }
    write_file_atomic(&dest, bytes)
}

/// Read and SHA-256 verify a content-addressed blob from `<root>/canvases/<aa>/<canvas_id>/blobs/<hash>.bin`.
pub fn read_blob(root: &Path, canvas: CanvasId, hash: AssetHash) -> Result<Option<Vec<u8>>> {
    let root = canonicalize_existing_root(root);
    let path = blob_path(&root, canvas, hash);
    let Some(bytes) = read_file_bounded(&path, MAX_FRAME_BYTES)? else {
        return Ok(None);
    };
    if bytes.is_empty() || sha256_hex(&bytes) != hash.as_str() {
        return Err(Error::Storage("Saved local canvas asset failed SHA-256 integrity check".into()));
    }
    Ok(Some(bytes))
}
