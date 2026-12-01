use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use skrifa::{FontRef, GlyphId, MetadataProvider};

use super::*;

fn font_has_char(ttf: &[u8], ch: char) -> bool {
    let Ok(font) = FontRef::new(ttf) else {
        return false;
    };
    font.charmap()
        .map(ch)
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

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        panic!("failed to read source directory {}", dir.display());
    };
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Extract every non-ASCII character appearing inside Rust string or char
/// literals in `source`, skipping `//` and nested `/* ... */` comments.
fn collect_non_ascii_literal_chars(source: &str) -> Vec<(usize, char)> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut found = Vec::new();

    while i < len {
        // Line comment `// ...`
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... */`
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal `r"..."` or `r#"..."#` (or byte raw `br#"..."#`)
        if bytes[i] == b'r' {
            let prev_is_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')
                && !(bytes[i - 1] == b'b'
                    && (i == 1 || !(bytes[i - 2].is_ascii_alphanumeric() || bytes[i - 2] == b'_')));
            if !prev_is_ident {
                let mut j = i + 1;
                let mut hashes = 0usize;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    i = j + 1;
                    while i < len {
                        if bytes[i] == b'"'
                            && i + 1 + hashes <= len
                            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
                        {
                            i += 1 + hashes;
                            break;
                        }
                        let ch = source[i..].chars().next().expect("valid utf8");
                        if ch == '\n' {
                            line += 1;
                        } else if !ch.is_ascii() {
                            found.push((line, ch));
                        }
                        i += ch.len_utf8();
                    }
                    continue;
                }
            }
        }
        // Normal string literal `"..."`
        if bytes[i] == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                let ch = source[i..].chars().next().expect("valid utf8");
                if ch == '\n' {
                    line += 1;
                } else if !ch.is_ascii() {
                    found.push((line, ch));
                }
                i += ch.len_utf8();
            }
            continue;
        }
        // Char literal `'x'` (distinct from lifetimes like `'a` or `'static`)
        if bytes[i] == b'\'' {
            let rest = &source[i + 1..];
            if let Some(ch) = rest.chars().next() {
                if ch == '\\' {
                    // Skip escaped char literal such as `'\''` or `'\u{25CE}'`.
                    if let Some(end) = rest[1..].find('\'') {
                        i += 1 + 1 + end + 1;
                        continue;
                    }
                } else {
                    let after = i + 1 + ch.len_utf8();
                    if after < len && bytes[after] == b'\'' {
                        if !ch.is_ascii() {
                            found.push((line, ch));
                        }
                        i = after + 1;
                        continue;
                    }
                }
            }
        }
        if bytes[i] == b'\n' {
            line += 1;
        }
        i += 1;
    }

    found
}

#[test]
fn dejavu_fonts_are_primary_and_cover_non_latin_scripts_and_gis_symbols() {
    let defs = build_font_definitions();
    assert_eq!(
        defs.font_data.len(),
        2,
        "only bundled DejaVu Sans and DejaVu Sans Mono should be registered"
    );
    assert!(defs.font_data.contains_key(PROPORTIONAL_FONT));
    assert!(defs.font_data.contains_key(MONOSPACE_FONT));
    assert_eq!(
        defs.families[&egui::FontFamily::Proportional],
        vec![PROPORTIONAL_FONT.to_owned()]
    );
    assert_eq!(
        defs.families[&egui::FontFamily::Monospace],
        vec![MONOSPACE_FONT.to_owned(), PROPORTIONAL_FONT.to_owned()]
    );

    let common_chars: &[char] = &[
        '\u{0410}', '\u{042F}', '\u{0430}', '\u{044F}', '\u{0401}',
        '\u{0451}', // Basic Cyrillic
        '\u{049A}', '\u{0407}', '\u{0457}', // Extended Cyrillic (Kazakh/Ukrainian)
        '\u{03A9}', '\u{03B1}', // Greek
        '\u{00B0}', '\u{00B5}', '\u{00B2}',
        '\u{0394}', // GIS symbols (deg, micro, squared, Delta)
    ];
    let sans = dejavu::sans::regular();
    let mono = dejavu::sans_mono::regular();
    for &ch in common_chars {
        assert!(
            font_has_char(sans, ch),
            "DejaVu Sans missing expected codepoint U+{:04X}",
            u32::from(ch)
        );
        assert!(
            font_has_char(mono, ch),
            "DejaVu Sans Mono missing expected codepoint U+{:04X}",
            u32::from(ch)
        );
    }

    // Scripts covered by DejaVu Sans (and resolved by Monospace via its
    // DejaVu Sans fallback chain, even where DejaVu Sans Mono lacks a glyph).
    let hebrew_alef = '\u{05D0}';
    assert!(
        !font_has_char(mono, hebrew_alef),
        "expected DejaVu Sans Mono to rely on DejaVu Sans fallback for Hebrew U+05D0"
    );
    for &ch in &['\u{0639}', hebrew_alef, '\u{0531}', '\u{10D0}'] {
        assert!(
            font_has_char(sans, ch),
            "DejaVu Sans missing expected codepoint U+{:04X}",
            u32::from(ch)
        );
        assert!(
            family_resolves_char(&defs, &egui::FontFamily::Monospace, ch),
            "Monospace family chain failed to fall back to DejaVu Sans for U+{:04X}",
            u32::from(ch)
        );
    }
}

#[test]
fn all_non_ascii_ui_glyphs_in_veldmap_app_resolve_in_dejavu_sans() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "expected Rust source files in src/");

    let sans = FontRef::new(dejavu::sans::regular()).expect("DejaVu Sans TTF parses");
    let charmap = sans.charmap();

    let mut seen_glyphs: BTreeMap<char, String> = BTreeMap::new();
    let mut missing: Vec<String> = Vec::new();

    for path in files {
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let rel = path.strip_prefix(&src_root).unwrap_or(&path);
        for (line, ch) in collect_non_ascii_literal_chars(&content) {
            seen_glyphs
                .entry(ch)
                .or_insert_with(|| format!("{}:{line}", rel.display()));
            let mapped = charmap.map(ch).is_some_and(|gid| gid != GlyphId::NOTDEF);
            if !mapped {
                missing.push(format!(
                    "{}:{line}: U+{:04X} '{ch}'",
                    rel.display(),
                    u32::from(ch)
                ));
            }
        }
    }

    assert!(
        seen_glyphs.contains_key(&'\u{25CE}'),
        "expected U+25CE ('◎') from cadastral.rs to be verified by the scan"
    );
    assert!(
        missing.is_empty(),
        "found non-ASCII UI glyph(s) missing from bundled DejaVu Sans:\n{}",
        missing.join("\n")
    );
}
