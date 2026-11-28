//! Multi-temporal `Timeline` overlay layer (`LayerKind::Timeline`) supporting
//! dated local folders and STAC AOI time series with bounded LRU open epochs,
//! cloud-cover filtering, adjacent-date prefetch (`active_idx ± 1`), instant
//! stale-request cancellation on scrub, and dual-epoch GPU scalar diffing /
//! 0%-bleed-through RGB cross-fading.

mod edits;
mod epoch;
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
    CompletedEpochOpen, LoadingEpochBuildContext, PendingEpochLoad, TimelineEpoch,
    TimelineEpochContent,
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
                            blend_t: clamp_unit_ratio(blend_t),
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
    /// returning the `StreamKey`s of unneeded ready epochs so the manager can
    /// cancel their decode jobs (while intentionally leaving `GpuTileCache` warm).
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

        // Enforce bounded LRU of open epochs (never evicting needed epochs;
        // every non-needed ready victim's streams were already recorded above).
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
            self.epochs[victim_idx].state = TimelineEpochState::Unloaded;
        }

        cancelled_streams
    }

    /// Touch `last_used_seq` on all currently needed ready epochs so LRU
    /// preserves active, ref, and adjacent epochs.
    pub(super) fn touch_needed_ready(&mut self) {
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
}

#[cfg(test)]
#[path = "timeline_tests.rs"]
mod tests;
