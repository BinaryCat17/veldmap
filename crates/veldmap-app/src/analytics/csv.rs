//! RFC 4180 CSV serialization for 1D pixel time-series and multi-polygon AOI
//! zonal statistics / temporal series, with ISO-8601 UTC timestamps, explicit
//! units, documented `QA`-masked row convention, and full provenance/audit
//! columns.
//!
//! ## `QA`-Masked / NoData / Failed Row Convention
//! - Every row carries an explicit `status` column (`ok` | `qa_masked` |
//!   `nodata` | `failed`) and an `error` column (empty unless `failed`).
//! - When `status != ok`, quantitative value/statistic columns are emitted as
//!   empty strings (`""`)—never `0.0`—while `valid_px`, `qa_masked_px`,
//!   `nodata_px`, and `area_m2` (plus `qa_value`/`qa_label` for 1D series)
//!   record exact audit counts.

use super::types::{AnalyticsResult, PixelSeriesResult, ZonalSeriesResult};

/// Normalize a timeline date/sort label into an ISO-8601 UTC timestamp string
/// (preserving full RFC 3339 / ISO-8601 UTC timestamps, normalizing bare
/// `YYYY-MM-DD` dates to `YYYY-MM-DDT00:00:00Z`, and leaving non-date labels
/// intact).
pub(crate) fn normalize_iso8601_utc(sort_key: &str, date_label: &str) -> String {
    let candidate = if !sort_key.trim().is_empty() {
        sort_key.trim()
    } else {
        date_label.trim()
    };
    let bytes = candidate.as_bytes();
    if is_yyyy_mm_dd_bytes(bytes) {
        return format!("{candidate}T00:00:00Z");
    }
    if bytes.len() >= 19
        && is_yyyy_mm_dd_bytes(&bytes[..10])
        && matches!(bytes[10], b'T' | b't' | b' ')
        && is_hh_mm_ss_bytes(&bytes[11..19])
    {
        let mut tail = &bytes[19..];
        // Optional fractional seconds `.<digits>`
        if tail.first() == Some(&b'.') {
            let frac_len = tail[1..].iter().take_while(|b| b.is_ascii_digit()).count();
            if frac_len == 0 {
                return candidate.to_owned();
            }
            tail = &tail[1 + frac_len..];
        }
        let valid_tz = tail.is_empty() || matches!(tail, [b'Z' | b'z']) || is_tz_offset_bytes(tail);
        if valid_tz {
            let mut s = candidate.to_owned();
            if s.as_bytes()[10] != b'T' {
                s.replace_range(10..11, "T");
            }
            if tail.is_empty() {
                s.push('Z');
            } else if tail == [b'z'] {
                s.pop();
                s.push('Z');
            }
            return s;
        }
    }
    if is_yyyy_mm_dd_bytes(date_label.trim().as_bytes()) {
        return format!("{}T00:00:00Z", date_label.trim());
    }
    candidate.to_owned()
}

fn is_yyyy_mm_dd_bytes(b: &[u8]) -> bool {
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn is_hh_mm_ss_bytes(b: &[u8]) -> bool {
    if b.len() != 8
        || b[2] != b':'
        || b[5] != b':'
        || !b[0..2].iter().all(u8::is_ascii_digit)
        || !b[3..5].iter().all(u8::is_ascii_digit)
        || !b[6..8].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let hh = (b[0] - b'0') * 10 + (b[1] - b'0');
    let mm = (b[3] - b'0') * 10 + (b[4] - b'0');
    let ss = (b[6] - b'0') * 10 + (b[7] - b'0');
    hh <= 23 && mm <= 59 && ss <= 60
}

fn is_tz_offset_bytes(b: &[u8]) -> bool {
    if !matches!(b.first(), Some(b'+' | b'-')) {
        return false;
    }
    let rest = &b[1..];
    match rest.len() {
        2 => rest.iter().all(u8::is_ascii_digit),
        4 => rest.iter().all(u8::is_ascii_digit),
        5 => {
            rest[2] == b':'
                && rest[0..2].iter().all(u8::is_ascii_digit)
                && rest[3..5].iter().all(u8::is_ascii_digit)
        }
        _ => false,
    }
}

/// Escape one field per RFC 4180 (quoting fields containing `,`, `"`, `\r`, or
/// `\n` and doubling internal quotes).
fn write_csv_field(out: &mut String, field: &str) {
    let needs_quotes = field
        .bytes()
        .any(|b| matches!(b, b',' | b'"' | b'\r' | b'\n'));
    if !needs_quotes {
        out.push_str(field);
        return;
    }
    out.push('"');
    for ch in field.chars() {
        if ch == '"' {
            out.push_str("\"\"");
        } else {
            out.push(ch);
        }
    }
    out.push('"');
}

fn write_csv_row(out: &mut String, fields: &[String]) {
    for (idx, field) in fields.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        write_csv_field(out, field);
    }
    out.push_str("\r\n");
}

fn fmt_opt_f64(val: Option<f64>) -> String {
    match val {
        Some(v) if v.is_finite() => format!("{v:.8}"),
        _ => String::new(),
    }
}

fn fmt_qa_mask_bits(bits: Option<u32>) -> String {
    match bits {
        Some(b) => format!("0x{b:08X}"),
        None => String::new(),
    }
}

/// Export any [`AnalyticsResult`] as RFC 4180 CSV (`\r\n` line endings).
pub(crate) fn export_analytics_csv(result: &AnalyticsResult) -> String {
    match result {
        AnalyticsResult::Pixel(px) => export_pixel_series_csv(px),
        AnalyticsResult::Zonal(zonal) => export_zonal_series_csv(zonal),
    }
}

/// Export a 1D single-pixel time-series as RFC 4180 CSV.
pub(crate) fn export_pixel_series_csv(res: &PixelSeriesResult) -> String {
    let mut out = String::new();
    let header = [
        "lat_deg",
        "lon_deg",
        "epoch_index",
        "timestamp_utc",
        "status",
        "value",
        "qa_value",
        "qa_label",
        "valid_px",
        "qa_masked_px",
        "nodata_px",
        "area_m2",
        "unit",
        "layer_name",
        "formula_or_band",
        "crs",
        "qa_mask_bits",
        "error",
        "scene_id",
    ];
    write_csv_row(
        &mut out,
        &header.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
    );

    let unit = res.unit.as_deref().unwrap_or("dimensionless");
    let qa_bits = fmt_qa_mask_bits(res.qa_mask_bits);
    let lat_s = format!("{:.8}", res.lat_deg);
    let lon_s = format!("{:.8}", res.lon_deg);

    for pt in &res.points {
        let (valid_px, qa_masked_px, nodata_px) = match pt.status {
            super::types::EpochRowStatus::Ok => (1u64, 0u64, 0u64),
            super::types::EpochRowStatus::QaMasked => (0, 1, 0),
            super::types::EpochRowStatus::Nodata => (0, 0, 1),
            super::types::EpochRowStatus::Failed => (0, 0, 0),
        };
        let fields = vec![
            lat_s.clone(),
            lon_s.clone(),
            pt.epoch_index.to_string(),
            pt.timestamp_utc.clone(),
            pt.status.csv_code().to_owned(),
            fmt_opt_f64(pt.value),
            pt.qa_value.map_or_else(String::new, |c| c.to_string()),
            pt.qa_label.clone().unwrap_or_default(),
            valid_px.to_string(),
            qa_masked_px.to_string(),
            nodata_px.to_string(),
            "0".to_owned(),
            unit.to_owned(),
            res.layer_name.clone(),
            res.formula_or_band.clone(),
            res.crs.clone(),
            qa_bits.clone(),
            pt.error.clone().unwrap_or_default(),
            pt.scene_id.clone().unwrap_or_default(),
        ];
        write_csv_row(&mut out, &fields);
    }
    out
}

/// Export multi-polygon AOI zonal statistics / temporal series as RFC 4180 CSV.
pub(crate) fn export_zonal_series_csv(res: &ZonalSeriesResult) -> String {
    let mut out = String::new();
    let mut header: Vec<String> = [
        "polygon_id",
        "polygon_name",
        "epoch_index",
        "timestamp_utc",
        "status",
        "valid_px",
        "qa_masked_px",
        "nodata_px",
        "area_m2",
        "weighting",
        "quantiles_approx",
        "mean",
        "median",
        "std_dev",
        "min",
        "max",
        "p10",
        "p25",
        "p75",
        "p90",
        "unit",
        "layer_name",
        "formula_or_band",
        "crs",
        "qa_mask_bits",
        "error",
        "scene_id",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    for (idx, sec) in res.secondary_metrics.iter().enumerate() {
        let prefix = if sec.metric_label.eq_ignore_ascii_case("slope") {
            "slope_deg".to_owned()
        } else {
            format!("secondary_{idx}")
        };
        header.push(format!("{prefix}_status"));
        header.push(format!("{prefix}_mean"));
        header.push(format!("{prefix}_median"));
        header.push(format!("{prefix}_weighting"));
        header.push(format!("{prefix}_crs"));
    }
    write_csv_row(&mut out, &header);

    let unit = res.unit.as_deref().unwrap_or("dimensionless");
    let qa_bits = fmt_qa_mask_bits(res.qa_mask_bits);
    let weighting = res.weighting.csv_code();

    for row in &res.rows {
        let st = &row.stats;
        let feature_row_index = res
            .polygons
            .iter()
            .find(|p| p.polygon_index == row.polygon_index)
            .map(|p| p.feature_row_index);
        let mut fields = vec![
            row.polygon_id.clone(),
            row.polygon_name.clone(),
            row.epoch_index.to_string(),
            row.timestamp_utc.clone(),
            row.status.csv_code().to_owned(),
            st.valid_px.to_string(),
            st.qa_masked_px.to_string(),
            st.nodata_px.to_string(),
            if st.area_m2.is_finite() {
                format!("{:.3}", st.area_m2)
            } else {
                String::new()
            },
            weighting.to_owned(),
            if st.quantiles_approx { "true" } else { "false" }.to_owned(),
            fmt_opt_f64(st.mean),
            fmt_opt_f64(st.median),
            fmt_opt_f64(st.std_dev),
            fmt_opt_f64(st.min),
            fmt_opt_f64(st.max),
            fmt_opt_f64(st.p10),
            fmt_opt_f64(st.p25),
            fmt_opt_f64(st.p75),
            fmt_opt_f64(st.p90),
            unit.to_owned(),
            res.layer_name.clone(),
            res.formula_or_band.clone(),
            res.crs.clone(),
            qa_bits.clone(),
            row.error.clone().unwrap_or_default(),
            row.scene_id.clone().unwrap_or_default(),
        ];
        for sec in &res.secondary_metrics {
            let matched = feature_row_index
                .and_then(|fri| sec.rows.iter().find(|r| r.feature_row_index == fri));
            match matched {
                Some(sec_row) => {
                    fields.push(sec_row.status.csv_code().to_owned());
                    fields.push(fmt_opt_f64(sec_row.stats.mean));
                    fields.push(fmt_opt_f64(sec_row.stats.median));
                }
                None => {
                    fields.push(
                        if sec.error.is_some() {
                            "failed"
                        } else {
                            "nodata"
                        }
                        .to_owned(),
                    );
                    fields.push(String::new());
                    fields.push(String::new());
                }
            }
            fields.push(sec.weighting.csv_code().to_owned());
            fields.push(sec.crs.clone());
        }
        write_csv_row(&mut out, &fields);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::types::{EpochRowStatus, PolygonEpochRow, PolygonZonalStats, WeightMode};
    use crate::layers::LayerId;

    #[test]
    fn rfc4180_escaping_and_iso8601_normalization() {
        assert_eq!(
            normalize_iso8601_utc("2025-07-14", "2025-07-14"),
            "2025-07-14T00:00:00Z"
        );
        assert_eq!(
            normalize_iso8601_utc("2025-07-14T10:20:30Z", "2025-07-14"),
            "2025-07-14T10:20:30Z"
        );

        let zonal = ZonalSeriesResult {
            layer_id: LayerId::from_raw_for_test(1),
            layer_name: "Field, \"North\" NDVI".to_owned(),
            aoi_name: "Parcels".to_owned(),
            formula_or_band: "NDVI".to_owned(),
            unit: None,
            crs: "EPSG:32637 (UTM 37N)".to_owned(),
            qa_mask_bits: Some(0x0000_0709),
            weighting: WeightMode::Unweighted,
            polygons: Vec::new(),
            epochs: Vec::new(),
            rows: vec![PolygonEpochRow {
                polygon_index: 0,
                polygon_id: "P,1".to_owned(),
                polygon_name: "Plot \"A\"".to_owned(),
                epoch_index: 0,
                date_label: "2025-07-14".to_owned(),
                timestamp_utc: "2025-07-14T00:00:00Z".to_owned(),
                scene_id: None,
                status: EpochRowStatus::QaMasked,
                stats: PolygonZonalStats {
                    valid_px: 0,
                    qa_masked_px: 12,
                    nodata_px: 2,
                    area_m2: 1200.5,
                    ..PolygonZonalStats::default()
                },
                error: None,
            }],
            secondary_metrics: Vec::new(),
        };

        let csv = export_zonal_series_csv(&zonal);
        assert!(csv.contains("\r\n"));
        assert!(csv.contains("\"P,1\",\"Plot \"\"A\"\"\""));
        assert!(csv.contains("\"Field, \"\"North\"\" NDVI\""));
        assert!(csv.contains(
            "2025-07-14T00:00:00Z,qa_masked,0,12,2,1200.500,unweighted,false,,,,,,,,,,dimensionless"
        ));
        assert!(csv.contains("0x00000709"));
    }

    #[test]
    fn normalize_iso8601_utc_handles_multibyte_utf8_and_non_time_suffixes() {
        // 1 ASCII byte + 12 two-byte Latin characters (25 UTF-8 bytes; byte index 10
        // lands inside a multi-byte character).
        let label = "a\u{00E9}\u{00E9}\u{00E9}\u{00E9}\u{00E9}\u{00E9}\u{00E9}\u{00E9}\u{00E9}\u{00E9}\u{00E9}\u{00E9}";
        assert!(!label.is_char_boundary(10));
        assert_eq!(normalize_iso8601_utc(label, label), label);

        // Space-separated timestamps normalize, while non-time labels remain intact.
        assert_eq!(
            normalize_iso8601_utc("2025-07-14 10:20:30", "2025-07-14"),
            "2025-07-14T10:20:30Z"
        );
        assert_eq!(
            normalize_iso8601_utc("2025-07-14 sentinel2", "2025-07-14 sentinel2"),
            "2025-07-14 sentinel2"
        );
        assert_eq!(
            normalize_iso8601_utc("2025-07-14 North-Plot", "2025-07-14 North-Plot"),
            "2025-07-14 North-Plot"
        );
    }
}
