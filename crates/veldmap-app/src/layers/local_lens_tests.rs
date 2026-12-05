use std::sync::Arc;
use std::time::{Duration, Instant};

use veldmap_core::budget::MemoryBudget;
use veldmap_core::clock::{SceneClock, UtcDate};
use veldmap_core::geo::GeoPoint;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat};
use veldmap_raster::test_support::write_rgbnir_u16_geotiff;
use veldmap_raster::{
    BandInfo, RasterDescription, SampleType, TwoLaneDecodePool, TwoLaneDecodePoolConfig,
};
use veldmap_storage::test_support::TestTempDir;

use super::*;
use crate::gpu_tiles::PendingUploads;
use crate::layers::mosaic::{CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicOpenRequest};
use crate::layers::timeline::{TimelineEpochSourceSpec, TimelineEpochSpec, TimelineOpenRequest};
use crate::layers::{
    CrsOverride, CursorReadoutValue, LayerId, OpenOverlayRequest, OverlayEdit, OverlayIoEvent,
    OverlayManager, OverlayManagerDeps, SavedLayerEntry, SavedLocalRasterEntry, SingleRasterEdit,
};
use crate::render::ScratchDemand;

fn synthetic_rgbnir_desc() -> RasterDescription {
    RasterDescription {
        width: 64,
        height: 64,
        levels: Vec::new(),
        bands: vec![
            BandInfo {
                band_key: BandKey::Display,
                index: 0,
                name: Some("Display RGB".to_owned()),
                units: None,
                pixel_format: PixelFormat::Rgba8UnormSrgb,
                sample_type: SampleType::U8,
                scale: 1.0,
                offset: 0.0,
                has_embedded_scale_offset: false,
                nodata: None,
                channels: 4,
                has_alpha: false,
                has_sparse_chunks: false,
            },
            BandInfo {
                band_key: BandKey::Index(0),
                index: 0,
                name: Some("Red".to_owned()),
                units: None,
                pixel_format: PixelFormat::R32Float,
                sample_type: SampleType::U8,
                scale: 1.0,
                offset: 0.0,
                has_embedded_scale_offset: false,
                nodata: None,
                channels: 1,
                has_alpha: false,
                has_sparse_chunks: false,
            },
            BandInfo {
                band_key: BandKey::Index(1),
                index: 1,
                name: Some("Green".to_owned()),
                units: None,
                pixel_format: PixelFormat::R32Float,
                sample_type: SampleType::U8,
                scale: 1.0,
                offset: 0.0,
                has_embedded_scale_offset: false,
                nodata: None,
                channels: 1,
                has_alpha: false,
                has_sparse_chunks: false,
            },
            BandInfo {
                band_key: BandKey::Index(2),
                index: 2,
                name: Some("Blue".to_owned()),
                units: None,
                pixel_format: PixelFormat::R32Float,
                sample_type: SampleType::U8,
                scale: 1.0,
                offset: 0.0,
                has_embedded_scale_offset: false,
                nodata: None,
                channels: 1,
                has_alpha: false,
                has_sparse_chunks: false,
            },
            BandInfo {
                band_key: BandKey::Index(3),
                index: 3,
                name: Some("NIR / Band 4".to_owned()),
                units: None,
                pixel_format: PixelFormat::R32Float,
                sample_type: SampleType::U8,
                scale: 1.0,
                offset: 0.0,
                has_embedded_scale_offset: false,
                nodata: None,
                channels: 1,
                has_alpha: false,
                has_sparse_chunks: false,
            },
        ],
        ties: Vec::new(),
        placement: None,
        geographic_crs: None,
        vertical_datum: None,
        vertical_units: None,
        vertical_units_explicit: false,
        binding_trouble: None,
    }
}

#[test]
fn resolve_local_band_roles_and_available_recipes_exclude_chm_and_honor_overrides() {
    let desc = synthetic_rgbnir_desc();
    let roles = resolve_local_band_roles(&desc, &[]);
    assert_eq!(roles.get("red"), Some(&BandKey::Index(0)));
    assert_eq!(roles.get("green"), Some(&BandKey::Index(1)));
    assert_eq!(roles.get("blue"), Some(&BandKey::Index(2)));
    assert_eq!(roles.get("nir"), Some(&BandKey::Index(3)));

    let recipes = available_local_recipes(&desc, &[]);
    let ids: Vec<&str> = recipes.iter().map(|r| r.id.as_str()).collect();
    assert!(ids.contains(&"ndvi"));
    assert!(ids.contains(&"evi"));
    assert!(ids.contains(&"savi"));
    assert!(ids.contains(&"false_color_nir"));
    assert!(
        !ids.contains(&"chm"),
        "cross-layer CHM must never be offered as a single-file local lens"
    );
    assert!(
        !ids.contains(&"ndre"),
        "4-band RGB+NIR without red-edge must not offer NDRE"
    );

    // Explicit Raw Bands override assigns band 2 as rededge1 -> unlocks NDRE.
    let overrides = vec![LocalBandRoleOverride {
        role: "rededge1".to_owned(),
        band: BandKey::Index(2),
        band_name: None,
    }];
    let overridden_roles = resolve_local_band_roles(&desc, &overrides);
    assert_eq!(overridden_roles.get("rededge1"), Some(&BandKey::Index(2)));
    let overridden_recipes = available_local_recipes(&desc, &overrides);
    assert!(overridden_recipes.iter().any(|r| r.id == "ndre"));

    // SWIR names containing "Infrared" must resolve to swir16/swir22, not nir.
    assert_eq!(
        infer_band_role_from_name("Shortwave Infrared 1 (SWIR1)"),
        Some("swir16")
    );
    assert_eq!(
        infer_band_role_from_name("Shortwave Infrared 2 (SWIR2)"),
        Some("swir22")
    );
}

#[test]
fn product_recipe_diff_scales_apply_to_catalog_mosaic_and_timeline() {
    let clock = SceneClock::from_utc_date(UtcDate::new(2024, 8, 1).expect("date"));
    let mut cm = crate::layers::mosaic::CatalogTemporalMosaic::from_request(
        CatalogMosaicOpenRequest {
            title: "S2 Burn".to_owned(),
            sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
            lens: CatalogMosaicLens::analytical("nbr"),
            visible: true,
            opacity: 1.0,
            max_cloud_cover: 50.0,
            qa_mask_enabled: true,
            qa_snow_user_overridden: None,
            compare: crate::layers::CatalogMosaicCompareMode::Single,
            style: None,
            diff_style: None,
        },
        clock,
    );
    assert!((cm.diff_style().stretch_min - (-0.5)).abs() < 1e-6);
    assert!((cm.diff_style().stretch_max - 0.8).abs() < 1e-6);

    // Switching lens to NDRE updates diff_style to NDRE's declared (-0.4, 0.4).
    let (changed, _) = cm.apply_edit(CatalogMosaicEdit::SetLens(CatalogMosaicLens::analytical(
        "ndre",
    )));
    assert!(changed);
    assert!((cm.diff_style().stretch_min - (-0.4)).abs() < 1e-6);
    assert!((cm.diff_style().stretch_max - 0.4).abs() < 1e-6);

    // Timeline with recipe_id = "nbr" adopts (-0.5, 0.8) rather than hardcoded (-0.5, 0.5).
    let tl = crate::layers::timeline::TimelineLayerData::from_request(TimelineOpenRequest {
        title: "Burn Timeline".to_owned(),
        epochs: vec![TimelineEpochSpec {
            label: "2024-07-01".to_owned(),
            date_label: "2024-07-01".to_owned(),
            sort_key: "2024-07-01".to_owned(),
            cloud_cover: Some(5.0),
            source: TimelineEpochSourceSpec::LocalSingle {
                path: std::path::PathBuf::from("/tmp/a.tif"),
                crs_override: None,
            },
        }],
        recipe_id: Some("nbr".to_owned()),
        qa_schema: None,
        band_math_style: None,
        single_style: None,
        visible: true,
        opacity: 1.0,
        active_idx: None,
        compare: None,
        max_cloud_cover: None,
        diff_colormap: None,
        diff_invert_colormap: false,
        diff_stretch_min: None,
        diff_stretch_max: None,
        fly_to: false,
    });
    assert!((tl.diff_style().stretch_min - (-0.5)).abs() < 1e-6);
    assert!((tl.diff_style().stretch_max - 0.8).abs() < 1e-6);
}

fn make_overlay_manager() -> (
    OverlayManager,
    TwoLaneDecodePool,
    PendingUploads,
    CancelToken,
) {
    let budget = MemoryBudget::default();
    let shutdown = CancelToken::new();
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});
    let mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: None,
        tile_writer: None,
        net: None,
        cog_header_cache: None,
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });
    (mgr, pool, pending, shutdown)
}

fn wait_for_opened(mgr: &mut OverlayManager) -> LayerId {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (events, _) = mgr.poll_io_events();
        for ev in events {
            if let OverlayIoEvent::Opened { id, .. } = ev {
                return id;
            }
            if let OverlayIoEvent::Failed { error, .. } = ev {
                panic!("unexpected open failure: {error}");
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for open");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn reversible_local_lens_preserves_crs_override_nodata_reload_and_single_open_restore() {
    let tmp = TestTempDir::new("veldmap-local-lens");
    let tif_path = tmp.path().join("drone_rgbnir.tif");
    // 4-band U16 RGB+NIR (scale 0.0001): Red=1000 (0.1), Green=1200, Blue=800,
    // NIR=3000 (0.3) -> exact NDVI = (0.3 - 0.1) / (0.3 + 0.1) = 0.5.
    write_rgbnir_u16_geotiff(&tif_path, 64, 64, [1000, 1200, 800, 3000], 0.0001)
        .expect("write rgbnir geotiff");

    let (mut mgr, pool, _pending, shutdown) = make_overlay_manager();
    mgr.begin_open_file(OpenOverlayRequest {
        path: &tif_path,
        fly_to: false,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        local_lens: None,
        restore_id: None,
    })
    .expect("queue local 4-band open");
    let lid = wait_for_opened(&mut mgr);

    let orig_source_id = mgr
        .stack_for_test()
        .get(lid)
        .expect("layer")
        .single_asset()
        .expect("single asset")
        .source_id();

    // 1. Apply CRS Override + NodataOverride before activating LocalLens.
    let crs_ov = CrsOverride::Epsg(32637);
    let _ = mgr
        .override_layer_crs(lid, Some(crs_ov.clone()))
        .expect("override CRS");
    let nodata_ov = NodataOverride::Value(0.0);
    let _ = mgr.edit_layer(
        lid,
        OverlayEdit::SingleRaster(SingleRasterEdit::SetNodataOverride(nodata_ov)),
    );

    // 2. Activate reversible NDVI LocalLens -> same SourceId, BandMath ScratchDemand, NDVI colorbar!
    let mut_res = mgr
        .set_local_lens(lid, Some(LocalLensSpec::for_recipe("ndvi")))
        .expect("activate NDVI local lens");
    assert!(mut_res.changed);
    assert!(mut_res.topology_changed);

    let layer = mgr.stack_for_test().get(lid).expect("layer");
    assert!(
        !layer.supports_slope_metric(),
        "active LocalLens (BandMath eval) must not advertise slope metric support"
    );
    assert_eq!(
        layer
            .single_asset()
            .expect("still SingleRaster")
            .source_id(),
        orig_source_id,
        "LocalLens must reuse the single warm SourceId without reopening"
    );
    assert_eq!(layer.all_source_ids(), vec![orig_source_id]);
    assert_eq!(
        layer.scratch_requirements(),
        ScratchDemand::band_math(2, false, false)
    );
    let cbar = mgr.topmost_colorbar_info().expect("NDVI colorbar");
    assert!(cbar.title.contains("NDVI"), "got colorbar: {}", cbar.title);

    if let crate::layers::layer::LayerKind::SingleRaster {
        local_lens: Some(lens),
        ..
    } = layer.kind()
    {
        assert_eq!(lens.band_assets().len(), 2);
        for b in lens.band_assets() {
            assert_eq!(b.source_id(), orig_source_id);
            assert_eq!(b.nodata_override(), nodata_ov);
            assert_eq!(b.geo().crs_override(), Some(&crs_ov));
        }
    } else {
        panic!("expected active LocalLens on SingleRaster");
    }

    // Exercise SingleRasterEdit::LocalLensStyle forwarding to active LocalLens.
    let style_mut = mgr.edit_layer(
        lid,
        OverlayEdit::SingleRaster(SingleRasterEdit::LocalLensStyle(
            BandMathEdit::SetStretchRange {
                min: -0.2,
                max: 0.9,
            },
        )),
    );
    assert!(style_mut.changed);
    let adjusted_cbar = mgr.topmost_colorbar_info().expect("adjusted NDVI colorbar");
    assert!((adjusted_cbar.min - (-0.2)).abs() < 1e-6);
    assert!((adjusted_cbar.max - 0.9).abs() < 1e-6);

    // Verify Click-to-Inspect CPU evaluation returns exact NDVI = 0.5 and carries LayerId.
    let fp = mgr
        .stack_for_test()
        .get(lid)
        .unwrap()
        .footprint()
        .expect("footprint");
    let center = GeoPoint::new(fp.lat, fp.lon);
    mgr.start_click_inspect(center, None);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = mgr.poll_io_events();
        if let Some(entry) = mgr.click_inspect_entries().first()
            && !matches!(entry.readout.value, CursorReadoutValue::Pending)
        {
            assert_eq!(entry.layer_id, lid);
            match &entry.readout.value {
                CursorReadoutValue::BandMath(bm) => {
                    let val = bm.computed.expect("NDVI scalar value");
                    assert!((val - 0.5).abs() < 1e-4, "expected NDVI=0.5, got {val}");
                }
                other => panic!("expected BandMath NDVI readout, got {other:?}"),
            }
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for click inspect"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // 3. Disk Reload preserves CRS Override, NodataOverride, AND active LocalLens!
    let _ = mgr.begin_reload_bypass_cache(lid).expect("begin reload");
    let reload_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (events, _) = mgr.poll_io_events();
        if events
            .iter()
            .any(|ev| matches!(ev, OverlayIoEvent::Reloaded { id } if *id == lid))
        {
            break;
        }
        assert!(
            Instant::now() < reload_deadline,
            "timed out waiting for reload"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let reloaded = mgr.stack_for_test().get(lid).expect("reloaded layer");
    assert_eq!(
        reloaded.single_asset().unwrap().geo().crs_override(),
        Some(&crs_ov)
    );
    assert_eq!(
        reloaded.single_asset().unwrap().nodata_override(),
        nodata_ov
    );
    assert_eq!(
        reloaded
            .saved_local_lens()
            .as_ref()
            .map(|l| l.recipe_id.as_str()),
        Some("ndvi")
    );

    // 4. Persist SavedLayerEntry::LocalRaster -> single-handle restore preserves LocalLens!
    let persisted = mgr
        .saved_entries_iter()
        .next()
        .map(|(_, e)| e)
        .expect("persisted local raster");
    let SavedLayerEntry::LocalRaster(SavedLocalRasterEntry {
        id: _,
        path,
        visible,
        opacity,
        crs_override,
        style,
        local_lens,
    }) = persisted
    else {
        panic!("expected SavedLayerEntry::LocalRaster");
    };
    assert_eq!(
        local_lens.as_ref().map(|l| l.recipe_id.as_str()),
        Some("ndvi")
    );

    mgr.begin_open_file(OpenOverlayRequest {
        path: &path,
        fly_to: false,
        visible,
        opacity,
        crs_override,
        style,
        local_lens: local_lens.map(|b| *b),
        restore_id: None,
    })
    .expect("queue single-handle restore");
    let restored_lid = wait_for_opened(&mut mgr);
    assert_eq!(
        mgr.stack_for_test()
            .get(restored_lid)
            .unwrap()
            .saved_local_lens()
            .as_ref()
            .map(|l| l.recipe_id.as_str()),
        Some("ndvi")
    );

    // Failed set_layer_stream (invalid band index) must leave active LocalLens intact.
    let bad_spec = veldmap_raster::stream_spec_for_band(
        BandKey::Index(99),
        veldmap_core::tile::PixelFormat::R32Float,
    );
    assert!(mgr.set_layer_stream(lid, bad_spec).is_err());
    assert_eq!(
        mgr.stack_for_test()
            .get(lid)
            .unwrap()
            .saved_local_lens()
            .as_ref()
            .map(|l| l.recipe_id.as_str()),
        Some("ndvi"),
        "failed stream switch must not drop active LocalLens"
    );

    // Mismatched saved style (NDWI style supplied for NDVI recipe) falls back to NDVI's default style.
    let mismatched_style = BandMathStyle::from_recipe_id("ndwi", None, false).to_spec(false);
    let _ = mgr
        .set_local_lens(
            lid,
            Some(LocalLensSpec {
                recipe_id: "ndvi".to_owned(),
                role_overrides: Vec::new(),
                style: Some(mismatched_style),
            }),
        )
        .expect("re-apply NDVI with mismatched style");
    assert_eq!(
        mgr.stack_for_test()
            .get(lid)
            .unwrap()
            .saved_local_lens()
            .and_then(|l| l.style)
            .and_then(|s| s.recipe_id)
            .as_deref(),
        Some("ndvi")
    );

    // 5. Revert LocalLens back to None -> immediately returns to Display RGBA
    //    with CRS Override and NodataOverride intact!
    let rev = mgr
        .set_local_lens(lid, None)
        .expect("revert NDVI local lens");
    assert!(rev.changed);
    let reverted = mgr.stack_for_test().get(lid).expect("reverted layer");
    assert!(reverted.saved_local_lens().is_none());
    assert!(reverted.supports_slope_metric());
    assert_eq!(reverted.scratch_requirements(), ScratchDemand::NONE);
    assert_eq!(
        reverted.single_asset().unwrap().geo().crs_override(),
        Some(&crs_ov)
    );
    assert_eq!(
        reverted.single_asset().unwrap().nodata_override(),
        nodata_ov
    );

    shutdown.cancel();
    mgr.begin_shutdown();
    mgr.finish_shutdown();
    pool.shutdown();
}

#[test]
fn local_band_role_override_persists_before_lens_activation_and_after_revert() {
    use crate::layers::LayerSummaryKind;

    let tmp = TestTempDir::new("veldmap-local-lens-roles");
    let tif_path = tmp.path().join("drone_roles.tif");
    write_rgbnir_u16_geotiff(&tif_path, 32, 32, [1000, 1200, 800, 3000], 0.0001)
        .expect("write rgbnir geotiff");

    let (mut mgr, pool, _pending, shutdown) = make_overlay_manager();
    mgr.begin_open_file(OpenOverlayRequest {
        path: &tif_path,
        fly_to: false,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        local_lens: None,
        restore_id: None,
    })
    .expect("queue open");
    let lid = wait_for_opened(&mut mgr);

    // 1. Assigning RedEdge while viewing raw bands must NOT force a Lens to
    //    activate, and must immediately unlock NDRE in the summary.
    let m1 = mgr
        .set_local_band_role_override(
            lid,
            LocalBandRoleOverride {
                role: "rededge1".to_owned(),
                band: BandKey::Index(1),
                band_name: None,
            },
        )
        .expect("set rededge1 role override");
    assert!(m1.changed);
    assert!(!m1.topology_changed);
    let summaries = mgr.layer_summaries_arc();
    let LayerSummaryKind::SingleRaster(single) = &summaries[0].kind else {
        panic!("expected SingleRaster summary");
    };
    assert_eq!(single.local_lens.active_recipe_id, None);
    assert!(
        single
            .local_lens
            .available_recipe_ids
            .iter()
            .any(|id| id == "ndre"),
        "expected NDRE to unlock after assigning rededge1 role"
    );
    assert_eq!(single.local_lens.role_overrides.len(), 1);

    // 2. Activating NDRE with the override and reverting to raw bands keeps
    //    the user's role override intact.
    let mut spec = LocalLensSpec::for_recipe("ndre");
    spec.role_overrides = single.local_lens.role_overrides.clone();
    assert!(
        mgr.set_local_lens(lid, Some(spec))
            .expect("activate NDRE")
            .changed
    );
    assert!(mgr.set_local_lens(lid, None).expect("revert NDRE").changed);
    let summaries_after = mgr.layer_summaries_arc();
    let LayerSummaryKind::SingleRaster(single_after) = &summaries_after[0].kind else {
        panic!("expected SingleRaster summary");
    };
    assert_eq!(single_after.local_lens.active_recipe_id, None);
    assert_eq!(single_after.local_lens.role_overrides.len(), 1);
    assert!(
        single_after
            .local_lens
            .available_recipe_ids
            .iter()
            .any(|id| id == "ndre")
    );

    shutdown.cancel();
    mgr.begin_shutdown();
    mgr.finish_shutdown();
    pool.shutdown();
}

#[test]
fn terrain_drape_modifier_toggles_lazily_and_exposes_is_terrain_drape_entry() {
    use crate::layers::ReliefEdit;
    use crate::terrain::ReliefMode;

    let (mut mgr, pool, _pending, shutdown) = make_overlay_manager();
    assert_eq!(mgr.terrain_drape_layer_id(), None);

    // Turning off when absent is a clean no-op.
    let (id_off, mut_off) = mgr.set_terrain_drape_enabled(false);
    assert_eq!(id_off, None);
    assert!(!mut_off.changed);

    // Turning on lazily creates one COP-DEM GLO-30 Terrain Drape layer.
    let (id_on, mut_on) = mgr.set_terrain_drape_enabled(true);
    let drape_id = id_on.expect("drape created");
    assert!(mut_on.changed);
    assert_eq!(mgr.terrain_drape_layer_id(), Some(drape_id));
    let entries = mgr.layer_list_entries();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].is_terrain_drape);
    assert!(entries[0].visible);

    // Toggling off hides without duplicating or removing the drape layer.
    let (id_hidden, mut_hidden) = mgr.set_terrain_drape_enabled(false);
    assert_eq!(id_hidden, Some(drape_id));
    assert!(mut_hidden.changed);
    assert!(!mgr.layer_list_entries()[0].visible);

    // Editing mode updates the same singleton Terrain Drape layer cleanly.
    let (id_edit, mut_edit) = mgr.edit_terrain_drape(ReliefEdit::Mode(ReliefMode::Slope));
    assert_eq!(id_edit, Some(drape_id));
    assert!(mut_edit.changed);
    assert_eq!(mgr.layer_list_entries().len(), 1);

    shutdown.cancel();
    mgr.begin_shutdown();
    mgr.finish_shutdown();
    pool.shutdown();
}

#[test]
fn local_lens_true_color_defaults_stretch_to_0_255_for_unscaled_u8_bands() {
    use veldmap_raster::test_support::write_tiled_geotiff_cog;

    let tmp = TestTempDir::new("veldmap-local-lens-u8-rgb");
    let tif_path = tmp.path().join("u8_rgb.tif");
    write_tiled_geotiff_cog(&tif_path, 32, 32, [120, 180, 60]).expect("write u8 rgb cog");

    let (mut mgr, pool, _pending, shutdown) = make_overlay_manager();
    mgr.begin_open_file(OpenOverlayRequest {
        path: &tif_path,
        fly_to: false,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        local_lens: None,
        restore_id: None,
    })
    .expect("queue open");
    let lid = wait_for_opened(&mut mgr);

    let asset = mgr
        .stack_for_test()
        .get(lid)
        .expect("layer")
        .single_asset()
        .expect("single asset");
    assert!(asset.is_unscaled_u8_srgb_band());
    let mut lens = LocalLensState::from_asset(asset, LocalLensSpec::for_recipe("true_color"))
        .expect("true_color local lens");
    assert_eq!(lens.style.rgb_min(), [0.0, 0.0, 0.0]);
    assert_eq!(lens.style.rgb_max(), [255.0, 255.0, 255.0]);

    // Round-trip with a custom RGB stretch must preserve the custom range AND
    // restore default_rgb_range = [0..255] so ResetStretch snaps back to 0..255.
    assert!(lens.apply_band_math_edit(BandMathEdit::SetRgbStretch {
        min: [12.0; 3],
        max: [210.0; 3],
        gamma: 1.2,
    }));
    let saved_spec = lens.to_spec();
    let mut restored =
        LocalLensState::from_asset(asset, saved_spec).expect("restore true_color local lens");
    assert_eq!(restored.style.rgb_min(), [12.0; 3]);
    assert_eq!(restored.style.rgb_max(), [210.0; 3]);
    assert!(restored.apply_band_math_edit(BandMathEdit::ResetStretch));
    assert_eq!(restored.style.rgb_min(), [0.0; 3]);
    assert_eq!(restored.style.rgb_max(), [255.0; 3]);

    shutdown.cancel();
    mgr.begin_shutdown();
    mgr.finish_shutdown();
    pool.shutdown();
}
