//! Pure-Rust GIS display formatters for coordinates, metric distances,
//! ground resolutions, source pixel sizes, geodesic areas, byte sizes,
//! portable filename stems, path display names, and 1–2–5 scale bar geometry.
//!
//! Kept at crate root as a pure leaf (depending only on `std` and
//! `veldmap-core`) so `ui/`, `layers/`, `export/`, `analytics/`, and `app/`
//! can share identical formatting without cycles.

use std::path::Path;

/// Extract a human-readable display name from `path` (falling back to its full
/// display string when no valid UTF-8 filename component is present).
pub(crate) fn display_name_from_path(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

/// Sanitize an arbitrary label into a portable ASCII filename stem, replacing
/// disallowed characters with `'_'`, trimming leading/trailing `'_'` (and `'.'`
/// when `allow_dots` is `true`), optionally truncating to `max_chars`, and
/// falling back to `fallback` when the trimmed stem is empty.
pub(crate) fn sanitize_filename_stem(
    raw: &str,
    fallback: &str,
    allow_dots: bool,
    max_chars: Option<usize>,
) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') || (allow_dots && c == '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = if allow_dots {
        cleaned.trim_matches(|c| c == '_' || c == '.')
    } else {
        cleaned.trim_matches('_')
    };
    if trimmed.is_empty() {
        fallback.to_owned()
    } else if let Some(limit) = max_chars {
        trimmed.chars().take(limit).collect()
    } else {
        trimmed.to_owned()
    }
}

/// Format a latitude/longitude pair as human-readable decimal degrees with
/// hemisphere indicators.
pub(crate) fn format_lat_lon(lat_deg: f64, lon_deg: f64) -> String {
    let lat_hem = if lat_deg >= 0.0 { 'N' } else { 'S' };
    let lon_hem = if lon_deg >= 0.0 { 'E' } else { 'W' };
    format!(
        "{:.5}° {}, {:.5}° {}",
        lat_deg.abs(),
        lat_hem,
        lon_deg.abs(),
        lon_hem
    )
}

/// Format a latitude/longitude pair as compact 2-decimal degrees with
/// hemisphere indicators (e.g. `"47.24° N, 39.71° E"`) for narrow subtitles
/// such as Omnibar place suggestions.
pub(crate) fn format_lat_lon_compact(lat_deg: f64, lon_deg: f64) -> String {
    let lat_hem = if lat_deg >= 0.0 { 'N' } else { 'S' };
    let lon_hem = if lon_deg >= 0.0 { 'E' } else { 'W' };
    format!(
        "{:.2}° {}, {:.2}° {}",
        lat_deg.abs(),
        lat_hem,
        lon_deg.abs(),
        lon_hem
    )
}

/// Format a latitude/longitude pair as signed decimal degrees (`lat, lon`)
/// suitable for clipboard pasting into GIS tools and Go-To search boxes.
pub(crate) fn format_signed_dd(lat_deg: f64, lon_deg: f64) -> String {
    format!("{lat_deg:.6}, {lon_deg:.6}")
}

fn split_dms(abs_deg: f64) -> (u32, u32, u32, u32) {
    if !abs_deg.is_finite() {
        return (0, 0, 0, 0);
    }
    let total_cs = (abs_deg.clamp(0.0, 360.0) * 360_000.0).round() as u64;
    let deg = (total_cs / 360_000) as u32;
    let rem_deg = total_cs % 360_000;
    let min = (rem_deg / 6_000) as u32;
    let rem_min = rem_deg % 6_000;
    let sec = (rem_min / 100) as u32;
    let cs = (rem_min % 100) as u32;
    (deg, min, sec, cs)
}

/// Format a latitude/longitude pair in Degrees Minutes Seconds (`DD°MM'SS.SS" N`).
pub(crate) fn format_dms(lat_deg: f64, lon_deg: f64) -> String {
    if !lat_deg.is_finite() || !lon_deg.is_finite() {
        return "—".to_owned();
    }
    let lat_hem = if lat_deg >= 0.0 { 'N' } else { 'S' };
    let lon_hem = if lon_deg >= 0.0 { 'E' } else { 'W' };
    let (ld, lm, ls, lcs) = split_dms(lat_deg.abs());
    let (od, om, os, ocs) = split_dms(lon_deg.abs());
    format!("{ld}°{lm:02}'{ls:02}.{lcs:02}\" {lat_hem}, {od}°{om:02}'{os:02}.{ocs:02}\" {lon_hem}")
}

fn polar_mgrs_fallback(lat_deg: f64, lon_deg: f64) -> Option<&'static str> {
    if !lat_deg.is_finite() || !lon_deg.is_finite() || !(-90.0..=90.0).contains(&lat_deg) {
        return None;
    }
    Some(if lat_deg >= 0.0 { "UPS N" } else { "UPS S" })
}

/// Format a WGS84 coordinate as compact MGRS (10 m precision / 4 digits per
/// axis, or `"UPS N"` / `"UPS S"` in polar zones) for the single-line GIS
/// status bar.
pub(crate) fn format_mgrs_compact(lat_deg: f64, lon_deg: f64) -> String {
    veldmap_core::geo::format_wgs84_to_mgrs(lat_deg, lon_deg, 4).unwrap_or_else(|| {
        polar_mgrs_fallback(lat_deg, lon_deg)
            .unwrap_or("—")
            .to_owned()
    })
}

/// Format a WGS84 coordinate as 1 m precision MGRS (5 digits per axis) for
/// clipboard copy, with clean polar fallback including DD coordinates.
pub(crate) fn format_mgrs_copy(lat_deg: f64, lon_deg: f64) -> String {
    veldmap_core::geo::format_wgs84_to_mgrs(lat_deg, lon_deg, 5).unwrap_or_else(|| {
        match polar_mgrs_fallback(lat_deg, lon_deg) {
            Some(zone) => format!("{zone} ({})", format_lat_lon(lat_deg, lon_deg)),
            None => "—".to_owned(),
        }
    })
}

/// Format an altitude or ground distance in metres/kilometres.
pub(crate) fn format_distance_m(metres: f64) -> String {
    if metres >= 100_000.0 {
        format!("{:.0} km", metres / 1_000.0)
    } else if metres >= 10_000.0 {
        format!("{:.1} km", metres / 1_000.0)
    } else if metres >= 1_000.0 {
        format!("{:.2} km", metres / 1_000.0)
    } else if metres >= 10.0 {
        format!("{metres:.1} m")
    } else {
        format!("{metres:.2} m")
    }
}

/// Format ground resolution in `mm/px`, `cm/px`, `m/px`, or `km/px`.
pub(crate) fn format_resolution(m_per_px: f64) -> String {
    if m_per_px >= 1_000.0 {
        format!("{:.2} km/px", m_per_px / 1_000.0)
    } else if m_per_px >= 1.0 {
        format!("{m_per_px:.2} m/px")
    } else if m_per_px >= 0.01 {
        format!("{:.1} cm/px", m_per_px * 100.0)
    } else {
        format!("{:.1} mm/px", m_per_px * 1_000.0)
    }
}

/// Format an `(x, y)` native source pixel size, collapsing nearly isotropic
/// pixels (`<= 2%` difference) to a single value and formatting anisotropic
/// pixels as `mx × my`.
pub(crate) fn format_source_pixel_size(mx: f64, my: f64) -> String {
    if (mx - my).abs() / mx.max(1e-9) <= 0.02 {
        format_resolution(mx)
    } else {
        format!("{} × {}", format_resolution(mx), format_resolution(my))
    }
}

/// Format a scientific scalar cleanly (switching to scientific notation for
/// very large or very small magnitudes so values like `1.5e-6` never display
/// as `0.0000`).
pub(crate) fn format_scalar(v: f64) -> String {
    if !v.is_finite() {
        return "—".to_owned();
    }
    let abs = v.abs();
    if abs >= 10_000.0 || (abs > 0.0 && abs < 0.01) {
        format!("{v:.2e}")
    } else if abs >= 100.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.3}")
    }
}

fn format_int_with_commas(value: i64) -> String {
    let neg = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Format a colorbar tick value cleanly using unit-aware precision so degree
/// ticks display as `0°`, `22.5°`, `45°` and elevation ticks display as `0 m`,
/// `2,250 m`, `4,500 m` while unitless indices preserve [`format_scalar`].
pub(crate) fn format_colorbar_tick(v: f64, units: Option<&str>) -> String {
    if !v.is_finite() {
        return "—".to_owned();
    }
    let clean = if v.abs() < 1e-9 { 0.0 } else { v };
    match units {
        Some("°") => {
            let rounded = clean.round();
            if (clean - rounded).abs() < 0.05 {
                format!("{}°", rounded as i64)
            } else {
                format!("{clean:.1}°")
            }
        }
        Some("m") => {
            let rounded = clean.round();
            if (clean - rounded).abs() < 0.05 {
                format!("{} m", format_int_with_commas(rounded as i64))
            } else {
                format!("{clean:.1} m")
            }
        }
        _ => format_scalar(clean),
    }
}

fn format_bytes_with_units(bytes: u64, kib: &str, mib: &str, gib: &str) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} {gib}", b / GIB)
    } else if b >= MIB {
        format!("{:.1} {mib}", b / MIB)
    } else if b >= KIB {
        format!("{:.1} {kib}", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Format a byte count cleanly in `B`, `KB`, `MB`, or `GB` (base-1024) for
/// session network transfer indicators.
pub(crate) fn format_bytes(bytes: u64) -> String {
    format_bytes_with_units(bytes, "KB", "MB", "GB")
}

/// Format a byte count cleanly in IEC binary units (`B`, `KiB`, `MiB`, `GiB`)
/// for uncompressed raster size estimates.
pub(crate) fn format_bytes_iec(bytes: u64) -> String {
    format_bytes_with_units(bytes, "KiB", "MiB", "GiB")
}

/// Format area cleanly in `m²`, `ha`, or `km²`.
pub(crate) fn format_area_m2(area_m2: f64) -> String {
    if !area_m2.is_finite() || area_m2 <= 0.0 {
        "0 m²".to_owned()
    } else if area_m2 >= 1_000_000.0 {
        format!("{:.3} km²", area_m2 / 1_000_000.0)
    } else if area_m2 >= 10_000.0 {
        format!("{:.3} ha", area_m2 / 10_000.0)
    } else {
        format!("{area_m2:.1} m²")
    }
}

const METRES_PER_FOOT: f64 = 0.3048;
const FEET_PER_MILE: f64 = 5_280.0;
const SQ_METRES_PER_SQ_FOOT: f64 = METRES_PER_FOOT * METRES_PER_FOOT;
const SQ_METRES_PER_ACRE: f64 = 4_046.856_422_4;
const SQ_METRES_PER_SQ_MILE: f64 = 2_589_988.110_336;

/// Format a ground distance cleanly in imperial units (`ft` or `mi`).
pub(crate) fn format_distance_imperial(metres: f64) -> String {
    if !metres.is_finite() || metres <= 0.0 {
        return "0 ft".to_owned();
    }
    let feet = metres / METRES_PER_FOOT;
    if feet >= FEET_PER_MILE {
        let miles = feet / FEET_PER_MILE;
        if miles >= 100.0 {
            format!("{miles:.0} mi")
        } else if miles >= 10.0 {
            format!("{miles:.1} mi")
        } else {
            format!("{miles:.2} mi")
        }
    } else if feet >= 100.0 {
        format!("{feet:.0} ft")
    } else {
        format!("{feet:.1} ft")
    }
}

/// Format an area cleanly in imperial units (`ft²`, `ac`, or `mi²`).
pub(crate) fn format_area_imperial(area_m2: f64) -> String {
    if !area_m2.is_finite() || area_m2 <= 0.0 {
        "0 ft²".to_owned()
    } else if area_m2 >= SQ_METRES_PER_SQ_MILE {
        format!("{:.3} mi²", area_m2 / SQ_METRES_PER_SQ_MILE)
    } else if area_m2 >= SQ_METRES_PER_ACRE * 0.1 {
        format!("{:.2} ac", area_m2 / SQ_METRES_PER_ACRE)
    } else {
        format!("{:.1} ft²", area_m2 / SQ_METRES_PER_SQ_FOOT)
    }
}

/// Choose a clean `1–2–5` metric scale-bar distance and its exact screen width
/// in logical points for `m_per_pt` ground metres per logical point.
///
/// The returned width always equals `bar_m / m_per_pt` (falling in
/// `[0.4 * max_width_pt, max_width_pt]`), so the visual bar never distorts
/// metric scale.
pub(crate) fn compute_scale_bar(m_per_pt: f64, max_width_pt: f32) -> (String, f32) {
    let max_w = f64::from(max_width_pt).max(1.0);
    if !m_per_pt.is_finite() || m_per_pt <= 0.0 {
        return ("0 m".to_owned(), 0.0);
    }
    let target_m = m_per_pt * max_w;
    let exponent = target_m.log10().floor();
    let decade = 10_f64.powf(exponent);
    let mantissa = target_m / decade;
    let nice = if mantissa >= 5.0 {
        5.0
    } else if mantissa >= 2.0 {
        2.0
    } else {
        1.0
    };
    let bar_m = nice * decade;
    let width_pt = (bar_m / m_per_pt) as f32;

    let label = if bar_m >= 1_000.0 {
        format!("{} km", (bar_m / 1_000.0).round() as u64)
    } else if bar_m >= 1.0 {
        format!("{} m", bar_m.round() as u64)
    } else if bar_m >= 0.01 {
        format!("{} cm", (bar_m * 100.0).round() as u64)
    } else if bar_m >= 0.001 {
        format!("{} mm", (bar_m * 1_000.0).round() as u64)
    } else {
        format!("{:.2} mm", bar_m * 1_000.0)
    };
    (label, width_pt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_coordinates_distances_resolutions_and_areas_cleanly() {
        assert_eq!(format_lat_lon(47.2357, 39.7015), "47.23570° N, 39.70150° E");
        assert_eq!(
            format_lat_lon(-33.8688, -70.6693),
            "33.86880° S, 70.66930° W"
        );
        assert_eq!(format_distance_m(2.5), "2.50 m");
        assert_eq!(format_distance_m(42.3), "42.3 m");
        assert_eq!(format_distance_m(1_500.0), "1.50 km");
        assert_eq!(format_distance_m(25_400.0), "25.4 km");
        assert_eq!(format_distance_m(14_000_000.0), "14000 km");
        assert_eq!(format_resolution(0.002), "2.0 mm/px");
        assert_eq!(format_resolution(0.15), "15.0 cm/px");
        assert_eq!(format_resolution(10.0), "10.00 m/px");
        assert_eq!(format_resolution(2_500.0), "2.50 km/px");
        assert_eq!(format_source_pixel_size(10.0, 10.1), "10.00 m/px");
        assert_eq!(
            format_source_pixel_size(10.0, 20.0),
            "10.00 m/px × 20.00 m/px"
        );
        assert_eq!(format_area_m2(0.0), "0 m²");
        assert_eq!(format_area_m2(-5.0), "0 m²");
        assert_eq!(format_area_m2(f64::NAN), "0 m²");
        assert_eq!(format_area_m2(450.5), "450.5 m²");
        assert_eq!(format_area_m2(25_000.0), "2.500 ha");
        assert_eq!(format_area_m2(3_500_000.0), "3.500 km²");
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024 + 512 * 1024), "2.5 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");
        assert_eq!(format_bytes_iec(0), "0 B");
        assert_eq!(format_bytes_iec(1536), "1.5 KiB");
        assert_eq!(format_bytes_iec(2 * 1024 * 1024 + 512 * 1024), "2.5 MiB");
        assert_eq!(format_bytes_iec(2 * 1024 * 1024 * 1024), "2.00 GiB");
        assert_eq!(
            display_name_from_path(Path::new("/tmp/scenes/demo.tif")),
            "demo.tif"
        );
        assert_eq!(
            sanitize_filename_stem("  Field #1 / North  ", "fallback", false, Some(48)),
            "Field__1___North"
        );
        assert_eq!(
            sanitize_filename_stem("___", "boundaries", false, None),
            "boundaries"
        );
        assert_eq!(
            sanitize_filename_stem("..scene.v2.tif..", "veldmap_export", true, None),
            "scene.v2.tif"
        );
        assert_eq!(
            sanitize_filename_stem(&"a".repeat(60), "fallback", false, Some(48)).len(),
            48
        );
        assert_eq!(format_scalar(0.0), "0.000");
        assert_eq!(format_scalar(1.5e-6), "1.50e-6");
        assert_eq!(format_scalar(42.125), "42.125");
        assert_eq!(format_scalar(250.4), "250.4");
        assert_eq!(format_scalar(25_000.0), "2.50e4");
        assert_eq!(format_scalar(f64::NAN), "—");
        assert_eq!(format_signed_dd(47.2357, 39.7015), "47.235700, 39.701500");
        assert_eq!(
            format_dms(47.5, -122.25),
            "47°30'00.00\" N, 122°15'00.00\" W"
        );
        // 59.9999 seconds rollover must carry cleanly into the next degree/minute, never `60.00"`.
        assert_eq!(
            format_dms(47.999_999_9, -0.000_000_1),
            "48°00'00.00\" N, 0°00'00.00\" W"
        );
        assert_eq!(format_dms(f64::NAN, 0.0), "—");
        assert_eq!(format_mgrs_compact(0.0, 0.0), "31N AA 6602 0000");
        assert_eq!(format_mgrs_compact(85.0, 10.0), "UPS N");
        assert_eq!(format_mgrs_compact(95.0, 10.0), "—");
        assert_eq!(format_mgrs_compact(f64::NAN, 0.0), "—");
        assert!(format_mgrs_copy(-85.0, 10.0).starts_with("UPS S ("));
        assert_eq!(format_mgrs_copy(f64::NAN, 0.0), "—");

        // Colorbar ticks: clean degree and elevation metre formatting without trailing zeros.
        assert_eq!(format_colorbar_tick(0.0, Some("°")), "0°");
        assert_eq!(format_colorbar_tick(22.5, Some("°")), "22.5°");
        assert_eq!(format_colorbar_tick(45.0, Some("°")), "45°");
        assert_eq!(format_colorbar_tick(0.0, Some("m")), "0 m");
        assert_eq!(format_colorbar_tick(2_250.0, Some("m")), "2,250 m");
        assert_eq!(format_colorbar_tick(4_500.0, Some("m")), "4,500 m");
        assert_eq!(format_colorbar_tick(-150.0, Some("m")), "-150 m");
        assert_eq!(format_colorbar_tick(-0.2, None), "-0.200");
        assert_eq!(format_colorbar_tick(f64::NAN, Some("°")), "—");

        // Imperial distance & area formatters for Measure tool.
        assert_eq!(format_distance_imperial(0.0), "0 ft");
        assert_eq!(format_distance_imperial(10.0), "32.8 ft");
        assert_eq!(format_distance_imperial(500.0), "1640 ft");
        assert_eq!(format_distance_imperial(1_609.344), "1.00 mi");
        assert_eq!(format_distance_imperial(25_000.0), "15.5 mi");
        assert_eq!(format_area_imperial(0.0), "0 ft²");
        assert_eq!(format_area_imperial(100.0), "1076.4 ft²");
        assert_eq!(format_area_imperial(4_046.856_422_4), "1.00 ac");
        assert_eq!(format_area_imperial(5_179_976.220_672), "2.000 mi²");
    }

    #[test]
    fn scale_bar_selects_nice_1_2_5_increments_and_stays_metrically_accurate() {
        let (label, w) = compute_scale_bar(10.0, 150.0);
        assert_eq!(label, "1 km");
        assert!((w - 100.0).abs() < 1e-3);

        let (label_m, w_m) = compute_scale_bar(0.02, 150.0);
        assert_eq!(label_m, "2 m");
        assert!((w_m - 100.0).abs() < 1e-3);

        let (label_cm, w_cm) = compute_scale_bar(0.001_5, 160.0);
        assert_eq!(label_cm, "20 cm");
        assert!((w_cm - (0.20 / 0.001_5) as f32).abs() < 1e-3);

        // Extreme close-up in a narrow pane must use mm rather than distorting width.
        let (label_mm, w_mm) = compute_scale_bar(0.000_5, 12.0);
        assert_eq!(label_mm, "5 mm");
        assert!((w_mm - 10.0).abs() < 1e-3);

        // Non-finite or non-positive resolutions degrade gracefully.
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(compute_scale_bar(bad, 160.0), ("0 m".to_owned(), 0.0));
        }
    }
}
