//! Live catalog-backed temporal mosaic (`CatalogTemporalMosaic`) streaming
//! multi-MGRS Sentinel-2 L2A scenes via `veldmap_net::CatalogProvider`.

mod catalog_mosaic;
mod discover_cache;
#[cfg(test)]
mod mosaic_tests;
mod planner;

pub(crate) use catalog_mosaic::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicOpenRequest, CatalogMosaicSummary,
    DiscoveredTick,
};
pub(in crate::layers) use catalog_mosaic::{
    CatalogMosaicPendingWork, CatalogSceneSlot, CatalogSceneSlotKey, CatalogTemporalMosaic,
    HydrateMissDisposition, PendingCatalogDiscover, PendingCatalogHydrate, PendingCatalogSceneOpen,
};
pub(crate) use planner::{
    CatalogMosaicLens, CatalogStreamKind, DEFAULT_MOSAIC_MAX_CLOUD_COVER, SceneProvenance,
    external_bands_from_stac_asset, resolve_stac_item_recipe_assets,
};
pub(in crate::layers) use planner::{
    CatalogSceneOpenSpec, VISUAL_EXIT_MPP, resolve_stac_item_open_plan,
};
