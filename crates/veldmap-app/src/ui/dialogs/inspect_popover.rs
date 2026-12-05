//! Presentation-only Click-to-Inspect compact dark-glass **Point Readout Card**
//! (`<= 290 pt × 340 pt`, `Order::Middle`, clamped inside `safe_rect`)
//! displaying coordinates, multi-layer raster stack values (including on-click
//! Exact Pixel Inspect probes), and vector feature properties with
//! `Plot 1D Time-Series →` and `View in Table →` handoffs into `Inspector`.

use eframe::egui;
use veldmap_core::geo::{GeoPoint, PlanarAreaWarning};

use crate::format;
use crate::layers::{ClickInspectLayerEntry, CursorReadoutValue, LayerId};
use crate::ui::WARN_TEXT_COLOR;
use crate::ui::icons::IconKind;
use crate::ui::status_bar::{
    format_band_channel_sample, format_cursor_readout, format_diff_epoch_sample, friendly_qa_reason,
};
use crate::ui::theme;
use crate::ui::widgets::{
    compact_button, elevated_card_frame, icon_button_sized, show_web_mercator_area_warning,
    small_mono,
};
use crate::vectors::{FeatureRef, InspectedVectorHit};

const INSPECT_CARD_MAX_WIDTH_PT: f32 = 304.0;
const INSPECT_CARD_MAX_HEIGHT_PT: f32 = 500.0;

/// Format an ISO 8601 / RFC 3339 timestamp (including sub-second nanoseconds
/// such as `2024-07-14T17:12:34.123456Z`) into a calm `YYYY-MM-DD HH:MM UTC`
/// label for the Point Readout card.
pub(crate) fn format_compact_utc_timestamp(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some((date_part, time_part)) = trimmed.split_once('T').or_else(|| trimmed.split_once('t'))
    else {
        return trimmed.to_owned();
    };
    if date_part.len() == 10
        && (time_part.ends_with('Z') || time_part.ends_with('z') || time_part.ends_with("+00:00"))
        && let Some(hhmm) = time_part.get(..5)
        && hhmm.as_bytes().get(2) == Some(&b':')
    {
        return format!("{date_part} {hhmm} UTC");
    }
    trimmed.to_owned()
}

/// Read-only view data rendered by [`show_inspect_popover`].
pub(crate) struct InspectPopoverView<'a> {
    pub(crate) point: GeoPoint,
    pub(crate) layers: &'a [ClickInspectLayerEntry],
    pub(crate) vectors: &'a [InspectedVectorHit],
    pub(crate) selected_feature: Option<FeatureRef>,
    pub(crate) safe_rect: egui::Rect,
    pub(crate) avoid_top_rect: Option<egui::Rect>,
    pub(crate) avoid_bottom_left_rect: Option<egui::Rect>,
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

fn clamp_card_origin_and_bounds(
    safe_rect: egui::Rect,
    avoid_top_rect: Option<egui::Rect>,
    avoid_bottom_left_rect: Option<egui::Rect>,
    anchor_pos: Option<egui::Pos2>,
) -> (egui::Pos2, egui::Rect, f32, f32) {
    let mut constrain_rect = safe_rect;
    if let Some(top_bar) = avoid_top_rect {
        let cleared_top = top_bar.bottom() + 6.0;
        if cleared_top > constrain_rect.top() && cleared_top + 140.0 < constrain_rect.bottom() {
            constrain_rect.min.y = cleared_top;
        }
    }

    const ANCHOR_OFFSET_PT: f32 = 14.0;
    let resolve_axis = |p: f32, size: f32, min_v: f32, max_v: f32| -> f32 {
        let after = p + ANCHOR_OFFSET_PT;
        if after <= max_v {
            after.max(min_v)
        } else {
            let clamped_after = after.clamp(min_v, max_v);
            let clamped_before = (p - size - ANCHOR_OFFSET_PT).clamp(min_v, max_v);
            let after_gap = clamped_after - p;
            let before_gap = p - (clamped_before + size);
            if before_gap >= after_gap {
                clamped_before
            } else {
                clamped_after
            }
        }
    };

    let card_w = INSPECT_CARD_MAX_WIDTH_PT.min((constrain_rect.width() - 16.0).max(200.0));
    let min_x = constrain_rect.left() + 8.0;
    let max_x = (constrain_rect.right() - card_w - 8.0).max(min_x);
    let origin_x = anchor_pos.map_or(min_x, |p| resolve_axis(p.x, card_w, min_x, max_x));

    // Clear bottom-left Colorbar / Scale Bar whenever the card's horizontal
    // span overlaps it, shrinking the effective constrain rect bottom upward.
    if let Some(bl) = avoid_bottom_left_rect
        && origin_x < bl.right() + 8.0
        && origin_x + card_w > bl.left() - 8.0
    {
        let cleared_bottom = (bl.top() - 8.0).max(constrain_rect.top() + 140.0);
        if cleared_bottom < constrain_rect.bottom() {
            constrain_rect.max.y = cleared_bottom;
        }
    }

    let card_h = INSPECT_CARD_MAX_HEIGHT_PT.min((constrain_rect.height() - 16.0).max(140.0));
    let min_y = constrain_rect.top() + 8.0;
    let max_y = (constrain_rect.bottom() - card_h - 8.0).max(min_y);
    let origin_y = anchor_pos.map_or(min_y, |p| resolve_axis(p.y, card_h, min_y, max_y));
    let origin = egui::pos2(origin_x, origin_y);
    (origin, constrain_rect, card_w, card_h)
}

/// Render the compact dark-glass **Point Readout Card** (`<= 290 pt × 340 pt`,
/// `Order::Middle`) clamped inside `view.safe_rect` and clear of bottom-left
/// Colorbar / Scale Bar HUDs.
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
    let (default_pos, constrain_rect, card_w, card_h) = clamp_card_origin_and_bounds(
        safe,
        view.avoid_top_rect,
        view.avoid_bottom_left_rect,
        view.anchor_pos,
    );

    egui::Window::new("Point Readout")
        .id(egui::Id::unique("inspect_point_readout_card"))
        .order(egui::Order::Middle)
        .title_bar(false)
        .movable(true)
        .collapsible(false)
        .resizable(false)
        .default_pos(default_pos)
        .constrain_to(constrain_rect)
        .default_width(card_w)
        .max_width(card_w)
        .max_height(card_h)
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(10)),
        )
        .show(ctx, |ui| {
            ui.set_width((card_w - 22.0).max(200.0));
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.label(
                        egui::RichText::new("Point Readout")
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                },
                |ui| {
                    if icon_button_sized(
                        ui,
                        IconKind::Close,
                        20.0,
                        false,
                        true,
                        "Close Point Readout (Esc)",
                    )
                    .clicked()
                    {
                        open = false;
                    }
                },
            );
            ui.add_space(2.0);
            let dd = format::format_signed_dd(view.point.lat, view.point.lon);
            let dms = format::format_dms(view.point.lat, view.point.lon);
            let mgrs = format::format_mgrs_copy(view.point.lat, view.point.lon);

            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(small_mono(&dd).strong().color(theme::TEXT_PRIMARY))
                        .truncate(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if compact_button(ui, "Copy")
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
            // Keep DMS and MGRS on clean separate lines so MGRS never wraps
            // with a dangling trailing `·`.
            ui.label(small_mono(dms).color(theme::TEXT_MUTED));
            ui.label(small_mono(format!("MGRS {mgrs}")).color(theme::TEXT_MUTED));

            ui.separator();

            let scroll_h = (card_h - 118.0).max(96.0);
            egui::ScrollArea::vertical()
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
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
                            let (raw_val_text, mut tip) =
                                format_cursor_readout(&entry.readout, false);
                            let pending =
                                matches!(entry.readout.value, CursorReadoutValue::Pending);
                            let val_text = if pending {
                                if let Some((px, py)) = entry.readout.pixel {
                                    tip.push_str(&format!("\nPixel: ({px}, {py})"));
                                }
                                "Sampling…".to_owned()
                            } else {
                                raw_val_text
                            };
                            elevated_card_frame().show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&entry.readout.layer_name)
                                                .font(egui::FontId::proportional(11.5))
                                                .strong()
                                                .color(theme::TEXT_PRIMARY),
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
                                let val_rich = if pending {
                                    egui::RichText::new(val_text)
                                        .small()
                                        .color(theme::TEXT_MUTED)
                                } else {
                                    small_mono(val_text).color(theme::TEXT_PRIMARY)
                                };
                                ui.label(val_rich).on_hover_text(&tip);
                                match &entry.readout.value {
                                    CursorReadoutValue::BandMath(bm) => {
                                        if bm.qa_masked {
                                            let detail = if let Some(masked_by) = bm
                                                .qa_masked_by
                                                .filter(|&m| Some(m) != bm.qa_value)
                                                && let Some(trigger) = friendly_qa_reason(
                                                    bm.qa_masked_label.as_deref(),
                                                    Some(masked_by),
                                                ) {
                                                match (
                                                    friendly_qa_reason(
                                                        bm.qa_label.as_deref(),
                                                        bm.qa_value,
                                                    ),
                                                    bm.qa_value,
                                                ) {
                                                    (Some(center), Some(v)) => Some(format!(
                                                        "QA masked: {trigger} edge (center: {center}, QA {v})"
                                                    )),
                                                    _ => {
                                                        Some(format!("QA masked: {trigger} edge"))
                                                    }
                                                }
                                            } else {
                                                friendly_qa_reason(
                                                    bm.qa_label.as_deref(),
                                                    bm.qa_value,
                                                )
                                                .map(|reason| match bm.qa_value {
                                                    Some(v) => {
                                                        format!("QA masked: {reason} (SCL {v})")
                                                    }
                                                    None => format!("QA masked: {reason}"),
                                                })
                                            };
                                            if let Some(detail) = detail {
                                                ui.colored_label(
                                                    WARN_TEXT_COLOR,
                                                    egui::RichText::new(detail).small(),
                                                );
                                            }
                                        }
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
                                                small_mono(ch_summary).color(theme::TEXT_MUTED),
                                            );
                                        }
                                    }
                                    CursorReadoutValue::TemporalDiff(td) => {
                                        ui.label(
                                            small_mono(format!(
                                                "A ({}): {} · B ({}): {}",
                                                td.label_a,
                                                format_diff_epoch_sample(td.sample_a),
                                                td.label_b,
                                                format_diff_epoch_sample(td.sample_b),
                                            ))
                                            .color(theme::TEXT_MUTED),
                                        );
                                    }
                                    _ => {}
                                }
                                if let Some(prov) = &entry.readout.provenance {
                                    let acq_raw = prov
                                        .acquisition_utc
                                        .as_deref()
                                        .unwrap_or(&prov.date_label);
                                    let acq = format_compact_utc_timestamp(acq_raw);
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
                                            .font(egui::FontId::monospace(9.5))
                                            .color(theme::TEXT_MUTED),
                                    );
                                }
                                if entry.supports_scalar_time_series
                                    && compact_button(ui, "Plot 1D Time-Series →")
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
                                    egui::Label::new(
                                        egui::RichText::new(title)
                                            .font(egui::FontId::proportional(11.5))
                                            .strong(),
                                    )
                                    .truncate(),
                                );
                                ui.horizontal_wrapped(|ui| {
                                    if is_selected {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(56, 214, 245),
                                            egui::RichText::new("Highlighted").small(),
                                        );
                                    } else if compact_button(ui, "Highlight").clicked() {
                                        action = Some(InspectPopoverAction::SelectFeature(
                                            hit.feature_ref,
                                        ));
                                    }
                                    if compact_button(ui, "View in Table →")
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
                                    ui.label(small_mono(area_line).color(theme::TEXT_MUTED));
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
                                                ui.label(small_mono(v));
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
                    ui.add_space(4.0);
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
