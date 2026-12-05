use veldmap_core::geo::{CustomTmParams, DatumPreset, LinearUnit};
use veldmap_storage::test_support::TestTempDir;

use crate::layers::CrsOverride;

use super::*;

#[test]
fn session_persists_all_crs_override_variants_flat_json_recent_files_and_bookmarks() {
    let tmp = TestTempDir::new("session-roundtrip");
    let paths = StoragePaths::with_root(tmp.path());

    let epsg_ov = CrsOverride::Epsg(32637);
    let wkt_ov = CrsOverride::Wkt(
        concat!(
            "GEOGCS[\"WGS 84\",",
            "DATUM[\"WGS_1984\",SPHEROID[\"WGS 84\",6378137,298.257223563]],",
            "PRIMEM[\"Greenwich\",0],UNIT[\"degree\",0.0174532925199433]]"
        )
        .to_owned(),
    );
    let proj_ov = CrsOverride::Proj("+proj=utm +zone=37 +datum=WGS84 +units=m +no_defs".to_owned());
    let custom_tm_ov = CrsOverride::CustomTm(CustomTmParams {
        name: "MSK-61 Custom".to_string(),
        datum: DatumPreset::Pulkovo1942,
        central_meridian_deg: 37.983_333_333_33,
        origin_lat_deg: 0.0,
        scale: 1.0,
        false_easting_m: 1_300_000.0,
        false_northing_m: -4_811_057.628,
        unit: LinearUnit::Metre,
    });

    let mut session = AppSession::default();
    session.open_layers.push(SavedLayerEntry::new(
        PathBuf::from("/tmp/epsg.tif"),
        true,
        1.0,
        Some(&epsg_ov),
    ));
    session.open_layers.push(SavedLayerEntry::new(
        PathBuf::from("/tmp/wkt.tif"),
        false,
        0.5,
        Some(&wkt_ov),
    ));
    session.open_layers.push(SavedLayerEntry::new(
        PathBuf::from("/tmp/proj.tif"),
        true,
        0.8,
        Some(&proj_ov),
    ));
    session.open_layers.push(SavedLayerEntry::new(
        PathBuf::from("/tmp/ortho.tif"),
        true,
        0.75,
        Some(&custom_tm_ov),
    ));
    session.open_vectors.push(SavedVectorEntry::File {
        path: PathBuf::from("/tmp/parcels.geojson"),
        layer_name: None,
        visible: true,
        opacity: 0.9,
        outline_only: true,
        style: VectorStyle::default(),
    });
    session.record_recent_file(Path::new("/tmp/a.tif"));
    session.record_recent_file(Path::new("/tmp/b.tif"));
    session.record_recent_file(Path::new("/tmp/a.tif"));
    let pose = SavedCameraPose {
        lat_deg: 47.23,
        lon_deg: 39.72,
        height_m: 15_000.0,
        heading_deg: 12.5,
    };
    session.bookmarks.push(CameraBookmark {
        name: "Rostov".to_string(),
        pose,
    });
    session.last_camera = Some(pose);

    session.save(&paths).expect("save session");
    let raw = std::fs::read_to_string(paths.session_path()).expect("read raw json");
    assert!(raw.contains(r#""kind": "epsg""#));
    assert!(raw.contains(r#""code": 32637"#));
    assert!(raw.contains(r#""kind": "wkt""#));
    assert!(raw.contains(r#""wkt": "GEOGCS"#));
    assert!(raw.contains(r#""kind": "proj""#));
    assert!(raw.contains(r#""proj": "+proj=utm"#));
    assert!(raw.contains(r#""kind": "custom_tm""#));
    assert!(raw.contains(r#""datum": "pulkovo1942""#));
    assert!(raw.contains(r#""central_meridian_deg""#));
    assert!(raw.contains(r#""unit": "metre""#));
    assert!(raw.contains(r#""name": "Rostov""#));
    assert!(!raw.contains(r#""pose""#));

    let loaded = AppSession::load_or_default(&paths);
    assert_eq!(loaded, session);
    assert_eq!(
        loaded.recent_files,
        vec![PathBuf::from("/tmp/a.tif"), PathBuf::from("/tmp/b.tif")]
    );

    let expected = [&epsg_ov, &wkt_ov, &proj_ov, &custom_tm_ov];
    for (entry, expected_ov) in loaded.open_layers.iter().zip(expected) {
        let roundtripped = entry.crs_override().expect("crs override");
        assert_eq!(&roundtripped, expected_ov);
        assert!(roundtripped.to_crs_spec().is_ok());
    }
    assert_eq!(
        loaded.open_layers[3]
            .crs_override()
            .expect("custom tm")
            .to_crs_spec()
            .expect("valid custom TM")
            .label(),
        "MSK-61 Custom"
    );
}

#[test]
fn session_custom_tm_omitted_datum_defaults_to_wgs84() {
    let tmp = TestTempDir::new("session-default-datum");
    let paths = StoragePaths::with_root(tmp.path());
    std::fs::create_dir_all(paths.session_path().parent().expect("parent")).expect("mkdir");
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [{
            "kind": "local_raster",
            "path": "/tmp/custom_tm.tif",
            "crs_override": {
              "kind": "custom_tm",
              "name": "Custom TM",
              "central_meridian_deg": 39.0,
              "origin_lat_deg": 0.0,
              "scale": 1.0,
              "false_easting_m": 500000.0,
              "false_northing_m": 0.0,
              "unit": "us_survey_foot"
            }
          }]
        }"#,
    )
    .expect("write v1 session");

    let loaded = AppSession::load_or_default(&paths);
    assert_eq!(loaded.open_layers.len(), 1);
    match loaded.open_layers[0].crs_override() {
        Some(CrsOverride::CustomTm(params)) => {
            assert_eq!(params.datum, DatumPreset::Wgs84);
            assert_eq!(params.unit, LinearUnit::UsSurveyFoot);
        }
        other => panic!("expected CustomTm, got {other:?}"),
    }
}

#[test]
fn session_normalize_rejects_out_of_range_poses_and_nan_opacity() {
    let mut session = AppSession::default();
    let nan_layer = SavedLocalRasterEntry {
        path: PathBuf::from("/tmp/a.tif"),
        opacity: f32::NAN,
        ..SavedLocalRasterEntry::default()
    };
    session
        .open_layers
        .push(SavedLayerEntry::LocalRaster(nan_layer));
    session.bookmarks.push(CameraBookmark {
        name: "Invalid Lat".to_string(),
        pose: SavedCameraPose {
            lat_deg: 120.0,
            lon_deg: 0.0,
            height_m: 1000.0,
            heading_deg: 0.0,
        },
    });
    session.last_camera = Some(SavedCameraPose {
        lat_deg: -95.0,
        lon_deg: 0.0,
        height_m: 1000.0,
        heading_deg: 0.0,
    });
    session.normalize();
    match &session.open_layers[0] {
        SavedLayerEntry::LocalRaster(e) => assert_eq!(e.opacity, 1.0),
        other => panic!("expected LocalRaster, got {other:?}"),
    }
    assert!(session.bookmarks.is_empty());
    assert!(session.last_camera.is_none());
}

#[test]
fn sparse_layer_style_discriminates_by_track_and_omits_opposite_track_fields() {
    use crate::colormap::{CategoricalPaletteId, ColormapId};
    use crate::layers::{LayerStyleSpec, ReliefStyleSpec, StretchPreset, TrackStyleSpec};
    use crate::terrain::{ReliefBlendMode, ReliefMode};

    let tmp = TestTempDir::new("veldmap-session-style");
    let paths = StoragePaths::with_root(tmp.path());

    let mut session = AppSession::default();
    let sci_style = LayerStyleSpec {
        band_index: Some(2),
        band_name: None,
        track: Some(TrackStyleSpec::Scientific {
            stretch_preset: Some(StretchPreset::Log10Db),
            stretch_min: Some(-25.0),
            stretch_max: Some(-2.0),
            custom_stretch_range: true,
            colormap: Some(ColormapId::Inferno),
            invert_colormap: true,
        }),
        nodata_override: veldmap_core::tile::NodataOverride::Value(-9999.0),
    };
    let cat_style = LayerStyleSpec {
        band_index: Some(0),
        track: Some(TrackStyleSpec::Categorical {
            palette: Some(CategoricalPaletteId::Sentinel2Scl),
        }),
        ..LayerStyleSpec::default()
    };
    let relief_style = LayerStyleSpec {
        band_index: Some(0),
        track: Some(TrackStyleSpec::Relief(ReliefStyleSpec {
            mode: Some(ReliefMode::Hillshade),
            blend_mode: Some(ReliefBlendMode::Multiply),
            sun_azimuth_deg: Some(225.0),
            sun_altitude_deg: Some(30.0),
            z_factor: Some(2.5),
            slope_max_deg: Some(60.0),
            colormap: Some(ColormapId::Terrain),
            invert_colormap: true,
            ..ReliefStyleSpec::default()
        })),
        ..LayerStyleSpec::default()
    };
    session.open_layers.push(SavedLayerEntry::with_style(
        PathBuf::from("/tmp/sar.tif"),
        true,
        0.85,
        None,
        Some(&sci_style),
    ));
    session.open_layers.push(SavedLayerEntry::with_style(
        PathBuf::from("/tmp/scl.tif"),
        true,
        1.0,
        None,
        Some(&cat_style),
    ));
    session.open_layers.push(SavedLayerEntry::with_style(
        PathBuf::from("/tmp/dem.tif"),
        true,
        0.75,
        None,
        Some(&relief_style),
    ));
    session.save(&paths).expect("save session");

    // Verify sparse track discrimination: scientific JSON omits categorical/relief keys,
    // and categorical JSON omits stretch/colormap/relief keys.
    let sci_json = serde_json::to_string(&sci_style).expect("serialize sci");
    assert!(!sci_json.contains("palette"));
    assert!(!sci_json.contains("sun_azimuth_deg"));
    let cat_json = serde_json::to_string(&cat_style).expect("serialize cat");
    assert!(!cat_json.contains("stretch_preset"));
    assert!(!cat_json.contains("colormap"));
    assert!(!cat_json.contains("sun_azimuth_deg"));

    let loaded = AppSession::load_or_default(&paths);
    assert_eq!(loaded.open_layers.len(), 3);
    assert_eq!(loaded.open_layers[0].style(), Some(sci_style));
    assert_eq!(loaded.open_layers[1].style(), Some(cat_style));
    assert_eq!(loaded.open_layers[2].style(), Some(relief_style));
}

#[test]
fn timeline_entry_sanitizes_urls_and_round_trips_project_relative_paths() {
    use crate::colormap::ColormapId;
    use crate::layers::{
        SavedDiffStyle, SavedRemoteAssetRef, SavedTimelineEntry, SavedTimelineEpoch,
        SavedTimelineEpochSource, StacCogAuthMode, TimelineCompareMode,
    };
    use crate::storage::project::ProjectFile;

    let tmp = TestTempDir::new("veldmap-timeline-persist");
    let proj_path = tmp.path().join("study.veldmap.json");
    let local_tif = tmp.path().join("scenes").join("2024-06-01.tif");

    let entry = SavedLayerEntry::Timeline(Box::new(SavedTimelineEntry {
        id: None,
        title: "Study Timeline".to_owned(),
        visible: true,
        opacity: 0.9,
        epochs: vec![
            SavedTimelineEpoch {
                label: "2024-06-01".to_owned(),
                date_label: "2024-06-01".to_owned(),
                sort_key: "0:2024-06-01".to_owned(),
                cloud_cover: Some(4.5),
                source: SavedTimelineEpochSource::LocalSingle {
                    path: local_tif.clone(),
                    crs_override: None,
                },
            },
            SavedTimelineEpoch {
                label: "2024-07-01".to_owned(),
                date_label: "2024-07-01".to_owned(),
                sort_key: "0:2024-07-01".to_owned(),
                cloud_cover: Some(12.0),
                source: SavedTimelineEpochSource::RemoteSingle {
                    remote: SavedRemoteAssetRef {
                        url: "https://user:pw@cdn.example/b.tif?sig=secret_sas".to_owned(),
                        auth_mode: Some(StacCogAuthMode::DirectCustom),
                        external_bands: Vec::new(),
                        stac_item_href: Some(
                            "https://stac.example/items/i1?api_key=leak".to_owned(),
                        ),
                        asset_key: Some("visual".to_owned()),
                    },
                },
            },
        ],
        recipe_id: None,
        band_math_style: None,
        single_style: None,
        active_idx: 1,
        compare: TimelineCompareMode::CrossFade {
            ref_idx: 0,
            blend_t: 0.4,
        },
        max_cloud_cover: Some(25.0),
        diff: SavedDiffStyle {
            diff_colormap: Some(ColormapId::RdBu),
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
        },
    }));

    let project = ProjectFile {
        workspace: WorkspaceSnapshot {
            open_layers: vec![entry],
            ..WorkspaceSnapshot::default()
        },
        ..ProjectFile::default()
    };
    project.save_to(&proj_path).expect("save project");
    let raw_json = std::fs::read_to_string(&proj_path).expect("read json");
    assert!(
        !raw_json.contains("secret_sas") && !raw_json.contains("api_key=leak"),
        "project file must strip all query tokens and userinfo: {raw_json}"
    );
    assert!(
        raw_json.contains("\"kind\": \"timeline\""),
        "timeline must serialize with tagged kind: {raw_json}"
    );

    let loaded = ProjectFile::load_from(&proj_path).expect("load project");
    assert_eq!(loaded.open_layers.len(), 1);
    let SavedLayerEntry::Timeline(tl) = &loaded.open_layers[0] else {
        panic!("expected Timeline entry");
    };
    assert_eq!(tl.epochs.len(), 2);
    assert_eq!(tl.active_idx, 1);
    assert_eq!(tl.max_cloud_cover, Some(25.0));
    match &tl.epochs[0].source {
        SavedTimelineEpochSource::LocalSingle { path, .. } => assert_eq!(path, &local_tif),
        other => panic!("expected LocalSingle, got {other:?}"),
    }
    match &tl.epochs[1].source {
        SavedTimelineEpochSource::RemoteSingle { remote, .. } => {
            assert_eq!(remote.url(), "https://cdn.example/b.tif");
            assert_eq!(
                remote.stac_item_href(),
                Some("https://stac.example/items/i1")
            );
        }
        other => panic!("expected RemoteSingle, got {other:?}"),
    }
}

#[test]
fn nodata_override_and_per_channel_rgb_stretch_round_trip_without_scalar_noise() {
    use veldmap_core::tile::{BandKey, NodataOverride};

    use crate::band_math::BandMathMode;
    use crate::layers::{
        BandKeyWire, BandMathDisplaySpec, BandMathStyleSpec, LayerStyleSpec, SavedBandAssetSource,
        SavedBandMathEntry,
    };
    use crate::storage::project::ProjectFile;

    let tmp = TestTempDir::new("veldmap-5b2c-persist");
    let proj_path = tmp.path().join("slice_5b2c.veldmap.json");
    let src_tif = tmp.path().join("scene.tif");

    let bm_spec = BandMathStyleSpec {
        recipe_id: Some("true_color".to_owned()),
        mode: Some(BandMathMode::Rgb),
        display: Some(BandMathDisplaySpec::Rgb {
            rgb_min: Some([0.02, 0.05, 0.08]),
            rgb_max: Some([0.35, 0.42, 0.50]),
            rgb_gamma: None,
        }),
        qa_mask_enabled: Some(false),
        ..BandMathStyleSpec::default()
    };

    let project = ProjectFile {
        workspace: WorkspaceSnapshot {
            open_layers: vec![
                SavedLayerEntry::with_style(
                    src_tif.clone(),
                    true,
                    1.0,
                    None,
                    Some(&LayerStyleSpec {
                        nodata_override: NodataOverride::Value(-9999.0),
                        ..LayerStyleSpec::default()
                    }),
                ),
                SavedLayerEntry::with_style(
                    src_tif.clone(),
                    true,
                    1.0,
                    None,
                    Some(&LayerStyleSpec {
                        nodata_override: NodataOverride::Disabled,
                        ..LayerStyleSpec::default()
                    }),
                ),
                SavedLayerEntry::BandMath(Box::new(SavedBandMathEntry {
                    id: None,
                    title: "Per-channel RGB".to_owned(),
                    visible: true,
                    opacity: 1.0,
                    bands: vec![
                        SavedBandAssetSource::Local {
                            label: "R".to_owned(),
                            path: src_tif.clone(),
                            band: BandKeyWire::from_band(BandKey::Index(0), None),
                            crs_override: None,
                        },
                        SavedBandAssetSource::Local {
                            label: "G".to_owned(),
                            path: src_tif.clone(),
                            band: BandKeyWire::from_band(BandKey::Index(1), None),
                            crs_override: None,
                        },
                        SavedBandAssetSource::Local {
                            label: "B".to_owned(),
                            path: src_tif,
                            band: BandKeyWire::from_band(BandKey::Index(2), None),
                            crs_override: None,
                        },
                    ],
                    qa: None,
                    style: bm_spec,
                })),
            ],
            ..WorkspaceSnapshot::default()
        },
        ..ProjectFile::default()
    };

    project.save_to(&proj_path).expect("save project");
    let raw = std::fs::read_to_string(&proj_path).expect("read raw project");
    assert!(
        !raw.contains("default_scalar_range")
            && !raw.contains("default_rgb_range")
            && !raw.contains("stretch_min")
            && !raw.contains("colormap"),
        "RGB BandMathStyleSpec must not dump scalar or default_range fields: {raw}"
    );

    let loaded = ProjectFile::load_from(&proj_path).expect("load project");
    assert_eq!(loaded.open_layers.len(), 3);

    let SavedLayerEntry::LocalRaster(lr0) = &loaded.open_layers[0] else {
        panic!("expected LocalRaster");
    };
    assert_eq!(
        lr0.style.as_ref().expect("style").nodata_override,
        NodataOverride::Value(-9999.0)
    );

    let SavedLayerEntry::LocalRaster(lr1) = &loaded.open_layers[1] else {
        panic!("expected LocalRaster");
    };
    assert_eq!(
        lr1.style.as_ref().expect("style").nodata_override,
        NodataOverride::Disabled
    );

    let SavedLayerEntry::BandMath(bm) = &loaded.open_layers[2] else {
        panic!("expected BandMath");
    };
    match bm.style.display.as_ref() {
        Some(BandMathDisplaySpec::Rgb {
            rgb_min, rgb_max, ..
        }) => {
            assert_eq!(*rgb_min, Some([0.02, 0.05, 0.08]));
            assert_eq!(*rgb_max, Some([0.35, 0.42, 0.50]));
        }
        other => panic!("expected RGB display spec, got {other:?}"),
    }
}

#[test]
fn dem_mosaic_entry_persists_tagged_kind_and_sanitizes_custom_url() {
    use crate::layers::{DemMosaicPreset, ReliefStyleSpec, SavedDemMosaicEntry};
    use crate::terrain::{ReliefBlendMode, ReliefMode};

    let tmp = TestTempDir::new("veldmap-dem-mosaic-persist");
    let paths = StoragePaths::with_root(tmp.path());
    let entry = SavedLayerEntry::DemMosaic(SavedDemMosaicEntry {
        id: None,
        title: "COP-DEM GLO-30".to_owned(),
        preset: Some(DemMosaicPreset::CopDemGlo30),
        custom_base_url: Some(
            "https://user:secret@mirror.example.org/copdem/?token=leak#frag".to_owned(),
        ),
        visible: true,
        opacity: 0.85,
        relief: ReliefStyleSpec {
            mode: Some(ReliefMode::Slope),
            blend_mode: Some(ReliefBlendMode::Normal),
            sun_azimuth_deg: Some(315.0),
            sun_altitude_deg: Some(45.0),
            z_factor: Some(2.0),
            slope_max_deg: Some(50.0),
            colormap: Some(crate::colormap::ColormapId::Turbo),
            invert_colormap: false,
            ..ReliefStyleSpec::default()
        },
        terrain_drape: true,
    });

    let mut session = AppSession::default();
    session.open_layers.push(entry);
    session.save(&paths).expect("save session");
    let raw = std::fs::read_to_string(paths.session_path()).expect("read session json");
    assert!(raw.contains(r#""kind": "dem_mosaic""#));
    assert!(!raw.contains("secret"));
    assert!(!raw.contains("token=leak"));
    assert!(raw.contains("https://mirror.example.org/copdem"));

    let reloaded = AppSession::load_or_default(&paths);
    assert_eq!(reloaded.open_layers.len(), 1);
    let SavedLayerEntry::DemMosaic(dm) = &reloaded.open_layers[0] else {
        panic!("expected DemMosaic entry");
    };
    assert_eq!(dm.preset(), DemMosaicPreset::CopDemGlo30);
    assert_eq!(
        dm.custom_base_url.as_deref(),
        Some("https://mirror.example.org/copdem")
    );
    assert!((dm.opacity - 0.85).abs() < 1e-6);
    assert_eq!(dm.relief.mode, Some(ReliefMode::Slope));
    assert_eq!(dm.relief.slope_max_deg, Some(50.0));
}

#[test]
fn named_band_style_persists_raw_variable_name_in_json_and_resolves_stream_spec() {
    use veldmap_core::tile::{BandKey, PixelFormat};
    use veldmap_raster::{BandInfo, RasterDescription, SampleType, stream_spec_for_band};

    use crate::layers::{LayerStyleSpec, TrackStyleSpec};

    let tmp = TestTempDir::new("veldmap-session-named-band");
    let paths = StoragePaths::with_root(tmp.path());

    let named_style = LayerStyleSpec {
        band_index: None,
        band_name: Some("  surface_reflectance_b08  ".to_owned()),
        track: Some(TrackStyleSpec::Scientific {
            stretch_preset: None,
            stretch_min: None,
            stretch_max: None,
            custom_stretch_range: false,
            colormap: None,
            invert_colormap: false,
        }),
        ..LayerStyleSpec::default()
    };

    let mut session = AppSession::default();
    session.open_layers.push(SavedLayerEntry::with_style(
        PathBuf::from("/tmp/sentinel2.zarr"),
        true,
        1.0,
        None,
        Some(&named_style),
    ));
    session.save(&paths).expect("save named band session");

    let raw = std::fs::read_to_string(paths.session_path()).expect("read session json");
    assert!(
        raw.contains(r#""band_name": "surface_reflectance_b08""#),
        "session.json must persist trimmed raw variable name, got: {raw}"
    );
    let expected_hash = match BandKey::named("surface_reflectance_b08") {
        BandKey::Named(h) => h.to_string(),
        _ => unreachable!(),
    };
    assert!(
        !raw.contains(&expected_hash),
        "session.json must never persist the FNV-1a numeric hash"
    );

    let reloaded = AppSession::load_or_default(&paths);
    let loaded_style = reloaded.open_layers[0].style().expect("loaded style");
    assert_eq!(
        loaded_style.band_name.as_deref(),
        Some("surface_reflectance_b08")
    );
    assert_eq!(loaded_style.band_index, None);

    let desc = RasterDescription {
        width: 16,
        height: 16,
        bands: vec![BandInfo {
            band_key: BandKey::named("surface_reflectance_b08"),
            index: 0,
            name: Some("surface_reflectance_b08".to_owned()),
            units: Some("reflectance".to_owned()),
            pixel_format: PixelFormat::R32Float,
            sample_type: SampleType::F32,
            scale: 1.0,
            offset: 0.0,
            has_embedded_scale_offset: false,
            nodata: None,
            channels: 1,
            has_alpha: false,
            has_sparse_chunks: false,
        }],
        placement: None,
        ties: Vec::new(),
        levels: Vec::new(),
        geographic_crs: None,
        vertical_datum: None,
        vertical_units: None,
        vertical_units_explicit: false,
        binding_trouble: None,
    };
    let resolved = loaded_style
        .resolve_stream_spec(&desc)
        .expect("resolve named band stream spec");
    assert_eq!(
        resolved,
        stream_spec_for_band(
            BandKey::named("surface_reflectance_b08"),
            PixelFormat::R32Float
        )
    );
}

#[test]
fn v1_workspace_round_trip_and_strict_version_rejection() {
    use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};
    use veldmap_core::expr::{BandExpr, DiffSign};
    use veldmap_core::tile::BandKey;
    use veldmap_storage::wire::SceneClockWire;

    use crate::band_math::BandMathMode;
    use crate::colormap::ColormapId;
    use crate::layers::{
        BandKeyWire, BandMathDisplaySpec, BandMathStyleSpec, CatalogMosaicCompareMode,
        CatalogMosaicLens, DemMosaicPreset, SavedBandAssetSource, SavedBandMathEntry,
        SavedCatalogMosaicEntry, SavedDiffStyle,
    };
    use crate::storage::project::ProjectFile;

    let tmp = TestTempDir::new("veldmap-v1-workspace");
    let paths = StoragePaths::with_root(tmp.path());
    let session_path = paths.session_path();
    std::fs::create_dir_all(session_path.parent().expect("parent")).expect("mkdir");

    let backup = session_path.with_extension("json.corrupt");
    for (case, bad_json) in [
        ("missing_version", r#"{ "open_layers": [] }"#),
        ("version_zero", r#"{ "version": 0, "open_layers": [] }"#),
        (
            "bad_open_layers",
            r#"{ "version": 1, "open_layers": "not-an-array" }"#,
        ),
        (
            "bad_v1_style_mode",
            r#"{ "version": 1, "open_layers": [{ "kind": "band_math", "title": "Bad", "bands": [], "style": { "mode": "bad" } }] }"#,
        ),
        (
            "bad_v1_catalog_mosaic",
            r#"{ "version": 1, "open_layers": [{ "kind": "catalog_mosaic", "title": 123 }] }"#,
        ),
        (
            "bad_v1_clock_mode_type",
            r#"{ "version": 1, "open_layers": [], "scene_clock": { "mode": 123 } }"#,
        ),
    ] {
        let _ = std::fs::remove_file(&backup);
        std::fs::write(&session_path, bad_json).expect("write bad session");
        let recovered = AppSession::load_or_default(&paths);
        assert_eq!(recovered.open_layers.len(), 0, "session case {case}");
        assert!(
            backup.exists(),
            "rejected session.json ({case}) must trigger .corrupt backup"
        );

        let bad_proj_path = tmp.path().join(format!("bad_{case}.veldmap.json"));
        std::fs::write(&bad_proj_path, bad_json).expect("write bad project");
        assert!(
            ProjectFile::load_from(&bad_proj_path).is_err(),
            "rejected project ({case}) must return Err"
        );
    }

    let mut clock = SceneClock::from_utc_date(UtcDate::new(2025, 7, 15).expect("date"));
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));
    clock.pin_comparison(SceneEpochComparison::from_dates(
        UtcDate::new(2024, 7, 15).expect("date a"),
        UtcDate::new(2025, 7, 15).expect("date b"),
    ));
    clock.set_auto_stream_paused(true);

    let chm_entry = SavedLayerEntry::BandMath(Box::new(SavedBandMathEntry {
        id: None,
        title: "Canopy Height".to_owned(),
        visible: true,
        opacity: 0.9,
        bands: vec![
            SavedBandAssetSource::Local {
                label: "DSM".to_owned(),
                path: tmp.path().join("dsm.tif"),
                crs_override: None,
                band: BandKeyWire::from_band(BandKey::named("dsm_height"), Some("dsm_height")),
            },
            SavedBandAssetSource::DemMosaic {
                label: "COP-DEM GLO-30".to_owned(),
                preset: Some(DemMosaicPreset::CopDemGlo30),
            },
        ],
        qa: None,
        style: BandMathStyleSpec {
            recipe_id: Some("chm".to_owned()),
            mode: Some(BandMathMode::scalar(
                BandExpr::difference(0, 1),
                DiffSign::PostMinusPre,
            )),
            recipe_label: Some("CHM".to_owned()),
            output_unit: Some("m".to_owned()),
            requires_vertical_metres: Some(true),
            display: Some(BandMathDisplaySpec::Scalar {
                colormap: Some(ColormapId::Viridis),
                invert_colormap: false,
                stretch_min: Some(0.0),
                stretch_max: Some(45.0),
            }),
            qa_schema_id: Some("landsat_qa_pixel".to_owned()),
            qa_mask_enabled: Some(false),
            qa_mask_bits: None,
            qa_dilation_px: None,
        },
    }));
    let mosaic_entry = SavedLayerEntry::CatalogMosaic(Box::new(SavedCatalogMosaicEntry {
        id: None,
        title: "Live S2 EVI".to_owned(),
        sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
        lens: Some(CatalogMosaicLens::analytical("evi")),
        visible: true,
        opacity: 0.85,
        max_cloud_cover: 30.0,
        compare: Some(CatalogMosaicCompareMode::ScalarDiff),
        style: None,
        qa_snow_user_overridden: None,
        diff: Some(SavedDiffStyle {
            diff_colormap: Some(ColormapId::RdBu),
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
        }),
    }));

    let proj_path = tmp.path().join("v1_workspace.veldmap.json");
    let proj = ProjectFile {
        workspace: WorkspaceSnapshot {
            open_layers: vec![chm_entry, mosaic_entry],
            scene_clock: Some(SceneClockWire::from(&clock)),
            ..WorkspaceSnapshot::default()
        },
        ..ProjectFile::default()
    };
    proj.save_to(&proj_path).expect("save v1 project");
    let raw_v1_json = std::fs::read_to_string(&proj_path).expect("read v1 json");
    assert!(raw_v1_json.contains(r#""version": 1"#));
    assert!(
        raw_v1_json.contains("\"band_name\": \"dsm_height\""),
        "BandKey::Named must persist raw variable string in JSON: {raw_v1_json}"
    );
    assert!(
        !raw_v1_json.contains("band_named_hash"),
        "BandKey::Named must never persist FNV-1a numeric hash in JSON"
    );
    assert!(
        !raw_v1_json.contains("auto_stream_paused"),
        "ephemeral auto_stream_paused must not be persisted into workspace JSON: {raw_v1_json}"
    );
    assert!(
        !raw_v1_json.contains("unix_secs"),
        "SceneClockWire must not emit opaque unix_secs integers: {raw_v1_json}"
    );
    assert!(
        raw_v1_json.contains(r#""qa_schema_id": "landsat_qa_pixel""#),
        "QA schema must persist by lean ID, never inline class tables: {raw_v1_json}"
    );
    assert!(
        !raw_v1_json.contains("class_index_mask") && !raw_v1_json.contains("bitfield_mask"),
        "70-line inline QaMaskSchema must never appear in workspace JSON: {raw_v1_json}"
    );

    let loaded_proj = ProjectFile::load_from(&proj_path).expect("load v1 project");
    assert_eq!(loaded_proj.open_layers.len(), 2);
    let restored_clock = SceneClock::from(loaded_proj.scene_clock.as_ref().expect("scene_clock"));
    assert_eq!(restored_clock.active_date(), clock.active_date());
    assert_eq!(restored_clock.mode(), clock.mode());
    assert_eq!(restored_clock.comparison(), clock.comparison());
    assert!(!restored_clock.auto_stream_paused());

    let SavedLayerEntry::BandMath(loaded_chm) = &loaded_proj.open_layers[0] else {
        panic!("expected BandMath CHM");
    };
    assert_eq!(loaded_chm.bands[0].band_key(), BandKey::named("dsm_height"));
    assert!(matches!(
        &loaded_chm.bands[1],
        SavedBandAssetSource::DemMosaic {
            preset: Some(DemMosaicPreset::CopDemGlo30),
            ..
        }
    ));
    let chm_spec = &loaded_chm.style;
    assert!(chm_spec.resolved_requires_vertical_metres());
    assert_eq!(chm_spec.resolved_output_unit().as_deref(), Some("m"));
    assert_eq!(chm_spec.qa_schema().id(), "landsat_qa_pixel");

    let SavedLayerEntry::CatalogMosaic(loaded_cm) = &loaded_proj.open_layers[1] else {
        panic!("expected CatalogMosaic");
    };
    assert_eq!(loaded_cm.lens(), CatalogMosaicLens::analytical("evi"));
    assert_eq!(loaded_cm.compare(), CatalogMosaicCompareMode::ScalarDiff);
    assert_eq!(loaded_cm.max_cloud_cover, 30.0);
}

#[test]
fn default_live_sentinel2_workspace_serializes_under_25_lines_and_round_trips() {
    use veldmap_core::clock::{SceneClock, SceneTemporalMode, UtcDate};
    use veldmap_storage::wire::SceneClockWire;

    use crate::layers::{CatalogMosaicCompareMode, CatalogMosaicLens, SavedCatalogMosaicEntry};
    use crate::storage::project::ProjectFile;
    use crate::storage::settings::BasemapSelection;

    let tmp = TestTempDir::new("lean-live-s2-project");
    let proj_path = tmp.path().join("live_sentinel2.veldmap.json");

    let mut clock = SceneClock::from_utc_date(UtcDate::new(2026, 6, 15).expect("date"));
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let mut workspace = WorkspaceSnapshot {
        basemap: Some(BasemapSelection::EoxSentinel2Cloudless),
        open_layers: vec![SavedLayerEntry::CatalogMosaic(Box::new(
            SavedCatalogMosaicEntry {
                id: Some("layer-1".to_owned()),
                title: "Sentinel-2 L2A Live".to_owned(),
                sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
                ..SavedCatalogMosaicEntry::default()
            },
        ))],
        last_camera: Some(SavedCameraPose {
            lat_deg: 47.23,
            lon_deg: 39.72,
            height_m: 15_000.0,
            heading_deg: 0.0,
        }),
        scene_clock: Some(SceneClockWire::from(&clock)),
        ..WorkspaceSnapshot::default()
    };
    assign_stable_layer_ids(&mut workspace.open_layers);

    let proj = ProjectFile::from_workspace(workspace.clone());
    proj.save_to(&proj_path).expect("save lean project");

    let raw = std::fs::read_to_string(&proj_path).expect("read json");
    let line_count = raw.lines().count();
    assert!(
        line_count < 25,
        "default Live Sentinel-2 .veldmap.json must be < 25 lines, got {line_count} lines:\n{raw}"
    );
    for forbidden in [
        "qa_schema",
        "class_index_mask",
        "default_scalar_range",
        "default_rgb_range",
        "_layer_index",
        "unix_secs",
        "open_vectors",
        "bookmarks",
        "\"style\"",
    ] {
        assert!(
            !raw.contains(forbidden),
            "default Live Sentinel-2 workspace must not contain '{forbidden}':\n{raw}"
        );
    }

    let loaded = ProjectFile::load_from(&proj_path).expect("reload lean project");
    assert_eq!(loaded.workspace, workspace);
    let SavedLayerEntry::CatalogMosaic(cm) = &loaded.open_layers[0] else {
        panic!("expected CatalogMosaic");
    };
    assert_eq!(cm.lens(), CatalogMosaicLens::TrueColor);
    assert_eq!(cm.compare(), CatalogMosaicCompareMode::Single);
    assert!(cm.visible);
    assert!((cm.opacity - 1.0).abs() <= 1e-6);
    let restored_clock = SceneClock::from(loaded.scene_clock.as_ref().expect("scene_clock"));
    assert_eq!(restored_clock.active_date(), clock.active_date());
    assert_eq!(restored_clock.mode(), clock.mode());
}

#[test]
fn inline_draft_drawn_aoi_round_trips_through_session_and_project_and_enforces_caps() {
    use veldmap_core::geo::{
        GeoJsonFeature, GeoJsonFeatureCollection, GeoJsonGeometry, GeoPoint, Polygon, Ring,
        export_geojson_feature_collection,
    };

    use crate::storage::project::ProjectFile;
    use crate::vectors::{VectorManager, VectorPersistEntry};

    let tmp = TestTempDir::new("inline-draft-roundtrip");
    let paths = StoragePaths::with_root(tmp.path());
    let proj_path = tmp.path().join("with_draft.veldmap.json");

    let poly = GeoJsonGeometry::Polygon(Polygon {
        exterior: Ring {
            points: vec![
                GeoPoint::new(47.20, 39.70),
                GeoPoint::new(47.25, 39.70),
                GeoPoint::new(47.25, 39.76),
                GeoPoint::new(47.20, 39.76),
                GeoPoint::new(47.20, 39.70),
            ],
        },
        holes: Vec::new(),
    });

    let shutdown = veldmap_core::sync::CancelToken::new();
    let mut vm = VectorManager::new(std::sync::Arc::new(|| {}), shutdown.clone());
    let (drawn_id, drawn_name, _) = vm.add_drawn_polygon(poly.clone());
    assert_eq!(drawn_name, "Drawn AOI #1");
    assert!(vm.is_persisted(drawn_id));

    let saved_vectors: Vec<SavedVectorEntry> = vm
        .saved_entries_iter()
        .map(|entry| match entry {
            VectorPersistEntry::File {
                path,
                layer_name,
                visible,
                opacity,
                outline_only,
                style,
            } => SavedVectorEntry::File {
                path: path.to_path_buf(),
                layer_name: layer_name.map(str::to_owned),
                visible,
                opacity,
                outline_only,
                style: style.clone(),
            },
            VectorPersistEntry::InlineDraft {
                id,
                name,
                visible,
                opacity,
                outline_only,
                style,
                geojson,
            } => SavedVectorEntry::InlineDraft {
                id: Some(id),
                name: name.to_owned(),
                visible,
                opacity,
                outline_only,
                style: style.clone(),
                geojson,
            },
        })
        .collect();
    assert_eq!(saved_vectors.len(), 1);
    assert!(matches!(
        &saved_vectors[0],
        SavedVectorEntry::InlineDraft { name, .. } if name == "Drawn AOI #1"
    ));

    // 1. Round-trip through session.json.
    let session = AppSession {
        workspace: WorkspaceSnapshot {
            open_vectors: saved_vectors.clone(),
            ..WorkspaceSnapshot::default()
        },
        ..AppSession::default()
    };
    session.save(&paths).expect("save session with draft");
    let loaded_session = AppSession::load_or_default(&paths);
    assert_eq!(loaded_session.open_vectors, saved_vectors);

    // 2. Round-trip through .veldmap.json project file and restore into a fresh VectorManager.
    let proj = ProjectFile::from_workspace(WorkspaceSnapshot {
        open_vectors: saved_vectors,
        ..WorkspaceSnapshot::default()
    });
    proj.save_to(&proj_path).expect("save project with draft");
    let loaded_proj = ProjectFile::load_from(&proj_path).expect("load project with draft");
    assert_eq!(loaded_proj.open_vectors.len(), 1);

    let mut restored_vm = VectorManager::new(std::sync::Arc::new(|| {}), shutdown.clone());
    match &loaded_proj.open_vectors[0] {
        SavedVectorEntry::InlineDraft {
            id,
            name,
            visible,
            opacity,
            outline_only,
            style,
            geojson,
        } => {
            let (rid, bounds) = restored_vm
                .restore_inline_draft(crate::vectors::InlineDraftRestoreSpec {
                    draft_id: id.clone(),
                    name: name.clone(),
                    visible: *visible,
                    opacity: *opacity,
                    outline_only: *outline_only,
                    style: style.clone(),
                    geojson,
                })
                .expect("restore inline draft");
            assert!(bounds.is_some());
            assert_eq!(restored_vm.summaries().len(), 1);
            assert_eq!(restored_vm.summaries()[0].name, "Drawn AOI #1");
            assert_eq!(
                restored_vm.summaries()[0].format,
                crate::vectors::VectorFormatKind::DrawnAoi
            );
            assert_eq!(restored_vm.summaries()[0].feature_count, 1);
            assert_eq!(restored_vm.polygon_aoi_options().len(), 1);
            assert!(restored_vm.is_persisted(rid));
            // Subsequent drawn AOIs do not collide with restored "#1".
            let (_, next_name, _) = restored_vm.add_drawn_polygon(poly);
            assert_eq!(next_name, "Drawn AOI #2");
        }
        other => panic!("expected InlineDraft, got {other:?}"),
    }

    // 3. Cap enforcement: > 256 features or > 256 KiB GeoJSON are rejected on sanitize.
    let too_many = GeoJsonFeatureCollection {
        features: (0..=MAX_INLINE_DRAFT_FEATURES)
            .map(|i| {
                GeoJsonFeature::new(
                    Some(format!("p{i}")),
                    GeoJsonGeometry::Point(GeoPoint::new(47.0, 39.0)),
                )
            })
            .collect(),
    };
    let mut oversized_count = SavedVectorEntry::InlineDraft {
        id: Some("too-many".to_owned()),
        name: "Too Many".to_owned(),
        visible: true,
        opacity: 1.0,
        outline_only: false,
        style: VectorStyle::default(),
        geojson: export_geojson_feature_collection(&too_many),
    };
    assert!(!oversized_count.sanitize());

    let mut oversized_bytes = SavedVectorEntry::InlineDraft {
        id: Some("too-big".to_owned()),
        name: "Too Big".to_owned(),
        visible: true,
        opacity: 1.0,
        outline_only: false,
        style: VectorStyle::default(),
        geojson: "x".repeat(MAX_INLINE_DRAFT_GEOJSON_BYTES + 1),
    };
    assert!(!oversized_bytes.sanitize());

    shutdown.cancel();
    vm.begin_shutdown();
    vm.finish_shutdown();
    restored_vm.begin_shutdown();
    restored_vm.finish_shutdown();
}

#[test]
fn v1_vector_style_persistence_roundtrips_and_sanitizes() {
    use crate::colormap::ColormapId;
    use crate::vectors::{VectorCategoryRule, VectorFillMode, VectorLabelStyle, VectorStyle};

    let tmp = TestTempDir::new("session-vector-styles");
    let paths = StoragePaths::with_root(tmp.path());

    let mut session = AppSession::default();
    session
        .open_vectors
        .push(SavedVectorEntry::file(PathBuf::from("/tmp/plain.geojson")));
    session.open_vectors.push(SavedVectorEntry::File {
        path: PathBuf::from("/tmp/cadastre.gpkg"),
        layer_name: Some("parcels_2026".to_owned()),
        visible: true,
        opacity: 0.85,
        outline_only: false,
        style: VectorStyle {
            fill_mode: VectorFillMode::Categorized {
                column: "  zoning  ".to_owned(),
                rules: vec![VectorCategoryRule {
                    value: "Arable".to_owned(),
                    rgb: [80, 190, 90],
                }],
                fallback_rgb: [120, 120, 120],
                auto_assign: true,
            },
            fill_rgb: None,
            fill_alpha: 2.5,
            line_rgb: Some([255, 220, 40]),
            stroke_width_px: 40.0,
            label: VectorLabelStyle {
                column: Some("  parcel_no  ".to_owned()),
                font_size_pt: 4.0,
                max_camera_height_m: Some(250_000.0),
            },
        },
    });
    session.open_vectors.push(SavedVectorEntry::File {
        path: PathBuf::from("/tmp/yield.shp"),
        layer_name: None,
        visible: true,
        opacity: 1.0,
        outline_only: false,
        style: VectorStyle {
            fill_mode: VectorFillMode::Graduated {
                column: "ndvi_mean".to_owned(),
                colormap: ColormapId::RdYlGn,
                invert_colormap: true,
                min_override: Some(0.9),
                max_override: Some(0.1),
                nodata_rgb: [100, 100, 100],
            },
            ..VectorStyle::default()
        },
    });

    session.save(&paths).expect("save vector styles");
    let raw = std::fs::read_to_string(paths.session_path()).expect("read raw json");
    assert!(raw.contains(r#""mode": "categorized""#));
    assert!(raw.contains(r#""mode": "graduated""#));
    assert!(raw.contains(r#""parcel_no""#));

    let loaded = AppSession::load_or_default(&paths);
    assert_eq!(loaded.open_vectors.len(), 3);
    match &loaded.open_vectors[0] {
        SavedVectorEntry::File { style, .. } => assert!(style.is_default()),
        other => panic!("expected File, got {other:?}"),
    }

    let SavedVectorEntry::File { style: cat, .. } = &loaded.open_vectors[1] else {
        panic!("expected File");
    };
    assert_eq!(cat.fill_alpha, 1.0);
    assert_eq!(cat.stroke_width_px, 8.0);
    assert_eq!(cat.label.column.as_deref(), Some("parcel_no"));
    assert_eq!(cat.label.font_size_pt, 9.0);
    match &cat.fill_mode {
        VectorFillMode::Categorized { column, rules, .. } => {
            assert_eq!(column, "zoning");
            assert_eq!(rules.len(), 1);
            assert_eq!(rules[0].rgb, [80, 190, 90]);
        }
        other => panic!("expected Categorized, got {other:?}"),
    }

    let SavedVectorEntry::File { style: grad, .. } = &loaded.open_vectors[2] else {
        panic!("expected File");
    };
    match &grad.fill_mode {
        VectorFillMode::Graduated {
            column,
            colormap,
            invert_colormap,
            min_override,
            max_override,
            ..
        } => {
            assert_eq!(column, "ndvi_mean");
            assert_eq!(*colormap, ColormapId::RdYlGn);
            assert!(*invert_colormap);
            assert_eq!(*min_override, Some(0.1));
            assert_eq!(*max_override, Some(0.9));
        }
        other => panic!("expected Graduated, got {other:?}"),
    }
}

#[test]
fn v1_remote_cog_local_lens_and_inactive_role_overrides_round_trip() {
    use veldmap_core::tile::BandKey;

    use crate::layers::{
        LocalBandRoleOverride, LocalLensSpec, SavedLocalRasterEntry, SavedRemoteAssetRef,
        SavedRemoteCogEntry, StacCogAuthMode,
    };

    let dir = TestTempDir::new("v1-remote-cog-local-lens");
    let paths = StoragePaths::with_root(dir.path());
    let mut session = AppSession::default();

    session
        .open_layers
        .push(SavedLayerEntry::RemoteCog(SavedRemoteCogEntry {
            id: None,
            remote: SavedRemoteAssetRef {
                url: "https://example.org/drone_ms.tif".to_owned(),
                auth_mode: Some(StacCogAuthMode::None),
                external_bands: Vec::new(),
                stac_item_href: None,
                asset_key: None,
            },
            title: "Remote Multispectral COG".to_owned(),
            visible: true,
            opacity: 0.9,
            style: None,
            local_lens: Some(Box::new(LocalLensSpec {
                recipe_id: "ndvi".to_owned(),
                role_overrides: vec![LocalBandRoleOverride {
                    role: "nir".to_owned(),
                    band: BandKey::Index(3),
                    band_name: None,
                }],
                style: None,
            })),
        }));

    session
        .open_layers
        .push(SavedLayerEntry::LocalRaster(SavedLocalRasterEntry {
            id: None,
            path: PathBuf::from("/tmp/generic_4band.tif"),
            visible: true,
            opacity: 1.0,
            crs_override: None,
            style: None,
            local_lens: Some(Box::new(LocalLensSpec {
                recipe_id: String::new(),
                role_overrides: vec![
                    LocalBandRoleOverride {
                        role: "red".to_owned(),
                        band: BandKey::Index(0),
                        band_name: None,
                    },
                    LocalBandRoleOverride {
                        role: "nir".to_owned(),
                        band: BandKey::Index(3),
                        band_name: None,
                    },
                ],
                style: None,
            })),
        }));

    session
        .save(&paths)
        .expect("save remote lens + role overrides");
    let loaded = AppSession::load_or_default(&paths);
    assert_eq!(loaded.open_layers.len(), 2);

    match &loaded.open_layers[0] {
        SavedLayerEntry::RemoteCog(e) => {
            let lens = e
                .local_lens
                .as_deref()
                .expect("RemoteCog local_lens must round-trip");
            assert_eq!(lens.recipe_id, "ndvi");
            assert_eq!(lens.role_overrides.len(), 1);
            assert_eq!(lens.role_overrides[0].role, "nir");
            assert_eq!(lens.role_overrides[0].band, BandKey::Index(3));
        }
        other => panic!("expected RemoteCog, got {other:?}"),
    }

    match &loaded.open_layers[1] {
        SavedLayerEntry::LocalRaster(e) => {
            let retained = e
                .local_lens
                .as_deref()
                .expect("inactive role_overrides must survive raw-band revert");
            assert!(retained.recipe_id.is_empty());
            assert_eq!(retained.role_overrides.len(), 2);
            assert_eq!(retained.role_overrides[0].role, "red");
            assert_eq!(retained.role_overrides[1].role, "nir");
        }
        other => panic!("expected LocalRaster, got {other:?}"),
    }
}

#[test]
fn id_only_swipe_round_trips_and_clears_when_referenced_layer_dropped() {
    let dir = TestTempDir::new("stable-layer-ids-swipe");
    let paths = StoragePaths::with_root(dir.path());
    std::fs::create_dir_all(paths.session_path().parent().expect("parent")).expect("mkdir");

    let mut session = AppSession::default();
    let mut e0 = SavedLayerEntry::new(PathBuf::from("/tmp/first.tif"), true, 1.0, None);
    e0.set_id(Some("custom-base".to_owned()));
    let e1 = SavedLayerEntry::new(PathBuf::from("/tmp/second.tif"), true, 1.0, None);
    let mut e2 = SavedLayerEntry::new(PathBuf::from("/tmp/third.tif"), true, 1.0, None);
    e2.set_id(Some("custom-base".to_owned())); // collision must be deduplicated
    session.workspace.open_layers = vec![e0, e1, e2];
    assign_stable_layer_ids(&mut session.workspace.open_layers);
    assert_eq!(session.open_layers[0].id(), Some("custom-base"));
    assert_eq!(session.open_layers[1].id(), Some("layer-1"));
    assert_eq!(session.open_layers[2].id(), Some("layer-2"));

    session.workspace.swipe = Some(SavedSwipeState::between_layers(
        0.42,
        Some("custom-base".to_owned()),
        Some("layer-2".to_owned()),
    ));
    session.save(&paths).expect("save session with stable ids");
    let raw = std::fs::read_to_string(paths.session_path()).expect("read raw");
    assert!(
        !raw.contains("_layer_index"),
        "ID-only swipe must never serialize *_layer_index: {raw}"
    );
    let reloaded = AppSession::load_or_default(&paths);
    assert_eq!(reloaded.swipe, session.swipe);

    // If a referenced layer is dropped during sanitize (empty path), swipe clears cleanly.
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [
            { "kind": "local_raster", "id": "dropped", "path": "" },
            { "kind": "local_raster", "id": "survivor", "path": "/tmp/survivor.tif" }
          ],
          "swipe": {
            "active": true,
            "split_t": 0.5,
            "mode": "intra_layer_epochs",
            "target_layer_id": "dropped"
          }
        }"#,
    )
    .expect("write missing explicit-id swipe");
    let missing = AppSession::load_or_default(&paths);
    assert_eq!(missing.open_layers.len(), 1);
    assert_eq!(missing.swipe, None);
}

#[test]
fn assign_stable_layer_ids_two_pass_preserves_later_explicit_ids_and_deduplicates() {
    let e0 = SavedLayerEntry::new(PathBuf::from("/tmp/unassigned.tif"), true, 1.0, None);
    let mut e1 = SavedLayerEntry::new(PathBuf::from("/tmp/explicit.tif"), true, 1.0, None);
    e1.set_id(Some("  layer-1  ".to_owned()));
    let mut layers = vec![e0, e1];

    assign_stable_layer_ids(&mut layers);
    assert_eq!(layers[0].id(), Some("layer-2"));
    assert_eq!(layers[1].id(), Some("layer-1"));

    let mut d0 = SavedLayerEntry::new(PathBuf::from("/tmp/dup0.tif"), true, 1.0, None);
    d0.set_id(Some("layer-1".to_owned()));
    let mut d1 = SavedLayerEntry::new(PathBuf::from("/tmp/dup1.tif"), true, 1.0, None);
    d1.set_id(Some(" layer-1 ".to_owned()));
    let mut dup_layers = vec![d0, d1];

    assign_stable_layer_ids(&mut dup_layers);
    assert_eq!(dup_layers[0].id(), Some("layer-1"));
    assert_eq!(dup_layers[1].id(), Some("layer-2"));
}
