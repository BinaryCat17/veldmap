use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use veldmap_core::tile::TileScheme;
use veldmap_storage::DiskTileKey;
use veldmap_storage::test_support::TestTempDir;

use super::settings::BasemapSelection;
use super::*;

fn wait_until(mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !pred() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn update_settings_skips_noop_writes_and_flushes_async_saves_on_shutdown() {
    let dir = TestTempDir::new("storage-noop");
    let paths = StoragePaths::with_root(dir.path());
    let settings_path = paths.settings_path();
    let wakeup: Wakeup = Arc::new(|| {});
    let mut storage = AppStorage::open(wakeup, Some(paths.clone()));

    // No-op update must return false and avoid creating settings.json unnecessarily.
    let same = storage.settings().clone();
    assert!(!storage.update_settings(same));
    assert!(
        !settings_path.exists(),
        "no-op update_settings should not fsync unchanged settings"
    );

    // Real mutation enqueues async durable save and updates cap.
    assert!(storage.mutate_settings(|s| {
        s.active_basemap = BasemapSelection::EoxSentinel2Cloudless;
        s.disk_cache_max_mb = 128;
    }));
    assert_eq!(storage.settings().disk_cache_max_mb, 128);

    // Deterministic shutdown drains the worker queue and flushes settings.json durably.
    storage.begin_shutdown();
    storage.finish_shutdown();

    assert!(settings_path.exists());
    let reloaded = AppSettings::load_or_default(&paths);
    assert_eq!(
        reloaded.active_basemap,
        BasemapSelection::EoxSentinel2Cloudless
    );
    assert_eq!(reloaded.disk_cache_max_mb, 128);
}

#[test]
fn disk_cache_worker_handles_refresh_cap_clear_and_disconnected_recovery() {
    let dir = TestTempDir::new("storage-worker");
    let paths = StoragePaths::with_root(dir.path());
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_c = Arc::clone(&wakes);
    let wakeup: Wakeup = Arc::new(move || {
        wakes_c.fetch_add(1, Ordering::AcqRel);
    });

    let mut storage = AppStorage::open(wakeup, Some(paths));
    let cache = storage.disk_cache().expect("disk cache opened");
    let catalog = storage.catalog_cache().expect("catalog cache opened");
    let tile_key = DiskTileKey::new("test-src", TileScheme::WebMercator, 1, 0, 0);
    cache
        .put_encoded_if_uncancelled(
            &tile_key,
            veldmap_storage::TileBlobEncoding::EncodedImage,
            &[7u8; 256],
            &veldmap_core::sync::CancelToken::new(),
        )
        .expect("put tile");
    catalog
        .put_if_uncancelled(
            "earth-search:32TLS:2025-07",
            br#"{"v":1,"items":[]}"#,
            1_752_000_000,
            3600,
            &veldmap_core::sync::CancelToken::new(),
        )
        .expect("put catalog page");

    // Opening Settings triggers an async stats refresh for BOTH tiles and catalog.
    storage.maybe_refresh_disk_stats(true);
    wait_until(|| {
        let st = storage.disk_cache_status();
        st.stats.is_some() && st.catalog_stats.is_some()
    });
    let st = storage.disk_cache_status();
    let stats = st.stats.expect("stats refreshed");
    assert_eq!(stats.tile_count, 1);
    assert_eq!(stats.payload_bytes, 256);
    let cstats = st.catalog_stats.expect("catalog stats refreshed");
    assert_eq!(cstats.page_count, 1);
    assert_eq!(cstats.payload_bytes, br#"{"v":1,"items":[]}"#.len() as u64);

    // Async clear empties BOTH DBs, clears busy flag, sets notice, and bumps atomic clear_gen.
    assert!(!storage.poll_clear_completed());
    storage.request_clear_disk_cache();
    wait_until(|| storage.poll_clear_completed());
    let post_clear = storage.disk_cache_status();
    assert!(!post_clear.busy);
    assert_eq!(post_clear.notice, Some(DiskCacheNotice::Cleared));
    assert_eq!(post_clear.stats.expect("post-clear stats").tile_count, 0);
    assert_eq!(
        post_clear
            .catalog_stats
            .expect("post-clear catalog stats")
            .page_count,
        0
    );
    assert!(!storage.poll_clear_completed(), "clear_gen consumed once");

    storage.clear_disk_cache_notice();
    assert!(storage.disk_cache_status().notice.is_none());

    // After closing the worker channel, `request_clear_disk_cache()` must NOT
    // permanently wedge `busy = true`.
    storage.begin_shutdown();
    storage.request_clear_disk_cache();
    let after_closed = storage.disk_cache_status();
    assert!(
        !after_closed.busy,
        "request_clear after worker disconnect must never wedge busy=true"
    );
    assert_eq!(
        after_closed.notice,
        Some(DiskCacheNotice::WorkerUnavailable)
    );

    storage.finish_shutdown();
}

#[test]
fn persistence_fault_surfaces_save_errors_dismisses_and_auto_clears_on_recovery() {
    let dir = TestTempDir::new("storage-fault");
    let paths = StoragePaths::with_root(dir.path());
    let settings_path = paths.settings_path();
    std::fs::create_dir_all(&settings_path).expect("create blocking dir at settings.json path");
    std::fs::write(settings_path.join("blocker"), b"x").expect("populate blocking dir");

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_c = Arc::clone(&wakes);
    let wakeup: Wakeup = Arc::new(move || {
        wakes_c.fetch_add(1, Ordering::AcqRel);
    });

    let mut storage = AppStorage::open(wakeup, Some(paths));
    assert!(storage.persistence_fault_summary().is_none());

    // Saving onto a non-empty directory fails atomically on every OS and wakes UI.
    assert!(storage.mutate_settings(|s| s.show_graticule = !s.show_graticule));
    wait_until(|| storage.persistence_fault_summary().is_some());
    let summary = storage
        .persistence_fault_summary()
        .expect("settings save error surfaced");
    assert!(summary.contains("settings"), "summary={summary}");
    assert!(wakes.load(Ordering::Acquire) > 0);
    // Must stay independent of DiskCacheStatus.notice.
    assert!(storage.disk_cache_status().notice.is_none());

    // Dismissing clears the banner; removing blocker and saving again stays clean.
    storage.dismiss_persistence_fault();
    assert!(storage.persistence_fault_summary().is_none());

    // Trigger failure once more, then remove blocker and verify auto-clear on successful save.
    assert!(storage.mutate_settings(|s| s.show_graticule = !s.show_graticule));
    wait_until(|| storage.persistence_fault_summary().is_some());
    assert!(storage.persistence_fault_summary().is_some());

    std::fs::remove_dir_all(&settings_path).expect("remove blocking dir");
    assert!(storage.mutate_settings(|s| s.show_graticule = !s.show_graticule));
    wait_until(|| storage.persistence_fault_summary().is_none());
    assert!(
        storage.persistence_fault_summary().is_none(),
        "subsequent successful save must auto-clear persistence fault"
    );

    storage.begin_shutdown();
    storage.finish_shutdown();
}

#[test]
fn sites_storage_isolates_saves_and_surfaces_third_persistence_fault_slot() {
    use super::session::WorkspaceSnapshot;
    use super::sites::{SavedSite, SavedSitesFile};

    let dir = TestTempDir::new("storage-sites-isolation");
    let paths = StoragePaths::with_root(dir.path());
    let sites_path = paths.sites_path();
    let session_path = paths.session_path();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_c = Arc::clone(&wakes);
    let wakeup: Wakeup = Arc::new(move || {
        wakes_c.fetch_add(1, Ordering::AcqRel);
    });

    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths.clone()));
    assert!(storage.sites().is_empty());

    // Mutating session does NOT create or touch sites.json.
    assert!(storage.mutate_session(|s| {
        s.record_recent_file(std::path::Path::new("/tmp/only_session.tif"));
    }));
    storage.begin_shutdown();
    storage.finish_shutdown();
    assert!(session_path.exists());
    assert!(
        !std::fs::read_to_string(&session_path)
            .expect("read session.json")
            .contains("saved_sites"),
        "session.json must never serialize saved_sites"
    );
    assert!(
        !sites_path.exists(),
        "saving session.json must not create or rewrite sites.json"
    );

    // Reopen, save a site into sites.json, and verify session.json stays site-free.
    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths.clone()));
    assert!(storage.mutate_sites(|f| {
        assert!(f.upsert_site(SavedSite::new(
            "farm_north",
            "North Farm",
            WorkspaceSnapshot::default(),
        )));
    }));
    assert_eq!(storage.sites().len(), 1);
    storage.begin_shutdown();
    storage.finish_shutdown();
    assert!(sites_path.exists());
    let reloaded_sites = SavedSitesFile::load_or_default(&paths);
    assert_eq!(reloaded_sites.sites.len(), 1);
    assert_eq!(reloaded_sites.sites[0].id, "farm_north");

    // Mutating session.json when sites.json ALREADY exists must NOT rewrite sites.json.
    let sentinel_sites =
        b"{\n  \"version\": 1,\n  \"sites\": [{ \"id\": \"farm_north\", \"name\": \"North Farm\", \"workspace\": {} }]\n}\n";
    std::fs::write(&sites_path, sentinel_sites).expect("write custom-formatted sites.json");
    let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths.clone()));
    assert!(storage.mutate_session(|s| {
        s.record_recent_file(std::path::Path::new("/tmp/second_session.tif"));
    }));
    storage.begin_shutdown();
    storage.finish_shutdown();
    assert_eq!(
        std::fs::read(&sites_path).expect("read existing sites.json"),
        sentinel_sites,
        "saving session.json must not rewrite an existing sites.json"
    );

    // Corrupt session.json on disk; reopening backs up session.json.corrupt
    // while keeping sites.json intact.
    std::fs::write(&session_path, b"{not valid session").expect("corrupt session");
    let mut reopened = AppStorage::open(Arc::clone(&wakeup), Some(paths.clone()));
    assert!(reopened.session().recent_files.is_empty());
    assert!(session_path.with_extension("json.corrupt").exists());
    assert!(!sites_path.with_extension("json.corrupt").exists());
    assert_eq!(reopened.sites().len(), 1);
    assert_eq!(reopened.sites()[0].id, "farm_north");
    reopened.begin_shutdown();
    reopened.finish_shutdown();

    // Blocking sites.json with a non-empty directory triggers the 3rd `sites`
    // fault slot independently, dismisses, and auto-clears on recovery.
    let fault_dir = TestTempDir::new("storage-sites-fault");
    let fault_paths = StoragePaths::with_root(fault_dir.path());
    let blocked_sites = fault_paths.sites_path();
    std::fs::create_dir_all(&blocked_sites).expect("create blocking dir at sites.json");
    std::fs::write(blocked_sites.join("blocker"), b"x").expect("populate blocker");

    let mut faulty = AppStorage::open(wakeup, Some(fault_paths.clone()));
    assert!(faulty.persistence_fault_summary().is_none());
    assert!(faulty.mutate_sites(|f| {
        assert!(f.upsert_site(SavedSite::new(
            "site_a",
            "Site A",
            WorkspaceSnapshot::default(),
        )));
    }));
    wait_until(|| faulty.persistence_fault_summary().is_some());
    let summary = faulty
        .persistence_fault_summary()
        .expect("sites save error surfaced");
    assert!(summary.contains("sites"), "summary={summary}");

    // A successful session.json save must NOT clear an active sites.json fault.
    assert!(faulty.mutate_session(|s| {
        s.record_recent_file(std::path::Path::new("/tmp/independent_session.tif"));
    }));
    wait_until(|| fault_paths.session_path().exists());
    assert!(fault_paths.session_path().exists());
    let still_faulted = faulty
        .persistence_fault_summary()
        .expect("successful session save must keep sites fault active");
    assert!(still_faulted.contains("sites"), "summary={still_faulted}");

    // Dismissing clears the sites fault; another failed sites save re-surfaces it.
    faulty.dismiss_persistence_fault();
    assert!(faulty.persistence_fault_summary().is_none());
    assert!(faulty.mutate_sites(|f| {
        assert!(f.upsert_site(SavedSite::new(
            "site_a2",
            "Site A2",
            WorkspaceSnapshot::default(),
        )));
    }));
    wait_until(|| faulty.persistence_fault_summary().is_some());
    assert!(
        faulty
            .persistence_fault_summary()
            .as_deref()
            .is_some_and(|s| s.contains("sites"))
    );

    std::fs::remove_dir_all(&blocked_sites).expect("remove blocking dir");
    assert!(faulty.mutate_sites(|f| {
        assert!(f.upsert_site(SavedSite::new(
            "site_b",
            "Site B",
            WorkspaceSnapshot::default(),
        )));
    }));
    wait_until(|| faulty.persistence_fault_summary().is_none());
    assert!(
        faulty.persistence_fault_summary().is_none(),
        "subsequent successful sites save must auto-clear persistence fault"
    );

    faulty.begin_shutdown();
    faulty.finish_shutdown();

    // Direct 3-slot PersistenceFaults independent slot tracking & dismiss.
    let faults = PersistenceFaults::default();
    assert!(faults.set_settings_result(Some("disk full".to_owned())));
    assert!(faults.set_sites_result(Some("denied".to_owned())));
    assert!(faults.set_session_result(Some("locked".to_owned())));
    let all_three = faults.summary().expect("all three slots");
    assert!(
        all_three.contains("settings")
            && all_three.contains("session")
            && all_three.contains("sites")
    );
    assert!(faults.set_settings_result(None));
    let remaining = faults.summary().expect("remaining two slots");
    assert!(
        !remaining.contains("settings")
            && remaining.contains("session")
            && remaining.contains("sites")
    );
    faults.dismiss();
    assert!(faults.summary().is_none());
}

#[test]
fn newer_schema_version_files_are_not_corrupted_and_refuse_overwrite() {
    let dir = TestTempDir::new("storage-v2-readonly");
    let paths = StoragePaths::with_root(dir.path());
    std::fs::create_dir_all(paths.settings_path().parent().expect("parent")).expect("mkdir");

    let v2_settings = br#"{"version": 2, "future_setting": true}"#;
    let v2_session = br#"{"version": 2, "open_layers": []}"#;
    let v2_sites = br#"{"version": 2, "sites": []}"#;
    std::fs::write(paths.settings_path(), v2_settings).expect("write v2 settings");
    std::fs::write(paths.session_path(), v2_session).expect("write v2 session");
    std::fs::write(paths.sites_path(), v2_sites).expect("write v2 sites");

    let wakeup: Wakeup = Arc::new(|| {});
    let mut storage = AppStorage::open(wakeup, Some(paths.clone()));

    let warning = storage
        .persistence_fault_summary()
        .expect("newer schema version warning surfaced");
    assert!(warning.contains("settings.json"), "warning={warning}");
    assert!(warning.contains("session.json"), "warning={warning}");
    assert!(warning.contains("sites.json"), "warning={warning}");

    // Dismissing the banner must keep the per-file read-only guards active.
    storage.dismiss_persistence_fault();
    assert!(storage.persistence_fault_summary().is_none());

    // Mutating settings/session/sites and shutting down must NOT overwrite v2 files on disk.
    let _ = storage.mutate_settings(|s| s.show_graticule = !s.show_graticule);
    let _ = storage.mutate_session(|s| {
        s.record_recent_file(std::path::Path::new("/tmp/should_not_overwrite.tif"));
    });
    let _ = storage.mutate_sites(|f| {
        let _ = f.upsert_site(super::sites::SavedSite::new(
            "x",
            "X",
            super::session::WorkspaceSnapshot::default(),
        ));
    });
    storage.begin_shutdown();
    storage.finish_shutdown();

    assert_eq!(std::fs::read(paths.settings_path()).unwrap(), v2_settings);
    assert_eq!(std::fs::read(paths.session_path()).unwrap(), v2_session);
    assert_eq!(std::fs::read(paths.sites_path()).unwrap(), v2_sites);
    assert!(
        !paths
            .settings_path()
            .with_extension("json.corrupt")
            .exists()
    );
    assert!(!paths.session_path().with_extension("json.corrupt").exists());
    assert!(!paths.sites_path().with_extension("json.corrupt").exists());
}
