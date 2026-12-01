//! Synchronous UI action dispatch for [`VeldmapApp`], organized into focused
//! submodules:
//! - `layers`: raster/vector/XYZ layer edits, Cloud/STAC discovery & AOI, and CRS picker
//! - `workspace`: unified Settings, Basemap, Toolbar, Omnibar, Status Bar, and Sidebar
//! - `timeline`: viewport-docked Timeline Ribbon & Resolution/Metered HUD actions
//! - `tools`: geodesic Measurement, Analytics, Viewport pointer events, and Swipe HUD

mod layers;
mod timeline;
mod tools;
mod workspace;

use super::VeldmapApp;

impl VeldmapApp {
    fn sync_gibs_date_from_clock(&mut self) {
        let iso = self.scene.scene_clock().active_date_iso();
        let _ = self.storage.mutate_settings(|s| s.gibs_date = iso.clone());
        self.panels.settings.set_draft_gibs_date(iso);
    }
}
