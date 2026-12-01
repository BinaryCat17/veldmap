//! `Layers` workbench tab for local and remote HTTP Range COG raster overlays
//! (GeoTIFF/BigTIFF/COG, PNG/JPEG + world files), multi-asset `BandMath`
//! builder & cards, multi-temporal `Timeline` cards, and read-only GeoJSON
//! vector overlays, with layer reordering, analytical track/stretch/palette
//! controls, CRS/radiometry metadata inspection, diagnostic banners, and
//! loading shimmer indicators.

pub(in crate::ui) mod band_math_builder;
pub(in crate::ui) mod band_math_card;
pub(in crate::ui) mod catalog_mosaic_card;
mod histogram;
mod raster_card;
pub(in crate::ui) mod style_controls;
pub(in crate::ui) mod timeline_card;
pub(in crate::ui) mod timeline_compare;
pub(in crate::ui) mod vector_card;

use std::path::PathBuf;

use eframe::egui;
use veldmap_core::geo::FootprintBounds;
use veldmap_core::tile::TileStreamSpec;

use crate::basemap::{XyzOverlayEdit, XyzOverlayId, XyzOverlaySummary};
use crate::layers::{LayerId, LayerSummary, LocalBandMathSpec, OverlayEdit};
use crate::vectors::{VectorEdit, VectorLayerId, VectorLayerSummary};

use super::settings::SettingsTab;
use super::widgets::{show_opacity_slider, submitted_with_enter};
use super::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};

use band_math_builder::{BandMathBuilderState, has_band_math_inputs, show_band_math_builder};
use raster_card::show_raster_card;
use vector_card::show_vector_card;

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

/// User intent emitted by the Layer List panel, applied by `VeldmapApp`.
#[derive(Clone, Debug)]
pub(crate) enum LayerUiAction {
    Workspace(WorkspaceCommand),
    OpenTimelineFolderDialog,
    OpenPath(PathBuf),
    RetryUnavailableSessionLayers,
    HideUnavailableSessionNotice,
    ForgetUnavailableSessionLayers,
    EditRaster {
        id: LayerId,
        edit: OverlayEdit,
        persist: EditPersist,
    },
    SetStream(LayerId, TileStreamSpec),
    OpenCrsPicker(LayerId, String),
    OpenCrsPickerForPendingPath(PathBuf),
    ZoomToExtent(FootprintBounds),
    ReloadBypassCache(LayerId),
    EditVector {
        id: VectorLayerId,
        edit: VectorEdit,
        persist: EditPersist,
    },
    EditVectorLayer(VectorLayerId),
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

/// Transient UI state for the Layer List tab and File Open input.
#[derive(Clone, Debug, Default)]
pub(crate) struct LayersPanelState {
    open_prompt_visible: bool,
    focus_path_input: bool,
    path_input: String,
    error: Option<String>,
    failed_unbound_path: Option<PathBuf>,
    band_math_builder: BandMathBuilderState,
}

impl LayersPanelState {
    pub(crate) fn on_layer_opened(&mut self) {
        self.path_input.clear();
        self.open_prompt_visible = false;
        self.failed_unbound_path = None;
    }

    pub(crate) fn on_band_math_created(&mut self) {
        self.clear_error();
        self.band_math_builder.on_created();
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

    pub(in crate::ui) fn open_prompt_visible(&self) -> bool {
        self.open_prompt_visible
    }

    pub(in crate::ui) fn toggle_open_prompt(&mut self) {
        self.open_prompt_visible = !self.open_prompt_visible;
        if self.open_prompt_visible {
            self.focus_path_input = true;
        }
    }

    pub(in crate::ui) fn band_math_builder(&self) -> &BandMathBuilderState {
        &self.band_math_builder
    }

    pub(in crate::ui) fn band_math_builder_mut(&mut self) -> &mut BandMathBuilderState {
        &mut self.band_math_builder
    }

    pub(crate) fn select_band_math_recipe(&mut self, recipe_id: &str) {
        self.band_math_builder.select_recipe(recipe_id);
    }

    pub(in crate::ui) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(in crate::ui) fn failed_unbound_path(&self) -> Option<&PathBuf> {
        self.failed_unbound_path.as_ref()
    }
}

fn show_panel_header(
    ui: &mut egui::Ui,
    layer_count: usize,
    has_raster_sources: bool,
    state: &mut LayersPanelState,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.horizontal(|ui| {
        ui.strong(format!("Loaded ({layer_count})"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("Path…")
                .on_hover_text("Type a local file path (fallback for minimal WMs)")
                .clicked()
            {
                state.open_prompt_visible = !state.open_prompt_visible;
                if state.open_prompt_visible {
                    state.focus_path_input = true;
                }
            }
            if ui
                .small_button("Folder…")
                .on_hover_text("Open a folder of dated rasters as a multi-temporal Timeline")
                .clicked()
            {
                actions.push(LayerUiAction::OpenTimelineFolderDialog);
            }
            if ui
                .small_button("Open…")
                .on_hover_text("Open raster or GeoJSON via native file dialog")
                .clicked()
            {
                actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenFileDialog));
            }
            if ui
                .small_button("+ AOI")
                .on_hover_text("Draw a polygon AOI on the globe using the Measure Area tool")
                .clicked()
            {
                actions.push(LayerUiAction::Workspace(WorkspaceCommand::DrawPolygonAoi));
            }
            if has_raster_sources
                && ui
                    .selectable_label(
                        state.band_math_builder.open,
                        egui::RichText::new("+ Math").small(),
                    )
                    .on_hover_text("Build a Band Math / RGB composite from loaded raster layers")
                    .clicked()
            {
                state.band_math_builder.open = !state.band_math_builder.open;
            }
        });
    });
    ui.separator();
}

pub(in crate::ui) fn show_open_prompt(
    ui: &mut egui::Ui,
    state: &mut LayersPanelState,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.label(
        egui::RichText::new(
            "Local GeoTIFF / world-file PNG or JPEG / GeoJSON path (or drag & drop):",
        )
        .small(),
    );
    ui.horizontal(|ui| {
        let resp = ui.add(
            egui::TextEdit::singleline(&mut state.path_input)
                .desired_width((ui.available_width() - 56.0).max(120.0))
                .hint_text("/path/to/orthophoto.tif"),
        );
        if state.focus_path_input {
            resp.request_focus();
            state.focus_path_input = false;
        }
        if resp.changed() {
            state.clear_error();
        }
        let enter = submitted_with_enter(ui, &resp);
        if ui.button("Load").clicked() || enter {
            let trimmed = state.path_input.trim().trim_matches(['"', '\'']);
            if !trimmed.is_empty() {
                actions.push(LayerUiAction::OpenPath(PathBuf::from(trimmed)));
            }
        }
    });
    ui.separator();
}

pub(in crate::ui) fn show_unavailable_session_banner(
    ui: &mut egui::Ui,
    unavailable: &[UnavailableLayerNotice],
    actions: &mut Vec<LayerUiAction>,
) {
    if unavailable.is_empty() {
        return;
    }
    let count = unavailable.len();
    let noun = if count == 1 { "layer" } else { "layers" };
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.colored_label(
            WARN_TEXT_COLOR,
            format!("{count} saved workspace {noun} unavailable"),
        );
        ui.small(
            egui::RichText::new("Preserved in session.json with style/CRS settings intact.").weak(),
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
            ui.small(egui::RichText::new(format!("… and {} more", count - 4)).weak());
        }
        ui.horizontal(|ui| {
            if ui
                .small_button("Retry")
                .on_hover_text("Retry opening unavailable layers from the saved workspace")
                .clicked()
            {
                actions.push(LayerUiAction::RetryUnavailableSessionLayers);
            }
            if ui
                .small_button("Hide")
                .on_hover_text("Hide this notice for now (keeps layers saved in session.json)")
                .clicked()
            {
                actions.push(LayerUiAction::HideUnavailableSessionNotice);
            }
            if ui
                .small_button("Forget")
                .on_hover_text("Remove unavailable layers from saved workspace state")
                .clicked()
            {
                actions.push(LayerUiAction::ForgetUnavailableSessionLayers);
            }
        });
    });
    ui.separator();
}

/// Render the `+ XYZ` / `+ XYZ Overlay` button or dropdown menu for adding a
/// named BYOK Pass-2 XYZ tile overlay (shared by `ui/layers` and
/// `ui/sidebar/sources.rs`).
pub(in crate::ui) fn show_add_xyz_menu(
    ui: &mut egui::Ui,
    empty_label: &str,
    menu_label: &str,
    xyz_profile_names: &[String],
    actions: &mut Vec<LayerUiAction>,
) {
    if xyz_profile_names.is_empty() {
        if ui
            .small_button(empty_label)
            .on_hover_text("Configure a named BYOK XYZ/TMS profile in Settings")
            .clicked()
        {
            actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenSettings(
                SettingsTab::Basemap,
            )));
        }
    } else {
        ui.menu_button(menu_label, |ui| {
            for name in xyz_profile_names {
                if ui.button(name).clicked() {
                    actions.push(LayerUiAction::AddXyzOverlayFromProfile(name.clone()));
                    ui.close();
                }
            }
            ui.separator();
            if ui.button("Manage BYOK Profiles…").clicked() {
                actions.push(LayerUiAction::Workspace(WorkspaceCommand::OpenSettings(
                    SettingsTab::Basemap,
                )));
                ui.close();
            }
        });
    }
}

/// Render a Pass-2 transparent XYZ tile overlay card with visibility, reorder,
/// remove, opacity, and streaming/paused/offline status controls (shared by
/// `ui/layers` and `ui/sidebar/sources.rs`).
pub(in crate::ui) fn show_xyz_overlay_card(
    ui: &mut egui::Ui,
    id_prefix: &str,
    ov: &XyzOverlaySummary,
    idx: usize,
    total: usize,
    actions: &mut Vec<LayerUiAction>,
) {
    ui.push_id((id_prefix, ov.id.0), |ui| {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                let mut visible = ov.visible;
                if ui.checkbox(&mut visible, "").changed() {
                    actions.push(LayerUiAction::EditXyzOverlay {
                        id: ov.id,
                        edit: XyzOverlayEdit::SetVisible(visible),
                        persist: EditPersist::OnChange,
                    });
                }
                ui.add(egui::Label::new(egui::RichText::new(&ov.name).strong()).truncate());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("×")
                        .on_hover_text("Remove XYZ tile overlay")
                        .clicked()
                    {
                        actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::Remove,
                            persist: EditPersist::OnChange,
                        });
                    }
                    if ui
                        .add_enabled(idx > 0, egui::Button::new("↓").small())
                        .on_hover_text("Move overlay down")
                        .clicked()
                    {
                        actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::MoveDown,
                            persist: EditPersist::OnChange,
                        });
                    }
                    if ui
                        .add_enabled(idx + 1 < total, egui::Button::new("↑").small())
                        .on_hover_text("Move overlay up")
                        .clicked()
                    {
                        actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::MoveUp,
                            persist: EditPersist::OnChange,
                        });
                    }
                });
            });

            if let Some((opacity, commit)) =
                show_opacity_slider(ui, (id_prefix, "op", ov.id.0), ov.opacity)
            {
                actions.push(LayerUiAction::EditXyzOverlay {
                    id: ov.id,
                    edit: XyzOverlayEdit::SetOpacity(opacity),
                    persist: EditPersist::OnCommit(commit),
                });
            }

            ui.horizontal(|ui| {
                let meta = match ov.profile_name.as_deref() {
                    Some(p) => format!("XYZ z≤{} · {}", ov.max_level, p),
                    None => format!("XYZ z≤{}", ov.max_level),
                };
                ui.small(egui::RichText::new(meta).weak());
                if let Some(err) = ov.config_error.as_deref() {
                    ui.small(egui::RichText::new("Invalid URL").color(ERROR_TEXT_COLOR))
                        .on_hover_text(err);
                } else if ov.offline_mode {
                    ui.small(egui::RichText::new("Offline").color(WARN_TEXT_COLOR));
                } else if ov.streaming_paused {
                    ui.small(egui::RichText::new("Paused").color(WARN_TEXT_COLOR))
                        .on_hover_text(
                            "Background auto-streaming paused (Metered); serving warm cached tiles",
                        );
                } else if ov.status.offline {
                    let hover = ov
                        .status
                        .last_error
                        .as_deref()
                        .unwrap_or("Overlay tile server unreachable");
                    ui.small(egui::RichText::new("Offline").color(WARN_TEXT_COLOR))
                        .on_hover_text(hover);
                    if ui.small_button("Retry").clicked() {
                        actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::Retry,
                            persist: EditPersist::OnCommit(false),
                        });
                    }
                } else if ov.status.failed_count > 0
                    && let Some(err) = ov.status.last_error.as_deref()
                {
                    ui.small(egui::RichText::new("Tile error").color(WARN_TEXT_COLOR))
                        .on_hover_text(err);
                    if ui.small_button("Retry").clicked() {
                        actions.push(LayerUiAction::EditXyzOverlay {
                            id: ov.id,
                            edit: XyzOverlayEdit::Retry,
                            persist: EditPersist::OnCommit(false),
                        });
                    }
                } else if ov.status.in_flight > 0 || ov.status.queued > 0 {
                    ui.small(
                        egui::RichText::new(format!(
                            "Streaming ({})",
                            ov.status.in_flight + ov.status.queued
                        ))
                        .weak(),
                    );
                }
            });
        });
    });
}

/// Render the Layers tab contents inside the left workbench panel and return
/// user actions.
pub(super) fn show_layers_tab_contents(
    ui: &mut egui::Ui,
    layers: &[LayerSummary],
    vectors: &[VectorLayerSummary],
    xyz_overlays: &[XyzOverlaySummary],
    xyz_profile_names: &[String],
    unavailable_session_layers: &[UnavailableLayerNotice],
    state: &mut LayersPanelState,
) -> Vec<LayerUiAction> {
    let mut actions = Vec::new();
    let total = layers.len() + vectors.len() + xyz_overlays.len();
    let can_build_band_math = has_band_math_inputs(layers);
    if !can_build_band_math {
        state.band_math_builder.open = false;
    }

    show_panel_header(ui, total, can_build_band_math, state, &mut actions);

    ui.horizontal(|ui| {
        show_add_xyz_menu(
            ui,
            "+ XYZ Overlay…",
            "+ XYZ Overlay",
            xyz_profile_names,
            &mut actions,
        );
    });

    if state.open_prompt_visible {
        show_open_prompt(ui, state, &mut actions);
    }

    if state.band_math_builder.open {
        show_band_math_builder(ui, layers, &mut state.band_math_builder, &mut actions);
    }

    if let Some(err) = &state.error {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(ERROR_TEXT_COLOR, err);
        });
        ui.horizontal(|ui| {
            if let Some(path) = state.failed_unbound_path.clone()
                && ui
                    .small_button("Assign CRS…")
                    .on_hover_text("Pick a CRS and retry opening this file")
                    .clicked()
            {
                actions.push(LayerUiAction::OpenCrsPickerForPendingPath(path));
            }
            if ui.small_button("Dismiss").clicked() {
                state.clear_error();
            }
        });
        ui.separator();
    }

    show_unavailable_session_banner(ui, unavailable_session_layers, &mut actions);

    if total == 0 {
        ui.weak("No raster, XYZ, or GeoJSON layers loaded.");
        ui.weak(
            "Drop a GeoTIFF, world-file PNG/JPEG, or GeoJSON onto the globe, click Open…, add a BYOK XYZ overlay, or stream a public COG from the Cloud / STAC tab.",
        );
        return actions;
    }

    egui::ScrollArea::vertical()
        .id_salt("layers_tab_scroll")
        .show(ui, |ui| {
            if !vectors.is_empty() {
                ui.small(egui::RichText::new("Vector Overlays (GeoJSON)").strong());
                ui.add_space(2.0);
                for vec_layer in vectors.iter().rev() {
                    show_vector_card(ui, vec_layer, &mut actions);
                }
                if !xyz_overlays.is_empty() || !layers.is_empty() {
                    ui.separator();
                }
            }
            if !xyz_overlays.is_empty() {
                ui.small(egui::RichText::new("XYZ Tile Overlays (Pass 2)").strong());
                ui.add_space(2.0);
                let ov_len = xyz_overlays.len();
                for (idx, ov) in xyz_overlays.iter().enumerate().rev() {
                    show_xyz_overlay_card(ui, "xyz_overlay_card", ov, idx, ov_len, &mut actions);
                }
                if !layers.is_empty() {
                    ui.separator();
                }
            }
            if !layers.is_empty() {
                ui.small(egui::RichText::new("Raster Overlays").strong());
                ui.add_space(2.0);
                // Display top-to-bottom (reverse of painter's order), keyed
                // strictly by `LayerId` so removals/reorders never shift widget state.
                for layer in layers.iter().rev() {
                    show_raster_card(ui, layer, &mut actions);
                }
            }
        });

    actions
}
