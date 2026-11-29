//! Basemap tab inside the unified Settings modal (NASA GIBS daily date and
//! Custom XYZ / TMS tile source configuration).

use eframe::egui;

use crate::storage::settings::{
    AppSettings, BasemapSelection, CUSTOM_MAX_LEVEL_RANGE, validate_gibs_date,
};
use crate::ui::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

use super::SettingsWindowState;

pub(super) struct BasemapTabValidation {
    pub(super) date_valid: bool,
    pub(super) custom_valid: bool,
}

fn show_gibs_section(ui: &mut egui::Ui, state: &mut SettingsWindowState) -> bool {
    ui.heading("NASA GIBS Daily Imagery");
    ui.horizontal(|ui| {
        ui.label("VIIRS Date (UTC YYYY-MM-DD):");
        ui.add(
            egui::TextEdit::singleline(&mut state.draft.gibs_date)
                .desired_width(110.0)
                .hint_text("2024-07-01"),
        );
    });
    let date_valid = validate_gibs_date(&state.draft.gibs_date);
    if !date_valid {
        ui.label(
            egui::RichText::new("Enter a valid YYYY-MM-DD date (e.g. 2024-07-01).")
                .color(WARN_TEXT_COLOR)
                .small(),
        );
    }
    date_valid
}

fn show_custom_xyz_section(
    ui: &mut egui::Ui,
    settings: &AppSettings,
    state: &mut SettingsWindowState,
) -> bool {
    ui.heading("Custom XYZ / TMS Tile Source");
    if state.draft.active_basemap == BasemapSelection::CustomXyz
        && settings.active_basemap != BasemapSelection::CustomXyz
    {
        ui.label(
            egui::RichText::new(
                "Enter a valid URL template below, then click Apply & Save or Use Custom XYZ.",
            )
            .weak()
            .small(),
        );
    }
    egui::Grid::new("custom_xyz_grid")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Name:");
            ui.add(
                egui::TextEdit::singleline(&mut state.draft.custom_xyz.name).desired_width(260.0),
            );
            ui.end_row();

            ui.label("URL template:");
            ui.add(
                egui::TextEdit::singleline(&mut state.draft.custom_xyz.url_template)
                    .desired_width(260.0)
                    .hint_text("https://{s}.host/{z}/{x}/{y}.png?key={key}"),
            );
            ui.end_row();

            ui.label("API key (optional):");
            ui.add(
                egui::TextEdit::singleline(&mut state.draft.custom_xyz.api_key)
                    .password(true)
                    .desired_width(260.0)
                    .hint_text("Substituted for {key} / {api_key}"),
            );
            ui.end_row();

            ui.label("Attribution:");
            ui.add(
                egui::TextEdit::singleline(&mut state.draft.custom_xyz.attribution)
                    .desired_width(260.0)
                    .hint_text("Data provider credit"),
            );
            ui.end_row();

            ui.label("Max zoom:");
            ui.add(egui::Slider::new(
                &mut state.draft.custom_xyz.max_level,
                CUSTOM_MAX_LEVEL_RANGE,
            ));
            ui.end_row();
        });

    ui.checkbox(
        &mut state.draft.custom_xyz.tms_flip_y,
        "TMS Y-axis flip (invert {y} from south-up)",
    );

    let show_custom_err = state.draft.active_basemap == BasemapSelection::CustomXyz
        || !state.draft.custom_xyz.url_template.trim().is_empty();
    match state.custom_validation() {
        Ok(()) => true,
        Err(err) => {
            if show_custom_err {
                ui.label(egui::RichText::new(err).color(ERROR_TEXT_COLOR).small());
            }
            false
        }
    }
}

pub(super) fn show_basemap_tab(
    ui: &mut egui::Ui,
    settings: &AppSettings,
    offline_locked: bool,
    state: &mut SettingsWindowState,
) -> BasemapTabValidation {
    ui.heading("Network & Offline Mode");
    if offline_locked {
        let mut locked_val = true;
        ui.add_enabled(
            false,
            egui::Checkbox::new(&mut locked_val, "Offline Mode (air-gap locked)"),
        )
        .on_disabled_hover_text(
            "Launched with --offline or VELDMAP_OFFLINE=1; networking is permanently disabled for this session.",
        );
    } else {
        ui.checkbox(
            &mut state.draft.offline_mode,
            "Offline Mode (disable HTTP fetches, keep warm SQLite caches)",
        );
    }
    ui.separator();
    let date_valid = show_gibs_section(ui, state);
    ui.separator();
    let custom_valid = show_custom_xyz_section(ui, settings, state);
    BasemapTabValidation {
        date_valid,
        custom_valid,
    }
}
