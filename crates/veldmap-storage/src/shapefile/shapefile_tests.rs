use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};

use dbase::{FieldName, FieldValue, Record, TableWriterBuilder};
use shapefile::{Point, Polygon as ShpPolygon, PolygonRing, Polyline as ShpPolyline, Writer};
use veldmap_core::geo::{AttributeValue, CrsSpec, GeoJsonGeometry, GeoPoint};

use super::encoding::{encoding_from_cpg_label, encoding_from_dbf_ldid, resolve_dbf_encoding};
use super::*;
use crate::test_support::TestTempDir as TempDir;

const UTM37N_WKT: &str = concat!(
    r#"PROJCS["WGS 84 / UTM zone 37N",GEOGCS["WGS 84","#,
    r#"DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],"#,
    r#"PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],"#,
    r#"PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],"#,
    r#"PARAMETER["central_meridian",39],PARAMETER["scale_factor",0.9996],"#,
    r#"PARAMETER["false_easting",500000],PARAMETER["false_northing",0],"#,
    r#"UNIT["metre",1]]"#,
);

#[test]
fn cpg_and_dbf_ldid_encoding_tables_cover_cp1251_cp1252_utf8_and_aliases() {
    assert_eq!(encoding_from_cpg_label("UTF-8"), Some(encoding_rs::UTF_8));
    assert_eq!(encoding_from_cpg_label("65001"), Some(encoding_rs::UTF_8));
    assert_eq!(
        encoding_from_cpg_label("CP1251"),
        Some(encoding_rs::WINDOWS_1251)
    );
    assert_eq!(
        encoding_from_cpg_label("ANSI 1251"),
        Some(encoding_rs::WINDOWS_1251)
    );
    assert_eq!(
        encoding_from_cpg_label("windows-1252"),
        Some(encoding_rs::WINDOWS_1252)
    );
    assert_eq!(
        encoding_from_cpg_label("WINDOWS1251"),
        Some(encoding_rs::WINDOWS_1251)
    );
    assert_eq!(
        encoding_from_cpg_label("WINDOWS 1251"),
        Some(encoding_rs::WINDOWS_1251)
    );
    assert_eq!(
        encoding_from_cpg_label("ISO-8859-1"),
        Some(encoding_rs::WINDOWS_1252)
    );
    assert_eq!(
        encoding_from_cpg_label("OEM 866"),
        Some(encoding_rs::IBM866)
    );
    assert_eq!(
        encoding_from_cpg_label("LDID/87"),
        Some(encoding_rs::WINDOWS_1252)
    );
    assert_eq!(encoding_from_cpg_label("KOI8-R"), Some(encoding_rs::KOI8_R));

    assert_eq!(
        encoding_from_dbf_ldid(0x57),
        Some(encoding_rs::WINDOWS_1252)
    );
    assert_eq!(
        encoding_from_dbf_ldid(0xC9),
        Some(encoding_rs::WINDOWS_1251)
    );
    assert_eq!(encoding_from_dbf_ldid(0x65), Some(encoding_rs::IBM866));
    assert_eq!(encoding_from_dbf_ldid(0xF0), Some(encoding_rs::UTF_8));
    assert_eq!(encoding_from_dbf_ldid(0x00), None);

    // .cpg takes precedence over .dbf LDID byte.
    let resolved = resolve_dbf_encoding(Some("CP1251"), Some(0x57));
    assert_eq!(resolved.name(), "windows-1251");
}

#[test]
fn shapefile_reads_projected_multipolygon_with_nested_hole_and_island_containment() {
    let dir = TempDir::new("shp_multipolygon");
    let shp_path = dir.path().join("parcels.shp");
    let prj_path = dir.path().join("parcels.PRJ"); // verify case-insensitive sidecar lookup

    let utm37 = CrsSpec::from_epsg(32637).expect("UTM 37N");
    let (cx, cy) = utm37
        .from_wgs84(GeoPoint::new(47.2, 39.5))
        .expect("UTM center");

    // Outer 1: 4000 m x 4000 m square (CW in ESRI spec).
    let outer1 = PolygonRing::Outer(vec![
        Point::new(cx, cy),
        Point::new(cx, cy + 4000.0),
        Point::new(cx + 4000.0, cy + 4000.0),
        Point::new(cx + 4000.0, cy),
        Point::new(cx, cy),
    ]);
    // Hole inside Outer 1: 2000 m x 2000 m (CCW in ESRI spec).
    let hole1 = PolygonRing::Inner(vec![
        Point::new(cx + 1000.0, cy + 1000.0),
        Point::new(cx + 3000.0, cy + 1000.0),
        Point::new(cx + 3000.0, cy + 3000.0),
        Point::new(cx + 1000.0, cy + 3000.0),
        Point::new(cx + 1000.0, cy + 1000.0),
    ]);
    // Nested island inside Hole 1: 1000 m x 1000 m (CW outer).
    let island = PolygonRing::Outer(vec![
        Point::new(cx + 1500.0, cy + 1500.0),
        Point::new(cx + 1500.0, cy + 2500.0),
        Point::new(cx + 2500.0, cy + 2500.0),
        Point::new(cx + 2500.0, cy + 1500.0),
        Point::new(cx + 1500.0, cy + 1500.0),
    ]);
    // Hole inside the nested island: 400 m x 400 m (must attach to island, NOT outer1!).
    let island_hole = PolygonRing::Inner(vec![
        Point::new(cx + 1800.0, cy + 1800.0),
        Point::new(cx + 2200.0, cy + 1800.0),
        Point::new(cx + 2200.0, cy + 2200.0),
        Point::new(cx + 1800.0, cy + 2200.0),
        Point::new(cx + 1800.0, cy + 1800.0),
    ]);

    let shp_poly = ShpPolygon::with_rings(vec![outer1, hole1, island, island_hole]);

    let table_builder = TableWriterBuilder::new()
        .add_character_field(FieldName::try_from("NAME").expect("field"), 32)
        .add_numeric_field(FieldName::try_from("AREA_HA").expect("field"), 10, 2)
        .add_logical_field(FieldName::try_from("ACTIVE").expect("field"))
        .add_date_field(FieldName::try_from("SURVEY").expect("field"));

    let mut writer = Writer::from_path(&shp_path, table_builder).expect("shp writer");
    let mut rec = Record::default();
    rec.insert(
        "NAME".to_owned(),
        FieldValue::Character(Some("Block 1".to_owned())),
    );
    rec.insert("AREA_HA".to_owned(), FieldValue::Numeric(Some(1284.0)));
    rec.insert("ACTIVE".to_owned(), FieldValue::Logical(Some(true)));
    rec.insert(
        "SURVEY".to_owned(),
        FieldValue::Date(Some(dbase::Date::new(15, 5, 2026).expect("valid date"))),
    );
    writer
        .write_shape_and_record(&shp_poly, &rec)
        .expect("write polygon record");
    drop(writer);
    std::fs::write(&prj_path, UTM37N_WKT).expect("write .PRJ");

    let table = read_shapefile(&shp_path, &ShapefileReadOptions::default()).expect("read shp");
    assert_eq!(table.len(), 1);
    assert_eq!(table.layer_name(), Some("parcels"));
    assert_eq!(
        table.attribute(0, "NAME"),
        Some(AttributeValue::Text("Block 1".to_owned()))
    );
    assert_eq!(
        table.attribute(0, "ACTIVE"),
        Some(AttributeValue::Bool(true))
    );
    assert_eq!(
        table.attribute(0, "SURVEY"),
        Some(AttributeValue::Date("2026-05-15".to_owned()))
    );

    // Must assemble into a 2-polygon MultiPolygon where BOTH outer1 and island each got 1 hole!
    let Some(GeoJsonGeometry::MultiPolygon(polys)) = table.geometry(0) else {
        panic!("expected MultiPolygon");
    };
    assert_eq!(polys.len(), 2);
    assert_eq!(polys[0].holes.len(), 1);
    assert_eq!(polys[1].holes.len(), 1);

    // Verify hit-testing distinguishes outer shell, hole1, nested island, and island_hole:
    let pt_in_outer_shell = utm37.to_wgs84(cx + 500.0, cy + 500.0).expect("shell");
    let pt_in_hole1 = utm37.to_wgs84(cx + 1200.0, cy + 1200.0).expect("hole1");
    let pt_in_island = utm37.to_wgs84(cx + 1650.0, cy + 1650.0).expect("island");
    let pt_in_island_hole = utm37
        .to_wgs84(cx + 2000.0, cy + 2000.0)
        .expect("island hole");

    assert_eq!(table.hit_test(pt_in_outer_shell, 5.0), vec![0]);
    assert!(table.hit_test(pt_in_hole1, 5.0).is_empty());
    assert_eq!(table.hit_test(pt_in_island, 5.0), vec![0]);
    assert!(table.hit_test(pt_in_island_hole, 5.0).is_empty());

    // Planar source-CRS area should equal (16 - 4) + (1 - 0.16) = 12.84 km² = 12,840,000 m²!
    let planar = table.feature_planar_area_m2(0).expect("planar area");
    assert!(
        (planar.area_m2 - 12_840_000.0).abs() < 10.0,
        "expected ~12,840,000 m², got {}",
        planar.area_m2
    );
}

#[test]
fn shapefile_decodes_cp1251_via_cpg_and_dbf_ldid_byte() {
    let dir = TempDir::new("shp_cp1251");
    let shp_path = dir.path().join("fields.shp");
    let dbf_path = dir.path().join("fields.dbf");
    let cpg_path = dir.path().join("fields.cpg");

    // Expected text using Unicode escapes only (English-only CI hygiene):
    // Cyrillic word "Pole" = U+041F U+043E U+043B U+0435
    let expected_word = "\u{041F}\u{043E}\u{043B}\u{0435}";
    let (cp1251_bytes, _, had_errors) = encoding_rs::WINDOWS_1251.encode(expected_word);
    assert!(!had_errors);
    assert_eq!(cp1251_bytes.as_ref(), &[0xCF, 0xEE, 0xEB, 0xE5]);

    // Write a WGS84 point shapefile with a placeholder ASCII field of length 16,
    // then patch the raw DBF field bytes with CP1251 bytes to simulate a legacy GIS writer.
    let table_builder = TableWriterBuilder::new()
        .add_character_field(FieldName::try_from("LABEL").expect("field"), 16);
    let mut writer = Writer::from_path(&shp_path, table_builder).expect("writer");
    let mut rec = Record::default();
    rec.insert(
        "LABEL".to_owned(),
        FieldValue::Character(Some("XXXX".to_owned())),
    );
    writer
        .write_shape_and_record(&Point::new(39.7, 47.2), &rec)
        .expect("write point");
    drop(writer);

    // Patch "XXXX" in the DBF record with CP1251 bytes [0xCF, 0xEE, 0xEB, 0xE5].
    let mut dbf_raw = std::fs::read(&dbf_path).expect("read dbf");
    let pos = dbf_raw
        .windows(4)
        .position(|w| w == b"XXXX")
        .expect("locate placeholder");
    dbf_raw[pos..pos + 4].copy_from_slice(&cp1251_bytes);
    // Set DBF LDID header byte 29 to 0xC9 (Windows-1251).
    dbf_raw[29] = 0xC9;
    std::fs::write(&dbf_path, &dbf_raw).expect("write patched dbf");

    // 1) Without .cpg, LDID byte 0xC9 decodes CP1251 cleanly!
    let table_ldid =
        read_shapefile(&shp_path, &ShapefileReadOptions::default()).expect("read via LDID");
    assert_eq!(
        table_ldid.attribute(0, "LABEL"),
        Some(AttributeValue::Text(expected_word.to_owned()))
    );

    // 2) Clear LDID byte to 0x00 and write .cpg = "CP1251": .cpg decodes CP1251 cleanly!
    let mut f = OpenOptions::new()
        .write(true)
        .open(&dbf_path)
        .expect("open dbf");
    f.seek(SeekFrom::Start(29)).expect("seek");
    f.write_all(&[0x00]).expect("clear ldid");
    drop(f);
    std::fs::write(&cpg_path, "CP1251\n").expect("write cpg");

    let table_cpg =
        read_shapefile(&shp_path, &ShapefileReadOptions::default()).expect("read via .cpg");
    assert_eq!(
        table_cpg.attribute(0, "LABEL"),
        Some(AttributeValue::Text(expected_word.to_owned()))
    );
}

#[test]
fn shapefile_missing_prj_falls_back_for_wgs84_and_rejects_projected_without_override() {
    let dir = TempDir::new("shp_missing_prj");
    let proj_shp = dir.path().join("projected_no_prj.shp");

    let table_builder =
        TableWriterBuilder::new().add_character_field(FieldName::try_from("ID").expect("field"), 8);
    let mut writer = Writer::from_path(&proj_shp, table_builder).expect("writer");
    let mut rec = Record::default();
    rec.insert(
        "ID".to_owned(),
        FieldValue::Character(Some("R1".to_owned())),
    );
    let line = ShpPolyline::new(vec![
        Point::new(500_000.0, 5_200_000.0),
        Point::new(501_000.0, 5_201_000.0),
    ]);
    writer
        .write_shape_and_record(&line, &rec)
        .expect("write line");
    drop(writer);

    // Without .prj and without crs_override, projected coordinates fail with MissingCrs.
    let err = read_shapefile(&proj_shp, &ShapefileReadOptions::default())
        .expect_err("projected without .prj must fail");
    assert!(matches!(err, ShapefileError::MissingCrs { .. }));

    // With explicit crs_override, succeeds cleanly!
    let utm37 = CrsSpec::from_epsg(32637).expect("UTM 37N");
    let table = read_shapefile(
        &proj_shp,
        &ShapefileReadOptions {
            crs_override: Some(utm37),
            ..ShapefileReadOptions::default()
        },
    )
    .expect("read with override");
    assert_eq!(table.len(), 1);
    assert!(matches!(
        table.geometry(0),
        Some(GeoJsonGeometry::LineString(_))
    ));

    // Guardrail: max_features cap.
    let cap_err = read_shapefile(
        &proj_shp,
        &ShapefileReadOptions {
            crs_override: Some(CrsSpec::from_epsg(32637).expect("UTM")),
            max_features: 0,
            ..ShapefileReadOptions::default()
        },
    )
    .expect_err("max_features guardrail");
    assert!(matches!(cap_err, ShapefileError::LimitExceeded(_)));
}

#[test]
fn shapefile_all_ccw_ring_fallback_and_dbf_less_shp_work_cleanly() {
    use super::rings::assemble_shapefile_polygons;

    // Non-compliant all-CCW outer + CCW hole: depth-parity fallback must still attach hole to outer.
    let ccw_outer = vec![
        (0.0, 0.0),
        (10.0, 0.0),
        (10.0, 10.0),
        (0.0, 10.0),
        (0.0, 0.0),
    ];
    let ccw_hole = vec![(3.0, 3.0), (7.0, 3.0), (7.0, 7.0), (3.0, 7.0), (3.0, 3.0)];
    let geom = assemble_shapefile_polygons(vec![ccw_outer, ccw_hole], &CrsSpec::wgs84())
        .expect("assemble all-CCW")
        .expect("polygon");
    let GeoJsonGeometry::Polygon(poly) = geom else {
        panic!("expected single Polygon with 1 hole");
    };
    assert_eq!(poly.holes.len(), 1);
    assert!(GeoJsonGeometry::Polygon(poly.clone()).contains_point(GeoPoint::new(1.0, 1.0)));
    assert!(!GeoJsonGeometry::Polygon(poly).contains_point(GeoPoint::new(5.0, 5.0)));

    // Geometry-only .shp without .dbf sidecar loads cleanly with 1-based feature IDs.
    let dir = TempDir::new("shp_no_dbf");
    let shp_path = dir.path().join("geom_only.shp");
    let dbf_path = dir.path().join("geom_only.dbf");
    let table_builder =
        TableWriterBuilder::new().add_character_field(FieldName::try_from("X").expect("field"), 4);
    let mut writer = Writer::from_path(&shp_path, table_builder).expect("writer");
    let mut rec = Record::default();
    rec.insert("X".to_owned(), FieldValue::Character(Some("ok".to_owned())));
    writer
        .write_shape_and_record(&Point::new(39.7, 47.2), &rec)
        .expect("write");
    drop(writer);
    std::fs::remove_file(&dbf_path).expect("remove dbf");

    let table = read_shapefile(&shp_path, &ShapefileReadOptions::default()).expect("read dbf-less");
    assert_eq!(table.len(), 1);
    assert!(table.schema().is_empty());
    assert_eq!(table.feature_id(0), Some("1"));
}

#[test]
fn shapefile_boundary_touching_hole_attaches_to_enclosing_outer_not_smaller_neighbor() {
    use super::rings::assemble_shapefile_polygons;

    // Outer A: [0..10, 0..10] (CW, area 100).
    let outer_a = vec![
        (0.0, 0.0),
        (0.0, 10.0),
        (10.0, 10.0),
        (10.0, 0.0),
        (0.0, 0.0),
    ];
    // Adjacent smaller Outer B: [10..18, 0..10] (CW, area 80), sharing x = 10.
    let outer_b = vec![
        (10.0, 0.0),
        (10.0, 10.0),
        (18.0, 10.0),
        (18.0, 0.0),
        (10.0, 0.0),
    ];
    // Hole inside Outer A whose first vertex touches the shared boundary at (10, 5) (CCW).
    let hole_in_a = vec![(10.0, 5.0), (5.0, 7.0), (5.0, 3.0), (10.0, 5.0)];

    let geom = assemble_shapefile_polygons(vec![outer_a, outer_b, hole_in_a], &CrsSpec::wgs84())
        .expect("assemble touching polygons")
        .expect("multipolygon");
    let GeoJsonGeometry::MultiPolygon(polys) = geom else {
        panic!("expected 2-part MultiPolygon");
    };
    assert_eq!(polys.len(), 2);
    assert_eq!(polys[0].holes.len(), 1, "hole must attach to Outer A");
    assert_eq!(
        polys[1].holes.len(),
        0,
        "smaller adjacent Outer B must not steal Outer A's hole"
    );
}
