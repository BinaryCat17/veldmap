//! Presentation-only centered Float32 GeoTIFF export modal (`ExportGeoTiffModalState`).

use eframe::egui;

use crate::export::{
    GeoTiffCompressionChoice, GeoTiffExportBounds, GeoTiffExportOutcome, GeoTiffExportPreview,
    GeoTiffExportProgress,
};
use crate::layers::{LayerId, LayerListEntry, LayerSummary, LayerSummaryKind};
use crate::ui::widgets::primary_button;
use crate::ui::{BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR, theme};
use crate::vectors::{PolygonAoiOption, VectorLayerId};

/// Format the exact exported Float32 quantity label shown in the Export GeoTIFF
/// preview (e.g., `NDVI (Float32)`, `Elevation (m, Float32)`, `Slope (°, Float32)`).
pub(crate) fn format_exported_quantity(description: &str, units: Option<&str>) -> String {
    let desc = description.trim();
    match units.map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => format!("{desc} ({u}, Float32)"),
        None => format!("{desc} (Float32)"),
    }
}

fn is_scalar_analytical_optical(summary: &LayerSummary, entry: &LayerListEntry) -> bool {
    if entry.is_terrain_drape {
        return false;
    }
    match &summary.kind {
        LayerSummaryKind::CatalogMosaic(cm) => cm.lens.is_analytical() && cm.band_math.is_scalar,
        LayerSummaryKind::BandMath(bm) => bm.is_scalar,
        LayerSummaryKind::Timeline(tl) => tl.band_math.as_ref().is_none_or(|bm| bm.is_scalar),
        LayerSummaryKind::SingleRaster(sr) => {
            sr.local_lens.active_recipe_id.is_some() || sr.scientific.is_some()
        }
        LayerSummaryKind::DemMosaic(_) => false,
    }
}

fn is_dem_summary(summary: &LayerSummary, entry: &LayerListEntry) -> bool {
    entry.is_terrain_drape || matches!(summary.kind, LayerSummaryKind::DemMosaic(_))
}

/// Select the smartest default raster layer for Float32 GeoTIFF export:
/// 1. Topmost visible analytical optical/scalar non-DEM layer (e.g. NDVI/NBR/NDWI)
/// 2. Topmost visible non-DEM raster layer
/// 3. Topmost visible DEM/terrain layer
/// 4. Any non-DEM raster layer, or fallback to topmost loaded layer.
pub(crate) fn preferred_default_geotiff_layer(
    layer_summaries: &[LayerSummary],
    layers: &[LayerListEntry],
) -> Option<LayerId> {
    let find_summary = |id: LayerId| layer_summaries.iter().find(|s| s.id == id);

    layers
        .iter()
        .rev()
        .find(|entry| {
            find_summary(entry.id)
                .is_some_and(|s| s.visible && is_scalar_analytical_optical(s, entry))
        })
        .or_else(|| {
            layers.iter().rev().find(|entry| {
                find_summary(entry.id).is_some_and(|s| s.visible && !is_dem_summary(s, entry))
            })
        })
        .or_else(|| {
            layers
                .iter()
                .rev()
                .find(|entry| find_summary(entry.id).is_some_and(|s| s.visible))
        })
        .or_else(|| {
            layers
                .iter()
                .rev()
                .find(|entry| find_summary(entry.id).is_some_and(|s| !is_dem_summary(s, entry)))
        })
        .or_else(|| layers.last())
        .map(|l| l.id)
}

/// Bounds mode radio choice inside the Export GeoTIFF modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExportBoundsChoice {
    ActiveAoi,
    CurrentViewport,
    FullExtent,
}

/// Transient UI state for the centered Export GeoTIFF modal.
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

/// Return `true` when two WGS84 bounding boxes `[west, south, east, north]`
/// have non-empty geographic intersection (handling antimeridian wraps where
/// `west > east`).
pub(crate) fn wgs84_bboxes_intersect(a: [f64; 4], b: [f64; 4]) -> bool {
    if !a.iter().all(|v| v.is_finite()) || !b.iter().all(|v| v.is_finite()) {
        return false;
    }
    let [aw, as_, ae, an] = a;
    let [bw, bs, be, bn] = b;
    if an < bs || bn < as_ {
        return false;
    }
    let lon_spans = |w: f64, e: f64| -> [(f64, f64); 2] {
        if w <= e {
            [(w, e), (w, e)]
        } else {
            [(w, 180.0), (-180.0, e)]
        }
    };
    let a_spans = lon_spans(aw, ae);
    let b_spans = lon_spans(bw, be);
    a_spans
        .iter()
        .any(|&(al, ar)| b_spans.iter().any(|&(bl, br)| ar >= bl && br >= al))
}

impl ExportGeoTiffModalState {
    /// Open the modal targeting `layer_id` (or first available layer), picking
    /// `ActiveAoi` automatically ONLY when an in-view / intersecting polygon
    /// AOI (`preferred_aoi`) is available, otherwise defaulting cleanly to
    /// `CurrentViewport` (`FullExtent` is never the silent default).
    pub(crate) fn open_for_layer(
        &mut self,
        layer_id: Option<LayerId>,
        aoi_options: &[PolygonAoiOption],
        preferred_aoi: Option<VectorLayerId>,
    ) {
        self.open = true;
        if let Some(id) = layer_id {
            self.selected_layer = Some(id);
        }
        if let Some(valid_aoi) = preferred_aoi.filter(|id| aoi_options.iter().any(|a| a.id == *id))
        {
            self.selected_aoi = Some(valid_aoi);
            self.bounds_choice = ExportBoundsChoice::ActiveAoi;
        } else {
            self.selected_aoi = aoi_options.first().map(|a| a.id);
            self.bounds_choice = ExportBoundsChoice::CurrentViewport;
        }
    }

    /// Reconcile selections against live loaded layers & polygon AOIs and
    /// return the active [`GeoTiffExportBounds`].
    pub(crate) fn sync_and_resolve_bounds(
        &mut self,
        layer_summaries: &[LayerSummary],
        layers: &[LayerListEntry],
        aois: &[PolygonAoiOption],
    ) -> GeoTiffExportBounds {
        if !layers.iter().any(|l| Some(l.id) == self.selected_layer) {
            self.selected_layer = preferred_default_geotiff_layer(layer_summaries, layers);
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
    pub(crate) layers: &'a [LayerListEntry],
    pub(crate) aois: &'a [PolygonAoiOption],
    pub(crate) preview: Option<&'a Result<GeoTiffExportPreview, String>>,
    pub(crate) progress: Option<&'a GeoTiffExportProgress>,
    pub(crate) last_outcome: Option<&'a Result<GeoTiffExportOutcome, String>>,
}

/// Render the centered Export Float32 GeoTIFF modal window.
pub(crate) fn show_export_geotiff_modal(
    ctx: &egui::Context,
    state: &mut ExportGeoTiffModalState,
    inputs: &ExportGeoTiffInputs<'_>,
) -> ExportGeoTiffAction {
    let mut action = ExportGeoTiffAction::default();
    if !state.open {
        return action;
    }

    let is_running = inputs.progress.is_some();
    let mut close_requested = false;
    let scrim = theme::modal_backdrop_scrim(ctx, "export_geotiff");
    if scrim.clicked && !is_running {
        close_requested = true;
    }
    if !is_running && theme::modal_escape_pressed(ctx) {
        close_requested = true;
    }

    let resp = egui::Window::new("Export Float32 GeoTIFF")
        .id(egui::Id::unique("export_geotiff_modal"))
        .order(egui::Order::Middle)
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .default_width(430.0)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .frame(theme::modal_card_frame())
        .show(ctx, |ui| {
            ui.set_width(430.0);
            if theme::show_modal_header(
                ui,
                "Export Float32 GeoTIFF",
                "Close Export GeoTIFF (Esc)",
                !is_running,
            ) {
                close_requested = true;
            }
            ui.separator();
            ui.add_space(2.0);
            ui.weak("Lossless Float32 GeoTIFF preserving CRS provenance and data masks.");
            ui.add_space(6.0);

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

            ui.strong("Clip");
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
                    .on_disabled_hover_text("Load or draw a polygon layer to clip by AOI")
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
                                    let lbl = format!("{} ({} poly)", aoi.name, aoi.polygon_count);
                                    ui.selectable_value(&mut state.selected_aoi, Some(aoi.id), lbl);
                                }
                            });
                    });
                }
            });

            ui.add_space(4.0);

            egui::CollapsingHeader::new(egui::RichText::new("Advanced GeoTIFF options").small())
                .id_salt("export_geotiff_advanced")
                .default_open(false)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Compression:");
                        ui.add_enabled_ui(!is_running, |ui| {
                            egui::ComboBox::from_id_salt("export_geotiff_compression")
                                .width(260.0)
                                .selected_text(state.compression.label())
                                .show_ui(ui, |ui| {
                                    for codec in GeoTiffCompressionChoice::ALL {
                                        ui.selectable_value(
                                            &mut state.compression,
                                            codec,
                                            codec.label(),
                                        );
                                    }
                                });
                        });
                    });
                    ui.weak("Encoding: 1-band IEEE-754 Float32 · GDAL_NODATA = nan");
                });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            let mut can_export = false;
            match inputs.preview {
                Some(Ok(preview)) => {
                    can_export = preview.can_export();
                    egui::Grid::new("export_geotiff_preview_grid")
                        .num_columns(2)
                        .spacing([10.0, 3.0])
                        .show(ui, |ui| {
                            ui.weak("Quantity");
                            ui.strong(format_exported_quantity(
                                &preview.description,
                                preview.units.as_deref(),
                            ));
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
                                    crate::format::format_bytes_iec(
                                        preview.estimated_uncompressed_bytes
                                    )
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
                    ui.weak(
                        "Select a quantitative GeoTIFF/COG, Band Math, or scalar Timeline layer.",
                    );
                }
            }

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

            ui.horizontal(|ui| {
                if is_running {
                    if ui.button("Cancel Export").clicked() {
                        action.cancel_export = true;
                    }
                } else {
                    let save_clicked = ui
                        .add_enabled_ui(can_export, |ui| primary_button(ui, "Save GeoTIFF…"))
                        .inner
                        .clicked();
                    if save_clicked {
                        action.pick_save_path = true;
                    }
                }
            });
        });
    if let Some(ref r) = resp {
        theme::raise_modal_layer(ctx, scrim.layer_id, r.response.layer_id);
    }

    if close_requested && !is_running {
        state.open = false;
    }
    action
}

#[cfg(test)]
mod tests {
    use veldmap_core::tile::{BandKey, PixelFormat, TileStreamSpec};

    use super::*;
    use crate::layers::TrackKind;
    use crate::ui::test_harness::{
        base_layer_summary, base_single_raster_summary, sample_cop_dem_layer,
    };

    #[test]
    fn preferred_default_geotiff_layer_prefers_visible_optical_index_over_topmost_dem() {
        let opt_id = LayerId::from_raw_for_test(1);
        let dem_id = LayerId::from_raw_for_test(2);
        let mut opt_single = base_single_raster_summary(
            "sentinel2_ndvi.tif",
            TileStreamSpec::new(BandKey::Index(0), PixelFormat::R32Float, 0, 0),
            TrackKind::Scientific,
        );
        opt_single.local_lens.active_recipe_id = Some("ndvi".to_owned());
        let opt_sum = base_layer_summary(
            opt_id,
            "Sentinel-2 L2A",
            LayerSummaryKind::SingleRaster(opt_single),
        );
        let opt_ent = LayerListEntry {
            id: opt_id,
            name: "Sentinel-2 L2A".to_owned(),
            visible: true,
            is_terrain_drape: false,
            supports_slope_metric: false,
        };
        let dem_sum = sample_cop_dem_layer(dem_id);
        let dem_ent = LayerListEntry {
            id: dem_id,
            name: "COP-DEM GLO-30".to_owned(),
            visible: true,
            is_terrain_drape: true,
            supports_slope_metric: true,
        };

        // Even when COP-DEM sits above Sentinel-2 in layer order, Export GeoTIFF
        // defaults to the visible analytical optical index (NDVI).
        assert_eq!(
            preferred_default_geotiff_layer(
                &[opt_sum.clone(), dem_sum.clone()],
                &[opt_ent.clone(), dem_ent.clone()],
            ),
            Some(opt_id)
        );
        // When COP-DEM is the only visible scalar layer, it is chosen cleanly.
        assert_eq!(
            preferred_default_geotiff_layer(&[dem_sum], &[dem_ent]),
            Some(dem_id)
        );
    }

    #[test]
    fn format_exported_quantity_labels_units_and_float32() {
        assert_eq!(format_exported_quantity("NDVI", None), "NDVI (Float32)");
        assert_eq!(
            format_exported_quantity("Elevation", Some("m")),
            "Elevation (m, Float32)"
        );
        assert_eq!(
            format_exported_quantity("Slope", Some("°")),
            "Slope (°, Float32)"
        );
    }

    #[test]
    fn export_geotiff_modal_tucks_technical_encoding_under_collapsed_advanced_disclosure() {
        use crate::ui::test_harness::{HeadlessUiHarness, output_contains_text};

        let mut harness = HeadlessUiHarness::desktop();
        let mut state = ExportGeoTiffModalState::default();
        let aois = vec![PolygonAoiOption {
            id: VectorLayerId::from_raw_for_test(1),
            name: "Seville Field".to_owned(),
            polygon_count: 1,
        }];
        state.open_for_layer(None, &aois, None);
        assert_eq!(state.bounds_choice, ExportBoundsChoice::CurrentViewport);

        let inputs = ExportGeoTiffInputs {
            layers: &[],
            aois: &aois,
            preview: None,
            progress: None,
            last_outcome: None,
        };
        let settled =
            harness.run_two_frames(|ui| show_export_geotiff_modal(ui.ctx(), &mut state, &inputs));
        assert!(output_contains_text(
            &settled.output.shapes,
            "Lossless Float32 GeoTIFF"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "Advanced GeoTIFF options"
        ));
        // Technical jargon stays tucked away until expanded.
        assert!(!output_contains_text(
            &settled.output.shapes,
            "GDAL_NODATA = nan"
        ));
    }
}
