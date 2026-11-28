//! UI summary and persistence snapshot projections for [`TimelineLayerData`].

use super::super::OverlayPersistEntry;
use super::super::band_math::BandMathStyle;
use super::super::summary::{build_band_math_summary, build_scientific_categorical_summaries};
use super::TimelineLayerData;
use super::epoch::{TimelineEpochContent, TimelineEpochState};
use super::types::{
    TimelineEpochLoadState, TimelineEpochPersistEntry, TimelineEpochSourceSpec,
    TimelineEpochSummary, TimelineSummary,
};

impl TimelineLayerData {
    pub(in crate::layers) fn to_persist_entry(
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

    pub(in crate::layers) fn to_summary(&self) -> TimelineSummary {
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
