//! Basemap tab inside the unified Settings modal (Offline Mode, NASA GIBS
//! daily date, and named BYOK Custom XYZ / TMS tile source profiles).

use eframe::egui;

use crate::storage::settings::{
    AppSettings, BasemapSelection, CUSTOM_MAX_LEVEL_RANGE, validate_gibs_date,
};
use crate::ui::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

use super::SettingsWindowState;

pub(super) struct BasemapTabValidation {
    pub(super) date_valid: bool,
    pub(super) custom_valid: bool,
    pub(super) active_custom_configured: bool,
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
) -> (bool, bool) {
    ui.heading("Custom XYZ / TMS Profiles (BYOK)");
    if state.draft.active_basemap == BasemapSelection::CustomXyz
        && settings.active_basemap != BasemapSelection::CustomXyz
    {
        ui.label(
            egui::RichText::new(
                "Add or configure a URL template below, then click Apply & Save or Use Custom XYZ.",
            )
            .weak()
            .small(),
        );
    }

    let xyz = &mut state.draft.xyz;
    ui.horizontal(|ui| {
        ui.label("Profile:");
        if xyz.profiles.is_empty() {
            ui.weak("None configured");
        } else {
            let active_idx = xyz.active_profile.min(xyz.profiles.len() - 1);
            xyz.active_profile = active_idx;
            let selected_label = xyz.profiles[active_idx].name.clone();
            egui::ComboBox::from_id_salt("xyz_profile_select")
                .selected_text(selected_label)
                .width(175.0)
                .show_ui(ui, |ui| {
                    for (idx, p) in xyz.profiles.iter().enumerate() {
                        ui.selectable_value(&mut xyz.active_profile, idx, &p.name);
                    }
                });
        }
        if ui
            .small_button("+ Add")
            .on_hover_text("Create a new named BYOK XYZ / TMS profile")
            .clicked()
        {
            xyz.add_profile();
        }
        if !xyz.profiles.is_empty()
            && ui
                .small_button("Delete")
                .on_hover_text("Delete the selected BYOK XYZ / TMS profile")
                .clicked()
        {
            xyz.remove_active_profile();
        }
    });

    if xyz.profiles.is_empty() {
        ui.add_space(4.0);
        ui.weak(
            egui::RichText::new(
                "Click '+ Add' to store a private BYOK XYZ/TMS profile (usable as a basemap or transparent Pass-2 overlay).",
            )
            .small(),
        );
        return (
            state.draft.active_basemap != BasemapSelection::CustomXyz,
            false,
        );
    }

    ui.add_space(4.0);
    let profile = xyz.ensure_active_profile_mut();
    egui::Grid::new("custom_xyz_grid")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Profile name:");
            ui.add(
                egui::TextEdit::singleline(&mut profile.name)
                    .desired_width(260.0)
                    .hint_text("Cadastral Labels"),
            );
            ui.end_row();

            ui.label("URL template:");
            ui.add(
                egui::TextEdit::singleline(&mut profile.url_template)
                    .desired_width(260.0)
                    .hint_text("https://{s}.host/{z}/{x}/{y}.webp?key={key}"),
            );
            ui.end_row();

            ui.label("API key (optional):");
            ui.add(
                egui::TextEdit::singleline(&mut profile.api_key)
                    .password(true)
                    .desired_width(260.0)
                    .hint_text("Stored in 0600 settings.json; substitutes {key}/{api_key}"),
            );
            ui.end_row();

            ui.label("Attribution:");
            ui.add(
                egui::TextEdit::singleline(&mut profile.attribution)
                    .desired_width(260.0)
                    .hint_text("Data provider credit"),
            );
            ui.end_row();

            ui.label("Max zoom:");
            ui.add(egui::Slider::new(
                &mut profile.max_level,
                CUSTOM_MAX_LEVEL_RANGE,
            ));
            ui.end_row();
        });

    ui.checkbox(
        &mut profile.tms_flip_y,
        "TMS Y-axis flip (invert {y} from south-up)",
    );

    let active_configured = profile.is_configured();
    let show_custom_err = state.draft.active_basemap == BasemapSelection::CustomXyz
        || state.draft.xyz.profiles.iter().any(|p| p.is_configured());
    let custom_valid = match state.custom_validation() {
        Ok(()) => true,
        Err(err) => {
            if show_custom_err {
                ui.label(egui::RichText::new(err).color(ERROR_TEXT_COLOR).small());
            }
            false
        }
    };
    (custom_valid, active_configured && custom_valid)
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
    let (custom_valid, active_custom_configured) = show_custom_xyz_section(ui, settings, state);
    BasemapTabValidation {
        date_valid,
        custom_valid,
        active_custom_configured,
    }
}
