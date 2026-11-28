use super::*;

fn make_solid_tile(rgba: [u8; 4]) -> DecodedTile {
    let px = 4u32;
    let mut bytes = Vec::with_capacity((px * px * 4) as usize);
    for _ in 0..(px * px) {
        bytes.extend_from_slice(&rgba);
    }
    DecodedTile::try_new(
        px,
        px,
        veldmap_core::tile::PixelFormat::Rgba8UnormSrgb,
        bytes,
    )
    .expect("solid tile")
}

#[test]
fn z12_sub_bin_fills_coarse_but_never_overwrites_z11_or_ping_pongs() {
    let mut side = PolarRimSide::default();
    let row_z10 = vec![Some([0.1, 0.2, 0.3]); 4];
    let row_z12_a = vec![Some([0.9, 0.1, 0.1]); 4];
    let row_z12_b = vec![Some([0.1, 0.9, 0.1]); 4];
    let row_z11 = vec![Some([0.2, 0.4, 0.8]); 4];

    // z=10 (cols=1024) populates bins 0 and 1.
    assert!(side.ingest_row(
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 10,
            x: 0,
            y: 0,
        },
        1024,
        &row_z10
    ));
    assert_eq!(side.bins[0].1, 11);

    // z=12 (cols=4096) right half of bin 0 (x=1 covers [0.5, 1.0)) contains
    // bin_center = 0.5 and upgrades bin 0 from z=10 to SUB_BIN_LEVEL_TAG.
    assert!(side.ingest_row(
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 12,
            x: 1,
            y: 0,
        },
        4096,
        &row_z12_a
    ));
    assert_eq!(side.bins[0].1, SUB_BIN_LEVEL_TAG);

    // Another z=12 tile must NOT ping-pong overwrite an already populated sub-bin.
    assert!(!side.ingest_row(
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 12,
            x: 1,
            y: 0,
        },
        4096,
        &row_z12_b
    ));

    // z=11 (cols=2048, exact 1:1 full bin) upgrades bin 0 to FULL_BIN_Z11_TAG.
    assert!(side.ingest_row(
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 11,
            x: 0,
            y: 0,
        },
        2048,
        &row_z11
    ));
    assert_eq!(side.bins[0].1, FULL_BIN_Z11_TAG);
    assert!((side.bins[0].0[2] - 0.8).abs() < 1e-5);

    // z=12 sub-bin MUST NOT overwrite the full z=11 bin!
    assert!(!side.ingest_row(
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 12,
            x: 1,
            y: 0,
        },
        4096,
        &row_z12_a
    ));
    assert_eq!(side.bins[0].1, FULL_BIN_Z11_TAG);
    assert!((side.bins[0].0[2] - 0.8).abs() < 1e-5);
}

#[test]
fn tracker_debounces_updates_and_ignores_inactive_source() {
    let tracker = PolarRimTracker::new();
    let src_a = SourceId::new(101);
    let src_b = SourceId::new(102);
    tracker.reset_for_source(Some(src_a));

    let z0 = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 0,
        x: 0,
        y: 0,
    };
    let tile = make_solid_tile([64, 128, 192, 255]);
    assert!(!tracker.ingest_live_tile(src_b, z0, &tile));
    assert!(tracker.ingest_live_tile(src_a, z0, &tile));

    let t0 = Instant::now();
    let rev1 = tracker.poll_revision(true, t0);
    assert!(rev1 > 0);
    assert!(tracker.pyramid_for_revision(true, rev1).is_some());
    // z=0 touches both North and South poles.
    assert!(tracker.poll_revision(false, t0) > 0);

    // Second distinct update is debounced until RIM_REBUILD_DEBOUNCE elapses.
    let tile2 = make_solid_tile([200, 50, 20, 255]);
    assert!(tracker.ingest_live_tile(src_a, z0, &tile2));
    assert_eq!(
        tracker.poll_revision(true, t0 + Duration::from_millis(50)),
        rev1
    );
    let rev2 = tracker.poll_revision(true, t0 + RIM_REBUILD_DEBOUNCE);
    assert!(rev2 > rev1);
    assert!(tracker.pyramid_for_revision(true, rev1).is_none());
    assert!(tracker.pyramid_for_revision(true, rev2).is_some());
}
