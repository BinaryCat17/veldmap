use veldmap_core::expr::{BandExpr, DiffSign};
use veldmap_core::tile::BandKey;
use veldmap_storage::test_support::TestTempDir;

use super::*;
use crate::band_math::BandMathMode;
use crate::layers::{
    BandKeyWire, BandMathDisplaySpec, BandMathStyleSpec, SavedBandAssetSource, SavedBandMathEntry,
    SavedRemoteAssetRef, SavedRemoteCogEntry, StacCogAuthMode,
};
use crate::storage::session::{SavedSwipeState, SavedVectorEntry};
use crate::vectors::VectorStyle;

#[test]
fn project_path_detection_distinguishes_veldmap_project_from_generic_json() {
    assert!(is_project_path(Path::new("analysis.veldmap.json")));
    assert!(is_project_path(Path::new("/dir/MyProject.VELDMAP.JSON")));
    assert!(!is_project_path(Path::new("parcels.geojson")));
    assert!(!is_project_path(Path::new("parcels.json")));
}

#[test]
fn relative_path_round_trips_on_same_root_and_falls_back_across_roots() {
    let tmp = TestTempDir::new("project-rel");
    let base = tmp.path().join("projects").join("run1");
    let sibling = tmp.path().join("data").join("ortho.tif");
    let nested = base.join("bands").join("b04.tif");

    let rel_sib = make_path_relative_if_same_root(&base, &sibling);
    assert!(!rel_sib.is_absolute(), "expected relative, got {rel_sib:?}");
    assert_eq!(
        resolve_project_path(&base, &rel_sib),
        lexical_clean(&sibling)
    );

    let rel_nested = make_path_relative_if_same_root(&base, &nested);
    assert_eq!(rel_nested, PathBuf::from("bands").join("b04.tif"));
    assert_eq!(
        resolve_project_path(&base, &rel_nested),
        lexical_clean(&nested)
    );

    #[cfg(windows)]
    {
        let other_drive = Path::new(r"Z:\external\scene.tif");
        let c_base = Path::new(r"C:\work\proj");
        assert_eq!(
            make_path_relative_if_same_root(c_base, other_drive),
            PathBuf::from(r"Z:\external\scene.tif")
        );
    }
}

#[test]
fn project_file_strips_secrets_relativizes_paths_and_round_trips_swipe_and_band_math() {
    let tmp = TestTempDir::new("project-roundtrip");
    let proj_dir = tmp.path().join("workspace");
    let proj_path = proj_dir.join("study.veldmap.json");
    let local_tif = tmp.path().join("imagery").join("drone.tif");
    let local_vec = proj_dir.join("aoi.geojson");

    let mut proj = ProjectFile::default();
    let mut l0 = SavedLayerEntry::with_style(local_tif.clone(), true, 0.9, None, None);
    l0.set_id(Some("layer-1".to_owned()));
    proj.open_layers.push(l0);
    proj.open_layers
        .push(SavedLayerEntry::RemoteCog(SavedRemoteCogEntry {
            id: Some("layer-2".to_owned()),
            remote: SavedRemoteAssetRef {
                url: "https://user:supersecret@sentinel-cogs.example.org/B04.tif?X-Amz-Signature=deadbeef&sig=secret#frag".to_owned(),
                auth_mode: Some(StacCogAuthMode::FromSearchResult),
                external_bands: vec![veldmap_raster::ExternalBandMeta {
                    scale: Some(0.0001),
                    offset: Some(-0.1),
                    nodata: Some(0.0),
                    unit: Some("reflectance".to_owned()),
                }],
                stac_item_href: Some("https://user:pw@stac.example.org/items/s2?token=abc".to_owned()),
                asset_key: Some("red".to_owned()),
            },
            title: "S2 Red".to_owned(),
            visible: true,
            opacity: 0.85,
            style: None,
            local_lens: None,
        }));
    proj.open_layers
        .push(SavedLayerEntry::BandMath(Box::new(SavedBandMathEntry {
            id: Some("layer-3".to_owned()),
            title: "Mixed NDVI".to_owned(),
            visible: true,
            opacity: 1.0,
            bands: vec![
                SavedBandAssetSource::Local {
                    label: "NIR".to_owned(),
                    path: local_tif.clone(),
                    crs_override: None,
                    band: BandKeyWire::from_band(BandKey::Index(3), None),
                },
                SavedBandAssetSource::Remote {
                    label: "Red".to_owned(),
                    remote: SavedRemoteAssetRef {
                        url: "https://api:key@example.org/b04.tif?sig=xyz".to_owned(),
                        auth_mode: Some(StacCogAuthMode::DirectCustom),
                        external_bands: Vec::new(),
                        stac_item_href: None,
                        asset_key: Some("B04".to_owned()),
                    },
                    band: BandKeyWire::from_band(BandKey::Index(0), None),
                },
            ],
            qa: None,
            style: BandMathStyleSpec {
                recipe_id: Some("ndvi".to_owned()),
                mode: Some(BandMathMode::scalar(
                    BandExpr::normalized_diff(0, 1),
                    DiffSign::PostMinusPre,
                )),
                display: Some(BandMathDisplaySpec::Scalar {
                    colormap: Some(crate::colormap::ColormapId::RdYlGn),
                    invert_colormap: false,
                    stretch_min: Some(-0.2),
                    stretch_max: Some(0.85),
                }),
                qa_mask_enabled: Some(false),
                ..BandMathStyleSpec::default()
            },
        })));
    proj.open_vectors.push(SavedVectorEntry::File {
        path: local_vec.clone(),
        layer_name: None,
        visible: true,
        opacity: 0.7,
        outline_only: true,
        style: VectorStyle::default(),
    });
    proj.swipe = Some(SavedSwipeState::between_layers(
        0.35,
        Some("layer-1".to_owned()),
        Some("layer-3".to_owned()),
    ));

    proj.save_to(&proj_path).expect("save project");
    let raw = std::fs::read_to_string(&proj_path).expect("read raw project");

    // Secret hygiene: no userinfo, query tokens, or signatures on disk.
    for forbidden in [
        "supersecret",
        "deadbeef",
        "sig=",
        "token=abc",
        "api:key",
        "_layer_index",
    ] {
        assert!(
            !raw.contains(forbidden),
            "forbidden token '{forbidden}' in project file: {raw}"
        );
    }
    assert!(raw.contains(r#""kind": "local_raster""#));
    assert!(raw.contains(r#""kind": "remote_cog""#));
    assert!(raw.contains(r#""kind": "band_math""#));
    assert!(raw.contains(r#""outline_only": true"#));
    assert!(raw.contains(r#""aoi.geojson""#));

    let loaded = ProjectFile::load_from(&proj_path).expect("load project");
    assert_eq!(loaded.open_layers.len(), 3);
    assert_eq!(loaded.open_vectors.len(), 1);
    match &loaded.open_vectors[0] {
        SavedVectorEntry::File {
            path, outline_only, ..
        } => {
            assert!(*outline_only);
            assert_eq!(path, &lexical_clean(&local_vec));
        }
        other => panic!("expected File vector, got {other:?}"),
    }
    assert_eq!(loaded.swipe, proj.swipe);

    match &loaded.open_layers[0] {
        SavedLayerEntry::LocalRaster(e) => {
            assert_eq!(e.path, lexical_clean(&local_tif));
        }
        other => panic!("expected LocalRaster, got {other:?}"),
    }
    match &loaded.open_layers[1] {
        SavedLayerEntry::RemoteCog(e) => {
            assert_eq!(e.url(), "https://sentinel-cogs.example.org/B04.tif");
            assert_eq!(
                e.stac_item_href(),
                Some("https://stac.example.org/items/s2")
            );
            assert_eq!(e.asset_key(), Some("red"));
            assert_eq!(e.auth_mode(), StacCogAuthMode::FromSearchResult);
        }
        other => panic!("expected RemoteCog, got {other:?}"),
    }
}

#[test]
fn project_file_sanitizes_xyz_overlays_preserving_placeholders_and_benign_query_without_api_key() {
    use super::super::session::SavedXyzOverlayEntry;

    let tmp = TestTempDir::new("project-xyz-overlays");
    let proj_path = tmp.path().join("cadastral.veldmap.json");

    let mut proj = ProjectFile::default();
    proj.xyz_overlays.push(SavedXyzOverlayEntry {
        profile_name: Some("  Cadastre  ".to_owned()),
        name: "  Parcels  ".to_owned(),
        url_template: "HTTPS://alice:secretpw@tiles.cad.example/{z}/{x}/{y}.webp?layers=cadastral&key={key}&token=inline_leak#frag".to_owned(),
        tms_flip_y: false,
        max_level: 25, // clamped to 20
        attribution: "  Municipal Cadastre  ".to_owned(),
        visible: true,
        opacity: 1.5, // clamped to 1.0
    });
    // Invalid URL template must be dropped on normalize/save.
    proj.xyz_overlays.push(SavedXyzOverlayEntry {
        profile_name: None,
        name: "Bad".to_owned(),
        url_template: "ftp://bad/{z}/{x}/{y}.png".to_owned(),
        ..SavedXyzOverlayEntry::default()
    });

    proj.save_to(&proj_path).expect("save project");
    let raw = std::fs::read_to_string(&proj_path).expect("read raw project");
    assert!(!raw.contains("alice"));
    assert!(!raw.contains("secretpw"));
    assert!(!raw.contains("inline_leak"));
    assert!(!raw.contains("api_key"));
    assert!(raw.contains("layers=cadastral&key={key}"));

    let loaded = ProjectFile::load_from(&proj_path).expect("load project");
    assert_eq!(loaded.xyz_overlays.len(), 1);
    let ov = &loaded.xyz_overlays[0];
    assert_eq!(ov.profile_name.as_deref(), Some("Cadastre"));
    assert_eq!(ov.name, "Parcels");
    assert_eq!(
        ov.url_template,
        "https://tiles.cad.example/{z}/{x}/{y}.webp?layers=cadastral&key={key}"
    );
    assert_eq!(ov.max_level, 20);
    assert!((ov.opacity - 1.0).abs() < 1e-6);
}

#[test]
fn project_file_v1_validates_id_swipe_vector_layer_name_and_version_errors() {
    let tmp = TestTempDir::new("project-v1-id-swipe");
    let proj_path = tmp.path().join("clean.veldmap.json");
    let raw = r#"{
        "version": 1,
        "open_layers": [
            {
                "kind": "catalog_mosaic",
                "id": "s2-live",
                "title": "S2 Mosaic",
                "sensor_profile_id": "sentinel-2-l2a"
            }
        ],
        "open_vectors": [
            {
                "source": "file",
                "path": "cadastre.gpkg",
                "layer_name": "  parcels_2026  ",
                "opacity": 0.9
            }
        ],
        "swipe": {
            "active": true,
            "split_t": 0.45,
            "mode": "intra_layer_epochs",
            "target_layer_id": "s2-live",
            "swapped": true
        }
    }"#;
    std::fs::write(&proj_path, raw).expect("write project json");

    let loaded = ProjectFile::load_from(&proj_path).expect("load clean project");
    assert_eq!(loaded.version, WORKSPACE_SCHEMA_VERSION);
    assert_eq!(loaded.open_layers.len(), 1);
    match &loaded.open_layers[0] {
        SavedLayerEntry::CatalogMosaic(e) => {
            assert_eq!(e.sensor_profile_id.as_deref(), Some("sentinel-2-l2a"));
        }
        other => panic!("expected CatalogMosaic, got {other:?}"),
    }
    match &loaded.open_vectors[0] {
        SavedVectorEntry::File { layer_name, .. } => {
            assert_eq!(layer_name.as_deref(), Some("parcels_2026"));
        }
        other => panic!("expected File vector, got {other:?}"),
    }
    assert_eq!(
        loaded.swipe,
        Some(SavedSwipeState::intra_layer_epochs(
            0.45,
            "s2-live".to_owned(),
            true
        ))
    );

    // Reject missing "version" and "version": 0 cleanly.
    for (case, bad_json) in [
        ("missing_version", r#"{ "open_layers": [] }"#),
        ("version_zero", r#"{ "version": 0, "open_layers": [] }"#),
    ] {
        let bad_path = tmp.path().join(format!("{case}.veldmap.json"));
        std::fs::write(&bad_path, bad_json).expect("write bad project");
        assert!(
            ProjectFile::load_from(&bad_path).is_err(),
            "project case {case} must be rejected"
        );
    }
}
