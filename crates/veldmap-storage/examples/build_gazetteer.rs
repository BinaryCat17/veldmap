//! Reproducible Natural Earth 1:10m Populated Places (`CC0` Public Domain) to
//! VeldMap `VMGZ` v1 `.bin.zst` offline gazetteer builder.
//!
//! Usage:
//! ```text
//! cargo run --locked -p veldmap-storage --example build_gazetteer -- \
//!     path/to/ne_10m_populated_places.shp assets/gazetteer/natural_earth_10m.bin.zst
//! ```

use std::path::PathBuf;

use veldmap_core::geo::{AttributeValue, GeoJsonGeometry};
use veldmap_storage::gazetteer::encode_zst;
use veldmap_storage::{
    GazetteerEntry, GazetteerIndex, GazetteerKind, MAX_GAZETTEER_NAME_BYTES, ShapefileReadOptions,
    read_shapefile, write_atomic_durable,
};

fn attr_str(val: Option<AttributeValue>) -> Option<String> {
    match val? {
        AttributeValue::Text(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty() && trimmed != "-99").then(|| trimmed.to_owned())
        }
        _ => None,
    }
}

fn attr_u32(val: Option<AttributeValue>) -> u32 {
    match val {
        Some(AttributeValue::Int(i)) if i > 0 => u32::try_from(i).unwrap_or(u32::MAX),
        Some(AttributeValue::Float(f)) if f.is_finite() && f > 0.0 => {
            (f.round() as u64).min(u64::from(u32::MAX)) as u32
        }
        _ => 0,
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn push_unique_alias(parts: &mut Vec<String>, primary: &str, candidate: &str) {
    let trimmed = candidate.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(primary) {
        return;
    }
    if parts.iter().any(|p| p.eq_ignore_ascii_case(trimmed)) {
        return;
    }
    parts.push(trimmed.to_owned());
}

fn build_alt_name(
    primary: &str,
    name_ru: Option<String>,
    name_alt: Option<String>,
    name_par: Option<String>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(ru) = name_ru {
        push_unique_alias(&mut parts, primary, &ru);
    }
    if let Some(alt) = name_alt {
        for tok in alt.split(['|', ';', '/']) {
            push_unique_alias(&mut parts, primary, tok);
            if parts.len() >= 4 {
                break;
            }
        }
    }
    if let Some(par) = name_par
        && parts.len() < 4
    {
        push_unique_alias(&mut parts, primary, &par);
    }

    let mut out = String::new();
    for part in parts {
        let sep_len = if out.is_empty() { 0 } else { 2 };
        if out.len() + sep_len + part.len() > MAX_GAZETTEER_NAME_BYTES {
            if out.is_empty() {
                out.push_str(truncate_utf8(&part, MAX_GAZETTEER_NAME_BYTES));
            }
            break;
        }
        if !out.is_empty() {
            out.push_str("; ");
        }
        out.push_str(&part);
    }
    out
}

fn classify_kind(featurecla: Option<&str>, population: u32) -> GazetteerKind {
    let cls = featurecla.unwrap_or("").to_ascii_lowercase();
    if cls.contains("scientific") || cls.contains("historic") || cls.contains("landmark") {
        GazetteerKind::Landmark
    } else if cls.contains("capital") || population >= 100_000 {
        GazetteerKind::City
    } else {
        GazetteerKind::Town
    }
}

fn radius_for_population(population: u32, kind: GazetteerKind) -> f64 {
    if kind == GazetteerKind::Landmark {
        return 0.08;
    }
    if population >= 5_000_000 {
        0.35
    } else if population >= 1_000_000 {
        0.22
    } else if population >= 250_000 {
        0.14
    } else if population >= 50_000 {
        0.09
    } else {
        0.06
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(shp_path) = args.next().map(PathBuf::from) else {
        eprintln!("Usage: build_gazetteer <ne_10m_populated_places.shp> <output.bin.zst>");
        std::process::exit(2);
    };
    let Some(out_path) = args.next().map(PathBuf::from) else {
        eprintln!("Usage: build_gazetteer <ne_10m_populated_places.shp> <output.bin.zst>");
        std::process::exit(2);
    };

    let opts = ShapefileReadOptions {
        max_file_bytes: 128 * 1024 * 1024,
        max_features: 200_000,
        ..ShapefileReadOptions::default()
    };
    let table = read_shapefile(&shp_path, &opts).unwrap_or_else(|e| {
        eprintln!("Failed to read shapefile '{}': {e}", shp_path.display());
        std::process::exit(1);
    });

    let mut entries: Vec<GazetteerEntry> = Vec::with_capacity(table.len());
    for row in 0..table.len() {
        let Some(GeoJsonGeometry::Point(pt)) = table.geometry(row) else {
            continue;
        };
        if !(pt.lat.is_finite()
            && pt.lon.is_finite()
            && (-90.0..=90.0).contains(&pt.lat)
            && (-180.0..=180.0).contains(&pt.lon))
        {
            continue;
        }
        let Some(name_raw) = attr_str(table.attribute(row, "NAME"))
            .or_else(|| attr_str(table.attribute(row, "NAMEASCII")))
        else {
            continue;
        };
        let name = truncate_utf8(&name_raw, MAX_GAZETTEER_NAME_BYTES).to_owned();
        let name_ru = attr_str(table.attribute(row, "NAME_RU"));
        let name_alt = attr_str(table.attribute(row, "NAMEALT"));
        let name_par = attr_str(table.attribute(row, "NAMEPAR"));
        let alt_name = build_alt_name(&name, name_ru, name_alt, name_par);

        let iso = attr_str(table.attribute(row, "ISO_A2")).unwrap_or_default();
        let iso_bytes = iso.as_bytes();
        let country_code = if iso_bytes.len() == 2
            && iso_bytes[0].is_ascii_uppercase()
            && iso_bytes[1].is_ascii_uppercase()
        {
            [iso_bytes[0], iso_bytes[1]]
        } else {
            *b"  "
        };

        let pop_max = attr_u32(table.attribute(row, "POP_MAX"));
        let pop_min = attr_u32(table.attribute(row, "POP_MIN"));
        let population = pop_max.max(pop_min);
        let featurecla = attr_str(table.attribute(row, "FEATURECLA"));
        let kind = classify_kind(featurecla.as_deref(), population);
        let radius_deg = radius_for_population(population, kind);

        entries.push(GazetteerEntry {
            name,
            alt_name,
            country_code,
            kind,
            lat_deg: pt.lat,
            lon_deg: pt.lon,
            radius_deg,
            population,
        });
    }

    // Deterministic ordering: descending population, then ascending name, country, lat/lon.
    entries.sort_by(|a, b| {
        b.population
            .cmp(&a.population)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.country_code.cmp(&b.country_code))
            .then_with(|| a.lat_deg.total_cmp(&b.lat_deg))
            .then_with(|| a.lon_deg.total_cmp(&b.lon_deg))
    });

    let zst = encode_zst(&entries).unwrap_or_else(|e| {
        eprintln!("Failed to encode gazetteer: {e}");
        std::process::exit(1);
    });
    // Round-trip verify before writing.
    let decoded = GazetteerIndex::decode_zst(&zst).unwrap_or_else(|e| {
        eprintln!("Failed to verify encoded gazetteer: {e}");
        std::process::exit(1);
    });
    assert_eq!(decoded.len(), entries.len());

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).unwrap_or_else(|e| {
            eprintln!("Failed to create output directory: {e}");
            std::process::exit(1);
        });
    }
    write_atomic_durable(&out_path, &zst).unwrap_or_else(|e| {
        eprintln!("Failed to write '{}': {e}", out_path.display());
        std::process::exit(1);
    });

    let with_alt = entries.iter().filter(|e| !e.alt_name.is_empty()).count();
    println!(
        "Wrote {} entries ({} with alt_name) -> {} ({} bytes)",
        entries.len(),
        with_alt,
        out_path.display(),
        zst.len()
    );
    for q in [
        "sao paulo",
        "Montreal",
        "New ",
        "London",
        "Tokyo",
        "Zurich",
        "\u{043c}\u{043e}\u{0441}\u{043a}\u{0432}\u{0430}",
        "\u{0420}\u{043e}\u{0441}\u{0442}\u{043e}\u{0432}",
    ] {
        let hits = decoded.search(q, 3);
        let summary: Vec<String> = hits
            .iter()
            .map(|h| {
                format!(
                    "{} [{}] (rank={}, pop={})",
                    h.entry.name,
                    h.entry.country_code_str().unwrap_or("--"),
                    h.rank,
                    h.entry.population
                )
            })
            .collect();
        println!("  query '{q}' -> {summary:?}");
    }
}
