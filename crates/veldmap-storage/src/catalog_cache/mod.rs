//! Dedicated crash-safe SQLite WAL spatial-temporal catalog page cache
//! (`catalog.sqlite3`).
//!
//! Kept completely separate from [`crate::TileDiskCache`] (`tiles.sqlite3`) so
//! catalog schema updates never wipe warm tile caches, small JSON catalog pages
//! use standard `4 KiB` pages, and catalog writes never contend on tile-write
//! WAL locks.

mod schema;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use veldmap_core::sync::{CancelToken, lock_unpoisoned};

use crate::StorageError;
use crate::sqlite_util::{advance_monotonic_ms, is_corrupt_sqlite_error};

use self::schema::{init_connection, open_and_init_file_db, recreate_file_db};

/// Default byte budget for `catalog.sqlite3` (`32 MiB`).
pub const DEFAULT_CATALOG_CACHE_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum single catalog page payload size admitted into SQLite (`4 MiB`).
const MAX_CATALOG_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum UTF-8 byte length for a catalog cache key.
const MAX_CATALOG_KEY_BYTES: usize = 512;

/// Observable utilization metrics for [`CatalogDiskCache`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CatalogDiskStats {
    pub page_count: u64,
    pub payload_bytes: u64,
    pub max_bytes: u64,
}

/// Decoded catalog page row returned by [`CatalogDiskCache::get`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogDiskEntry {
    pub payload: Vec<u8>,
    pub fetched_at_unix_secs: i64,
    pub ttl_secs: u64,
}

struct CatalogDbState {
    /// Wrapped in `Option` so corruption recovery can drop the open SQLite file
    /// handle BEFORE unlinking `catalog.sqlite3` / `-wal` / `-shm` on Windows.
    conn: Option<Connection>,
    last_ts_ms: i64,
}

impl CatalogDbState {
    fn conn_mut(&mut self) -> Result<&mut Connection, StorageError> {
        self.conn
            .as_mut()
            .ok_or_else(|| StorageError::Sqlite("catalog cache connection unavailable".to_owned()))
    }

    fn next_ts_ms(&mut self) -> i64 {
        let next = advance_monotonic_ms(self.last_ts_ms);
        self.last_ts_ms = next;
        next
    }
}

/// Standalone SQLite WAL spatial-temporal catalog cache (`catalog.sqlite3`).
///
/// Storage-level primitive consumed by `veldmap-app` through a thin adapter
/// implementing `veldmap_net::CatalogCacheStore`, keeping middle crates free of
/// horizontal dependencies.
pub struct CatalogDiskCache {
    path: Option<PathBuf>,
    max_bytes: u64,
    write_gen: AtomicU64,
    state: Mutex<CatalogDbState>,
}

impl CatalogDiskCache {
    /// Monotonically increasing write generation incremented on mutations
    /// (`put_if_uncancelled`, `prune_expired`, `clear`, and corruption recovery)
    /// so UI stats refresh only when catalog disk contents change.
    pub fn write_generation(&self) -> u64 {
        self.write_gen.load(Ordering::Acquire)
    }

    /// Open or create a file-backed `catalog.sqlite3` database at `path` with
    /// byte-budget cap `max_bytes`.
    pub fn open(path: impl AsRef<Path>, max_bytes: u64) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let (conn, max_ts) = match open_and_init_file_db(&path) {
            Ok(pair) => pair,
            Err(err) if is_corrupt_sqlite_error(&err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "Corrupt SQLite catalog cache detected; recreating clean cache"
                );
                recreate_file_db(&path)?
            }
            Err(err) => return Err(err.into()),
        };

        Ok(Self {
            path: Some(path),
            max_bytes,
            write_gen: AtomicU64::new(0),
            state: Mutex::new(CatalogDbState {
                conn: Some(conn),
                last_ts_ms: max_ts,
            }),
        })
    }

    /// Open an isolated in-memory catalog cache (useful for hermetic tests).
    pub fn open_in_memory(max_bytes: u64) -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        conn.set_prepared_statement_cache_capacity(16);
        let max_ts = init_connection(&conn, true, false)?;
        Ok(Self {
            path: None,
            max_bytes,
            write_gen: AtomicU64::new(0),
            state: Mutex::new(CatalogDbState {
                conn: Some(conn),
                last_ts_ms: max_ts,
            }),
        })
    }

    fn recover_if_corrupt(&self, state: &mut CatalogDbState, err: &rusqlite::Error) -> bool {
        if !is_corrupt_sqlite_error(err) {
            return false;
        }
        let Some(path) = &self.path else {
            return false;
        };
        tracing::warn!(
            path = %path.display(),
            error = %err,
            "SQLite catalog cache corruption encountered during operation; recreating"
        );
        // Explicitly close the corrupt handle before unlinking files so Windows
        // does not fail with ERROR_SHARING_VIOLATION.
        drop(state.conn.take());
        match recreate_file_db(path) {
            Ok((fresh, max_ts)) => {
                state.conn = Some(fresh);
                state.last_ts_ms = max_ts;
                self.write_gen.fetch_add(1, Ordering::Release);
                true
            }
            Err(recreate_err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %recreate_err,
                    "Failed to recreate corrupt catalog cache"
                );
                false
            }
        }
    }

    /// Look up a fresh cached catalog page for `cache_key` relative to
    /// `now_unix_secs`.
    ///
    /// Expired entries are deleted on read and return `Ok(None)`. Fresh hits
    /// update `last_used_ms` for LRU retention.
    pub fn get(
        &self,
        cache_key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogDiskEntry>, StorageError> {
        if !is_valid_cache_key(cache_key) {
            return Ok(None);
        }
        let mut state = lock_unpoisoned(&self.state);
        self.get_with_recovery(&mut state, cache_key, now_unix_secs)
    }

    /// Look up a fresh cached catalog page with full corruption recovery.
    fn get_with_recovery(
        &self,
        state: &mut CatalogDbState,
        cache_key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogDiskEntry>, StorageError> {
        let ts = state.next_ts_ms();
        let conn = state.conn_mut()?;
        match get_inner_conn(conn, cache_key, now_unix_secs, ts) {
            Ok(entry) => Ok(entry),
            Err(err) if self.recover_if_corrupt(state, &err) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Store `payload` under `cache_key` with expiration
    /// `fetched_at_unix_secs + ttl_secs`, skipping the write if `cancel` is
    /// already cancelled or if the entry exceeds size bounds.
    pub fn put_if_uncancelled(
        &self,
        cache_key: &str,
        payload: &[u8],
        fetched_at_unix_secs: i64,
        ttl_secs: u64,
        cancel: &CancelToken,
    ) -> Result<(), StorageError> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        if !is_valid_cache_key(cache_key)
            || payload.is_empty()
            || payload.len() > MAX_CATALOG_PAGE_BYTES
            || ttl_secs == 0
            || self.max_bytes == 0
            || (payload.len() as u64) > self.max_bytes
        {
            return Ok(());
        }
        let expires_at =
            fetched_at_unix_secs.saturating_add(i64::try_from(ttl_secs).unwrap_or(i64::MAX));
        let mut state = lock_unpoisoned(&self.state);
        if cancel.is_cancelled() {
            return Ok(());
        }
        let ts = state.next_ts_ms();
        let res = {
            let conn = state.conn_mut()?;
            put_inner_conn(
                conn,
                cache_key,
                payload,
                fetched_at_unix_secs,
                expires_at,
                ts,
                self.max_bytes,
            )
        };
        match res {
            Ok(()) => {
                self.write_gen.fetch_add(1, Ordering::Release);
                Ok(())
            }
            Err(err) if self.recover_if_corrupt(&mut state, &err) => {
                let ts_retry = state.next_ts_ms();
                let conn = state.conn_mut()?;
                put_inner_conn(
                    conn,
                    cache_key,
                    payload,
                    fetched_at_unix_secs,
                    expires_at,
                    ts_retry,
                    self.max_bytes,
                )
                .map_err(StorageError::from)?;
                self.write_gen.fetch_add(1, Ordering::Release);
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Delete all rows whose `expires_at_unix_secs <= now_unix_secs`.
    pub fn prune_expired(&self, now_unix_secs: i64) -> Result<usize, StorageError> {
        let mut state = lock_unpoisoned(&self.state);
        let res = {
            let conn = state.conn_mut()?;
            let removed = conn.execute(
                "DELETE FROM catalog_pages WHERE expires_at_unix_secs <= ?1",
                params![now_unix_secs],
            )?;
            if removed > 0 {
                let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
            }
            Ok::<usize, rusqlite::Error>(removed)
        };
        match res {
            Ok(removed) => {
                if removed > 0 {
                    self.write_gen.fetch_add(1, Ordering::Release);
                }
                Ok(removed)
            }
            Err(err) if self.recover_if_corrupt(&mut state, &err) => Ok(0),
            Err(err) => Err(err.into()),
        }
    }

    /// Remove all cached catalog pages and reclaim free pages.
    pub fn clear(&self) -> Result<(), StorageError> {
        let mut state = lock_unpoisoned(&self.state);
        let res = {
            let conn = state.conn_mut()?;
            conn.execute("DELETE FROM catalog_pages", [])?;
            let _ = conn.execute_batch("PRAGMA incremental_vacuum;");
            Ok::<(), rusqlite::Error>(())
        };
        match res {
            Ok(()) => {
                self.write_gen.fetch_add(1, Ordering::Release);
                Ok(())
            }
            Err(err) if self.recover_if_corrupt(&mut state, &err) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// Return current page count, payload bytes, and configured byte budget.
    pub fn stats(&self) -> Result<CatalogDiskStats, StorageError> {
        let mut state = lock_unpoisoned(&self.state);
        let res = {
            let conn = state.conn_mut()?;
            conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(byte_size), 0) FROM catalog_pages",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
        };
        let (count, bytes) = match res {
            Ok(pair) => pair,
            Err(err) if self.recover_if_corrupt(&mut state, &err) => (0, 0),
            Err(err) => return Err(err.into()),
        };
        Ok(CatalogDiskStats {
            page_count: count.max(0) as u64,
            payload_bytes: bytes.max(0) as u64,
            max_bytes: self.max_bytes,
        })
    }
}

fn is_valid_cache_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_CATALOG_KEY_BYTES && !key.bytes().any(|b| b == 0)
}

fn get_inner_conn(
    conn: &Connection,
    cache_key: &str,
    now_unix_secs: i64,
    touch_ts_ms: i64,
) -> Result<Option<CatalogDiskEntry>, rusqlite::Error> {
    let row: Option<(Vec<u8>, i64, i64)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT payload, fetched_at_unix_secs, expires_at_unix_secs
             FROM catalog_pages
             WHERE cache_key = ?1",
        )?;
        stmt.query_row(params![cache_key], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?
    };

    let Some((payload, fetched_at, expires_at)) = row else {
        return Ok(None);
    };

    if expires_at <= now_unix_secs {
        let mut del = conn.prepare_cached("DELETE FROM catalog_pages WHERE cache_key = ?1")?;
        let _ = del.execute(params![cache_key])?;
        return Ok(None);
    }

    {
        let mut touch =
            conn.prepare_cached("UPDATE catalog_pages SET last_used_ms = ?1 WHERE cache_key = ?2")?;
        let _ = touch.execute(params![touch_ts_ms, cache_key])?;
    }

    let ttl_secs = expires_at.saturating_sub(fetched_at).max(0) as u64;
    Ok(Some(CatalogDiskEntry {
        payload,
        fetched_at_unix_secs: fetched_at,
        ttl_secs,
    }))
}

fn put_inner_conn(
    conn: &mut Connection,
    cache_key: &str,
    payload: &[u8],
    fetched_at_unix_secs: i64,
    expires_at_unix_secs: i64,
    ts_ms: i64,
    max_bytes: u64,
) -> Result<(), rusqlite::Error> {
    let byte_size = payload.len() as i64;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        let mut upsert = tx.prepare_cached(
            "INSERT INTO catalog_pages (
                 cache_key, payload, byte_size, fetched_at_unix_secs,
                 expires_at_unix_secs, last_used_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(cache_key) DO UPDATE SET
                 payload = excluded.payload,
                 byte_size = excluded.byte_size,
                 fetched_at_unix_secs = excluded.fetched_at_unix_secs,
                 expires_at_unix_secs = excluded.expires_at_unix_secs,
                 last_used_ms = excluded.last_used_ms",
        )?;
        upsert.execute(params![
            cache_key,
            payload,
            byte_size,
            fetched_at_unix_secs,
            expires_at_unix_secs,
            ts_ms,
        ])?;
    }

    let mut evicted = false;
    // Prune already-expired entries first before evicting fresh LRU pages.
    let expired_removed = tx.execute(
        "DELETE FROM catalog_pages WHERE expires_at_unix_secs <= ?1 AND cache_key != ?2",
        params![fetched_at_unix_secs, cache_key],
    )?;
    if expired_removed > 0 {
        evicted = true;
    }

    let mut total_bytes: i64 = tx.query_row(
        "SELECT COALESCE(SUM(byte_size), 0) FROM catalog_pages",
        [],
        |r| r.get(0),
    )?;
    let budget = i64::try_from(max_bytes).unwrap_or(i64::MAX);

    while total_bytes > budget {
        let victim: Option<(String, i64)> = tx
            .query_row(
                "SELECT cache_key, byte_size
                 FROM catalog_pages
                 WHERE cache_key != ?1
                 ORDER BY last_used_ms ASC
                 LIMIT 1",
                params![cache_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((victim_key, victim_bytes)) = victim else {
            break;
        };
        tx.execute(
            "DELETE FROM catalog_pages WHERE cache_key = ?1",
            params![victim_key],
        )?;
        total_bytes = total_bytes.saturating_sub(victim_bytes.max(0));
        evicted = true;
    }

    tx.commit()?;
    if evicted {
        let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
    }
    Ok(())
}

#[cfg(test)]
#[path = "catalog_cache_tests.rs"]
mod tests;
