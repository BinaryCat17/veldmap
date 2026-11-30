//! SQLite WAL schema initialization, pragmas, schema-version upgrades, and
//! corrupt-file recovery for [`super::CatalogDiskCache`] (`catalog.sqlite3`).

use std::path::Path;

use rusqlite::{Connection, ErrorCode};

use crate::paths::append_path_suffix;

/// Current SQLite schema version (`PRAGMA user_version`) for `catalog.sqlite3`.
pub(super) const CATALOG_SCHEMA_VERSION: i64 = 1;

/// Standard `4 KiB` SQLite page size tuned for compact JSON catalog pages.
pub(super) const CATALOG_SQLITE_PAGE_SIZE: i64 = 4_096;

/// SQLite busy timeout (`5 s`) preventing premature `SQLITE_BUSY` errors.
const SQLITE_BUSY_TIMEOUT_MS: i64 = 5_000;

pub(super) fn is_corrupt_sqlite_error(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

pub(super) fn remove_sqlite_files(path: &Path) {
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
                error = %err,
                "Failed to remove ephemeral catalog SQLite cache file"
            );
        }
    }
}

fn open_writer_connection(path: &Path) -> Result<Connection, rusqlite::Error> {
    let conn = Connection::open(path)?;
    conn.set_prepared_statement_cache_capacity(16);
    conn.pragma_update(None, "busy_timeout", SQLITE_BUSY_TIMEOUT_MS)?;
    Ok(conn)
}

fn query_page_count_and_version(conn: &Connection) -> Result<(i64, i64), rusqlite::Error> {
    let page_count: i64 = conn.query_row("PRAGMA page_count;", [], |r| r.get(0))?;
    let user_version: i64 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    Ok((page_count, user_version))
}

pub(super) fn init_connection(
    conn: &Connection,
    is_empty: bool,
    enable_wal: bool,
) -> Result<i64, rusqlite::Error> {
    if is_empty {
        conn.pragma_update(None, "page_size", CATALOG_SQLITE_PAGE_SIZE)?;
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    }
    if enable_wal {
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS catalog_pages (
            cache_key            TEXT    PRIMARY KEY,
            payload              BLOB    NOT NULL,
            byte_size            INTEGER NOT NULL,
            fetched_at_unix_secs INTEGER NOT NULL,
            expires_at_unix_secs INTEGER NOT NULL,
            last_used_ms         INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_catalog_pages_expires
            ON catalog_pages (expires_at_unix_secs ASC);
        CREATE INDEX IF NOT EXISTS idx_catalog_pages_lru
            ON catalog_pages (last_used_ms ASC, byte_size);",
    )?;
    conn.pragma_update(None, "user_version", CATALOG_SCHEMA_VERSION)?;

    let max_ts: i64 = conn.query_row(
        "SELECT COALESCE(MAX(last_used_ms), 0) FROM catalog_pages",
        [],
        |r| r.get(0),
    )?;
    Ok(max_ts.max(0))
}

pub(super) fn recreate_file_db(path: &Path) -> Result<(Connection, i64), rusqlite::Error> {
    remove_sqlite_files(path);
    let fresh = open_writer_connection(path)?;
    let max_ts = init_connection(&fresh, true, true)?;
    Ok((fresh, max_ts))
}

pub(super) fn open_and_init_file_db(path: &Path) -> Result<(Connection, i64), rusqlite::Error> {
    let conn = open_writer_connection(path)?;
    let (page_count, user_version) = query_page_count_and_version(&conn)?;
    if page_count > 0 && user_version != CATALOG_SCHEMA_VERSION {
        tracing::info!(
            path = %path.display(),
            old_version = user_version,
            new_version = CATALOG_SCHEMA_VERSION,
            "Upgrading ephemeral SQLite catalog cache schema; recreating clean cache"
        );
        drop(conn);
        return recreate_file_db(path);
    }
    let max_ts = init_connection(&conn, page_count == 0, true)?;
    Ok((conn, max_ts))
}
