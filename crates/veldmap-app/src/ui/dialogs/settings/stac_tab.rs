//! `STAC Catalogs` tab inside the unified 4-tab Settings modal (named Custom
//! STAC API profiles with endpoint, default collection ID, and authentication
//! credentials).

use eframe::egui;

use crate::storage::settings::{StacAuthKind, StacSettings};
use crate::ui::{ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

pub(super) fn show_stac_tab(ui: &mut egui::Ui, stac: &mut StacSettings) -> bool {
    ui.heading("Custom STAC API Profiles & Auth");
    ui.label(
        egui::RichText::new(
            "Built-in AWS Earth Search Sentinel-2 L2A and COP-DEM GLO-30 work with zero auth. \
             Configure named custom STAC API profiles and optional credentials below.",
        )
        .weak()
        .small(),
    );
    ui.add_space(4.0);

    match super::show_profile_selector_bar(
        ui,
        "stac_profile_select",
        &stac.profiles,
        &mut stac.active_profile,
        |p| p.name.as_str(),
        "Create a new named Custom STAC profile",
        "Delete the selected Custom STAC profile",
    ) {
        super::ProfileBarAction::Add => {
            stac.add_profile();
        }
        super::ProfileBarAction::Delete => {
            stac.remove_active_profile();
        }
        super::ProfileBarAction::None => {}
    }

    if stac.profiles.is_empty() {
        ui.add_space(6.0);
        ui.weak(
            egui::RichText::new(
                "Click '+ Add' to configure a custom STAC endpoint (e.g. Planetary Computer, \
                 self-hosted PgSTAC, or private enterprise catalog).",
            )
            .small(),
        );
        return true;
    }

    ui.add_space(4.0);
    let profile = stac.ensure_active_profile_mut();

    egui::Grid::new("custom_stac_grid")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Profile name:");
            ui.add(
                egui::TextEdit::singleline(&mut profile.name)
                    .desired_width(300.0)
                    .hint_text("My STAC Catalog"),
            );
            ui.end_row();

            ui.label("STAC API URL:");
            ui.add(
                egui::TextEdit::singleline(&mut profile.endpoint)
                    .desired_width(300.0)
                    .hint_text("https://earth-search.aws.element84.com/v1"),
            );
            ui.end_row();

            ui.label("Default collection:");
            ui.add(
                egui::TextEdit::singleline(&mut profile.collection)
                    .desired_width(300.0)
                    .hint_text("sentinel-2-c1-l2a (optional)"),
            );
            ui.end_row();

            ui.label("Auth mode:");
            let mut auth_kind = profile.auth_kind;
            egui::ComboBox::from_id_salt("stac_auth_kind")
                .selected_text(auth_kind.label())
                .width(180.0)
                .show_ui(ui, |ui| {
                    for kind in StacAuthKind::ALL {
                        ui.selectable_value(&mut auth_kind, kind, kind.label());
                    }
                });
            profile.set_auth_kind(auth_kind);
            ui.end_row();

            if profile.auth_kind == StacAuthKind::ApiKey {
                ui.label("Header name:");
                ui.add(
                    egui::TextEdit::singleline(&mut profile.auth_header_name)
                        .desired_width(300.0)
                        .hint_text("x-api-key"),
                );
                ui.end_row();
            }

            if profile.auth_kind != StacAuthKind::None {
                let (label, hint) = match profile.auth_kind {
                    StacAuthKind::Bearer => ("Bearer token:", "Paste bearer token"),
                    StacAuthKind::ApiKey => ("API key value:", "Paste API key"),
                    StacAuthKind::SasQuery => ("SAS query:", "sv=2022-...&sig=..."),
                    StacAuthKind::None => ("Secret:", ""),
                };
                ui.label(label);
                ui.add(
                    egui::TextEdit::singleline(&mut profile.auth_secret)
                        .password(true)
                        .desired_width(300.0)
                        .hint_text(hint),
                );
                ui.end_row();
            }
        });

    if let Some(err) = stac.validation_error() {
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
        false
    } else {
        if let Some(active) = stac.active_profile()
            && active.auth_kind != StacAuthKind::None
            && active.auth_secret.trim().is_empty()
        {
            ui.colored_label(
                WARN_TEXT_COLOR,
                egui::RichText::new("Secret is empty — requests will be sent without auth.")
                    .small(),
            );
        }
        true
    }
}
