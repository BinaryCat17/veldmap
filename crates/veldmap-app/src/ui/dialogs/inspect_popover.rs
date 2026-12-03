//! Presentation-only Click-to-Inspect compact dark-glass **Point Readout Card**
//! (`<= 290 pt × 340 pt`, `Order::Middle`, clamped inside `safe_rect`)
//! displaying coordinates, multi-layer raster stack values (including on-click
//! Exact Pixel Inspect probes), and vector feature properties with
//! `Plot 1D Time-Series →` and `View in Table →` handoffs into `Inspector`.

use eframe::egui;
use veldmap_core::geo::{GeoPoint, PlanarAreaWarning};

use crate::format;
use crate::layers::{ClickInspectLayerEntry, CursorReadoutValue, LayerId};
use crate::ui::status_bar::{
    format_band_channel_sample, format_cursor_readout, format_diff_epoch_sample,
};
use crate::ui::theme;
use crate::ui::widgets::{elevated_card_frame, show_web_mercator_area_warning};
use crate::vectors::{FeatureRef, InspectedVectorHit};

const INSPECT_CARD_MAX_WIDTH_PT: f32 = 290.0;
const INSPECT_CARD_MAX_HEIGHT_PT: f32 = 340.0;

/// Read-only view data rendered by [`show_inspect_popover`].
pub(crate) struct InspectPopoverView<'a> {
    pub(crate) point: GeoPoint,
    pub(crate) layers: &'a [ClickInspectLayerEntry],
    pub(crate) vectors: &'a [InspectedVectorHit],
    pub(crate) selected_feature: Option<FeatureRef>,
    pub(crate) safe_rect: egui::Rect,
    pub(crate) anchor_pos: Option<egui::Pos2>,
}

/// User actions emitted by the Point Readout Card.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum InspectPopoverAction {
    Close,
    CopyCoordinates { label: &'static str, text: String },
    PlotTimeSeries { layer_id: LayerId, point: GeoPoint },
    SelectFeature(FeatureRef),
    ViewInTable(FeatureRef),
}

fn clamp_card_origin(safe_rect: egui::Rect, anchor_pos: Option<egui::Pos2>) -> egui::Pos2 {
    let card_w = INSPECT_CARD_MAX_WIDTH_PT.min((safe_rect.width() - 16.0).max(200.0));
    let card_h = INSPECT_CARD_MAX_HEIGHT_PT.min((safe_rect.height() - 16.0).max(160.0));
    let min_x = safe_rect.left() + 8.0;
    let max_x = (safe_rect.right() - card_w - 8.0).max(min_x);
    let min_y = safe_rect.top() + 8.0;
    let max_y = (safe_rect.bottom() - card_h - 8.0).max(min_y);
    let desired = anchor_pos.map_or_else(
        || egui::pos2(min_x, min_y),
        |p| egui::pos2(p.x + 14.0, p.y + 14.0),
    );
    egui::pos2(desired.x.clamp(min_x, max_x), desired.y.clamp(min_y, max_y))
}

/// Render the compact dark-glass **Point Readout Card** (`<= 290 pt × 340 pt`,
/// `Order::Middle`) clamped inside `view.safe_rect`.
pub(crate) fn show_inspect_popover(
    ctx: &egui::Context,
    view: InspectPopoverView<'_>,
) -> Option<InspectPopoverAction> {
    let mut open = true;
    let mut action = None;

    let safe = if view.safe_rect.is_positive() {
        view.safe_rect
    } else {
        ctx.content_rect()
    };
    let card_w = INSPECT_CARD_MAX_WIDTH_PT.min((safe.width() - 16.0).max(200.0));
    let card_h = INSPECT_CARD_MAX_HEIGHT_PT.min((safe.height() - 16.0).max(160.0));
    let default_pos = clamp_card_origin(safe, view.anchor_pos);

    egui::Window::new("Point Readout")
        .id(egui::Id::unique("inspect_point_readout_card"))
        .order(egui::Order::Middle)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_pos(default_pos)
        .constrain_to(safe)
        .fixed_size(egui::vec2(card_w, card_h))
        .max_width(INSPECT_CARD_MAX_WIDTH_PT)
        .max_height(INSPECT_CARD_MAX_HEIGHT_PT)
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(10)),
        )
        .show(ctx, |ui| {
            let dd = format::format_signed_dd(view.point.lat, view.point.lon);
            let dms = format::format_dms(view.point.lat, view.point.lon);
            let mgrs = format::format_mgrs_copy(view.point.lat, view.point.lon);

            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&dd)
                            .small()
                            .monospace()
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    )
                    .truncate(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
            });
            ui.label(
                egui::RichText::new(format!("{dms} · {mgrs}"))
                    .small()
                    .monospace()
                    .color(theme::TEXT_MUTED),
            );

            ui.separator();

            let scroll_h = (card_h - 86.0).max(96.0);
            egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .max_height(scroll_h)
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(format!("Raster Stack ({})", view.layers.len()))
                            .small()
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                    if view.layers.is_empty() {
                        ui.label(
                            egui::RichText::new("No visible raster layer at this point.")
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
                    } else {
                        for entry in view.layers {
                            let (val_text, tip) = format_cursor_readout(&entry.readout, false);
                            let pending =
                                matches!(entry.readout.value, CursorReadoutValue::Pending);
                            elevated_card_frame().show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&entry.readout.layer_name)
                                                .small()
                                                .strong(),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&tip);
                                    if entry.readout.is_remote {
                                        ui.label(
                                            egui::RichText::new("COG")
                                                .small()
                                                .color(theme::TEXT_MUTED),
                                        );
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
                                                format!("{lbl}={}", format_band_channel_sample(*s))
                                            })
                                            .collect::<Vec<_>>()
                                            .join(", ");
                                        if !ch_summary.is_empty() {
                                            ui.label(
                                                egui::RichText::new(ch_summary)
                                                    .small()
                                                    .monospace()
                                                    .color(theme::TEXT_MUTED),
                                            );
                                        }
                                    }
                                    CursorReadoutValue::TemporalDiff(td) => {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "A ({}): {} · B ({}): {}",
                                                td.label_a,
                                                format_diff_epoch_sample(td.sample_a),
                                                td.label_b,
                                                format_diff_epoch_sample(td.sample_b),
                                            ))
                                            .small()
                                            .monospace()
                                            .color(theme::TEXT_MUTED),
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
                                    ui.label(
                                        egui::RichText::new(line)
                                            .small()
                                            .monospace()
                                            .color(theme::TEXT_MUTED),
                                    );
                                }
                                if entry.supports_scalar_time_series
                                    && ui
                                        .small_button("Plot 1D Time-Series →")
                                        .on_hover_text(
                                            "Open Inspector Analytics and plot a 1D pixel time-series at this location",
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
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                    if view.vectors.is_empty() {
                        ui.label(
                            egui::RichText::new("No visible vector feature at this point.")
                                .small()
                                .color(theme::TEXT_MUTED),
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
                            elevated_card_frame().show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(egui::RichText::new(title).strong().small())
                                        .truncate(),
                                );
                                ui.horizontal_wrapped(|ui| {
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
                                    if ui
                                        .small_button("View in Table →")
                                        .on_hover_text("Open this feature in Inspector Table")
                                        .clicked()
                                    {
                                        action =
                                            Some(InspectPopoverAction::ViewInTable(hit.feature_ref));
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
                                            " · Planar ({crs_tag}): {}",
                                            format::format_area_m2(planar.area_m2)
                                        ));
                                    }
                                    ui.label(
                                        egui::RichText::new(area_line)
                                            .small()
                                            .monospace()
                                            .color(theme::TEXT_MUTED),
                                    );
                                    if hit.planar_area.and_then(|p| p.warning)
                                        == Some(PlanarAreaWarning::WebMercatorDistortion)
                                    {
                                        show_web_mercator_area_warning(ui);
                                    }
                                }
                                if hit.properties.is_empty() {
                                    ui.label(
                                        egui::RichText::new("No properties")
                                            .small()
                                            .color(theme::TEXT_MUTED),
                                    );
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
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "… and {} more properties",
                                                hit.truncated_property_count
                                            ))
                                            .small()
                                            .color(theme::TEXT_MUTED),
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
