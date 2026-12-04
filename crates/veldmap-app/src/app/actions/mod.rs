//! Synchronous UI action dispatch for [`super::VeldmapApp`], organized into focused
//! submodules:
//! - `layers`: raster/vector/XYZ layer edits, Cloud/STAC discovery & AOI, and CRS picker
//! - `workspace`: unified Settings, Basemap, Top Bar, Omnibar, Status Bar, and floating panels
//! - `timeline`: contextual bottom floating Timeline actions
//! - `tools`: geodesic Measurement, Inspector Analytics/Table, Viewport pointer events, and Swipe HUD

mod layers;
mod timeline;
mod tools;
mod workspace;
