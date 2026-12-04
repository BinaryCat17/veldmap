//! Multi-temporal `Timeline` overlay layer (`LayerKind::Timeline`) supporting
//! dated local folders and STAC AOI time series with bounded LRU open epochs
//! via [`AsyncSlotCache`], asset-only [`SceneContent`], cloud-cover filtering,
//! adjacent-date prefetch (`active_idx ± 1`), instant stale-request
//! cancellation on scrub, and dual-epoch GPU scalar diffing / 0%-bleed-through
//! RGB cross-fading.

mod edits;
mod epoch;
mod lifecycle;
mod scan;
mod summary;
mod types;

use veldmap_core::clock::UtcDate;
use veldmap_core::domain::QaMaskSchema;
use veldmap_core::geo::FootprintBounds;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat, SourceId, StreamKey};

use crate::clamp_unit_ratio;
use crate::colormap::ColormapId;

use super::asset::LayerStream;
use super::band_math::BandMathStyle;
use super::scene_content::SceneContent;
use super::slot_cache::AsyncSlotCache;
use super::style::{LayerStyle, LayerStyleSpec, ScientificStyle};

pub(super) use epoch::{
    LoadingEpochBuildContext, PendingEpochLoad, ReadyTimelineEpoch, TimelineEpoch,
    TimelineEpochComplete,
};
pub(crate) use scan::{ScannedTimelineFile, scan_dated_raster_folder};
#[cfg(test)]
pub(crate) use types::TimelineEpochSummary;
pub(crate) use types::{
    TimelineCompareMode, TimelineEpochLoadState, TimelineEpochSourceSpec, TimelineEpochSpec,
    TimelineOpenRequest, TimelineSummary,
};

/// Maximum number of epochs kept open concurrently inside one `Timeline` layer.
pub(super) const MAX_OPEN_TIMELINE_EPOCHS: usize = 6;

/// Maximum simultaneous in-flight epoch opens per `Timeline` layer (`active`,
/// `ref`, `prev`, `next`).
const MAX_IN_FLIGHT_TIMELINE_OPENS: usize = 4;

/// Tile budget cap per adjacent prefetched epoch stream so background warming
/// of `active_idx ± 1` stays coarse/lightweight and never starves the active
/// epoch's LOD.
pub(super) const TIMELINE_PREFETCH_CAP_TILES: usize = 4;

/// Read-only snapshot of a `Timeline` layer's scalar-diff colormap & stretch
/// parameters.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TimelineDiffStyle {
    pub(crate) colormap: ColormapId,
    pub(crate) invert_colormap: bool,
    pub(crate) stretch_min: f64,
    pub(crate) stretch_max: f64,
}

fn normalize_initial_diff_range(
    recipe_id: Option<&str>,
    band_math_style: Option<&BandMathStyle>,
    req_min: Option<f64>,
    req_max: Option<f64>,
) -> (f64, f64) {
    let (default_min, default_max) = match band_math_style {
        Some(s) if s.is_scalar() => {
            let rid = recipe_id.or_else(|| s.recipe_id());
            let d = super::band_math::default_diff_style_for_recipe(rid);
            (d.stretch_min, d.stretch_max)
        }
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
    if len < 2 {
        return TimelineCompareMode::Single;
    }
    match req_compare.unwrap_or(TimelineCompareMode::Single) {
        TimelineCompareMode::Single => TimelineCompareMode::Single,
        TimelineCompareMode::ScalarDiff { ref_idx } => {
            if band_math_style.is_some_and(|s| !s.is_diffable()) {
                TimelineCompareMode::Single
            } else {
                TimelineCompareMode::ScalarDiff {
                    ref_idx: ref_idx.min(len - 1),
                }
            }
        }
        TimelineCompareMode::CrossFade { ref_idx, blend_t } => {
            if band_math_style.is_some_and(BandMathStyle::is_scalar) {
                TimelineCompareMode::Single
            } else {
                TimelineCompareMode::CrossFade {
                    ref_idx: ref_idx.min(len - 1),
                    blend_t: clamp_unit_ratio(blend_t),
                }
            }
        }
        TimelineCompareMode::EpochSwipe { ref_idx } => TimelineCompareMode::EpochSwipe {
            ref_idx: ref_idx.min(len - 1),
        },
    }
}

/// Data payload for `LayerKind::Timeline`.
pub(super) struct TimelineLayerData {
    epochs: Vec<TimelineEpoch>,
    slots: AsyncSlotCache<usize, SceneContent>,
    recipe_id: Option<String>,
    qa_schema: Option<QaMaskSchema>,
    band_math_style: Option<BandMathStyle>,
    single_style: Option<LayerStyleSpec>,
    single_layer_style: Option<LayerStyle>,
    /// Tracks the initiating `(SourceId, BandKey, decode_rev)` of an in-flight
    /// `BandStats` scan on `single_layer_style` so LRU-evicting that epoch
    /// cancels/unblocks `Loading` cleanly instead of stranding the shared style.
    loading_stats_target: Option<(SourceId, BandKey, u32)>,
    active_idx: usize,
    compare: TimelineCompareMode,
    max_cloud_cover: Option<f32>,
    diff_colormap: ColormapId,
    diff_invert_colormap: bool,
    diff_stretch_min: f64,
    diff_stretch_max: f64,
    last_known_footprint: Option<FootprintBounds>,
    fly_to_on_first_ready: bool,
}

impl TimelineLayerData {
    pub(super) fn from_request(req: TimelineOpenRequest) -> Self {
        let len = req.epochs.len();
        let active_idx = req
            .active_idx
            .unwrap_or_else(|| len.saturating_sub(1))
            .min(len.saturating_sub(1));
        let has_qa = req.epochs.iter().any(|e| {
            matches!(
                &e.source,
                TimelineEpochSourceSpec::BandMath { qa: Some(_), .. }
            )
        });
        let band_math_style = req
            .band_math_style
            .as_ref()
            .map(|spec| BandMathStyle::from_spec(spec, has_qa))
            .or_else(|| {
                req.recipe_id
                    .as_deref()
                    .map(|rid| BandMathStyle::from_recipe_id(rid, req.qa_schema.clone(), has_qa))
            });
        let resolved_recipe_id = req
            .recipe_id
            .as_deref()
            .or_else(|| band_math_style.as_ref().and_then(BandMathStyle::recipe_id));
        let (diff_stretch_min, diff_stretch_max) = normalize_initial_diff_range(
            resolved_recipe_id,
            band_math_style.as_ref(),
            req.diff_stretch_min,
            req.diff_stretch_max,
        );
        let default_diff_colormap =
            super::band_math::default_diff_style_for_recipe(resolved_recipe_id).colormap;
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
            })
            .collect();

        let mut data = Self {
            epochs,
            slots: AsyncSlotCache::new(MAX_OPEN_TIMELINE_EPOCHS, MAX_IN_FLIGHT_TIMELINE_OPENS),
            recipe_id: req.recipe_id,
            qa_schema: req.qa_schema,
            band_math_style,
            single_style: req.single_style,
            single_layer_style: None,
            loading_stats_target: None,
            active_idx,
            compare,
            max_cloud_cover: req
                .max_cloud_cover
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 100.0)),
            diff_colormap: req.diff_colormap.unwrap_or(default_diff_colormap),
            diff_invert_colormap: req.diff_invert_colormap,
            diff_stretch_min,
            diff_stretch_max,
            last_known_footprint: None,
            fly_to_on_first_ready: req.fly_to,
        };
        data.clamp_active_to_filter();
        data.clamp_compare_ref_to_filter();
        data
    }

    pub(super) fn has_any_qa_source(&self) -> bool {
        self.epochs.iter().any(|e| {
            matches!(
                &e.source,
                TimelineEpochSourceSpec::BandMath { qa: Some(_), .. }
            )
        })
    }

    pub(super) fn qa_mask_enabled(&self) -> bool {
        self.band_math_style
            .as_ref()
            .is_some_and(BandMathStyle::qa_mask_enabled)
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

    pub(super) fn single_layer_style(&self) -> Option<&LayerStyle> {
        self.single_layer_style.as_ref()
    }

    pub(super) fn epoch(&self, idx: usize) -> Option<&TimelineEpoch> {
        self.epochs.get(idx)
    }

    pub(super) fn epoch_count(&self) -> usize {
        self.epochs.len()
    }

    pub(super) fn epoch_content(&self, idx: usize) -> Option<&SceneContent> {
        self.slots.get_ready(&idx)
    }

    pub(super) fn epoch_content_mut(&mut self, idx: usize) -> Option<&mut SceneContent> {
        self.slots.get_ready_mut(&idx)
    }

    pub(super) fn is_remote(&self) -> bool {
        self.epochs.iter().any(|e| e.source.is_remote())
    }

    pub(super) fn remote_url(&self) -> Option<&str> {
        self.active_ready_content()
            .and_then(|c| c.reference_asset().remote_url())
            .or_else(|| {
                self.slots
                    .ready_values()
                    .find_map(|c| c.reference_asset().remote_url())
            })
    }

    /// Return the inclusive `(min_date, max_date)` span across all ISO-dated
    /// epochs in this timeline, if any.
    #[cfg(test)]
    pub(super) fn date_bounds(&self) -> Option<(UtcDate, UtcDate)> {
        let mut min_d: Option<UtcDate> = None;
        let mut max_d: Option<UtcDate> = None;
        for ep in &self.epochs {
            if let Some(d) = UtcDate::parse_iso(&ep.date_label) {
                min_d = Some(min_d.map_or(d, |cur| cur.min(d)));
                max_d = Some(max_d.map_or(d, |cur| cur.max(d)));
            }
        }
        Some((min_d?, max_d?))
    }

    /// Return the active epoch's parsed UTC date, if its `date_label` is ISO.
    pub(super) fn active_epoch_date(&self) -> Option<UtcDate> {
        self.active_epoch()
            .and_then(|e| UtcDate::parse_iso(e.date_label()))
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

    pub(super) fn active_ready_content(&self) -> Option<&SceneContent> {
        self.slots.get_ready(&self.active_idx)
    }

    pub(super) fn ref_ready_content(&self) -> Option<&SceneContent> {
        self.compare
            .ref_idx()
            .filter(|&r| r != self.active_idx)
            .and_then(|i| self.slots.get_ready(&i))
    }

    /// Return `(active_content, ref_content)` when both epochs are ready.
    pub(super) fn active_and_ref_content(&self) -> Option<(&SceneContent, &SceneContent)> {
        Some((self.active_ready_content()?, self.ref_ready_content()?))
    }

    pub(super) fn any_ready_content(&self) -> Option<&SceneContent> {
        self.active_ready_content()
            .or_else(|| self.ref_ready_content())
            .or_else(|| self.slots.ready_values().next())
    }

    pub(super) fn footprint(&self) -> Option<FootprintBounds> {
        self.active_ready_content()
            .and_then(SceneContent::footprint)
            .or_else(|| self.slots.ready_values().find_map(SceneContent::footprint))
            .or(self.last_known_footprint)
    }

    pub(super) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        self.active_ready_content()
            .and_then(SceneContent::source_pixel_size_m)
            .or_else(|| {
                self.slots
                    .ready_values()
                    .find_map(SceneContent::source_pixel_size_m)
            })
    }

    pub(super) fn active_streams(&self) -> Vec<&LayerStream> {
        let qa_enabled = self.qa_mask_enabled();
        let mut out = Vec::new();
        for idx in self.needed_epoch_indices() {
            if let Some(content) = self.epoch_content(idx) {
                content.push_active_streams(qa_enabled, &mut out);
            }
        }
        out
    }

    /// Collect active streams strictly for rendered epochs (`active` + comparison `ref`).
    pub(super) fn render_streams(&self) -> Vec<&LayerStream> {
        let qa_enabled = self.qa_mask_enabled();
        let mut out = Vec::new();
        for idx in self.render_epoch_indices().into_iter().flatten() {
            if let Some(content) = self.epoch_content(idx) {
                content.push_active_streams(qa_enabled, &mut out);
            }
        }
        out
    }

    pub(super) fn active_stream_count(&self) -> usize {
        let qa_enabled = self.qa_mask_enabled();
        self.needed_epoch_indices()
            .into_iter()
            .filter_map(|idx| self.epoch_content(idx))
            .map(|c| c.active_stream_count(qa_enabled))
            .sum()
    }

    pub(super) fn all_source_ids(&self) -> Vec<SourceId> {
        #[cfg(debug_assertions)]
        for content in self.slots.ready_values() {
            content.for_each_asset(|a| {
                debug_assert!(self.slots.has_seen_source(a.source_id()));
            });
        }
        self.slots.seen_source_ids()
    }

    /// Return `true` if `source_id` has been opened by this timeline (O(1)
    /// `HashSet` lookup including LRU-evicted epochs whose GPU tiles stay warm).
    pub(super) fn has_source(&self, source_id: SourceId) -> bool {
        self.slots.has_seen_source(source_id)
    }

    pub(super) fn has_single_source_rev(&self, source_id: SourceId, decode_rev: u32) -> bool {
        if self
            .loading_stats_target
            .is_some_and(|(s, _, r)| s == source_id && r == decode_rev)
        {
            return true;
        }
        self.slots.ready_values().any(|c| {
            matches!(
                c,
                SceneContent::Single(asset)
                    if asset.source_id() == source_id && asset.meta().spec.decode_rev == decode_rev
            )
        })
    }

    pub(super) fn has_remote_source(&self, source_id: SourceId) -> bool {
        self.is_remote() && self.slots.has_seen_source(source_id)
    }

    pub(super) fn all_stream_keys(&self) -> Vec<StreamKey> {
        self.slots.seen_stream_keys()
    }

    pub(super) fn begin_active_stats_job(&mut self, job_id: u64, cancel: CancelToken) {
        let target = match self.active_ready_content() {
            Some(SceneContent::Single(asset)) => Some((
                asset.source_id(),
                asset.meta().spec.band,
                asset.meta().spec.decode_rev,
            )),
            _ => None,
        };
        if let (Some(target), Some(style)) = (target, self.single_layer_style.as_mut()) {
            self.loading_stats_target = Some(target);
            style.scientific_mut().begin_loading(job_id, cancel);
        }
    }

    pub(super) fn cancel_stats_jobs(&mut self) {
        self.loading_stats_target = None;
        if let Some(style) = self.single_layer_style.as_mut() {
            style.scientific_mut().cancel_loading();
        }
    }

    /// If an LRU-evicted epoch owned the currently in-flight `BandStats` scan,
    /// cancel and reset `Loading` immediately so the shared `single_layer_style`
    /// never strands in `Loading` across epoch swaps.
    pub(super) fn cancel_stats_if_evicted(&mut self, evicted: &SceneContent) {
        let Some((target_src, target_band, target_rev)) = self.loading_stats_target else {
            return;
        };
        let mut matched = false;
        evicted.for_each_asset(|a| {
            if a.source_id() == target_src
                && a.meta().spec.band == target_band
                && a.meta().spec.decode_rev == target_rev
            {
                matched = true;
            }
        });
        if matched {
            self.cancel_stats_jobs();
        }
    }

    pub(super) fn apply_scientific_stats_for_source(
        &mut self,
        source_id: SourceId,
        band: BandKey,
        mut apply: impl FnMut(&mut ScientificStyle) -> bool,
    ) -> bool {
        let matches_loading = self
            .loading_stats_target
            .is_some_and(|(s, b, _)| s == source_id && b == band);
        let matches_ready = matches_loading
            || self.slots.ready_values().any(|c| {
                matches!(
                    c,
                    SceneContent::Single(asset)
                        if asset.source_id() == source_id
                            && asset.meta().spec.band == band
                            && asset.meta().spec.format == PixelFormat::R32Float
                )
            });
        if !matches_ready {
            return false;
        }
        let applied = self
            .single_layer_style
            .as_mut()
            .is_some_and(|style| apply(style.scientific_mut()));
        if self
            .single_layer_style
            .as_ref()
            .is_none_or(|style| !style.scientific().is_loading())
        {
            self.loading_stats_target = None;
        }
        applied
    }

    pub(super) fn clear_all_wanted(&mut self) {
        for content in self.slots.ready_values_mut() {
            content.clear_wanted();
        }
    }

    pub(super) fn clear_unneeded_wanted(&mut self, needed: &[usize]) {
        for (&idx, content) in self.slots.ready_iter_mut() {
            if !needed.contains(&idx) {
                content.clear_wanted();
            }
        }
    }

    pub(super) fn observe_stream_tile_bytes(&mut self, stream: StreamKey, bytes: usize) {
        for content in self.slots.ready_values_mut() {
            let _ = content.observe_stream_tile_bytes(stream, bytes);
        }
    }
}

#[cfg(test)]
#[path = "timeline_tests.rs"]
mod tests;
