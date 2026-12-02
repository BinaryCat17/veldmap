//! `egui` workstation UI chrome: top toolbar, left Lenses & Sources sidebar
//! (with Site switcher, Domain Packs, 1-click Lenses, Terrain Drape modifier,
//! Sources checklist, and secondary Advanced / EO Tools), viewport-docked
//! Timeline Ribbon & Resolution/Metered HUD pill, 3-tab Settings modal,
//! Export PNG/GeoTIFF modals, CRS picker, geodesic measurement panel, single-
//! line status bar with quiet Offline Mode pill, and floating GIS HUD widgets.

pub(crate) mod analytics;
pub(crate) mod basemap;
pub(crate) mod context_drawer;
pub(crate) mod crs_picker;
pub(crate) mod eo_tools;
pub(crate) mod export_geotiff;
pub(crate) mod export_png;
pub(crate) mod hud;
pub(crate) mod inspect_popover;
pub(crate) mod layers;
pub(crate) mod measure;
pub(crate) mod omnibar;
pub(crate) mod resolution_hud;
pub(crate) mod settings;
pub(crate) mod sidebar;
pub(crate) mod stac;
pub(crate) mod status_bar;
#[cfg(test)]
pub(super) mod test_harness;
pub(crate) mod timeline_ribbon;
pub(crate) mod toolbar;
pub(crate) mod vector_editor;
mod widgets;

use eframe::egui;

use crate::layers::LayerId;
use crate::vectors::VectorLayerId;

use self::settings::SettingsTab;

/// Shared cross-panel workspace commands emitted by multiple UI panels and
/// dispatched in one place by `VeldmapApp::apply_workspace_command`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceCommand {
    /// Open the native OS file picker for rasters, vectors, or `.veldmap.json` projects.
    OpenFileDialog,
    /// Open the unified Settings modal directly on the requested tab.
    OpenSettings(SettingsTab),
    /// Activate a curated starter Site by its built-in ID.
    ActivateStarterSite(String),
    /// Create a fresh editable polygon layer and begin drawing an AOI on the globe.
    DrawPolygonAoi,
    /// Open the Right Context Drawer in Zonal Analytics mode targeting `VectorLayerId`.
    AnalyzeVectorAoi(VectorLayerId),
    /// Use the combined polygon geometry of `VectorLayerId` as the active STAC search AOI.
    UseVectorAsStacAoi(VectorLayerId),
    /// Open the Float32 GeoTIFF export modal, optionally pre-selecting `LayerId`.
    OpenExportGeoTiff(Option<LayerId>),
    /// Open the STAC catalog search browser to discover and stream optical/SAR imagery.
    OpenStacBrowser,
    /// Attach zero-auth global 30 m `COP-DEM GLO-30` (`DemMosaic`) if not already present.
    AttachCopDemGlo30,
}

/// Validation / fatal badge text color (`#EB6E5F`).
const ERROR_TEXT_COLOR: egui::Color32 = egui::Color32::from_rgb(235, 110, 95);
/// Warning / offline fallback badge text color (`#F0B955`).
const WARN_TEXT_COLOR: egui::Color32 = egui::Color32::from_rgb(240, 185, 85);
/// Positive / Band Math recipe / L2A BOA badge text color (`#82DC91`).
const BADGE_RECIPE_COLOR: egui::Color32 = egui::Color32::from_rgb(130, 220, 145);
/// Cloud COG / L1C TOA badge text color (`#64C3FF`).
const BADGE_CLOUD_COLOR: egui::Color32 = egui::Color32::from_rgb(100, 195, 255);
/// Selected STAC item highlight border color (`#FFC840`).
const SELECTION_ACCENT_COLOR: egui::Color32 = egui::Color32::from_rgb(255, 200, 64);

/// User dismissal intents returned by [`show_system_fault_banner`].
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FaultBannerAction {
    pub(crate) dismiss_gpu: bool,
    pub(crate) dismiss_storage: bool,
}

fn show_fault_item(ui: &mut egui::Ui, msg: &str, color: egui::Color32) -> bool {
    ui.add(egui::Label::new(egui::RichText::new(msg).color(color).small()).truncate())
        .on_hover_text(msg);
    ui.small_button("Dismiss").clicked()
}

/// Render a slim top warning/error banner when a GPU or persistence fault is
/// active (renders zero widgets when both inputs are `None`).
pub(crate) fn show_system_fault_banner(
    ui: &mut egui::Ui,
    gpu_fault: Option<(&str, bool)>,
    storage_fault: Option<&str>,
) -> FaultBannerAction {
    let mut action = FaultBannerAction::default();
    if gpu_fault.is_none() && storage_fault.is_none() {
        return action;
    }
    egui::Panel::top("system_fault_banner").show(ui, |ui| {
        ui.horizontal(|ui| {
            if let Some((msg, is_lost)) = gpu_fault {
                let color = if is_lost {
                    ERROR_TEXT_COLOR
                } else {
                    WARN_TEXT_COLOR
                };
                action.dismiss_gpu = show_fault_item(ui, msg, color);
            }
            if gpu_fault.is_some() && storage_fault.is_some() {
                ui.separator();
            }
            if let Some(msg) = storage_fault {
                action.dismiss_storage = show_fault_item(ui, msg, WARN_TEXT_COLOR);
            }
        });
    });
    action
}
