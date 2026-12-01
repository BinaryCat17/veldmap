use skrifa::{FontRef, GlyphId, MetadataProvider};

use super::*;

fn font_has_char(ttf: &[u8], ch: char) -> bool {
    FontRef::new(ttf)
        .ok()
        .and_then(|font| font.charmap().map(ch))
        .is_some_and(|gid| gid != GlyphId::NOTDEF)
}

fn family_resolves_char(defs: &egui::FontDefinitions, family: &egui::FontFamily, ch: char) -> bool {
    defs.families.get(family).is_some_and(|names| {
        names.iter().any(|name| {
            defs.font_data
                .get(name)
                .is_some_and(|data| font_has_char((*data.font).as_ref(), ch))
        })
    })
}

#[test]
fn dejavu_fonts_cover_scripts_gis_symbols_and_ui_glyphs_with_monospace_fallback() {
    let defs = build_font_definitions();
    assert_eq!(defs.font_data.len(), 2);
    assert_eq!(
        defs.families[&egui::FontFamily::Proportional],
        vec![PROPORTIONAL_FONT.to_owned()]
    );
    assert_eq!(
        defs.families[&egui::FontFamily::Monospace],
        vec![MONOSPACE_FONT.to_owned(), PROPORTIONAL_FONT.to_owned()]
    );

    let sans = dejavu::sans::regular();
    let mono = dejavu::sans_mono::regular();

    // Common scripts & GIS/UI glyphs resolved directly by both bundled fonts.
    let shared_chars: &[char] = &[
        'A', 'z', '\u{0410}', '\u{044F}', '\u{0401}', '\u{049A}',
        '\u{0457}', // Latin & Cyrillic
        '\u{03A9}', '\u{03B1}', '\u{0394}', // Greek / Delta
        '\u{00B0}', '\u{00B5}', '\u{00B2}', '\u{00B1}', '\u{00A9}',
        '\u{00D7}', // ° µ ² ± © ×
        '\u{2014}', '\u{2026}', '\u{00B7}', // — … ·
        '\u{25B2}', '\u{25BC}', '\u{25B8}', // ▲ ▼ ▸
    ];
    for &ch in shared_chars {
        assert!(
            font_has_char(sans, ch),
            "DejaVu Sans missing U+{:04X}",
            u32::from(ch)
        );
        assert!(
            font_has_char(mono, ch),
            "DejaVu Sans Mono missing U+{:04X}",
            u32::from(ch)
        );
    }

    // UI icon & script glyphs covered by DejaVu Sans and resolved by Monospace
    // via its DejaVu Sans fallback chain (including where Mono lacks a glyph).
    let hebrew_alef = '\u{05D0}';
    assert!(
        !font_has_char(mono, hebrew_alef),
        "expected DejaVu Sans Mono to rely on DejaVu Sans fallback for Hebrew U+05D0"
    );
    for &ch in &['\u{25CE}', '\u{0639}', hebrew_alef, '\u{0531}', '\u{10D0}'] {
        assert!(
            font_has_char(sans, ch),
            "DejaVu Sans missing U+{:04X}",
            u32::from(ch)
        );
        assert!(
            family_resolves_char(&defs, &egui::FontFamily::Monospace, ch),
            "Monospace fallback chain failed for U+{:04X}",
            u32::from(ch)
        );
    }
}
