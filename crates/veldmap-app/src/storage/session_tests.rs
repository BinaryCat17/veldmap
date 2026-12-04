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
    session.open_vectors.push(SavedVectorEntry {
        path: PathBuf::from("/tmp/parcels.geojson"),
        visible: true,
        opacity: 0.9,
        outline_only: true,
        ..SavedVectorEntry::default()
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
    // Verify on-disk JSON preserves the exact flat wire format for every
    // `CrsOverride` variant and `CameraBookmark`.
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
            "visible": true,
            "opacity": 1.0,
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
fn session_layer_style_round_trips_and_tolerates_unknown_future_variants() {
    use crate::colormap::{CategoricalPaletteId, ColormapId};
    use crate::layers::{LayerStyleSpec, ReliefStyleSpec, StretchPreset, TrackKind};
    use crate::terrain::{ReliefBlendMode, ReliefMode};

    let tmp = TestTempDir::new("veldmap-session-style");
    let paths = StoragePaths::with_root(tmp.path());

    let mut session = AppSession::default();
    let style = LayerStyleSpec {
        band_index: Some(2),
        band_name: None,
        track: Some(TrackKind::Scientific),
        stretch_preset: Some(StretchPreset::Log10Db),
        stretch_min: Some(-25.0),
        stretch_max: Some(-2.0),
        custom_stretch_range: true,
        colormap: Some(ColormapId::Inferno),
        invert_colormap: true,
        categorical_palette: Some(CategoricalPaletteId::Sentinel2Scl),
        relief: None,
        nodata_override: veldmap_core::tile::NodataOverride::Value(-9999.0),
    };
    let relief_style = LayerStyleSpec {
        band_index: Some(0),
        track: Some(TrackKind::Relief),
        relief: Some(ReliefStyleSpec {
            mode: Some(ReliefMode::Hillshade),
            blend_mode: Some(ReliefBlendMode::Multiply),
            sun_azimuth_deg: Some(225.0),
            sun_altitude_deg: Some(30.0),
            z_factor: Some(2.5),
            slope_max_deg: Some(60.0),
            colormap: Some(ColormapId::Terrain),
            invert_colormap: true,
        }),
        ..LayerStyleSpec::default()
    };
    session.open_layers.push(SavedLayerEntry::with_style(
        PathBuf::from("/tmp/sar.tif"),
        true,
        0.85,
        None,
        Some(&style),
    ));
    session.open_layers.push(SavedLayerEntry::with_style(
        PathBuf::from("/tmp/dem.tif"),
        true,
        0.75,
        None,
        Some(&relief_style),
    ));
    session.save(&paths).expect("save session");
    let loaded = AppSession::load_or_default(&paths);
    assert_eq!(loaded.open_layers.len(), 2);
    assert_eq!(loaded.open_layers[0].style(), Some(style));
    assert_eq!(loaded.open_layers[1].style(), Some(relief_style));

    // Unknown future enum variants must fall back to None instead of corrupting the whole session.
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [{
            "kind": "local_raster",
            "path": "/tmp/future.tif",
            "visible": true,
            "opacity": 0.9,
            "style": {
              "band_index": 0,
              "track": "scientific",
              "stretch_preset": "future_histogram_eq",
              "colormap": "future_cividis",
              "categorical_palette": "future_modis_qa",
              "relief": {
                "mode": "future_multidirectional",
                "blend_mode": "future_soft_light",
                "colormap": "future_hypsometric",
                "sun_azimuth_deg": 999.0,
                "sun_altitude_deg": -20.0,
                "z_factor": -5.0,
                "slope_max_deg": 500.0
              }
            }
          }]
        }"#,
    )
    .expect("write future session");
    let fwd = AppSession::load_or_default(&paths);
    assert_eq!(
        fwd.open_layers.len(),
        1,
        "session must NOT be wiped to .corrupt"
    );
    let st = fwd.open_layers[0].style().expect("style present");
    assert_eq!(st.track, Some(TrackKind::Scientific));
    assert_eq!(st.stretch_preset, None);
    assert_eq!(st.colormap, None);
    assert_eq!(st.categorical_palette, None);
    let rel = st.relief.expect("relief present");
    assert_eq!(rel.mode, None);
    assert_eq!(rel.blend_mode, None);
    assert_eq!(rel.colormap, None);
    assert_eq!(rel.sun_azimuth_deg, Some(360.0));
    assert_eq!(rel.sun_altitude_deg, Some(0.0));
    assert_eq!(rel.z_factor, Some(crate::terrain::MIN_Z_FACTOR));
    assert_eq!(rel.slope_max_deg, Some(crate::terrain::MAX_SLOPE_MAX_DEG));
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
fn flattened_remote_asset_serde_tolerates_omitted_fields_and_unknown_auth_mode() {
    let tmp = TestTempDir::new("veldmap-remote-flatten");
    let paths = StoragePaths::with_root(tmp.path());
    std::fs::create_dir_all(paths.session_path().parent().expect("parent")).expect("mkdir");
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [
            {
              "kind": "remote_cog",
              "url": "https://cdn.example/s2.tif?sig=drop",
              "title": "Minimal Remote",
              "auth_mode": "future_oauth2"
            },
            {
              "kind": "band_math",
              "title": "Remote NDVI",
              "bands": [
                {
                  "source": "remote",
                  "label": "B08",
                  "url": "https://cdn.example/b08.tif",
                  "auth_mode": "direct_custom"
                },
                {
                  "source": "remote",
                  "label": "B04",
                  "url": "https://cdn.example/b04.tif"
                }
              ],
              "style": {
                "recipe_id": "ndvi",
                "mode": { "kind": "scalar", "expr": "(b0 - b1) / (b0 + b1)" }
              }
            },
            {
              "kind": "timeline",
              "title": "Remote Stack",
              "epochs": [
                {
                  "label": "2024-06-01",
                  "date_label": "2024-06-01",
                  "source": {
                    "source": "remote_single",
                    "url": "https://cdn.example/2024-06-01.tif",
                    "auth_mode": "from_search_result"
                  }
                }
              ]
            }
          ]
        }"#,
    )
    .expect("write session");

    let loaded = AppSession::load_or_default(&paths);
    assert_eq!(loaded.open_layers.len(), 3);
    match &loaded.open_layers[0] {
        SavedLayerEntry::RemoteCog(e) => {
            assert_eq!(e.url(), "https://cdn.example/s2.tif");
            assert_eq!(e.auth_mode(), crate::layers::StacCogAuthMode::None);
            assert!(e.remote.external_band_metas().is_empty());
        }
        other => panic!("expected RemoteCog, got {other:?}"),
    }
    match &loaded.open_layers[1] {
        SavedLayerEntry::BandMath(e) => {
            assert_eq!(e.bands.len(), 2);
            match &e.bands[0] {
                SavedBandAssetSource::Remote { remote, .. } => {
                    assert_eq!(remote.url(), "https://cdn.example/b08.tif");
                    assert_eq!(
                        remote.auth_mode(),
                        crate::layers::StacCogAuthMode::DirectCustom
                    );
                }
                other => panic!("expected Remote band, got {other:?}"),
            }
        }
        other => panic!("expected BandMath, got {other:?}"),
    }
    match &loaded.open_layers[2] {
        SavedLayerEntry::Timeline(tl) => match &tl.epochs[0].source {
            SavedTimelineEpochSource::RemoteSingle { remote, .. } => {
                assert_eq!(remote.url(), "https://cdn.example/2024-06-01.tif");
                assert_eq!(
                    remote.auth_mode(),
                    crate::layers::StacCogAuthMode::FromSearchResult
                );
            }
            other => panic!("expected RemoteSingle, got {other:?}"),
        },
        other => panic!("expected Timeline, got {other:?}"),
    }
}

#[test]
fn nodata_override_and_per_channel_rgb_stretch_round_trip() {
    use veldmap_core::domain::QaMaskSchema;
    use veldmap_core::tile::{BandKey, NodataOverride};

    use crate::band_math::BandMathMode;
    use crate::colormap::ColormapId;
    use crate::layers::{
        BandKeyWire, BandMathStyleSpec, LayerStyleSpec, SavedBandAssetSource, SavedBandMathEntry,
    };
    use crate::storage::project::ProjectFile;

    let tmp = TestTempDir::new("veldmap-5b2c-persist");
    let proj_path = tmp.path().join("slice_5b2c.veldmap.json");
    let src_tif = tmp.path().join("scene.tif");

    let bm_spec = BandMathStyleSpec {
        recipe_id: Some("true_color".to_owned()),
        mode: BandMathMode::Rgb,
        recipe_label: "True Color".to_owned(),
        output_unit: None,
        requires_vertical_metres: false,
        colormap: ColormapId::Viridis,
        invert_colormap: false,
        stretch_min: 0.0,
        stretch_max: 1.0,
        default_scalar_range: (0.0, 1.0),
        rgb_min: [0.02, 0.05, 0.08],
        rgb_max: [0.35, 0.42, 0.50],
        default_rgb_range: ([0.0; 3], [0.35; 3]),
        rgb_gamma: 1.0,
        qa_schema: QaMaskSchema::sentinel2_scl(),
        qa_mask_enabled: false,
        qa_mask_bits: 0,
        qa_dilation_px: 1,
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
    let restored = &bm.style;
    assert_eq!(restored.rgb_min, [0.02, 0.05, 0.08]);
    assert_eq!(restored.rgb_max, [0.35, 0.42, 0.50]);

    // Forward-compatibility: an unknown future `nodata_override.mode` inside
    // session/project JSON degrades cleanly to `NodataOverride::Source` rather
    // than failing deserialization or backing up the file as `.corrupt`.
    let future_json = r#"{
        "version": 1,
        "open_layers": [
            {
                "kind": "local_raster",
                "path": "sample.tif",
                "visible": true,
                "opacity": 1.0,
                "style": {
                    "nodata_override": { "mode": "future_range", "lo": 0.0, "hi": 10.0 }
                }
            }
        ]
    }"#;
    let future_path = tmp.path().join("future_nodata.veldmap.json");
    std::fs::write(&future_path, future_json).expect("write future json");
    let parsed_future = ProjectFile::load_from(&future_path).expect("forward-compatible load");
    let SavedLayerEntry::LocalRaster(lr_future) = &parsed_future.open_layers[0] else {
        panic!("expected LocalRaster");
    };
    assert_eq!(
        lr_future.style.as_ref().expect("style").nodata_override,
        NodataOverride::Source
    );
}

#[test]
fn dem_mosaic_entry_persists_tagged_kind_sanitizes_custom_url_and_handles_unknown_preset() {
    use crate::layers::{DemMosaicPreset, ReliefStyleSpec, SavedDemMosaicEntry};
    use crate::storage::project::ProjectFile;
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
        },
        terrain_drape: true,
    });

    let mut session = AppSession::default();
    session.open_layers.push(entry.clone());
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

    // Forward-compatibility: unknown future preset degrades cleanly to CopDemGlo30.
    let proj_path = tmp.path().join("future_mosaic.veldmap.json");
    std::fs::write(
        &proj_path,
        r#"{
            "version": 1,
            "open_layers": [{
                "kind": "dem_mosaic",
                "preset": "future_fabdem_10m",
                "title": "   ",
                "visible": true,
                "opacity": 2.5
            }]
        }"#,
    )
    .expect("write future project");
    let loaded_proj = ProjectFile::load_from(&proj_path).expect("load future project");
    let SavedLayerEntry::DemMosaic(dm_fut) = &loaded_proj.open_layers[0] else {
        panic!("expected DemMosaic");
    };
    assert_eq!(dm_fut.preset(), DemMosaicPreset::CopDemGlo30);
    assert_eq!(dm_fut.title, DemMosaicPreset::CopDemGlo30.default_title());
    assert!((dm_fut.opacity - 1.0).abs() < 1e-6);
}

#[test]
fn named_band_style_persists_raw_variable_name_in_json_and_resolves_stream_spec() {
    use veldmap_core::tile::{BandKey, PixelFormat};
    use veldmap_raster::{BandInfo, RasterDescription, SampleType, stream_spec_for_band};

    use crate::layers::{LayerStyleSpec, TrackKind};

    let tmp = TestTempDir::new("veldmap-session-named-band");
    let paths = StoragePaths::with_root(tmp.path());

    let named_style = LayerStyleSpec {
        band_index: None,
        band_name: Some("  surface_reflectance_b08  ".to_owned()),
        track: Some(TrackKind::Scientific),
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
    use veldmap_core::domain::QaMaskSchema;
    use veldmap_core::expr::{BandExpr, DiffSign};
    use veldmap_core::tile::BandKey;
    use veldmap_storage::wire::SceneClockWire;

    use crate::band_math::BandMathMode;
    use crate::colormap::ColormapId;
    use crate::layers::{
        BandKeyWire, BandMathStyleSpec, CatalogMosaicCompareMode, CatalogMosaicLens,
        DemMosaicPreset, SavedBandAssetSource, SavedBandMathEntry, SavedCatalogMosaicEntry,
        SavedDiffStyle,
    };
    use crate::storage::project::ProjectFile;

    let tmp = TestTempDir::new("veldmap-v1-workspace");
    let paths = StoragePaths::with_root(tmp.path());
    let session_path = paths.session_path();
    std::fs::create_dir_all(session_path.parent().expect("parent")).expect("mkdir");

    // 1. Missing version, version == 0, and structurally corrupt v1 payloads
    //    must all trigger `.corrupt` backup on `AppSession::load_or_default`
    //    and return a crisp error on `ProjectFile::load_from`.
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

    // Future major schema version (> 1) must be rejected cleanly:
    // - session.json is NOT renamed to `.corrupt` and reports `unsupported_future_version`
    // - `.veldmap.json` project returns `Err(StorageError::UnsupportedSchemaVersion)`
    let _ = std::fs::remove_file(&backup);
    let fwd_json = r#"{ "version": 99, "open_layers": [] }"#;
    std::fs::write(&session_path, fwd_json).expect("write v99 session");
    let fwd_loaded = AppSession::load_or_default_checked(&paths);
    assert!(
        !backup.exists(),
        "version 99 session must not trigger .corrupt"
    );
    assert!(
        session_path.exists(),
        "version 99 session must stay on disk"
    );
    assert_eq!(fwd_loaded.unsupported_future_version, Some(99));
    assert_eq!(fwd_loaded.value.version, WORKSPACE_SCHEMA_VERSION);
    let fwd_proj_path = tmp.path().join("fwd_v99.veldmap.json");
    std::fs::write(&fwd_proj_path, fwd_json).expect("write v99 project");
    let proj_err = ProjectFile::load_from(&fwd_proj_path)
        .expect_err("v99 project must be rejected instead of silently downgraded");
    assert!(
        matches!(
            proj_err,
            StorageError::UnsupportedSchemaVersion {
                found: 99,
                max_supported: 1
            }
        ),
        "unexpected error: {proj_err:?}"
    );

    // 2. Unified v1 WorkspaceSnapshot round-trip: SceneClock + CatalogMosaic + CHM (Local DSM + DemMosaic)
    //    + Landsat QA_PIXEL + BandKey::Named string persistence (never numeric FNV-1a hash in JSON).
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
            mode: BandMathMode::scalar(BandExpr::difference(0, 1), DiffSign::PostMinusPre),
            recipe_label: "CHM".to_owned(),
            output_unit: Some("m".to_owned()),
            requires_vertical_metres: true,
            colormap: ColormapId::Viridis,
            invert_colormap: false,
            stretch_min: 0.0,
            stretch_max: 45.0,
            default_scalar_range: (0.0, 45.0),
            rgb_min: [0.0; 3],
            rgb_max: [1.0; 3],
            default_rgb_range: ([0.0; 3], [1.0; 3]),
            rgb_gamma: 1.0,
            qa_schema: QaMaskSchema::landsat_qa_pixel(),
            qa_mask_enabled: false,
            qa_mask_bits: 0,
            qa_dilation_px: 1,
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
        style: Some(BandMathStyleSpec {
            recipe_id: Some("evi".to_owned()),
            mode: BandMathMode::scalar(
                BandExpr::parse("2.5 * (b0 - b1) / (b0 + 6.0 * b1 - 7.5 * b2 + 1.0)").expect("evi"),
                DiffSign::PostMinusPre,
            ),
            recipe_label: "EVI".to_owned(),
            output_unit: None,
            requires_vertical_metres: false,
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
            stretch_min: -0.2,
            stretch_max: 0.9,
            default_scalar_range: (-0.2, 0.9),
            rgb_min: [0.0; 3],
            rgb_max: [0.35; 3],
            default_rgb_range: ([0.0; 3], [0.35; 3]),
            rgb_gamma: 1.0,
            qa_schema: QaMaskSchema::sentinel2_scl(),
            qa_mask_enabled: true,
            qa_mask_bits: QaMaskSchema::sentinel2_scl().default_masked_bits(),
            qa_dilation_px: 1,
        }),
        qa_snow_user_overridden: None,
        diff: SavedDiffStyle {
            diff_colormap: Some(ColormapId::RdBu),
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
        },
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

    let loaded_proj = ProjectFile::load_from(&proj_path).expect("load v1 project");
    assert_eq!(loaded_proj.open_layers.len(), 2);
    let restored_clock = SceneClock::from(loaded_proj.scene_clock.as_ref().expect("scene_clock"));
    assert_eq!(restored_clock.active_date(), clock.active_date());
    assert_eq!(restored_clock.mode(), clock.mode());
    assert_eq!(restored_clock.comparison(), clock.comparison());
    assert!(
        !restored_clock.auto_stream_paused(),
        "restored SceneClock must always start unpaused"
    );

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
    assert!(chm_spec.requires_vertical_metres);
    assert_eq!(chm_spec.output_unit.as_deref(), Some("m"));
    assert_eq!(chm_spec.qa_schema.id(), "landsat_qa_pixel");

    let SavedLayerEntry::CatalogMosaic(loaded_cm) = &loaded_proj.open_layers[1] else {
        panic!("expected CatalogMosaic");
    };
    assert_eq!(loaded_cm.lens(), CatalogMosaicLens::analytical("evi"));
    assert_eq!(loaded_cm.compare(), CatalogMosaicCompareMode::ScalarDiff);
    assert_eq!(loaded_cm.max_cloud_cover, 30.0);
}

#[test]
fn v1_vector_style_persistence_roundtrips_sanitizes_and_falls_back_on_unknown_mode() {
    use crate::colormap::ColormapId;
    use crate::vectors::{VectorCategoryRule, VectorFillMode, VectorLabelStyle, VectorStyle};

    let tmp = TestTempDir::new("session-vector-styles");
    let paths = StoragePaths::with_root(tmp.path());

    let mut session = AppSession::default();
    // Default unstyled vector omits `"style"` in JSON.
    session.open_vectors.push(SavedVectorEntry {
        path: PathBuf::from("/tmp/plain.geojson"),
        ..SavedVectorEntry::default()
    });
    // Categorized + labeled .gpkg vector.
    session.open_vectors.push(SavedVectorEntry {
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
            fill_alpha: 2.5, // clamped to 1.0
            line_rgb: Some([255, 220, 40]),
            stroke_width_px: 40.0, // clamped to 8.0
            label: VectorLabelStyle {
                column: Some("  parcel_no  ".to_owned()),
                font_size_pt: 4.0, // clamped to 9.0
                max_camera_height_m: Some(250_000.0),
            },
        },
    });
    // Graduated choropleth .shp vector with swapped min/max override.
    session.open_vectors.push(SavedVectorEntry {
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
                max_override: Some(0.1), // swapped to (0.1, 0.9)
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
    assert!(loaded.open_vectors[0].style.is_default());

    let cat = &loaded.open_vectors[1].style;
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

    match &loaded.open_vectors[2].style.fill_mode {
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

    // Forward-compat: unknown future fill_mode tag falls back lossily to Uniform.
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_vectors": [{
            "path": "/tmp/future.gpkg",
            "style": {
              "fill_mode": { "mode": "future_bivariate_v9", "x": "a", "y": "b" },
              "stroke_width_px": 2.5
            }
          }]
        }"#,
    )
    .expect("write forward-compat json");
    let fwd = AppSession::load_or_default(&paths);
    assert_eq!(fwd.open_vectors.len(), 1);
    assert_eq!(fwd.open_vectors[0].style.fill_mode, VectorFillMode::Uniform);
    assert_eq!(fwd.open_vectors[0].style.stroke_width_px, 2.5);
}

#[test]
fn v1_forward_compat_skips_unknown_layer_kind_remaps_swipe_and_rejects_corruption() {
    let dir = TestTempDir::new("v1-fwd-compat-layers-swipe");
    let paths = StoragePaths::with_root(dir.path());
    std::fs::create_dir_all(paths.session_path().parent().expect("parent")).expect("mkdir");

    // 1. Unknown future layer "kind" at index 0 skips cleanly while IntraLayerEpochs
    //    swipe pointing at index 2 remaps deterministically to index 1.
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [
            { "kind": "future_eopf_zarr_v4", "url": "https://example.org/cube.zarr" },
            { "kind": "local_raster", "path": "/tmp/a.tif", "visible": true, "opacity": 1.0 },
            {
              "kind": "catalog_mosaic",
              "title": "S2 Live",
              "sensor_profile_id": "  sentinel-2-l2a  ",
              "lens": { "kind": "analytical", "recipe_id": "ndvi" }
            }
          ],
          "swipe": {
            "active": true,
            "split_t": 0.45,
            "mode": "intra_layer_epochs",
            "target_layer_index": 2,
            "swapped": true
          }
        }"#,
    )
    .expect("write v99 forward-compat session");

    let loaded = AppSession::load_or_default(&paths);
    assert_eq!(loaded.open_layers.len(), 2);
    assert_eq!(
        loaded.swipe,
        Some(SavedSwipeState::intra_layer_epochs(0.45, 1, true))
    );
    match &loaded.open_layers[1] {
        SavedLayerEntry::CatalogMosaic(cm) => {
            assert_eq!(cm.sensor_profile_id.as_deref(), Some("sentinel-2-l2a"));
        }
        other => panic!("expected CatalogMosaic at remapped index 1, got {other:?}"),
    }

    // 2. If swipe references the skipped future layer (index 0), swipe is cleared cleanly.
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [
            { "kind": "future_eopf_zarr_v4", "url": "https://example.org/cube.zarr" },
            { "kind": "local_raster", "path": "/tmp/a.tif" }
          ],
          "swipe": {
            "active": true,
            "split_t": 0.5,
            "mode": "intra_layer_epochs",
            "target_layer_index": 0
          }
        }"#,
    )
    .expect("write skipped-target swipe json");
    let skipped_swipe = AppSession::load_or_default(&paths);
    assert_eq!(skipped_swipe.open_layers.len(), 1);
    assert_eq!(skipped_swipe.swipe, None);

    // 3. BetweenLayers swipe remaps surviving indices across both lossy deserialize
    //    and WorkspaceSnapshot::normalize() when invalid entries are dropped.
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [
            { "kind": "local_raster", "path": "" },
            { "kind": "future_netcdf_v4", "path": "/tmp/s5p.nc" },
            { "kind": "local_raster", "path": "/tmp/left.tif" },
            { "kind": "local_raster", "path": "/tmp/right.tif" }
          ],
          "swipe": {
            "active": true,
            "split_t": 0.6,
            "mode": "between_layers",
            "left_layer_index": 2,
            "right_layer_index": 3
          }
        }"#,
    )
    .expect("write between-layers remap json");
    let remapped_between = AppSession::load_or_default(&paths);
    assert_eq!(remapped_between.open_layers.len(), 2);
    assert_eq!(
        remapped_between.swipe,
        Some(SavedSwipeState::between_layers(0.6, Some(0), Some(1)))
    );

    // 4. Structural corruption (non-object array item OR malformed known kind)
    //    must NOT be silently skipped; triggers `.corrupt` backup recovery.
    let corrupt_dir = TestTempDir::new("v1-open-layers-corrupt");
    let corrupt_paths = StoragePaths::with_root(corrupt_dir.path());
    std::fs::create_dir_all(corrupt_paths.session_path().parent().expect("parent")).expect("mkdir");
    std::fs::write(
        corrupt_paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [
            { "kind": "local_raster", "path": "/tmp/a.tif", "visible": "not-a-bool" }
          ]
        }"#,
    )
    .expect("write corrupt local_raster json");
    let recovered = AppSession::load_or_default(&corrupt_paths);
    assert!(recovered.open_layers.is_empty());
    assert!(
        corrupt_paths
            .session_path()
            .with_extension("json.corrupt")
            .exists()
    );
}

#[test]
fn v1_forward_compat_lossy_band_math_crs_override_and_graduated_colormap() {
    use crate::colormap::ColormapId;
    use crate::vectors::VectorFillMode;

    let dir = TestTempDir::new("v1-fwd-compat-fields");
    let paths = StoragePaths::with_root(dir.path());
    std::fs::create_dir_all(paths.session_path().parent().expect("parent")).expect("mkdir");

    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [
            {
              "kind": "local_raster",
              "path": "/tmp/a.tif",
              "crs_override": { "kind": "future_proj_v9", "payload": 42 }
            },
            {
              "kind": "band_math",
              "title": "Future Mode",
              "bands": [
                {
                  "source": "local",
                  "label": "B0",
                  "path": "/tmp/b0.tif",
                  "crs_override": { "kind": "future_crs_v9" }
                },
                {
                  "source": "local",
                  "label": "B1",
                  "path": "/tmp/b1.tif"
                }
              ],
              "style": {
                "mode": {
                  "kind": "scalar",
                  "expr": "(b0 - b1) / (b0 + b1)",
                  "diff_sign": "future_symmetric_diff"
                }
              }
            },
            {
              "kind": "band_math",
              "title": "Unknown Mode Variant",
              "bands": [
                { "source": "local", "label": "B0", "path": "/tmp/b0.tif" },
                { "source": "local", "label": "B1", "path": "/tmp/b1.tif" }
              ],
              "style": {
                "mode": { "kind": "future_pca_mode_v9", "components": 3 }
              }
            },
            {
              "kind": "timeline",
              "title": "Local TL",
              "epochs": [
                {
                  "label": "2025-01-01",
                  "date_label": "2025-01-01",
                  "source": {
                    "source": "local_single",
                    "path": "/tmp/ep0.tif",
                    "crs_override": { "kind": "future_grid_crs" }
                  }
                }
              ]
            }
          ],
          "open_vectors": [
            {
              "path": "/tmp/parcels.gpkg",
              "layer_name": "  cadastre_main  ",
              "style": {
                "fill_mode": {
                  "mode": "graduated",
                  "column": "score",
                  "colormap": "future_perceptual_ramp_v9"
                }
              }
            }
          ]
        }"#,
    )
    .expect("write lossy fields json");

    let loaded = AppSession::load_or_default(&paths);
    assert_eq!(loaded.open_layers.len(), 4);
    assert_eq!(loaded.open_layers[0].crs_override(), None);

    match &loaded.open_layers[1] {
        SavedLayerEntry::BandMath(bm) => {
            assert_eq!(bm.bands[0].local_crs_override(), None);
            assert_eq!(
                bm.style.mode.diff_sign(),
                veldmap_core::expr::DiffSign::PostMinusPre
            );
        }
        other => panic!("expected BandMath at index 1, got {other:?}"),
    }
    match &loaded.open_layers[2] {
        SavedLayerEntry::BandMath(bm) => {
            // Unknown future `mode` fell back to default 2-band scalar NDVI mode.
            assert_eq!(bm.style.mode.required_bands(), 2);
        }
        other => panic!("expected BandMath at index 2, got {other:?}"),
    }
    match &loaded.open_layers[3] {
        SavedLayerEntry::Timeline(tl) => {
            assert_eq!(tl.epochs[0].source.local_crs_override(), None);
        }
        other => panic!("expected Timeline at index 3, got {other:?}"),
    }

    assert_eq!(loaded.open_vectors.len(), 1);
    assert_eq!(
        loaded.open_vectors[0].layer_name.as_deref(),
        Some("cadastre_main")
    );
    match &loaded.open_vectors[0].style.fill_mode {
        VectorFillMode::Graduated { colormap, .. } => {
            assert_eq!(*colormap, ColormapId::Viridis);
        }
        other => panic!("expected Graduated with fallback Viridis, got {other:?}"),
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

    // 1. Remote COG with active reversible LocalLens.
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

    // 2. Local raster reverted to raw bands (`recipe_id == ""`) while retaining
    //    custom `▸ Raw Bands` role overrides.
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
fn stable_layer_ids_round_trip_and_resolve_swipe_across_reordering_and_drops() {
    let dir = TestTempDir::new("stable-layer-ids-swipe");
    let paths = StoragePaths::with_root(dir.path());
    std::fs::create_dir_all(paths.session_path().parent().expect("parent")).expect("mkdir");

    // 1. `assign_stable_layer_ids` assigns deterministic IDs ("layer-1", "layer-2", ...),
    //    preserves explicit unique IDs, deduplicates collisions, and syncs swipe IDs.
    let mut session = AppSession::default();
    let mut e0 = SavedLayerEntry::new(PathBuf::from("/tmp/first.tif"), true, 1.0, None);
    e0.set_id(Some("custom-base".to_owned()));
    let e1 = SavedLayerEntry::new(PathBuf::from("/tmp/second.tif"), true, 1.0, None);
    let mut e2 = SavedLayerEntry::new(PathBuf::from("/tmp/third.tif"), true, 1.0, None);
    e2.set_id(Some("custom-base".to_owned())); // collision must be deduplicated
    session.workspace.open_layers = vec![e0, e1, e2];
    session.workspace.swipe = Some(SavedSwipeState::between_layers(0.42, Some(0), Some(2)));
    assign_stable_layer_ids(
        &mut session.workspace.open_layers,
        session.workspace.swipe.as_mut(),
    );

    assert_eq!(session.open_layers[0].id(), Some("custom-base"));
    assert_eq!(session.open_layers[1].id(), Some("layer-1"));
    assert_eq!(session.open_layers[2].id(), Some("layer-2"));
    assert_eq!(
        session.swipe,
        Some(SavedSwipeState::between_layers_with_ids(
            0.42,
            Some(0),
            Some(2),
            Some("custom-base".to_owned()),
            Some("layer-2".to_owned()),
        ))
    );

    session.save(&paths).expect("save session with stable ids");
    let reloaded = AppSession::load_or_default(&paths);
    assert_eq!(reloaded.open_layers[0].id(), Some("custom-base"));
    assert_eq!(reloaded.open_layers[1].id(), Some("layer-1"));
    assert_eq!(reloaded.open_layers[2].id(), Some("layer-2"));
    assert_eq!(reloaded.swipe, session.swipe);

    // 2. Stable IDs take precedence over stale positional indices when layers are
    //    reordered AND a sibling layer is dropped/skipped!
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [
            { "kind": "future_v99_cube", "id": "layer-0" },
            { "kind": "local_raster", "id": "layer-right", "path": "/tmp/right.tif" },
            { "kind": "local_raster", "id": "layer-bad", "path": "" },
            { "kind": "local_raster", "id": "layer-left", "path": "/tmp/left.tif" }
          ],
          "swipe": {
            "active": true,
            "split_t": 0.65,
            "mode": "between_layers",
            "left_layer_id": "layer-left",
            "right_layer_id": "layer-right",
            "left_layer_index": 0,
            "right_layer_index": 3
          }
        }"#,
    )
    .expect("write reordered stable-id session");
    let reordered = AppSession::load_or_default(&paths);
    assert_eq!(reordered.open_layers.len(), 2);
    assert_eq!(reordered.open_layers[0].id(), Some("layer-right"));
    assert_eq!(reordered.open_layers[1].id(), Some("layer-left"));
    assert_eq!(
        reordered.swipe,
        Some(SavedSwipeState::between_layers_with_ids(
            0.65,
            Some(1),
            Some(0),
            Some("layer-left".to_owned()),
            Some("layer-right".to_owned()),
        ))
    );

    // 3. IntraLayerEpochs resolves purely from `target_layer_id` even when
    //    `target_layer_index` is omitted and earlier siblings are dropped.
    std::fs::write(
        paths.session_path(),
        r#"{
          "version": 1,
          "open_layers": [
            { "kind": "local_raster", "id": "dropped", "path": "" },
            { "kind": "local_raster", "id": "base", "path": "/tmp/base.tif" },
            {
              "kind": "catalog_mosaic",
              "id": "s2-live",
              "title": "S2 Live",
              "lens": { "kind": "analytical", "recipe_id": "ndvi" }
            }
          ],
          "swipe": {
            "active": true,
            "split_t": 0.35,
            "mode": "intra_layer_epochs",
            "target_layer_id": "s2-live",
            "swapped": true
          }
        }"#,
    )
    .expect("write intra-layer id-only swipe");
    let intra = AppSession::load_or_default(&paths);
    assert_eq!(intra.open_layers.len(), 2);
    assert_eq!(
        intra.swipe,
        Some(SavedSwipeState::intra_layer_epochs_with_id(
            0.35,
            1,
            Some("s2-live".to_owned()),
            true,
        ))
    );

    // 4. If an explicit `target_layer_id` is missing/dropped, swipe clears
    //    cleanly instead of falling back to a stale positional index!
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
            "target_layer_id": "dropped",
            "target_layer_index": 1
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
    // Unassigned entry ahead of an explicit "layer-1" must NOT steal "layer-1".
    let e0 = SavedLayerEntry::new(PathBuf::from("/tmp/unassigned.tif"), true, 1.0, None);
    let mut e1 = SavedLayerEntry::new(PathBuf::from("/tmp/explicit.tif"), true, 1.0, None);
    e1.set_id(Some("  layer-1  ".to_owned()));
    let mut layers = vec![e0, e1];
    let mut swipe = SavedSwipeState::between_layers(0.5, Some(0), Some(1));

    assign_stable_layer_ids(&mut layers, Some(&mut swipe));
    assert_eq!(layers[0].id(), Some("layer-2"));
    assert_eq!(layers[1].id(), Some("layer-1"));
    assert_eq!(swipe.left_layer_id.as_deref(), Some("layer-2"));
    assert_eq!(swipe.right_layer_id.as_deref(), Some("layer-1"));

    // Duplicate explicit IDs keep the first occurrence and allocate the next unused ID.
    let mut d0 = SavedLayerEntry::new(PathBuf::from("/tmp/dup0.tif"), true, 1.0, None);
    d0.set_id(Some("layer-1".to_owned()));
    let mut d1 = SavedLayerEntry::new(PathBuf::from("/tmp/dup1.tif"), true, 1.0, None);
    d1.set_id(Some(" layer-1 ".to_owned()));
    let mut dup_layers = vec![d0, d1];

    assign_stable_layer_ids(&mut dup_layers, None);
    assert_eq!(dup_layers[0].id(), Some("layer-1"));
    assert_eq!(dup_layers[1].id(), Some("layer-2"));
}
