//! Prominent `+ Add ▾` menu inside the Left Floating `Layers` card header.
//!
//! Organized into 3 plain-language groups (zero demo shortcuts):
//! 1. **Imagery & Terrain**: `Live Sentinel-2 (10 m)`, `Global Terrain (COP-DEM 30 m)`,
//!    `Search Satellite Archive (STAC)…`, `Tile Service (XYZ/TMS)…`
//! 2. **Files & URLs**: `Open Local File(s)…`, `Open Dated Folder…`, `Open URL or Path…`
//! 3. **Create & Analyze**: `Draw Polygon / AOI`, `Band Math & Canopy Height (CHM)…`

use eframe::egui;

use crate::ui::WorkspaceCommand;
use crate::ui::dialogs::settings::SettingsTab;
use crate::ui::theme;
use crate::ui::tools::DataToolKind;
use crate::ui::widgets::section_header;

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
        ui.set_min_width(232.0);

        // 1. Imagery & Terrain
        section_header(ui, "IMAGERY & TERRAIN");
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
        if ui
            .button("Search Satellite Archive (STAC)…")
            .on_hover_text("Search AWS Earth Search or custom STAC catalogs and stream COGs")
            .clicked()
        {
            actions.push(LayerUiAction::OpenDataTool(DataToolKind::StacSearch));
            ui.close();
        }
        if xyz_profile_names.is_empty() {
            if ui
                .button("Tile Service (XYZ/TMS)…")
                .on_hover_text("Configure a Custom Tile Layer (XYZ / TMS) profile in Settings")
                .clicked()
            {
                actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenSettings(
                    SettingsTab::BasemapsTiles,
                )));
                ui.close();
            }
        } else {
            ui.menu_button("Tile Service (XYZ/TMS)…", |ui| {
                for name in xyz_profile_names {
                    if ui.button(name).clicked() {
                        actions.push(LayerUiAction::AddXyzOverlayFromProfile(name.clone()));
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button("Manage Profiles in Settings…").clicked() {
                    actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenSettings(
                        SettingsTab::BasemapsTiles,
                    )));
                    ui.close();
                }
            });
        }

        ui.separator();

        // 2. Files & URLs
        section_header(ui, "FILES & URLS");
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
        if ui
            .button("Open Dated Folder…")
            .on_hover_text("Open a local folder of dated rasters as a multi-epoch Timeline")
            .clicked()
        {
            actions.push(LayerUiAction::OpenTimelineFolderDialog);
            ui.close();
        }
        if ui
            .button("Open URL or Path…")
            .on_hover_text("Open a local file path or direct HTTPS Cloud-Optimized GeoTIFF URL")
            .clicked()
        {
            state.show_open_prompt();
            ui.close();
        }

        ui.separator();

        // 3. Create & Analyze
        section_header(ui, "CREATE & ANALYZE");
        if ui
            .button("Draw Polygon / AOI")
            .on_hover_text("Create an editable polygon layer and draw boundaries on the globe")
            .clicked()
        {
            actions.push(LayerUiAction::Workspace(WorkspaceCommand::DrawPolygonAoi));
            ui.close();
        }
        if ui
            .button("Band Math & Canopy Height (CHM)…")
            .on_hover_text(
                "Compute spectral indices, custom Band Math, or Canopy Height (CHM = DSM − DEM)",
            )
            .clicked()
        {
            actions.push(LayerUiAction::OpenDataTool(DataToolKind::BandMathBuilder));
            ui.close();
        }
    });
}
