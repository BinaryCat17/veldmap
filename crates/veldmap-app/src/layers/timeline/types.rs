//! Request, persistence, and UI summary DTOs for multi-temporal `Timeline`
//! overlay layers, decoupled from runtime epoch state and `serde` wire types.

use std::path::{Path, PathBuf};

use veldmap_net::sanitize_url_for_display;
use veldmap_raster::ExternalBandMeta;

use crate::colormap::ColormapId;

use super::super::asset::StacCogAuthMode;
use super::super::band_math::{BandMathPreset, BandMathStyleSpec, BandMathSummary};
use super::super::crs_override::CrsOverride;
use super::super::style::LayerStyleSpec;
use super::super::{
    BandAssetPersistEntry, BandMathAssetOpenSpec, CategoricalSummary, ScientificSummary,
    StacItemRefreshPolicy,
};
use super::scan::ScannedTimelineFile;

/// Comparison rendering mode for a multi-temporal `Timeline` layer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum TimelineCompareMode {
    /// Render only `active_idx`.
    #[default]
    Single,
    /// Dual-epoch GPU scalar difference (`B - A`, where `A = ref_idx`, `B = active_idx`).
    ScalarDiff { ref_idx: usize },
    /// Dual-epoch GPU 0%-bleed-through RGB cross-fade (`blend_t = 0.0` shows `ref_idx`,
    /// `1.0` shows `active_idx`).
    CrossFade { ref_idx: usize, blend_t: f32 },
}

impl TimelineCompareMode {
    pub(crate) const fn ref_idx(self) -> Option<usize> {
        match self {
            Self::Single => None,
            Self::ScalarDiff { ref_idx } | Self::CrossFade { ref_idx, .. } => Some(ref_idx),
        }
    }
}

/// Source specification for opening one epoch inside a [`TimelineOpenRequest`].
#[derive(Clone, Debug)]
pub(crate) enum TimelineEpochSourceSpec {
    LocalSingle {
        path: PathBuf,
        crs_override: Option<CrsOverride>,
    },
    RemoteSingle {
        url: String,
        auth_mode: StacCogAuthMode,
        extra_headers: Vec<(String, String)>,
        external_bands: Vec<ExternalBandMeta>,
        is_scl: bool,
        stac_item_href: Option<String>,
        asset_key: Option<String>,
        refresh_policy: Option<StacItemRefreshPolicy>,
    },
    BandMath {
        bands: Vec<BandMathAssetOpenSpec>,
        scl: Option<BandMathAssetOpenSpec>,
    },
}

impl TimelineEpochSourceSpec {
    pub(crate) fn is_remote(&self) -> bool {
        match self {
            Self::LocalSingle { .. } => false,
            Self::RemoteSingle { .. } => true,
            Self::BandMath { bands, scl } => {
                bands.iter().any(BandMathAssetOpenSpec::is_remote)
                    || scl.as_ref().is_some_and(BandMathAssetOpenSpec::is_remote)
            }
        }
    }

    pub(crate) fn to_persist(&self) -> TimelineEpochPersistSource {
        match self {
            Self::LocalSingle { path, crs_override } => TimelineEpochPersistSource::LocalSingle {
                path: path.clone(),
                crs_override: crs_override.clone(),
            },
            Self::RemoteSingle {
                url,
                auth_mode,
                external_bands,
                is_scl,
                stac_item_href,
                asset_key,
                ..
            } => TimelineEpochPersistSource::RemoteSingle {
                canonical_url: veldmap_net::sanitize_url_for_persistence(url)
                    .unwrap_or_else(|| sanitize_url_for_display(url)),
                auth_mode: *auth_mode,
                external_bands: external_bands.clone(),
                is_scl: *is_scl,
                stac_item_href: stac_item_href.clone(),
                asset_key: asset_key.clone(),
            },
            Self::BandMath { bands, scl } => TimelineEpochPersistSource::BandMath {
                bands: bands.iter().map(persist_from_band_open_spec).collect(),
                scl: scl.as_ref().map(persist_from_band_open_spec),
            },
        }
    }
}

fn persist_from_band_open_spec(spec: &BandMathAssetOpenSpec) -> BandAssetPersistEntry {
    match spec {
        BandMathAssetOpenSpec::Local {
            label,
            path,
            crs_override,
            band_index,
        } => BandAssetPersistEntry::Local {
            label: label.clone(),
            path: path.clone(),
            crs_override: crs_override.clone(),
            band_index: *band_index,
        },
        BandMathAssetOpenSpec::Remote {
            label,
            url,
            auth_mode,
            external_bands,
            stac_item_href,
            asset_key,
            band_index,
            ..
        } => BandAssetPersistEntry::Remote {
            label: label.clone(),
            canonical_url: veldmap_net::sanitize_url_for_persistence(url)
                .unwrap_or_else(|| sanitize_url_for_display(url)),
            auth_mode: *auth_mode,
            external_bands: external_bands.clone(),
            stac_item_href: stac_item_href.clone(),
            asset_key: asset_key.clone(),
            band_index: *band_index,
        },
    }
}

/// One chronologically ordered epoch specification inside [`TimelineOpenRequest`].
#[derive(Clone, Debug)]
pub(crate) struct TimelineEpochSpec {
    pub(crate) label: String,
    pub(crate) date_label: String,
    pub(crate) sort_key: String,
    pub(crate) cloud_cover: Option<f32>,
    pub(crate) source: TimelineEpochSourceSpec,
}

/// Parameters for creating a `LayerKind::Timeline` overlay layer (from a local
/// dated folder scan, a STAC AOI tile group, or session/project restore).
#[derive(Clone, Debug)]
pub(crate) struct TimelineOpenRequest {
    pub(crate) title: String,
    pub(crate) epochs: Vec<TimelineEpochSpec>,
    pub(crate) recipe_preset: Option<BandMathPreset>,
    pub(crate) band_math_style: Option<BandMathStyleSpec>,
    pub(crate) single_style: Option<LayerStyleSpec>,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) active_idx: Option<usize>,
    pub(crate) compare: Option<TimelineCompareMode>,
    pub(crate) max_cloud_cover: Option<f32>,
    pub(crate) diff_colormap: Option<ColormapId>,
    pub(crate) diff_invert_colormap: bool,
    pub(crate) diff_stretch_min: Option<f64>,
    pub(crate) diff_stretch_max: Option<f64>,
    pub(crate) fly_to: bool,
}

impl TimelineOpenRequest {
    pub(crate) fn new_default(title: String, epochs: Vec<TimelineEpochSpec>) -> Self {
        Self {
            title,
            epochs,
            recipe_preset: None,
            band_math_style: None,
            single_style: None,
            visible: true,
            opacity: 1.0,
            active_idx: None,
            compare: None,
            max_cloud_cover: None,
            diff_colormap: None,
            diff_invert_colormap: false,
            diff_stretch_min: None,
            diff_stretch_max: None,
            fly_to: true,
        }
    }

    pub(crate) fn from_scanned_folder(dir: &Path, files: Vec<ScannedTimelineFile>) -> Self {
        let title = format!("Timeline — {}", crate::display_name_from_path(dir));
        let epochs = files
            .into_iter()
            .map(|f| TimelineEpochSpec {
                label: crate::display_name_from_path(&f.path),
                date_label: f.date_label,
                sort_key: f.sort_key,
                cloud_cover: None,
                source: TimelineEpochSourceSpec::LocalSingle {
                    path: f.path,
                    crs_override: None,
                },
            })
            .collect();
        Self::new_default(title, epochs)
    }
}

/// Owned persistence snapshot of one epoch source inside
/// [`super::super::OverlayPersistEntry::Timeline`].
#[derive(Clone, Debug)]
pub(crate) enum TimelineEpochPersistSource {
    LocalSingle {
        path: PathBuf,
        crs_override: Option<CrsOverride>,
    },
    RemoteSingle {
        canonical_url: String,
        auth_mode: StacCogAuthMode,
        external_bands: Vec<ExternalBandMeta>,
        is_scl: bool,
        stac_item_href: Option<String>,
        asset_key: Option<String>,
    },
    BandMath {
        bands: Vec<BandAssetPersistEntry>,
        scl: Option<BandAssetPersistEntry>,
    },
}

/// Owned persistence snapshot of one epoch inside
/// [`super::super::OverlayPersistEntry::Timeline`].
#[derive(Clone, Debug)]
pub(crate) struct TimelineEpochPersistEntry {
    pub(crate) label: String,
    pub(crate) date_label: String,
    pub(crate) sort_key: String,
    pub(crate) cloud_cover: Option<f32>,
    pub(crate) source: TimelineEpochPersistSource,
}

/// UI-facing load status of one epoch in a `Timeline` layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimelineEpochLoadState {
    Unloaded,
    Loading,
    Ready,
    Failed,
}

/// UI-facing summary of one epoch inside [`TimelineSummary`].
#[derive(Clone, Debug)]
pub(crate) struct TimelineEpochSummary {
    pub(crate) label: String,
    pub(crate) date_label: String,
    pub(crate) cloud_cover: Option<f32>,
    pub(crate) load_state: TimelineEpochLoadState,
    pub(crate) error: Option<String>,
}

/// Read-only `Timeline`-specific summary embedded in [`super::super::LayerSummaryKind`].
#[derive(Clone, Debug)]
pub(crate) struct TimelineSummary {
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) epochs: Vec<TimelineEpochSummary>,
    pub(crate) filtered_indices: Vec<usize>,
    pub(crate) active_idx: usize,
    pub(crate) compare: TimelineCompareMode,
    pub(crate) max_cloud_cover: Option<f32>,
    pub(crate) has_cloud_cover_data: bool,
    pub(crate) supports_scalar_diff: bool,
    pub(crate) supports_cross_fade: bool,
    pub(crate) diff_colormap: ColormapId,
    pub(crate) diff_invert_colormap: bool,
    pub(crate) diff_stretch_min: f64,
    pub(crate) diff_stretch_max: f64,
    pub(crate) band_math: Option<BandMathSummary>,
    pub(crate) scientific: Option<ScientificSummary>,
    pub(crate) categorical: Option<CategoricalSummary>,
}
