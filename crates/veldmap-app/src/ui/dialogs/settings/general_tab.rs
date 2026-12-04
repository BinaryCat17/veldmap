//! `General & Network` tab inside the unified 4-tab Settings modal:
//! - Global Offline Mode (with air-gap lock awareness)
//! - Metered / Pause streaming guidance
//! - Opt-in Enter-only Online Place Search (OpenStreetMap Nominatim)
//! - Local fallback font path with native OS `Browse…` trigger (`SettingsAction::BrowseFallbackFont`).

use eframe::egui;

use crate::storage::settings::GeocoderSettings;
use crate::ui::{ERROR_TEXT_COLOR, theme};

use super::SettingsAction;

#[cfg(target_os = "windows")]
const FALLBACK_FONT_HINT: &str = r"e.g. C:\Windows\Fonts\NotoSansCJK.ttc";
#[cfg(not(target_os = "windows"))]
const FALLBACK_FONT_HINT: &str = "e.g. /usr/share/fonts/NotoSansCJK-Regular.ttc";

pub(super) fn show_general_tab(
    ui: &mut egui::Ui,
    offline_locked: bool,
    offline_mode: &mut bool,
    geocoder: &mut GeocoderSettings,
    fallback_font_path: &mut String,
    fallback_font_error: Option<&str>,
    actions: &mut Vec<SettingsAction>,
) -> bool {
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
            offline_mode,
            "Offline Mode (disable network fetches, use local cached tiles only)",
        );
    }
    ui.label(
        egui::RichText::new(
            "Tip: Pause live tile streaming anytime without going fully offline using the Metered toggle in the bottom-right Network pill.",
        )
        .small()
        .color(theme::TEXT_MUTED),
    );

    ui.add_space(6.0);
    ui.separator();
    let geocoder_valid = show_geocoder_section(ui, geocoder);

    ui.add_space(6.0);
    ui.separator();
    ui.heading("Typography / Fallback Font");
    ui.label(
        egui::RichText::new(
            "Optional local .ttf / .otf / .ttc font for CJK or Indic scripts (applied live to UI and PNG map exports; max 64 MiB).",
        )
        .small()
        .color(theme::TEXT_MUTED),
    );
    ui.horizontal(|ui| {
        ui.label("Fallback font:");
        let edit_w = (ui.available_width() - 130.0).clamp(160.0, 260.0);
        ui.add(
            egui::TextEdit::singleline(fallback_font_path)
                .desired_width(edit_w)
                .hint_text(FALLBACK_FONT_HINT),
        );
        if ui
            .small_button("Browse…")
            .on_hover_text("Pick a local TrueType or OpenType font file (.ttf, .otf, .ttc)")
            .clicked()
        {
            actions.push(SettingsAction::BrowseFallbackFont);
        }
        if !fallback_font_path.trim().is_empty()
            && ui
                .small_button("Clear")
                .on_hover_text("Revert to bundled DejaVu Sans / Mono only")
                .clicked()
        {
            fallback_font_path.clear();
        }
    });
    if let Some(err) = fallback_font_error {
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
    }

    geocoder_valid
}

fn show_geocoder_section(ui: &mut egui::Ui, geocoder: &mut GeocoderSettings) -> bool {
    ui.heading("Online Place Search (Opt-In)");
    ui.checkbox(
        &mut geocoder.enabled,
        "Enable Enter-only online place search (OpenStreetMap Nominatim)",
    );
    ui.label(
        egui::RichText::new(
            "Disabled by default · Enter-only (zero autocomplete traffic) · 1 req/s limit · \
             Blocked in Offline Mode · Cached locally.",
        )
        .small()
        .color(theme::TEXT_MUTED),
    );
    ui.label(
        egui::RichText::new(
            "Default endpoint uses OpenStreetMap Nominatim — data © OpenStreetMap contributors \
             (ODbL); follow the Nominatim Usage Policy or configure a self-hosted endpoint.",
        )
        .small()
        .color(theme::TEXT_MUTED),
    );
    if geocoder.enabled {
        ui.add_space(4.0);
        egui::Grid::new("geocoder_settings_grid")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("Base URL:");
                ui.add(
                    egui::TextEdit::singleline(&mut geocoder.base_url)
                        .desired_width(300.0)
                        .hint_text("https://nominatim.openstreetmap.org"),
                );
                ui.end_row();

                ui.label("User-Agent:");
                ui.add(
                    egui::TextEdit::singleline(&mut geocoder.user_agent)
                        .desired_width(300.0)
                        .hint_text("Default VeldMap User-Agent (optional override)"),
                );
                ui.end_row();
            });
    }
    if let Some(err) = geocoder.validation_error() {
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
        false
    } else {
        true
    }
}
