//! Dedicated crash-safe SQLite WAL spatial-temporal catalog, Tier-2 hydrated
//! STAC item, and zero-RTT remote COG header probe cache (`catalog.sqlite3`).
//!
//! Kept completely separate from [`crate::TileDiskCache`] (`tiles.sqlite3`) so
//! catalog schema updates never wipe warm tile caches, compact JSON/header
//! blobs use `4 KiB` pages, and catalog writes never contend on tile-write WAL
//! locks.
//!
//! ## Concurrency & Lock Ordering
//! - File-backed reads run on a bounded pool of `SQLITE_OPEN_READ_ONLY` WAL
//!   connections (`CatalogReaderPool`, 4 readers) with ZERO synchronous
//!   `UPDATE last_used_ms` writes on read paths.
//! - Read-hit LRU recency updates buffer in memory (`CatalogTouchBuffer`) and
//!   flush opportunistically via non-blocking `writer.try_lock()`, ahead of
//!   evicting write transactions, and best-effort on [`Drop`].
//! - Lock order: `state` (writer) → `touches` (leaf). `reader_pool` is an
//!   independent leaf lock except during corruption recovery when idle readers
//!   are dropped before unlinking database files on Windows.

mod readers;
mod schema;

use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, TryLockError};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, params_from_iter};
use veldmap_core::sync::{CancelToken, lock_unpoisoned};

use crate::StorageError;
use crate::sqlite_util::{MonotonicClock, is_corrupt_sqlite_error};

use self::readers::{CatalogReaderPool, CatalogTouchBuffer, flush_touches_in_tx};
use self::schema::{STMT_CACHE_CAPACITY, init_connection, open_and_init_file_db, recreate_file_db};

/// Default byte budget for `catalog_pages` in `catalog.sqlite3` (`32 MiB`).
pub const DEFAULT_CATALOG_CACHE_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Default maximum cached Tier-2 hydrated STAC items in `stac_items`.
pub const DEFAULT_MAX_STAC_ITEMS: usize = 4_096;

/// Default byte budget for `stac_items` (`32 MiB`).
pub const DEFAULT_MAX_STAC_ITEMS_BYTES: u64 = 32 * 1024 * 1024;

/// Default maximum cached remote COG head probes in `cog_headers`.
pub const DEFAULT_MAX_COG_HEADERS: usize = 1_024;

/// Default compressed byte budget for `cog_headers` (`128 MiB`).
pub const DEFAULT_MAX_COG_HEADERS_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum single catalog page payload size admitted into SQLite (`4 MiB`).
const MAX_CATALOG_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum single hydrated STAC item JSON payload size (`1 MiB`).
const MAX_STAC_ITEM_BYTES: usize = 1024 * 1024;

/// Maximum uncompressed COG head probe size accepted/decompressed (`2 MiB`).
pub const MAX_COG_HEAD_PROBE_BYTES: usize = 2 * 1024 * 1024;

/// Maximum UTF-8 byte length for a `catalog_pages` cache key.
const MAX_CATALOG_KEY_BYTES: usize = 512;

/// Maximum UTF-8 byte length for a `stac_items` collection or item ID.
const MAX_STAC_ID_BYTES: usize = 512;

/// Maximum UTF-8 byte length for a `cog_headers` canonical URL.
const MAX_COG_URL_BYTES: usize = 2_048;

/// Maximum UTF-8 byte length for a strong RFC 9110 ETag.
const MAX_ETAG_BYTES: usize = 512;

/// Maximum IDs per SQLite `IN (...)` batch query chunk for `get_stac_items`.
const STAC_BATCH_QUERY_CHUNK: usize = 200;

/// Zstd compression level for `cog_headers.head_probe_bytes` (fast ~0.5 ms per
/// 256 KiB TIFF header while shrinking IFDs & tile offset tables by ~4–10×).
const COG_HEADER_ZSTD_LEVEL: i32 = 3;

/// Per-table LRU retention caps for [`CatalogDiskCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogCacheLimits {
    pub max_page_bytes: u64,
    pub max_stac_items: usize,
    pub max_stac_items_bytes: u64,
    pub max_cog_headers: usize,
    pub max_cog_headers_bytes: u64,
}

impl Default for CatalogCacheLimits {
    fn default() -> Self {
        Self {
            max_page_bytes: DEFAULT_CATALOG_CACHE_MAX_BYTES,
            max_stac_items: DEFAULT_MAX_STAC_ITEMS,
            max_stac_items_bytes: DEFAULT_MAX_STAC_ITEMS_BYTES,
            max_cog_headers: DEFAULT_MAX_COG_HEADERS,
            max_cog_headers_bytes: DEFAULT_MAX_COG_HEADERS_BYTES,
        }
    }
}

impl CatalogCacheLimits {
    /// Construct default limits overriding only the `catalog_pages` byte cap.
    pub const fn with_page_bytes(max_page_bytes: u64) -> Self {
        Self {
            max_page_bytes,
            max_stac_items: DEFAULT_MAX_STAC_ITEMS,
            max_stac_items_bytes: DEFAULT_MAX_STAC_ITEMS_BYTES,
            max_cog_headers: DEFAULT_MAX_COG_HEADERS,
            max_cog_headers_bytes: DEFAULT_MAX_COG_HEADERS_BYTES,
        }
    }

    /// Combined configured byte budget across all three tables.
    pub const fn total_max_bytes(&self) -> u64 {
        self.max_page_bytes
            .saturating_add(self.max_stac_items_bytes)
            .saturating_add(self.max_cog_headers_bytes)
    }
}

/// Observable utilization metrics for [`CatalogDiskCache`] across
/// `catalog_pages`, `stac_items`, and `cog_headers`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CatalogDiskStats {
    pub page_count: u64,
    pub stac_item_count: u64,
    pub cog_header_count: u64,
    pub payload_bytes: u64,
    pub max_bytes: u64,
}

/// Decoded catalog page row returned by [`CatalogDiskCache::get`].
///
/// Expired rows are NEVER deleted on read; callers inspect [`Self::is_stale`]
/// to support stale-while-revalidate online and indefinite offline serving.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogDiskEntry {
    pub payload: Vec<u8>,
    pub fetched_at_unix_secs: i64,
    pub ttl_secs: u64,
    pub expires_at_unix_secs: i64,
    pub is_stale: bool,
}

/// Cached Tier-2 hydrated STAC item row stored in `stac_items`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedStacItem {
    pub item_id: String,
    pub payload_json: Vec<u8>,
    pub fetched_at_unix_secs: i64,
}

/// Cached zero-RTT remote COG head probe row stored in `cog_headers`
/// (with `head_probe_bytes` transparently zstd-compressed in SQLite).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedCogHeader {
    pub canonical_url: String,
    pub content_length: u64,
    pub strong_etag: String,
    pub fingerprint_hex: String,
    pub head_probe_bytes: Vec<u8>,
    pub fetched_at_unix_secs: i64,
}

struct CatalogDbState {
    /// Wrapped in `Option` so corruption recovery can drop the open SQLite file
    /// handle BEFORE unlinking `catalog.sqlite3` / `-wal` / `-shm` on Windows.
    conn: Option<Connection>,
}

impl CatalogDbState {
    fn conn_mut(&mut self) -> Result<&mut Connection, StorageError> {
        self.conn
            .as_mut()
            .ok_or_else(|| StorageError::Sqlite("catalog cache connection unavailable".to_owned()))
    }
}

/// Standalone SQLite WAL spatial-temporal catalog, STAC item, and COG header
/// probe cache (`catalog.sqlite3`).
///
/// Storage-level primitive consumed by `veldmap-app` through thin adapters
/// implementing `veldmap_net::CatalogCacheStore` and `veldmap_net::CogHeaderCache`,
/// keeping middle crates free of horizontal dependencies.
pub struct CatalogDiskCache {
    path: Option<PathBuf>,
    limits: CatalogCacheLimits,
    write_gen: AtomicU64,
    clock: MonotonicClock,
    reader_pool: Option<CatalogReaderPool>,
    state: Mutex<CatalogDbState>,
    touches: CatalogTouchBuffer,
}

impl Drop for CatalogDiskCache {
    fn drop(&mut self) {
        if let Some(pool) = &self.reader_pool {
            pool.clear();
        }
        if self.touches.is_empty() {
            return;
        }
        let mut state = lock_unpoisoned(&self.state);
        self.flush_touches_best_effort(&mut state);
    }
}

impl CatalogDiskCache {
    /// Monotonically increasing write generation incremented on mutations so UI
    /// stats refresh only when `catalog.sqlite3` contents change.
    pub fn write_generation(&self) -> u64 {
        self.write_gen.load(Ordering::Acquire)
    }

    /// Open or create a file-backed `catalog.sqlite3` database at `path` with
    /// `catalog_pages` byte budget `max_bytes` and default `stac_items` /
    /// `cog_headers` caps.
    pub fn open(path: impl AsRef<Path>, max_bytes: u64) -> Result<Self, StorageError> {
        Self::open_with_limits(path, CatalogCacheLimits::with_page_bytes(max_bytes))
    }

    /// Open or create a file-backed `catalog.sqlite3` database at `path` with
    /// explicit per-table LRU [`CatalogCacheLimits`].
    pub fn open_with_limits(
        path: impl AsRef<Path>,
        limits: CatalogCacheLimits,
    ) -> Result<Self, StorageError> {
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
            reader_pool: Some(CatalogReaderPool::new(path.clone())),
            path: Some(path),
            limits,
            write_gen: AtomicU64::new(0),
            clock: MonotonicClock::new(max_ts),
            state: Mutex::new(CatalogDbState { conn: Some(conn) }),
            touches: CatalogTouchBuffer::new(),
        })
    }

    /// Open an isolated in-memory catalog cache (useful for hermetic tests).
    pub fn open_in_memory(max_bytes: u64) -> Result<Self, StorageError> {
        Self::open_in_memory_with_limits(CatalogCacheLimits::with_page_bytes(max_bytes))
    }

    /// Open an isolated in-memory catalog cache with custom per-table limits.
    pub fn open_in_memory_with_limits(limits: CatalogCacheLimits) -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);
        let max_ts = init_connection(&conn, true, false)?;
        Ok(Self {
            path: None,
            limits,
            write_gen: AtomicU64::new(0),
            clock: MonotonicClock::new(max_ts),
            reader_pool: None,
            state: Mutex::new(CatalogDbState { conn: Some(conn) }),
            touches: CatalogTouchBuffer::new(),
        })
    }

    fn recover_if_corrupt(&self, state: &mut CatalogDbState, err: &rusqlite::Error) -> bool {
        if !is_corrupt_sqlite_error(err) {
            return false;
        }
        if self.path.is_none() {
            return false;
        }
        // Hold the reader recovery barrier across writer handle close and DB
        // recreation so active and idle read-only handles are completely closed
        // before unlinking files on Windows (`ERROR_SHARING_VIOLATION`).
        let _recovery_guard = self
            .reader_pool
            .as_ref()
            .map(CatalogReaderPool::begin_recovery);
        self.recover_corrupt_under_barrier(state, err)
    }

    fn recover_corrupt_under_barrier(
        &self,
        state: &mut CatalogDbState,
        err: &rusqlite::Error,
    ) -> bool {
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
        drop(state.conn.take());
        self.touches.clear();
        match recreate_file_db(path) {
            Ok((fresh, max_ts)) => {
                state.conn = Some(fresh);
                self.clock.reset(max_ts);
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

    /// Execute a read-only query on the pooled WAL reader set when file-backed
    /// (zero writer-lock contention, zero `UPDATE` writes), or on the shared
    /// connection when in-memory, recovering cleanly if corruption is detected.
    fn with_reader<T>(
        &self,
        default_on_recover: impl FnOnce() -> T,
        f: impl FnOnce(&Connection) -> Result<T, rusqlite::Error>,
    ) -> Result<T, StorageError> {
        if let Some(pool) = &self.reader_pool {
            match pool.with_reader(f) {
                Ok(val) => Ok(val),
                Err(err) if is_corrupt_sqlite_error(&err) => {
                    let mut state = lock_unpoisoned(&self.state);
                    if self.recover_if_corrupt(&mut state, &err) {
                        Ok(default_on_recover())
                    } else {
                        Err(err.into())
                    }
                }
                Err(err) => Err(err.into()),
            }
        } else {
            let mut state = lock_unpoisoned(&self.state);
            let res = {
                let conn = state.conn_mut()?;
                f(conn)
            };
            match res {
                Ok(val) => Ok(val),
                Err(err) if self.recover_if_corrupt(&mut state, &err) => Ok(default_on_recover()),
                Err(err) => Err(err.into()),
            }
        }
    }

    fn flush_touches_best_effort(&self, state: &mut CatalogDbState) {
        if self.touches.is_empty() {
            return;
        }
        let Ok(conn) = state.conn_mut() else {
            return;
        };
        let drained = self.touches.take_all();
        if drained.is_empty() {
            return;
        }
        let res = (|| -> Result<(), rusqlite::Error> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            flush_touches_in_tx(&tx, &drained)?;
            tx.commit()
        })();
        if let Err(err) = res
            && !self.recover_if_corrupt(state, &err)
        {
            self.touches.restore(drained);
        }
    }

    /// Opportunistically flush buffered LRU touches iff the writer lock is
    /// immediately uncontended (so concurrent WAL readers never block).
    fn maybe_flush_touches_nonblocking(&self, reached_threshold: bool) {
        if !reached_threshold {
            return;
        }
        let maybe_guard = match self.state.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(mut state) = maybe_guard {
            self.flush_touches_best_effort(&mut state);
        }
    }

    /// Execute an evicting write transaction that flushes buffered LRU touches
    /// first so recently-read rows are protected from LRU eviction.
    fn with_write_tx_flushing_touches<T>(
        &self,
        state: &mut CatalogDbState,
        mut f: impl FnMut(&rusqlite::Transaction<'_>) -> Result<(T, bool), rusqlite::Error>,
    ) -> Result<T, StorageError> {
        let drained = self.touches.take_all();
        let first = {
            let conn = state.conn_mut()?;
            run_catalog_write_tx(conn, &drained, &mut f)
        };
        match first {
            Ok((out, _)) => Ok(out),
            Err(err) if self.recover_if_corrupt(state, &err) => {
                // Fresh recreated DB has no prior rows to touch; retry write once.
                let empty = readers::PendingCatalogTouches::default();
                let conn = state.conn_mut()?;
                let (out, _) = run_catalog_write_tx(conn, &empty, &mut f)?;
                Ok(out)
            }
            Err(err) => {
                self.touches.restore(drained);
                Err(err.into())
            }
        }
    }

    // =========================================================================
    // Table 1: `catalog_pages` (Stale-While-Revalidate)
    // =========================================================================

    /// Look up a cached catalog page for `cache_key` relative to `now_unix_secs`.
    ///
    /// - NEVER deletes expired rows on read; sets `is_stale = expires_at <= now_unix_secs`
    ///   so callers can render stale ticks immediately online (stale-while-revalidate)
    ///   and serve cached pages indefinitely while Offline.
    /// - NEVER executes synchronous `UPDATE last_used_ms` on the read path;
    ///   buffers LRU touches in memory for batched flushing.
    pub fn get(
        &self,
        cache_key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogDiskEntry>, StorageError> {
        if !is_valid_cache_key(cache_key) {
            return Ok(None);
        }
        let row = self.with_reader(
            || None,
            |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT payload, fetched_at_unix_secs, expires_at_unix_secs
                     FROM catalog_pages
                     WHERE cache_key = ?1",
                )?;
                stmt.query_row(params![cache_key], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .optional()
            },
        )?;

        let Some((payload, fetched_at, expires_at)) = row else {
            return Ok(None);
        };

        let reached = self.touches.record_page(cache_key, self.clock.next_ms());
        self.maybe_flush_touches_nonblocking(reached);

        let ttl_secs = expires_at.saturating_sub(fetched_at).max(0) as u64;
        let is_stale = expires_at <= now_unix_secs;
        Ok(Some(CatalogDiskEntry {
            payload,
            fetched_at_unix_secs: fetched_at,
            ttl_secs,
            expires_at_unix_secs: expires_at,
            is_stale,
        }))
    }

    /// Store `payload` under `cache_key` with soft expiration
    /// `fetched_at_unix_secs + ttl_secs`, skipping the write if `cancel` is
    /// already cancelled or if the entry exceeds size bounds.
    ///
    /// Evicts oldest LRU pages ONLY when total `catalog_pages` bytes exceed
    /// `max_page_bytes` (preserving expired pages for Offline / SWR reuse while
    /// under budget).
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
        let max_page_bytes = self.limits.max_page_bytes;
        if !is_valid_cache_key(cache_key)
            || payload.is_empty()
            || payload.len() > MAX_CATALOG_PAGE_BYTES
            || ttl_secs == 0
            || max_page_bytes == 0
            || (payload.len() as u64) > max_page_bytes
        {
            return Ok(());
        }
        let expires_at =
            fetched_at_unix_secs.saturating_add(i64::try_from(ttl_secs).unwrap_or(i64::MAX));
        let mut state = lock_unpoisoned(&self.state);
        if cancel.is_cancelled() {
            return Ok(());
        }
        self.with_write_tx_flushing_touches(&mut state, |tx| {
            let ts = self.clock.next_ms();
            let evicted = put_page_in_tx(
                tx,
                cache_key,
                payload,
                fetched_at_unix_secs,
                expires_at,
                ts,
                max_page_bytes,
            )?;
            Ok(((), evicted))
        })?;
        self.write_gen.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Explicitly delete `catalog_pages` rows whose `expires_at_unix_secs <= now_unix_secs`.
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

    // =========================================================================
    // Table 2: `stac_items` (Tier-2 Hydrated STAC Item Cache)
    // =========================================================================

    /// Batch-fetch cached Tier-2 hydrated STAC item payloads for `collection`
    /// and `item_ids` using pooled read-only WAL connections (zero write lock).
    pub fn get_stac_items(
        &self,
        collection: &str,
        item_ids: &[String],
    ) -> Result<Vec<CachedStacItem>, StorageError> {
        if !is_valid_stac_ident(collection) || item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique_ids: Vec<&str> = Vec::with_capacity(item_ids.len());
        let mut seen = HashSet::with_capacity(item_ids.len());
        for raw in item_ids {
            let trimmed = raw.trim();
            if is_valid_stac_ident(trimmed) && seen.insert(trimmed) {
                unique_ids.push(trimmed);
            }
        }
        if unique_ids.is_empty() {
            return Ok(Vec::new());
        }

        let found = self.with_reader(Vec::new, |conn| {
            let mut out = Vec::with_capacity(unique_ids.len());
            for chunk in unique_ids.chunks(STAC_BATCH_QUERY_CHUNK) {
                let placeholders = (0..chunk.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT item_id, payload_json, fetched_at_unix_secs
                     FROM stac_items
                     WHERE collection = ?1 AND item_id IN ({placeholders})"
                );
                let mut stmt = conn.prepare(&sql)?;
                let params_iter = std::iter::once(collection).chain(chunk.iter().copied());
                let rows = stmt.query_map(params_from_iter(params_iter), |r| {
                    Ok(CachedStacItem {
                        item_id: r.get(0)?,
                        payload_json: r.get(1)?,
                        fetched_at_unix_secs: r.get(2)?,
                    })
                })?;
                for row in rows {
                    out.push(row?);
                }
            }
            Ok(out)
        })?;

        if !found.is_empty() {
            let hits: Vec<(&str, i64)> = found
                .iter()
                .map(|item| (item.item_id.as_str(), self.clock.next_ms()))
                .collect();
            let reached = self.touches.record_stac_items(collection, &hits);
            self.maybe_flush_touches_nonblocking(reached);
        }
        Ok(found)
    }

    /// Persist a batch of hydrated STAC items `(item_id, payload_json, fetched_at_unix_secs)`
    /// for `collection` in a single `IMMEDIATE` transaction with bounded row
    /// and byte LRU eviction.
    pub fn put_stac_items_if_uncancelled(
        &self,
        collection: &str,
        items: &[(&str, &[u8], i64)],
        cancel: &CancelToken,
    ) -> Result<(), StorageError> {
        if cancel.is_cancelled()
            || !is_valid_stac_ident(collection)
            || items.is_empty()
            || self.limits.max_stac_items == 0
            || self.limits.max_stac_items_bytes == 0
        {
            return Ok(());
        }

        let valid: Vec<(&str, &[u8], i64)> = items
            .iter()
            .copied()
            .filter(|(id, payload, _)| {
                is_valid_stac_ident(id)
                    && !payload.is_empty()
                    && payload.len() <= MAX_STAC_ITEM_BYTES
                    && (payload.len() as u64) <= self.limits.max_stac_items_bytes
            })
            .collect();
        if valid.is_empty() {
            return Ok(());
        }

        let mut state = lock_unpoisoned(&self.state);
        if cancel.is_cancelled() {
            return Ok(());
        }
        let max_items = self.limits.max_stac_items;
        let max_bytes = self.limits.max_stac_items_bytes;
        self.with_write_tx_flushing_touches(&mut state, |tx| {
            let evicted =
                put_stac_items_in_tx(tx, collection, &valid, &self.clock, max_items, max_bytes)?;
            Ok(((), evicted))
        })?;
        self.write_gen.fetch_add(1, Ordering::Release);
        Ok(())
    }

    // =========================================================================
    // Table 3: `cog_headers` (Zero-RTT Remote COG Head Probe Cache)
    // =========================================================================

    /// Look up a cached remote COG head probe by `canonical_url` on a pooled
    /// read-only WAL connection, transparently zstd-decompressing
    /// `head_probe_bytes` with a strict `MAX_COG_HEAD_PROBE_BYTES` bound.
    pub fn get_cog_header(
        &self,
        canonical_url: &str,
    ) -> Result<Option<CachedCogHeader>, StorageError> {
        if !is_valid_cog_url(canonical_url) {
            return Ok(None);
        }
        let row = self.with_reader(
            || None,
            |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT content_length, strong_etag, fingerprint_hex,
                            head_probe_bytes, fetched_at_unix_secs
                     FROM cog_headers
                     WHERE canonical_url = ?1",
                )?;
                stmt.query_row(params![canonical_url], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .optional()
            },
        )?;

        let Some((content_len_raw, strong_etag, fingerprint_hex, compressed, fetched_at)) = row
        else {
            return Ok(None);
        };
        let Ok(content_length) = u64::try_from(content_len_raw) else {
            return Ok(None);
        };
        let Some(head_probe_bytes) = decompress_cog_header(&compressed) else {
            tracing::debug!(
                canonical_url,
                "Ignoring corrupt or oversized zstd COG head probe blob in catalog.sqlite3"
            );
            return Ok(None);
        };
        if content_length == 0
            || head_probe_bytes.is_empty()
            || (head_probe_bytes.len() as u64) > content_length
            || strong_etag.is_empty()
        {
            return Ok(None);
        }

        let reached = self
            .touches
            .record_cog_header(canonical_url, self.clock.next_ms());
        self.maybe_flush_touches_nonblocking(reached);

        Ok(Some(CachedCogHeader {
            canonical_url: canonical_url.to_owned(),
            content_length,
            strong_etag,
            fingerprint_hex,
            head_probe_bytes,
            fetched_at_unix_secs: fetched_at,
        }))
    }

    /// Compress and persist a remote COG head probe into `cog_headers` with
    /// bounded row and compressed-byte LRU eviction.
    pub fn put_cog_header_if_uncancelled(
        &self,
        header: &CachedCogHeader,
        cancel: &CancelToken,
    ) -> Result<(), StorageError> {
        if cancel.is_cancelled()
            || !is_valid_cog_url(&header.canonical_url)
            || header.content_length == 0
            || header.strong_etag.is_empty()
            || header.strong_etag.len() > MAX_ETAG_BYTES
            || header.strong_etag.bytes().any(|b| b == 0)
            || header.fingerprint_hex.len() != 64
            || header.head_probe_bytes.is_empty()
            || header.head_probe_bytes.len() > MAX_COG_HEAD_PROBE_BYTES
            || (header.head_probe_bytes.len() as u64) > header.content_length
            || i64::try_from(header.content_length).is_err()
            || self.limits.max_cog_headers == 0
            || self.limits.max_cog_headers_bytes == 0
        {
            return Ok(());
        }

        // Compress off the SQLite writer lock so concurrent writers never stall.
        let compressed = compress_cog_header(&header.head_probe_bytes)?;
        if (compressed.len() as u64) > self.limits.max_cog_headers_bytes {
            return Ok(());
        }

        let mut state = lock_unpoisoned(&self.state);
        if cancel.is_cancelled() {
            return Ok(());
        }
        let max_headers = self.limits.max_cog_headers;
        let max_bytes = self.limits.max_cog_headers_bytes;
        self.with_write_tx_flushing_touches(&mut state, |tx| {
            let ts = self.clock.next_ms();
            let evicted =
                put_cog_header_in_tx(tx, header, &compressed, ts, max_headers, max_bytes)?;
            Ok(((), evicted))
        })?;
        self.write_gen.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Delete a cached COG head probe by `canonical_url` (invoked on HTTP `412
    /// Precondition Failed`, `404 Not Found`, or corrupt TIFF header parsing).
    pub fn delete_cog_header(&self, canonical_url: &str) -> Result<bool, StorageError> {
        if !is_valid_cog_url(canonical_url) {
            return Ok(false);
        }
        let mut state = lock_unpoisoned(&self.state);
        let res = {
            let conn = state.conn_mut()?;
            let removed = conn.execute(
                "DELETE FROM cog_headers WHERE canonical_url = ?1",
                params![canonical_url],
            )?;
            Ok::<usize, rusqlite::Error>(removed)
        };
        match res {
            Ok(removed) => {
                self.touches.remove_cog_header(canonical_url);
                if removed > 0 {
                    self.write_gen.fetch_add(1, Ordering::Release);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Err(err) if self.recover_if_corrupt(&mut state, &err) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    // =========================================================================
    // Maintenance & Stats
    // =========================================================================

    /// Remove all cached pages, hydrated STAC items, and COG headers and
    /// reclaim free SQLite pages.
    pub fn clear(&self) -> Result<(), StorageError> {
        let mut state = lock_unpoisoned(&self.state);
        // Drain active/idle read-only handles across clear + vacuum (and any
        // corrupt-DB recreation) so no reader pins stale WAL snapshots or open
        // Windows file handles.
        let _recovery_guard = self
            .reader_pool
            .as_ref()
            .map(CatalogReaderPool::begin_recovery);
        let res = {
            let conn = state.conn_mut()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM catalog_pages", [])?;
            tx.execute("DELETE FROM stac_items", [])?;
            tx.execute("DELETE FROM cog_headers", [])?;
            tx.commit()?;
            let _ = conn.execute_batch("PRAGMA incremental_vacuum;");
            Ok::<(), rusqlite::Error>(())
        };
        match res {
            Ok(()) => {
                self.touches.clear();
                self.write_gen.fetch_add(1, Ordering::Release);
                Ok(())
            }
            Err(err) if self.recover_corrupt_under_barrier(&mut state, &err) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// Return current entry counts, combined stored payload bytes, and combined
    /// configured byte budget across `catalog_pages`, `stac_items`, and
    /// `cog_headers`.
    pub fn stats(&self) -> Result<CatalogDiskStats, StorageError> {
        let (pages, items, headers, total_bytes) = self.with_reader(
            || (0i64, 0i64, 0i64, 0i64),
            |conn| {
                conn.query_row(
                    "SELECT
                        (SELECT COUNT(*) FROM catalog_pages),
                        (SELECT COUNT(*) FROM stac_items),
                        (SELECT COUNT(*) FROM cog_headers),
                        (SELECT COALESCE(SUM(byte_size), 0) FROM catalog_pages)
                      + (SELECT COALESCE(SUM(byte_size), 0) FROM stac_items)
                      + (SELECT COALESCE(SUM(byte_size), 0) FROM cog_headers)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
            },
        )?;
        Ok(CatalogDiskStats {
            page_count: pages.max(0) as u64,
            stac_item_count: items.max(0) as u64,
            cog_header_count: headers.max(0) as u64,
            payload_bytes: total_bytes.max(0) as u64,
            max_bytes: self.limits.total_max_bytes(),
        })
    }
}

fn is_valid_cache_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_CATALOG_KEY_BYTES && !key.bytes().any(|b| b == 0)
}

fn is_valid_stac_ident(ident: &str) -> bool {
    !ident.is_empty() && ident.len() <= MAX_STAC_ID_BYTES && !ident.bytes().any(|b| b == 0)
}

fn is_valid_cog_url(url: &str) -> bool {
    !url.is_empty() && url.len() <= MAX_COG_URL_BYTES && !url.bytes().any(|b| b == 0)
}

fn compress_cog_header(raw: &[u8]) -> Result<Vec<u8>, StorageError> {
    zstd::bulk::compress(raw, COG_HEADER_ZSTD_LEVEL)
        .map_err(|err| StorageError::Sqlite(format!("failed to zstd-compress COG header: {err}")))
}

fn decompress_cog_header(compressed: &[u8]) -> Option<Vec<u8>> {
    if compressed.len() > MAX_COG_HEAD_PROBE_BYTES.saturating_add(4_096) {
        return None;
    }
    let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(compressed)).ok()?;
    decoder.window_log_max(21).ok()?;
    let mut raw = Vec::new();
    let cap = (MAX_COG_HEAD_PROBE_BYTES as u64).saturating_add(1);
    decoder.take(cap).read_to_end(&mut raw).ok()?;
    if raw.is_empty() || raw.len() > MAX_COG_HEAD_PROBE_BYTES {
        return None;
    }
    Some(raw)
}

fn put_page_in_tx(
    tx: &rusqlite::Transaction<'_>,
    cache_key: &str,
    payload: &[u8],
    fetched_at_unix_secs: i64,
    expires_at_unix_secs: i64,
    ts_ms: i64,
    max_bytes: u64,
) -> Result<bool, rusqlite::Error> {
    let byte_size = payload.len() as i64;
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

    let mut total_bytes: i64 = tx.query_row(
        "SELECT COALESCE(SUM(byte_size), 0) FROM catalog_pages",
        [],
        |r| r.get(0),
    )?;
    let budget = i64::try_from(max_bytes).unwrap_or(i64::MAX);
    let mut evicted = false;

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

    Ok(evicted)
}

fn put_stac_items_in_tx(
    tx: &rusqlite::Transaction<'_>,
    collection: &str,
    items: &[(&str, &[u8], i64)],
    clock: &MonotonicClock,
    max_items: usize,
    max_bytes: u64,
) -> Result<bool, rusqlite::Error> {
    let mut newest_id = "";
    {
        let mut upsert = tx.prepare_cached(
            "INSERT INTO stac_items (
                 item_id, collection, payload_json, byte_size,
                 fetched_at_unix_secs, last_used_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(collection, item_id) DO UPDATE SET
                 payload_json = excluded.payload_json,
                 byte_size = excluded.byte_size,
                 fetched_at_unix_secs = excluded.fetched_at_unix_secs,
                 last_used_ms = excluded.last_used_ms",
        )?;
        for &(item_id, payload, fetched_at) in items {
            let ts_ms = clock.next_ms();
            upsert.execute(params![
                item_id,
                collection,
                payload,
                payload.len() as i64,
                fetched_at,
                ts_ms,
            ])?;
            newest_id = item_id;
        }
    }

    let (mut total_rows, mut total_bytes): (i64, i64) = tx.query_row(
        "SELECT COUNT(*), COALESCE(SUM(byte_size), 0) FROM stac_items",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let max_rows_i64 = i64::try_from(max_items).unwrap_or(i64::MAX);
    let max_bytes_i64 = i64::try_from(max_bytes).unwrap_or(i64::MAX);
    let mut evicted = false;

    while total_rows > max_rows_i64 || total_bytes > max_bytes_i64 {
        let victim: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT collection, item_id, byte_size
                 FROM stac_items
                 WHERE NOT (collection = ?1 AND item_id = ?2)
                 ORDER BY last_used_ms ASC
                 LIMIT 1",
                params![collection, newest_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((victim_col, victim_id, victim_bytes)) = victim else {
            break;
        };
        tx.execute(
            "DELETE FROM stac_items WHERE collection = ?1 AND item_id = ?2",
            params![victim_col, victim_id],
        )?;
        total_rows = total_rows.saturating_sub(1);
        total_bytes = total_bytes.saturating_sub(victim_bytes.max(0));
        evicted = true;
    }

    Ok(evicted)
}

fn put_cog_header_in_tx(
    tx: &rusqlite::Transaction<'_>,
    header: &CachedCogHeader,
    compressed_probe: &[u8],
    ts_ms: i64,
    max_headers: usize,
    max_bytes: u64,
) -> Result<bool, rusqlite::Error> {
    let byte_size = compressed_probe.len() as i64;
    let content_length = header.content_length as i64;
    {
        let mut upsert = tx.prepare_cached(
            "INSERT INTO cog_headers (
                 canonical_url, content_length, strong_etag, fingerprint_hex,
                 head_probe_bytes, byte_size, fetched_at_unix_secs, last_used_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(canonical_url) DO UPDATE SET
                 content_length = excluded.content_length,
                 strong_etag = excluded.strong_etag,
                 fingerprint_hex = excluded.fingerprint_hex,
                 head_probe_bytes = excluded.head_probe_bytes,
                 byte_size = excluded.byte_size,
                 fetched_at_unix_secs = excluded.fetched_at_unix_secs,
                 last_used_ms = excluded.last_used_ms",
        )?;
        upsert.execute(params![
            header.canonical_url,
            content_length,
            header.strong_etag,
            header.fingerprint_hex,
            compressed_probe,
            byte_size,
            header.fetched_at_unix_secs,
            ts_ms,
        ])?;
    }

    let (mut total_rows, mut total_bytes): (i64, i64) = tx.query_row(
        "SELECT COUNT(*), COALESCE(SUM(byte_size), 0) FROM cog_headers",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let max_rows_i64 = i64::try_from(max_headers).unwrap_or(i64::MAX);
    let max_bytes_i64 = i64::try_from(max_bytes).unwrap_or(i64::MAX);
    let mut evicted = false;

    while total_rows > max_rows_i64 || total_bytes > max_bytes_i64 {
        let victim: Option<(String, i64)> = tx
            .query_row(
                "SELECT canonical_url, byte_size
                 FROM cog_headers
                 WHERE canonical_url != ?1
                 ORDER BY last_used_ms ASC
                 LIMIT 1",
                params![header.canonical_url],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((victim_url, victim_bytes)) = victim else {
            break;
        };
        tx.execute(
            "DELETE FROM cog_headers WHERE canonical_url = ?1",
            params![victim_url],
        )?;
        total_rows = total_rows.saturating_sub(1);
        total_bytes = total_bytes.saturating_sub(victim_bytes.max(0));
        evicted = true;
    }

    Ok(evicted)
}

fn run_catalog_write_tx<T, F>(
    conn: &mut Connection,
    touches: &readers::PendingCatalogTouches,
    op: &mut F,
) -> Result<(T, bool), rusqlite::Error>
where
    F: FnMut(&rusqlite::Transaction<'_>) -> Result<(T, bool), rusqlite::Error>,
{
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    flush_touches_in_tx(&tx, touches)?;
    let (out, evicted) = op(&tx)?;
    tx.commit()?;
    if evicted {
        let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
    }
    Ok((out, evicted))
}

#[cfg(test)]
#[path = "catalog_cache_tests.rs"]
mod tests;
