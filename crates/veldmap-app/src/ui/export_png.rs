//! Presentation-only floating Export Cartographic PNG options window
//! supporting both quick in-place viewport overlays and printable framed map
//! templates.

use eframe::egui;

use crate::export::{CartographicExportOptions, ExportMapLayout};

/// User action emitted by [`show_export_png_window`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExportPngUiAction {
    SaveAs,
    ResetCaption,
}

/// Read-only status inputs for [`show_export_png_window`].
#[derive(Clone, Copy)]
pub(crate) struct ExportPngWindowInputs<'a> {
    pub(crate) has_colorbar: bool,
    pub(crate) has_legend: bool,
    pub(crate) has_kpi_table: bool,
    pub(crate) kpi_table_title: Option<&'a str>,
    pub(crate) provenance_preview: Option<&'a str>,
    pub(crate) crs_preview: Option<&'a str>,
    pub(crate) busy: bool,
    pub(crate) last_notice: Option<&'a str>,
}

/// Render the floating Export Cartographic PNG options modal when `*open` is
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
    let mut window_open = *open;
    let resp = egui::Window::new("Export Cartographic PNG")
        .open(&mut window_open)
        .resizable(false)
        .default_width(340.0)
        .show(ctx, |ui| {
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
            ui.add_space(4.0);
            let is_template = options.layout == ExportMapLayout::PrintableTemplate;
            ui.weak(if is_template {
                "Framed sheet blitting the map 1:1 with non-overlapping cards:"
            } else {
                "Cartographic overlays composited off the UI thread:"
            });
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
                    Some(title) => format!("KPI summary table ({title})"),
                    None => "KPI summary table (no active table)".to_owned(),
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
                if ui
                    .add_enabled(!inputs.busy, egui::Button::new("Save PNG…"))
                    .clicked()
                {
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
    *open = window_open;
    let rect = resp.map(|r| r.response.rect);
    (action, rect)
}

#[cfg(test)]
#[path = "export_png_tests.rs"]
mod tests;
