//! Unit and mock-HTTP integration tests for the 5-Tier Local-First Omnibar
//! (`OmnibarController` + `GeocoderController`), verifying 5-tier ranking,
//! `< 1 ms` zero-HTTP local autocomplete, Offline Mode hard-blocking, and
//! `CatalogDiskCache` (`catalog.sqlite3`) caching via `SqliteCatalogCacheStore`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use veldmap_core::geo::{
    AttributeType, AttributeValue, ColumnSchema, CrsSpec, FeatureTableBuilder, GeoJsonGeometry,
    GeoPoint, Polygon, Ring,
};
use veldmap_core::sync::CancelToken;
use veldmap_net::test_support::{MockHttpResponse, MockHttpServer};
use veldmap_net::{CatalogCacheStore, GeocodeConfig, NetConfig, NetContext, geocode_cache_key};
use veldmap_storage::{CatalogDiskCache, DEFAULT_CATALOG_CACHE_MAX_BYTES, GazetteerIndex};

use crate::stac::SqliteCatalogCacheStore;
use crate::storage::session::{CameraBookmark, SavedCameraPose};
use crate::storage::settings::GeocoderSettings;
use crate::vectors::{VectorManager, VectorStyle};

use super::{
    GeocoderController, OmnibarController, OmnibarTarget, OmnibarTier, OnlineGeocodeStatus,
    geocoder_attribution_for_url,
};

fn build_test_vector_manager() -> VectorManager {
    let mut vm = VectorManager::new(Arc::new(|| {}), CancelToken::new());
    let schema = vec![
        ColumnSchema::new("crop", AttributeType::Text),
        ColumnSchema::new("parcel_code", AttributeType::Text),
    ];
    let mut builder = FeatureTableBuilder::new(CrsSpec::wgs84(), schema).expect("builder");
    let ring = Ring {
        points: vec![
            GeoPoint::new(47.20, 39.65),
            GeoPoint::new(47.20, 39.75),
            GeoPoint::new(47.28, 39.75),
            GeoPoint::new(47.28, 39.65),
            GeoPoint::new(47.20, 39.65),
        ],
    };
    builder
        .push_row(
            Some("PARCEL-402".to_owned()),
            Some("Rostov North Field".to_owned()),
            Some(GeoJsonGeometry::Polygon(Polygon::new(ring))),
            vec![
                AttributeValue::Text("Winter Wheat".to_owned()),
                AttributeValue::Text("CAD-61-402".to_owned()),
            ],
        )
        .expect("push row");
    let table = builder.finish();
    let _ = vm.add_test_table(
        PathBuf::from("/tmp/farm_parcels.geojson"),
        table,
        true,
        1.0,
        false,
        VectorStyle::default(),
    );
    vm
}

#[test]
fn local_ranking_covers_coords_bookmarks_parcels_and_gazetteer() {
    let mut controller = OmnibarController::new();
    let mut vectors = build_test_vector_manager();
    let bookmarks = vec![CameraBookmark {
        name: "Rostov River Bend".to_owned(),
        pose: SavedCameraPose {
            lat_deg: 47.22,
            lon_deg: 39.71,
            height_m: 15_000.0,
            heading_deg: 0.0,
        },
    }];

    // Tier 1: Coordinates & MGRS.
    let dd = controller.update_local("47.2357, 39.7015", &bookmarks, &vectors);
    assert!(!dd.is_empty());
    assert_eq!(dd[0].tier, OmnibarTier::Coordinates);
    assert!(matches!(dd[0].target, OmnibarTarget::Location(_)));

    let mgrs = controller.update_local("37UDQ", &bookmarks, &vectors);
    assert!(!mgrs.is_empty());
    assert_eq!(mgrs[0].tier, OmnibarTier::Coordinates);

    // Tiers 2 + 3 + 4 all match "Rostov" in strict tier order: Bookmark -> Parcel -> Place.
    let t0 = Instant::now();
    let rostov = controller.update_local("Rostov", &bookmarks, &vectors);
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "local autocomplete should be sub-millisecond in release and well under 50ms in debug"
    );
    let tiers: Vec<OmnibarTier> = rostov.iter().map(|s| s.tier).collect();
    assert!(tiers.contains(&OmnibarTier::Bookmark));
    assert!(tiers.contains(&OmnibarTier::VectorFeature));
    assert!(tiers.contains(&OmnibarTier::OfflineGazetteer));
    for pair in tiers.windows(2) {
        assert!(
            pair[0] <= pair[1],
            "suggestions must be monotonically ordered by tier: {tiers:?}"
        );
    }

    // Tier 3 attribute & parcel ID lookup (`CAD-61-402` / `Winter Wheat`).
    let parcel_id_hits = controller.update_local("PARCEL-402", &bookmarks, &vectors);
    assert_eq!(parcel_id_hits.len(), 1);
    assert_eq!(parcel_id_hits[0].tier, OmnibarTier::VectorFeature);
    assert!(matches!(
        parcel_id_hits[0].target,
        OmnibarTarget::VectorFeature {
            bounds: Some(_),
            ..
        }
    ));

    let attr_hits = controller.update_local("Winter Wheat", &bookmarks, &vectors);
    assert_eq!(attr_hits.len(), 1);
    assert_eq!(attr_hits[0].tier, OmnibarTier::VectorFeature);
    assert!(attr_hits[0].subtitle.contains("crop: Winter Wheat"));

    // Tier 4 Unicode & Cyrillic gazetteer match.
    let cyr = controller.update_local("Ростов", &bookmarks, &vectors);
    assert!(
        cyr.iter()
            .any(|s| s.tier == OmnibarTier::OfflineGazetteer && s.title.contains("Rostov"))
    );

    vectors.begin_shutdown();
    vectors.finish_shutdown();
}

#[test]
fn geocoder_controller_enforces_opt_in_offline_block_and_sqlite_catalog_cache() {
    let hit_count = Arc::new(AtomicUsize::new(0));
    let hit_srv = Arc::clone(&hit_count);
    let server = MockHttpServer::start_sync(move |_req, _stop| {
        hit_srv.fetch_add(1, Ordering::SeqCst);
        Some(MockHttpResponse {
            status: 200,
            reason: "OK".to_owned(),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: br#"[
                {
                    "place_id": 99,
                    "lat": "64.1466",
                    "lon": "-21.9426",
                    "display_name": "Reykjavik, Capital Region, Iceland",
                    "category": "place",
                    "type": "city",
                    "boundingbox": ["64.05", "64.25", "-22.10", "-21.75"]
                }
            ]"#
            .to_vec(),
        })
    });

    let disk = Arc::new(
        CatalogDiskCache::open_in_memory(DEFAULT_CATALOG_CACHE_MAX_BYTES).expect("mem catalog db"),
    );
    let store: Arc<dyn CatalogCacheStore> =
        Arc::new(SqliteCatalogCacheStore::new(Arc::clone(&disk)));
    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
    let shutdown = CancelToken::new();

    let mut geocoder = GeocoderController::new(
        Some(Arc::clone(&net)),
        Some(Arc::clone(&store)),
        Arc::new(|| {}),
        shutdown.clone(),
    );

    // 1. Disabled by default: zero HTTP traffic.
    let disabled_cfg = GeocodeConfig {
        base_url: server.base_url(),
        ..GeocodeConfig::default()
    };
    assert!(!disabled_cfg.enabled);
    assert!(geocoder.submit("Reykjavik", disabled_cfg, false));
    assert!(matches!(
        geocoder.status_for_query("Reykjavik"),
        OnlineGeocodeStatus::Error(_)
    ));
    assert_eq!(hit_count.load(Ordering::SeqCst), 0);

    // 2. Enabled, but Offline Mode active: hard-blocked with zero HTTP traffic.
    let enabled_cfg = GeocodeConfig {
        enabled: true,
        base_url: server.base_url(),
        min_interval: Duration::from_millis(10),
        ..GeocodeConfig::default()
    };
    assert!(geocoder.submit("Reykjavik", enabled_cfg.clone(), true));
    assert!(matches!(
        geocoder.status_for_query("Reykjavik"),
        OnlineGeocodeStatus::Error(ref msg) if msg.contains("Offline Mode")
    ));
    assert_eq!(hit_count.load(Ordering::SeqCst), 0);

    // 3. Enabled & Online: issues 1 HTTP request and writes `"geocode:v1:<hash>"` into SQLite.
    let rev_before = geocoder.rev();
    assert!(geocoder.submit("Reykjavik", enabled_cfg.clone(), false));
    assert!(geocoder.rev() != rev_before);
    assert!(matches!(
        geocoder.status_for_query("Reykjavik"),
        OnlineGeocodeStatus::Searching { .. }
    ));

    let deadline = Instant::now() + Duration::from_secs(5);
    while matches!(
        geocoder.status_for_query("Reykjavik"),
        OnlineGeocodeStatus::Searching { .. }
    ) {
        assert!(Instant::now() < deadline, "timed out waiting for geocode");
        let _ = geocoder.poll_results();
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(hit_count.load(Ordering::SeqCst), 1);
    let results = geocoder.results_for_query("Reykjavik");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tier, OmnibarTier::OnlineGeocode);
    assert_eq!(results[0].title, "Reykjavik");
    assert_eq!(
        geocoder.attribution_for_query("Reykjavik"),
        Some("Results via 127.0.0.1")
    );
    // Query mismatch must NOT bleed stale Tier 5 results or attribution.
    assert!(geocoder.results_for_query("Oslo").is_empty());
    assert!(geocoder.attribution_for_query("Oslo").is_none());
    geocoder.clear();
    assert!(geocoder.attribution_for_query("Reykjavik").is_none());

    // Verify SQLite persistence in `catalog.sqlite3` under `"geocode:v1:<hash>"`.
    let key = geocode_cache_key(&enabled_cfg.base_url, "Reykjavik", enabled_cfg.limit);
    let cached = disk
        .get(&key, 0)
        .expect("sqlite get")
        .expect("expected persisted geocode entry in catalog.sqlite3");
    assert!(!cached.payload.is_empty());

    // 4. Fresh GeocoderController backed by the same SQLite DB hits cache with 0 HTTP.
    let mut geocoder2 = GeocoderController::new(
        Some(Arc::clone(&net)),
        Some(store),
        Arc::new(|| {}),
        shutdown.clone(),
    );
    assert!(geocoder2.submit("reykjavik", enabled_cfg, false));
    let deadline2 = Instant::now() + Duration::from_secs(5);
    while matches!(
        geocoder2.status_for_query("reykjavik"),
        OnlineGeocodeStatus::Searching { .. }
    ) {
        assert!(
            Instant::now() < deadline2,
            "timed out waiting for cached geocode"
        );
        let _ = geocoder2.poll_results();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(hit_count.load(Ordering::SeqCst), 1);
    assert_eq!(geocoder2.results_for_query("reykjavik").len(), 1);

    // 5. GeocoderSettings defaults and validation sanity.
    let mut settings = GeocoderSettings::default();
    assert!(!settings.enabled);
    assert!(settings.validation_error().is_none());
    settings.enabled = true;
    settings.base_url = "ftp://invalid.example".to_owned();
    assert!(settings.validation_error().is_some());
    settings.base_url = "https://nominatim.openstreetmap.org/".to_owned();
    settings.normalize();
    assert_eq!(settings.base_url, "https://nominatim.openstreetmap.org");
    assert!(settings.validation_error().is_none());

    shutdown.cancel();
    net.shutdown();
}

#[test]
fn omnibar_tier_badges_builtin_gazetteer_count_and_geocoder_attribution_formatting() {
    assert_eq!(
        OmnibarTier::OfflineGazetteer.badge_label(),
        "Place (offline)"
    );
    assert!(
        GazetteerIndex::builtin().len() >= 7_000,
        "built-in Natural Earth 1:10m offline gazetteer must contain >= 7,000 entries, got {}",
        GazetteerIndex::builtin().len()
    );

    // Default OpenStreetMap Nominatim emits mandatory ODbL attribution.
    assert_eq!(
        geocoder_attribution_for_url("https://nominatim.openstreetmap.org"),
        "Results via Nominatim · © OpenStreetMap contributors (ODbL)"
    );
    assert_eq!(
        geocoder_attribution_for_url("HTTPS://NOMINATIM.OPENSTREETMAP.ORG:443/search?q=test"),
        "Results via Nominatim · © OpenStreetMap contributors (ODbL)"
    );

    // Custom endpoints emit host-only attribution without leaking credentials or query tokens.
    assert_eq!(
        geocoder_attribution_for_url("https://geo.example.org/nominatim"),
        "Results via geo.example.org"
    );
    assert_eq!(
        geocoder_attribution_for_url("https://user:secret@geo.example.org:8443/v1?api_key=xyz"),
        "Results via geo.example.org"
    );
    assert_eq!(
        geocoder_attribution_for_url("http://[::1]:8080/search"),
        "Results via [::1]"
    );
    assert_eq!(
        geocoder_attribution_for_url("not-a-url"),
        "Results via online geocoder"
    );
}

#[test]
fn omnibar_latin_first_aliases_and_city_fly_to_altitude_cap() {
    use super::{CITY_PLACE_MAX_FLY_TO_HEIGHT_M, format_gazetteer_alt_names};

    // Latin query suppresses non-Latin (e.g. Cyrillic) aliases and avoids repeating primary name.
    assert_eq!(
        format_gazetteer_alt_names("Цюрих; Zurich; Züri", "Zurich", "Zurich"),
        Some("Züri".to_owned())
    );
    assert_eq!(
        format_gazetteer_alt_names("Цюрих; Zurich", "Zürich", "Zurich"),
        Some("Zurich".to_owned())
    );
    assert_eq!(
        format_gazetteer_alt_names("Цюрих; Zurich", "Zurich", "Zurich"),
        None
    );
    // Redundant city prefix aliases (e.g. "Rostov" for "Rostov-on-Don") are dropped
    // and at most one concise alias is retained so coordinates never clip E/W.
    assert_eq!(
        format_gazetteer_alt_names(
            "Rostov; Rostov-na-Donu; Rostov na Donu",
            "Rostov-on-Don",
            "Rostov"
        ),
        Some("Rostov-na-Donu".to_owned())
    );

    // Non-Latin query retains and prioritizes matching non-Latin alias.
    let cyr_fmt = format_gazetteer_alt_names("Rostov; Ростов-на-Дону", "Rostov-on-Don", "Ростов")
        .expect("cyrillic alias");
    assert!(
        cyr_fmt.starts_with("Ростов-на-Дону"),
        "expected Cyrillic match first, got {cyr_fmt}"
    );

    // Built-in gazetteer lookup for "Zurich" produces Latin-clean subtitle and <= 22 km altitude cap.
    let mut controller = OmnibarController::new();
    let mut vectors = build_test_vector_manager();
    let hits = controller.update_local("Zurich", &[], &vectors);
    let zurich = hits
        .iter()
        .find(|s| s.tier == OmnibarTier::OfflineGazetteer)
        .expect("Zurich gazetteer hit");
    assert!(
        !zurich.subtitle.contains('Ц'),
        "Latin query 'Zurich' must not display Cyrillic alias in subtitle: {}",
        zurich.subtitle
    );
    match &zurich.target {
        OmnibarTarget::Coordinates {
            max_height_m: Some(cap),
            ..
        } => {
            assert_eq!(*cap, CITY_PLACE_MAX_FLY_TO_HEIGHT_M);
            assert!(*cap <= 25_000.0);
        }
        other => panic!("expected Coordinates target with altitude cap, got {other:?}"),
    }

    vectors.begin_shutdown();
    vectors.finish_shutdown();
}

#[test]
fn redundant_prefix_alias_handles_cyrillic_and_utf8_en_em_dashes() {
    use super::{format_gazetteer_alt_names, is_redundant_prefix_alias};

    // Exact match and delimiter-separated Cyrillic prefixes (ASCII hyphen, UTF-8 en-dash,
    // UTF-8 em-dash, space, comma, slash) are recognized as redundant without UTF-8 slicing bugs.
    assert!(is_redundant_prefix_alias("москва", "москва"));
    assert!(is_redundant_prefix_alias("ростов", "ростов-на-дону"));
    assert!(is_redundant_prefix_alias(
        "ростов",
        "ростов\u{2013}на\u{2013}дону"
    ));
    assert!(is_redundant_prefix_alias(
        "ростов",
        "ростов\u{2014}на\u{2014}дону"
    ));
    assert!(is_redundant_prefix_alias("нижний", "нижний новгород"));
    assert!(is_redundant_prefix_alias("санкт", "санкт, петербург"));
    assert!(is_redundant_prefix_alias("алматы", "алматы/казахстан"));

    // Mid-word Cyrillic prefix (next char is a Cyrillic letter, not a delimiter) is NOT redundant.
    assert!(!is_redundant_prefix_alias("рост", "ростов-на-дону"));
    assert!(!is_redundant_prefix_alias("моск", "москва"));

    // End-to-end `format_gazetteer_alt_names` drops Cyrillic en/em-dash prefix aliases while
    // retaining distinct Cyrillic aliases.
    assert_eq!(
        format_gazetteer_alt_names(
            "Ростов; Ростов-на-Дону",
            "Ростов\u{2013}на\u{2013}Дону",
            "Ростов"
        ),
        Some("Ростов-на-Дону".to_owned())
    );
    assert_eq!(
        format_gazetteer_alt_names("Ростов", "Ростов\u{2014}на\u{2014}Дону", "Ростов"),
        None
    );
}
