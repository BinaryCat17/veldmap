//! UI summary and persistence snapshot projections for [`TimelineLayerData`].

use super::super::band_math::BandMathStyle;
use super::super::scene_content::SceneContent;
use super::super::slot_cache::SlotState;
use super::super::summary::{build_band_math_summary, build_scientific_categorical_summaries};
use super::super::{OverlayPersistEntry, TimelinePersistEntry};
use super::TimelineLayerData;
use super::types::{
    TimelineEpochLoadState, TimelineEpochPersistEntry, TimelineEpochSummary, TimelineSummary,
};

impl TimelineLayerData {
    pub(in crate::layers) fn to_persist_entry(
        &self,
        title: String,
        visible: bool,
        opacity: f32,
    ) -> OverlayPersistEntry {
        OverlayPersistEntry::Timeline(Box::new(TimelinePersistEntry {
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
            recipe_id: self.recipe_id.clone(),
            band_math_style: self.band_math_style.as_ref().map(BandMathStyle::to_spec),
            single_style: self.single_style.clone(),
            active_idx: self.active_idx,
            compare: self.compare,
            max_cloud_cover: self.max_cloud_cover,
            diff_colormap: self.diff_colormap,
            diff_invert_colormap: self.diff_invert_colormap,
            diff_stretch_min: self.diff_stretch_min,
            diff_stretch_max: self.diff_stretch_max,
        }))
    }

    pub(in crate::layers) fn to_summary(&self) -> TimelineSummary {
        let filtered_indices = self.filtered_indices();
        let has_cloud_cover_data = self.epochs.iter().any(|e| e.cloud_cover.is_some());
        let epochs = self
            .epochs
            .iter()
            .enumerate()
            .map(|(idx, e)| {
                let (load_state, error) = match self.slots.get(&idx) {
                    None => (TimelineEpochLoadState::Unloaded, None),
                    Some(SlotState::Loading { .. }) => (TimelineEpochLoadState::Loading, None),
                    Some(SlotState::Ready { .. }) => (TimelineEpochLoadState::Ready, None),
                    Some(SlotState::Failed(err)) => {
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
            let ready_assets = self.any_ready_content().and_then(|c| match c {
                SceneContent::BandSet { bands, qa } => Some((bands.as_slice(), qa.as_deref())),
                SceneContent::Single(_) => None,
            });
            let (width, height) = dims.unwrap_or((0, 0));
            build_band_math_summary(
                style,
                width,
                height,
                ready_assets,
                self.has_any_qa_source(),
                None,
            )
        });

        let (scientific, categorical, is_display, nodata_override, source_nodata) =
            if band_math.is_none() {
                match (self.any_ready_content(), self.single_layer_style.as_ref()) {
                    (Some(SceneContent::Single(asset)), Some(style)) => {
                        let (sci, cat) = build_scientific_categorical_summaries(asset, style);
                        let is_display = asset.meta().spec.format
                            == veldmap_core::tile::PixelFormat::Rgba8UnormSrgb;
                        let desc = asset.source().description();
                        let src_nd = desc
                            .band_info(asset.meta().spec.band)
                            .and_then(|b| b.nodata)
                            .or_else(|| desc.bands.first().and_then(|b| b.nodata));
                        (sci, cat, is_display, asset.nodata_override(), src_nd)
                    }
                    _ => (
                        None,
                        None,
                        false,
                        self.single_style
                            .as_ref()
                            .map_or(veldmap_core::tile::NodataOverride::Source, |s| {
                                s.nodata_override
                            }),
                        None,
                    ),
                }
            } else {
                (
                    None,
                    None,
                    false,
                    veldmap_core::tile::NodataOverride::Source,
                    None,
                )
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
            is_display,
            nodata_override,
            source_nodata,
        }
    }
}
