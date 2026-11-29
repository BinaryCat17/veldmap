//! Global COP-DEM GLO-30 virtual mosaic (`DemMosaicLayer`) state machine:
//! bounded open-geocell LRU (`<= 16`), bounded `404` ocean negative cache,
//! off-screen stream deactivation, and single-logical-pyramid VRAM appetite
//! accounting.

mod geocell;
mod types;

use std::collections::{HashMap, HashSet, VecDeque};

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{SourceId, StreamKey};

use crate::render::ScratchDemand;
use crate::terrain::ReliefBlendMode;

use super::asset::{LayerStream, RasterAsset};
use super::manager::ReliefEdit;
use super::style::ReliefStyle;
use super::summary::ReliefSummary;

pub(crate) use geocell::{
    GeocellCoord, MAX_DEM_MOSAIC_LOAD_MPP, VisibleGeocellQuery, visible_geocells_for_camera,
};
#[cfg(test)]
pub(crate) use types::DEFAULT_COP_DEM_GLO30_BASE_URL;
pub(in crate::layers) use types::{
    CompletedGeocellOpen, DemMosaicGeocellComplete, PendingGeocellLoad,
};
pub(crate) use types::{
    DemMosaicOpenRequest, DemMosaicPersistEntry, DemMosaicPreset, DemMosaicSummary,
    sanitize_dem_mosaic_base_url,
};

/// Maximum concurrently open `1°×1°` remote DEM geocells per mosaic layer.
pub(crate) const MAX_OPEN_GEOCELLS: usize = 16;

/// Maximum simultaneous in-flight geocell HTTP opens per mosaic layer.
pub(crate) const MAX_IN_FLIGHT_GEOCELL_OPENS: usize = 4;

/// Maximum negative-cached `404` ocean/absent geocells retained per mosaic.
pub(crate) const MAX_NEGATIVE_CACHE_ENTRIES: usize = 1024;

/// Default single-tile VRAM weight for 1-mip `gutter = 1` (`514×514`) `R32Float`
/// DEM tiles (`1,056,784` B) used for single-logical-pyramid appetite accounting.
pub(crate) const DEFAULT_MOSAIC_LOGICAL_TILE_BYTES: usize = 514 * 514 * 4;

struct OpenGeocell {
    asset: RasterAsset,
    last_used_tick: u64,
    was_visible: bool,
}

struct LoadingGeocell {
    open_seq: u64,
    cancel: CancelToken,
}

/// Core state for a global virtual `1°×1°` DEM mosaic layer (`LayerKind::DemMosaic`).
pub(in crate::layers) struct DemMosaicLayerData {
    preset: DemMosaicPreset,
    base_url: String,
    custom_base_url: Option<String>,
    style: ReliefStyle,
    open_geocells: HashMap<GeocellCoord, OpenGeocell>,
    loading_geocells: HashMap<GeocellCoord, LoadingGeocell>,
    negative_ocean_order: VecDeque<GeocellCoord>,
    negative_ocean_set: HashSet<GeocellCoord>,
    failed_geocells: HashMap<GeocellCoord, String>,
    visible_geocells: Vec<GeocellCoord>,
    deactivated_streams: Vec<StreamKey>,
    too_coarse: bool,
    lru_tick: u64,
    observed_tile_bytes: usize,
    seen_source_ids: HashSet<SourceId>,
    seen_stream_keys: HashSet<StreamKey>,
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
            open_geocells: HashMap::new(),
            loading_geocells: HashMap::new(),
            negative_ocean_order: VecDeque::new(),
            negative_ocean_set: HashSet::new(),
            failed_geocells: HashMap::new(),
            visible_geocells: Vec::new(),
            deactivated_streams: Vec::new(),
            too_coarse: true,
            lru_tick: 0,
            observed_tile_bytes: DEFAULT_MOSAIC_LOGICAL_TILE_BYTES,
            seen_source_ids: HashSet::new(),
            seen_stream_keys: HashSet::new(),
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

    pub(in crate::layers) fn apply_relief_edit(&mut self, edit: ReliefEdit) -> bool {
        self.style.apply_edit(edit)
    }

    pub(in crate::layers) fn retry_failed(&mut self) -> bool {
        if self.failed_geocells.is_empty() {
            return false;
        }
        self.failed_geocells.clear();
        true
    }

    pub(in crate::layers) fn vertical_label(&self) -> &'static str {
        self.preset.vertical_label()
    }

    pub(in crate::layers) fn is_negative_ocean(&self, coord: GeocellCoord) -> bool {
        self.negative_ocean_set.contains(&coord)
    }

    pub(in crate::layers) fn negative_ocean_snapshot(&self) -> HashSet<GeocellCoord> {
        self.negative_ocean_set.clone()
    }

    pub(in crate::layers) fn open_asset(&self, coord: GeocellCoord) -> Option<&RasterAsset> {
        self.open_geocells.get(&coord).map(|g| &g.asset)
    }

    pub(in crate::layers) fn open_asset_mut(
        &mut self,
        coord: GeocellCoord,
    ) -> Option<&mut RasterAsset> {
        self.open_geocells.get_mut(&coord).map(|g| &mut g.asset)
    }

    pub(in crate::layers) fn open_assets_iter(
        &self,
    ) -> impl Iterator<Item = (GeocellCoord, &RasterAsset)> {
        self.open_geocells.iter().map(|(&c, g)| (c, &g.asset))
    }

    pub(in crate::layers) fn visible_geocells(&self) -> &[GeocellCoord] {
        &self.visible_geocells
    }

    pub(in crate::layers) const fn too_coarse(&self) -> bool {
        self.too_coarse
    }

    pub(in crate::layers) fn visible_open_count(&self) -> usize {
        if self.too_coarse {
            return 0;
        }
        self.visible_geocells
            .iter()
            .filter(|c| self.open_geocells.contains_key(c))
            .count()
    }

    /// Update the frame's visible geocell set, touch LRU ticks for visible open
    /// geocells, clear `wanted` on off-screen open geocells, and queue stream
    /// cancellations for any open geocell transitioning from visible to
    /// off-screen / `TooCoarse`.
    pub(in crate::layers) fn update_visible_geocells(&mut self, query: VisibleGeocellQuery) {
        match query {
            VisibleGeocellQuery::TooCoarse => {
                self.too_coarse = true;
                self.visible_geocells.clear();
                for g in self.open_geocells.values_mut() {
                    if g.was_visible {
                        g.was_visible = false;
                        self.deactivated_streams.push(g.asset.meta().stream_key());
                    }
                    g.asset.clear_wanted();
                }
            }
            VisibleGeocellQuery::Geocells(coords) => {
                self.too_coarse = false;
                self.visible_geocells = coords;
                self.lru_tick = self.lru_tick.saturating_add(1);
                let tick = self.lru_tick;
                for (&coord, g) in &mut self.open_geocells {
                    if self.visible_geocells.contains(&coord) {
                        g.last_used_tick = tick;
                        g.was_visible = true;
                    } else {
                        if g.was_visible {
                            g.was_visible = false;
                            self.deactivated_streams.push(g.asset.meta().stream_key());
                        }
                        g.asset.clear_wanted();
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
    pub(in crate::layers) fn take_geocells_to_load(
        &mut self,
        parent_cancel: &CancelToken,
        mut alloc_seq: impl FnMut() -> u64,
    ) -> Vec<PendingGeocellLoad> {
        // Cancel stale in-flight opens no longer visible (or when too coarse).
        self.loading_geocells.retain(|coord, entry| {
            let keep = !self.too_coarse && self.visible_geocells.contains(coord);
            if !keep {
                entry.cancel.cancel();
            }
            keep
        });
        // Drop transient errors for geocells that panned away so panning back
        // retries cleanly without requiring a manual click.
        if !self.failed_geocells.is_empty() {
            self.failed_geocells
                .retain(|coord, _| self.visible_geocells.contains(coord));
        }

        if self.too_coarse {
            return Vec::new();
        }

        let mut to_spawn = Vec::new();
        for &coord in &self.visible_geocells {
            if self.loading_geocells.len() >= MAX_IN_FLIGHT_GEOCELL_OPENS {
                break;
            }
            if self.open_geocells.contains_key(&coord)
                || self.loading_geocells.contains_key(&coord)
                || self.negative_ocean_set.contains(&coord)
                || self.failed_geocells.contains_key(&coord)
            {
                continue;
            }
            let open_seq = alloc_seq();
            let cancel = parent_cancel.child_token();
            let url = self.geocell_url(coord);
            self.loading_geocells.insert(
                coord,
                LoadingGeocell {
                    open_seq,
                    cancel: cancel.clone(),
                },
            );
            to_spawn.push(PendingGeocellLoad {
                coord,
                open_seq,
                url,
                cancel,
            });
        }
        to_spawn
    }

    pub(in crate::layers) fn has_loading_seq(&self, coord: GeocellCoord, open_seq: u64) -> bool {
        self.loading_geocells
            .get(&coord)
            .is_some_and(|e| e.open_seq == open_seq)
    }

    /// Record completion of an asynchronous geocell open, updating the open LRU,
    /// bounded `404` ocean negative cache, or transient failure map.
    pub(in crate::layers) fn complete_geocell_open(
        &mut self,
        coord: GeocellCoord,
        open_seq: u64,
        outcome: DemMosaicGeocellComplete,
    ) -> Option<CompletedGeocellOpen> {
        if !self.has_loading_seq(coord, open_seq) {
            return None;
        }
        self.loading_geocells.remove(&coord);

        let mut evicted_streams = Vec::new();
        match outcome {
            DemMosaicGeocellComplete::Opened(asset) => {
                self.seen_source_ids.insert(asset.source_id());
                self.seen_stream_keys.insert(asset.meta().stream_key());
                self.failed_geocells.remove(&coord);
                self.lru_tick = self.lru_tick.saturating_add(1);
                let tick = self.lru_tick;
                let visible_now = !self.too_coarse && self.visible_geocells.contains(&coord);
                self.open_geocells.insert(
                    coord,
                    OpenGeocell {
                        asset: *asset,
                        last_used_tick: tick,
                        was_visible: visible_now,
                    },
                );
                self.evict_excess_open_geocells(&mut evicted_streams);
            }
            DemMosaicGeocellComplete::NotFound => {
                self.failed_geocells.remove(&coord);
                self.record_negative_ocean(coord);
            }
            DemMosaicGeocellComplete::Offline => {
                self.failed_geocells.remove(&coord);
            }
            DemMosaicGeocellComplete::Failed(err) => {
                tracing::warn!(
                    geocell = %coord.short_label(),
                    error = %err,
                    "DEM mosaic geocell open failed"
                );
                self.failed_geocells.insert(coord, err);
            }
        }
        Some(CompletedGeocellOpen { evicted_streams })
    }

    fn record_negative_ocean(&mut self, coord: GeocellCoord) {
        if !self.negative_ocean_set.insert(coord) {
            return;
        }
        self.negative_ocean_order.push_back(coord);
        while self.negative_ocean_order.len() > MAX_NEGATIVE_CACHE_ENTRIES {
            if let Some(oldest) = self.negative_ocean_order.pop_front() {
                self.negative_ocean_set.remove(&oldest);
            }
        }
    }

    fn evict_excess_open_geocells(&mut self, evicted_streams: &mut Vec<StreamKey>) {
        while self.open_geocells.len() > MAX_OPEN_GEOCELLS {
            // Prefer evicting non-visible geocells first; fall back to oldest
            // overall if all open geocells are visible (invariant: visible <= 16).
            let victim = self
                .open_geocells
                .iter()
                .filter(|(c, _)| !self.visible_geocells.contains(c))
                .min_by_key(|(c, g)| (g.last_used_tick, **c))
                .map(|(&c, _)| c)
                .or_else(|| {
                    self.open_geocells
                        .iter()
                        .min_by_key(|(c, g)| (g.last_used_tick, **c))
                        .map(|(&c, _)| c)
                });
            let Some(victim_coord) = victim else {
                break;
            };
            if let Some(removed) = self.open_geocells.remove(&victim_coord) {
                evicted_streams.push(removed.asset.meta().stream_key());
            }
        }
    }

    pub(in crate::layers) fn cancel_all_loading(&mut self) {
        for (_, entry) in self.loading_geocells.drain() {
            entry.cancel.cancel();
        }
    }

    pub(in crate::layers) fn clear_all_wanted(&mut self) {
        self.visible_geocells.clear();
        self.deactivated_streams.clear();
        for g in self.open_geocells.values_mut() {
            g.was_visible = false;
            g.asset.clear_wanted();
        }
    }

    /// Active streams belonging to currently visible open geocells.
    pub(in crate::layers) fn active_streams(&self) -> Vec<&LayerStream> {
        if self.too_coarse {
            return Vec::new();
        }
        self.visible_geocells
            .iter()
            .filter_map(|c| self.open_geocells.get(c).map(|g| g.asset.stream()))
            .collect()
    }

    pub(in crate::layers) fn active_stream_count(&self) -> usize {
        self.visible_open_count()
    }

    pub(in crate::layers) fn all_source_ids(&self) -> Vec<SourceId> {
        self.seen_source_ids.iter().copied().collect()
    }

    pub(in crate::layers) fn all_stream_keys(&self) -> Vec<StreamKey> {
        self.seen_stream_keys.iter().copied().collect()
    }

    pub(in crate::layers) fn has_source(&self, source_id: SourceId) -> bool {
        self.seen_source_ids.contains(&source_id)
    }

    pub(in crate::layers) fn observe_stream_tile_bytes(&mut self, stream: StreamKey, bytes: usize) {
        let mut matched = false;
        for g in self.open_geocells.values_mut() {
            if g.asset.stream().stream_key() == stream {
                g.asset.observe_stream_tile_bytes(stream, bytes);
                matched = true;
            }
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
        if self.open_geocells.is_empty() {
            ScratchDemand::NONE
        } else {
            ScratchDemand {
                float_bands: 0,
                needs_u8_mask: false,
                rgba_targets: 1,
            }
        }
    }

    pub(in crate::layers) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        if let Some(first) = self
            .visible_geocells
            .iter()
            .find_map(|c| self.open_geocells.get(c))
            && let Some(gsd) = first.asset.geo().source_pixel_size_m()
        {
            return Some(gsd);
        }
        Some((30.0, 30.0))
    }

    pub(in crate::layers) fn to_summary(&self) -> DemMosaicSummary {
        let gutter_fallback = self
            .open_geocells
            .values()
            .any(|g| g.asset.meta().spec.gutter == 0);
        let last_error = self
            .failed_geocells
            .iter()
            .min_by_key(|(c, _)| **c)
            .map(|(c, err)| format!("{}: {err}", c.short_label()));
        DemMosaicSummary {
            preset: self.preset,
            relief: ReliefSummary {
                mode: self.style.mode(),
                blend_mode: self.style.blend_mode(),
                sun_azimuth_deg: self.style.sun_azimuth_deg(),
                sun_altitude_deg: self.style.sun_altitude_deg(),
                z_factor: self.style.z_factor(),
                slope_max_deg: self.style.slope_max_deg(),
                colormap: self.style.colormap(),
                invert_colormap: self.style.invert_colormap(),
                scale: 1.0,
                offset: 0.0,
                vertical_label: Some(self.preset.vertical_label().to_owned()),
                gutter_fallback,
            },
            open_geocells: self.open_geocells.len(),
            loading_geocells: self.loading_geocells.len(),
            ocean_geocells_cached: self.negative_ocean_set.len(),
            failed_geocells: self.failed_geocells.len(),
            last_error,
            visible_geocells: self.visible_geocells.len(),
            too_coarse: self.too_coarse,
            max_open_geocells: MAX_OPEN_GEOCELLS,
        }
    }

    pub(in crate::layers) fn to_persist_entry(
        &self,
        title: String,
        visible: bool,
        opacity: f32,
    ) -> DemMosaicPersistEntry {
        DemMosaicPersistEntry {
            title,
            preset: self.preset,
            custom_base_url: self.custom_base_url.clone(),
            visible,
            opacity,
            relief: self.style.to_spec(),
        }
    }
}

#[cfg(test)]
#[path = "dem_mosaic_tests.rs"]
mod tests;
