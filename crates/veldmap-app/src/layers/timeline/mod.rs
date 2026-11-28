//! Multi-temporal `Timeline` overlay layer (`LayerKind::Timeline`) supporting
//! dated local folders and STAC AOI time series with bounded LRU open epochs,
//! cloud-cover filtering, adjacent-date prefetch (`active_idx ± 1`), instant
//! stale-request cancellation on scrub, and dual-epoch GPU scalar diffing /
//! 0%-bleed-through RGB cross-fading.

mod types;

use veldmap_core::geo::FootprintBounds;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat, SourceId, StreamKey};

use crate::colormap::ColormapId;
use crate::render::ScratchDemand;

use super::OverlayPersistEntry;
use super::asset::{LayerStream, RasterAsset};
use super::band_math::{BandMathLayerData, BandMathPreset, BandMathStyle};
use super::style::{LayerStyle, LayerStyleSpec, ScientificStyle};
use super::summary::{build_band_math_summary, build_scientific_categorical_summaries};

pub(crate) use types::{
    TimelineCompareMode, TimelineEpochLoadState, TimelineEpochPersistEntry,
    TimelineEpochPersistSource, TimelineEpochSourceSpec, TimelineEpochSpec, TimelineEpochSummary,
    TimelineOpenRequest, TimelineSummary,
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

/// Pending epoch open parameters returned by
/// [`TimelineLayerData::take_epochs_to_load`].
pub(super) struct PendingEpochLoad {
    pub(super) epoch_idx: usize,
    pub(super) open_seq: u64,
    pub(super) source: TimelineEpochSourceSpec,
    pub(super) cancel: CancelToken,
}

/// Style and label metadata needed to build opened assets for a loading epoch.
pub(super) struct LoadingEpochBuildContext {
    pub(super) label: String,
    pub(super) single_style: Option<LayerStyleSpec>,
    pub(super) band_math_style: Option<BandMathStyle>,
    pub(super) recipe_preset: Option<BandMathPreset>,
}

/// Outcome returned by [`TimelineLayerData::complete_epoch_open`].
pub(super) struct CompletedEpochOpen {
    pub(super) opened_single: bool,
    pub(super) evicted_streams: Vec<StreamKey>,
    pub(super) first_ready_fly_to: Option<Option<FootprintBounds>>,
}

/// Opened runtime content for one epoch in a `Timeline` layer.
pub(super) enum TimelineEpochContent {
    Single {
        asset: Box<RasterAsset>,
        style: LayerStyle,
    },
    BandMath(Box<BandMathLayerData>),
}

impl TimelineEpochContent {
    pub(super) fn reference_asset(&self) -> &RasterAsset {
        match self {
            Self::Single { asset, .. } => asset,
            Self::BandMath(bm) => bm.reference_asset(),
        }
    }

    pub(super) fn footprint(&self) -> Option<FootprintBounds> {
        match self {
            Self::Single { asset, .. } => asset.geo().footprint(),
            Self::BandMath(bm) => bm.footprint(),
        }
    }

    pub(super) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        match self {
            Self::Single { asset, .. } => asset.geo().source_pixel_size_m(),
            Self::BandMath(bm) => bm.source_pixel_size_m(),
        }
    }

    pub(super) fn for_each_asset(&self, mut f: impl FnMut(&RasterAsset)) {
        match self {
            Self::Single { asset, .. } => f(asset),
            Self::BandMath(bm) => {
                for a in bm.assets() {
                    f(a);
                }
            }
        }
    }

    pub(super) fn for_each_asset_mut(&mut self, mut f: impl FnMut(&mut RasterAsset)) {
        match self {
            Self::Single { asset, .. } => f(asset),
            Self::BandMath(bm) => {
                for a in bm.assets_mut() {
                    f(a);
                }
            }
        }
    }

    pub(super) fn push_active_streams<'a>(&'a self, out: &mut Vec<&'a LayerStream>) {
        match self {
            Self::Single { asset, .. } => out.push(asset.stream()),
            Self::BandMath(bm) => {
                for b in &bm.bands {
                    out.push(b.stream());
                }
                if bm.style.scl_mask_enabled
                    && let Some(scl) = &bm.scl
                {
                    out.push(scl.stream());
                }
            }
        }
    }

    pub(super) fn active_stream_count(&self) -> usize {
        match self {
            Self::Single { .. } => 1,
            Self::BandMath(bm) => {
                bm.bands.len() + usize::from(bm.style.scl_mask_enabled && bm.scl.is_some())
            }
        }
    }

    pub(super) fn clear_wanted(&mut self) {
        self.for_each_asset_mut(RasterAsset::clear_wanted);
    }

    pub(super) fn supports_scalar_diff(&self) -> bool {
        match self {
            Self::Single { asset, .. } => asset.meta().spec.format == PixelFormat::R32Float,
            Self::BandMath(bm) => bm.style.formula.is_scalar(),
        }
    }

    pub(super) fn supports_cross_fade(&self) -> bool {
        match self {
            Self::Single { asset, .. } => asset.meta().spec.format == PixelFormat::Rgba8UnormSrgb,
            Self::BandMath(bm) => !bm.style.formula.is_scalar() && bm.bands.len() >= 3,
        }
    }
}

/// Lifecycle state of one epoch inside [`TimelineLayerData`].
enum TimelineEpochState {
    Unloaded,
    Loading {
        open_seq: u64,
        cancel: CancelToken,
    },
    Ready {
        content: TimelineEpochContent,
        last_used_seq: u64,
    },
    Failed(String),
}

/// One chronological epoch managed by [`TimelineLayerData`].
pub(super) struct TimelineEpoch {
    label: String,
    date_label: String,
    sort_key: String,
    cloud_cover: Option<f32>,
    source: TimelineEpochSourceSpec,
    state: TimelineEpochState,
}

impl TimelineEpoch {
    pub(super) fn date_label(&self) -> &str {
        &self.date_label
    }

    pub(super) fn ready_content(&self) -> Option<&TimelineEpochContent> {
        match &self.state {
            TimelineEpochState::Ready { content, .. } => Some(content),
            _ => None,
        }
    }

    pub(super) fn ready_content_mut(&mut self) -> Option<&mut TimelineEpochContent> {
        match &mut self.state {
            TimelineEpochState::Ready { content, .. } => Some(content),
            _ => None,
        }
    }

    fn passes_cloud_filter(&self, max_cloud_cover: Option<f32>) -> bool {
        match (max_cloud_cover, self.cloud_cover) {
            (Some(limit), Some(cc)) => cc <= limit + 1e-3,
            _ => true,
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
        let (default_diff_min, default_diff_max) = match &band_math_style {
            Some(s) if s.formula.is_scalar() => (-0.5, 0.5),
            _ => (-10.0, 10.0),
        };
        let raw_min = req
            .diff_stretch_min
            .filter(|v| v.is_finite())
            .unwrap_or(default_diff_min);
        let raw_max = req
            .diff_stretch_max
            .filter(|v| v.is_finite())
            .unwrap_or(default_diff_max);
        let (diff_stretch_min, diff_stretch_max) = if (raw_max - raw_min).abs() > 1e-12 {
            if raw_min < raw_max {
                (raw_min, raw_max)
            } else {
                (raw_max, raw_min)
            }
        } else {
            (default_diff_min, default_diff_max)
        };
        // Validate compare mode against known BandMath style and epoch count
        // (for Single timelines where pixel format isn't known until open,
        // preserve ScalarDiff/CrossFade and gate rendering/readout on ready formats).
        let compare = if len < 2 {
            TimelineCompareMode::Single
        } else {
            match req.compare.unwrap_or(TimelineCompareMode::Single) {
                TimelineCompareMode::Single => TimelineCompareMode::Single,
                TimelineCompareMode::ScalarDiff { ref_idx } => {
                    if band_math_style
                        .as_ref()
                        .is_some_and(|s| !s.formula.is_scalar())
                    {
                        TimelineCompareMode::Single
                    } else {
                        TimelineCompareMode::ScalarDiff {
                            ref_idx: ref_idx.min(len - 1),
                        }
                    }
                }
                TimelineCompareMode::CrossFade { ref_idx, blend_t } => {
                    if band_math_style
                        .as_ref()
                        .is_some_and(|s| s.formula.is_scalar())
                    {
                        TimelineCompareMode::Single
                    } else {
                        TimelineCompareMode::CrossFade {
                            ref_idx: ref_idx.min(len - 1),
                            blend_t: if blend_t.is_finite() {
                                blend_t.clamp(0.0, 1.0)
                            } else {
                                0.5
                            },
                        }
                    }
                }
            }
        };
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

    pub(super) fn has_band_math_style(&self) -> bool {
        self.band_math_style.is_some()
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

    /// Record all `SourceId`s and `StreamKey`s belonging to a newly opened
    /// epoch so later LRU eviction does not prevent full cache purge on layer
    /// removal or workspace reset.
    fn record_opened_content(&mut self, content: &TimelineEpochContent) {
        content.for_each_asset(|a| {
            let src = a.source_id();
            if !self.seen_source_ids.contains(&src) {
                self.seen_source_ids.push(src);
            }
            let sk = a.meta().stream_key();
            if !self.seen_stream_keys.contains(&sk) {
                self.seen_stream_keys.push(sk);
            }
        });
    }

    fn next_use_seq(&mut self) -> u64 {
        let seq = self.use_seq;
        self.use_seq = self.use_seq.saturating_add(1);
        seq
    }

    /// Cancel/evict unneeded epochs and transition any `Unloaded` needed epochs
    /// into `Loading`, returning `(to_load, cancelled_streams)`.
    pub(super) fn take_epochs_to_load(
        &mut self,
        workspace_cancel: &CancelToken,
        mut alloc_open_seq: impl FnMut() -> u64,
    ) -> (Vec<PendingEpochLoad>, Vec<StreamKey>) {
        let cancelled_streams = self.trim_and_cancel_unneeded();
        let needed = self.needed_epoch_indices();
        let mut to_load = Vec::new();
        for epoch_idx in needed {
            let Some(epoch) = self.epochs.get_mut(epoch_idx) else {
                continue;
            };
            if matches!(epoch.state, TimelineEpochState::Unloaded) {
                let open_seq = alloc_open_seq();
                let cancel = workspace_cancel.child_token();
                epoch.state = TimelineEpochState::Loading {
                    open_seq,
                    cancel: cancel.clone(),
                };
                to_load.push(PendingEpochLoad {
                    epoch_idx,
                    open_seq,
                    source: epoch.source.clone(),
                    cancel,
                });
            }
        }
        (to_load, cancelled_streams)
    }

    /// Mark an epoch failed if `(epoch_idx, open_seq)` still matches its active
    /// `Loading` state.
    pub(super) fn mark_epoch_failed(
        &mut self,
        epoch_idx: usize,
        open_seq: u64,
        error: String,
    ) -> bool {
        let Some(epoch) = self.epochs.get_mut(epoch_idx) else {
            return false;
        };
        if matches!(epoch.state, TimelineEpochState::Loading { open_seq: s, .. } if s == open_seq) {
            epoch.state = TimelineEpochState::Failed(error);
            true
        } else {
            false
        }
    }

    /// Inspect style and label context for `(epoch_idx, open_seq)` if it still
    /// matches the active `Loading` state.
    pub(super) fn loading_epoch_build_context(
        &self,
        epoch_idx: usize,
        open_seq: u64,
    ) -> Option<LoadingEpochBuildContext> {
        let epoch = self.epochs.get(epoch_idx)?;
        if !matches!(epoch.state, TimelineEpochState::Loading { open_seq: s, .. } if s == open_seq)
        {
            return None;
        }
        Some(LoadingEpochBuildContext {
            label: epoch.label.clone(),
            single_style: self.single_style.clone(),
            band_math_style: self.band_math_style.clone(),
            recipe_preset: self.recipe_preset,
        })
    }

    /// Commit an epoch open outcome if `(epoch_idx, open_seq)` still matches
    /// the active `Loading` state. Returns `Some(CompletedEpochOpen)` if the
    /// epoch state transitioned, or `None` if superseded/stale.
    pub(super) fn complete_epoch_open(
        &mut self,
        epoch_idx: usize,
        open_seq: u64,
        outcome: Result<TimelineEpochContent, String>,
    ) -> Option<CompletedEpochOpen> {
        let is_matching = self.epochs.get(epoch_idx).is_some_and(
            |e| matches!(e.state, TimelineEpochState::Loading { open_seq: s, .. } if s == open_seq),
        );
        if !is_matching {
            return None;
        }
        match outcome {
            Ok(content) => {
                let opened_single = matches!(content, TimelineEpochContent::Single { .. });
                if self.last_known_footprint.is_none() {
                    self.last_known_footprint = content.footprint();
                }
                self.record_opened_content(&content);
                let seq = self.next_use_seq();
                if let Some(epoch) = self.epochs.get_mut(epoch_idx) {
                    epoch.state = TimelineEpochState::Ready {
                        content,
                        last_used_seq: seq,
                    };
                }
                let evicted_streams = self.trim_and_cancel_unneeded();
                let first_ready_fly_to = if self.fly_to_on_first_ready {
                    self.fly_to_on_first_ready = false;
                    Some(self.footprint())
                } else {
                    None
                };
                Some(CompletedEpochOpen {
                    opened_single,
                    evicted_streams,
                    first_ready_fly_to,
                })
            }
            Err(err) => {
                if let Some(epoch) = self.epochs.get_mut(epoch_idx) {
                    epoch.state = TimelineEpochState::Failed(err);
                }
                Some(CompletedEpochOpen {
                    opened_single: false,
                    evicted_streams: Vec::new(),
                    first_ready_fly_to: None,
                })
            }
        }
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

    pub(super) fn filtered_indices(&self) -> Vec<usize> {
        let filtered: Vec<usize> = self
            .epochs
            .iter()
            .enumerate()
            .filter(|(_, e)| e.passes_cloud_filter(self.max_cloud_cover))
            .map(|(i, _)| i)
            .collect();
        if filtered.is_empty() && !self.epochs.is_empty() {
            // Never trap the user on an empty selection if all scenes exceed threshold.
            return (0..self.epochs.len()).collect();
        }
        filtered
    }

    fn clamp_active_to_filter(&mut self) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            self.active_idx = 0;
            return;
        }
        if !filtered.contains(&self.active_idx) {
            // Snap to nearest passing epoch.
            let nearest = filtered
                .iter()
                .copied()
                .min_by_key(|&idx| idx.abs_diff(self.active_idx))
                .unwrap_or(filtered[0]);
            self.active_idx = nearest;
        }
    }

    /// Ensure any active comparison reference epoch (`ref_idx`) stays within
    /// `filtered_indices()` and strictly distinct from `active_idx`, falling
    /// back to `Single` when fewer than 2 filtered epochs remain.
    fn clamp_compare_ref_to_filter(&mut self) {
        let Some(ref_idx) = self.compare.ref_idx() else {
            return;
        };
        let filtered = self.filtered_indices();
        if filtered.len() < 2 {
            self.compare = TimelineCompareMode::Single;
            return;
        }
        if filtered.contains(&ref_idx) && ref_idx != self.active_idx {
            return;
        }
        let replacement = filtered
            .iter()
            .copied()
            .filter(|&i| i != self.active_idx)
            .min_by_key(|&i| i.abs_diff(ref_idx))
            .unwrap_or_else(|| self.pick_default_ref_idx());
        if replacement == self.active_idx {
            self.compare = TimelineCompareMode::Single;
            return;
        }
        self.compare = match self.compare {
            TimelineCompareMode::Single => TimelineCompareMode::Single,
            TimelineCompareMode::ScalarDiff { .. } => TimelineCompareMode::ScalarDiff {
                ref_idx: replacement,
            },
            TimelineCompareMode::CrossFade { blend_t, .. } => TimelineCompareMode::CrossFade {
                ref_idx: replacement,
                blend_t,
            },
        };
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

    pub(super) fn is_scalar_diff_ready(&self) -> bool {
        if !matches!(self.compare, TimelineCompareMode::ScalarDiff { .. }) {
            return false;
        }
        match (self.ref_ready_content(), self.active_ready_content()) {
            (Some(TimelineEpochContent::BandMath(a)), Some(TimelineEpochContent::BandMath(b))) => {
                a.style.formula.is_scalar() && b.style.formula.is_scalar()
            }
            (
                Some(TimelineEpochContent::Single { asset: a, .. }),
                Some(TimelineEpochContent::Single { asset: b, .. }),
            ) => {
                a.meta().spec.format == PixelFormat::R32Float
                    && b.meta().spec.format == PixelFormat::R32Float
            }
            _ => false,
        }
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
                self.any_ready_content()
                    .and_then(TimelineEpochContent::footprint)
            })
            .or(self.last_known_footprint)
    }

    pub(super) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        self.active_ready_content()
            .and_then(TimelineEpochContent::source_pixel_size_m)
            .or_else(|| {
                self.any_ready_content()
                    .and_then(TimelineEpochContent::source_pixel_size_m)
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
        let mut out = self.seen_source_ids.clone();
        for epoch in &self.epochs {
            if let Some(content) = epoch.ready_content() {
                content.for_each_asset(|a| {
                    let src = a.source_id();
                    if !out.contains(&src) {
                        out.push(src);
                    }
                });
            }
        }
        out
    }

    pub(super) fn has_source(&self, source_id: SourceId) -> bool {
        self.epochs.iter().any(|epoch| {
            let mut found = false;
            if let Some(content) = epoch.ready_content() {
                content.for_each_asset(|a| {
                    if a.source_id() == source_id {
                        found = true;
                    }
                });
            }
            found
        })
    }

    pub(super) fn has_single_source(&self, source_id: SourceId) -> bool {
        self.epochs.iter().any(|e| {
            matches!(
                e.ready_content(),
                Some(TimelineEpochContent::Single { asset, .. })
                    if asset.source_id() == source_id
            )
        })
    }

    pub(super) fn has_remote_source(&self, source_id: SourceId) -> bool {
        self.epochs.iter().any(|epoch| {
            let mut found = false;
            if let Some(content) = epoch.ready_content() {
                content.for_each_asset(|a| {
                    if a.source_id() == source_id && a.source().is_remote() {
                        found = true;
                    }
                });
            }
            found
        })
    }

    pub(super) fn all_stream_keys(&self) -> Vec<StreamKey> {
        let mut out = self.seen_stream_keys.clone();
        for epoch in &self.epochs {
            if let Some(content) = epoch.ready_content() {
                content.for_each_asset(|a| {
                    let sk = a.meta().stream_key();
                    if !out.contains(&sk) {
                        out.push(sk);
                    }
                });
            }
        }
        out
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

    pub(super) fn to_persist_entry(
        &self,
        title: String,
        visible: bool,
        opacity: f32,
    ) -> OverlayPersistEntry {
        OverlayPersistEntry::Timeline {
            title,
            visible,
            opacity,
            epochs: self
                .epochs
                .iter()
                .map(|e| TimelineEpochPersistEntry {
                    label: e.label.clone(),
                    date_label: e.date_label.clone(),
                    sort_key: e.sort_key.clone(),
                    cloud_cover: e.cloud_cover,
                    source: e.source.to_persist(),
                })
                .collect(),
            recipe_preset: self.recipe_preset,
            band_math_style: self.band_math_style.as_ref().map(BandMathStyle::to_spec),
            single_style: self.single_style.clone(),
            active_idx: self.active_idx,
            compare: self.compare,
            max_cloud_cover: self.max_cloud_cover,
            diff_colormap: self.diff_colormap,
            diff_invert_colormap: self.diff_invert_colormap,
            diff_stretch_min: self.diff_stretch_min,
            diff_stretch_max: self.diff_stretch_max,
        }
    }

    pub(super) fn cancel_all_loading(&mut self) {
        for epoch in &mut self.epochs {
            if let TimelineEpochState::Loading { cancel, .. } = &epoch.state {
                cancel.cancel();
                epoch.state = TimelineEpochState::Unloaded;
            }
        }
    }

    /// Cancel in-flight opens for epochs no longer in `needed_epoch_indices()`
    /// and evict oldest non-needed ready epochs above [`MAX_OPEN_TIMELINE_EPOCHS`],
    /// returning the `StreamKey`s of evicted epochs so the manager can cancel
    /// their decode jobs (while intentionally leaving `GpuTileCache` warm).
    fn trim_and_cancel_unneeded(&mut self) -> Vec<StreamKey> {
        let needed = self.needed_epoch_indices();
        let mut cancelled_streams = Vec::new();

        for (idx, epoch) in self.epochs.iter_mut().enumerate() {
            if needed.contains(&idx) {
                continue;
            }
            match &mut epoch.state {
                TimelineEpochState::Loading { cancel, .. } => {
                    cancel.cancel();
                    epoch.state = TimelineEpochState::Unloaded;
                }
                TimelineEpochState::Ready { content, .. } => {
                    content.clear_wanted();
                    content.for_each_asset(|a| {
                        let sk = a.meta().stream_key();
                        if !cancelled_streams.contains(&sk) {
                            cancelled_streams.push(sk);
                        }
                    });
                }
                TimelineEpochState::Unloaded | TimelineEpochState::Failed(_) => {}
            }
        }

        // Enforce bounded LRU of open epochs (never evicting needed epochs).
        loop {
            let ready_count = self
                .epochs
                .iter()
                .filter(|e| matches!(e.state, TimelineEpochState::Ready { .. }))
                .count();
            if ready_count <= MAX_OPEN_TIMELINE_EPOCHS {
                break;
            }
            let victim = self
                .epochs
                .iter()
                .enumerate()
                .filter(|(idx, e)| {
                    !needed.contains(idx) && matches!(e.state, TimelineEpochState::Ready { .. })
                })
                .min_by_key(|(_, e)| match &e.state {
                    TimelineEpochState::Ready { last_used_seq, .. } => *last_used_seq,
                    _ => u64::MAX,
                })
                .map(|(idx, _)| idx);
            let Some(victim_idx) = victim else {
                break;
            };
            if let Some(content) = self.epochs[victim_idx].ready_content() {
                content.for_each_asset(|a| {
                    let sk = a.meta().stream_key();
                    if !cancelled_streams.contains(&sk) {
                        cancelled_streams.push(sk);
                    }
                });
            }
            self.epochs[victim_idx].state = TimelineEpochState::Unloaded;
        }

        cancelled_streams
    }

    /// Touch `last_used_seq` on all currently needed ready epochs so LRU
    /// preserves active, ref, and adjacent epochs.
    fn touch_needed_ready(&mut self) {
        let needed = self.needed_epoch_indices();
        for idx in needed {
            let seq = self.next_use_seq();
            if let Some(epoch) = self.epochs.get_mut(idx)
                && let TimelineEpochState::Ready { last_used_seq, .. } = &mut epoch.state
            {
                *last_used_seq = seq;
            }
        }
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

    fn single_epoch_scratch_requirements(active: &TimelineEpochContent) -> ScratchDemand {
        match active {
            TimelineEpochContent::Single { .. } => ScratchDemand::NONE,
            TimelineEpochContent::BandMath(bm) => ScratchDemand {
                float_bands: bm.bands.len().min(4),
                needs_u8_mask: bm.scl.is_some() && bm.style.scl_mask_enabled,
                rgba_targets: 0,
            },
        }
    }

    pub(super) fn scratch_requirements(&self) -> ScratchDemand {
        let Some(active) = self.active_ready_content() else {
            return ScratchDemand::NONE;
        };
        let fallback = || Self::single_epoch_scratch_requirements(active);
        match self.compare {
            TimelineCompareMode::Single => fallback(),
            TimelineCompareMode::ScalarDiff { .. } => {
                let Some(ref_c) = self.ref_ready_content() else {
                    return fallback();
                };
                match (ref_c, active) {
                    (
                        TimelineEpochContent::BandMath(bm_a),
                        TimelineEpochContent::BandMath(bm_b),
                    ) if bm_a.style.formula.is_scalar() && bm_b.style.formula.is_scalar() => {
                        let n = bm_b.style.formula.required_bands().clamp(1, 3);
                        ScratchDemand {
                            float_bands: (n + 1).min(4),
                            needs_u8_mask: bm_b.style.scl_mask_enabled
                                && (bm_a.scl.is_some() || bm_b.scl.is_some()),
                            rgba_targets: 0,
                        }
                    }
                    (
                        TimelineEpochContent::Single { asset: a, .. },
                        TimelineEpochContent::Single { asset: b, .. },
                    ) if a.meta().spec.format == PixelFormat::R32Float
                        && b.meta().spec.format == PixelFormat::R32Float =>
                    {
                        ScratchDemand {
                            float_bands: 2,
                            needs_u8_mask: false,
                            rgba_targets: 0,
                        }
                    }
                    _ => fallback(),
                }
            }
            TimelineCompareMode::CrossFade { .. } => {
                let Some(ref_c) = self.ref_ready_content() else {
                    return fallback();
                };
                match (ref_c, active) {
                    (
                        TimelineEpochContent::BandMath(bm_a),
                        TimelineEpochContent::BandMath(bm_b),
                    ) if !bm_a.style.formula.is_scalar() && !bm_b.style.formula.is_scalar() => {
                        ScratchDemand {
                            float_bands: 3,
                            needs_u8_mask: bm_b.style.scl_mask_enabled
                                && (bm_a.scl.is_some() || bm_b.scl.is_some()),
                            rgba_targets: 1,
                        }
                    }
                    (
                        TimelineEpochContent::Single { asset: a, .. },
                        TimelineEpochContent::Single { asset: b, .. },
                    ) if a.meta().spec.format == PixelFormat::Rgba8UnormSrgb
                        && b.meta().spec.format == PixelFormat::Rgba8UnormSrgb =>
                    {
                        ScratchDemand {
                            float_bands: 0,
                            needs_u8_mask: false,
                            rgba_targets: 2,
                        }
                    }
                    _ => fallback(),
                }
            }
        }
    }

    /// Apply a shared `BandMathStyle` edit and synchronize it to all ready
    /// BandMath epochs, returning `(changed, disabled_scl_streams)`.
    pub(super) fn apply_band_math_style_edit(
        &mut self,
        edit: impl FnOnce(&mut BandMathStyle) -> bool,
    ) -> (bool, Vec<StreamKey>) {
        let Some(style) = self.band_math_style.as_mut() else {
            return (false, Vec::new());
        };
        if !edit(style) {
            return (false, Vec::new());
        }
        (true, self.sync_band_math_style_to_epochs())
    }

    /// Synchronize shared `BandMathStyle` into all currently loaded BandMath epochs.
    fn sync_band_math_style_to_epochs(&mut self) -> Vec<StreamKey> {
        let Some(style) = self.band_math_style.clone() else {
            return Vec::new();
        };
        let mut disabled_scl = Vec::new();
        for epoch in &mut self.epochs {
            if let Some(TimelineEpochContent::BandMath(bm)) = epoch.ready_content_mut() {
                let was_enabled = bm.style.scl_mask_enabled;
                bm.style = style.clone();
                if was_enabled
                    && !bm.style.scl_mask_enabled
                    && let Some(scl) = &mut bm.scl
                {
                    scl.clear_wanted();
                    disabled_scl.push(scl.meta().stream_key());
                }
            }
        }
        disabled_scl
    }

    fn supports_scalar_diff(&self) -> bool {
        if let Some(content) = self.any_ready_content() {
            return content.supports_scalar_diff();
        }
        self.band_math_style
            .as_ref()
            .is_some_and(|s| s.formula.is_scalar())
    }

    fn supports_cross_fade(&self) -> bool {
        if let Some(content) = self.any_ready_content() {
            return content.supports_cross_fade();
        }
        self.band_math_style
            .as_ref()
            .is_none_or(|s| !s.formula.is_scalar())
    }

    fn pick_default_ref_idx(&self) -> usize {
        let filtered = self.filtered_indices();
        if let Some(pos) = filtered.iter().position(|&i| i == self.active_idx) {
            if pos > 0 {
                return filtered[pos - 1];
            }
            if pos + 1 < filtered.len() {
                return filtered[pos + 1];
            }
        }
        if self.active_idx > 0 {
            self.active_idx - 1
        } else {
            1.min(self.epochs.len().saturating_sub(1))
        }
    }

    pub(super) fn set_active_epoch(&mut self, idx: usize) -> bool {
        if idx >= self.epochs.len() || idx == self.active_idx {
            return false;
        }
        let prev_active = self.active_idx;
        self.active_idx = idx;
        // Preserve `active_idx != ref_idx` when scrubbing onto the current
        // reference epoch by swapping `ref_idx` to the previous active epoch.
        if self.compare.ref_idx() == Some(idx) {
            self.compare = match self.compare {
                TimelineCompareMode::Single => TimelineCompareMode::Single,
                TimelineCompareMode::ScalarDiff { .. } => TimelineCompareMode::ScalarDiff {
                    ref_idx: prev_active,
                },
                TimelineCompareMode::CrossFade { blend_t, .. } => TimelineCompareMode::CrossFade {
                    ref_idx: prev_active,
                    blend_t,
                },
            };
        }
        // Allow explicit scrub-to-epoch to retry a previously failed epoch.
        if matches!(
            self.epochs.get(idx).map(|e| &e.state),
            Some(TimelineEpochState::Failed(_))
        ) {
            self.epochs[idx].state = TimelineEpochState::Unloaded;
        }
        self.touch_needed_ready();
        true
    }

    pub(super) fn retry_epoch(&mut self, idx: usize) -> bool {
        let Some(epoch) = self.epochs.get_mut(idx) else {
            return false;
        };
        if matches!(epoch.state, TimelineEpochState::Failed(_)) {
            epoch.state = TimelineEpochState::Unloaded;
            true
        } else {
            false
        }
    }

    /// Apply a single-raster style mutation across all currently-ready `Single`
    /// epochs and sync `self.single_style` so newly opened epochs and saved
    /// sessions inherit the edit.
    pub(super) fn apply_single_style_edit(
        &mut self,
        mut edit: impl FnMut(&mut LayerStyle) -> bool,
    ) -> bool {
        if self.band_math_style.is_some() {
            return false;
        }
        let mut changed = false;
        for epoch in &mut self.epochs {
            if let Some(TimelineEpochContent::Single { style, .. }) = epoch.ready_content_mut() {
                changed |= edit(style);
            }
        }
        if changed
            && let Some(TimelineEpochContent::Single { asset, style }) = self
                .active_ready_content()
                .or_else(|| self.any_ready_content())
        {
            self.single_style = style.saved_style(asset.source().as_ref(), asset.meta().spec);
        }
        changed
    }

    pub(super) fn step_epoch(&mut self, delta: i32) -> bool {
        let filtered = self.filtered_indices();
        if filtered.len() < 2 || delta == 0 {
            return false;
        }
        let cur_pos = filtered
            .iter()
            .position(|&i| i == self.active_idx)
            .unwrap_or(0);
        let target_pos = if delta > 0 {
            cur_pos
                .saturating_add(delta as usize)
                .min(filtered.len() - 1)
        } else {
            cur_pos.saturating_sub(delta.unsigned_abs() as usize)
        };
        self.set_active_epoch(filtered[target_pos])
    }

    pub(super) fn set_cloud_filter(&mut self, max_cloud_cover: Option<f32>) -> bool {
        let next = max_cloud_cover
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0));
        if self.max_cloud_cover == next {
            return false;
        }
        self.max_cloud_cover = next;
        self.clamp_active_to_filter();
        self.clamp_compare_ref_to_filter();
        self.touch_needed_ready();
        true
    }

    pub(super) fn set_compare_mode(&mut self, mode: TimelineCompareMode) -> bool {
        let len = self.epochs.len();
        let normalized = match mode {
            TimelineCompareMode::Single => TimelineCompareMode::Single,
            TimelineCompareMode::ScalarDiff { ref_idx } => {
                if !self.supports_scalar_diff() || len < 2 {
                    return false;
                }
                let r = if ref_idx < len && ref_idx != self.active_idx {
                    ref_idx
                } else {
                    self.pick_default_ref_idx()
                };
                TimelineCompareMode::ScalarDiff { ref_idx: r }
            }
            TimelineCompareMode::CrossFade { ref_idx, blend_t } => {
                if !self.supports_cross_fade() || len < 2 {
                    return false;
                }
                let r = if ref_idx < len && ref_idx != self.active_idx {
                    ref_idx
                } else {
                    self.pick_default_ref_idx()
                };
                let t = if blend_t.is_finite() {
                    blend_t.clamp(0.0, 1.0)
                } else {
                    0.5
                };
                TimelineCompareMode::CrossFade {
                    ref_idx: r,
                    blend_t: t,
                }
            }
        };
        if self.compare == normalized {
            return false;
        }
        self.compare = normalized;
        if let Some(r) = self.compare.ref_idx()
            && matches!(
                self.epochs.get(r).map(|e| &e.state),
                Some(TimelineEpochState::Failed(_))
            )
        {
            self.epochs[r].state = TimelineEpochState::Unloaded;
        }
        self.touch_needed_ready();
        true
    }

    pub(super) fn set_blend_t(&mut self, blend_t: f32) -> bool {
        let TimelineCompareMode::CrossFade {
            ref_idx,
            blend_t: cur,
        } = self.compare
        else {
            return false;
        };
        let next = if blend_t.is_finite() {
            blend_t.clamp(0.0, 1.0)
        } else {
            cur
        };
        if (cur - next).abs() <= f32::EPSILON {
            return false;
        }
        self.compare = TimelineCompareMode::CrossFade {
            ref_idx,
            blend_t: next,
        };
        true
    }

    pub(super) fn set_diff_stretch_range(&mut self, min: f64, max: f64) -> bool {
        if !min.is_finite() || !max.is_finite() || (max - min).abs() <= 1e-12 {
            return false;
        }
        let (lo, hi) = if min < max { (min, max) } else { (max, min) };
        if (self.diff_stretch_min - lo).abs() <= 1e-12
            && (self.diff_stretch_max - hi).abs() <= 1e-12
        {
            return false;
        }
        self.diff_stretch_min = lo;
        self.diff_stretch_max = hi;
        true
    }

    pub(super) fn set_diff_colormap(&mut self, colormap: ColormapId, invert: bool) -> bool {
        if self.diff_colormap == colormap && self.diff_invert_colormap == invert {
            return false;
        }
        self.diff_colormap = colormap;
        self.diff_invert_colormap = invert;
        true
    }

    pub(super) fn to_summary(&self) -> TimelineSummary {
        let filtered_indices = self.filtered_indices();
        let has_cloud_cover_data = self.epochs.iter().any(|e| e.cloud_cover.is_some());
        let epochs = self
            .epochs
            .iter()
            .map(|e| {
                let (load_state, error) = match &e.state {
                    TimelineEpochState::Unloaded => (TimelineEpochLoadState::Unloaded, None),
                    TimelineEpochState::Loading { .. } => (TimelineEpochLoadState::Loading, None),
                    TimelineEpochState::Ready { .. } => (TimelineEpochLoadState::Ready, None),
                    TimelineEpochState::Failed(err) => {
                        (TimelineEpochLoadState::Failed, Some(err.clone()))
                    }
                };
                TimelineEpochSummary {
                    label: e.label.clone(),
                    date_label: e.date_label.clone(),
                    cloud_cover: e.cloud_cover,
                    load_state,
                    error,
                }
            })
            .collect();

        let dims = self.any_ready_content().map(|c| {
            let d = c.reference_asset().source().description();
            (d.width, d.height)
        });

        let band_math = self.band_math_style.as_ref().map(|style| {
            let ready_bm = self.any_ready_content().and_then(|c| match c {
                TimelineEpochContent::BandMath(bm) => Some(bm.as_ref()),
                TimelineEpochContent::Single { .. } => None,
            });
            let (width, height) = dims.unwrap_or((0, 0));
            let fallback_has_scl = self.epochs.iter().any(|e| {
                matches!(
                    &e.source,
                    TimelineEpochSourceSpec::BandMath { scl: Some(_), .. }
                )
            });
            build_band_math_summary(style, width, height, ready_bm, fallback_has_scl)
        });

        let (scientific, categorical) = if band_math.is_none() {
            match self
                .active_ready_content()
                .or_else(|| self.any_ready_content())
            {
                Some(TimelineEpochContent::Single { asset, style }) => {
                    build_scientific_categorical_summaries(asset, style)
                }
                _ => (None, None),
            }
        } else {
            (None, None)
        };

        TimelineSummary {
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
            epochs,
            filtered_indices,
            active_idx: self.active_idx,
            compare: self.compare,
            max_cloud_cover: self.max_cloud_cover,
            has_cloud_cover_data,
            supports_scalar_diff: self.supports_scalar_diff(),
            supports_cross_fade: self.supports_cross_fade(),
            diff_colormap: self.diff_colormap,
            diff_invert_colormap: self.diff_invert_colormap,
            diff_stretch_min: self.diff_stretch_min,
            diff_stretch_max: self.diff_stretch_max,
            band_math,
            scientific,
            categorical,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn make_dummy_epoch(date: &str, cloud: Option<f32>) -> TimelineEpochSpec {
        TimelineEpochSpec {
            label: format!("scene_{date}"),
            date_label: date.to_owned(),
            sort_key: format!("0:{date}"),
            cloud_cover: cloud,
            source: TimelineEpochSourceSpec::LocalSingle {
                path: PathBuf::from(format!("{date}.tif")),
                crs_override: None,
            },
        }
    }

    #[test]
    fn cloud_filter_and_adjacent_prefetch_indices_skip_cloudy_epochs() {
        let req = TimelineOpenRequest {
            recipe_preset: Some(BandMathPreset::Ndvi),
            active_idx: Some(2),
            max_cloud_cover: Some(20.0),
            fly_to: false,
            ..TimelineOpenRequest::new_default(
                "Test Timeline".to_owned(),
                vec![
                    make_dummy_epoch("2024-05-01", Some(5.0)),
                    make_dummy_epoch("2024-05-15", Some(80.0)), // filtered out under <=20%
                    make_dummy_epoch("2024-06-01", Some(10.0)),
                    make_dummy_epoch("2024-06-15", Some(15.0)),
                ],
            )
        };
        let mut tl = TimelineLayerData::from_request(req);
        assert_eq!(tl.filtered_indices(), vec![0, 2, 3]);
        assert_eq!(tl.active_idx, 2);
        // Adjacent filtered epochs around 2 are 0 (skipping cloudy 1) and 3!
        assert_eq!(tl.adjacent_prefetch_indices(), [Some(0), Some(3)]);

        // Stepping backwards from 2 skips cloudy index 1 and lands on 0.
        assert!(tl.step_epoch(-1));
        assert_eq!(tl.active_idx, 0);
        assert_eq!(tl.adjacent_prefetch_indices(), [None, Some(2)]);

        // Switching to ScalarDiff picks a distinct filtered ref_idx (2 != 0).
        assert!(tl.set_compare_mode(TimelineCompareMode::ScalarDiff { ref_idx: 0 }));
        assert_eq!(tl.compare, TimelineCompareMode::ScalarDiff { ref_idx: 2 });

        // Scrubbing active_idx onto ref_idx swaps ref_idx to previous active_idx
        // so `active_idx != ref_idx` stays invariant.
        assert!(tl.set_active_epoch(2));
        assert_eq!(tl.active_idx, 2);
        assert_eq!(tl.compare, TimelineCompareMode::ScalarDiff { ref_idx: 0 });

        // Tightening cloud filter leaves only epoch 0 (5%) -> compare gracefully
        // falls back to Single and active_idx snaps to 0.
        assert!(tl.set_cloud_filter(Some(8.0)));
        assert_eq!(tl.filtered_indices(), vec![0]);
        assert_eq!(tl.active_idx, 0);
        assert_eq!(tl.compare, TimelineCompareMode::Single);

        // Retrying a Failed epoch resets it to Unloaded.
        tl.epochs[1].state = TimelineEpochState::Failed("network error".to_owned());
        assert!(tl.retry_epoch(1));
        assert!(matches!(tl.epochs[1].state, TimelineEpochState::Unloaded));

        // Recording a seen SourceId ensures `all_source_ids` retains evicted sources
        // while `has_source` only reports currently ready epochs.
        let evicted_src = SourceId::new(777);
        tl.seen_source_ids.push(evicted_src);
        assert!(tl.all_source_ids().contains(&evicted_src));
        assert!(!tl.has_source(evicted_src));
    }
}
