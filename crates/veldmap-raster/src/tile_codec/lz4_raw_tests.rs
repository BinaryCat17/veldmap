use super::super::MAX_CACHED_TILE_DECODED_BYTES;
use super::*;

#[test]
fn lz4_raw_round_trips_scientific_and_categorical_formats() {
    // R32Float including NaN bit patterns and smooth gradients (high shuffle compression).
    let (w, h) = (32u32, 24u32);
    let mut f32_bytes = Vec::with_capacity((w * h * 4) as usize);
    for i in 0..(w * h) {
        let v = if i % 7 == 0 {
            f32::NAN
        } else {
            100.0 + (i as f32) * 0.25
        };
        f32_bytes.extend_from_slice(&v.to_ne_bytes());
    }
    let tile = DecodedTile::try_new(w, h, PixelFormat::R32Float, f32_bytes.clone()).expect("tile");
    let blob = encode_lz4_raw_tile(&tile, MAX_CACHED_TILE_DECODED_BYTES).expect("encode f32");
    assert!(
        blob.len() < f32_bytes.len(),
        "byte-shuffled LZ4 should compress smooth f32 data"
    );
    let decoded = decode_lz4_raw_tile(&blob, PixelFormat::R32Float, MAX_CACHED_TILE_DECODED_BYTES)
        .expect("decode f32");
    assert_eq!(decoded.width(), w);
    assert_eq!(decoded.height(), h);
    assert_eq!(decoded.valid_w(), w);
    assert_eq!(decoded.valid_h(), h);
    assert_eq!(decoded.data(), f32_bytes.as_slice());

    // R8Uint and R16Uint with gutter / partial valid region.
    let u8_tile = DecodedTile::try_with_valid_region(
        18,
        18,
        16,
        16,
        1,
        PixelFormat::R8Uint,
        vec![7u8; 18 * 18],
    )
    .expect("u8 tile");
    let u8_blob = encode_lz4_raw_tile(&u8_tile, MAX_CACHED_TILE_DECODED_BYTES).expect("encode u8");
    let u8_dec = decode_lz4_raw_tile(&u8_blob, PixelFormat::R8Uint, MAX_CACHED_TILE_DECODED_BYTES)
        .expect("decode u8");
    assert_eq!(
        (u8_dec.valid_w(), u8_dec.valid_h(), u8_dec.gutter()),
        (16, 16, 1)
    );
    assert_eq!(u8_dec.data(), u8_tile.data());

    let mut u16_bytes = Vec::with_capacity(16 * 16 * 2);
    for i in 0u16..(16 * 16) {
        u16_bytes.extend_from_slice(&(i * 3).to_ne_bytes());
    }
    let u16_tile =
        DecodedTile::try_new(16, 16, PixelFormat::R16Uint, u16_bytes.clone()).expect("u16");
    let u16_blob =
        encode_lz4_raw_tile(&u16_tile, MAX_CACHED_TILE_DECODED_BYTES).expect("encode u16");
    let u16_dec = decode_lz4_raw_tile(
        &u16_blob,
        PixelFormat::R16Uint,
        MAX_CACHED_TILE_DECODED_BYTES,
    )
    .expect("decode u16");
    assert_eq!(u16_dec.data(), u16_bytes.as_slice());
}

#[test]
fn lz4_raw_enforces_header_bounds_format_and_corruption_guards() {
    let rgba_tile =
        DecodedTile::try_new(4, 4, PixelFormat::Rgba8UnormSrgb, vec![0u8; 64]).expect("rgba");
    assert!(matches!(
        encode_lz4_raw_tile(&rgba_tile, MAX_CACHED_TILE_DECODED_BYTES),
        Err(RasterError::Encode(_))
    ));

    let small = DecodedTile::try_new(8, 8, PixelFormat::R32Float, vec![0u8; 256]).expect("ok");
    assert!(matches!(
        encode_lz4_raw_tile(&small, 128),
        Err(RasterError::LimitExceeded { .. })
    ));
    let blob = encode_lz4_raw_tile(&small, MAX_CACHED_TILE_DECODED_BYTES).expect("encode");

    // Format mismatch rejected.
    assert!(
        decode_lz4_raw_tile(&blob, PixelFormat::R8Uint, MAX_CACHED_TILE_DECODED_BYTES).is_err()
    );

    // Oversized crafted header rejected BEFORE allocation.
    let mut bomb = Vec::with_capacity(HEADER_LEN + 4);
    bomb.extend_from_slice(&MAGIC);
    bomb.push(VERSION);
    bomb.push(1); // R32Float
    bomb.push(0);
    bomb.push(FLAG_BYTE_SHUFFLED);
    bomb.extend_from_slice(&10_000u32.to_le_bytes());
    bomb.extend_from_slice(&10_000u32.to_le_bytes());
    bomb.extend_from_slice(&10_000u32.to_le_bytes());
    bomb.extend_from_slice(&10_000u32.to_le_bytes());
    bomb.extend_from_slice(&[0u8; 4]);
    assert!(matches!(
        decode_lz4_raw_tile(&bomb, PixelFormat::R32Float, MAX_CACHED_TILE_DECODED_BYTES),
        Err(RasterError::LimitExceeded { .. })
    ));

    // Truncated payload rejected.
    assert!(
        decode_lz4_raw_tile(
            &blob[..HEADER_LEN],
            PixelFormat::R32Float,
            MAX_CACHED_TILE_DECODED_BYTES
        )
        .is_err()
    );

    // Bad magic, bad version, unknown flags, and overflowed valid_w + 2*gutter rejected.
    let mut bad_magic = blob.clone();
    bad_magic[0] = b'X';
    assert!(
        decode_lz4_raw_tile(
            &bad_magic,
            PixelFormat::R32Float,
            MAX_CACHED_TILE_DECODED_BYTES
        )
        .is_err()
    );

    let mut bad_ver = blob.clone();
    bad_ver[4] = VERSION + 1;
    assert!(
        decode_lz4_raw_tile(
            &bad_ver,
            PixelFormat::R32Float,
            MAX_CACHED_TILE_DECODED_BYTES
        )
        .is_err()
    );

    let mut bad_flags = blob.clone();
    bad_flags[7] = 0x80;
    assert!(
        decode_lz4_raw_tile(
            &bad_flags,
            PixelFormat::R32Float,
            MAX_CACHED_TILE_DECODED_BYTES
        )
        .is_err()
    );

    let mut bad_geom = blob.clone();
    bad_geom[6] = 1; // gutter = 1 while valid_w == width == 8
    assert!(matches!(
        decode_lz4_raw_tile(
            &bad_geom,
            PixelFormat::R32Float,
            MAX_CACHED_TILE_DECODED_BYTES
        ),
        Err(RasterError::InvalidDimensions { .. })
    ));

    // Unshuffled (flags = 0) multi-byte payload also decodes cleanly.
    let raw_f32: Vec<u8> = [1.5f32, -2.25f32, f32::NAN, 42.0f32]
        .into_iter()
        .flat_map(f32::to_ne_bytes)
        .collect();
    let comp = lz4_flex::block::compress(&raw_f32);
    let mut unshuffled = Vec::with_capacity(HEADER_LEN + comp.len());
    unshuffled.extend_from_slice(&MAGIC);
    unshuffled.push(VERSION);
    unshuffled.push(1);
    unshuffled.push(0);
    unshuffled.push(0); // flags = 0 (no shuffle)
    unshuffled.extend_from_slice(&2u32.to_le_bytes());
    unshuffled.extend_from_slice(&2u32.to_le_bytes());
    unshuffled.extend_from_slice(&2u32.to_le_bytes());
    unshuffled.extend_from_slice(&2u32.to_le_bytes());
    unshuffled.extend_from_slice(&comp);
    let dec = decode_lz4_raw_tile(
        &unshuffled,
        PixelFormat::R32Float,
        MAX_CACHED_TILE_DECODED_BYTES,
    )
    .expect("unshuffled decode");
    assert_eq!(dec.data(), raw_f32.as_slice());

    // FLAG_DELTA_U16 on non-R16Uint format must be rejected.
    let mut bad_delta_fmt = blob.clone();
    bad_delta_fmt[7] = FLAG_BYTE_SHUFFLED | FLAG_DELTA_U16;
    assert!(
        decode_lz4_raw_tile(
            &bad_delta_fmt,
            PixelFormat::R32Float,
            MAX_CACHED_TILE_DECODED_BYTES
        )
        .is_err()
    );
}

#[test]
fn lz4_raw_u16_delta_shuffle_round_trips_extremes_and_crushes_r32f_disk_size() {
    // 1. Full 0..=65535 extreme jumps & wraparound round-trip losslessly.
    let (ew, eh) = (37u32, 29u32);
    let mut extreme = Vec::with_capacity((ew * eh * 2) as usize);
    let pattern = [0u16, 65535, 32768, 32767, 1, 65534, 16384, 49152, 0];
    for i in 0..(ew * eh) as usize {
        let v = pattern[i % pattern.len()].wrapping_add((i as u16).wrapping_mul(13));
        extreme.extend_from_slice(&v.to_ne_bytes());
    }
    let ext_tile =
        DecodedTile::try_new(ew, eh, PixelFormat::R16Uint, extreme.clone()).expect("ext");
    let ext_blob =
        encode_lz4_raw_tile(&ext_tile, MAX_CACHED_TILE_DECODED_BYTES).expect("encode ext");
    assert_eq!(ext_blob[7], FLAG_BYTE_SHUFFLED | FLAG_DELTA_U16);
    let ext_dec = decode_lz4_raw_tile(
        &ext_blob,
        PixelFormat::R16Uint,
        MAX_CACHED_TILE_DECODED_BYTES,
    )
    .expect("decode ext");
    assert_eq!(ext_dec.data(), extreme.as_slice());

    // 2. Legacy FLAG_BYTE_SHUFFLED-only R16Uint blob still decodes cleanly.
    let legacy_shuffled = byte_shuffle(&extreme, 2);
    let legacy_comp = lz4_flex::block::compress(&legacy_shuffled);
    let mut legacy_blob = Vec::with_capacity(HEADER_LEN + legacy_comp.len());
    legacy_blob.extend_from_slice(&MAGIC);
    legacy_blob.push(VERSION);
    legacy_blob.push(3); // R16Uint
    legacy_blob.push(0);
    legacy_blob.push(FLAG_BYTE_SHUFFLED);
    legacy_blob.extend_from_slice(&ew.to_le_bytes());
    legacy_blob.extend_from_slice(&eh.to_le_bytes());
    legacy_blob.extend_from_slice(&ew.to_le_bytes());
    legacy_blob.extend_from_slice(&eh.to_le_bytes());
    legacy_blob.extend_from_slice(&legacy_comp);
    let legacy_dec = decode_lz4_raw_tile(
        &legacy_blob,
        PixelFormat::R16Uint,
        MAX_CACHED_TILE_DECODED_BYTES,
    )
    .expect("legacy r16u decode");
    assert_eq!(legacy_dec.data(), extreme.as_slice());

    // 3. Synthetic 512x512 Sentinel-2 L2A optical reflectance tile: smooth terrain
    //    waves + low-amplitude vegetation texture + nodata=0 collar, compared
    //    directly against equivalent R32Float (`dn * 0.0001 - 0.1`) blob.
    let (w, h) = (512u32, 512u32);
    let mut u16_bytes = Vec::with_capacity((w * h * 2) as usize);
    let mut f32_bytes = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let dn: u16 = if x < 16 || y < 16 {
                0 // nodata collar
            } else {
                let fx = f64::from(x) / 64.0;
                let fy = f64::from(y) / 64.0;
                let base = 2400.0 + 900.0 * fx.sin() * fy.cos() + 250.0 * (fx * 2.5 + fy).sin();
                // Deterministic low-amplitude 1..=3 DN micro-texture.
                let tex = ((x.wrapping_mul(31) ^ y.wrapping_mul(17)) & 3) as f64;
                (base + tex).round().clamp(1.0, 12000.0) as u16
            };
            u16_bytes.extend_from_slice(&dn.to_ne_bytes());
            let phys = if dn == 0 {
                f32::NAN
            } else {
                f32::from(dn).mul_add(0.0001, -0.1)
            };
            f32_bytes.extend_from_slice(&phys.to_ne_bytes());
        }
    }
    let u16_tile =
        DecodedTile::try_new(w, h, PixelFormat::R16Uint, u16_bytes.clone()).expect("u16 512");
    let f32_tile = DecodedTile::try_new(w, h, PixelFormat::R32Float, f32_bytes).expect("f32 512");

    let u16_blob = encode_lz4_raw_tile(&u16_tile, MAX_CACHED_TILE_DECODED_BYTES).expect("enc u16");
    let f32_blob = encode_lz4_raw_tile(&f32_tile, MAX_CACHED_TILE_DECODED_BYTES).expect("enc f32");

    let u16_dec = decode_lz4_raw_tile(
        &u16_blob,
        PixelFormat::R16Uint,
        MAX_CACHED_TILE_DECODED_BYTES,
    )
    .expect("dec u16");
    assert_eq!(u16_dec.data(), u16_bytes.as_slice());

    // Delta + zigzag + 2-byte shuffle + LZ4 on optical u16 should be >= 3x smaller
    // than byte-shuffled R32Float (which carries IEEE-754 `dn * 0.0001` mantissa noise).
    assert!(
        u16_blob.len() * 3 <= f32_blob.len(),
        "expected R16Uint blob ({} B) to be >= 3x smaller than R32Float blob ({} B) (ratio {:.2}x)",
        u16_blob.len(),
        f32_blob.len(),
        (f32_blob.len() as f64) / (u16_blob.len() as f64),
    );
}

#[test]
fn lz4_raw_u16_delta_edge_dimensions_and_flag_rejections() {
    // 1. Edge dimensions: 1x1, 1x17, 17x1, and non-power-of-two 511x512.
    for &(w, h) in &[(1u32, 1u32), (1, 17), (17, 1), (511, 512)] {
        let count = (w as usize) * (h as usize);
        let mut raw = Vec::with_capacity(count * 2);
        for i in 0..count {
            let v = ((i as u32).wrapping_mul(397) ^ ((i as u32) >> 3)) as u16;
            raw.extend_from_slice(&v.to_ne_bytes());
        }
        let tile = DecodedTile::try_new(w, h, PixelFormat::R16Uint, raw.clone()).expect("tile");
        let blob = encode_lz4_raw_tile(&tile, MAX_CACHED_TILE_DECODED_BYTES).expect("encode");
        assert_eq!(
            blob[7],
            FLAG_BYTE_SHUFFLED | FLAG_DELTA_U16,
            "R16Uint ({w}x{h}) must emit FLAG_BYTE_SHUFFLED | FLAG_DELTA_U16"
        );
        let dec = decode_lz4_raw_tile(&blob, PixelFormat::R16Uint, MAX_CACHED_TILE_DECODED_BYTES)
            .expect("decode");
        assert_eq!((dec.width(), dec.height()), (w, h));
        assert_eq!(
            dec.data(),
            raw.as_slice(),
            "round-trip mismatch for {w}x{h}"
        );
    }

    // 2. Reject FLAG_DELTA_U16 without FLAG_BYTE_SHUFFLED on R16Uint.
    let u16_tile =
        DecodedTile::try_new(4, 4, PixelFormat::R16Uint, vec![0u8; 4 * 4 * 2]).expect("u16");
    let mut delta_without_shuffle =
        encode_lz4_raw_tile(&u16_tile, MAX_CACHED_TILE_DECODED_BYTES).expect("encode u16");
    delta_without_shuffle[7] = FLAG_DELTA_U16;
    assert!(
        decode_lz4_raw_tile(
            &delta_without_shuffle,
            PixelFormat::R16Uint,
            MAX_CACHED_TILE_DECODED_BYTES
        )
        .is_err(),
        "FLAG_DELTA_U16 without FLAG_BYTE_SHUFFLED must be rejected"
    );

    // 3. Reject FLAG_DELTA_U16 on R8Uint (with or without FLAG_BYTE_SHUFFLED).
    let u8_tile = DecodedTile::try_new(4, 4, PixelFormat::R8Uint, vec![7u8; 16]).expect("u8");
    let u8_blob = encode_lz4_raw_tile(&u8_tile, MAX_CACHED_TILE_DECODED_BYTES).expect("encode u8");
    for bad_flags in [FLAG_DELTA_U16, FLAG_BYTE_SHUFFLED | FLAG_DELTA_U16] {
        let mut bad_u8 = u8_blob.clone();
        bad_u8[7] = bad_flags;
        assert!(
            decode_lz4_raw_tile(&bad_u8, PixelFormat::R8Uint, MAX_CACHED_TILE_DECODED_BYTES)
                .is_err(),
            "FLAG_DELTA_U16 (flags=0x{bad_flags:02x}) on R8Uint must be rejected"
        );
    }
}
