use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use veldmap_core::budget::MemoryBudget;
use veldmap_core::geo::Camera;
use veldmap_core::sync::CancelToken;
use veldmap_raster::test_support::write_tiled_geotiff_cog;
use veldmap_raster::{TwoLaneDecodePool, TwoLaneDecodePoolConfig};
use veldmap_storage::TileDiskCache;
use veldmap_storage::test_support::TestTempDir;

use crate::gpu_tiles::{GpuTileCache, PendingUploads};
use crate::layers::{
    CursorReadout, CursorReadoutValue, OpenOverlayRequest, OverlayFrameCtx, OverlayIoEvent,
    OverlayManager, OverlayManagerDeps, RemoteCogRequest, RemoteCogSourceSpec,
};

struct TestHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TestHttpServer {
    fn spawn<F>(handler: F) -> Self
    where
        F: Fn(&str, Option<&str>, SocketAddr, &mut TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http server");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let (path, range_hdr) = {
                            let mut reader = BufReader::new(&stream);
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).is_err() {
                                continue;
                            }
                            let path = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                            let mut range_hdr: Option<String> = None;
                            let mut line = String::new();
                            loop {
                                line.clear();
                                if reader.read_line(&mut line).unwrap_or(0) == 0
                                    || line == "\r\n"
                                    || line == "\n"
                                {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("range")
                                {
                                    range_hdr = Some(v.trim().to_owned());
                                }
                            }
                            (path, range_hdr)
                        };
                        handler(&path, range_hdr.as_deref(), addr, &mut stream);
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_range_206(stream: &mut TcpStream, payload: &[u8], range_hdr: Option<&str>, etag: &str) {
    let total = payload.len();
    let (start, end) = range_hdr
        .and_then(|r| r.strip_prefix("bytes="))
        .and_then(|s| s.split_once('-'))
        .and_then(|(a, b)| {
            let s: usize = a.parse().ok()?;
            let e: usize = b.parse().ok()?;
            Some((s, e.min(total.saturating_sub(1))))
        })
        .unwrap_or((0, total.saturating_sub(1)));
    let slice = &payload[start..=end];
    let header = format!(
        "HTTP/1.1 206 Partial Content\r\n\
         Content-Range: bytes {start}-{end}/{total}\r\n\
         Content-Length: {}\r\n\
         ETag: \"{etag}\"\r\n\
         Connection: close\r\n\r\n",
        slice.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(slice);
}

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
    let dir = TestTempDir::new("cog-lifecycle");
    let tif_path = dir.path().join("scene_2048.tif");
    write_tiled_geotiff_cog(&tif_path, 2048, 2048, [42, 128, 210]).expect("write geotiff");

    let disk_cache = Arc::new(
        TileDiskCache::open(dir.path().join("tiles.sqlite"), 32 * 1024 * 1024).expect("disk cache"),
    );
    let budget = MemoryBudget::default();
    let shutdown = CancelToken::new();
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let wakeups = Arc::new(AtomicUsize::new(0));
    let wakeup_count = Arc::clone(&wakeups);
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(move || {
        wakeup_count.fetch_add(1, Ordering::Relaxed);
    });

    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: Some(Arc::clone(&disk_cache)),
        net: None,
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

    // 1. Non-blocking open completes off the UI thread.
    mgr.begin_open_file(OpenOverlayRequest {
        path: &tif_path,
        fly_to: true,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        restore_id: None,
    })
    .expect("queue open");
    let (layer_id, bounds) = match wait_for_io_event(&mut mgr) {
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
        pending: &pending,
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
    let readout = wait_for_cursor_readout(&mgr, bounds.lat, bounds.lon);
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

    match wait_for_io_event(&mut mgr) {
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
    let readout2 = wait_for_cursor_readout(&mgr, bounds.lat, bounds.lon);
    assert_eq!(readout2.value, CursorReadoutValue::Rgba([200, 50, 10, 255]));

    // 5. Failed reload (after deleting file) leaves the existing layer intact.
    std::fs::remove_file(&tif_path).expect("remove tif");
    let _ = mgr
        .begin_reload_bypass_cache(layer_id)
        .expect("queue failing reload");
    match wait_for_io_event(&mut mgr) {
        OverlayIoEvent::ReloadFailed { .. } => {}
        other => panic!("expected ReloadFailed event, got {other:?}"),
    }
    assert_eq!(mgr.layer_summaries().len(), 1);
    assert!(!mgr.layer_summaries()[0].is_reloading());

    // 6. Clean 3-phase shutdown joins background threads without hanging.
    mgr.begin_shutdown();
    shutdown.cancel();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();
}

#[test]
fn remote_cog_streams_via_http_range_prefetch_and_excludes_local_session() {
    use veldmap_net::{NetConfig, NetContext};

    let dir = TestTempDir::new("remote-cog-lifecycle");
    let tif_path = dir.path().join("remote_scene.tif");
    write_tiled_geotiff_cog(&tif_path, 512, 512, [90, 160, 230]).expect("write geotiff");
    let payload = Arc::new(std::fs::read(&tif_path).expect("read geotiff"));
    let data_srv = Arc::clone(&payload);
    let srv = TestHttpServer::spawn(move |_path, range_hdr, _addr, stream| {
        write_range_206(stream, &data_srv, range_hdr, "cog-v1");
    });
    let addr = srv.addr();

    let disk_cache = Arc::new(
        TileDiskCache::open(dir.path().join("tiles.sqlite"), 32 * 1024 * 1024).expect("disk cache"),
    );
    let budget = MemoryBudget::default();
    let net = Arc::new(NetContext::new(NetConfig::from_budget(&budget)).expect("net ctx"));
    let shutdown = CancelToken::new();
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});

    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: Some(Arc::clone(&disk_cache)),
        net: Some(Arc::clone(&net)),
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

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
        is_scl: false,
        visible: true,
        opacity: 1.0,
        style: None,
        fly_to: true,
        restore_id: None,
    })
    .expect("queue remote open");

    let (layer_id, bounds) = match wait_for_io_event(&mut mgr) {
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
        crate::layers::OverlayPersistEntry::RemoteCog { remote, .. } => {
            assert!(!remote.canonical_url.contains("secret-query"));
            assert!(remote.canonical_url.ends_with("/scene.tif"));
            assert_eq!(remote.asset_key.as_deref(), Some("visual"));
        }
        other => panic!("expected RemoteCog persist entry, got {other:?}"),
    }
    assert!(mgr.layer_summaries()[0].is_remote);
    assert!(mgr.begin_reload_bypass_cache(layer_id).is_err());

    // Cache-only remote cursor probe resolves `Unavailable` before level-0 tiles stream.
    let pre_readout = wait_for_cursor_readout(&mgr, bounds.lat, bounds.lon);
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
        pending: &pending,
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
    let post_readout = wait_for_cursor_readout(&mgr, bounds.lat, bounds.lon);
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

    mgr.begin_shutdown();
    shutdown.cancel();
    net.signal_shutdown();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();
    net.shutdown();
    drop(srv);
}

#[test]
fn tile_write_worker_honors_source_purge_and_backoff_wakes_idle_ui() {
    use veldmap_core::tile::{
        DecodedTile, PixelFormat, SourceId, TileKey, TileScheme, TileStreamSpec,
    };
    use veldmap_storage::DiskTileKey;

    let dir = TestTempDir::new("tile-write-purge");
    let paths = veldmap_storage::StoragePaths::with_root(dir.path());
    let disk_cache = Arc::new(
        TileDiskCache::open(paths.tile_cache_db_path(), 32 * 1024 * 1024).expect("disk cache"),
    );
    let budget = MemoryBudget::default();
    let shutdown = CancelToken::new();
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_clone = Arc::clone(&wake_count);
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(move || {
        wake_clone.fetch_add(1, Ordering::Relaxed);
    });
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: Some(Arc::clone(&disk_cache)),
        net: None,
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

    // `note_submit_backoff` must wake an idle UI once when entering backoff.
    let before = wake_count.load(Ordering::Relaxed);
    mgr.runtime.note_submit_backoff();
    assert_eq!(wake_count.load(Ordering::Relaxed), before + 1);
    mgr.runtime.note_submit_backoff();
    assert_eq!(
        wake_count.load(Ordering::Relaxed),
        before + 1,
        "repeated backoff within active window must not spam wakeups"
    );

    // Enqueue a tile under a source write token, then immediately purge the
    // source before the 50 ms coalescing window elapses: SQLite must stay empty.
    let src = SourceId::new(999);
    let (write_gen, source_cancel) = mgr.runtime.write_token_for_source(src);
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
    mgr.runtime
        .tile_writer
        .as_ref()
        .expect("writer")
        .enqueue_mip0_tile(src, disk_key, tile, write_gen, source_cancel);
    mgr.runtime.purge_source_runtime(src);

    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        disk_cache.stats().expect("stats").tile_count,
        0,
        "purged pre-reload tile must not flush into SQLite"
    );

    mgr.begin_shutdown();
    shutdown.cancel();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();
}

#[test]
fn band_math_multi_asset_refcounting_scl_r8uint_and_zoom_invariant_cursor_readout() {
    use veldmap_core::tile::{BandKey, PixelFormat};
    use veldmap_raster::test_support::{write_rgbnir_u16_geotiff, write_scl_u8_geotiff};

    use crate::colormap::CategoricalPaletteId;
    use crate::layers::layer::OverlayLayer;
    use crate::layers::{
        BandMathEdit, BandMathFormula, LayerId, LocalBandMathInput, LocalBandMathSpec, OverlayEdit,
        SingleRasterEdit,
    };

    let dir = TestTempDir::new("band-math-cursor-refcount");

    // 1. Write a 4-band U16 RGB+NIR GeoTIFF (64x64, EPSG:32637, 10 m/px):
    //    GDAL_METADATA sets SCALE=0.0001 across all bands.
    //    Red (band 0) = 0 DN (valid 0.0 reflectance!), Green = 1000, Blue = 500,
    //    NIR (band 3) = 5000 DN (0.5 reflectance) -> exact NDVI = (0.5 - 0.0) / (0.5 + 0.0) = 1.0!
    let rgbnir_path = dir.path().join("rgbnir.tif");
    write_rgbnir_u16_geotiff(&rgbnir_path, 64, 64, [0, 1000, 500, 5000], 0.0001)
        .expect("write rgbnir");

    // 2. Write a co-registered U8 SCL GeoTIFF (64x64, class 9 = Cloud High Prob on left half,
    //    class 4 = Vegetation on right half).
    let scl_path = dir.path().join("scl.tif");
    write_scl_u8_geotiff(&scl_path, 64, 64, 9, 4).expect("write scl");

    let budget = MemoryBudget::default();
    let shutdown = CancelToken::new();
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});
    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: None,
        net: None,
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

    // Open both local rasters.
    mgr.begin_open_file(OpenOverlayRequest {
        path: &rgbnir_path,
        fly_to: false,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        restore_id: None,
    })
    .expect("open rgbnir");
    let (rgbnir_id, _bounds) = match wait_for_io_event(&mut mgr) {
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
        restore_id: None,
    })
    .expect("open scl");
    let (scl_id, _) = match wait_for_io_event(&mut mgr) {
        OverlayIoEvent::Opened { id, bounds, .. } => (id, bounds.expect("bounds")),
        other => panic!("expected Opened for scl, got {other:?}"),
    };

    // Build a multi-asset BandMath NDVI + SCL layer from the loaded layers.
    let (bm_id, _, _) = mgr
        .create_band_math_from_loaded(LocalBandMathSpec {
            title: "Local NDVI + SCL".to_owned(),
            formula: BandMathFormula::NormalizedDiff,
            inputs: vec![
                LocalBandMathInput {
                    layer_id: rgbnir_id,
                    band_index: 3, // NIR = 0.5
                    label: "NIR".to_owned(),
                },
                LocalBandMathInput {
                    layer_id: rgbnir_id,
                    band_index: 0, // Red = 0.0 (valid zero!)
                    label: "Red".to_owned(),
                },
            ],
            scl: Some(LocalBandMathInput {
                layer_id: scl_id,
                band_index: 0,
                label: "SCL".to_owned(),
            }),
        })
        .expect("create local band math");

    // Verify zoom-invariant CPU BandMath cursor readout on both cloud-masked (left)
    // and clear vegetation (right) halves.
    let frame = match mgr.stack.get(bm_id).expect("bm layer").kind() {
        crate::layers::layer::LayerKind::BandMath(bm) => bm.reference_asset().geo().frame().clone(),
        _ => panic!("expected BandMath layer"),
    };
    let (lat_left, lon_left) = frame.geodetic(0.25, 0.5);
    let readout_left = wait_for_cursor_readout(&mgr, lat_left, lon_left);
    match readout_left.value {
        CursorReadoutValue::BandMath(ref bm) => {
            let val = bm.computed.expect("NDVI must be valid even when Red=0.0");
            assert!((val - 1.0).abs() < 1e-9, "expected NDVI=1.0, got {val}");
            assert_eq!(bm.channels.len(), 2);
            assert!((bm.channels[0].1.value().expect("NIR") - 0.5).abs() < 1e-9);
            assert!(bm.channels[1].1.value().expect("Red").abs() < 1e-9);
            assert!(!bm.has_unavailable);
            assert_eq!(bm.scl_class, Some(9));
            assert_eq!(bm.scl_class_name, Some("Cloud High Prob."));
            assert!(bm.scl_masked, "SCL class 9 must be masked by default");
        }
        other => panic!("expected BandMath readout on left, got {other:?}"),
    }

    let (lat_right, lon_right) = frame.geodetic(0.75, 0.5);
    let readout_right = wait_for_cursor_readout(&mgr, lat_right, lon_right);
    match readout_right.value {
        CursorReadoutValue::BandMath(ref bm) => {
            assert!((bm.computed.expect("NDVI") - 1.0).abs() < 1e-9);
            assert_eq!(bm.scl_class, Some(4));
            assert_eq!(bm.scl_class_name, Some("Vegetation"));
            assert!(!bm.scl_masked, "SCL class 4 must not be masked");
        }
        other => panic!("expected BandMath readout on right, got {other:?}"),
    }

    // BandMath layers never expose a per-layer CRS override even if an input
    // source layer carries one.
    assert!(mgr.layer_crs_override(bm_id).is_none());

    // Disabling SCL mask triggers a topology change so VRAM reservation,
    // pinned root streams, and orphaned SCL jobs stay synchronized.
    let mut_scl_off = mgr.edit_layer(
        bm_id,
        OverlayEdit::BandMath(BandMathEdit::SetSclEnabled(false)),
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
    let r_distinct = wait_for_cursor_readout(&mgr, lat_left, lon_left);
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
    let r_scl = wait_for_cursor_readout(&mgr, lat_left, lon_left);
    assert_eq!(
        r_scl.value,
        CursorReadoutValue::Categorical {
            class_id: 9,
            class_name: Some("Cloud High Prob."),
        }
    );

    // Verify SCL asset with `is_scl: true` opens directly on PixelFormat::R8Uint + Sentinel2Scl
    // (instead of defaulting U8 BlackIsZero to Display RGBA8).
    let scl_src = mgr
        .stack
        .get(scl_id)
        .expect("scl")
        .single_asset()
        .expect("asset");
    let scl_layer = OverlayLayer::from_scl_source_for_test(
        LayerId(999),
        scl_path.clone(),
        Arc::clone(scl_src.source()),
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

    mgr.begin_shutdown();
    shutdown.cancel();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();
}

#[test]
fn restore_403_refreshes_stac_item_href_once_via_singleflight_across_bands() {
    use veldmap_net::{NetConfig, NetContext, StacAuth};

    use crate::layers::{
        BandMathAssetOpenSpec, BandMathPreset, RemoteBandMathRequest, RemoteLayerKind,
        StacCogAuthMode, StacItemRefreshPolicy,
    };

    let dir = TestTempDir::new("stac-403-refresh");
    let tif_path = dir.path().join("band.tif");
    write_tiled_geotiff_cog(&tif_path, 512, 512, [100, 150, 200]).expect("write tiled cog");
    let payload = Arc::new(std::fs::read(&tif_path).expect("read tif"));

    let item_get_count = Arc::new(AtomicUsize::new(0));
    let payload_srv = Arc::clone(&payload);
    let item_hits_srv = Arc::clone(&item_get_count);
    let srv = TestHttpServer::spawn(move |path, range_hdr, addr, stream| {
        if path == "/stac/items/S2_ITEM_1" {
            item_hits_srv.fetch_add(1, Ordering::SeqCst);
            // Small delay so both concurrent bands coalesce on singleflight.
            std::thread::sleep(Duration::from_millis(30));
            let json = format!(
                r#"{{
                    "type": "Feature",
                    "id": "S2_ITEM_1",
                    "properties": {{"datetime": "2026-06-01T10:00:00Z"}},
                    "assets": {{
                        "nir": {{"href": "http://{addr}/cogs/nir.tif?sig=fresh_ok"}},
                        "red": {{"href": "http://{addr}/cogs/red.tif?sig=fresh_ok"}}
                    }}
                }}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/geo+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                json.len(),
                json
            );
            let _ = stream.write_all(resp.as_bytes());
        } else if path.contains("sig=fresh_ok") {
            write_range_206(stream, &payload_srv, range_hdr, "v1");
        } else {
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 7\r\nConnection: close\r\n\r\nexpired",
            );
        }
    });
    let addr = srv.addr();

    let budget = MemoryBudget::default();
    let shutdown = CancelToken::new();
    let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});
    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: None,
        net: Some(Arc::clone(&net)),
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

    let item_href = format!("http://{addr}/stac/items/S2_ITEM_1");
    let policy = StacItemRefreshPolicy {
        item_auth: StacAuth::None,
        asset_auth_origin: None,
        asset_headers: Vec::new(),
    };
    mgr.begin_open_remote_band_math(RemoteBandMathRequest {
        title: "Restored NDVI".to_owned(),
        preset: BandMathPreset::Ndvi,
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
                band_index: 1,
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
                band_index: 0,
            },
        ],
        scl: None,
        visible: true,
        opacity: 1.0,
        style: None,
        fly_to: false,
        restore_id: Some(77),
    })
    .expect("queue band math restore");

    match wait_for_io_event(&mut mgr) {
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

    mgr.begin_shutdown();
    shutdown.cancel();
    net.signal_shutdown();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();
    net.shutdown();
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

    let tmp = TestTempDir::new("veldmap-timeline-mgr");
    let tif_a = tmp.path().join("scene_2024-05-01.tif");
    let tif_b = tmp.path().join("scene_2024-06-01.tif");
    let tif_c = tmp.path().join("scene_2024-07-01.tif");
    write_tiled_geotiff_cog(&tif_a, 256, 256, [100, 120, 140]).expect("write tif_a");
    write_tiled_geotiff_cog(&tif_b, 256, 256, [150, 170, 190]).expect("write tif_b");
    write_tiled_geotiff_cog(&tif_c, 256, 256, [200, 210, 220]).expect("write tif_c");

    let budget = MemoryBudget::default();
    let shutdown = CancelToken::new();
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});
    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: None,
        net: None,
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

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
            recipe_preset: None,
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
        pending: &pending,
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

    mgr.begin_shutdown();
    shutdown.cancel();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();
}

#[test]
fn click_inspect_probes_uncached_remote_scientific_cog_while_hover_stays_cache_only() {
    use veldmap_net::{NetConfig, NetContext};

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
    let srv = TestHttpServer::spawn(move |_path, range_hdr, _addr, stream| {
        write_range_206(stream, &data_srv, range_hdr, "sci-v1");
    });
    let addr = srv.addr();

    let budget = MemoryBudget::default();
    let net = Arc::new(NetContext::new(NetConfig::from_budget(&budget)).expect("net ctx"));
    let shutdown = CancelToken::new();
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});

    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: None,
        net: Some(Arc::clone(&net)),
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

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
        is_scl: false,
        visible: true,
        opacity: 1.0,
        style: None,
        fly_to: false,
        restore_id: None,
    })
    .expect("queue remote open");

    let bounds = match wait_for_io_event(&mut mgr) {
        OverlayIoEvent::RemoteOpened { bounds, .. } => bounds.expect("valid footprint"),
        other => panic!("expected RemoteOpened, got {other:?}"),
    };

    // 1. Hover probe remains strictly cache-only (`Unavailable` before streaming tiles).
    let hover = wait_for_cursor_readout(&mgr, bounds.lat, bounds.lon);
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

    mgr.begin_shutdown();
    shutdown.cancel();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();
    drop(srv);
    if let Ok(n) = Arc::try_unwrap(net) {
        n.shutdown();
    }
}

#[test]
fn shared_source_nodata_override_commit_hide_and_remove_prune_orphaned_revisions() {
    use veldmap_core::tile::NodataOverride;

    use crate::layers::{OverlayEdit, SingleRasterEdit};

    let dir = TestTempDir::new("shared-nodata-prune");
    let tif_path = dir.path().join("sci_shared.tif");
    write_tiled_geotiff_cog(&tif_path, 32, 32, [40, 80, 120]).expect("write shared cog");

    let budget = MemoryBudget::default();
    let shutdown = CancelToken::new();
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: None,
        net: None,
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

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
            fly_to: false,
            restore_id: None,
        })
        .expect("queue local open");
        match wait_for_io_event(&mut mgr) {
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

    mgr.begin_shutdown();
    shutdown.cancel();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();
}

#[test]
fn local_float32_dem_relief_cursor_and_click_inspect_honor_nodata_override() {
    use veldmap_core::geo::ExportCrs;
    use veldmap_core::tile::NodataOverride;
    use veldmap_raster::{
        Float32GeoTiffSpec, Float32GeoTiffWriter, GeoTiffCompression, GeoTiffRasterType,
    };

    use crate::layers::{LayerSummaryKind, OverlayEdit, SingleRasterEdit, TrackKind};

    let dir = TestTempDir::new("local-dem-relief-cursor");
    let tif_path = dir.path().join("ramp_dem.tif");
    let (w, h) = (32u32, 32u32);
    // East-rising 45 deg linear ramp on UTM 37N (100 m GSD -> +100 m per +1 px East).
    let file = std::fs::File::create(&tif_path).expect("create dem tif");
    let mut writer = Float32GeoTiffWriter::new(
        file,
        Float32GeoTiffSpec {
            width: w,
            height: h,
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
    for sy in (0..h).step_by(8) {
        strip.clear();
        for _y in sy..(sy + 8).min(h) {
            for x in 0..w {
                strip.push(500.0 + (x as f32) * 100.0);
            }
        }
        writer.write_strip(&strip).expect("write strip");
    }
    writer.finish().expect("finish dem tif");

    let budget = MemoryBudget::default();
    let shutdown = CancelToken::new();
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: None,
        net: None,
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

    mgr.begin_open_file(OpenOverlayRequest {
        path: &tif_path,
        visible: true,
        opacity: 1.0,
        crs_override: None,
        style: None,
        fly_to: false,
        restore_id: None,
    })
    .expect("queue dem open");
    let (layer_id, bounds) = match wait_for_io_event(&mut mgr) {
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
    let readout = wait_for_cursor_readout(&mgr, bounds.lat, bounds.lon);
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
    let one_sided = wait_for_cursor_readout(&mgr, bounds.lat, bounds.lon);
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
    let masked = wait_for_cursor_readout(&mgr, bounds.lat, bounds.lon);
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

    mgr.begin_shutdown();
    shutdown.cancel();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();
}

#[test]
fn dem_mosaic_streams_geocells_caches_404_releases_head_pin_caps_appetite_and_purges_all_sources() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use veldmap_net::{NetConfig, NetContext};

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
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base_url = format!("http://{addr}");
    let srv = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut req_buf = [0u8; 4096];
            let Ok(n) = stream.read(&mut req_buf) else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&req_buf[..n]);
            let path = req
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .unwrap_or("/");
            if path == "/shutdown" {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                break;
            }
            if let Some(bytes) = files.get(path) {
                let total = bytes.len();
                let mut start = 0usize;
                let mut end = total.saturating_sub(1);
                for line in req.lines() {
                    if let Some(rest) = line
                        .strip_prefix("Range: bytes=")
                        .or_else(|| line.strip_prefix("range: bytes="))
                    {
                        let parts: Vec<&str> = rest.trim().split('-').collect();
                        if parts.len() == 2 {
                            if let Ok(s) = parts[0].parse::<usize>() {
                                start = s;
                            }
                            if let Ok(e) = parts[1].parse::<usize>() {
                                end = e.min(total.saturating_sub(1));
                            }
                        }
                    }
                }
                let slice = &bytes[start..=end];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nETag: \"dm-1\"\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(slice);
            } else {
                nf_srv.fetch_add(1, Ordering::Relaxed);
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
                );
            }
        }
    });

    let budget = MemoryBudget::default();
    let net = Arc::new(NetContext::new(NetConfig::from_budget(&budget)).expect("net"));
    let shutdown = CancelToken::new();
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig::from_budget(&budget),
        shutdown.clone(),
    );
    let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
    let done_tx = pending.sender().expect("upload sender");
    let wakeup: veldmap_core::sync::Wakeup = Arc::new(|| {});

    let mut mgr = OverlayManager::new(OverlayManagerDeps {
        budget,
        disk_cache: None,
        net: Some(Arc::clone(&net)),
        fast_pool: pool.fast_handle(),
        bulk_pool: pool.bulk_handle(),
        done_tx,
        wakeup,
        shutdown: shutdown.clone(),
    });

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
            pending: &pending,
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
        pending: &pending,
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

    // Invariant 6: Layer removal purges ALL historically seen geocell SourceIds.
    let remove_mut = mgr.edit_layer(layer_id, OverlayEdit::Remove);
    assert!(remove_mut.purge_sources.len() >= 2);

    mgr.begin_shutdown();
    shutdown.cancel();
    pending.close();
    pool.shutdown();
    mgr.finish_shutdown();

    let _ = std::net::TcpStream::connect(base_url.trim_start_matches("http://"))
        .and_then(|mut s| s.write_all(b"GET /shutdown HTTP/1.1\r\nHost: localhost\r\n\r\n"));
    let _ = srv.join();
}
