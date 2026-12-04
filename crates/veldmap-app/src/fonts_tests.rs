use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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

/// Parse a Rust Unicode escape `u{HEX}` immediately following a backslash,
/// returning the decoded `char` and the number of bytes consumed after `\`.
fn parse_unicode_escape(after_backslash: &str) -> Option<(char, usize)> {
    let body = after_backslash.strip_prefix("u{")?;
    let close_idx = body.find('}')?;
    let raw_hex = &body[..close_idx];
    let mut value = 0u32;
    let mut digits = 0usize;
    for byte in raw_hex.bytes() {
        if byte == b'_' {
            continue;
        }
        let digit = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'a'..=b'f' => u32::from(byte - b'a' + 10),
            b'A'..=b'F' => u32::from(byte - b'A' + 10),
            _ => return None,
        };
        digits += 1;
        if digits > 6 {
            return None;
        }
        value = (value << 4) | digit;
    }
    if digits == 0 {
        return None;
    }
    let ch = char::from_u32(value)?;
    Some((ch, 2 + close_idx + 1))
}

/// Extract every non-ASCII character appearing inside Rust string or char
/// literals (including `\u{...}` escapes) in `source`, skipping `//` and
/// nested `/* ... */` comments.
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
                    if let Some((ch, consumed)) = parse_unicode_escape(&source[i + 1..]) {
                        if !ch.is_ascii() {
                            found.push((line, ch));
                        }
                        i += 1 + consumed;
                        continue;
                    }
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    let next_len = source[i + 1..].chars().next().map_or(1, char::len_utf8);
                    i += 1 + next_len;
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
                    if let Some((esc, consumed)) = parse_unicode_escape(&rest[1..]) {
                        let after = i + 2 + consumed;
                        if after < len && bytes[after] == b'\'' {
                            if !esc.is_ascii() {
                                found.push((line, esc));
                            }
                            i = after + 1;
                            continue;
                        }
                    }
                    // Skip other escaped char literals (`'\''`, `'\\'`, `'\n'`, `'\x7F'`),
                    // starting after the escaped byte so `'\''` does not stop on its own `'`.
                    if let Some(after_esc) = rest.get(2..)
                        && let Some(end) = after_esc.find('\'')
                    {
                        i += 3 + end + 1;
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
        'A', 'z', 'А', 'я', 'Ё', 'Қ', 'ї', // Latin & Cyrillic
        'Ω', 'α', 'Δ', // Greek / Delta
        '°', 'µ', '²', '±', '©', '×', // ° µ ² ± © ×
        '—', '…', '·', // — … ·
        '▲', '▼', '▸', // ▲ ▼ ▸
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

#[test]
fn collect_non_ascii_literal_chars_handles_escapes_and_quoted_chars() {
    let sample = concat!(
        "// comment \u{2316}\n",
        "/* nested /* \u{2316} */ */\n",
        "let a = ['\\'', '\"', '\u{25CE}', '\\u{0394}'];\n",
        "let b = \"\\u{00_B7} \\\n\u{00B0}\";\n",
    );
    assert_eq!(
        collect_non_ascii_literal_chars(sample),
        vec![
            (3, '\u{25CE}'),
            (3, '\u{0394}'),
            (4, '\u{00B7}'),
            (5, '\u{00B0}'),
        ]
    );
}

#[test]
fn all_non_ascii_ui_glyphs_in_veldmap_app_resolve_in_dejavu_sans() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let self_file = src_root.join("fonts_tests.rs");
    let mut files = Vec::new();
    collect_rs_files(&src_root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "expected Rust source files in src/");

    let sans = FontRef::new(dejavu::sans::regular()).expect("DejaVu Sans TTF parses");
    let charmap = sans.charmap();

    let mut seen_glyphs: BTreeMap<char, String> = BTreeMap::new();
    let mut missing: Vec<String> = Vec::new();

    for path in files {
        if path == self_file {
            continue;
        }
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

    let bullseye_loc = seen_glyphs.get(&'\u{25CE}');
    let table_src = fs::read_to_string(src_root.join("ui/inspector/table.rs"))
        .expect("read ui/inspector/table.rs");
    assert!(
        bullseye_loc.is_some() && table_src.contains('\u{25CE}'),
        "expected U+25CE from ui/inspector/table.rs to be verified by the scan, got {bullseye_loc:?}"
    );
    assert!(
        missing.is_empty(),
        "found non-ASCII UI glyph(s) missing from bundled DejaVu Sans:\n{}",
        missing.join("\n")
    );
}

#[test]
fn fallback_font_loader_validates_fonts_and_wires_egui_fallback_families() {
    let tmp =
        std::env::temp_dir().join(format!("veldmap-fallback-font-test-{}", std::process::id()));
    let _ = fs::create_dir_all(&tmp);

    // 1. Missing file fails cleanly.
    let missing = tmp.join("missing.ttf");
    let _ = fs::remove_file(&missing);
    assert!(load_fallback_font_bytes(&missing).is_err());

    // 2. Non-font garbage file fails skrifa FontRef validation.
    let bad = tmp.join("bad.ttf");
    fs::write(&bad, b"not a font file").expect("write bad font");
    assert!(load_fallback_font_bytes(&bad).is_err());

    // 3. Valid TTF loads and appends `user_fallback` to Proportional & Monospace.
    let good = tmp.join("dejavu_copy.ttf");
    fs::write(&good, dejavu::sans::regular()).expect("write valid font");
    let bytes = load_fallback_font_bytes(&good).expect("load valid fallback font");
    let defs = build_font_definitions_with_fallback(Some(&bytes));
    assert!(defs.font_data.contains_key(USER_FALLBACK_FONT));
    assert_eq!(
        defs.families[&egui::FontFamily::Proportional],
        vec![PROPORTIONAL_FONT.to_owned(), USER_FALLBACK_FONT.to_owned()]
    );
    assert_eq!(
        defs.families[&egui::FontFamily::Monospace],
        vec![
            MONOSPACE_FONT.to_owned(),
            PROPORTIONAL_FONT.to_owned(),
            USER_FALLBACK_FONT.to_owned()
        ]
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn no_small_monospace_typography_override_in_ui_sources() {
    let ui_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui");
    let mut files = Vec::new();
    collect_rs_files(&ui_root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "expected Rust source files in src/ui/");

    let mut offenders = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        // Strip line comments so explanatory doc comments (e.g. `widgets::small_mono`)
        // don't trigger false positives, then collapse whitespace to catch multi-line chains.
        let code_only: String = content
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        let compact: String = code_only.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains(".small().monospace()") || compact.contains(".monospace().small()") {
            let rel = path.strip_prefix(&ui_root).unwrap_or(&path);
            offenders.push(rel.display().to_string());
        }
    }
    assert!(
        offenders.is_empty(),
        "use `widgets::small_mono(...)` instead of `.small().monospace()` / `.monospace().small()` in src/ui/:\n{}",
        offenders.join("\n")
    );
}
