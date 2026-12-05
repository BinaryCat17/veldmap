use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use veldmap_core::geo::Camera;
use veldmap_core::test_support::TestTempDir;
use veldmap_net::test_support::{MockHttpResponse, MockHttpServer, serve_byte_range};
use veldmap_raster::test_support::write_tiled_geotiff_cog;

use crate::gpu_tiles::GpuTileCache;
use crate::layers::test_support::OverlayTestHarness;
use crate::layers::{
    CursorReadout, CursorReadoutValue, OpenOverlayRequest, OverlayFrameCtx, OverlayIoEvent,
    OverlayManager, RemoteCogRequest, RemoteCogSourceSpec,
};

fn wait_for_io_event(mgr: &mut OverlayManager) -> OverlayIoEvent {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        let (events, _mut) = mgr.poll_io_events();
        if let Some(ev) = events.into_iter().next() {
            return ev;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for overlay I/O event");
}

fn wait_for_cursor_readout(mgr: &OverlayManager, lat_deg: f64, lon_deg: f64) -> CursorReadout {
    let _ = mgr.query_cursor_readout(lat_deg, lon_deg, None);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(readout) = mgr.query_cursor_readout(lat_deg, lon_deg, None)
            && readout.value != CursorReadoutValue::Pending
        {
            return readout;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for cursor readout");
}

#[test]
fn multi_level_pointwise_cog_populates_all_ladder_rungs_in_wanted_and_supports_async_open_reload_and_cursor()
 {
    let mut h = OverlayTestHarness::with_disk_cache("cog-lifecycle", false, 32 * 1024 * 1024);
    let tif_path = h.path("scene_2048.tif");
    write_tiled_geotiff_cog(&tif_path, 2048, 2048, [42, 128, 210]).expect("write geotiff");

    let budget = h.budget;
    let OverlayTestHarness {
        overlays: ref mut mgr,
        ref pending,
        ref disk_cache,
        ..
    } = h;
    let disk_cache = disk_cache.as_deref().expect("disk cache");

    // 1. Non-blocking open completes off the UI thread.
    mgr.begin_open_file(OpenOverlayRequest {
        path: &tif_path,
        fly_to: true,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        local_lens: None,
        restore_id: None,
    })
    .expect("queue open");
    let (layer_id, bounds) = match wait_for_io_event(mgr) {
        OverlayIoEvent::Opened {
            id, bounds, fly_to, ..
        } => {
            assert!(fly_to);
            (id, bounds.expect("valid footprint"))
        }
        other => panic!("expected Opened event, got {other:?}"),
    };
    assert_eq!(mgr.layer_summaries().len(), 1);

    // 2. Zoomed into target_level=0 on a max_level=2 COG, `layer.wanted` MUST
    //    contain intermediate rung 1 (not just 2 and 0) so `PendingUploads`
    //    never prunes intermediate progressive refinement tiles.
    let mut gpu_cache = GpuTileCache::new(budget.gpu_tile_cache_bytes);
    let cam = Camera::at(bounds.lat, bounds.lon, 3_000.0);
    let mut carriers = std::collections::HashSet::new();
    let total_weight = mgr.total_appetite_weight_bytes().max(1);
    let _ = mgr.build_and_schedule(&mut OverlayFrameCtx {
        camera: &cam,
        width_px: 1024,
        height_px: 1024,
        gpu_cache: &mut gpu_cache,
        pending,
        total_appetite_weight: total_weight,
        carrier_keys: &mut carriers,
    });
    let layer = &mgr.stack.layers()[0];
    assert_eq!(layer.single_asset().expect("single").meta().max_level(), 2);
    let has_lvl2 = layer.wanted().iter().any(|k| k.level == 2);
    let has_lvl1 = layer.wanted().iter().any(|k| k.level == 1);
    let has_lvl0 = layer.wanted().iter().any(|k| k.level == 0);
    assert!(
        has_lvl2 && has_lvl1 && has_lvl0,
        "wanted must cover all ladder rungs [2, 1, 0], got levels: {:?}",
        layer
            .wanted()
            .iter()
            .map(|k| k.level)
            .collect::<std::collections::HashSet<_>>()
    );

    // Wait for coarsest rung 2 to decode and land in `PendingUploads`, then
    // wait for the offloaded `TileWriteWorker` batch to flush into SQLite.
    let deadline = Instant::now() + Duration::from_secs(5);
    while pending.queued_bytes() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        pending.queued_bytes() > 0,
        "coarsest rung tile should enqueue"
    );
    while disk_cache.stats().expect("stats").tile_count == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        disk_cache.stats().expect("stats").tile_count > 0,
        "offloaded tile writer should populate QOI disk cache"
    );

    // 3. Zoom-invariant CPU cursor readout resolves exact RGB [42, 128, 210, 255].
    let readout = wait_for_cursor_readout(mgr, bounds.lat, bounds.lon);
    assert_eq!(readout.value, CursorReadoutValue::Rgba([42, 128, 210, 255]));
    assert!(mgr.topmost_visible_source_pixel_size_m().is_some());

    // 4. Reload bypass cache after modifying the TIFF on disk: clears old QOI
    //    cache off-UI-thread, switches to new RGB [200, 50, 10], and preserves visibility.
    write_tiled_geotiff_cog(&tif_path, 2048, 2048, [200, 50, 10]).expect("rewrite geotiff");
    let reload_mut = mgr
        .begin_reload_bypass_cache(layer_id)
        .expect("queue reload");
    assert!(reload_mut.changed);
    assert!(mgr.layer_summaries()[0].is_reloading());
    assert!(
        mgr.topmost_visible_source_pixel_size_m().is_none(),
        "reloading layer must not leak old source pixel size into HUD"
    );

    match wait_for_io_event(mgr) {
        OverlayIoEvent::Reloaded { id } => assert_eq!(id, layer_id),
        other => panic!("expected Reloaded event, got {other:?}"),
    }
    assert!(!mgr.layer_summaries()[0].is_reloading());
    assert!(mgr.topmost_visible_source_pixel_size_m().is_some());
    assert_eq!(
        disk_cache.stats().expect("stats after reload").tile_count,
        0,
        "reload must purge old QOI cache off the UI thread"
    );

    // Cursor readout after reload sees the updated pixel value [200, 50, 10, 255].
    let readout2 = wait_for_cursor_readout(mgr, bounds.lat, bounds.lon);
    assert_eq!(readout2.value, CursorReadoutValue::Rgba([200, 50, 10, 255]));

    // 5. Failed reload (after deleting file) leaves the existing layer intact.
    std::fs::remove_file(&tif_path).expect("remove tif");
    let _ = mgr
        .begin_reload_bypass_cache(layer_id)
        .expect("queue failing reload");
    match wait_for_io_event(mgr) {
        OverlayIoEvent::ReloadFailed { .. } => {}
        other => panic!("expected ReloadFailed event, got {other:?}"),
    }
    assert_eq!(mgr.layer_summaries().len(), 1);
    assert!(!mgr.layer_summaries()[0].is_reloading());

    // 6. Clean 3-phase shutdown joins background threads without hanging on Drop.
    drop(h);
}

#[test]
fn remote_cog_streams_via_http_range_prefetch_and_excludes_local_session() {
    let dir = TestTempDir::new("remote-cog-src");
    let tif_path = dir.path().join("remote_scene.tif");
    write_tiled_geotiff_cog(&tif_path, 512, 512, [90, 160, 230]).expect("write geotiff");
    let payload = Arc::new(std::fs::read(&tif_path).expect("read geotiff"));
    let data_srv = Arc::clone(&payload);
    let srv = MockHttpServer::start_sync(move |req, _stop| {
        Some(serve_byte_range(
            &data_srv,
            req.header("range"),
            Some("\"cog-v1\""),
        ))
    });
    let addr = srv.addr();

    let mut h = OverlayTestHarness::with_disk_cache("remote-cog-lifecycle", true, 32 * 1024 * 1024);
    let budget = h.budget;
    let OverlayTestHarness {
        overlays: ref mut mgr,
        ref pending,
        ref disk_cache,
        ..
    } = h;
    let disk_cache = disk_cache.as_deref().expect("disk cache");

    let url = format!("http://{addr}/scene.tif?token=secret-query");
    mgr.begin_open_remote_cog(RemoteCogRequest {
        remote: RemoteCogSourceSpec {
            url,
            auth_mode: crate::layers::StacCogAuthMode::None,
            extra_headers: Vec::new(),
            external_bands: Vec::new(),
            stac_item_href: None,
            asset_key: Some("visual".to_owned()),
            refresh_policy: None,
        },
        title: "Test Remote COG".to_owned(),
        visible: true,
        opacity: 1.0,
        style: None,
        local_lens: None,
        fly_to: true,
        restore_id: None,
    })
    .expect("queue remote open");

    let (layer_id, bounds) = match wait_for_io_event(mgr) {
        OverlayIoEvent::RemoteOpened {
            id,
            title,
            display_url,
            kind,
            bounds,
            fly_to,
            restore_id: None,
        } => {
            assert_eq!(title, "Test Remote COG");
            assert!(!display_url.contains("secret-query"));
            assert_eq!(kind, crate::layers::RemoteLayerKind::SingleCog);
            assert!(fly_to);
            (id, bounds.expect("valid remote footprint"))
        }
        other => panic!("expected RemoteOpened, got {other:?}"),
    };

    // Remote layers persist strictly as sanitized canonical URLs (query tokens
    // stripped) and reject local disk reload cleanly.
    let persisted: Vec<_> = mgr.saved_entries_iter().collect();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].0, layer_id);
    match &persisted[0].1 {
        crate::layers::SavedLayerEntry::RemoteCog(entry) => {
            assert!(!entry.url().contains("secret-query"));
            assert!(entry.url().ends_with("/scene.tif"));
            assert_eq!(entry.asset_key(), Some("visual"));
        }
        other => panic!("expected RemoteCog persist entry, got {other:?}"),
    }
    assert!(mgr.layer_summaries()[0].is_remote);
    assert!(mgr.begin_reload_bypass_cache(layer_id).is_err());

    // Cache-only remote cursor probe resolves `Unavailable` before level-0 tiles stream.
    let pre_readout = wait_for_cursor_readout(mgr, bounds.lat, bounds.lon);
    assert_eq!(pre_readout.value, CursorReadoutValue::Unavailable);

    let mut gpu_cache = GpuTileCache::new(budget.gpu_tile_cache_bytes);
    let cam = Camera::at(bounds.lat, bounds.lon, 5_000.0);
    let mut carriers = std::collections::HashSet::new();
    let total_weight = mgr.total_appetite_weight_bytes().max(1);
    let _ = mgr.build_and_schedule(&mut OverlayFrameCtx {
        camera: &cam,
        width_px: 1024,
        height_px: 1024,
        gpu_cache: &mut gpu_cache,
        pending,
        total_appetite_weight: total_weight,
        carrier_keys: &mut carriers,
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while pending.queued_bytes() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        pending.queued_bytes() > 0,
        "remote COG tile should prefetch and decode into PendingUploads"
    );
    // Simulate upload completion report: must invalidate the sticky `Unavailable`
    // cursor entry so the next hover probe reads [90, 160, 230, 255] from chunk cache.
    let stream_key = mgr.stack.layers()[0]
        .single_asset()
        .expect("single")
        .meta()
        .stream_key();
    let upload_report = crate::gpu_tiles::UploadBatchReport {
        uploaded: 1,
        max_tile_bytes_by_stream: vec![(stream_key, 512 * 512 * 4)],
        ..Default::default()
    };
    mgr.record_upload_report(&upload_report);
    let post_readout = wait_for_cursor_readout(mgr, bounds.lat, bounds.lon);
    assert_eq!(
        post_readout.value,
        CursorReadoutValue::Rgba([90, 160, 230, 255])
    );

    while disk_cache.stats().expect("stats").tile_count == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        disk_cache.stats().expect("stats").tile_count > 0,
        "remote COG decoded tile should persist into QOI disk cache"
    );

    drop(h);
    drop(srv);
}

#[test]
fn tile_write_worker_honors_source_purge_and_backoff_wakes_idle_ui() {
    use veldmap_core::tile::{
        DecodedTile, PixelFormat, SourceId, TileKey, TileScheme, TileStreamSpec,
    };
    use veldmap_storage::DiskTileKey;

    let h = OverlayTestHarness::with_disk_cache("tile-write-purge", false, 32 * 1024 * 1024);
    let disk_cache = Arc::clone(h.disk_cache());

    // `note_submit_backoff` must wake an idle UI once when entering backoff.
    let before = h.wakeup_count();
    h.overlays.runtime.note_submit_backoff();
    assert_eq!(h.wakeup_count(), before + 1);
    h.overlays.runtime.note_submit_backoff();
    assert_eq!(
        h.wakeup_count(),
        before + 1,
        "repeated backoff within active window must not spam wakeups"
    );

    // Enqueue a tile under a source write token, then immediately purge the
    // source before the 50 ms coalescing window elapses: SQLite must stay empty.
    let src = SourceId::new(999);
    let (write_gen, source_cancel) = h.overlays.runtime.write_token_for_source(src);
    let tk = TileKey::from_stream(
        src,
        TileStreamSpec::DISPLAY,
        TileScheme::RasterPyramid { max_level: 0 },
        0,
        0,
        0,
    );
    let disk_key = DiskTileKey::from_tile_key("deadbeef".to_owned(), &tk);
    let tile = DecodedTile::try_new(4, 4, PixelFormat::Rgba8UnormSrgb, vec![255u8; 4 * 4 * 4])
        .expect("tile");
    h.overlays
        .runtime
        .tile_writer
        .as_ref()
        .expect("writer")
        .enqueue_mip0_tile(src, disk_key, tile, write_gen, source_cancel);
    h.overlays.runtime.purge_source_runtime(src);

    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        disk_cache.stats().expect("stats").tile_count,
        0,
        "purged pre-reload tile must not flush into SQLite"
    );
}

#[test]
fn band_math_multi_asset_refcounting_scl_r8uint_and_zoom_invariant_cursor_readout() {
    use veldmap_core::expr::{BandExpr, DiffSign};
    use veldmap_core::tile::{BandKey, PixelFormat};
    use veldmap_raster::test_support::{write_rgbnir_u16_geotiff, write_scl_u8_geotiff};

    use crate::band_math::BandMathMode;
    use crate::colormap::CategoricalPaletteId;
    use crate::layers::layer::OverlayLayer;
    use crate::layers::{
        BandMathEdit, LayerId, LocalBandMathInput, LocalBandMathSpec, OverlayEdit, SingleRasterEdit,
    };

    let mut h = OverlayTestHarness::offline("band-math-cursor-refcount");

    // 1. Write a 4-band U16 RGB+NIR GeoTIFF (64x64, EPSG:32637, 10 m/px):
    //    GDAL_METADATA sets SCALE=0.0001 across all bands.
    //    Red (band 0) = 0 DN (valid 0.0 reflectance!), Green = 1000, Blue = 500,
    //    NIR (band 3) = 5000 DN (0.5 reflectance) -> exact NDVI = (0.5 - 0.0) / (0.5 + 0.0) = 1.0!
    let rgbnir_path = h.path("rgbnir.tif");
    write_rgbnir_u16_geotiff(&rgbnir_path, 64, 64, [0, 1000, 500, 5000], 0.0001)
        .expect("write rgbnir");

    // 2. Write a co-registered U8 SCL GeoTIFF (64x64, class 9 = Cloud High Prob on left half,
    //    class 4 = Vegetation on right half).
    let scl_path = h.path("scl.tif");
    write_scl_u8_geotiff(&scl_path, 64, 64, 9, 4).expect("write scl");

    let mgr = &mut h.overlays;

    // Open both local rasters.
    mgr.begin_open_file(OpenOverlayRequest {
        path: &rgbnir_path,
        fly_to: false,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        local_lens: None,
        restore_id: None,
    })
    .expect("open rgbnir");
    let (rgbnir_id, _bounds) = match wait_for_io_event(mgr) {
        OverlayIoEvent::Opened { id, bounds, .. } => (id, bounds.expect("bounds")),
        other => panic!("expected Opened for rgbnir, got {other:?}"),
    };

    mgr.begin_open_file(OpenOverlayRequest {
        path: &scl_path,
        fly_to: false,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        local_lens: None,
        restore_id: None,
    })
    .expect("open scl");
    let (scl_id, _) = match wait_for_io_event(mgr) {
        OverlayIoEvent::Opened { id, bounds, .. } => (id, bounds.expect("bounds")),
        other => panic!("expected Opened for scl, got {other:?}"),
    };

    // Build a multi-asset BandMath NDVI + SCL layer from the loaded layers.
    let (bm_id, _, _) = mgr
        .create_band_math_from_loaded(LocalBandMathSpec {
            title: "Local NDVI + SCL".to_owned(),
            recipe_id: Some("ndvi".to_owned()),
            mode: BandMathMode::scalar(BandExpr::normalized_diff(0, 1), DiffSign::PostMinusPre),
            requires_vertical_metres: false,
            output_unit: None,
            inputs: vec![
                LocalBandMathInput {
                    layer_id: rgbnir_id,
                    band: BandKey::Index(3), // NIR = 0.5
                    label: "NIR".to_owned(),
                },
                LocalBandMathInput {
                    layer_id: rgbnir_id,
                    band: BandKey::Index(0), // Red = 0.0 (valid zero!)
                    label: "Red".to_owned(),
                },
            ],
            qa: Some(LocalBandMathInput {
                layer_id: scl_id,
                band: BandKey::Index(0),
                label: "SCL".to_owned(),
            }),
            qa_schema: None,
        })
        .expect("create local band math");

    // Verify zoom-invariant CPU BandMath cursor readout on both cloud-masked (left)
    // and clear vegetation (right) halves.
    let frame = match mgr.stack.get(bm_id).expect("bm layer").kind() {
        crate::layers::layer::LayerKind::BandMath(bm) => bm
            .reference_asset()
            .expect("BandMath reference asset")
            .geo()
            .frame()
            .clone(),
        _ => panic!("expected BandMath layer"),
    };
    let (lat_left, lon_left) = frame.geodetic(0.25, 0.5);
    let readout_left = wait_for_cursor_readout(mgr, lat_left, lon_left);
    match readout_left.value {
        CursorReadoutValue::BandMath(ref bm) => {
            let val = bm.computed.expect("NDVI must be valid even when Red=0.0");
            assert!((val - 1.0).abs() < 1e-9, "expected NDVI=1.0, got {val}");
            assert_eq!(bm.channels.len(), 2);
            assert!((bm.channels[0].1.value().expect("NIR") - 0.5).abs() < 1e-9);
            assert!(bm.channels[1].1.value().expect("Red").abs() < 1e-9);
            assert!(!bm.has_unavailable);
            assert_eq!(bm.qa_value, Some(9));
            assert_eq!(bm.qa_label.as_deref(), Some("Cloud High Prob."));
            assert!(bm.qa_masked, "SCL class 9 must be masked by default");
        }
        other => panic!("expected BandMath readout on left, got {other:?}"),
    }

    let (lat_right, lon_right) = frame.geodetic(0.75, 0.5);
    let readout_right = wait_for_cursor_readout(mgr, lat_right, lon_right);
    match readout_right.value {
        CursorReadoutValue::BandMath(ref bm) => {
            assert!((bm.computed.expect("NDVI") - 1.0).abs() < 1e-9);
            assert_eq!(bm.qa_value, Some(4));
            assert_eq!(bm.qa_label.as_deref(), Some("Vegetation"));
            assert!(!bm.qa_masked, "SCL class 4 must not be masked");
        }
        other => panic!("expected BandMath readout on right, got {other:?}"),
    }

    // BandMath layers never expose a per-layer CRS override even if an input
    // source layer carries one.
    assert!(mgr.layer_crs_override(bm_id).is_none());

    // Disabling QA mask triggers a topology change so VRAM reservation,
    // pinned root streams, and orphaned QA jobs stay synchronized.
    let mut_scl_off = mgr.edit_layer(
        bm_id,
        OverlayEdit::BandMath(BandMathEdit::SetQaMaskEnabled(false)),
    );
    assert!(mut_scl_off.changed && mut_scl_off.topology_changed);

    // Kind-safety check: SingleRaster edits must be a no-op on BandMath layers,
    // and BandMath edits must be a no-op on SingleRaster layers.
    let misrouted_single = mgr.edit_layer(
        bm_id,
        OverlayEdit::SingleRaster(SingleRasterEdit::StretchRange { min: 0.2, max: 0.8 }),
    );
    assert!(
        !misrouted_single.changed,
        "SingleRasterEdit must not mutate BandMath layers"
    );
    let misrouted_bm = mgr.edit_layer(
        rgbnir_id,
        OverlayEdit::BandMath(BandMathEdit::SetStretchRange { min: 0.2, max: 0.8 }),
    );
    assert!(
        !misrouted_bm.changed,
        "BandMathEdit must not mutate SingleRaster layers"
    );

    // Verify multi-source refcounting: removing rgbnir_id while bm_id still references its SourceId
    // MUST NOT purge its SourceId; removing bm_id afterward MUST purge it.
    let rgbnir_src = mgr
        .stack
        .get(rgbnir_id)
        .expect("rgbnir")
        .single_asset()
        .expect("single")
        .source_id();
    let mut_rm_orig = mgr.edit_layer(rgbnir_id, OverlayEdit::Remove);
    assert!(
        !mut_rm_orig.purge_sources.contains(&rgbnir_src),
        "shared SourceId must not be purged while BandMath layer still uses it"
    );
    let mut_rm_bm = mgr.edit_layer(bm_id, OverlayEdit::Remove);
    assert!(
        mut_rm_bm.purge_sources.contains(&rgbnir_src),
        "SourceId must be purged once the final referencing layer is removed"
    );

    // Verify categorical cursor probe cache honors Sentinel2Scl vs DistinctClasses
    // palette switches on the exact same pixel (regression for ProbeKey::Single).
    let scl_stream = veldmap_raster::stream_spec_for_band(BandKey::Index(0), PixelFormat::R8Uint);
    mgr.set_layer_stream(scl_id, scl_stream)
        .expect("switch scl to categorical");
    let _ = mgr.edit_layer(
        scl_id,
        OverlayEdit::SingleRaster(SingleRasterEdit::CategoricalPalette(
            CategoricalPaletteId::DistinctClasses,
        )),
    );
    let r_distinct = wait_for_cursor_readout(mgr, lat_left, lon_left);
    assert_eq!(
        r_distinct.value,
        CursorReadoutValue::Categorical {
            class_id: 9,
            class_name: None,
        }
    );
    let _ = mgr.edit_layer(
        scl_id,
        OverlayEdit::SingleRaster(SingleRasterEdit::CategoricalPalette(
            CategoricalPaletteId::Sentinel2Scl,
        )),
    );
    let r_scl = wait_for_cursor_readout(mgr, lat_left, lon_left);
    assert_eq!(
        r_scl.value,
        CursorReadoutValue::Categorical {
            class_id: 9,
            class_name: Some("Cloud High Prob."),
        }
    );

    // Verify SCL asset with `LayerStyleSpec::sentinel2_scl()` opens directly on
    // PixelFormat::R8Uint + Sentinel2Scl (instead of defaulting U8 BlackIsZero to Display RGBA8).
    let scl_src = mgr
        .stack
        .get(scl_id)
        .expect("scl")
        .single_asset()
        .expect("asset");
    let scl_layer = OverlayLayer::from_scl_source_for_test(
        LayerId(999),
        scl_path.clone(),
        scl_src.source(),
        (**scl_src.geo().frame()).clone(),
    );
    assert_eq!(
        scl_layer.single_asset().expect("asset").meta().spec.format,
        PixelFormat::R8Uint,
        "SCL asset must explicitly open on R8Uint"
    );
    assert_eq!(
        scl_layer.single_asset().expect("asset").meta().spec.band,
        BandKey::Index(0)
    );
    assert_eq!(
        scl_layer.style().categorical_palette(),
        CategoricalPaletteId::Sentinel2Scl
    );
}

#[test]
fn restore_403_refreshes_stac_item_href_once_via_singleflight_across_bands() {
    use veldmap_core::tile::BandKey;
    use veldmap_net::StacAuth;

    use crate::layers::{
        BandMathAssetOpenSpec, RemoteBandMathRequest, RemoteLayerKind, StacCogAuthMode,
        StacItemRefreshPolicy,
    };

    let dir = TestTempDir::new("stac-403-refresh");
    let tif_path = dir.path().join("band.tif");
    write_tiled_geotiff_cog(&tif_path, 512, 512, [100, 150, 200]).expect("write tiled cog");
    let payload = Arc::new(std::fs::read(&tif_path).expect("read tif"));

    let item_get_count = Arc::new(AtomicUsize::new(0));
    let payload_srv = Arc::clone(&payload);
    let item_hits_srv = Arc::clone(&item_get_count);
    let srv = MockHttpServer::start_sync(move |req, stop| {
        if req.path() == "/stac/items/S2_ITEM_1" {
            item_hits_srv.fetch_add(1, Ordering::SeqCst);
            // Small delay so both concurrent bands coalesce on singleflight.
            std::thread::sleep(Duration::from_millis(30));
            if stop.is_cancelled() {
                return None;
            }
            let base = req.base_url();
            let json = format!(
                r#"{{
                    "type": "Feature",
                    "id": "S2_ITEM_1",
                    "properties": {{"datetime": "2026-06-01T10:00:00Z"}},
                    "assets": {{
                        "nir": {{"href": "{base}/cogs/nir.tif?sig=fresh_ok"}},
                        "red": {{"href": "{base}/cogs/red.tif?sig=fresh_ok"}}
                    }}
                }}"#
            );
            Some(MockHttpResponse::geo_json(json))
        } else if req.query().is_some_and(|q| q.contains("sig=fresh_ok")) {
            Some(serve_byte_range(
                &payload_srv,
                req.header("range"),
                Some("\"v1\""),
            ))
        } else {
            Some(MockHttpResponse::forbidden(b"expired".to_vec()))
        }
    });
    let addr = srv.addr();

    let mut h = OverlayTestHarness::with_net("stac-403-harness");
    let mgr = &mut h.overlays;

    let item_href = format!("http://{addr}/stac/items/S2_ITEM_1");
    let policy = StacItemRefreshPolicy {
        item_auth: StacAuth::None,
        asset_auth_origin: None,
        asset_headers: Vec::new(),
    };
    mgr.begin_open_remote_band_math(RemoteBandMathRequest {
        title: "Restored NDVI".to_owned(),
        recipe_id: Some("ndvi".to_owned()),
        qa_schema: None,
        bands: vec![
            BandMathAssetOpenSpec::Remote {
                label: "NIR".to_owned(),
                remote: RemoteCogSourceSpec {
                    url: format!("http://{addr}/cogs/nir.tif"),
                    auth_mode: StacCogAuthMode::None,
                    extra_headers: Vec::new(),
                    external_bands: Vec::new(),
                    stac_item_href: Some(item_href.clone()),
                    asset_key: Some("nir".to_owned()),
                    refresh_policy: Some(policy.clone()),
                },
                band: BandKey::Index(1),
            },
            BandMathAssetOpenSpec::Remote {
                label: "Red".to_owned(),
                remote: RemoteCogSourceSpec {
                    url: format!("http://{addr}/cogs/red.tif"),
                    auth_mode: StacCogAuthMode::None,
                    extra_headers: Vec::new(),
                    external_bands: Vec::new(),
                    stac_item_href: Some(item_href),
                    asset_key: Some("red".to_owned()),
                    refresh_policy: Some(policy),
                },
                band: BandKey::Index(0),
            },
        ],
        qa: None,
        visible: true,
        opacity: 1.0,
        style: None,
        fly_to: false,
        restore_id: Some(77),
    })
    .expect("queue band math restore");

    match wait_for_io_event(mgr) {
        OverlayIoEvent::RemoteOpened {
            kind: RemoteLayerKind::BandMath,
            restore_id: Some(77),
            ..
        } => {}
        other => panic!("expected refreshed RemoteOpened BandMath, got {other:?}"),
    }
    assert_eq!(
        item_get_count.load(Ordering::SeqCst),
        1,
        "concurrent band 403 refreshes on the same stac_item_href must coalesce via singleflight"
    );

    drop(h);
    drop(srv);
}

#[test]
fn timeline_opens_active_and_adjacent_prefetch_protects_wanted_and_switches_to_diff() {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use crate::layers::{
        OverlayEdit, TimelineCompareMode, TimelineEdit, TimelineEpochLoadState,
        TimelineEpochSourceSpec, TimelineEpochSpec, TimelineOpenRequest,
    };

    let mut h = OverlayTestHarness::offline("veldmap-timeline-mgr");
    let tif_a = h.path("scene_2024-05-01.tif");
    let tif_b = h.path("scene_2024-06-01.tif");
    let tif_c = h.path("scene_2024-07-01.tif");
    write_tiled_geotiff_cog(&tif_a, 256, 256, [100, 120, 140]).expect("write tif_a");
    write_tiled_geotiff_cog(&tif_b, 256, 256, [150, 170, 190]).expect("write tif_b");
    write_tiled_geotiff_cog(&tif_c, 256, 256, [200, 210, 220]).expect("write tif_c");

    let OverlayTestHarness {
        overlays: ref mut mgr,
        ref pending,
        ..
    } = h;

    let mk_ep = |date: &str, path: PathBuf| TimelineEpochSpec {
        label: date.to_owned(),
        date_label: date.to_owned(),
        sort_key: format!("0:{date}"),
        cloud_cover: Some(5.0),
        source: TimelineEpochSourceSpec::LocalSingle {
            path,
            crs_override: None,
        },
    };
    let (id, mutation) = mgr
        .open_timeline(TimelineOpenRequest {
            title: "Local Time Series".to_owned(),
            epochs: vec![
                mk_ep("2024-05-01", tif_a),
                mk_ep("2024-06-01", tif_b),
                mk_ep("2024-07-01", tif_c),
            ],
            recipe_id: None,
            qa_schema: None,
            band_math_style: None,
            single_style: None,
            visible: true,
            opacity: 1.0,
            active_idx: Some(1),
            compare: None,
            max_cloud_cover: None,
            diff_colormap: None,
            diff_invert_colormap: false,
            diff_stretch_min: None,
            diff_stretch_max: None,
            fly_to: false,
        })
        .expect("open timeline");
    assert!(mutation.changed && mutation.topology_changed);

    // Wait until active epoch (1) and both adjacent prefetch epochs (0 and 2) are Ready.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = mgr.poll_io_events();
        let summaries = mgr.layer_summaries();
        if let Some(s) = summaries.first()
            && let crate::layers::LayerSummaryKind::Timeline(tl) = &s.kind
            && tl
                .epochs
                .iter()
                .all(|e| e.load_state == TimelineEpochLoadState::Ready)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for timeline epochs"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Build a frame over the timeline footprint: active (1) + adjacent prefetch (0, 2)
    // must populate `extend_wanted_tile_sets` so `PendingUploads` protects prefetched tiles!
    let mut gpu_cache = GpuTileCache::new(16 * 1024 * 1024);
    let mut carrier_keys = HashSet::new();
    let cam = Camera::at(46.5, 7.5, 50_000.0);
    let total_weight = mgr.total_appetite_weight_bytes().max(1);
    let _ = mgr.build_and_schedule(&mut OverlayFrameCtx {
        camera: &cam,
        width_px: 512,
        height_px: 512,
        gpu_cache: &mut gpu_cache,
        pending,
        total_appetite_weight: total_weight,
        carrier_keys: &mut carrier_keys,
    });
    let mut wanted_sets = Vec::new();
    mgr.extend_wanted_tile_sets(&mut wanted_sets);
    assert_eq!(
        wanted_sets.len(),
        3,
        "active epoch + both adjacent prefetch epochs must expose non-empty wanted sets"
    );

    // Switch to CrossFade mode (Display RGB timeline): scratch demand must
    // immediately update to 2x Rgba8 targets (`rgba_targets = 2`, `float_bands = 0`)
    // and scrub must NOT purge any sources from GpuTileCache!
    let cf_mut = mgr.edit_layer(
        id,
        OverlayEdit::Timeline(TimelineEdit::SetCompareMode(
            TimelineCompareMode::CrossFade {
                ref_idx: 0,
                blend_t: 0.5,
            },
        )),
    );
    assert!(cf_mut.changed && cf_mut.topology_changed);
    assert!(
        cf_mut.purge_sources.is_empty(),
        "timeline compare/scrub must never purge GpuTileCache sources"
    );
    let demand = mgr.max_scratch_requirements();
    assert_eq!(demand.float_bands, 0);
    assert_eq!(demand.rgba_targets, 2);

    // Step epoch backwards to 0 -> changes active epoch cleanly with zero GPU purges.
    let step_mut = mgr.edit_layer(id, OverlayEdit::Timeline(TimelineEdit::StepEpoch(-1)));
    assert!(step_mut.changed && step_mut.topology_changed);
    assert!(step_mut.purge_sources.is_empty());
}

#[test]
fn click_inspect_probes_uncached_remote_scientific_cog_while_hover_stays_cache_only() {
    let dir = TestTempDir::new("click-inspect-remote-f32");
    let tif_path = dir.path().join("sci_remote.tif");
    veldmap_raster::test_support::write_tiled_f32_geotiff(
        &tif_path,
        64,
        64,
        32,
        10.0,
        None,
        None,
        |_, _| 123.75,
    )
    .expect("write tiled f32");
    let payload = Arc::new(std::fs::read(&tif_path).expect("read tif"));
    let data_srv = Arc::clone(&payload);
    let srv = MockHttpServer::start_sync(move |req, _stop| {
        Some(serve_byte_range(
            &data_srv,
            req.header("range"),
            Some("\"sci-v1\""),
        ))
    });
    let addr = srv.addr();

    let mut h = OverlayTestHarness::with_net("click-inspect-remote-harness");
    let mgr = &mut h.overlays;

    mgr.begin_open_remote_cog(RemoteCogRequest {
        remote: RemoteCogSourceSpec {
            url: format!("http://{addr}/sci_remote.tif"),
            auth_mode: crate::layers::StacCogAuthMode::None,
            extra_headers: Vec::new(),
            external_bands: Vec::new(),
            stac_item_href: None,
            asset_key: Some("data".to_owned()),
            refresh_policy: None,
        },
        title: "Remote Sci COG".to_owned(),
        visible: true,
        opacity: 1.0,
        style: None,
        local_lens: None,
        fly_to: false,
        restore_id: None,
    })
    .expect("queue remote open");

    let bounds = match wait_for_io_event(mgr) {
        OverlayIoEvent::RemoteOpened { bounds, .. } => bounds.expect("valid footprint"),
        other => panic!("expected RemoteOpened, got {other:?}"),
    };

    // 1. Hover probe remains strictly cache-only (`Unavailable` before streaming tiles).
    let hover = wait_for_cursor_readout(mgr, bounds.lat, bounds.lon);
    assert_eq!(hover.value, CursorReadoutValue::Unavailable);

    // 2. Click-to-Inspect fetches the single covering chunk via `veldmap-remote-io`
    //    and returns exact native f64 precision (`123.75`).
    mgr.start_click_inspect(
        veldmap_core::geo::GeoPoint::new(bounds.lat, bounds.lon),
        None,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = mgr.poll_io_events();
        let entries = mgr.click_inspect_entries();
        if let Some(entry) = entries.first()
            && entry.readout.value != CursorReadoutValue::Pending
        {
            match &entry.readout.value {
                CursorReadoutValue::Scalar { physical, .. } => {
                    assert!((physical - 123.75).abs() < 1e-6, "got {physical}");
                    break;
                }
                other => panic!("expected exact Scalar(123.75), got {other:?}"),
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for click inspect"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    drop(h);
    drop(srv);
}

#[test]
fn shared_source_nodata_override_commit_hide_and_remove_prune_orphaned_revisions() {
    use veldmap_core::tile::NodataOverride;

    use crate::layers::{OverlayEdit, SingleRasterEdit};

    let mut h = OverlayTestHarness::offline("shared-nodata-prune");
    let tif_path = h.path("sci_shared.tif");
    write_tiled_geotiff_cog(&tif_path, 32, 32, [40, 80, 120]).expect("write shared cog");
    let mgr = &mut h.overlays;

    // Open the same file twice so both layers share one `SourceId`.
    let mut ids = Vec::new();
    let mut center = None;
    for _ in 0..2 {
        mgr.begin_open_file(OpenOverlayRequest {
            path: &tif_path,
            visible: true,
            opacity: 1.0,
            crs_override: None,
            style: None,
            local_lens: None,
            fly_to: false,
            restore_id: None,
        })
        .expect("queue local open");
        match wait_for_io_event(mgr) {
            OverlayIoEvent::Opened { id, bounds, .. } => {
                ids.push(id);
                center = bounds;
            }
            other => panic!("expected Opened, got {other:?}"),
        }
    }
    let (_id_a, id_b) = (ids[0], ids[1]);
    let bounds = center.expect("valid footprint");

    // Start Click-to-Inspect; committing a NoData override on Layer B must clear
    // stale click-inspect state and NOT prune the base `rev = 0` spec still used by Layer A.
    mgr.start_click_inspect(
        veldmap_core::geo::GeoPoint::new(bounds.lat, bounds.lon),
        None,
    );
    assert!(mgr.click_inspect_point().is_some());

    let commit = mgr.edit_layer(
        id_b,
        OverlayEdit::SingleRaster(SingleRasterEdit::SetNodataOverride(NodataOverride::Value(
            0.0,
        ))),
    );
    assert!(commit.changed);
    assert!(commit.topology_changed);
    assert!(
        commit.prune_streams.is_empty(),
        "base rev=0 is still actively used by Layer A"
    );
    assert!(
        mgr.click_inspect_point().is_none(),
        "committing NoData override must invalidate stale Click-to-Inspect"
    );

    // Hiding Layer B must prune Layer B's unique `Value(0.0)` revision even though
    // Layer A still shares the same `SourceId` and `StreamKey`.
    let hide_b = mgr.edit_layer(id_b, OverlayEdit::SetVisible(false));
    assert!(hide_b.changed);
    assert_eq!(
        hide_b.prune_streams.len(),
        1,
        "hiding shared-source Layer B must prune its orphaned non-default decode_rev"
    );
    assert_ne!(hide_b.prune_streams[0].1.decode_rev, 0);

    // Re-show Layer B, then remove it: removing Layer B must likewise prune its
    // unique `decode_rev` without purging the shared `SourceId`.
    let _ = mgr.edit_layer(id_b, OverlayEdit::SetVisible(true));
    let remove_b = mgr.edit_layer(id_b, OverlayEdit::Remove);
    assert!(remove_b.purge_sources.is_empty());
    assert_eq!(remove_b.prune_streams.len(), 1);
    assert_ne!(remove_b.prune_streams[0].1.decode_rev, 0);
}

#[test]
fn local_float32_dem_relief_cursor_and_click_inspect_honor_nodata_override() {
    use veldmap_core::geo::ExportCrs;
    use veldmap_core::tile::NodataOverride;
    use veldmap_raster::{
        Float32GeoTiffSpec, Float32GeoTiffWriter, GeoTiffCompression, GeoTiffRasterType,
    };

    use crate::layers::{LayerSummaryKind, OverlayEdit, SingleRasterEdit, TrackKind};

    let mut h = OverlayTestHarness::offline("local-dem-relief-cursor");
    let tif_path = h.path("ramp_dem.tif");
    let (w, h_px) = (32u32, 32u32);
    // East-rising 45 deg linear ramp on UTM 37N (100 m GSD -> +100 m per +1 px East).
    let file = std::fs::File::create(&tif_path).expect("create dem tif");
    let mut writer = Float32GeoTiffWriter::new(
        file,
        Float32GeoTiffSpec {
            width: w,
            height: h_px,
            crs: ExportCrs::ProjectedEpsg {
                code: 32637,
                label: "WGS 84 / UTM zone 37N".to_owned(),
            },
            pixel_affine: [100.0, 0.0, 500_000.0, 0.0, -100.0, 5_250_000.0],
            nodata: None,
            rows_per_strip: 8,
            compression: GeoTiffCompression::None,
            use_predictor3: false,
            raster_type: GeoTiffRasterType::PixelIsArea,
            units: Some("m".to_owned()),
            description: Some("Synthetic DEM".to_owned()),
        },
    )
    .expect("writer");
    let mut strip = Vec::with_capacity((w * 8) as usize);
    for sy in (0..h_px).step_by(8) {
        strip.clear();
        for _y in sy..(sy + 8).min(h_px) {
            for x in 0..w {
                strip.push(500.0 + (x as f32) * 100.0);
            }
        }
        writer.write_strip(&strip).expect("write strip");
    }
    writer.finish().expect("finish dem tif");

    let mgr = &mut h.overlays;

    mgr.begin_open_file(OpenOverlayRequest {
        path: &tif_path,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        local_lens: None,
        fly_to: false,
        restore_id: None,
    })
    .expect("queue dem open");
    let (layer_id, bounds) = match wait_for_io_event(mgr) {
        OverlayIoEvent::Opened { id, bounds, .. } => (id, bounds.expect("valid dem footprint")),
        other => panic!("expected Opened, got {other:?}"),
    };

    // Switch the Float32 DEM layer to Terrain Relief track.
    let relief_spec = match &mgr.layer_summaries()[0].kind {
        LayerSummaryKind::SingleRaster(single) => {
            single
                .band_options
                .iter()
                .find(|opt| opt.track == TrackKind::Relief)
                .expect("Float32 DEM must expose Terrain Relief band option")
                .spec
        }
        other => panic!("expected SingleRaster summary, got {other:?}"),
    };
    let switched = mgr
        .set_layer_stream(layer_id, relief_spec)
        .expect("switching to Relief stream must succeed");
    assert!(switched.changed);
    assert_eq!(relief_spec.gutter, 1);
    assert!(
        relief_spec.decode_rev > 0,
        "canonical track decode_rev must be non-zero"
    );
    let active_after_switch = mgr.stack.layers()[0]
        .single_asset()
        .expect("single")
        .meta()
        .spec;
    assert_eq!(
        active_after_switch.decode_rev, relief_spec.decode_rev,
        "switching streams must preserve canonical track decode_rev"
    );

    // 1) Hover cursor readout at center returns Elevation + ~45 deg Slope + ~270 deg (West) Aspect.
    let readout = wait_for_cursor_readout(mgr, bounds.lat, bounds.lon);
    let center_elev = match &readout.value {
        CursorReadoutValue::Terrain {
            elevation,
            slope_deg,
            aspect_deg,
            ..
        } => {
            let slope = slope_deg.expect("finite slope");
            let aspect = aspect_deg.expect("finite aspect");
            assert!(
                (slope - 45.0).abs() < 1.0,
                "expected ~45 deg slope, got {slope}"
            );
            assert!(
                (aspect - 270.0).abs() < 2.0,
                "expected ~270 deg (West) aspect, got {aspect}"
            );
            *elevation
        }
        other => panic!("expected Terrain cursor readout, got {other:?}"),
    };

    // 2) Masking the right neighbor (center_elev + 100.0) via NodataOverride must still compute
    //    a valid one-sided slope/aspect in the 3x3 neighborhood without returning NaN or Nodata.
    let _ = mgr.edit_layer(
        layer_id,
        OverlayEdit::SingleRaster(SingleRasterEdit::SetNodataOverride(NodataOverride::Value(
            center_elev + 100.0,
        ))),
    );
    let one_sided = wait_for_cursor_readout(mgr, bounds.lat, bounds.lon);
    match &one_sided.value {
        CursorReadoutValue::Terrain {
            elevation,
            slope_deg,
            aspect_deg,
            ..
        } => {
            assert!((*elevation - center_elev).abs() < 1e-3);
            let slope = slope_deg.expect("one-sided fallback slope");
            let aspect = aspect_deg.expect("one-sided fallback aspect");
            assert!((slope - 45.0).abs() < 1.5, "one-sided slope={slope}");
            assert!((aspect - 270.0).abs() < 2.5, "one-sided aspect={aspect}");
        }
        other => panic!("expected one-sided Terrain readout, got {other:?}"),
    }

    // 3) Click-to-Inspect on the same point resolves matching Terrain readout, and masking the
    //    center pixel elevation via NodataOverride returns Nodata cleanly.
    mgr.start_click_inspect(
        veldmap_core::geo::GeoPoint::new(bounds.lat, bounds.lon),
        None,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = mgr.poll_io_events();
        let entries = mgr.click_inspect_entries();
        if let Some(entry) = entries.first()
            && entry.readout.value != CursorReadoutValue::Pending
        {
            assert!(
                matches!(entry.readout.value, CursorReadoutValue::Terrain { .. }),
                "expected Click-to-Inspect Terrain readout, got {:?}",
                entry.readout.value
            );
            break;
        }
        assert!(Instant::now() < deadline, "click inspect timed out");
        std::thread::sleep(Duration::from_millis(5));
    }

    let _ = mgr.edit_layer(
        layer_id,
        OverlayEdit::SingleRaster(SingleRasterEdit::SetNodataOverride(NodataOverride::Value(
            center_elev,
        ))),
    );
    let masked = wait_for_cursor_readout(mgr, bounds.lat, bounds.lon);
    assert_eq!(masked.value, CursorReadoutValue::Nodata);

    // Resetting back to NodataOverride::Source must restore canonical track decode_rev (not 0).
    let _ = mgr.edit_layer(
        layer_id,
        OverlayEdit::SingleRaster(SingleRasterEdit::SetNodataOverride(NodataOverride::Source)),
    );
    assert_eq!(
        mgr.stack.layers()[0]
            .single_asset()
            .expect("single")
            .meta()
            .spec
            .decode_rev,
        relief_spec.decode_rev
    );
}

#[test]
fn dem_mosaic_streams_geocells_caches_404_releases_head_pin_caps_appetite_and_purges_all_sources() {
    use super::super::layer::LayerKind;
    use super::super::{
        DemMosaicOpenRequest, DemMosaicPreset, GeocellCoord, LayerSummaryKind, OverlayEdit,
    };

    let build_geocell = |coord: GeocellCoord, base_elev: f32| -> Vec<u8> {
        veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes(
            coord.lat_deg,
            coord.lon_deg,
            17,
            64,
            |_lat, _lon| base_elev,
        )
        .expect("build tiled cop-dem cog")
    };

    let c0 = GeocellCoord::new(47, 10).expect("N47E010");
    let c1 = GeocellCoord::new(47, 11).expect("N47E011");
    let p0 = DemMosaicPreset::CopDemGlo30.geocell_url("", c0);
    let p1 = DemMosaicPreset::CopDemGlo30.geocell_url("", c1);
    let mut files = std::collections::HashMap::new();
    files.insert(p0, build_geocell(c0, 1500.0));
    files.insert(p1, build_geocell(c1, 2100.0));

    let not_found_hits = Arc::new(AtomicUsize::new(0));
    let nf_srv = Arc::clone(&not_found_hits);
    let srv = MockHttpServer::start_sync(move |req, _stop| {
        if let Some(bytes) = files.get(req.path()) {
            Some(serve_byte_range(
                bytes,
                req.header("range"),
                Some("\"dm-1\""),
            ))
        } else {
            nf_srv.fetch_add(1, Ordering::Relaxed);
            Some(MockHttpResponse::not_found())
        }
    });
    let base_url = srv.base_url();

    let mut h = OverlayTestHarness::with_net("dem-mosaic-stream");
    let budget = h.budget;
    let OverlayTestHarness {
        overlays: ref mut mgr,
        ref pending,
        ..
    } = h;

    let mut req = DemMosaicOpenRequest::cop_dem_glo30();
    req.custom_base_url = Some(base_url.clone());
    let (layer_id, _) = mgr.open_dem_mosaic(req).expect("open dem mosaic");

    // 1 logical pyramid appetite even before geocells open; 0 pinned roots.
    let initial_appetite = mgr.total_appetite_weight_bytes();
    assert!(initial_appetite > 0);
    let mut pinned = Vec::new();
    mgr.extend_pinned_root_streams(&mut pinned);
    assert!(pinned.is_empty(), "DemMosaic must have pin_root = false");

    // Camera focused at the 47.5°N, 11.0°E seam (distance ~45 km => viewport_mpp ~100 m < 650 m)
    // covers both N47E010 & N47E011 (and neighboring 404 ocean/absent cells).
    let mut gpu_cache = GpuTileCache::new(budget.gpu_tile_cache_bytes);
    let cam = Camera::at(47.5, 11.0, 45_000.0);
    let mut carriers = std::collections::HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let total_w = mgr.total_appetite_weight_bytes().max(1);
        let _ = mgr.build_and_schedule(&mut OverlayFrameCtx {
            camera: &cam,
            width_px: 1024,
            height_px: 1024,
            gpu_cache: &mut gpu_cache,
            pending,
            total_appetite_weight: total_w,
            carrier_keys: &mut carriers,
        });
        let _ = mgr.poll_io_events();
        let summaries = mgr.layer_summaries();
        if let LayerSummaryKind::DemMosaic(ref dm) = summaries[0].kind
            && dm.open_geocells >= 2
            && dm.loading_geocells == 0
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for geocells: {:?}",
            summaries[0].kind
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Invariant 1: 0 per-geocell pinned roots even with >= 2 open geocells.
    pinned.clear();
    mgr.extend_pinned_root_streams(&mut pinned);
    assert!(
        pinned.is_empty(),
        "DemMosaic must never pin roots in PendingUploads"
    );

    // Invariant 2: Appetite stays strictly 1 logical pyramid (not multiplied by open geocell count).
    assert_eq!(mgr.total_appetite_weight_bytes(), initial_appetite);

    // Invariant 3: Every open geocell's RemotePrefetcher released its initial head pin (0 bytes).
    if let LayerKind::DemMosaic(dm) = mgr.stack.layers()[0].kind() {
        for (_coord, asset) in dm.open_assets_iter() {
            let prefetcher = asset
                .remote_prefetcher()
                .expect("remote geocell prefetcher");
            assert_eq!(
                prefetcher.pinned_head_bytes(),
                0,
                "initial head pin must be released immediately after IFD parse"
            );
        }
    } else {
        panic!("expected DemMosaic layer");
    }

    // Invariant 4: 404 geocells are negatively cached and NOT re-fetched on subsequent frames.
    let nf_after_settle = not_found_hits.load(Ordering::Relaxed);
    let total_w = mgr.total_appetite_weight_bytes().max(1);
    let _ = mgr.build_and_schedule(&mut OverlayFrameCtx {
        camera: &cam,
        width_px: 1024,
        height_px: 1024,
        gpu_cache: &mut gpu_cache,
        pending,
        total_appetite_weight: total_w,
        carrier_keys: &mut carriers,
    });
    std::thread::sleep(Duration::from_millis(50));
    let _ = mgr.poll_io_events();
    assert_eq!(
        not_found_hits.load(Ordering::Relaxed),
        nf_after_settle,
        "404 ocean geocells must be served from negative cache without re-requesting"
    );

    // Invariant 5: Click-to-Inspect at (47.5, 10.5) returns exact Terrain elevation 1500 m.
    mgr.start_click_inspect(veldmap_core::geo::GeoPoint::new(47.5, 10.5), None);
    let inspect_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = mgr.poll_io_events();
        if let Some(entry) = mgr.click_inspect_entries().first()
            && entry.readout.value != CursorReadoutValue::Pending
        {
            match &entry.readout.value {
                CursorReadoutValue::Terrain { elevation, .. } => {
                    assert!((elevation - 1500.0).abs() < 1e-2, "got {elevation}");
                }
                other => panic!("expected Terrain click inspect readout, got {other:?}"),
            }
            break;
        }
        assert!(Instant::now() < inspect_deadline, "click inspect timed out");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Invariant 5b: Orbital zoom (`too_coarse == true`) suppresses DemMosaic click
    // probes completely so plain clicks neither pop Point Readout nor fire COG requests.
    let orbital_cam = veldmap_core::geo::Camera::at(47.5, 10.5, 14_000_000.0);
    let total_w = mgr.total_appetite_weight_bytes().max(1);
    let _ = mgr.build_and_schedule(&mut OverlayFrameCtx {
        camera: &orbital_cam,
        width_px: 1024,
        height_px: 1024,
        gpu_cache: &mut gpu_cache,
        pending,
        total_appetite_weight: total_w,
        carrier_keys: &mut carriers,
    });
    if let LayerKind::DemMosaic(dm) = mgr.stack.layers()[0].kind() {
        assert!(
            dm.too_coarse(),
            "14,000 km camera must mark DemMosaic too_coarse"
        );
    }
    let nf_before_orbital_click = not_found_hits.load(Ordering::Relaxed);
    mgr.start_click_inspect(veldmap_core::geo::GeoPoint::new(47.5, 10.5), None);
    assert!(
        mgr.click_inspect_entries().is_empty(),
        "orbital too_coarse DemMosaic must not produce click-inspect entries"
    );
    std::thread::sleep(Duration::from_millis(40));
    let _ = mgr.poll_io_events();
    assert_eq!(
        not_found_hits.load(Ordering::Relaxed),
        nf_before_orbital_click,
        "orbital too_coarse DemMosaic click must not issue HTTP requests"
    );

    // Invariant 6: Layer removal purges ALL historically seen geocell SourceIds.
    let remove_mut = mgr.edit_layer(layer_id, OverlayEdit::Remove);
    assert!(remove_mut.purge_sources.len() >= 2);

    drop(h);
    drop(srv);
}

#[test]
fn layer_summaries_caches_idle_frames_and_invalidates_on_overlay_and_flight_revs() {
    use crate::layers::OverlayEdit;
    use veldmap_raster::{LevelPlan, PyramidMeta, ServeMode};

    let mut h = OverlayTestHarness::offline("summary-cache");
    let tif_path = h.path("scene.tif");
    write_tiled_geotiff_cog(&tif_path, 512, 512, [10, 20, 30]).expect("write geotiff");

    let budget = h.budget;
    let OverlayTestHarness {
        overlays: ref mut mgr,
        ref pending,
        ..
    } = h;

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
    let layer_id = match wait_for_io_event(mgr) {
        OverlayIoEvent::Opened { id, .. } => id,
        other => panic!("expected Opened event, got {other:?}"),
    };

    // 1. Idle frames return the exact same Arc allocation.
    let s1 = mgr.layer_summaries_arc();
    let s2 = mgr.layer_summaries_arc();
    assert!(
        Arc::ptr_eq(&s1, &s2),
        "idle frames must hit summaries cache"
    );
    assert_eq!(s1.len(), 1);
    assert_eq!(s1[0].in_flight, 0);
    assert!(!s1[0].pass_active);

    // 2. Overlay mutation bumps `overlay_rev` and invalidates the cache.
    let edit_mut = mgr.edit_layer(layer_id, OverlayEdit::SetOpacity(0.5));
    assert!(edit_mut.changed);
    let s3 = mgr.layer_summaries_arc();
    assert!(!Arc::ptr_eq(&s2, &s3), "overlay edit must invalidate cache");
    assert!((s3[0].opacity - 0.5).abs() < 1e-6);
    let s4 = mgr.layer_summaries_arc();
    assert!(Arc::ptr_eq(&s3, &s4), "post-edit idle frame must hit cache");

    // 3. Scheduler pointwise flight transitions bump `flight_rev` and invalidate the cache.
    let stream = mgr.stack.layers()[0]
        .streams()
        .next()
        .expect("active stream");
    let sk = stream.stream_key();
    let spec = stream.meta().spec;
    let pw_meta = PyramidMeta {
        source: sk.source,
        spec,
        levels: vec![LevelPlan {
            serve: ServeMode::Pointwise,
            estimated_peak_bytes: 1024,
            fits: true,
        }],
    };
    let gpu_cache = GpuTileCache::new(budget.gpu_tile_cache_bytes);
    let t0 = pw_meta.tile_key(0, 0, 0);
    let (admitted, _) = mgr
        .runtime
        .admit_pointwise_rung(&pw_meta, 0, &[t0], &gpu_cache, pending);
    assert_eq!(admitted.len(), 1);

    let s5 = mgr.layer_summaries_arc();
    assert!(
        !Arc::ptr_eq(&s4, &s5),
        "admit_pointwise_rung must invalidate summaries cache"
    );
    assert_eq!(s5[0].in_flight, 1);
    let s6 = mgr.layer_summaries_arc();
    assert!(
        Arc::ptr_eq(&s5, &s6),
        "steady in-flight frame must hit summaries cache"
    );

    assert!(mgr.runtime.on_pointwise_arrived(&t0, admitted[0].job_id));
    let s7 = mgr.layer_summaries_arc();
    assert!(
        !Arc::ptr_eq(&s6, &s7),
        "on_pointwise_arrived must invalidate summaries cache"
    );
    assert_eq!(s7[0].in_flight, 0);

    // 4. Scheduler pass transitions bump `flight_rev` and invalidate the cache.
    let pass_meta = PyramidMeta {
        source: sk.source,
        spec,
        levels: vec![LevelPlan {
            serve: ServeMode::Pass { from: 0 },
            estimated_peak_bytes: 1024,
            fits: true,
        }],
    };
    let p0 = pass_meta.tile_key(0, 0, 0);
    let p1 = pass_meta.tile_key(0, 1, 0);
    let (pass_admitted, active) =
        mgr.runtime
            .admit_pass_rung(&pass_meta, 0, 0, &[p0, p1], &gpu_cache, pending);
    assert!(active);
    let pass = pass_admitted.expect("admitted pass");

    let s8 = mgr.layer_summaries_arc();
    assert!(
        !Arc::ptr_eq(&s7, &s8),
        "admit_pass_rung must invalidate summaries cache"
    );
    assert!(s8[0].pass_active);
    assert_eq!(s8[0].in_flight, 2);

    mgr.runtime.on_pass_tile_arrived(sk, pass.pass_id, &p0);
    let s9 = mgr.layer_summaries_arc();
    assert!(
        !Arc::ptr_eq(&s8, &s9),
        "on_pass_tile_arrived must invalidate summaries cache"
    );
    assert!(s9[0].pass_active);
    assert_eq!(s9[0].in_flight, 1);

    assert!(mgr.runtime.finish_pass(sk, pass.pass_id, true));
    let s10 = mgr.layer_summaries_arc();
    assert!(
        !Arc::ptr_eq(&s9, &s10),
        "finish_pass must invalidate summaries cache"
    );
    assert!(!s10[0].pass_active);
    assert_eq!(s10[0].in_flight, 0);
}

#[test]
fn dem_mosaic_same_length_visible_geocells_pan_invalidates_summaries_cache_without_idle_churn() {
    use std::path::PathBuf;
    use veldmap_core::io::testing::MemoryByteSource;
    use veldmap_core::tile::{BandKey, SourceFingerprint};
    use veldmap_raster::{
        RasterSource, TiffSource, frame_from_description, relief_stream_spec_for_band,
        test_support::build_tiled_f32_epsg4326_point_cog_bytes,
    };

    use super::super::LayerSummaryKind;
    use super::super::asset::{GeoBinding, LayerOrigin, RasterAsset};
    use super::super::dem_mosaic::{
        DemMosaicGeocellComplete, DemMosaicOpenRequest, GeocellCoord, VisibleGeocellQuery,
    };
    use super::super::layer::LayerKind;

    let mut h = OverlayTestHarness::with_net("dem-mosaic-pan-cache");
    let budget = h.budget;
    let OverlayTestHarness {
        overlays: ref mut mgr,
        ref pending,
        ref shutdown,
        ..
    } = h;

    let (_layer_id, _) = mgr
        .open_dem_mosaic(DemMosaicOpenRequest::cop_dem_glo30())
        .expect("open dem mosaic");

    // Pre-populate 3 distinct geocells:
    // - g_fail (10N, 10E) in `failed_geocells`
    // - g_ocean (20N, 10E) in `negative_ocean`
    // - g_open (60N, 10E) in `open_geocells` (different pixel size due to cos(60°))
    let g_fail = GeocellCoord::new(10, 10).expect("g_fail");
    let g_ocean = GeocellCoord::new(20, 10).expect("g_ocean");
    let g_open = GeocellCoord::new(60, 10).expect("g_open");

    let cog_bytes = build_tiled_f32_epsg4326_point_cog_bytes(60, 10, 17, 64, |_, _| 500.0)
        .expect("build 60N cog");
    let byte_src: Arc<dyn veldmap_core::io::ByteSource> =
        Arc::new(MemoryByteSource::new(cog_bytes.into()));
    let tiff: Arc<dyn RasterSource> = Arc::new(
        TiffSource::open(
            byte_src,
            SourceFingerprint::from_digest([0x60; 32]),
            &budget,
            shutdown,
        )
        .expect("open 60N tiff"),
    );
    let desc = tiff.description();
    let frame_60n = frame_from_description(desc).expect("frame");
    let spec_60n = relief_stream_spec_for_band(BandKey::Index(0));
    let meta_60n = tiff.pyramid_meta(spec_60n).expect("meta");
    let geo_60n = GeoBinding::new(
        frame_60n,
        desc.width,
        desc.height,
        meta_60n.max_level(),
        None,
        1,
    );
    let asset_60n = RasterAsset::new(
        g_open.short_label(),
        LayerOrigin::Local {
            path: PathBuf::from("n60e010.tif"),
        },
        tiff,
        geo_60n,
        meta_60n,
    );

    if let LayerKind::DemMosaic(dm) = mgr.stack.layers_mut()[0].kind_mut() {
        let mut seq = 1u64;
        dm.update_visible_geocells(VisibleGeocellQuery::Geocells {
            coords: vec![g_open],
            tier: crate::layers::dem_mosaic::DemMosaicLodTier::Detailed,
        });
        let loads = dm.take_geocells_to_load(true, shutdown, || {
            let s = seq;
            seq += 1;
            s
        });
        assert_eq!(loads.len(), 1);
        assert!(
            dm.complete_geocell_open(
                g_open,
                loads[0].open_seq,
                DemMosaicGeocellComplete::Opened(Box::new(asset_60n)),
            )
            .is_some()
        );

        dm.update_visible_geocells(VisibleGeocellQuery::Geocells {
            coords: vec![g_ocean],
            tier: crate::layers::dem_mosaic::DemMosaicLodTier::Detailed,
        });
        let loads = dm.take_geocells_to_load(true, shutdown, || {
            let s = seq;
            seq += 1;
            s
        });
        assert_eq!(loads.len(), 1);
        assert!(
            dm.complete_geocell_open(
                g_ocean,
                loads[0].open_seq,
                DemMosaicGeocellComplete::NotFound
            )
            .is_some()
        );

        dm.update_visible_geocells(VisibleGeocellQuery::Geocells {
            coords: vec![g_fail],
            tier: crate::layers::dem_mosaic::DemMosaicLodTier::Detailed,
        });
        let loads = dm.take_geocells_to_load(true, shutdown, || {
            let s = seq;
            seq += 1;
            s
        });
        assert_eq!(loads.len(), 1);
        assert!(
            dm.complete_geocell_open(
                g_fail,
                loads[0].open_seq,
                DemMosaicGeocellComplete::Failed("503 upstream".to_owned()),
            )
            .is_some()
        );
        // Drain deactivated stream from g_open -> g_fail transition before testing frames.
        let _ = dm.take_deactivated_streams();
    } else {
        panic!("expected DemMosaic layer");
    }

    let mut gpu_cache = GpuTileCache::new(budget.gpu_tile_cache_bytes);
    let mut carriers = std::collections::HashSet::new();
    let run_frame = |mgr: &mut OverlayManager,
                     gpu_cache: &mut GpuTileCache,
                     carriers: &mut std::collections::HashSet<veldmap_core::tile::TileKey>,
                     lat: f64,
                     lon: f64| {
        let cam = Camera::at(lat, lon, 5_000.0);
        let total_w = mgr.total_appetite_weight_bytes().max(1);
        let _ = mgr.build_and_schedule(&mut OverlayFrameCtx {
            camera: &cam,
            width_px: 1024,
            height_px: 1024,
            gpu_cache,
            pending,
            total_appetite_weight: total_w,
            carrier_keys: carriers,
        });
    };

    // 1. Frame at [g_fail] (len=1): failed_geocells == 1, last_error is Some.
    run_frame(mgr, &mut gpu_cache, &mut carriers, 10.5, 10.5);
    let s_fail_1 = mgr.layer_summaries_arc();
    match &s_fail_1[0].kind {
        LayerSummaryKind::DemMosaic(dm) => {
            assert_eq!(dm.visible_geocells, 1);
            assert_eq!(dm.failed_geocells, 1);
            assert!(dm.last_error.is_some());
        }
        other => panic!("expected DemMosaic summary, got {other:?}"),
    }

    // 2. Idle frame at [g_fail]: zero false-positive overlay_rev bump & cache hit.
    let rev_fail = mgr.overlay_rev;
    run_frame(mgr, &mut gpu_cache, &mut carriers, 10.5, 10.5);
    assert_eq!(
        mgr.overlay_rev, rev_fail,
        "idle DemMosaic frame must not bump overlay_rev"
    );
    let s_fail_2 = mgr.layer_summaries_arc();
    assert!(
        Arc::ptr_eq(&s_fail_1, &s_fail_2),
        "idle DemMosaic frame must hit layer_summaries_arc cache"
    );

    // 3. Same-length pan [g_fail] -> [g_ocean] (len=1 -> len=1, zero spawn/deactivated streams):
    //    `failed_geocells` is pruned and `last_error` clears, so cache MUST invalidate.
    run_frame(mgr, &mut gpu_cache, &mut carriers, 20.5, 10.5);
    assert!(
        mgr.overlay_rev > rev_fail,
        "same-length visible_geocells pan must bump overlay_rev"
    );
    let s_ocean_1 = mgr.layer_summaries_arc();
    assert!(
        !Arc::ptr_eq(&s_fail_2, &s_ocean_1),
        "panning from failed geocell to ocean geocell must invalidate layer_summaries_arc"
    );
    match &s_ocean_1[0].kind {
        LayerSummaryKind::DemMosaic(dm) => {
            assert_eq!(dm.visible_geocells, 1);
            assert_eq!(dm.failed_geocells, 0);
            assert!(dm.last_error.is_none());
        }
        other => panic!("expected DemMosaic summary, got {other:?}"),
    }
    let default_gsd = s_ocean_1[0].source_pixel_size_m;

    // 4. Idle frame at [g_ocean] hits cache without bumping overlay_rev.
    let rev_ocean = mgr.overlay_rev;
    run_frame(mgr, &mut gpu_cache, &mut carriers, 20.5, 10.5);
    assert_eq!(mgr.overlay_rev, rev_ocean);
    let s_ocean_2 = mgr.layer_summaries_arc();
    assert!(Arc::ptr_eq(&s_ocean_1, &s_ocean_2));

    // 5. Same-length pan [g_ocean] -> [g_open] (len=1 -> len=1, zero spawn/deactivated streams):
    //    `source_pixel_size_m` and `active_stream_count` change, so overlay_rev MUST bump and
    //    `layer_summaries_arc()` MUST invalidate.
    run_frame(mgr, &mut gpu_cache, &mut carriers, 60.5, 10.5);
    assert!(
        mgr.overlay_rev > rev_ocean,
        "same-length pan to open geocell must bump overlay_rev"
    );
    let s_open_1 = mgr.layer_summaries_arc();
    assert!(
        !Arc::ptr_eq(&s_ocean_2, &s_open_1),
        "panning from ocean geocell to open geocell must invalidate layer_summaries_arc"
    );
    assert_ne!(
        s_open_1[0].source_pixel_size_m, default_gsd,
        "60N geocell source_pixel_size_m must reflect cos(60°) GSD"
    );

    // Wait briefly for the 17x17 geocell's single tile decode to finish so `flight_rev` settles,
    // then verify idle frames at [g_open] preserve overlay_rev and hit `Arc::ptr_eq`.
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    while mgr.layer_summaries_arc()[0].in_flight > 0 && Instant::now() < settle_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let rev_open = mgr.overlay_rev;
    run_frame(mgr, &mut gpu_cache, &mut carriers, 60.5, 10.5);
    assert_eq!(
        mgr.overlay_rev, rev_open,
        "idle DemMosaic frame with open geocell must not bump overlay_rev"
    );
    let s_open_idle_1 = mgr.layer_summaries_arc();
    let s_open_idle_2 = mgr.layer_summaries_arc();
    assert!(Arc::ptr_eq(&s_open_idle_1, &s_open_idle_2));
}

#[test]
fn catalog_mosaic_cursor_and_click_inspect_resolve_cloud_hole_fallback_provenance_and_intra_layer_swipe()
 {
    use crate::layers::{
        CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicOpenRequest,
        CursorEpochSide, CursorSwipeFilter, OverlayEdit, SceneProvenance,
    };
    use veldmap_core::clock::{SceneClock, SceneEpochComparison, UtcDate};
    use veldmap_core::geo::{Frame, GeoPoint, Projection};
    use veldmap_raster::test_support::{write_tiled_f32_geotiff, write_tiled_scl_u8_geotiff};

    let mut h = OverlayTestHarness::offline("catalog-mosaic-provenance");

    // Write 16x16 UTM 37N GeoTIFFs (10 m spacing, matching write_tiled_f32_geotiff's origin):
    // - Scene 1 (underneath, Epoch B fallback): NIR=0.75, Red=0.25 -> NDVI = +0.5, clear.
    // - Scene 2 (topmost, Epoch B primary): NIR=0.25, Red=0.75 -> NDVI = -0.5,
    //   SCL=9 (Cloud High) on left half (x < 8), SCL=4 (Vegetation) on right half (x >= 8).
    // - Scene A (Epoch A for intra-layer swipe): NIR=0.90, Red=0.10 -> NDVI = +0.8, clear.
    let s1_nir = h.path("s1_nir.tif");
    let s1_red = h.path("s1_red.tif");
    let s2_nir = h.path("s2_nir.tif");
    let s2_red = h.path("s2_red.tif");
    let s2_scl = h.path("s2_scl.tif");
    let sa_nir = h.path("sa_nir.tif");
    let sa_red = h.path("sa_red.tif");
    let mgr = &mut h.overlays;

    write_tiled_f32_geotiff(&s1_nir, 16, 16, 16, 10.0, None, None, |_, _| 0.75).expect("s1_nir");
    write_tiled_f32_geotiff(&s1_red, 16, 16, 16, 10.0, None, None, |_, _| 0.25).expect("s1_red");
    write_tiled_f32_geotiff(&s2_nir, 16, 16, 16, 10.0, None, None, |_, _| 0.25).expect("s2_nir");
    write_tiled_f32_geotiff(&s2_red, 16, 16, 16, 10.0, None, None, |_, _| 0.75).expect("s2_red");
    write_tiled_scl_u8_geotiff(&s2_scl, 16, 16, 16, 10.0, |x, _| if x < 8 { 9 } else { 4 })
        .expect("s2_scl");
    write_tiled_f32_geotiff(&sa_nir, 16, 16, 16, 10.0, None, None, |_, _| 0.90).expect("sa_nir");
    write_tiled_f32_geotiff(&sa_red, 16, 16, 16, 10.0, None, None, |_, _| 0.10).expect("sa_red");

    let date_a = UtcDate::new(2025, 6, 15).expect("date_a");
    let date_b = UtcDate::new(2025, 7, 15).expect("date_b");
    let mut clock = SceneClock::from_utc_date(date_b);
    clock.pin_comparison(SceneEpochComparison::from_dates(date_a, date_b));

    let (layer_id, _) = mgr
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 Live NDVI".to_owned(),
                lens: CatalogMosaicLens::analytical("ndvi"),
                qa_mask_enabled: true,
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open catalog mosaic");
    let _ = mgr.edit_layer(
        layer_id,
        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
            CatalogMosaicCompareMode::EpochSwipe,
        )),
    );

    // Seed back-to-front: Scene 1 first (underneath), Scene 2 second (topmost).
    mgr.seed_test_catalog_mosaic_bandset_scene(
        layer_id,
        false,
        SceneProvenance {
            scene_id: "S2A_37TCN_20250710".to_owned(),
            acquisition_utc: Some("2025-07-10T10:15:00Z".to_owned()),
            date_label: "2025-07-10".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(2.0),
        },
        &[("NIR", &s1_nir), ("Red", &s1_red)],
        None,
    );
    mgr.seed_test_catalog_mosaic_bandset_scene(
        layer_id,
        false,
        SceneProvenance {
            scene_id: "S2B_37TCN_20250715".to_owned(),
            acquisition_utc: Some("2025-07-15T10:20:30Z".to_owned()),
            date_label: "2025-07-15".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(40.0),
        },
        &[("NIR", &s2_nir), ("Red", &s2_red)],
        Some(&s2_scl),
    );
    mgr.seed_test_catalog_mosaic_bandset_scene(
        layer_id,
        true,
        SceneProvenance {
            scene_id: "S2A_37TCN_20250615".to_owned(),
            acquisition_utc: Some("2025-06-15T10:10:00Z".to_owned()),
            date_label: "2025-06-15".to_owned(),
            mgrs_tile: Some("37TCN".to_owned()),
            cloud_cover: Some(0.0),
        },
        &[("NIR", &sa_nir), ("Red", &sa_red)],
        None,
    );

    let frame = Frame::from_pixel_affine(
        Projection::from_epsg(32637).expect("utm37"),
        [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_250_000.0],
        16,
        16,
    )
    .expect("frame");
    let (left_lat, left_lon) = frame.geodetic(0.25, 0.5);
    let (right_lat, right_lon) = frame.geodetic(0.75, 0.5);

    let poll_cursor = |mgr: &OverlayManager,
                       lat: f64,
                       lon: f64,
                       filter: Option<CursorSwipeFilter>|
     -> CursorReadout {
        let _ = mgr.query_cursor_readout(lat, lon, filter);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(r) = mgr.query_cursor_readout(lat, lon, filter)
                && r.value != CursorReadoutValue::Pending
            {
                return r;
            }
            assert!(Instant::now() < deadline, "cursor probe timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    // 1. Right half (clear on Scene 2): Scene 2 wins with NDVI = -0.5 and exact provenance.
    let r_right = poll_cursor(mgr, right_lat, right_lon, None);
    match &r_right.value {
        CursorReadoutValue::BandMath(bm) => {
            assert!(!bm.qa_masked);
            assert!((bm.computed.expect("ndvi") - (-0.5)).abs() < 1e-4);
        }
        other => panic!("expected BandMath readout on right half, got {other:?}"),
    }
    let prov_r = r_right.provenance.as_ref().expect("right provenance");
    assert_eq!(prov_r.scene_id, "S2B_37TCN_20250715");
    assert_eq!(
        prov_r.acquisition_utc.as_deref(),
        Some("2025-07-15T10:20:30Z")
    );

    // 2. Left half (SCL=9 cloud on Scene 2): falls through to Scene 1 (+0.5) with Scene 1 provenance!
    let r_left = poll_cursor(mgr, left_lat, left_lon, None);
    match &r_left.value {
        CursorReadoutValue::BandMath(bm) => {
            assert!(!bm.qa_masked);
            assert!((bm.computed.expect("ndvi") - 0.5).abs() < 1e-4);
        }
        other => panic!("expected BandMath fallback readout on left half, got {other:?}"),
    }
    let prov_l = r_left.provenance.as_ref().expect("left provenance");
    assert_eq!(prov_l.scene_id, "S2A_37TCN_20250710");
    assert_eq!(
        prov_l.acquisition_utc.as_deref(),
        Some("2025-07-10T10:15:00Z")
    );

    // 3. Per-side intra-layer swipe probing on the exact same coordinate:
    //    EpochA filter returns Scene A (+0.8), EpochB filter returns Scene 2 (-0.5).
    let r_swipe_a = poll_cursor(
        mgr,
        right_lat,
        right_lon,
        Some(CursorSwipeFilter::IntraLayerEpoch {
            layer_id,
            side: CursorEpochSide::EpochA,
        }),
    );
    match &r_swipe_a.value {
        CursorReadoutValue::BandMath(bm) => {
            assert!((bm.computed.expect("epoch a ndvi") - 0.8).abs() < 1e-4);
        }
        other => panic!("expected Epoch A BandMath readout, got {other:?}"),
    }
    assert_eq!(
        r_swipe_a.provenance.as_ref().map(|p| p.scene_id.as_str()),
        Some("S2A_37TCN_20250615")
    );

    // 4. Click-to-Inspect at left half also resolves Scene 1 provenance via cloud-hole fallback.
    mgr.start_click_inspect(GeoPoint::new(left_lat, left_lon), None);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = mgr.poll_io_events();
        if let Some(entry) = mgr.click_inspect_entries().first()
            && entry.readout.value != CursorReadoutValue::Pending
        {
            assert_eq!(
                entry
                    .readout
                    .provenance
                    .as_ref()
                    .map(|p| p.scene_id.as_str()),
                Some("S2A_37TCN_20250710")
            );
            break;
        }
        assert!(Instant::now() < deadline, "click inspect timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn exit_epoch_swipe_if_active_resets_only_epoch_swipe_and_preserves_diff_and_crossfade() {
    use std::path::PathBuf;

    use veldmap_core::clock::{SceneClock, SceneEpochComparison, UtcDate};
    use veldmap_raster::test_support::write_tiled_f32_geotiff;

    use crate::layers::{
        CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicOpenRequest,
        LayerSummaryKind, OverlayEdit, TimelineCompareMode, TimelineEdit, TimelineEpochLoadState,
        TimelineEpochSourceSpec, TimelineEpochSpec, TimelineOpenRequest,
    };

    let mut h = OverlayTestHarness::offline("exit-epoch-swipe-guard");
    let rgb_a = h.path("rgb_a.tif");
    let rgb_b = h.path("rgb_b.tif");
    write_tiled_geotiff_cog(&rgb_a, 64, 64, [20, 40, 60]).expect("write rgb_a");
    write_tiled_geotiff_cog(&rgb_b, 64, 64, [80, 100, 120]).expect("write rgb_b");

    let f32_a = h.path("f32_a.tif");
    let f32_b = h.path("f32_b.tif");
    write_tiled_f32_geotiff(&f32_a, 16, 16, 16, 10.0, None, None, |_, _| 0.25).expect("f32_a");
    write_tiled_f32_geotiff(&f32_b, 16, 16, 16, 10.0, None, None, |_, _| 0.75).expect("f32_b");

    let mgr = &mut h.overlays;

    let mk_ep = |date: &str, path: PathBuf| TimelineEpochSpec {
        label: date.to_owned(),
        date_label: date.to_owned(),
        sort_key: format!("0:{date}"),
        cloud_cover: None,
        source: TimelineEpochSourceSpec::LocalSingle {
            path,
            crs_override: None,
        },
    };
    let open_tl = |mgr: &mut OverlayManager, title: &str, a: PathBuf, b: PathBuf| {
        let (id, _) = mgr
            .open_timeline(TimelineOpenRequest {
                title: title.to_owned(),
                epochs: vec![mk_ep("2025-06-01", a), mk_ep("2025-07-01", b)],
                recipe_id: None,
                qa_schema: None,
                band_math_style: None,
                single_style: None,
                visible: true,
                opacity: 1.0,
                active_idx: Some(1),
                compare: None,
                max_cloud_cover: None,
                diff_colormap: None,
                diff_invert_colormap: false,
                diff_stretch_min: None,
                diff_stretch_max: None,
                fly_to: false,
            })
            .expect("open timeline");
        id
    };

    let tl_rgb = open_tl(mgr, "RGB Timeline", rgb_a, rgb_b);
    let tl_f32 = open_tl(mgr, "Scalar Timeline", f32_a, f32_b);

    // Wait for both timelines' epochs to become Ready so CrossFade / ScalarDiff
    // capability checks resolve cleanly.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = mgr.poll_io_events();
        let ready = mgr.layer_summaries().iter().all(|s| match &s.kind {
            LayerSummaryKind::Timeline(tl) => tl
                .epochs
                .iter()
                .all(|e| e.load_state == TimelineEpochLoadState::Ready),
            _ => true,
        });
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "timed out opening timelines");
        std::thread::sleep(Duration::from_millis(5));
    }

    let tl_compare = |mgr: &OverlayManager, id| -> TimelineCompareMode {
        mgr.layer_summaries()
            .into_iter()
            .find(|s| s.id == id)
            .and_then(|s| match s.kind {
                LayerSummaryKind::Timeline(tl) => Some(tl.compare),
                _ => None,
            })
            .expect("timeline summary")
    };

    // 1. Timeline: EpochSwipe -> Single when exiting swipe.
    let m = mgr.edit_layer(
        tl_rgb,
        OverlayEdit::Timeline(TimelineEdit::SetCompareMode(
            TimelineCompareMode::EpochSwipe { ref_idx: 0 },
        )),
    );
    assert!(m.changed);
    let exit_rgb = mgr.exit_epoch_swipe_if_active(tl_rgb);
    assert!(exit_rgb.changed && exit_rgb.topology_changed);
    assert_eq!(tl_compare(mgr, tl_rgb), TimelineCompareMode::Single);
    assert!(!mgr.exit_epoch_swipe_if_active(tl_rgb).changed);

    // 2. Timeline: CrossFade and ScalarDiff MUST stay untouched.
    let cf_mode = TimelineCompareMode::CrossFade {
        ref_idx: 0,
        blend_t: 0.4,
    };
    assert!(
        mgr.edit_layer(
            tl_rgb,
            OverlayEdit::Timeline(TimelineEdit::SetCompareMode(cf_mode)),
        )
        .changed
    );
    assert!(!mgr.exit_epoch_swipe_if_active(tl_rgb).changed);
    assert_eq!(tl_compare(mgr, tl_rgb), cf_mode);

    let diff_mode = TimelineCompareMode::ScalarDiff { ref_idx: 0 };
    assert!(
        mgr.edit_layer(
            tl_f32,
            OverlayEdit::Timeline(TimelineEdit::SetCompareMode(diff_mode)),
        )
        .changed
    );
    assert!(!mgr.exit_epoch_swipe_if_active(tl_f32).changed);
    assert_eq!(tl_compare(mgr, tl_f32), diff_mode);

    // 3. CatalogMosaic: EpochSwipe -> Single, while ScalarDiff and CrossFade stay untouched.
    let date_a = UtcDate::new(2025, 6, 15).expect("date_a");
    let date_b = UtcDate::new(2025, 7, 15).expect("date_b");
    let mut clock = SceneClock::from_utc_date(date_b);
    clock.pin_comparison(SceneEpochComparison::from_dates(date_a, date_b));

    let (cm_ndvi, _) = mgr
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 NDVI".to_owned(),
                lens: CatalogMosaicLens::analytical("ndvi"),
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open ndvi mosaic");
    let (cm_rgb, _) = mgr
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                title: "S2 RGB".to_owned(),
                lens: CatalogMosaicLens::TrueColor,
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open rgb mosaic");

    let cm_compare = |mgr: &OverlayManager, id| -> CatalogMosaicCompareMode {
        mgr.layer_summaries()
            .into_iter()
            .find(|s| s.id == id)
            .and_then(|s| match s.kind {
                LayerSummaryKind::CatalogMosaic(cm) => Some(cm.compare),
                _ => None,
            })
            .expect("catalog mosaic summary")
    };

    assert!(
        mgr.edit_layer(
            cm_ndvi,
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
                CatalogMosaicCompareMode::EpochSwipe,
            )),
        )
        .changed
    );
    let exit_cm = mgr.exit_epoch_swipe_if_active(cm_ndvi);
    assert!(exit_cm.changed && exit_cm.topology_changed);
    assert_eq!(cm_compare(mgr, cm_ndvi), CatalogMosaicCompareMode::Single);
    assert!(!mgr.exit_epoch_swipe_if_active(cm_ndvi).changed);

    assert!(
        mgr.edit_layer(
            cm_ndvi,
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
                CatalogMosaicCompareMode::ScalarDiff,
            )),
        )
        .changed
    );
    assert!(!mgr.exit_epoch_swipe_if_active(cm_ndvi).changed);
    assert_eq!(
        cm_compare(mgr, cm_ndvi),
        CatalogMosaicCompareMode::ScalarDiff
    );

    let cm_cf = CatalogMosaicCompareMode::CrossFade { blend_t: 0.6 };
    assert!(
        mgr.edit_layer(
            cm_rgb,
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(cm_cf)),
        )
        .changed
    );
    assert!(!mgr.exit_epoch_swipe_if_active(cm_rgb).changed);
    assert_eq!(cm_compare(mgr, cm_rgb), cm_cf);
}

#[test]
fn overlay_manager_timeline_date_bounds_includes_catalog_mosaic_discovered_ticks() {
    use veldmap_core::clock::{SceneClock, UtcDate};
    use veldmap_net::{CatalogTickItem, CatalogTickPage, YearMonth};

    use super::super::layer::LayerKind;
    use super::super::{CatalogMosaicLens, CatalogMosaicOpenRequest, CatalogStreamKind};

    let mut h = OverlayTestHarness::offline("catalog-mosaic-date-bounds");
    let mgr = &mut h.overlays;

    assert_eq!(mgr.timeline_date_bounds(), None);

    let clock = SceneClock::from_utc_date(UtcDate::new(2025, 7, 15).expect("date"));
    let (cm_id, _) = mgr
        .open_catalog_mosaic(
            CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::analytical("ndvi"),
                ..CatalogMosaicOpenRequest::default()
            },
            clock,
        )
        .expect("open catalog mosaic");

    let july = YearMonth::new(2025, 7).expect("july");
    if let Some(layer) = mgr.stack.get_mut(cm_id)
        && let LayerKind::CatalogMosaic(cm) = layer.kind_mut()
    {
        cm.set_test_viewport_state(
            vec!["32TLS".to_owned()],
            CatalogStreamKind::BandMath("ndvi".to_owned()),
        );
        let _ = cm.on_discover_complete(
            "32TLS".to_owned(),
            july,
            Ok(Arc::new(CatalogTickPage {
                items: vec![
                    CatalogTickItem {
                        id: "S2_A".to_owned(),
                        collection: Some("sentinel-2-l2a".to_owned()),
                        datetime: Some("2025-07-02T10:00:00Z".to_owned()),
                        cloud_cover: Some(6.0),
                        nodata_percentage: None,
                        snow_ice_percentage: None,
                        thin_cirrus_percentage: None,
                        cloud_shadow_percentage: None,
                        platform: None,
                        mgrs_tile: Some("32TLS".to_owned()),
                        processing_level: None,
                        bbox: None,
                    },
                    CatalogTickItem {
                        id: "S2_B".to_owned(),
                        collection: Some("sentinel-2-l2a".to_owned()),
                        datetime: Some("2025-07-28T10:00:00Z".to_owned()),
                        cloud_cover: Some(12.0),
                        nodata_percentage: None,
                        snow_ice_percentage: None,
                        thin_cirrus_percentage: None,
                        cloud_shadow_percentage: None,
                        platform: None,
                        mgrs_tile: Some("32TLS".to_owned()),
                        processing_level: None,
                        bbox: None,
                    },
                ],
                fetched_at_unix_secs: 0,
                is_stale: false,
            })),
        );
    }

    assert_eq!(
        mgr.timeline_date_bounds(),
        Some((
            UtcDate::new(2025, 7, 2).expect("lo"),
            UtcDate::new(2025, 7, 28).expect("hi"),
        ))
    );
}

#[test]
fn pointwise_tile_403_refreshes_stac_url_once_and_updates_live_transport() {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;

    use veldmap_core::geo::Camera;
    use veldmap_net::StacAuth;
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;

    use crate::layers::{
        RemoteCogRequest, RemoteCogSourceSpec, RemoteLayerKind, StacCogAuthMode,
        StacItemRefreshPolicy,
    };

    // 1024x1024 F32 tiled COG (~4 MiB) guarantees tile payloads lie well beyond
    // the 256 KiB open-time head probe so pointwise streaming must issue Range GETs.
    let cog_bytes = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 1024, 256, |lat, lon| {
            ((lat - 47.0) * 100.0 + (lon - 10.0) * 10.0) as f32
        })
        .expect("build 1024x1024 tiled COG"),
    );

    let token_expired = Arc::new(AtomicBool::new(false));
    let expired_hits = Arc::new(AtomicUsize::new(0));
    let item_get_count = Arc::new(AtomicUsize::new(0));
    let fresh_hits = Arc::new(AtomicUsize::new(0));

    let cog_srv = Arc::clone(&cog_bytes);
    let expired_srv = Arc::clone(&token_expired);
    let expired_hits_srv = Arc::clone(&expired_hits);
    let item_hits_srv = Arc::clone(&item_get_count);
    let fresh_hits_srv = Arc::clone(&fresh_hits);

    let srv = MockHttpServer::start_sync(move |req, stop| {
        if req.path() == "/stac/items/LIVE_COG_1" {
            item_hits_srv.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(25));
            if stop.is_cancelled() {
                return None;
            }
            let base = req.base_url();
            let json = format!(
                r#"{{
                    "type": "Feature",
                    "id": "LIVE_COG_1",
                    "properties": {{"datetime": "2026-07-01T10:00:00Z"}},
                    "assets": {{
                        "data": {{"href": "{base}/cogs/dem.tif?sig=fresh_v2"}}
                    }}
                }}"#
            );
            Some(MockHttpResponse::geo_json(json))
        } else if req.query().is_some_and(|q| q.contains("sig=fresh_v2")) {
            fresh_hits_srv.fetch_add(1, Ordering::SeqCst);
            Some(serve_byte_range(
                &cog_srv,
                req.header("range"),
                Some("\"live-cog-v1\""),
            ))
        } else if req.query().is_some_and(|q| q.contains("sig=initial_v1")) {
            if expired_srv.load(Ordering::Acquire) {
                expired_hits_srv.fetch_add(1, Ordering::SeqCst);
                Some(MockHttpResponse::forbidden(b"sas token expired".to_vec()))
            } else {
                Some(serve_byte_range(
                    &cog_srv,
                    req.header("range"),
                    Some("\"live-cog-v1\""),
                ))
            }
        } else {
            Some(MockHttpResponse::not_found())
        }
    });

    let addr = srv.addr();
    let mut h = OverlayTestHarness::with_net("pointwise-403-refresh");
    let item_href = format!("http://{addr}/stac/items/LIVE_COG_1");
    let initial_url = format!("http://{addr}/cogs/dem.tif?sig=initial_v1");

    h.overlays
        .begin_open_remote_cog(RemoteCogRequest {
            remote: RemoteCogSourceSpec {
                url: initial_url,
                auth_mode: StacCogAuthMode::None,
                extra_headers: Vec::new(),
                external_bands: Vec::new(),
                stac_item_href: Some(item_href),
                asset_key: Some("data".to_owned()),
                refresh_policy: Some(StacItemRefreshPolicy {
                    item_auth: StacAuth::None,
                    asset_auth_origin: None,
                    asset_headers: Vec::new(),
                }),
            },
            title: "Live Refresh COG".to_owned(),
            visible: true,
            opacity: 1.0,
            style: None,
            local_lens: None,
            fly_to: false,
            restore_id: None,
        })
        .expect("queue remote COG open");

    let layer_id = match wait_for_io_event(&mut h.overlays) {
        OverlayIoEvent::RemoteOpened {
            id,
            kind: RemoteLayerKind::SingleCog,
            ..
        } => id,
        other => panic!("expected RemoteOpened SingleCog, got {other:?}"),
    };
    assert_eq!(
        item_get_count.load(Ordering::SeqCst),
        0,
        "initial open with valid token must not hit STAC item refresh"
    );

    // Expire the initial presigned URL mid-session before streaming tiles.
    token_expired.store(true, Ordering::Release);

    let cam = Camera::at(47.5, 10.5, 15_000.0);
    let mut gpu_cache = GpuTileCache::new(64 * 1024 * 1024);
    let mut carriers = HashSet::new();
    let total_w = h.overlays.total_appetite_weight_bytes().max(1);
    let _ = h.overlays.build_and_schedule(&mut OverlayFrameCtx {
        camera: &cam,
        width_px: 1024,
        height_px: 1024,
        gpu_cache: &mut gpu_cache,
        pending: &h.pending,
        total_appetite_weight: total_w,
        carrier_keys: &mut carriers,
    });

    // Wait for pointwise tile(s) to recover from 403 via STAC refresh and land
    // in PendingUploads.
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.pending.queued_bytes() == 0 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pointwise tile after mid-session 403 STAC refresh"
        );
        if h.overlays.take_reschedule_needed() {
            let _ = h.overlays.build_and_schedule(&mut OverlayFrameCtx {
                camera: &cam,
                width_px: 1024,
                height_px: 1024,
                gpu_cache: &mut gpu_cache,
                pending: &h.pending,
                total_appetite_weight: total_w,
                carrier_keys: &mut carriers,
            });
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(
        expired_hits.load(Ordering::SeqCst) >= 1,
        "expired presigned URL must have returned 403 during pointwise prefetch"
    );
    assert_eq!(
        item_get_count.load(Ordering::SeqCst),
        1,
        "STAC item refresh must coalesce to a single HTTP GET"
    );
    assert!(
        fresh_hits.load(Ordering::SeqCst) >= 1,
        "refreshed presigned URL must serve pointwise tile ranges"
    );

    // Verify shared LiveRemoteHandle updated in place so subsequent tiles
    // immediately use fresh_v2 without hitting expired_v1 or re-fetching STAC.
    let asset = h
        .overlays
        .stack
        .get(layer_id)
        .expect("layer")
        .single_asset()
        .expect("single asset");
    let source_id = asset.source_id();
    let live_gen = asset
        .live_remote()
        .expect("live remote handle")
        .snapshot()
        .generation;
    assert_eq!(
        live_gen, 1,
        "LiveRemoteHandle generation must advance to 1 after refresh"
    );

    // Clear queued uploads for this source, then force a fresh tile schedule
    // and assert zero additional expired hits and zero extra STAC refreshes.
    std::thread::sleep(Duration::from_millis(50));
    h.pending.clear_source(source_id);
    let expired_after_refresh = expired_hits.load(Ordering::SeqCst);
    let _ = h.overlays.build_and_schedule(&mut OverlayFrameCtx {
        camera: &cam,
        width_px: 1024,
        height_px: 1024,
        gpu_cache: &mut gpu_cache,
        pending: &h.pending,
        total_appetite_weight: total_w,
        carrier_keys: &mut carriers,
    });
    let second_deadline = Instant::now() + Duration::from_secs(5);
    while h.pending.queued_bytes() == 0 {
        assert!(
            Instant::now() < second_deadline,
            "timed out waiting for second-wave tile on refreshed LiveRemoteHandle"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        expired_hits.load(Ordering::SeqCst),
        expired_after_refresh,
        "subsequent tiles must use refreshed transport directly without hitting expired URL"
    );
    assert_eq!(
        item_get_count.load(Ordering::SeqCst),
        1,
        "subsequent tiles must not trigger additional STAC item refreshes"
    );

    drop(h);
    drop(srv);
}

#[test]
fn live_remote_403_refresh_rejects_mismatched_etag_without_swapping_transport() {
    use veldmap_net::StacAuth;
    use veldmap_net::test_support::{MockHttpResponse, MockHttpServer, serve_byte_range};
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;

    use crate::layers::live_remote::LiveRefreshError;
    use crate::layers::{
        RemoteCogRequest, RemoteCogSourceSpec, RemoteLayerKind, StacCogAuthMode,
        StacItemRefreshPolicy,
    };

    let cog_bytes = Arc::new(
        build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 128, 64, |lat, lon| {
            ((lat - 47.0) * 100.0 + (lon - 10.0) * 10.0) as f32
        })
        .expect("build 128x128 tiled COG"),
    );

    let cog_srv = Arc::clone(&cog_bytes);
    let srv = MockHttpServer::start_sync(move |req, _stop| {
        if req.path() == "/stac/items/MISMATCH_COG" {
            let base = req.base_url();
            let json = format!(
                r#"{{
                    "type": "Feature",
                    "id": "MISMATCH_COG",
                    "properties": {{"datetime": "2026-07-01T10:00:00Z"}},
                    "assets": {{
                        "data": {{"href": "{base}/cogs/dem.tif?sig=fresh_v2"}}
                    }}
                }}"#
            );
            Some(MockHttpResponse::geo_json(json))
        } else if req.query().is_some_and(|q| q.contains("sig=fresh_v2")) {
            // Serve a different strong ETag so fingerprint identity diverges.
            Some(serve_byte_range(
                &cog_srv,
                req.header("range"),
                Some("\"etag-mutated-v2\""),
            ))
        } else if req.query().is_some_and(|q| q.contains("sig=initial_v1")) {
            Some(serve_byte_range(
                &cog_srv,
                req.header("range"),
                Some("\"etag-original-v1\""),
            ))
        } else {
            Some(MockHttpResponse::not_found())
        }
    });

    let addr = srv.addr();
    let mut h = OverlayTestHarness::with_net("live-refresh-etag-mismatch");
    h.overlays
        .begin_open_remote_cog(RemoteCogRequest {
            remote: RemoteCogSourceSpec {
                url: format!("http://{addr}/cogs/dem.tif?sig=initial_v1"),
                auth_mode: StacCogAuthMode::None,
                extra_headers: Vec::new(),
                external_bands: Vec::new(),
                stac_item_href: Some(format!("http://{addr}/stac/items/MISMATCH_COG")),
                asset_key: Some("data".to_owned()),
                refresh_policy: Some(StacItemRefreshPolicy {
                    item_auth: StacAuth::None,
                    asset_auth_origin: None,
                    asset_headers: Vec::new(),
                }),
            },
            title: "Mismatch COG".to_owned(),
            visible: true,
            opacity: 1.0,
            style: None,
            local_lens: None,
            fly_to: false,
            restore_id: None,
        })
        .expect("queue remote COG open");

    let layer_id = match wait_for_io_event(&mut h.overlays) {
        OverlayIoEvent::RemoteOpened {
            id,
            kind: RemoteLayerKind::SingleCog,
            ..
        } => id,
        other => panic!("expected RemoteOpened SingleCog, got {other:?}"),
    };

    let live = h
        .overlays
        .stack
        .get(layer_id)
        .expect("layer")
        .single_asset()
        .expect("single asset")
        .live_remote()
        .expect("live remote handle");
    let net = h.overlays.runtime.net().expect("online net");
    let rt = Arc::clone(&h.overlays.runtime);
    let cancel = h.shutdown.child_token();

    match net
        .handle()
        .block_on(live.refresh_after_auth_failure(0, &net, &rt, &cancel))
    {
        Err(LiveRefreshError::Failed(msg)) => {
            assert!(
                msg.contains("changed identity or layout"),
                "expected identity/layout mismatch error, got: {msg}"
            );
        }
        Err(other) => panic!("expected LiveRefreshError::Failed, got {other:?}"),
        Ok(t) => panic!(
            "refreshed COG with different strong ETag must be rejected, got generation {}",
            t.generation
        ),
    }
    assert_eq!(
        live.snapshot().generation,
        0,
        "rejected refresh must not advance LiveRemoteHandle generation"
    );

    drop(h);
    drop(srv);
}

#[test]
fn shared_remote_band_pool_reuses_b04_and_scl_across_true_color_to_ndvi_with_zero_reopens() {
    use std::sync::atomic::AtomicUsize;

    use veldmap_core::domain::QaMaskSchema;
    use veldmap_core::tile::BandKey;

    use crate::layers::{
        BandMathAssetOpenSpec, RemoteBandMathRequest, RemoteLayerKind, StacCogAuthMode,
    };

    let tmp = TestTempDir::new("band-pool-reuse");
    let make_cog_bytes = |name: &str, rgb: [u8; 3]| -> Arc<[u8]> {
        let p = tmp.path().join(name);
        write_tiled_geotiff_cog(&p, 512, 512, rgb).expect("write cog");
        Arc::from(std::fs::read(&p).expect("read cog"))
    };
    let b04_bytes = make_cog_bytes("B04.tif", [180, 180, 180]);
    let b03_bytes = make_cog_bytes("B03.tif", [120, 120, 120]);
    let b02_bytes = make_cog_bytes("B02.tif", [90, 90, 90]);
    let b08_bytes = make_cog_bytes("B08.tif", [220, 220, 220]);
    let scl_bytes = make_cog_bytes("SCL.tif", [4, 4, 4]);

    let hits_b04 = Arc::new(AtomicUsize::new(0));
    let hits_b03 = Arc::new(AtomicUsize::new(0));
    let hits_b02 = Arc::new(AtomicUsize::new(0));
    let hits_b08 = Arc::new(AtomicUsize::new(0));
    let hits_scl = Arc::new(AtomicUsize::new(0));

    let c04 = Arc::clone(&hits_b04);
    let c03 = Arc::clone(&hits_b03);
    let c02 = Arc::clone(&hits_b02);
    let c08 = Arc::clone(&hits_b08);
    let cscl = Arc::clone(&hits_scl);

    let srv = MockHttpServer::start_sync(move |req, _stop| {
        let (bytes, counter, etag) = match req.path() {
            "/B04.tif" => (&b04_bytes, &c04, "\"b04-v1\""),
            "/B03.tif" => (&b03_bytes, &c03, "\"b03-v1\""),
            "/B02.tif" => (&b02_bytes, &c02, "\"b02-v1\""),
            "/B08.tif" => (&b08_bytes, &c08, "\"b08-v1\""),
            "/SCL.tif" => (&scl_bytes, &cscl, "\"scl-v1\""),
            _ => return Some(MockHttpResponse::not_found()),
        };
        counter.fetch_add(1, Ordering::SeqCst);
        Some(serve_byte_range(bytes, req.header("range"), Some(etag)))
    });
    let addr = srv.addr();
    let band_spec = |label: &str, file: &str, key: &str| BandMathAssetOpenSpec::Remote {
        label: label.to_owned(),
        remote: RemoteCogSourceSpec {
            url: format!("http://{addr}/{file}"),
            auth_mode: StacCogAuthMode::None,
            extra_headers: Vec::new(),
            external_bands: Vec::new(),
            stac_item_href: None,
            asset_key: Some(key.to_owned()),
            refresh_policy: None,
        },
        band: BandKey::Index(0),
    };

    let mut h = OverlayTestHarness::with_net("band-pool-harness");

    // 1. Open True Color (B04, B03, B02, SCL).
    h.overlays
        .begin_open_remote_band_math(RemoteBandMathRequest {
            title: "S2 True Color".to_owned(),
            recipe_id: Some("true_color".to_owned()),
            qa_schema: Some(QaMaskSchema::sentinel2_scl()),
            bands: vec![
                band_spec("Red", "B04.tif", "red"),
                band_spec("Green", "B03.tif", "green"),
                band_spec("Blue", "B02.tif", "blue"),
            ],
            qa: Some(band_spec("SCL", "SCL.tif", "scl")),
            visible: true,
            opacity: 1.0,
            style: None,
            fly_to: false,
            restore_id: None,
        })
        .expect("queue true color");
    let tc_id = match wait_for_io_event(&mut h.overlays) {
        OverlayIoEvent::RemoteOpened {
            id,
            kind: RemoteLayerKind::BandMath,
            ..
        } => id,
        other => panic!("expected True Color RemoteOpened, got {other:?}"),
    };

    assert_eq!(h.overlays.remote_opener.band_pool_len(), 4);
    let b04_after_tc = hits_b04.load(Ordering::SeqCst);
    let b03_after_tc = hits_b03.load(Ordering::SeqCst);
    let b02_after_tc = hits_b02.load(Ordering::SeqCst);
    let scl_after_tc = hits_scl.load(Ordering::SeqCst);
    assert!(b04_after_tc > 0 && b03_after_tc > 0 && b02_after_tc > 0 && scl_after_tc > 0);
    assert_eq!(hits_b08.load(Ordering::SeqCst), 0);

    let (tc_b04_src, tc_scl_src) = match h.overlays.stack.get(tc_id).expect("tc layer").kind() {
        crate::layers::layer::LayerKind::BandMath(bm) => (
            bm.bands[0].as_asset().expect("b04 asset").source_id(),
            bm.qa.as_ref().expect("scl asset").source_id(),
        ),
        _ => panic!("expected BandMath"),
    };

    // 2. Switch to NDVI (B08, B04, SCL): B04 & SCL MUST hit the shared pool with ZERO HTTP requests!
    h.overlays
        .begin_open_remote_band_math(RemoteBandMathRequest {
            title: "S2 NDVI".to_owned(),
            recipe_id: Some("ndvi".to_owned()),
            qa_schema: Some(QaMaskSchema::sentinel2_scl()),
            bands: vec![
                band_spec("NIR", "B08.tif", "nir"),
                band_spec("Red", "B04.tif", "red"),
            ],
            qa: Some(band_spec("SCL", "SCL.tif", "scl")),
            visible: true,
            opacity: 1.0,
            style: None,
            fly_to: false,
            restore_id: None,
        })
        .expect("queue ndvi");
    let ndvi_id = match wait_for_io_event(&mut h.overlays) {
        OverlayIoEvent::RemoteOpened {
            id,
            kind: RemoteLayerKind::BandMath,
            ..
        } => id,
        other => panic!("expected NDVI RemoteOpened, got {other:?}"),
    };

    assert_eq!(
        hits_b04.load(Ordering::SeqCst),
        b04_after_tc,
        "B04 must be served from shared per-band pool with ZERO HTTP re-opens"
    );
    assert_eq!(
        hits_scl.load(Ordering::SeqCst),
        scl_after_tc,
        "SCL must be served from shared per-band pool with ZERO HTTP re-opens"
    );
    assert!(
        hits_b08.load(Ordering::SeqCst) > 0,
        "only missing B08 band should perform HTTP open"
    );
    assert_eq!(h.overlays.remote_opener.band_pool_len(), 5);

    let (ndvi_b04_src, ndvi_scl_src) =
        match h.overlays.stack.get(ndvi_id).expect("ndvi layer").kind() {
            crate::layers::layer::LayerKind::BandMath(bm) => (
                bm.bands[1].as_asset().expect("b04 asset").source_id(),
                bm.qa.as_ref().expect("scl asset").source_id(),
            ),
            _ => panic!("expected BandMath"),
        };
    assert_eq!(
        ndvi_b04_src, tc_b04_src,
        "reused B04 must preserve exact SourceId so warm GpuTileCache tiles remain valid"
    );
    assert_eq!(
        ndvi_scl_src, tc_scl_src,
        "reused SCL must preserve exact SourceId so warm GpuTileCache tiles remain valid"
    );

    // 3. Switching back to True Color incurs ZERO HTTP requests across all 4 bands!
    h.overlays
        .begin_open_remote_band_math(RemoteBandMathRequest {
            title: "S2 True Color 2".to_owned(),
            recipe_id: Some("true_color".to_owned()),
            qa_schema: Some(QaMaskSchema::sentinel2_scl()),
            bands: vec![
                band_spec("Red", "B04.tif", "red"),
                band_spec("Green", "B03.tif", "green"),
                band_spec("Blue", "B02.tif", "blue"),
            ],
            qa: Some(band_spec("SCL", "SCL.tif", "scl")),
            visible: true,
            opacity: 1.0,
            style: None,
            fly_to: false,
            restore_id: None,
        })
        .expect("queue second true color");
    let _ = wait_for_io_event(&mut h.overlays);
    assert_eq!(hits_b04.load(Ordering::SeqCst), b04_after_tc);
    assert_eq!(hits_b03.load(Ordering::SeqCst), b03_after_tc);
    assert_eq!(hits_b02.load(Ordering::SeqCst), b02_after_tc);
    assert_eq!(hits_scl.load(Ordering::SeqCst), scl_after_tc);

    // 4. Clearing the workspace drops all cached remote band handles.
    let _ = h.overlays.clear_all();
    assert_eq!(h.overlays.remote_opener.band_pool_len(), 0);

    drop(h);
    drop(srv);
}
