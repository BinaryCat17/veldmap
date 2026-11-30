//! SQLite WAL schema initialization, pragmas, schema-version upgrades, and
//! corrupt-file recovery for [`crate::CatalogDiskCache`] (`catalog.sqlite3`).

use std::path::Path;

use rusqlite::Connection;

use crate::sqlite_util::{self, SqlitePragmaConfig};

/// Current SQLite schema version (`PRAGMA user_version`) for `catalog.sqlite3`.
pub(super) const CATALOG_SCHEMA_VERSION: i64 = 1;

/// Standard `4 KiB` SQLite page size tuned for compact JSON catalog pages.
pub(super) const CATALOG_SQLITE_PAGE_SIZE: i64 = 4_096;

/// Prepared statement cache capacity for catalog-cache connections.
const STMT_CACHE_CAPACITY: usize = 16;

/// Diagnostic cache label used in shared SQLite lifecycle logs.
const CACHE_LABEL: &str = "catalog";

pub(super) fn init_connection(
    conn: &Connection,
    is_empty: bool,
    enable_wal: bool,
) -> Result<i64, rusqlite::Error> {
    sqlite_util::apply_pragmas(
        conn,
        is_empty,
        SqlitePragmaConfig {
            page_size: CATALOG_SQLITE_PAGE_SIZE as u32,
            foreign_keys: false,
            enable_wal,
        },
    )?;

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
    let mut max_ts = 0;
    let fresh = sqlite_util::recreate_file_db(path, STMT_CACHE_CAPACITY, CACHE_LABEL, |conn| {
        max_ts = init_connection(conn, true, true)?;
        Ok(())
    })?;
    Ok((fresh, max_ts))
}

pub(super) fn open_and_init_file_db(path: &Path) -> Result<(Connection, i64), rusqlite::Error> {
    let mut max_ts = 0;
    let conn = sqlite_util::open_and_init_file_db(
        path,
        CATALOG_SCHEMA_VERSION as i32,
        STMT_CACHE_CAPACITY,
        CACHE_LABEL,
        |conn, is_empty| {
            max_ts = init_connection(conn, is_empty, true)?;
            Ok(())
        },
    )?;
    Ok((conn, max_ts))
}
