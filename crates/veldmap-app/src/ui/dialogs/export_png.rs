//! Presentation-only centered Export Cartographic PNG options modal
//! supporting both quick in-place viewport overlays and printable framed map
//! templates.

use eframe::egui;

use crate::export::{CartographicExportOptions, ExportMapLayout};
use crate::ui::theme;
use crate::ui::widgets::{primary_button, small_mono};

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
            ui.add_space(4.0);
            let is_template = options.layout == ExportMapLayout::PrintableTemplate;
            ui.weak(if is_template {
                "Framed map sheet with non-overlapping legend and metadata cards:"
            } else {
                "Map overlays drawn directly onto the exported view:"
            });
            if let Some((w, h)) = inputs.viewport_px {
                ui.label(
                    small_mono(format!("Viewport size: {w} × {h} px")).color(theme::TEXT_MUTED),
                );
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
                let save_clicked = ui
                    .add_enabled_ui(!inputs.busy, |ui| primary_button(ui, "Save PNG…"))
                    .inner
                    .clicked();
                if save_clicked {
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
