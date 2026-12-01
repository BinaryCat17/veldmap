//! Shared in-memory mock stores for `veldmap-net` integration tests.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_core::tile::{PlanetaryScheme, QuadTileId};
use veldmap_net::{
    BlobLease, BlobStoreError, CatalogCacheEntry, CatalogCacheError, CatalogCacheStore,
    TileBlobStore,
};

#[derive(Default)]
pub(crate) struct InMemoryCatalogStore {
    entries: Mutex<HashMap<String, CatalogCacheEntry>>,
    puts: AtomicUsize,
    gets: AtomicUsize,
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
        self.gets.fetch_add(1, Ordering::SeqCst);
        let guard = lock_unpoisoned(&self.entries);
        let Some(entry) = guard.get(key) else {
            return Ok(None);
        };
        let expires_at = entry
            .fetched_at_unix_secs
            .saturating_add(entry.ttl_secs as i64);
        if expires_at <= now_unix_secs {
            return Ok(None);
        }
        Ok(Some(entry.clone()))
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
            },
        );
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
