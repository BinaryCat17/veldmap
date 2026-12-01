//! Presentation-only Click-to-Inspect floating popover displaying coordinates,
//! multi-layer raster stack values (including on-click remote COG native-`f64`
//! probes), and GeoJSON feature `properties`.

use eframe::egui;
use veldmap_core::geo::{GeoPoint, PlanarAreaWarning};

use crate::format;
use crate::layers::{ClickInspectLayerEntry, CursorReadoutValue, LayerId};
use crate::ui::status_bar::{format_cursor_readout, format_diff_epoch_sample};
use crate::vectors::{FeatureRef, InspectedVectorHit};

/// Read-only view data rendered by [`show_inspect_popover`].
pub(crate) struct InspectPopoverView<'a> {
    pub(crate) point: GeoPoint,
    pub(crate) layers: &'a [ClickInspectLayerEntry],
    pub(crate) vectors: &'a [InspectedVectorHit],
    pub(crate) selected_feature: Option<FeatureRef>,
}

/// User actions emitted by the Click-to-Inspect popover.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum InspectPopoverAction {
    Close,
    CopyCoordinates { label: &'static str, text: String },
    PlotTimeSeries { layer_id: LayerId, point: GeoPoint },
    SelectFeature(FeatureRef),
}

/// Render the floating Click-to-Inspect popover when an inspection point is
/// active.
pub(crate) fn show_inspect_popover(
    ctx: &egui::Context,
    view: InspectPopoverView<'_>,
) -> Option<InspectPopoverAction> {
    let mut open = true;
    let mut action = None;

    egui::Window::new("Inspect Point")
        .open(&mut open)
        .resizable(true)
        .default_width(340.0)
        .max_height(460.0)
        .default_pos(egui::pos2(360.0, 96.0))
        .show(ctx, |ui| {
            let dd = format::format_signed_dd(view.point.lat, view.point.lon);
            let dms = format::format_dms(view.point.lat, view.point.lon);
            let mgrs = format::format_mgrs_copy(view.point.lat, view.point.lon);

            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&dd).monospace().strong());
                if ui
                    .small_button("Copy")
                    .on_hover_text("Copy signed decimal degrees to clipboard")
                    .clicked()
                {
                    action = Some(InspectPopoverAction::CopyCoordinates {
                        label: "Inspect DD",
                        text: dd.clone(),
                    });
                }
            });
            ui.weak(
                egui::RichText::new(format!("{dms}  ·  {mgrs}"))
                    .small()
                    .monospace(),
            );

            ui.separator();

            egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .max_height(360.0)
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(format!("Raster Stack ({})", view.layers.len()))
                            .small()
                            .strong(),
                    );
                    if view.layers.is_empty() {
                        ui.weak(
                            egui::RichText::new("No visible raster layer at this point.").small(),
                        );
                    } else {
                        for entry in view.layers {
                            let (val_text, tip) = format_cursor_readout(&entry.readout, false);
                            let pending =
                                matches!(entry.readout.value, CursorReadoutValue::Pending);
                            ui.group(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(&entry.readout.layer_name).strong(),
                                    )
                                    .on_hover_text(&tip);
                                    if entry.readout.is_remote {
                                        ui.weak(egui::RichText::new("COG").small());
                                    }
                                    if pending {
                                        ui.spinner();
                                    }
                                });
                                ui.label(egui::RichText::new(val_text).monospace().small())
                                    .on_hover_text(&tip);
                                match &entry.readout.value {
                                    CursorReadoutValue::BandMath(bm) => {
                                        let ch_summary = bm
                                            .channels
                                            .iter()
                                            .map(|(lbl, s)| {
                                                let s_txt = match s {
                                                    crate::layers::BandChannelSample::Value(v) => {
                                                        format::format_scalar(*v)
                                                    }
                                                    crate::layers::BandChannelSample::Nodata => {
                                                        "nodata".to_owned()
                                                    }
                                                    crate::layers::BandChannelSample::Unavailable => {
                                                        "n/a".to_owned()
                                                    }
                                                };
                                                format!("{lbl}={s_txt}")
                                            })
                                            .collect::<Vec<_>>()
                                            .join(", ");
                                        if !ch_summary.is_empty() {
                                            ui.weak(
                                                egui::RichText::new(ch_summary).small().monospace(),
                                            );
                                        }
                                    }
                                    CursorReadoutValue::TemporalDiff(td) => {
                                        ui.weak(
                                            egui::RichText::new(format!(
                                                "A ({}): {}  ·  B ({}): {}",
                                                td.label_a,
                                                format_diff_epoch_sample(td.sample_a),
                                                td.label_b,
                                                format_diff_epoch_sample(td.sample_b),
                                            ))
                                            .small()
                                            .monospace(),
                                        );
                                    }
                                    _ => {}
                                }
                                if let Some(prov) = &entry.readout.provenance {
                                    let acq = prov
                                        .acquisition_utc
                                        .as_deref()
                                        .unwrap_or(&prov.date_label);
                                    let mut line = format!("Scene: {}", prov.scene_id);
                                    if !acq.is_empty() && acq != prov.scene_id {
                                        line.push_str(&format!(" · {acq}"));
                                    }
                                    if let Some(mgrs) = &prov.mgrs_tile {
                                        line.push_str(&format!(" · MGRS {mgrs}"));
                                    }
                                    if let Some(cc) = prov.cloud_cover {
                                        line.push_str(&format!(" · {cc:.0}% cloud"));
                                    }
                                    ui.weak(egui::RichText::new(line).small().monospace());
                                }
                                if ui
                                    .small_button("Plot 1D Time-Series")
                                    .on_hover_text(
                                        "Plot a 1D pixel time-series at this location for this layer",
                                    )
                                    .clicked()
                                {
                                    action = Some(InspectPopoverAction::PlotTimeSeries {
                                        layer_id: entry.layer_id,
                                        point: view.point,
                                    });
                                }
                            });
                        }
                    }

                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(format!("Vector Features ({})", view.vectors.len()))
                            .small()
                            .strong(),
                    );
                    if view.vectors.is_empty() {
                        ui.weak(
                            egui::RichText::new("No visible vector feature at this point.").small(),
                        );
                    } else {
                        for (idx, hit) in view.vectors.iter().enumerate() {
                            let is_selected = view.selected_feature == Some(hit.feature_ref);
                            let title = match &hit.feature_name {
                                Some(name) if name != &hit.feature_id => {
                                    format!("{} · {} ({})", hit.layer_name, name, hit.geometry_kind)
                                }
                                _ => format!(
                                    "{} · {} ({})",
                                    hit.layer_name, hit.feature_id, hit.geometry_kind
                                ),
                            };
                            ui.group(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(title).strong().small());
                                    if is_selected {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(56, 214, 245),
                                            egui::RichText::new("Highlighted").small(),
                                        );
                                    } else if ui.small_button("Highlight").clicked() {
                                        action = Some(InspectPopoverAction::SelectFeature(
                                            hit.feature_ref,
                                        ));
                                    }
                                });
                                if let Some(geo_area) = hit.geodesic_area_m2 {
                                    let mut area_line = format!(
                                        "Geodesic: {}",
                                        format::format_area_m2(geo_area)
                                    );
                                    if let Some(planar) = hit.planar_area {
                                        let crs_tag = hit
                                            .source_crs_label
                                            .as_deref()
                                            .unwrap_or("Source CRS");
                                        area_line.push_str(&format!(
                                            "  ·  Planar ({crs_tag}): {}",
                                            format::format_area_m2(planar.area_m2)
                                        ));
                                    }
                                    ui.weak(egui::RichText::new(area_line).small().monospace());
                                    if hit.planar_area.and_then(|p| p.warning)
                                        == Some(PlanarAreaWarning::WebMercatorDistortion)
                                    {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(240, 185, 70),
                                            egui::RichText::new(
                                                "EPSG:3857 planar area is distorted; prefer Geodesic",
                                            )
                                            .small(),
                                        );
                                    }
                                }
                                if hit.properties.is_empty() {
                                    ui.weak(egui::RichText::new("No properties").small());
                                } else {
                                    egui::Grid::new(("inspect_vec_props", idx))
                                        .num_columns(2)
                                        .striped(true)
                                        .spacing([8.0, 2.0])
                                        .show(ui, |ui| {
                                            for (k, v) in &hit.properties {
                                                ui.label(egui::RichText::new(k).small().strong());
                                                ui.label(
                                                    egui::RichText::new(v).small().monospace(),
                                                );
                                                ui.end_row();
                                            }
                                        });
                                    if hit.truncated_property_count > 0 {
                                        ui.weak(
                                            egui::RichText::new(format!(
                                                "… and {} more properties",
                                                hit.truncated_property_count
                                            ))
                                            .small(),
                                        );
                                    }
                                }
                            });
                        }
                    }
                });
        });

    if !open {
        return Some(InspectPopoverAction::Close);
    }
    action
}

#[cfg(test)]
#[path = "inspect_popover_tests.rs"]
mod tests;
