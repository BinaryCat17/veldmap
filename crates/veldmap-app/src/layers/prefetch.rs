//! Unified remote transport prefetching ([`RemotePrefetcher`]) and opaque RAM
//! pin guard ([`RemotePin`]), isolating concrete `veldmap-net` transport types
//! (`HttpRangeSource`, `PrefetchPin`, `HttpObjectStore`, `ObjectPrefetchPin`)
//! from the rest of `veldmap-app::layers`.

use std::sync::Arc;

use veldmap_core::io::{ByteSource, IoError};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::SourceFingerprint;
use veldmap_net::{
    HttpObjectStore, HttpRangeConfig, HttpRangeSource, NetContext, ObjectPrefetchPin, PrefetchPin,
    RANGE_BLOCK_SIZE, RangeOpenError,
};
use veldmap_raster::{
    DEFAULT_COALESCE_MAX_SPAN_BYTES, PrefetchPlan, prefetch_plan_footprint_bytes,
};

#[expect(dead_code, reason = "RAII pin guards are held for drop semantics")]
enum RemotePinInner {
    Range(PrefetchPin),
    Objects(ObjectPrefetchPin),
}

/// Opaque RAII guard keeping prefetched remote bytes or objects pinned in RAM
/// for the duration of a pure-CPU decode, evaluation, or inspection job.
pub(crate) struct RemotePin {
    _inner: RemotePinInner,
}

impl RemotePin {
    fn from_range(pin: PrefetchPin) -> Self {
        Self {
            _inner: RemotePinInner::Range(pin),
        }
    }

    fn from_objects(pin: ObjectPrefetchPin) -> Self {
        Self {
            _inner: RemotePinInner::Objects(pin),
        }
    }
}

#[derive(Debug)]
enum RemotePrefetcherInner {
    HttpRange(HttpRangeSource),
    HttpObjects(HttpObjectStore),
}

/// Transport-agnostic remote prefetcher wrapping either a single-file HTTP
/// Range COG (`HttpRangeSource`) or a multi-object HTTP store
/// (`HttpObjectStore`), executing opaque [`PrefetchPlan`]s into [`RemotePin`]s.
#[derive(Clone, Debug)]
pub(crate) struct RemotePrefetcher {
    inner: Arc<RemotePrefetcherInner>,
}

impl RemotePrefetcher {
    /// Block alignment unit in bytes used when batching remote region plans.
    pub(crate) const fn block_alignment_bytes() -> usize {
        RANGE_BLOCK_SIZE
    }

    /// Asynchronously open a single-file remote HTTP Range source into a
    /// [`RemotePrefetcher`].
    pub(crate) async fn open_http_range_async(
        net: &Arc<NetContext>,
        url: &str,
        extra_headers: Vec<(String, String)>,
        cancel: &CancelToken,
    ) -> Result<Self, RangeOpenError> {
        let cfg = HttpRangeConfig {
            extra_headers,
            ..HttpRangeConfig::default()
        };
        let src = HttpRangeSource::open_async(Arc::clone(net), url, cfg, cancel).await?;
        Ok(Self {
            inner: Arc::new(RemotePrefetcherInner::HttpRange(src)),
        })
    }

    /// Synchronously open a single-file remote HTTP Range source off the Tokio
    /// runtime into a [`RemotePrefetcher`].
    pub(crate) fn open_http_range_blocking(
        net: &Arc<NetContext>,
        url: &str,
        extra_headers: Vec<(String, String)>,
        cancel: &CancelToken,
    ) -> Result<Self, RangeOpenError> {
        net.handle()
            .block_on(Self::open_http_range_async(net, url, extra_headers, cancel))
    }

    /// Wrap an [`HttpObjectStore`] as a [`RemotePrefetcher`] for multi-object
    /// remote containers (e.g., cloud-native Zarr stores).
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Multi-object HTTP store prefetcher constructor for Slice 6B Zarr containers and tests"
        )
    )]
    pub(crate) fn from_http_object_store(store: HttpObjectStore) -> Self {
        Self {
            inner: Arc::new(RemotePrefetcherInner::HttpObjects(store)),
        }
    }

    /// Deterministic content fingerprint for single-file HTTP Range sources.
    pub(crate) fn fingerprint(&self) -> Option<SourceFingerprint> {
        match self.inner.as_ref() {
            RemotePrefetcherInner::HttpRange(src) => Some(src.fingerprint()),
            RemotePrefetcherInner::HttpObjects(_) => None,
        }
    }

    /// Borrow/clone this transport as a positioned [`ByteSource`] when backed
    /// by a single-file HTTP Range source.
    pub(crate) fn as_byte_source(&self) -> Option<Arc<dyn ByteSource>> {
        match self.inner.as_ref() {
            RemotePrefetcherInner::HttpRange(src) => Some(Arc::new(src.clone())),
            RemotePrefetcherInner::HttpObjects(_) => None,
        }
    }

    /// Release any open-time pinned header buffer after IFD/metadata parsing
    /// completes (migrating complete blocks into the shared LRU pool).
    pub(crate) fn release_head_pin(&self) {
        if let RemotePrefetcherInner::HttpRange(src) = self.inner.as_ref() {
            src.release_head_pin();
        }
    }

    /// Total pinned prefetch byte cap configured on the backing [`NetContext`].
    pub(crate) fn budget_cap_bytes(&self) -> usize {
        match self.inner.as_ref() {
            RemotePrefetcherInner::HttpRange(src) => src.prefetch_budget_cap_bytes(),
            RemotePrefetcherInner::HttpObjects(store) => store.prefetch_budget_cap_bytes(),
        }
    }

    /// Safe per-batch remote prefetch cap (`<= cap / 2`, floored at
    /// [`Self::block_alignment_bytes`]).
    pub(crate) fn safe_batch_cap_bytes(&self) -> usize {
        (self.budget_cap_bytes() / 2).max(Self::block_alignment_bytes())
    }

    /// Asynchronously coalesce, fetch, and pin `plan`, returning `Ok(None)`
    /// when `plan` is empty.
    pub(crate) async fn prefetch_async(
        &self,
        mut plan: PrefetchPlan,
        coalesce_gap: u64,
        cancel: &CancelToken,
    ) -> Result<Option<RemotePin>, IoError> {
        plan.coalesce(coalesce_gap, DEFAULT_COALESCE_MAX_SPAN_BYTES);
        match (self.inner.as_ref(), plan) {
            (_, PrefetchPlan::None) => Ok(None),
            (RemotePrefetcherInner::HttpRange(src), PrefetchPlan::ByteRanges(ranges)) => {
                let pairs: Vec<(u64, u64)> = ranges.iter().map(|r| (r.offset, r.len)).collect();
                if pairs.is_empty() {
                    return Ok(None);
                }
                src.prefetch_ranges_async(&pairs, cancel)
                    .await
                    .map(|pin| Some(RemotePin::from_range(pin)))
            }
            (RemotePrefetcherInner::HttpObjects(store), PrefetchPlan::ObjectKeys(keys)) => {
                if keys.is_empty() {
                    return Ok(None);
                }
                store
                    .prefetch_keys_async(&keys, cancel)
                    .await
                    .map(|pin| Some(RemotePin::from_objects(pin)))
            }
            (RemotePrefetcherInner::HttpRange(_), PrefetchPlan::ObjectKeys(_))
            | (RemotePrefetcherInner::HttpObjects(_), PrefetchPlan::ByteRanges(_)) => {
                Err(IoError::InvalidInput(
                    "PrefetchPlan variant does not match RemotePrefetcher transport".to_owned(),
                ))
            }
        }
    }

    /// Synchronously coalesce, check optional `max_footprint_bytes`, fetch, and
    /// pin `plan` off the Tokio runtime.
    ///
    /// When `max_footprint_bytes` is `Some(limit)` and the coalesced plan's
    /// aligned footprint exceeds `limit`, returns `Ok(None)` so oversized
    /// single chunks stream safely through the LRU pool instead of failing
    /// upfront budget validation.
    pub(crate) fn prefetch_blocking(
        &self,
        net: &Arc<NetContext>,
        mut plan: PrefetchPlan,
        coalesce_gap: u64,
        max_footprint_bytes: Option<usize>,
        cancel: &CancelToken,
    ) -> Result<Option<RemotePin>, IoError> {
        plan.coalesce(coalesce_gap, DEFAULT_COALESCE_MAX_SPAN_BYTES);
        if plan.is_empty() {
            return Ok(None);
        }
        if let Some(limit) = max_footprint_bytes
            && prefetch_plan_footprint_bytes(&plan, Self::block_alignment_bytes()) > limit
        {
            return Ok(None);
        }
        net.handle()
            .block_on(self.prefetch_async(plan, coalesce_gap, cancel))
    }

    /// Currently pinned initial-head bytes held outside the shared LRU pool
    /// (`0` after [`Self::release_head_pin`]).
    #[cfg(test)]
    pub(crate) fn pinned_head_bytes(&self) -> usize {
        match self.inner.as_ref() {
            RemotePrefetcherInner::HttpRange(src) => src.pinned_head_bytes(),
            RemotePrefetcherInner::HttpObjects(_) => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
    use veldmap_core::io::{IoError, ObjectStore};
    use veldmap_core::sync::CancelToken;
    use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat};
    use veldmap_net::{HttpObjectStore, NetConfig, NetContext};
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;
    use veldmap_raster::{
        BandSample, ByteRange, ChunkCachePolicy, DEFAULT_COALESCE_GAP_BYTES, DecodeContext,
        OpenRasterOptions, PixelRect, PrefetchPlan, SharedChunkCache, batch_region_chunk_plans,
        collect_batch_prefetch_plan, open_raster_with_options, stream_spec_for_band,
    };

    use super::RemotePrefetcher;

    struct LocalTestServer {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl LocalTestServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str, TcpStream) + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let addr = listener.local_addr().expect("local addr");
            listener.set_nonblocking(true).expect("set_nonblocking");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let handler = Arc::new(handler);
            let handle = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n > 0 {
                                let req = String::from_utf8_lossy(&buf[..n]);
                                handler(&req, stream);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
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

    impl Drop for LocalTestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn object_store_prefetch_pins_keys_and_survives_runtime_offline_toggle() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let server = LocalTestServer::start(move |req, mut stream| {
            let path = req
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .unwrap_or("/");
            hits_srv.fetch_add(1, Ordering::Relaxed);
            let body = match path {
                "/store/zarr.json" => br#"{"zarr_format":3}"#.as_slice(),
                "/store/c/0/0" => b"chunk-0-0-payload".as_slice(),
                _ => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
            };
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(body);
        });

        let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
        let base_url = format!("http://{}/store", server.addr());
        let store = HttpObjectStore::new(&net, &base_url, Vec::new()).expect("store");
        let prefetcher = RemotePrefetcher::from_http_object_store(store.clone());
        let cancel = CancelToken::new();

        // Empty plan is a no-op with zero HTTP hits.
        let empty = prefetcher
            .prefetch_blocking(&net, PrefetchPlan::None, 0, None, &cancel)
            .expect("empty plan ok");
        assert!(empty.is_none());
        assert_eq!(hits.load(Ordering::Relaxed), 0);

        // Mismatched ByteRanges plan against an HttpObjects transport returns InvalidInput.
        let mismatch = prefetcher.prefetch_blocking(
            &net,
            PrefetchPlan::from_byte_ranges(vec![ByteRange { offset: 0, len: 16 }]),
            0,
            None,
            &cancel,
        );
        assert!(matches!(mismatch, Err(IoError::InvalidInput(_))));

        // Prefetch two object keys, then switch NetContext offline: both pinned
        // keys must still read from RAM with zero additional HTTP requests.
        let plan = PrefetchPlan::from_object_keys(vec!["zarr.json".to_owned(), "c/0/0".to_owned()]);
        let pin = prefetcher
            .prefetch_blocking(&net, plan, 0, None, &cancel)
            .expect("prefetch keys")
            .expect("some RemotePin");
        let hits_after_prefetch = hits.load(Ordering::Relaxed);
        assert_eq!(hits_after_prefetch, 2);

        net.set_offline(true);
        assert_eq!(
            store
                .get("zarr.json", 64 * 1024, &cancel)
                .expect("pinned zarr.json"),
            Some(br#"{"zarr_format":3}"#.to_vec())
        );
        assert_eq!(
            store
                .get("c/0/0", 64 * 1024, &cancel)
                .expect("pinned chunk"),
            Some(b"chunk-0-0-payload".to_vec())
        );
        assert_eq!(hits.load(Ordering::Relaxed), hits_after_prefetch);

        // Unpinned key fails cleanly with IoError::Offline.
        let unpinned = store.get("c/1/1", 64 * 1024, &cancel);
        assert!(matches!(unpinned, Err(IoError::Offline)));

        drop(pin);
        net.signal_shutdown();
        net.shutdown();
    }

    #[test]
    fn http_range_prefetch_plan_parity_across_pointwise_stats_eval_and_inspect() {
        // Build a tiled F32 EPSG:4326 GeoTIFF (64x64 with 32x32 tiles) and serve
        // it over LocalTestServer with HTTP Range support.
        let tif_bytes = Arc::new(
            build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 64, 32, |lat, lon| {
                ((lat - 47.0) * 100.0 + (lon - 10.0) * 10.0) as f32
            })
            .expect("build synthetic tiled COG"),
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let bytes_srv = Arc::clone(&tif_bytes);
        let hits_srv = Arc::clone(&hits);
        let server = LocalTestServer::start(move |req, mut stream| {
            hits_srv.fetch_add(1, Ordering::Relaxed);
            let total = bytes_srv.len();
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
            let slice = &bytes_srv[start..=end];
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nETag: \"cog-parity-1\"\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                slice.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(slice);
        });

        let budget = MemoryBudget::default();
        let net = Arc::new(NetContext::new(NetConfig::from_budget(&budget)).expect("net"));
        let cancel = CancelToken::new();
        let url = format!("http://{}/dem.tif", server.addr());
        let prefetcher =
            RemotePrefetcher::open_http_range_blocking(&net, &url, Vec::new(), &cancel)
                .expect("open http range");
        let fp = prefetcher.fingerprint().expect("range fingerprint");
        let byte_src = prefetcher.as_byte_source().expect("byte source");
        let opened =
            open_raster_with_options(byte_src, fp, OpenRasterOptions::default(), &budget, &cancel)
                .expect("open tiff");
        prefetcher.release_head_pin();
        let source = opened.source;
        let spec = stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float);
        let chunk_cache = SharedChunkCache::new(budget.decoded_chunk_cache_bytes);
        let tracker = DecodeBudgetTracker::new(budget.decode_working_bytes);
        let ctx = DecodeContext::new(&chunk_cache, &tracker, &budget, &cancel);

        // Mismatched ObjectKeys plan against HttpRange returns InvalidInput.
        let mismatch = prefetcher.prefetch_blocking(
            &net,
            PrefetchPlan::from_object_keys(vec!["k".to_owned()]),
            0,
            None,
            &cancel,
        );
        assert!(matches!(mismatch, Err(IoError::InvalidInput(_))));

        // 1. Pointwise tile decode parity via plan_pointwise_prefetch + RemotePrefetcher.
        let pw_plan = source
            .plan_pointwise_prefetch(spec, 0, &[(0, 0)], &budget)
            .expect("plan pointwise");
        let pw_pin = prefetcher
            .prefetch_blocking(
                &net,
                pw_plan,
                DEFAULT_COALESCE_GAP_BYTES,
                Some(prefetcher.safe_batch_cap_bytes()),
                &cancel,
            )
            .expect("prefetch pointwise");
        net.set_offline(true);
        let hits_offline = hits.load(Ordering::Relaxed);
        let tile = source
            .decode_pointwise_tile(spec, 0, 0, 0, &ctx)
            .expect("decode pointwise offline from pin");
        assert!(tile.width() > 0 && tile.height() > 0);
        assert_eq!(hits.load(Ordering::Relaxed), hits_offline);
        drop(pw_pin);

        // 2. Band stats parity via plan_band_stats_prefetch + RemotePrefetcher.
        net.set_offline(false);
        let stats_plan = source
            .plan_band_stats_prefetch(BandKey::Index(0), NodataOverride::Source)
            .expect("plan band stats");
        let stats_pin = prefetcher
            .prefetch_blocking(
                &net,
                stats_plan,
                DEFAULT_COALESCE_GAP_BYTES,
                Some(prefetcher.safe_batch_cap_bytes()),
                &cancel,
            )
            .expect("prefetch band stats");
        net.set_offline(true);
        let hits_offline = hits.load(Ordering::Relaxed);
        let stats = source
            .band_stats(BandKey::Index(0), &ctx)
            .expect("band_stats offline from pin")
            .expect("some band stats");
        assert!(stats.max > stats.min);
        assert_eq!(hits.load(Ordering::Relaxed), hits_offline);
        drop(stats_pin);

        // 3. Analytical region eval parity via plan_region_chunks + batch_region_chunk_plans
        //    + collect_batch_prefetch_plan + RemotePrefetcher.
        net.set_offline(false);
        let chunks = source
            .plan_region_chunks(
                spec,
                PixelRect {
                    x0: 0,
                    y0: 0,
                    width: 64,
                    height: 64,
                },
            )
            .expect("plan region chunks");
        assert!(!chunks.is_empty());
        let batches = batch_region_chunk_plans(
            &chunks,
            prefetcher.safe_batch_cap_bytes(),
            RemotePrefetcher::block_alignment_bytes(),
        );
        for batch in &batches {
            let plan = collect_batch_prefetch_plan(&chunks, batch.clone());
            let pin = prefetcher
                .prefetch_blocking(
                    &net,
                    plan,
                    DEFAULT_COALESCE_GAP_BYTES,
                    Some(prefetcher.safe_batch_cap_bytes()),
                    &cancel,
                )
                .expect("prefetch region batch");
            net.set_offline(true);
            let hits_offline = hits.load(Ordering::Relaxed);
            for idx in batch.clone() {
                let chunk = source
                    .read_region_chunk(
                        spec,
                        chunks[idx].chunk_index,
                        ChunkCachePolicy::ReadOnly,
                        &ctx,
                    )
                    .expect("read region chunk offline from pin");
                assert!(chunk.rect.width > 0 && chunk.rect.height > 0);
            }
            assert_eq!(hits.load(Ordering::Relaxed), hits_offline);
            drop(pin);
            net.set_offline(false);
        }

        // 4. Cursor inspect parity via plan_pointwise_prefetch + sample_band.
        let inspect_plan = source
            .plan_pointwise_prefetch(spec, 0, &[(0, 0)], &budget)
            .expect("plan inspect");
        let inspect_pin = prefetcher
            .prefetch_blocking(
                &net,
                inspect_plan,
                DEFAULT_COALESCE_GAP_BYTES,
                Some(prefetcher.safe_batch_cap_bytes()),
                &cancel,
            )
            .expect("prefetch inspect");
        net.set_offline(true);
        let hits_offline = hits.load(Ordering::Relaxed);
        let sample = source
            .sample_band(spec, 16, 16, &ctx)
            .expect("sample_band offline from pin");
        assert!(matches!(sample, BandSample::Scalar { physical, .. } if physical.is_finite()));
        assert_eq!(hits.load(Ordering::Relaxed), hits_offline);
        drop(inspect_pin);

        net.signal_shutdown();
        net.shutdown();
    }
}
