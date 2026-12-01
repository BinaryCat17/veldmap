use std::path::PathBuf;

use veldmap_core::domain::find_domain_pack;
use veldmap_storage::StoragePaths;
use veldmap_storage::test_support::TestTempDir;

use super::*;
use crate::storage::session::{AppSession, SavedSwipeMode, SavedSwipeState};
use crate::storage::settings::AppSettings;

#[test]
fn starter_sites_are_valid_normalized_zero_auth_and_preserve_bundled_default_basemap() {
    assert_eq!(
        AppSettings::default().active_basemap,
        BasemapSelection::BundledBlueMarble,
        "cold-start default basemap must remain BundledBlueMarble per §19"
    );

    let starters = builtin_starter_sites();
    assert_eq!(starters.len(), 3);
    assert!(find_starter_site(STARTER_SITE_AGRONOMY_ID).is_some());
    assert!(find_starter_site(STARTER_SITE_FORESTRY_ID).is_some());
    assert!(find_starter_site(STARTER_SITE_CADASTRAL_ID).is_some());

    for mut site in starters {
        assert!(!site.id.is_empty());
        assert!(!site.name.is_empty());
        assert!(site.description.is_some());
        assert!(
            site.workspace.basemap.is_none(),
            "starter site '{}' must keep basemap: None (zero non-commercial basemap lock-in)",
            site.id
        );
        assert!(site.has_remote_sources());

        let pack_id = site
            .workspace
            .domain_pack_id
            .as_deref()
            .expect("starter site must declare a domain_pack_id");
        assert!(
            find_domain_pack(pack_id).is_some(),
            "starter site domain pack '{pack_id}' must exist"
        );
        assert!(site.workspace.last_camera.is_some());
        assert_eq!(site.workspace.open_vectors.len(), 1);

        let aoi_id = site.workspace.open_vectors[0]
            .builtin_aoi_id
            .as_deref()
            .expect("starter site must carry builtin_aoi_id");
        assert!(is_known_builtin_aoi(aoi_id));
        let (table_name, table) =
            build_builtin_aoi_table(aoi_id).expect("starter site AOI table must build");
        assert!(!table_name.is_empty());
        assert!(table.len() >= 4);
        assert!(
            table
                .geometries()
                .iter()
                .all(|g| matches!(g, Some(GeoJsonGeometry::Polygon(_)))),
            "every synthetic starter AOI row must have a valid polygon"
        );

        // Surviving WorkspaceSnapshot::normalize() cleanly.
        let before = site.workspace.clone();
        site.workspace.normalize();
        assert_eq!(site.workspace, before);
    }

    // Forestry starter NBR catalog mosaic must pick NBR's recipe diff_range (-0.5, 0.8).
    let forestry = find_starter_site(STARTER_SITE_FORESTRY_ID).expect("forestry starter");
    let SavedLayerEntry::CatalogMosaic(cm) = &forestry.workspace.open_layers[0] else {
        panic!("expected CatalogMosaic as first forestry starter layer");
    };
    assert!((cm.diff_stretch_min - (-0.5)).abs() < 1e-6);
    assert!((cm.diff_stretch_max - 0.8).abs() < 1e-6);

    // Cadastral starter opens zero-auth 10 m Sentinel-2 L2A True Color below its
    // COP-DEM GLO-30 Hillshade Multiply terrain drape on an explicit summer
    // SinglePass SceneClock, with basemap: None.
    let cadastral = find_starter_site(STARTER_SITE_CADASTRAL_ID).expect("cadastral starter");
    assert!(cadastral.workspace.basemap.is_none());
    assert_eq!(cadastral.workspace.open_layers.len(), 2);
    let SavedLayerEntry::CatalogMosaic(cad_s2) = &cadastral.workspace.open_layers[0] else {
        panic!("expected Sentinel-2 CatalogMosaic at index 0 in cadastral starter");
    };
    assert_eq!(cad_s2.lens(), CatalogMosaicLens::TrueColor);
    assert_eq!(cad_s2.sensor_profile_id.as_deref(), Some("sentinel-2-l2a"));
    let SavedLayerEntry::DemMosaic(cad_dem) = &cadastral.workspace.open_layers[1] else {
        panic!("expected COP-DEM DemMosaic at index 1 in cadastral starter");
    };
    assert_eq!(cad_dem.preset(), DemMosaicPreset::CopDemGlo30);
    assert!(cad_dem.visible);
    let cad_clock_wire = cadastral
        .workspace
        .scene_clock
        .as_ref()
        .expect("cadastral starter must set an explicit summer SceneClock");
    let cad_clock = SceneClock::from(cad_clock_wire);
    assert_eq!(cad_clock.mode(), SceneTemporalMode::SinglePass);
    assert_eq!(
        cad_clock.active_date(),
        UtcDate::new(2024, 8, 20).expect("valid summer date")
    );

    // Cadastral starter AOI uses projected EPSG:32632 (UTM 32N) so Planar vs.
    // Geodesic area comparison works out of the box.
    let (_, cad_table) =
        build_builtin_aoi_table(BUILTIN_AOI_CADASTRAL).expect("cadastral starter AOI");
    assert_eq!(cad_table.source_crs().standard_epsg(), Some(32632));
    assert!(!cad_table.source_crs().is_web_mercator());
    for row in 0..cad_table.len() {
        let geo = cad_table
            .feature_geodesic_area_m2(row)
            .expect("geodesic area");
        let planar = cad_table
            .feature_planar_area_m2(row)
            .expect("projected EPSG:32632 planar area");
        assert!(geo > 0.0 && planar.area_m2 > 0.0);
        assert!(planar.warning.is_none());
        let rel_diff = ((planar.area_m2 - geo) / geo).abs();
        assert!(
            rel_diff < 0.01,
            "UTM 32N planar and WGS84 geodesic area should agree within 1%: planar={}, geo={}",
            planar.area_m2,
            geo
        );
    }
}

#[test]
fn saved_site_v1_roundtrip_intra_layer_swipe_and_project_export_non_nesting() {
    let tmp = TestTempDir::new("veldmap-sites-v1");
    let paths = StoragePaths::with_root(tmp.path());
    let local_tif = tmp.path().join("field_rgb_nir.tif");
    let proj_path = tmp.path().join("exported_site.veldmap.json");

    let mut workspace = WorkspaceSnapshot {
        domain_pack_id: Some("agronomy".to_owned()),
        basemap: Some(BasemapSelection::NasaGibsBlueMarble),
        open_layers: vec![SavedLayerEntry::new(local_tif.clone(), true, 0.9, None)],
        open_vectors: vec![
            SavedVectorEntry {
                path: PathBuf::new(),
                builtin_aoi_id: Some(BUILTIN_AOI_AGRONOMY.to_owned()),
                layer_name: None,
                visible: true,
                opacity: 0.8,
                outline_only: true,
                style: VectorStyle::default(),
            },
            // Unknown builtin_aoi_id with empty path must be dropped during normalize.
            SavedVectorEntry {
                path: PathBuf::new(),
                builtin_aoi_id: Some("unknown_preset_xyz".to_owned()),
                ..SavedVectorEntry::default()
            },
        ],
        swipe: Some(SavedSwipeState::intra_layer_epochs(0.42, 0, true)),
        last_camera: Some(SavedCameraPose {
            lat_deg: 42.03,
            lon_deg: -93.62,
            height_m: 8_000.0,
            heading_deg: 15.0,
        }),
        ..WorkspaceSnapshot::default()
    };
    workspace.normalize();
    assert_eq!(workspace.open_vectors.len(), 1);
    assert_eq!(
        workspace.open_vectors[0].builtin_aoi_id.as_deref(),
        Some(BUILTIN_AOI_AGRONOMY)
    );

    let site = SavedSite::new("my_farm", "My Farm Scouting", workspace.clone())
        .with_description("Pinned intra-layer swipe site");

    // Persist in dedicated sites.json (SavedSitesFile, outside session.json).
    let mut sites_file = SavedSitesFile::default();
    assert_eq!(sites_file.version, SITES_SCHEMA_VERSION);
    assert!(sites_file.upsert_site(site.clone()));
    sites_file.save(&paths).expect("save sites.json");
    let raw_sites_json = std::fs::read_to_string(paths.sites_path()).expect("read sites.json");
    assert!(raw_sites_json.contains(r#""version": 1"#));

    let loaded_sites = SavedSitesFile::load_or_default(&paths);
    assert_eq!(loaded_sites.sites.len(), 1);
    let restored_site = &loaded_sites.sites[0];
    assert_eq!(restored_site.id, "my_farm");
    assert_eq!(restored_site.name, "My Farm Scouting");
    assert_eq!(
        restored_site.workspace.domain_pack_id.as_deref(),
        Some("agronomy")
    );
    assert_eq!(
        restored_site.workspace.basemap,
        Some(BasemapSelection::NasaGibsBlueMarble)
    );
    assert_eq!(
        restored_site.workspace.swipe,
        Some(SavedSwipeState {
            active: true,
            split_t: 0.42,
            mode: SavedSwipeMode::IntraLayerEpochs,
            left_layer_index: None,
            right_layer_index: None,
            target_layer_index: Some(0),
            swapped: true,
        })
    );

    // Export Site to `.veldmap.json` via ProjectFile: relativizes local raster
    // path, preserves empty path on builtin AOI, and never nests `saved_sites`.
    let project = restored_site.to_project_file();
    project.save_to(&proj_path).expect("save exported site");
    let raw_json = std::fs::read_to_string(&proj_path).expect("read exported project");
    assert!(
        !raw_json.contains("saved_sites"),
        "exported Site .veldmap.json must never recursively nest saved_sites"
    );
    assert!(
        raw_json.contains("field_rgb_nir.tif"),
        "expected relativized raster path in exported Site"
    );

    let reimported_proj = ProjectFile::load_from(&proj_path).expect("reload exported site");
    assert_eq!(reimported_proj.open_vectors.len(), 1);
    assert!(
        reimported_proj.open_vectors[0].path.as_os_str().is_empty(),
        "builtin AOI path must stay empty across ProjectFile save/load"
    );
    assert_eq!(
        reimported_proj.open_vectors[0].builtin_aoi_id.as_deref(),
        Some(BUILTIN_AOI_AGRONOMY)
    );
    let reimported_site = SavedSite::from_project_file("Imported Farm", reimported_proj);
    assert_eq!(reimported_site.id, "imported_farm");
    assert_eq!(
        reimported_site.workspace.swipe,
        Some(SavedSwipeState::intra_layer_epochs(0.42, 0, true))
    );

    // Out-of-bounds IntraLayerEpochs target index normalizes to None.
    let mut bad_ws = workspace;
    bad_ws.swipe = Some(SavedSwipeState::intra_layer_epochs(0.5, 99, false));
    bad_ws.normalize();
    assert!(bad_ws.swipe.is_none());

    // Remove site helper works cleanly.
    let mut s2 = loaded_sites;
    assert!(s2.remove_site("my_farm"));
    assert!(s2.sites.is_empty());
}

#[test]
fn sites_file_enforces_v1_version_validation_forward_compat_and_max_cap() {
    let tmp = TestTempDir::new("veldmap-sites-schema");
    let paths = StoragePaths::with_root(tmp.path());
    let sites_path = paths.sites_path();
    std::fs::create_dir_all(sites_path.parent().expect("parent")).expect("mkdir");
    let backup = sites_path.with_extension("json.corrupt");

    // Missing "version" and "version": 0 are rejected cleanly and backed up to .corrupt.
    for (case, bad_json) in [
        ("missing_version", r#"{ "sites": [] }"#),
        ("version_zero", r#"{ "version": 0, "sites": [] }"#),
    ] {
        let _ = std::fs::remove_file(&backup);
        std::fs::write(&sites_path, bad_json).expect("write bad sites.json");
        let loaded = SavedSitesFile::load_or_default(&paths);
        assert!(loaded.sites.is_empty(), "case {case}");
        assert!(
            backup.exists(),
            "rejected sites.json ({case}) must trigger .corrupt backup"
        );
    }

    // Forward-compat "version": 99 loads cleanly and normalizes back to v1 on save.
    let _ = std::fs::remove_file(&backup);
    std::fs::write(
        &sites_path,
        r#"{
          "version": 99,
          "sites": [
            { "id": "alpha", "name": "Alpha Site", "workspace": {} },
            { "id": "alpha", "name": "Duplicate Alpha", "workspace": {} }
          ]
        }"#,
    )
    .expect("write v99 sites.json");
    let loaded = SavedSitesFile::load_or_default(&paths);
    assert!(!backup.exists(), "version 99 must not trigger .corrupt");
    assert_eq!(loaded.version, SITES_SCHEMA_VERSION);
    assert_eq!(loaded.sites.len(), 1);
    assert_eq!(loaded.sites[0].name, "Alpha Site");

    // MAX_SAVED_SITES (64) cap is strictly enforced in SavedSitesFile::normalize().
    let mut capped = SavedSitesFile::default();
    for i in 0..(MAX_SAVED_SITES + 10) {
        capped.sites.push(SavedSite::new(
            format!("site_{i}"),
            format!("Site {i}"),
            WorkspaceSnapshot::default(),
        ));
    }
    capped.normalize();
    assert_eq!(capped.sites.len(), MAX_SAVED_SITES);
}

#[test]
fn corrupting_session_json_keeps_sites_json_intact_and_session_never_contains_saved_sites() {
    let tmp = TestTempDir::new("veldmap-session-sites-isolation");
    let paths = StoragePaths::with_root(tmp.path());

    // Save a durable user site in sites.json.
    let mut sites_file = SavedSitesFile::default();
    assert!(sites_file.upsert_site(SavedSite::new(
        "alpine_plot",
        "Alpine Plot",
        WorkspaceSnapshot::default(),
    )));
    sites_file.save(&paths).expect("save sites.json");

    // Save session.json and verify it never serializes `saved_sites`.
    let mut session = AppSession::default();
    session.record_recent_file(std::path::Path::new("/tmp/scene.tif"));
    session.save(&paths).expect("save session.json");
    let raw_session = std::fs::read_to_string(paths.session_path()).expect("read session.json");
    assert!(
        !raw_session.contains("saved_sites"),
        "session.json must never contain saved_sites: {raw_session}"
    );

    // Corrupt session.json on disk.
    std::fs::write(paths.session_path(), b"{corrupt session json").expect("corrupt session");
    let recovered_session = AppSession::load_or_default(&paths);
    assert!(recovered_session.recent_files.is_empty());
    assert!(
        paths.session_path().with_extension("json.corrupt").exists(),
        "corrupt session.json must trigger session.json.corrupt backup"
    );

    // sites.json remains completely untouched and loads all user-authored Sites.
    assert!(
        !paths.sites_path().with_extension("json.corrupt").exists(),
        "sites.json must NOT be marked corrupt when session.json fails"
    );
    let intact_sites = SavedSitesFile::load_or_default(&paths);
    assert_eq!(intact_sites.sites.len(), 1);
    assert_eq!(intact_sites.sites[0].id, "alpine_plot");
    assert_eq!(intact_sites.sites[0].name, "Alpine Plot");
}
