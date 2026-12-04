//! SQLite WAL schema initialization, pragmas, schema-version upgrades, and
//! corrupt-file recovery for [`crate::TileDiskCache`].

use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::sqlite_util::{self, SQLITE_BUSY_TIMEOUT_MS, SqlitePragmaConfig};

pub(super) use crate::sqlite_util::is_corrupt_sqlite_error;

/// Current SQLite schema version (`PRAGMA user_version`).
///
/// Vertically partitions `tile_meta` and `tile_blobs`, sets `page_size = 16384`,
/// keys rows by `(source_key, band_kind, band_id, scheme, format, gutter,
/// decode_rev, level, x, y)` with blob `encoding`, and tracks O(1) `tile_count`
/// in `cache_meta`.
const SCHEMA_VERSION: i32 = 1;

/// SQLite page size (`16 KiB`) reducing overflow-chain fragmentation for
/// 256 KiB–1 MiB tile payloads.
const SQLITE_PAGE_SIZE: u32 = 16_384;

/// Prepared statement cache capacity for tile-cache connections.
const STMT_CACHE_CAPACITY: usize = 32;

/// Per-writer SQLite page cache budget (`32 MiB`, negative KiB units).
const WRITER_CACHE_SIZE_KIB: i64 = -32_768;

/// Per-reader SQLite page cache budget (`8 MiB`, negative KiB units across
/// `MAX_READ_POOL_CONNS = 8` pooled readers).
const READER_CACHE_SIZE_KIB: i64 = -8_192;

/// Best-effort SQLite `mmap_size` read acceleration (`256 MiB`).
const SQLITE_MMAP_SIZE_BYTES: i64 = 268_435_456;

/// Diagnostic cache label used in shared SQLite lifecycle logs.
const CACHE_LABEL: &str = "tile";

pub(super) fn open_read_only_connection(path: &Path) -> Result<Connection, rusqlite::Error> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);
    conn.pragma_update(None, "busy_timeout", SQLITE_BUSY_TIMEOUT_MS as i64)?;
    sqlite_util::apply_perf_pragmas(&conn, READER_CACHE_SIZE_KIB, SQLITE_MMAP_SIZE_BYTES)?;
    Ok(conn)
}

fn init_connection(conn: &Connection, is_empty: bool) -> Result<i64, rusqlite::Error> {
    sqlite_util::apply_pragmas(
        conn,
        is_empty,
        SqlitePragmaConfig {
            page_size: SQLITE_PAGE_SIZE,
            foreign_keys: true,
            enable_wal: true,
        },
    )?;
    sqlite_util::apply_perf_pragmas(conn, WRITER_CACHE_SIZE_KIB, SQLITE_MMAP_SIZE_BYTES)?;

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS tile_meta (
            tile_id      INTEGER PRIMARY KEY,
            source_key   TEXT    NOT NULL,
            band_kind    INTEGER NOT NULL,
            band_id      INTEGER NOT NULL,
            scheme       INTEGER NOT NULL,
            format       INTEGER NOT NULL,
            gutter       INTEGER NOT NULL,
            decode_rev   INTEGER NOT NULL,
            level        INTEGER NOT NULL,
            x            INTEGER NOT NULL,
            y            INTEGER NOT NULL,
            encoding     INTEGER NOT NULL,
            byte_size    INTEGER NOT NULL,
            last_used_ms INTEGER NOT NULL,
            UNIQUE (source_key, band_kind, band_id, scheme, format, gutter, decode_rev, level, x, y)
        );
        CREATE TABLE IF NOT EXISTS tile_blobs (
            tile_id INTEGER PRIMARY KEY REFERENCES tile_meta(tile_id) ON DELETE CASCADE,
            payload BLOB    NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_tile_meta_lru ON tile_meta (last_used_ms ASC, byte_size);
        CREATE TABLE IF NOT EXISTS cache_meta (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            total_bytes INTEGER NOT NULL,
            tile_count  INTEGER NOT NULL
        );",
    )?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;

    // Only reconcile `cache_meta` when missing so warm startups stay O(1)
    // instead of scanning multi-GB tile tables.
    let has_meta: Option<i64> = conn
        .query_row("SELECT 1 FROM cache_meta WHERE id = 1", [], |r| r.get(0))
        .optional()?;
    if has_meta.is_none() {
        conn.execute(
            "INSERT OR IGNORE INTO cache_meta (id, total_bytes, tile_count)
             VALUES (
                 1,
                 (SELECT COALESCE(SUM(byte_size), 0) FROM tile_meta),
                 (SELECT COUNT(*) FROM tile_meta)
             )",
            [],
        )?;
    }

    // Seed monotonic timestamp from the rightmost leaf of `idx_tile_meta_lru`
    // (O(log N)) so backward system-clock jumps never invert LRU order.
    let max_ts: i64 = conn.query_row(
        "SELECT COALESCE(MAX(last_used_ms), 0) FROM tile_meta",
        [],
        |r| r.get(0),
    )?;
    Ok(max_ts.max(0))
}

pub(super) fn recreate_file_db(path: &Path) -> Result<(Connection, i64), rusqlite::Error> {
    let mut max_ts = 0;
    let fresh = sqlite_util::recreate_file_db(path, STMT_CACHE_CAPACITY, CACHE_LABEL, |conn| {
        max_ts = init_connection(conn, true)?;
        Ok(())
    })?;
    Ok((fresh, max_ts))
}

pub(super) fn open_and_init_file_db(path: &Path) -> Result<(Connection, i64), rusqlite::Error> {
    let mut max_ts = 0;
    let conn = sqlite_util::open_and_init_file_db(
        path,
        SCHEMA_VERSION,
        STMT_CACHE_CAPACITY,
        CACHE_LABEL,
        |conn, is_empty| {
            max_ts = init_connection(conn, is_empty)?;
            Ok(())
        },
    )?;
    Ok((conn, max_ts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTempDir;
    use crate::tile_cache::queries::read_cache_meta_totals;

    #[test]
    fn pragmas_and_schema_version_are_configured_on_fresh_db() {
        let dir = TestTempDir::new("schema-pragmas");
        let db_path = dir.path().join("tiles.sqlite3");
        let (conn, _) = open_and_init_file_db(&db_path).expect("open fresh db");

        let page_size: i64 = conn
            .query_row("PRAGMA page_size;", [], |r| r.get(0))
            .expect("page_size");
        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
            .expect("foreign_keys");
        let user_version: i64 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("user_version");
        let busy_timeout: i64 = conn
            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
            .expect("busy_timeout");
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .expect("journal_mode");
        let auto_vacuum: i64 = conn
            .query_row("PRAGMA auto_vacuum;", [], |r| r.get(0))
            .expect("auto_vacuum");
        let cache_size: i64 = conn
            .query_row("PRAGMA cache_size;", [], |r| r.get(0))
            .expect("cache_size");

        assert_eq!(page_size, i64::from(SQLITE_PAGE_SIZE));
        assert_eq!(foreign_keys, 1);
        assert_eq!(user_version, i64::from(SCHEMA_VERSION));
        assert_eq!(busy_timeout, SQLITE_BUSY_TIMEOUT_MS as i64);
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(auto_vacuum, 2);
        assert_eq!(cache_size, WRITER_CACHE_SIZE_KIB);

        // Verify read-only pool connections also receive tuned `cache_size`.
        let ro = open_read_only_connection(&db_path).expect("open ro");
        let ro_cache_size: i64 = ro
            .query_row("PRAGMA cache_size;", [], |r| r.get(0))
            .expect("ro cache_size");
        assert_eq!(ro_cache_size, READER_CACHE_SIZE_KIB);
        assert_eq!(super::super::readers::MAX_READ_POOL_CONNS, 8);
    }

    #[test]
    fn mismatched_user_version_recreates_schema() {
        let dir = TestTempDir::new("schema-mismatch-recreate");
        let db_path = dir.path().join("tiles.sqlite3");

        {
            let stale = Connection::open(&db_path).expect("open stale db");
            stale
                .execute_batch(
                    "PRAGMA journal_mode = WAL;
                     PRAGMA user_version = 99;
                     CREATE TABLE stale_tiles (id INTEGER PRIMARY KEY, payload BLOB);
                     INSERT INTO stale_tiles VALUES (1, X'DEADBEEF');",
                )
                .expect("seed mismatched schema");
        }

        let (conn, max_ts) = open_and_init_file_db(&db_path).expect("recreate mismatched db");
        assert_eq!(max_ts, 0);
        assert_eq!(read_cache_meta_totals(&conn).expect("totals"), (0, 0));

        let page_size: i64 = conn
            .query_row("PRAGMA page_size;", [], |r| r.get(0))
            .expect("recreated page_size");
        let user_version: i64 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("recreated user_version");
        let stale_exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'stale_tiles'",
                [],
                |r| r.get(0),
            )
            .optional()
            .expect("check stale table removed");
        assert_eq!(page_size, i64::from(SQLITE_PAGE_SIZE));
        assert_eq!(user_version, i64::from(SCHEMA_VERSION));
        assert!(stale_exists.is_none());
    }
}
