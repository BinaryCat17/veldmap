//! Runtime epoch state, content capabilities, and canonical dual-epoch
//! comparison eligibility for [`super::TimelineLayerData`].

use veldmap_core::geo::{CullFrustum, FootprintBounds};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{PixelFormat, StreamKey};

use crate::render::ScratchDemand;

use super::super::asset::{LayerStream, RasterAsset};
use super::super::band_math::{BandMathLayerData, BandMathPreset, BandMathStyle};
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
    pub(in crate::layers) band_math_style: Option<BandMathStyle>,
    pub(in crate::layers) recipe_preset: Option<BandMathPreset>,
}

/// Outcome returned by [`super::TimelineLayerData::complete_epoch_open`].
pub(in crate::layers) struct CompletedEpochOpen {
    pub(in crate::layers) opened_single: bool,
    pub(in crate::layers) evicted_streams: Vec<StreamKey>,
    pub(in crate::layers) first_ready_fly_to: Option<Option<FootprintBounds>>,
}

/// Canonical validated pair of ready comparison epochs `(ref_a, active_b)`
/// shared by `is_scalar_diff_ready` and `scratch_requirements` so comparison
/// gating stays consistent.
pub(super) enum ReadyComparePair<'a> {
    ScalarDiffBandMath {
        epoch_a: &'a BandMathLayerData,
        epoch_b: &'a BandMathLayerData,
    },
    ScalarDiffSingle,
    CrossFadeBandMath {
        epoch_a: &'a BandMathLayerData,
        epoch_b: &'a BandMathLayerData,
    },
    CrossFadeSingle,
}

/// Opened runtime content for one epoch in a `Timeline` layer.
pub(in crate::layers) enum TimelineEpochContent {
    Single {
        asset: Box<RasterAsset>,
        style: LayerStyle,
    },
    BandMath(Box<BandMathLayerData>),
}

impl TimelineEpochContent {
    pub(in crate::layers) fn reference_asset(&self) -> &RasterAsset {
        match self {
            Self::Single { asset, .. } => asset,
            Self::BandMath(bm) => bm.reference_asset(),
        }
    }

    pub(in crate::layers) fn footprint(&self) -> Option<FootprintBounds> {
        match self {
            Self::Single { asset, .. } => asset.geo().footprint(),
            Self::BandMath(bm) => bm.footprint(),
        }
    }

    pub(in crate::layers) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        match self {
            Self::Single { asset, .. } => asset.geo().source_pixel_size_m(),
            Self::BandMath(bm) => bm.source_pixel_size_m(),
        }
    }

    pub(in crate::layers) fn any_asset(&self, mut f: impl FnMut(&RasterAsset) -> bool) -> bool {
        match self {
            Self::Single { asset, .. } => f(asset),
            Self::BandMath(bm) => bm.assets().any(f),
        }
    }

    pub(in crate::layers) fn for_each_asset(&self, mut f: impl FnMut(&RasterAsset)) {
        match self {
            Self::Single { asset, .. } => f(asset),
            Self::BandMath(bm) => {
                for a in bm.assets() {
                    f(a);
                }
            }
        }
    }

    pub(in crate::layers) fn for_each_asset_mut(&mut self, mut f: impl FnMut(&mut RasterAsset)) {
        match self {
            Self::Single { asset, .. } => f(asset),
            Self::BandMath(bm) => {
                for a in bm.assets_mut() {
                    f(a);
                }
            }
        }
    }

    pub(in crate::layers) fn push_active_streams<'a>(&'a self, out: &mut Vec<&'a LayerStream>) {
        match self {
            Self::Single { asset, .. } => out.push(asset.stream()),
            Self::BandMath(bm) => bm.push_active_streams(out),
        }
    }

    pub(in crate::layers) fn active_stream_count(&self) -> usize {
        match self {
            Self::Single { .. } => 1,
            Self::BandMath(bm) => bm.active_stream_count(),
        }
    }

    pub(in crate::layers) fn scratch_requirements(&self) -> ScratchDemand {
        match self {
            Self::Single { .. } => ScratchDemand::NONE,
            Self::BandMath(bm) => bm.scratch_requirements(),
        }
    }

    pub(in crate::layers) fn intersects_frustum(&mut self, frustum: &CullFrustum) -> bool {
        match self {
            Self::Single { asset, .. } => asset.geo_mut().intersects_frustum(frustum),
            Self::BandMath(bm) => bm.intersects_frustum(frustum),
        }
    }

    pub(in crate::layers) fn clear_wanted(&mut self) {
        self.for_each_asset_mut(RasterAsset::clear_wanted);
    }

    pub(in crate::layers) fn supports_scalar_diff(&self) -> bool {
        match self {
            Self::Single { asset, .. } => asset.meta().spec.format == PixelFormat::R32Float,
            Self::BandMath(bm) => bm.style.formula().is_scalar(),
        }
    }

    pub(in crate::layers) fn supports_cross_fade(&self) -> bool {
        match self {
            Self::Single { asset, .. } => asset.meta().spec.format == PixelFormat::Rgba8UnormSrgb,
            Self::BandMath(bm) => !bm.style.formula().is_scalar() && bm.bands.len() >= 3,
        }
    }
}

/// Lifecycle state of one epoch inside [`super::TimelineLayerData`].
pub(super) enum TimelineEpochState {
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

/// One chronological epoch managed by [`super::TimelineLayerData`].
pub(in crate::layers) struct TimelineEpoch {
    pub(super) label: String,
    pub(super) date_label: String,
    pub(super) sort_key: String,
    pub(super) cloud_cover: Option<f32>,
    pub(super) source: TimelineEpochSourceSpec,
    pub(super) state: TimelineEpochState,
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

    pub(in crate::layers) fn ready_content(&self) -> Option<&TimelineEpochContent> {
        match &self.state {
            TimelineEpochState::Ready { content, .. } => Some(content),
            _ => None,
        }
    }

    pub(in crate::layers) fn ready_content_mut(&mut self) -> Option<&mut TimelineEpochContent> {
        match &mut self.state {
            TimelineEpochState::Ready { content, .. } => Some(content),
            _ => None,
        }
    }

    pub(super) fn passes_cloud_filter(&self, max_cloud_cover: Option<f32>) -> bool {
        match (max_cloud_cover, self.cloud_cover) {
            (Some(limit), Some(cc)) => cc <= limit + 1e-3,
            _ => true,
        }
    }
}
