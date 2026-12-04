//! `Basemaps & Tiles` tab inside the unified 4-tab Settings modal:
//! - Default basemap selection
//! - Named Custom Tile Layer (XYZ / TMS) source profiles + `Use Custom Tile Layer`
//!   and `+ Add as Map Overlay` triggers.

use eframe::egui;

use crate::storage::settings::{AppSettings, BasemapSelection, CUSTOM_MAX_LEVEL_RANGE};
use crate::ui::ERROR_TEXT_COLOR;

use super::{SettingsAction, SettingsWindowState};

pub(super) struct BasemapTabValidation {
    pub(super) custom_valid: bool,
}

pub(super) fn show_basemap_tab(
    ui: &mut egui::Ui,
    settings: &AppSettings,
    stac_and_general_valid: bool,
    state: &mut SettingsWindowState,
    actions: &mut Vec<SettingsAction>,
) -> BasemapTabValidation {
    ui.heading("Default Basemap");
    ui.horizontal(|ui| {
        ui.label("Basemap:");
        let prev = state.draft.active_basemap;
        egui::ComboBox::from_id_salt("settings_default_basemap")
            .selected_text(state.draft.active_basemap.label())
            .width(320.0)
            .show_ui(ui, |ui| {
                for sel in BasemapSelection::ALL {
                    ui.selectable_value(&mut state.draft.active_basemap, sel, sel.label())
                        .on_hover_text(sel.tooltip());
                }
            });
        if state.draft.active_basemap != prev {
            state.basemap_selected = true;
            if state.draft.active_basemap == BasemapSelection::CustomXyz
                && state.draft.xyz.profiles.is_empty()
            {
                state.draft.xyz.add_profile();
            }
        }
    });

    ui.add_space(6.0);
    ui.separator();

    ui.heading("Custom Tile Layer (XYZ / TMS)");
    if state.draft.active_basemap == BasemapSelection::CustomXyz
        && (state.basemap_selected || settings.active_basemap != BasemapSelection::CustomXyz)
    {
        ui.label(
            egui::RichText::new(
                "Add or configure a tile URL template below, then click Save & Close or Use Custom Tile Layer.",
            )
            .weak()
            .small(),
        );
    }

    let xyz = &mut state.draft.xyz;
    match super::show_profile_selector_bar(
        ui,
        "xyz_profile_select",
        &xyz.profiles,
        &mut xyz.active_profile,
        |p| p.name.as_str(),
        "Create a new named Custom Tile Layer (XYZ / TMS) profile",
        "Delete the selected Custom Tile Layer (XYZ / TMS) profile",
    ) {
        super::ProfileBarAction::Add => {
            xyz.add_profile();
        }
        super::ProfileBarAction::Delete => {
            xyz.remove_active_profile();
        }
        super::ProfileBarAction::None => {}
    }

    if xyz.profiles.is_empty() {
        ui.add_space(4.0);
        ui.weak(
            egui::RichText::new(
                "Click '+ Add' to store a Custom Tile Layer (XYZ / TMS) profile (usable as a basemap or transparent Map Overlay).",
            )
            .small(),
        );
        return BasemapTabValidation {
            custom_valid: state.draft.active_basemap != BasemapSelection::CustomXyz,
        };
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
                    .desired_width(290.0)
                    .hint_text("Cadastral Labels"),
            );
            ui.end_row();

            ui.label("URL template:");
            ui.add(
                egui::TextEdit::singleline(&mut profile.url_template)
                    .desired_width(290.0)
                    .hint_text("https://{s}.host/{z}/{x}/{y}.webp?key={key}"),
            );
            ui.end_row();

            ui.label("API key (optional):");
            ui.add(
                egui::TextEdit::singleline(&mut profile.api_key)
                    .password(true)
                    .desired_width(290.0)
                    .hint_text("Stored locally in settings.json; substitutes {key}/{api_key}"),
            );
            ui.end_row();

            ui.label("Attribution:");
            ui.add(
                egui::TextEdit::singleline(&mut profile.attribution)
                    .desired_width(290.0)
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

    let active_custom_ready = active_configured && custom_valid;
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                active_custom_ready && stac_and_general_valid,
                egui::Button::new("Use Custom Tile Layer"),
            )
            .clicked()
        {
            let mut next = state.draft.clone();
            next.active_basemap = BasemapSelection::CustomXyz;
            actions.push(SettingsAction::ApplyDraft {
                draft: Box::new(next),
                apply_basemap_selection: true,
                close_after_save: false,
            });
        }
        if state.draft.xyz.active_profile().is_some()
            && ui
                .add_enabled(
                    active_custom_ready && stac_and_general_valid,
                    egui::Button::new("+ Add as Map Overlay"),
                )
                .on_hover_text(
                    "Save Custom Tile Layer profiles and add this profile as a transparent Map Overlay",
                )
                .clicked()
        {
            actions.push(SettingsAction::AddActiveXyzAsOverlay(Box::new(
                state.draft.clone(),
            )));
        }
    });

    BasemapTabValidation { custom_valid }
}
