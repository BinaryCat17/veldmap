//! Bounded read-only WAL connection pool and debounced LRU touch buffer for
//! [`super::CatalogDiskCache`], keeping catalog/item/header reads strictly
//! non-blocking with zero synchronous `UPDATE last_used_ms` on read paths.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};

use rusqlite::{Connection, Transaction, params};
use veldmap_core::sync::{lock_unpoisoned, wait_unpoisoned};

use super::schema::open_read_only_connection;

/// Maximum concurrent and retained read-only WAL connections for `catalog.sqlite3`.
pub(super) const MAX_CATALOG_READ_POOL_CONNS: usize = 4;

/// Number of buffered read-hit LRU touches across all three catalog tables
/// before attempting a non-blocking opportunistic flush.
pub(super) const CATALOG_TOUCH_FLUSH_THRESHOLD: usize = 32;

struct ReaderPoolState {
    idle: Vec<Connection>,
    active: usize,
    generation: u64,
    recovering: bool,
}

struct ActiveReaderGuard<'a> {
    pool: &'a CatalogReaderPool,
    conn: Option<Connection>,
    generation: u64,
    keep: bool,
}

impl Drop for ActiveReaderGuard<'_> {
    fn drop(&mut self) {
        let mut state = lock_unpoisoned(&self.pool.state);
        if self.keep
            && !state.recovering
            && state.generation == self.generation
            && state.idle.len() < MAX_CATALOG_READ_POOL_CONNS
            && let Some(conn) = self.conn.take()
        {
            state.idle.push(conn);
        } else {
            // Explicitly drop the SQLite handle BEFORE decrementing `active`
            // and notifying `begin_recovery` so Windows never races an open
            // reader handle during file unlink (`ERROR_SHARING_VIOLATION`).
            drop(self.conn.take());
        }
        state.active = state.active.saturating_sub(1);
        if state.active == 0 {
            self.pool.cvar.notify_all();
        } else {
            self.pool.cvar.notify_one();
        }
    }
}

/// Exclusive recovery/maintenance barrier returned by
/// [`CatalogReaderPool::begin_recovery`]. While held, no read-only SQLite
/// connection is open or pooled (`active == 0` and `idle.is_empty()`), and new
/// readers block cleanly until drop.
pub(super) struct RecoveryGuard<'a> {
    pool: &'a CatalogReaderPool,
}

impl Drop for RecoveryGuard<'_> {
    fn drop(&mut self) {
        let mut state = lock_unpoisoned(&self.pool.state);
        state.recovering = false;
        self.pool.cvar.notify_all();
    }
}

pub(super) struct CatalogReaderPool {
    db_path: PathBuf,
    state: Mutex<ReaderPoolState>,
    cvar: Condvar,
}

impl CatalogReaderPool {
    pub(super) fn new(db_path: PathBuf) -> Self {
        Self {
            db_path,
            state: Mutex::new(ReaderPoolState {
                idle: Vec::with_capacity(MAX_CATALOG_READ_POOL_CONNS),
                active: 0,
                generation: 0,
                recovering: false,
            }),
            cvar: Condvar::new(),
        }
    }

    pub(super) fn clear(&self) {
        let mut state = lock_unpoisoned(&self.state);
        state.generation = state.generation.wrapping_add(1);
        state.idle.clear();
    }

    /// Block new readers, bump the handle generation, drop all idle handles,
    /// and wait until all in-flight readers close their handles (`active == 0`).
    pub(super) fn begin_recovery(&self) -> RecoveryGuard<'_> {
        let mut state = lock_unpoisoned(&self.state);
        while state.recovering {
            state = wait_unpoisoned(&self.cvar, state);
        }
        state.recovering = true;
        state.generation = state.generation.wrapping_add(1);
        state.idle.clear();
        while state.active > 0 {
            state = wait_unpoisoned(&self.cvar, state);
        }
        RecoveryGuard { pool: self }
    }

    pub(super) fn with_reader<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, rusqlite::Error>,
    ) -> Result<T, rusqlite::Error> {
        let (pooled, generation) = {
            let mut state = lock_unpoisoned(&self.state);
            while state.recovering || state.active >= MAX_CATALOG_READ_POOL_CONNS {
                state = wait_unpoisoned(&self.cvar, state);
            }
            state.active += 1;
            let generation = state.generation;
            (state.idle.pop(), generation)
        };

        let mut guard = ActiveReaderGuard {
            pool: self,
            conn: pooled,
            generation,
            keep: false,
        };

        let conn: &Connection = match &mut guard.conn {
            Some(conn) => conn,
            slot @ None => slot.insert(open_read_only_connection(&self.db_path)?),
        };
        let result = f(conn);
        if result.is_ok() {
            guard.keep = true;
        }
        result
    }
}

#[derive(Default)]
pub(super) struct PendingCatalogTouches {
    pub(super) pages: HashMap<String, i64>,
    pub(super) stac_items: HashMap<(String, String), i64>,
    pub(super) cog_headers: HashMap<String, i64>,
}

impl PendingCatalogTouches {
    pub(super) fn len(&self) -> usize {
        self.pages.len() + self.stac_items.len() + self.cog_headers.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.stac_items.is_empty() && self.cog_headers.is_empty()
    }
}

/// Debounced in-memory LRU touch buffer across `catalog_pages`, `stac_items`,
/// and `cog_headers`.
///
/// Lock ordering: whenever both `writer` and `pending` are held simultaneously,
/// `writer` MUST be acquired first. Recording a touch acquires `pending` as a
/// standalone leaf lock and releases it before attempting `writer.try_lock()`.
pub(super) struct CatalogTouchBuffer {
    pending: Mutex<PendingCatalogTouches>,
}

impl CatalogTouchBuffer {
    pub(super) fn new() -> Self {
        Self {
            pending: Mutex::new(PendingCatalogTouches::default()),
        }
    }

    pub(super) fn record_page(&self, cache_key: &str, ts_ms: i64) -> bool {
        let mut guard = lock_unpoisoned(&self.pending);
        if let Some(prev) = guard.pages.get_mut(cache_key) {
            *prev = (*prev).max(ts_ms);
        } else {
            guard.pages.insert(cache_key.to_owned(), ts_ms);
        }
        guard.len() >= CATALOG_TOUCH_FLUSH_THRESHOLD
    }

    pub(super) fn record_stac_items(&self, collection: &str, hits: &[(&str, i64)]) -> bool {
        if hits.is_empty() {
            return false;
        }
        let mut guard = lock_unpoisoned(&self.pending);
        for &(item_id, ts_ms) in hits {
            let key = (collection.to_owned(), item_id.to_owned());
            guard
                .stac_items
                .entry(key)
                .and_modify(|prev| *prev = (*prev).max(ts_ms))
                .or_insert(ts_ms);
        }
        guard.len() >= CATALOG_TOUCH_FLUSH_THRESHOLD
    }

    pub(super) fn record_cog_header(&self, canonical_url: &str, ts_ms: i64) -> bool {
        let mut guard = lock_unpoisoned(&self.pending);
        if let Some(prev) = guard.cog_headers.get_mut(canonical_url) {
            *prev = (*prev).max(ts_ms);
        } else {
            guard.cog_headers.insert(canonical_url.to_owned(), ts_ms);
        }
        guard.len() >= CATALOG_TOUCH_FLUSH_THRESHOLD
    }

    pub(super) fn remove_cog_header(&self, canonical_url: &str) {
        lock_unpoisoned(&self.pending)
            .cog_headers
            .remove(canonical_url);
    }

    pub(super) fn take_all(&self) -> PendingCatalogTouches {
        std::mem::take(&mut *lock_unpoisoned(&self.pending))
    }

    pub(super) fn restore(&self, touches: PendingCatalogTouches) {
        if touches.is_empty() {
            return;
        }
        let mut guard = lock_unpoisoned(&self.pending);
        for (k, ts) in touches.pages {
            guard
                .pages
                .entry(k)
                .and_modify(|prev| *prev = (*prev).max(ts))
                .or_insert(ts);
        }
        for (k, ts) in touches.stac_items {
            guard
                .stac_items
                .entry(k)
                .and_modify(|prev| *prev = (*prev).max(ts))
                .or_insert(ts);
        }
        for (k, ts) in touches.cog_headers {
            guard
                .cog_headers
                .entry(k)
                .and_modify(|prev| *prev = (*prev).max(ts))
                .or_insert(ts);
        }
    }

    pub(super) fn clear(&self) {
        let mut guard = lock_unpoisoned(&self.pending);
        guard.pages.clear();
        guard.stac_items.clear();
        guard.cog_headers.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        lock_unpoisoned(&self.pending).is_empty()
    }
}

pub(super) fn flush_touches_in_tx(
    tx: &Transaction<'_>,
    touches: &PendingCatalogTouches,
) -> Result<(), rusqlite::Error> {
    if !touches.pages.is_empty() {
        let mut stmt = tx.prepare_cached(
            "UPDATE catalog_pages
             SET last_used_ms = MAX(last_used_ms, ?1)
             WHERE cache_key = ?2",
        )?;
        for (key, &ts) in &touches.pages {
            let _ = stmt.execute(params![ts, key])?;
        }
    }
    if !touches.stac_items.is_empty() {
        let mut stmt = tx.prepare_cached(
            "UPDATE stac_items
             SET last_used_ms = MAX(last_used_ms, ?1)
             WHERE collection = ?2 AND item_id = ?3",
        )?;
        for ((collection, item_id), &ts) in &touches.stac_items {
            let _ = stmt.execute(params![ts, collection, item_id])?;
        }
    }
    if !touches.cog_headers.is_empty() {
        let mut stmt = tx.prepare_cached(
            "UPDATE cog_headers
             SET last_used_ms = MAX(last_used_ms, ?1)
             WHERE canonical_url = ?2",
        )?;
        for (url, &ts) in &touches.cog_headers {
            let _ = stmt.execute(params![ts, url])?;
        }
    }
    Ok(())
}
