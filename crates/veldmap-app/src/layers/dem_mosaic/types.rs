//! Public/internal presets, open/persistence DTOs, UI summary projections, and
//! geocell load outcomes for [`super::DemMosaicLayerData`].

use serde::{Deserialize, Serialize};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::StreamKey;
use veldmap_net::sanitize_url_for_persistence;

use crate::terrain::{ReliefBlendMode, ReliefMode};

use super::super::asset::RasterAsset;
use super::super::style::ReliefStyleSpec;
use super::super::summary::ReliefSummary;
use super::geocell::GeocellCoord;

/// Default public zero-auth AWS Open Data bucket hosting Copernicus DEM GLO-30
/// Cloud-Optimized GeoTIFFs (`1°×1°` `PixelIsPoint` geocells, metres EGM2008).
pub(crate) const DEFAULT_COP_DEM_GLO30_BASE_URL: &str =
    "https://copernicus-dem-30m.s3.amazonaws.com";

/// Supported global virtual DEM mosaic presets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DemMosaicPreset {
    #[default]
    CopDemGlo30,
}

impl DemMosaicPreset {
    pub(crate) const fn default_title(self) -> &'static str {
        match self {
            Self::CopDemGlo30 => "COP-DEM GLO-30 (Global 30 m)",
        }
    }

    pub(crate) const fn default_base_url(self) -> &'static str {
        match self {
            Self::CopDemGlo30 => DEFAULT_COP_DEM_GLO30_BASE_URL,
        }
    }

    pub(crate) const fn vertical_label(self) -> &'static str {
        match self {
            Self::CopDemGlo30 => "m EGM2008",
        }
    }

    pub(crate) fn geocell_url(self, base_url: &str, coord: GeocellCoord) -> String {
        match self {
            Self::CopDemGlo30 => coord.cop_dem_glo30_url(base_url),
        }
    }
}

/// Sanitize an optional custom base URL (enforcing `http(s)://`, stripping
/// credentials/query/fragments and trailing slashes, and normalizing back to
/// `None` when equal to the preset default).
pub(crate) fn sanitize_dem_mosaic_base_url(
    raw: Option<&str>,
    preset: DemMosaicPreset,
) -> Option<String> {
    raw.and_then(sanitize_url_for_persistence)
        .map(|u| u.trim_end_matches('/').to_owned())
        .filter(|u| !u.is_empty() && u != preset.default_base_url())
}

/// Request payload for opening or restoring a global virtual DEM mosaic layer.
#[derive(Clone, Debug)]
pub(crate) struct DemMosaicOpenRequest {
    pub(crate) title: Option<String>,
    pub(crate) preset: DemMosaicPreset,
    /// Optional custom base URL overriding `preset.default_base_url()` (used
    /// for offline mock-HTTP tests or private COP-DEM mirrors).
    pub(crate) custom_base_url: Option<String>,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) relief: Option<ReliefStyleSpec>,
    /// When `true` (default for global COP-DEM overlays), pins this layer
    /// strictly above optical/analytical Lenses in `DrawSnapshot` assembly and
    /// excludes it from automatic split-screen swipe selection.
    pub(crate) terrain_drape: bool,
}

impl DemMosaicOpenRequest {
    /// 1-click public zero-auth COP-DEM GLO-30 global mosaic request defaulting
    /// to shadow-calibrated Hillshade Multiply Terrain Drape over optical imagery.
    pub(crate) fn cop_dem_glo30() -> Self {
        Self {
            title: None,
            preset: DemMosaicPreset::CopDemGlo30,
            custom_base_url: None,
            visible: true,
            opacity: 1.0,
            relief: Some(ReliefStyleSpec {
                mode: Some(ReliefMode::Hillshade),
                blend_mode: Some(ReliefBlendMode::Multiply),
                ..ReliefStyleSpec::default()
            }),
            terrain_drape: true,
        }
    }
}

/// Owned persistence snapshot for `LayerKind::DemMosaic` (`"kind": "dem_mosaic"`).
#[derive(Clone, Debug)]
pub(crate) struct DemMosaicPersistEntry {
    pub(crate) title: String,
    pub(crate) preset: DemMosaicPreset,
    pub(crate) custom_base_url: Option<String>,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) relief: ReliefStyleSpec,
    pub(crate) terrain_drape: bool,
}

/// Read-only UI summary projected into `LayerSummaryKind::DemMosaic`.
#[derive(Clone, Debug)]
pub(crate) struct DemMosaicSummary {
    pub(crate) preset: DemMosaicPreset,
    pub(crate) relief: ReliefSummary,
    #[expect(
        dead_code,
        reason = "consumed by Slice 6B-1a-2 Terrain Drape modifier UI"
    )]
    pub(crate) terrain_drape: bool,
    pub(crate) open_geocells: usize,
    pub(crate) loading_geocells: usize,
    pub(crate) ocean_geocells_cached: usize,
    pub(crate) failed_geocells: usize,
    /// Representative failure message for tooltip diagnostics when
    /// `failed_geocells > 0`.
    pub(crate) last_error: Option<String>,
    pub(crate) visible_geocells: usize,
    pub(crate) too_coarse: bool,
    pub(crate) max_open_geocells: usize,
}

/// Non-blocking geocell open job emitted by [`super::DemMosaicLayerData::take_geocells_to_load`].
pub(in crate::layers) struct PendingGeocellLoad {
    pub(in crate::layers) coord: GeocellCoord,
    pub(in crate::layers) open_seq: u64,
    pub(in crate::layers) url: String,
    pub(in crate::layers) cancel: CancelToken,
}

/// Outcome of a completed geocell open passed into [`super::DemMosaicLayerData::complete_geocell_open`].
pub(in crate::layers) enum DemMosaicGeocellComplete {
    Opened(Box<RasterAsset>),
    NotFound,
    /// Aborted because Offline Mode is active; leave geocell unloaded without
    /// poisoning `failed_geocells`.
    Offline,
    /// Remote I/O worker pool was momentarily saturated; leave geocell unloaded
    /// without poisoning `failed_geocells` and retry after submit backoff.
    Busy,
    Failed(String),
}

/// Side effects emitted when a geocell open settles.
pub(in crate::layers) struct CompletedGeocellOpen {
    pub(in crate::layers) evicted_streams: Vec<StreamKey>,
}
