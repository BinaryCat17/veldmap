//! Live + offline basemap coordinator ([`BasemapManager`]) and visible-tile
//! scheduling helpers over [`BundledBasemapProvider`] and `LiveTilePipeline`.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::{
    PlanetaryScheme, QuadTileId, QuadtreeConfig, SourceId, StreamKey, TileKey, TileScheme,
};
use veldmap_net::{
    FetcherConfig, LiveBasemapSpec, LiveTilePipeline, NetContext, NetError, TileBlobStore,
    TileDecodeExecutor,
};
use veldmap_raster::DecodePoolHandle;
use veldmap_storage::TileDiskCache;

use super::adapters::{RasterDecodeExecutor, SqliteBlobStore};
use super::bundled::{
    BUNDLED_MAX_LEVEL, BUNDLED_POLAR_MAX_LEVEL, BUNDLED_TILE_PX, BundledBasemapProvider,
};
use super::polar_rim::PolarRimTracker;
use super::policy::BasemapCarrierPolicy;
use super::{BasemapStatusSnapshot, BasemapSyncOutcome, LiveStreamStatus};
use crate::gpu_tiles::{GpuTileCache, PendingUploads, UploadBatchReport, UploadSender};
use crate::storage::settings::{BasemapConfigView, BasemapSelection};

/// Attribution string displayed for the bundled public-domain Blue Marble
/// offline basemap.
const BUNDLED_ATTRIBUTION: &str = "Imagery: NASA Blue Marble Next Generation (Public Domain)";

/// Resolve the active [`LiveBasemapSpec`] from a borrowed [`BasemapConfigView`],
/// returning `Ok(None)` for offline (`BundledBlueMarble`) or `EllipsoidOnly`
/// modes.
fn spec_from_config(config: BasemapConfigView<'_>) -> Result<Option<LiveBasemapSpec>, NetError> {
    match config.active_basemap {
        BasemapSelection::BundledBlueMarble | BasemapSelection::EllipsoidOnly => Ok(None),
        BasemapSelection::NasaGibsBlueMarble => Ok(Some(LiveBasemapSpec::nasa_gibs_blue_marble())),
        BasemapSelection::NasaGibsViirs => {
            LiveBasemapSpec::nasa_gibs_viirs(config.gibs_date).map(Some)
        }
        BasemapSelection::EoxSentinel2Cloudless => {
            Ok(Some(LiveBasemapSpec::eox_sentinel2_cloudless()))
        }
        BasemapSelection::CustomXyz => {
            LiveBasemapSpec::custom(config.custom_xyz.as_net_config()).map(Some)
        }
    }
}

/// Initial configuration and shared runtime subsystems injected into
/// [`BasemapManager::new`].
pub(crate) struct BasemapManagerDeps<'a> {
    pub(crate) config: BasemapConfigView<'a>,
    pub(crate) disk_cache: Option<Arc<TileDiskCache>>,
    pub(crate) net: Option<Arc<NetContext>>,
    pub(crate) net_init_error: Option<String>,
    pub(crate) offline_mode: bool,
    pub(crate) done_tx: UploadSender,
    pub(crate) wakeup: Wakeup,
    pub(crate) decode_handle: DecodePoolHandle,
    pub(crate) decode_shutdown: CancelToken,
}

/// Deferred dependencies retained when starting in runtime Offline Mode so
/// [`BasemapManager::attach_net`] can spawn [`LiveTilePipeline`] lazily when
/// switched online.
struct LivePipelineFactory {
    blob_store: Option<Arc<dyn TileBlobStore>>,
    decode_executor: Arc<dyn TileDecodeExecutor>,
    wakeup: Wakeup,
}

/// Coordinates offline bundled + live HTTP basemap streaming without owning
/// application-wide storage, shared CPU decode threads, GPU cache, or upload
/// queue state.
pub(crate) struct BasemapManager {
    active_basemap: BasemapSelection,
    offline_mode: bool,
    pub(super) bundled_provider: BundledBasemapProvider,
    live_pipeline: Option<LiveTilePipeline>,
    live_pipeline_factory: Option<LivePipelineFactory>,
    live_pipeline_error: Option<String>,
    pending_live_spec: Option<LiveBasemapSpec>,
    pub(super) active_live_spec: Option<LiveBasemapSpec>,
    config_error: Option<String>,
    pub(super) observed_live_tile_bytes: usize,
    polar_rim: Arc<PolarRimTracker>,
    polar_revs: [u32; 2],
    polar_fallback_revs: [u32; 2],
    pub(super) wanted_bundled: HashSet<TileKey>,
    pub(super) wanted_live: HashSet<TileKey>,
}

impl Drop for BasemapManager {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.finish_shutdown();
    }
}

impl BasemapManager {
    /// Initialize basemap orchestration using initial `deps.config`, an
    /// injected fast-lane [`DecodePoolHandle`] + `decode_shutdown` token from
    /// [`crate::scene::SceneState`], and an optional shared SQLite
    /// [`TileDiskCache`].
    pub(crate) fn new(deps: BasemapManagerDeps<'_>) -> Self {
        let BasemapManagerDeps {
            config,
            disk_cache,
            net,
            net_init_error,
            offline_mode,
            done_tx,
            wakeup,
            decode_handle,
            decode_shutdown,
        } = deps;
        let polar_rim = Arc::new(PolarRimTracker::new());
        let bundled_provider = BundledBasemapProvider::new(
            decode_handle.clone(),
            done_tx.clone(),
            Arc::clone(&wakeup),
            decode_shutdown.clone(),
            Arc::clone(&polar_rim),
        );
        let decode_executor: Arc<dyn TileDecodeExecutor> = Arc::new(RasterDecodeExecutor {
            pool: decode_handle,
            done_tx,
            wakeup: Arc::clone(&wakeup),
            shutdown: decode_shutdown,
            polar_rim: Arc::clone(&polar_rim),
        });
        let blob_store: Option<Arc<dyn TileBlobStore>> =
            disk_cache.map(|cache| Arc::new(SqliteBlobStore(cache)) as Arc<dyn TileBlobStore>);

        let (live_pipeline, live_pipeline_factory, live_pipeline_error) = match net {
            Some(net_ctx) => (
                Some(LiveTilePipeline::spawn_with_context(
                    net_ctx,
                    FetcherConfig::default(),
                    blob_store,
                    decode_executor,
                    wakeup,
                )),
                None,
                None,
            ),
            None => (
                None,
                Some(LivePipelineFactory {
                    blob_store,
                    decode_executor,
                    wakeup,
                }),
                if offline_mode {
                    None
                } else {
                    Some(net_init_error.unwrap_or_else(|| "network context unavailable".to_owned()))
                },
            ),
        };

        let mut manager = Self {
            active_basemap: config.active_basemap,
            offline_mode,
            bundled_provider,
            live_pipeline,
            live_pipeline_factory,
            live_pipeline_error,
            pending_live_spec: None,
            active_live_spec: None,
            config_error: None,
            observed_live_tile_bytes: 0,
            polar_rim,
            polar_revs: [0, 0],
            polar_fallback_revs: [0, 0],
            wanted_bundled: HashSet::new(),
            wanted_live: HashSet::new(),
        };

        manager.sync_active_spec(config);
        if manager.is_textured() {
            let scheme = manager.quadtree_config().scheme;
            manager.bundled_provider.seed_roots(scheme);
        }
        manager
    }

    /// Lazily attach a [`NetContext`] when transitioning from startup runtime
    /// Offline Mode to Online Mode, spawning [`LiveTilePipeline`] and
    /// activating any selected live basemap specification.
    pub(crate) fn attach_net(&mut self, net: Arc<NetContext>) -> BasemapSyncOutcome {
        let prev_source = self.active_source();
        let prev_spec = self.active_live_spec.clone();
        self.offline_mode = net.is_offline();

        if self.live_pipeline.is_none()
            && let Some(factory) = self.live_pipeline_factory.take()
        {
            let pipeline = LiveTilePipeline::spawn_with_context(
                net,
                FetcherConfig::default(),
                factory.blob_store,
                factory.decode_executor,
                factory.wakeup,
            );
            self.live_pipeline_error = None;
            let spec = self.pending_live_spec.clone();
            let next_id = spec.as_ref().map(LiveBasemapSpec::source_id);
            self.active_live_spec = spec.clone();
            self.polar_rim.reset_for_source(next_id);
            pipeline.set_active_spec(spec);
            self.live_pipeline = Some(pipeline);
        }

        let next_source = self.active_source();
        let mut evict_source = None;
        let mut evict_polar_revs = false;
        if prev_source != next_source {
            if prev_source != SourceId::BUNDLED_BASEMAP {
                evict_source = Some(prev_source);
            }
            evict_polar_revs = true;
            self.bundled_provider.cancel_polar_revs();
            self.observed_live_tile_bytes = 0;
            self.polar_revs = [0, 0];
            self.polar_fallback_revs = [0, 0];
            self.wanted_live.clear();
            self.wanted_bundled.clear();
            if self.is_textured() {
                self.bundled_provider
                    .seed_roots(self.quadtree_config().scheme);
            }
        }

        BasemapSyncOutcome {
            changed: prev_source != next_source || prev_spec != self.active_live_spec,
            evict_source,
            evict_polar_revs,
        }
    }

    /// Update runtime Offline Mode state and wake any attached
    /// [`LiveTilePipeline`] so transitioning back online immediately resumes
    /// queued HTTP tiles while going offline preserves warm SQLite disk reads.
    pub(crate) fn set_offline_mode(&mut self, offline: bool) {
        self.offline_mode = offline;
        if let Some(pipeline) = &self.live_pipeline {
            pipeline.on_network_mode_changed();
        }
    }

    /// Whether the globe should render textured imagery (`false` for
    /// `EllipsoidOnly`).
    pub(crate) fn is_textured(&self) -> bool {
        self.active_basemap != BasemapSelection::EllipsoidOnly
    }

    /// Relative VRAM appetite weight in bytes for proportional budget sharing
    /// in [`crate::scene::SceneState`] (`0` when untextured).
    pub(crate) fn appetite_weight_bytes(&self) -> u64 {
        if !self.is_textured() {
            0
        } else {
            Self::bundled_tile_byte_size().max(self.observed_live_tile_bytes) as u64
        }
    }

    /// Active primary [`SourceId`] passed into `DrawSnapshot::build` and
    /// pinned-root configuration.
    pub(crate) fn active_source(&self) -> SourceId {
        match &self.active_live_spec {
            Some(spec) => spec.source_id(),
            None => SourceId::BUNDLED_BASEMAP,
        }
    }

    /// Pure carrier-routing policy matching the active basemap source and
    /// latest live polar-rim harmonic revisions.
    pub(crate) fn carrier_policy(&self) -> BasemapCarrierPolicy {
        BasemapCarrierPolicy::with_polar_revs(
            self.active_source(),
            self.polar_revs,
            self.polar_fallback_revs,
        )
    }

    /// Poll live polar-rim tracker updates and promote fallback revisions once
    /// the latest harmonic polar root tile is cached in VRAM.
    ///
    /// Returns `(snapshot_dirty, evict_old_polar)`:
    /// - `snapshot_dirty` is `true` when a pole's active revision advanced and
    ///   `DrawSnapshot` should rebuild.
    /// - `evict_old_polar` is `true` when active or fallback revisions changed
    ///   and unreachable `PolarCap` `decode_rev > 0` entries can be purged from
    ///   `GpuTileCache` / `PendingUploads`.
    pub(crate) fn sync_polar_rim(&mut self, gpu_cache: &GpuTileCache) -> (bool, bool) {
        if self.active_live_spec.is_none() {
            return (false, false);
        }
        let now = Instant::now();
        let mut changed = false;
        let mut evict_old_polar = false;
        for (idx, north) in [(0usize, true), (1usize, false)] {
            let rev = self.polar_rim.poll_revision(north, now);
            if rev != self.polar_revs[idx] && rev > 0 {
                self.polar_revs[idx] = rev;
                changed = true;
                evict_old_polar = true;
            }
            if self.polar_fallback_revs[idx] != self.polar_revs[idx] && self.polar_revs[idx] > 0 {
                let root_key = super::policy::bundled_polar_tile_key(
                    QuadTileId {
                        scheme: PlanetaryScheme::PolarCap { north },
                        level: 0,
                        x: 0,
                        y: 0,
                    },
                    self.polar_revs[idx],
                );
                if gpu_cache.contains(&root_key) {
                    self.polar_fallback_revs[idx] = self.polar_revs[idx];
                    evict_old_polar = true;
                }
            }
        }
        (changed, evict_old_polar)
    }

    /// Remaining debounce delay before pending polar-rim updates should flush
    /// (`None` when idle or in offline/ellipsoid mode).
    pub(crate) fn polar_rim_retry_delay(&self) -> Option<Duration> {
        self.active_live_spec.as_ref()?;
        self.polar_rim.next_flush_delay(Instant::now())
    }

    /// Return whether `key` is a superseded harmonic `PolarCap` tile
    /// (`decode_rev > 0` matching neither active `polar_revs` nor warm
    /// `polar_fallback_revs`).
    pub(crate) fn is_stale_polar_key(&self, key: &TileKey) -> bool {
        let TileScheme::PolarCap { north } = key.scheme else {
            return false;
        };
        if key.decode_rev == 0 {
            return false;
        }
        let idx = usize::from(!north);
        key.decode_rev != self.polar_revs[idx] && key.decode_rev != self.polar_fallback_revs[idx]
    }

    /// Active planetary [`QuadtreeConfig`] matched to the selected basemap.
    pub(crate) fn quadtree_config(&self) -> QuadtreeConfig {
        match &self.active_live_spec {
            Some(spec) => {
                // Live basemaps stream 256px WebMercator/Geodetic tiles up to
                // `spec.max_level()` and route polar caps to the bundled
                // offline polar cap (`BUNDLED_POLAR_MAX_LEVEL`).
                let mut cfg = QuadtreeConfig::for_scheme(spec.scheme(), spec.max_level());
                cfg.polar_max_tex_level = BUNDLED_POLAR_MAX_LEVEL;
                cfg
            }
            None => {
                let mut cfg = QuadtreeConfig::geodetic(BUNDLED_MAX_LEVEL);
                cfg.polar_max_tex_level = BUNDLED_POLAR_MAX_LEVEL;
                cfg.tile_px = BUNDLED_TILE_PX;
                cfg
            }
        }
    }

    /// Visible attribution string for the active basemap (`None` for
    /// `EllipsoidOnly`).
    pub(crate) fn attribution(&self) -> Option<&str> {
        match self.active_basemap {
            BasemapSelection::EllipsoidOnly => None,
            BasemapSelection::BundledBlueMarble => Some(BUNDLED_ATTRIBUTION),
            _ => match &self.active_live_spec {
                Some(spec) => Some(spec.attribution()),
                None => Some(BUNDLED_ATTRIBUTION),
            },
        }
    }

    /// Snapshot toolbar-visible live streaming / config error state.
    pub(crate) fn status_snapshot(&self) -> BasemapStatusSnapshot {
        BasemapStatusSnapshot {
            stream: self
                .live_pipeline
                .as_ref()
                .map(LiveTilePipeline::status)
                .map(LiveStreamStatus::from)
                .unwrap_or_default(),
            live_pipeline_error: self.live_pipeline_error.clone(),
            config_error: self.config_error.clone(),
            offline_mode: self.offline_mode,
        }
    }

    /// Borrow both active wanted sets (live + bundled/polar fallback) without
    /// duplicating them into a merged `HashSet`.
    pub(crate) fn wanted_tile_sets(&self) -> [&HashSet<TileKey>; 2] {
        [&self.wanted_live, &self.wanted_bundled]
    }

    /// Update observed live tile byte size from an upload batch so VRAM
    /// appetite budgeting accounts for 512 px / `@2x` Custom XYZ tiles cleanly.
    pub(crate) fn record_upload_report(&mut self, report: &UploadBatchReport) {
        if let Some(spec) = &self.active_live_spec {
            let max_bytes = report.max_tile_bytes_for_stream(StreamKey::display(spec.source_id()));
            if max_bytes > 0 {
                self.observed_live_tile_bytes = self.observed_live_tile_bytes.max(max_bytes);
            }
        }
    }

    /// Retry failed/offline live tile requests immediately.
    pub(crate) fn retry_live(&self) {
        if let Some(pipeline) = &self.live_pipeline {
            pipeline.retry_failed();
        }
    }

    /// Synchronize the active `NASA GIBS VIIRS` date with global `SceneClock`,
    /// returning explicit eviction intent when the active live source changes.
    /// No-op when another basemap preset is active.
    pub(crate) fn sync_gibs_date(&mut self, date: &str) -> BasemapSyncOutcome {
        if self.active_basemap != BasemapSelection::NasaGibsViirs {
            return BasemapSyncOutcome {
                changed: false,
                evict_source: None,
                evict_polar_revs: false,
            };
        }
        let default_custom = crate::storage::settings::CustomXyzSettings::default();
        self.sync_settings(BasemapConfigView {
            active_basemap: BasemapSelection::NasaGibsViirs,
            gibs_date: date,
            custom_xyz: &default_custom,
        })
    }

    /// Synchronize active basemap providers with updated [`BasemapConfigView`],
    /// returning explicit eviction intent so the caller (`SceneState`) owns
    /// GPU cache and upload queue purging.
    pub(crate) fn sync_settings(&mut self, config: BasemapConfigView<'_>) -> BasemapSyncOutcome {
        let prev_source = self.active_source();
        let prev_mode = self.active_basemap;
        let prev_spec = self.active_live_spec.clone();
        self.active_basemap = config.active_basemap;

        self.sync_active_spec(config);
        let next_source = self.active_source();

        let mut evict_source = None;
        let mut evict_polar_revs = false;
        if prev_source != next_source {
            // Keep bundled fallback tiles warm in VRAM; instruct caller to
            // purge stale tiles from the previous live source and any
            // source-specific harmonic polar-cap revisions.
            if prev_source != SourceId::BUNDLED_BASEMAP {
                evict_source = Some(prev_source);
            }
            evict_polar_revs = true;
            self.bundled_provider.cancel_polar_revs();
            self.observed_live_tile_bytes = 0;
            self.polar_revs = [0, 0];
            self.polar_fallback_revs = [0, 0];
            self.wanted_live.clear();
            self.wanted_bundled.clear();
            if self.is_textured() {
                self.bundled_provider
                    .seed_roots(self.quadtree_config().scheme);
            }
        } else if prev_mode != self.active_basemap && self.is_textured() {
            self.bundled_provider
                .seed_roots(self.quadtree_config().scheme);
        }

        BasemapSyncOutcome {
            changed: prev_source != next_source
                || prev_mode != self.active_basemap
                || prev_spec != self.active_live_spec,
            evict_source,
            evict_polar_revs,
        }
    }

    fn sync_active_spec(&mut self, config: BasemapConfigView<'_>) {
        match spec_from_config(config) {
            Ok(spec) => {
                self.config_error = None;
                self.pending_live_spec = spec.clone();
                // Only activate a live spec when `live_pipeline` is actually
                // running; otherwise cleanly fall back to full `z = 0..3`
                // bundled Blue Marble while `live_pipeline_error` surfaces the
                // `"Live unavailable"` toolbar badge (or `"Offline"` in Offline Mode).
                if let Some(pipeline) = &self.live_pipeline {
                    let prev_id = self
                        .active_live_spec
                        .as_ref()
                        .map(LiveBasemapSpec::source_id);
                    let next_id = spec.as_ref().map(LiveBasemapSpec::source_id);
                    self.active_live_spec = spec.clone();
                    if prev_id != next_id {
                        self.polar_rim.reset_for_source(next_id);
                    }
                    pipeline.set_active_spec(spec);
                } else {
                    self.active_live_spec = None;
                    self.polar_rim.reset_for_source(None);
                }
            }
            Err(err) => {
                self.config_error = Some(err.to_string());
                self.pending_live_spec = None;
                self.active_live_spec = None;
                self.polar_rim.reset_for_source(None);
                if let Some(pipeline) = &self.live_pipeline {
                    pipeline.set_active_spec(None);
                }
            }
        }
    }

    /// Reconcile both background providers after GPU tile uploads complete.
    pub(crate) fn reconcile_providers(
        &mut self,
        gpu_cache: &GpuTileCache,
        pending_uploads: &PendingUploads,
    ) {
        let is_ready = |k: &TileKey| gpu_cache.contains(k) || pending_uploads.contains(k);
        self.bundled_provider
            .reconcile(&self.wanted_bundled, is_ready);
        if let Some(pipeline) = &self.live_pipeline {
            pipeline.reconcile_wanted(&self.wanted_live, is_ready);
        }
    }

    /// Phase 1 of deterministic shutdown: cancel bundled requests and signal
    /// `LiveTilePipeline` BEFORE closing `PendingUploads` and joining the
    /// shared decode pool.
    pub(crate) fn begin_shutdown(&mut self) {
        self.bundled_provider.cancel_all();
        if let Some(pipeline) = &self.live_pipeline {
            pipeline.signal_shutdown();
        }
    }

    /// Phase 3 of deterministic shutdown (after `PendingUploads::close()` and
    /// joining the shared decode pool): drop `LiveTilePipeline` ahead of
    /// `NetContext::shutdown()`.
    pub(crate) fn finish_shutdown(&mut self) {
        if let Some(pipeline) = self.live_pipeline.take() {
            pipeline.shutdown();
        }
    }
}

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;
