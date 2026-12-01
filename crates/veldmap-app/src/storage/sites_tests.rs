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
fn saved_site_v3_roundtrip_intra_layer_swipe_and_project_export_non_nesting() {
    let tmp = TestTempDir::new("veldmap-sites-v3");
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

    // Persist in AppSession::saved_sites (outside WorkspaceSnapshot).
    let mut session = AppSession::default();
    assert!(session.upsert_site(site.clone()));
    session.save(&paths).expect("save session with saved_sites");
    let loaded_session = AppSession::load_or_default(&paths);
    assert_eq!(loaded_session.saved_sites.len(), 1);
    let restored_site = &loaded_session.saved_sites[0];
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
    let mut s2 = loaded_session;
    assert!(s2.remove_site("my_farm"));
    assert!(s2.saved_sites.is_empty());
}

#[test]
fn saved_local_raster_persists_reversible_local_lens_additively_in_v3() {
    use veldmap_core::tile::BandKey;

    use crate::layers::{LocalBandRoleOverride, LocalLensSpec, OverlayPersistEntry};

    let tmp = TestTempDir::new("veldmap-local-lens-v3");
    let paths = StoragePaths::with_root(tmp.path());
    let mut session = AppSession::default();
    session.open_layers.push(SavedLayerEntry::from_persist(
        OverlayPersistEntry::LocalRaster {
            path: PathBuf::from("/tmp/drone_5band.tif"),
            visible: true,
            opacity: 0.9,
            crs_override: None,
            style: None,
            local_lens: Some(Box::new(LocalLensSpec {
                recipe_id: "ndre".to_owned(),
                role_overrides: vec![LocalBandRoleOverride {
                    role: "rededge1".to_owned(),
                    band: BandKey::Index(2),
                    band_name: None,
                }],
                style: None,
            })),
        },
    ));
    session.save(&paths).expect("save session with local_lens");
    let loaded = AppSession::load_or_default(&paths);
    let SavedLayerEntry::LocalRaster(entry) = &loaded.open_layers[0] else {
        panic!("expected LocalRaster");
    };
    let lens = entry.local_lens().expect("local_lens must round-trip");
    assert_eq!(lens.recipe_id, "ndre");
    assert_eq!(lens.role_overrides.len(), 1);
    assert_eq!(lens.role_overrides[0].role, "rededge1");
    assert_eq!(lens.role_overrides[0].band, BandKey::Index(2));
}
