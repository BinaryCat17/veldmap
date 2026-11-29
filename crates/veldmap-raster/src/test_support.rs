//! Synthetic raster fixture helpers shared across workspace tests.

use std::fs::File;
use std::io;
use std::path::Path;

use ::tiff::encoder::TiffEncoder;
use ::tiff::tags::Tag;
use veldmap_core::tile::{RASTER_TILE_SIZE, level_count};

fn tiff_io_err(err: ::tiff::TiffError) -> io::Error {
    io::Error::other(err)
}

fn write_utm37n_geotags<W: io::Write + io::Seek, K: ::tiff::encoder::TiffKind>(
    dir: &mut ::tiff::encoder::DirectoryEncoder<'_, W, K>,
) -> io::Result<()> {
    write_utm37n_geotags_scaled(dir, 10.0)
}

fn write_cog_level(
    enc: &mut TiffEncoder<&mut File>,
    w: u32,
    h: u32,
    tile: u32,
    rgb: [u8; 3],
    is_base: bool,
) -> io::Result<()> {
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageWidth, w).map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageLength, h).map_err(tiff_io_err)?;
    dir.write_tag(Tag::BitsPerSample, &[8u16, 8, 8][..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::Compression, 1u16).map_err(tiff_io_err)?;
    dir.write_tag(Tag::PhotometricInterpretation, 2u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SamplesPerPixel, 3u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::PlanarConfiguration, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileWidth, tile).map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileLength, tile).map_err(tiff_io_err)?;
    if !is_base {
        dir.write_tag(Tag::NewSubfileType, 1u32)
            .map_err(tiff_io_err)?;
    }
    let cols = w.div_ceil(tile);
    let rows = h.div_ceil(tile);
    let tile_pixels = (tile as usize).saturating_mul(tile as usize);
    let mut tile_bytes = Vec::with_capacity(tile_pixels.saturating_mul(3));
    for _ in 0..tile_pixels {
        tile_bytes.extend_from_slice(&rgb);
    }
    let tile_len = u32::try_from(tile_bytes.len())
        .map_err(|_| io::Error::other("tile byte count overflow"))?;
    let total_tiles = (cols as usize).saturating_mul(rows as usize);
    let mut offsets = Vec::with_capacity(total_tiles);
    let mut counts = Vec::with_capacity(total_tiles);
    for _ in 0..total_tiles {
        let at = dir.write_data(&tile_bytes[..]).map_err(tiff_io_err)?;
        let off = u32::try_from(at).map_err(|_| io::Error::other("tile offset overflow"))?;
        offsets.push(off);
        counts.push(tile_len);
    }
    dir.write_tag(Tag::TileOffsets, &offsets[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileByteCounts, &counts[..])
        .map_err(tiff_io_err)?;
    if is_base {
        write_utm37n_geotags(&mut dir)?;
    }
    dir.finish().map_err(tiff_io_err)
}

/// Write a multi-level tiled GeoTIFF COG (`width x height`, `512 x 512` RGB8
/// tiles, `EPSG:32637`, `10 m/px` anchored at `(500_000, 5_250_000)`) to
/// `path` filled with solid `rgb`.
pub fn write_tiled_geotiff_cog(
    path: &Path,
    width: u32,
    height: u32,
    rgb: [u8; 3],
) -> io::Result<()> {
    let mut file = File::create(path)?;
    let mut enc = TiffEncoder::new(&mut file).map_err(tiff_io_err)?;
    let levels = level_count(width, height);
    let mut cur_w = width;
    let mut cur_h = height;
    for idx in 0..levels {
        write_cog_level(&mut enc, cur_w, cur_h, RASTER_TILE_SIZE, rgb, idx == 0)?;
        cur_w = cur_w.div_ceil(2);
        cur_h = cur_h.div_ceil(2);
    }
    Ok(())
}

/// Write a 4-band `U16` RGB+NIR GeoTIFF (`width x height`, `EPSG:32637`,
/// `10 m/px`, `ExtraSamples = 0`, `GDAL_METADATA` `SCALE`) filled with
/// constant `[r, g, b, nir]` samples.
pub fn write_rgbnir_u16_geotiff(
    path: &Path,
    width: u32,
    height: u32,
    samples: [u16; 4],
    scale: f64,
) -> io::Result<()> {
    let mut file = File::create(path)?;
    let mut enc = TiffEncoder::new(&mut file).map_err(tiff_io_err)?;
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageWidth, width).map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageLength, height)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::BitsPerSample, &[16u16, 16, 16, 16][..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::Compression, 1u16).map_err(tiff_io_err)?;
    dir.write_tag(Tag::PhotometricInterpretation, 2u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SamplesPerPixel, 4u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::ExtraSamples, &[0u16][..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::PlanarConfiguration, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::RowsPerStrip, height)
        .map_err(tiff_io_err)?;
    let pixels = (width as usize).saturating_mul(height as usize);
    let mut bytes = Vec::with_capacity(pixels.saturating_mul(8));
    for _ in 0..pixels {
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
    }
    let off = dir.write_data(&bytes[..]).map_err(tiff_io_err)?;
    dir.write_tag(Tag::StripOffsets, &[off as u32][..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::StripByteCounts, &[bytes.len() as u32][..])
        .map_err(tiff_io_err)?;
    write_utm37n_geotags(&mut dir)?;
    let xml = format!("<GDALMetadata><Item name=\"SCALE\">{scale}</Item></GDALMetadata>");
    dir.write_tag(Tag::Unknown(42112), xml.as_str())
        .map_err(tiff_io_err)?;
    dir.finish().map_err(tiff_io_err)
}

/// Write a 1-band `U8` Scene Classification Layer (`SCL`) GeoTIFF (`width x height`,
/// `EPSG:32637`, `10 m/px`) with `left_class` on the left half and `right_class`
/// on the right half.
pub fn write_scl_u8_geotiff(
    path: &Path,
    width: u32,
    height: u32,
    left_class: u8,
    right_class: u8,
) -> io::Result<()> {
    let mut file = File::create(path)?;
    let mut enc = TiffEncoder::new(&mut file).map_err(tiff_io_err)?;
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageWidth, width).map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageLength, height)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::BitsPerSample, 8u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::Compression, 1u16).map_err(tiff_io_err)?;
    dir.write_tag(Tag::PhotometricInterpretation, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SamplesPerPixel, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::RowsPerStrip, height)
        .map_err(tiff_io_err)?;
    let mut bytes = Vec::with_capacity((width as usize).saturating_mul(height as usize));
    for _y in 0..height {
        for x in 0..width {
            bytes.push(if x < width / 2 {
                left_class
            } else {
                right_class
            });
        }
    }
    let off = dir.write_data(&bytes[..]).map_err(tiff_io_err)?;
    dir.write_tag(Tag::StripOffsets, &[off as u32][..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::StripByteCounts, &[bytes.len() as u32][..])
        .map_err(tiff_io_err)?;
    write_utm37n_geotags(&mut dir)?;
    dir.finish().map_err(tiff_io_err)
}

fn write_utm37n_geotags_scaled<W: io::Write + io::Seek, K: ::tiff::encoder::TiffKind>(
    dir: &mut ::tiff::encoder::DirectoryEncoder<'_, W, K>,
    pixel_scale_m: f64,
) -> io::Result<()> {
    let geokeys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 1, 1025, 0, 1, 1, 3072, 0, 1, 32637];
    dir.write_tag(Tag::GeoKeyDirectoryTag, &geokeys[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(
        Tag::ModelPixelScaleTag,
        &[pixel_scale_m, pixel_scale_m, 0.0][..],
    )
    .map_err(tiff_io_err)?;
    dir.write_tag(
        Tag::ModelTiepointTag,
        &[0.0_f64, 0.0, 0.0, 500_000.0, 5_250_000.0, 0.0][..],
    )
    .map_err(tiff_io_err)
}

/// Write a single-band tiled `F32` GeoTIFF (`width x height`, `tile x tile`
/// tiles, `EPSG:32637`, `pixel_scale_m` m/px anchored at `(500_000, 5_250_000)`)
/// with per-pixel values produced by `pixel_fn(x, y)` and optional `GDAL_NODATA`
/// and `GDAL_METADATA` `(scale, offset, units)`.
#[expect(clippy::too_many_arguments, reason = "synthetic test fixture builder")]
pub fn write_tiled_f32_geotiff(
    path: &Path,
    width: u32,
    height: u32,
    tile: u32,
    pixel_scale_m: f64,
    nodata: Option<f32>,
    scale_offset: Option<(f64, f64, &str)>,
    mut pixel_fn: impl FnMut(u32, u32) -> f32,
) -> io::Result<()> {
    let mut file = File::create(path)?;
    let mut enc = TiffEncoder::new(&mut file).map_err(tiff_io_err)?;
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageWidth, width).map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageLength, height)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::BitsPerSample, 32u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SampleFormat, 3u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::Compression, 1u16).map_err(tiff_io_err)?;
    dir.write_tag(Tag::PhotometricInterpretation, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SamplesPerPixel, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::PlanarConfiguration, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileWidth, tile).map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileLength, tile).map_err(tiff_io_err)?;

    let cols = width.div_ceil(tile);
    let rows = height.div_ceil(tile);
    let mut offsets = Vec::with_capacity((cols * rows) as usize);
    let mut counts = Vec::with_capacity((cols * rows) as usize);
    for ty in 0..rows {
        for tx in 0..cols {
            let mut buf = Vec::with_capacity((tile as usize) * (tile as usize) * 4);
            for ly in 0..tile {
                let py = ty * tile + ly;
                for lx in 0..tile {
                    let px = tx * tile + lx;
                    let v = if px < width && py < height {
                        pixel_fn(px, py)
                    } else {
                        nodata.unwrap_or(f32::NAN)
                    };
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
            let off = dir.write_data(&buf[..]).map_err(tiff_io_err)?;
            offsets.push(off as u32);
            counts.push(buf.len() as u32);
        }
    }
    dir.write_tag(Tag::TileOffsets, &offsets[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileByteCounts, &counts[..])
        .map_err(tiff_io_err)?;
    write_utm37n_geotags_scaled(&mut dir, pixel_scale_m)?;
    if let Some(nd) = nodata {
        let s = format!("{nd}");
        dir.write_tag(Tag::Unknown(42113), s.as_str())
            .map_err(tiff_io_err)?;
    }
    if let Some((scale, offset, unit)) = scale_offset {
        let xml = format!(
            "<GDALMetadata><Item name=\"SCALE\">{scale}</Item><Item name=\"OFFSET\">{offset}</Item><Item name=\"UNITTYPE\">{unit}</Item></GDALMetadata>"
        );
        dir.write_tag(Tag::Unknown(42112), xml.as_str())
            .map_err(tiff_io_err)?;
    }
    dir.finish().map_err(tiff_io_err)
}

/// Write a single-band stripped `U32` GeoTIFF (`EPSG:32637`, `10 m/px`) for
/// testing native `f64` precision (`> 2^24`) and stripped `DecodeBudgetTracker`
/// / `CancelToken` region reading.
pub fn write_stripped_u32_geotiff(
    path: &Path,
    width: u32,
    height: u32,
    rows_per_strip: u32,
    mut pixel_fn: impl FnMut(u32, u32) -> u32,
) -> io::Result<()> {
    let mut file = File::create(path)?;
    let mut enc = TiffEncoder::new(&mut file).map_err(tiff_io_err)?;
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageWidth, width).map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageLength, height)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::BitsPerSample, 32u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SampleFormat, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::Compression, 1u16).map_err(tiff_io_err)?;
    dir.write_tag(Tag::PhotometricInterpretation, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SamplesPerPixel, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::RowsPerStrip, rows_per_strip)
        .map_err(tiff_io_err)?;

    let strips = height.div_ceil(rows_per_strip);
    let mut offsets = Vec::with_capacity(strips as usize);
    let mut counts = Vec::with_capacity(strips as usize);
    for s in 0..strips {
        let y0 = s * rows_per_strip;
        let y1 = (y0 + rows_per_strip).min(height);
        let mut buf = Vec::with_capacity(((y1 - y0) * width * 4) as usize);
        for py in y0..y1 {
            for px in 0..width {
                buf.extend_from_slice(&pixel_fn(px, py).to_le_bytes());
            }
        }
        let off = dir.write_data(&buf[..]).map_err(tiff_io_err)?;
        offsets.push(off as u32);
        counts.push(buf.len() as u32);
    }
    dir.write_tag(Tag::StripOffsets, &offsets[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::StripByteCounts, &counts[..])
        .map_err(tiff_io_err)?;
    write_utm37n_geotags(&mut dir)?;
    dir.finish().map_err(tiff_io_err)
}

/// Write a single-band tiled `U8` `SCL` GeoTIFF with custom `pixel_scale_m`
/// and explicit `GDAL_NODATA = 0` (matching ESA Sentinel-2 L2A COGs).
pub fn write_tiled_scl_u8_geotiff(
    path: &Path,
    width: u32,
    height: u32,
    tile: u32,
    pixel_scale_m: f64,
    mut pixel_fn: impl FnMut(u32, u32) -> u8,
) -> io::Result<()> {
    let mut file = File::create(path)?;
    let mut enc = TiffEncoder::new(&mut file).map_err(tiff_io_err)?;
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageWidth, width).map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageLength, height)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::BitsPerSample, 8u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::Compression, 1u16).map_err(tiff_io_err)?;
    dir.write_tag(Tag::PhotometricInterpretation, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SamplesPerPixel, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::PlanarConfiguration, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileWidth, tile).map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileLength, tile).map_err(tiff_io_err)?;

    let cols = width.div_ceil(tile);
    let rows = height.div_ceil(tile);
    let mut offsets = Vec::with_capacity((cols * rows) as usize);
    let mut counts = Vec::with_capacity((cols * rows) as usize);
    for ty in 0..rows {
        for tx in 0..cols {
            let mut buf = Vec::with_capacity((tile as usize) * (tile as usize));
            for ly in 0..tile {
                let py = ty * tile + ly;
                for lx in 0..tile {
                    let px = tx * tile + lx;
                    buf.push(if px < width && py < height {
                        pixel_fn(px, py)
                    } else {
                        0
                    });
                }
            }
            let off = dir.write_data(&buf[..]).map_err(tiff_io_err)?;
            offsets.push(off as u32);
            counts.push(buf.len() as u32);
        }
    }
    dir.write_tag(Tag::TileOffsets, &offsets[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileByteCounts, &counts[..])
        .map_err(tiff_io_err)?;
    write_utm37n_geotags_scaled(&mut dir, pixel_scale_m)?;
    dir.write_tag(Tag::Unknown(42113), "0")
        .map_err(tiff_io_err)?;
    dir.finish().map_err(tiff_io_err)
}

/// Build an in-memory tiled `F32` `EPSG:4326` `PixelIsPoint` `1°×1°` COP-DEM
/// style COG (`size × size` pixels with `tile × tile` tiles, `step = 1.0 / (size - 1)`
/// so pixel `0` lies on `lon_deg` / `lat_deg + 1` and pixel `size - 1` lies on
/// `lon_deg + 1` / `lat_deg`, matching COP-DEM GLO-30's `±0.5 px` overlap).
pub fn build_tiled_f32_epsg4326_point_cog_bytes(
    lat_deg: i16,
    lon_deg: i16,
    size: u32,
    tile: u32,
    elev_fn: impl Fn(f64, f64) -> f32,
) -> io::Result<Vec<u8>> {
    let mut cursor = io::Cursor::new(Vec::new());
    let mut enc = TiffEncoder::new(&mut cursor).map_err(tiff_io_err)?;
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageWidth, size).map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageLength, size).map_err(tiff_io_err)?;
    dir.write_tag(Tag::BitsPerSample, 32u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SampleFormat, 3u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::Compression, 1u16).map_err(tiff_io_err)?;
    dir.write_tag(Tag::PhotometricInterpretation, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SamplesPerPixel, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::PlanarConfiguration, 1u16)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileWidth, tile).map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileLength, tile).map_err(tiff_io_err)?;

    let step = 1.0 / f64::from(size.saturating_sub(1).max(1));
    let cols = size.div_ceil(tile);
    let rows = size.div_ceil(tile);
    let mut offsets = Vec::with_capacity((cols * rows) as usize);
    let mut counts = Vec::with_capacity((cols * rows) as usize);
    for ty in 0..rows {
        for tx in 0..cols {
            let mut buf = Vec::with_capacity((tile as usize) * (tile as usize) * 4);
            for ly in 0..tile {
                let py = ty * tile + ly;
                let lat = f64::from(lat_deg + 1) - f64::from(py) * step;
                for lx in 0..tile {
                    let px = tx * tile + lx;
                    let lon = f64::from(lon_deg) + f64::from(px) * step;
                    let v = if px < size && py < size {
                        elev_fn(lat, lon)
                    } else {
                        f32::NAN
                    };
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
            let off = dir.write_data(&buf[..]).map_err(tiff_io_err)?;
            offsets.push(off as u32);
            counts.push(buf.len() as u32);
        }
    }
    dir.write_tag(Tag::TileOffsets, &offsets[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileByteCounts, &counts[..])
        .map_err(tiff_io_err)?;

    // PixelIsPoint tie-point: pixel (0, 0) center sits at (lon_deg, lat_deg + 1).
    let scale: [f64; 3] = [step, step, 0.0];
    let tie: [f64; 6] = [
        0.0,
        0.0,
        0.0,
        f64::from(lon_deg),
        f64::from(lat_deg + 1),
        0.0,
    ];
    dir.write_tag(Tag::Unknown(33550), &scale[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::Unknown(33922), &tie[..])
        .map_err(tiff_io_err)?;
    // GeoKeyDirectory: GTModelType=Geographic(2), GTRasterType=PixelIsPoint(2),
    // GeographicType=EPSG:4326, VerticalCSType=EGM2008(3855), VerticalUnits=metre(9001).
    let geo_keys: [u16; 24] = [
        1, 1, 0, 5, // header: version 1.1.0, 5 keys
        1024, 0, 1, 2, // GTModelTypeGeoKey = ModelTypeGeographic
        1025, 0, 1, 2, // GTRasterTypeGeoKey = RasterPixelIsPoint
        2048, 0, 1, 4326, // GeographicTypeGeoKey = WGS84
        4096, 0, 1, 3855, // VerticalCSTypeGeoKey = EGM2008 height
        4099, 0, 1, 9001, // VerticalUnitsGeoKey = Linear_Meter
    ];
    dir.write_tag(Tag::Unknown(34735), &geo_keys[..])
        .map_err(tiff_io_err)?;
    dir.finish().map_err(tiff_io_err)?;
    Ok(cursor.into_inner())
}
