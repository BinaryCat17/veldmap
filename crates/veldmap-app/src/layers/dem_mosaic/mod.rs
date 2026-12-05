//! Global COP-DEM GLO-30 virtual mosaic (`DemMosaicLayer`) state machine:
//! bounded open-geocell LRU (`<= 72`, [`MAX_OPEN_GEOCELLS`]) via [`AsyncSlotCache`], full-planet
//! `180×360` (`8 KiB`) runtime `404` ocean negative bitset, off-screen stream
//! deactivation, and single-logical-pyramid VRAM appetite accounting.

mod geocell;
mod types;

use std::collections::HashSet;

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{SourceId, StreamKey};

use crate::clamp_opacity;
use crate::render::ScratchDemand;
use crate::terrain::{ReliefBlendMode, ReliefMode};

use super::asset::{LayerStream, RasterAsset};
use super::manager::ReliefEdit;
use super::persist::SavedDemMosaicEntry;
use super::scene_content::SceneContent;
use super::slot_cache::AsyncSlotCache;
use super::style::ReliefStyle;

#[cfg(test)]
pub(crate) use geocell::visible_geocells_for_camera;
pub(crate) use geocell::{
    DemMosaicLodTier, GeocellBitset, GeocellCoord, MAX_DEM_MOSAIC_REGIONAL_EXIT_MPP,
    MAX_DEM_MOSAIC_REGIONAL_MPP, VisibleGeocellQuery, min_pyramid_level_for_tier,
    visible_geocells_for_camera_with_hysteresis,
};
#[cfg(test)]
pub(crate) use types::DEFAULT_COP_DEM_GLO30_BASE_URL;
pub(in crate::layers) use types::{
    CompletedGeocellOpen, DemMosaicGeocellComplete, PendingGeocellLoad,
};
pub(crate) use types::{
    DemMosaicOpenRequest, DemMosaicPreset, DemMosaicSummary, sanitize_dem_mosaic_base_url,
};

/// Maximum concurrently open `1°×1°` remote DEM geocells per mosaic layer
/// (sized to accommodate the 64-geocell regional overview tier + hysteresis
/// up to 72 without LRU thrashing).
pub(crate) const MAX_OPEN_GEOCELLS: usize = 72;

/// Maximum simultaneous in-flight geocell HTTP opens per mosaic layer.
pub(crate) const MAX_IN_FLIGHT_GEOCELL_OPENS: usize = 4;

/// Default single-tile VRAM weight for 1-mip `gutter = 1` (`514×514`) `R32Float`
/// DEM tiles (`1,056,784` B) used for single-logical-pyramid appetite accounting.
pub(crate) const DEFAULT_MOSAIC_LOGICAL_TILE_BYTES: usize = 514 * 514 * 4;

/// Allocation-free sync state snapshot for detecting `DemMosaicLayerData`
/// summary/stream changes across geocell synchronization without building full
/// `DemMosaicSummary` projections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::layers) struct DemMosaicSyncSnapshot {
    pub(in crate::layers) open_geocells: usize,
    pub(in crate::layers) loading_geocells: usize,
    pub(in crate::layers) ocean_geocells_cached: usize,
    pub(in crate::layers) failed_geocells: usize,
    pub(in crate::layers) first_failed_coord: Option<GeocellCoord>,
    pub(in crate::layers) visible_geocells: usize,
    pub(in crate::layers) visible_open_geocells: usize,
    pub(in crate::layers) visible_ocean_geocells: usize,
    pub(in crate::layers) lod_tier: DemMosaicLodTier,
    pub(in crate::layers) active_stream_count: usize,
}

/// Core state for a global virtual `1°×1°` DEM mosaic layer (`LayerKind::DemMosaic`).
pub(in crate::layers) struct DemMosaicLayerData {
    preset: DemMosaicPreset,
    base_url: String,
    custom_base_url: Option<String>,
    style: ReliefStyle,
    terrain_drape: bool,
    slots: AsyncSlotCache<GeocellCoord, SceneContent>,
    was_visible: HashSet<GeocellCoord>,
    negative_ocean: GeocellBitset,
    offline_missed: HashSet<GeocellCoord>,
    visible_geocells: Vec<GeocellCoord>,
    deactivated_streams: Vec<StreamKey>,
    lod_tier: DemMosaicLodTier,
    observed_tile_bytes: usize,
}

impl DemMosaicLayerData {
    pub(in crate::layers) fn from_request(req: DemMosaicOpenRequest) -> Self {
        let mut style = ReliefStyle::default();
        // Default 1-click COP-DEM GLO-30 to Multiply drape so it blends cleanly
        // over basemaps & optical imagery out of the box.
        let _ = style.apply_edit(ReliefEdit::BlendMode(ReliefBlendMode::Multiply));
        if let Some(saved) = &req.relief {
            style.apply_saved(saved);
        }
        let custom_base_url =
            sanitize_dem_mosaic_base_url(req.custom_base_url.as_deref(), req.preset);
        let base_url = custom_base_url
            .clone()
            .unwrap_or_else(|| req.preset.default_base_url().to_owned());

        Self {
            preset: req.preset,
            base_url,
            custom_base_url,
            style,
            terrain_drape: req.terrain_drape,
            slots: AsyncSlotCache::new(MAX_OPEN_GEOCELLS, MAX_IN_FLIGHT_GEOCELL_OPENS),
            was_visible: HashSet::new(),
            negative_ocean: GeocellBitset::new(),
            offline_missed: HashSet::new(),
            visible_geocells: Vec::new(),
            deactivated_streams: Vec::new(),
            lod_tier: DemMosaicLodTier::TooCoarse,
            observed_tile_bytes: DEFAULT_MOSAIC_LOGICAL_TILE_BYTES,
        }
    }

    pub(in crate::layers) const fn preset(&self) -> DemMosaicPreset {
        self.preset
    }

    pub(in crate::layers) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(in crate::layers) fn geocell_url(&self, coord: GeocellCoord) -> String {
        self.preset.geocell_url(&self.base_url, coord)
    }

    pub(in crate::layers) const fn style(&self) -> &ReliefStyle {
        &self.style
    }

    /// Return `true` ONLY when this DEM mosaic is actively configured as a
    /// translucent `Hillshade + Multiply` terrain drape (pinned above optical
    /// layers). Opaque modes (`Slope`, `Aspect`, `Elevation`, or `Hillshade`
    /// with `Normal` blend) participate in normal stack z-order.
    pub(in crate::layers) const fn is_terrain_drape(&self) -> bool {
        self.terrain_drape
            && matches!(self.style.mode(), ReliefMode::Hillshade)
            && matches!(self.style.blend_mode(), ReliefBlendMode::Multiply)
    }

    pub(in crate::layers) fn apply_relief_edit(&mut self, edit: ReliefEdit) -> bool {
        self.style.apply_edit(edit)
    }

    /// Clear suppressed offline/paused cache-miss geocells so returning online
    /// or resuming auto-streaming retries them immediately.
    pub(in crate::layers) fn clear_offline_misses(&mut self) -> bool {
        let had = !self.offline_missed.is_empty();
        self.offline_missed.clear();
        had
    }

    pub(in crate::layers) fn retry_failed(&mut self) -> bool {
        let cleared_failed = self.slots.clear_failed() > 0;
        let cleared_offline = self.clear_offline_misses();
        cleared_failed || cleared_offline
    }

    #[cfg(test)]
    pub(in crate::layers) fn is_offline_missed(&self, coord: GeocellCoord) -> bool {
        self.offline_missed.contains(&coord)
    }

    pub(in crate::layers) fn vertical_label(&self) -> &'static str {
        self.preset.vertical_label()
    }

    pub(in crate::layers) fn is_negative_ocean(&self, coord: GeocellCoord) -> bool {
        self.negative_ocean.contains(&coord)
    }

    pub(in crate::layers) fn negative_ocean_snapshot(&self) -> GeocellBitset {
        self.negative_ocean.clone()
    }

    pub(in crate::layers) fn open_asset(&self, coord: GeocellCoord) -> Option<&RasterAsset> {
        self.slots
            .get_ready(&coord)
            .and_then(SceneContent::single_asset)
    }

    pub(in crate::layers) fn open_asset_mut(
        &mut self,
        coord: GeocellCoord,
    ) -> Option<&mut RasterAsset> {
        self.slots
            .get_ready_mut(&coord)
            .and_then(SceneContent::single_asset_mut)
    }

    pub(in crate::layers) fn open_assets_iter(
        &self,
    ) -> impl Iterator<Item = (GeocellCoord, &RasterAsset)> {
        self.slots
            .ready_iter()
            .filter_map(|(&c, content)| content.single_asset().map(|a| (c, a)))
    }

    pub(in crate::layers) fn visible_open_assets(&self) -> Vec<&RasterAsset> {
        if self.too_coarse() {
            return Vec::new();
        }
        self.visible_geocells
            .iter()
            .filter_map(|c| self.open_asset(*c))
            .collect()
    }

    pub(in crate::layers) fn all_open_assets_mut(&mut self) -> Vec<&mut RasterAsset> {
        self.slots
            .ready_iter_mut()
            .filter_map(|(_, content)| content.single_asset_mut())
            .collect()
    }

    pub(in crate::layers) fn clear_wanted(&mut self) {
        self.clear_all_wanted();
    }

    pub(in crate::layers) fn visible_geocells(&self) -> &[GeocellCoord] {
        &self.visible_geocells
    }

    pub(in crate::layers) const fn lod_tier(&self) -> DemMosaicLodTier {
        self.lod_tier
    }

    pub(in crate::layers) const fn too_coarse(&self) -> bool {
        matches!(self.lod_tier, DemMosaicLodTier::TooCoarse)
    }

    pub(in crate::layers) fn visible_open_count(&self) -> usize {
        if self.too_coarse() {
            return 0;
        }
        self.visible_geocells
            .iter()
            .filter(|c| self.slots.is_ready(c))
            .count()
    }

    pub(in crate::layers) fn visible_ocean_count(&self) -> usize {
        if self.too_coarse() {
            return 0;
        }
        self.visible_geocells
            .iter()
            .filter(|c| self.negative_ocean.contains(c))
            .count()
    }

    /// Update the frame's visible geocell set, touch LRU ticks for visible open
    /// geocells, clear `wanted` on off-screen open geocells, and queue stream
    /// cancellations for any open geocell transitioning from visible to
    /// off-screen / `TooCoarse`.
    pub(in crate::layers) fn update_visible_geocells(&mut self, query: VisibleGeocellQuery) {
        match query {
            VisibleGeocellQuery::TooCoarse => {
                self.lod_tier = DemMosaicLodTier::TooCoarse;
                self.visible_geocells.clear();
                for (&coord, content) in self.slots.ready_iter_mut() {
                    if self.was_visible.remove(&coord)
                        && let Some(asset) = content.single_asset()
                    {
                        self.deactivated_streams.push(asset.meta().stream_key());
                    }
                    content.clear_wanted();
                }
            }
            VisibleGeocellQuery::Geocells { coords, tier } => {
                self.lod_tier = tier;
                self.visible_geocells = coords;
                let visible_set: HashSet<GeocellCoord> =
                    self.visible_geocells.iter().copied().collect();
                self.slots.touch_all(visible_set.iter());
                for (&coord, content) in self.slots.ready_iter_mut() {
                    if visible_set.contains(&coord) {
                        self.was_visible.insert(coord);
                    } else {
                        if self.was_visible.remove(&coord)
                            && let Some(asset) = content.single_asset()
                        {
                            self.deactivated_streams.push(asset.meta().stream_key());
                        }
                        content.clear_wanted();
                    }
                }
            }
        }
    }

    /// Drain stream keys of open geocells that transitioned out of view or into
    /// `TooCoarse` so their in-flight tile decode / HTTP Range jobs cancel
    /// immediately without per-frame scheduler lock churn.
    pub(in crate::layers) fn take_deactivated_streams(&mut self) -> Vec<StreamKey> {
        std::mem::take(&mut self.deactivated_streams)
    }

    /// Cancel any in-flight geocell opens that have panned out of view and
    /// enqueue up to [`MAX_IN_FLIGHT_GEOCELL_OPENS`] closest visible geocells.
    ///
    /// When `allow_network` is `false` (Offline Mode or `Pause / Metered`),
    /// still emits cache-only open probes for visible geocells not yet recorded
    /// in `offline_missed`, pruning `offline_missed` to the visible set so
    /// panning away and back cleanly re-checks warm disk caches.
    pub(in crate::layers) fn take_geocells_to_load(
        &mut self,
        allow_network: bool,
        parent_cancel: &CancelToken,
        mut alloc_seq: impl FnMut() -> u64,
    ) -> Vec<PendingGeocellLoad> {
        let keep: HashSet<GeocellCoord> = if self.too_coarse() {
            HashSet::new()
        } else {
            self.visible_geocells.iter().copied().collect()
        };
        // Cancel stale in-flight opens no longer visible (or when too coarse).
        self.slots.cancel_loading_except(&keep);
        // Drop transient errors for geocells that panned away so panning back
        // retries cleanly without requiring a manual click.
        self.slots.clear_failed_except(&keep);
        if allow_network {
            self.offline_missed.clear();
        } else {
            self.offline_missed.retain(|coord| keep.contains(coord));
        }

        if self.too_coarse() {
            return Vec::new();
        }

        let mut to_spawn = Vec::new();
        let candidates = self.visible_geocells.clone();
        for coord in candidates {
            if self.slots.in_flight_count() >= MAX_IN_FLIGHT_GEOCELL_OPENS {
                break;
            }
            if !self.slots.is_unloaded(&coord)
                || self.negative_ocean.contains(&coord)
                || self.offline_missed.contains(&coord)
            {
                continue;
            }
            let open_seq = alloc_seq();
            let Some(cancel) = self.slots.begin_load(coord, open_seq, parent_cancel) else {
                continue;
            };
            let url = self.geocell_url(coord);
            to_spawn.push(PendingGeocellLoad {
                coord,
                open_seq,
                url,
                allow_network,
                cancel,
            });
        }
        to_spawn
    }

    pub(in crate::layers) fn has_loading_seq(&self, coord: GeocellCoord, open_seq: u64) -> bool {
        self.slots.has_loading_seq(&coord, open_seq)
    }

    /// Record completion of an asynchronous geocell open, updating the open LRU,
    /// bounded `404` ocean negative cache, retryable backoff reset, or transient
    /// failure map.
    pub(in crate::layers) fn complete_geocell_open(
        &mut self,
        coord: GeocellCoord,
        open_seq: u64,
        outcome: DemMosaicGeocellComplete,
    ) -> Option<CompletedGeocellOpen> {
        if !self.slots.has_loading_seq(&coord, open_seq) {
            return None;
        }

        let mut evicted_streams = Vec::new();
        match outcome {
            DemMosaicGeocellComplete::Opened(asset) => {
                self.offline_missed.remove(&coord);
                let content = SceneContent::Single(asset);
                content.record_seen_into(&mut self.slots);
                let visible_set: HashSet<GeocellCoord> = if self.too_coarse() {
                    HashSet::new()
                } else {
                    self.visible_geocells.iter().copied().collect()
                };
                if visible_set.contains(&coord) {
                    self.was_visible.insert(coord);
                } else {
                    self.was_visible.remove(&coord);
                }
                if let Ok(evicted) = self
                    .slots
                    .complete_ok(coord, open_seq, content, &visible_set)
                {
                    for (evicted_coord, evicted_content) in evicted {
                        self.was_visible.remove(&evicted_coord);
                        evicted_content
                            .for_each_asset(|a| evicted_streams.push(a.meta().stream_key()));
                    }
                }
            }
            DemMosaicGeocellComplete::NotFound => {
                self.offline_missed.remove(&coord);
                let _ = self.slots.defer_retry(&coord, open_seq);
                self.record_negative_ocean(coord);
            }
            DemMosaicGeocellComplete::Offline => {
                let _ = self.slots.defer_retry(&coord, open_seq);
                self.offline_missed.insert(coord);
            }
            DemMosaicGeocellComplete::Busy => {
                let _ = self.slots.defer_retry(&coord, open_seq);
            }
            DemMosaicGeocellComplete::Failed(err) => {
                self.offline_missed.remove(&coord);
                tracing::warn!(
                    geocell = %coord.short_label(),
                    error = %err,
                    "DEM mosaic geocell open failed"
                );
                let _ = self.slots.complete_err(&coord, open_seq, err);
            }
        }
        Some(CompletedGeocellOpen { evicted_streams })
    }

    fn record_negative_ocean(&mut self, coord: GeocellCoord) {
        self.negative_ocean.insert(coord);
    }

    pub(in crate::layers) fn cancel_all_loading(&mut self) {
        self.slots.cancel_all_loading();
    }

    pub(in crate::layers) fn clear_all_wanted(&mut self) {
        self.visible_geocells.clear();
        self.deactivated_streams.clear();
        self.was_visible.clear();
        for content in self.slots.ready_values_mut() {
            content.clear_wanted();
        }
    }

    /// Active streams belonging to currently visible open geocells.
    pub(in crate::layers) fn active_streams(&self) -> Vec<&LayerStream> {
        if self.too_coarse() {
            return Vec::new();
        }
        self.visible_geocells
            .iter()
            .filter_map(|c| self.open_asset(*c).map(RasterAsset::stream))
            .collect()
    }

    pub(in crate::layers) fn active_stream_count(&self) -> usize {
        self.visible_open_count()
    }

    pub(in crate::layers) fn all_source_ids(&self) -> Vec<SourceId> {
        self.slots.seen_source_ids()
    }

    pub(in crate::layers) fn all_stream_keys(&self) -> Vec<StreamKey> {
        self.slots.seen_stream_keys()
    }

    pub(in crate::layers) fn has_source(&self, source_id: SourceId) -> bool {
        self.slots.has_seen_source(source_id)
    }

    pub(in crate::layers) fn observe_stream_tile_bytes(&mut self, stream: StreamKey, bytes: usize) {
        let mut matched = false;
        for content in self.slots.ready_values_mut() {
            matched |= content.observe_stream_tile_bytes(stream, bytes);
        }
        if matched && bytes > self.observed_tile_bytes {
            self.observed_tile_bytes = bytes;
        }
    }

    /// Single-logical-pyramid VRAM appetite weight (bounded to 1 pyramid
    /// regardless of how many `1°×1°` geocells are concurrently open).
    pub(in crate::layers) fn logical_appetite_weight_bytes(&self) -> u64 {
        (self.observed_tile_bytes as u64).max(1024)
    }

    pub(in crate::layers) fn observed_tile_bytes(&self) -> usize {
        self.observed_tile_bytes.max(1)
    }

    /// Topology-driven scratch demand (reserves the `4 B/px` `Rgba8UnormSrgb`
    /// relief scratch slot whenever at least one geocell is open, avoiding
    /// 1-frame VRAM accounting lag and idle-frame `DrawSnapshot` rebuilds on
    /// pan/zoom while `GlobeRenderer` still allocates the GPU texture lazily
    /// per drawn frame).
    pub(in crate::layers) fn scratch_requirements(&self) -> ScratchDemand {
        if self.slots.ready_count() == 0 {
            ScratchDemand::NONE
        } else {
            ScratchDemand::SINGLE_RGBA
        }
    }

    pub(in crate::layers) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        if let Some(first) = self
            .visible_geocells
            .iter()
            .find_map(|c| self.open_asset(*c))
            && let Some(gsd) = first.geo().source_pixel_size_m()
        {
            return Some(gsd);
        }
        Some((30.0, 30.0))
    }

    pub(in crate::layers) fn loading_geocell_count(&self) -> usize {
        self.slots.in_flight_count()
    }

    pub(in crate::layers) fn sync_snapshot(&self) -> DemMosaicSyncSnapshot {
        DemMosaicSyncSnapshot {
            open_geocells: self.slots.ready_count(),
            loading_geocells: self.slots.in_flight_count(),
            ocean_geocells_cached: self.negative_ocean.len(),
            failed_geocells: self.slots.failed_count(),
            first_failed_coord: self.slots.first_failed_entry().map(|(c, _)| *c),
            visible_geocells: self.visible_geocells.len(),
            visible_open_geocells: self.visible_open_count(),
            visible_ocean_geocells: self.visible_ocean_count(),
            lod_tier: self.lod_tier,
            active_stream_count: self.active_stream_count(),
        }
    }

    #[cfg(test)]
    pub(in crate::layers) fn to_summary(&self) -> DemMosaicSummary {
        self.to_summary_with_network(false, false)
    }

    pub(in crate::layers) fn to_summary_with_network(
        &self,
        is_offline: bool,
        auto_stream_paused: bool,
    ) -> DemMosaicSummary {
        let gutter_fallback = self
            .slots
            .ready_values()
            .any(|c| c.any_asset(|a| a.meta().spec.gutter == 0));
        let last_error = self
            .slots
            .first_failed_entry()
            .map(|(c, err)| format!("{}: {err}", c.short_label()));
        DemMosaicSummary {
            preset: self.preset,
            relief: self.style.to_summary(
                1.0,
                0.0,
                Some(self.preset.vertical_label().to_owned()),
                gutter_fallback,
            ),
            terrain_drape: self.terrain_drape,
            open_geocells: self.slots.ready_count(),
            loading_geocells: self.slots.in_flight_count(),
            ocean_geocells_cached: self.negative_ocean.len(),
            failed_geocells: self.slots.failed_count(),
            last_error,
            visible_geocells: self.visible_geocells.len(),
            visible_open_geocells: self.visible_open_count(),
            visible_ocean_geocells: self.visible_ocean_count(),
            regional_overview: matches!(self.lod_tier, DemMosaicLodTier::RegionalOverview),
            too_coarse: self.too_coarse(),
            max_open_geocells: MAX_OPEN_GEOCELLS,
            is_offline,
            auto_stream_paused,
        }
    }

    pub(in crate::layers) fn to_saved_entry(
        &self,
        title: String,
        visible: bool,
        opacity: f32,
    ) -> SavedDemMosaicEntry {
        SavedDemMosaicEntry {
            id: None,
            title,
            preset: Some(self.preset),
            custom_base_url: sanitize_dem_mosaic_base_url(
                self.custom_base_url.as_deref(),
                self.preset,
            ),
            visible,
            opacity: clamp_opacity(opacity),
            relief: self
                .style
                .to_spec_with_default_blend(ReliefBlendMode::Multiply),
            terrain_drape: self.terrain_drape,
        }
    }
}

#[cfg(test)]
#[path = "dem_mosaic_tests.rs"]
mod tests;
