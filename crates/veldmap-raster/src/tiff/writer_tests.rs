use std::io::Cursor;
use std::sync::Arc;

use tiff::decoder::{Decoder, DecodingResult};
use veldmap_core::budget::{DecodeBudgetTracker, MemoryBudget};
use veldmap_core::geo::{CrsSpec, Datum, Ellipsoid, Frame, FrameExportGeoref};
use veldmap_core::io::testing::MemoryByteSource;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::SourceFingerprint;

use crate::pipeline::{
    ChunkCachePolicy, DecodeContext, PixelRect, RasterSource, RegionChunkValues, SharedChunkCache,
    frame_from_description, stream_spec_for_band,
};
use crate::tiff::TiffSource;
use crate::tiff::tag_ids::{SAMPLE_FORMAT_IEEE_FP, TAG_GEO_KEY_DIRECTORY};

use super::*;

fn make_test_pixels(width: u32, height: u32) -> Vec<f32> {
    let mut out = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        for x in 0..width {
            if (x + y) % 17 == 0 {
                out.push(f32::NAN);
            } else {
                let v = -1.25 + (x as f32) * 0.03125 + (y as f32) * 0.125;
                out.push(v);
            }
        }
    }
    out
}

fn write_all_strips(spec: Float32GeoTiffSpec, pixels: &[f32]) -> Vec<u8> {
    let mut writer =
        Float32GeoTiffWriter::new(Cursor::new(Vec::new()), spec.clone()).expect("writer new");
    let rps = spec.effective_rows_per_strip();
    let w = spec.width as usize;
    for strip_idx in 0..spec.strip_count() {
        let rows = spec.rows_in_strip(strip_idx).expect("rows") as usize;
        let start_row = (strip_idx * rps) as usize;
        let slice = &pixels[start_row * w..(start_row + rows) * w];
        writer.write_strip(slice).expect("write strip");
    }
    writer.finish().expect("finish").into_inner()
}

fn assert_pixels_equal(actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len());
    for (i, (&a, &b)) in actual.iter().zip(expected.iter()).enumerate() {
        if b.is_nan() {
            assert!(a.is_nan(), "pixel {i}: expected NaN, got {a}");
        } else {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "pixel {i}: exact IEEE-754 mismatch ({a} vs {b})"
            );
        }
    }
}

fn read_via_tiff_source(bytes: &[u8]) -> (TiffSource, Vec<f32>) {
    let src: Arc<dyn veldmap_core::io::ByteSource> =
        Arc::new(MemoryByteSource::new(bytes.to_vec().into()));
    let budget = MemoryBudget::for_host_ram(1024 * 1024 * 1024);
    let cancel = CancelToken::new();
    let tiff = TiffSource::open(
        src,
        SourceFingerprint::from_digest([7u8; 32]),
        &budget,
        &cancel,
    )
    .expect("TiffSource::open");
    let desc = tiff.description();
    let sci_band = desc
        .bands
        .iter()
        .find(|b| b.pixel_format == veldmap_core::tile::PixelFormat::R32Float)
        .expect("scientific R32Float band");
    let spec = stream_spec_for_band(sci_band.band_key, sci_band.pixel_format);
    let chunk_cache = SharedChunkCache::new(64 * 1024 * 1024);
    let tracker = DecodeBudgetTracker::new(64 * 1024 * 1024);
    let ctx = DecodeContext::new(&chunk_cache, &tracker, &budget, &cancel);
    let plan = tiff
        .plan_region_chunks(spec, PixelRect::new(0, 0, desc.width, desc.height))
        .expect("plan_region_chunks");
    let mut out = vec![0.0_f32; (desc.width * desc.height) as usize];
    for entry in plan {
        let chunk = tiff
            .read_region_chunk(spec, entry.chunk_index, ChunkCachePolicy::ReadOnly, &ctx)
            .expect("read_region_chunk");
        let RegionChunkValues::ScalarF64(vals) = chunk.values else {
            panic!("expected ScalarF64 chunk");
        };
        for row in 0..chunk.rect.height {
            let dst_y = (chunk.rect.y0 + row) as usize;
            let dst_x = chunk.rect.x0 as usize;
            let rw = chunk.rect.width as usize;
            let src_row = &vals[(row as usize) * rw..(row as usize + 1) * rw];
            for (dx, &v) in src_row.iter().enumerate() {
                out[dst_y * (desc.width as usize) + dst_x + dx] = v as f32;
            }
        }
    }
    (tiff, out)
}

fn read_via_external_tiff_crate_uncompressed(bytes: &[u8]) -> Vec<f32> {
    let mut decoder = Decoder::new(Cursor::new(bytes)).expect("tiff::Decoder::new");
    let res = decoder.read_image().expect("tiff::Decoder::read_image");
    match res {
        DecodingResult::F32(v) => v,
        other => panic!("expected DecodingResult::F32, got {other:?}"),
    }
}

fn verify_ifd_via_external_tiff_crate(
    bytes: &[u8],
    expected_w: u32,
    expected_h: u32,
    expected_compression: u16,
    expected_predictor: Option<u16>,
) {
    let mut decoder = Decoder::new(Cursor::new(bytes)).expect("tiff::Decoder::new");
    assert_eq!(
        decoder.dimensions().expect("dimensions"),
        (expected_w, expected_h)
    );
    let comp = decoder
        .get_tag_u32(tiff::tags::Tag::Compression)
        .expect("Compression tag");
    assert_eq!(comp, u32::from(expected_compression));
    let sf = decoder
        .get_tag_u32(tiff::tags::Tag::SampleFormat)
        .expect("SampleFormat tag");
    assert_eq!(sf, u32::from(SAMPLE_FORMAT_IEEE_FP));
    if let Some(pred) = expected_predictor {
        let actual_pred = decoder
            .get_tag_u32(tiff::tags::Tag::Predictor)
            .expect("Predictor tag");
        assert_eq!(actual_pred, u32::from(pred));
    }
    // Verify GeoKeyDirectoryTag (34735) is readable and has strictly ascending unique key IDs.
    let geokeys = decoder
        .get_tag_u32_vec(tiff::tags::Tag::Unknown(TAG_GEO_KEY_DIRECTORY))
        .expect("GeoKeyDirectoryTag");
    assert!(geokeys.len() >= 8 && geokeys[0] == 1 && geokeys[1] == 1);
    let key_count = geokeys[3] as usize;
    assert_eq!(geokeys.len(), 4 + key_count * 4);
    let mut prev_id = 0u32;
    for k in 0..key_count {
        let key_id = geokeys[4 + k * 4];
        assert!(
            key_id > prev_id,
            "GeoKey IDs must be strictly ascending without duplicates: {prev_id} then {key_id}"
        );
        prev_id = key_id;
    }
}

#[test]
fn predictor3_row_encoder_matches_tiff_tn3_golden_bytes() {
    // [1.0, 2.0]: BE [3F 80 00 00], [40 00 00 00]
    // Plane shuffle -> [3F 40 | 80 00 | 00 00 | 00 00]
    // Stride-1 diff -> [3F 01 40 80 00 00 00 00]
    let mut out = [0u8; 8];
    apply_floating_point_predictor_row_f32(&[1.0_f32, 2.0_f32], &mut out);
    assert_eq!(out, [0x3F, 0x01, 0x40, 0x80, 0x00, 0x00, 0x00, 0x00]);

    // [0x3F9E0652, 0xC0490FDB]: exercises all 4 mantissa/exponent byte planes & wrap-around.
    let src = [f32::from_bits(0x3F9E_0652), f32::from_bits(0xC049_0FDB)];
    apply_floating_point_predictor_row_f32(&src, &mut out);
    assert_eq!(out, [0x3F, 0x81, 0xDE, 0xAB, 0xBD, 0x09, 0x43, 0x89]);
}

#[test]
fn round_trip_deflate_predictor3_utm_via_both_decoders() {
    let width = 37;
    let height = 29;
    let pixels = make_test_pixels(width, height);
    let affine = [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_250_000.0];
    let spec = Float32GeoTiffSpec {
        width,
        height,
        rows_per_strip: 8,
        compression: GeoTiffCompression::Deflate,
        use_predictor3: true,
        raster_type: GeoTiffRasterType::PixelIsArea,
        pixel_affine: affine,
        crs: ExportCrs::ProjectedEpsg {
            code: 32637,
            label: "EPSG:32637".to_string(),
        },
        nodata: Some(f32::NAN),
        units: Some("index".to_string()),
        description: Some("NDVI".to_string()),
    };

    let bytes = write_all_strips(spec, &pixels);
    let (source, our_pixels) = read_via_tiff_source(&bytes);
    assert_pixels_equal(&our_pixels, &pixels);
    let desc = source.description();
    let sci_band = desc
        .bands
        .iter()
        .find(|b| b.pixel_format == veldmap_core::tile::PixelFormat::R32Float)
        .expect("R32Float band");
    assert_eq!(sci_band.name.as_deref(), Some("NDVI"));
    assert_eq!(sci_band.units.as_deref(), Some("index"));
    assert!(sci_band.nodata.is_some_and(f64::is_nan));

    let frame = frame_from_description(desc).expect("frame_from_description");
    let FrameExportGeoref::Affine {
        crs,
        pixel_affine: recovered_affine,
    } = frame.export_georef(width, height)
    else {
        panic!("expected Affine georef");
    };
    assert!(matches!(crs, ExportCrs::ProjectedEpsg { code: 32637, .. }));
    for (a, b) in recovered_affine.iter().zip(affine.iter()) {
        assert!((a - b).abs() < 1e-9, "affine mismatch: {a} vs {b}");
    }

    verify_ifd_via_external_tiff_crate(
        &bytes,
        width,
        height,
        COMPRESSION_DEFLATE,
        Some(PREDICTOR_FLOATING_POINT),
    );
}

#[test]
fn round_trip_zstd_and_uncompressed_modes() {
    let width = 23;
    let height = 19;
    let pixels = make_test_pixels(width, height);
    for (compression, use_predictor3) in [
        (GeoTiffCompression::Zstd, true),
        (GeoTiffCompression::None, false),
        (GeoTiffCompression::Deflate, false),
    ] {
        let spec = Float32GeoTiffSpec {
            width,
            height,
            rows_per_strip: 7,
            compression,
            use_predictor3,
            raster_type: GeoTiffRasterType::PixelIsArea,
            pixel_affine: [100.0, 0.0, 4_000_000.0, 0.0, -100.0, 6_000_000.0],
            crs: ExportCrs::ProjectedEpsg {
                code: 3857,
                label: "EPSG:3857".to_string(),
            },
            nodata: Some(-9999.0),
            units: None,
            description: None,
        };
        let bytes = write_all_strips(spec, &pixels);
        let (source, our_pixels) = read_via_tiff_source(&bytes);
        assert_pixels_equal(&our_pixels, &pixels);
        let sci_band = source
            .description()
            .bands
            .iter()
            .find(|b| b.pixel_format == veldmap_core::tile::PixelFormat::R32Float)
            .expect("R32Float band");
        assert_eq!(sci_band.nodata, Some(-9999.0));
        verify_ifd_via_external_tiff_crate(
            &bytes,
            width,
            height,
            compression.tiff_code(),
            (use_predictor3 && !matches!(compression, GeoTiffCompression::None))
                .then_some(PREDICTOR_FLOATING_POINT),
        );
        if matches!(compression, GeoTiffCompression::None) {
            let ext_pixels = read_via_external_tiff_crate_uncompressed(&bytes);
            assert_pixels_equal(&ext_pixels, &pixels);
        }
    }
}

#[test]
fn round_trip_rotated_affine_and_pixel_is_point() {
    let width = 16;
    let height = 12;
    let pixels = make_test_pixels(width, height);
    // Rotated 30-degree affine in UTM 37N.
    let cos30 = 30.0_f64.to_radians().cos();
    let sin30 = 30.0_f64.to_radians().sin();
    let affine = [
        10.0 * cos30,
        -10.0 * sin30,
        450_000.0,
        10.0 * sin30,
        -10.0 * cos30,
        5_100_000.0,
    ];
    for raster_type in [
        GeoTiffRasterType::PixelIsArea,
        GeoTiffRasterType::PixelIsPoint,
    ] {
        let spec = Float32GeoTiffSpec {
            width,
            height,
            rows_per_strip: 6,
            compression: GeoTiffCompression::Deflate,
            use_predictor3: true,
            raster_type,
            pixel_affine: affine,
            crs: ExportCrs::ProjectedEpsg {
                code: 32637,
                label: "EPSG:32637".to_string(),
            },
            nodata: Some(f32::NAN),
            units: None,
            description: None,
        };
        let bytes = write_all_strips(spec, &pixels);
        let (source, our_pixels) = read_via_tiff_source(&bytes);
        assert_pixels_equal(&our_pixels, &pixels);
        let frame = frame_from_description(source.description()).expect("frame");
        let FrameExportGeoref::Affine {
            pixel_affine: recovered,
            ..
        } = frame.export_georef(width, height)
        else {
            panic!("expected Affine");
        };
        for (a, b) in recovered.iter().zip(affine.iter()) {
            assert!(
                (a - b).abs() < 1e-8,
                "{raster_type:?} rotated affine mismatch: {a} vs {b}"
            );
        }
    }
}

#[test]
fn round_trip_msk61_pseudo_epsg_never_truncates_to_u16() {
    // MSK-61 Zone 1 has regional pseudo-EPSG 6336101 (> u16::MAX).
    let crs_spec = CrsSpec::from_epsg(6_336_101).expect("MSK-61 zone 1");
    let affine = [5.0, 0.0, 1_320_000.0, 0.0, -5.0, 480_000.0];
    let orig_frame = Frame::from_crs_pixel_affine(&crs_spec, affine, 16, 16).expect("frame");
    let FrameExportGeoref::Affine {
        crs: export_crs,
        pixel_affine,
    } = orig_frame.export_georef(16, 16)
    else {
        panic!("expected Affine");
    };
    assert!(
        matches!(export_crs, ExportCrs::ProjectedTransverseMercator { .. }),
        "MSK-61 must emit ProjectedTransverseMercator, got {export_crs:?}"
    );
    assert!(
        export_crs.companion_wkt().is_some(),
        "MSK-61 must provide companion .prj WKT"
    );

    let pixels = make_test_pixels(16, 16);
    let bytes = write_all_strips(
        Float32GeoTiffSpec {
            width: 16,
            height: 16,
            rows_per_strip: 8,
            compression: GeoTiffCompression::Deflate,
            use_predictor3: true,
            raster_type: GeoTiffRasterType::PixelIsArea,
            pixel_affine,
            crs: export_crs,
            nodata: Some(f32::NAN),
            units: None,
            description: None,
        },
        &pixels,
    );
    verify_ifd_via_external_tiff_crate(
        &bytes,
        16,
        16,
        COMPRESSION_DEFLATE,
        Some(PREDICTOR_FLOATING_POINT),
    );

    // Re-open without any sidecar .prj: embedded user-defined TM GeoKeys
    // must reproduce identical WGS84 coordinates and Pulkovo 1942 WKT on re-export.
    let (source, _) = read_via_tiff_source(&bytes);
    let reopened = frame_from_description(source.description()).expect("reopened frame");
    for &(fx, fy) in &[(0.0, 0.0), (0.5, 0.5), (1.0, 1.0), (0.25, 0.75)] {
        let (lat0, lon0) = orig_frame.geodetic(fx, fy);
        let (lat1, lon1) = reopened.geodetic(fx, fy);
        assert!(
            (lat0 - lat1).abs() < 1e-8 && (lon0 - lon1).abs() < 1e-8,
            "MSK-61 round-trip drift at ({fx},{fy}): ({lat0},{lon0}) vs ({lat1},{lon1})"
        );
    }
    let FrameExportGeoref::Affine {
        crs: reopened_crs, ..
    } = reopened.export_georef(16, 16)
    else {
        panic!("expected reopened Affine");
    };
    let reopened_wkt = reopened_crs.companion_wkt().expect("reopened WKT");
    assert!(
        reopened_wkt.contains("Pulkovo_1942"),
        "reopened MSK-61 must preserve Pulkovo_1942 datum in WKT: {reopened_wkt}"
    );
}

#[test]
fn round_trip_geographic_wgs84_pulkovo42_global_and_pixel_is_point() {
    let width = 12;
    let height = 10;
    let pixels = make_test_pixels(width, height);
    let affine = [0.01, 0.0, 39.0, 0.0, -0.01, 47.5];

    for (crs, expected_code, raster_type) in [
        (
            ExportCrs::GeographicEpsg {
                code: 4326,
                label: "EPSG:4326".to_string(),
            },
            Some(4326u16),
            GeoTiffRasterType::PixelIsArea,
        ),
        (
            ExportCrs::GeographicEpsg {
                code: 4326,
                label: "EPSG:4326".to_string(),
            },
            Some(4326u16),
            GeoTiffRasterType::PixelIsPoint,
        ),
        (
            ExportCrs::GeographicEpsg {
                code: 4284,
                label: "EPSG:4284".to_string(),
            },
            Some(4284u16),
            GeoTiffRasterType::PixelIsArea,
        ),
    ] {
        let bytes = write_all_strips(
            Float32GeoTiffSpec {
                width,
                height,
                rows_per_strip: 5,
                compression: GeoTiffCompression::Deflate,
                use_predictor3: true,
                raster_type,
                pixel_affine: affine,
                crs,
                nodata: Some(f32::NAN),
                units: None,
                description: None,
            },
            &pixels,
        );
        let (source, our_pixels) = read_via_tiff_source(&bytes);
        assert_pixels_equal(&our_pixels, &pixels);
        let frame = frame_from_description(source.description()).expect("frame");
        let FrameExportGeoref::Affine {
            crs: recovered_crs,
            pixel_affine: recovered_affine,
        } = frame.export_georef(width, height)
        else {
            panic!("expected Affine");
        };
        match recovered_crs {
            ExportCrs::GeographicEpsg { code, .. } => assert_eq!(Some(code), expected_code),
            other => panic!("expected GeographicEpsg, got {other:?}"),
        }
        for (a, b) in recovered_affine.iter().zip(affine.iter()) {
            assert!((a - b).abs() < 1e-9, "geo affine mismatch: {a} vs {b}");
        }
    }

    // Global 360-degree EPSG:4326 GeoTIFF must round-trip cleanly without
    // falsely falling back to DenseTieGrid.
    let gw = 36;
    let gh = 18;
    let global_affine = [10.0, 0.0, -180.0, 0.0, -10.0, 90.0];
    let global_pixels = make_test_pixels(gw, gh);
    let global_bytes = write_all_strips(
        Float32GeoTiffSpec {
            width: gw,
            height: gh,
            rows_per_strip: 9,
            compression: GeoTiffCompression::Deflate,
            use_predictor3: true,
            raster_type: GeoTiffRasterType::PixelIsArea,
            pixel_affine: global_affine,
            crs: ExportCrs::GeographicEpsg {
                code: 4326,
                label: "EPSG:4326".to_string(),
            },
            nodata: Some(f32::NAN),
            units: None,
            description: None,
        },
        &global_pixels,
    );
    let (global_src, _) = read_via_tiff_source(&global_bytes);
    let global_frame = frame_from_description(global_src.description()).expect("global frame");
    match global_frame.export_georef(gw, gh) {
        FrameExportGeoref::Affine {
            crs: ExportCrs::GeographicEpsg { code: 4326, .. },
            pixel_affine,
        } => {
            for (a, b) in pixel_affine.iter().zip(global_affine.iter()) {
                assert!((a - b).abs() < 1e-8, "global geo mismatch: {a} vs {b}");
            }
        }
        other => panic!("expected global Affine georef, got {other:?}"),
    }
}

#[test]
fn round_trip_spherical_datum_and_validation_guardrails() {
    // Spherical custom geographic datum (flattening == 0.0) must emit
    // GeogSemiMinorAxisGeoKey (2058) so TiffSource recovers flattening == 0.0.
    let sphere_datum = Datum::from_towgs84(
        Ellipsoid {
            semi_major_m: 6_371_000.0,
            flattening: 0.0,
        },
        [0.0; 7],
    );
    let pixels = vec![42.0_f32; 16];
    let bytes = write_all_strips(
        Float32GeoTiffSpec {
            width: 4,
            height: 4,
            rows_per_strip: 4,
            compression: GeoTiffCompression::Deflate,
            use_predictor3: true,
            raster_type: GeoTiffRasterType::PixelIsArea,
            pixel_affine: [0.1, 0.0, 10.0, 0.0, -0.1, 50.0],
            crs: ExportCrs::GeographicCustom {
                datum: Some(sphere_datum),
                label: "Sphere 6371km".to_string(),
                wkt: None,
            },
            nodata: Some(f32::NAN),
            units: None,
            description: None,
        },
        &pixels,
    );
    verify_ifd_via_external_tiff_crate(
        &bytes,
        4,
        4,
        COMPRESSION_DEFLATE,
        Some(PREDICTOR_FLOATING_POINT),
    );
    let (src, _) = read_via_tiff_source(&bytes);
    let frame = frame_from_description(src.description()).expect("spherical frame");
    match frame.export_georef(4, 4) {
        FrameExportGeoref::Affine {
            crs: ExportCrs::GeographicCustom { datum: Some(d), .. },
            ..
        } => {
            assert!((d.ellipsoid.semi_major_m - 6_371_000.0).abs() < 1e-3);
            assert_eq!(d.ellipsoid.flattening, 0.0);
        }
        other => panic!("expected GeographicCustom with spherical datum, got {other:?}"),
    }

    // Infinite nodata must be rejected cleanly.
    let bad_nodata = Float32GeoTiffSpec {
        width: 4,
        height: 4,
        rows_per_strip: 4,
        compression: GeoTiffCompression::Deflate,
        use_predictor3: true,
        raster_type: GeoTiffRasterType::PixelIsArea,
        pixel_affine: [1.0, 0.0, 0.0, 0.0, -1.0, 4.0],
        crs: ExportCrs::ProjectedEpsg {
            code: 3857,
            label: "EPSG:3857".to_string(),
        },
        nodata: Some(f32::INFINITY),
        units: None,
        description: None,
    };
    assert!(Float32GeoTiffWriter::new(Cursor::new(Vec::new()), bad_nodata).is_err());

    // Unexportable ProjectedUserDefined / GeographicCustom without WKT or datum must be rejected.
    for crs in [
        ExportCrs::ProjectedUserDefined {
            label: "Unknown Custom Proj".to_string(),
            wkt: None,
        },
        ExportCrs::GeographicCustom {
            datum: None,
            label: "Unknown Custom Geog".to_string(),
            wkt: None,
        },
    ] {
        let spec = Float32GeoTiffSpec {
            width: 4,
            height: 4,
            rows_per_strip: 4,
            compression: GeoTiffCompression::Deflate,
            use_predictor3: true,
            raster_type: GeoTiffRasterType::PixelIsArea,
            pixel_affine: [1.0, 0.0, 0.0, 0.0, -1.0, 4.0],
            crs,
            nodata: Some(f32::NAN),
            units: None,
            description: None,
        };
        assert!(Float32GeoTiffWriter::new(Cursor::new(Vec::new()), spec).is_err());
    }

    // Excessive strip count must be rejected before allocating strip tables.
    let huge_strips = Float32GeoTiffSpec {
        width: 1,
        height: MAX_CLASSIC_TIFF_STRIPS + 1,
        rows_per_strip: 1,
        compression: GeoTiffCompression::Deflate,
        use_predictor3: true,
        raster_type: GeoTiffRasterType::PixelIsArea,
        pixel_affine: [1.0, 0.0, 0.0, 0.0, -1.0, 10.0],
        crs: ExportCrs::ProjectedEpsg {
            code: 3857,
            label: "EPSG:3857".to_string(),
        },
        nodata: Some(f32::NAN),
        units: None,
        description: None,
    };
    assert!(Float32GeoTiffWriter::new(Cursor::new(Vec::new()), huge_strips).is_err());
}

#[test]
fn classic_tiff_u32_offset_overflow_rejected_cleanly() {
    let spec = Float32GeoTiffSpec {
        width: 16,
        height: 16,
        rows_per_strip: 8,
        compression: GeoTiffCompression::None,
        use_predictor3: false,
        raster_type: GeoTiffRasterType::PixelIsArea,
        pixel_affine: [1.0, 0.0, 0.0, 0.0, -1.0, 16.0],
        crs: ExportCrs::ProjectedEpsg {
            code: 3857,
            label: "EPSG:3857".to_string(),
        },
        nodata: Some(f32::NAN),
        units: None,
        description: None,
    };
    let mut writer = Float32GeoTiffWriter::new(Cursor::new(Vec::new()), spec)
        .expect("writer")
        .with_max_file_offset(256);
    let strip = vec![1.0_f32; 16 * 8];
    let err = writer
        .write_strip(&strip)
        .expect_err("must reject strip exceeding Classic TIFF u32 limit");
    assert!(
        matches!(err, RasterError::Encode(ref msg) if msg.contains("Classic TIFF")),
        "unexpected error: {err:?}"
    );
}
