//! SQLite WAL schema initialization, performance pragmas, schema-version
//! upgrades, read-only connection opening, and corrupt-file recovery for
//! [`crate::CatalogDiskCache`] (`catalog.sqlite3`).

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::sqlite_util::{self, SQLITE_BUSY_TIMEOUT_MS, SqlitePragmaConfig};

/// Current SQLite schema version (`PRAGMA user_version`) for `catalog.sqlite3`.
///
/// Bumped to `2` for stale-while-revalidate `catalog_pages` plus persistent
/// Tier-2 `stac_items` and zstd-compressed zero-RTT `cog_headers`.
pub(super) const CATALOG_SCHEMA_VERSION: i64 = 2;

/// Standard `4 KiB` SQLite page size tuned for compact JSON catalog pages,
/// hydrated STAC items, and compressed COG headers.
pub(super) const CATALOG_SQLITE_PAGE_SIZE: i64 = 4_096;

/// Prepared statement cache capacity for catalog-cache connections.
pub(super) const STMT_CACHE_CAPACITY: usize = 32;

/// Writer SQLite page-cache budget (`16 MiB`, negative KiB units).
pub(super) const CATALOG_WRITER_CACHE_SIZE_KIB: i64 = -16_384;

/// Per-reader SQLite page-cache budget (`4 MiB`, negative KiB units).
pub(super) const CATALOG_READER_CACHE_SIZE_KIB: i64 = -4_096;

/// Best-effort SQLite `mmap_size` read acceleration (`128 MiB`).
const CATALOG_MMAP_SIZE_BYTES: i64 = 134_217_728;

/// Diagnostic cache label used in shared SQLite lifecycle logs.
const CACHE_LABEL: &str = "catalog";

pub(super) fn open_read_only_connection(path: &Path) -> Result<Connection, rusqlite::Error> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);
    conn.pragma_update(None, "busy_timeout", SQLITE_BUSY_TIMEOUT_MS as i64)?;
    sqlite_util::apply_perf_pragmas(
        &conn,
        CATALOG_READER_CACHE_SIZE_KIB,
        CATALOG_MMAP_SIZE_BYTES,
    )?;
    Ok(conn)
}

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
    sqlite_util::apply_perf_pragmas(
        conn,
        CATALOG_WRITER_CACHE_SIZE_KIB,
        if enable_wal {
            CATALOG_MMAP_SIZE_BYTES
        } else {
            0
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
            ON catalog_pages (last_used_ms ASC, byte_size);

        CREATE TABLE IF NOT EXISTS stac_items (
            item_id              TEXT    NOT NULL,
            collection           TEXT    NOT NULL,
            payload_json         BLOB    NOT NULL,
            byte_size            INTEGER NOT NULL,
            fetched_at_unix_secs INTEGER NOT NULL,
            last_used_ms         INTEGER NOT NULL,
            PRIMARY KEY (collection, item_id)
        );
        CREATE INDEX IF NOT EXISTS idx_stac_items_lru
            ON stac_items (last_used_ms ASC, byte_size);

        CREATE TABLE IF NOT EXISTS cog_headers (
            canonical_url        TEXT    PRIMARY KEY,
            content_length       INTEGER NOT NULL,
            strong_etag          TEXT    NOT NULL,
            fingerprint_hex      TEXT    NOT NULL,
            head_probe_bytes     BLOB    NOT NULL,
            byte_size            INTEGER NOT NULL,
            fetched_at_unix_secs INTEGER NOT NULL,
            last_used_ms         INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_cog_headers_lru
            ON cog_headers (last_used_ms ASC, byte_size);",
    )?;
    conn.pragma_update(None, "user_version", CATALOG_SCHEMA_VERSION)?;

    let max_ts: i64 = conn.query_row(
        "SELECT MAX(ts) FROM (
            SELECT COALESCE(MAX(last_used_ms), 0) AS ts FROM catalog_pages
            UNION ALL
            SELECT COALESCE(MAX(last_used_ms), 0) AS ts FROM stac_items
            UNION ALL
            SELECT COALESCE(MAX(last_used_ms), 0) AS ts FROM cog_headers
        )",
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
