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
            "path": "/tmp/legacy.tif",
            "visible": true,
            "opacity": 1.0,
            "crs_override": {
              "kind": "custom_tm",
              "name": "Legacy TM",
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
    .expect("write legacy session");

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
    let mut nan_layer = SavedLocalRasterEntry::default();
    nan_layer.path = PathBuf::from("/tmp/a.tif");
    nan_layer.opacity = f32::NAN;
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
        OverlayPersistEntry, StacCogAuthMode, TimelineCompareMode, TimelineEpochPersistEntry,
        TimelineEpochPersistSource,
    };
    use crate::storage::project::ProjectFile;

    let tmp = TestTempDir::new("veldmap-timeline-persist");
    let proj_path = tmp.path().join("study.veldmap.json");
    let local_tif = tmp.path().join("scenes").join("2024-06-01.tif");

    let entry = SavedLayerEntry::from_persist(OverlayPersistEntry::Timeline(Box::new(
        crate::layers::TimelinePersistEntry {
            title: "Study Timeline".to_owned(),
            visible: true,
            opacity: 0.9,
            epochs: vec![
                TimelineEpochPersistEntry {
                    label: "2024-06-01".to_owned(),
                    date_label: "2024-06-01".to_owned(),
                    sort_key: "0:2024-06-01".to_owned(),
                    cloud_cover: Some(4.5),
                    source: TimelineEpochPersistSource::LocalSingle {
                        path: local_tif.clone(),
                        crs_override: None,
                    },
                },
                TimelineEpochPersistEntry {
                    label: "2024-07-01".to_owned(),
                    date_label: "2024-07-01".to_owned(),
                    sort_key: "0:2024-07-01".to_owned(),
                    cloud_cover: Some(12.0),
                    source: TimelineEpochPersistSource::RemoteSingle {
                        remote: crate::layers::RemoteAssetPersistInfo {
                            canonical_url: "https://user:pw@cdn.example/b.tif?sig=secret_sas"
                                .to_owned(),
                            auth_mode: StacCogAuthMode::DirectCustom,
                            external_bands: Vec::new(),
                            stac_item_href: Some(
                                "https://stac.example/items/i1?api_key=leak".to_owned(),
                            ),
                            asset_key: Some("visual".to_owned()),
                        },
                        is_scl: false,
                    },
                },
            ],
            recipe_preset: None,
            band_math_style: None,
            single_style: None,
            active_idx: 1,
            compare: TimelineCompareMode::CrossFade {
                ref_idx: 0,
                blend_t: 0.4,
            },
            max_cloud_cover: Some(25.0),
            diff_colormap: ColormapId::RdBu,
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
        },
    )));

    let project = ProjectFile {
        open_layers: vec![entry],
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
          "version": 2,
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
                "preset": "ndvi",
                "formula": "normalized_diff"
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
    use veldmap_core::tile::NodataOverride;

    use crate::colormap::ColormapId;
    use crate::layers::{
        BandAssetPersistEntry, BandMathPreset, BandMathStyleSpec, LayerStyleSpec,
        OverlayPersistEntry,
    };
    use crate::storage::project::ProjectFile;

    let tmp = TestTempDir::new("veldmap-5b2c-persist");
    let proj_path = tmp.path().join("slice_5b2c.veldmap.json");
    let src_tif = tmp.path().join("scene.tif");

    let bm_spec = BandMathStyleSpec {
        preset: BandMathPreset::TrueColor,
        formula: crate::band_math::BandMathFormula::RgbComposite,
        recipe_label: "True Color".to_owned(),
        colormap: ColormapId::Viridis,
        invert_colormap: false,
        stretch_min: 0.0,
        stretch_max: 1.0,
        rgb_min: [0.02, 0.05, 0.08],
        rgb_max: [0.35, 0.42, 0.50],
        default_rgb_range: ([0.0; 3], [0.35; 3]),
        rgb_gamma: 1.0,
        scl_mask_enabled: false,
        scl_mask_bits: 0,
    };

    let project = ProjectFile {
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
            SavedLayerEntry::from_persist(OverlayPersistEntry::BandMath {
                title: "Per-channel RGB".to_owned(),
                visible: true,
                opacity: 1.0,
                bands: vec![
                    BandAssetPersistEntry::Local {
                        label: "R".to_owned(),
                        path: src_tif.clone(),
                        band_index: 0,
                        crs_override: None,
                    },
                    BandAssetPersistEntry::Local {
                        label: "G".to_owned(),
                        path: src_tif.clone(),
                        band_index: 1,
                        crs_override: None,
                    },
                    BandAssetPersistEntry::Local {
                        label: "B".to_owned(),
                        path: src_tif,
                        band_index: 2,
                        crs_override: None,
                    },
                ],
                scl: None,
                style: bm_spec,
            }),
        ],
        ..ProjectFile::default()
    };

    project.save_to(&proj_path).expect("save project");
    let loaded = ProjectFile::load_from(&proj_path).expect("load project");
    assert_eq!(loaded.open_layers.len(), 3);

    let SavedLayerEntry::LocalRaster(lr0) = &loaded.open_layers[0] else {
        panic!("expected LocalRaster");
    };
    assert_eq!(
        lr0.style().expect("style").nodata_override,
        NodataOverride::Value(-9999.0)
    );

    let SavedLayerEntry::LocalRaster(lr1) = &loaded.open_layers[1] else {
        panic!("expected LocalRaster");
    };
    assert_eq!(
        lr1.style().expect("style").nodata_override,
        NodataOverride::Disabled
    );

    let SavedLayerEntry::BandMath(bm) = &loaded.open_layers[2] else {
        panic!("expected BandMath");
    };
    let restored = bm.style();
    assert_eq!(restored.rgb_min, [0.02, 0.05, 0.08]);
    assert_eq!(restored.rgb_max, [0.35, 0.42, 0.50]);

    // Forward-compatibility: an unknown future `nodata_override.mode` inside
    // session/project JSON degrades cleanly to `NodataOverride::Source` rather
    // than failing deserialization or backing up the file as `.corrupt`.
    let future_json = r#"{
        "schema_version": 2,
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
        lr_future.style().expect("style").nodata_override,
        NodataOverride::Source
    );
}

#[test]
fn dem_mosaic_entry_persists_tagged_kind_sanitizes_custom_url_and_handles_unknown_preset() {
    use crate::layers::{
        DemMosaicPersistEntry, DemMosaicPreset, OverlayPersistEntry, ReliefStyleSpec,
    };
    use crate::storage::project::ProjectFile;
    use crate::terrain::{ReliefBlendMode, ReliefMode};

    let tmp = TestTempDir::new("veldmap-dem-mosaic-persist");
    let paths = StoragePaths::with_root(tmp.path());
    let entry =
        SavedLayerEntry::from_persist(OverlayPersistEntry::DemMosaic(DemMosaicPersistEntry {
            title: "COP-DEM GLO-30".to_owned(),
            preset: DemMosaicPreset::CopDemGlo30,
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
        }));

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
    assert_eq!(dm.relief().mode, Some(ReliefMode::Slope));
    assert_eq!(dm.relief().slope_max_deg, Some(50.0));

    // Forward-compatibility: unknown future preset degrades cleanly to CopDemGlo30.
    let proj_path = tmp.path().join("future_mosaic.veldmap.json");
    std::fs::write(
        &proj_path,
        r#"{
            "schema_version": 2,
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
