//! Presentation-only Float32 GeoTIFF export modal (`ExportGeoTiffModalState`).
//!
//! Displays target raster selection, spatial clipping bounds (`Active AOI`
//! default when polygon vectors exist, `Current Viewport` fallback, explicit
//! opt-in `Full Extent`), live upfront `W × H px` and estimated Float32 byte
//! guardrail readouts, compression codec choice (`Deflate + Predictor 3`
//! default), live strip progress with immediate cancellation, and atomic `.tif`
//! / companion `.prj` completion summaries.

use eframe::egui;

use crate::export::{
    GeoTiffAoiOption, GeoTiffCompressionChoice, GeoTiffExportBounds, GeoTiffExportOutcome,
    GeoTiffExportPreview, GeoTiffExportProgress, GeoTiffLayerOption,
};
use crate::layers::LayerId;
use crate::vectors::VectorLayerId;

use super::{BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

/// Bounds mode radio choice inside the Export GeoTIFF modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExportBoundsChoice {
    ActiveAoi,
    CurrentViewport,
    FullExtent,
}

/// Transient UI state for the floating Export GeoTIFF modal.
#[derive(Clone, Debug)]
pub(crate) struct ExportGeoTiffModalState {
    pub(crate) open: bool,
    pub(crate) selected_layer: Option<LayerId>,
    pub(crate) bounds_choice: ExportBoundsChoice,
    pub(crate) selected_aoi: Option<VectorLayerId>,
    pub(crate) compression: GeoTiffCompressionChoice,
}

impl Default for ExportGeoTiffModalState {
    fn default() -> Self {
        Self {
            open: false,
            selected_layer: None,
            bounds_choice: ExportBoundsChoice::CurrentViewport,
            selected_aoi: None,
            compression: GeoTiffCompressionChoice::DeflatePredictor3,
        }
    }
}

impl ExportGeoTiffModalState {
    /// Open the modal targeting `layer_id` (or first available layer), picking
    /// `ActiveAoi` automatically whenever at least one polygon AOI vector layer
    /// is loaded, or `CurrentViewport` otherwise (`FullExtent` is never the
    /// silent default).
    pub(crate) fn open_for_layer(
        &mut self,
        layer_id: Option<LayerId>,
        aoi_options: &[GeoTiffAoiOption],
    ) {
        self.open = true;
        if let Some(id) = layer_id {
            self.selected_layer = Some(id);
        }
        if let Some(first_aoi) = aoi_options.first() {
            if self.selected_aoi.is_none()
                || !aoi_options.iter().any(|a| Some(a.id) == self.selected_aoi)
            {
                self.selected_aoi = Some(first_aoi.id);
            }
            self.bounds_choice = ExportBoundsChoice::ActiveAoi;
        } else {
            self.selected_aoi = None;
            self.bounds_choice = ExportBoundsChoice::CurrentViewport;
        }
    }

    /// Reconcile selections against live loaded layers & polygon AOIs and
    /// return the active [`GeoTiffExportBounds`].
    pub(crate) fn sync_and_resolve_bounds(
        &mut self,
        layers: &[GeoTiffLayerOption],
        aois: &[GeoTiffAoiOption],
    ) -> GeoTiffExportBounds {
        if !layers.iter().any(|l| Some(l.id) == self.selected_layer) {
            self.selected_layer = layers.last().map(|l| l.id);
        }
        if !aois.iter().any(|a| Some(a.id) == self.selected_aoi) {
            self.selected_aoi = aois.first().map(|a| a.id);
        }
        if self.bounds_choice == ExportBoundsChoice::ActiveAoi && self.selected_aoi.is_none() {
            self.bounds_choice = ExportBoundsChoice::CurrentViewport;
        }
        match self.bounds_choice {
            ExportBoundsChoice::ActiveAoi => {
                if let Some(id) = self.selected_aoi {
                    GeoTiffExportBounds::ActiveAoi(id)
                } else {
                    GeoTiffExportBounds::CurrentViewport
                }
            }
            ExportBoundsChoice::CurrentViewport => GeoTiffExportBounds::CurrentViewport,
            ExportBoundsChoice::FullExtent => GeoTiffExportBounds::FullExtent,
        }
    }
}

/// User actions emitted by [`show_export_geotiff_modal`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExportGeoTiffAction {
    pub(crate) pick_save_path: bool,
    pub(crate) cancel_export: bool,
}

/// Read-only inputs rendered inside the Export GeoTIFF modal.
pub(crate) struct ExportGeoTiffInputs<'a> {
    pub(crate) layers: &'a [GeoTiffLayerOption],
    pub(crate) aois: &'a [GeoTiffAoiOption],
    pub(crate) preview: Option<&'a Result<GeoTiffExportPreview, String>>,
    pub(crate) progress: Option<&'a GeoTiffExportProgress>,
    pub(crate) last_outcome: Option<&'a Result<GeoTiffExportOutcome, String>>,
}

fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Render the floating Export Float32 GeoTIFF modal window.
pub(crate) fn show_export_geotiff_modal(
    ctx: &egui::Context,
    state: &mut ExportGeoTiffModalState,
    inputs: &ExportGeoTiffInputs<'_>,
) -> ExportGeoTiffAction {
    let mut action = ExportGeoTiffAction::default();
    if !state.open {
        return action;
    }

    let mut is_open = state.open;
    let mut close_clicked = false;
    let is_running = inputs.progress.is_some();

    let mut win = egui::Window::new("Export Float32 GeoTIFF")
        .collapsible(false)
        .resizable(false)
        .default_width(430.0)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO);
    if !is_running {
        win = win.open(&mut is_open);
    }
    win.show(ctx, |ui| {
            ui.weak("Exports a 1-band IEEE-754 Float32 GeoTIFF (GDAL_NODATA = nan) preserving CRS provenance and SCL/NoData masks.");
            ui.add_space(6.0);

            // 1. Target layer selector.
            ui.horizontal(|ui| {
                ui.label("Layer:");
                let selected_label = inputs
                    .layers
                    .iter()
                    .find(|l| Some(l.id) == state.selected_layer)
                    .map_or("No raster layers loaded", |l| l.name.as_str());
                ui.add_enabled_ui(!is_running && !inputs.layers.is_empty(), |ui| {
                    egui::ComboBox::from_id_salt("export_geotiff_layer")
                        .width(300.0)
                        .selected_text(selected_label)
                        .show_ui(ui, |ui| {
                            for layer in inputs.layers {
                                ui.selectable_value(
                                    &mut state.selected_layer,
                                    Some(layer.id),
                                    &layer.name,
                                );
                            }
                        });
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            // 2. Spatial clipping bounds.
            ui.strong("Export Extent");
            ui.add_enabled_ui(!is_running, |ui| {
                let has_aois = !inputs.aois.is_empty();
                ui.horizontal(|ui| {
                    ui.add_enabled(
                        has_aois,
                        egui::RadioButton::new(
                            state.bounds_choice == ExportBoundsChoice::ActiveAoi,
                            "Active AOI",
                        ),
                    )
                    .on_disabled_hover_text("Load or draw a polygon GeoJSON layer to clip by AOI")
                    .clicked()
                    .then(|| state.bounds_choice = ExportBoundsChoice::ActiveAoi);

                    if ui
                        .radio(
                            state.bounds_choice == ExportBoundsChoice::CurrentViewport,
                            "Current Viewport",
                        )
                        .clicked()
                    {
                        state.bounds_choice = ExportBoundsChoice::CurrentViewport;
                    }

                    if ui
                        .radio(
                            state.bounds_choice == ExportBoundsChoice::FullExtent,
                            "Full Extent",
                        )
                        .clicked()
                    {
                        state.bounds_choice = ExportBoundsChoice::FullExtent;
                    }
                });

                if state.bounds_choice == ExportBoundsChoice::ActiveAoi && has_aois {
                    ui.horizontal(|ui| {
                        ui.label("AOI Polygon:");
                        let aoi_label = inputs
                            .aois
                            .iter()
                            .find(|a| Some(a.id) == state.selected_aoi)
                            .map_or_else(
                                || "Select AOI".to_owned(),
                                |a| format!("{} ({} poly)", a.name, a.polygon_count),
                            );
                        egui::ComboBox::from_id_salt("export_geotiff_aoi")
                            .width(260.0)
                            .selected_text(aoi_label)
                            .show_ui(ui, |ui| {
                                for aoi in inputs.aois {
                                    let lbl =
                                        format!("{} ({} poly)", aoi.name, aoi.polygon_count);
                                    ui.selectable_value(
                                        &mut state.selected_aoi,
                                        Some(aoi.id),
                                        lbl,
                                    );
                                }
                            });
                    });
                }
            });

            ui.add_space(4.0);

            // 3. Compression codec.
            ui.horizontal(|ui| {
                ui.label("Compression:");
                ui.add_enabled_ui(!is_running, |ui| {
                    egui::ComboBox::from_id_salt("export_geotiff_compression")
                        .width(280.0)
                        .selected_text(state.compression.label())
                        .show_ui(ui, |ui| {
                            for codec in GeoTiffCompressionChoice::ALL {
                                ui.selectable_value(&mut state.compression, codec, codec.label());
                            }
                        });
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            // 4. Upfront pre-flight readout (dimensions, estimated bytes, CRS, guardrails).
            let mut can_export = false;
            match inputs.preview {
                Some(Ok(preview)) => {
                    can_export = preview.can_export();
                    egui::Grid::new("export_geotiff_preview_grid")
                        .num_columns(2)
                        .spacing([10.0, 3.0])
                        .show(ui, |ui| {
                            ui.weak("Product");
                            ui.label(&preview.description);
                            ui.end_row();

                            ui.weak("CRS");
                            if preview.will_write_prj {
                                ui.label(format!("{} (+ companion .prj)", preview.crs_label));
                            } else {
                                ui.label(&preview.crs_label);
                            }
                            ui.end_row();

                            ui.weak("Output Size");
                            if preview.output_width > 0 && preview.output_height > 0 {
                                ui.monospace(format!(
                                    "{} × {} px (~{} Float32)",
                                    preview.output_width,
                                    preview.output_height,
                                    format_bytes_human(preview.estimated_uncompressed_bytes)
                                ));
                            } else if preview.deferred_dimensions {
                                ui.weak("Determined on stream");
                            } else {
                                ui.weak("—");
                            }
                            ui.end_row();
                        });

                    if let Some(warn) = &preview.guardrail_warning {
                        ui.add_space(4.0);
                        ui.colored_label(WARN_TEXT_COLOR, format!("⚠ {warn}"));
                    }
                    if let Some(err) = &preview.blocking_error {
                        ui.add_space(4.0);
                        ui.colored_label(ERROR_TEXT_COLOR, err);
                    }
                }
                Some(Err(err)) => {
                    ui.colored_label(ERROR_TEXT_COLOR, err);
                }
                None => {
                    ui.weak("Select a quantitative GeoTIFF/COG, Band Math, or scalar Timeline layer.");
                }
            }

            // 5. Live progress or completion outcome.
            if let Some(prog) = inputs.progress {
                ui.add_space(6.0);
                let progress_text = if prog.width == 0 || prog.height == 0 {
                    "Preparing export…".to_owned()
                } else {
                    format!(
                        "Writing strips {}/{} ({} × {} px)…",
                        prog.completed_strips, prog.total_strips, prog.width, prog.height
                    )
                };
                ui.add(
                    egui::ProgressBar::new(prog.fraction())
                        .text(progress_text)
                        .animate(true),
                );
            } else if let Some(outcome) = inputs.last_outcome {
                ui.add_space(6.0);
                match outcome {
                    Ok(ok) => {
                        let prj_note = if ok.prj_path.is_some() {
                            " (+ .prj)"
                        } else {
                            ""
                        };
                        ui.colored_label(
                            BADGE_RECIPE_COLOR,
                            format!(
                                "Saved {} × {} px GeoTIFF{}: {} ({} valid, {} NaN)",
                                ok.width,
                                ok.height,
                                prj_note,
                                ok.path.display(),
                                ok.valid_pixels,
                                ok.nodata_pixels
                            ),
                        );
                    }
                    Err(err) => {
                        ui.colored_label(ERROR_TEXT_COLOR, format!("Export failed: {err}"));
                    }
                }
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);

            // 6. Action buttons.
            ui.horizontal(|ui| {
                if is_running {
                    if ui.button("Cancel Export").clicked() {
                        action.cancel_export = true;
                    }
                } else {
                    if ui
                        .add_enabled(can_export, egui::Button::new("Save GeoTIFF…"))
                        .clicked()
                    {
                        action.pick_save_path = true;
                    }
                    if ui.button("Close").clicked() {
                        close_clicked = true;
                    }
                }
            });
        });

    state.open = is_open && !close_clicked;
    action
}
