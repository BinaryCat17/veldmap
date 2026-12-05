use veldmap_core::geo::Camera;
use veldmap_core::sync::CancelToken;

use super::{
    DEFAULT_COP_DEM_GLO30_BASE_URL, DemMosaicGeocellComplete, DemMosaicLayerData, DemMosaicLodTier,
    DemMosaicOpenRequest, GeocellBitset, GeocellCoord, MAX_OPEN_GEOCELLS, VisibleGeocellQuery,
    min_pyramid_level_for_tier, visible_geocells_for_camera,
    visible_geocells_for_camera_with_hysteresis,
};

#[test]
fn geocell_coord_formats_deterministic_cop_dem_glo30_urls_across_all_hemispheres() {
    let matterhorn = GeocellCoord::from_lat_lon(46.02, 7.66).expect("matterhorn");
    assert_eq!(
        matterhorn,
        GeocellCoord {
            lat_deg: 46,
            lon_deg: 7
        }
    );
    assert_eq!(
        matterhorn.cop_dem_glo30_url(DEFAULT_COP_DEM_GLO30_BASE_URL),
        "https://copernicus-dem-30m.s3.amazonaws.com/Copernicus_DSM_COG_10_N46_00_E007_00_DEM/Copernicus_DSM_COG_10_N46_00_E007_00_DEM.tif"
    );

    let origin = GeocellCoord::from_lat_lon(0.0, 0.0).expect("origin");
    assert_eq!(origin.short_label(), "N00 E000");
    assert!(
        origin
            .cop_dem_glo30_url("https://mirror.example/")
            .ends_with("/Copernicus_DSM_COG_10_N00_00_E000_00_DEM/Copernicus_DSM_COG_10_N00_00_E000_00_DEM.tif")
    );

    let sw = GeocellCoord::from_lat_lon(-0.2, -0.5).expect("sw");
    assert_eq!(
        sw,
        GeocellCoord {
            lat_deg: -1,
            lon_deg: -1
        }
    );
    assert_eq!(sw.short_label(), "S01 W001");
    assert!(sw.cop_dem_glo30_url("http://127.0.0.1:8080").ends_with(
        "/Copernicus_DSM_COG_10_S01_00_W001_00_DEM/Copernicus_DSM_COG_10_S01_00_W001_00_DEM.tif"
    ));

    let antimeridian = GeocellCoord::from_lat_lon(-89.9, 180.0).expect("antimeridian");
    assert_eq!(
        antimeridian,
        GeocellCoord {
            lat_deg: -90,
            lon_deg: -180
        }
    );
    assert_eq!(antimeridian.short_label(), "S90 W180");

    let north_pole = GeocellCoord::from_lat_lon(90.0, 179.9).expect("north pole");
    assert_eq!(
        north_pole,
        GeocellCoord {
            lat_deg: 89,
            lon_deg: 179
        }
    );
}

#[test]
fn geocell_half_open_ownership_partitions_integer_degree_seams_without_double_counting() {
    let g_south = GeocellCoord {
        lat_deg: 46,
        lon_deg: 7,
    };
    let g_north = GeocellCoord {
        lat_deg: 47,
        lon_deg: 7,
    };
    let g_east = GeocellCoord {
        lat_deg: 46,
        lon_deg: 8,
    };

    // Exact boundary lat=47.0 belongs strictly to g_north, not g_south.
    assert!(!g_south.owns_point_half_open(47.0, 7.5));
    assert!(g_north.owns_point_half_open(47.0, 7.5));

    // Exact boundary lon=8.0 belongs strictly to g_east, not g_south.
    assert!(!g_south.owns_point_half_open(46.5, 8.0));
    assert!(g_east.owns_point_half_open(46.5, 8.0));

    // Exact North Pole lat=90.0 belongs to lat_deg=89.
    let g_pole = GeocellCoord {
        lat_deg: 89,
        lon_deg: 0,
    };
    assert!(g_pole.owns_point_half_open(90.0, 0.5));
}

#[test]
fn geocells_for_bbox_handles_antimeridian_and_cap_guardrail() {
    // Crossing antimeridian from 179.4E to 179.6W (= -179.6) between 10.2N and 11.4N.
    let cells =
        GeocellCoord::geocells_for_bbox(179.4, 10.2, -179.6, 11.4, 16).expect("antimeridian bbox");
    assert_eq!(cells.len(), 4);
    assert!(cells.contains(&GeocellCoord {
        lat_deg: 10,
        lon_deg: 179
    }));
    assert!(cells.contains(&GeocellCoord {
        lat_deg: 10,
        lon_deg: -180
    }));
    assert!(cells.contains(&GeocellCoord {
        lat_deg: 11,
        lon_deg: 179
    }));
    assert!(cells.contains(&GeocellCoord {
        lat_deg: 11,
        lon_deg: -180
    }));

    // Exceeding cap returns Err(estimated_count).
    let err = GeocellCoord::geocells_for_bbox(0.0, 0.0, 10.0, 10.0, 16)
        .expect_err("100 geocells must exceed cap 16");
    assert_eq!(err, 100);
}

#[test]
fn visible_geocells_enforces_coarse_cutoff_and_sorts_center_first() {
    let coarse_cam = Camera::at(46.5, 7.5, 5_000_000.0);
    let frustum_c = coarse_cam.frustum(1.0);
    let mpp_c = coarse_cam.metres_per_pixel(800.0);
    assert_eq!(
        visible_geocells_for_camera(&coarse_cam, &frustum_c, mpp_c, 800, 800),
        VisibleGeocellQuery::TooCoarse
    );

    // Zoomed in around (46.5, 7.5) at ~60 km height -> N46 E007 must be first in Detailed tier.
    let fine_cam = Camera::at(46.5, 7.5, 60_000.0);
    let frustum_f = fine_cam.frustum(1.0);
    let mpp_f = fine_cam.metres_per_pixel(800.0);
    let VisibleGeocellQuery::Geocells {
        coords: cells,
        tier,
    } = visible_geocells_for_camera(&fine_cam, &frustum_f, mpp_f, 800, 800)
    else {
        panic!("expected zoomed-in geocells");
    };
    assert_eq!(tier, DemMosaicLodTier::Detailed);
    assert!(!cells.is_empty());
    assert_eq!(
        cells[0],
        GeocellCoord {
            lat_deg: 46,
            lon_deg: 7
        }
    );

    // Regional alpine overview at 500 km over Mont Blanc (45.83 N, 6.86 E) on an
    // 800×800 viewport must stream cleanly in RegionalOverview tier (17..=36
    // geocells), never snapping blank!
    let mont_blanc_500km = Camera::at(45.83, 6.86, 500_000.0);
    let frustum_mb500 = mont_blanc_500km.frustum(1.0);
    let mpp_mb500 = mont_blanc_500km.metres_per_pixel(800.0);
    let VisibleGeocellQuery::Geocells {
        coords: mb500_cells,
        tier: mb500_tier,
    } = visible_geocells_for_camera_with_hysteresis(
        &mont_blanc_500km,
        &frustum_mb500,
        mpp_mb500,
        800,
        800,
        DemMosaicLodTier::TooCoarse,
    )
    else {
        panic!("500 km Mont Blanc regional view must stream in RegionalOverview, not TooCoarse");
    };
    assert!(
        mb500_cells.len() > 16 && mb500_cells.len() <= 36,
        "500 km Mont Blanc should span 17..=36 geocells, got {}",
        mb500_cells.len()
    );
    assert_eq!(mb500_tier, DemMosaicLodTier::RegionalOverview);

    // Geocell-count hysteresis (`65..=72` geocells):
    // rejected when entering (`TooCoarse`), stays active when already streaming (`RegionalOverview`).
    let mont_blanc_540km = Camera::at(45.85, 6.86, 540_000.0);
    let frustum_mb540_wide = mont_blanc_540km.frustum(1280.0 / 800.0);
    let mpp_mb540 = mont_blanc_540km.metres_per_pixel(800.0);
    assert_eq!(
        visible_geocells_for_camera_with_hysteresis(
            &mont_blanc_540km,
            &frustum_mb540_wide,
            mpp_mb540,
            1280,
            800,
            DemMosaicLodTier::TooCoarse,
        ),
        VisibleGeocellQuery::TooCoarse
    );
    let VisibleGeocellQuery::Geocells {
        coords: hyst_cells,
        tier: hyst_tier,
    } = visible_geocells_for_camera_with_hysteresis(
        &mont_blanc_540km,
        &frustum_mb540_wide,
        mpp_mb540,
        1280,
        800,
        DemMosaicLodTier::RegionalOverview,
    )
    else {
        panic!("65..=72 geocell view must stay active under hysteresis");
    };
    assert!(
        hyst_cells.len() > 64 && hyst_cells.len() <= 72,
        "expected 65..=72 geocells in hysteresis band, got {}",
        hyst_cells.len()
    );
    assert_eq!(hyst_tier, DemMosaicLodTier::RegionalOverview);

    // Coarse regional m/px (`650..=1,500 m/px`, <= 36 geocells) enters RegionalOverview.
    let mont_blanc_400km = Camera::at(45.83, 6.86, 400_000.0);
    let frustum_mb400 = mont_blanc_400km.frustum(1.0);
    let mpp_mb400 = mont_blanc_400km.metres_per_pixel(450.0);
    assert!(
        mpp_mb400 > 650.0 && mpp_mb400 <= 1_500.0,
        "expected regional mpp between 650..=1500, got {mpp_mb400}"
    );
    let VisibleGeocellQuery::Geocells {
        coords: mb400_cells,
        tier: mb400_tier,
    } = visible_geocells_for_camera_with_hysteresis(
        &mont_blanc_400km,
        &frustum_mb400,
        mpp_mb400,
        450,
        450,
        DemMosaicLodTier::TooCoarse,
    )
    else {
        panic!("regional 650..=1500 m/px Mont Blanc view must enter RegionalOverview");
    };
    assert_eq!(mb400_tier, DemMosaicLodTier::RegionalOverview);
    assert!(!mb400_cells.is_empty() && mb400_cells.len() <= 36);

    // Hysteresis between 1,500..=1,650 m/px: rejected when inactive, stays active when active.
    let hyst_cam = Camera::at(45.83, 6.86, 400_000.0);
    let frustum_h = hyst_cam.frustum(1.0);
    assert_eq!(
        visible_geocells_for_camera_with_hysteresis(
            &hyst_cam,
            &frustum_h,
            1_580.0,
            800,
            800,
            DemMosaicLodTier::TooCoarse,
        ),
        VisibleGeocellQuery::TooCoarse
    );
    assert!(matches!(
        visible_geocells_for_camera_with_hysteresis(
            &hyst_cam,
            &frustum_h,
            1_580.0,
            800,
            800,
            DemMosaicLodTier::RegionalOverview,
        ),
        VisibleGeocellQuery::Geocells {
            tier: DemMosaicLodTier::RegionalOverview,
            ..
        }
    ));
    assert_eq!(
        visible_geocells_for_camera_with_hysteresis(
            &hyst_cam,
            &frustum_h,
            1_700.0,
            800,
            800,
            DemMosaicLodTier::RegionalOverview,
        ),
        VisibleGeocellQuery::TooCoarse
    );

    // Detailed -> RegionalOverview exit hysteresis (650..=715 m/px with <= 16 geocells):
    // cold entry / RegionalOverview stays RegionalOverview, while Detailed stays Detailed up to 715 m/px.
    let detail_hyst_cam = Camera::at(46.5, 7.5, 60_000.0);
    let frustum_dh = detail_hyst_cam.frustum(1.0);
    assert!(matches!(
        visible_geocells_for_camera_with_hysteresis(
            &detail_hyst_cam,
            &frustum_dh,
            680.0,
            800,
            800,
            DemMosaicLodTier::RegionalOverview,
        ),
        VisibleGeocellQuery::Geocells {
            tier: DemMosaicLodTier::RegionalOverview,
            ..
        }
    ));
    assert!(matches!(
        visible_geocells_for_camera_with_hysteresis(
            &detail_hyst_cam,
            &frustum_dh,
            680.0,
            800,
            800,
            DemMosaicLodTier::Detailed,
        ),
        VisibleGeocellQuery::Geocells {
            tier: DemMosaicLodTier::Detailed,
            ..
        }
    ));
    assert!(matches!(
        visible_geocells_for_camera_with_hysteresis(
            &detail_hyst_cam,
            &frustum_dh,
            720.0,
            800,
            800,
            DemMosaicLodTier::Detailed,
        ),
        VisibleGeocellQuery::Geocells {
            tier: DemMosaicLodTier::RegionalOverview,
            ..
        }
    ));
}

#[test]
fn close_zoom_geocell_intersection_never_drops_containing_or_seam_geocell() {
    for &(lat, lon, expected_lat, expected_lon) in &[
        (0.25_f64, 0.25_f64, 0_i16, 0_i16),
        (46.25, 7.25, 46, 7),
        (72.25, 15.25, 72, 15),
    ] {
        for &height_m in &[100.0_f64, 50.0, 20.0] {
            let cam = Camera::at(lat, lon, height_m);
            let frustum = cam.frustum(1.0);
            let mpp = cam.metres_per_pixel(800.0);
            let VisibleGeocellQuery::Geocells { coords, tier } =
                visible_geocells_for_camera(&cam, &frustum, mpp, 800, 800)
            else {
                panic!("close zoom ({lat}, {lon}, h={height_m}m) must not be TooCoarse");
            };
            assert_eq!(tier, DemMosaicLodTier::Detailed);
            let expected = GeocellCoord {
                lat_deg: expected_lat,
                lon_deg: expected_lon,
            };
            assert!(
                coords.contains(&expected),
                "close zoom ({lat}, {lon}, h={height_m}m) dropped containing geocell {expected:?}, got {coords:?}"
            );
        }
    }

    // Close zoom right next to an integer-degree seam (and antimeridian) must retain BOTH adjacent geocells.
    let seam_cam = Camera::at(46.0001, 7.25, 50.0);
    let seam_frustum = seam_cam.frustum(1.0);
    let seam_mpp = seam_cam.metres_per_pixel(800.0);
    let VisibleGeocellQuery::Geocells {
        coords: seam_cells, ..
    } = visible_geocells_for_camera(&seam_cam, &seam_frustum, seam_mpp, 800, 800)
    else {
        panic!("seam close zoom must return geocells");
    };
    assert!(seam_cells.contains(&GeocellCoord {
        lat_deg: 46,
        lon_deg: 7,
    }));
    assert!(seam_cells.contains(&GeocellCoord {
        lat_deg: 45,
        lon_deg: 7,
    }));

    let anti_cam = Camera::at(10.25, 179.9999, 50.0);
    let anti_frustum = anti_cam.frustum(1.0);
    let anti_mpp = anti_cam.metres_per_pixel(800.0);
    let VisibleGeocellQuery::Geocells {
        coords: anti_cells, ..
    } = visible_geocells_for_camera(&anti_cam, &anti_frustum, anti_mpp, 800, 800)
    else {
        panic!("antimeridian close zoom must return geocells");
    };
    assert!(anti_cells.contains(&GeocellCoord {
        lat_deg: 10,
        lon_deg: 179,
    }));
    assert!(anti_cells.contains(&GeocellCoord {
        lat_deg: 10,
        lon_deg: -180,
    }));
}

#[test]
fn dem_mosaic_404_negative_cache_and_pan_cancellation_work() {
    let mut dm = DemMosaicLayerData::from_request(DemMosaicOpenRequest::cop_dem_glo30());
    let root_cancel = CancelToken::new();
    let mut seq = 1u64;

    let c0 = GeocellCoord {
        lat_deg: 30,
        lon_deg: -40,
    }; // mid-Atlantic ocean
    let c1 = GeocellCoord {
        lat_deg: 30,
        lon_deg: -39,
    };
    dm.update_visible_geocells(VisibleGeocellQuery::Geocells {
        coords: vec![c0, c1],
        tier: DemMosaicLodTier::Detailed,
    });
    let batch1 = dm.take_geocells_to_load(true, &root_cancel, || {
        let s = seq;
        seq += 1;
        s
    });
    assert_eq!(batch1.len(), 2);
    let c0_seq = batch1[0].open_seq;
    let c1_cancel = batch1[1].cancel.clone();

    // Mark c0 as HTTP 404 (ocean) -> negatively cached.
    dm.complete_geocell_open(c0, c0_seq, DemMosaicGeocellComplete::NotFound)
        .expect("c0 404 completed");
    assert!(dm.is_negative_ocean(c0));

    // Pan away from c1 -> in-flight c1 must cancel immediately!
    dm.update_visible_geocells(VisibleGeocellQuery::Geocells {
        coords: vec![c0],
        tier: DemMosaicLodTier::Detailed,
    });
    let batch2 = dm.take_geocells_to_load(true, &root_cancel, || {
        let s = seq;
        seq += 1;
        s
    });
    assert!(
        c1_cancel.is_cancelled(),
        "panned-away geocell open must cancel"
    );
    assert!(
        batch2.is_empty(),
        "404 ocean geocell c0 must not be re-requested"
    );

    // Full-planet 180×360 ocean negative bitset retains > 1,024 geocells with zero eviction.
    const MANY_OCEAN_CELLS: usize = 1200;
    let mut recorded = Vec::with_capacity(MANY_OCEAN_CELLS);
    for i in 0..MANY_OCEAN_CELLS {
        let lat = -40 + (i / 60) as i16;
        let lon = -100 + (i % 60) as i16;
        let coord = GeocellCoord {
            lat_deg: lat,
            lon_deg: lon,
        };
        recorded.push(coord);
        dm.update_visible_geocells(VisibleGeocellQuery::Geocells {
            coords: vec![coord],
            tier: DemMosaicLodTier::Detailed,
        });
        let loads = dm.take_geocells_to_load(true, &root_cancel, || {
            let s = seq;
            seq += 1;
            s
        });
        if let Some(load) = loads.first() {
            let _ =
                dm.complete_geocell_open(coord, load.open_seq, DemMosaicGeocellComplete::NotFound);
        }
    }
    assert!(
        dm.is_negative_ocean(c0),
        "initial ocean geocell must not be evicted"
    );
    for coord in &recorded {
        assert!(
            dm.is_negative_ocean(*coord),
            "ocean geocell {} must remain cached without eviction",
            coord.short_label()
        );
    }
    assert_eq!(dm.to_summary().ocean_geocells_cached, MANY_OCEAN_CELLS + 1);
}

#[test]
fn geocell_bitset_covers_full_planet_boundaries_without_duplicates() {
    let mut bs = GeocellBitset::new();
    let corners = [
        GeocellCoord {
            lat_deg: -90,
            lon_deg: -180,
        },
        GeocellCoord {
            lat_deg: -90,
            lon_deg: 179,
        },
        GeocellCoord {
            lat_deg: 89,
            lon_deg: -180,
        },
        GeocellCoord {
            lat_deg: 89,
            lon_deg: 179,
        },
        GeocellCoord {
            lat_deg: 0,
            lon_deg: 0,
        },
    ];
    for c in corners {
        assert!(!bs.contains(&c));
        assert!(bs.insert(c));
        assert!(!bs.insert(c), "duplicate insert must return false");
        assert!(bs.contains(&c));
    }
    assert_eq!(bs.len(), corners.len());
    // Out-of-range coordinates are ignored safely.
    let oob = GeocellCoord {
        lat_deg: 90,
        lon_deg: 180,
    };
    assert!(!bs.insert(oob));
    assert!(!bs.contains(&oob));
    assert_eq!(bs.len(), corners.len());
}

#[test]
fn owns_point_half_open_handles_ieee754_pixel_is_point_seam_drift() {
    use veldmap_core::geo::{CrsSpec, Frame};

    // Build genuine COP-DEM GLO-30 PixelIsPoint frames across all official
    // latitude-band widths (3601, 2401, 1801, 721, 361) and verify exact
    // 1x ownership (never 0x drop, never 2x double-count) at seams prone to
    // IEEE-754 1-ULP rounding drift (lat = 3, 15, 63; lon = -127, -31, -63, -15, -1, 180).
    let make_frame = |lat_deg: i16, lon_deg: i16, w: u32, h: u32| -> Frame {
        let dx = 1.0 / f64::from(w - 1);
        let dy = 1.0 / f64::from(h - 1);
        let affine = [
            dx,
            0.0,
            f64::from(lon_deg) - 0.5 * dx,
            0.0,
            -dy,
            f64::from(lat_deg + 1) + 0.5 * dy,
        ];
        let crs = CrsSpec::from_epsg(4326).expect("EPSG:4326");
        Frame::from_crs_pixel_affine(&crs, affine, w, h).expect("4326 frame")
    };

    // Horizontal latitude seams: south geocell's top row (py=0) vs north geocell's bottom row (py=h-1).
    for &lat_seam in &[3_i16, 15, 63, -45] {
        let south_c = GeocellCoord::new(lat_seam - 1, 10).expect("south");
        let north_c = GeocellCoord::new(lat_seam, 10).expect("north");
        let south_f = make_frame(south_c.lat_deg, south_c.lon_deg, 3601, 3601);
        let north_f = make_frame(north_c.lat_deg, north_c.lon_deg, 3601, 3601);

        let (s_lat, s_lon) = south_f.geodetic(0.5 / 3601.0, 0.5 / 3601.0);
        let (n_lat, n_lon) = north_f.geodetic(0.5 / 3601.0, (3600.0 + 0.5) / 3601.0);
        let count = usize::from(south_c.owns_point_half_open(s_lat, s_lon))
            + usize::from(north_c.owns_point_half_open(n_lat, n_lon));
        assert_eq!(
            count, 1,
            "lat seam {lat_seam}° must be owned exactly once (s_lat={s_lat}, n_lat={n_lat})"
        );
    }

    // Vertical longitude seams across all COP-DEM latitude-band widths including antimeridian.
    for &(lon_seam, w) in &[
        (-127_i16, 3601_u32),
        (-31, 3601),
        (-127, 2401),
        (-63, 1801),
        (-63, 721),
        (-127, 361),
        (-15, 361),
        (-1, 361),
        (-180, 3601),
    ] {
        let west_lon = if lon_seam == -180 { 179 } else { lon_seam - 1 };
        let west_c = GeocellCoord::new(47, west_lon).expect("west");
        let east_c = GeocellCoord::new(47, lon_seam).expect("east");
        let west_f = make_frame(west_c.lat_deg, west_c.lon_deg, w, 3601);
        let east_f = make_frame(east_c.lat_deg, east_c.lon_deg, w, 3601);

        let (w_lat, w_lon) = west_f.geodetic((f64::from(w - 1) + 0.5) / f64::from(w), 0.5);
        let (e_lat, e_lon) = east_f.geodetic(0.5 / f64::from(w), 0.5);
        let count = usize::from(west_c.owns_point_half_open(w_lat, w_lon))
            + usize::from(east_c.owns_point_half_open(e_lat, e_lon));
        assert_eq!(
            count, 1,
            "lon seam {lon_seam}° (w={w}) must be owned exactly once (w_lon={w_lon}, e_lon={e_lon})"
        );
    }
}

#[test]
fn open_geocell_lru_evicts_oldest_non_visible_at_cap_and_tracks_all_seen_sources() {
    use std::sync::Arc;
    use veldmap_core::budget::MemoryBudget;
    use veldmap_core::io::testing::MemoryByteSource;
    use veldmap_core::sync::CancelToken;
    use veldmap_core::tile::{BandKey, SourceFingerprint};
    use veldmap_raster::{
        RasterSource, TiffSource, frame_from_description, relief_stream_spec_for_band,
        test_support::build_tiled_f32_epsg4326_point_cog_bytes,
    };

    use super::super::asset::{GeoBinding, LayerOrigin, RasterAsset};

    let budget = MemoryBudget::default();
    let cancel = CancelToken::new();
    let mut dm = DemMosaicLayerData::from_request(DemMosaicOpenRequest::cop_dem_glo30());
    let mut seq = 1u64;
    let mut total_evicted = 0usize;
    let mut all_created_sources = Vec::new();

    let total_opens = (MAX_OPEN_GEOCELLS + 2) as i16;
    for i in 0..total_opens {
        let coord = GeocellCoord::new(40, i).expect("valid coord");
        let bytes = build_tiled_f32_epsg4326_point_cog_bytes(40, i, 17, 64, |_, _| 500.0)
            .expect("build cog");
        let src: Arc<dyn veldmap_core::io::ByteSource> =
            Arc::new(MemoryByteSource::new(bytes.into()));
        let mut digest = [0u8; 32];
        digest[0] = i as u8;
        let tiff = Arc::new(
            TiffSource::open(
                src,
                SourceFingerprint::from_digest(digest),
                &budget,
                &cancel,
            )
            .expect("open tiff"),
        );
        let raster_src: Arc<dyn RasterSource> = tiff;
        all_created_sources.push(raster_src.source_id());
        let desc = raster_src.description();
        let frame = frame_from_description(desc).expect("frame");
        let spec = relief_stream_spec_for_band(BandKey::Index(0));
        let meta = raster_src.pyramid_meta(spec).expect("meta");
        let geo = GeoBinding::new(
            frame,
            desc.width,
            desc.height,
            meta.max_level(),
            None,
            (i + 1) as u64,
        );
        let asset = RasterAsset::new(
            coord.short_label(),
            LayerOrigin::Local {
                path: std::path::PathBuf::new(),
            },
            raster_src,
            geo,
            meta,
        );

        dm.update_visible_geocells(VisibleGeocellQuery::Geocells {
            coords: vec![coord],
            tier: DemMosaicLodTier::Detailed,
        });
        let loads = dm.take_geocells_to_load(true, &cancel, || {
            let s = seq;
            seq += 1;
            s
        });
        assert_eq!(loads.len(), 1);
        let done = dm
            .complete_geocell_open(
                coord,
                loads[0].open_seq,
                DemMosaicGeocellComplete::Opened(Box::new(asset)),
            )
            .expect("complete open");
        total_evicted += done.evicted_streams.len();
        assert!(
            dm.to_summary().open_geocells <= MAX_OPEN_GEOCELLS,
            "open geocell LRU must never exceed {MAX_OPEN_GEOCELLS}"
        );
    }

    assert_eq!(dm.to_summary().open_geocells, MAX_OPEN_GEOCELLS);
    assert_eq!(
        total_evicted, 2,
        "opening {} geocells must evict exactly 2 oldest",
        total_opens
    );
    assert!(
        dm.open_asset(GeocellCoord::new(40, 0).expect("c0"))
            .is_none(),
        "oldest geocell 0 must be evicted"
    );
    assert!(
        dm.open_asset(GeocellCoord::new(40, 1).expect("c1"))
            .is_none(),
        "second-oldest geocell 1 must be evicted"
    );
    assert!(
        dm.open_asset(GeocellCoord::new(40, total_opens - 1).expect("last"))
            .is_some(),
        "newest visible geocell must remain open"
    );
    // All historically seen SourceIds must remain tracked so layer removal purges everything.
    let seen = dm.all_source_ids();
    assert_eq!(seen.len(), total_opens as usize);
    for src_id in all_created_sources {
        assert!(seen.contains(&src_id));
    }

    // Each pan transition deactivated the previous visible open geocell.
    assert_eq!(
        dm.take_deactivated_streams().len(),
        (total_opens - 1) as usize
    );

    // Transitioning to TooCoarse must queue deactivation for the 1 currently visible
    // open geocell strictly once (no steady-state re-emissions) while keeping
    // scratch_requirements topology-driven.
    dm.update_visible_geocells(VisibleGeocellQuery::TooCoarse);
    assert_eq!(dm.take_deactivated_streams().len(), 1);
    dm.update_visible_geocells(VisibleGeocellQuery::TooCoarse);
    assert!(dm.take_deactivated_streams().is_empty());
    assert_eq!(dm.scratch_requirements().rgba_targets, 1);

    // Degenerate vertical bbox (`west == east`) must still span all latitude rows
    // and enforce `max_cells`.
    let vert = GeocellCoord::geocells_for_bbox(7.5, 45.2, 7.5, 47.8, 16).expect("vertical bbox");
    assert_eq!(vert.len(), 3);
    assert!(GeocellCoord::geocells_for_bbox(7.5, 45.2, 7.5, 47.8, 2).is_err());
}

#[test]
fn dem_mosaic_relief_blend_mode_round_trip_uses_multiply_baseline() {
    use crate::layers::ReliefEdit;
    use crate::layers::persist::SavedDemMosaicEntry;
    use crate::terrain::ReliefBlendMode;

    // 1. Untouched default DemMosaic defaults to Multiply drape: saved JSON
    //    MUST omit `relief` completely and reload as Multiply.
    let mut dm = DemMosaicLayerData::from_request(DemMosaicOpenRequest::cop_dem_glo30());
    assert_eq!(dm.style().blend_mode(), ReliefBlendMode::Multiply);

    let saved_default = dm.to_saved_entry("COP-DEM GLO-30".to_owned(), true, 1.0);
    assert!(
        saved_default.relief.is_default(),
        "untouched Multiply DemMosaic must emit empty ReliefStyleSpec"
    );
    let json_default = serde_json::to_string(&saved_default).expect("serialize default dem");
    assert!(
        !json_default.contains("\"relief\""),
        "untouched Multiply DemMosaic JSON must omit `relief`, got {json_default}"
    );
    let decoded_default: SavedDemMosaicEntry =
        serde_json::from_str(&json_default).expect("deserialize default dem");
    let reloaded_default = DemMosaicLayerData::from_request(DemMosaicOpenRequest {
        preset: decoded_default.preset(),
        custom_base_url: decoded_default.custom_base_url.clone(),
        title: Some(decoded_default.title.clone()),
        visible: decoded_default.visible,
        opacity: decoded_default.opacity,
        relief: Some(decoded_default.relief.clone()),
        terrain_drape: decoded_default.terrain_drape,
    });
    assert_eq!(
        reloaded_default.style().blend_mode(),
        ReliefBlendMode::Multiply
    );

    // 2. User-edited Normal blend mode MUST serialize `"blend_mode":"normal"`
    //    and reload back as Normal (never reverting to Multiply).
    assert!(dm.apply_relief_edit(ReliefEdit::BlendMode(ReliefBlendMode::Normal)));
    assert_eq!(dm.style().blend_mode(), ReliefBlendMode::Normal);

    let saved_normal = dm.to_saved_entry("COP-DEM GLO-30".to_owned(), true, 1.0);
    assert_eq!(
        saved_normal.relief.blend_mode,
        Some(ReliefBlendMode::Normal)
    );
    let json_normal = serde_json::to_string(&saved_normal).expect("serialize normal dem");
    assert!(
        json_normal.contains("\"blend_mode\":\"normal\""),
        "user-edited Normal DemMosaic must persist blend_mode=normal, got {json_normal}"
    );
    let decoded_normal: SavedDemMosaicEntry =
        serde_json::from_str(&json_normal).expect("deserialize normal dem");
    let reloaded_normal = DemMosaicLayerData::from_request(DemMosaicOpenRequest {
        preset: decoded_normal.preset(),
        custom_base_url: decoded_normal.custom_base_url.clone(),
        title: Some(decoded_normal.title.clone()),
        visible: decoded_normal.visible,
        opacity: decoded_normal.opacity,
        relief: Some(decoded_normal.relief.clone()),
        terrain_drape: decoded_normal.terrain_drape,
    });
    assert_eq!(
        reloaded_normal.style().blend_mode(),
        ReliefBlendMode::Normal,
        "reloaded DemMosaic must preserve user-edited Normal blend mode"
    );
}

#[test]
fn mont_blanc_500km_regional_overview_handles_wide_and_hidpi_viewports_and_clamps_level_4() {
    // Regression test for live desktop gate over Mont Blanc (45.85°N, 6.86°E)
    // at height_m = 500_000 on 1280×800 logical (and 1920×1200 physical / 1.5× DPI):
    // spans > 36 geocells yet stays well under 1,500 m/px, so it MUST enter
    // RegionalOverview (NOT TooCoarse) and clamp pyramid selection to level >= 4.
    let cam_500km = Camera::at(45.85, 6.86, 500_000.0);
    for (width_px, height_px) in [(1280_u32, 800_u32), (1920_u32, 1200_u32)] {
        let aspect = f64::from(width_px) / f64::from(height_px);
        let frustum = cam_500km.frustum(aspect);
        let mpp = cam_500km.metres_per_pixel(f64::from(height_px));
        let VisibleGeocellQuery::Geocells { coords, tier } =
            visible_geocells_for_camera(&cam_500km, &frustum, mpp, width_px, height_px)
        else {
            panic!(
                "Mont Blanc 500 km at {width_px}×{height_px} (mpp={mpp:.2}) must enter RegionalOverview, not TooCoarse"
            );
        };
        assert_eq!(tier, DemMosaicLodTier::RegionalOverview);
        assert!(
            coords.len() > 36 && coords.len() <= 64,
            "Mont Blanc 500 km at {width_px}×{height_px} should span 37..=64 geocells, got {}",
            coords.len()
        );
        assert_eq!(
            min_pyramid_level_for_tier(tier, coords.len()),
            4,
            "wide RegionalOverview (> 36 geocells) must clamp pyramid selection to level >= 4"
        );
    }

    // Verify level clamp boundary cleanly steps 3 -> 4 at 36 -> 37 geocells.
    assert_eq!(
        min_pyramid_level_for_tier(DemMosaicLodTier::Detailed, 16),
        0
    );
    assert_eq!(
        min_pyramid_level_for_tier(DemMosaicLodTier::RegionalOverview, 36),
        3
    );
    assert_eq!(
        min_pyramid_level_for_tier(DemMosaicLodTier::RegionalOverview, 37),
        4
    );
    assert_eq!(
        min_pyramid_level_for_tier(DemMosaicLodTier::TooCoarse, 0),
        0
    );

    // Orbital 3,000 km altitude over Mont Blanc MUST remain TooCoarse (cold and warm).
    let cam_3000km = Camera::at(45.85, 6.86, 3_000_000.0);
    for (width_px, height_px) in [(1280_u32, 800_u32), (1920_u32, 1200_u32)] {
        let aspect = f64::from(width_px) / f64::from(height_px);
        let frustum = cam_3000km.frustum(aspect);
        let mpp = cam_3000km.metres_per_pixel(f64::from(height_px));
        assert_eq!(
            visible_geocells_for_camera(&cam_3000km, &frustum, mpp, width_px, height_px),
            VisibleGeocellQuery::TooCoarse,
            "3,000 km orbital view at {width_px}×{height_px} must be TooCoarse"
        );
        assert_eq!(
            visible_geocells_for_camera_with_hysteresis(
                &cam_3000km,
                &frustum,
                mpp,
                width_px,
                height_px,
                DemMosaicLodTier::RegionalOverview,
            ),
            VisibleGeocellQuery::TooCoarse,
            "3,000 km orbital view must exit RegionalOverview into TooCoarse"
        );
    }
}

#[test]
fn dem_mosaic_offline_missed_suppresses_retries_prunes_offscreen_and_clears_online() {
    let mut dm = DemMosaicLayerData::from_request(DemMosaicOpenRequest::cop_dem_glo30());
    let root_cancel = CancelToken::new();
    let mut seq = 1u64;
    let mut next_seq = || {
        let s = seq;
        seq += 1;
        s
    };

    let c0 = GeocellCoord::new(47, 10).expect("c0");
    let c1 = GeocellCoord::new(47, 11).expect("c1");
    dm.update_visible_geocells(VisibleGeocellQuery::Geocells {
        coords: vec![c0, c1],
        tier: DemMosaicLodTier::Detailed,
    });

    // Offline cache-only pass spawns both geocells with `allow_network = false`.
    let batch = dm.take_geocells_to_load(false, &root_cancel, &mut next_seq);
    assert_eq!(batch.len(), 2);
    assert!(batch.iter().all(|l| !l.allow_network));

    // Cache misses record in `offline_missed` without poisoning `failed_geocells`.
    dm.complete_geocell_open(c0, batch[0].open_seq, DemMosaicGeocellComplete::Offline)
        .expect("c0 offline");
    dm.complete_geocell_open(c1, batch[1].open_seq, DemMosaicGeocellComplete::Offline)
        .expect("c1 offline");
    assert!(dm.is_offline_missed(c0));
    assert!(dm.is_offline_missed(c1));
    let summary = dm.to_summary_with_network(true, false);
    assert_eq!(summary.failed_geocells, 0);
    assert_eq!(summary.loading_geocells, 0);
    assert!(summary.is_offline);
    assert!(!summary.auto_stream_paused);

    // Subsequent offline frames must NOT spin re-spawning missed geocells.
    let retry_while_offline = dm.take_geocells_to_load(false, &root_cancel, &mut next_seq);
    assert!(
        retry_while_offline.is_empty(),
        "offline-missed geocells must not spin while still offline"
    );

    // Panning away from c1 prunes c1 from `offline_missed` while keeping visible c0.
    dm.update_visible_geocells(VisibleGeocellQuery::Geocells {
        coords: vec![c0],
        tier: DemMosaicLodTier::Detailed,
    });
    assert!(
        dm.take_geocells_to_load(false, &root_cancel, &mut next_seq)
            .is_empty()
    );
    assert!(dm.is_offline_missed(c0));
    assert!(
        !dm.is_offline_missed(c1),
        "panned-away geocell must be pruned from offline_missed"
    );

    // `retry_failed()` clears `offline_missed` and returns true.
    assert!(dm.retry_failed());
    assert!(!dm.is_offline_missed(c0));

    // Re-mark c0 as offline-missed, then verify `clear_offline_misses()` and returning online.
    let again = dm.take_geocells_to_load(false, &root_cancel, &mut next_seq);
    assert_eq!(again.len(), 1);
    dm.complete_geocell_open(c0, again[0].open_seq, DemMosaicGeocellComplete::Offline)
        .expect("c0 offline again");
    assert!(dm.is_offline_missed(c0));
    assert!(dm.clear_offline_misses());
    assert!(!dm.clear_offline_misses());

    // Returning online (`allow_network = true`) also clears `offline_missed` automatically.
    let offline_again = dm.take_geocells_to_load(false, &root_cancel, &mut next_seq);
    assert_eq!(offline_again.len(), 1);
    dm.complete_geocell_open(
        c0,
        offline_again[0].open_seq,
        DemMosaicGeocellComplete::Offline,
    )
    .expect("c0 offline third");
    assert!(dm.is_offline_missed(c0));

    let online_loads = dm.take_geocells_to_load(true, &root_cancel, &mut next_seq);
    assert_eq!(online_loads.len(), 1);
    assert!(online_loads[0].allow_network);
    assert!(!dm.is_offline_missed(c0));
}
