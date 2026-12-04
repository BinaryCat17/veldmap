//! Live + offline tile-stream coordinator ([`TileStreamManager`]) managing 1
//! Pass-1 opaque basemap + multiple stacked Pass-2 transparent `WebMercator`
//! XYZ tile overlays over [`BundledBasemapProvider`] and multi-source
//! `LiveTilePipeline`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::{
    PlanetaryScheme, QuadTileId, QuadtreeConfig, SourceId, StreamKey, TileKey, TilePriority,
    TileScheme,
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
use super::policy::{BasemapCarrierPolicy, PASS2_XYZ_DECODE_REV};
use super::xyz_overlays::XyzOverlayLayer;
use super::{BasemapStatusSnapshot, BasemapSyncOutcome, LiveStreamStatus};
use crate::gpu_tiles::{
    GpuTileCache, PendingUploads, UploadBatchReport, UploadSender, WantedTileSet,
};
use crate::storage::settings::{BasemapConfigView, BasemapSelection, XyzSettings};
use crate::tile_writer::TileWriteHandle;

/// Attribution string displayed for the bundled public-domain Blue Marble
/// offline basemap.
const BUNDLED_ATTRIBUTION: &str = "Imagery: NASA Blue Marble Next Generation (Public Domain)";

/// Resolve the active Pass-1 [`LiveBasemapSpec`] from a borrowed
/// [`BasemapConfigView`] and current `SceneClock` UTC date (`gibs_date`),
/// returning `Ok(None)` for offline (`BundledBlueMarble`) or `EllipsoidOnly`
/// modes.
fn spec_from_config(
    config: BasemapConfigView<'_>,
    gibs_date: &str,
) -> Result<Option<LiveBasemapSpec>, NetError> {
    match config.active_basemap {
        BasemapSelection::BundledBlueMarble | BasemapSelection::EllipsoidOnly => Ok(None),
        BasemapSelection::NasaGibsBlueMarble => Ok(Some(LiveBasemapSpec::nasa_gibs_blue_marble())),
        BasemapSelection::NasaGibsViirs => LiveBasemapSpec::nasa_gibs_viirs(gibs_date).map(Some),
        BasemapSelection::EoxSentinel2Cloudless => {
            Ok(Some(LiveBasemapSpec::eox_sentinel2_cloudless()))
        }
        BasemapSelection::CustomXyz => match config.xyz.active_profile() {
            Some(profile) => LiveBasemapSpec::custom(profile.as_net_config()).map(Some),
            None => Err(NetError::InvalidUrlTemplate(
                "No Custom XYZ profile configured".to_owned(),
            )),
        },
    }
}

/// Initial configuration and shared runtime subsystems injected into
/// [`TileStreamManager::new`].
pub(crate) struct TileStreamManagerDeps<'a> {
    pub(crate) config: BasemapConfigView<'a>,
    /// Initial ISO UTC date (`YYYY-MM-DD`) sourced from global `SceneClock`.
    pub(crate) gibs_date: &'a str,
    pub(crate) disk_cache: Option<Arc<TileDiskCache>>,
    pub(crate) tile_writer: Option<TileWriteHandle>,
    pub(crate) net: Option<Arc<NetContext>>,
    pub(crate) net_init_error: Option<String>,
    pub(crate) offline_mode: bool,
    pub(crate) done_tx: UploadSender,
    pub(crate) wakeup: Wakeup,
    pub(crate) decode_handle: DecodePoolHandle,
    pub(crate) decode_shutdown: CancelToken,
}

/// Coordinates offline bundled + multi-source live HTTP basemap and Pass-2
/// transparent XYZ overlay streaming without owning application-wide storage,
/// shared CPU decode threads, GPU cache, or upload queue state.
pub(crate) struct TileStreamManager {
    active_basemap: BasemapSelection,
    gibs_date: String,
    pub(super) offline_mode: bool,
    pub(super) streaming_paused: bool,
    pub(super) bundled_provider: BundledBasemapProvider,
    pub(super) live_pipeline: Option<LiveTilePipeline>,
    live_pipeline_error: Option<String>,
    pub(super) active_live_spec: Option<LiveBasemapSpec>,
    config_error: Option<String>,
    pub(super) observed_live_tile_bytes: usize,
    pub(super) xyz_overlays: Vec<XyzOverlayLayer>,
    pub(super) next_xyz_overlay_id: u64,
    polar_rim: Arc<PolarRimTracker>,
    polar_revs: [u32; 2],
    polar_fallback_revs: [u32; 2],
    pub(super) wanted_bundled: HashMap<TileKey, TilePriority>,
    pub(super) wanted_live: HashMap<TileKey, TilePriority>,
}

impl Drop for TileStreamManager {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.finish_shutdown();
    }
}

impl TileStreamManager {
    /// Initialize tile-stream orchestration using initial `deps.config`, an
    /// injected fast-lane [`DecodePoolHandle`] + `decode_shutdown` token from
    /// [`crate::scene::SceneState`], and an optional shared SQLite
    /// [`TileDiskCache`].
    pub(crate) fn new(deps: TileStreamManagerDeps<'_>) -> Self {
        let TileStreamManagerDeps {
            config,
            gibs_date,
            disk_cache,
            tile_writer,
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
        let blob_store: Option<Arc<dyn TileBlobStore>> = disk_cache.map(|cache| {
            Arc::new(SqliteBlobStore::new(cache, tile_writer)) as Arc<dyn TileBlobStore>
        });

        let (live_pipeline, live_pipeline_error) = match net {
            Some(net_ctx) => (
                Some(LiveTilePipeline::spawn_with_context(
                    net_ctx,
                    FetcherConfig::default(),
                    blob_store,
                    decode_executor,
                    wakeup,
                )),
                None,
            ),
            None => (
                None,
                if let Some(err) = net_init_error {
                    Some(err)
                } else if offline_mode {
                    None
                } else {
                    Some("network context unavailable".to_owned())
                },
            ),
        };

        let mut manager = Self {
            active_basemap: config.active_basemap,
            gibs_date: gibs_date.to_owned(),
            offline_mode,
            streaming_paused: false,
            bundled_provider,
            live_pipeline,
            live_pipeline_error,
            active_live_spec: None,
            config_error: None,
            observed_live_tile_bytes: 0,
            xyz_overlays: Vec::new(),
            next_xyz_overlay_id: 1,
            polar_rim,
            polar_revs: [0, 0],
            polar_fallback_revs: [0, 0],
            wanted_bundled: HashMap::new(),
            wanted_live: HashMap::new(),
        };

        manager.sync_active_spec(config);
        if manager.is_textured() {
            let scheme = manager.quadtree_config().scheme;
            manager.bundled_provider.seed_roots(scheme);
        }
        manager
    }

    /// Prune stale `wanted_live` keys for removed/hidden streams and push the
    /// full combined active spec list (Pass-1 basemap + visible Pass-2
    /// transparent XYZ overlays) into [`LiveTilePipeline`].
    pub(super) fn sync_pipeline_specs(&mut self) {
        let pass1_source = self
            .active_live_spec
            .as_ref()
            .map(LiveBasemapSpec::source_id);
        self.wanted_live.retain(|key, _| {
            if key.decode_rev == PASS2_XYZ_DECODE_REV {
                self.xyz_overlays.iter().any(|ov| {
                    ov.visible
                        && ov
                            .active_spec
                            .as_ref()
                            .is_some_and(|s| s.source_id() == key.source)
                })
            } else {
                pass1_source == Some(key.source)
            }
        });
        let Some(pipeline) = &self.live_pipeline else {
            return;
        };
        let mut specs: Vec<LiveBasemapSpec> = Vec::with_capacity(1 + self.xyz_overlays.len());
        if let Some(base) = &self.active_live_spec {
            specs.push(base.clone());
        }
        for ov in &self.xyz_overlays {
            if ov.visible
                && let Some(spec) = &ov.active_spec
            {
                specs.push(spec.clone());
            }
        }
        pipeline.set_active_specs(specs);
    }

    /// Pre-seed `scheme` root tiles (`z = 0` + North/South `PolarCap z = 0`)
    /// on the bundled provider and track them in `wanted_bundled` immediately
    /// so `drain_tile_uploads` admits them on the very next frame after a
    /// basemap transition.
    fn seed_bundled_roots(&mut self) {
        let scheme = self.quadtree_config().scheme;
        let planetary = scheme.into_planetary();
        if let Some((cols, rows)) = planetary.grid_dims(0) {
            for y in 0..rows {
                for x in 0..cols {
                    self.wanted_bundled.insert(
                        TileKey::display_quad(
                            SourceId::BUNDLED_BASEMAP,
                            QuadTileId {
                                scheme: planetary,
                                level: 0,
                                x,
                                y,
                            },
                        ),
                        TilePriority::PINNED_ROOT,
                    );
                }
            }
        }
        for north in [true, false] {
            self.wanted_bundled.insert(
                TileKey::display_quad(
                    SourceId::BUNDLED_BASEMAP,
                    QuadTileId {
                        scheme: PlanetaryScheme::PolarCap { north },
                        level: 0,
                        x: 0,
                        y: 0,
                    },
                ),
                TilePriority::PINNED_ROOT,
            );
        }
        self.bundled_provider.seed_roots(scheme);
    }

    /// Reset Pass-1 polar/wanted state and re-seed bundled roots whenever the
    /// active Pass-1 [`SourceId`] changes. Returns `(evict_source, changed)`.
    fn finish_pass1_source_transition(
        &mut self,
        prev_source: SourceId,
    ) -> (Option<SourceId>, bool) {
        let next_source = self.active_source();
        if prev_source == next_source {
            return (None, false);
        }
        let evict_source = (prev_source != SourceId::BUNDLED_BASEMAP).then_some(prev_source);
        self.bundled_provider.cancel_polar_revs();
        self.observed_live_tile_bytes = 0;
        self.polar_revs = [0, 0];
        self.polar_fallback_revs = [0, 0];
        // Retain Pass-2 transparent XYZ overlay wanted keys across Pass-1
        // basemap switches so active reference overlays never blink or stall.
        self.wanted_live
            .retain(|k, _| k.decode_rev == PASS2_XYZ_DECODE_REV);
        self.wanted_bundled.clear();
        if self.is_textured() {
            self.seed_bundled_roots();
        }
        (evict_source, true)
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

    /// Pause or resume background HTTP tile streaming (`Pause / Metered`)
    /// without altering hard `Offline Mode` or blocking warm SQLite disk hits.
    pub(crate) fn set_streaming_paused(&mut self, paused: bool) {
        self.streaming_paused = paused;
        if let Some(pipeline) = &self.live_pipeline {
            pipeline.set_streaming_paused(paused);
        }
    }

    /// Whether the Pass-1 globe body should render textured imagery (`false`
    /// for `EllipsoidOnly`).
    pub(crate) fn is_textured(&self) -> bool {
        self.active_basemap != BasemapSelection::EllipsoidOnly
    }

    /// Whether either Pass-1 basemap tiles or Pass-2 XYZ overlay tiles are
    /// active (ensuring VRAM appetite and scheduling remain active even when
    /// Pass-1 is `EllipsoidOnly`).
    pub(crate) fn has_any_active_tiles(&self) -> bool {
        self.is_textured() || self.has_active_xyz_overlays()
    }

    /// Relative VRAM appetite weight in bytes for proportional budget sharing
    /// in [`crate::scene::SceneState`] (`0` when Pass-1 is `EllipsoidOnly` and
    /// no visible Pass-2 XYZ overlays are active).
    pub(crate) fn appetite_weight_bytes(&self) -> u64 {
        let base_tile = Self::bundled_tile_byte_size();
        let pass1 = if self.is_textured() {
            base_tile.max(self.observed_live_tile_bytes) as u64
        } else {
            0
        };
        let pass2: u64 = self
            .xyz_overlays
            .iter()
            .filter(|ov| ov.visible && ov.active_spec.is_some())
            .map(|ov| base_tile.max(ov.observed_tile_bytes) as u64)
            .fold(0u64, u64::saturating_add);
        pass1.saturating_add(pass2)
    }

    /// Active Pass-1 primary [`SourceId`] passed into `DrawSnapshot::build` and
    /// pinned-root configuration.
    pub(crate) fn active_source(&self) -> SourceId {
        match &self.active_live_spec {
            Some(spec) => spec.source_id(),
            None => SourceId::BUNDLED_BASEMAP,
        }
    }

    /// Pure carrier-routing policy matching the active Pass-1 basemap source
    /// and latest live polar-rim harmonic revisions.
    pub(crate) fn carrier_policy(&self) -> BasemapCarrierPolicy {
        BasemapCarrierPolicy::with_polar_revs(
            self.active_source(),
            self.polar_revs,
            self.polar_fallback_revs,
        )
    }

    /// Poll live polar-rim tracker updates and promote fallback revisions once
    /// the latest harmonic polar root tile is cached in VRAM.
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

    /// Active Pass-1 planetary [`QuadtreeConfig`] matched to the selected
    /// basemap.
    pub(crate) fn quadtree_config(&self) -> QuadtreeConfig {
        match &self.active_live_spec {
            Some(spec) => {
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

    /// Combined visible attribution string covering the active Pass-1 basemap
    /// (unless `EllipsoidOnly`) plus any distinct visible Pass-2 XYZ overlays.
    pub(crate) fn attribution(&self) -> Option<String> {
        let mut parts: Vec<&str> = Vec::new();
        let base_attr = match self.active_basemap {
            BasemapSelection::EllipsoidOnly => None,
            BasemapSelection::BundledBlueMarble => Some(BUNDLED_ATTRIBUTION),
            _ => match &self.active_live_spec {
                Some(spec) => Some(spec.attribution()),
                None => Some(BUNDLED_ATTRIBUTION),
            },
        };
        if let Some(a) = base_attr {
            parts.push(a);
        }
        for ov in &self.xyz_overlays {
            if !ov.visible {
                continue;
            }
            let attr = ov
                .active_spec
                .as_ref()
                .map(LiveBasemapSpec::attribution)
                .filter(|s| !s.is_empty())
                .or_else(|| (!ov.attribution.is_empty()).then_some(ov.attribution.as_str()));
            if let Some(a) = attr
                && !parts.contains(&a)
            {
                parts.push(a);
            }
        }
        (!parts.is_empty()).then(|| parts.join(" | "))
    }

    /// Snapshot toolbar-visible Pass-1 live streaming / config error state
    /// (isolated per-source so failing Pass-2 overlays never mark Pass-1
    /// offline).
    pub(crate) fn status_snapshot(&self) -> BasemapStatusSnapshot {
        let stream = match (&self.live_pipeline, &self.active_live_spec) {
            (Some(pipeline), Some(spec)) => {
                LiveStreamStatus::from(pipeline.status_for_source(spec.source_id()))
            }
            _ => LiveStreamStatus::default(),
        };
        BasemapStatusSnapshot {
            stream,
            live_pipeline_error: self.live_pipeline_error.clone(),
            config_error: self.config_error.clone(),
            offline_mode: self.offline_mode,
            streaming_paused: self.streaming_paused,
        }
    }

    /// Total active (`in_flight + queued`) remote tile transfers across the
    /// active Pass-1 live basemap and any visible Pass-2 XYZ overlays.
    pub(crate) fn active_network_transfers(&self) -> usize {
        if self.offline_mode {
            return 0;
        }
        let Some(pipeline) = self.live_pipeline.as_ref() else {
            return 0;
        };
        let mut total = self.active_live_spec.as_ref().map_or(0, |spec| {
            let s = pipeline.status_for_source(spec.source_id());
            s.in_flight.saturating_add(s.queued)
        });
        for ov in &self.xyz_overlays {
            if ov.visible
                && let Some(spec) = ov.active_spec.as_ref()
            {
                let s = pipeline.status_for_source(spec.source_id());
                total = total.saturating_add(s.in_flight.saturating_add(s.queued));
            }
        }
        total
    }

    /// Borrow both active prioritized wanted maps (live + bundled/polar
    /// fallback) without duplicating them into a merged collection.
    pub(crate) fn wanted_tile_sets(&self) -> [WantedTileSet<'_>; 2] {
        [
            WantedTileSet::Prioritized(&self.wanted_live),
            WantedTileSet::Prioritized(&self.wanted_bundled),
        ]
    }

    /// Update observed live tile byte size from an upload batch so VRAM
    /// appetite budgeting accounts for 512 px / `@2x` Pass-1 and Pass-2 XYZ
    /// tiles cleanly.
    pub(crate) fn record_upload_report(&mut self, report: &UploadBatchReport) {
        if let Some(spec) = &self.active_live_spec {
            let max_bytes = report.max_tile_bytes_for_stream(StreamKey::display(spec.source_id()));
            if max_bytes > 0 {
                self.observed_live_tile_bytes = self.observed_live_tile_bytes.max(max_bytes);
            }
        }
        for ov in &mut self.xyz_overlays {
            if let Some(spec) = &ov.active_spec {
                let max_bytes =
                    report.max_tile_bytes_for_stream(StreamKey::display(spec.source_id()));
                if max_bytes > 0 {
                    ov.observed_tile_bytes = ov.observed_tile_bytes.max(max_bytes);
                }
            }
        }
    }

    /// Retry failed/offline Pass-1 live tile requests immediately (isolated to
    /// Pass-1 when active, or all active sources as fallback).
    pub(crate) fn retry_live(&self) {
        if let Some(pipeline) = &self.live_pipeline {
            if let Some(spec) = &self.active_live_spec {
                pipeline.retry_failed_source(spec.source_id());
            } else {
                pipeline.retry_failed();
            }
        }
    }

    /// Synchronize the active `NASA GIBS VIIRS` date with global `SceneClock`,
    /// returning explicit eviction intent when the active live source changes.
    /// Always updates the stored date so switching to `NasaGibsViirs` later
    /// immediately uses the latest `SceneClock` date.
    pub(crate) fn sync_gibs_date(&mut self, date: &str) -> BasemapSyncOutcome {
        self.gibs_date = date.to_owned();
        if self.active_basemap != BasemapSelection::NasaGibsViirs {
            return BasemapSyncOutcome {
                changed: false,
                evict_source: None,
                evict_pass2_sources: Vec::new(),
                evict_polar_revs: false,
            };
        }
        let prev_source = self.active_source();
        let prev_spec = self.active_live_spec.clone();
        let empty_xyz = XyzSettings::default();
        self.sync_active_spec(BasemapConfigView {
            active_basemap: BasemapSelection::NasaGibsViirs,
            xyz: &empty_xyz,
        });
        let (evict_source, evict_polar_revs) = self.finish_pass1_source_transition(prev_source);
        BasemapSyncOutcome {
            changed: evict_polar_revs || prev_spec != self.active_live_spec,
            evict_source,
            evict_pass2_sources: Vec::new(),
            evict_polar_revs,
        }
    }

    /// Synchronize Pass-1 basemap and all active Pass-2 XYZ overlays with
    /// updated [`BasemapConfigView`] (picking up edited BYOK API keys),
    /// returning explicit eviction intent so the caller (`SceneState`) owns
    /// GPU cache and upload queue purging.
    pub(crate) fn sync_settings(&mut self, config: BasemapConfigView<'_>) -> BasemapSyncOutcome {
        let prev_source = self.active_source();
        let prev_mode = self.active_basemap;
        let prev_spec = self.active_live_spec.clone();
        self.active_basemap = config.active_basemap;

        let (overlays_changed, evict_pass2_sources) = self.refresh_xyz_overlay_specs(config.xyz);
        self.sync_active_spec(config);

        let (evict_source, evict_polar_revs) = self.finish_pass1_source_transition(prev_source);
        if !evict_polar_revs && prev_mode != self.active_basemap && self.is_textured() {
            self.seed_bundled_roots();
        }

        BasemapSyncOutcome {
            changed: evict_polar_revs
                || prev_mode != self.active_basemap
                || prev_spec != self.active_live_spec
                || overlays_changed,
            evict_source,
            evict_pass2_sources,
            evict_polar_revs,
        }
    }

    fn sync_active_spec(&mut self, config: BasemapConfigView<'_>) {
        match spec_from_config(config, &self.gibs_date) {
            Ok(spec) => {
                self.config_error = None;
                if self.live_pipeline.is_some() {
                    let prev_id = self
                        .active_live_spec
                        .as_ref()
                        .map(LiveBasemapSpec::source_id);
                    let next_id = spec.as_ref().map(LiveBasemapSpec::source_id);
                    self.active_live_spec = spec;
                    if prev_id != next_id {
                        self.polar_rim.reset_for_source(next_id);
                    }
                } else {
                    self.active_live_spec = None;
                    self.polar_rim.reset_for_source(None);
                }
            }
            Err(err) => {
                self.config_error = Some(err.to_string());
                self.active_live_spec = None;
                self.polar_rim.reset_for_source(None);
            }
        }
        self.sync_pipeline_specs();
    }

    /// Reconcile both background providers after GPU tile uploads complete.
    pub(crate) fn reconcile_providers(
        &mut self,
        gpu_cache: &GpuTileCache,
        pending_uploads: &PendingUploads,
    ) {
        let queued_uploads = pending_uploads.queued_keys_snapshot();
        let is_ready = |k: &TileKey| gpu_cache.contains(k) || queued_uploads.contains(k);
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
