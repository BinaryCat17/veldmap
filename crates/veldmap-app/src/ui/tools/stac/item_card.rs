//! Individual STAC search result card displaying precomputed scene metadata,
//! 1-click scene recipes, primary COG stream trigger, camera zoom button, and
//! an explicit `▸ Bands (N)` / `▾ Bands (N)` toggle right beside Stream / Zoom.

use eframe::egui;

use crate::stac::{StacCogAuthMode, StacItemView};
use crate::ui::theme;
use crate::ui::widgets::elevated_card_frame;
use crate::ui::{BADGE_CLOUD_COLOR, BADGE_RECIPE_COLOR, SELECTION_ACCENT_COLOR};

use super::{StacUiAction, StacUiState};

pub(super) fn show_item_card(
    ui: &mut egui::Ui,
    idx: usize,
    item: &StacItemView,
    selected: bool,
    state: &mut StacUiState,
    hovered_any: &mut Option<usize>,
    actions: &mut Vec<StacUiAction>,
) {
    let mut frame = elevated_card_frame();
    if selected {
        frame = frame.stroke(egui::Stroke::new(1.5, SELECTION_ACCENT_COLOR));
    }
    let resp = frame
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(selected, egui::RichText::new(&item.id).strong().small())
                    .clicked()
                {
                    actions.push(StacUiAction::SelectItem(idx));
                }
                if let Some(level) = &item.processing_level {
                    let badge_color = if item.is_surface_reflectance {
                        BADGE_RECIPE_COLOR
                    } else {
                        BADGE_CLOUD_COLOR
                    };
                    ui.colored_label(badge_color, egui::RichText::new(level).small().strong());
                }
                if let Some(platform) = &item.platform {
                    ui.label(
                        egui::RichText::new(platform)
                            .small()
                            .color(theme::TEXT_MUTED),
                    );
                }
            });
            if let Some(meta_line) = &item.meta_line {
                ui.label(
                    egui::RichText::new(meta_line)
                        .small()
                        .color(theme::TEXT_MUTED),
                );
            }

            let bands_expanded = state.is_item_bands_expanded(&item.id);
            ui.horizontal_wrapped(|ui| {
                if let Some(asset) = &item.preferred_cog
                    && ui
                        .small_button(format!("Stream {}", asset.key))
                        .on_hover_text("Stream primary Cloud-Optimized GeoTIFF asset")
                        .clicked()
                {
                    actions.push(StacUiAction::StreamCog(asset.to_stream_spec(
                        format!("{} ({})", item.id, asset.key),
                        StacCogAuthMode::FromSearchResult,
                        item.self_href.clone(),
                    )));
                }
                if let Some(bounds) = item.zoom_bounds
                    && ui
                        .small_button("Zoom")
                        .on_hover_text("Fly camera to scene footprint")
                        .clicked()
                {
                    actions.push(StacUiAction::ZoomToExtent(bounds));
                }
                if !item.cog_assets.is_empty() {
                    let toggle_lbl = if bands_expanded {
                        format!("▾ Bands ({})", item.cog_assets.len())
                    } else {
                        format!("▸ Bands ({})", item.cog_assets.len())
                    };
                    if ui
                        .selectable_label(bands_expanded, egui::RichText::new(toggle_lbl).small())
                        .on_hover_text("Show or hide individual streamable COG band assets")
                        .clicked()
                    {
                        state.toggle_item_bands(&item.id);
                    }
                }
            });

            if !item.recipes.is_empty() {
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    for recipe in &item.recipes {
                        if ui
                            .small_button(&recipe.button_label)
                            .on_hover_text(&recipe.tooltip)
                            .clicked()
                        {
                            actions.push(StacUiAction::OpenRecipe {
                                title: format!("{} · {}", item.id, recipe.short_label),
                                recipe_id: recipe.recipe_id.clone(),
                                qa_schema: recipe.qa_schema.clone(),
                                auth_mode: StacCogAuthMode::FromSearchResult,
                                bands: recipe.bands.clone(),
                                qa: recipe.qa.clone(),
                            });
                        }
                    }
                });
            }

            if bands_expanded && !item.cog_assets.is_empty() {
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    for asset in &item.cog_assets {
                        let label = match asset.gsd {
                            Some(gsd) if gsd.is_finite() && gsd >= 1.0 => {
                                format!("{} ({gsd:.0}m)", asset.key)
                            }
                            Some(gsd) if gsd.is_finite() && gsd > 0.0 => {
                                format!("{} ({:.0}cm)", asset.key, gsd * 100.0)
                            }
                            _ => asset.key.clone(),
                        };
                        let tip = asset.title.as_deref().unwrap_or(&asset.key);
                        if ui.small_button(label).on_hover_text(tip).clicked() {
                            actions.push(StacUiAction::StreamCog(asset.to_stream_spec(
                                format!("{} ({})", item.id, asset.key),
                                StacCogAuthMode::FromSearchResult,
                                item.self_href.clone(),
                            )));
                        }
                    }
                });
            }
        })
        .response;
    if resp.contains_pointer() {
        *hovered_any = Some(idx);
    }
}
