//! STAC catalog preset / named profile selector, inline collection override,
//! 1-click date-range preset chips (`30d` | `90d` | `1y` | `Custom`), `sortby`,
//! cloud/limit filters, primary Search trigger, and error banner.

use eframe::egui;

use crate::stac::{
    StacCatalogPreset, StacSearchRequest, StacSortOption, StacViewSnapshot,
    rolling_days_utc_interval,
};
use crate::ui::dialogs::settings::SettingsTab;
use crate::ui::theme;
use crate::ui::widgets::{compact_button, primary_button, segmented_control, small_mono};
use crate::ui::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR, WorkspaceCommand};

use super::{StacDatePreset, StacUiAction, StacUiState};

/// Format a rolling RFC3339 STAC datetime interval (`YYYY-MM-DDTHH:MM:SSZ/YYYY-MM-DDTHH:MM:SSZ`)
/// into a clean human-readable `YYYY-MM-DD → YYYY-MM-DD` summary.
fn format_preset_date_summary(interval: &str) -> String {
    let trimmed = interval.trim();
    if let Some((start, end)) = trimmed.split_once('/') {
        let s_date = start.split('T').next().unwrap_or(start).trim();
        let e_date = end.split('T').next().unwrap_or(end).trim();
        if !s_date.is_empty() && !e_date.is_empty() {
            return format!("{s_date} → {e_date}");
        }
    }
    trimmed.to_owned()
}

fn selected_preset_label(preset: StacCatalogPreset, stac: &StacViewSnapshot<'_>) -> String {
    match preset {
        StacCatalogPreset::Builtin(_) => preset.builtin_label(),
        StacCatalogPreset::CustomProfile(idx) => stac
            .custom_profiles
            .get(idx)
            .map_or_else(|| "Custom STAC Profile".to_owned(), |p| p.name.clone()),
    }
}

fn collection_hint(preset: StacCatalogPreset, stac: &StacViewSnapshot<'_>) -> String {
    let default_col = match preset {
        StacCatalogPreset::Builtin(_) => preset.default_collection(),
        StacCatalogPreset::CustomProfile(idx) => stac
            .custom_profiles
            .get(idx)
            .map_or("", |p| p.default_collection.as_str()),
    };
    if default_col.is_empty() {
        "Collection ID (optional)".to_owned()
    } else {
        format!("{default_col} (default)")
    }
}

pub(super) fn show_search_form(
    ui: &mut egui::Ui,
    stac: &StacViewSnapshot<'_>,
    state: &mut StacUiState,
    actions: &mut Vec<StacUiAction>,
) {
    if let StacCatalogPreset::CustomProfile(idx) = state.preset
        && idx >= stac.custom_profiles.len()
        && !stac.custom_profiles.is_empty()
    {
        state.preset = StacCatalogPreset::CustomProfile(0);
    }

    ui.strong("Catalog & Filters");
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        let selected = selected_preset_label(state.preset, stac);
        egui::ComboBox::from_id_salt("stac_catalog_preset")
            .selected_text(selected)
            .width((ui.available_width() - 74.0).max(120.0))
            .show_ui(ui, |ui| {
                for &preset in StacCatalogPreset::builtin_presets() {
                    ui.selectable_value(&mut state.preset, preset, preset.builtin_label());
                }
                if stac.custom_profiles.is_empty() {
                    ui.selectable_value(
                        &mut state.preset,
                        StacCatalogPreset::CustomProfile(0),
                        "Custom STAC Profile…",
                    );
                } else {
                    for profile in &stac.custom_profiles {
                        ui.selectable_value(
                            &mut state.preset,
                            StacCatalogPreset::CustomProfile(profile.index),
                            format!("Custom: {}", profile.name),
                        );
                    }
                }
            });
        if compact_button(ui, "Profiles…")
            .on_hover_text("Manage named Custom STAC profiles and credentials in Settings")
            .clicked()
        {
            actions.push(StacUiAction::Workspace(WorkspaceCommand::OpenSettings(
                SettingsTab::StacCatalogs,
            )));
        }
    });

    let custom_ready = match state.preset {
        StacCatalogPreset::CustomProfile(idx) => {
            stac.custom_profiles.get(idx).is_some_and(|p| p.configured)
        }
        _ => true,
    };

    if state.preset.is_custom() && !custom_ready {
        ui.colored_label(
            WARN_TEXT_COLOR,
            egui::RichText::new("Configure a Custom STAC profile in Settings → STAC Catalogs.")
                .small(),
        );
    }

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Collection:").small());
        ui.add(
            egui::TextEdit::singleline(&mut state.collection_override)
                .desired_width(ui.available_width())
                .hint_text(collection_hint(state.preset, stac)),
        );
    });

    if state.preset.supports_temporal_and_cloud_filters() {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Date range:").small());
            if let Some(next) = segmented_control(
                ui,
                state.date_preset,
                &[
                    (StacDatePreset::Any, "Any"),
                    (StacDatePreset::Days30, "30d"),
                    (StacDatePreset::Days90, "90d"),
                    (StacDatePreset::Year1, "1y"),
                    (StacDatePreset::Custom, "Custom"),
                ],
            ) {
                state.date_preset = next;
                match next {
                    StacDatePreset::Any => state.datetime_input.clear(),
                    StacDatePreset::Days30 => state.datetime_input = rolling_days_utc_interval(30),
                    StacDatePreset::Days90 => state.datetime_input = rolling_days_utc_interval(90),
                    StacDatePreset::Year1 => state.datetime_input = rolling_days_utc_interval(365),
                    StacDatePreset::Custom => {}
                }
            }
        });
        match state.date_preset {
            StacDatePreset::Any => {
                ui.label(
                    egui::RichText::new("Any date (no temporal filter)")
                        .small()
                        .color(theme::TEXT_MUTED),
                );
            }
            StacDatePreset::Days30 | StacDatePreset::Days90 | StacDatePreset::Year1 => {
                ui.label(
                    small_mono(format_preset_date_summary(&state.datetime_input))
                        .color(theme::TEXT_MUTED),
                )
                .on_hover_text(&state.datetime_input);
            }
            StacDatePreset::Custom => {
                ui.add(
                    egui::TextEdit::singleline(&mut state.datetime_input)
                        .desired_width(ui.available_width())
                        .hint_text("YYYY-MM-DD/YYYY-MM-DD (optional)"),
                );
            }
        }

        ui.horizontal(|ui| {
            ui.checkbox(&mut state.filter_clouds, "Max cloud %:");
            ui.add_enabled(
                state.filter_clouds,
                egui::Slider::new(&mut state.max_cloud_cover, 0.0..=100.0).fixed_decimals(0),
            );
        });

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Sort:").small());
            egui::ComboBox::from_id_salt("stac_sort_by")
                .selected_text(egui::RichText::new(state.sort_by.label()).small())
                .width(142.0)
                .show_ui(ui, |ui| {
                    for opt in StacSortOption::ALL {
                        ui.selectable_value(&mut state.sort_by, opt, opt.label());
                    }
                });
            ui.label(egui::RichText::new("Limit:").small());
            ui.add(egui::DragValue::new(&mut state.limit).range(1..=100));
        });
    } else {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Page size:").small());
            ui.add(egui::Slider::new(&mut state.limit, 1..=100));
        });
    }

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if stac.is_searching {
            if ui.button("Cancel Search").clicked() {
                actions.push(StacUiAction::CancelSearch);
            }
            ui.spinner();
        } else {
            let search_clicked = ui
                .add_enabled_ui(custom_ready, |ui| primary_button(ui, "Search"))
                .inner
                .on_hover_text(if stac.has_aoi {
                    "Search STAC catalog within active AOI"
                } else {
                    "Search STAC catalog (automatically uses current viewport as AOI)"
                })
                .clicked();
            if search_clicked {
                actions.push(StacUiAction::Search(StacSearchRequest {
                    preset: state.preset,
                    collection_override: state.collection_override.clone(),
                    datetime_input: state.datetime_input.clone(),
                    filter_clouds: state.filter_clouds,
                    max_cloud_cover: state.max_cloud_cover,
                    sort_by: state.sort_by,
                    limit: state.limit,
                }));
            }
        }
        if !stac.items.is_empty() && ui.small_button("Clear Results").clicked() {
            actions.push(StacUiAction::ClearResults);
        }
    });

    if let Some(err) = stac.last_error {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
            if ui.small_button("Dismiss").clicked() {
                actions.push(StacUiAction::DismissError);
            }
        });
    }
}
