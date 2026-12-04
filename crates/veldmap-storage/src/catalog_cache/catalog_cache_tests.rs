//! Unit tests for [`CatalogDiskCache`] (`catalog.sqlite3`):
//! stale-while-revalidate `catalog_pages`, concurrent WAL reads with debounced
//! LRU touches, Tier-2 `stac_items` batch cache, zstd-compressed `cog_headers`,
//! bounded LRU caps, schema upgrades, and runtime corruption recovery.

use std::sync::Arc;
use std::thread;

use rusqlite::Connection;
use veldmap_core::sync::{CancelToken, lock_unpoisoned};

use crate::StoragePaths;
use crate::test_support::TestTempDir;
use crate::tile_cache::{DiskTileKey, TileBlobEncoding, TileDiskCache};

use super::schema::{
    CATALOG_READER_CACHE_SIZE_KIB, CATALOG_SCHEMA_VERSION, CATALOG_SQLITE_PAGE_SIZE,
    CATALOG_WRITER_CACHE_SIZE_KIB, open_read_only_connection,
};
use super::{
    CachedCogHeader, CatalogCacheLimits, CatalogDiskCache, DEFAULT_CATALOG_CACHE_MAX_BYTES,
};

fn sample_fp(ch: char) -> String {
    std::iter::repeat_n(ch, 64).collect()
}

#[test]
fn stale_while_revalidate_never_deletes_expired_pages_on_get_or_under_cap_put() {
    let dir = TestTempDir::new("catalog-cache-swr");
    let db_path = dir.path().join("catalog.sqlite3");
    let cache = CatalogDiskCache::open(&db_path, DEFAULT_CATALOG_CACHE_MAX_BYTES).expect("open");
    let cancel = CancelToken::new();

    let payload = br#"{"v":3,"items":[{"id":"S2A_1"}]}"#;
    cache
        .put_if_uncancelled("k1", payload, 1_000, 1_800, &cancel)
        .expect("put");

    // Before expiration (`1000 + 1800 = 2800`), entry is fresh (`is_stale == false`).
    let fresh = cache
        .get("k1", 2_000)
        .expect("get fresh")
        .expect("should hit");
    assert_eq!(fresh.payload, payload);
    assert_eq!(fresh.fetched_at_unix_secs, 1_000);
    assert_eq!(fresh.ttl_secs, 1_800);
    assert_eq!(fresh.expires_at_unix_secs, 2_800);
    assert!(!fresh.is_stale);

    // At or past expiration (`2800`), entry MUST NOT be deleted; it returns
    // `is_stale = true` so Online SWR and Offline Mode can serve it immediately.
    let stale = cache
        .get("k1", 2_800)
        .expect("get stale")
        .expect("expired page must NOT be deleted on read");
    assert_eq!(stale.payload, payload);
    assert!(stale.is_stale);
    assert_eq!(stale.expires_at_unix_secs, 2_800);
    assert_eq!(cache.stats().expect("stats").page_count, 1);

    // Putting another page while under byte budget MUST NOT wipe expired offline pages.
    cache
        .put_if_uncancelled("k2", br#"{"v":3,"items":[]}"#, 3_000, 600, &cancel)
        .expect("put k2");
    assert!(
        cache
            .get("k1", 3_100)
            .expect("get k1 after put k2")
            .is_some_and(|e| e.is_stale),
        "under-budget put must retain expired offline pages"
    );
    assert_eq!(cache.stats().expect("stats").page_count, 2);
}

#[test]
fn concurrent_wal_reads_never_block_on_writer_and_debounced_touches_preserve_lru() {
    let dir = TestTempDir::new("catalog-cache-concurrent-reads");
    let db_path = dir.path().join("catalog.sqlite3");
    let cache = Arc::new(
        CatalogDiskCache::open_with_limits(
            &db_path,
            CatalogCacheLimits {
                max_page_bytes: 20,
                ..CatalogCacheLimits::default()
            },
        )
        .expect("open"),
    );
    let cancel = CancelToken::new();

    cache
        .put_if_uncancelled("a", &[b'a'; 10], 100, 1_000, &cancel)
        .expect("put a");
    cache
        .put_if_uncancelled("b", &[b'b'; 10], 100, 1_000, &cancel)
        .expect("put b");

    // Hold the writer mutex on the main thread: file-backed `get()` and `stats()`
    // MUST still succeed concurrently via the read-only WAL pool without
    // executing synchronous `UPDATE last_used_ms` writes!
    {
        let _writer_guard = lock_unpoisoned(&cache.state);
        let reader_cache = Arc::clone(&cache);
        let reader = thread::spawn(move || {
            let hit = reader_cache
                .get("a", 150)
                .expect("concurrent wal read while writer locked")
                .expect("page a hit");
            assert_eq!(hit.payload, vec![b'a'; 10]);
            let st = reader_cache
                .stats()
                .expect("concurrent stats while writer locked");
            assert_eq!(st.page_count, 2);
        });
        reader.join().expect("reader thread joined cleanly");
        assert!(
            !cache.touches.is_empty(),
            "read hit must buffer LRU touch in memory instead of blocking on writer"
        );
    }

    // Inserting `"c"` (10 bytes) flushes the buffered touch on `"a"` FIRST so
    // `"b"` is evicted instead of `"a"`.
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
fn stac_items_batch_round_trip_collection_isolation_and_lru_caps() {
    let limits = CatalogCacheLimits {
        max_page_bytes: 1024,
        max_stac_items: 2,
        max_stac_items_bytes: 1024,
        max_cog_headers: 8,
        max_cog_headers_bytes: 1024 * 1024,
    };
    let cache = CatalogDiskCache::open_in_memory_with_limits(limits).expect("open mem");
    let cancel = CancelToken::new();

    cache
        .put_stac_items_if_uncancelled(
            "sentinel-2-l2a",
            &[
                ("S2_A", br#"{"id":"S2_A"}"#, 1000),
                ("S2_B", br#"{"id":"S2_B"}"#, 1005),
            ],
            &cancel,
        )
        .expect("put batch");

    // Batch lookup returns hits scoped strictly to collection and touches `"S2_A"`.
    let hits = cache
        .get_stac_items(
            "sentinel-2-l2a",
            &["S2_A".to_owned(), "MISSING".to_owned(), "S2_A".to_owned()],
        )
        .expect("get batch");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].item_id, "S2_A");
    assert_eq!(hits[0].payload_json, br#"{"id":"S2_A"}"#);
    assert_eq!(hits[0].fetched_at_unix_secs, 1000);

    let other_col = cache
        .get_stac_items("landsat-c2-l2", &["S2_A".to_owned()])
        .expect("other col");
    assert!(other_col.is_empty());

    // Inserting `"S2_C"` exceeds max_stac_items=2 -> must flush touch on `"S2_A"`
    // and evict `"S2_B"`.
    cache
        .put_stac_items_if_uncancelled(
            "sentinel-2-l2a",
            &[("S2_C", br#"{"id":"S2_C"}"#, 1010)],
            &cancel,
        )
        .expect("put S2_C");

    let after = cache
        .get_stac_items(
            "sentinel-2-l2a",
            &["S2_A".to_owned(), "S2_B".to_owned(), "S2_C".to_owned()],
        )
        .expect("get after lru");
    let ids: Vec<&str> = after.iter().map(|i| i.item_id.as_str()).collect();
    assert!(ids.contains(&"S2_A"), "touched S2_A must survive: {ids:?}");
    assert!(
        ids.contains(&"S2_C"),
        "newly inserted S2_C must survive: {ids:?}"
    );
    assert!(!ids.contains(&"S2_B"), "LRU S2_B must be evicted: {ids:?}");

    let stats = cache.stats().expect("stats");
    assert_eq!(stats.stac_item_count, 2);
}

#[test]
fn cog_headers_zstd_compressed_round_trip_invalidation_and_lru_cap() {
    let dir = TestTempDir::new("catalog-cog-headers");
    let db_path = dir.path().join("catalog.sqlite3");
    let limits = CatalogCacheLimits {
        max_page_bytes: 1024 * 1024,
        max_stac_items: 64,
        max_stac_items_bytes: 1024 * 1024,
        max_cog_headers: 2,
        max_cog_headers_bytes: 1024 * 1024,
    };
    let cache = CatalogDiskCache::open_with_limits(&db_path, limits).expect("open");
    let cancel = CancelToken::new();

    // Synthesize a realistic 256 KiB COG header probe (mostly structured TIFF
    // IFD + tile offset arrays, highly compressible with zstd).
    let mut probe_256k = vec![0u8; 256 * 1024];
    let (chunks, _) = probe_256k.as_chunks_mut::<8>();
    for (i, chunk) in chunks.iter_mut().enumerate() {
        let offset = (i as u64).saturating_mul(65_536);
        *chunk = offset.to_le_bytes();
    }
    let header_a = CachedCogHeader {
        canonical_url: "https://sentinel-cogs.example/a/B04.tif".to_owned(),
        content_length: 120_000_000,
        strong_etag: "\"etag-a-1\"".to_owned(),
        fingerprint_hex: sample_fp('a'),
        head_probe_bytes: probe_256k.clone(),
        fetched_at_unix_secs: 1_752_000_000,
    };
    cache
        .put_cog_header_if_uncancelled(&header_a, &cancel)
        .expect("put header a");

    // Verify stored compressed size is significantly smaller than raw 256 KiB.
    let stats_a = cache.stats().expect("stats a");
    assert_eq!(stats_a.cog_header_count, 1);
    assert!(
        stats_a.payload_bytes < 64 * 1024,
        "256 KiB COG header should zstd-compress well below 64 KiB, got {} B",
        stats_a.payload_bytes
    );

    let got_a = cache
        .get_cog_header(&header_a.canonical_url)
        .expect("get header a")
        .expect("header a hit");
    assert_eq!(got_a, header_a);

    // Insert header B, touch header A, then insert header C -> B must evict under cap=2.
    let header_b = CachedCogHeader {
        canonical_url: "https://sentinel-cogs.example/b/B04.tif".to_owned(),
        content_length: 90_000_000,
        strong_etag: "\"etag-b-1\"".to_owned(),
        fingerprint_hex: sample_fp('b'),
        head_probe_bytes: vec![0x42u8; 4096],
        fetched_at_unix_secs: 1_752_000_010,
    };
    cache
        .put_cog_header_if_uncancelled(&header_b, &cancel)
        .expect("put header b");
    assert!(
        cache
            .get_cog_header(&header_a.canonical_url)
            .expect("touch a")
            .is_some()
    );

    let header_c = CachedCogHeader {
        canonical_url: "https://sentinel-cogs.example/c/B04.tif".to_owned(),
        content_length: 80_000_000,
        strong_etag: "\"etag-c-1\"".to_owned(),
        fingerprint_hex: sample_fp('c'),
        head_probe_bytes: vec![0x77u8; 4096],
        fetched_at_unix_secs: 1_752_000_020,
    };
    cache
        .put_cog_header_if_uncancelled(&header_c, &cancel)
        .expect("put header c");

    assert!(
        cache
            .get_cog_header(&header_a.canonical_url)
            .expect("a kept")
            .is_some()
    );
    assert!(
        cache
            .get_cog_header(&header_c.canonical_url)
            .expect("c kept")
            .is_some()
    );
    assert!(
        cache
            .get_cog_header(&header_b.canonical_url)
            .expect("b evicted")
            .is_none()
    );

    // Invalidation (`delete_cog_header`) removes entry cleanly (e.g. on HTTP 412).
    assert!(
        cache
            .delete_cog_header(&header_a.canonical_url)
            .expect("delete a")
    );
    assert!(
        !cache
            .delete_cog_header(&header_a.canonical_url)
            .expect("delete a twice")
    );
    assert!(
        cache
            .get_cog_header(&header_a.canonical_url)
            .expect("a gone")
            .is_none()
    );
    assert_eq!(cache.stats().expect("stats").cog_header_count, 1);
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
                 PRAGMA user_version = 1;",
            )
            .expect("seed legacy v1");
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
        let cache_size: i64 = conn
            .query_row("PRAGMA cache_size;", [], |r| r.get(0))
            .expect("cache_size");
        assert_eq!(page_size, CATALOG_SQLITE_PAGE_SIZE);
        assert_eq!(user_version, CATALOG_SCHEMA_VERSION);
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(auto_vacuum, 2);
        assert_eq!(cache_size, CATALOG_WRITER_CACHE_SIZE_KIB);

        let ro = open_read_only_connection(&db_path).expect("open ro");
        let ro_cache_size: i64 = ro
            .query_row("PRAGMA cache_size;", [], |r| r.get(0))
            .expect("ro cache_size");
        assert_eq!(ro_cache_size, CATALOG_READER_CACHE_SIZE_KIB);
    }

    // Exercise runtime `recover_if_corrupt` directly (verifying Windows handle
    // release on both writer AND reader pool before file unlink + clean reopen).
    let cancel = CancelToken::new();
    cache
        .put_if_uncancelled("before", b"data", 100, 600, &cancel)
        .expect("put before");
    // Prime the reader pool so an idle reader handle exists before recovery!
    assert!(cache.get("before", 110).expect("prime reader").is_some());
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
fn prune_expired_and_clear_reclaim_all_three_tables() {
    let cache = CatalogDiskCache::open_in_memory(1024).expect("open");
    let cancel = CancelToken::new();
    cache
        .put_if_uncancelled("old", b"1234", 100, 50, &cancel)
        .expect("put old");
    cache
        .put_if_uncancelled("fresh", b"5678", 100, 500, &cancel)
        .expect("put fresh");
    cache
        .put_stac_items_if_uncancelled("sentinel-2-l2a", &[("S2_1", b"{}", 100)], &cancel)
        .expect("put stac item");
    cache
        .put_cog_header_if_uncancelled(
            &CachedCogHeader {
                canonical_url: "https://example.test/a.tif".to_owned(),
                content_length: 1024,
                strong_etag: "\"v1\"".to_owned(),
                fingerprint_hex: sample_fp('f'),
                head_probe_bytes: vec![1u8; 64],
                fetched_at_unix_secs: 100,
            },
            &cancel,
        )
        .expect("put cog header");

    assert_eq!(cache.prune_expired(200).expect("prune"), 1);
    assert!(cache.get("old", 200).expect("old gone").is_none());
    assert!(cache.get("fresh", 200).expect("fresh kept").is_some());

    let before_clear = cache.stats().expect("stats before clear");
    assert_eq!(before_clear.page_count, 1);
    assert_eq!(before_clear.stac_item_count, 1);
    assert_eq!(before_clear.cog_header_count, 1);

    cache.clear().expect("clear");
    let after_clear = cache.stats().expect("stats after clear");
    assert_eq!(after_clear.page_count, 0);
    assert_eq!(after_clear.stac_item_count, 0);
    assert_eq!(after_clear.cog_header_count, 0);
    assert_eq!(after_clear.payload_bytes, 0);
}

#[test]
fn cog_headers_rejects_zero_content_length_and_empty_head_probe() {
    let cache = CatalogDiskCache::open_in_memory(1024 * 1024).expect("open mem");
    let cancel = CancelToken::new();

    cache
        .put_cog_header_if_uncancelled(
            &CachedCogHeader {
                canonical_url: "https://example.test/zero.tif".to_owned(),
                content_length: 0,
                strong_etag: "\"v1\"".to_owned(),
                fingerprint_hex: sample_fp('0'),
                head_probe_bytes: Vec::new(),
                fetched_at_unix_secs: 100,
            },
            &cancel,
        )
        .expect("put zero-length ignored");
    cache
        .put_cog_header_if_uncancelled(
            &CachedCogHeader {
                canonical_url: "https://example.test/empty_probe.tif".to_owned(),
                content_length: 1024,
                strong_etag: "\"v1\"".to_owned(),
                fingerprint_hex: sample_fp('1'),
                head_probe_bytes: Vec::new(),
                fetched_at_unix_secs: 100,
            },
            &cancel,
        )
        .expect("put empty probe ignored");

    assert_eq!(cache.stats().expect("stats").cog_header_count, 0);
    assert!(
        cache
            .get_cog_header("https://example.test/zero.tif")
            .expect("get zero")
            .is_none()
    );
    assert!(
        cache
            .get_cog_header("https://example.test/empty_probe.tif")
            .expect("get empty")
            .is_none()
    );
}

#[test]
fn concurrent_reader_corruption_recovery_drains_active_handles_and_fences_stale_generation() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = TestTempDir::new("catalog-concurrent-recovery");
    let db_path = dir.path().join("catalog.sqlite3");
    let cache =
        Arc::new(CatalogDiskCache::open(&db_path, DEFAULT_CATALOG_CACHE_MAX_BYTES).expect("open"));
    let cancel = CancelToken::new();
    cache
        .put_if_uncancelled("before", b"old-payload", 100, 600, &cancel)
        .expect("put before");
    // Prime an idle reader handle too.
    assert!(cache.get("before", 110).expect("prime").is_some());

    // 1. Spawn an active reader thread that holds an open read-only SQLite
    //    Connection inside `CatalogReaderPool::with_reader` until signaled.
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let reader_cache = Arc::clone(&cache);
    let active_reader = thread::spawn(move || {
        let pool = reader_cache.reader_pool.as_ref().expect("file reader pool");
        pool.with_reader(|conn| {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM catalog_pages", [], |r| r.get(0))?;
            assert_eq!(count, 1);
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Ok(())
        })
        .expect("active reader succeeds before recovery unlinks DB");
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("active reader entered with_reader");

    // 2. Start corruption recovery on another thread: it MUST block inside
    //    `begin_recovery()` until `active_reader` closes its SQLite handle.
    let recovery_finished = Arc::new(AtomicBool::new(false));
    let recovery_finished_bg = Arc::clone(&recovery_finished);
    let rec_cache = Arc::clone(&cache);
    let recovery_thread = thread::spawn(move || {
        let mut state = lock_unpoisoned(&rec_cache.state);
        let simulated = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("concurrent reader corruption test".to_owned()),
        );
        let recovered = rec_cache.recover_if_corrupt(&mut state, &simulated);
        recovery_finished_bg.store(true, Ordering::Release);
        recovered
    });

    // Brief pause while active reader holds its handle: recovery must NOT finish yet.
    thread::sleep(Duration::from_millis(40));
    assert!(
        !recovery_finished.load(Ordering::Acquire),
        "begin_recovery must wait for active readers before unlinking DB files"
    );

    // 3. Also spawn a second reader that arrives WHILE `recovering == true`:
    //    it must wait cleanly until recovery completes, then read the fresh DB.
    let waiting_cache = Arc::clone(&cache);
    let waiting_reader = thread::spawn(move || waiting_cache.get("before", 120));

    // Release the pre-recovery active reader; its stale handle MUST be dropped
    // (NOT pushed back to `idle`) and recovery MUST succeed cleanly (even on Windows!).
    let _ = release_tx.send(());
    active_reader.join().expect("active reader joined");
    assert!(
        recovery_thread.join().expect("recovery joined"),
        "recover_if_corrupt must succeed after draining active readers"
    );

    // Waiting reader sees the freshly recreated empty DB (no stale handle!).
    assert!(
        waiting_reader
            .join()
            .expect("waiting reader joined")
            .expect("waiting reader ok")
            .is_none()
    );

    // Subsequent writes and concurrent reads + `clear()` succeed cleanly.
    cache
        .put_if_uncancelled("after", b"fresh-payload", 200, 600, &cancel)
        .expect("put after");
    assert_eq!(
        cache
            .get("after", 210)
            .expect("get after")
            .expect("hit")
            .payload,
        b"fresh-payload"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let mut stress_readers = Vec::new();
    for _ in 0..4 {
        let c = Arc::clone(&cache);
        let s = Arc::clone(&stop);
        stress_readers.push(thread::spawn(move || {
            while !s.load(Ordering::Acquire) {
                let _ = c.get("after", 220);
                let _ = c.stats();
            }
        }));
    }
    for i in 0..3 {
        cache.clear().expect("concurrent clear");
        cache
            .put_if_uncancelled("after", format!("v{i}").as_bytes(), 230 + i, 600, &cancel)
            .expect("put after clear");
        let mut state = lock_unpoisoned(&cache.state);
        let simulated = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("stress recovery".to_owned()),
        );
        assert!(cache.recover_if_corrupt(&mut state, &simulated));
    }
    stop.store(true, Ordering::Release);
    for h in stress_readers {
        h.join().expect("stress reader joined");
    }
}
