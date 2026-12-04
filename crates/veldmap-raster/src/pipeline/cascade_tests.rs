use super::*;

#[test]
fn cascade_handles_non_tile_row_batches_npot_dims_and_short_slices() {
    let (w, h) = (700u32, 600u32);
    let mut cascade = Cascade::new(0, w, h, PixelFormat::Rgba8UnormSrgb, 0);
    assert!(cascade.push_rows(&[0u8; 8], 1, &mut |_| Ok(())).is_err());

    let mut emitted = Vec::new();
    let row_bytes = (w as usize) * 4;
    // Feed in 130-row batches (non-divisor of 512) to exercise multi-band flushing.
    let mut fed = 0u32;
    while fed < h {
        let n = (h - fed).min(130);
        let buf = vec![42u8; (n as usize) * row_bytes];
        cascade
            .push_rows(&buf, n, &mut |tile| {
                emitted.push((
                    tile.level,
                    tile.x,
                    tile.y,
                    tile.width,
                    tile.height,
                    tile.bytes.len(),
                ));
                Ok(())
            })
            .expect("push_rows");
        fed += n;
    }
    cascade
        .finish(&mut |tile| {
            emitted.push((
                tile.level,
                tile.x,
                tile.y,
                tile.width,
                tile.height,
                tile.bytes.len(),
            ));
            Ok(())
        })
        .expect("finish");

    // Level 0: 2x2 = 4 tiles; Level 1 (350x300 <= 512): 1 apex tile.
    assert_eq!(emitted.len(), 5);
    assert!(emitted.contains(&(1, 0, 0, 350, 300, 350 * 300 * 4)));
    assert!(bytes(w, h, PixelFormat::Rgba8UnormSrgb, 0) > bands_bytes(w, h, 4, 0));
    // Apex-only raster has zero halving buffer cost.
    assert_eq!(
        flush_bytes(256, 256, 4, 0),
        256 * 256 * 4,
        "apex-only flush_bytes must not count halving"
    );
}

#[test]
fn cascade_supports_r32float_and_r8uint_with_format_semantics() {
    // R8Uint 600x4 -> 300x2 nearest-neighbor (never averaging class 1 and class 9 into 5).
    let mut cat = Cascade::new(0, 600, 4, PixelFormat::R8Uint, 0);
    let mut rows = vec![9u8; 600 * 4];
    rows[0] = 1;
    let mut apex_u8 = None;
    cat.push_rows(&rows, 4, &mut |tile| {
        if tile.level == 1 {
            apex_u8 = Some(tile.bytes);
        }
        Ok(())
    })
    .expect("push");
    cat.finish(&mut |tile| {
        if tile.level == 1 {
            apex_u8 = Some(tile.bytes);
        }
        Ok(())
    })
    .expect("finish");
    let apex = apex_u8.expect("apex emitted");
    assert_eq!(apex[0], 1, "categorical cascade must pick exact class id");
    assert_eq!(apex[1], 9);

    // R16Uint 600x4 -> 300x2 nearest-neighbor preserves 16-bit class IDs verbatim.
    let mut cat16 = Cascade::new(0, 600, 4, PixelFormat::R16Uint, 0);
    let mut rows16 = Vec::with_capacity(600 * 4 * 2);
    for i in 0..(600 * 4) {
        let v: u16 = if i == 0 { 1024 } else { 4096 };
        rows16.extend_from_slice(&v.to_ne_bytes());
    }
    let mut apex_u16 = None;
    cat16
        .push_rows(&rows16, 4, &mut |tile| {
            if tile.level == 1 {
                apex_u16 = Some(tile.bytes);
            }
            Ok(())
        })
        .expect("push16");
    cat16
        .finish(&mut |tile| {
            if tile.level == 1 {
                apex_u16 = Some(tile.bytes);
            }
            Ok(())
        })
        .expect("finish16");
    let apex16 = apex_u16.expect("apex16 emitted");
    assert_eq!(u16::from_ne_bytes([apex16[0], apex16[1]]), 1024);
    assert_eq!(u16::from_ne_bytes([apex16[2], apex16[3]]), 4096);

    // R32Float 600x4 -> 300x2 NaN-skipping average (cell 0: [10, NaN, 20, NaN] -> 15; cell 1: all NaN -> NaN).
    let mut sci = Cascade::new(0, 600, 4, PixelFormat::R32Float, 0);
    let mut rows_f32 = Vec::with_capacity(600 * 4 * 4);
    for y in 0..4u32 {
        for x in 0..600u32 {
            let v = match (x, y) {
                (0, 0) => 10.0f32,
                (0, 1) => 20.0f32,
                (1, 0) | (1, 1) | (2, 0) | (3, 0) | (2, 1) | (3, 1) => f32::NAN,
                _ => 5.0f32,
            };
            rows_f32.extend_from_slice(&v.to_ne_bytes());
        }
    }
    let mut apex_f32 = None;
    sci.push_rows(&rows_f32, 4, &mut |tile| {
        if tile.level == 1 {
            apex_f32 = Some(tile.bytes);
        }
        Ok(())
    })
    .expect("push f32");
    sci.finish(&mut |tile| {
        if tile.level == 1 {
            apex_f32 = Some(tile.bytes);
        }
        Ok(())
    })
    .expect("finish f32");
    let af = apex_f32.expect("apex f32 emitted");
    let c0 = f32::from_ne_bytes([af[0], af[1], af[2], af[3]]);
    let c1 = f32::from_ne_bytes([af[4], af[5], af[6], af[7]]);
    assert!(
        (c0 - 15.0).abs() < 1e-5,
        "expected NaN-skipping avg 15.0, got {c0}"
    );
    assert!(c1.is_nan(), "all-NaN 2x2 cell must remain NaN, got {c1}");
}

#[test]
fn cascade_gutter1_preserves_halo_continuity_and_outer_nan_boundaries() {
    let (w, h) = (700u32, 600u32);
    assert!(bytes(w, h, PixelFormat::R32Float, 1) > bytes(w, h, PixelFormat::R32Float, 0));

    let mut cascade = Cascade::new(0, w, h, PixelFormat::R32Float, 1);
    let mut tiles = std::collections::HashMap::new();
    let sample_val = |x: u32, y: u32| -> f32 { (y as f32) * 1000.0 + (x as f32) };

    let mut fed = 0u32;
    while fed < h {
        let n = (h - fed).min(130);
        let mut buf = Vec::with_capacity((w as usize) * (n as usize) * 4);
        for dy in 0..n {
            for x in 0..w {
                buf.extend_from_slice(&sample_val(x, fed + dy).to_ne_bytes());
            }
        }
        cascade
            .push_rows(&buf, n, &mut |tile| {
                tiles.insert((tile.level, tile.x, tile.y), tile);
                Ok(())
            })
            .expect("push_rows");
        fed += n;
    }
    cascade
        .finish(&mut |tile| {
            tiles.insert((tile.level, tile.x, tile.y), tile);
            Ok(())
        })
        .expect("finish");

    // Level 0: 4 tiles; Level 1 (350x300): 1 apex tile.
    assert_eq!(tiles.len(), 5);
    let read = read_emitted_f32;

    let t00 = &tiles[&(0, 0, 0)];
    let t10 = &tiles[&(0, 1, 0)];
    let t01 = &tiles[&(0, 0, 1)];
    let t11 = &tiles[&(0, 1, 1)];
    assert_eq!(
        (t00.width, t00.height, t00.valid_w, t00.valid_h, t00.gutter),
        (514, 514, 512, 512, 1)
    );
    assert_eq!(
        (t11.width, t11.height, t11.valid_w, t11.valid_h, t11.gutter),
        (190, 90, 188, 88, 1)
    );

    // Outer borders must be NaN.
    assert!(read(t00, 0, 1).is_nan());
    assert!(read(t00, 1, 0).is_nan());
    assert!(read(t11, t11.width - 1, 1).is_nan());
    assert!(read(t11, 1, t11.height - 1).is_nan());

    // Horizontal seam between (0, 0) and (1, 0): right halo of t00 == first valid col of t10.
    for row in 0..512u32 {
        assert_eq!(read(t00, 513, row + 1), sample_val(512, row));
        assert_eq!(read(t10, 0, row + 1), sample_val(511, row));
    }
    // Vertical seam between (0, 0) and (0, 1): bottom halo of t00 == first valid row of t01.
    for col in 0..512u32 {
        assert_eq!(read(t00, col + 1, 513), sample_val(col, 512));
        assert_eq!(read(t01, col + 1, 0), sample_val(col, 511));
    }
    // Diagonal corner across all 4 tiles at (511..512, 511..512).
    assert_eq!(read(t00, 513, 513), sample_val(512, 512));
    assert_eq!(read(t11, 0, 0), sample_val(511, 511));

    // Apex level 1 (350x300) has dimensions 352x302 with NaN outer border.
    let apex = &tiles[&(1, 0, 0)];
    assert_eq!(
        (
            apex.width,
            apex.height,
            apex.valid_w,
            apex.valid_h,
            apex.gutter
        ),
        (352, 302, 350, 300, 1)
    );
    assert!(read(apex, 0, 1).is_nan());
    assert!(read(apex, 1, 0).is_nan());
    assert!(read(apex, 351, 1).is_nan());
    assert!(read(apex, 1, 301).is_nan());
    assert!(read(apex, 1, 1).is_finite());
}

fn read_emitted_f32(t: &EmittedTile, dx: u32, dy: u32) -> f32 {
    let idx = ((dy as usize) * (t.width as usize) + (dx as usize)) * 4;
    f32::from_ne_bytes([
        t.bytes[idx],
        t.bytes[idx + 1],
        t.bytes[idx + 2],
        t.bytes[idx + 3],
    ])
}

#[test]
fn cascade_gutter1_boundary_sizes_exact_tile_odd_mip_and_1x1() {
    let read = read_emitted_f32;

    // 1) 1x1 degenerate raster emits one 3x3 tile with 1x1 valid center and NaN ring.
    {
        let mut c = Cascade::new(0, 1, 1, PixelFormat::R32Float, 1);
        let mut tiles = std::collections::BTreeMap::new();
        let px = 42.5_f32.to_ne_bytes().to_vec();
        c.push_rows(&px, 1, &mut |t| {
            tiles.insert((t.level, t.x, t.y), t);
            Ok(())
        })
        .expect("push 1x1");
        c.finish(&mut |t| {
            tiles.insert((t.level, t.x, t.y), t);
            Ok(())
        })
        .expect("finish 1x1");
        assert_eq!(tiles.len(), 1);
        let t = &tiles[&(0, 0, 0)];
        assert_eq!(
            (t.width, t.height, t.valid_w, t.valid_h, t.gutter),
            (3, 3, 1, 1, 1)
        );
        assert_eq!(read(t, 1, 1), 42.5);
        assert!(read(t, 0, 0).is_nan() && read(t, 2, 2).is_nan());
    }

    // 2) Exact 1024-row and odd 1025-row rasters (level-1 height = 512 vs 513):
    //    verify top/bottom seam continuity at both level 0 and level 1.
    for (w, h) in [(16u32, 1024u32), (16u32, 1025u32)] {
        let mut c = Cascade::new(0, w, h, PixelFormat::R32Float, 1);
        let mut tiles = std::collections::BTreeMap::new();
        let mut buf = Vec::new();
        let mut y = 0u32;
        while y < h {
            let n = (h - y).min(37);
            buf.clear();
            for dy in 0..n {
                for x in 0..w {
                    let v = ((y + dy) as f32) * 10.0 + (x as f32);
                    buf.extend_from_slice(&v.to_ne_bytes());
                }
            }
            c.push_rows(&buf, n, &mut |t| {
                tiles.insert((t.level, t.x, t.y), t);
                Ok(())
            })
            .expect("push");
            y += n;
        }
        c.finish(&mut |t| {
            tiles.insert((t.level, t.x, t.y), t);
            Ok(())
        })
        .expect("finish");

        // Level-0 seam between tile row 0 (rows 0..512) and tile row 1 (rows 512..1024).
        let t0 = &tiles[&(0, 0, 0)];
        let t1 = &tiles[&(0, 0, 1)];
        assert_eq!(read(t0, 1, 513), 5120.0);
        assert_eq!(read(t1, 1, 0), 5110.0);
        assert!(read(t0, 1, 0).is_nan());

        if h == 1025 {
            // Level 1 has height ceil(1025/2) = 513 -> 2 tile rows at level 1 (512 + 1).
            let l1_0 = &tiles[&(1, 0, 0)];
            let l1_1 = &tiles[&(1, 0, 1)];
            assert_eq!((l1_0.valid_h, l1_1.valid_h), (512, 1));
            assert_eq!(read(l1_0, 1, 513), read(l1_1, 1, 1));
            assert_eq!(read(l1_1, 1, 0), read(l1_0, 1, 512));
            assert!(read(l1_1, 1, 2).is_nan());
        } else {
            let l1_0 = &tiles[&(1, 0, 0)];
            assert_eq!(l1_0.valid_h, 512);
            assert!(read(l1_0, 1, 513).is_nan());
        }
    }

    // 3) Single-row strips (`nrows = 1`) and exact tile-height strips (`nrows = 512`)
    //    exercising deferred lookahead flush at the start of the next `push_rows`.
    for &(h, strip_rows) in &[(514u32, 1u32), (1024u32, 512u32)] {
        let w = 8u32;
        let mut c = Cascade::new(0, w, h, PixelFormat::R32Float, 1);
        let mut tiles = std::collections::BTreeMap::new();
        let mut buf = Vec::new();
        let mut y = 0u32;
        while y < h {
            let n = (h - y).min(strip_rows);
            buf.clear();
            for dy in 0..n {
                for x in 0..w {
                    let v = ((y + dy) as f32) * 10.0 + (x as f32);
                    buf.extend_from_slice(&v.to_ne_bytes());
                }
            }
            c.push_rows(&buf, n, &mut |t| {
                tiles.insert((t.level, t.x, t.y), t);
                Ok(())
            })
            .expect("push strip");
            y += n;
        }
        c.finish(&mut |t| {
            tiles.insert((t.level, t.x, t.y), t);
            Ok(())
        })
        .expect("finish strip");
        let t0 = &tiles[&(0, 0, 0)];
        let t1 = &tiles[&(0, 0, 1)];
        assert_eq!(read(t0, 1, 513), 5120.0);
        assert_eq!(read(t1, 1, 0), 5110.0);
        assert!(read(t0, 1, 0).is_nan());
        assert!(read(t1, 1, t1.height - 1).is_nan());
    }
}

#[test]
fn cascade_gutter2_categorical_u8_preserves_2px_halos_and_edge_clamping() {
    let read_u8 = |t: &EmittedTile, dx: u32, dy: u32| -> u8 {
        t.bytes[(dy as usize) * (t.width as usize) + (dx as usize)]
    };

    // Test both multi-row strips and single-row strips (`nrows = 1`) across
    // `700x600` (2x2 tiles at level 0) and `514x513` (1-row bottom band).
    for &(w, h, strip_rows) in &[(700u32, 600u32, 130u32), (514u32, 513u32, 1u32)] {
        let mut cascade = Cascade::new(0, w, h, PixelFormat::R8Uint, 2);
        let mut tiles = std::collections::BTreeMap::new();
        let val = |x: u32, y: u32| -> u8 { ((x * 7 + y * 13) % 12) as u8 };

        let mut fed = 0u32;
        while fed < h {
            let n = (h - fed).min(strip_rows);
            let mut buf = Vec::with_capacity((w as usize) * (n as usize));
            for dy in 0..n {
                for x in 0..w {
                    buf.push(val(x, fed + dy));
                }
            }
            cascade
                .push_rows(&buf, n, &mut |tile| {
                    tiles.insert((tile.level, tile.x, tile.y), tile);
                    Ok(())
                })
                .expect("push_rows gutter=2");
            fed += n;
        }
        cascade
            .finish(&mut |tile| {
                tiles.insert((tile.level, tile.x, tile.y), tile);
                Ok(())
            })
            .expect("finish gutter=2");

        let t00 = &tiles[&(0, 0, 0)];
        let t10 = &tiles[&(0, 1, 0)];
        let t01 = &tiles[&(0, 0, 1)];
        let t11 = &tiles[&(0, 1, 1)];
        assert_eq!(
            (t00.width, t00.height, t00.valid_w, t00.valid_h, t00.gutter),
            (516, 516, 512, 512, 2)
        );
        // Outer borders edge-clamp to nearest valid pixel (matching `resample_uint_nearest_window`).
        assert_eq!(read_u8(t00, 0, 2), val(0, 0));
        assert_eq!(read_u8(t00, 1, 2), val(0, 0));
        assert_eq!(read_u8(t00, 2, 0), val(0, 0));
        assert_eq!(read_u8(t00, 2, 1), val(0, 0));
        assert_eq!(read_u8(t00, 0, 0), val(0, 0));

        // 2-pixel horizontal seam between (0, 0) and (1, 0).
        for row in 0..512u32 {
            assert_eq!(read_u8(t00, 514, row + 2), val(512, row));
            assert_eq!(read_u8(t00, 515, row + 2), val(513.min(w - 1), row));
            assert_eq!(read_u8(t10, 0, row + 2), val(510, row));
            assert_eq!(read_u8(t10, 1, row + 2), val(511, row));
        }
        // 2-pixel vertical seam between (0, 0) and (0, 1).
        for col in 0..512u32 {
            assert_eq!(read_u8(t00, col + 2, 514), val(col, 512));
            assert_eq!(read_u8(t00, col + 2, 515), val(col, 513.min(h - 1)));
            assert_eq!(read_u8(t01, col + 2, 0), val(col, 510));
            assert_eq!(read_u8(t01, col + 2, 1), val(col, 511));
        }
        // 2x2 diagonal corner across all 4 tiles.
        assert_eq!(read_u8(t00, 514, 514), val(512, 512));
        assert_eq!(read_u8(t00, 515, 515), val(513.min(w - 1), 513.min(h - 1)));
        assert_eq!(read_u8(t11, 0, 0), val(510, 510));
        assert_eq!(read_u8(t11, 1, 1), val(511, 511));
        // Far bottom-right clamps to (w - 1, h - 1).
        assert_eq!(
            read_u8(t11, t11.width - 1, t11.height - 1),
            val(w - 1, h - 1)
        );
    }
}
