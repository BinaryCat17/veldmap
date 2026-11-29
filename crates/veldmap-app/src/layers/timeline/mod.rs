//! Multi-temporal `Timeline` overlay layer (`LayerKind::Timeline`) supporting
//! dated local folders and STAC AOI time series with bounded LRU open epochs,
//! cloud-cover filtering, adjacent-date prefetch (`active_idx ± 1`), instant
//! stale-request cancellation on scrub, and dual-epoch GPU scalar diffing /
//! 0%-bleed-through RGB cross-fading.

mod edits;
mod epoch;
mod lifecycle;
mod scan;
mod summary;
mod types;

use veldmap_core::geo::FootprintBounds;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat, SourceId, StreamKey};

use crate::clamp_unit_ratio;
use crate::colormap::ColormapId;

use super::asset::LayerStream;
use super::band_math::{BandMathPreset, BandMathStyle};
use super::style::{LayerStyleSpec, ScientificStyle};

use epoch::TimelineEpochState;
pub(super) use epoch::{
    LoadingEpochBuildContext, PendingEpochLoad, TimelineEpoch, TimelineEpochContent,
};
pub(crate) use scan::{ScannedTimelineFile, scan_dated_raster_folder};
pub(crate) use types::{
    TimelineCompareMode, TimelineEpochLoadState, TimelineEpochPersistEntry,
    TimelineEpochPersistSource, TimelineEpochSourceSpec, TimelineEpochSpec, TimelineOpenRequest,
    TimelineSummary,
};

/// Maximum number of epochs kept open concurrently inside one `Timeline` layer.
pub(super) const MAX_OPEN_TIMELINE_EPOCHS: usize = 6;

/// Tile budget cap per adjacent prefetched epoch stream so background warming
/// of `active_idx ± 1` stays coarse/lightweight and never starves the active
/// epoch's LOD.
pub(super) const TIMELINE_PREFETCH_CAP_TILES: usize = 4;

/// Read-only snapshot of a `Timeline` layer's scalar-diff colormap & stretch
/// parameters.
#[derive(Clone, Copy, Debug)]
pub(super) struct TimelineDiffStyle {
    pub(super) colormap: ColormapId,
    pub(super) invert_colormap: bool,
    pub(super) stretch_min: f64,
    pub(super) stretch_max: f64,
}

fn normalize_initial_diff_range(
    band_math_style: Option<&BandMathStyle>,
    req_min: Option<f64>,
    req_max: Option<f64>,
) -> (f64, f64) {
    let (default_min, default_max) = match band_math_style {
        Some(s) if s.formula().is_scalar() => (-0.5, 0.5),
        _ => (-10.0, 10.0),
    };
    let raw_min = req_min.filter(|v| v.is_finite()).unwrap_or(default_min);
    let raw_max = req_max.filter(|v| v.is_finite()).unwrap_or(default_max);
    if (raw_max - raw_min).abs() > 1e-12 {
        if raw_min < raw_max {
            (raw_min, raw_max)
        } else {
            (raw_max, raw_min)
        }
    } else {
        (default_min, default_max)
    }
}

fn normalize_initial_compare_mode(
    len: usize,
    band_math_style: Option<&BandMathStyle>,
    req_compare: Option<TimelineCompareMode>,
) -> TimelineCompareMode {
    // Validate compare mode against known BandMath style and epoch count
    // (for Single timelines where pixel format isn't known until open,
    // preserve ScalarDiff/CrossFade and gate rendering/readout on ready formats).
    if len < 2 {
        return TimelineCompareMode::Single;
    }
    match req_compare.unwrap_or(TimelineCompareMode::Single) {
        TimelineCompareMode::Single => TimelineCompareMode::Single,
        TimelineCompareMode::ScalarDiff { ref_idx } => {
            if band_math_style.is_some_and(|s| !s.formula().is_scalar()) {
                TimelineCompareMode::Single
            } else {
                TimelineCompareMode::ScalarDiff {
                    ref_idx: ref_idx.min(len - 1),
                }
            }
        }
        TimelineCompareMode::CrossFade { ref_idx, blend_t } => {
            if band_math_style.is_some_and(|s| s.formula().is_scalar()) {
                TimelineCompareMode::Single
            } else {
                TimelineCompareMode::CrossFade {
                    ref_idx: ref_idx.min(len - 1),
                    blend_t: clamp_unit_ratio(blend_t),
                }
            }
        }
    }
}

/// Data payload for `LayerKind::Timeline`.
pub(super) struct TimelineLayerData {
    epochs: Vec<TimelineEpoch>,
    recipe_preset: Option<BandMathPreset>,
    band_math_style: Option<BandMathStyle>,
    single_style: Option<LayerStyleSpec>,
    active_idx: usize,
    compare: TimelineCompareMode,
    max_cloud_cover: Option<f32>,
    diff_colormap: ColormapId,
    diff_invert_colormap: bool,
    diff_stretch_min: f64,
    diff_stretch_max: f64,
    last_known_footprint: Option<FootprintBounds>,
    fly_to_on_first_ready: bool,
    /// All `SourceId`s ever opened by any epoch of this timeline (including
    /// LRU-evicted epochs whose GPU tiles stay warm for zero-purge scrubbing),
    /// ensuring layer removal / `clear_all` purges every touched source cleanly.
    seen_source_ids: Vec<SourceId>,
    /// All `StreamKey`s ever opened by any epoch of this timeline.
    seen_stream_keys: Vec<StreamKey>,
    use_seq: u64,
}

impl TimelineLayerData {
    pub(super) fn from_request(req: TimelineOpenRequest) -> Self {
        let len = req.epochs.len();
        let active_idx = req
            .active_idx
            .unwrap_or_else(|| len.saturating_sub(1))
            .min(len.saturating_sub(1));
        let has_scl = req.epochs.iter().any(|e| {
            matches!(
                &e.source,
                TimelineEpochSourceSpec::BandMath { scl: Some(_), .. }
            )
        });
        let band_math_style = req
            .band_math_style
            .as_ref()
            .map(|spec| BandMathStyle::from_spec(spec, has_scl))
            .or_else(|| {
                req.recipe_preset
                    .map(|preset| BandMathStyle::from_preset(preset, has_scl))
            });
        let (diff_stretch_min, diff_stretch_max) = normalize_initial_diff_range(
            band_math_style.as_ref(),
            req.diff_stretch_min,
            req.diff_stretch_max,
        );
        let compare = normalize_initial_compare_mode(len, band_math_style.as_ref(), req.compare);
        let epochs = req
            .epochs
            .into_iter()
            .map(|e| TimelineEpoch {
                label: e.label,
                date_label: e.date_label,
                sort_key: e.sort_key,
                cloud_cover: e.cloud_cover.filter(|v| v.is_finite()),
                source: e.source,
                state: TimelineEpochState::Unloaded,
            })
            .collect();

        let mut data = Self {
            epochs,
            recipe_preset: req.recipe_preset,
            band_math_style,
            single_style: req.single_style,
            active_idx,
            compare,
            max_cloud_cover: req
                .max_cloud_cover
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 100.0)),
            diff_colormap: req.diff_colormap.unwrap_or(ColormapId::RdBu),
            diff_invert_colormap: req.diff_invert_colormap,
            diff_stretch_min,
            diff_stretch_max,
            last_known_footprint: None,
            fly_to_on_first_ready: req.fly_to,
            seen_source_ids: Vec::new(),
            seen_stream_keys: Vec::new(),
            use_seq: 1,
        };
        data.clamp_active_to_filter();
        data.clamp_compare_ref_to_filter();
        data
    }

    pub(super) fn has_any_scl_source(&self) -> bool {
        self.epochs.iter().any(|e| {
            matches!(
                &e.source,
                TimelineEpochSourceSpec::BandMath { scl: Some(_), .. }
            )
        })
    }

    pub(super) fn active_idx(&self) -> usize {
        self.active_idx
    }

    pub(super) fn compare(&self) -> TimelineCompareMode {
        self.compare
    }

    pub(super) fn diff_style(&self) -> TimelineDiffStyle {
        TimelineDiffStyle {
            colormap: self.diff_colormap,
            invert_colormap: self.diff_invert_colormap,
            stretch_min: self.diff_stretch_min,
            stretch_max: self.diff_stretch_max,
        }
    }

    pub(super) fn band_math_style(&self) -> Option<&BandMathStyle> {
        self.band_math_style.as_ref()
    }

    pub(super) fn single_style(&self) -> Option<&LayerStyleSpec> {
        self.single_style.as_ref()
    }

    pub(super) fn epoch(&self, idx: usize) -> Option<&TimelineEpoch> {
        self.epochs.get(idx)
    }

    pub(super) fn epoch_content(&self, idx: usize) -> Option<&TimelineEpochContent> {
        self.epochs.get(idx).and_then(TimelineEpoch::ready_content)
    }

    pub(super) fn epoch_content_mut(&mut self, idx: usize) -> Option<&mut TimelineEpochContent> {
        self.epochs
            .get_mut(idx)
            .and_then(TimelineEpoch::ready_content_mut)
    }

    pub(super) fn is_remote(&self) -> bool {
        self.epochs.iter().any(|e| e.source.is_remote())
    }

    pub(super) fn remote_url(&self) -> Option<&str> {
        self.active_ready_content()
            .and_then(|c| c.reference_asset().remote_url())
            .or_else(|| {
                self.epochs
                    .iter()
                    .find_map(|e| e.ready_content()?.reference_asset().remote_url())
            })
    }

    /// Return the primary rendered epoch indices: `[Some(active_idx), ref_idx_if_distinct]`.
    pub(super) fn render_epoch_indices(&self) -> [Option<usize>; 2] {
        if self.epochs.is_empty() {
            return [None, None];
        }
        let active = self.active_idx.min(self.epochs.len() - 1);
        let ref_idx = self
            .compare
            .ref_idx()
            .map(|r| r.min(self.epochs.len() - 1))
            .filter(|&r| r != active);
        [Some(active), ref_idx]
    }

    /// Return the adjacent filtered prefetch epoch indices (`active_idx ± 1`),
    /// excluding indices already in `render_epoch_indices()`.
    pub(super) fn adjacent_prefetch_indices(&self) -> [Option<usize>; 2] {
        let filtered = self.filtered_indices();
        let Some(pos) = filtered.iter().position(|&i| i == self.active_idx) else {
            return [None, None];
        };
        let render = self.render_epoch_indices();
        let prev = pos
            .checked_sub(1)
            .and_then(|p| filtered.get(p).copied())
            .filter(|&idx| !render.contains(&Some(idx)));
        let next = filtered
            .get(pos + 1)
            .copied()
            .filter(|&idx| !render.contains(&Some(idx)) && Some(idx) != prev);
        [prev, next]
    }

    /// Return all epoch indices that should stay open/prefetched (`active`, `ref`,
    /// `prev`, `next`), deduplicated in priority order.
    pub(super) fn needed_epoch_indices(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(4);
        for idx in self
            .render_epoch_indices()
            .into_iter()
            .chain(self.adjacent_prefetch_indices())
            .flatten()
        {
            if !out.contains(&idx) {
                out.push(idx);
            }
        }
        out
    }

    pub(super) fn active_epoch(&self) -> Option<&TimelineEpoch> {
        self.epochs.get(self.active_idx)
    }

    pub(super) fn active_ready_content(&self) -> Option<&TimelineEpochContent> {
        self.active_epoch().and_then(TimelineEpoch::ready_content)
    }

    pub(super) fn ref_ready_content(&self) -> Option<&TimelineEpochContent> {
        self.compare
            .ref_idx()
            .filter(|&r| r != self.active_idx)
            .and_then(|i| self.epochs.get(i))
            .and_then(TimelineEpoch::ready_content)
    }

    /// Return `(active_content, ref_content)` when both epochs are ready.
    pub(super) fn active_and_ref_content(
        &self,
    ) -> Option<(&TimelineEpochContent, &TimelineEpochContent)> {
        Some((self.active_ready_content()?, self.ref_ready_content()?))
    }

    pub(super) fn any_ready_content(&self) -> Option<&TimelineEpochContent> {
        self.active_ready_content()
            .or_else(|| self.ref_ready_content())
            .or_else(|| self.epochs.iter().find_map(TimelineEpoch::ready_content))
    }

    pub(super) fn footprint(&self) -> Option<FootprintBounds> {
        self.active_ready_content()
            .and_then(TimelineEpochContent::footprint)
            .or_else(|| {
                self.epochs
                    .iter()
                    .find_map(|e| e.ready_content().and_then(TimelineEpochContent::footprint))
            })
            .or(self.last_known_footprint)
    }

    pub(super) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        self.active_ready_content()
            .and_then(TimelineEpochContent::source_pixel_size_m)
            .or_else(|| {
                self.epochs.iter().find_map(|e| {
                    e.ready_content()
                        .and_then(TimelineEpochContent::source_pixel_size_m)
                })
            })
    }

    pub(super) fn active_streams(&self) -> Vec<&LayerStream> {
        let mut out = Vec::new();
        for idx in self.needed_epoch_indices() {
            if let Some(content) = self.epoch_content(idx) {
                content.push_active_streams(&mut out);
            }
        }
        out
    }

    /// Collect active streams strictly for rendered epochs (`active` + comparison `ref`).
    pub(super) fn render_streams(&self) -> Vec<&LayerStream> {
        let mut out = Vec::new();
        for idx in self.render_epoch_indices().into_iter().flatten() {
            if let Some(content) = self.epoch_content(idx) {
                content.push_active_streams(&mut out);
            }
        }
        out
    }

    pub(super) fn active_stream_count(&self) -> usize {
        self.needed_epoch_indices()
            .into_iter()
            .filter_map(|idx| self.epoch_content(idx))
            .map(TimelineEpochContent::active_stream_count)
            .sum()
    }

    pub(super) fn all_source_ids(&self) -> Vec<SourceId> {
        #[cfg(debug_assertions)]
        for epoch in &self.epochs {
            if let Some(content) = epoch.ready_content() {
                content.for_each_asset(|a| {
                    debug_assert!(self.seen_source_ids.contains(&a.source_id()));
                });
            }
        }
        self.seen_source_ids.clone()
    }

    pub(super) fn has_source(&self, source_id: SourceId) -> bool {
        self.epochs.iter().any(|epoch| {
            epoch
                .ready_content()
                .is_some_and(|c| c.any_asset(|a| a.source_id() == source_id))
        })
    }

    pub(super) fn has_single_source_rev(&self, source_id: SourceId, decode_rev: u32) -> bool {
        self.epochs.iter().any(|e| {
            matches!(
                e.ready_content(),
                Some(TimelineEpochContent::Single { asset, .. })
                    if asset.source_id() == source_id && asset.meta().spec.decode_rev == decode_rev
            )
        })
    }

    pub(super) fn has_source_spec(
        &self,
        source_id: SourceId,
        spec: veldmap_core::tile::TileStreamSpec,
    ) -> bool {
        self.epochs.iter().any(|e| {
            e.ready_content().is_some_and(|c| {
                c.any_asset(|a| a.source_id() == source_id && a.meta().spec == spec)
            })
        })
    }

    pub(super) fn has_remote_source(&self, source_id: SourceId) -> bool {
        self.epochs.iter().any(|epoch| {
            epoch.ready_content().is_some_and(|c| {
                c.any_asset(|a| a.source_id() == source_id && a.source().is_remote())
            })
        })
    }

    pub(super) fn all_stream_keys(&self) -> Vec<StreamKey> {
        #[cfg(debug_assertions)]
        for epoch in &self.epochs {
            if let Some(content) = epoch.ready_content() {
                content.for_each_asset(|a| {
                    debug_assert!(self.seen_stream_keys.contains(&a.meta().stream_key()));
                });
            }
        }
        self.seen_stream_keys.clone()
    }

    pub(super) fn begin_active_stats_job(&mut self, job_id: u64, cancel: CancelToken) {
        if let Some(TimelineEpochContent::Single { style, .. }) =
            self.epoch_content_mut(self.active_idx)
        {
            style.scientific_mut().begin_loading(job_id, cancel);
        }
    }

    pub(super) fn cancel_stats_jobs(&mut self) {
        for epoch in &mut self.epochs {
            if let Some(TimelineEpochContent::Single { style, .. }) = epoch.ready_content_mut() {
                style.scientific_mut().cancel_loading();
            }
        }
    }

    pub(super) fn apply_scientific_stats_for_source(
        &mut self,
        source_id: SourceId,
        band: BandKey,
        mut apply: impl FnMut(&mut ScientificStyle) -> bool,
    ) -> bool {
        let mut changed = false;
        for epoch in &mut self.epochs {
            if let Some(TimelineEpochContent::Single { asset, style }) = epoch.ready_content_mut()
                && asset.source_id() == source_id
                && asset.meta().spec.band == band
                && asset.meta().spec.format == PixelFormat::R32Float
            {
                changed |= apply(style.scientific_mut());
            }
        }
        changed
    }

    pub(super) fn clear_all_wanted(&mut self) {
        for epoch in &mut self.epochs {
            if let Some(content) = epoch.ready_content_mut() {
                content.clear_wanted();
            }
        }
    }

    pub(super) fn clear_unneeded_wanted(&mut self, needed: &[usize]) {
        for (idx, epoch) in self.epochs.iter_mut().enumerate() {
            if !needed.contains(&idx)
                && let Some(content) = epoch.ready_content_mut()
            {
                content.clear_wanted();
            }
        }
    }

    pub(super) fn observe_stream_tile_bytes(&mut self, stream: StreamKey, bytes: usize) {
        for epoch in &mut self.epochs {
            if let Some(content) = epoch.ready_content_mut() {
                content.for_each_asset_mut(|a| a.observe_stream_tile_bytes(stream, bytes));
            }
        }
    }
}

#[cfg(test)]
#[path = "timeline_tests.rs"]
mod tests;
