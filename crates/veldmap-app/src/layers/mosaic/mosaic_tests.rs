use std::sync::Arc;
use std::time::{Duration, Instant};

use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};
use veldmap_core::geo::{Camera, wgs84_to_mgrs_tile};
use veldmap_core::sync::CancelToken;
use veldmap_net::{
    CatalogTickItem, CatalogTickPage, DEFAULT_ACTIVE_WINDOW_TTL_SECS, StacAsset, StacItem,
    YearMonth,
};

use crate::layers::mosaic::catalog_mosaic::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicOpenRequest, CatalogSceneSlotKey,
    CatalogTemporalMosaic, DiscoveredTick, HydrateMissDisposition,
};
use crate::layers::mosaic::planner::{
    ANALYTICAL_EXIT_MGRS_TILES, ANALYTICAL_EXIT_MPP, ANALYTICAL_MAX_MGRS_TILES, ANALYTICAL_MAX_MPP,
    CatalogCascadeDecision, CatalogMosaicLens, CatalogStreamKind, MAX_COMPOSITE_STACK_PER_TILE,
    MAX_CONCURRENT_BANDSET_OPENS, MAX_CONCURRENT_VISUAL_OPENS, MOSAIC_SETTLE_DEBOUNCE,
    SceneProvenance, SettleDebouncer, TIMELINE_DISCOVERY_MAX_MPP, VISUAL_EXIT_MGRS_TILES,
    VISUAL_EXIT_MPP, VISUAL_MAX_MGRS_TILES, VISUAL_MAX_MPP, months_for_temporal_query,
    plan_catalog_cascade, plan_catalog_cascade_with_hysteresis, resolve_stac_item_open_plan,
    select_scenes_for_mgrs_tile, visible_mgrs_tiles_for_camera,
};
use crate::layers::remote_opener::OpenSlotError;

fn make_tick(id: &str, datetime: &str, cloud: Option<f32>, mgrs: &str) -> CatalogTickItem {
    make_tick_with_nodata(id, datetime, cloud, None, mgrs)
}

fn make_tick_with_nodata(
    id: &str,
    datetime: &str,
    cloud: Option<f32>,
    nodata: Option<f32>,
    mgrs: &str,
) -> CatalogTickItem {
    CatalogTickItem {
        id: id.to_owned(),
        collection: Some("sentinel-2-c1-l2a".to_owned()),
        datetime: Some(datetime.to_owned()),
        cloud_cover: cloud,
        nodata_percentage: nodata,
        snow_ice_percentage: None,
        thin_cirrus_percentage: None,
        cloud_shadow_percentage: None,
        platform: Some("sentinel-2a".to_owned()),
        mgrs_tile: Some(mgrs.to_owned()),
        processing_level: Some("L2A".to_owned()),
        bbox: None,
    }
}

fn make_mgrs_list(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| format!("32TL{}", (b'A' + (i as u8 % 26)) as char))
        .collect()
}

fn make_s2_stac_item(id: &str) -> StacItem {
    let assets: Vec<StacAsset> = ["visual", "red", "green", "blue", "nir", "swir22", "scl"]
        .into_iter()
        .map(|key| StacAsset {
            key: key.to_owned(),
            href: format!("https://example.test/{id}/{key}.tif"),
            title: Some(key.to_owned()),
            media_type: Some("image/tiff; application=geotiff; profile=cloud-optimized".to_owned()),
            roles: vec!["data".to_owned()],
            gsd: Some(10.0),
            eo_bands: Vec::new(),
            raster_bands: Vec::new(),
        })
        .collect();
    StacItem {
        id: id.to_owned(),
        collection: Some("sentinel-2-c1-l2a".to_owned()),
        self_href: Some(format!("https://example.test/items/{id}")),
        datetime: Some("2025-07-15T10:20:30Z".to_owned()),
        bbox: Some([10.0, 45.0, 11.0, 46.0]),
        cloud_cover: Some(5.0),
        nodata_percentage: None,
        snow_ice_percentage: None,
        thin_cirrus_percentage: None,
        cloud_shadow_percentage: None,
        platform: Some("sentinel-2a".to_owned()),
        mgrs_tile: Some("32TLS".to_owned()),
        processing_level: Some("L2A".to_owned()),
        geometry: None,
        assets,
    }
}

#[test]
fn cascade_enforces_dual_gsd_and_mgrs_tile_cutoffs_and_skips_visual_for_analytical() {
    // 1. Orbital zoom: both visual and analytical lenses defer to basemap (TooCoarse).
    assert!(matches!(
        plan_catalog_cascade(
            &CatalogMosaicLens::TrueColor,
            false,
            500.0,
            make_mgrs_list(4)
        ),
        CatalogCascadeDecision::TooCoarse { .. }
    ));
    assert!(matches!(
        plan_catalog_cascade(
            &CatalogMosaicLens::TrueColor,
            false,
            100.0,
            make_mgrs_list(VISUAL_MAX_MGRS_TILES + 1)
        ),
        CatalogCascadeDecision::TooCoarse { .. }
    ));

    // 2. TrueColor without QA mask streams Visual at <= 200 m/px & <= 9 MGRS tiles.
    assert!(matches!(
        plan_catalog_cascade(
            &CatalogMosaicLens::TrueColor,
            false,
            VISUAL_MAX_MPP,
            make_mgrs_list(VISUAL_MAX_MGRS_TILES)
        ),
        CatalogCascadeDecision::Stream {
            kind: CatalogStreamKind::Visual,
            ..
        }
    ));

    // 3. TrueColor WITH QA mask enters the regional overview tier (`Visual`, depth-1 TCI)
    //    between `150..=300 m/px` (up to `VISUAL_MAX_MGRS_TILES`), and streams physical
    //    BandMath("true_color") + QA at `<= 150 m/px` & `<= ANALYTICAL_MAX_MGRS_TILES`.
    assert!(matches!(
        plan_catalog_cascade(
            &CatalogMosaicLens::TrueColor,
            true,
            180.0,
            make_mgrs_list(4)
        ),
        CatalogCascadeDecision::Stream {
            kind: CatalogStreamKind::Visual,
            regional_overview: true,
            ..
        }
    ));
    assert!(matches!(
        plan_catalog_cascade(
            &CatalogMosaicLens::TrueColor,
            true,
            350.0,
            make_mgrs_list(4)
        ),
        CatalogCascadeDecision::TooCoarse { .. }
    ));
    assert!(matches!(
        plan_catalog_cascade(
            &CatalogMosaicLens::TrueColor,
            true,
            ANALYTICAL_MAX_MPP,
            make_mgrs_list(ANALYTICAL_MAX_MGRS_TILES)
        ),
        CatalogCascadeDecision::Stream {
            kind: CatalogStreamKind::BandMath(ref id),
            regional_overview: false,
            ..
        } if id == "true_color"
    ));

    // 4. Analytical lens (NDVI) skips visual completely: TooCoarse at 180 m/px or > 6 MGRS tiles.
    let ndvi_lens = CatalogMosaicLens::analytical("ndvi");
    assert!(matches!(
        plan_catalog_cascade(&ndvi_lens, true, 180.0, make_mgrs_list(4)),
        CatalogCascadeDecision::TooCoarse { .. }
    ));
    assert!(matches!(
        plan_catalog_cascade(
            &ndvi_lens,
            true,
            100.0,
            make_mgrs_list(ANALYTICAL_MAX_MGRS_TILES + 1)
        ),
        CatalogCascadeDecision::TooCoarse { .. }
    ));
    assert!(matches!(
        plan_catalog_cascade(
            &ndvi_lens,
            true,
            ANALYTICAL_MAX_MPP,
            make_mgrs_list(ANALYTICAL_MAX_MGRS_TILES)
        ),
        CatalogCascadeDecision::Stream {
            kind: CatalogStreamKind::BandMath(ref id),
            ..
        } if id == "ndvi"
    ));
}

#[test]
fn single_pass_and_cloud_free_composite_scene_selection_and_month_spanning() {
    let target = UtcDate::new(2025, 7, 3).expect("valid date");
    let june = YearMonth::new(2025, 6).expect("ym");
    let july = YearMonth::new(2025, 7).expect("ym");
    // SinglePass at July 3 is strictly exact-date -> only July is required.
    let sp_months = months_for_temporal_query(target, SceneTemporalMode::SinglePass);
    assert_eq!(sp_months, vec![july]);

    // CloudFreeComposite(14d) at July 3 trails backward [2025-06-20 .. 2025-07-03] -> spans June + July.
    let cfc_months = months_for_temporal_query(target, SceneTemporalMode::cloud_free_composite(14));
    assert!(cfc_months.contains(&june));
    assert!(cfc_months.contains(&july));

    let items = vec![
        make_tick("S2_JUN27_CLEAR", "2025-06-27T10:00:00Z", Some(5.0), "32TLS"),
        make_tick("S2_JUN29_MID", "2025-06-29T10:00:00Z", Some(15.0), "32TLS"),
        make_tick("S2_JUL02_NEAR", "2025-07-02T10:00:00Z", Some(20.0), "32TLS"),
        make_tick(
            "S2_JUL03_CLOUDY",
            "2025-07-03T10:00:00Z",
            Some(95.0),
            "32TLS",
        ),
        make_tick(
            "S2_JUL01_EXTRA",
            "2025-07-01T10:00:00Z",
            Some(30.0),
            "32TLS",
        ),
    ];

    // SinglePass is strictly exact-date and renders the actual acquisition on
    // target_date (even if 95% cloudy) without silently substituting another day.
    let sp =
        select_scenes_for_mgrs_tile(&items, "32TLS", target, SceneTemporalMode::SinglePass, 50.0);
    assert_eq!(sp.len(), 1);
    assert_eq!(sp[0].id, "S2_JUL03_CLOUDY");

    // CloudFreeComposite(14d) picks up to MAX_COMPOSITE_STACK_PER_TILE (3) in
    // back-to-front painter's order (clearest/best scene LAST so GPU draws it on top).
    let cfc = select_scenes_for_mgrs_tile(
        &items,
        "32TLS",
        target,
        SceneTemporalMode::cloud_free_composite(14),
        50.0,
    );
    assert_eq!(cfc.len(), MAX_COMPOSITE_STACK_PER_TILE);
    assert_eq!(
        cfc.last().map(|t| t.id.as_str()),
        Some("S2_JUN27_CLEAR"),
        "painter's order must place best/clearest scene last: {cfc:?}"
    );
    assert!(
        cfc.iter().all(|t| t.id != "S2_JUL03_CLOUDY"),
        "scenes exceeding max_cloud_cover must be excluded"
    );
}

#[test]
fn settle_debouncer_enforces_300ms_and_allows_explicit_bypass() {
    let mut debouncer = SettleDebouncer::new(MOSAIC_SETTLE_DEBOUNCE);
    let t0 = Instant::now();
    let tiles = vec!["32TLS".to_owned()];

    // Initial observation uses constructor's bypass_once so initial layer open settles immediately.
    assert!(debouncer.observe_and_check_settled(45.0, 10.0, 80.0, &tiles, t0));

    // Subsequent camera pan arms the 300 ms debounce window.
    let t1 = t0 + Duration::from_millis(10);
    assert!(!debouncer.observe_and_check_settled(45.5, 10.5, 80.0, &tiles, t1));
    assert!(debouncer.remaining_delay(t1).is_some());
    assert!(!debouncer.take_elapsed_settle(t1 + Duration::from_millis(150)));
    // Once 300 ms elapse, `take_elapsed_settle` fires strictly once so the scene
    // scheduler marks dirty and runs post-settle discovery/opens.
    assert!(debouncer.take_elapsed_settle(t1 + MOSAIC_SETTLE_DEBOUNCE));
    assert!(!debouncer.take_elapsed_settle(t1 + MOSAIC_SETTLE_DEBOUNCE));
    assert!(debouncer.observe_and_check_settled(
        45.5,
        10.5,
        80.0,
        &tiles,
        t1 + MOSAIC_SETTLE_DEBOUNCE
    ));
    assert_eq!(debouncer.remaining_delay(t1 + MOSAIC_SETTLE_DEBOUNCE), None);

    // Moving camera re-arms debounce; explicit bypass settles immediately.
    let t2 = t1 + Duration::from_millis(400);
    assert!(!debouncer.observe_and_check_settled(46.0, 11.0, 80.0, &tiles, t2));
    debouncer.bypass_debounce();
    assert!(debouncer.observe_and_check_settled(46.0, 11.0, 80.0, &tiles, t2));
}

#[test]
fn stac_item_open_plan_maps_visual_and_analytical_presets_without_stac_module() {
    let s2 = veldmap_core::domain::find_sensor_profile("sentinel-2-l2a").expect("s2 profile");
    let item = make_s2_stac_item("S2A_32TLS_20250715");
    assert!(resolve_stac_item_open_plan(&s2, &item, &CatalogStreamKind::Visual).is_some());
    assert!(
        resolve_stac_item_open_plan(&s2, &item, &CatalogStreamKind::BandMath("ndvi".to_owned()))
            .is_some()
    );
    assert!(
        resolve_stac_item_open_plan(&s2, &item, &CatalogStreamKind::BandMath("nbr".to_owned()))
            .is_some()
    );
    assert!(
        resolve_stac_item_open_plan(
            &s2,
            &item,
            &CatalogStreamKind::BandMath("true_color".to_owned())
        )
        .is_some()
    );

    // Multi-sensor wiring: Landsat C2 L2 profile maps SR_B5/SR_B4 + QA_PIXEL
    // and rejects Sentinel-2-only NDRE (no rededge1 band).
    let landsat =
        veldmap_core::domain::find_sensor_profile("landsat-c2-l2").expect("landsat profile");
    let landsat_item = StacItem {
        id: "LC09_L2SP_025031_20250715".to_owned(),
        collection: Some("landsat-c2-l2".to_owned()),
        datetime: Some("2025-07-15T16:40:00Z".to_owned()),
        cloud_cover: Some(3.0),
        nodata_percentage: None,
        snow_ice_percentage: None,
        thin_cirrus_percentage: None,
        cloud_shadow_percentage: None,
        platform: Some("landsat-9".to_owned()),
        processing_level: Some("L2".to_owned()),
        mgrs_tile: None,
        self_href: None,
        bbox: None,
        geometry: None,
        assets: vec![
            StacAsset {
                key: "SR_B5".to_owned(),
                href: "https://example.invalid/SR_B5.tif".to_owned(),
                title: None,
                media_type: Some("image/tiff; application=geotiff".to_owned()),
                roles: vec!["data".to_owned()],
                gsd: Some(30.0),
                eo_bands: Vec::new(),
                raster_bands: Vec::new(),
            },
            StacAsset {
                key: "SR_B4".to_owned(),
                href: "https://example.invalid/SR_B4.tif".to_owned(),
                title: None,
                media_type: Some("image/tiff; application=geotiff".to_owned()),
                roles: vec!["data".to_owned()],
                gsd: Some(30.0),
                eo_bands: Vec::new(),
                raster_bands: Vec::new(),
            },
            StacAsset {
                key: "QA_PIXEL".to_owned(),
                href: "https://example.invalid/QA_PIXEL.tif".to_owned(),
                title: None,
                media_type: Some("image/tiff; application=geotiff".to_owned()),
                roles: vec!["cloud".to_owned()],
                gsd: Some(30.0),
                eo_bands: Vec::new(),
                raster_bands: Vec::new(),
            },
        ],
    };
    let plan = resolve_stac_item_open_plan(
        &landsat,
        &landsat_item,
        &CatalogStreamKind::BandMath("ndvi".to_owned()),
    )
    .expect("Landsat NDVI plan");
    match plan {
        super::planner::CatalogSceneOpenSpec::BandMath { bands, qa } => {
            assert_eq!(bands.len(), 2);
            assert!(qa.is_some(), "Landsat NDVI plan must attach QA_PIXEL");
        }
        other => panic!("expected BandMath plan, got {other:?}"),
    }
    assert!(
        resolve_stac_item_open_plan(
            &landsat,
            &landsat_item,
            &CatalogStreamKind::BandMath("ndre".to_owned())
        )
        .is_none(),
        "Landsat C2 L2 lacks rededge1 and must not resolve NDRE"
    );

    // CatalogTemporalMosaic derives its QA schema & summary sensor_profile_id from SensorProfile.
    let mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            sensor_profile_id: Some("landsat-c2-l2".to_owned()),
            lens: CatalogMosaicLens::analytical("ndvi"),
            ..CatalogMosaicOpenRequest::default()
        },
        SceneClock::from_utc_date(UtcDate::new(2025, 7, 15).expect("date")),
    );
    let summary = mosaic.to_summary();
    assert_eq!(summary.sensor_profile_id.as_deref(), Some("landsat-c2-l2"));
    assert_eq!(summary.band_math.qa_schema.id(), "landsat_qa_pixel");

    // QA-less sensor profiles (e.g. SAR Sentinel-1 RTC) keep qa_mask_enabled false even if requested.
    let sar_mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            sensor_profile_id: Some("sentinel-1-rtc".to_owned()),
            lens: CatalogMosaicLens::analytical("sar_vv_vh_db"),
            qa_mask_enabled: true,
            ..CatalogMosaicOpenRequest::default()
        },
        SceneClock::from_utc_date(UtcDate::new(2025, 7, 15).expect("date")),
    );
    assert!(!sar_mosaic.band_math_style().qa_mask_enabled());
}

#[test]
fn catalog_mosaic_enforces_concurrent_open_cap_retry_backoff_and_epoch_pinning() {
    let date_b = UtcDate::new(2025, 7, 15).expect("date");
    let date_a = UtcDate::new(2025, 6, 15).expect("date");
    let mut clock = SceneClock::from_utc_date(date_b);
    clock.pin_comparison(SceneEpochComparison::from_dates(date_a, date_b));

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    let _ = mosaic.apply_edit(CatalogMosaicEdit::SetCompareMode(
        CatalogMosaicCompareMode::EpochSwipe,
    ));

    // Seed 4 visible MGRS tiles (all hydrated) for both Epoch A and Epoch B (8 scenes > cap 6).
    let tiles = vec![
        "32TLS".to_owned(),
        "32TLT".to_owned(),
        "32TMT".to_owned(),
        "32TMS".to_owned(),
    ];
    mosaic.set_test_viewport_state(
        tiles.clone(),
        CatalogStreamKind::BandMath("ndvi".to_owned()),
    );

    let july = YearMonth::new(2025, 7).expect("ym");
    let june = YearMonth::new(2025, 6).expect("ym");
    let mut item_ids = Vec::new();
    for tile in &tiles {
        let id_b = format!("S2_{tile}_20250715");
        let id_a = format!("S2_{tile}_20250615");
        item_ids.push(id_b.clone());
        item_ids.push(id_a.clone());
        mosaic.on_discover_complete(
            tile.clone(),
            july,
            Ok(Arc::new(CatalogTickPage {
                items: vec![make_tick(&id_b, "2025-07-15T10:00:00Z", Some(5.0), tile)],
                fetched_at_unix_secs: 0,
                is_stale: false,
            })),
        );
        mosaic.on_discover_complete(
            tile.clone(),
            june,
            Ok(Arc::new(CatalogTickPage {
                items: vec![make_tick(&id_a, "2025-06-15T10:00:00Z", Some(5.0), tile)],
                fetched_at_unix_secs: 0,
                is_stale: false,
            })),
        );
    }
    let hydrated: Vec<StacItem> = item_ids.iter().map(|id| make_s2_stac_item(id)).collect();
    mosaic.on_hydrate_complete(1, &item_ids, Ok(hydrated));

    // First take_pending_work must enforce `<= MAX_CONCURRENT_BANDSET_OPENS` (6) opens!
    let cancel = CancelToken::new();
    let mut seq = 10u64;
    let work = mosaic.take_pending_work(true, true, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(
        work.scene_opens.len(),
        MAX_CONCURRENT_BANDSET_OPENS,
        "BandSet concurrent opens must be capped at MAX_CONCURRENT_BANDSET_OPENS"
    );
    // Closest-to-center tile (`32TLS`) must be scheduled first.
    assert_eq!(
        work.scene_opens[0].provenance.mgrs_tile.as_deref(),
        Some("32TLS")
    );

    // Retryable Busy/Offline error defers slot back to unloaded (not permanent error).
    let first = &work.scene_opens[0];
    let (changed, evicted) = mosaic.on_scene_open_complete(
        first.slot_key.clone(),
        first.open_seq,
        first.provenance.clone(),
        Err(OpenSlotError::Offline),
    );
    assert!(changed);
    assert!(evicted.is_empty());
    let summary = mosaic.to_summary();
    assert_eq!(
        summary.failed_scenes, 0,
        "retryable Offline error must not mark scene permanently failed"
    );

    // Switching to Visual TrueColor allows up to MAX_CONCURRENT_VISUAL_OPENS (4).
    const {
        assert!(MAX_CONCURRENT_VISUAL_OPENS >= MAX_CONCURRENT_BANDSET_OPENS);
    }
    let dummy_key = CatalogSceneSlotKey {
        item_id: "S2_32TLS_20250715".to_owned(),
        stream_kind: CatalogStreamKind::BandMath("ndvi".to_owned()),
    };
    assert!(mosaic.planned_epoch_b().iter().any(|p| p.key == dummy_key));
    assert!(!mosaic.planned_epoch_a().is_empty());
    assert!(
        mosaic.logical_appetite_weight_bytes() > 0,
        "band-scaled VRAM appetite must stay positive"
    );
    let _ = SceneProvenance {
        scene_id: "S2_32TLS_20250715".to_owned(),
        acquisition_utc: Some("2025-07-15T10:00:00Z".to_owned()),
        date_label: "2025-07-15".to_owned(),
        mgrs_tile: Some("32TLS".to_owned()),
        cloud_cover: Some(5.0),
    };
}

#[test]
fn catalog_mosaic_offline_and_errors_never_leak_slots_or_spin_retry_and_set_lens_updates_cascade() {
    let date_b = UtcDate::new(2025, 7, 15).expect("date");
    let clock = SceneClock::from_utc_date(date_b);
    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            qa_mask_enabled: false,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );

    // Seed visual stream at 190 m/px (inside regional overview tier <= 300 m/px).
    // Exact-date SinglePass on 2025-07-15 requires only July (1 monthly page).
    let tiles = vec!["32TLS".to_owned()];
    mosaic.set_test_viewport_state(tiles.clone(), CatalogStreamKind::Visual);
    let july = YearMonth::new(2025, 7).expect("ym");
    let cancel = CancelToken::new();
    let mut seq = 1u64;

    // 1. Offline discover miss suppresses tight re-dispatch until RetryFailed.
    let w1 = mosaic.take_pending_work(true, false, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w1.discovers.len(), 1);
    assert!(w1.hydrates.is_empty());
    assert!(w1.scene_opens.is_empty());
    for req in &w1.discovers {
        mosaic.on_discover_offline_miss(&req.mgrs_tile, req.month);
    }
    let w2 = mosaic.take_pending_work(true, false, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w2.discovers.is_empty(),
        "offline miss must not spin re-emitting discover every frame"
    );

    // 2. RetryFailed clears offline/failed markers; Tier-1 Err suppresses spin-loop too.
    let _ = mosaic.apply_edit(CatalogMosaicEdit::RetryFailed);
    let w3 = mosaic.take_pending_work(true, true, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w3.discovers.len(), 1);
    for req in &w3.discovers {
        assert!(mosaic.on_discover_complete(
            req.mgrs_tile.clone(),
            req.month,
            Err("503 upstream".to_owned()),
        ));
    }
    let w4 = mosaic.take_pending_work(true, true, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w4.discovers.is_empty(),
        "failed Tier-1 discover must not spin-retry until RetryFailed"
    );

    // 3. Offline `allow_network = false` probes persistent `stac_items` & `cog_headers`
    //    caches without issuing HTTP; offline misses suppress spin-loops until returning
    //    online, and Tier-2 Err online stops spin-loop until RetryFailed.
    let _ = mosaic.apply_edit(CatalogMosaicEdit::RetryFailed);
    mosaic.on_discover_complete(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_32TLS_20250715",
                "2025-07-15T10:00:00Z",
                Some(5.0),
                "32TLS",
            )],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
    );
    let w_off = mosaic.take_pending_work(true, false, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_off.hydrates.len(), 1);
    assert!(
        !w_off.hydrates[0].allow_network,
        "offline hydrate must carry allow_network=false to read cached stac_items only"
    );
    assert!(w_off.scene_opens.is_empty());
    // Offline hydrate miss clears in-flight state and suppresses spin-re-dispatch.
    mosaic.on_hydrate_offline_miss(w_off.hydrates[0].seq, &w_off.hydrates[0].item_ids);
    assert_eq!(mosaic.to_summary().hydrating_items, 0);
    assert_eq!(mosaic.to_summary().loading_scenes, 0);
    let w_off_again = mosaic.take_pending_work(true, false, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_off_again.hydrates.is_empty(),
        "offline hydrate miss must not spin re-dispatching while offline"
    );

    let w_on = mosaic.take_pending_work(true, true, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_on.hydrates.len(), 1);
    assert!(w_on.hydrates[0].allow_network);
    let hyd = &w_on.hydrates[0];
    assert!(mosaic.on_hydrate_complete(hyd.seq, &hyd.item_ids, Err("502 bad gateway".to_owned())));
    let w_after_err = mosaic.take_pending_work(true, true, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_after_err.hydrates.is_empty(),
        "failed Tier-2 hydrate must not spin-retry until RetryFailed"
    );

    // 4. Switching lens from TrueColor (visual @ 190 m/px) to Analytical(NDVI) immediately
    //    re-evaluates cascade to TooCoarse (active_stream_kind == None) before next frame.
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(
        CatalogMosaicLens::analytical("ndvi"),
    ));
    assert!(changed);
    assert!(
        mosaic.is_too_coarse(),
        "SetLens to NDVI at 190 m/px must immediately transition cascade to TooCoarse"
    );
    assert_eq!(mosaic.active_stream_kind(), None);
}

#[test]
fn visible_mgrs_tiles_for_camera_resolves_center_respects_coarse_cutoff_and_skips_polar_ups() {
    let width_px = 1280u32;
    let height_px = 720u32;
    let aspect = f64::from(width_px) / f64::from(height_px);

    // 1. Mid-latitude zoom-in over the Swiss Alps returns the center MGRS tile first.
    let zoom_in = Camera::at(46.5, 8.0, 50_000.0);
    let frustum_in = zoom_in.frustum(aspect);
    let mpp_in = zoom_in.metres_per_pixel(f64::from(height_px));
    assert!(mpp_in < VISUAL_MAX_MPP);
    let tiles = visible_mgrs_tiles_for_camera(&zoom_in, &frustum_in, mpp_in, width_px, height_px);
    let Some(expected_center) = wgs84_to_mgrs_tile(46.5, 8.0) else {
        panic!("expected valid MGRS tile at (46.5, 8.0)");
    };
    assert!(
        !tiles.is_empty(),
        "zoomed-in mid-latitude camera must discover at least one visible MGRS tile"
    );
    assert_eq!(
        tiles.first(),
        Some(&expected_center),
        "closest-to-center MGRS tile must sort first: {tiles:?}"
    );

    // 2. Coarse cutoff (> VISUAL_MAX_MPP * 1.25) returns empty immediately.
    let coarse = Camera::at(46.5, 8.0, 500_000.0);
    let frustum_coarse = coarse.frustum(aspect);
    let mpp_coarse = coarse.metres_per_pixel(f64::from(height_px));
    assert!(mpp_coarse > VISUAL_MAX_MPP * 1.25);
    assert!(
        visible_mgrs_tiles_for_camera(&coarse, &frustum_coarse, mpp_coarse, width_px, height_px)
            .is_empty(),
        "coarse camera must return zero MGRS tiles"
    );

    // 3. UPS polar latitudes (> 84 deg N and < -80 deg S) must return empty
    //    without fabricating clamped 84 deg / -80 deg edge tiles.
    for polar_lat in [88.0, -88.0] {
        let polar = Camera::at(polar_lat, 0.0, 50_000.0);
        let frustum_polar = polar.frustum(aspect);
        let mpp_polar = polar.metres_per_pixel(f64::from(height_px));
        assert!(mpp_polar < VISUAL_MAX_MPP);
        let polar_tiles =
            visible_mgrs_tiles_for_camera(&polar, &frustum_polar, mpp_polar, width_px, height_px);
        assert!(
            polar_tiles.is_empty(),
            "UPS polar camera at lat={polar_lat} must not fabricate edge MGRS tiles: {polar_tiles:?}"
        );
    }
}

#[test]
fn discover_cache_revalidates_expired_active_pages_online_and_preserves_stale_pages_offline() {
    let Some(target_date) = UtcDate::new(2025, 7, 15) else {
        panic!("valid target date");
    };
    let Some(june) = YearMonth::new(2025, 6) else {
        panic!("valid june ym");
    };
    let Some(july) = YearMonth::new(2025, 7) else {
        panic!("valid july ym");
    };
    let now_unix = target_date.to_unix_secs_noon();
    let t0 = Instant::now();

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            qa_mask_enabled: false,
            ..CatalogMosaicOpenRequest::default()
        },
        SceneClock::from_utc_date(target_date),
    );
    mosaic.set_test_viewport_state(vec!["32TLS".to_owned()], CatalogStreamKind::Visual);

    // Seed June (historical: ended 15 days before 2025-07-15) with synthetic
    // fetched_at_unix_secs = 0, and July (active window: 30 min TTL) fetched
    // 100 s ago so remaining TTL is (DEFAULT_ACTIVE_WINDOW_TTL_SECS - 100) s.
    assert!(mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        june,
        Ok(Arc::new(CatalogTickPage {
            items: Vec::new(),
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        now_unix,
    ));
    assert!(mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_32TLS_20250715",
                "2025-07-15T10:00:00Z",
                Some(5.0),
                "32TLS",
            )],
            fetched_at_unix_secs: now_unix - 100,
            is_stale: false,
        })),
        t0,
        now_unix,
    ));
    assert_eq!(mosaic.planned_epoch_b().len(), 1);
    assert_eq!(mosaic.planned_epoch_b()[0].key.item_id, "S2_32TLS_20250715");

    let cancel = CancelToken::new();
    let mut seq = 1u64;
    let remaining_secs = DEFAULT_ACTIVE_WINDOW_TTL_SECS.saturating_sub(100);

    // Just before expiry: no re-discover is emitted online.
    let before_expiry = t0 + Duration::from_secs(remaining_secs.saturating_sub(1));
    let w_fresh = mosaic.take_pending_work_at(true, true, before_expiry, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_fresh.discovers.is_empty(),
        "non-expired active-window page must not re-discover early"
    );

    // After expiry while OFFLINE (allow_network = false): no re-discover is
    // emitted and the stale page stays usable without blanking planned scenes.
    let after_expiry = t0 + Duration::from_secs(remaining_secs);
    let w_offline = mosaic.take_pending_work_at(true, false, after_expiry, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_offline.discovers.is_empty(),
        "expired cached page must not trigger re-discover while offline"
    );
    assert_eq!(
        mosaic.planned_epoch_b().len(),
        1,
        "offline stale-while-revalidate must never blank loaded mosaic scenes"
    );

    // After expiry while ONLINE (allow_network = true): only the expired
    // active-window July page triggers re-discover (not historical June), and
    // the stale July scene stays planned while the refresh runs.
    let w_online = mosaic.take_pending_work_at(true, true, after_expiry, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_online.discovers.len(), 1);
    assert_eq!(w_online.discovers[0].mgrs_tile, "32TLS");
    assert_eq!(w_online.discovers[0].month, july);
    assert_eq!(
        mosaic.planned_epoch_b().len(),
        1,
        "stale-while-revalidate must keep prior scenes planned while refreshing"
    );

    // Verify f64 diff stretch edits normalize cleanly without precision loss.
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetDiffStretchRange {
        min: -0.123_456_789,
        max: 0.987_654_321,
    });
    assert!(changed);
    let summary = mosaic.to_summary();
    assert!((summary.diff_stretch_min - (-0.123_456_789)).abs() < 1e-12);
    assert!((summary.diff_stretch_max - 0.987_654_321).abs() < 1e-12);
}

#[test]
fn catalog_mosaic_projects_deduplicated_cloud_ticks_winning_center_date_and_date_bounds() {
    let target = UtcDate::new(2025, 7, 15).expect("target date");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            max_cloud_cover: 60.0,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    // `32TLS` is closest-to-center; `32TLT` is an adjacent visible tile; `33UXP` is off-screen.
    mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned(), "32TLT".to_owned()],
        CatalogStreamKind::BandMath("ndvi".to_owned()),
    );

    let june = YearMonth::new(2025, 6).expect("june");
    let july = YearMonth::new(2025, 7).expect("july");
    let t0 = Instant::now();

    // Feed 32TLS June + July pages, 32TLT July page (with clearer pass on 2025-07-15),
    // and off-screen 33UXP page (must be excluded when visible_mgrs is non-empty).
    let _ = mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        june,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_32TLS_20250625",
                "2025-06-25T10:20:00Z",
                None,
                "32TLS",
            )],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let _ = mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![
                make_tick(
                    "S2_32TLS_20250715",
                    "2025-07-15T10:20:00Z",
                    Some(18.0),
                    "32TLS",
                ),
                make_tick(
                    "S2_32TLS_20250725",
                    "2025-07-25T10:20:00Z",
                    Some(42.0),
                    "32TLS",
                ),
            ],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let _ = mosaic.on_discover_complete_at(
        "32TLT".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![
                // Same date as 32TLS 2025-07-15 but clearer (4% vs 18%) on peripheral tile:
                // center tile 32TLS must keep its true 18% cloud cover rather than being
                // overridden by a corner tile.
                make_tick(
                    "S2_32TLT_20250715",
                    "2025-07-15T10:20:00Z",
                    Some(4.0),
                    "32TLT",
                ),
                // Peripheral-only date 2025-07-16 does not cover the center tile.
                make_tick(
                    "S2_32TLT_20250716",
                    "2025-07-16T10:20:00Z",
                    Some(2.0),
                    "32TLT",
                ),
            ],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let _ = mosaic.on_discover_complete_at(
        "33UXP".to_owned(),
        june,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_33UXP_20250601",
                "2025-06-01T10:20:00Z",
                Some(1.0),
                "33UXP",
            )],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );

    let d_jun25 = UtcDate::new(2025, 6, 25).expect("jun25");
    let d_jul15 = UtcDate::new(2025, 7, 15).expect("jul15");
    let d_jul25 = UtcDate::new(2025, 7, 25).expect("jul25");

    let summary = mosaic.to_summary();
    assert_eq!(
        summary.discovered_ticks,
        vec![
            DiscoveredTick::new(d_jun25, None, None, true),
            DiscoveredTick::new(d_jul15, Some(18.0), None, true),
            DiscoveredTick::new(d_jul25, Some(42.0), None, true),
        ],
        "ticks must prioritize the center MGRS tile (32TLS) over peripheral tiles (32TLT) and exclude off-screen tiles (33UXP)"
    );
    assert_eq!(
        summary.winning_center_date,
        Some(d_jul15),
        "winning center-scene date must come from closest-to-center tile 32TLS"
    );
    assert_eq!(mosaic.date_bounds(), Some((d_jun25, d_jul25)));

    // Hiding the mosaic (`clear_all_wanted`) clears planned scenes so
    // `winning_center_date` does not linger on pre-hide state.
    mosaic.clear_all_wanted();
    assert_eq!(mosaic.winning_center_date(), None);
}

#[test]
fn catalog_mosaic_frame_snapshot_detects_in_place_tick_cloud_and_interior_date_changes() {
    let target = UtcDate::new(2025, 7, 15).expect("target");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            max_cloud_cover: 60.0,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    let july = YearMonth::new(2025, 7).expect("july");
    let t0 = Instant::now();

    // Two MGRS tiles sharing identical tick count (3) and identical min/max
    // dates (Jul 1 .. Jul 25), differing only in an interior tick date/cloud.
    let _ = mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![
                make_tick("S2_A1", "2025-07-01T10:00:00Z", Some(5.0), "32TLS"),
                make_tick("S2_A2", "2025-07-10T10:00:00Z", Some(10.0), "32TLS"),
                make_tick("S2_A3", "2025-07-25T10:00:00Z", Some(20.0), "32TLS"),
            ],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let _ = mosaic.on_discover_complete_at(
        "32TLT".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![
                make_tick("S2_B1", "2025-07-01T10:00:00Z", Some(5.0), "32TLT"),
                make_tick("S2_B2", "2025-07-10T10:00:00Z", Some(45.0), "32TLT"),
                make_tick("S2_B3", "2025-07-25T10:00:00Z", Some(20.0), "32TLT"),
            ],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );

    mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned()],
        CatalogStreamKind::BandMath("ndvi".to_owned()),
    );
    let snap_a = mosaic.frame_snapshot();

    mosaic.set_test_viewport_state(
        vec!["32TLT".to_owned()],
        CatalogStreamKind::BandMath("ndvi".to_owned()),
    );
    let snap_b = mosaic.frame_snapshot();

    assert_ne!(
        snap_a, snap_b,
        "frame_snapshot must change when cached tile panning alters tick cloud cover with constant count & bounds"
    );
}

#[test]
fn planner_nodata_and_unknown_cloud_cover_rules_for_single_pass_and_cloud_free_composite() {
    use crate::layers::mosaic::planner::{
        composite_stack_cap_for_visible_tiles, select_scenes_for_mgrs_tile_with_cap,
    };

    let target = UtcDate::new(2025, 7, 15).expect("target");

    // 1. Unknown cloud_cover (None) is treated as 50.0 (never 0.0) in CloudFreeComposite:
    //    excluded when max_cloud_cover < 50.0, included when >= 50.0.
    //    Meanwhile, exact-date SinglePass renders the actual pass on target_date regardless of cloud threshold.
    let unknown_cc = vec![make_tick_with_nodata(
        "S2_UNKNOWN_CC",
        "2025-07-15T10:00:00Z",
        None,
        Some(0.0),
        "32TLS",
    )];
    assert!(
        select_scenes_for_mgrs_tile(
            &unknown_cc,
            "32TLS",
            target,
            SceneTemporalMode::cloud_free_composite(14),
            40.0
        )
        .is_empty(),
        "cloud_cover: None must default to 50.0 and be filtered out at max_cloud_cover=40%"
    );
    assert_eq!(
        select_scenes_for_mgrs_tile(
            &unknown_cc,
            "32TLS",
            target,
            SceneTemporalMode::cloud_free_composite(14),
            50.0
        )
        .len(),
        1,
        "cloud_cover: None (50.0) must be eligible at max_cloud_cover=50%"
    );
    assert_eq!(
        select_scenes_for_mgrs_tile(
            &unknown_cc,
            "32TLS",
            target,
            SceneTemporalMode::SinglePass,
            40.0
        )
        .len(),
        1,
        "exact-date SinglePass must render the pass on target_date without cloud-threshold substitution"
    );

    // 2. SinglePass is strictly exact-date: it NEVER substitutes a pass from 2 days earlier
    //    even if the exact-date pass is a swath sliver, and when two passes exist on the exact
    //    same date it prefers the fuller-coverage pass over a swath sliver.
    let sliver_and_full = vec![
        make_tick_with_nodata(
            "S2_SLIVER_EXACT_DATE",
            "2025-07-15T10:00:00Z",
            Some(2.0),
            Some(80.0),
            "32TLS",
        ),
        make_tick_with_nodata(
            "S2_FULL_2D_AWAY",
            "2025-07-13T10:00:00Z",
            Some(10.0),
            Some(5.0),
            "32TLS",
        ),
    ];
    let sp = select_scenes_for_mgrs_tile(
        &sliver_and_full,
        "32TLS",
        target,
        SceneTemporalMode::SinglePass,
        50.0,
    );
    assert_eq!(sp.len(), 1);
    assert_eq!(
        sp[0].id, "S2_SLIVER_EXACT_DATE",
        "SinglePass must stay strictly on target_date instead of substituting S2_FULL_2D_AWAY"
    );

    let same_date_pair = vec![
        sliver_and_full[0].clone(),
        make_tick_with_nodata(
            "S2_FULL_EXACT_DATE",
            "2025-07-15T10:05:00Z",
            Some(10.0),
            Some(5.0),
            "32TLS",
        ),
    ];
    let sp_same_date = select_scenes_for_mgrs_tile(
        &same_date_pair,
        "32TLS",
        target,
        SceneTemporalMode::SinglePass,
        50.0,
    );
    assert_eq!(sp_same_date.len(), 1);
    assert_eq!(
        sp_same_date[0].id, "S2_FULL_EXACT_DATE",
        "on the same exact date, SinglePass must prefer fuller coverage over a swath sliver"
    );

    // 3. CloudFreeComposite scores by eff_clear = (1 - nodata/100) * (1 - cc/100) and guarantees
    //    a full-coverage scene at the bottom of the stack (index 0) whenever any exists, even if
    //    slivers have higher raw eff_clear!
    let cfc_items = vec![
        // Sliver 1: nodata=30%, cc=0% -> eff_clear = 0.70
        make_tick_with_nodata(
            "S2_SLIVER_A",
            "2025-07-15T10:00:00Z",
            Some(0.0),
            Some(30.0),
            "32TLS",
        ),
        // Sliver 2: nodata=32%, cc=0% -> eff_clear = 0.68
        make_tick_with_nodata(
            "S2_SLIVER_B",
            "2025-07-14T10:00:00Z",
            Some(0.0),
            Some(32.0),
            "32TLS",
        ),
        // Sliver 3: nodata=35%, cc=0% -> eff_clear = 0.65
        make_tick_with_nodata(
            "S2_SLIVER_C",
            "2025-07-13T10:00:00Z",
            Some(0.0),
            Some(35.0),
            "32TLS",
        ),
        // Full-coverage: nodata=5%, cc=40% -> eff_clear = 0.57 (lower than 3 slivers, yet full!)
        make_tick_with_nodata(
            "S2_FULL_BASE",
            "2025-07-12T10:00:00Z",
            Some(40.0),
            Some(5.0),
            "32TLS",
        ),
    ];
    let cfc = select_scenes_for_mgrs_tile_with_cap(
        &cfc_items,
        "32TLS",
        target,
        SceneTemporalMode::cloud_free_composite(14),
        50.0,
        MAX_COMPOSITE_STACK_PER_TILE,
        None,
    );
    assert_eq!(cfc.len(), MAX_COMPOSITE_STACK_PER_TILE);
    assert_eq!(
        cfc[0].id, "S2_FULL_BASE",
        "CloudFreeComposite must place a full-coverage scene at index 0 (bottom) to prevent swath holes: {cfc:?}"
    );
    assert_eq!(
        cfc.last().map(|t| t.id.as_str()),
        Some("S2_SLIVER_A"),
        "clearest candidate must remain on top (last in painter's order): {cfc:?}"
    );

    // 4. Adaptive composite stack cap: 4 for <= 4 tiles, 3 for 5..=6 tiles, 2 for > 6 tiles.
    assert_eq!(composite_stack_cap_for_visible_tiles(1), 4);
    assert_eq!(composite_stack_cap_for_visible_tiles(4), 4);
    assert_eq!(composite_stack_cap_for_visible_tiles(5), 3);
    assert_eq!(composite_stack_cap_for_visible_tiles(6), 3);
    assert_eq!(composite_stack_cap_for_visible_tiles(7), 2);
    assert_eq!(composite_stack_cap_for_visible_tiles(9), 2);
}

#[test]
fn take_pending_work_opens_scenes_breadth_first_across_visible_mgrs_tiles() {
    let target = UtcDate::new(2025, 7, 15).expect("target");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            max_cloud_cover: 50.0,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    let july = YearMonth::new(2025, 7).expect("july");
    let t0 = Instant::now();

    mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned(), "32TLT".to_owned()],
        CatalogStreamKind::BandMath("ndvi".to_owned()),
    );
    let _ = mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![
                make_tick("S2_TLS_BEST", "2025-07-15T10:00:00Z", Some(8.0), "32TLS"),
                make_tick("S2_TLS_MID", "2025-07-12T10:00:00Z", Some(12.0), "32TLS"),
                make_tick("S2_TLS_BASE", "2025-07-10T10:00:00Z", Some(25.0), "32TLS"),
            ],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let _ = mosaic.on_discover_complete_at(
        "32TLT".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![
                make_tick("S2_TLT_BEST", "2025-07-15T10:00:00Z", Some(9.0), "32TLT"),
                make_tick("S2_TLT_MID", "2025-07-12T10:00:00Z", Some(14.0), "32TLT"),
                make_tick("S2_TLT_BASE", "2025-07-10T10:00:00Z", Some(28.0), "32TLT"),
            ],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );

    let cancel = CancelToken::new();
    let mut seq = 1u64;
    let work = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(work.hydrates.len(), 1, "expected 1 batched hydrate request");
    let hydrate = &work.hydrates[0];
    let hydrate_ids: Vec<&str> = hydrate.item_ids.iter().map(String::as_str).collect();
    assert_eq!(
        &hydrate_ids[0..2],
        &["S2_TLS_BEST", "S2_TLT_BEST"],
        "breadth-first priority must hydrate top scene for EVERY visible MGRS tile before depth-1 stack layers: {hydrate_ids:?}"
    );

    // Complete hydration for all requested items, then verify scene_opens also respect breadth-first order!
    let items: Vec<StacItem> = hydrate
        .item_ids
        .iter()
        .map(|id| make_s2_stac_item(id))
        .collect();
    let _ = mosaic.on_hydrate_complete(hydrate.seq, &hydrate.item_ids, Ok(items));

    let open_work = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(
        open_work.scene_opens.len(),
        MAX_CONCURRENT_BANDSET_OPENS,
        "must schedule up to MAX_CONCURRENT_BANDSET_OPENS"
    );
    let open_ids: Vec<&str> = open_work
        .scene_opens
        .iter()
        .map(|o| o.slot_key.item_id.as_str())
        .collect();
    assert_eq!(
        &open_ids[0..2],
        &["S2_TLS_BEST", "S2_TLT_BEST"],
        "breadth-first priority must open top scene for EVERY visible MGRS tile before depth-1 stack layers: {open_ids:?}"
    );
    assert_eq!(
        open_ids[2], "S2_TLS_MID",
        "third concurrent open advances to depth-1 layer of first tile: {open_ids:?}"
    );
}

#[test]
fn two_tier_priority_discovery_enriches_center_tile_only_when_p1_ready_and_online() {
    // July 16 ± 15 days stays strictly within July 2025 for Priority 1.
    let target = UtcDate::new(2025, 7, 16).expect("target");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            qa_mask_enabled: true,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned(), "32TLT".to_owned()],
        CatalogStreamKind::BandMath("true_color".to_owned()),
    );
    // Active browse window spanning 6 months (Feb..Aug 2025).
    let b_start = UtcDate::new(2025, 2, 1).expect("b_start");
    let b_end = UtcDate::new(2025, 8, 31).expect("b_end");
    assert!(mosaic.set_browse_window(Some((b_start, b_end))));

    let t0 = Instant::now();
    let cancel = CancelToken::new();
    let mut seq = 1u64;

    // 1. First pass: Priority-1 pages are NOT yet cached or in-flight -> MUST emit ONLY Priority 1!
    let w1 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    let july = YearMonth::new(2025, 7).expect("july");
    let p1_months: Vec<(String, YearMonth)> = w1
        .discovers
        .iter()
        .map(|d| (d.mgrs_tile.clone(), d.month))
        .collect();
    assert!(
        p1_months.contains(&("32TLS".to_owned(), july))
            && p1_months.contains(&("32TLT".to_owned(), july)),
        "Priority 1 must emit active month for ALL visible MGRS tiles: {p1_months:?}"
    );
    assert!(
        p1_months.iter().all(|(_, m)| *m == july),
        "Priority 2 must NOT emit before Priority 1 pages are cached or in-flight: {p1_months:?}"
    );

    // 2. While Offline/Metered (`allow_network = false`), Priority 2 MUST be skipped completely!
    let w_metered = mosaic.take_pending_work_at(true, false, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_metered.discovers.is_empty(),
        "Priority 2 must be skipped when Metered or Offline"
    );

    // 3. Now all Priority-1 pages are already in-flight & online -> Priority 2 emits up to 3
    //    additional months for the CENTER MGRS tile ONLY (`32TLS`)!
    let w2 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        !w2.discovers.is_empty() && w2.discovers.len() <= 3,
        "Priority 2 must be bounded to <= 3 additional months, got {:?}",
        w2.discovers.len()
    );
    assert!(
        w2.discovers.iter().all(|d| d.mgrs_tile == "32TLS"),
        "Priority 2 must enrich ONLY the center MGRS tile (32TLS): {:?}",
        w2.discovers
            .iter()
            .map(|d| (&d.mgrs_tile, d.month))
            .collect::<Vec<_>>()
    );
    assert!(
        w2.discovers.iter().all(|d| d.month != july),
        "Priority 2 must not duplicate Priority 1 month"
    );
}

#[test]
fn no_clear_imagery_flag_and_too_coarse_suppresses_stale_ticks() {
    let target = UtcDate::new(2025, 7, 15).expect("target");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            max_cloud_cover: 20.0,
            qa_mask_enabled: true,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned()],
        CatalogStreamKind::BandMath("true_color".to_owned()),
    );

    let t0 = Instant::now();
    let july = YearMonth::new(2025, 7).expect("july");
    // Discovery completed in CloudFreeComposite(14d), but only a 90% cloudy scene exists
    // (filtered out by max_cloud_cover=20%).
    let _ = mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_CLOUDY",
                "2025-07-15T10:00:00Z",
                Some(90.0),
                "32TLS",
            )],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let summary = mosaic.to_summary();
    assert!(
        summary.no_clear_imagery,
        "completed discovery with zero passing scenes must report no_clear_imagery=true"
    );
    assert_eq!(summary.discovered_ticks.len(), 1);
    assert!(!summary.discovered_ticks[0].eligible);

    // Exact-date SinglePass on 2025-07-16 (no pass on that exact date) also reports
    // no_clear_imagery=true with zero planned scenes.
    let mut sp_clock = SceneClock::from_utc_date(UtcDate::new(2025, 7, 16).expect("jul 16"));
    sp_clock.set_mode(SceneTemporalMode::SinglePass);
    let _ = mosaic.sync_scene_clock(sp_clock);
    assert!(mosaic.to_summary().no_clear_imagery);
    assert!(mosaic.planned_epoch_b().is_empty());

    // Zooming out to orbital altitude (`too_coarse`, > TIMELINE_DISCOVERY_MAX_MPP) must suppress stale ticks from 32TLS.
    let orbital_cam = Camera::at(47.37, 8.54, 5_000_000.0);
    let frustum = orbital_cam.frustum(16.0 / 9.0);
    let _ = mosaic.update_for_camera(&orbital_cam, &frustum, 5_000.0, 1280, 720, t0);
    let coarse_summary = mosaic.to_summary();
    assert!(coarse_summary.too_coarse);
    assert!(
        coarse_summary.discovered_ticks.is_empty(),
        "orbital too_coarse mosaic must not expose stale ticks from a previously visited region"
    );
    assert!(!coarse_summary.no_clear_imagery);
}

#[test]
fn priority2_discovery_enumerates_outward_from_anchor_for_multi_year_custom_range() {
    let target = UtcDate::new(2025, 7, 15).expect("target");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            qa_mask_enabled: true,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned()],
        CatalogStreamKind::BandMath("true_color".to_owned()),
    );
    // Multi-year custom range (> 24 months) with active_date near the end (2025-07-15).
    let b_start = UtcDate::new(2020, 1, 1).expect("b_start");
    let b_end = UtcDate::new(2025, 12, 31).expect("b_end");
    assert!(mosaic.set_browse_window(Some((b_start, b_end))));

    let t0 = Instant::now();
    let cancel = CancelToken::new();
    let mut seq = 1u64;

    // 1. Emit Priority-1 pages first (2025-07 only for exact-date SinglePass on 2025-07-15).
    let w1 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    let p1_months: Vec<YearMonth> = w1.discovers.iter().map(|d| d.month).collect();
    let june_2025 = YearMonth::new(2025, 6).expect("2025-06");
    let july_2025 = YearMonth::new(2025, 7).expect("2025-07");
    assert_eq!(
        p1_months,
        vec![july_2025],
        "expected Priority 1 to request only 2025-07 for exact-date SinglePass, got {p1_months:?}"
    );

    // 2. Now Priority 2 runs and must pick the up-to-3 months nearest 2025-07, NOT 2020-01!
    let w2 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    let p2_months: Vec<YearMonth> = w2.discovers.iter().map(|d| d.month).collect();
    let aug_2025 = YearMonth::new(2025, 8).expect("2025-08");
    let sep_2025 = YearMonth::new(2025, 9).expect("2025-09");
    let jan_2020 = YearMonth::new(2020, 1).expect("2020-01");
    assert_eq!(
        p2_months,
        vec![aug_2025, june_2025, sep_2025],
        "Priority 2 must pick months adjacent to anchor 2025-07, not stall near 2020-01"
    );
    assert!(!p2_months.contains(&jan_2020));
}

#[test]
fn cloud_free_composite_excludes_off_viewport_slivers_centers_window_and_excludes_scl_cirrus() {
    use crate::layers::mosaic::planner::{
        select_scenes_for_mgrs_tile_with_cap, viewport_geo_bbox_for_camera,
    };
    use veldmap_core::domain::DEFAULT_SENTINEL2_SCL_MASK_BITS;

    // 1. DEFAULT_SENTINEL2_SCL_MASK_BITS excludes Thin Cirrus (1 << 10) while
    //    preserving NoData (0), Saturated (1), Cloud Shadows (3), Medium/High Clouds (8, 9).
    assert_eq!(DEFAULT_SENTINEL2_SCL_MASK_BITS & (1 << 10), 0);
    assert_ne!(DEFAULT_SENTINEL2_SCL_MASK_BITS & (1 << 0), 0);
    assert_ne!(DEFAULT_SENTINEL2_SCL_MASK_BITS & (1 << 3), 0);
    assert_ne!(DEFAULT_SENTINEL2_SCL_MASK_BITS & (1 << 8), 0);
    assert_ne!(DEFAULT_SENTINEL2_SCL_MASK_BITS & (1 << 9), 0);

    // 2. Non-intersecting swath slivers (100% outside viewport_bbox) are excluded,
    //    strictly trailing CloudFreeComposite(14d) on 2024-07-15 NEVER selects a future pass
    //    (2024-07-17 = +2d), and fallback expands strictly backward in time to backfill swath-edge holes!
    let target = UtcDate::new(2024, 7, 15).expect("target");
    let vp_bbox = [-93.75, 41.95, -93.45, 42.15];

    let make_bbox_tick = |id: &str, dt: &str, cc: f32, nodata: f32, bbox: [f64; 4]| {
        let mut t = make_tick_with_nodata(id, dt, Some(cc), Some(nodata), "15TUG");
        t.bbox = Some(bbox);
        t
    };

    let ticks = vec![
        // Off-viewport western swath sliver (0% cloud, 100% outside vp_bbox!)
        make_bbox_tick(
            "S2_15TUG_0714_OFF_VP_SLIVER",
            "2024-07-14T17:19:00Z",
            0.0,
            10.0,
            [-94.50, 41.90, -93.90, 42.20],
        ),
        // Partial eastern swath sliver inside trailing [-13d, 0d] covering only ~25% of viewport
        make_bbox_tick(
            "S2_15TUG_0712_PARTIAL",
            "2024-07-12T17:19:00Z",
            1.0,
            40.0,
            [-93.525, 41.95, -93.40, 42.15],
        ),
        // Future clear pass (+2d = 2024-07-17): MUST NEVER be selected on target 2024-07-15!
        make_bbox_tick(
            "S2_15TUG_0717_FWD_CLEAR",
            "2024-07-17T17:19:00Z",
            0.0,
            0.0,
            [-94.00, 41.80, -93.20, 42.30],
        ),
        // Trailing full-coverage pass at -8d (2024-07-07, inside trailing 14d window [07-02..07-15])
        make_bbox_tick(
            "S2_15TUG_0707_FULL_BASE",
            "2024-07-07T17:19:00Z",
            8.0,
            2.0,
            [-94.00, 41.80, -93.20, 42.30],
        ),
    ];

    // SinglePass on 2024-07-15 has zero passes on that exact date -> returns empty
    // (never silently substituting 2024-07-17 or 2024-07-12!).
    let sp = select_scenes_for_mgrs_tile_with_cap(
        &ticks,
        "15TUG",
        target,
        SceneTemporalMode::SinglePass,
        80.0,
        1,
        Some(vp_bbox),
    );
    assert!(
        sp.is_empty(),
        "exact-date SinglePass must return empty when no pass occurred on 2024-07-15, got {sp:?}"
    );

    // CloudFreeComposite(14d) with cap=4:
    // - Excludes S2_15TUG_0714_OFF_VP_SLIVER completely (off viewport)
    // - Excludes S2_15TUG_0717_FWD_CLEAR completely (strictly in the future!)
    // - Ranks full-coverage trailing pass S2_15TUG_0707_FULL_BASE on top over the 25% partial sliver
    let cfc = select_scenes_for_mgrs_tile_with_cap(
        &ticks,
        "15TUG",
        target,
        SceneTemporalMode::cloud_free_composite(14),
        80.0,
        4,
        Some(vp_bbox),
    );
    let ids: Vec<&str> = cfc.iter().map(|t| t.id.as_str()).collect();
    assert!(
        !ids.contains(&"S2_15TUG_0714_OFF_VP_SLIVER"),
        "non-intersecting swath sliver must be excluded from composite stack: {ids:?}"
    );
    assert!(
        !ids.contains(&"S2_15TUG_0717_FWD_CLEAR"),
        "strictly trailing composite MUST NEVER select future pass 2024-07-17: {ids:?}"
    );
    assert_eq!(
        ids.last().copied(),
        Some("S2_15TUG_0707_FULL_BASE"),
        "trailing full-coverage pass 2024-07-07 must rank on top over partial sliver: {ids:?}"
    );

    // 3. Antimeridian camera viewport_geo_bbox_for_camera falls back safely to None.
    let mid_cam = Camera::at(42.03, -93.62, 22_000.0);
    let mid_bbox = viewport_geo_bbox_for_camera(&mid_cam, 1280, 800).expect("mid-lat bbox");
    assert!(mid_bbox[0] < -93.62 && mid_bbox[2] > -93.62);
    assert!(mid_bbox[1] < 42.03 && mid_bbox[3] > 42.03);

    let dateline_cam = Camera::at(0.0, 179.95, 50_000.0);
    assert_eq!(
        viewport_geo_bbox_for_camera(&dateline_cam, 1280, 800),
        None,
        "antimeridian-crossing viewport must return None to fall back gracefully"
    );
}

#[test]
fn stale_disk_page_renders_immediately_and_schedules_background_revalidation_only_when_online() {
    let target = UtcDate::new(2025, 7, 15).expect("target");
    let july = YearMonth::new(2025, 7).expect("july");
    let june = YearMonth::new(2025, 6).expect("june");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            qa_mask_enabled: false,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    mosaic.set_test_viewport_state(vec!["32TLS".to_owned()], CatalogStreamKind::Visual);

    let t0 = Instant::now();
    let now_unix = target.to_unix_secs_noon();
    let cancel = CancelToken::new();
    let mut seq = 1u64;

    // 1. Warm restart: initial discovery emits `revalidate = false`.
    let w_init = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(w_init.discovers.iter().all(|d| !d.revalidate));

    // 2. Deliver a fresh June page and a STALE July page (`is_stale = true`).
    assert!(mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        june,
        Ok(Arc::new(CatalogTickPage {
            items: Vec::new(),
            fetched_at_unix_secs: now_unix - 10,
            is_stale: false,
        })),
        t0,
        now_unix,
    ));
    assert!(mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_STALE_WARM_1",
                "2025-07-15T10:00:00Z",
                Some(4.0),
                "32TLS",
            )],
            fetched_at_unix_secs: now_unix - 7_200,
            is_stale: true,
        })),
        t0,
        now_unix,
    ));

    // Planned scenes populate immediately from the stale page!
    assert_eq!(mosaic.planned_epoch_b().len(), 1);
    assert_eq!(mosaic.planned_epoch_b()[0].key.item_id, "S2_STALE_WARM_1");

    // 3. Offline / Metered (`allow_network = false`): NO background refresh is
    //    scheduled, while cached Tier-2 hydration & scene open proceed!
    let w_offline = mosaic.take_pending_work_at(true, false, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_offline.discovers.is_empty(),
        "stale page must NOT revalidate while Offline or Metered"
    );
    assert_eq!(w_offline.hydrates.len(), 1);
    assert!(!w_offline.hydrates[0].allow_network);

    // Hydrate from cached `stac_items` -> scene open emits with `allow_network = false`!
    let hyd = &w_offline.hydrates[0];
    assert!(mosaic.on_hydrate_complete_with_policy(
        hyd.seq,
        &hyd.item_ids,
        Ok(vec![make_s2_stac_item("S2_STALE_WARM_1")]),
        HydrateMissDisposition::MarkOfflineMissed,
    ));
    let w_open_off = mosaic.take_pending_work_at(true, false, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_open_off.scene_opens.len(), 1);
    assert!(!w_open_off.scene_opens[0].allow_network);
    // Simulate offline `cog_headers` miss -> clears Loading and suppresses spin-loop!
    let open_req = &w_open_off.scene_opens[0];
    assert!(mosaic.on_scene_open_offline_miss(open_req.slot_key.clone(), open_req.open_seq));
    let w_open_off2 = mosaic.take_pending_work_at(true, false, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_open_off2.scene_opens.is_empty(),
        "offline scene open miss must not spin while offline"
    );

    // 4. Online (`allow_network = true`): immediately schedules non-blocking
    //    background revalidation (`revalidate = true`) for stale July ONLY,
    //    AND unblocks the previously offline-missed scene open!
    let w_online = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_online.discovers.len(), 1);
    assert_eq!(w_online.discovers[0].month, july);
    assert!(w_online.discovers[0].revalidate);
    assert!(w_online.discovers[0].allow_network);
    assert_eq!(w_online.scene_opens.len(), 1);
    assert!(w_online.scene_opens[0].allow_network);
}

#[test]
fn revalidate_true_stale_or_503_completions_retain_stale_ticks_and_never_spin() {
    let target = UtcDate::new(2025, 7, 15).expect("target");
    let july = YearMonth::new(2025, 7).expect("july");
    let june = YearMonth::new(2025, 6).expect("june");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            qa_mask_enabled: false,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    mosaic.set_test_viewport_state(vec!["32TLS".to_owned()], CatalogStreamKind::Visual);

    let t0 = Instant::now();
    let now_unix = target.to_unix_secs_noon();
    let cancel = CancelToken::new();
    let mut seq = 1u64;

    // Initial load: fresh June + stale July (`is_stale = true`).
    let _ = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        june,
        Ok(Arc::new(CatalogTickPage {
            items: Vec::new(),
            fetched_at_unix_secs: now_unix - 10,
            is_stale: false,
        })),
        t0,
        now_unix,
    ));
    let stale_july = Arc::new(CatalogTickPage {
        items: vec![make_tick(
            "S2_STALE_KEEP",
            "2025-07-15T10:00:00Z",
            Some(3.0),
            "32TLS",
        )],
        fetched_at_unix_secs: now_unix - 7_200,
        is_stale: true,
    });
    assert!(mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::clone(&stale_july)),
        t0,
        now_unix,
    ));
    assert_eq!(mosaic.planned_epoch_b().len(), 1);
    assert_eq!(mosaic.planned_epoch_b()[0].key.item_id, "S2_STALE_KEEP");

    // 1. Online triggers `revalidate = true` for stale July.
    let w_reval1 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_reval1.discovers.len(), 1);
    assert!(w_reval1.discovers[0].revalidate);

    // Defense-in-depth: even if a provider erroneously returns `Ok(stale)` for
    // `revalidate == true`, CatalogTemporalMosaic MUST retain stale ticks and
    // NEVER re-arm a `Duration::ZERO` refetch spin-loop!
    assert!(mosaic.on_discover_complete_with_revalidate(
        "32TLS".to_owned(),
        july,
        true,
        Ok(Arc::clone(&stale_july)),
        t0,
        now_unix,
    ));
    assert_eq!(mosaic.planned_epoch_b().len(), 1);
    assert_eq!(mosaic.planned_epoch_b()[0].key.item_id, "S2_STALE_KEEP");
    let w_no_spin1 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_no_spin1.discovers.is_empty(),
        "revalidate=true + Ok(stale) MUST NOT spin re-fetching"
    );

    // 2. Retry clears failed marker -> emits `revalidate = true` again; now
    //    complete with `Err("HTTP 503")` -> retains stale ticks AND zero spin!
    let (retried, _) = mosaic.apply_edit(CatalogMosaicEdit::RetryFailed);
    assert!(retried);
    let w_reval2 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_reval2.discovers.len(), 1);
    assert!(w_reval2.discovers[0].revalidate);
    assert!(mosaic.on_discover_complete_with_revalidate(
        "32TLS".to_owned(),
        july,
        true,
        Err("HTTP 503 Service Unavailable".to_owned()),
        t0,
        now_unix,
    ));
    assert_eq!(mosaic.planned_epoch_b().len(), 1);
    assert_eq!(mosaic.planned_epoch_b()[0].key.item_id, "S2_STALE_KEEP");
    let w_no_spin2 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_no_spin2.discovers.is_empty(),
        "revalidate=true + Err(503) MUST retain stale ticks and NOT spin"
    );
}

#[test]
fn partial_offline_hydrate_race_retries_missing_online_and_failed_hydrate_ids_prune_on_pan() {
    let target = UtcDate::new(2025, 7, 15).expect("target");
    let july = YearMonth::new(2025, 7).expect("july");
    let june = YearMonth::new(2025, 6).expect("june");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            qa_mask_enabled: false,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned(), "32TLT".to_owned()],
        CatalogStreamKind::Visual,
    );

    let t0 = Instant::now();
    let now_unix = target.to_unix_secs_noon();
    let cancel = CancelToken::new();
    let mut seq = 1u64;

    for (tile, id) in [("32TLS", "S2_TILE_A"), ("32TLT", "S2_TILE_B")] {
        let _ = mosaic.on_discover_complete_at(
            tile.to_owned(),
            june,
            Ok(Arc::new(CatalogTickPage {
                items: Vec::new(),
                fetched_at_unix_secs: now_unix - 10,
                is_stale: false,
            })),
            t0,
            now_unix,
        );
        let _ = mosaic.on_discover_complete_at(
            tile.to_owned(),
            july,
            Ok(Arc::new(CatalogTickPage {
                items: vec![make_tick(id, "2025-07-15T10:00:00Z", Some(2.0), tile)],
                fetched_at_unix_secs: now_unix - 10,
                is_stale: false,
            })),
            t0,
            now_unix,
        );
    }

    // 1. Offline / Paused cache-only hydration requests both IDs.
    let w_off = mosaic.take_pending_work_at(true, false, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_off.hydrates.len(), 1);
    let hyd = &w_off.hydrates[0];
    assert!(!hyd.allow_network);
    assert_eq!(hyd.item_ids.len(), 2);

    // Partial hit arrives AFTER returning online (`RetryOnline`): `S2_TILE_A`
    // caches cleanly while missing `S2_TILE_B` is NOT marked failed or offline-missed!
    assert!(mosaic.on_hydrate_complete_with_policy(
        hyd.seq,
        &hyd.item_ids,
        Ok(vec![make_s2_stac_item("S2_TILE_A")]),
        HydrateMissDisposition::RetryOnline,
    ));

    // Next online sync opens `S2_TILE_A` AND immediately re-hydrates `S2_TILE_B`!
    let w_on = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_on.scene_opens.len(), 1);
    assert_eq!(w_on.scene_opens[0].slot_key.item_id, "S2_TILE_A");
    assert_eq!(w_on.hydrates.len(), 1);
    assert_eq!(w_on.hydrates[0].item_ids, vec!["S2_TILE_B".to_owned()]);
    assert!(w_on.hydrates[0].allow_network);

    // 2. Online failure marks `S2_TILE_B` in `failed_hydrate_ids` (no spin while
    //    on-screen), then panning away prunes `failed_hydrate_ids`, so panning
    //    back cleanly retries `S2_TILE_B`!
    let hyd_b = &w_on.hydrates[0];
    assert!(mosaic.on_hydrate_complete_with_policy(
        hyd_b.seq,
        &hyd_b.item_ids,
        Err("503 Service Unavailable".to_owned()),
        HydrateMissDisposition::MarkFailed,
    ));
    let w_suppressed = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        w_suppressed.hydrates.is_empty(),
        "failed_hydrate_ids must suppress spin while tile remains active"
    );

    // Pan away from 32TLT -> `take_pending_work_at` prunes `S2_TILE_B` from `failed_hydrate_ids`.
    mosaic.set_test_viewport_state(vec!["32TLS".to_owned()], CatalogStreamKind::Visual);
    let _ = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });

    // Pan back to include 32TLT -> `S2_TILE_B` retries cleanly!
    mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned(), "32TLT".to_owned()],
        CatalogStreamKind::Visual,
    );
    let w_pan_back = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_pan_back.hydrates.len(), 1);
    assert_eq!(
        w_pan_back.hydrates[0].item_ids,
        vec!["S2_TILE_B".to_owned()]
    );
}

#[test]
fn depth1_clear_scene_short_circuit_skips_fallbacks_while_cloudy_and_sliver_passes_stack() {
    use super::planner::select_scenes_for_mgrs_tile_with_cap;

    let target = UtcDate::new(2025, 7, 15).expect("target");
    let vp = Some([8.1, 46.1, 8.9, 46.9]);
    let full_bbox = Some([8.0, 46.0, 9.0, 47.0]);
    let mk = |id: &str, dt: &str, cc: f32, nodata: f32| {
        let mut t = make_tick(id, dt, Some(cc), "32TLS");
        t.nodata_percentage = Some(nodata);
        t.bbox = full_bbox;
        t
    };

    // 1. Clear full-coverage pass (cc <= 3% && nodata <= 5%) short-circuits to depth 1.
    let clear_ticks = vec![
        mk("S2_CLEAR", "2025-07-15T10:00:00Z", 2.5, 4.0),
        mk("S2_FALLBACK_1", "2025-07-12T10:00:00Z", 10.0, 0.0),
        mk("S2_FALLBACK_2", "2025-07-10T10:00:00Z", 15.0, 0.0),
    ];
    let clear_sel = select_scenes_for_mgrs_tile_with_cap(
        &clear_ticks,
        "32TLS",
        target,
        SceneTemporalMode::cloud_free_composite(14),
        80.0,
        4,
        vp,
    );
    assert_eq!(
        clear_sel.len(),
        1,
        "clear pass must short-circuit to depth 1"
    );
    assert_eq!(clear_sel[0].id, "S2_CLEAR");

    // 2. Clear 0% cloud pass with nodata > 5% (e.g. 12% swath edge) MUST NOT short-circuit.
    let nodata_ticks = vec![
        mk("S2_EDGE", "2025-07-15T10:00:00Z", 0.0, 12.0),
        mk("S2_BASE", "2025-07-12T10:00:00Z", 18.0, 0.0),
    ];
    let nodata_sel = select_scenes_for_mgrs_tile_with_cap(
        &nodata_ticks,
        "32TLS",
        target,
        SceneTemporalMode::cloud_free_composite(14),
        80.0,
        4,
        vp,
    );
    assert_eq!(
        nodata_sel.len(),
        2,
        "nodata > 5% must retain fallback stack behind swath-edge pass"
    );

    // 3. Partly cloudy pass (cc > 3%) MUST NOT short-circuit and still selects fallback stack.
    let cloudy_ticks = vec![
        mk("S2_CLOUDY_TOP", "2025-07-15T10:00:00Z", 8.0, 0.0),
        mk("S2_CLOUDY_MID", "2025-07-12T10:00:00Z", 14.0, 0.0),
        mk("S2_CLOUDY_BASE", "2025-07-10T10:00:00Z", 22.0, 0.0),
    ];
    let cloudy_sel = select_scenes_for_mgrs_tile_with_cap(
        &cloudy_ticks,
        "32TLS",
        target,
        SceneTemporalMode::cloud_free_composite(14),
        80.0,
        4,
        vp,
    );
    assert_eq!(
        cloudy_sel.len(),
        3,
        "cloudy top pass must keep multi-scene fallback composite stack"
    );

    // 4. Unknown / missing `nodata_percentage: None` (and non-finite `NaN`) MUST NOT
    //    short-circuit to depth 1 even when `cloud_cover == 0%` and bbox covers viewport,
    //    so sensors omitting `s2:nodata_pixel_percentage` never drop partial-swath fallbacks.
    for unknown_nodata in [None, Some(f32::NAN)] {
        let mut top_unknown = make_tick(
            "S2_UNKNOWN_NODATA",
            "2025-07-15T10:00:00Z",
            Some(0.0),
            "32TLS",
        );
        top_unknown.nodata_percentage = unknown_nodata;
        top_unknown.bbox = full_bbox;
        let unknown_ticks = vec![
            top_unknown,
            mk("S2_FALLBACK_A", "2025-07-12T10:00:00Z", 10.0, 0.0),
            mk("S2_FALLBACK_B", "2025-07-10T10:00:00Z", 15.0, 0.0),
        ];
        let unknown_sel = select_scenes_for_mgrs_tile_with_cap(
            &unknown_ticks,
            "32TLS",
            target,
            SceneTemporalMode::cloud_free_composite(14),
            80.0,
            4,
            vp,
        );
        assert_eq!(
            unknown_sel.len(),
            3,
            "missing/non-finite nodata_percentage ({unknown_nodata:?}) must NOT short-circuit to depth 1"
        );
    }
}

#[test]
fn priority1_vs_priority2_discovery_loading_and_cached_discovered_ticks() {
    let target = UtcDate::new(2025, 7, 16).expect("target");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    let _ = mosaic.set_browse_window(Some((
        UtcDate::new(2025, 5, 1).expect("start"),
        UtcDate::new(2025, 9, 30).expect("end"),
    )));
    mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned()],
        CatalogStreamKind::BandMath("true_color".to_owned()),
    );

    let cancel = CancelToken::new();
    let t0 = Instant::now();
    let mut seq = 1u64;

    // 1. Cold start: blocking Priority-1 discovery sets discovering_pages > 0 & is_primary_loading = true.
    let w1 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(!w1.discovers.is_empty());
    let s1 = mosaic.to_summary();
    assert!(s1.discovering_pages > 0);
    assert_eq!(s1.background_discovering_pages, 0);
    assert!(s1.is_primary_loading());
    assert_eq!(mosaic.active_network_ops(), s1.discovering_pages);

    // 2. Complete P1 discovery -> next tick emits Priority-2 browse-window months in background.
    let july = YearMonth::new(2025, 7).expect("july");
    let _ = mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_JULY_CLEAR",
                "2025-07-16T10:00:00Z",
                Some(1.0),
                "32TLS",
            )],
            fetched_at_unix_secs: 1_752_600_000,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let w2 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert!(
        !w2.discovers.is_empty(),
        "expected Priority-2 browse-window months to launch in background"
    );
    // Complete hydration: while depth-0 planned scene `S2_JULY_CLEAR` is still
    // `Unloaded` (waiting in open queue/debounce), online `is_primary_loading()`
    // must remain `true` (preventing a brief `"Ready"` flash), while offline /
    // paused states do NOT report `Unloaded` scenes as loading.
    if let Some(hyd) = w2.hydrates.first() {
        let items: Vec<StacItem> = hyd
            .item_ids
            .iter()
            .map(|id| make_s2_stac_item(id))
            .collect();
        let _ = mosaic.on_hydrate_complete(hyd.seq, &hyd.item_ids, Ok(items));
    }
    assert!(
        mosaic.to_summary().is_primary_loading(),
        "queued Unloaded depth-0 scene must count toward is_primary_loading while online"
    );
    assert!(
        !mosaic
            .to_summary_with_network(true, false)
            .is_primary_loading(),
        "offline mode must not treat Unloaded depth-0 scenes as primary loading"
    );
    assert!(
        !mosaic
            .to_summary_with_network(false, true)
            .is_primary_loading(),
        "Pause/Metered mode must not treat Unloaded depth-0 scenes as primary loading"
    );

    // Dispatch & complete the depth-0 scene open so ONLY Priority-2 discovery
    // remains in flight.
    let w3 = mosaic.take_pending_work_at(true, true, t0, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w3.scene_opens.len(), 1);
    let open = &w3.scene_opens[0];
    let dummy_content = {
        use crate::layers::asset::{GeoBinding, LayerOrigin, RasterAsset};
        use crate::layers::scene_content::SceneContent;
        use std::path::PathBuf;
        use veldmap_core::geo::Frame;
        use veldmap_core::tile::{
            BandKey, DecodedTile, PixelFormat, SourceFingerprint, SourceId, TileStreamSpec,
        };
        use veldmap_raster::{
            BandInfo, BandSample, DecodeContext, LevelPlan, PyramidMeta, RasterDescription,
            RasterError, RasterSource, SampleType, ServeMode, TileEmit,
        };

        struct StubSource {
            fp: SourceFingerprint,
            id: SourceId,
            desc: RasterDescription,
        }
        impl RasterSource for StubSource {
            fn fingerprint(&self) -> SourceFingerprint {
                self.fp
            }
            fn source_id(&self) -> SourceId {
                self.id
            }
            fn description(&self) -> &RasterDescription {
                &self.desc
            }
            fn pyramid_meta(&self, spec: TileStreamSpec) -> Result<PyramidMeta, RasterError> {
                Ok(PyramidMeta {
                    source: self.id,
                    spec,
                    levels: self.desc.levels.clone(),
                })
            }
            fn pass_peak_bytes(&self, _spec: TileStreamSpec) -> u64 {
                1024
            }
            fn produce_pass(
                &self,
                _spec: TileStreamSpec,
                _ctx: &DecodeContext<'_>,
                _emit: TileEmit<'_>,
            ) -> Result<(), RasterError> {
                Ok(())
            }
            fn decode_pointwise_tile(
                &self,
                _spec: TileStreamSpec,
                _level: u8,
                _tx: u32,
                _ty: u32,
                _ctx: &DecodeContext<'_>,
            ) -> Result<DecodedTile, RasterError> {
                Err(RasterError::Decode("stub".to_owned()))
            }
            fn sample_band(
                &self,
                _spec: TileStreamSpec,
                _px: u32,
                _py: u32,
                _ctx: &DecodeContext<'_>,
            ) -> Result<BandSample, RasterError> {
                Ok(BandSample::Nodata)
            }
        }
        let id = SourceId::from_stable_key("p2-stub");
        let source = Arc::new(StubSource {
            fp: SourceFingerprint::from_digest([7u8; 32]),
            id,
            desc: RasterDescription {
                width: 512,
                height: 512,
                bands: vec![BandInfo {
                    band_key: BandKey::Index(0),
                    index: 0,
                    name: Some("stub".to_owned()),
                    units: None,
                    pixel_format: PixelFormat::R32Float,
                    sample_type: SampleType::F32,
                    scale: 1.0,
                    offset: 0.0,
                    has_embedded_scale_offset: false,
                    nodata: None,
                    channels: 1,
                    has_alpha: false,
                    has_sparse_chunks: false,
                }],
                ties: Vec::new(),
                placement: None,
                geographic_crs: None,
                vertical_datum: None,
                vertical_units: None,
                vertical_units_explicit: false,
                binding_trouble: None,
                levels: vec![LevelPlan {
                    serve: ServeMode::Pointwise,
                    estimated_peak_bytes: 1024,
                    fits: true,
                }],
            },
        });
        let spec = TileStreamSpec {
            band: BandKey::Index(0),
            format: PixelFormat::R32Float,
            gutter: 0,
            decode_rev: 0,
        };
        let meta = source.pyramid_meta(spec).expect("meta");
        let frame =
            Frame::quad([(47.0, 8.0), (47.0, 9.0), (46.0, 9.0), (46.0, 8.0)]).expect("frame");
        let asset = RasterAsset::new(
            "stub".to_owned(),
            LayerOrigin::Local {
                path: PathBuf::from("stub.tif"),
            },
            source,
            GeoBinding::new(frame, 512, 512, 0, None, 1),
            meta,
        );
        SceneContent::BandSet {
            bands: vec![asset],
            qa: None,
        }
    };
    let (changed, _) = mosaic.on_scene_open_complete(
        open.slot_key.clone(),
        open.open_seq,
        open.provenance.clone(),
        Ok(dummy_content),
    );
    assert!(changed);

    let s2 = mosaic.to_summary();
    assert_eq!(
        s2.discovering_pages, 0,
        "Priority-2 browse-window fetches must not count as blocking P1 discovery"
    );
    assert!(
        s2.background_discovering_pages > 0,
        "Priority-2 fetches must be tracked separately in background_discovering_pages"
    );
    assert!(
        !s2.is_primary_loading(),
        "is_primary_loading must NOT stay stuck on background Priority-2 discovery once depth-0 scenes are ready"
    );
    assert!(
        mosaic.active_network_ops() >= s2.background_discovering_pages,
        "unified active_network_ops must still report background network transfers"
    );

    // 3. Cached discovered_ticks() must not rescan discover_cache across repeated calls.
    let before = mosaic.discovered_ticks_recompute_count();
    let ticks_first = mosaic.discovered_ticks();
    assert_eq!(ticks_first.len(), 1);
    for _ in 0..10 {
        let _ = mosaic.discovered_ticks();
        let _ = mosaic.frame_snapshot();
    }
    let after_cached = mosaic.discovered_ticks_recompute_count();
    assert!(
        after_cached <= before + 1,
        "cached discovered_ticks() must recompute at most once while clean (before={before}, after={after_cached})"
    );

    // 4. Inserting a new discovery page invalidates the cache and updates ticks once.
    let june = YearMonth::new(2025, 6).expect("june");
    let _ = mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        june,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_JUNE_CLEAR",
                "2025-06-20T10:00:00Z",
                Some(2.0),
                "32TLS",
            )],
            fetched_at_unix_secs: 1_752_600_000,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let ticks_updated = mosaic.discovered_ticks();
    assert_eq!(ticks_updated.len(), 2);
    assert_eq!(mosaic.discovered_ticks_recompute_count(), after_cached + 1);
}

#[test]
fn observed_tile_bytes_unlocks_r16u_and_resets_on_lens_switch() {
    use std::path::PathBuf;

    use veldmap_core::geo::Frame;
    use veldmap_core::tile::{BandKey, PixelFormat, SourceFingerprint, SourceId, TileStreamSpec};
    use veldmap_raster::{
        BandInfo, BandSample, DecodeContext, LevelPlan, PyramidMeta, RasterDescription,
        RasterError, RasterSource, SampleType, ServeMode, TileEmit,
        scientific_r16u_stream_spec_for_band,
    };

    use crate::layers::asset::{GeoBinding, LayerOrigin, RasterAsset};
    use crate::layers::scene_content::SceneContent;

    struct DummyU16Source {
        fp: SourceFingerprint,
        id: SourceId,
        desc: RasterDescription,
    }
    impl RasterSource for DummyU16Source {
        fn fingerprint(&self) -> SourceFingerprint {
            self.fp
        }
        fn source_id(&self) -> SourceId {
            self.id
        }
        fn description(&self) -> &RasterDescription {
            &self.desc
        }
        fn pyramid_meta(&self, spec: TileStreamSpec) -> Result<PyramidMeta, RasterError> {
            Ok(PyramidMeta {
                source: self.id,
                spec,
                levels: self.desc.levels.clone(),
            })
        }
        fn pass_peak_bytes(&self, _spec: TileStreamSpec) -> u64 {
            1024
        }
        fn produce_pass(
            &self,
            _spec: TileStreamSpec,
            _ctx: &DecodeContext<'_>,
            _emit: TileEmit<'_>,
        ) -> Result<(), RasterError> {
            Ok(())
        }
        fn sample_band(
            &self,
            _spec: TileStreamSpec,
            _px: u32,
            _py: u32,
            _ctx: &DecodeContext<'_>,
        ) -> Result<BandSample, RasterError> {
            Ok(BandSample::Unavailable)
        }
    }

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            ..CatalogMosaicOpenRequest::default()
        },
        SceneClock::from_utc_date(UtcDate::new(2025, 7, 15).expect("date")),
    );
    let default_bytes = mosaic.observed_tile_bytes();
    assert_eq!(default_bytes, 512 * 512 * 4 * 4 / 3);

    let id = SourceId::from_stable_key("r16u-mosaic-tile-bytes");
    let source = Arc::new(DummyU16Source {
        fp: SourceFingerprint::from_digest([9u8; 32]),
        id,
        desc: RasterDescription {
            width: 512,
            height: 512,
            bands: vec![BandInfo {
                band_key: BandKey::Index(0),
                index: 0,
                name: Some("B04".to_owned()),
                units: None,
                pixel_format: PixelFormat::R32Float,
                sample_type: SampleType::U16,
                scale: 0.0001,
                offset: -0.1,
                has_embedded_scale_offset: true,
                nodata: Some(0.0),
                channels: 1,
                has_alpha: false,
                has_sparse_chunks: false,
            }],
            ties: Vec::new(),
            placement: None,
            geographic_crs: None,
            vertical_datum: None,
            vertical_units: None,
            vertical_units_explicit: false,
            binding_trouble: None,
            levels: vec![LevelPlan {
                serve: ServeMode::Pointwise,
                estimated_peak_bytes: 1024,
                fits: true,
            }],
        },
    });
    let spec = scientific_r16u_stream_spec_for_band(BandKey::Index(0));
    let meta = source.pyramid_meta(spec).expect("meta");
    let frame = Frame::quad([(47.0, 8.0), (47.0, 9.0), (46.0, 9.0), (46.0, 8.0)]).expect("frame");
    let asset = RasterAsset::new(
        "B04".to_owned(),
        LayerOrigin::Local {
            path: PathBuf::from("b04.tif"),
        },
        source,
        GeoBinding::new(frame, 512, 512, 0, None, 1),
        meta,
    );
    let stream_key = asset.stream().stream_key();
    let slot_key = CatalogSceneSlotKey {
        item_id: "S2_R16U_TEST".to_owned(),
        stream_kind: CatalogStreamKind::BandMath("ndvi".to_owned()),
    };
    mosaic.insert_test_ready_scene(
        false,
        slot_key,
        SceneContent::BandSet {
            bands: vec![asset],
            qa: None,
        },
        SceneProvenance {
            scene_id: "S2_R16U_TEST".to_owned(),
            acquisition_utc: Some("2025-07-15T10:00:00Z".to_owned()),
            date_label: "2025-07-15".to_owned(),
            mgrs_tile: Some("32TLS".to_owned()),
            cloud_cover: Some(5.0),
        },
    );

    // First observed R16Uint tile (~700 KiB) replaces the 1.4 MiB default floor!
    let r16u_tile_bytes = 512 * 512 * 2 * 4 / 3;
    mosaic.observe_stream_tile_bytes(stream_key, r16u_tile_bytes);
    assert_eq!(mosaic.observed_tile_bytes(), r16u_tile_bytes);

    // Smaller observed tile keeps the current lens max; larger observed tile raises it.
    mosaic.observe_stream_tile_bytes(stream_key, 256 * 256 * 2);
    assert_eq!(mosaic.observed_tile_bytes(), r16u_tile_bytes);
    let larger = r16u_tile_bytes + 4096;
    mosaic.observe_stream_tile_bytes(stream_key, larger);
    assert_eq!(mosaic.observed_tile_bytes(), larger);

    // Switching lens resets observed_tile_bytes back to None (fallback default until
    // the new lens observes its first tile).
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(CatalogMosaicLens::TrueColor));
    assert!(changed);
    assert_eq!(mosaic.observed_tile_bytes(), default_bytes);
}

#[test]
fn strictly_trailing_cloud_free_composite_never_selects_future_passes_and_expands_backward_only() {
    use crate::layers::mosaic::planner::{
        months_for_cached_scene_selection, select_scenes_for_mgrs_tile_with_cap,
    };

    // Real-world regression: target is 2026-11-28 (before a December blizzard).
    // A crystal-clear 0% cloud / 93% snow pass on 2026-12-02 (+4d in the FUTURE)
    // MUST NEVER be selected!
    let target = UtcDate::new(2026, 11, 28).expect("target");
    let mode = SceneTemporalMode::cloud_free_composite(14);

    // Neither primary query months nor fallback cached selection months may cross into Dec 2026.
    let dec_2026 = YearMonth::new(2026, 12).expect("dec");
    let nov_2026 = YearMonth::new(2026, 11).expect("nov");
    let oct_2026 = YearMonth::new(2026, 10).expect("oct");
    let query_months = months_for_temporal_query(target, mode);
    assert_eq!(query_months, vec![nov_2026]);
    assert!(!query_months.contains(&dec_2026));

    let cached_months = months_for_cached_scene_selection(target, mode);
    assert!(cached_months.contains(&nov_2026));
    assert!(cached_months.contains(&oct_2026));
    assert!(
        !cached_months.contains(&dec_2026),
        "strictly trailing fallback months must never reach into future month Dec 2026: {cached_months:?}"
    );

    let mut future_blizzard = make_tick_with_nodata(
        "S2_37TFM_20261202_FUTURE_SNOW",
        "2026-12-02T08:22:27Z",
        Some(0.0),
        Some(1.0),
        "37TFM",
    );
    future_blizzard.snow_ice_percentage = Some(93.0);

    let nov_partial = make_tick_with_nodata(
        "S2_37TFM_20261124_PARTIAL",
        "2026-11-24T08:22:27Z",
        Some(15.0),
        Some(40.0),
        "37TFM",
    );
    let nov_fallback_full = make_tick_with_nodata(
        "S2_37TFM_20261105_FALLBACK_FULL",
        "2026-11-05T08:22:27Z",
        Some(4.0),
        Some(2.0),
        "37TFM",
    );

    let ticks = vec![future_blizzard, nov_partial, nov_fallback_full];
    let selected =
        select_scenes_for_mgrs_tile_with_cap(&ticks, "37TFM", target, mode, 50.0, 4, None);
    let ids: Vec<&str> = selected.iter().map(|t| t.id.as_str()).collect();
    assert!(
        !ids.contains(&"S2_37TFM_20261202_FUTURE_SNOW"),
        "strictly trailing CloudFreeComposite MUST NEVER select future pass 2026-12-02: {ids:?}"
    );
    assert!(
        ids.contains(&"S2_37TFM_20261105_FALLBACK_FULL"),
        "trailing fallback (up to -30d) must pull in 2026-11-05 (-23d) to provide full base coverage: {ids:?}"
    );
    assert!(
        ids.contains(&"S2_37TFM_20261124_PARTIAL"),
        "trailing primary window pass 2026-11-24 must remain eligible: {ids:?}"
    );
}

#[test]
fn viewport_overlap_metrics_normalizes_per_mgrs_tile_at_63km_zoom_out_and_penalizes_nodata_slivers()
{
    use crate::layers::mosaic::planner::{
        select_scenes_for_mgrs_tile_with_cap, viewport_geo_bbox_for_camera,
        viewport_overlap_metrics,
    };
    use veldmap_core::geo::mgrs_tile_geo_bounds;

    // 63 km altitude over 46.40°N, 41.35°E spans multiple MGRS tiles (~4 tiles around 37TFM).
    let cam_63km = Camera::at(46.40, 41.35, 63_000.0);
    let vp_63km = viewport_geo_bbox_for_camera(&cam_63km, 1280, 720).expect("63km vp bbox");
    let tile_37tfm = mgrs_tile_geo_bounds("37TFM").expect("37TFM bounds");

    // A full-tile Sentinel-2 pass covering all of 37TFM (only a fraction of the multi-tile
    // 63 km viewport!) must STILL report `local_cov >= 0.95` & `is_full_vp == true`!
    let (inter_full, cov_full, is_full) =
        viewport_overlap_metrics(Some(tile_37tfm), Some(tile_37tfm), Some(vp_63km), Some(2.0));
    assert!(inter_full);
    assert!(
        cov_full >= 0.95,
        "full pass on 37TFM at 63km zoom-out must normalize against tile∩vp (expected ~0.98, got {cov_full})"
    );
    assert!(
        is_full,
        "full pass on 37TFM at 63km zoom-out must report is_full_vp=true to prevent spurious temporal expansion"
    );

    // Diagonal 50%-nodata swath whose bbox spans all of 37TFM must NOT masquerade as
    // `local_cov = 1.0` or `is_full_vp = true`!
    let (inter_diag, cov_diag, is_full_diag) = viewport_overlap_metrics(
        Some(tile_37tfm),
        Some(tile_37tfm),
        Some(vp_63km),
        Some(50.0),
    );
    assert!(inter_diag);
    assert!(
        (cov_diag - 0.5).abs() < 0.05,
        "50%-nodata diagonal swath must weight local_cov by (1 - nodata/100) ≈ 0.50, got {cov_diag}"
    );
    assert!(
        !is_full_diag,
        "50%-nodata diagonal swath must NOT be marked is_full_vp=true"
    );

    // End-to-end selection stability across a slight mid-pan camera shift at 63 km:
    // Because the primary trailing full pass (`2026-11-26`, 5% cloud, 2% nodata) has
    // `is_full_vp = true` at BOTH camera poses, CloudFreeComposite(14d) does NOT expand
    // to the older `-22d` fallback pass (`2026-11-06`) and never flips mid-pan!
    let target = UtcDate::new(2026, 11, 28).expect("target");
    let mut primary_full = make_tick_with_nodata(
        "S2_37TFM_20261126_PRIMARY",
        "2026-11-26T08:22:27Z",
        Some(5.0),
        Some(2.0),
        "37TFM",
    );
    primary_full.bbox = Some(tile_37tfm);
    let mut diagonal_swath = make_tick_with_nodata(
        "S2_37TFM_20261127_DIAG_50ND",
        "2026-11-27T08:22:27Z",
        Some(0.0),
        Some(50.0),
        "37TFM",
    );
    diagonal_swath.bbox = Some(tile_37tfm);
    let mut old_fallback = make_tick_with_nodata(
        "S2_37TFM_20261106_OLD_FALLBACK",
        "2026-11-06T08:22:27Z",
        Some(0.0),
        Some(1.0),
        "37TFM",
    );
    old_fallback.bbox = Some(tile_37tfm);
    let ticks = vec![primary_full, diagonal_swath, old_fallback];

    let cam_panned = Camera::at(46.46, 41.42, 63_000.0);
    let vp_panned = viewport_geo_bbox_for_camera(&cam_panned, 1280, 720).expect("panned vp");

    for (label, vp) in [("63km", vp_63km), ("63km-panned", vp_panned)] {
        let sel = select_scenes_for_mgrs_tile_with_cap(
            &ticks,
            "37TFM",
            target,
            SceneTemporalMode::cloud_free_composite(14),
            50.0,
            4,
            Some(vp),
        );
        let ids: Vec<&str> = sel.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids.last().copied(),
            Some("S2_37TFM_20261126_PRIMARY"),
            "{label}: full low-nodata primary pass must beat 50%-nodata diagonal swath: {ids:?}"
        );
        assert!(
            !ids.contains(&"S2_37TFM_20261106_OLD_FALLBACK"),
            "{label}: valid primary full pass must NOT trigger spurious -30d temporal fallback expansion: {ids:?}"
        );
    }
}

#[test]
fn exact_date_single_pass_renders_100pct_cloud_on_date_and_returns_empty_when_no_pass() {
    let target = UtcDate::new(2026, 11, 20).expect("target");
    let ticks = vec![
        make_tick_with_nodata(
            "S2_NOV19_CLEAR",
            "2026-11-19T10:00:00Z",
            Some(0.0),
            Some(1.0),
            "32TLS",
        ),
        make_tick_with_nodata(
            "S2_NOV20_OVERCAST_100",
            "2026-11-20T10:00:00Z",
            Some(100.0),
            Some(2.0),
            "32TLS",
        ),
        make_tick_with_nodata(
            "S2_NOV21_CLEAR",
            "2026-11-21T10:00:00Z",
            Some(0.0),
            Some(1.0),
            "32TLS",
        ),
    ];

    // 1. Exact date with a 100% cloud pass MUST render that pass directly even at max_cloud_cover=10%.
    let on_date =
        select_scenes_for_mgrs_tile(&ticks, "32TLS", target, SceneTemporalMode::SinglePass, 10.0);
    assert_eq!(on_date.len(), 1);
    assert_eq!(on_date[0].id, "S2_NOV20_OVERCAST_100");

    // 2. Date with zero passes (2026-11-22) MUST return empty — NEVER silently substituting -1d/+1d!
    let no_pass_date = UtcDate::new(2026, 11, 22).expect("no pass date");
    let empty = select_scenes_for_mgrs_tile(
        &ticks,
        "32TLS",
        no_pass_date,
        SceneTemporalMode::SinglePass,
        100.0,
    );
    assert!(
        empty.is_empty(),
        "exact-date SinglePass must return empty on a date with zero passes, got {empty:?}"
    );
}

#[test]
fn discovered_ticks_filters_off_viewport_and_slivers_prioritizes_center_carries_snow_eligible_and_survives_regional_zoom_out()
 {
    let target = UtcDate::new(2026, 11, 28).expect("target");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            max_cloud_cover: 30.0,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    // Viewport inside 37TFM (`[41.0, 46.2, 41.6, 46.6]`).
    let vp = [41.0, 46.2, 41.6, 46.6];
    mosaic.set_test_viewport_state(
        vec!["37TFM".to_owned(), "37TFL".to_owned()],
        CatalogStreamKind::BandMath("ndvi".to_owned()),
    );
    mosaic.set_test_viewport_bbox(Some(vp));

    let mk = |id: &str,
              dt: &str,
              cc: Option<f32>,
              nd: Option<f32>,
              snow: Option<f32>,
              mgrs: &str,
              bbox: [f64; 4]| CatalogTickItem {
        id: id.to_owned(),
        collection: Some("sentinel-2-c1-l2a".to_owned()),
        datetime: Some(dt.to_owned()),
        cloud_cover: cc,
        nodata_percentage: nd,
        snow_ice_percentage: snow,
        thin_cirrus_percentage: Some(0.5),
        cloud_shadow_percentage: Some(1.0),
        platform: Some("sentinel-2a".to_owned()),
        mgrs_tile: Some(mgrs.to_owned()),
        processing_level: Some("L2A".to_owned()),
        bbox: Some(bbox),
    };

    let nov = YearMonth::new(2026, 11).expect("nov");
    let t0 = Instant::now();
    let _ = mosaic.on_discover_complete_at(
        "37TFM".to_owned(),
        nov,
        Ok(Arc::new(CatalogTickPage {
            items: vec![
                // Off-viewport pass on Nov 10 -> MUST be filtered out!
                mk(
                    "S2_OFF_VP",
                    "2026-11-10T08:22:00Z",
                    Some(1.0),
                    Some(2.0),
                    Some(0.0),
                    "37TFM",
                    [20.0, 46.2, 20.5, 46.6],
                ),
                // Nov 15: partial-swath sliver (nodata=88%, 0% cloud) + fuller pass (nodata=5%, 18% cloud, 64% snow).
                // Sliver MUST be excluded so the fuller pass's 18% cloud & 64% snow represent Nov 15!
                mk(
                    "S2_NOV15_SLIVER",
                    "2026-11-15T08:22:00Z",
                    Some(0.0),
                    Some(88.0),
                    Some(0.0),
                    "37TFM",
                    [41.0, 46.1, 41.8, 46.7],
                ),
                mk(
                    "S2_NOV15_FULL",
                    "2026-11-15T08:25:00Z",
                    Some(18.0),
                    Some(5.0),
                    Some(64.5),
                    "37TFM",
                    [41.0, 46.1, 41.8, 46.7],
                ),
                // Nov 20: cloudy center pass (55% cloud > max_cloud_cover 30%) -> eligible == false.
                mk(
                    "S2_NOV20_CLOUDY",
                    "2026-11-20T08:22:00Z",
                    Some(55.0),
                    Some(4.0),
                    Some(12.0),
                    "37TFM",
                    [41.0, 46.1, 41.8, 46.7],
                ),
                // Nov 25: sole pass is a sliver (nodata=82%) -> retained because no fuller pass exists on Nov 25.
                mk(
                    "S2_NOV25_SOLE_SLIVER",
                    "2026-11-25T08:22:00Z",
                    Some(10.0),
                    Some(82.0),
                    Some(80.0),
                    "37TFM",
                    [41.0, 46.1, 41.8, 46.7],
                ),
            ],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_795_000_000,
    );
    // Peripheral tile 37TFL has 1% cloud on Nov 15 & Nov 20, plus a Nov 22 pass:
    // Center tile 37TFM MUST take precedence!
    let _ = mosaic.on_discover_complete_at(
        "37TFL".to_owned(),
        nov,
        Ok(Arc::new(CatalogTickPage {
            items: vec![
                mk(
                    "S2_PERIPH_NOV15",
                    "2026-11-15T08:22:00Z",
                    Some(1.0),
                    Some(1.0),
                    Some(0.0),
                    "37TFL",
                    [41.0, 46.1, 41.8, 46.7],
                ),
                mk(
                    "S2_PERIPH_NOV22",
                    "2026-11-22T08:22:00Z",
                    Some(1.0),
                    Some(1.0),
                    Some(0.0),
                    "37TFL",
                    [41.0, 46.1, 41.8, 46.7],
                ),
            ],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_795_000_000,
    );

    let d15 = UtcDate::new(2026, 11, 15).expect("nov 15");
    let d20 = UtcDate::new(2026, 11, 20).expect("nov 20");
    let d25 = UtcDate::new(2026, 11, 25).expect("nov 25");

    let ticks = mosaic.discovered_ticks();
    assert_eq!(
        ticks,
        vec![
            DiscoveredTick::new(d15, Some(18.0), Some(64.5), true),
            DiscoveredTick::new(d20, Some(55.0), Some(12.0), false),
            DiscoveredTick::new(d25, Some(10.0), Some(80.0), true),
        ],
        "discovered_ticks must exclude off-viewport passes & superseded slivers, prioritize center tile, and carry snow + eligible"
    );

    // Raising max_cloud_cover to 60% invalidates cache and flips Nov 20 to eligible=true.
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetMaxCloudCover(60.0));
    assert!(changed);
    let ticks_after = mosaic.discovered_ticks();
    assert!(
        ticks_after
            .iter()
            .find(|t| t.date == d20)
            .is_some_and(|t| t.eligible),
        "raising max_cloud_cover to 60% must flip 55%-cloud tick to eligible=true"
    );

    // Zooming out to regional altitude (600 m/px <= TIMELINE_DISCOVERY_MAX_MPP) over 37TFM
    // transitions pixel streaming to TooCoarse while KEEPING Timeline ticks alive!
    const { assert!(600.0 <= TIMELINE_DISCOVERY_MAX_MPP) };
    let regional_cam = Camera::at(46.40, 41.35, 650_000.0);
    let regional_frustum = regional_cam.frustum(16.0 / 9.0);
    let _ = mosaic.update_for_camera(&regional_cam, &regional_frustum, 600.0, 1280, 720, t0);
    let regional_summary = mosaic.to_summary();
    assert!(regional_summary.too_coarse);
    assert_eq!(
        regional_summary.discovered_ticks.len(),
        3,
        "regional zoom-out (600 m/px <= 1,000 m/px) must keep center-tile Timeline ticks alive"
    );

    // Zooming all the way to orbital altitude (5,000 m/px > TIMELINE_DISCOVERY_MAX_MPP) clears ticks.
    let orbital_cam = Camera::at(46.40, 41.35, 5_000_000.0);
    let orbital_frustum = orbital_cam.frustum(16.0 / 9.0);
    let _ = mosaic.update_for_camera(&orbital_cam, &orbital_frustum, 5_000.0, 1280, 720, t0);
    assert!(mosaic.to_summary().discovered_ticks.is_empty());
}

#[test]
fn zoom_hysteresis_regional_overview_tier_and_analytical_retain_existing() {
    let ndvi = CatalogMosaicLens::analytical("ndvi");

    // 1. Analytical zoom hysteresis: enters at <= 150 m/px, stays streaming up to 175 m/px
    //    (and up to ANALYTICAL_EXIT_MGRS_TILES) when previously streaming BandMath("ndvi").
    let prev_ndvi = CatalogCascadeDecision::Stream {
        kind: CatalogStreamKind::BandMath("ndvi".to_owned()),
        visible_mgrs: make_mgrs_list(4),
        regional_overview: false,
    };
    assert!(matches!(
        plan_catalog_cascade_with_hysteresis(&ndvi, true, 165.0, make_mgrs_list(4), None, false),
        CatalogCascadeDecision::TooCoarse { .. }
    ));
    assert!(matches!(
        plan_catalog_cascade_with_hysteresis(
            &ndvi,
            true,
            ANALYTICAL_EXIT_MPP,
            make_mgrs_list(ANALYTICAL_EXIT_MGRS_TILES),
            Some(&prev_ndvi),
            true
        ),
        CatalogCascadeDecision::Stream {
            kind: CatalogStreamKind::BandMath(ref id),
            regional_overview: false,
            ..
        } if id == "ndvi"
    ));

    // 2. Above 175 m/px up to VISUAL_EXIT_MPP (330 m/px), an analytical lens WITH ready
    //    scenes transitions to RetainExisting instead of wiping them instantaneously!
    assert!(matches!(
        plan_catalog_cascade_with_hysteresis(
            &ndvi,
            true,
            240.0,
            make_mgrs_list(6),
            Some(&prev_ndvi),
            true
        ),
        CatalogCascadeDecision::RetainExisting {
            kind: CatalogStreamKind::BandMath(ref id),
            ..
        } if id == "ndvi"
    ));
    assert!(matches!(
        plan_catalog_cascade_with_hysteresis(
            &ndvi,
            true,
            VISUAL_EXIT_MPP + 10.0,
            make_mgrs_list(6),
            Some(&prev_ndvi),
            true
        ),
        CatalogCascadeDecision::TooCoarse { .. }
    ));

    // 3. TrueColor regional overview hysteresis: enters <= 300 m/px (<= 16 tiles), stays active
    //    up to 330 m/px (<= 20 tiles) when previously streaming Visual.
    let prev_vis = CatalogCascadeDecision::Stream {
        kind: CatalogStreamKind::Visual,
        visible_mgrs: make_mgrs_list(4),
        regional_overview: true,
    };
    assert!(matches!(
        plan_catalog_cascade_with_hysteresis(
            &CatalogMosaicLens::TrueColor,
            true,
            260.0,
            make_mgrs_list(VISUAL_MAX_MGRS_TILES),
            None,
            false
        ),
        CatalogCascadeDecision::Stream {
            kind: CatalogStreamKind::Visual,
            regional_overview: true,
            ..
        }
    ));
    assert!(matches!(
        plan_catalog_cascade_with_hysteresis(
            &CatalogMosaicLens::TrueColor,
            true,
            VISUAL_EXIT_MPP,
            make_mgrs_list(VISUAL_EXIT_MGRS_TILES),
            Some(&prev_vis),
            true
        ),
        CatalogCascadeDecision::Stream {
            kind: CatalogStreamKind::Visual,
            regional_overview: true,
            ..
        }
    ));
}

fn make_dummy_bandset_content(stable_key: &str) -> crate::layers::scene_content::SceneContent {
    use std::path::PathBuf;
    use veldmap_core::geo::Frame;
    use veldmap_core::tile::{BandKey, PixelFormat, SourceFingerprint, SourceId, TileStreamSpec};
    use veldmap_raster::{
        BandInfo, BandSample, DecodeContext, LevelPlan, PyramidMeta, RasterDescription,
        RasterError, RasterSource, SampleType, ServeMode, TileEmit,
        scientific_r16u_stream_spec_for_band,
    };

    use crate::layers::asset::{GeoBinding, LayerOrigin, RasterAsset};
    use crate::layers::scene_content::SceneContent;

    struct DummyBandSource {
        fp: SourceFingerprint,
        id: SourceId,
        desc: RasterDescription,
    }
    impl RasterSource for DummyBandSource {
        fn fingerprint(&self) -> SourceFingerprint {
            self.fp
        }
        fn source_id(&self) -> SourceId {
            self.id
        }
        fn description(&self) -> &RasterDescription {
            &self.desc
        }
        fn pyramid_meta(&self, spec: TileStreamSpec) -> Result<PyramidMeta, RasterError> {
            Ok(PyramidMeta {
                source: self.id,
                spec,
                levels: self.desc.levels.clone(),
            })
        }
        fn pass_peak_bytes(&self, _spec: TileStreamSpec) -> u64 {
            1024
        }
        fn produce_pass(
            &self,
            _spec: TileStreamSpec,
            _ctx: &DecodeContext<'_>,
            _emit: TileEmit<'_>,
        ) -> Result<(), RasterError> {
            Ok(())
        }
        fn sample_band(
            &self,
            _spec: TileStreamSpec,
            _px: u32,
            _py: u32,
            _ctx: &DecodeContext<'_>,
        ) -> Result<BandSample, RasterError> {
            Ok(BandSample::Unavailable)
        }
    }

    let source = Arc::new(DummyBandSource {
        fp: SourceFingerprint::from_digest([7u8; 32]),
        id: SourceId::from_stable_key(stable_key),
        desc: RasterDescription {
            width: 512,
            height: 512,
            bands: vec![BandInfo {
                band_key: BandKey::Index(0),
                index: 0,
                name: Some("B04".to_owned()),
                units: None,
                pixel_format: PixelFormat::R32Float,
                sample_type: SampleType::U16,
                scale: 0.0001,
                offset: -0.1,
                has_embedded_scale_offset: true,
                nodata: Some(0.0),
                channels: 1,
                has_alpha: false,
                has_sparse_chunks: false,
            }],
            ties: Vec::new(),
            placement: None,
            geographic_crs: None,
            vertical_datum: None,
            vertical_units: None,
            vertical_units_explicit: false,
            binding_trouble: None,
            levels: vec![LevelPlan {
                serve: ServeMode::Pointwise,
                estimated_peak_bytes: 1024,
                fits: true,
            }],
        },
    });
    let spec = scientific_r16u_stream_spec_for_band(BandKey::Index(0));
    let meta = source.pyramid_meta(spec).expect("meta");
    let frame = Frame::quad([(47.0, 8.0), (47.0, 9.0), (46.0, 9.0), (46.0, 8.0)]).expect("frame");
    let asset = RasterAsset::new(
        "B04".to_owned(),
        LayerOrigin::Local {
            path: PathBuf::from("b04.tif"),
        },
        source,
        GeoBinding::new(frame, 512, 512, 0, None, 1),
        meta,
    );
    SceneContent::BandSet {
        bands: vec![asset],
        qa: None,
    }
}

#[test]
fn retain_existing_downgrades_to_too_coarse_on_date_or_cloud_change_and_never_emits_no_clear_imagery()
 {
    let target = UtcDate::new(2025, 7, 15).expect("target");
    let mut sp_clock = SceneClock::from_utc_date(target);
    sp_clock.set_mode(SceneTemporalMode::SinglePass);

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            max_cloud_cover: 20.0,
            qa_mask_enabled: true,
            ..CatalogMosaicOpenRequest::default()
        },
        sp_clock,
    );

    let width_px = 1280u32;
    let height_px = 720u32;
    let aspect = f64::from(width_px) / f64::from(height_px);
    let stream_cam = Camera::at(47.37, 8.54, 60_000.0);
    let stream_frustum = stream_cam.frustum(aspect);
    let retain_cam = Camera::at(47.37, 8.54, 180_000.0);
    let retain_frustum = retain_cam.frustum(aspect);
    let retain_tiles =
        visible_mgrs_tiles_for_camera(&retain_cam, &retain_frustum, 240.0, width_px, height_px);
    assert!(
        retain_tiles.len() >= 2,
        "expected >= 2 visible MGRS tiles at 240 m/px, got {retain_tiles:?}"
    );
    let center_tile = retain_tiles[0].clone();
    let neighbor_tile = retain_tiles[1].clone();

    let t0 = Instant::now();
    let july = YearMonth::new(2025, 7).expect("july");

    // 1. Stream at 80 m/px with a ready NDVI scene covering center_tile on 2025-07-15 (15% cloud).
    let _ = mosaic.update_for_camera(&stream_cam, &stream_frustum, 80.0, width_px, height_px, t0);
    let _ = mosaic.on_discover_complete_at(
        center_tile.clone(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_CENTER_JUL15",
                "2025-07-15T10:00:00Z",
                Some(15.0),
                &center_tile,
            )],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    mosaic.insert_test_ready_scene(
        false,
        CatalogSceneSlotKey {
            item_id: "S2_CENTER_JUL15".to_owned(),
            stream_kind: CatalogStreamKind::BandMath("ndvi".to_owned()),
        },
        make_dummy_bandset_content("retain-center-jul15"),
        SceneProvenance {
            scene_id: "S2_CENTER_JUL15".to_owned(),
            acquisition_utc: Some("2025-07-15T10:00:00Z".to_owned()),
            date_label: "2025-07-15".to_owned(),
            mgrs_tile: Some(center_tile.clone()),
            cloud_cover: Some(15.0),
        },
    );

    // 2. Zoom out into RetainExisting band (240 m/px): keeps ready scene alive without streaming new tiles.
    let _ = mosaic.update_for_camera(&retain_cam, &retain_frustum, 240.0, width_px, height_px, t0);
    assert!(
        !mosaic.is_too_coarse(),
        "expected RetainExisting at 240 m/px"
    );
    assert_eq!(mosaic.planned_epoch_b().len(), 1);
    assert!(!mosaic.to_summary().no_clear_imagery);

    // 3. Scrubbing date while in RetainExisting to a date with zero ready scenes must downgrade
    //    cleanly to TooCoarse (not strand empty with no_clear_imagery=true).
    let mut other_date_clock = SceneClock::from_utc_date(UtcDate::new(2025, 7, 20).expect("jul20"));
    other_date_clock.set_mode(SceneTemporalMode::SinglePass);
    assert!(mosaic.sync_scene_clock(other_date_clock));
    let summary_after_date = mosaic.to_summary();
    assert!(
        summary_after_date.too_coarse,
        "empty RetainExisting after date change must downgrade immediately to TooCoarse"
    );
    assert_eq!(mosaic.active_stream_kind(), None);
    assert!(
        !summary_after_date.no_clear_imagery,
        "downgraded RetainExisting must not falsely emit no_clear_imagery"
    );

    // 4. Re-enter RetainExisting in CloudFreeComposite(14) on 2025-07-15, then tighten
    //    max_cloud_cover below the ready scene's 15% cloud: must also downgrade cleanly to
    //    TooCoarse instead of stranding with no_clear_imagery.
    let mut comp_clock = SceneClock::from_utc_date(target);
    comp_clock.set_mode(SceneTemporalMode::cloud_free_composite(14));
    assert!(mosaic.sync_scene_clock(comp_clock));
    let _ = mosaic.update_for_camera(&stream_cam, &stream_frustum, 80.0, width_px, height_px, t0);
    let _ = mosaic.update_for_camera(&retain_cam, &retain_frustum, 240.0, width_px, height_px, t0);
    assert!(!mosaic.is_too_coarse());
    assert_eq!(mosaic.planned_epoch_b().len(), 1);

    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetMaxCloudCover(5.0));
    assert!(changed);
    let summary_after_cloud = mosaic.to_summary();
    assert!(
        summary_after_cloud.too_coarse,
        "empty RetainExisting after cloud-filter tightening must downgrade immediately to TooCoarse"
    );
    assert_eq!(mosaic.active_stream_kind(), None);
    assert!(!summary_after_cloud.no_clear_imagery);

    // 5. Partial-center RetainExisting: neighbor_tile has a ready scene on 2025-07-15 while
    //    center_tile has ZERO passing/ready scenes -> stays in RetainExisting (non-empty planned)
    //    and MUST still report no_clear_imagery=false!
    assert!(mosaic.sync_scene_clock(sp_clock));
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetMaxCloudCover(20.0));
    assert!(changed);
    let _ = mosaic.on_discover_complete_at(
        center_tile.clone(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: Vec::new(),
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let _ = mosaic.on_discover_complete_at(
        neighbor_tile.clone(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_NEIGHBOR_JUL15",
                "2025-07-15T10:00:00Z",
                Some(5.0),
                &neighbor_tile,
            )],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    mosaic.insert_test_ready_scene(
        false,
        CatalogSceneSlotKey {
            item_id: "S2_NEIGHBOR_JUL15".to_owned(),
            stream_kind: CatalogStreamKind::BandMath("ndvi".to_owned()),
        },
        make_dummy_bandset_content("retain-neighbor-jul15"),
        SceneProvenance {
            scene_id: "S2_NEIGHBOR_JUL15".to_owned(),
            acquisition_utc: Some("2025-07-15T10:00:00Z".to_owned()),
            date_label: "2025-07-15".to_owned(),
            mgrs_tile: Some(neighbor_tile),
            cloud_cover: Some(5.0),
        },
    );
    let _ = mosaic.update_for_camera(&stream_cam, &stream_frustum, 80.0, width_px, height_px, t0);
    let _ = mosaic.update_for_camera(&retain_cam, &retain_frustum, 240.0, width_px, height_px, t0);
    let partial_summary = mosaic.to_summary();
    assert!(
        !partial_summary.too_coarse,
        "RetainExisting with a ready neighbor scene must keep that overview alive"
    );
    assert_eq!(mosaic.planned_epoch_b().len(), 1);
    assert!(
        !partial_summary.no_clear_imagery,
        "partial-center RetainExisting must return has_no_clear_imagery() == false"
    );
}

#[test]
fn no_clear_imagery_avoids_false_positives_on_visual_overview_and_partial_month_boundary() {
    use crate::layers::BandMathEdit;

    // 1. Regional Overview Visual (TCI.tif): even with qa_mask_enabled=true and a >= 95% cloudy
    //    scene planned, Visual streams raw TCI.tif with no SCL cloud mask, so no_clear_imagery
    //    must be FALSE (while BandMath with QA enabled still reports TRUE).
    let target = UtcDate::new(2025, 7, 15).expect("target");
    let mut sp_clock = SceneClock::from_utc_date(target);
    sp_clock.set_mode(SceneTemporalMode::SinglePass);

    let mut visual_mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            max_cloud_cover: 100.0,
            qa_mask_enabled: true,
            ..CatalogMosaicOpenRequest::default()
        },
        sp_clock,
    );
    visual_mosaic.set_test_viewport_state(vec!["32TLS".to_owned()], CatalogStreamKind::Visual);
    let t0 = Instant::now();
    let july = YearMonth::new(2025, 7).expect("july");
    let _ = visual_mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![make_tick(
                "S2_OVERCAST_TCI",
                "2025-07-15T10:00:00Z",
                Some(98.0),
                "32TLS",
            )],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    assert_eq!(visual_mosaic.planned_epoch_b().len(), 1);
    assert!(
        !visual_mosaic.to_summary().no_clear_imagery,
        "Regional Overview Visual (TCI.tif) applies no SCL mask and must not emit no_clear_imagery on >=95% cloud"
    );

    // Switching active stream to BandMath (SCL QA masking active) reports no_clear_imagery=true.
    visual_mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned()],
        CatalogStreamKind::BandMath("true_color".to_owned()),
    );
    assert!(
        visual_mosaic.to_summary().no_clear_imagery,
        "BandMath with active SCL QA mask and >=95% cloud must report no_clear_imagery=true"
    );
    let (changed, _) = visual_mosaic.apply_edit(CatalogMosaicEdit::BandMath(
        BandMathEdit::SetQaMaskEnabled(false),
    ));
    assert!(changed);
    assert!(
        !visual_mosaic.to_summary().no_clear_imagery,
        "BandMath with QA mask disabled must report no_clear_imagery=false"
    );

    // 2. Partial month-boundary discovery failure in CloudFreeComposite(14):
    //    target 2025-07-05 spans BOTH 2025-07 and 2025-06. If July returns empty and June fails
    //    (not in discover_cache), no_clear_imagery MUST remain false until ALL required months
    //    have cached discovery results.
    let boundary_target = UtcDate::new(2025, 7, 5).expect("jul 5");
    let mut comp_clock = SceneClock::from_utc_date(boundary_target);
    comp_clock.set_mode(SceneTemporalMode::cloud_free_composite(14));
    let june = YearMonth::new(2025, 6).expect("june");
    assert_eq!(
        months_for_temporal_query(boundary_target, comp_clock.mode()),
        vec![june, july]
    );

    let mut boundary_mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::TrueColor,
            max_cloud_cover: 20.0,
            qa_mask_enabled: true,
            ..CatalogMosaicOpenRequest::default()
        },
        comp_clock,
    );
    boundary_mosaic.set_test_viewport_state(
        vec!["32TLS".to_owned()],
        CatalogStreamKind::BandMath("true_color".to_owned()),
    );

    let _ = boundary_mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: Vec::new(),
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    let _ = boundary_mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        june,
        Err("HTTP 503 upstream".to_owned()),
        t0,
        1_752_600_000,
    );
    assert!(
        !boundary_mosaic.to_summary().no_clear_imagery,
        "partial month-boundary discovery failure must not falsely report no_clear_imagery"
    );

    // Once June discovery succeeds with zero items as well, ALL required months are cached -> true.
    let _ = boundary_mosaic.on_discover_complete_at(
        "32TLS".to_owned(),
        june,
        Ok(Arc::new(CatalogTickPage {
            items: Vec::new(),
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_752_600_000,
    );
    assert!(
        boundary_mosaic.to_summary().no_clear_imagery,
        "all required trailing months cached with zero scenes must report no_clear_imagery=true"
    );
}

#[test]
fn catalog_mosaic_set_lens_adapts_snow_qa_default_and_preserves_user_overrides() {
    use crate::layers::BandMathEdit;

    let clock = SceneClock::from_utc_date(UtcDate::new(2025, 1, 15).expect("date"));
    let mut mosaic =
        CatalogTemporalMosaic::from_request(CatalogMosaicOpenRequest::default(), clock);

    // 1. True Color defaults to SCL 0,1,3,8,9 = 779 (Snow/Ice 11 UNMASKED) and 20 m (1 px) dilation.
    assert_eq!(mosaic.band_math_style().qa_mask_bits(), 779);
    assert_eq!(mosaic.band_math_style().qa_dilation_px(), 1);

    // 2. Switching True Color -> NDVI automatically enables SCL=11 Snow masking (2827).
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(
        CatalogMosaicLens::analytical("ndvi"),
    ));
    assert!(changed);
    assert_eq!(mosaic.band_math_style().qa_mask_bits(), 2827);

    // 3. Switching NDVI -> NDSI automatically turns Snow masking back OFF (779).
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(
        CatalogMosaicLens::analytical("ndsi"),
    ));
    assert!(changed);
    assert_eq!(mosaic.band_math_style().qa_mask_bits(), 779);

    // 4. User customizes Thin Cirrus (bit 10 = 1024) ON and dilation = 2 px (40 m).
    let cirrus_bit = 1u32 << 10;
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::BandMath(BandMathEdit::SetQaMaskBits(
        779 | cirrus_bit,
    )));
    assert!(changed);
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::BandMath(
        BandMathEdit::SetQaDilationPx(2),
    ));
    assert!(changed);

    // Switching NDSI -> NBR must preserve Thin Cirrus ON + dilation=2 while adapting Snow ON!
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(
        CatalogMosaicLens::analytical("nbr"),
    ));
    assert!(changed);
    assert_eq!(mosaic.band_math_style().qa_mask_bits(), 2827 | cirrus_bit);
    assert_eq!(mosaic.band_math_style().qa_dilation_px(), 2);

    // Switching NBR -> True Color preserves Thin Cirrus ON + dilation=2 while adapting Snow OFF!
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(CatalogMosaicLens::TrueColor));
    assert!(changed);
    assert_eq!(mosaic.band_math_style().qa_mask_bits(), 779 | cirrus_bit);
    assert_eq!(mosaic.band_math_style().qa_dilation_px(), 2);

    // 5. User explicitly overrides Snow ON on True Color -> switching to NDSI preserves their Snow ON!
    let snow_bit = 1u32 << 11;
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::BandMath(BandMathEdit::SetQaMaskBits(
        779 | cirrus_bit | snow_bit,
    )));
    assert!(changed);
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(
        CatalogMosaicLens::analytical("ndsi"),
    ));
    assert!(changed);
    assert_eq!(
        mosaic.band_math_style().qa_mask_bits(),
        779 | cirrus_bit | snow_bit
    );

    // 6. Clicking "Default" resets to NDSI's default (779) and re-enables adaptive snow defaults.
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::BandMath(BandMathEdit::SetQaMaskBits(
        779,
    )));
    assert!(changed);
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(
        CatalogMosaicLens::analytical("ndvi"),
    ));
    assert!(changed);
    assert_eq!(mosaic.band_math_style().qa_mask_bits(), 2827);
}

#[test]
fn catalog_mosaic_qa_snow_override_reset_sticky_lock_and_session_roundtrip() {
    use crate::layers::{BandMathEdit, SavedCatalogMosaicEntry};

    let clock = SceneClock::from_utc_date(UtcDate::new(2025, 1, 15).expect("date"));
    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );

    // 1. NDVI starts with Snow masked (2827) and no user override.
    assert_eq!(mosaic.band_math_style().qa_mask_bits(), 2827);
    assert!(!mosaic.qa_snow_user_overridden());

    // 2. User explicitly unmasks Snow on NDVI -> bits = 779, override = true.
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::BandMath(BandMathEdit::SetQaMaskBits(
        779,
    )));
    assert!(changed);
    assert!(mosaic.qa_snow_user_overridden());

    // 3. Switch NDVI -> TrueColor: TrueColor's default_bits IS 779 (equal to current bits!),
    //    yet qa_snow_user_overridden stays true and is surfaced in summary so the "Default"
    //    button remains clickable.
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(CatalogMosaicLens::TrueColor));
    assert!(changed);
    assert_eq!(mosaic.band_math_style().qa_mask_bits(), 779);
    assert!(mosaic.qa_snow_user_overridden());
    assert!(mosaic.to_summary().band_math.qa_snow_user_overridden);

    // 4. Session round-trip while on TrueColor (where bits == TrueColor default 779!):
    //    SavedCatalogMosaicEntry must persist qa_snow_user_overridden = Some(true), so
    //    restoring and switching to NDVI STILL honors the user's unmasked Snow override!
    let saved = SavedCatalogMosaicEntry {
        lens: Some(mosaic.lens().clone()),
        style: Some(mosaic.band_math_style().to_spec(mosaic.has_qa_support())),
        qa_snow_user_overridden: Some(mosaic.qa_snow_user_overridden()),
        ..SavedCatalogMosaicEntry::default()
    };
    let json = serde_json::to_string(&saved).expect("serialize SavedCatalogMosaicEntry");
    let decoded: SavedCatalogMosaicEntry =
        serde_json::from_str(&json).expect("deserialize SavedCatalogMosaicEntry");
    assert_eq!(decoded.qa_snow_user_overridden, Some(true));

    let mut restored = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: decoded.lens(),
            style: decoded.style.clone(),
            qa_snow_user_overridden: decoded.qa_snow_user_overridden,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    assert!(restored.qa_snow_user_overridden());
    let (changed, _) = restored.apply_edit(CatalogMosaicEdit::SetLens(
        CatalogMosaicLens::analytical("ndvi"),
    ));
    assert!(changed);
    assert_eq!(
        restored.band_math_style().qa_mask_bits(),
        779,
        "session restore must preserve qa_snow_user_overridden=true across TrueColor -> NDVI"
    );

    // 5. Clicking "Default" (SetQaMaskBits(779)) on TrueColor while bits are ALREADY 779
    //    must STILL clear qa_snow_user_overridden and return changed = true (no sticky-lock!),
    //    so switching back to NDVI automatically re-enables Snow masking (2827).
    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::BandMath(BandMathEdit::SetQaMaskBits(
        779,
    )));
    assert!(
        changed,
        "resetting Default on TrueColor when qa_snow_user_overridden=true must return changed=true"
    );
    assert!(!mosaic.qa_snow_user_overridden());
    assert!(!mosaic.to_summary().band_math.qa_snow_user_overridden);

    let (changed, _) = mosaic.apply_edit(CatalogMosaicEdit::SetLens(
        CatalogMosaicLens::analytical("ndvi"),
    ));
    assert!(changed);
    assert_eq!(
        mosaic.band_math_style().qa_mask_bits(),
        2827,
        "after clearing override on TrueColor, switching to NDVI must adapt Snow back ON"
    );

    // 6. Legacy fallback (`qa_snow_user_overridden: None`) with style.recipe_id = None on an
    //    NDVI lens resolves default_bits via `req.lens.physical_recipe_id()` (2827, NOT 779)
    //    and accurately infers `qa_snow_user_overridden = true` when saved bits are 779.
    let mut no_recipe_spec = mosaic.band_math_style().to_spec(mosaic.has_qa_support());
    no_recipe_spec.recipe_id = None;
    no_recipe_spec.qa_mask_bits = Some(779);
    let legacy_restored = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            style: Some(no_recipe_spec),
            qa_snow_user_overridden: None,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );
    assert!(
        legacy_restored.qa_snow_user_overridden(),
        "from_request fallback must resolve default_bits from req.lens.physical_recipe_id()"
    );
}

#[test]
fn rostov_63km_utm_zone_boundary_pins_center_tile_and_never_false_no_clear_imagery() {
    let center_lat = 46.40;
    let center_lon = 41.35;
    let expected_center = wgs84_to_mgrs_tile(center_lat, center_lon).expect("rostov mgrs");
    assert_eq!(expected_center, "37TFM");

    // 1. At Rostov (46.40, 41.35) zoomed out from 8.3 km -> 63 km, the viewport crosses
    //    the UTM Zone 37/38 meridian (42.0°E). The actual center tile (`37TFM`) MUST stay
    //    at `visible_mgrs[0]` instead of being overtaken by an adjacent-zone square whose
    //    unclipped UTM midpoint happens to lie slightly closer to camera center.
    for (width_px, height_px) in [(1280u32, 720u32), (1440u32, 900u32), (1600u32, 900u32)] {
        let aspect = f64::from(width_px) / f64::from(height_px);
        let cam_63km = Camera::at(center_lat, center_lon, 63_000.0);
        let frustum = cam_63km.frustum(aspect);
        let mpp = cam_63km.metres_per_pixel(f64::from(height_px));
        let tiles = visible_mgrs_tiles_for_camera(&cam_63km, &frustum, mpp, width_px, height_px);
        assert_eq!(
            tiles.first(),
            Some(&expected_center),
            "at {width_px}x{height_px} (63 km over Rostov), center tile {expected_center} must be visible_mgrs[0], got {tiles:?}"
        );
    }

    // 2. Full end-to-end Rostov 63 km Cloud-Free 14d NDVI scenario on 2026-11-22:
    //    `37TFM` has crisp 2026-11-10 imagery while adjacent UTM-zone tiles (`38TKS`, etc.)
    //    have zero clear scenes. `no_clear_imagery` MUST be false and `winning_center_date`
    //    MUST be `Some(2026-11-10)`.
    let target = UtcDate::new(2026, 11, 22).expect("2026-11-22");
    let pass_date = UtcDate::new(2026, 11, 10).expect("2026-11-10");
    let nov = YearMonth::new(2026, 11).expect("2026-11");
    let mut clock = SceneClock::from_utc_date(target);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let mut mosaic = CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            lens: CatalogMosaicLens::analytical("ndvi"),
            max_cloud_cover: 80.0,
            qa_mask_enabled: true,
            ..CatalogMosaicOpenRequest::default()
        },
        clock,
    );

    let t0 = Instant::now();
    let cam_63km = Camera::at(center_lat, center_lon, 63_000.0);
    let frustum = cam_63km.frustum(1280.0 / 720.0);
    let mpp = cam_63km.metres_per_pixel(720.0);
    let _ = mosaic.update_for_camera(&cam_63km, &frustum, mpp, 1280, 720, t0);

    let mut tick_37tfm = make_tick_with_nodata(
        "S2A_37TFM_20261110",
        "2026-11-10T08:22:00Z",
        Some(1.5),
        Some(1.0),
        "37TFM",
    );
    tick_37tfm.bbox = Some([40.290518, 45.937784, 41.755571, 46.946159]);
    let mut tick_37tgm = make_tick_with_nodata(
        "S2A_37TGM_20261110",
        "2026-11-10T08:22:00Z",
        Some(2.0),
        Some(1.0),
        "37TGM",
    );
    tick_37tgm.bbox = Some([41.59, 45.93, 42.95, 46.95]);

    for tile in visible_mgrs_tiles_for_camera(&cam_63km, &frustum, mpp, 1280, 720) {
        let items = match tile.as_str() {
            "37TFM" => vec![tick_37tfm.clone()],
            "37TGM" => vec![tick_37tgm.clone()],
            _ => Vec::new(),
        };
        let _ = mosaic.on_discover_complete_at(
            tile,
            nov,
            Ok(Arc::new(CatalogTickPage {
                items,
                fetched_at_unix_secs: 0,
                is_stale: false,
            })),
            t0,
            1_795_200_000,
        );
    }

    let summary = mosaic.to_summary();
    assert_eq!(summary.winning_center_date, Some(pass_date));
    assert!(
        !summary.no_clear_imagery,
        "Rostov 63 km with crisp 2026-11-10 NDVI on 37TFM must NEVER report no_clear_imagery=true"
    );

    // 3. Even when the camera center itself lies just inside a sibling UTM-zone tile
    //    (46.40, 42.01 -> `38TKS`) whose own discovery returned zero clear passes, an
    //    overlapping neighbor tile (`37TGM`) whose Sentinel-2 granule bbox covers (46.40, 42.01)
    //    with clear imagery MUST suppress false `no_clear_imagery`.
    let east_center = wgs84_to_mgrs_tile(46.40, 42.01).expect("east mgrs");
    assert_ne!(east_center, "37TGM");
    let cam_east = Camera::at(46.40, 42.01, 63_000.0);
    let frustum_east = cam_east.frustum(1280.0 / 720.0);
    let _ = mosaic.update_for_camera(&cam_east, &frustum_east, mpp, 1280, 720, t0);
    for tile in visible_mgrs_tiles_for_camera(&cam_east, &frustum_east, mpp, 1280, 720) {
        let items = if tile == "37TGM" {
            vec![tick_37tgm.clone()]
        } else {
            Vec::new()
        };
        let _ = mosaic.on_discover_complete_at(
            tile,
            nov,
            Ok(Arc::new(CatalogTickPage {
                items,
                fetched_at_unix_secs: 0,
                is_stale: false,
            })),
            t0,
            1_795_200_000,
        );
    }
    let east_summary = mosaic.to_summary();
    assert_eq!(east_summary.winning_center_date, Some(pass_date));
    assert!(
        !east_summary.no_clear_imagery,
        "overlapping neighbor granule covering viewport center with clear imagery must keep no_clear_imagery=false"
    );

    // 4. Regression guard: exact-date SinglePass on a 100%-cloudy center pass (`37TFM`) MUST
    //    still report `no_clear_imagery=true` even when a non-overlapping eastern neighbor
    //    (`37TGM`, bbox starting at 41.59°E > 41.35°E) has a clear pass on that same date;
    //    and an exact-date SinglePass with zero passes covering center MUST also report true.
    let cloudy_day = UtcDate::new(2026, 11, 15).expect("2026-11-15");
    let empty_day = UtcDate::new(2026, 11, 16).expect("2026-11-16");
    let mut tick_37tfm_cloudy = make_tick_with_nodata(
        "S2A_37TFM_20261115",
        "2026-11-15T08:22:00Z",
        Some(100.0),
        Some(0.0),
        "37TFM",
    );
    tick_37tfm_cloudy.bbox = Some([40.290518, 45.937784, 41.755571, 46.946159]);
    let mut tick_37tgm_clear_same_day = make_tick_with_nodata(
        "S2A_37TGM_20261115",
        "2026-11-15T08:22:00Z",
        Some(5.0),
        Some(0.0),
        "37TGM",
    );
    tick_37tgm_clear_same_day.bbox = Some([41.59, 45.93, 42.95, 46.95]);

    let _ = mosaic.update_for_camera(&cam_63km, &frustum, mpp, 1280, 720, t0);
    let _ = mosaic.on_discover_complete_at(
        "37TFM".to_owned(),
        nov,
        Ok(Arc::new(CatalogTickPage {
            items: vec![tick_37tfm, tick_37tfm_cloudy],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_795_200_000,
    );
    let _ = mosaic.on_discover_complete_at(
        "37TGM".to_owned(),
        nov,
        Ok(Arc::new(CatalogTickPage {
            items: vec![tick_37tgm, tick_37tgm_clear_same_day],
            fetched_at_unix_secs: 0,
            is_stale: false,
        })),
        t0,
        1_795_200_000,
    );

    let mut sp_cloudy = SceneClock::from_utc_date(cloudy_day);
    sp_cloudy.set_mode(SceneTemporalMode::SinglePass);
    let _ = mosaic.sync_scene_clock(sp_cloudy);
    assert!(
        mosaic.to_summary().no_clear_imagery,
        "SinglePass 100%-cloudy pass covering center must still report no_clear_imagery=true even if a non-center neighbor is clear"
    );

    let mut sp_empty = SceneClock::from_utc_date(empty_day);
    sp_empty.set_mode(SceneTemporalMode::SinglePass);
    let _ = mosaic.sync_scene_clock(sp_empty);
    assert!(
        mosaic.to_summary().no_clear_imagery,
        "SinglePass with zero passes on active date must still report no_clear_imagery=true"
    );
}
