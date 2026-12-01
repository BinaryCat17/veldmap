//! Unified `DynamicSceneMosaic` abstraction generalizing static deterministic
//! grid mosaics (`StaticGrid` — COP-DEM GLO-30 `1°×1°` geocells) and live
//! catalog-backed temporal mosaics (`CatalogTemporal` — Sentinel-2 L2A
//! multi-MGRS streaming via `veldmap_net::CatalogProvider`).

mod catalog_mosaic;
mod discover_cache;
#[cfg(test)]
mod mosaic_tests;
mod planner;

pub(crate) use catalog_mosaic::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicOpenRequest, CatalogMosaicSummary,
};
pub(in crate::layers) use catalog_mosaic::{
    CatalogMosaicPendingWork, CatalogSceneSlot, CatalogSceneSlotKey, CatalogTemporalMosaic,
    PendingCatalogDiscover, PendingCatalogHydrate, PendingCatalogSceneOpen,
};
pub(crate) use planner::{
    CatalogMosaicLens, CatalogStreamKind, DEFAULT_MOSAIC_MAX_CLOUD_COVER, SceneProvenance,
    external_bands_from_stac_asset, resolve_stac_item_recipe_assets,
};
pub(in crate::layers) use planner::{
    CatalogSceneOpenSpec, VISUAL_MAX_MPP, resolve_stac_item_open_plan,
};

use veldmap_core::tile::{SourceId, StreamKey};

use crate::render::ScratchDemand;

use super::asset::LayerStream;
use super::dem_mosaic::DemMosaicLayerData;

/// Generalized dynamic scene mosaic backing both deterministic static grids
/// (`COP-DEM GLO-30`) and live temporal catalog resolvers (`Sentinel-2 L2A`).
pub(in crate::layers) enum DynamicSceneMosaic {
    /// Deterministic `1°×1°` COP-DEM GLO-30 elevation/relief mosaic.
    StaticGrid(Box<DemMosaicLayerData>),
    /// Live multi-MGRS Sentinel-2 L2A mosaic backed by `CatalogProvider`.
    CatalogTemporal(Box<CatalogTemporalMosaic>),
}

impl DynamicSceneMosaic {
    pub(in crate::layers) fn as_static_grid(&self) -> Option<&DemMosaicLayerData> {
        match self {
            Self::StaticGrid(dm) => Some(dm),
            Self::CatalogTemporal(_) => None,
        }
    }

    pub(in crate::layers) fn as_static_grid_mut(&mut self) -> Option<&mut DemMosaicLayerData> {
        match self {
            Self::StaticGrid(dm) => Some(dm),
            Self::CatalogTemporal(_) => None,
        }
    }

    pub(in crate::layers) fn as_catalog(&self) -> Option<&CatalogTemporalMosaic> {
        match self {
            Self::CatalogTemporal(cm) => Some(cm),
            Self::StaticGrid(_) => None,
        }
    }

    pub(in crate::layers) fn as_catalog_mut(&mut self) -> Option<&mut CatalogTemporalMosaic> {
        match self {
            Self::CatalogTemporal(cm) => Some(cm),
            Self::StaticGrid(_) => None,
        }
    }

    pub(in crate::layers) fn active_streams(&self) -> Vec<&LayerStream> {
        match self {
            Self::StaticGrid(dm) => dm.active_streams(),
            Self::CatalogTemporal(cm) => cm.active_streams(),
        }
    }

    pub(in crate::layers) fn active_stream_count(&self) -> usize {
        match self {
            Self::StaticGrid(dm) => dm.active_stream_count(),
            Self::CatalogTemporal(cm) => cm.active_stream_count(),
        }
    }

    pub(in crate::layers) fn all_source_ids(&self) -> Vec<SourceId> {
        match self {
            Self::StaticGrid(dm) => dm.all_source_ids(),
            Self::CatalogTemporal(cm) => cm.all_source_ids(),
        }
    }

    pub(in crate::layers) fn has_source(&self, id: SourceId) -> bool {
        match self {
            Self::StaticGrid(dm) => dm.has_source(id),
            Self::CatalogTemporal(cm) => cm.has_source(id),
        }
    }

    pub(in crate::layers) fn all_stream_keys(&self) -> Vec<StreamKey> {
        match self {
            Self::StaticGrid(dm) => dm.all_stream_keys(),
            Self::CatalogTemporal(cm) => cm.all_stream_keys(),
        }
    }

    pub(in crate::layers) fn scratch_requirements(&self) -> ScratchDemand {
        match self {
            Self::StaticGrid(dm) => dm.scratch_requirements(),
            Self::CatalogTemporal(cm) => cm.scratch_requirements(),
        }
    }

    pub(in crate::layers) fn observe_stream_tile_bytes(&mut self, stream: StreamKey, bytes: usize) {
        match self {
            Self::StaticGrid(dm) => dm.observe_stream_tile_bytes(stream, bytes),
            Self::CatalogTemporal(cm) => cm.observe_stream_tile_bytes(stream, bytes),
        }
    }

    pub(in crate::layers) fn logical_appetite_weight_bytes(&self) -> u64 {
        match self {
            Self::StaticGrid(dm) => dm.logical_appetite_weight_bytes(),
            Self::CatalogTemporal(cm) => cm.logical_appetite_weight_bytes(),
        }
    }

    pub(in crate::layers) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        match self {
            Self::StaticGrid(dm) => dm.source_pixel_size_m(),
            Self::CatalogTemporal(cm) => cm.source_pixel_size_m(),
        }
    }

    pub(in crate::layers) fn clear_all_wanted(&mut self) {
        match self {
            Self::StaticGrid(dm) => dm.clear_all_wanted(),
            Self::CatalogTemporal(cm) => cm.clear_all_wanted(),
        }
    }

    pub(in crate::layers) fn cancel_all_loading(&mut self) {
        match self {
            Self::StaticGrid(dm) => dm.cancel_all_loading(),
            Self::CatalogTemporal(cm) => cm.cancel_all_loading(),
        }
    }
}
