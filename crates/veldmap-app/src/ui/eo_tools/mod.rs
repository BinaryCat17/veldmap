//! Optional **Dockable EO Tools** (`STAC Catalog Browser`, `Custom BandExpr /
//! CHM Builder`, `Raw Layer Stack & Overrides`) and **Quick-Start Help**
//! popover, replacing binary `Guided <-> Pro` workspace modes with one unified
//! shell.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

pub(crate) mod quick_help;

use eframe::egui;

use crate::basemap::XyzOverlaySummary;
use crate::layers::{LayerSummary, LayerSummaryKind};
use crate::stac::StacViewSnapshot;
use crate::vectors::VectorLayerSummary;

use super::layers::band_math_builder::show_band_math_builder_embedded;
use super::layers::{
    LayerUiAction, LayersPanelState, UnavailableLayerNotice, show_layers_tab_contents,
};
use super::stac::{StacUiAction, StacUiState, show_stac_tab_contents};
use super::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, WARN_TEXT_COLOR};

/// Which optional power EO tool is active inside [`EoToolsState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EoToolKind {
    /// Full STAC Catalog Browser (`ui/stac/*`) for Earth Search & Custom STAC.
    StacBrowser,
    /// Custom `BandExpr` / `CHM (DSM − DEM)` / RGB Composite Builder.
    BandMathBuilder,
    /// Full low-level Layer Stack with z-order, `NodataOverride`, and `CRS Override`.
    RawLayerStack,
}

impl EoToolKind {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::StacBrowser => "STAC Browser",
            Self::BandMathBuilder => "BandExpr Builder",
            Self::RawLayerStack => "Raw Layer Stack",
        }
    }
}

/// Presentation placement for the optional EO Tools container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EoToolPlacement {
    /// Resizable floating window (does not collapse Lenses & Sources).
    #[default]
    Floating,
    /// Docked left panel alongside the globe viewport.
    DockedLeft,
}

/// Transient presentation state for optional dockable EO Tools.
#[derive(Clone, Debug, Default)]
pub(crate) struct EoToolsState {
    pub(crate) active_tool: Option<EoToolKind>,
    pub(crate) placement: EoToolPlacement,
    /// Set when opened via the sidebar `"CHM (DSM − DEM) → Open Builder…"`
    /// handoff so the builder surfaces a 1-click `COP-DEM GLO-30` attach CTA
    /// when no `DemMosaic` is present.
    pub(crate) chm_handoff_hint: bool,
}

impl EoToolsState {
    pub(crate) const fn is_open(&self) -> bool {
        self.active_tool.is_some()
    }

    pub(crate) fn is_tool_open(&self, tool: EoToolKind) -> bool {
        self.active_tool == Some(tool)
    }

    pub(crate) fn open_tool(&mut self, tool: EoToolKind) {
        self.active_tool = Some(tool);
        if tool != EoToolKind::BandMathBuilder {
            self.chm_handoff_hint = false;
        }
    }

    pub(crate) fn open_chm_builder(&mut self) {
        self.active_tool = Some(EoToolKind::BandMathBuilder);
        self.chm_handoff_hint = true;
    }

    pub(crate) fn close(&mut self) {
        self.active_tool = None;
        self.chm_handoff_hint = false;
    }
}

/// Tool-specific intents emitted by the dockable EO Tools container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EoToolsAction {
    /// Attach zero-auth `COP-DEM GLO-30` (`DemMosaic`) so `CHM = Local DSM − COP-DEM`
    /// can be assembled immediately in the Band Math Builder.
    AttachCopDemGlo30,
}

/// Combined frame output emitted by [`show_eo_tools_docked`] or
/// [`show_eo_tools_floating`].
pub(crate) struct EoToolsFrameOutput {
    pub(crate) close_requested: bool,
    pub(crate) eo_actions: Vec<EoToolsAction>,
    pub(crate) layer_actions: Vec<LayerUiAction>,
    pub(crate) stac_actions: Vec<StacUiAction>,
}

/// Borrowed read-only & mutable UI state passed to EO Tools rendering.
pub(crate) struct EoToolsInputs<'a> {
    pub(crate) layer_summaries: &'a [LayerSummary],
    pub(crate) vector_summaries: &'a [VectorLayerSummary],
    pub(crate) xyz_overlays: &'a [XyzOverlaySummary],
    pub(crate) xyz_profile_names: &'a [String],
    pub(crate) unavailable_notices: &'a [UnavailableLayerNotice],
    pub(crate) stac: Option<StacViewSnapshot<'a>>,
    pub(crate) draw_aoi_active: bool,
    pub(crate) layers_state: &'a mut LayersPanelState,
    pub(crate) stac_state: &'a mut StacUiState,
    pub(crate) state: &'a mut EoToolsState,
}

fn show_chm_handoff_banner(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    eo_actions: &mut Vec<EoToolsAction>,
    layer_actions: &mut Vec<LayerUiAction>,
) {
    let has_dem_mosaic = layers
        .iter()
        .any(|l| matches!(l.kind, LayerSummaryKind::DemMosaic(_)));
    let has_single_raster = layers
        .iter()
        .any(|l| matches!(l.kind, LayerSummaryKind::SingleRaster(_)));

    ui.group(|ui| {
        ui.colored_label(
            BADGE_RECIPE_COLOR,
            egui::RichText::new("CHM = Local DSM − DEM (Vertical Metres)")
                .small()
                .strong(),
        );
        ui.weak(
            egui::RichText::new(
                "Assign a local DSM/surface raster to b0 (dsm) and a DEM (e.g. COP-DEM GLO-30) to b1 (dem). Vertical units normalize to metres on the finest-GSD grid.",
            )
            .small(),
        );
        if !has_dem_mosaic || !has_single_raster {
            ui.add_space(3.0);
            ui.horizontal_wrapped(|ui| {
                if !has_dem_mosaic {
                    if ui
                        .small_button("Attach COP-DEM GLO-30")
                        .on_hover_text("Add zero-auth global 30 m COP-DEM GLO-30 as the DEM operand")
                        .clicked()
                    {
                        eo_actions.push(EoToolsAction::AttachCopDemGlo30);
                    }
                } else {
                    ui.colored_label(
                        BADGE_CLOUD_COLOR,
                        egui::RichText::new("COP-DEM GLO-30 ready").small(),
                    );
                }
                if !has_single_raster
                    && ui
                        .small_button("Open Local DSM…")
                        .on_hover_text("Open a local GeoTIFF DSM / elevation raster")
                        .clicked()
                {
                    layer_actions.push(LayerUiAction::Workspace(
                        crate::ui::WorkspaceCommand::OpenFileDialog,
                    ));
                }
            });
        }
    });
    ui.add_space(4.0);
}

fn show_raw_overrides_strip(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    layer_actions: &mut Vec<LayerUiAction>,
) {
    let single_rasters: Vec<&LayerSummary> = layers
        .iter()
        .rev()
        .filter(|l| matches!(l.kind, LayerSummaryKind::SingleRaster(_)))
        .collect();
    if single_rasters.is_empty() {
        return;
    }
    egui::CollapsingHeader::new(
        egui::RichText::new(format!(
            "Quick Overrides · CRS & NoData ({})",
            single_rasters.len()
        ))
        .small()
        .strong(),
    )
    .id_salt("eo_tools_quick_overrides")
    .default_open(false)
    .show(ui, |ui| {
        for layer in single_rasters {
            if let LayerSummaryKind::SingleRaster(single) = &layer.kind {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&layer.name).small().strong())
                            .truncate(),
                    );
                    if single.has_crs_override {
                        ui.colored_label(
                            WARN_TEXT_COLOR,
                            egui::RichText::new("CRS override").small(),
                        );
                    }
                    if !matches!(
                        single.nodata_override,
                        veldmap_core::tile::NodataOverride::Source
                    ) {
                        ui.colored_label(
                            BADGE_CLOUD_COLOR,
                            egui::RichText::new("NoData override").small(),
                        );
                    }
                    if !layer.is_remote
                        && single.can_override_crs
                        && ui.small_button("CRS…").clicked()
                    {
                        layer_actions
                            .push(LayerUiAction::OpenCrsPicker(layer.id, layer.name.clone()));
                    }
                });
            }
        }
    });
    ui.separator();
}

fn show_eo_tools_body(
    ui: &mut egui::Ui,
    inputs: &mut EoToolsInputs<'_>,
    out: &mut EoToolsFrameOutput,
) {
    let Some(active) = inputs.state.active_tool else {
        return;
    };

    // Tool switcher tabs + Dock/Float toggle + Close button.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for tool in [
            EoToolKind::StacBrowser,
            EoToolKind::BandMathBuilder,
            EoToolKind::RawLayerStack,
        ] {
            let selected = active == tool;
            if ui
                .selectable_label(selected, egui::RichText::new(tool.label()).small().strong())
                .clicked()
                && !selected
            {
                inputs.state.open_tool(tool);
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("×")
                .on_hover_text("Close EO Tools")
                .clicked()
            {
                out.close_requested = true;
            }
            let (dock_lbl, next_placement, dock_tip) = match inputs.state.placement {
                EoToolPlacement::Floating => (
                    "Dock",
                    EoToolPlacement::DockedLeft,
                    "Dock EO Tools into the left workstation layout",
                ),
                EoToolPlacement::DockedLeft => (
                    "Float",
                    EoToolPlacement::Floating,
                    "Pop EO Tools out into a floating resizable window",
                ),
            };
            if ui.small_button(dock_lbl).on_hover_text(dock_tip).clicked() {
                inputs.state.placement = next_placement;
            }
        });
    });
    ui.separator();

    match inputs.state.active_tool {
        Some(EoToolKind::StacBrowser) => {
            if let Some(stac) = &inputs.stac {
                out.stac_actions = show_stac_tab_contents(
                    ui,
                    stac,
                    inputs.vector_summaries,
                    inputs.draw_aoi_active,
                    inputs.stac_state,
                );
            } else {
                ui.weak("STAC catalog snapshot unavailable.");
            }
        }
        Some(EoToolKind::BandMathBuilder) => {
            let show_chm_banner = inputs.state.chm_handoff_hint
                || inputs.layers_state.band_math_builder().is_recipe("chm");
            egui::ScrollArea::vertical()
                .id_salt("eo_tools_band_math_scroll")
                .show(ui, |ui| {
                    if show_chm_banner {
                        show_chm_handoff_banner(
                            ui,
                            inputs.layer_summaries,
                            &mut out.eo_actions,
                            &mut out.layer_actions,
                        );
                    }
                    show_band_math_builder_embedded(
                        ui,
                        inputs.layer_summaries,
                        inputs.layers_state.band_math_builder_mut(),
                        &mut out.layer_actions,
                        &mut out.eo_actions,
                    );
                });
        }
        Some(EoToolKind::RawLayerStack) => {
            show_raw_overrides_strip(ui, inputs.layer_summaries, &mut out.layer_actions);
            let actions = show_layers_tab_contents(
                ui,
                inputs.layer_summaries,
                inputs.vector_summaries,
                inputs.xyz_overlays,
                inputs.xyz_profile_names,
                inputs.unavailable_notices,
                inputs.layers_state,
            );
            out.layer_actions.extend(actions);
        }
        None => {}
    }
}

/// Render optional EO Tools as a **docked left panel** when active and
/// `placement == EoToolPlacement::DockedLeft`.
pub(crate) fn show_eo_tools_docked(
    ui: &mut egui::Ui,
    mut inputs: EoToolsInputs<'_>,
) -> Option<(EoToolsFrameOutput, egui::Rect)> {
    if !inputs.state.is_open() || inputs.state.placement != EoToolPlacement::DockedLeft {
        return None;
    }
    let mut out = EoToolsFrameOutput {
        close_requested: false,
        eo_actions: Vec::new(),
        layer_actions: Vec::new(),
        stac_actions: Vec::new(),
    };
    let resp = egui::Panel::left("eo_tools_dock")
        .resizable(true)
        .default_size(340.0)
        .size_range(260.0..=440.0)
        .show(ui, |ui| {
            show_eo_tools_body(ui, &mut inputs, &mut out);
        });
    if out.close_requested {
        inputs.state.close();
    }
    Some((out, resp.response.rect))
}

/// Render optional EO Tools as a **floating resizable window** when active and
/// `placement == EoToolPlacement::Floating`.
pub(crate) fn show_eo_tools_floating(
    ctx: &egui::Context,
    mut inputs: EoToolsInputs<'_>,
) -> Option<(EoToolsFrameOutput, egui::Rect)> {
    let tool = inputs.state.active_tool?;
    if inputs.state.placement != EoToolPlacement::Floating {
        return None;
    }
    let mut out = EoToolsFrameOutput {
        close_requested: false,
        eo_actions: Vec::new(),
        layer_actions: Vec::new(),
        stac_actions: Vec::new(),
    };
    let mut window_open = true;
    let title = format!("EO Tools · {}", tool.label());
    let resp = egui::Window::new(title)
        .id(egui::Id::unique("eo_tools_floating_window"))
        .open(&mut window_open)
        .collapsible(false)
        .resizable(true)
        .default_size([380.0, 500.0])
        .min_width(300.0)
        .min_height(260.0)
        .show(ctx, |ui| {
            show_eo_tools_body(ui, &mut inputs, &mut out);
        });
    if !window_open || out.close_requested {
        out.close_requested = true;
        inputs.state.close();
    }
    resp.map(|r| (out, r.response.rect))
}

#[cfg(test)]
#[path = "eo_tools_tests.rs"]
mod tests;
