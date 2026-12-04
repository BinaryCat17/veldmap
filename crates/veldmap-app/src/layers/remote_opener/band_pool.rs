//! Bounded LRU shared per-band remote COG asset pool (`SharedRemoteBandPool`).
//!
//! Caches opened `(RemotePrefetcher, Arc<dyn RasterSource>, Frame)` handles
//! keyed by canonical asset identity so recipe switches (e.g. `True Color`
//! `B04/B03/B02/SCL` -> `NDVI` `B08/B04/SCL`) and cross-slot scene reuses hit
//! already-open bands with zero HTTP/IFD work while preserving their exact
//! `SourceId` and warm `GpuTileCache` / `SharedChunkCache` entries.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use veldmap_core::geo::Frame;
use veldmap_core::sync::lock_unpoisoned;
use veldmap_net::{url_has_presigned_query, url_has_userinfo};
use veldmap_raster::{ExternalBandMeta, RasterSource};

use super::super::asset::StacCogAuthMode;
use super::super::prefetch::RemotePrefetcher;

/// Maximum number of open remote per-band COG asset handles retained in the
/// shared LRU pool (64 open catalog scenes x 4 bands = 256 handles).
pub(super) const MAX_SHARED_REMOTE_BAND_POOL_ENTRIES: usize = 256;

/// Collision-free canonical key for one [`ExternalBandMeta`] entry (finite
/// floats stored as canonical IEEE-754 bit patterns with `-0.0 == +0.0`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CanonicalBandMetaKey {
    scale_bits: Option<u64>,
    offset_bits: Option<u64>,
    nodata_bits: Option<u64>,
    unit: Option<String>,
}

/// Recipe-independent cache key identifying one remote COG asset band handle.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct RemoteBandPoolKey {
    canonical_url: String,
    asset_key: Option<String>,
    auth_mode: StacCogAuthMode,
    external_bands: Vec<CanonicalBandMetaKey>,
}

impl RemoteBandPoolKey {
    /// Build a pool key if the request is eligible for shared caching.
    ///
    /// Requests carrying custom HTTP headers, URL userinfo, presigned query
    /// parameters, or any query string (`?`) bypass pooling so per-request
    /// credentials, SAS/S3 tokens, or query-selected revisions are never
    /// aliased onto a stripped `canonical_url`.
    pub(super) fn try_new(
        raw_url: &str,
        canonical_url: &str,
        asset_key: Option<&str>,
        auth_mode: StacCogAuthMode,
        extra_headers: &[(String, String)],
        external_bands: &[ExternalBandMeta],
    ) -> Option<Self> {
        if !extra_headers.is_empty()
            || url_has_userinfo(raw_url)
            || url_has_presigned_query(raw_url)
            || raw_url.contains('?')
        {
            return None;
        }
        Some(Self {
            canonical_url: canonical_url.to_owned(),
            asset_key: asset_key.map(ToOwned::to_owned),
            auth_mode,
            external_bands: canonicalize_external_bands(external_bands),
        })
    }
}

fn canonical_opt_f64_bits(value: Option<f64>) -> Option<u64> {
    value.filter(|v| v.is_finite()).map(|v| {
        // Canonicalize -0.0 and +0.0 to the same bit pattern.
        let canonical = if v == 0.0 { 0.0 } else { v };
        canonical.to_bits()
    })
}

fn canonicalize_external_bands(bands: &[ExternalBandMeta]) -> Vec<CanonicalBandMetaKey> {
    bands
        .iter()
        .map(|band| {
            let s = band.sanitized();
            CanonicalBandMetaKey {
                scale_bits: canonical_opt_f64_bits(s.scale),
                offset_bits: canonical_opt_f64_bits(s.offset),
                nodata_bits: canonical_opt_f64_bits(s.nodata),
                unit: s.unit,
            }
        })
        .collect()
}

pub(super) type OpenedRemoteAssetHandle = (RemotePrefetcher, Arc<dyn RasterSource>, Frame);

struct PooledEntry {
    workspace_epoch: u64,
    last_used: u64,
    prefetcher: RemotePrefetcher,
    source: Arc<dyn RasterSource>,
    frame: Frame,
}

struct PoolState {
    capacity: usize,
    current_epoch: u64,
    tick: u64,
    entries: HashMap<RemoteBandPoolKey, PooledEntry>,
}

/// Thread-safe bounded LRU cache of opened remote per-band COG asset handles.
#[derive(Clone)]
pub(super) struct SharedRemoteBandPool {
    inner: Arc<Mutex<PoolState>>,
}

impl SharedRemoteBandPool {
    pub(super) fn new(capacity: usize, initial_epoch: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PoolState {
                capacity: capacity.max(1),
                current_epoch: initial_epoch,
                tick: 0,
                entries: HashMap::new(),
            })),
        }
    }

    /// Look up a warm opened remote band handle for `workspace_epoch`.
    ///
    /// Never returns an air-gapped `CachedHead` handle when `allow_network` is
    /// `true`, so transitioning back online transparently upgrades to live HTTP.
    pub(super) fn get(
        &self,
        key: &RemoteBandPoolKey,
        workspace_epoch: u64,
        allow_network: bool,
    ) -> Option<OpenedRemoteAssetHandle> {
        let mut state = lock_unpoisoned(&self.inner);
        if workspace_epoch != state.current_epoch {
            return None;
        }
        let matches = state.entries.get(key).is_some_and(|e| {
            e.workspace_epoch == workspace_epoch
                && (!allow_network || e.prefetcher.supports_network())
        });
        if !matches {
            return None;
        }
        state.tick = state.tick.wrapping_add(1);
        let tick = state.tick;
        let entry = state.entries.get_mut(key)?;
        entry.last_used = tick;
        Some((
            entry.prefetcher.clone(),
            Arc::clone(&entry.source),
            entry.frame.clone(),
        ))
    }

    /// Insert or refresh an opened remote band handle, dropping stale-epoch
    /// completions and evicting the least recently used entry when at capacity.
    pub(super) fn insert(
        &self,
        key: RemoteBandPoolKey,
        workspace_epoch: u64,
        handle: OpenedRemoteAssetHandle,
    ) {
        let mut state = lock_unpoisoned(&self.inner);
        if workspace_epoch != state.current_epoch {
            return;
        }
        if !state.entries.contains_key(&key)
            && state.entries.len() >= state.capacity
            && let Some(evict_key) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
        {
            state.entries.remove(&evict_key);
        }
        state.tick = state.tick.wrapping_add(1);
        let tick = state.tick;
        let (prefetcher, source, frame) = handle;
        state.entries.insert(
            key,
            PooledEntry {
                workspace_epoch,
                last_used: tick,
                prefetcher,
                source,
                frame,
            },
        );
    }

    /// Drop every cached remote band handle and advance `current_epoch`
    /// (e.g. on workspace `clear_all`) so stale in-flight opens from prior
    /// epochs cannot repopulate the pool.
    pub(super) fn clear(&self, new_epoch: u64) {
        let mut state = lock_unpoisoned(&self.inner);
        state.current_epoch = new_epoch;
        state.entries.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        lock_unpoisoned(&self.inner).entries.len()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use veldmap_core::geo::Frame;
    use veldmap_core::sync::{CancelToken, lock_unpoisoned};
    use veldmap_core::tile::{
        BandKey, DecodedTile, PixelFormat, SourceFingerprint, SourceId, TileStreamSpec,
    };
    use veldmap_net::test_support::{MockHttpServer, serve_byte_range};
    use veldmap_net::{
        CogHeaderCache, CogHeaderCacheEntry, CogHeaderCacheError, NetConfig, NetContext,
    };
    use veldmap_raster::{
        BandInfo, BandSample, DecodeContext, ExternalBandMeta, LevelPlan, PyramidMeta,
        RasterDescription, RasterError, RasterSource, SampleType, ServeMode, TileEmit,
    };

    use super::{
        MAX_SHARED_REMOTE_BAND_POOL_ENTRIES, RemoteBandPoolKey, SharedRemoteBandPool,
        StacCogAuthMode,
    };
    use crate::layers::prefetch::RemotePrefetcher;

    struct DummyRasterSource {
        fp: SourceFingerprint,
        id: SourceId,
        desc: RasterDescription,
    }

    impl DummyRasterSource {
        fn new(tag: &str) -> Arc<Self> {
            let mut digest = [0u8; 32];
            for (i, &b) in tag.as_bytes().iter().take(32).enumerate() {
                digest[i] = b;
            }
            Arc::new(Self {
                fp: SourceFingerprint::from_digest(digest),
                id: SourceId::from_stable_key(tag),
                desc: RasterDescription {
                    width: 512,
                    height: 512,
                    bands: vec![BandInfo {
                        band_key: BandKey::Index(0),
                        index: 0,
                        name: Some(tag.to_owned()),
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
            })
        }
    }

    impl RasterSource for DummyRasterSource {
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
            Err(RasterError::Decode("dummy".to_owned()))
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

    #[derive(Default)]
    struct MemCogHeaderCache {
        entries: Mutex<HashMap<String, CogHeaderCacheEntry>>,
    }

    impl CogHeaderCache for MemCogHeaderCache {
        fn get(
            &self,
            canonical_url: &str,
        ) -> Result<Option<CogHeaderCacheEntry>, CogHeaderCacheError> {
            Ok(lock_unpoisoned(&self.entries).get(canonical_url).cloned())
        }

        fn put(
            &self,
            entry: &CogHeaderCacheEntry,
            cancel: &CancelToken,
        ) -> Result<(), CogHeaderCacheError> {
            if !cancel.is_cancelled() {
                lock_unpoisoned(&self.entries).insert(entry.canonical_url.clone(), entry.clone());
            }
            Ok(())
        }

        fn invalidate(&self, canonical_url: &str) -> Result<(), CogHeaderCacheError> {
            lock_unpoisoned(&self.entries).remove(canonical_url);
            Ok(())
        }
    }

    fn make_test_frame() -> Frame {
        Frame::quad([(47.0, 8.0), (47.0, 9.0), (46.0, 9.0), (46.0, 8.0)]).expect("test frame")
    }

    fn make_live_and_cached_prefetchers() -> (RemotePrefetcher, RemotePrefetcher, Arc<NetContext>) {
        let payload: Arc<[u8]> = Arc::from(vec![0x42u8; 4096]);
        let payload_srv = Arc::clone(&payload);
        let srv = MockHttpServer::start_sync(move |req, _stop| {
            Some(serve_byte_range(
                &payload_srv,
                req.header("range"),
                Some("\"etag-v1\""),
            ))
        });
        let url = format!("http://{}/band.tif", srv.addr());
        let header_cache = Arc::new(MemCogHeaderCache::default());
        let cache_dyn: Arc<dyn CogHeaderCache> = Arc::clone(&header_cache) as _;
        let net = Arc::new(NetContext::new(NetConfig::default()).expect("net context"));
        net.set_cog_header_cache(Some(Arc::clone(&cache_dyn)));
        let cancel = CancelToken::new();
        let live = RemotePrefetcher::open_http_range_blocking(&net, &url, Vec::new(), &cancel)
            .expect("open live HttpRange prefetcher");
        assert!(live.supports_network());
        let cached_head = RemotePrefetcher::open_cached_head(&url, &[], &cache_dyn, &cancel)
            .expect("open CachedHead prefetcher");
        assert!(!cached_head.supports_network());
        drop(srv);
        (live, cached_head, net)
    }

    #[test]
    fn key_bypasses_headers_userinfo_presigned_and_query_urls() {
        let base = "https://example.test/tiles/B04.tif";
        // Eligible clean URL.
        assert!(
            RemoteBandPoolKey::try_new(base, base, Some("red"), StacCogAuthMode::None, &[], &[])
                .is_some()
        );
        // Custom headers bypass pooling.
        let hdrs = vec![("Authorization".to_owned(), "Bearer secret".to_owned())];
        assert!(
            RemoteBandPoolKey::try_new(base, base, Some("red"), StacCogAuthMode::None, &hdrs, &[])
                .is_none()
        );
        // Userinfo bypasses pooling.
        assert!(
            RemoteBandPoolKey::try_new(
                "https://user:pass@example.test/tiles/B04.tif",
                base,
                Some("red"),
                StacCogAuthMode::None,
                &[],
                &[],
            )
            .is_none()
        );
        // Presigned S3 / SAS query bypasses pooling.
        assert!(
            RemoteBandPoolKey::try_new(
                "https://example.test/tiles/B04.tif?X-Amz-Signature=deadbeef",
                base,
                Some("red"),
                StacCogAuthMode::None,
                &[],
                &[],
            )
            .is_none()
        );
        assert!(
            RemoteBandPoolKey::try_new(
                "https://example.test/tiles/B04.tif?st=2025&sig=abc123",
                base,
                Some("red"),
                StacCogAuthMode::None,
                &[],
                &[],
            )
            .is_none()
        );
        // Arbitrary non-presigned query string also bypasses pooling so distinct
        // query-selected revisions never collide on stripped canonical_url.
        assert!(
            RemoteBandPoolKey::try_new(
                "https://example.test/tiles/B04.tif?version=2",
                base,
                Some("red"),
                StacCogAuthMode::None,
                &[],
                &[],
            )
            .is_none()
        );
    }

    #[test]
    fn external_bands_equality_is_collision_free_and_canonicalized() {
        let base = "https://example.test/B08.tif";
        let key_with = |bands: &[ExternalBandMeta]| {
            RemoteBandPoolKey::try_new(base, base, Some("nir"), StacCogAuthMode::None, &[], bands)
                .expect("pool key")
        };

        let k_empty = key_with(&[]);
        let k_default = key_with(&[ExternalBandMeta::default()]);
        assert_ne!(k_empty, k_default);

        let k_pos_zero = key_with(&[ExternalBandMeta {
            scale: Some(0.0001),
            offset: Some(0.0),
            nodata: Some(0.0),
            unit: Some("reflectance".to_owned()),
        }]);
        let k_neg_zero = key_with(&[ExternalBandMeta {
            scale: Some(0.0001),
            offset: Some(-0.0),
            nodata: Some(-0.0),
            unit: Some("  reflectance  ".to_owned()),
        }]);
        assert_eq!(
            k_pos_zero, k_neg_zero,
            "-0.0/+0.0 and trimmed units must canonicalize identically"
        );

        let k_diff_scale = key_with(&[ExternalBandMeta {
            scale: Some(0.0002),
            offset: Some(0.0),
            nodata: Some(0.0),
            unit: Some("reflectance".to_owned()),
        }]);
        let k_diff_offset = key_with(&[ExternalBandMeta {
            scale: Some(0.0001),
            offset: Some(-0.1),
            nodata: Some(0.0),
            unit: Some("reflectance".to_owned()),
        }]);
        let k_diff_nodata = key_with(&[ExternalBandMeta {
            scale: Some(0.0001),
            offset: Some(0.0),
            nodata: Some(65535.0),
            unit: Some("reflectance".to_owned()),
        }]);
        let k_diff_unit = key_with(&[ExternalBandMeta {
            scale: Some(0.0001),
            offset: Some(0.0),
            nodata: Some(0.0),
            unit: Some("m".to_owned()),
        }]);
        assert_ne!(k_pos_zero, k_diff_scale);
        assert_ne!(k_pos_zero, k_diff_offset);
        assert_ne!(k_pos_zero, k_diff_nodata);
        assert_ne!(k_pos_zero, k_diff_unit);

        let k_nonfinite = key_with(&[ExternalBandMeta {
            scale: Some(f64::NAN),
            offset: Some(f64::INFINITY),
            nodata: Some(f64::NEG_INFINITY),
            unit: Some("   ".to_owned()),
        }]);
        assert_eq!(k_nonfinite, k_default);
    }

    #[test]
    fn pool_enforces_256_entry_lru_epoch_fencing_and_cached_head_online_bypass() {
        let (live, cached_head, net) = make_live_and_cached_prefetchers();
        let frame = make_test_frame();
        let pool = SharedRemoteBandPool::new(MAX_SHARED_REMOTE_BAND_POOL_ENTRIES, 1);

        let key_for = |idx: usize| {
            let url = format!("https://example.test/band_{idx}.tif");
            RemoteBandPoolKey::try_new(&url, &url, Some("b0"), StacCogAuthMode::None, &[], &[])
                .expect("key")
        };

        // 1. Fill all 256 slots in epoch 1.
        for idx in 0..MAX_SHARED_REMOTE_BAND_POOL_ENTRIES {
            let src: Arc<dyn RasterSource> = DummyRasterSource::new(&format!("src-{idx}"));
            pool.insert(key_for(idx), 1, (live.clone(), src, frame.clone()));
        }
        assert_eq!(pool.len(), MAX_SHARED_REMOTE_BAND_POOL_ENTRIES);

        // Touch slot 0 so slot 1 becomes the least recently used entry.
        assert!(pool.get(&key_for(0), 1, true).is_some());

        // Inserting slot 256 evicts slot 1 while keeping slot 0 and slot 256.
        let src_256: Arc<dyn RasterSource> = DummyRasterSource::new("src-256");
        pool.insert(
            key_for(MAX_SHARED_REMOTE_BAND_POOL_ENTRIES),
            1,
            (live.clone(), src_256, frame.clone()),
        );
        assert_eq!(pool.len(), MAX_SHARED_REMOTE_BAND_POOL_ENTRIES);
        assert!(
            pool.get(&key_for(1), 1, true).is_none(),
            "LRU slot 1 must be evicted on 257th insert"
        );
        assert!(
            pool.get(&key_for(0), 1, true).is_some(),
            "recently touched slot 0 must survive LRU eviction"
        );
        assert!(
            pool.get(&key_for(MAX_SHARED_REMOTE_BAND_POOL_ENTRIES), 1, true)
                .is_some()
        );

        // 2. Workspace epoch isolation: epoch 2 lookup must miss epoch 1 entries.
        assert!(pool.get(&key_for(0), 2, true).is_none());

        // 3. Clearing to epoch 2 drops entries AND rejects stale epoch 1 inserts.
        pool.clear(2);
        assert_eq!(pool.len(), 0);
        let stale_src: Arc<dyn RasterSource> = DummyRasterSource::new("stale");
        pool.insert(key_for(0), 1, (live.clone(), stale_src, frame.clone()));
        assert_eq!(
            pool.len(),
            0,
            "stale-epoch insert must be dropped after clear(2)"
        );

        // 4. CachedHead entry serves offline (allow_network = false) but bypasses
        //    online (allow_network = true) so callers transparently upgrade to HTTP.
        let ch_key = key_for(999);
        let ch_src: Arc<dyn RasterSource> = DummyRasterSource::new("cached-head");
        pool.insert(ch_key.clone(), 2, (cached_head, ch_src, frame.clone()));
        assert_eq!(pool.len(), 1);
        assert!(
            pool.get(&ch_key, 2, false).is_some(),
            "CachedHead handle must hit when allow_network = false"
        );
        assert!(
            pool.get(&ch_key, 2, true).is_none(),
            "CachedHead handle must bypass when allow_network = true"
        );

        // Upgrading to a live HttpRange handle serves both offline and online lookups.
        let live_src: Arc<dyn RasterSource> = DummyRasterSource::new("live-upgrade");
        pool.insert(ch_key.clone(), 2, (live, live_src, frame));
        assert!(pool.get(&ch_key, 2, false).is_some());
        assert!(pool.get(&ch_key, 2, true).is_some());

        net.signal_shutdown();
        net.shutdown();
    }
}
