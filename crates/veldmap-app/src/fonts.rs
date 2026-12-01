//! Bundled DejaVu Sans & DejaVu Sans Mono UI font definitions (`dejavu` crate).
//!
//! VeldMap disables `eframe`'s `default_fonts` feature and installs DejaVu Sans
//! and DejaVu Sans Mono as the primary and sole UI fonts (with `Monospace`
//! falling back to `DejaVu Sans` for scripts such as Hebrew and Arabic that
//! only have coverage in the proportional face). Covers Latin, Extended
//! Cyrillic, Greek, Arabic, Hebrew, Armenian, Georgian, and GIS symbols across
//! all OSes without external font dependencies. (CJK and Indic scripts are not
//! bundled.)

use std::sync::Arc;

use eframe::egui;

/// Font registry key for the bundled DejaVu Sans proportional face.
const PROPORTIONAL_FONT: &str = "dejavu_sans";

/// Font registry key for the bundled DejaVu Sans Mono monospace face.
const MONOSPACE_FONT: &str = "dejavu_sans_mono";

/// Build `egui::FontDefinitions` using bundled DejaVu Sans and DejaVu Sans Mono
/// as the primary and sole UI fonts.
pub(crate) fn build_font_definitions() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::empty();

    fonts.font_data.insert(
        PROPORTIONAL_FONT.to_owned(),
        Arc::new(egui::FontData::from_static(dejavu::sans::regular())),
    );
    fonts.font_data.insert(
        MONOSPACE_FONT.to_owned(),
        Arc::new(egui::FontData::from_static(dejavu::sans_mono::regular())),
    );

    fonts.families.insert(
        egui::FontFamily::Proportional,
        vec![PROPORTIONAL_FONT.to_owned()],
    );
    fonts.families.insert(
        egui::FontFamily::Monospace,
        vec![MONOSPACE_FONT.to_owned(), PROPORTIONAL_FONT.to_owned()],
    );

    fonts
}

#[cfg(test)]
#[path = "fonts_tests.rs"]
mod tests;
