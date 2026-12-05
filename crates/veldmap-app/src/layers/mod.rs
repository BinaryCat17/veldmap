//! Raster overlay subsystem: ordered multi-asset local & remote COG overlay
//! stack (`SingleRaster`, `BandMath`, multi-temporal `Timeline`, and global
//! `DemMosaic`), two-lane `StreamKey`-scoped scheduling with offloaded QOI +
//! byte-shuffled LZ4 disk caching, non-blocking local/remote single &
//! multi-asset open/reload I/O, background band statistics, and typed
//! zoom-invariant CPU cursor readouts.

mod asset;
mod band_math;
mod catalog_registry;
mod crs_override;
mod cursor;
mod dem_mosaic;
mod disk_cache;
pub(crate) mod eval;
mod frame;
mod io_worker;
mod jobs;
mod layer;
mod live_remote;
mod local_lens;
mod manager;
mod mosaic;
mod opener;
mod persist;
mod prefetch;
mod remote_opener;
mod runtime;
mod scene_content;
mod slot_cache;
mod stack;
mod style;
mod summary;
#[cfg(test)]
pub(crate) mod test_support;
mod timeline;

use std::path::{Path, PathBuf};

use veldmap_core::domain::QaMaskSchema;
use veldmap_core::geo::FootprintBounds;
use veldmap_core::tile::BandKey;
use veldmap_net::StacAuth;
use veldmap_raster::ExternalBandMeta;

pub(crate) use crate::band_math::BandMathMode;
pub(crate) use asset::StacCogAuthMode;
#[cfg(test)]
pub(crate) use band_math::BandMathDisplaySpec;
pub(crate) use band_math::{
    BandChannelSample, BandMathReadout, BandMathStyleSpec, BandMathSummary,
};
pub(crate) use catalog_registry::{CatalogProviderRegistry, DEFAULT_CATALOG_PROVIDER_ID};
pub(crate) use crs_override::CrsOverride;
pub(crate) use cursor::{
    ClickInspectLayerEntry, CursorEpochSide, CursorReadout, CursorReadoutValue, CursorSwipeFilter,
    DiffEpochSample,
};
pub(crate) use dem_mosaic::{
    DemMosaicOpenRequest, DemMosaicPreset, DemMosaicSummary, GeocellCoord,
    MAX_DEM_MOSAIC_REGIONAL_MPP,
};
pub(crate) use local_lens::{LocalBandRoleOverride, LocalLensSpec, LocalLensSummary};
pub(crate) use manager::{
    BandMathEdit, DemMosaicEdit, OverlayEdit, OverlayFrameCtx, OverlayManager, OverlayManagerDeps,
    OverlayMutation, ReliefEdit, SingleRasterEdit, TimelineEdit,
};
pub(crate) use mosaic::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicOpenRequest,
    CatalogMosaicSummary, CatalogStreamKind, DiscoveredTick, SceneProvenance,
    external_bands_from_stac_asset, resolve_stac_item_recipe_assets,
};
#[cfg(test)]
pub(crate) use persist::{
    BandKeyWire, SavedBandMathEntry, SavedCatalogMosaicEntry, SavedDemMosaicEntry, SavedDiffStyle,
    SavedLocalRasterEntry, SavedRemoteCogEntry, SavedTimelineEntry, SavedTimelineEpoch,
};
pub(crate) use persist::{
    SavedBandAssetSource, SavedLayerEntry, SavedRemoteAssetRef, SavedTimelineEpochSource,
    default_one_f32, default_true, is_default_opacity, is_true,
};
pub(crate) use style::{LayerBandOption, LayerStyleSpec, StretchPreset, TrackKind};
#[cfg(test)]
pub(crate) use style::{ReliefStyleSpec, TrackStyleSpec};
pub(crate) use summary::{
    CategoricalSummary, LayerSummary, LayerSummaryKind, ReliefSummary, ScientificSummary,
    SingleRasterSummary, find_primary_temporal_layer,
};
#[cfg(test)]
pub(crate) use timeline::TimelineEpochSummary;
pub(crate) use timeline::{
    ScannedTimelineFile, TimelineCompareMode, TimelineEpochLoadState, TimelineEpochSourceSpec,
    TimelineEpochSpec, TimelineOpenRequest, TimelineSummary, scan_dated_raster_folder,
};

/// Lightweight raster-layer identity and visibility entry used by split-screen
/// Swipe controls and export caption defaults without cloning full
/// [`LayerSummary`] snapshots or acquiring runtime stats mutexes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LayerListEntry {
    pub(crate) id: LayerId,
    pub(crate) name: String,
    pub(crate) visible: bool,
    /// True when this layer supports terrain slope (°) analytics (single-band
    /// numeric rasters / DEMs and global `DemMosaic` layers).
    pub(crate) supports_slope_metric: bool,
    /// True when this layer acts as an independent Terrain Drape modifier
    /// (excluded from automatic split-screen swipe selection).
    pub(crate) is_terrain_drape: bool,
}

/// Unique identifier for a loaded overlay layer in [`stack::LayerStack`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LayerId(u64);

impl LayerId {
    /// Return the raw numeric identifier for renderer scissor/swipe matching.
    pub(crate) const fn raw(self) -> u64 {
        self.0
    }

    #[cfg(test)]
    pub(crate) const fn from_raw_for_test(raw: u64) -> Self {
        Self(raw)
    }
}

/// Initial display, style, and georeference override options when inserting an
/// opened raster layer into [`stack::LayerStack`].
#[derive(Clone, Debug)]
struct LayerInitOptions {
    visible: bool,
    opacity: f32,
    crs_override: Option<CrsOverride>,
    style: Option<LayerStyleSpec>,
    local_lens: Option<Box<LocalLensSpec>>,
}

/// Parameters for queuing a non-blocking local raster overlay open.
#[derive(Clone, Debug)]
pub(crate) struct OpenOverlayRequest<'a> {
    pub(crate) path: &'a Path,
    pub(crate) fly_to: bool,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) crs_override: Option<CrsOverride>,
    pub(crate) style: Option<LayerStyleSpec>,
    pub(crate) local_lens: Option<LocalLensSpec>,
    pub(crate) restore_id: Option<u64>,
}

/// Origin-fenced credentials policy for single-attempt `401`/`403`
/// `stac_item_href` asset URL refresh during session/project restore.
#[derive(Clone, Debug)]
pub(crate) struct StacItemRefreshPolicy {
    /// Auth attached strictly to `GET stac_item_href` (always `StacAuth::None`
    /// for imported `.veldmap.json` projects or off-origin item URLs).
    pub(crate) item_auth: StacAuth,
    /// Optional profile origin URL that a refreshed non-presigned asset URL
    /// must match before `asset_headers` may be attached.
    pub(crate) asset_auth_origin: Option<String>,
    /// Optional custom headers eligible only for non-presigned, same-origin
    /// refreshed asset URLs.
    pub(crate) asset_headers: Vec<(String, String)>,
}

/// Shared remote Cloud-Optimized GeoTIFF source coordinates, credentials,
/// external band metadata, and `401`/`403` STAC item-refresh policy shared by
/// [`RemoteCogRequest`], [`BandMathAssetOpenSpec::Remote`], and
/// [`TimelineEpochSourceSpec::RemoteSingle`].
#[derive(Clone, Debug)]
pub(crate) struct RemoteCogSourceSpec {
    pub(crate) url: String,
    pub(crate) auth_mode: StacCogAuthMode,
    pub(crate) extra_headers: Vec<(String, String)>,
    pub(crate) external_bands: Vec<ExternalBandMeta>,
    pub(crate) stac_item_href: Option<String>,
    pub(crate) asset_key: Option<String>,
    pub(crate) refresh_policy: Option<StacItemRefreshPolicy>,
}

impl RemoteCogSourceSpec {
    /// Return `true` when this remote descriptor carries all three fields
    /// required for origin-fenced STAC `401`/`403` URL refresh.
    pub(in crate::layers) fn can_refresh(&self) -> bool {
        self.refresh_policy.is_some() && self.stac_item_href.is_some() && self.asset_key.is_some()
    }

    pub(in crate::layers) fn to_saved_ref(&self) -> SavedRemoteAssetRef {
        SavedRemoteAssetRef {
            url: veldmap_net::sanitize_url_for_persistence(&self.url).unwrap_or_default(),
            auth_mode: Some(self.auth_mode),
            external_bands: self.external_bands.clone(),
            stac_item_href: self
                .stac_item_href
                .as_deref()
                .and_then(veldmap_net::sanitize_url_for_persistence),
            asset_key: self.asset_key.clone(),
        }
    }
}

/// Parameters for queuing a non-blocking remote Cloud-Optimized GeoTIFF open.
#[derive(Clone, Debug)]
pub(crate) struct RemoteCogRequest {
    pub(crate) remote: RemoteCogSourceSpec,
    pub(crate) title: String,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) style: Option<LayerStyleSpec>,
    pub(crate) local_lens: Option<LocalLensSpec>,
    pub(crate) fly_to: bool,
    pub(crate) restore_id: Option<u64>,
}

/// One constituent local, remote, or virtual `DemMosaic` operand inside a
/// [`RemoteBandMathRequest`], supporting live STAC recipes, heterogeneous
/// restored workspaces, and Forestry `CHM = Local DSM - Global COP-DEM`.
#[derive(Clone, Debug)]
pub(crate) enum BandMathAssetOpenSpec {
    Local {
        label: String,
        path: PathBuf,
        crs_override: Option<CrsOverride>,
        band: BandKey,
    },
    Remote {
        label: String,
        remote: RemoteCogSourceSpec,
        band: BandKey,
    },
    DemMosaic {
        label: String,
        preset: DemMosaicPreset,
        base_url: String,
    },
}

impl BandMathAssetOpenSpec {
    pub(super) fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. } | Self::DemMosaic { .. })
    }
}

/// Parameters for opening a multi-asset Band Math / RGB Composite recipe
/// (remote STAC or heterogeneous local/remote restored workspace) as a single
/// `LayerKind::BandMath` layer.
#[derive(Clone, Debug)]
pub(crate) struct RemoteBandMathRequest {
    pub(crate) title: String,
    pub(crate) recipe_id: Option<String>,
    pub(crate) qa_schema: Option<QaMaskSchema>,
    pub(crate) bands: Vec<BandMathAssetOpenSpec>,
    pub(crate) qa: Option<BandMathAssetOpenSpec>,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) style: Option<BandMathStyleSpec>,
    pub(crate) fly_to: bool,
    pub(crate) restore_id: Option<u64>,
}

/// One constituent band reference selected from an already-loaded raster or
/// `DemMosaic` layer inside the Band Math builder.
#[derive(Clone, Debug)]
pub(crate) struct LocalBandMathInput {
    pub(crate) layer_id: LayerId,
    pub(crate) band: BandKey,
    pub(crate) label: String,
}

/// Parameters for constructing a `LayerKind::BandMath` layer from already-loaded
/// local, remote, or `DemMosaic` layers (e.g., 4-band RGB+NIR orthophotos,
/// custom `BandExpr`, or Forestry `CHM = Local DSM - Global COP-DEM`).
#[derive(Clone, Debug)]
pub(crate) struct LocalBandMathSpec {
    pub(crate) title: String,
    pub(crate) recipe_id: Option<String>,
    pub(crate) mode: BandMathMode,
    pub(crate) requires_vertical_metres: bool,
    pub(crate) output_unit: Option<String>,
    pub(crate) inputs: Vec<LocalBandMathInput>,
    pub(crate) qa: Option<LocalBandMathInput>,
    pub(crate) qa_schema: Option<QaMaskSchema>,
}

/// Tagged kind of a remote overlay layer reported by [`OverlayIoEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoteLayerKind {
    SingleCog,
    BandMath,
}

impl RemoteLayerKind {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::SingleCog => "Remote COG",
            Self::BandMath => "Band Math",
        }
    }
}

/// Asynchronous result of a background local or remote raster open or reload
/// operation, drained by `SceneState` at the start of each frame.
#[derive(Clone, Debug)]
pub(crate) enum OverlayIoEvent {
    Opened {
        id: LayerId,
        path: PathBuf,
        bounds: Option<FootprintBounds>,
        fly_to: bool,
        restore_id: Option<u64>,
    },
    Reloaded {
        id: LayerId,
    },
    ReloadFailed {
        path: PathBuf,
        error: String,
        can_assign_crs: bool,
    },
    Failed {
        path: PathBuf,
        error: String,
        can_assign_crs: bool,
        restore_id: Option<u64>,
    },
    RemoteOpened {
        id: LayerId,
        title: String,
        display_url: String,
        kind: RemoteLayerKind,
        bounds: Option<FootprintBounds>,
        fly_to: bool,
        restore_id: Option<u64>,
    },
    RemoteFailed {
        title: String,
        display_url: String,
        kind: RemoteLayerKind,
        error: String,
        restore_id: Option<u64>,
    },
    TimelineOpened {
        id: LayerId,
        bounds: Option<FootprintBounds>,
        fly_to: bool,
    },
}
