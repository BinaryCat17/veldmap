//! Shared SQLite WAL lifecycle, pragma configuration, sidecar file cleanup,
//! corruption classification, and monotonic millisecond timestamp helpers for
//! [`crate::TileDiskCache`] and [`crate::CatalogDiskCache`].

use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, ErrorCode};

use crate::paths::append_path_suffix;

/// SQLite busy timeout in milliseconds (`5 s`) applied immediately on open so
/// multi-process WAL startups never fail prematurely with `SQLITE_BUSY`.
pub(crate) const SQLITE_BUSY_TIMEOUT_MS: u64 = 5_000;

/// Return `true` when `err` indicates on-disk SQLite file corruption or a
/// non-database header that should trigger ephemeral cache recreation.
pub(crate) fn is_corrupt_sqlite_error(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// Remove a SQLite database file along with its `-wal` and `-shm` sidecars,
/// ignoring `NotFound` and logging a warning on any other removal error.
fn remove_sqlite_files(path: &Path, label: &str) {
    for candidate in [
        path.to_path_buf(),
        append_path_suffix(path, "-wal"),
        append_path_suffix(path, "-shm"),
    ] {
        if let Err(err) = std::fs::remove_file(&candidate)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %candidate.display(),
                cache = label,
                error = %err,
                "Failed to remove ephemeral SQLite cache file"
            );
        }
    }
}

/// Open a read-write SQLite connection with the requested prepared-statement
/// cache capacity and immediate [`SQLITE_BUSY_TIMEOUT_MS`] configuration.
fn open_writer_connection(path: &Path, stmt_cache_capacity: usize) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.set_prepared_statement_cache_capacity(stmt_cache_capacity);
    // Configure `busy_timeout` BEFORE probing PRAGMAs so multi-process WAL
    // startup contention waits cleanly instead of failing immediately with
    // `SQLITE_BUSY`.
    conn.pragma_update(None, "busy_timeout", SQLITE_BUSY_TIMEOUT_MS as i64)?;
    Ok(conn)
}

/// Query `(page_count, user_version)` to distinguish brand-new databases from
/// populated databases that may need a schema-version upgrade.
fn query_page_count_and_version(conn: &Connection) -> rusqlite::Result<(i64, i32)> {
    let page_count: i64 = conn.query_row("PRAGMA page_count;", [], |r| r.get(0))?;
    let user_version: i32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    Ok((page_count, user_version))
}

/// Pragma settings applied by [`apply_pragmas`] during cache initialization.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SqlitePragmaConfig {
    pub page_size: u32,
    pub foreign_keys: bool,
    pub enable_wal: bool,
}

/// Apply SQLite pragmas in strict initialization order:
/// 1. `foreign_keys = ON` (when `cfg.foreign_keys` is true)
/// 2. `page_size` and `auto_vacuum = INCREMENTAL` on empty databases (must run
///    before WAL mode and DDL)
/// 3. `journal_mode = WAL` (when `cfg.enable_wal` is true)
/// 4. `synchronous = NORMAL`
pub(crate) fn apply_pragmas(
    conn: &Connection,
    is_empty: bool,
    cfg: SqlitePragmaConfig,
) -> rusqlite::Result<()> {
    if cfg.foreign_keys {
        conn.pragma_update(None, "foreign_keys", "ON")?;
    }
    if is_empty {
        // `page_size` and `auto_vacuum` must be configured before entering WAL
        // mode or creating any tables on a brand-new database.
        conn.pragma_update(None, "page_size", cfg.page_size)?;
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    }
    if cfg.enable_wal {
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(())
}

/// Apply SQLite per-connection read/write performance tuning PRAGMAs:
/// - `cache_size` (negative KiB budget, e.g. `-32768` = `32 MiB`, `-16384` = `16 MiB`)
/// - best-effort `mmap_size` (bytes, safely ignored when unsupported or in-memory).
pub(crate) fn apply_perf_pragmas(
    conn: &Connection,
    cache_size_kib: i64,
    mmap_size_bytes: i64,
) -> rusqlite::Result<()> {
    conn.pragma_update(None, "cache_size", cache_size_kib)?;
    if mmap_size_bytes > 0 {
        let _ = conn.pragma_update(None, "mmap_size", mmap_size_bytes);
    }
    Ok(())
}

/// Delete any existing SQLite database and WAL/SHM sidecar files at `path`,
/// open a fresh writer connection, and run `init` on it.
pub(crate) fn recreate_file_db<F>(
    path: &Path,
    stmt_cache_capacity: usize,
    label: &str,
    init: F,
) -> rusqlite::Result<Connection>
where
    F: FnOnce(&Connection) -> rusqlite::Result<()>,
{
    remove_sqlite_files(path, label);
    let fresh = open_writer_connection(path, stmt_cache_capacity)?;
    init(&fresh)?;
    Ok(fresh)
}

/// Open a file-backed SQLite database at `path`, recreate it cleanly if a
/// populated database has a mismatched `PRAGMA user_version`, and run
/// `init(conn, is_empty)`.
pub(crate) fn open_and_init_file_db<F>(
    path: &Path,
    schema_version: i32,
    stmt_cache_capacity: usize,
    label: &str,
    init: F,
) -> rusqlite::Result<Connection>
where
    F: FnOnce(&Connection, bool) -> rusqlite::Result<()>,
{
    let conn = open_writer_connection(path, stmt_cache_capacity)?;
    let (page_count, user_version) = query_page_count_and_version(&conn)?;
    if page_count > 0 && user_version != schema_version {
        tracing::info!(
            path = %path.display(),
            cache = label,
            old_version = user_version,
            new_version = schema_version,
            "Upgrading ephemeral SQLite cache schema; recreating clean cache"
        );
        // Explicitly close the open SQLite handle before unlinking files so
        // Windows does not fail with ERROR_SHARING_VIOLATION.
        drop(conn);
        return recreate_file_db(path, stmt_cache_capacity, label, |fresh| init(fresh, true));
    }
    init(&conn, page_count == 0)?;
    Ok(conn)
}

/// Return the current UTC wall-clock time in milliseconds since Unix epoch
/// (`1970-01-01T00:00:00Z`), saturating at `0` before the epoch and `i64::MAX`
/// on overflow.
pub(crate) fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Strictly monotonic millisecond clock seeded from SQLite's persisted
/// `MAX(last_used_ms)` so concurrent readers/writers never need a write lock to
/// stamp LRU timestamps and backward system-clock jumps never invert LRU order.
pub(crate) struct MonotonicClock {
    last_ts_ms: AtomicI64,
}

impl MonotonicClock {
    pub(crate) fn new(seed_ms: i64) -> Self {
        Self {
            last_ts_ms: AtomicI64::new(seed_ms),
        }
    }

    pub(crate) fn next_ms(&self) -> i64 {
        let now = current_unix_ms();
        let mut prev = self.last_ts_ms.load(Ordering::Relaxed);
        loop {
            let next = if now > prev {
                now
            } else {
                prev.saturating_add(1)
            };
            match self.last_ts_ms.compare_exchange_weak(
                prev,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }

    pub(crate) fn reset(&self, seed_ms: i64) {
        self.last_ts_ms.store(seed_ms, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn current_ms(&self) -> i64 {
        self.last_ts_ms.load(Ordering::Acquire)
    }
}
