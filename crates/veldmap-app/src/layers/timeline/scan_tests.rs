use veldmap_storage::test_support::TestTempDir;

use super::*;

fn write_minimal_tiff_with_datetime(path: &Path, datetime: Option<&str>) {
    // Classic little-endian TIFF with 1 IFD containing ImageWidth(256),
    // ImageLength(257), and optional DateTime(306) ASCII tag.
    let mut buf = Vec::new();
    buf.extend_from_slice(b"II");
    buf.extend_from_slice(&42u16.to_le_bytes());
    buf.extend_from_slice(&8u32.to_le_bytes()); // first IFD at offset 8

    let dt_bytes: Option<Vec<u8>> = datetime.map(|s| {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        b
    });
    let entry_count: u16 = if dt_bytes.is_some() { 3 } else { 2 };
    buf.extend_from_slice(&entry_count.to_le_bytes());
    let data_offset = 8u32 + 2 + u32::from(entry_count) * 12 + 4;

    // Tag 256: ImageWidth = 16 (SHORT=3, count=1)
    buf.extend_from_slice(&256u16.to_le_bytes());
    buf.extend_from_slice(&3u16.to_le_bytes());
    buf.extend_from_slice(&1u32.to_le_bytes());
    buf.extend_from_slice(&16u32.to_le_bytes());

    // Tag 257: ImageLength = 16
    buf.extend_from_slice(&257u16.to_le_bytes());
    buf.extend_from_slice(&3u16.to_le_bytes());
    buf.extend_from_slice(&1u32.to_le_bytes());
    buf.extend_from_slice(&16u32.to_le_bytes());

    if let Some(ref dt) = dt_bytes {
        // Tag 306: DateTime (ASCII=2)
        buf.extend_from_slice(&306u16.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&(dt.len() as u32).to_le_bytes());
        buf.extend_from_slice(&data_offset.to_le_bytes());
    }
    buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
    if let Some(dt) = dt_bytes {
        buf.extend_from_slice(&dt);
    }
    std::fs::write(path, buf).expect("write synthetic tiff");
}

#[test]
fn extract_iso_date_parses_hyphenated_colon_compact_and_rejects_invalid() {
    assert_eq!(
        extract_iso_date("S2A_32TMS_2024-07-15_B08"),
        Some("2024-07-15".to_owned())
    );
    assert_eq!(
        extract_iso_date("S2A_32TMS_20240229_L2A"),
        Some("2024-02-29".to_owned())
    );
    assert_eq!(
        extract_iso_date("2023:11:04 09:42:10"),
        Some("2023-11-04".to_owned())
    );
    assert_eq!(extract_iso_date("S2A_20230229_not_leap"), None);
    assert_eq!(extract_iso_date("scene_123456789012"), None);
    assert_eq!(extract_iso_date("orthophoto_v2"), None);
    assert_eq!(extract_iso_date("scene_1969-12-31"), None);
    assert_eq!(
        extract_iso_date("scene_1970-01-01"),
        Some("1970-01-01".to_owned())
    );
    assert_eq!(
        extract_iso_date("scene_2100-12-31"),
        Some("2100-12-31".to_owned())
    );
    assert_eq!(extract_iso_date("scene_2101-01-01"), None);
}

#[test]
fn scan_dated_raster_folder_orders_filename_then_tiff_tag_306_then_lexicographic() {
    let tmp = TestTempDir::new("timeline-scan");
    let dir = tmp.path();

    // 1. Filename compact YYYYMMDD (2024-08-01)
    write_minimal_tiff_with_datetime(&dir.join("scene_20240801.tif"), None);
    // 2. No filename date, but TIFF Tag 306 = 2024:05:10 12:00:00 (must sort BEFORE 2024-08-01!)
    write_minimal_tiff_with_datetime(
        &dir.join("z_unnamed_scene.tif"),
        Some("2024:05:10 12:00:00"),
    );
    // 3. Filename ISO YYYY-MM-DD (2024-06-20)
    write_minimal_tiff_with_datetime(&dir.join("mid_2024-06-20.tif"), None);
    // 4. No filename date and no TIFF Tag 306 -> lexicographic fallback after dated items
    write_minimal_tiff_with_datetime(&dir.join("alpha_undated.tif"), None);
    write_minimal_tiff_with_datetime(&dir.join("beta_undated.tif"), None);
    // Ignored non-raster file
    std::fs::write(dir.join("notes.txt"), b"ignore").expect("write txt");

    let scanned = scan_dated_raster_folder(dir, &CancelToken::new()).expect("scan folder succeeds");
    let labels: Vec<&str> = scanned.iter().map(|s| s.date_label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "2024-05-10",
            "2024-06-20",
            "2024-08-01",
            "alpha_undated",
            "beta_undated",
        ]
    );
}
