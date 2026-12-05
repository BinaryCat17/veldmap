//! Scene, tile-upload, and two-lane decode-pool orchestration (`SceneState`).
//!
//! Owns the GPU tile cache, bounded upload queue, shared two-lane CPU decode
//! pool (`TwoLaneDecodePool`), shared [`NetContext`], [`TileStreamManager`],
//! raster [`OverlayManager`], GeoJSON [`VectorManager`], interactive geodesic
//! [`MeasureSession`], Cloud/STAC [`StacSession`], off-UI-thread
//! [`AnalyticsController`], cached immutable `DrawSnapshot`, and monotonic
//! `scene_generation`.

mod frame;
#[cfg(test)]
mod offline_tests;
mod vram;

use std::path::Path;
use std::sync::Arc;

use veldmap_core::budget::MemoryBudget;
use veldmap_core::clock::{SceneClock, SceneTemporalMode, UtcDate};
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::{SourceId, StreamKey, TileStreamSpec};
use veldmap_net::{
    CatalogCacheStore, CatalogProvider, CogHeaderCache, EarthSearchCatalogConfig,
    EarthSearchCatalogProvider, NetConfig, NetContext, StacClient,
};
use veldmap_raster::{TwoLaneDecodePool, TwoLaneDecodePoolConfig};
use veldmap_storage::{CatalogDiskCache, TileDiskCache};

use crate::analytics::{AnalyticsController, WeightMode};
use crate::basemap::{
    PASS2_XYZ_DECODE_REV, TileStreamManager, TileStreamManagerDeps, XyzOverlayEdit, XyzOverlayId,
    XyzOverlayOpenSpec,
};
use crate::export::{
    GeoTiffCompressionChoice, GeoTiffExportBounds, GeoTiffExportController, GeoTiffExportOutcome,
    GeoTiffExportPreview, preview_geotiff_export,
};
use crate::gpu_tiles::{GpuTileCache, PendingUploads, UploadChannelClosed};
use crate::layers::{
    CatalogProviderRegistry, CrsOverride, CursorReadout, DEFAULT_CATALOG_PROVIDER_ID, LayerId,
    LocalBandMathSpec, OpenOverlayRequest, OverlayEdit, OverlayIoEvent, OverlayManager,
    OverlayManagerDeps, OverlayMutation, RemoteBandMathRequest, RemoteCogRequest,
};
use crate::measure::MeasureSession;
use crate::omnibar::GeocoderController;
use crate::stac::{SqliteCatalogCacheStore, StacSession};
use crate::storage::settings::{BasemapConfigView, XyzSettings};
use crate::tile_writer::TileWriteWorker;
use crate::vectors::{
    OpenVectorRequest, ProjectedEditHandle, VectorEdit, VectorEditSession, VectorEditTool,
    VectorEditorSummary, VectorIoEvent, VectorLayerId, VectorManager, VectorStyle, is_vector_path,
};

pub(crate) use self::frame::SceneRepaintHint;
use self::frame::{CachedFrameSnapshot, FrameState};
use self::vram::VramBudgetState;

/// Unified breakdown of all active remote/HTTP transfers across the live scene.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SceneNetworkActivity {
    pub(crate) basemap: usize,
    pub(crate) catalog_mosaic: usize,
    pub(crate) dem_mosaic: usize,
    pub(crate) other_remote: usize,
}

impl SceneNetworkActivity {
    pub(crate) const fn total(self) -> usize {
        self.basemap
            .saturating_add(self.catalog_mosaic)
            .saturating_add(self.dem_mosaic)
            .saturating_add(self.other_remote)
    }
}

/// Unified layer-open specification dispatching every raster layer kind through
/// [`SceneState::open_layer`].
#[derive(Clone, Debug)]
pub(crate) enum LayerOpenSpec {
    LocalRaster {
        path: std::path::PathBuf,
        fly_to: bool,
        visible: bool,
        opacity: f32,
        crs_override: Option<CrsOverride>,
        style: Option<crate::layers::LayerStyleSpec>,
        local_lens: Option<crate::layers::LocalLensSpec>,
        restore_id: Option<u64>,
    },
    RemoteCog(RemoteCogRequest),
    BandMath(RemoteBandMathRequest),
    Timeline(crate::layers::TimelineOpenRequest),
    DemMosaic(crate::layers::DemMosaicOpenRequest),
    CatalogMosaic(crate::layers::CatalogMosaicOpenRequest),
}

/// Outcome of [`SceneState::open_layer`]: either queued for background I/O or
/// synchronously created with a live [`LayerId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenLayerOutcome {
    Queued,
    Opened(LayerId),
}

/// Unified background I/O event drained from both raster and vector managers at
/// the start of each frame.
#[derive(Clone, Debug)]
pub(crate) enum SceneIoEvent {
    Raster(OverlayIoEvent),
    Vector(VectorIoEvent),
    GeoTiffExported(Result<GeoTiffExportOutcome, String>),
}

/// Startup/runtime network availability policy for [`SceneState`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OfflinePolicy {
    /// Normal online startup (`NetContext` initialized immediately).
    #[default]
    Online,
    /// Runtime Offline Mode (`settings.offline_mode == true`): initializes
    /// `NetContext` with `NetworkGate` closed (`start_offline: true`, zero
    /// outgoing HTTP/DNS) so warm SQLite caches serve immediately and toggling
    /// back online requires no hot-plugging.
    RuntimeOffline,
    /// Startup air-gap lock (`--offline` CLI flag or `VELDMAP_OFFLINE=1`):
    /// `NetContext::new` is never constructed and toggling online is
    /// permanently forbidden for the lifetime of this process.
    AirGapped,
}

impl OfflinePolicy {
    pub(crate) const fn from_flags(offline_locked: bool, settings_offline: bool) -> Self {
        if offline_locked {
            Self::AirGapped
        } else if settings_offline {
            Self::RuntimeOffline
        } else {
            Self::Online
        }
    }

    pub(crate) const fn is_offline(self) -> bool {
        !matches!(self, Self::Online)
    }

    pub(crate) const fn is_locked(self) -> bool {
        matches!(self, Self::AirGapped)
    }
}

/// Coordinates tile caches, bounded GPU uploads, shared two-lane CPU decode
/// threads, active basemap + raster/vector overlay scheduling, cursor probes,
/// and cached frame snapshots.
pub(crate) struct SceneState {
    offline_locked: bool,
    offline_mode: bool,
    scene_clock: SceneClock,
    gpu_tile_cache: GpuTileCache,
    vram_budget: VramBudgetState,
    pending_uploads: PendingUploads,
    decode_shutdown: CancelToken,
    decode_pool: Option<TwoLaneDecodePool>,
    net: Option<Arc<NetContext>>,
    catalog_providers: CatalogProviderRegistry,
    basemap: TileStreamManager,
    overlays: OverlayManager,
    tile_writer: Option<TileWriteWorker>,
    vectors: VectorManager,
    vector_edit: VectorEditSession,
    measure: MeasureSession,
    stac: StacSession,
    geocoder: GeocoderController,
    analytics: AnalyticsController,
    geotiff_export: GeoTiffExportController,
    inspect_vectors: Vec<crate::vectors::InspectedVectorHit>,
    cached_snapshot: Option<CachedFrameSnapshot>,
    scene_generation: u64,
    active_frame: Option<FrameState>,
}

impl SceneState {
    /// Initialize GPU/upload caches, the shared [`NetContext`] (omitted
    /// entirely under [`OfflinePolicy::AirGapped`], offline-gated under
    /// [`OfflinePolicy::RuntimeOffline`]), the shared two-lane CPU decode pool,
    /// basemap streaming, local + remote raster overlay management, STAC
    /// controller, analytics controller, and the GeoJSON vector manager from
    /// startup `budget` and persisted `settings`.
    pub(crate) fn new(
        basemap_config: BasemapConfigView<'_>,
        gpu_tile_cache_override_bytes: Option<usize>,
        disk_cache: Option<Arc<TileDiskCache>>,
        catalog_cache: Option<Arc<CatalogDiskCache>>,
        wakeup: Wakeup,
        budget: &MemoryBudget,
        offline_policy: OfflinePolicy,
    ) -> Result<Self, UploadChannelClosed> {
        let pending_uploads = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
        let done_tx = pending_uploads.sender().ok_or(UploadChannelClosed)?;

        let offline_locked = offline_policy.is_locked();
        let offline_mode = offline_policy.is_offline();

        // Air-gap startup invariant (`--offline` / `VELDMAP_OFFLINE=1`):
        // `NetContext::new` is NEVER constructed (zero Tokio runtime, sockets,
        // or DNS threads). Under `RuntimeOffline`, `NetContext` is initialized
        // with `NetworkGate` closed (`start_offline: true`) so zero HTTP/DNS
        // occurs while warm SQLite caches serve immediately and toggling back
        // online requires no hot-plugging.
        let (net, net_init_error) = if offline_locked {
            (None, None)
        } else {
            let mut net_cfg = NetConfig::from_budget(budget);
            net_cfg.start_offline = offline_mode;
            match NetContext::new(net_cfg) {
                Ok(ctx) => (Some(Arc::new(ctx)), None),
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to initialize shared NetContext");
                    (None, Some(err.to_string()))
                }
            }
        };

        let decode_shutdown = CancelToken::new();
        let mut decode_cfg = TwoLaneDecodePoolConfig::from_budget(budget);
        decode_cfg.fast.worker_count = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(2)
            .clamp(2, 4);
        let decode_pool = TwoLaneDecodePool::spawn(decode_cfg, decode_shutdown.clone());
        let (tile_writer, tile_write_handle) = match &disk_cache {
            Some(disk) => {
                let (worker, handle) =
                    TileWriteWorker::spawn(Arc::clone(disk), decode_shutdown.clone());
                (Some(worker), Some(handle))
            }
            None => (None, None),
        };

        let scene_clock = SceneClock::recent_live();
        let initial_gibs_date = scene_clock.active_date_iso();
        let basemap = TileStreamManager::new(TileStreamManagerDeps {
            config: basemap_config,
            gibs_date: &initial_gibs_date,
            disk_cache: disk_cache.clone(),
            tile_writer: tile_write_handle.clone(),
            net: net.clone(),
            net_init_error,
            offline_mode,
            done_tx: done_tx.clone(),
            wakeup: Arc::clone(&wakeup),
            decode_handle: decode_pool.fast_handle(),
            decode_shutdown: decode_shutdown.clone(),
        });
        let vectors = VectorManager::new(Arc::clone(&wakeup), decode_shutdown.clone());
        let stac = StacSession::new(net.clone(), Arc::clone(&wakeup), decode_shutdown.clone());
        let analytics = AnalyticsController::new(Arc::clone(&wakeup), decode_shutdown.clone());
        let geotiff_export =
            GeoTiffExportController::new(Arc::clone(&wakeup), decode_shutdown.clone());
        let sqlite_catalog_adapter =
            catalog_cache.map(|c| Arc::new(SqliteCatalogCacheStore::new(c)));
        let cog_header_cache: Option<Arc<dyn CogHeaderCache>> = sqlite_catalog_adapter
            .as_ref()
            .map(|adapter| Arc::clone(adapter) as Arc<dyn CogHeaderCache>);
        if let (Some(net_ctx), Some(cache)) = (&net, &cog_header_cache) {
            net_ctx.set_cog_header_cache(Some(Arc::clone(cache)));
        }
        let catalog_cache_store: Option<Arc<dyn CatalogCacheStore>> =
            sqlite_catalog_adapter.map(|adapter| adapter as Arc<dyn CatalogCacheStore>);
        let overlays = OverlayManager::new(OverlayManagerDeps {
            budget: *budget,
            disk_cache,
            tile_writer: tile_write_handle,
            net: net.clone(),
            cog_header_cache,
            fast_pool: decode_pool.fast_handle(),
            bulk_pool: decode_pool.bulk_handle(),
            done_tx,
            wakeup: Arc::clone(&wakeup),
            shutdown: decode_shutdown.clone(),
        });
        let geocoder = GeocoderController::new(
            net.clone(),
            catalog_cache_store.clone(),
            wakeup,
            decode_shutdown.clone(),
        );
        // Always construct `EarthSearchCatalogProvider` (with `client: None`
        // under `--offline` air-gap mode) so warm `catalog.sqlite3` pages
        // remain readable offline.
        let default_catalog_provider: Arc<dyn CatalogProvider> =
            Arc::new(EarthSearchCatalogProvider::new(
                net.as_ref().map(|ctx| StacClient::new(Arc::clone(ctx))),
                EarthSearchCatalogConfig::default(),
                catalog_cache_store.clone(),
            ));

        let vram_budget =
            VramBudgetState::new(budget.gpu_tile_cache_bytes, gpu_tile_cache_override_bytes);
        let mut scene = Self {
            offline_locked,
            offline_mode,
            scene_clock,
            gpu_tile_cache: GpuTileCache::new(vram_budget.total_budget_bytes()),
            vram_budget,
            pending_uploads,
            decode_shutdown,
            decode_pool: Some(decode_pool),
            net,
            catalog_providers: CatalogProviderRegistry::new(),
            basemap,
            overlays,
            tile_writer,
            vectors,
            vector_edit: VectorEditSession::default(),
            measure: MeasureSession::default(),
            stac,
            geocoder,
            analytics,
            geotiff_export,
            inspect_vectors: Vec::new(),
            cached_snapshot: None,
            scene_generation: 1,
            active_frame: None,
        };
        scene.set_catalog_provider(default_catalog_provider);
        scene.sync_pinned_root_streams();
        Ok(scene)
    }

    /// Return whether Offline Mode is currently active (either air-gap locked
    /// or runtime toggled).
    pub(crate) const fn is_offline(&self) -> bool {
        self.offline_mode
    }

    /// Return whether this process is permanently air-gap locked offline via
    /// `--offline` or `VELDMAP_OFFLINE=1`.
    pub(crate) const fn is_offline_locked(&self) -> bool {
        self.offline_locked
    }

    /// Return whether a [`NetContext`] has been constructed for this scene.
    #[cfg(test)]
    pub(crate) fn has_net_context(&self) -> bool {
        self.net.is_some()
    }

    /// Return the global [`SceneClock`] state (active UTC timestamp,
    /// `SinglePass` vs `CloudFreeComposite` provenance mode, pinned A↔B
    /// comparison state, and ephemeral `Pause / Metered` flag).
    pub(crate) const fn scene_clock(&self) -> SceneClock {
        self.scene_clock
    }

    /// Return cumulative HTTP response payload bytes received during this
    /// session across all live tile, COG range, and STAC/catalog requests.
    pub(crate) fn received_bytes(&self) -> u64 {
        self.net.as_ref().map_or(0, |net| net.received_bytes())
    }

    /// Unified breakdown of all active remote/HTTP transfers across basemap,
    /// Pass-2 XYZ overlays, catalog mosaics, DEM mosaics, STAC search, and
    /// standalone remote rasters/timelines.
    pub(crate) fn network_activity(&self) -> SceneNetworkActivity {
        if self.offline_mode {
            return SceneNetworkActivity::default();
        }
        let basemap = self.basemap.active_network_transfers();
        let (catalog_mosaic, dem_mosaic, mut other_remote) =
            self.overlays.remote_network_activity();
        if self.stac.is_searching() {
            other_remote = other_remote.saturating_add(1);
        }
        SceneNetworkActivity {
            basemap,
            catalog_mosaic,
            dem_mosaic,
            other_remote,
        }
    }

    /// Apply Pass-1, Pass-2, and polar-rim GPU/upload cache evictions reported
    /// by a [`crate::basemap::BasemapSyncOutcome`], returning `outcome.changed`.
    fn apply_basemap_evictions(&mut self, outcome: crate::basemap::BasemapSyncOutcome) -> bool {
        if let Some(evict) = outcome.evict_source {
            self.purge_source_decode_rev(evict, 0);
        }
        for src in outcome.evict_pass2_sources {
            self.purge_source_decode_rev(src, PASS2_XYZ_DECODE_REV);
        }
        if outcome.evict_polar_revs {
            self.purge_stale_polar_caches();
        }
        if outcome.changed {
            // Drop cached snapshot & old `carrier_keys` immediately so stale
            // Pass-1 tiles from the previous basemap/scheme are never retained
            // in `protected` during the next frame's `drain_tile_uploads`.
            self.cached_snapshot = None;
            // Purge non-polar bundled fallback tiles belonging to the inactive
            // planetary scheme (e.g. WebMercator bundled fallback left over
            // after switching from EOX to Geodetic BundledBlueMarble).
            let stale_bundled_scheme = match self.basemap.quadtree_config().scheme {
                veldmap_core::tile::GlobeScheme::Geodetic => {
                    veldmap_core::tile::TileScheme::WebMercator
                }
                veldmap_core::tile::GlobeScheme::WebMercator => {
                    veldmap_core::tile::TileScheme::Geodetic
                }
            };
            let is_stale_bundled = |k: &veldmap_core::tile::TileKey| {
                k.source == SourceId::BUNDLED_BASEMAP
                    && k.decode_rev == 0
                    && k.scheme == stale_bundled_scheme
            };
            self.gpu_tile_cache.remove_where(is_stale_bundled);
            self.pending_uploads.clear_where(is_stale_bundled);
        }
        outcome.changed
    }

    /// Toggle runtime Offline Mode.
    ///
    /// - Under [`OfflinePolicy::AirGapped`], switching online returns `Err`.
    /// - Switching Online ↔ Offline flips [`NetContext::set_offline`], cancelling
    ///   outgoing HTTP jobs while keeping warm SQLite caches serving.
    pub(crate) fn set_offline_mode(&mut self, offline: bool) -> Result<bool, String> {
        if self.offline_locked {
            if offline {
                return Ok(false);
            }
            return Err(
                "Offline Mode is locked by --offline / VELDMAP_OFFLINE for this session."
                    .to_owned(),
            );
        }
        if self.offline_mode == offline {
            return Ok(false);
        }
        if !offline && self.net.is_none() {
            return Err("Network context failed to initialize at startup.".to_owned());
        }

        self.offline_mode = offline;
        if let Some(net) = &self.net {
            net.set_offline(offline);
        }
        self.basemap.set_offline_mode(offline);
        if offline {
            self.stac.cancel();
            self.geocoder.cancel();
        }
        self.overlays.on_offline_mode_changed(offline);
        self.mark_dirty();
        if !offline {
            self.reconcile_providers();
        }
        Ok(true)
    }

    /// Toggle ephemeral `Pause / Metered` background auto-streaming on
    /// [`SceneClock`] without flipping [`NetContext::set_offline`] or modifying
    /// persistent `settings.offline_mode`.
    ///
    /// While paused (and online), background basemap/XYZ tiles, `CatalogMosaic`
    /// discovery/opens, `DemMosaic` geocells, remote `Timeline` epochs, remote
    /// COG tile prefetches, and background `BandStats` are halted (serving warm
    /// caches only), whereas explicit user actions (STAC Search, Enter-only
    /// Geocode, Click-to-Inspect, Analytics, GeoTIFF Export, Open Remote URL)
    /// remain unblocked.
    pub(crate) fn set_scene_clock_paused(&mut self, paused: bool) -> Result<bool, String> {
        if self.offline_locked {
            return Ok(false);
        }
        if !self.scene_clock.set_auto_stream_paused(paused) {
            return Ok(false);
        }
        self.basemap.set_streaming_paused(paused);
        self.overlays.set_auto_stream_paused(paused);
        self.mark_dirty();
        if !paused {
            self.reconcile_providers();
        }
        Ok(true)
    }

    /// Update the active [`SceneClock`] UTC date and synchronize both dated
    /// basemaps (`NASA GIBS {time}`) and all loaded dated `Timeline` layers.
    pub(crate) fn set_scene_clock_date(&mut self, date: UtcDate) -> bool {
        let clock_changed = self.scene_clock.set_active_date(date);
        let iso = self.scene_clock.active_date_iso();
        let basemap_outcome = self.basemap.sync_gibs_date(&iso);
        let basemap_changed = self.apply_basemap_evictions(basemap_outcome);
        let timelines_changed = self.overlays.sync_timelines_to_scene_date(date);
        let mosaics_changed = self.overlays.sync_mosaics_to_scene_clock(self.scene_clock);
        if basemap_changed || timelines_changed || mosaics_changed {
            self.mark_topology_changed();
        } else if clock_changed {
            self.mark_dirty();
        }
        clock_changed || basemap_changed || timelines_changed || mosaics_changed
    }

    /// Update the active Timeline browse window across live
    /// `CatalogTemporalMosaic` layers for Priority-2 background tick
    /// enrichment.
    pub(crate) fn set_timeline_browse_window(
        &mut self,
        window: Option<(UtcDate, UtcDate)>,
    ) -> bool {
        let changed = self.overlays.sync_mosaics_browse_window(window);
        if changed {
            self.mark_dirty();
        }
        changed
    }

    /// Update the global [`SceneClock`] temporal provenance mode (`SinglePass`
    /// vs `CloudFreeComposite`) and notify live `CatalogTemporalMosaic` layers.
    pub(crate) fn set_scene_clock_mode(&mut self, mode: SceneTemporalMode) -> bool {
        let changed = self.scene_clock.set_mode(mode);
        let mosaics_changed = self.overlays.sync_mosaics_to_scene_clock(self.scene_clock);
        if mosaics_changed {
            self.mark_topology_changed();
        } else if changed {
            self.mark_dirty();
        }
        changed || mosaics_changed
    }

    /// Pin an `Epoch A <-> Epoch B` comparison on [`SceneClock`] and notify
    /// live `CatalogTemporalMosaic` layers.
    pub(crate) fn pin_scene_clock_comparison(&mut self, date_a: UtcDate, date_b: UtcDate) -> bool {
        let cmp = veldmap_core::clock::SceneEpochComparison::from_dates(date_a, date_b);
        let changed = self.scene_clock.pin_comparison(cmp);
        let mosaics_changed = self.overlays.sync_mosaics_to_scene_clock(self.scene_clock);
        if mosaics_changed {
            self.mark_topology_changed();
        } else if changed {
            self.mark_dirty();
        }
        changed || mosaics_changed
    }

    /// Clear any active [`SceneClock`] comparison and notify live mosaics.
    pub(crate) fn clear_scene_clock_comparison(&mut self) -> bool {
        let changed = self.scene_clock.clear_comparison();
        let mosaics_changed = self.overlays.sync_mosaics_to_scene_clock(self.scene_clock);
        if mosaics_changed {
            self.mark_topology_changed();
        } else if changed {
            self.mark_dirty();
        }
        changed || mosaics_changed
    }

    /// Restore a persisted [`SceneClock`] snapshot (date, provenance mode, and
    /// pinned comparison), synchronizing dated basemaps, timelines, and mosaics
    /// while leaving ephemeral `Pause / Metered` state untouched.
    pub(crate) fn restore_scene_clock(&mut self, clock: SceneClock) {
        let _ = self.set_scene_clock_date(clock.active_date());
        let _ = self.set_scene_clock_mode(clock.mode());
        if let Some(cmp) = clock.comparison() {
            let _ = self.pin_scene_clock_comparison(cmp.epoch_a_date(), cmp.epoch_b_date());
        } else {
            let _ = self.clear_scene_clock_comparison();
        }
    }

    /// Dispatch any raster [`LayerOpenSpec`] through a single entry point,
    /// returning [`OpenLayerOutcome::Queued`] for async opens or
    /// [`OpenLayerOutcome::Opened`] for synchronous layers (`Timeline`,
    /// `DemMosaic`, `CatalogMosaic`).
    pub(crate) fn open_layer(&mut self, spec: LayerOpenSpec) -> Result<OpenLayerOutcome, String> {
        match spec {
            LayerOpenSpec::LocalRaster {
                path,
                fly_to,
                visible,
                opacity,
                crs_override,
                style,
                local_lens,
                restore_id,
            } => {
                self.begin_open_overlay(OpenOverlayRequest {
                    path: &path,
                    fly_to,
                    visible,
                    opacity,
                    crs_override,
                    style,
                    local_lens,
                    restore_id,
                })?;
                Ok(OpenLayerOutcome::Queued)
            }
            LayerOpenSpec::RemoteCog(req) => {
                self.begin_open_remote_cog(req)?;
                Ok(OpenLayerOutcome::Queued)
            }
            LayerOpenSpec::BandMath(req) => {
                self.begin_open_remote_band_math(req)?;
                Ok(OpenLayerOutcome::Queued)
            }
            LayerOpenSpec::Timeline(req) => self.open_timeline(req).map(OpenLayerOutcome::Opened),
            LayerOpenSpec::DemMosaic(req) => {
                self.open_dem_mosaic(req).map(OpenLayerOutcome::Opened)
            }
            LayerOpenSpec::CatalogMosaic(req) => {
                self.open_catalog_mosaic(req).map(OpenLayerOutcome::Opened)
            }
        }
    }

    /// Open a live Sentinel-2 L2A `CatalogTemporalMosaic` layer synced to the
    /// active [`SceneClock`].
    pub(crate) fn open_catalog_mosaic(
        &mut self,
        request: crate::layers::CatalogMosaicOpenRequest,
    ) -> Result<LayerId, String> {
        let (id, mutation) = self
            .overlays
            .open_catalog_mosaic(request, self.scene_clock)?;
        self.apply_overlay_mutation(mutation);
        Ok(id)
    }

    /// Sync [`SceneClock`] (and dated `NASA GIBS` basemaps / sibling timelines)
    /// to a timeline layer's newly selected active epoch date, if ISO-dated.
    pub(crate) fn sync_clock_from_timeline(&mut self, id: LayerId) -> bool {
        let Some(date) = self.overlays.timeline_active_date(id) else {
            return false;
        };
        self.set_scene_clock_date(date)
    }

    fn pinned_root_streams(&self) -> Vec<StreamKey> {
        let mut streams = vec![
            StreamKey::display(self.basemap.active_source()),
            StreamKey::display(SourceId::BUNDLED_BASEMAP),
        ];
        self.overlays.extend_pinned_root_streams(&mut streams);
        streams
    }

    fn sync_pinned_root_streams(&self) {
        let streams = self.pinned_root_streams();
        self.pending_uploads.set_pinned_root_streams(&streams);
    }

    /// Bump `scene_generation` after internal basemap, layer, or upload state
    /// changes.
    pub(super) fn mark_dirty(&mut self) {
        self.scene_generation = self.scene_generation.wrapping_add(1);
    }

    fn mark_dirty_if(&mut self, changed: bool) -> bool {
        if changed {
            self.mark_dirty();
        }
        changed
    }

    /// Purge a superseded/removed source from both GPU VRAM and pending uploads.
    fn purge_source_caches(&mut self, src: SourceId) {
        self.gpu_tile_cache.remove_source(src);
        self.pending_uploads.clear_source(src);
    }

    /// Purge strictly one `decode_rev` partition of `src` (so Pass-1 basemap
    /// eviction at `decode_rev == 0` never evicts Pass-2 premultiplied-alpha
    /// tiles at `PASS2_XYZ_DECODE_REV`, and vice versa).
    fn purge_source_decode_rev(&mut self, src: SourceId, decode_rev: u32) {
        let pred = |k: &veldmap_core::tile::TileKey| k.source == src && k.decode_rev == decode_rev;
        self.gpu_tile_cache.remove_where(pred);
        self.pending_uploads.clear_where(pred);
    }

    /// Re-sync pinned root streams and bump `scene_generation` after basemap or
    /// overlay topology changes.
    fn mark_topology_changed(&mut self) {
        self.sync_pinned_root_streams();
        self.mark_dirty();
    }

    /// Monotonic generation bumped on every scene / layer / vector mutation.
    pub(crate) fn scene_generation(&self) -> u64 {
        self.scene_generation
    }

    /// Read-only access to the planetary tile-stream coordinator (all mutations
    /// stay on `SceneState` to preserve `scene_generation` and cache invariants).
    pub(crate) fn basemap(&self) -> &TileStreamManager {
        &self.basemap
    }

    /// Add a Pass-2 transparent XYZ tile overlay and mark the scene dirty.
    pub(crate) fn add_xyz_overlay(
        &mut self,
        open: XyzOverlayOpenSpec,
        xyz_settings: &XyzSettings,
    ) -> XyzOverlayId {
        let id = self.basemap.add_xyz_overlay(open, xyz_settings);
        self.mark_topology_changed();
        id
    }

    /// Apply a UI edit to a Pass-2 transparent XYZ overlay, purging any
    /// removed Pass-2 source partition and bumping `scene_generation`.
    pub(crate) fn edit_xyz_overlay(&mut self, id: XyzOverlayId, edit: XyzOverlayEdit) -> bool {
        let mutation = self.basemap.edit_xyz_overlay(id, edit);
        if let Some(src) = mutation.evict_pass2_source {
            self.purge_source_decode_rev(src, PASS2_XYZ_DECODE_REV);
        }
        if mutation.changed {
            if matches!(
                edit,
                XyzOverlayEdit::SetVisible(_) | XyzOverlayEdit::Remove | XyzOverlayEdit::Retry
            ) {
                self.reconcile_providers();
            }
            self.mark_dirty();
        }
        mutation.changed
    }

    /// Read-only access to the raster overlay manager.
    pub(crate) fn overlays(&self) -> &OverlayManager {
        &self.overlays
    }

    /// Read-only access to the GeoJSON vector overlay manager.
    pub(crate) fn vectors(&self) -> &VectorManager {
        &self.vectors
    }

    /// Read-only access to the interactive geodesic measurement session.
    pub(crate) fn measure(&self) -> &MeasureSession {
        &self.measure
    }

    /// Read-only access to the STAC catalog & AOI controller.
    pub(crate) fn stac(&self) -> &StacSession {
        &self.stac
    }

    /// Read-only access to the off-UI-thread Analytics controller.
    pub(crate) fn analytics(&self) -> &AnalyticsController {
        &self.analytics
    }

    /// Read-only access to the off-UI-thread Float32 GeoTIFF export controller.
    pub(crate) fn geotiff_export(&self) -> &GeoTiffExportController {
        &self.geotiff_export
    }

    /// Clear any previous GeoTIFF export outcome banner when reopening the modal.
    pub(crate) fn clear_geotiff_export_outcome(&mut self) {
        self.geotiff_export.clear_last_outcome();
    }

    /// Cancel any in-flight Float32 GeoTIFF export job.
    pub(crate) fn cancel_geotiff_export(&mut self) {
        self.geotiff_export.cancel();
    }

    /// Compute upfront pre-flight preview (dimensions, Float32 byte estimate,
    /// CRS/PRJ note, warnings or guardrail blocks) for a Float32 GeoTIFF export.
    pub(crate) fn preview_geotiff_export(
        &self,
        layer_id: LayerId,
        bounds: GeoTiffExportBounds,
        viewport_bbox: Option<[f64; 4]>,
    ) -> Result<GeoTiffExportPreview, String> {
        let target = self.overlays.snapshot_layer_for_geotiff_export(layer_id)?;
        let aoi_table = match bounds {
            GeoTiffExportBounds::ActiveAoi(vec_id) => self.vectors.table(vec_id),
            _ => None,
        };
        Ok(preview_geotiff_export(
            &target,
            bounds,
            aoi_table.as_deref(),
            viewport_bbox,
        ))
    }

    /// Start an off-UI-thread streaming Float32 GeoTIFF export to `output_path`.
    pub(crate) fn start_geotiff_export(
        &mut self,
        layer_id: LayerId,
        output_path: std::path::PathBuf,
        bounds: GeoTiffExportBounds,
        compression: GeoTiffCompressionChoice,
        viewport_bbox: Option<[f64; 4]>,
    ) -> Result<(), String> {
        let target = self.overlays.snapshot_layer_for_geotiff_export(layer_id)?;
        let aoi_table = match bounds {
            GeoTiffExportBounds::ActiveAoi(vec_id) => self.vectors.table(vec_id),
            _ => None,
        };
        self.geotiff_export.start(
            target,
            output_path,
            bounds,
            compression,
            aoi_table,
            viewport_bbox,
        )
    }

    /// Mutate the Analytics controller and mark the scene dirty whenever its
    /// globe highlight geometry revision advances.
    pub(crate) fn mutate_analytics<R>(
        &mut self,
        f: impl FnOnce(&mut AnalyticsController) -> R,
    ) -> R {
        let rev_before = self.analytics.highlight_rev();
        let had_before = self.analytics.draw_highlight_layer().is_some();
        let out = f(&mut self.analytics);
        let rev_after = self.analytics.highlight_rev();
        let had_after = self.analytics.draw_highlight_layer().is_some();
        self.mark_dirty_if(rev_after != rev_before || had_before != had_after);
        out
    }

    /// Start an off-UI-thread 1D single-pixel time-series / inspection scan on
    /// `layer_id` at `point` using `series_range` for temporal catalog layers.
    pub(crate) fn start_pixel_analytics(
        &mut self,
        layer_id: LayerId,
        point: veldmap_core::geo::GeoPoint,
        metric: crate::analytics::AnalyticsMetric,
        series_range: crate::analytics::SeriesRangePreset,
    ) -> Result<(), String> {
        let mut target = self.overlays.snapshot_analytics_target(layer_id)?;
        target.configure_temporal_series(
            false,
            series_range.lookback_days(),
            series_range.max_epochs(),
        );
        self.mutate_analytics(|a| a.start_pixel_series(target, point, metric));
        Ok(())
    }

    /// Start an off-UI-thread multi-polygon AOI zonal statistics / time-series
    /// scan on `layer_id` over polygon vector layer `vector_id`, honoring
    /// `temporal_scope` (`CurrentDate` vs `TimeSeries`) and `series_range`, and
    /// optionally joining native-grid secondary metric passes strictly by
    /// `feature_row_index` with independent missing-layer degradation.
    #[expect(
        clippy::too_many_arguments,
        reason = "AOI zonal analytics dispatch forwards target layer, AOI vector, weighting, metric, temporal scope, range preset, and secondary joins"
    )]
    pub(crate) fn start_zonal_analytics(
        &mut self,
        layer_id: LayerId,
        vector_id: VectorLayerId,
        weighting: WeightMode,
        metric: crate::analytics::AnalyticsMetric,
        temporal_scope: crate::analytics::ZonalTemporalScope,
        series_range: crate::analytics::SeriesRangePreset,
        secondary: Vec<crate::analytics::SecondaryZonalRequest>,
    ) -> Result<(), String> {
        let mut target = self.overlays.snapshot_analytics_target(layer_id)?;
        target.configure_temporal_series(
            temporal_scope == crate::analytics::ZonalTemporalScope::CurrentDate,
            series_range.lookback_days(),
            series_range.max_epochs(),
        );
        let aoi_name = self
            .vectors
            .layer_name(vector_id)
            .ok_or_else(|| "Selected AOI vector layer is no longer loaded".to_owned())?
            .to_owned();
        let table = self
            .vectors
            .table(vector_id)
            .ok_or_else(|| "Selected AOI vector layer is no longer loaded".to_owned())?;

        let mut secondary_passes = Vec::with_capacity(secondary.len());
        let mut missing_secondary = Vec::new();
        for req in secondary {
            match req.layer_id.filter(|&id| id != layer_id) {
                Some(sec_id) => match self.overlays.snapshot_analytics_target(sec_id) {
                    Ok(sec_target) => {
                        secondary_passes.push(crate::analytics::ZonalPassSpec {
                            target: sec_target,
                            metric: req.metric,
                            weighting: req.weighting,
                        });
                    }
                    Err(err) => {
                        missing_secondary.push(crate::analytics::MissingSecondaryMetric {
                            layer_name: req.fallback_layer_name,
                            metric_label: req.metric_label,
                            unit: req.unit,
                            weighting: req.weighting,
                            reason: err,
                        });
                    }
                },
                None => {
                    missing_secondary.push(crate::analytics::MissingSecondaryMetric {
                        layer_name: req.fallback_layer_name,
                        metric_label: req.metric_label,
                        unit: req.unit,
                        weighting: req.weighting,
                        reason: req.missing_reason,
                    });
                }
            }
        }

        let primary = crate::analytics::ZonalPassSpec {
            target,
            metric,
            weighting,
        };
        self.mutate_analytics(|a| {
            a.start_zonal_join(
                primary,
                secondary_passes,
                missing_secondary,
                vector_id,
                aoi_name,
                table,
            )
        });
        Ok(())
    }

    /// Promote a drawn polygon geometry into a retained in-memory vector AOI
    /// layer with a monotonic display name and mark the scene dirty.
    pub(crate) fn add_drawn_polygon_aoi(
        &mut self,
        geometry: veldmap_core::geo::GeoJsonGeometry,
    ) -> (
        VectorLayerId,
        String,
        Option<veldmap_core::geo::FootprintBounds>,
    ) {
        let res = self.vectors.add_drawn_polygon(geometry);
        self.mark_dirty();
        res
    }

    /// Restore an inline persisted `DrawnAoi` draft from `session.json` or
    /// `.veldmap.json` as a live editable vector layer.
    pub(crate) fn restore_inline_draft_vector(
        &mut self,
        spec: crate::vectors::InlineDraftRestoreSpec<'_>,
    ) -> Result<(VectorLayerId, Option<veldmap_core::geo::FootprintBounds>), String> {
        let res = self.vectors.restore_inline_draft(spec)?;
        self.mark_dirty();
        Ok(res)
    }

    /// Mutate the STAC catalog & AOI controller and mark the scene dirty
    /// automatically whenever its visual overlay revision advances.
    pub(crate) fn mutate_stac<R>(&mut self, f: impl FnOnce(&mut StacSession) -> R) -> R {
        let rev_before = self.stac.rev();
        let out = f(&mut self.stac);
        self.mark_dirty_if(self.stac.rev() != rev_before);
        out
    }

    /// Queue a non-blocking remote Cloud-Optimized GeoTIFF open.
    pub(crate) fn begin_open_remote_cog(&self, request: RemoteCogRequest) -> Result<(), String> {
        self.overlays.begin_open_remote_cog(request)
    }

    /// Queue a non-blocking multi-asset STAC Band Math / RGB recipe open.
    pub(crate) fn begin_open_remote_band_math(
        &self,
        request: RemoteBandMathRequest,
    ) -> Result<(), String> {
        self.overlays.begin_open_remote_band_math(request)
    }

    /// Construct a `BandMath` layer from already-loaded local or remote raster
    /// layers and synchronize caches and `scene_generation`.
    pub(crate) fn create_band_math_from_loaded(
        &mut self,
        spec: LocalBandMathSpec,
    ) -> Result<(LayerId, Option<veldmap_core::geo::FootprintBounds>), String> {
        let (id, bounds, mutation) = self.overlays.create_band_math_from_loaded(spec)?;
        let _ = self.apply_overlay_mutation(mutation);
        Ok((id, bounds))
    }

    /// Dynamically adjust `GpuTileCache`'s effective byte cap to account for
    /// the current viewport `OffscreenTarget` + active Band Math scratch pool
    /// VRAM while preserving the hard minimum tile-cache floor.
    pub(super) fn update_viewport_target_vram(&mut self, width_px: u32, height_px: u32) {
        let demand = self.overlays.max_scratch_requirements();
        if self
            .vram_budget
            .update_viewport(width_px, height_px, demand, &mut self.gpu_tile_cache)
        {
            self.mark_dirty();
        }
    }

    fn sync_viewport_target_vram(&mut self) {
        let demand = self.overlays.max_scratch_requirements();
        if self
            .vram_budget
            .sync_demand(demand, &mut self.gpu_tile_cache)
        {
            self.mark_dirty();
        }
    }

    /// Reclaim reserved viewport/scratch VRAM accounting and drop the cached
    /// frame snapshot when the globe viewport collapses to zero area.
    pub(crate) fn on_viewport_collapsed(&mut self) {
        self.update_viewport_target_vram(0, 0);
        self.cached_snapshot = None;
    }

    /// Mutate the geodesic measurement session and mark the scene dirty
    /// automatically whenever its revision advances.
    pub(crate) fn mutate_measure(&mut self, f: impl FnOnce(&mut MeasureSession)) -> bool {
        let rev_before = self.measure.rev();
        f(&mut self.measure);
        self.mark_dirty_if(self.measure.rev() != rev_before)
    }

    /// Update the zoom-invariant CPU cursor readout for `cursor_geo`, cancelling
    /// any in-flight probe when the cursor leaves the globe, and applying
    /// `swipe_filter` when between-layer or intra-layer swipe clips the view.
    pub(crate) fn update_cursor_readout(
        &self,
        cursor_geo: Option<(f64, f64)>,
        swipe_filter: Option<crate::layers::CursorSwipeFilter>,
    ) -> Option<CursorReadout> {
        match cursor_geo {
            Some((lat, lon)) => self.overlays.query_cursor_readout(lat, lon, swipe_filter),
            None => {
                self.overlays.cancel_cursor_readout();
                None
            }
        }
    }

    /// Move a raster overlay to painter's-order index `target_idx` (used when
    /// asynchronously restored layers open out of order).
    pub(crate) fn move_overlay_to_index(&mut self, id: LayerId, target_idx: usize) -> bool {
        let mutation = self.overlays.move_layer_to_index(id, target_idx);
        self.apply_overlay_mutation(mutation)
    }

    /// Queue a non-blocking local raster or vector (`.geojson`, `.json`,
    /// `.gpkg`, `.shp`) open based on path extension.
    pub(crate) fn begin_open_local_path(
        &self,
        path: &Path,
        fly_to: bool,
        crs_override: Option<CrsOverride>,
    ) -> Result<(), String> {
        if is_vector_path(path) {
            self.begin_open_vector(OpenVectorRequest {
                path,
                layer_name: None,
                fly_to,
                visible: true,
                opacity: 1.0,
                outline_only: false,
                style: VectorStyle::default(),
                restore_id: None,
            })
        } else {
            self.begin_open_overlay(OpenOverlayRequest {
                path,
                fly_to,
                visible: true,
                opacity: 1.0,
                crs_override,
                style: None,
                local_lens: None,
                restore_id: None,
            })
        }
    }

    /// Queue a non-blocking local raster overlay open with explicit initial
    /// display/style/CRS options (used by session restoration and local open).
    pub(crate) fn begin_open_overlay(&self, request: OpenOverlayRequest<'_>) -> Result<(), String> {
        self.overlays.begin_open_file(request)
    }

    /// Create and insert a multi-temporal `Timeline` overlay layer, queuing
    /// async opens for its active, comparison reference, and adjacent prefetch
    /// epochs.
    pub(crate) fn open_timeline(
        &mut self,
        request: crate::layers::TimelineOpenRequest,
    ) -> Result<LayerId, String> {
        let (id, mutation) = self.overlays.open_timeline(request)?;
        let _ = self.apply_overlay_mutation(mutation);
        Ok(id)
    }

    /// Create and insert a global virtual DEM mosaic (`DemMosaic`) overlay
    /// layer (`pin_root = false`, streaming `1°×1°` geocells on demand).
    pub(crate) fn open_dem_mosaic(
        &mut self,
        request: crate::layers::DemMosaicOpenRequest,
    ) -> Result<LayerId, String> {
        let (id, mutation) = self.overlays.open_dem_mosaic(request)?;
        let _ = self.apply_overlay_mutation(mutation);
        Ok(id)
    }

    /// Queue a non-blocking vector layer open with explicit initial visibility,
    /// opacity, outline-only mode, persistent style, and optional restore token.
    pub(crate) fn begin_open_vector(&self, request: OpenVectorRequest<'_>) -> Result<(), String> {
        self.vectors.begin_open(request)
    }

    /// Clear all loaded raster overlays, Pass-2 XYZ overlays, and vector layers
    /// (used when replacing the workspace via Load `.veldmap.json` project).
    pub(crate) fn clear_workspace_layers(&mut self) -> bool {
        let overlay_mutation = self.overlays.clear_all();
        let mut changed = self.apply_overlay_mutation(overlay_mutation);
        let removed_xyz = self.basemap.clear_xyz_overlays();
        let xyz_changed = !removed_xyz.is_empty();
        for src in removed_xyz {
            self.purge_source_decode_rev(src, PASS2_XYZ_DECODE_REV);
        }
        self.inspect_vectors.clear();
        self.geotiff_export.clear_last_outcome();
        self.vector_edit.reset_all();
        let vec_changed = self.vectors.clear();
        let analytics_changed = self.analytics.clear();
        if xyz_changed || vec_changed || analytics_changed {
            self.mark_dirty();
            changed = true;
        }
        changed
    }

    /// Return the currently selected vector feature (shared across unified
    /// Click-to-Inspect globe highlighting and Inspector rows).
    pub(crate) fn selected_feature(&self) -> Option<crate::vectors::FeatureRef> {
        self.vectors.selected_feature()
    }

    /// Select or clear the highlighted vector feature on the globe.
    pub(crate) fn select_feature(&mut self, feature: Option<crate::vectors::FeatureRef>) -> bool {
        let changed = self.vectors.select_feature(feature);
        self.mark_dirty_if(changed)
    }

    /// Return the geographic bounds of a loaded vector feature, if any.
    pub(crate) fn vector_feature_bounds(
        &self,
        feature: crate::vectors::FeatureRef,
    ) -> Option<veldmap_core::geo::FootprintBounds> {
        self.vectors.feature_bounds(feature)
    }

    /// Apply or clear the sole ephemeral per-feature analytics choropleth RGBA
    /// table on vector layer `id` (`< 1 ms` `style_rev` slot-1
    /// `queue.write_buffer`, clearing overrides on other vector layers in the
    /// same pass while preserving equality deduplication on `id`; never
    /// persisted).
    pub(crate) fn set_vector_analytics_color_override(
        &mut self,
        id: VectorLayerId,
        colors: Option<Arc<Vec<[u8; 4]>>>,
    ) -> bool {
        let changed = self.vectors.set_analytics_color_override(id, colors);
        self.mark_dirty_if(changed)
    }

    /// Clear ephemeral analytics choropleth color overrides across all loaded
    /// vector layers.
    pub(crate) fn clear_vector_analytics_color_overrides(&mut self) -> bool {
        let changed = self.vectors.clear_all_analytics_color_overrides();
        self.mark_dirty_if(changed)
    }

    /// Trigger a multi-layer Click-to-Inspect session at `pt`, combining
    /// visible raster layers (with on-click remote COG single-chunk `f64`
    /// probing on `veldmap-remote-io`) and hit-tested vector features, and
    /// highlighting the topmost hit feature on the globe.
    pub(crate) fn start_click_inspect(
        &mut self,
        pt: veldmap_core::geo::GeoPoint,
        tolerance_m: f64,
        swipe_filter: Option<crate::layers::CursorSwipeFilter>,
    ) {
        self.overlays.start_click_inspect(pt, swipe_filter);
        self.inspect_vectors = self.vectors.inspect_at(pt, tolerance_m);
        let top_feature = self.inspect_vectors.first().map(|h| h.feature_ref);
        if self.vectors.select_feature(top_feature) {
            self.mark_dirty();
        }
    }

    /// Trigger Click-to-Inspect at `pt`, opening the Point Readout popover
    /// when at least one visible raster layer or vector feature hits at `pt`
    /// OR when `open_if_empty` is `true` (explicit `Alt+Click` coordinate
    /// inspect). On plain clicks over empty basemap (`open_if_empty == false`
    /// with zero hits), dismisses any open Point Readout and returns `false`.
    pub(crate) fn start_click_inspect_if_hit(
        &mut self,
        pt: veldmap_core::geo::GeoPoint,
        tolerance_m: f64,
        swipe_filter: Option<crate::layers::CursorSwipeFilter>,
        open_if_empty: bool,
    ) -> bool {
        self.start_click_inspect(pt, tolerance_m, swipe_filter);
        let has_hits =
            !self.overlays.click_inspect_entries().is_empty() || !self.inspect_vectors.is_empty();
        if !has_hits && !open_if_empty {
            self.clear_click_inspect();
            return false;
        }
        true
    }

    /// Dismiss the active Click-to-Inspect popover, cancel any pending
    /// background remote probes, and clear the globe feature selection highlight.
    pub(crate) fn clear_click_inspect(&mut self) {
        self.overlays.clear_click_inspect();
        self.inspect_vectors.clear();
        if self.vectors.select_feature(None) {
            self.mark_dirty();
        }
    }

    /// Active Click-to-Inspect state for the UI popover, if open.
    pub(crate) fn click_inspect_state(
        &self,
    ) -> Option<(
        veldmap_core::geo::GeoPoint,
        &[crate::layers::ClickInspectLayerEntry],
        &[crate::vectors::InspectedVectorHit],
    )> {
        let pt = self.overlays.click_inspect_point()?;
        Some((
            pt,
            self.overlays.click_inspect_entries(),
            &self.inspect_vectors,
        ))
    }

    /// Activate, switch, or revert (`None`) a reversible local multispectral
    /// Lens inside a `SingleRaster` layer.
    pub(crate) fn set_local_lens(
        &mut self,
        id: LayerId,
        spec: Option<crate::layers::LocalLensSpec>,
    ) -> Result<bool, String> {
        let mutation = self.overlays.set_local_lens(id, spec)?;
        Ok(self.apply_overlay_mutation(mutation))
    }

    /// Assign or update one semantic band-role override (`▸ Raw Bands`) on a
    /// `SingleRaster` layer without forcing a Lens to activate.
    pub(crate) fn set_local_band_role_override(
        &mut self,
        id: LayerId,
        override_entry: crate::layers::LocalBandRoleOverride,
    ) -> Result<bool, String> {
        let mutation = self
            .overlays
            .set_local_band_role_override(id, override_entry)?;
        Ok(self.apply_overlay_mutation(mutation))
    }

    /// Apply an infallible [`VectorEdit`] to `id` and mark the scene dirty
    /// whenever layer state changed (also invalidating any analytics result or
    /// highlight referencing a removed AOI vector layer).
    pub(crate) fn edit_vector(&mut self, id: VectorLayerId, edit: VectorEdit) -> bool {
        let is_remove = matches!(edit, VectorEdit::Remove);
        let affects_inspect = matches!(
            edit,
            VectorEdit::Remove | VectorEdit::SetVisible(_) | VectorEdit::SetOpacity(_)
        );
        let mut changed = self.vectors.edit(id, edit);
        if changed && affects_inspect {
            self.clear_click_inspect();
        }
        if is_remove && changed {
            self.vector_edit.on_layer_removed(id);
            changed |= self.analytics.invalidate_vector_layer(id);
        }
        self.mark_dirty_if(changed)
    }

    /// Borrow the active lightweight boundary authoring session.
    pub(crate) const fn vector_edit(&self) -> &VectorEditSession {
        &self.vector_edit
    }

    /// Project the presentation-only [`VectorEditorSummary`] DTO for `ui/`.
    pub(crate) fn vector_editor_summary(&self) -> VectorEditorSummary {
        self.vector_edit.summary(&self.vectors)
    }

    /// Project screen-space interactive vertex/midpoint handles for the active
    /// boundary editing session.
    pub(crate) fn project_edit_handles(
        &self,
        camera: &veldmap_core::geo::Camera,
        viewport_rect: [f32; 4],
        aspect: f64,
    ) -> Vec<ProjectedEditHandle> {
        self.vector_edit
            .project_handles(camera, viewport_rect, aspect, &self.vectors)
    }

    /// Mutate the boundary authoring session alongside [`VectorManager`] and
    /// mark the scene dirty whenever overlay, vector content, or selection
    /// state changes.
    pub(crate) fn mutate_vector_edit<R>(
        &mut self,
        f: impl FnOnce(&mut VectorEditSession, &mut VectorManager) -> R,
    ) -> R {
        let ov_before = self.vector_edit.overlay_rev();
        let content_before = self.vectors.content_rev();
        let sel_before = self.vectors.selected_feature();
        let out = f(&mut self.vector_edit, &mut self.vectors);
        let changed = self.vector_edit.overlay_rev() != ov_before
            || self.vectors.content_rev() != content_before
            || self.vectors.selected_feature() != sel_before;
        if self.vectors.content_rev() != content_before {
            self.clear_click_inspect();
        }
        self.mark_dirty_if(changed);
        out
    }

    /// Create a fresh empty editable vector layer and immediately open it in
    /// the Boundary Editor with `tool`.
    pub(crate) fn create_and_edit_vector_layer(&mut self, tool: VectorEditTool) -> VectorLayerId {
        let id = self
            .vectors
            .create_editable_layer(None, veldmap_core::geo::CrsSpec::wgs84());
        self.vector_edit.start_editing(id, &self.vectors, tool);
        self.mark_dirty();
        id
    }

    /// Start editing an existing vector layer `id` with `tool`.
    pub(crate) fn start_editing_vector_layer(&mut self, id: VectorLayerId, tool: VectorEditTool) {
        self.vector_edit.start_editing(id, &self.vectors, tool);
        self.mark_dirty();
    }

    /// Exit interactive boundary editing mode without discarding unsaved layer
    /// dirty state.
    pub(crate) fn stop_editing_vector_layer(&mut self) {
        if self.vector_edit.is_active() {
            self.vector_edit.stop_editing();
            self.mark_dirty();
        }
    }

    fn apply_overlay_mutation(&mut self, mutation: OverlayMutation) -> bool {
        if self.overlays.click_inspect_point().is_none() {
            self.inspect_vectors.clear();
        }
        for src in mutation.purge_sources {
            self.purge_source_caches(src);
        }
        for (src, old_spec) in mutation.prune_streams {
            self.pending_uploads.clear_stream_spec(src, old_spec);
        }
        if mutation.topology_changed {
            self.sync_viewport_target_vram();
            self.mark_topology_changed();
        } else if mutation.changed {
            self.mark_dirty();
        }
        mutation.changed
    }

    /// Apply an infallible [`OverlayEdit`] to `id` and synchronize caches,
    /// analytics invalidation, and `scene_generation`.
    pub(crate) fn edit_overlay(&mut self, id: LayerId, edit: OverlayEdit) -> bool {
        let is_remove = matches!(edit, OverlayEdit::Remove);
        let mutation = self.overlays.edit_layer(id, edit);
        let mut changed = self.apply_overlay_mutation(mutation);
        if is_remove && changed && self.analytics.invalidate_raster_layer(id) {
            self.mark_dirty();
            changed = true;
        }
        changed
    }

    /// Reset intra-layer `EpochSwipe` back to `Single` on `id` only if that
    /// layer is currently in `EpochSwipe` mode, leaving `ScalarDiff` and
    /// `CrossFade` untouched.
    pub(crate) fn exit_epoch_swipe_if_active(&mut self, id: LayerId) -> bool {
        let mutation = self.overlays.exit_epoch_swipe_if_active(id);
        self.apply_overlay_mutation(mutation)
    }

    pub(crate) fn override_overlay_crs(
        &mut self,
        id: LayerId,
        crs_override: Option<CrsOverride>,
    ) -> Result<Option<veldmap_core::geo::FootprintBounds>, String> {
        let (bounds, mutation) = self.overlays.override_layer_crs(id, crs_override)?;
        let _ = self.apply_overlay_mutation(mutation);
        Ok(bounds)
    }

    /// Queue a non-blocking reload of an existing overlay layer from disk,
    /// bypassing both the stat fingerprint cache and any cached disk tiles.
    pub(crate) fn begin_reload_overlay_bypass_cache(&mut self, id: LayerId) -> Result<(), String> {
        let mutation = self.overlays.begin_reload_bypass_cache(id)?;
        let _ = self.apply_overlay_mutation(mutation);
        Ok(())
    }

    /// Drain completed background raster, vector, and STAC I/O events in a
    /// single batch.
    pub(crate) fn poll_io_events(&mut self) -> (Vec<SceneIoEvent>, bool) {
        let (raster_events, mutation) = self.overlays.poll_io_events();
        let _ = self.apply_overlay_mutation(mutation);

        let vector_events = self.vectors.poll_events();
        if vector_events
            .iter()
            .any(|ev| matches!(ev, VectorIoEvent::Opened { .. }))
        {
            self.mark_dirty();
        }

        let stac_rev_before = self.stac.rev();
        let stac_changed = self.stac.poll_results();
        if self.stac.rev() != stac_rev_before {
            self.mark_dirty();
        }
        let geocode_changed = self.geocoder.poll_results();

        let analytics_rev_before = self.analytics.highlight_rev();
        let analytics_had_before = self.analytics.draw_highlight_layer().is_some();
        let analytics_changed = self.analytics.poll();
        if self.analytics.highlight_rev() != analytics_rev_before
            || self.analytics.draw_highlight_layer().is_some() != analytics_had_before
        {
            self.mark_dirty();
        }

        let (geotiff_changed, geotiff_done) = self.geotiff_export.poll();

        let mut events = Vec::with_capacity(
            raster_events.len() + vector_events.len() + usize::from(geotiff_done.is_some()),
        );
        events.extend(raster_events.into_iter().map(SceneIoEvent::Raster));
        events.extend(vector_events.into_iter().map(SceneIoEvent::Vector));
        if let Some(outcome) = geotiff_done {
            events.push(SceneIoEvent::GeoTiffExported(outcome));
        }
        (
            events,
            stac_changed || geocode_changed || analytics_changed || geotiff_changed,
        )
    }

    /// Borrow the Enter-only online geocoder controller.
    pub(crate) fn geocoder(&self) -> &GeocoderController {
        &self.geocoder
    }

    /// Submit an explicit Enter-only online Nominatim geocode lookup (hard-
    /// blocked when Offline Mode is active or `config.enabled` is false;
    /// intentionally unblocked under ephemeral `Pause / Metered`).
    pub(crate) fn submit_online_geocode(
        &mut self,
        query: &str,
        config: veldmap_net::GeocodeConfig,
    ) -> bool {
        self.geocoder.submit(query, config, self.is_offline())
    }

    /// Cancel any in-flight online geocode lookup and clear Tier 5 results.
    pub(crate) fn clear_online_geocode(&mut self) {
        self.geocoder.clear();
    }

    pub(crate) fn set_overlay_stream(
        &mut self,
        id: LayerId,
        spec: TileStreamSpec,
    ) -> Result<bool, String> {
        let mutation = self.overlays.set_layer_stream(id, spec)?;
        Ok(self.apply_overlay_mutation(mutation))
    }

    /// Synchronize basemap providers and GPU tile cache cap with updated
    /// settings slices, purging any superseded live source from VRAM / pending
    /// uploads and updating pinned roots.
    pub(crate) fn sync_settings(
        &mut self,
        basemap_config: BasemapConfigView<'_>,
        gpu_tile_cache_override_bytes: Option<usize>,
    ) -> bool {
        let gpu_changed = self
            .vram_budget
            .sync_override(gpu_tile_cache_override_bytes, &mut self.gpu_tile_cache);
        let outcome = self.basemap.sync_settings(basemap_config);
        let basemap_changed = self.apply_basemap_evictions(outcome);
        if basemap_changed {
            self.cached_snapshot = None;
            self.mark_topology_changed();
        } else if gpu_changed {
            self.mark_dirty();
        }
        basemap_changed || gpu_changed
    }

    /// Register (or replace) the default [`CatalogProvider`]
    /// (`"sentinel-2-l2a"`) across both [`SceneState`] and [`OverlayManager`].
    pub(crate) fn set_catalog_provider(&mut self, provider: Arc<dyn CatalogProvider>) {
        self.register_catalog_provider(DEFAULT_CATALOG_PROVIDER_ID, provider);
    }

    /// Register (or replace) a [`CatalogProvider`] under explicit sensor profile
    /// identifier `id` across both [`SceneState`] and [`OverlayManager`].
    pub(crate) fn register_catalog_provider(
        &mut self,
        id: impl Into<String>,
        provider: Arc<dyn CatalogProvider>,
    ) {
        let key = id.into();
        self.catalog_providers
            .register(key.clone(), Arc::clone(&provider));
        self.overlays.register_catalog_provider(key, provider);
    }

    /// Retry failed/offline live tile requests, drop in-memory catalog pages,
    /// and reconcile providers (called after Clear Disk Cache completes).
    pub(crate) fn on_disk_cache_cleared(&mut self) {
        self.catalog_providers.clear_memory_caches();
        self.retry_live_and_reconcile();
    }

    /// Retry failed/offline live tile requests and reconcile providers.
    pub(crate) fn retry_live_and_reconcile(&mut self) {
        self.basemap.retry_live();
        self.reconcile_providers();
    }

    /// Phase 1 of deterministic shutdown: cancel all worker tokens and signal
    /// live/bundled/overlay/vector/analytics/STAC pipelines and `NetContext`
    /// BEFORE closing `PendingUploads`.
    pub(crate) fn begin_shutdown(&mut self) {
        self.overlays.begin_shutdown();
        self.vectors.begin_shutdown();
        self.analytics.begin_shutdown();
        self.geotiff_export.begin_shutdown();
        self.basemap.begin_shutdown();
        self.stac.cancel();
        self.geocoder.cancel();
        self.decode_shutdown.cancel();
        if let Some(net) = &self.net {
            net.signal_shutdown();
        }
        if let Some(writer) = &self.tile_writer {
            writer.close();
        }
    }

    /// Phase 2 of deterministic shutdown: close bounded upload queue so
    /// producers exit promptly on send.
    pub(crate) fn close_uploads(&mut self) {
        self.pending_uploads.close();
    }

    /// Phase 3 of deterministic shutdown: join the analytics and GeoTIFF export
    /// workers, shared CPU decode pool, remote I/O pool, local I/O worker, and
    /// basemap pipeline BEFORE shutting down the shared `NetContext`
    /// `tokio::Runtime`, and finally join the shared batched [`TileWriteWorker`]
    /// strictly after every tile producer (`decode_pool`, `overlays`,
    /// `basemap`, and `net`) has stopped.
    pub(crate) fn finish_shutdown(&mut self) {
        self.analytics.join();
        self.geotiff_export.join();
        if let Some(pool) = self.decode_pool.take() {
            pool.shutdown();
        }
        self.overlays.finish_shutdown();
        self.vectors.finish_shutdown();
        self.basemap.finish_shutdown();
        if !self.catalog_providers.is_empty() {
            let registered = self.catalog_providers.registered_ids();
            tracing::debug!(
                ?registered,
                "Releasing registered catalog providers during scene shutdown"
            );
            for (sensor_id, provider) in self.catalog_providers.clear() {
                tracing::debug!(
                    sensor_id = %sensor_id,
                    provider_id = provider.provider_id(),
                    collection = provider.collection(),
                    "Released catalog provider during scene shutdown"
                );
            }
        }
        if let Some(net) = self.net.take() {
            net.shutdown();
        }
        if let Some(mut writer) = self.tile_writer.take() {
            writer.join();
        }
    }
}

impl Drop for SceneState {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.close_uploads();
        self.finish_shutdown();
    }
}
