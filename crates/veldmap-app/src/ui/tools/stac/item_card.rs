//! Individual STAC search result card displaying precomputed scene metadata,
//! 1-click scene recipes, primary COG stream trigger, camera zoom button, and
//! an explicit `▸ Bands (N)` / `▾ Bands (N)` toggle right beside Stream / Zoom.

use eframe::egui;

use crate::stac::{StacCogAuthMode, StacItemView};
use crate::ui::theme;
use crate::ui::widgets::{compact_button, elevated_card_frame};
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
            let headline = item.meta_line.as_deref().unwrap_or(&item.id);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(selected, egui::RichText::new(headline).strong())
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
            if item.meta_line.is_some() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&item.id)
                            .font(egui::FontId::proportional(10.5))
                            .color(theme::TEXT_MUTED),
                    )
                    .truncate(),
                )
                .on_hover_text(&item.id);
            }

            let bands_expanded = state.is_item_bands_expanded(&item.id);
            let true_color_recipe = item.recipes.iter().find(|r| {
                r.recipe_id.eq_ignore_ascii_case("true_color")
                    || r.short_label.eq_ignore_ascii_case("True Color")
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if let Some(asset) = &item.preferred_cog {
                    let primary_lbl = if asset.key.eq_ignore_ascii_case("visual")
                        || asset.key.eq_ignore_ascii_case("true_color")
                    {
                        "True Color".to_owned()
                    } else {
                        format!("Stream {}", asset.key)
                    };
                    if compact_button(ui, primary_lbl)
                        .on_hover_text(format!(
                            "Stream primary Cloud-Optimized GeoTIFF asset ({})",
                            asset.key
                        ))
                        .clicked()
                    {
                        actions.push(StacUiAction::StreamCog(asset.to_stream_spec(
                            format!("{} ({})", item.id, asset.key),
                            StacCogAuthMode::FromSearchResult,
                            item.self_href.clone(),
                        )));
                    }
                } else if let Some(recipe) = true_color_recipe
                    && compact_button(ui, "True Color")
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

                if !item.recipes.is_empty() {
                    ui.menu_button(egui::RichText::new("Open as ▾").small(), |ui| {
                        ui.set_min_width(156.0);
                        for recipe in &item.recipes {
                            if ui
                                .button(&recipe.button_label)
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
                                ui.close();
                            }
                        }
                    })
                    .response
                    .on_hover_text("Open this scene as a spectral index or false-color composite");
                }

                if let Some(bounds) = item.zoom_bounds
                    && compact_button(ui, "Zoom")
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
                        if compact_button(ui, label).on_hover_text(tip).clicked() {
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
