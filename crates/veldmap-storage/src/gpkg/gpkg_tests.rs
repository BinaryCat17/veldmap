use rusqlite::{Connection, params};
use veldmap_core::geo::{
    AttributeType, AttributeValue, ColumnSchema, CrsSpec, FeatureTableBuilder, GeoJsonGeometry,
    GeoPoint, Polygon, Ring,
};

use super::binary::encode_gpkg_binary;
use super::*;
use crate::test_support::TestTempDir as TempDir;

#[test]
fn gpkg_round_trip_populates_qgis_rtree_triggers_and_supports_rw_edits() {
    let dir = TempDir::new("gpkg_roundtrip");
    let path = dir.path().join("parcels.gpkg");

    let mut builder = FeatureTableBuilder::new(
        CrsSpec::wgs84(),
        vec![
            ColumnSchema::new("name", AttributeType::Text),
            ColumnSchema::new("code", AttributeType::Int),
            ColumnSchema::new("area_ha", AttributeType::Float),
            ColumnSchema::new("active", AttributeType::Bool),
            ColumnSchema::new("survey_date", AttributeType::Date),
            ColumnSchema::new("updated_at", AttributeType::DateTime),
        ],
    )
    .expect("builder")
    .with_layer_name("parcels");

    builder
        .push_row(
            Some("1".to_owned()),
            Some("Parcel Alpha".to_owned()),
            Some(GeoJsonGeometry::Polygon(Polygon::new(Ring {
                points: vec![
                    GeoPoint::new(47.0, 39.0),
                    GeoPoint::new(47.0, 39.2),
                    GeoPoint::new(47.2, 39.2),
                    GeoPoint::new(47.2, 39.0),
                ],
            }))),
            vec![
                AttributeValue::Text("Parcel Alpha".to_owned()),
                AttributeValue::Int(101),
                AttributeValue::Float(42.75),
                AttributeValue::Bool(true),
                AttributeValue::Date("2026-05-15".to_owned()),
                AttributeValue::DateTime("2026-05-15T12:30:00Z".to_owned()),
            ],
        )
        .expect("row 0");
    builder
        .push_row(
            Some("2".to_owned()),
            None,
            None,
            vec![
                AttributeValue::Null,
                AttributeValue::Int(102),
                AttributeValue::Null,
                AttributeValue::Bool(false),
                AttributeValue::Null,
                AttributeValue::Null,
            ],
        )
        .expect("row 1");

    let original = builder.finish();
    write_gpkg(&path, &original, &GpkgWriteOptions::default()).expect("write gpkg");

    // Verify layer listing and metadata.
    let layers = list_gpkg_layers(&path).expect("list layers");
    assert_eq!(layers.len(), 1);
    assert_eq!(layers[0].table_name, "parcels");
    assert_eq!(layers[0].geometry_type, "POLYGON");
    assert_eq!(layers[0].srs_id, 4326);
    assert!(layers[0].bbox.is_some());

    // Verify QGIS R-Tree index was populated by the INSERT trigger!
    {
        let conn = open_gpkg_readwrite(&path).expect("open rw");
        let rtree_count: i64 = conn
            .query_row("SELECT count(*) FROM rtree_parcels_geom", [], |r| r.get(0))
            .expect("rtree count");
        assert_eq!(
            rtree_count, 1,
            "only non-null geometry row should be indexed"
        );

        // Verify QGIS-compatible UPDATE and DELETE execute R-Tree triggers cleanly.
        let new_poly = GeoJsonGeometry::Polygon(Polygon::new(Ring {
            points: vec![
                GeoPoint::new(48.0, 40.0),
                GeoPoint::new(48.0, 40.5),
                GeoPoint::new(48.5, 40.5),
                GeoPoint::new(48.5, 40.0),
            ],
        }));
        let (blob, _) =
            encode_gpkg_binary(&new_poly, 4326, &CrsSpec::wgs84()).expect("encode update blob");
        conn.execute("UPDATE parcels SET geom = ?1 WHERE fid = 1", params![blob])
            .expect("QGIS rtree UPDATE trigger must succeed");

        let (minx, maxx, miny, maxy): (f64, f64, f64, f64) = conn
            .query_row(
                "SELECT minx, maxx, miny, maxy FROM rtree_parcels_geom WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("updated rtree bounds");
        assert!((minx - 40.0).abs() < 1e-5 && (maxx - 40.5).abs() < 1e-5);
        assert!((miny - 48.0).abs() < 1e-5 && (maxy - 48.5).abs() < 1e-5);

        // DELETE trigger removes the R-Tree row.
        conn.execute("DELETE FROM parcels WHERE fid = 1", [])
            .expect("QGIS rtree DELETE trigger must succeed");
        let after_del: i64 = conn
            .query_row("SELECT count(*) FROM rtree_parcels_geom", [], |r| r.get(0))
            .expect("rtree count after delete");
        assert_eq!(after_del, 0);
    }

    // Rewrite cleanly and read back via read_gpkg to verify full attribute + geometry fidelity.
    write_gpkg(&path, &original, &GpkgWriteOptions::default()).expect("rewrite gpkg");
    let loaded = read_gpkg(&path, &GpkgReadOptions::default()).expect("read gpkg");
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded.layer_name(), Some("parcels"));
    assert_eq!(
        loaded.attribute(0, "name"),
        Some(AttributeValue::Text("Parcel Alpha".to_owned()))
    );
    assert_eq!(loaded.attribute(0, "code"), Some(AttributeValue::Int(101)));
    assert_eq!(
        loaded.attribute(0, "area_ha"),
        Some(AttributeValue::Float(42.75))
    );
    assert_eq!(
        loaded.attribute(0, "active"),
        Some(AttributeValue::Bool(true))
    );
    assert_eq!(
        loaded.attribute(0, "survey_date"),
        Some(AttributeValue::Date("2026-05-15".to_owned()))
    );
    assert_eq!(
        loaded.attribute(0, "updated_at"),
        Some(AttributeValue::DateTime("2026-05-15T12:30:00Z".to_owned()))
    );
    assert_eq!(loaded.hit_test(GeoPoint::new(47.1, 39.1), 10.0), vec![0]);
    assert!(loaded.geometry(1).is_none());
}

#[test]
fn gpkg_reprojects_projected_crs_and_handles_quoted_identifiers() {
    let dir = TempDir::new("gpkg_projected");
    let path = dir.path().join("utm37.gpkg");
    let utm37 = CrsSpec::from_epsg(32637).expect("EPSG:32637");

    let mut builder = FeatureTableBuilder::new(
        utm37,
        vec![ColumnSchema::new("parcel\"id", AttributeType::Text)],
    )
    .expect("builder")
    .with_layer_name("my\"layer;safe");

    let pt = GeoPoint::new(47.2357, 39.7015);
    builder
        .push_row(
            Some("1".to_owned()),
            None,
            Some(GeoJsonGeometry::Point(pt)),
            vec![AttributeValue::Text("P-42".to_owned())],
        )
        .expect("row");
    let table = builder.finish();

    write_gpkg(&path, &table, &GpkgWriteOptions::default()).expect("write projected gpkg");
    let loaded = read_gpkg(&path, &GpkgReadOptions::default()).expect("read projected gpkg");
    assert_eq!(loaded.source_crs().standard_epsg(), Some(32637));
    assert_eq!(loaded.layer_name(), Some("my\"layer;safe"));
    assert_eq!(
        loaded.attribute(0, "parcel\"id"),
        Some(AttributeValue::Text("P-42".to_owned()))
    );
    let Some(GeoJsonGeometry::Point(loaded_pt)) = loaded.geometry(0) else {
        panic!("expected Point");
    };
    assert!((loaded_pt.lat - pt.lat).abs() < 1e-6);
    assert!((loaded_pt.lon - pt.lon).abs() < 1e-6);
}

#[test]
fn gpkg_immutable_uri_and_guardrails_work_cleanly() {
    let uri = sqlite_immutable_uri(Path::new(r"C:\data\my #1\test?file%2.gpkg"));
    assert_eq!(
        uri,
        "file:///C:/data/my%20%231/test%3Ffile%252.gpkg?immutable=1"
    );
    let unix_uri = sqlite_immutable_uri(Path::new("/mnt/ro media/parcels.gpkg"));
    assert_eq!(unix_uri, "file:///mnt/ro%20media/parcels.gpkg?immutable=1");

    // Verify a WAL-mode .gpkg can be opened via `?immutable=1` URI directly.
    let dir = TempDir::new("gpkg_wal_immutable");
    let path = dir.path().join("wal_ro.gpkg");
    let mut builder = FeatureTableBuilder::new(CrsSpec::wgs84(), vec![]).expect("builder");
    builder
        .push_row(
            Some("1".to_owned()),
            None,
            Some(GeoJsonGeometry::Point(GeoPoint::new(10.0, 20.0))),
            vec![],
        )
        .expect("row 0");
    builder
        .push_row(
            Some("2".to_owned()),
            None,
            Some(GeoJsonGeometry::Point(GeoPoint::new(11.0, 21.0))),
            vec![],
        )
        .expect("row 1");
    let table = builder.finish();
    write_gpkg(&path, &table, &GpkgWriteOptions::default()).expect("write");

    // Switch database into WAL mode and checkpoint so it is a valid WAL-header DB.
    {
        let conn = Connection::open(&path).expect("open wal");
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("enable WAL");
    }
    // Open explicitly via `?immutable=1` URI to verify URI format works with libsqlite3-sys.
    let imm_uri = sqlite_immutable_uri(&path);
    let imm_conn = Connection::open_with_flags(
        &imm_uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open immutable URI");
    let layers = list_gpkg_layers_conn(&imm_conn).expect("list layers over immutable URI");
    assert_eq!(layers.len(), 1);
    drop(imm_conn);

    // Guardrail: max_features cap.
    let err = read_gpkg(
        &path,
        &GpkgReadOptions {
            max_features: 1,
            ..GpkgReadOptions::default()
        },
    )
    .expect_err("max_features guardrail");
    assert!(matches!(err, GpkgError::LimitExceeded(_)));

    // Guardrail: max_file_bytes cap.
    let err = read_gpkg(
        &path,
        &GpkgReadOptions {
            max_file_bytes: 16,
            ..GpkgReadOptions::default()
        },
    )
    .expect_err("max_file_bytes guardrail");
    assert!(matches!(err, GpkgError::FileTooLarge { .. }));

    // Guardrail: max_geometry_bytes cap.
    let err = read_gpkg(
        &path,
        &GpkgReadOptions {
            max_geometry_bytes: 4,
            ..GpkgReadOptions::default()
        },
    )
    .expect_err("max_geometry_bytes guardrail");
    assert!(matches!(err, GpkgError::LimitExceeded(_)));
}

#[test]
fn gpkg_rtree_functions_handle_envelopeless_blobs_and_empty_geometries() {
    let conn = Connection::open_in_memory().expect("in-memory sqlite");
    register_gpkg_rtree_functions(&conn).expect("register ST_*");

    // Envelope-less GP blob (flags = 0x01 => little-endian, env_indicator = 0) carrying a WKB LineString.
    let geom =
        GeoJsonGeometry::LineString(vec![GeoPoint::new(10.0, 20.0), GeoPoint::new(15.0, 25.0)]);
    let wkb = veldmap_core::geo::encode_wkb(&geom).expect("encode wkb");
    let mut no_env_gp = Vec::with_capacity(8 + wkb.len());
    no_env_gp.extend_from_slice(b"GP");
    no_env_gp.push(0u8);
    no_env_gp.push(0x01u8); // little-endian, NO envelope
    no_env_gp.extend_from_slice(&4326i32.to_le_bytes());
    no_env_gp.extend_from_slice(&wkb);

    let (empty, minx, maxx, miny, maxy): (i64, f64, f64, f64, f64) = conn
        .query_row(
            "SELECT ST_IsEmpty(?1), ST_MinX(?1), ST_MaxX(?1), ST_MinY(?1), ST_MaxY(?1)",
            params![no_env_gp],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .expect("ST_* query");
    assert_eq!(empty, 0);
    assert!((minx - 20.0).abs() < 1e-9 && (maxx - 25.0).abs() < 1e-9);
    assert!((miny - 10.0).abs() < 1e-9 && (maxy - 15.0).abs() < 1e-9);

    // NULL geometry reports empty = 1 and NULL bounds.
    let (null_empty, null_minx): (i64, Option<f64>) = conn
        .query_row("SELECT ST_IsEmpty(NULL), ST_MinX(NULL)", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("ST_* NULL query");
    assert_eq!(null_empty, 1);
    assert!(null_minx.is_none());
}

#[test]
fn gpkg_sqlite_master_guard_protects_qgis_layer_styles_and_multi_table_contents() {
    let dir = TempDir::new("gpkg_safety_guard");
    let path = dir.path().join("qgis_project.gpkg");

    let mut builder = FeatureTableBuilder::new(
        CrsSpec::wgs84(),
        vec![ColumnSchema::new("name", AttributeType::Text)],
    )
    .expect("builder")
    .with_layer_name("parcels");
    builder
        .push_row(
            Some("1".to_owned()),
            Some("Parcel 1".to_owned()),
            Some(GeoJsonGeometry::Point(GeoPoint::new(47.0, 39.0))),
            vec![AttributeValue::Text("Parcel 1".to_owned())],
        )
        .expect("row");
    let table = builder.finish();

    // 1. Fresh path -> SafeNewFile; single-table GPKG -> SafeSingleTable.
    assert_eq!(
        inspect_gpkg_overwrite_safety(&path, "parcels").expect("new file"),
        GpkgOverwriteSafety::SafeNewFile
    );
    write_gpkg(&path, &table, &GpkgWriteOptions::default()).expect("initial write");
    assert_eq!(
        inspect_gpkg_overwrite_safety(&path, "parcels").expect("single table"),
        GpkgOverwriteSafety::SafeSingleTable
    );
    // Different target table name against an existing file must require Save As.
    assert!(matches!(
        inspect_gpkg_overwrite_safety(&path, "other_layer").expect("mismatch"),
        GpkgOverwriteSafety::UnsafeRequireSaveAs { .. }
    ));

    // 2. Inject a QGIS `layer_styles` table (NOT in `gpkg_contents`, so
    //    `list_gpkg_layers().len()` is STILL 1!): sqlite_master guard must block overwrite!
    {
        let conn = Connection::open(&path).expect("open gpkg");
        conn.execute_batch(
            "CREATE TABLE layer_styles (id INTEGER PRIMARY KEY, f_table_name TEXT, styleqml TEXT);
             INSERT INTO layer_styles (f_table_name, styleqml) VALUES ('parcels', '<qgis/>');",
        )
        .expect("insert layer_styles");
    }
    assert_eq!(
        list_gpkg_layers(&path).expect("list layers").len(),
        1,
        "list_gpkg_layers still reports only 1 feature layer"
    );
    let safety = inspect_gpkg_overwrite_safety(&path, "parcels").expect("inspect");
    match safety {
        GpkgOverwriteSafety::UnsafeRequireSaveAs { extra_tables, .. } => {
            assert!(
                extra_tables.iter().any(|t| t == "layer_styles"),
                "expected layer_styles in extra_tables: {extra_tables:?}"
            );
        }
        other => panic!("expected UnsafeRequireSaveAs for QGIS layer_styles, got {other:?}"),
    }
    let err = write_gpkg(&path, &table, &GpkgWriteOptions::default())
        .expect_err("write_gpkg must refuse to clobber layer_styles");
    assert!(matches!(err, GpkgError::UnsafeOverwrite { .. }));
    // Verify `layer_styles` row survived completely untouched!
    {
        let conn = Connection::open(&path).expect("reopen after blocked write");
        let count: i64 = conn
            .query_row("SELECT count(*) FROM layer_styles", [], |r| r.get(0))
            .expect("layer_styles preserved");
        assert_eq!(count, 1);
    }

    // 3. Non-feature `gpkg_contents` entry (`data_type = 'attributes'`), where
    //    `list_gpkg_layers().len()` is STILL 1, must also block overwrite!
    let attr_path = dir.path().join("with_attributes.gpkg");
    write_gpkg(&attr_path, &table, &GpkgWriteOptions::default()).expect("write attr gpkg");
    {
        let conn = Connection::open(&attr_path).expect("open attr gpkg");
        conn.execute_batch(
            "CREATE TABLE owner_notes (id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO gpkg_contents (table_name, data_type, identifier, description, last_change)
             VALUES ('owner_notes', 'attributes', 'owner_notes', '', '2026-01-01T00:00:00Z');",
        )
        .expect("insert attributes table");
    }
    assert_eq!(list_gpkg_layers(&attr_path).expect("list").len(), 1);
    assert!(matches!(
        inspect_gpkg_overwrite_safety(&attr_path, "parcels").expect("inspect attr"),
        GpkgOverwriteSafety::UnsafeRequireSaveAs { .. }
    ));
    assert!(matches!(
        write_gpkg(&attr_path, &table, &GpkgWriteOptions::default()),
        Err(GpkgError::UnsafeOverwrite { .. })
    ));
}

#[test]
fn gpkg_writes_valid_ogc_wkt1_for_projected_and_non4326_geographic_and_rejects_missing_wkt1() {
    let dir = TempDir::new("gpkg_wkt1_req11");

    for (tag, epsg, expected_prefix) in [
        ("utm37", 32637u32, "PROJCS["),
        ("webmerc", 3857u32, "PROJCS["),
        ("pulkovo_geog", 4284u32, "GEOGCS["),
        ("msk61", 6_336_101u32, "PROJCS["),
    ] {
        let crs = CrsSpec::from_epsg(epsg).expect("crs");
        let mut builder = FeatureTableBuilder::new(crs, vec![])
            .expect("builder")
            .with_layer_name("test_layer");
        builder
            .push_row(
                Some("1".to_owned()),
                None,
                Some(GeoJsonGeometry::Point(GeoPoint::new(47.2, 39.7))),
                vec![],
            )
            .expect("row");
        let table = builder.finish();
        let path = dir.path().join(format!("{tag}.gpkg"));
        write_gpkg(&path, &table, &GpkgWriteOptions::default()).expect("write gpkg");

        // Inspect `gpkg_spatial_ref_sys` directly: definition must be valid OGC WKT1, never "undefined"!
        let conn = Connection::open(&path).expect("open written gpkg");
        let srs_id: i32 = conn
            .query_row(
                "SELECT srs_id FROM gpkg_contents WHERE table_name = 'test_layer'",
                [],
                |r| r.get(0),
            )
            .expect("srs_id");
        let def: String = conn
            .query_row(
                "SELECT definition FROM gpkg_spatial_ref_sys WHERE srs_id = ?1",
                params![srs_id],
                |r| r.get(0),
            )
            .expect("definition");
        assert!(
            !def.eq_ignore_ascii_case("undefined") && def.starts_with(expected_prefix),
            "{tag} (srs_id={srs_id}) must write valid WKT1, got: {def}"
        );
        assert!(
            CrsSpec::from_wkt(&def).is_ok(),
            "{tag} WKT1 must parse cleanly: {def}"
        );
    }

    // Proj4Projection::from_epsg(2154) lacks WKT1: write_gpkg must fail explicitly
    // instead of writing non-compliant "undefined" into gpkg_spatial_ref_sys.
    let lambert93 = CrsSpec::from_epsg(2154).expect("EPSG:2154");
    let mut builder = FeatureTableBuilder::new(lambert93, vec![])
        .expect("builder")
        .with_layer_name("l93");
    builder
        .push_row(
            Some("1".to_owned()),
            None,
            Some(GeoJsonGeometry::Point(GeoPoint::new(48.85, 2.35))),
            vec![],
        )
        .expect("row");
    let l93_table = builder.finish();
    let l93_path = dir.path().join("l93.gpkg");
    let err = write_gpkg(&l93_path, &l93_table, &GpkgWriteOptions::default())
        .expect_err("CRS without WKT1 must fail explicitly per Req 11");
    assert!(matches!(err, GpkgError::UnsupportedCrs { .. }));
    assert!(
        !l93_path.exists(),
        "failed write must not leave partial file"
    );

    // However, when a QGIS-authored EPSG:2154 GeoPackage carries valid WKT1 in
    // `gpkg_spatial_ref_sys.definition`, `read_gpkg` must retain that WKT1 so
    // editing and writing it back preserves `srs_id = 2154` and valid WKT1.
    let l93_wkt1 = concat!(
        r#"PROJCS["RGF93 v1 / Lambert-93",GEOGCS["RGF93 v1","#,
        r#"DATUM["Reseau_Geodesique_Francais_1993_v1",SPHEROID["GRS 1980",6378137,298.257222101,"#,
        r#"AUTHORITY["EPSG","7019"]],AUTHORITY["EPSG","6171"]],PRIMEM["Greenwich",0,"#,
        r#"AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,"#,
        r#"AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4171"]],"#,
        r#"PROJECTION["Lambert_Conformal_Conic_2SP"],"#,
        r#"PARAMETER["latitude_of_origin",46.5],PARAMETER["central_meridian",3],"#,
        r#"PARAMETER["standard_parallel_1",49],PARAMETER["standard_parallel_2",44],"#,
        r#"PARAMETER["false_easting",700000],PARAMETER["false_northing",6600000],"#,
        r#"UNIT["metre",1,AUTHORITY["EPSG","9001"]],AUTHORITY["EPSG","2154"]]"#,
    );
    let l93_with_wkt = CrsSpec::from_epsg(2154)
        .expect("EPSG:2154")
        .with_retained_wkt1(l93_wkt1);
    let mut l93_builder = FeatureTableBuilder::new(l93_with_wkt, vec![])
        .expect("l93 builder")
        .with_layer_name("l93_parcels");
    l93_builder
        .push_row(
            Some("1".to_owned()),
            None,
            Some(GeoJsonGeometry::Point(GeoPoint::new(48.85, 2.35))),
            vec![],
        )
        .expect("l93 row");
    let l93_src = dir.path().join("qgis_l93.gpkg");
    write_gpkg(
        &l93_src,
        &l93_builder.finish(),
        &GpkgWriteOptions::default(),
    )
    .expect("write l93 with retained WKT1");

    let l93_loaded = read_gpkg(&l93_src, &GpkgReadOptions::default()).expect("read qgis_l93");
    assert_eq!(l93_loaded.source_crs().standard_epsg(), Some(2154));
    assert_eq!(l93_loaded.source_crs().to_wkt1().as_deref(), Some(l93_wkt1));

    let l93_roundtrip = dir.path().join("qgis_l93_saved.gpkg");
    write_gpkg(&l93_roundtrip, &l93_loaded, &GpkgWriteOptions::default())
        .expect("round-trip save must succeed with retained EPSG:2154 WKT1");
    let conn = Connection::open(&l93_roundtrip).expect("open roundtrip");
    let (saved_srs_id, saved_def): (i32, String) = conn
        .query_row(
            "SELECT c.srs_id, s.definition FROM gpkg_contents c \
             JOIN gpkg_spatial_ref_sys s ON s.srs_id = c.srs_id \
             WHERE c.table_name = 'l93_parcels'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("saved l93 srs");
    assert_eq!(saved_srs_id, 2154);
    assert_eq!(saved_def, l93_wkt1);
}
