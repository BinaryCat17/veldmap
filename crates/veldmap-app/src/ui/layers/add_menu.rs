//! Prominent `+ Add ▾` menu inside the Left Floating `Layers` card header.
//!
//! Houses all real data creation entry points (zero demo shortcuts):
//! - Open Local File(s)…
//! - Live Sentinel-2 (10 m)
//! - Global Terrain (COP-DEM 30 m)
//! - Search STAC Catalog…
//! - Band Math & CHM Builder…
//! - Custom Tile Layer (XYZ/TMS)…
//! - New Polygon / AOI
//! - Open Folder Timeline…
//! - Open by Path…

use eframe::egui;

use crate::ui::WorkspaceCommand;
use crate::ui::dialogs::settings::SettingsTab;
use crate::ui::theme;
use crate::ui::tools::DataToolKind;

use super::{LayerUiAction, LayersPanelState};

/// Render the prominent `+ Add ▾` menu button in the `Layers` card header.
pub(super) fn show_add_layer_menu(
    ui: &mut egui::Ui,
    xyz_profile_names: &[String],
    state: &mut LayersPanelState,
    actions: &mut Vec<LayerUiAction>,
) {
    let label = egui::RichText::new("+ Add ▾")
        .small()
        .strong()
        .color(theme::TEXT_PRIMARY);
    ui.menu_button(label, |ui| {
        ui.set_min_width(216.0);
        if ui
            .button("Open Local File(s)…")
            .on_hover_text(
                "Open local GeoTIFF, world-file PNG/JPEG, GeoPackage, Shapefile, GeoJSON, or project",
            )
            .clicked()
        {
            actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenFileDialog));
            ui.close();
        }
        ui.separator();
        if ui
            .button("Live Sentinel-2 (10 m)")
            .on_hover_text(
                "Add seamless worldwide 10 m Sentinel-2 L2A mosaic (True Color, NDVI, NDWI, NBR)",
            )
            .clicked()
        {
            actions.push(LayerUiAction::AddLiveSentinel2);
            ui.close();
        }
        if ui
            .button("Global Terrain (COP-DEM 30 m)")
            .on_hover_text("Add seamless worldwide 30 m terrain relief (Hillshade, Slope, Aspect)")
            .clicked()
        {
            actions.push(LayerUiAction::Workspace(
                WorkspaceCommand::AttachCopDemGlo30,
            ));
            ui.close();
        }
        ui.separator();
        if ui
            .button("Search STAC Catalog…")
            .on_hover_text("Search AWS Earth Search or Custom STAC catalogs and stream COGs")
            .clicked()
        {
            actions.push(LayerUiAction::OpenDataTool(DataToolKind::StacSearch));
            ui.close();
        }
        if ui
            .button("Band Math & CHM Builder…")
            .on_hover_text("Compute spectral indices, custom Band Math, or Canopy Height (DSM − DEM)")
            .clicked()
        {
            actions.push(LayerUiAction::OpenDataTool(DataToolKind::BandMathBuilder));
            ui.close();
        }
        if xyz_profile_names.is_empty() {
            if ui
                .button("Custom Tile Layer (XYZ/TMS)…")
                .on_hover_text("Configure a Custom Tile Layer (XYZ / TMS) profile in Settings")
                .clicked()
            {
                actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenSettings(
                    SettingsTab::Basemap,
                )));
                ui.close();
            }
        } else {
            ui.menu_button("Custom Tile Layer (XYZ/TMS)…", |ui| {
                for name in xyz_profile_names {
                    if ui.button(name).clicked() {
                        actions.push(LayerUiAction::AddXyzOverlayFromProfile(name.clone()));
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button("Manage Profiles in Settings…").clicked() {
                    actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenSettings(
                        SettingsTab::Basemap,
                    )));
                    ui.close();
                }
            });
        }
        ui.separator();
        if ui
            .button("New Polygon / AOI")
            .on_hover_text("Create an editable polygon layer and draw boundaries on the globe")
            .clicked()
        {
            actions.push(LayerUiAction::Workspace(WorkspaceCommand::DrawPolygonAoi));
            ui.close();
        }
        if ui
            .button("Open Folder Timeline…")
            .on_hover_text("Open a local folder of dated rasters as a multi-epoch Timeline")
            .clicked()
        {
            actions.push(LayerUiAction::OpenTimelineFolderDialog);
            ui.close();
        }
        if ui
            .button("Open by Path…")
            .on_hover_text("Type or paste a local file path directly")
            .clicked()
        {
            state.show_open_prompt();
            ui.close();
        }
    });
}
