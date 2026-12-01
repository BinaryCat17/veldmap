//! Left **Lenses & Sources Sidebar** replacing the raw `Layers | Cloud / STAC`
//! protocol tabs.
//!
//! Surfaces:
//! - Curated starter Sites + user-pinned Sites switcher & *Pin as Site*
//! - Active [`DomainPack`] workspace selector (`Explore` / `Agronomy` / `Forestry` / `Cadastral`)
//! - Domain-localized 1-click Lens radio list (with direct `"CHM (DSM − DEM) → Open Builder…"`
//!   handoff into dockable EO Tools and sensor role filtering)
//! - Independent toggleable Terrain Drape modifier (`Hillshade` / `Slope` / `Aspect`)
//! - Source & Overlay checkboxes with inline `▸ Contrast & Scale` & `▸ Raw Bands / QA / CRS`
//! - Quick launchers for optional dockable EO Tools (`STAC Catalog Browser`,
//!   `Custom BandExpr / CHM Builder`, `Raw Layer Stack`).
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

mod lens_filter;
mod sources;

use eframe::egui;
use veldmap_core::domain::{DomainPack, builtin_domain_packs_ref};

use crate::basemap::XyzOverlaySummary;
use crate::layers::{
    CatalogMosaicEdit, CatalogMosaicLens, LayerId, LayerSummary, LayerSummaryKind,
    LocalBandRoleOverride, LocalLensSpec, OverlayEdit, ReliefEdit,
};
use crate::storage::sites::{SavedSite, builtin_starter_sites};
use crate::terrain::ReliefMode;
use crate::vectors::VectorLayerSummary;

use super::eo_tools::EoToolKind;
use super::layers::style_controls::show_relief_controls_with;
use super::layers::{
    LayerUiAction, LayersPanelState, UnavailableLayerNotice, show_open_prompt,
    show_unavailable_session_banner,
};
use super::widgets::{show_opacity_slider, submitted_with_enter};
use super::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};

use lens_filter::{LensTarget, catalog_lens_for_recipe_id, resolve_domain_lenses};

/// Transient UI state for the left Lenses & Sources sidebar.
#[derive(Clone, Debug, Default)]
pub(crate) struct SidebarState {
    pub(crate) pin_site_open: bool,
    pub(crate) pin_site_name: String,
    pub(crate) advanced_open: bool,
}

/// Domain/Site/Lens/Terrain-Drape/EO-Tool user intents emitted by
/// [`show_sidebar_panel`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SidebarAction {
    Workspace(WorkspaceCommand),
    SelectDomainPack(String),
    ActivateSavedSite(String),
    PinCurrentAsSite(String),
    DeleteSavedSite(String),
    OpenCatalogMosaicWithLens(CatalogMosaicLens),
    OpenBandMathBuilderForRecipe(String),
    OpenEoTool(EoToolKind),
    SetLocalLens {
        id: LayerId,
        spec: Option<Box<LocalLensSpec>>,
    },
    SetLocalBandRoleOverride {
        id: LayerId,
        override_entry: LocalBandRoleOverride,
    },
    SetTerrainDrapeEnabled(bool),
    EditTerrainDrape(ReliefEdit),
    SetTerrainDrapeOpacity {
        opacity: f32,
        commit: bool,
    },
    RetryTerrainDrapeFailed,
}

/// Combined frame output emitted by [`show_sidebar_panel`].
pub(crate) struct SidebarFrameOutput {
    pub(crate) close_requested: bool,
    pub(crate) sidebar_actions: Vec<SidebarAction>,
    pub(crate) layer_actions: Vec<LayerUiAction>,
}

/// Borrowed inputs for rendering [`show_sidebar_panel`].
pub(crate) struct SidebarInputs<'a> {
    pub(crate) active_domain_pack: &'a DomainPack,
    pub(crate) saved_sites: &'a [SavedSite],
    pub(crate) offline_mode: bool,
    pub(crate) active_eo_tool: Option<EoToolKind>,
    pub(crate) layer_summaries: &'a [LayerSummary],
    pub(crate) vector_summaries: &'a [VectorLayerSummary],
    pub(crate) xyz_overlays: &'a [XyzOverlaySummary],
    pub(crate) xyz_profile_names: &'a [String],
    pub(crate) unavailable_notices: &'a [UnavailableLayerNotice],
    pub(crate) layers_state: &'a mut LayersPanelState,
    pub(crate) state: &'a mut SidebarState,
}

fn show_site_and_domain_section(
    ui: &mut egui::Ui,
    active_domain_pack: &DomainPack,
    saved_sites: &[SavedSite],
    offline_mode: bool,
    state: &mut SidebarState,
    sidebar_actions: &mut Vec<SidebarAction>,
) {
    ui.horizontal(|ui| {
        ui.strong("Site");
        egui::ComboBox::from_id_salt("sidebar_site_switcher")
            .selected_text(egui::RichText::new("Switch Site…").small())
            .width((ui.available_width() - 96.0).clamp(96.0, 170.0))
            .show_ui(ui, |ui| {
                ui.label(egui::RichText::new("Curated Starter Sites").small().strong());
                for site in builtin_starter_sites() {
                    let mut tip = site.description.clone().unwrap_or_default();
                    if offline_mode && site.has_remote_sources() {
                        if !tip.is_empty() {
                            tip.push('\n');
                        }
                        tip.push_str(
                            "Offline Mode active: remote imagery/DEM require cached tiles or going online.",
                        );
                    }
                    let resp = ui.button(&site.name);
                    let resp = if tip.is_empty() {
                        resp
                    } else {
                        resp.on_hover_text(tip)
                    };
                    if resp.clicked() {
                        sidebar_actions.push(SidebarAction::Workspace(
                            WorkspaceCommand::ActivateStarterSite(site.id),
                        ));
                        ui.close();
                    }
                }
                if !saved_sites.is_empty() {
                    ui.separator();
                    ui.label(egui::RichText::new("Pinned Sites").small().strong());
                    for site in saved_sites {
                        ui.horizontal(|ui| {
                            if ui.button(&site.name).clicked() {
                                sidebar_actions
                                    .push(SidebarAction::ActivateSavedSite(site.id.clone()));
                                ui.close();
                            }
                            if ui
                                .small_button("×")
                                .on_hover_text("Delete pinned site")
                                .clicked()
                            {
                                sidebar_actions
                                    .push(SidebarAction::DeleteSavedSite(site.id.clone()));
                            }
                        });
                    }
                }
            });

        if ui
            .selectable_label(state.pin_site_open, egui::RichText::new("Pin as Site").small())
            .on_hover_text("Save current camera, Domain Pack, sources, Lens, and SceneClock as a Site")
            .clicked()
        {
            state.pin_site_open = !state.pin_site_open;
        }
    });

    if state.pin_site_open {
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut state.pin_site_name)
                    .desired_width((ui.available_width() - 56.0).max(110.0))
                    .hint_text("Site name (optional)"),
            );
            let enter = submitted_with_enter(ui, &resp);
            if ui.small_button("Pin").clicked() || enter {
                let name = state.pin_site_name.trim().to_owned();
                sidebar_actions.push(SidebarAction::PinCurrentAsSite(name));
                state.pin_site_name.clear();
                state.pin_site_open = false;
            }
        });
    }

    // Domain Pack selector pills (`Explore` | `Agronomy` | `Forestry` | `Cadastral`).
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for pack in builtin_domain_packs_ref() {
            let active = pack.id.eq_ignore_ascii_case(&active_domain_pack.id);
            if ui
                .selectable_label(active, egui::RichText::new(&pack.name).small())
                .on_hover_text(&pack.description)
                .clicked()
                && !active
            {
                sidebar_actions.push(SidebarAction::SelectDomainPack(pack.id.clone()));
            }
        }
    });
}

fn show_lenses_section(
    ui: &mut egui::Ui,
    domain_pack: &DomainPack,
    layers: &[LayerSummary],
    layer_actions: &mut Vec<LayerUiAction>,
    sidebar_actions: &mut Vec<SidebarAction>,
) {
    let group = resolve_domain_lenses(domain_pack, layers);
    ui.horizontal(|ui| {
        ui.strong("Lenses");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(
                egui::Label::new(egui::RichText::new(&group.target_label).small().weak())
                    .truncate(),
            );
        });
    });

    if group.show_raw_reset
        && let LensTarget::LocalRaster(layer_id) = group.target
    {
        let resp = ui
            .radio(group.raw_reset_active, "Raw / Native Bands")
            .on_hover_text("Revert local multispectral lens back to raw/native display bands");
        if resp.clicked() && !group.raw_reset_active {
            sidebar_actions.push(SidebarAction::SetLocalLens {
                id: layer_id,
                spec: None,
            });
        }
    }

    // Grab existing local role overrides if targeting a local raster so
    // switching local recipes preserves user `▸ Raw Bands` role mappings.
    let existing_local_overrides = match group.target {
        LensTarget::LocalRaster(id) => layers
            .iter()
            .find(|l| l.id == id)
            .and_then(|l| match &l.kind {
                LayerSummaryKind::SingleRaster(s) => Some(s.local_lens.role_overrides.clone()),
                _ => None,
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    };

    for opt in &group.options {
        if opt.builder_handoff {
            let btn_label = if opt.recipe_id.eq_ignore_ascii_case("chm") {
                "CHM (DSM − DEM) → Open Builder…".to_owned()
            } else {
                format!("{} → Open Builder…", opt.short_label)
            };
            if ui
                .add(egui::Button::new(egui::RichText::new(btn_label).small()))
                .on_hover_text(&opt.description)
                .clicked()
            {
                sidebar_actions.push(SidebarAction::OpenBandMathBuilderForRecipe(
                    opt.recipe_id.clone(),
                ));
            }
            continue;
        }
        let mut resp = ui.add_enabled(opt.enabled, egui::RadioButton::new(opt.active, &opt.label));
        if let Some(reason) = opt.disabled_reason.as_deref() {
            resp = resp.on_disabled_hover_text(reason);
        }
        resp = resp.on_hover_text(&opt.description);
        if opt.enabled && resp.clicked() && !opt.active {
            match &opt.target {
                LensTarget::CatalogMosaic(id) => {
                    let lens = catalog_lens_for_recipe_id(&opt.recipe_id);
                    layer_actions.push(LayerUiAction::edit_raster(
                        *id,
                        OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetLens(lens)),
                    ));
                }
                LensTarget::OpenCatalogMosaic => {
                    let lens = catalog_lens_for_recipe_id(&opt.recipe_id);
                    sidebar_actions.push(SidebarAction::OpenCatalogMosaicWithLens(lens));
                }
                LensTarget::LocalRaster(id) => {
                    let mut spec = LocalLensSpec::for_recipe(&opt.recipe_id);
                    spec.role_overrides = existing_local_overrides.clone();
                    sidebar_actions.push(SidebarAction::SetLocalLens {
                        id: *id,
                        spec: Some(Box::new(spec)),
                    });
                }
            }
        }
    }
}

fn show_terrain_drape_section(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    layer_actions: &mut Vec<LayerUiAction>,
    sidebar_actions: &mut Vec<SidebarAction>,
) {
    let drape_layer = layers.iter().rev().find(|l| {
        matches!(
            &l.kind,
            LayerSummaryKind::DemMosaic(dm) if dm.terrain_drape
        )
    });
    let drape_enabled = drape_layer.is_some_and(|l| l.visible);

    ui.horizontal(|ui| {
        let mut enabled = drape_enabled;
        if ui
            .checkbox(
                &mut enabled,
                egui::RichText::new("Terrain Drape (COP-DEM 30 m)").strong(),
            )
            .on_hover_text(
                "Independent analytical terrain relief draped above any active Lens (Hillshade Multiply / Slope / Aspect)",
            )
            .changed()
        {
            sidebar_actions.push(SidebarAction::SetTerrainDrapeEnabled(enabled));
        }
    });

    if let Some(layer) = drape_layer
        && layer.visible
        && let LayerSummaryKind::DemMosaic(dm) = &layer.kind
    {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for mode in ReliefMode::ALL {
                let active = dm.relief.mode == mode;
                if ui
                    .selectable_label(active, egui::RichText::new(mode.label()).small())
                    .clicked()
                    && !active
                {
                    sidebar_actions.push(SidebarAction::EditTerrainDrape(ReliefEdit::Mode(mode)));
                }
            }
        });

        if let Some((opacity, commit)) =
            show_opacity_slider(ui, ("terrain_drape_opacity", layer.id), layer.opacity)
        {
            sidebar_actions.push(SidebarAction::SetTerrainDrapeOpacity { opacity, commit });
        }

        if dm.too_coarse {
            ui.colored_label(
                WARN_TEXT_COLOR,
                egui::RichText::new("Zoom in to load 30 m COP-DEM tiles").small(),
            );
        } else {
            let mut parts = vec![format!(
                "{} visible · {}/{} open",
                dm.visible_geocells, dm.open_geocells, dm.max_open_geocells
            )];
            if dm.loading_geocells > 0 {
                parts.push(format!("{} loading", dm.loading_geocells));
            }
            ui.weak(egui::RichText::new(parts.join(" · ")).small());
        }

        if dm.failed_geocells > 0 {
            ui.horizontal(|ui| {
                ui.colored_label(
                    ERROR_TEXT_COLOR,
                    egui::RichText::new(format!("{} geocell(s) failed", dm.failed_geocells))
                        .small(),
                );
                if ui.small_button("Retry").clicked() {
                    sidebar_actions.push(SidebarAction::RetryTerrainDrapeFailed);
                }
            });
        }

        egui::CollapsingHeader::new(egui::RichText::new("Relief Settings").small())
            .id_salt(("terrain_drape_relief", layer.id))
            .default_open(false)
            .show(ui, |ui| {
                show_relief_controls_with(ui, layer.id, &dm.relief, layer_actions, |e| {
                    OverlayEdit::DemMosaic(crate::layers::DemMosaicEdit::Relief(e))
                });
            });
    }
}

fn show_advanced_eo_tools_section(
    ui: &mut egui::Ui,
    active_eo_tool: Option<EoToolKind>,
    layers_state: &mut LayersPanelState,
    state: &mut SidebarState,
    sidebar_actions: &mut Vec<SidebarAction>,
    layer_actions: &mut Vec<LayerUiAction>,
) {
    let header_label = if state.advanced_open {
        "▾ EO Tools & Power Actions"
    } else {
        "▸ EO Tools & Power Actions"
    };
    if ui
        .selectable_label(
            state.advanced_open,
            egui::RichText::new(header_label).strong(),
        )
        .on_hover_text(
            "Open optional dockable EO Tools (STAC Catalog Browser, Custom BandExpr / CHM Builder, Raw Layer Stack) without switching modes",
        )
        .clicked()
    {
        state.advanced_open = !state.advanced_open;
    }

    if !state.advanced_open {
        return;
    }

    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        if ui
            .selectable_label(
                active_eo_tool == Some(EoToolKind::StacBrowser),
                egui::RichText::new("STAC Catalog Browser…").small(),
            )
            .on_hover_text(
                "Open dockable STAC Catalog Browser (Earth Search / Custom STAC COG streaming)",
            )
            .clicked()
        {
            sidebar_actions.push(SidebarAction::OpenEoTool(EoToolKind::StacBrowser));
        }
        if ui
            .selectable_label(
                active_eo_tool == Some(EoToolKind::BandMathBuilder),
                egui::RichText::new("BandExpr Builder…").small(),
            )
            .on_hover_text(
                "Open dockable Custom BandExpr / CHM (DSM − DEM) / RGB Composite Builder",
            )
            .clicked()
        {
            sidebar_actions.push(SidebarAction::OpenEoTool(EoToolKind::BandMathBuilder));
        }
        if ui
            .selectable_label(
                active_eo_tool == Some(EoToolKind::RawLayerStack),
                egui::RichText::new("Raw Layer Stack…").small(),
            )
            .on_hover_text(
                "Open dockable Raw Layer Stack with z-order arrows, NodataOverride, and CRS Override",
            )
            .clicked()
        {
            sidebar_actions.push(SidebarAction::OpenEoTool(EoToolKind::RawLayerStack));
        }
        if ui
            .small_button("Folder Timeline…")
            .on_hover_text("Open a local folder of dated rasters as a Timeline")
            .clicked()
        {
            layer_actions.push(LayerUiAction::OpenTimelineFolderDialog);
        }
        if ui
            .small_button("Open by Path…")
            .on_hover_text("Type a local file path directly")
            .clicked()
        {
            layers_state.toggle_open_prompt();
        }
    });

    if layers_state.open_prompt_visible() {
        ui.add_space(4.0);
        show_open_prompt(ui, layers_state, layer_actions);
    }
}

/// Render the collapsible left **Lenses & Sources Sidebar** and return
/// action-only intents alongside its settled panel bounding rect.
pub(crate) fn show_sidebar_panel(
    ui: &mut egui::Ui,
    inputs: SidebarInputs<'_>,
) -> (SidebarFrameOutput, egui::Rect) {
    let mut close_requested = false;
    let mut sidebar_actions = Vec::new();
    let mut layer_actions = Vec::new();

    let panel_resp = egui::Panel::left("lenses_sources_sidebar")
        .resizable(true)
        .default_size(310.0)
        .min_size(240.0)
        .max_size(480.0)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Lenses & Sources");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("×")
                        .on_hover_text("Hide Lenses & Sources sidebar")
                        .clicked()
                    {
                        close_requested = true;
                    }
                });
            });
            ui.separator();

            egui::ScrollArea::vertical()
                .id_salt("lenses_sources_sidebar_scroll")
                .show(ui, |ui| {
                    show_site_and_domain_section(
                        ui,
                        inputs.active_domain_pack,
                        inputs.saved_sites,
                        inputs.offline_mode,
                        inputs.state,
                        &mut sidebar_actions,
                    );
                    ui.separator();

                    show_lenses_section(
                        ui,
                        inputs.active_domain_pack,
                        inputs.layer_summaries,
                        &mut layer_actions,
                        &mut sidebar_actions,
                    );
                    ui.separator();

                    show_terrain_drape_section(
                        ui,
                        inputs.layer_summaries,
                        &mut layer_actions,
                        &mut sidebar_actions,
                    );
                    ui.separator();

                    if let Some(err) = inputs.layers_state.error().map(str::to_owned) {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(ERROR_TEXT_COLOR, &err);
                        });
                        ui.horizontal(|ui| {
                            if let Some(path) = inputs.layers_state.failed_unbound_path().cloned()
                                && ui.small_button("Assign CRS…").clicked()
                            {
                                layer_actions
                                    .push(LayerUiAction::OpenCrsPickerForPendingPath(path));
                            }
                            if ui.small_button("Dismiss").clicked() {
                                inputs.layers_state.clear_error();
                            }
                        });
                        ui.separator();
                    }

                    show_unavailable_session_banner(
                        ui,
                        inputs.unavailable_notices,
                        &mut layer_actions,
                    );

                    sources::show_sources_section(
                        ui,
                        inputs.layer_summaries,
                        inputs.vector_summaries,
                        inputs.xyz_overlays,
                        inputs.xyz_profile_names,
                        &mut layer_actions,
                        &mut sidebar_actions,
                    );

                    ui.separator();
                    show_advanced_eo_tools_section(
                        ui,
                        inputs.active_eo_tool,
                        inputs.layers_state,
                        inputs.state,
                        &mut sidebar_actions,
                        &mut layer_actions,
                    );
                });
        });

    (
        SidebarFrameOutput {
            close_requested,
            sidebar_actions,
            layer_actions,
        },
        panel_resp.response.rect,
    )
}

#[cfg(test)]
#[path = "sidebar_tests.rs"]
mod tests;
