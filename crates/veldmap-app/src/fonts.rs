//! Bundled DejaVu Sans & DejaVu Sans Mono UI font definitions (`dejavu` crate)
//! plus optional user-configured TrueType / OpenType / TTC fallback font loading
//! for CJK / Indic scripts.
//!
//! VeldMap disables `eframe`'s `default_fonts` feature and installs DejaVu Sans
//! and DejaVu Sans Mono as the primary UI fonts (with `Monospace` falling back
//! to `DejaVu Sans` for scripts such as Hebrew and Arabic that only have
//! coverage in the proportional face). Covers Latin, Extended Cyrillic, Greek,
//! Arabic, Hebrew, Armenian, Georgian, and GIS symbols across all OSes without
//! external font dependencies; users needing CJK or Indic glyphs may configure
//! `settings.fallback_font_path` (`.ttf`, `.otf`, or `.ttc`, up to `64 MiB`).

use std::path::Path;
use std::sync::Arc;

use eframe::egui;
use skrifa::FontRef;
use veldmap_storage::read_regular_file_bytes_limited;

/// Font registry key for the bundled DejaVu Sans proportional face.
const PROPORTIONAL_FONT: &str = "dejavu_sans";

/// Font registry key for the bundled DejaVu Sans Mono monospace face.
const MONOSPACE_FONT: &str = "dejavu_sans_mono";

/// Font registry key for an optional user-supplied CJK / Indic fallback face.
const USER_FALLBACK_FONT: &str = "user_fallback";

/// Hard upper bound (`64 MiB`) on user-supplied fallback font files (comfortably
/// covers large pan-CJK `.ttc` collections such as Noto Sans CJK / Microsoft
/// YaHei / PingFang while preventing accidental multi-gigabyte reads).
pub(crate) const MAX_FALLBACK_FONT_BYTES: u64 = 64 * 1024 * 1024;

/// Read and validate an optional user-supplied `.ttf`, `.otf`, or `.ttc` font
/// file (face index `0`) for UI and off-thread PNG cartographic fallback.
pub(crate) fn load_fallback_font_bytes(path: &Path) -> Result<Arc<[u8]>, String> {
    let bytes = read_regular_file_bytes_limited(path, MAX_FALLBACK_FONT_BYTES).map_err(|err| {
        format!(
            "Fallback font '{}' could not be read: {err}",
            path.display()
        )
    })?;
    FontRef::from_index(&bytes, 0).map_err(|err| {
        format!(
            "Fallback font '{}' is not a valid TrueType/OpenType/TTC font: {err}",
            path.display()
        )
    })?;
    Ok(Arc::from(bytes))
}

/// Build `egui::FontDefinitions` using bundled DejaVu Sans and DejaVu Sans Mono
/// as the primary UI fonts (with no user fallback).
#[cfg(test)]
pub(crate) fn build_font_definitions() -> egui::FontDefinitions {
    build_font_definitions_with_fallback(None)
}

/// Build `egui::FontDefinitions` using bundled DejaVu Sans and DejaVu Sans Mono
/// as primary UI fonts, optionally appending a validated user-supplied fallback
/// font (`index: 0`, supporting `.ttf`, `.otf`, and `.ttc` collections) to both
/// `Proportional` and `Monospace` families.
pub(crate) fn build_font_definitions_with_fallback(
    fallback_font: Option<&Arc<[u8]>>,
) -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::empty();

    fonts.font_data.insert(
        PROPORTIONAL_FONT.to_owned(),
        Arc::new(egui::FontData::from_static(dejavu::sans::regular())),
    );
    fonts.font_data.insert(
        MONOSPACE_FONT.to_owned(),
        Arc::new(egui::FontData::from_static(dejavu::sans_mono::regular())),
    );

    let mut proportional = vec![PROPORTIONAL_FONT.to_owned()];
    let mut monospace = vec![MONOSPACE_FONT.to_owned(), PROPORTIONAL_FONT.to_owned()];

    if let Some(bytes) = fallback_font {
        let mut data = egui::FontData::from_owned(bytes.to_vec());
        data.index = 0;
        fonts
            .font_data
            .insert(USER_FALLBACK_FONT.to_owned(), Arc::new(data));
        proportional.push(USER_FALLBACK_FONT.to_owned());
        monospace.push(USER_FALLBACK_FONT.to_owned());
    }

    fonts
        .families
        .insert(egui::FontFamily::Proportional, proportional);
    fonts
        .families
        .insert(egui::FontFamily::Monospace, monospace);

    fonts
}

#[cfg(test)]
#[path = "fonts_tests.rs"]
mod tests;
