//! Canonical SQLite durability, quota, and schema helpers for Komaphone stores.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use rusqlite::{Connection, OpenFlags};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbHeader {
    pub user_version: u32,
    pub application_id: u32,
    /// User tables (`name NOT LIKE 'sqlite_%'`).
    pub table_count: u64,
    /// Total tables in `sqlite_master` (`type='table'`).
    pub all_table_count: u64,
    pub page_size: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("SQLite I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[cfg(not(target_arch = "wasm32"))]
    #[error("SQLite failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("SQLite storage quota reached")]
    QuotaExceeded,
    #[error("SQLite durability settings could not be enabled: {0}")]
    Durability(&'static str),
    #[error("SQLite integrity check failed: {0}")]
    Corrupt(String),
    #[error("Invalid SQLite configuration: {0}")]
    Invalid(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn sql_int(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::Invalid("SQLite integer range"))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn open_read_only(path: impl AsRef<Path>, busy_timeout_ms: Option<u64>) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if let Some(ms) = busy_timeout_ms {
        conn.busy_timeout(Duration::from_millis(ms))?;
    }
    Ok(conn)
}

/// Open a SQLite database (creating parent directories if needed), set `busy_timeout(2000ms)`,
/// and read `DbHeader` without executing any write pragmas.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_header(path: impl AsRef<Path>) -> Result<(Connection, DbHeader)> {
    let path = path.as_ref();
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_millis(2000))?;
    let user_version: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let app_raw: i64 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let application_id = i32::try_from(app_raw).map(|v| v as u32).map_err(|_| Error::Corrupt("invalid SQLite application_id".into()))?;
    let table_count: u64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'", [], |r| read_u64(r, 0))?;
    let all_table_count: u64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table'", [], |r| read_u64(r, 0))?;
    let page_size: u64 = conn.pragma_query_value(None, "page_size", |r| read_u64(r, 0))?;
    if page_size == 0 {
        return Err(Error::Invalid("zero SQLite page size"));
    }
    Ok((conn, DbHeader { user_version, application_id, table_count, all_table_count, page_size }))
}

/// Apply durability pragmas and (for fresh databases) initial `page_size` / `auto_vacuum`,
/// verifying read-back of `journal_mode=delete`, `synchronous=3`, `foreign_keys=1`, `trusted_schema=0`.
#[cfg(not(target_arch = "wasm32"))]
pub fn harden(conn: &Connection, header: &mut DbHeader, init_page_size_and_autovacuum: bool, cache_size: Option<i64>) -> Result<()> {
    let current_journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    if !current_journal.eq_ignore_ascii_case("delete") {
        conn.pragma_update(None, "journal_mode", "DELETE")?;
    }
    conn.pragma_update(None, "synchronous", "EXTRA")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "trusted_schema", "OFF")?;
    if let Some(cache) = cache_size {
        conn.pragma_update(None, "cache_size", cache)?;
    }

    verify_durability_pragmas(conn)?;

    if init_page_size_and_autovacuum && header.user_version == 0 && header.all_table_count == 0 && header.application_id == 0 {
        conn.pragma_update(None, "page_size", 16384)?;
        conn.pragma_update(None, "auto_vacuum", 1)?;
        let page_size: u64 = conn.pragma_query_value(None, "page_size", |r| read_u64(r, 0))?;
        if page_size == 0 {
            return Err(Error::Invalid("zero SQLite page size"));
        }
        header.page_size = page_size;
    }
    Ok(())
}

/// Open, validate `DbHeader` BEFORE executing any write pragmas (preserving foreign/future DBs),
/// and then harden durability settings.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_and_harden_checked<E>(
    path: impl AsRef<Path>,
    init_page_size_and_autovacuum: bool,
    cache_size: Option<i64>,
    map_sqlite_err: impl Fn(Error) -> E,
    validate_header: impl FnOnce(&DbHeader) -> std::result::Result<(), E>,
) -> std::result::Result<(Connection, DbHeader), E> {
    let (conn, mut header) = open_header(path).map_err(&map_sqlite_err)?;
    validate_header(&header)?;
    harden(&conn, &mut header, init_page_size_and_autovacuum, cache_size).map_err(map_sqlite_err)?;
    Ok((conn, header))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn open_and_harden(path: impl AsRef<Path>, init_page_size_and_autovacuum: bool, cache_size: Option<i64>) -> Result<(Connection, DbHeader)> {
    open_and_harden_checked(path, init_page_size_and_autovacuum, cache_size, std::convert::identity, |_| Ok(()))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn verify_durability_pragmas(conn: &Connection) -> Result<()> {
    let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    let synchronous: u32 = conn.pragma_query_value(None, "synchronous", |r| r.get(0))?;
    let foreign_keys: u32 = conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
    let trusted_schema: u32 = conn.pragma_query_value(None, "trusted_schema", |r| r.get(0))?;
    if !journal.eq_ignore_ascii_case("delete") || synchronous != 3 || foreign_keys != 1 || trusted_schema != 0 {
        return Err(Error::Durability("required SQLite durability settings were not applied"));
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn apply_quota(conn: &Connection, page_size: u64, quota_bytes: u64, verify_readback: bool) -> Result<()> {
    if page_size == 0 {
        return Err(Error::Invalid("zero SQLite page size"));
    }
    let requested_pages = quota_bytes / page_size;
    if requested_pages == 0 {
        return Err(Error::Invalid("SQLite quota smaller than one page"));
    }
    conn.pragma_update(None, "max_page_count", sql_int(requested_pages)?)?;
    if verify_readback {
        let actual_pages: u64 = conn.pragma_query_value(None, "max_page_count", |r| read_u64(r, 0))?;
        if actual_pages > requested_pages {
            return Err(Error::QuotaExceeded);
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn quick_check(conn: &Connection) -> Result<()> {
    let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if check != "ok" {
        return Err(Error::Corrupt(check));
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    if table.is_empty() || !table.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(Error::Invalid("SQLite table identifier"));
    }
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn incremental_vacuum(conn: &Connection, pages: u32) -> Result<()> {
    let mode: i64 = conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
    if mode == 2 {
        let free: i64 = conn.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
        if free > 0 {
            conn.execute_batch(&format!("PRAGMA incremental_vacuum({pages});"))?;
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn database_bytes(conn: &Connection) -> Result<u64> {
    let pages: u64 = conn.pragma_query_value(None, "page_count", |r| read_u64(r, 0))?;
    let size: u64 = conn.pragma_query_value(None, "page_size", |r| read_u64(r, 0))?;
    pages.checked_mul(size).ok_or_else(|| Error::Corrupt("SQLite database size overflow".into()))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn open_and_harden_enforces_durability_and_initializes_page_size_and_autovacuum() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("db.sqlite3");
        let (conn, header) = open_and_harden(&path, true, Some(-256)).unwrap();
        assert_eq!(header.user_version, 0);
        assert_eq!(header.application_id, 0);
        assert_eq!(header.table_count, 0);
        assert_eq!(header.all_table_count, 0);
        assert_eq!(header.page_size, 16384);

        conn.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY);").unwrap();
        verify_durability_pragmas(&conn).unwrap();
        let ps: u64 = conn.pragma_query_value(None, "page_size", |r| read_u64(r, 0)).unwrap();
        let av: u32 = conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0)).unwrap();
        let cs: i64 = conn.pragma_query_value(None, "cache_size", |r| r.get(0)).unwrap();
        assert_eq!(ps, 16384);
        assert_eq!(av, 1);
        assert_eq!(cs, -256);

        assert!(column_exists(&conn, "items", "id").unwrap());
        assert!(!column_exists(&conn, "items", "missing").unwrap());
        assert!(column_exists(&conn, "items\"; DROP TABLE items;--", "id").is_err());
        quick_check(&conn).unwrap();
        apply_quota(&conn, header.page_size, 1024 * 1024, true).unwrap();
        assert!(database_bytes(&conn).unwrap() >= 16384);
    }

    #[test]
    fn open_and_harden_preserves_unversioned_nonempty_foreign_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foreign.sqlite3");
        {
            let db = Connection::open(&path).unwrap();
            db.execute("CREATE TABLE personal(x TEXT)", []).unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        let (_conn, header) = open_and_harden(&path, true, None).unwrap();
        assert_eq!(header.user_version, 0);
        assert_eq!(header.table_count, 1);
        assert_eq!(header.all_table_count, 1);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn wal_mode_future_and_foreign_databases_stay_untouched_when_rejected() {
        let dir = tempfile::tempdir().unwrap();
        for (file, version, app_id) in [("wal-future.sqlite3", 99_u32, 0x12345678_u32), ("wal-foreign.sqlite3", 0_u32, 0x87654321_u32)] {
            let path = dir.path().join(file);
            {
                let db = Connection::open(&path).unwrap();
                let mode: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0)).unwrap();
                let _ = mode;
                db.pragma_update(None, "journal_mode", "WAL").unwrap();
                db.execute("CREATE TABLE t(x INTEGER)", []).unwrap();
                db.pragma_update(None, "user_version", version).unwrap();
                db.pragma_update(None, "application_id", app_id as i32).unwrap();
                db.pragma_update(None, "wal_checkpoint", "TRUNCATE").unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            let result = open_and_harden_checked(&path, true, None, std::convert::identity, |header| {
                if header.user_version == version && header.application_id == app_id { Err(Error::Invalid("rejected header")) } else { Ok(()) }
            });
            assert!(matches!(result, Err(Error::Invalid("rejected header"))), "unexpected result for {file}: {:?}", result.err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            let check = open_read_only(&path, None).unwrap();
            let mode: String = check.pragma_query_value(None, "journal_mode", |r| r.get(0)).unwrap();
            assert_eq!(mode.to_lowercase(), "wal");
        }
    }

    #[test]
    fn open_read_only_rejects_missing_file_and_reads_existing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.sqlite3");
        assert!(open_read_only(&missing, Some(2000)).is_err());
        let path = dir.path().join("existing.sqlite3");
        let (conn, _) = open_and_harden(&path, false, None).unwrap();
        conn.execute("CREATE TABLE t(v INTEGER)", []).unwrap();
        drop(conn);
        let ro = open_read_only(&path, Some(2000)).unwrap();
        assert!(ro.execute("INSERT INTO t(v) VALUES(1)", []).is_err());
        quick_check(&ro).unwrap();
    }

    #[test]
    fn apply_quota_rejects_zero_page_size_subpage_quota_and_sql_int_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let (conn, header) = open_and_harden(dir.path().join("q.sqlite3"), false, None).unwrap();
        assert!(matches!(apply_quota(&conn, 0, 1024, true), Err(Error::Invalid(_))));
        assert!(matches!(apply_quota(&conn, header.page_size, header.page_size - 1, false), Err(Error::Invalid(_))));
        assert!(matches!(apply_quota(&conn, header.page_size, 0, true), Err(Error::Invalid(_))));
        assert!(matches!(sql_int(u64::MAX), Err(Error::Invalid(_))));
    }
}
