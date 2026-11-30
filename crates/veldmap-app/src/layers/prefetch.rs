//! Unified remote transport prefetching ([`RemotePrefetcher`]) and opaque RAM
//! pin guard ([`RemotePin`]), isolating concrete `veldmap-net` transport types
//! (`HttpRangeSource`, `PrefetchPin`) from the rest of `veldmap-app::layers`.

use std::sync::Arc;

use veldmap_core::io::{ByteSource, IoError};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::SourceFingerprint;
use veldmap_net::{
    HttpRangeConfig, HttpRangeSource, NetContext, PrefetchPin, RANGE_BLOCK_SIZE, RangeOpenError,
};
use veldmap_raster::{
    DEFAULT_COALESCE_MAX_SPAN_BYTES, PrefetchPlan, prefetch_plan_footprint_bytes,
};

/// Opaque RAII guard keeping prefetched remote bytes pinned in RAM for the
/// duration of a pure-CPU decode, evaluation, or inspection job.
pub(crate) struct RemotePin {
    _inner: PrefetchPin,
}

impl RemotePin {
    fn from_range(pin: PrefetchPin) -> Self {
        Self { _inner: pin }
    }
}

/// Transport-agnostic remote prefetcher wrapping a single-file HTTP Range COG
/// (`HttpRangeSource`), executing opaque [`PrefetchPlan`]s into [`RemotePin`]s.
#[derive(Clone, Debug)]
pub(crate) struct RemotePrefetcher {
    inner: Arc<HttpRangeSource>,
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
            inner: Arc::new(src),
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

    /// Deterministic content fingerprint for single-file HTTP Range sources.
    pub(crate) fn fingerprint(&self) -> Option<SourceFingerprint> {
        Some(self.inner.fingerprint())
    }

    /// Borrow/clone this transport as a positioned [`ByteSource`].
    pub(crate) fn as_byte_source(&self) -> Option<Arc<dyn ByteSource>> {
        Some(Arc::new(self.inner.as_ref().clone()))
    }

    /// Release any open-time pinned header buffer after IFD/metadata parsing
    /// completes (migrating complete blocks into the shared LRU pool).
    pub(crate) fn release_head_pin(&self) {
        self.inner.release_head_pin();
    }

    /// Total pinned prefetch byte cap configured on the backing [`NetContext`].
    pub(crate) fn budget_cap_bytes(&self) -> usize {
        self.inner.prefetch_budget_cap_bytes()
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
        match plan {
            PrefetchPlan::None => Ok(None),
            PrefetchPlan::ByteRanges(ranges) => {
                let pairs: Vec<(u64, u64)> = ranges.iter().map(|r| (r.offset, r.len)).collect();
                if pairs.is_empty() {
                    return Ok(None);
                }
                self.inner
                    .prefetch_ranges_async(&pairs, cancel)
                    .await
                    .map(|pin| Some(RemotePin::from_range(pin)))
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
        self.inner.pinned_head_bytes()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
    use veldmap_core::sync::CancelToken;
    use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat};
    use veldmap_net::test_support::{MockHttpServer, serve_byte_range};
    use veldmap_net::{NetConfig, NetContext};
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;
    use veldmap_raster::{
        BandSample, ChunkCachePolicy, DEFAULT_COALESCE_GAP_BYTES, DecodeContext, OpenRasterOptions,
        PixelRect, PrefetchPlan, SharedChunkCache, batch_region_chunk_plans,
        collect_batch_prefetch_plan, open_raster_with_options, stream_spec_for_band,
    };

    use super::RemotePrefetcher;

    #[test]
    fn http_range_prefetch_plan_parity_across_pointwise_stats_eval_and_inspect() {
        // Build a tiled F32 EPSG:4326 GeoTIFF (64x64 with 32x32 tiles) and serve
        // it over MockHttpServer with HTTP Range support.
        let tif_bytes = Arc::new(
            build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 64, 32, |lat, lon| {
                ((lat - 47.0) * 100.0 + (lon - 10.0) * 10.0) as f32
            })
            .expect("build synthetic tiled COG"),
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let bytes_srv = Arc::clone(&tif_bytes);
        let hits_srv = Arc::clone(&hits);
        let server = MockHttpServer::start_sync(move |req, _stop| {
            hits_srv.fetch_add(1, Ordering::Relaxed);
            Some(serve_byte_range(
                &bytes_srv,
                req.header("range"),
                Some("\"cog-parity-1\""),
            ))
        });

        let budget = MemoryBudget::default();
        let net = Arc::new(NetContext::new(NetConfig::from_budget(&budget)).expect("net"));
        let cancel = CancelToken::new();
        let url = server.url("/dem.tif");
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

        // Empty plan is a no-op with zero HTTP hits.
        let hits_before_empty = hits.load(Ordering::Relaxed);
        let empty = prefetcher
            .prefetch_blocking(&net, PrefetchPlan::None, 0, None, &cancel)
            .expect("empty plan ok");
        assert!(empty.is_none());
        assert_eq!(hits.load(Ordering::Relaxed), hits_before_empty);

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
