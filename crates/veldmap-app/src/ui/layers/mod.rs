//! Unified Left Floating **`Layers`** card (`276 pt` wide, `10 pt` margins,
//! `Order::Background` + `.interactable(true)`, open by default on cold start).
//!
//! Structure:
//! - Header (`egui::Sides::new().shrink_left()`): `Layers` + prominent `+ Add ▾` + `×`
//! - Optional Open-by-Path prompt, error banner, and missing-session-layer reload banner
//! - Bounded inner `ScrollArea::vertical()` holding the calm empty state OR active layer stack
//!   (`Raster`, `Vector`, `Custom Tile Overlays`)
//! - Pinned compact `MAP BASE` footer (Basemap dropdown + Graticule toggle) that never overflows.
//!
//! Strictly presentation-only (`ui_forbidden`-compliant).

mod add_menu;
pub(in crate::ui) mod band_math_card;
mod card;
pub(in crate::ui) mod catalog_mosaic;
mod histogram;
pub(in crate::ui) mod style_controls;
pub(in crate::ui) mod timeline_card;
pub(in crate::ui) mod timeline_compare;
pub(in crate::ui) mod vector_style;

use std::path::PathBuf;

use eframe::egui;
use veldmap_core::geo::FootprintBounds;
use veldmap_core::tile::TileStreamSpec;

use crate::basemap::{XyzOverlayEdit, XyzOverlayId, XyzOverlaySummary};
use crate::layers::{
    LayerId, LayerSummary, LocalBandMathSpec, LocalBandRoleOverride, LocalLensSpec, OverlayEdit,
};
use crate::storage::settings::BasemapSelection;
use crate::ui::icons::IconKind;
use crate::ui::shell::{SHELL_MARGIN_PT, TOP_CHROME_OFFSET_PT, floating_left_panel_width};
use crate::ui::theme;
use crate::ui::tools::DataToolKind;
use crate::ui::widgets::{
    elevated_card_frame, floating_card_frame, icon_button_sized, primary_button, section_header,
    submitted_with_enter,
};
use crate::ui::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};
use crate::vectors::{VectorEdit, VectorFormatKind, VectorLayerId, VectorLayerSummary};

use add_menu::show_add_layer_menu;
use card::{show_raster_card, show_vector_card, show_xyz_overlay_card};

const PINNED_FOOTER_RESERVE_PT: f32 = 82.0;

/// Immutable summary of a layer from the previous `session.json` that could not
/// be reopened at startup (kept in `session.json` until reopened or explicitly
/// forgotten so custom CRS overrides and stretch styles are never lost).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnavailableLayerNotice {
    pub(crate) name: String,
    pub(crate) detail: String,
    pub(crate) kind_tag: &'static str,
    pub(crate) error: String,
}

/// Session persistence policy for an infallible [`OverlayEdit`] or [`VectorEdit`]
/// emitted from UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditPersist {
    /// Persist `session.json` whenever the edit actually changed layer state.
    OnChange,
    /// Persist `session.json` only on explicit commit (e.g. slider/histogram
    /// drag end, where the final frame may have `changed == false`).
    OnCommit(bool),
}

/// User intent emitted by the unified Left Floating `Layers` card and applied
/// by `VeldmapApp`.
#[derive(Clone, Debug)]
pub(crate) enum LayerUiAction {
    Workspace(WorkspaceCommand),
    OpenDataTool(DataToolKind),
    AddLiveSentinel2,
    SelectBasemap(BasemapSelection),
    ConfigureCustomXyz,
    SetGraticule(bool),
    OpenTimelineFolderDialog,
    OpenPathOrUrl(String),
    RetryUnavailableSessionLayers,
    HideUnavailableSessionNotice,
    ForgetUnavailableSessionLayers,
    EditRaster {
        id: LayerId,
        edit: OverlayEdit,
        persist: EditPersist,
    },
    SetStream(LayerId, TileStreamSpec),
    SetLocalLens {
        id: LayerId,
        spec: Option<Box<LocalLensSpec>>,
    },
    SetLocalBandRoleOverride {
        id: LayerId,
        override_entry: LocalBandRoleOverride,
    },
    OpenCrsPicker(LayerId, String),
    OpenCrsPickerForPendingPath(PathBuf),
    ZoomToExtent(FootprintBounds),
    /// Smoothly fly down to streaming altitude for a `too_coarse` global mosaic layer.
    ZoomInToLayer(LayerId),
    ReloadBypassCache(LayerId),
    EditVector {
        id: VectorLayerId,
        edit: VectorEdit,
        persist: EditPersist,
    },
    EditVectorLayer(VectorLayerId),
    OpenVectorTable(VectorLayerId),
    SaveVectorLayer {
        id: VectorLayerId,
        format: VectorFormatKind,
    },
    CreateBandMath(LocalBandMathSpec),
    EditXyzOverlay {
        id: XyzOverlayId,
        edit: XyzOverlayEdit,
        persist: EditPersist,
    },
    AddXyzOverlayFromProfile(String),
}

impl LayerUiAction {
    pub(in crate::ui) fn edit_raster(id: LayerId, edit: OverlayEdit) -> Self {
        Self::EditRaster {
            id,
            edit,
            persist: EditPersist::OnChange,
        }
    }

    pub(in crate::ui) fn edit_raster_drag(id: LayerId, edit: OverlayEdit, commit: bool) -> Self {
        Self::EditRaster {
            id,
            edit,
            persist: EditPersist::OnCommit(commit),
        }
    }

    pub(in crate::ui) fn edit_vector(id: VectorLayerId, edit: VectorEdit) -> Self {
        Self::EditVector {
            id,
            edit,
            persist: EditPersist::OnChange,
        }
    }

    pub(in crate::ui) fn edit_vector_drag(
        id: VectorLayerId,
        edit: VectorEdit,
        commit: bool,
    ) -> Self {
        Self::EditVector {
            id,
            edit,
            persist: EditPersist::OnCommit(commit),
        }
    }
}

/// Transient UI state for the unified Left Floating `Layers` card.
#[derive(Clone, Debug, Default)]
pub(crate) struct LayersPanelState {
    open_prompt_visible: bool,
    focus_path_input: bool,
    path_input: String,
    error: Option<String>,
    failed_unbound_path: Option<PathBuf>,
}

impl LayersPanelState {
    pub(crate) fn on_layer_opened(&mut self) {
        self.path_input.clear();
        self.open_prompt_visible = false;
        self.failed_unbound_path = None;
    }

    pub(crate) fn show_open_prompt(&mut self) {
        self.open_prompt_visible = true;
        self.focus_path_input = true;
        self.error = None;
    }

    pub(crate) fn push_error(&mut self, msg: String) {
        match &mut self.error {
            Some(existing) if !existing.is_empty() => {
                existing.push('\n');
                existing.push_str(&msg);
            }
            slot => *slot = Some(msg),
        }
    }

    pub(crate) fn note_failed_path(&mut self, path: PathBuf, msg: String, can_assign_crs: bool) {
        if can_assign_crs {
            self.failed_unbound_path = Some(path);
        }
        self.push_error(msg);
    }

    pub(crate) fn clear_error(&mut self) {
        self.error = None;
        self.failed_unbound_path = None;
    }
}

/// Read-only inputs rendered by [`show_layers_floating`].
pub(crate) struct LayersPanelInputs<'a> {
    pub(crate) active_basemap: BasemapSelection,
    pub(crate) custom_xyz_configured: bool,
    pub(crate) show_graticule: bool,
    pub(crate) layer_summaries: &'a [LayerSummary],
    pub(crate) vector_summaries: &'a [VectorLayerSummary],
    pub(crate) xyz_overlays: &'a [XyzOverlaySummary],
    pub(crate) xyz_profile_names: &'a [String],
    pub(crate) unavailable_notices: &'a [UnavailableLayerNotice],
    /// Layer ID currently showing a `[Zoom in]` CTA in the bottom Timeline so
    /// this panel suppresses `[Zoom in]` buttons on all `too_coarse` cards
    /// (enforcing at most one `[Zoom in]` CTA across Timeline + Layers).
    pub(crate) timeline_zoom_cta_layer: Option<LayerId>,
    pub(crate) state: &'a mut LayersPanelState,
}

/// Frame output emitted by [`show_layers_floating`].
pub(crate) struct LayersFrameOutput {
    pub(crate) close_requested: bool,
    pub(crate) actions: Vec<LayerUiAction>,
}

/// Count `(visible, total)` user layers matching the exact stack shown in the
/// unified `Layers` card (used to keep the Top Bar `[Layers (N)]` /
/// `[Layers (V/N)]` badge 100% honest even when all layers are hidden).
pub(crate) fn count_visible_and_total_layers(
    layers: &[LayerSummary],
    vectors: &[VectorLayerSummary],
    xyz_overlays: &[XyzOverlaySummary],
) -> (usize, usize) {
    let vis_rasters = layers.iter().filter(|l| l.visible).count();
    let vis_vectors = vectors.iter().filter(|v| v.visible).count();
    let vis_xyz = xyz_overlays.iter().filter(|x| x.visible).count();
    let total = layers.len() + vectors.len() + xyz_overlays.len();
    (vis_rasters + vis_vectors + vis_xyz, total)
}

fn show_open_path_prompt(
    ui: &mut egui::Ui,
    state: &mut LayersPanelState,
    actions: &mut Vec<LayerUiAction>,
) {
    elevated_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.label(
                    egui::RichText::new("Open URL or Path")
                        .small()
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
            },
            |ui| {
                if icon_button_sized(
                    ui,
                    IconKind::Close,
                    18.0,
                    false,
                    true,
                    "Hide URL / path prompt",
                )
                .clicked()
                {
                    state.open_prompt_visible = false;
                }
            },
        );
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut state.path_input)
                    .desired_width((ui.available_width() - 52.0).max(110.0))
                    .hint_text("https://…/image.tif or /path/to/file.tif"),
            );
            if state.focus_path_input {
                resp.request_focus();
                state.focus_path_input = false;
            }
            if resp.changed() {
                state.clear_error();
            }
            let enter = submitted_with_enter(ui, &resp);
            if ui.small_button("Load").clicked() || enter {
                let trimmed = state.path_input.trim().trim_matches(['"', '\'']);
                if !trimmed.is_empty() {
                    actions.push(LayerUiAction::OpenPathOrUrl(trimmed.to_owned()));
                }
            }
        });
    });
    ui.add_space(4.0);
}

fn show_unavailable_session_banner(
    ui: &mut egui::Ui,
    unavailable: &[UnavailableLayerNotice],
    actions: &mut Vec<LayerUiAction>,
) {
    if unavailable.is_empty() {
        return;
    }
    let count = unavailable.len();
    let noun = if count == 1 { "layer" } else { "layers" };
    elevated_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.colored_label(
            WARN_TEXT_COLOR,
            egui::RichText::new(format!("{count} saved {noun} unavailable"))
                .small()
                .strong(),
        );
        for item in unavailable.iter().take(4) {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!("• [{}] {}", item.kind_tag, item.name)).small(),
                )
                .truncate(),
            )
            .on_hover_text(format!("{}\n{}", item.detail, item.error));
        }
        if count > 4 {
            ui.label(
                egui::RichText::new(format!("… and {} more", count - 4))
                    .small()
                    .color(theme::TEXT_MUTED),
            );
        }
        ui.horizontal(|ui| {
            if ui
                .small_button("Retry")
                .on_hover_text("Retry opening unavailable layers from the saved session")
                .clicked()
            {
                actions.push(LayerUiAction::RetryUnavailableSessionLayers);
            }
            if ui
                .small_button("Hide")
                .on_hover_text("Hide this notice for now (keeps layers saved in session)")
                .clicked()
            {
                actions.push(LayerUiAction::HideUnavailableSessionNotice);
            }
            if ui
                .small_button("Forget")
                .on_hover_text("Remove unavailable layers from saved session state")
                .clicked()
            {
                actions.push(LayerUiAction::ForgetUnavailableSessionLayers);
            }
        });
    });
    ui.add_space(4.0);
}

fn show_empty_layers_state(
    ui: &mut egui::Ui,
    active_basemap: BasemapSelection,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new("No layers loaded")
            .strong()
            .color(theme::TEXT_PRIMARY),
    );
    ui.label(
        egui::RichText::new(
            "Drop GeoTIFF, GeoPackage, Shapefile, or GeoJSON files onto the globe, or add a live global layer below.",
        )
        .small()
        .color(theme::TEXT_MUTED),
    );
    ui.add_space(8.0);

    let full_w = ui.available_width();
    if ui
        .add_sized([full_w, 28.0], |ui: &mut egui::Ui| {
            primary_button(ui, "Open Local File…")
        })
        .clicked()
    {
        actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenFileDialog));
    }
    ui.add_space(4.0);
    if ui
        .add_sized(
            [full_w, 26.0],
            egui::Button::new("Add Live Sentinel-2 (10 m)"),
        )
        .on_hover_text("Stream seamless 10 m Sentinel-2 L2A imagery (True Color, NDVI, NDWI, NBR)")
        .clicked()
    {
        actions.push(LayerUiAction::AddLiveSentinel2);
    }
    ui.add_space(4.0);
    if ui
        .add_sized(
            [full_w, 26.0],
            egui::Button::new("Add Global Terrain (COP-DEM 30 m)"),
        )
        .on_hover_text(
            "Add analyzable global 30 m COP-DEM GLO-30 elevation layer (Hillshade, Slope, Aspect, Zonal Slope)",
        )
        .clicked()
    {
        actions.push(LayerUiAction::Workspace(
            WorkspaceCommand::AttachCopDemGlo30,
        ));
    }

    // Compact 1-click Map Base preset strip for cold-start onboarding.
    ui.add_space(10.0);
    elevated_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        section_header(ui, "Map Base");
        ui.add_space(3.0);
        let btn_w = ui.available_width();
        for (selection, label) in [
            (BasemapSelection::BundledBlueMarble, "Offline Blue Marble"),
            (BasemapSelection::NasaGibsBlueMarble, "NASA Relief"),
            (
                BasemapSelection::EoxSentinel2Cloudless,
                "EOX Satellite (Non-Comm.)",
            ),
        ] {
            let active = active_basemap == selection;
            let fill = if active {
                theme::ACCENT_FILL_SUBTLE
            } else {
                theme::CONTROL_WEAK_FILL
            };
            let stroke = if active {
                egui::Stroke::new(1.0, theme::ACTIVE_BORDER)
            } else {
                egui::Stroke::new(1.0, theme::HAIRLINE_BORDER)
            };
            let text_color = if active {
                egui::Color32::WHITE
            } else {
                theme::TEXT_PRIMARY
            };
            let btn = egui::Button::new(egui::RichText::new(label).small().color(text_color))
                .fill(fill)
                .stroke(stroke)
                .corner_radius(theme::RADIUS_CONTROL);
            if ui
                .add_sized([btn_w, 22.0], btn)
                .on_hover_text(selection.tooltip())
                .clicked()
                && !active
            {
                actions.push(LayerUiAction::SelectBasemap(selection));
            }
        }
    });
}

fn show_pinned_map_base_footer(
    ui: &mut egui::Ui,
    inputs: &LayersPanelInputs<'_>,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.separator();
    section_header(ui, "MAP BASE");
    ui.add_space(2.0);

    // Compact active Basemap switcher row using the single unified BasemapSelection::label table.
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.label(
                egui::RichText::new("Basemap")
                    .small()
                    .color(theme::TEXT_MUTED),
            );
        },
        |ui| {
            ui.set_max_width(184.0);
            let label = format!("{} ▾", inputs.active_basemap.short_label());
            let resp = ui.menu_button(egui::RichText::new(label).small(), |ui| {
                for option in BasemapSelection::ALL {
                    let active = option == inputs.active_basemap;
                    if ui
                        .selectable_label(active, option.label())
                        .on_hover_text(option.tooltip())
                        .clicked()
                        && !active
                    {
                        if option == BasemapSelection::CustomXyz && !inputs.custom_xyz_configured {
                            actions.push(LayerUiAction::ConfigureCustomXyz);
                        } else {
                            actions.push(LayerUiAction::SelectBasemap(option));
                        }
                        ui.close();
                    }
                }
            });
            resp.response.on_hover_text(inputs.active_basemap.tooltip());
        },
    );

    // Graticule grid toggle (takes the slot freed by removing the redundant terrain relief checkbox).
    let mut show_graticule = inputs.show_graticule;
    if ui
        .checkbox(
            &mut show_graticule,
            egui::RichText::new("Graticule").small(),
        )
        .on_hover_text("Toggle latitude / longitude graticule grid lines on the globe")
        .changed()
    {
        actions.push(LayerUiAction::SetGraticule(show_graticule));
    }
}

fn show_layers_inner(ui: &mut egui::Ui, inputs: LayersPanelInputs<'_>) -> LayersFrameOutput {
    let mut close_requested = false;
    let mut actions = Vec::new();

    // 1. Header (`egui::Sides::new().shrink_left()`): Layers + `+ Add ▾` + `×`.
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.label(
                egui::RichText::new("Layers")
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
        },
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if icon_button_sized(ui, IconKind::Close, 22.0, false, true, "Hide Layers (L)")
                .clicked()
            {
                close_requested = true;
            }
            show_add_layer_menu(ui, inputs.xyz_profile_names, inputs.state, &mut actions);
        },
    );
    ui.separator();

    // 2. Bounded inner vertical ScrollArea so the pinned footer NEVER overflows!
    let scroll_max_h = (ui.available_height() - PINNED_FOOTER_RESERVE_PT).max(80.0);
    egui::ScrollArea::vertical()
        .id_salt("unified_layers_card_scroll")
        .max_height(scroll_max_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            if inputs.state.open_prompt_visible {
                show_open_path_prompt(ui, inputs.state, &mut actions);
            }

            if let Some(err) = inputs.state.error.clone() {
                elevated_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(&err).small());
                    ui.horizontal(|ui| {
                        if let Some(path) = inputs.state.failed_unbound_path.clone()
                            && ui.small_button("Assign CRS…").clicked()
                        {
                            actions.push(LayerUiAction::OpenCrsPickerForPendingPath(path));
                        }
                        if ui.small_button("Dismiss").clicked() {
                            inputs.state.clear_error();
                        }
                    });
                });
                ui.add_space(4.0);
            }

            show_unavailable_session_banner(ui, inputs.unavailable_notices, &mut actions);

            let total = inputs.layer_summaries.len()
                + inputs.vector_summaries.len()
                + inputs.xyz_overlays.len();

            if total == 0 {
                show_empty_layers_state(ui, inputs.active_basemap, &mut actions);
                return;
            }

            if !inputs.vector_summaries.is_empty() {
                section_header(ui, "VECTORS & AOIS");
                ui.add_space(2.0);
                for vec_layer in inputs.vector_summaries.iter().rev() {
                    show_vector_card(ui, vec_layer, &mut actions);
                }
            }

            if !inputs.layer_summaries.is_empty() {
                if !inputs.vector_summaries.is_empty() {
                    ui.add_space(2.0);
                }
                section_header(ui, "IMAGERY & TERRAIN");
                ui.add_space(2.0);
                let mut zoom_in_cta_shown = inputs.timeline_zoom_cta_layer.is_some();
                for (idx, layer) in inputs.layer_summaries.iter().enumerate().rev() {
                    let has_non_drape_above = inputs.layer_summaries[idx + 1..]
                        .iter()
                        .any(|above| !above.is_terrain_drape());
                    let is_visible_too_coarse_mosaic = layer.visible
                        && matches!(
                            &layer.kind,
                            crate::layers::LayerSummaryKind::CatalogMosaic(cm) if cm.too_coarse
                        )
                        || layer.visible
                            && matches!(
                                &layer.kind,
                                crate::layers::LayerSummaryKind::DemMosaic(dm) if dm.too_coarse
                            );
                    let suppress_zoom_in_cta = zoom_in_cta_shown || !layer.visible;
                    if is_visible_too_coarse_mosaic && !zoom_in_cta_shown {
                        zoom_in_cta_shown = true;
                    }
                    show_raster_card(
                        ui,
                        layer,
                        has_non_drape_above,
                        suppress_zoom_in_cta,
                        &mut actions,
                    );
                }
            }

            if !inputs.xyz_overlays.is_empty() {
                ui.add_space(2.0);
                section_header(ui, "MAP OVERLAYS");
                ui.add_space(2.0);
                let ov_len = inputs.xyz_overlays.len();
                for (idx, ov) in inputs.xyz_overlays.iter().enumerate().rev() {
                    show_xyz_overlay_card(ui, ov, idx, ov_len, &mut actions);
                }
            }
        });

    // 3. Pinned compact MAP BASE footer.
    show_pinned_map_base_footer(ui, &inputs, &mut actions);

    LayersFrameOutput {
        close_requested,
        actions,
    }
}

/// Render the unified Left Floating dark-glass **`Layers`** card (`276 pt` wide,
/// `10 pt` margins, `y = viewport.top() + 54 .. viewport.bottom() - 10`,
/// `Order::Background` + `.interactable(true)`).
pub(crate) fn show_layers_floating(
    ctx: &egui::Context,
    viewport_rect: egui::Rect,
    inputs: LayersPanelInputs<'_>,
) -> (LayersFrameOutput, egui::Rect) {
    let width = floating_left_panel_width(viewport_rect.width());
    let top_y = viewport_rect.top() + TOP_CHROME_OFFSET_PT;
    let height = (viewport_rect.bottom() - top_y - SHELL_MARGIN_PT).max(180.0);
    let pos = egui::pos2(viewport_rect.left() + SHELL_MARGIN_PT, top_y);

    let area_resp = egui::Area::new(egui::Id::unique("floating_left_layers_card"))
        .order(egui::Order::Background)
        .fixed_pos(pos)
        .constrain_to(viewport_rect)
        .interactable(true)
        .show(ctx, |ui| {
            let mut out_opt = None;
            let frame_resp = floating_card_frame()
                .show(ui, |ui| {
                    // `floating_card_frame()` adds 10 pt inner margin + 1 pt stroke per side (22 pt total).
                    let inner_w = (width - 22.0).max(200.0);
                    let inner_h = (height - 22.0).max(160.0);
                    ui.set_width(inner_w);
                    ui.set_min_size(egui::vec2(inner_w, inner_h));
                    ui.set_max_size(egui::vec2(inner_w, inner_h));
                    out_opt = Some(show_layers_inner(ui, inputs));
                })
                .response;
            let out = out_opt.unwrap_or(LayersFrameOutput {
                close_requested: false,
                actions: Vec::new(),
            });
            (out, frame_resp.rect)
        });
    area_resp.inner
}

#[cfg(test)]
#[path = "layers_tests.rs"]
mod tests;
