//! Presentation-only centered Export Cartographic PNG options modal
//! supporting both quick in-place viewport overlays and printable framed map
//! templates.

use eframe::egui;

use crate::export::{
    CartographicExportOptions, ExportMapLayout, ExportScaleFactor, preflight_png_export_bounds,
};
use crate::ui::widgets::{primary_button, segmented_control, small_mono};
use crate::ui::{WARN_TEXT_COLOR, theme};

/// User action emitted by [`show_export_png_window`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExportPngUiAction {
    SaveAs,
    ResetCaption,
}

/// Read-only status inputs for [`show_export_png_window`].
#[derive(Clone, Copy)]
pub(crate) struct ExportPngWindowInputs<'a> {
    pub(crate) viewport_px: Option<(u32, u32)>,
    pub(crate) has_colorbar: bool,
    pub(crate) has_legend: bool,
    pub(crate) has_kpi_table: bool,
    pub(crate) kpi_table_title: Option<&'a str>,
    pub(crate) provenance_preview: Option<&'a str>,
    pub(crate) crs_preview: Option<&'a str>,
    pub(crate) busy: bool,
    pub(crate) last_notice: Option<&'a str>,
}

fn paint_export_layout_preview(
    ui: &mut egui::Ui,
    options: &CartographicExportOptions,
    inputs: ExportPngWindowInputs<'_>,
) {
    let is_template = options.layout == ExportMapLayout::PrintableTemplate;
    let preview_w = ui.available_width().clamp(220.0, 356.0);
    let preview_h = 84.0;
    let (outer_rect, _) =
        ui.allocate_exact_size(egui::vec2(preview_w, preview_h), egui::Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(outer_rect, theme::RADIUS_CONTROL, theme::INPUT_WELL_BG);
    painter.rect_stroke(
        outer_rect,
        theme::RADIUS_CONTROL,
        egui::Stroke::new(1.0, theme::HAIRLINE_BORDER),
        egui::StrokeKind::Inside,
    );

    let (vp_w, vp_h) = inputs.viewport_px.unwrap_or((16, 10));
    let vp_aspect = (vp_w.max(1) as f32 / vp_h.max(1) as f32).clamp(0.6, 2.4);
    let legend_on = options.include_colorbar
        && if is_template {
            inputs.has_legend
        } else {
            inputs.has_colorbar
        };
    let kpi_on = is_template && options.include_kpi_table && inputs.has_kpi_table;

    let sheet_max_h = preview_h - 14.0;
    let sheet_aspect = if is_template && (legend_on || kpi_on) {
        (vp_aspect + 0.48).clamp(1.1, 2.8)
    } else {
        vp_aspect
    };
    let mut sheet_h = sheet_max_h;
    let mut sheet_w = sheet_h * sheet_aspect;
    let max_sheet_w = preview_w - 20.0;
    if sheet_w > max_sheet_w {
        sheet_w = max_sheet_w;
        sheet_h = (sheet_w / sheet_aspect).clamp(32.0, sheet_max_h);
    }
    let sheet_rect =
        egui::Rect::from_center_size(outer_rect.center(), egui::vec2(sheet_w, sheet_h));

    let sheet_bg = if is_template {
        egui::Color32::from_rgb(28, 34, 44)
    } else {
        egui::Color32::from_rgb(20, 30, 42)
    };
    painter.rect_filled(sheet_rect, 3.0, sheet_bg);
    painter.rect_stroke(
        sheet_rect,
        3.0,
        egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG),
        egui::StrokeKind::Inside,
    );

    let badge_fill = egui::Color32::from_rgba_unmultiplied(15, 20, 28, 220);
    let badge_stroke = egui::Stroke::new(0.8, theme::ACTIVE_BORDER);
    let accent_fill = theme::ACCENT_PRIMARY.gamma_multiply(0.45);
    let label_font = egui::FontId::proportional(8.0);

    if is_template {
        let pad = 4.0;
        let header_h = if options.include_caption { 10.0 } else { 0.0 };
        let footer_h = if options.include_scale_bar || options.include_crs_badge {
            9.0
        } else {
            0.0
        };
        let sidebar_w = if legend_on || kpi_on {
            (sheet_w * 0.28).clamp(24.0, 56.0)
        } else {
            0.0
        };

        if options.include_caption {
            let hdr = egui::Rect::from_min_max(
                egui::pos2(sheet_rect.left() + pad, sheet_rect.top() + pad),
                egui::pos2(sheet_rect.right() - pad, sheet_rect.top() + pad + header_h),
            );
            painter.rect_filled(hdr, 2.0, badge_fill);
            painter.text(
                egui::pos2(hdr.left() + 3.0, hdr.center().y),
                egui::Align2::LEFT_CENTER,
                "Title",
                label_font.clone(),
                theme::TEXT_PRIMARY,
            );
        }

        let mid_top = sheet_rect.top() + pad + if header_h > 0.0 { header_h + 2.5 } else { 0.0 };
        let mid_bottom =
            sheet_rect.bottom() - pad - if footer_h > 0.0 { footer_h + 2.5 } else { 0.0 };
        let map_right = sheet_rect.right()
            - pad
            - if sidebar_w > 0.0 {
                sidebar_w + 3.0
            } else {
                0.0
            };
        let map_rect = egui::Rect::from_min_max(
            egui::pos2(sheet_rect.left() + pad, mid_top),
            egui::pos2(
                map_right.max(sheet_rect.left() + pad + 16.0),
                mid_bottom.max(mid_top + 12.0),
            ),
        );
        painter.rect_filled(map_rect, 2.0, egui::Color32::from_rgb(24, 44, 62));
        painter.rect_stroke(map_rect, 2.0, badge_stroke, egui::StrokeKind::Inside);
        painter.text(
            map_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Map Frame",
            label_font.clone(),
            theme::TEXT_MUTED,
        );

        if sidebar_w > 0.0 {
            let side_rect = egui::Rect::from_min_max(
                egui::pos2(map_rect.right() + 3.0, mid_top),
                egui::pos2(sheet_rect.right() - pad, mid_bottom),
            );
            if legend_on && kpi_on {
                let split_y = side_rect.center().y;
                let leg_r = egui::Rect::from_min_max(
                    side_rect.min,
                    egui::pos2(side_rect.right(), split_y - 1.0),
                );
                let kpi_r = egui::Rect::from_min_max(
                    egui::pos2(side_rect.left(), split_y + 1.0),
                    side_rect.max,
                );
                painter.rect_filled(leg_r, 2.0, accent_fill);
                painter.text(
                    leg_r.center(),
                    egui::Align2::CENTER_CENTER,
                    "Legend",
                    label_font.clone(),
                    theme::TEXT_PRIMARY,
                );
                painter.rect_filled(kpi_r, 2.0, badge_fill);
                painter.text(
                    kpi_r.center(),
                    egui::Align2::CENTER_CENTER,
                    "Table",
                    label_font.clone(),
                    theme::TEXT_MUTED,
                );
            } else {
                painter.rect_filled(
                    side_rect,
                    2.0,
                    if legend_on { accent_fill } else { badge_fill },
                );
                painter.text(
                    side_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    if legend_on { "Legend" } else { "Table" },
                    label_font.clone(),
                    theme::TEXT_PRIMARY,
                );
            }
        }

        if options.include_north_arrow {
            let c = egui::pos2(map_rect.right() - 7.0, map_rect.top() + 7.0);
            painter.circle_filled(c, 4.5, badge_fill);
            painter.circle_stroke(c, 4.5, badge_stroke);
            painter.text(
                c,
                egui::Align2::CENTER_CENTER,
                "N",
                label_font.clone(),
                theme::TEXT_PRIMARY,
            );
        }

        if footer_h > 0.0 {
            let foot_top = sheet_rect.bottom() - pad - footer_h;
            if options.include_scale_bar {
                let sb = egui::Rect::from_min_max(
                    egui::pos2(sheet_rect.left() + pad, foot_top),
                    egui::pos2(
                        (sheet_rect.left() + pad + 36.0).min(sheet_rect.center().x),
                        sheet_rect.bottom() - pad,
                    ),
                );
                painter.rect_filled(sb, 1.5, badge_fill);
                painter.text(
                    sb.center(),
                    egui::Align2::CENTER_CENTER,
                    "Scale",
                    label_font.clone(),
                    theme::TEXT_MUTED,
                );
            }
            if options.include_crs_badge {
                let crs = egui::Rect::from_min_max(
                    egui::pos2(
                        (sheet_rect.right() - pad - 36.0).max(sheet_rect.center().x + 2.0),
                        foot_top,
                    ),
                    egui::pos2(sheet_rect.right() - pad, sheet_rect.bottom() - pad),
                );
                painter.rect_filled(crs, 1.5, badge_fill);
                painter.text(
                    crs.center(),
                    egui::Align2::CENTER_CENTER,
                    "CRS",
                    label_font,
                    theme::TEXT_MUTED,
                );
            }
        }
    } else {
        painter.text(
            sheet_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Viewport Map",
            label_font.clone(),
            theme::TEXT_MUTED,
        );
        if options.include_caption {
            let cap = egui::Rect::from_min_size(
                egui::pos2(sheet_rect.left() + 4.0, sheet_rect.top() + 4.0),
                egui::vec2((sheet_w * 0.44).min(64.0), 10.0),
            );
            painter.rect_filled(cap, 2.0, badge_fill);
            painter.text(
                cap.center(),
                egui::Align2::CENTER_CENTER,
                "Title",
                label_font.clone(),
                theme::TEXT_PRIMARY,
            );
        }
        if options.include_north_arrow {
            let c = egui::pos2(sheet_rect.right() - 8.0, sheet_rect.top() + 8.0);
            painter.circle_filled(c, 4.5, badge_fill);
            painter.circle_stroke(c, 4.5, badge_stroke);
            painter.text(
                c,
                egui::Align2::CENTER_CENTER,
                "N",
                label_font.clone(),
                theme::TEXT_PRIMARY,
            );
        }
        if options.include_scale_bar {
            let sb = egui::Rect::from_min_size(
                egui::pos2(sheet_rect.left() + 4.0, sheet_rect.bottom() - 12.0),
                egui::vec2(32.0, 8.0),
            );
            painter.rect_filled(sb, 1.5, badge_fill);
            painter.text(
                sb.center(),
                egui::Align2::CENTER_CENTER,
                "Scale",
                label_font.clone(),
                theme::TEXT_MUTED,
            );
        }
        if legend_on {
            let cb = egui::Rect::from_min_size(
                egui::pos2(sheet_rect.right() - 42.0, sheet_rect.bottom() - 14.0),
                egui::vec2(38.0, 10.0),
            );
            painter.rect_filled(cb, 1.5, accent_fill);
            painter.text(
                cb.center(),
                egui::Align2::CENTER_CENTER,
                "Legend",
                label_font,
                theme::TEXT_PRIMARY,
            );
        }
    }
}

/// Render the centered Export Cartographic PNG options modal when `*open` is
/// `true`, returning `(action, modal_rect)` so headless UI tests assert finite
/// modal bounds directly.
pub(crate) fn show_export_png_window(
    ctx: &egui::Context,
    open: &mut bool,
    options: &mut CartographicExportOptions,
    inputs: ExportPngWindowInputs<'_>,
) -> (Option<ExportPngUiAction>, Option<egui::Rect>) {
    if !*open {
        return (None, None);
    }
    let mut action = None;
    let mut close_requested = false;
    let scrim = theme::modal_backdrop_scrim(ctx, "export_png");
    if scrim.clicked && !inputs.busy {
        close_requested = true;
    }
    if !inputs.busy && theme::modal_escape_pressed(ctx) {
        close_requested = true;
    }

    let resp = egui::Window::new("Export Cartographic PNG")
        .id(egui::Id::unique("export_png_modal"))
        .order(egui::Order::Middle)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .default_width(368.0)
        .frame(theme::modal_card_frame())
        .show(ctx, |ui| {
            ui.set_width(356.0);
            if theme::show_modal_header(
                ui,
                "Export Cartographic PNG",
                "Close Export PNG (Esc)",
                !inputs.busy,
            ) {
                close_requested = true;
            }
            ui.separator();
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label("Layout:");
                ui.selectable_value(
                    &mut options.layout,
                    ExportMapLayout::ViewportOverlay,
                    "Viewport Overlay",
                );
                ui.selectable_value(
                    &mut options.layout,
                    ExportMapLayout::PrintableTemplate,
                    "Printable Template",
                );
            });
            ui.horizontal(|ui| {
                ui.label("Scale:");
                if let Some(next_scale) = segmented_control(
                    ui,
                    options.scale_factor,
                    &[
                        (
                            ExportScaleFactor::Screen1x,
                            ExportScaleFactor::Screen1x.label(),
                        ),
                        (
                            ExportScaleFactor::Print2x,
                            ExportScaleFactor::Print2x.label(),
                        ),
                    ],
                ) {
                    options.scale_factor = next_scale;
                }
            });
            ui.add_space(4.0);
            paint_export_layout_preview(ui, options, inputs);
            ui.add_space(4.0);
            let is_template = options.layout == ExportMapLayout::PrintableTemplate;
            ui.weak(if is_template {
                "Framed map sheet with non-overlapping legend and metadata cards:"
            } else {
                "Map overlays drawn directly onto the exported view:"
            });
            let bounds_preview = inputs.viewport_px.map(|vp_px| {
                preflight_png_export_bounds(
                    vp_px,
                    ctx.pixels_per_point(),
                    options,
                    inputs.has_legend,
                    inputs.has_kpi_table,
                    inputs.provenance_preview.is_some(),
                )
            });
            let bounds_err = bounds_preview.as_ref().and_then(|res| res.as_ref().err());
            if let Some((w, h)) = inputs.viewport_px {
                let scale = options.scale_factor.multiplier();
                let dim_text = if scale > 1 {
                    format!(
                        "Viewport size: {w} × {h} px · Output: {} × {} px ({})",
                        w.saturating_mul(scale),
                        h.saturating_mul(scale),
                        options.scale_factor.label(),
                    )
                } else {
                    format!("Viewport size: {w} × {h} px")
                };
                ui.label(small_mono(dim_text).color(theme::TEXT_MUTED));
                if is_template && let Some(Ok(preview)) = bounds_preview.as_ref() {
                    ui.label(
                        small_mono(format!(
                            "Framed sheet: {} × {} px",
                            preview.out_width, preview.out_height
                        ))
                        .color(theme::TEXT_MUTED),
                    );
                }
            }
            if let Some(err) = bounds_err {
                let hint = if options.scale_factor == ExportScaleFactor::Print2x {
                    format!("{err}. Switch Scale to 1× Screen or reduce the window size.")
                } else {
                    format!("{err}. Reduce the window size to export.")
                };
                ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(hint).small());
            }
            ui.add_space(4.0);

            ui.checkbox(&mut options.include_scale_bar, "Metric scale bar");
            ui.checkbox(
                &mut options.include_north_arrow,
                "North arrow (heading-rotated)",
            );
            let legend_enabled = if is_template {
                inputs.has_legend
            } else {
                inputs.has_colorbar
            };
            let legend_label = if is_template {
                "Legend (colorbar & vector swatches)"
            } else {
                "Scientific / Band Math colorbar"
            };
            ui.add_enabled(
                legend_enabled,
                egui::Checkbox::new(&mut options.include_colorbar, legend_label),
            );
            if is_template {
                let kpi_label = match inputs.kpi_table_title {
                    Some(title) => format!("Summary table ({title})"),
                    None => "Summary table (no active table)".to_owned(),
                };
                ui.add_enabled(
                    inputs.has_kpi_table,
                    egui::Checkbox::new(&mut options.include_kpi_table, kpi_label),
                );
                ui.checkbox(
                    &mut options.include_crs_badge,
                    "CRS & datum provenance badge",
                );
            }
            ui.checkbox(
                &mut options.include_caption,
                if is_template {
                    "Map title & acquisition provenance"
                } else {
                    "Acquisition date / title badge"
                },
            );
            if options.include_caption {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut options.caption_text)
                            .desired_width(250.0)
                            .hint_text("e.g. Sentinel-2 L2A · 2026-11-27 UTC"),
                    );
                    if ui
                        .small_button("Reset")
                        .on_hover_text("Restore automatic title from active layer & date")
                        .clicked()
                    {
                        action = Some(ExportPngUiAction::ResetCaption);
                    }
                });
            }
            if is_template {
                if options.include_caption
                    && let Some(prov) = inputs.provenance_preview
                {
                    ui.weak(prov);
                }
                if options.include_crs_badge
                    && let Some(crs) = inputs.crs_preview
                {
                    ui.weak(crs);
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let can_save = !inputs.busy && bounds_err.is_none();
                let save_clicked = ui
                    .add_enabled_ui(can_save, |ui| primary_button(ui, "Save PNG…"))
                    .inner
                    .clicked();
                if can_save && save_clicked {
                    action = Some(ExportPngUiAction::SaveAs);
                }
                if inputs.busy {
                    ui.spinner();
                    ui.weak("Exporting…");
                }
            });
            if let Some(note) = inputs.last_notice {
                ui.separator();
                ui.weak(note);
            }
        });
    if let Some(ref r) = resp {
        theme::raise_modal_layer(ctx, scrim.layer_id, r.response.layer_id);
    }
    if close_requested && !inputs.busy {
        *open = false;
    }
    let rect = resp.map(|r| r.response.rect);
    (action, rect)
}

#[cfg(test)]
#[path = "export_png_tests.rs"]
mod tests;
