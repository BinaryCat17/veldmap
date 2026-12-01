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
    CatalogTemporalMosaic,
};
use crate::layers::mosaic::planner::{
    ANALYTICAL_MAX_MGRS_TILES, ANALYTICAL_MAX_MPP, CatalogCascadeDecision, CatalogMosaicLens,
    CatalogStreamKind, MAX_COMPOSITE_STACK_PER_TILE, MAX_CONCURRENT_BANDSET_OPENS,
    MAX_CONCURRENT_VISUAL_OPENS, MOSAIC_SETTLE_DEBOUNCE, SceneProvenance, SettleDebouncer,
    VISUAL_MAX_MGRS_TILES, VISUAL_MAX_MPP, months_for_temporal_query, plan_catalog_cascade,
    resolve_stac_item_open_plan, select_scenes_for_mgrs_tile, visible_mgrs_tiles_for_camera,
};
use crate::layers::remote_opener::OpenSlotError;

fn make_tick(id: &str, datetime: &str, cloud: Option<f32>, mgrs: &str) -> CatalogTickItem {
    CatalogTickItem {
        id: id.to_owned(),
        collection: Some("sentinel-2-l2a".to_owned()),
        datetime: Some(datetime.to_owned()),
        cloud_cover: cloud,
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
        collection: Some("sentinel-2-l2a".to_owned()),
        self_href: Some(format!("https://example.test/items/{id}")),
        datetime: Some("2025-07-15T10:20:30Z".to_owned()),
        bbox: Some([10.0, 45.0, 11.0, 46.0]),
        cloud_cover: Some(5.0),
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

    // 3. TrueColor WITH QA mask skips unmasked Visual at 180 m/px (preventing
    //    double-download) and streams physical BandMath("true_color") + QA at <= 150 m/px & <= 6 tiles.
    assert!(matches!(
        plan_catalog_cascade(
            &CatalogMosaicLens::TrueColor,
            true,
            180.0,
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
    // SinglePass at July 3 spans June + July because half-window is 15 days.
    let sp_months = months_for_temporal_query(target, SceneTemporalMode::SinglePass);
    assert!(sp_months.contains(&june));
    assert!(sp_months.contains(&july));

    // CloudFreeComposite(14d) at July 3 spans June + July.
    let cfc_months = months_for_temporal_query(target, SceneTemporalMode::cloud_free_composite(14));
    assert!(cfc_months.contains(&june));
    assert!(cfc_months.contains(&july));

    let items = vec![
        make_tick("S2_JUN25_CLEAR", "2025-06-25T10:00:00Z", Some(5.0), "32TLS"),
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

    // SinglePass picks nearest acquisition <= max_cloud_cover (50%): S2_JUL02_NEAR.
    let sp =
        select_scenes_for_mgrs_tile(&items, "32TLS", target, SceneTemporalMode::SinglePass, 50.0);
    assert_eq!(sp.len(), 1);
    assert_eq!(sp[0].id, "S2_JUL02_NEAR");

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
        Some("S2_JUN25_CLEAR"),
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

    // Seed 3 visible MGRS tiles (all hydrated) for both Epoch A and Epoch B.
    let tiles = vec!["32TLS".to_owned(), "32TLT".to_owned(), "32TMT".to_owned()];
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
            })),
        );
        mosaic.on_discover_complete(
            tile.clone(),
            june,
            Ok(Arc::new(CatalogTickPage {
                items: vec![make_tick(&id_a, "2025-06-15T10:00:00Z", Some(5.0), tile)],
                fetched_at_unix_secs: 0,
            })),
        );
    }
    let hydrated: Vec<StacItem> = item_ids.iter().map(|id| make_s2_stac_item(id)).collect();
    mosaic.on_hydrate_complete(1, &item_ids, Ok(hydrated));

    // First take_pending_work must enforce `<= MAX_CONCURRENT_BANDSET_OPENS` (2) opens!
    let cancel = CancelToken::new();
    let mut seq = 10u64;
    let work = mosaic.take_pending_work(true, true, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(
        work.scene_opens.len(),
        MAX_CONCURRENT_BANDSET_OPENS,
        "BandSet concurrent opens must be capped at <= 2 (<= 8 COGs)"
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

    // Seed visual stream at 190 m/px (between 150 and 200 m/px).
    // 2025-07-15 with a 15-day SinglePass window spans June and July (2 monthly pages).
    let tiles = vec!["32TLS".to_owned()];
    mosaic.set_test_viewport_state(tiles.clone(), CatalogStreamKind::Visual);
    let june = YearMonth::new(2025, 6).expect("ym");
    let july = YearMonth::new(2025, 7).expect("ym");
    let cancel = CancelToken::new();
    let mut seq = 1u64;

    // 1. Offline discover miss suppresses tight re-dispatch until RetryFailed.
    let w1 = mosaic.take_pending_work(true, false, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w1.discovers.len(), 2);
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
    assert_eq!(w3.discovers.len(), 2);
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

    // 3. Offline `allow_network = false` never leaks `in_flight_hydrate` or `Loading` slots;
    //    returning online immediately schedules hydration, and Tier-2 Err stops spin-loop.
    let _ = mosaic.apply_edit(CatalogMosaicEdit::RetryFailed);
    mosaic.on_discover_complete(
        "32TLS".to_owned(),
        june,
        Ok(Arc::new(CatalogTickPage {
            items: Vec::new(),
            fetched_at_unix_secs: 0,
        })),
    );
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
        })),
    );
    let w_off = mosaic.take_pending_work(true, false, &cancel, || {
        seq += 1;
        seq
    });
    assert!(w_off.hydrates.is_empty());
    assert!(w_off.scene_opens.is_empty());
    assert_eq!(mosaic.to_summary().hydrating_items, 0);
    assert_eq!(mosaic.to_summary().loading_scenes, 0);

    let w_on = mosaic.take_pending_work(true, true, &cancel, || {
        seq += 1;
        seq
    });
    assert_eq!(w_on.hydrates.len(), 1);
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
    let target = UtcDate::new(2025, 7, 16).expect("target date");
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
        })),
        t0,
        1_752_600_000,
    );
    let _ = mosaic.on_discover_complete_at(
        "32TLT".to_owned(),
        july,
        Ok(Arc::new(CatalogTickPage {
            items: vec![
                // Same date as 32TLS 2025-07-15 but clearer (4% vs 18%) -> min cloud retained.
                make_tick(
                    "S2_32TLT_20250715",
                    "2025-07-15T10:20:00Z",
                    Some(4.0),
                    "32TLT",
                ),
                // Closer to target 2025-07-16 on neighbor tile, but center tile 32TLS still wins center date!
                make_tick(
                    "S2_32TLT_20250716",
                    "2025-07-16T10:20:00Z",
                    Some(2.0),
                    "32TLT",
                ),
            ],
            fetched_at_unix_secs: 0,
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
        })),
        t0,
        1_752_600_000,
    );

    let d_jun25 = UtcDate::new(2025, 6, 25).expect("jun25");
    let d_jul15 = UtcDate::new(2025, 7, 15).expect("jul15");
    let d_jul16 = UtcDate::new(2025, 7, 16).expect("jul16");
    let d_jul25 = UtcDate::new(2025, 7, 25).expect("jul25");

    let summary = mosaic.to_summary();
    assert_eq!(
        summary.discovered_ticks,
        vec![
            (d_jun25, None),
            (d_jul15, Some(4.0)),
            (d_jul16, Some(2.0)),
            (d_jul25, Some(42.0)),
        ],
        "ticks must be sorted ascending, deduplicated with min finite cloud cover, and scoped to visible MGRS tiles"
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
