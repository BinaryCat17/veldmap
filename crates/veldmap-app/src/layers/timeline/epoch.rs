//! Epoch metadata, completion outcomes, and canonical dual-epoch comparison
//! eligibility for [`super::TimelineLayerData`].

use veldmap_core::domain::QaMaskSchema;
use veldmap_core::geo::FootprintBounds;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::StreamKey;

use super::super::asset::RasterAsset;
use super::super::band_math::BandMathStyle;
use super::super::scene_content::SceneContent;
use super::super::style::{LayerStyle, LayerStyleSpec};
use super::types::TimelineEpochSourceSpec;

/// Pending epoch open parameters returned by
/// [`super::TimelineLayerData::take_epochs_to_load`].
pub(in crate::layers) struct PendingEpochLoad {
    pub(in crate::layers) epoch_idx: usize,
    pub(in crate::layers) open_seq: u64,
    pub(in crate::layers) source: TimelineEpochSourceSpec,
    pub(in crate::layers) cancel: CancelToken,
}

/// Style and label metadata needed to build opened assets for a loading epoch.
pub(in crate::layers) struct LoadingEpochBuildContext {
    pub(in crate::layers) label: String,
    pub(in crate::layers) single_style: Option<LayerStyleSpec>,
    pub(in crate::layers) needs_band_math_style: bool,
    pub(in crate::layers) recipe_id: Option<String>,
    pub(in crate::layers) qa_schema: Option<QaMaskSchema>,
}

/// Opened epoch payload boxed inside [`TimelineEpochComplete::Ready`].
pub(in crate::layers) struct ReadyTimelineEpoch {
    pub(in crate::layers) content: SceneContent,
    pub(in crate::layers) initial_single_style: Option<LayerStyle>,
    pub(in crate::layers) initial_band_math_style: Option<BandMathStyle>,
}

/// Settled epoch open outcome passed into
/// [`super::TimelineLayerData::complete_epoch_open`].
pub(in crate::layers) enum TimelineEpochComplete {
    Ready(Box<ReadyTimelineEpoch>),
    /// Queue-full `Busy` or `Offline` abort: reset slot back to `Unloaded` via
    /// `AsyncSlotCache::defer_retry` without recording a sticky failure.
    Deferred,
    Failed(String),
}

/// Outcome returned by [`super::TimelineLayerData::complete_epoch_open`].
pub(in crate::layers) struct CompletedEpochOpen {
    pub(in crate::layers) opened_single: bool,
    pub(in crate::layers) deferred: bool,
    pub(in crate::layers) evicted_streams: Vec<StreamKey>,
    pub(in crate::layers) first_ready_fly_to: Option<Option<FootprintBounds>>,
}

/// Canonical validated pair of ready comparison epochs `(ref_a, active_b)`
/// shared by `is_scalar_diff_ready` and `scratch_requirements` so comparison
/// gating stays consistent.
pub(super) enum ReadyComparePair<'a> {
    ScalarDiffBandSet {
        qa_a: Option<&'a RasterAsset>,
        qa_b: Option<&'a RasterAsset>,
    },
    ScalarDiffSingle,
    CrossFadeBandSet {
        qa_a: Option<&'a RasterAsset>,
        qa_b: Option<&'a RasterAsset>,
    },
    CrossFadeSingle,
}

/// One chronological epoch's metadata managed by [`super::TimelineLayerData`];
/// runtime slot state lives in `TimelineLayerData::slots` (`AsyncSlotCache`).
pub(in crate::layers) struct TimelineEpoch {
    pub(super) label: String,
    pub(super) date_label: String,
    pub(super) sort_key: String,
    pub(super) cloud_cover: Option<f32>,
    pub(super) source: TimelineEpochSourceSpec,
}

impl TimelineEpoch {
    pub(in crate::layers) fn label(&self) -> &str {
        &self.label
    }

    pub(in crate::layers) fn date_label(&self) -> &str {
        &self.date_label
    }

    pub(in crate::layers) fn sort_key(&self) -> &str {
        &self.sort_key
    }

    pub(in crate::layers) const fn cloud_cover(&self) -> Option<f32> {
        self.cloud_cover
    }

    pub(in crate::layers) fn source(&self) -> &TimelineEpochSourceSpec {
        &self.source
    }

    pub(super) fn passes_cloud_filter(&self, max_cloud_cover: Option<f32>) -> bool {
        match (max_cloud_cover, self.cloud_cover) {
            (Some(limit), Some(cc)) => cc <= limit + 1e-3,
            _ => true,
        }
    }
}
