//! Unit tests for [`CatalogDiskCache`] (`catalog.sqlite3`).

use rusqlite::Connection;
use veldmap_core::sync::{CancelToken, lock_unpoisoned};

use crate::StoragePaths;
use crate::test_support::TestTempDir;
use crate::tile_cache::{DiskTileKey, TileBlobEncoding, TileDiskCache};

use super::schema::{CATALOG_SCHEMA_VERSION, CATALOG_SQLITE_PAGE_SIZE};
use super::{CatalogDiskCache, DEFAULT_CATALOG_CACHE_MAX_BYTES};

#[test]
fn put_get_and_ttl_expiry_round_trip() {
    let dir = TestTempDir::new("catalog-cache-ttl");
    let db_path = dir.path().join("catalog.sqlite3");
    let cache = CatalogDiskCache::open(&db_path, DEFAULT_CATALOG_CACHE_MAX_BYTES).expect("open");
    let cancel = CancelToken::new();

    let payload = br#"{"v":1,"items":[{"id":"S2A_1"}]}"#;
    cache
        .put_if_uncancelled("k1", payload, 1_000, 1_800, &cancel)
        .expect("put");

    let hit = cache
        .get("k1", 2_000)
        .expect("get fresh")
        .expect("should hit");
    assert_eq!(hit.payload, payload);
    assert_eq!(hit.fetched_at_unix_secs, 1_000);
    assert_eq!(hit.ttl_secs, 1_800);

    // At or past expiration (`1000 + 1800 = 2800`), entry expires and is removed.
    assert!(cache.get("k1", 2_800).expect("get expired").is_none());
    assert_eq!(cache.stats().expect("stats").page_count, 0);
}

#[test]
fn lru_eviction_and_exact_capacity_upsert_respect_max_bytes() {
    let cache = CatalogDiskCache::open_in_memory(20).expect("open mem");
    let cancel = CancelToken::new();

    cache
        .put_if_uncancelled("a", &[b'a'; 10], 100, 1_000, &cancel)
        .expect("put a");
    cache
        .put_if_uncancelled("b", &[b'b'; 10], 100, 1_000, &cancel)
        .expect("put b");
    // Touch `"a"` so `"b"` becomes the least-recently-used page.
    assert!(cache.get("a", 150).expect("get a").is_some());

    // Inserting `"c"` (10 bytes) exceeds 20-byte budget and must evict `"b"`.
    cache
        .put_if_uncancelled("c", &[b'c'; 10], 150, 1_000, &cancel)
        .expect("put c");

    assert!(cache.get("a", 200).expect("a kept").is_some());
    assert!(cache.get("c", 200).expect("c kept").is_some());
    assert!(cache.get("b", 200).expect("b evicted").is_none());
    assert_eq!(cache.stats().expect("stats").payload_bytes, 20);

    // Overwriting `"a"` with a 20-byte payload at exact max_bytes must succeed
    // and evict `"c"` rather than self-evicting `"a"`.
    cache
        .put_if_uncancelled("a", &[b'z'; 20], 210, 1_000, &cancel)
        .expect("upsert exact cap");
    let updated = cache.get("a", 220).expect("get a").expect("a present");
    assert_eq!(updated.payload, vec![b'z'; 20]);
    assert!(cache.get("c", 220).expect("c evicted").is_none());
}

#[test]
fn cancelled_put_is_skipped_and_corrupt_catalog_db_recovers_without_touching_tiles() {
    let dir = TestTempDir::new("catalog-tiles-isolation");
    let paths = StoragePaths::with_root(dir.path());
    std::fs::create_dir_all(&paths.cache_dir).expect("mkdir");

    // Seed tiles.sqlite3 with a cached tile.
    let tile_cache =
        TileDiskCache::open(paths.tile_cache_db_path(), 4 * 1024 * 1024).expect("tiles");
    let tile_key = DiskTileKey::new(
        "nasa-gibs",
        veldmap_core::tile::TileScheme::WebMercator,
        2,
        1,
        1,
    );
    let cancel = CancelToken::new();
    tile_cache
        .put_encoded_if_uncancelled(
            &tile_key,
            TileBlobEncoding::EncodedImage,
            b"tile-bytes",
            &cancel,
        )
        .expect("put tile");

    // Corrupt catalog.sqlite3 on disk before opening CatalogDiskCache.
    std::fs::write(paths.catalog_cache_db_path(), b"not-a-valid-sqlite-header").expect("corrupt");

    let catalog_cache = CatalogDiskCache::open(paths.catalog_cache_db_path(), 1024 * 1024)
        .expect("recover catalog");
    let cancelled = CancelToken::new();
    cancelled.cancel();
    catalog_cache
        .put_if_uncancelled("skip-me", b"payload", 100, 600, &cancelled)
        .expect("cancelled put ok");
    assert!(catalog_cache.get("skip-me", 150).expect("get").is_none());

    catalog_cache
        .put_if_uncancelled("ok-key", b"payload", 100, 600, &cancel)
        .expect("put ok");
    assert!(catalog_cache.get("ok-key", 150).expect("get ok").is_some());

    // tiles.sqlite3 must remain completely untouched.
    let tile_hit = tile_cache
        .get_encoded_entry(&tile_key, Some(TileBlobEncoding::EncodedImage))
        .expect("tile read")
        .expect("tile still present");
    assert_eq!(tile_hit.2, b"tile-bytes");
}

#[test]
fn schema_version_mismatch_recreates_with_expected_pragmas_and_runtime_recovery_drops_handle() {
    let dir = TestTempDir::new("catalog-schema-upgrade");
    let db_path = dir.path().join("catalog.sqlite3");

    {
        let legacy = Connection::open(&db_path).expect("open legacy");
        legacy
            .execute_batch(
                "CREATE TABLE legacy_pages (k TEXT PRIMARY KEY);
                 INSERT INTO legacy_pages (k) VALUES ('old');
                 PRAGMA user_version = 99;",
            )
            .expect("seed legacy");
    }

    let cache = CatalogDiskCache::open(&db_path, DEFAULT_CATALOG_CACHE_MAX_BYTES).expect("upgrade");
    {
        let state = lock_unpoisoned(&cache.state);
        let conn = state.conn.as_ref().expect("open conn");
        let page_size: i64 = conn
            .query_row("PRAGMA page_size;", [], |r| r.get(0))
            .expect("page_size");
        let user_version: i64 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("user_version");
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .expect("journal_mode");
        let auto_vacuum: i64 = conn
            .query_row("PRAGMA auto_vacuum;", [], |r| r.get(0))
            .expect("auto_vacuum");
        assert_eq!(page_size, CATALOG_SQLITE_PAGE_SIZE);
        assert_eq!(user_version, CATALOG_SCHEMA_VERSION);
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(auto_vacuum, 2);
    }

    // Exercise runtime `recover_if_corrupt` directly (verifying Windows handle
    // release before file unlink + clean reopen).
    let cancel = CancelToken::new();
    cache
        .put_if_uncancelled("before", b"data", 100, 600, &cancel)
        .expect("put before");
    {
        let mut state = lock_unpoisoned(&cache.state);
        let simulated = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("simulated runtime corruption".to_owned()),
        );
        assert!(cache.recover_if_corrupt(&mut state, &simulated));
    }
    assert!(
        cache
            .get("before", 120)
            .expect("get after recovery")
            .is_none()
    );
    cache
        .put_if_uncancelled("after", b"fresh", 130, 600, &cancel)
        .expect("put after recovery");
    assert!(cache.get("after", 140).expect("get after").is_some());
}

#[test]
fn prune_expired_and_clear_reclaim_entries() {
    let cache = CatalogDiskCache::open_in_memory(1024).expect("open");
    let cancel = CancelToken::new();
    cache
        .put_if_uncancelled("old", b"1234", 100, 50, &cancel)
        .expect("put old");
    cache
        .put_if_uncancelled("fresh", b"5678", 100, 500, &cancel)
        .expect("put fresh");

    assert_eq!(cache.prune_expired(200).expect("prune"), 1);
    assert!(cache.get("old", 200).expect("old gone").is_none());
    assert!(cache.get("fresh", 200).expect("fresh kept").is_some());

    cache.clear().expect("clear");
    assert_eq!(cache.stats().expect("stats").page_count, 0);
}
