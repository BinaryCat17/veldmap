//! Shared in-memory mock stores for `veldmap-net` integration tests.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_core::tile::{PlanetaryScheme, QuadTileId};
use veldmap_net::{
    BlobLease, BlobStoreError, CachedHydratedItem, CatalogCacheEntry, CatalogCacheError,
    CatalogCacheStore, CogHeaderCache, CogHeaderCacheEntry, CogHeaderCacheError, TileBlobStore,
};

#[derive(Default)]
pub(crate) struct InMemoryCatalogStore {
    entries: Mutex<HashMap<String, CatalogCacheEntry>>,
    hydrated: Mutex<HashMap<(String, String), CachedHydratedItem>>,
    puts: AtomicUsize,
    gets: AtomicUsize,
    hydrated_puts: AtomicUsize,
}

impl InMemoryCatalogStore {
    pub(crate) fn get_raw(&self, key: &str) -> Option<CatalogCacheEntry> {
        lock_unpoisoned(&self.entries).get(key).cloned()
    }

    pub(crate) fn contains_key(&self, key: &str) -> bool {
        lock_unpoisoned(&self.entries).contains_key(key)
    }

    pub(crate) fn puts(&self) -> usize {
        self.puts.load(Ordering::SeqCst)
    }

    pub(crate) fn hydrated_puts(&self) -> usize {
        self.hydrated_puts.load(Ordering::SeqCst)
    }

    pub(crate) fn seed_raw(
        &self,
        key: &str,
        payload: &[u8],
        fetched_at_unix_secs: i64,
        ttl_secs: u64,
    ) {
        lock_unpoisoned(&self.entries).insert(
            key.to_owned(),
            CatalogCacheEntry {
                payload: payload.to_vec(),
                fetched_at_unix_secs,
                ttl_secs,
                is_stale: false,
            },
        );
    }
}

impl CatalogCacheStore for InMemoryCatalogStore {
    fn get(
        &self,
        key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogCacheEntry>, CatalogCacheError> {
        let Some(entry) = self.get_stale_ok(key, now_unix_secs)? else {
            return Ok(None);
        };
        if entry.is_stale {
            return Ok(None);
        }
        Ok(Some(entry))
    }

    fn get_stale_ok(
        &self,
        key: &str,
        now_unix_secs: i64,
    ) -> Result<Option<CatalogCacheEntry>, CatalogCacheError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        let guard = lock_unpoisoned(&self.entries);
        let Some(entry) = guard.get(key) else {
            return Ok(None);
        };
        let expires_at = entry
            .fetched_at_unix_secs
            .saturating_add(i64::try_from(entry.ttl_secs).unwrap_or(i64::MAX));
        let mut out = entry.clone();
        out.is_stale = expires_at <= now_unix_secs;
        Ok(Some(out))
    }

    fn put(
        &self,
        key: &str,
        payload: &[u8],
        fetched_at_unix_secs: i64,
        ttl_secs: u64,
        cancel: &CancelToken,
    ) -> Result<(), CatalogCacheError> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        self.puts.fetch_add(1, Ordering::SeqCst);
        lock_unpoisoned(&self.entries).insert(
            key.to_owned(),
            CatalogCacheEntry {
                payload: payload.to_vec(),
                fetched_at_unix_secs,
                ttl_secs,
                is_stale: false,
            },
        );
        Ok(())
    }

    fn get_hydrated_items(
        &self,
        collection: &str,
        item_ids: &[String],
    ) -> Result<Vec<CachedHydratedItem>, CatalogCacheError> {
        let guard = lock_unpoisoned(&self.hydrated);
        let mut out = Vec::new();
        for id in item_ids {
            if let Some(entry) = guard.get(&(collection.to_owned(), id.clone())) {
                out.push(entry.clone());
            }
        }
        Ok(out)
    }

    fn put_hydrated_items(
        &self,
        collection: &str,
        items: &[CachedHydratedItem],
        cancel: &CancelToken,
    ) -> Result<(), CatalogCacheError> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        self.hydrated_puts.fetch_add(items.len(), Ordering::SeqCst);
        let mut guard = lock_unpoisoned(&self.hydrated);
        for item in items {
            guard.insert((collection.to_owned(), item.item_id.clone()), item.clone());
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct InMemoryCogHeaderCache {
    entries: Mutex<HashMap<String, CogHeaderCacheEntry>>,
    invalidations: AtomicUsize,
}

impl InMemoryCogHeaderCache {
    pub(crate) fn contains(&self, canonical_url: &str) -> bool {
        lock_unpoisoned(&self.entries).contains_key(canonical_url)
    }

    pub(crate) fn invalidations(&self) -> usize {
        self.invalidations.load(Ordering::SeqCst)
    }
}

impl CogHeaderCache for InMemoryCogHeaderCache {
    fn get(&self, canonical_url: &str) -> Result<Option<CogHeaderCacheEntry>, CogHeaderCacheError> {
        Ok(lock_unpoisoned(&self.entries).get(canonical_url).cloned())
    }

    fn put(
        &self,
        entry: &CogHeaderCacheEntry,
        cancel: &CancelToken,
    ) -> Result<(), CogHeaderCacheError> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        lock_unpoisoned(&self.entries).insert(entry.canonical_url.clone(), entry.clone());
        Ok(())
    }

    fn invalidate(&self, canonical_url: &str) -> Result<(), CogHeaderCacheError> {
        self.invalidations.fetch_add(1, Ordering::SeqCst);
        lock_unpoisoned(&self.entries).remove(canonical_url);
        Ok(())
    }
}

type BlobMapKey = (String, PlanetaryScheme, u8, u32, u32);

#[derive(Default)]
pub(crate) struct InMemoryBlobStore {
    map: Mutex<HashMap<BlobMapKey, (u64, Vec<u8>)>>,
    next_rev: AtomicUsize,
}

impl InMemoryBlobStore {
    pub(crate) fn has_entry(&self, source_key: &str, id: QuadTileId) -> bool {
        lock_unpoisoned(&self.map).contains_key(&(
            source_key.to_owned(),
            id.scheme,
            id.level,
            id.x,
            id.y,
        ))
    }

    pub(crate) fn seed(&self, source_key: &str, id: QuadTileId, payload: &[u8]) {
        self.put(source_key, id, payload, &CancelToken::new())
            .expect("seed blob");
    }
}

impl TileBlobStore for InMemoryBlobStore {
    fn get(
        &self,
        source_key: &str,
        id: QuadTileId,
    ) -> Result<Option<(Vec<u8>, BlobLease)>, BlobStoreError> {
        let key = (source_key.to_owned(), id.scheme, id.level, id.x, id.y);
        let map = lock_unpoisoned(&self.map);
        Ok(map
            .get(&key)
            .map(|(rev, bytes)| (bytes.clone(), BlobLease::new((key, *rev)))))
    }

    fn touch(&self, _lease: BlobLease) {}

    fn put(
        &self,
        source_key: &str,
        id: QuadTileId,
        payload: &[u8],
        cancel: &CancelToken,
    ) -> Result<(), BlobStoreError> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let rev = self.next_rev.fetch_add(1, Ordering::AcqRel) as u64 + 1;
        let mut map = lock_unpoisoned(&self.map);
        map.insert(
            (source_key.to_owned(), id.scheme, id.level, id.x, id.y),
            (rev, payload.to_vec()),
        );
        Ok(())
    }

    fn delete(&self, lease: BlobLease) -> Result<(), BlobStoreError> {
        let Some((key, expected_rev)) = lease.downcast::<(BlobMapKey, u64)>() else {
            return Ok(());
        };
        let mut map = lock_unpoisoned(&self.map);
        if map.get(&key).is_some_and(|(rev, _)| *rev == expected_rev) {
            map.remove(&key);
        }
        Ok(())
    }
}
