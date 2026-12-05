//! High-level [`OverlayManager`] facade coordinating `LayerStack`,
//! `OverlayRuntime`, `CursorProber`, `BandStatsTracker`, isolated remote I/O
//! (`veldmap-remote-io`), offloaded tile persistence (`veldmap-tile-write`),
//! and the local overlay I/O worker.
//!
//! Typed layer edits live in [`edits`], asynchronous local/remote open and
//! reload reconciliation live in [`lifecycle`], and multi-temporal epoch
//! lifecycle management lives in [`timeline`]. Returns [`OverlayMutation`]
//! records rather than mutating `GpuTileCache` / `PendingUploads` directly,
//! matching `BasemapManager`'s clean boundary with `SceneState`.

mod catalog_mosaic;
mod dem_mosaic;
mod edits;
mod lifecycle;
mod timeline;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use veldmap_core::budget::MemoryBudget;
use veldmap_core::clock::UtcDate;
use veldmap_core::geo::{Camera, FootprintBounds};
use veldmap_core::sync::{CancelToken, Wakeup, lock_unpoisoned};
use veldmap_core::tile::{SourceId, StreamKey, TileKey, TileStreamSpec};
use veldmap_net::{CogHeaderCache, NetContext};
use veldmap_raster::{DecodePool, DecodePoolConfig, DecodePoolHandle};
use veldmap_storage::TileDiskCache;

use crate::colormap::ColorbarInfo;
use crate::gpu_tiles::{GpuTileCache, PendingUploads, UploadBatchReport, UploadSender};
use crate::render::{DrawOverlayLayer, ScratchDemand};
use crate::tile_writer::TileWriteHandle;

use super::cursor::CursorProber;
use super::frame::{LayerFrameCtx, PrepareFrameCtx, finish_scheduled_layer, prepare_layer_wanted};
use super::io_worker::LocalOverlayIoQueue;
use super::jobs::{BandStatsTracker, ScheduledAssetWork, schedule_assets_two_sweep_round_robin};
use super::layer::LayerKind;
use super::remote_opener::RemoteOpenTracker;
use super::runtime::{OverlayRuntime, OverlayRuntimeDeps};
use super::stack::{LayerStack, OverlayLayer};
use super::{CrsOverride, CursorReadout, LayerId, LayerListEntry, LayerSummary, SavedLayerEntry};

pub(crate) use edits::{
    BandMathEdit, DemMosaicEdit, OverlayEdit, OverlayMutation, ReliefEdit, SingleRasterEdit,
    TimelineEdit,
};

pub(super) fn alloc_seq(counter: &mut u64) -> u64 {
    let value = *counter;
    *counter = counter.saturating_add(1);
    value
}

/// Shared runtime subsystems injected into [`OverlayManager::new`].
pub(crate) struct OverlayManagerDeps {
    pub(crate) budget: MemoryBudget,
    pub(crate) disk_cache: Option<Arc<TileDiskCache>>,
    pub(crate) tile_writer: Option<TileWriteHandle>,
    pub(crate) net: Option<Arc<NetContext>>,
    pub(crate) cog_header_cache: Option<Arc<dyn CogHeaderCache>>,
    pub(crate) fast_pool: DecodePoolHandle,
    pub(crate) bulk_pool: DecodePoolHandle,
    pub(crate) done_tx: UploadSender,
    pub(crate) wakeup: Wakeup,
    pub(crate) shutdown: CancelToken,
}

/// Per-frame camera, viewport, cache, and appetite inputs for
/// [`OverlayManager::build_and_schedule`].
pub(crate) struct OverlayFrameCtx<'a> {
    pub(crate) camera: &'a Camera,
    pub(crate) width_px: u32,
    pub(crate) height_px: u32,
    pub(crate) gpu_cache: &'a mut GpuTileCache,
    pub(crate) pending: &'a PendingUploads,
    pub(crate) total_appetite_weight: u64,
    pub(crate) carrier_keys: &'a mut HashSet<TileKey>,
}

struct CachedLayerSummaries {
    overlay_rev: u64,
    flight_rev: u64,
    summaries: Arc<Vec<LayerSummary>>,
}

/// Coordinates local and remote COG raster overlays: non-blocking local open/reload
/// via the overlay I/O worker, isolated remote HTTP Range open/prefetch via
/// `NetContext` + `veldmap-remote-io`, `StreamKey`-scoped two-lane scheduling,
/// offloaded lossless QOI & `Lz4Raw` disk caching, and zoom-invariant CPU cursor readouts.
pub(crate) struct OverlayManager {
    stack: LayerStack,
    next_layer_id: u64,
    next_relaid: u64,
    next_async_open_seq: u64,
    workspace_cancel: CancelToken,
    overlay_rev: u64,
    summaries_cache: Mutex<Option<CachedLayerSummaries>>,
    runtime: Arc<OverlayRuntime>,
    remote_pool: Option<DecodePool>,
    remote_opener: RemoteOpenTracker,
    cursor: CursorProber,
    click_inspect: super::cursor::ClickInspector,
    io_worker: LocalOverlayIoQueue,
    band_stats: BandStatsTracker,
}

const DEM_MOSAIC_INLINE_GEOCELLS: usize = 16;

enum VisibleGeocellsSnapshot {
    Inline {
        len: usize,
        buf: [super::GeocellCoord; DEM_MOSAIC_INLINE_GEOCELLS],
    },
    Heap(Vec<super::GeocellCoord>),
}

impl VisibleGeocellsSnapshot {
    fn capture(coords: &[super::GeocellCoord]) -> Self {
        if coords.len() <= DEM_MOSAIC_INLINE_GEOCELLS {
            let mut buf = [super::GeocellCoord {
                lat_deg: 0,
                lon_deg: 0,
            }; DEM_MOSAIC_INLINE_GEOCELLS];
            buf[..coords.len()].copy_from_slice(coords);
            Self::Inline {
                len: coords.len(),
                buf,
            }
        } else {
            Self::Heap(coords.to_vec())
        }
    }

    fn as_slice(&self) -> &[super::GeocellCoord] {
        match self {
            Self::Inline { len, buf } => &buf[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

struct DemMosaicFrameSnapshot {
    lod_tier: super::dem_mosaic::DemMosaicLodTier,
    visible_geocells: VisibleGeocellsSnapshot,
    active_stream_count: usize,
    source_pixel_size_m: Option<(f64, f64)>,
}

impl DemMosaicFrameSnapshot {
    fn capture(dm: &super::dem_mosaic::DemMosaicLayerData) -> Self {
        Self {
            lod_tier: dm.lod_tier(),
            visible_geocells: VisibleGeocellsSnapshot::capture(dm.visible_geocells()),
            active_stream_count: dm.active_stream_count(),
            source_pixel_size_m: dm.source_pixel_size_m(),
        }
    }

    fn differs_from(&self, dm: &super::dem_mosaic::DemMosaicLayerData) -> bool {
        self.lod_tier != dm.lod_tier()
            || self.visible_geocells.as_slice() != dm.visible_geocells()
            || self.active_stream_count != dm.active_stream_count()
            || self.source_pixel_size_m != dm.source_pixel_size_m()
    }
}

impl OverlayManager {
    pub(crate) fn new(deps: OverlayManagerDeps) -> Self {
        let OverlayManagerDeps {
            budget,
            disk_cache,
            tile_writer,
            net,
            cog_header_cache,
            fast_pool,
            bulk_pool,
            done_tx,
            wakeup,
            shutdown,
        } = deps;
        let remote_pool = DecodePool::spawn_named(
            "veldmap-remote-io",
            DecodePoolConfig {
                worker_count: 6,
                max_pending_jobs: 128,
                max_pending_bytes: 64 * 1024 * 1024,
            },
            shutdown.clone(),
        );
        let runtime = Arc::new(OverlayRuntime::new(OverlayRuntimeDeps {
            budget,
            disk_cache,
            tile_writer,
            net,
            cog_header_cache,
            fast_pool,
            bulk_pool,
            remote_pool: remote_pool.handle(),
            done_tx,
            wakeup,
            shutdown,
        }));
        let workspace_cancel = runtime.shutdown.child_token();
        let remote_opener = RemoteOpenTracker::new(
            runtime.item_flight_cache().clone(),
            runtime.workspace_epoch(),
        );
        let io_worker = LocalOverlayIoQueue::new(Arc::clone(&runtime));
        Self {
            stack: LayerStack::default(),
            next_layer_id: 1,
            next_relaid: 1,
            next_async_open_seq: 1,
            workspace_cancel,
            overlay_rev: 1,
            summaries_cache: Mutex::new(None),
            runtime,
            remote_pool: Some(remote_pool),
            remote_opener,
            cursor: CursorProber::new(),
            click_inspect: super::cursor::ClickInspector::new(),
            io_worker,
            band_stats: BandStatsTracker::new(),
        }
    }

    pub(super) fn bump_overlay_rev(&mut self) {
        self.overlay_rev = self.overlay_rev.wrapping_add(1);
    }

    pub(crate) fn extend_pinned_root_streams(&self, out: &mut Vec<StreamKey>) {
        self.stack.extend_pinned_root_streams(out);
    }

    fn resume_auto_streaming(&mut self) {
        self.runtime.clear_offline_deferred();
        let mut dem_ids = Vec::new();
        let mut catalog_ids = Vec::new();
        let mut timeline_ids = Vec::new();
        let mut stats_ids = Vec::new();
        let mut any_retried = false;
        for layer in self.stack.layers_mut() {
            let id = layer.id();
            match layer.kind_mut() {
                LayerKind::DemMosaic(dm) => {
                    any_retried |= dm.clear_offline_misses();
                    any_retried |= dm.retry_failed();
                    dem_ids.push(id);
                }
                LayerKind::CatalogMosaic(cm) => {
                    let (retried, _) = cm.apply_edit(super::mosaic::CatalogMosaicEdit::RetryFailed);
                    any_retried |= retried;
                    catalog_ids.push(id);
                }
                LayerKind::BandMath(bm) if bm.has_dem_mosaic_operand() => {
                    for band in &mut bm.bands {
                        if let Some(dm) = band.as_dem_mosaic_mut() {
                            any_retried |= dm.clear_offline_misses();
                            any_retried |= dm.retry_failed();
                        }
                    }
                    dem_ids.push(id);
                }
                LayerKind::Timeline(tl) if tl.is_remote() => {
                    any_retried |= tl.retry_all_failed();
                    timeline_ids.push(id);
                }
                _ => {}
            }
            if layer.needs_band_stats().is_some() {
                stats_ids.push(id);
            }
        }
        if any_retried {
            self.bump_overlay_rev();
        }
        for id in dem_ids {
            self.sync_dem_mosaic_geocells(id);
        }
        for id in catalog_ids {
            self.sync_catalog_mosaic(id, true);
        }
        for id in timeline_ids {
            self.sync_timeline_epochs(id);
        }
        for id in stats_ids {
            self.request_band_stats_if_needed(id);
        }
        self.runtime.request_reschedule();
    }

    /// Notify overlay scheduling when runtime Offline Mode changes (`offline = false`
    /// resumes deferred background streaming unless `Pause / Metered` is still
    /// engaged).
    pub(crate) fn on_offline_mode_changed(&mut self, offline: bool) {
        self.bump_overlay_rev();
        if !offline && !self.runtime.is_auto_streaming_halted() {
            self.resume_auto_streaming();
        }
    }

    /// Toggle ephemeral `Pause / Metered` background auto-streaming without
    /// modifying hard `Offline Mode` or blocking explicit user-initiated
    /// remote actions (`Click-to-Inspect`, `Analytics`, `GeoTIFF Export`,
    /// `Open Remote URL`).
    pub(crate) fn set_auto_stream_paused(&mut self, paused: bool) {
        if !self.runtime.set_auto_stream_paused(paused) {
            return;
        }
        self.bump_overlay_rev();
        if paused {
            for layer in self.stack.layers_mut() {
                match layer.kind_mut() {
                    LayerKind::DemMosaic(dm) => {
                        dm.cancel_all_loading();
                    }
                    LayerKind::CatalogMosaic(cm) => {
                        cm.cancel_all_loading();
                    }
                    LayerKind::BandMath(bm) => {
                        for band in &mut bm.bands {
                            if let Some(dm) = band.as_dem_mosaic_mut() {
                                dm.cancel_all_loading();
                            }
                        }
                    }
                    LayerKind::Timeline(tl) if tl.is_remote() => {
                        tl.cancel_remote_loading();
                    }
                    _ => {}
                }
            }
        } else if !self.runtime.is_auto_streaming_halted() {
            self.resume_auto_streaming();
        }
    }

    pub(crate) fn extend_wanted_tile_sets<'a>(&'a self, out: &mut Vec<&'a HashSet<TileKey>>) {
        self.stack.extend_wanted_tile_sets(out);
    }

    /// Snapshot an immutable, `Send + 'static` analytical evaluation plan for
    /// `layer_id` (capturing `workspace_epoch` and the shared
    /// `StacItemFlightCache` so off-UI-thread scans never mutate `LayerStack`
    /// or evict concurrent interactive opens).
    pub(crate) fn snapshot_analytics_target(
        &self,
        layer_id: LayerId,
    ) -> Result<super::eval::EvalLayerTarget<super::eval::AnalyticsTargetKind>, String> {
        let layer = self
            .stack
            .get(layer_id)
            .ok_or_else(|| "Selected raster layer is no longer loaded".to_owned())?;
        super::eval::snapshot_layer_for_analytics(
            layer,
            self.runtime.workspace_epoch(),
            self.runtime.item_flight_cache().clone(),
            Arc::clone(&self.runtime),
        )
    }

    #[cfg(test)]
    pub(crate) fn total_appetite_weight_bytes(&self) -> u64 {
        self.stack.total_appetite_weight_bytes()
    }

    /// Sum VRAM appetite weights strictly across active layers intersecting the
    /// current camera frustum so off-screen overlays never starve the basemap.
    pub(crate) fn visible_appetite_weight_bytes(
        &mut self,
        camera: &Camera,
        width_px: u32,
        height_px: u32,
    ) -> u64 {
        let aspect = f64::from(width_px.max(1)) / f64::from(height_px.max(1));
        let frustum = camera.frustum(aspect);
        let viewport_mpp = camera.metres_per_pixel(f64::from(height_px.max(1)));
        self.stack
            .visible_appetite_weight_bytes(&frustum, viewport_mpp)
    }

    pub(crate) fn topmost_visible_source_pixel_size_m(&self) -> Option<(f64, f64)> {
        self.stack.topmost_visible_source_pixel_size_m()
    }

    pub(crate) fn topmost_colorbar_info(&self) -> Option<ColorbarInfo> {
        self.stack.topmost_colorbar_info()
    }

    /// Return the combined viewport [`ScratchDemand`] across all currently
    /// active layers.
    pub(crate) fn max_scratch_requirements(&self) -> ScratchDemand {
        self.stack.max_scratch_requirements()
    }

    pub(super) fn request_band_stats_if_needed(&mut self, id: LayerId) {
        let started = self
            .stack
            .get_mut(id)
            .is_some_and(|layer| self.band_stats.request_if_needed(layer, &self.runtime));
        if started {
            self.bump_overlay_rev();
        }
    }

    pub(super) fn purge_source(&self, src: SourceId) {
        self.runtime.purge_source_runtime(src);
        self.cursor.invalidate_source(src);
    }

    /// Release runtime/GPU caches and cancel orphaned streams for `sources` and
    /// `stream_keys` after a layer is removed, hidden, or reloaded.
    ///
    /// - When `gpu_purge_max_refs` is `Some(max_refs)` and
    ///   `count_sharing_source(src) <= max_refs`, purges runtime state and
    ///   appends `src` to `purge_out` so `SceneState` clears VRAM/pending uploads.
    /// - Otherwise, when no active visible layer references `src`, purges
    ///   runtime state only (keeping GPU tiles warm across hide/show toggles).
    /// - For every stream whose source was not purged, cancels its job if no
    ///   other active layer uses that `StreamKey`.
    pub(super) fn release_sources_and_streams(
        &self,
        sources: &[SourceId],
        stream_keys: &[StreamKey],
        stream_specs: &[(SourceId, TileStreamSpec)],
        gpu_purge_max_refs: Option<usize>,
        purge_out: &mut Vec<SourceId>,
        prune_streams_out: &mut Vec<(SourceId, TileStreamSpec)>,
    ) {
        let mut purged_sources = Vec::new();
        for &src in sources {
            if gpu_purge_max_refs
                .is_some_and(|max_refs| self.stack.count_sharing_source(src) <= max_refs)
            {
                self.purge_source(src);
                purge_out.push(src);
                purged_sources.push(src);
            } else if !self.stack.has_visible_source(src) {
                self.purge_source(src);
                purged_sources.push(src);
            }
        }
        for &sk in stream_keys {
            if !purged_sources.contains(&sk.source) {
                self.cancel_stream_if_unused(sk);
            }
        }
        // When a source/stream is shared across layers using distinct
        // `decode_rev` values (e.g. different `NodataOverride`s), cancel the
        // orphaned revision and prune its queued uploads (including pinned roots).
        for &(src, spec) in stream_specs {
            if purged_sources.contains(&src) {
                continue;
            }
            self.prune_unused_stream_spec(src, spec, prune_streams_out);
        }
    }

    /// Cancel an orphaned `(StreamKey, decode_rev)` and enqueue it for
    /// `PendingUploads` pruning whenever no active layer still serves
    /// `(source_id, spec)`.
    pub(super) fn prune_unused_stream_spec(
        &self,
        source_id: SourceId,
        spec: TileStreamSpec,
        prune_streams_out: &mut Vec<(SourceId, TileStreamSpec)>,
    ) {
        let still_used = self.stack.layers().iter().any(|l| {
            l.is_active()
                && l.streams()
                    .any(|s| s.meta().source == source_id && s.meta().spec == spec)
        });
        if !still_used {
            let sk = StreamKey::from_spec(source_id, spec);
            self.runtime.cancel_stream_rev(sk, spec.decode_rev);
            if !prune_streams_out.contains(&(source_id, spec)) {
                prune_streams_out.push((source_id, spec));
            }
        }
    }

    pub(super) fn cancel_stream_if_unused(&self, stream_key: StreamKey) {
        let still_used = self
            .stack
            .layers()
            .iter()
            .any(|l| l.is_active() && l.streams().any(|s| s.stream_key() == stream_key));
        if !still_used {
            self.runtime.cancel_stream(stream_key);
        }
    }

    pub(super) fn mutate_layer(
        &mut self,
        id: LayerId,
        f: impl FnOnce(&mut OverlayLayer) -> bool,
    ) -> OverlayMutation {
        let changed = self.stack.get_mut(id).is_some_and(f);
        if changed {
            self.bump_overlay_rev();
        }
        OverlayMutation {
            changed,
            ..OverlayMutation::default()
        }
    }

    pub(super) fn insert_opened_layer(
        &mut self,
        layer: OverlayLayer,
        mutation: &mut OverlayMutation,
    ) -> Option<FootprintBounds> {
        let id = layer.id();
        let bounds = layer.footprint();
        self.stack.push(layer);
        self.bump_overlay_rev();
        self.request_band_stats_if_needed(id);
        mutation.changed = true;
        mutation.topology_changed = true;
        bounds
    }

    /// Return cached immutable UI summaries of all loaded overlay layers,
    /// rebuilding only when `overlay_rev` or `OverlayRuntime::flight_rev` has
    /// changed.
    pub(crate) fn layer_summaries_arc(&self) -> Arc<Vec<LayerSummary>> {
        let flight_rev = self.runtime.flight_rev();
        {
            let cache = lock_unpoisoned(&self.summaries_cache);
            if let Some(entry) = cache.as_ref()
                && entry.overlay_rev == self.overlay_rev
                && entry.flight_rev == flight_rev
            {
                return Arc::clone(&entry.summaries);
            }
        }

        let layers = self.stack.layers();
        let all_stream_keys: Vec<StreamKey> = layers
            .iter()
            .flat_map(|l| l.streams().map(|s| s.stream_key()))
            .collect();
        let (flat_stats, snapshot_flight_rev) =
            self.runtime.layer_flight_stats_with_rev(all_stream_keys);
        let mut stats_iter = flat_stats.into_iter();
        let is_offline = self.runtime.is_offline();
        let auto_stream_paused = self.runtime.is_auto_stream_paused();
        let summaries: Arc<Vec<LayerSummary>> = Arc::new(
            layers
                .iter()
                .enumerate()
                .map(|(idx, layer)| {
                    let count = layer.active_stream_count();
                    let mut in_flight = 0usize;
                    let mut pass_active = false;
                    let mut consumed = 0usize;
                    for (f, p) in stats_iter.by_ref().take(count) {
                        in_flight = in_flight.saturating_add(f);
                        pass_active |= p;
                        consumed += 1;
                    }
                    debug_assert_eq!(
                        consumed, count,
                        "layer active_stream_count() must match streams().count()"
                    );
                    let can_move_up = if layer.is_terrain_drape() {
                        false
                    } else {
                        layers[idx + 1..]
                            .iter()
                            .any(|above| !above.is_terrain_drape())
                    };
                    let can_move_down = if layer.is_terrain_drape() {
                        false
                    } else {
                        layers[..idx].iter().any(|below| !below.is_terrain_drape())
                    };
                    layer.to_summary_with_network(
                        in_flight,
                        pass_active,
                        can_move_up,
                        can_move_down,
                        is_offline,
                        auto_stream_paused,
                    )
                })
                .collect(),
        );
        debug_assert!(
            stats_iter.next().is_none(),
            "all layer stream flight stats should be consumed"
        );

        let mut cache = lock_unpoisoned(&self.summaries_cache);
        if cache.as_ref().is_none_or(|entry| {
            entry.overlay_rev != self.overlay_rev || entry.flight_rev < snapshot_flight_rev
        }) {
            *cache = Some(CachedLayerSummaries {
                overlay_rev: self.overlay_rev,
                flight_rev: snapshot_flight_rev,
                summaries: Arc::clone(&summaries),
            });
        }
        summaries
    }

    #[cfg(test)]
    pub(crate) fn layer_summaries(&self) -> Vec<LayerSummary> {
        (*self.layer_summaries_arc()).clone()
    }

    /// Aggregate active remote/HTTP operations across overlay layers as
    /// `(catalog_mosaic, dem_mosaic, other_remote)` for the unified status-bar
    /// `Online (N) ▴` counter and `dev_remote` state snapshot.
    pub(crate) fn remote_network_activity(&self) -> (usize, usize, usize) {
        let summaries = self.layer_summaries_arc();
        let mut catalog_mosaic = 0usize;
        let mut dem_mosaic = 0usize;
        let mut other_remote = self.remote_opener.in_flight_standalone_opens();
        for (layer, summary) in self.stack.layers().iter().zip(summaries.iter()) {
            match layer.kind() {
                LayerKind::CatalogMosaic(cm) => {
                    catalog_mosaic = catalog_mosaic
                        .saturating_add(cm.active_network_ops())
                        .saturating_add(summary.in_flight);
                }
                LayerKind::DemMosaic(_) => {
                    let loading_geocells = match &summary.kind {
                        super::LayerSummaryKind::DemMosaic(dm) => dm.loading_geocells,
                        _ => 0,
                    };
                    dem_mosaic = dem_mosaic
                        .saturating_add(loading_geocells)
                        .saturating_add(summary.in_flight);
                }
                LayerKind::Timeline(_) => {
                    if layer.is_remote() {
                        let loading_epochs = match &summary.kind {
                            super::LayerSummaryKind::Timeline(tl) => tl
                                .epochs
                                .iter()
                                .filter(|e| {
                                    matches!(e.load_state, super::TimelineEpochLoadState::Loading)
                                })
                                .count(),
                            _ => 0,
                        };
                        other_remote = other_remote
                            .saturating_add(loading_epochs)
                            .saturating_add(summary.in_flight);
                    }
                }
                LayerKind::SingleRaster { .. } => {
                    if layer.is_remote() {
                        other_remote = other_remote.saturating_add(summary.in_flight);
                    }
                }
                LayerKind::BandMath(bm) => {
                    let mut dem_streams = Vec::new();
                    let mut other_remote_streams = Vec::new();
                    for band in &bm.bands {
                        match &band.operand {
                            super::band_math::BandMathOperand::DemMosaic(dm) => {
                                dem_mosaic = dem_mosaic.saturating_add(dm.loading_geocell_count());
                                dem_streams.extend(
                                    dm.active_streams().into_iter().map(|s| s.stream_key()),
                                );
                            }
                            super::band_math::BandMathOperand::Asset(asset) => {
                                if asset.is_remote() {
                                    other_remote_streams.push(asset.meta().stream_key());
                                }
                            }
                        }
                    }
                    if bm.style.qa_mask_enabled()
                        && let Some(qa) = &bm.qa
                        && qa.is_remote()
                    {
                        other_remote_streams.push(qa.meta().stream_key());
                    }
                    if !dem_streams.is_empty() || !other_remote_streams.is_empty() {
                        let dem_count = dem_streams.len();
                        let combined = dem_streams.into_iter().chain(other_remote_streams);
                        let (stats, _) = self.runtime.layer_flight_stats_with_rev(combined);
                        for (idx, (in_flight, _)) in stats.into_iter().enumerate() {
                            if idx < dem_count {
                                dem_mosaic = dem_mosaic.saturating_add(in_flight);
                            } else {
                                other_remote = other_remote.saturating_add(in_flight);
                            }
                        }
                    }
                }
            }
        }
        (catalog_mosaic, dem_mosaic, other_remote)
    }

    /// Lightweight identity and visibility entries for all loaded raster layers
    /// in painter's order (lock-free; avoids runtime flight-stats queries).
    pub(crate) fn layer_list_entries(&self) -> Vec<LayerListEntry> {
        self.stack
            .layers()
            .iter()
            .map(|layer| LayerListEntry {
                id: layer.id(),
                name: layer.name().to_owned(),
                visible: layer.is_visible(),
                supports_slope_metric: layer.supports_slope_metric(),
                is_terrain_drape: layer.is_terrain_drape(),
            })
            .collect()
    }

    /// Number of loaded raster layers (O(1), lock-free).
    pub(crate) fn layer_count(&self) -> usize {
        self.stack.layers().len()
    }

    /// Ordered live raster layer IDs in painter's order (bottom-to-top).
    pub(crate) fn layer_ids(&self) -> Vec<LayerId> {
        self.stack.layers().iter().map(OverlayLayer::id).collect()
    }

    /// Look up the current CRS override for a single-raster layer `id`, if any.
    pub(crate) fn layer_crs_override(&self, id: LayerId) -> Option<CrsOverride> {
        self.stack
            .get(id)
            .and_then(OverlayLayer::single_asset)
            .and_then(|a| a.geo().crs_override().cloned())
    }

    /// Owned persistence snapshots of all loaded raster layers paired with
    /// their [`LayerId`] in painter's order (bottom-to-top).
    pub(crate) fn saved_entries_iter(
        &self,
    ) -> impl Iterator<Item = (LayerId, SavedLayerEntry)> + '_ {
        self.stack
            .layers()
            .iter()
            .filter_map(|layer| layer.persist_entry().map(|entry| (layer.id(), entry)))
    }

    pub(crate) fn has_layer(&self, id: LayerId) -> bool {
        self.stack.get(id).is_some()
    }

    pub(crate) fn record_upload_report(&mut self, report: &UploadBatchReport) {
        for &(stream_key, max_bytes) in &report.max_tile_bytes_by_stream {
            let mut is_remote = false;
            for layer in self.stack.layers_mut() {
                layer.observe_stream_tile_bytes(stream_key, max_bytes);
                if layer.has_remote_source(stream_key.source) {
                    is_remote = true;
                }
            }
            if is_remote {
                self.cursor
                    .invalidate_unavailable_for_source(stream_key.source);
            }
        }
    }

    /// Return `true` if a background overlay event (eviction, retryable/terminal
    /// failure, pass finish, elapsed backoff, or elapsed mosaic pan/zoom settle)
    /// requires re-running scheduling.
    pub(crate) fn take_reschedule_needed(&mut self) -> bool {
        let runtime_needed = self.runtime.take_reschedule_needed();
        let settle_needed = self.take_mosaic_elapsed_settle();
        runtime_needed || settle_needed
    }

    /// Optional backoff duration if a decode lane was recently saturated.
    pub(crate) fn retry_delay(&self) -> Option<Duration> {
        match (self.runtime.retry_delay(), self.mosaic_settle_delay()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Reconcile in-flight pointwise overlay jobs against current GPU/pending
    /// cache state (called when `SceneState::reconcile_providers` runs outside a
    /// full snapshot rebuild).
    pub(crate) fn reconcile(&self, gpu_cache: &GpuTileCache, pending: &PendingUploads) {
        let streams = self
            .stack
            .layers()
            .iter()
            .filter(|l| l.is_active())
            .flat_map(|l| l.streams().map(|s| (s.stream_key(), s.wanted())));
        self.runtime
            .reconcile_pointwise_streams(streams, gpu_cache, pending);
    }

    /// Build immutable [`DrawOverlayLayer`]s for the current frame, update
    /// per-layer wanted sets across all ladder rungs, reconcile stale pointwise
    /// jobs once across unioned active streams, and schedule missing tiles onto
    /// the two-lane decode pool.
    pub(crate) fn build_and_schedule(
        &mut self,
        ctx: &mut OverlayFrameCtx<'_>,
    ) -> Vec<DrawOverlayLayer> {
        let aspect = f64::from(ctx.width_px.max(1)) / f64::from(ctx.height_px.max(1));
        let frustum = ctx.camera.frustum(aspect);
        let viewport_mpp = ctx.camera.metres_per_pixel(f64::from(ctx.height_px.max(1)));

        // Phase 1: compute visible target/ladder rungs and replace `wanted` on
        // every active asset before reconciling so shared `StreamKey`s union.
        let prep_ctx = PrepareFrameCtx {
            camera: ctx.camera,
            width_px: ctx.width_px,
            height_px: ctx.height_px,
            frustum: &frustum,
            viewport_mpp,
            gpu_cache: ctx.gpu_cache,
            total_appetite_weight: ctx.total_appetite_weight,
        };
        let is_offline = self.runtime.is_offline();
        let auto_stream_paused = self.runtime.is_auto_stream_paused();
        let mut stats_needed_ids = Vec::new();
        let mut dem_mosaic_sync_ids = Vec::new();
        let mut catalog_mosaic_sync_ids = Vec::new();
        let mut timeline_sync_ids = Vec::new();
        let mut mosaic_summary_changed = false;
        let mut prepared = Vec::with_capacity(self.stack.layers().len());
        for layer in self.stack.layers_mut() {
            if layer.needs_band_stats().is_some() {
                stats_needed_ids.push(layer.id());
            }
            let prev_dem_state = match layer.kind() {
                LayerKind::DemMosaic(dm) => {
                    if layer.is_active() {
                        dem_mosaic_sync_ids.push(layer.id());
                    }
                    Some(DemMosaicFrameSnapshot::capture(dm))
                }
                LayerKind::BandMath(bm) => {
                    if layer.is_active() && bm.has_dem_mosaic_operand() {
                        dem_mosaic_sync_ids.push(layer.id());
                    }
                    None
                }
                LayerKind::Timeline(_) => {
                    if layer.is_active() {
                        timeline_sync_ids.push(layer.id());
                    }
                    None
                }
                LayerKind::SingleRaster { .. } | LayerKind::CatalogMosaic(_) => None,
            };
            let prev_catalog_state = match layer.kind() {
                LayerKind::CatalogMosaic(cm) => {
                    Some(cm.frame_snapshot_with_network(is_offline, auto_stream_paused))
                }
                _ => None,
            };
            let plan = prepare_layer_wanted(layer, &prep_ctx);
            if let Some(settled) = plan.as_ref().and_then(|p| p.catalog_mosaic_settled())
                && layer.is_active()
            {
                catalog_mosaic_sync_ids.push((layer.id(), settled));
            }
            prepared.push(plan);
            if let (Some(prev), LayerKind::DemMosaic(dm)) = (prev_dem_state, layer.kind())
                && prev.differs_from(dm)
            {
                mosaic_summary_changed = true;
            }
            if let (Some(prev), LayerKind::CatalogMosaic(cm)) = (prev_catalog_state, layer.kind())
                && prev != cm.frame_snapshot_with_network(is_offline, auto_stream_paused)
            {
                mosaic_summary_changed = true;
            }
        }
        if mosaic_summary_changed {
            self.bump_overlay_rev();
        }

        // Phase 2: reconcile in-flight pointwise jobs once across the union of
        // all active layers' wanted sets.
        self.reconcile(ctx.gpu_cache, ctx.pending);

        // Phase 3: build draw patches from cached carriers and schedule missing
        // tiles frame-wide via two-sweep round-robin (Sweep 1 coarse roots across
        // all active scenes/bands + QA, then Sweep 2 finer rungs).
        let auto_streaming_halted = is_offline || auto_stream_paused;
        let in_flight_streams = if auto_streaming_halted {
            self.runtime.filter_in_flight_streams(
                self.stack
                    .layers()
                    .iter()
                    .filter(|l| l.is_active())
                    .flat_map(|l| l.streams().map(|s| s.stream_key())),
            )
        } else {
            HashSet::new()
        };
        let mut scheduled_work: Vec<ScheduledAssetWork<'_>> = Vec::new();
        let mut optical_draw_layers = Vec::new();
        let mut terrain_drape_draw_layers = Vec::new();
        {
            let mut layer_ctx = LayerFrameCtx {
                gpu_cache: ctx.gpu_cache,
                carrier_keys: ctx.carrier_keys,
                scheduled_work: &mut scheduled_work,
                auto_streaming_halted,
                in_flight_streams: &in_flight_streams,
            };
            for (layer, plan) in self.stack.layers().iter().zip(prepared) {
                if let Some(plan) = plan
                    && let Some(draw_layer) = finish_scheduled_layer(layer, plan, &mut layer_ctx)
                {
                    if layer.is_terrain_drape() {
                        terrain_drape_draw_layers.push(draw_layer);
                    } else {
                        optical_draw_layers.push(draw_layer);
                    }
                }
            }
        }
        // Pin Terrain Drape modifier layers strictly above optical/analytical
        // Lenses (and still below Pass-2 XYZ overlays & vectors).
        optical_draw_layers.extend(terrain_drape_draw_layers);
        let draw_layers = optical_draw_layers;
        schedule_assets_two_sweep_round_robin(
            &scheduled_work,
            &self.runtime,
            ctx.gpu_cache,
            ctx.pending,
        );
        for id in stats_needed_ids {
            self.request_band_stats_if_needed(id);
        }
        if !self.runtime.is_submit_backoff_active() {
            for id in dem_mosaic_sync_ids {
                self.sync_dem_mosaic_geocells(id);
            }
            for (id, settled) in catalog_mosaic_sync_ids {
                self.sync_catalog_mosaic(id, settled);
            }
            for id in timeline_sync_ids {
                self.sync_timeline_epochs(id);
            }
        }
        draw_layers
    }

    /// Synchronize every dated `Timeline` layer to the filtered epoch nearest
    /// to `target`, returning `true` if any timeline changed active epoch.
    pub(crate) fn sync_timelines_to_scene_date(&mut self, target: UtcDate) -> bool {
        let mut synced_ids = Vec::new();
        for layer in self.stack.layers_mut() {
            if let LayerKind::Timeline(tl) = layer.kind_mut()
                && tl.sync_to_scene_date(target)
            {
                synced_ids.push(layer.id());
            }
        }
        if synced_ids.is_empty() {
            return false;
        }
        self.bump_overlay_rev();
        self.click_inspect.clear();
        for id in synced_ids {
            self.sync_timeline_epochs(id);
            self.request_band_stats_if_needed(id);
        }
        true
    }

    /// Return the combined `(min_date, max_date)` UTC date span across all
    /// loaded ISO-dated `Timeline` and live `CatalogTemporalMosaic` layers, if
    /// any.
    #[cfg(test)]
    pub(crate) fn timeline_date_bounds(&self) -> Option<(UtcDate, UtcDate)> {
        let mut min_d: Option<UtcDate> = None;
        let mut max_d: Option<UtcDate> = None;
        for layer in self.stack.layers() {
            let bounds = match layer.kind() {
                LayerKind::Timeline(tl) => tl.date_bounds(),
                LayerKind::CatalogMosaic(cm) => cm.date_bounds(),
                _ => None,
            };
            if let Some((lo, hi)) = bounds {
                min_d = Some(min_d.map_or(lo, |cur| cur.min(lo)));
                max_d = Some(max_d.map_or(hi, |cur| cur.max(hi)));
            }
        }
        Some((min_d?, max_d?))
    }

    /// Return the active epoch's parsed UTC date for timeline `id`, if any.
    pub(crate) fn timeline_active_date(&self, id: LayerId) -> Option<UtcDate> {
        let layer = self.stack.get(id)?;
        let LayerKind::Timeline(tl) = layer.kind() else {
            return None;
        };
        tl.active_epoch_date()
    }

    pub(crate) fn cancel_cursor_readout(&self) {
        self.cursor.cancel();
    }

    pub(crate) fn query_cursor_readout(
        &self,
        lat_deg: f64,
        lon_deg: f64,
        swipe_filter: Option<super::CursorSwipeFilter>,
    ) -> Option<CursorReadout> {
        self.cursor
            .query(&self.stack, &self.runtime, lat_deg, lon_deg, swipe_filter)
    }

    /// Snapshot layer `id` into an immutable [`super::eval::EvalLayerTarget`]
    /// for off-UI-thread Float32 GeoTIFF export.
    pub(crate) fn snapshot_layer_for_geotiff_export(
        &self,
        id: LayerId,
    ) -> Result<super::eval::EvalLayerTarget<super::eval::GeoTiffExportKind>, String> {
        let layer = self
            .stack
            .get(id)
            .ok_or_else(|| "Selected layer is no longer loaded".to_owned())?;
        super::eval::snapshot_layer_for_geotiff_export(
            layer,
            self.runtime.workspace_epoch(),
            self.runtime.item_flight_cache().clone(),
            Arc::clone(&self.runtime),
        )
    }

    /// Start a multi-layer Click-to-Inspect session at `pt` across all active
    /// covering raster layers (routing remote COG single-chunk probes strictly
    /// to `veldmap-remote-io`).
    pub(crate) fn start_click_inspect(
        &mut self,
        pt: veldmap_core::geo::GeoPoint,
        swipe_filter: Option<super::CursorSwipeFilter>,
    ) {
        self.click_inspect.start(
            pt,
            &self.stack,
            &self.runtime,
            self.runtime.workspace_epoch(),
            self.runtime.item_flight_cache().clone(),
            swipe_filter,
        );
    }

    pub(crate) fn clear_click_inspect(&mut self) {
        self.click_inspect.clear();
    }

    pub(crate) fn click_inspect_point(&self) -> Option<veldmap_core::geo::GeoPoint> {
        self.click_inspect.active_point()
    }

    pub(crate) fn click_inspect_entries(&self) -> &[super::ClickInspectLayerEntry] {
        self.click_inspect.entries()
    }

    #[cfg(test)]
    pub(in crate::layers) fn stack_for_test(&self) -> &LayerStack {
        &self.stack
    }

    /// Phase 1 shutdown: cancel active workspace opens, overlay passes,
    /// pointwise jobs, reloads, cursor probes, and close the local I/O worker
    /// channel.
    pub(crate) fn begin_shutdown(&mut self) {
        self.bump_overlay_rev();
        self.workspace_cancel.cancel();
        let mut all_sources = Vec::new();
        for layer in self.stack.layers() {
            for src in layer.all_source_ids() {
                if !all_sources.contains(&src) {
                    all_sources.push(src);
                }
            }
        }
        self.runtime.cancel_sources(all_sources);
        for layer in self.stack.layers_mut() {
            layer.cancel_stats_job();
            layer.cancel_async_loading();
            if let Some(tok) = layer.take_reload_cancel() {
                tok.cancel();
            }
        }
        self.cursor.cancel();
        self.click_inspect.clear();
        self.io_worker.clear_overflow();
    }

    /// Phase 3 shutdown: deterministically join the remote I/O pool (local
    /// open/reload jobs run on `TwoLaneDecodePool::bulk()`, joined by
    /// `SceneState::finish_shutdown`).
    pub(crate) fn finish_shutdown(&mut self) {
        if let Some(pool) = self.remote_pool.take() {
            pool.shutdown();
        }
    }
}

impl Drop for OverlayManager {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.finish_shutdown();
    }
}

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;
