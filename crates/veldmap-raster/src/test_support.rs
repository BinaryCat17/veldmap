//! Synthetic raster fixture helpers shared across workspace tests.

use std::fs::File;
use std::io::{self, Cursor, Seek, Write};
use std::path::Path;

use ::tiff::encoder::{
    DirectoryEncoder, TiffEncoder, TiffKind, TiffKindBig, TiffKindStandard, colortype,
};
use ::tiff::tags::Tag;
use veldmap_core::tile::{
    DecodedTile, PixelFormat, RASTER_TILE_SIZE, SourceFingerprint, level_count, level_size,
};

use crate::generate_tile_mipmaps;

fn tiff_io_err(err: ::tiff::TiffError) -> io::Error {
    io::Error::other(err)
}

/// Core TIFF IFD tags shared across synthetic test fixtures.
pub struct TiffIfdHeader<'a> {
    pub width: u32,
    pub height: u32,
    pub bits_per_sample: &'a [u16],
    pub compression: u16,
    pub photometric: u16,
    pub samples_per_pixel: u16,
    pub planar_configuration: u16,
    pub sample_format: Option<u16>,
    pub is_overview: bool,
}

impl TiffIfdHeader<'static> {
    pub const fn rgb8(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            bits_per_sample: &[8, 8, 8],
            compression: 1,
            photometric: 2,
            samples_per_pixel: 3,
            planar_configuration: 1,
            sample_format: None,
            is_overview: false,
        }
    }

    pub const fn gray8(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            bits_per_sample: &[8],
            compression: 1,
            photometric: 1,
            samples_per_pixel: 1,
            planar_configuration: 1,
            sample_format: None,
            is_overview: false,
        }
    }
}

fn try_write_ifd_header<W: Write + Seek, K: TiffKind>(
    dir: &mut DirectoryEncoder<'_, W, K>,
    header: &TiffIfdHeader<'_>,
) -> io::Result<()> {
    if header.is_overview {
        dir.write_tag(Tag::NewSubfileType, 1u32)
            .map_err(tiff_io_err)?;
    }
    dir.write_tag(Tag::ImageWidth, header.width)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::ImageLength, header.height)
        .map_err(tiff_io_err)?;
    if header.bits_per_sample.len() == 1 {
        dir.write_tag(Tag::BitsPerSample, header.bits_per_sample[0])
            .map_err(tiff_io_err)?;
    } else {
        dir.write_tag(Tag::BitsPerSample, header.bits_per_sample)
            .map_err(tiff_io_err)?;
    }
    if let Some(fmt) = header.sample_format {
        dir.write_tag(Tag::SampleFormat, fmt).map_err(tiff_io_err)?;
    }
    dir.write_tag(Tag::Compression, header.compression)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::PhotometricInterpretation, header.photometric)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::SamplesPerPixel, header.samples_per_pixel)
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::PlanarConfiguration, header.planar_configuration)
        .map_err(tiff_io_err)
}

#[expect(clippy::expect_used, reason = "synthetic test fixture builder")]
pub fn write_ifd_header<W: Write + Seek, K: TiffKind>(
    dir: &mut DirectoryEncoder<'_, W, K>,
    header: &TiffIfdHeader<'_>,
) {
    try_write_ifd_header(dir, header).expect("write IFD header");
}

fn try_write_single_strip_u32<W: Write + Seek>(
    dir: &mut DirectoryEncoder<'_, W, TiffKindStandard>,
    rows_per_strip: u32,
    payload: &[u8],
) -> io::Result<()> {
    dir.write_tag(Tag::RowsPerStrip, rows_per_strip)
        .map_err(tiff_io_err)?;
    let at = dir.write_data(payload).map_err(tiff_io_err)?;
    let off = u32::try_from(at).map_err(|_| io::Error::other("strip offset overflow"))?;
    let len =
        u32::try_from(payload.len()).map_err(|_| io::Error::other("strip byte count overflow"))?;
    dir.write_tag(Tag::StripOffsets, &[off][..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::StripByteCounts, &[len][..])
        .map_err(tiff_io_err)
}

#[expect(clippy::expect_used, reason = "synthetic test fixture builder")]
pub fn write_single_strip_u32<W: Write + Seek>(
    dir: &mut DirectoryEncoder<'_, W, TiffKindStandard>,
    rows_per_strip: u32,
    payload: &[u8],
) {
    try_write_single_strip_u32(dir, rows_per_strip, payload).expect("write single strip u32");
}

#[expect(clippy::expect_used, reason = "synthetic test fixture builder")]
pub fn write_single_strip_u64<W: Write + Seek>(
    dir: &mut DirectoryEncoder<'_, W, TiffKindBig>,
    rows_per_strip: u32,
    payload: &[u8],
) {
    dir.write_tag(Tag::RowsPerStrip, rows_per_strip)
        .expect("rows");
    let at = dir.write_data(payload).expect("write strip");
    dir.write_tag(Tag::StripOffsets, &[at][..])
        .expect("strip offsets");
    dir.write_tag(Tag::StripByteCounts, &[payload.len() as u64][..])
        .expect("strip counts");
}

fn try_write_tile_grid_u32<W: Write + Seek>(
    dir: &mut DirectoryEncoder<'_, W, TiffKindStandard>,
    tile_w: u32,
    tile_h: u32,
    tiles_x: u32,
    tiles_y: u32,
    mut make_tile: impl FnMut(u32, u32) -> Vec<u8>,
) -> io::Result<Vec<(u64, u64)>> {
    dir.write_tag(Tag::TileWidth, tile_w).map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileLength, tile_h)
        .map_err(tiff_io_err)?;
    let total = (tiles_x as usize).saturating_mul(tiles_y as usize);
    let mut offsets = Vec::with_capacity(total);
    let mut counts = Vec::with_capacity(total);
    let mut ranges = Vec::with_capacity(total);
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let tile = make_tile(tx, ty);
            let at = dir.write_data(&tile[..]).map_err(tiff_io_err)?;
            let off = u32::try_from(at).map_err(|_| io::Error::other("tile offset overflow"))?;
            let len = u32::try_from(tile.len())
                .map_err(|_| io::Error::other("tile byte count overflow"))?;
            offsets.push(off);
            counts.push(len);
            ranges.push((at, tile.len() as u64));
        }
    }
    dir.write_tag(Tag::TileOffsets, &offsets[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::TileByteCounts, &counts[..])
        .map_err(tiff_io_err)?;
    Ok(ranges)
}

#[expect(clippy::expect_used, reason = "synthetic test fixture builder")]
pub fn write_tile_grid_u32<W: Write + Seek>(
    dir: &mut DirectoryEncoder<'_, W, TiffKindStandard>,
    tile_w: u32,
    tile_h: u32,
    tiles_x: u32,
    tiles_y: u32,
    make_tile: impl FnMut(u32, u32) -> Vec<u8>,
) -> Vec<(u64, u64)> {
    try_write_tile_grid_u32(dir, tile_w, tile_h, tiles_x, tiles_y, make_tile)
        .expect("write tile grid u32")
}

pub fn write_utm37n_geotags<W: Write + Seek, K: TiffKind>(
    dir: &mut DirectoryEncoder<'_, W, K>,
) -> io::Result<()> {
    write_utm37n_geotags_scaled(dir, 10.0)
}

fn write_utm37n_geotags_scaled<W: Write + Seek, K: TiffKind>(
    dir: &mut DirectoryEncoder<'_, W, K>,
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

pub fn fake_fingerprint(bytes: &[u8]) -> SourceFingerprint {
    let mut digest = [0u8; 32];
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (bytes.len() as u64);
    for (i, &b) in bytes.iter().enumerate() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        digest[i & 31] ^= (h >> ((i & 7) * 8)) as u8;
    }
    digest[0..8].copy_from_slice(&h.to_le_bytes());
    SourceFingerprint::from_digest(digest)
}

pub fn rgb_pattern(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            out.push((x * 7 + y * 3) as u8);
            out.push((x ^ y) as u8);
            out.push(((x * y) / 97) as u8);
        }
    }
    out
}

fn rgb_to_rgba(rgb: &[u8]) -> Vec<u8> {
    rgb.as_chunks::<3>()
        .0
        .iter()
        .flat_map(|px| [px[0], px[1], px[2], 255])
        .collect()
}

fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|px| [px[0], px[1], px[2]])
        .collect()
}

#[expect(clippy::expect_used, reason = "synthetic test fixture builder")]
fn halve_rgb_linear(rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut tile =
        DecodedTile::try_new(width, height, PixelFormat::Rgba8UnormSrgb, rgb_to_rgba(rgb))
            .expect("build decoded tile for halving");
    generate_tile_mipmaps(&mut tile);
    let mip1 = tile.mip_data(1).expect("mip level 1");
    rgba_to_rgb(mip1)
}

fn tile_bytes(rgb: &[u8], width: u32, height: u32, tx: u32, ty: u32) -> Vec<u8> {
    let mut out = vec![0u8; (RASTER_TILE_SIZE * RASTER_TILE_SIZE * 3) as usize];
    for row in 0..RASTER_TILE_SIZE {
        let y = ty * RASTER_TILE_SIZE + row;
        if y >= height {
            break;
        }
        let x0 = tx * RASTER_TILE_SIZE;
        let x1 = (x0 + RASTER_TILE_SIZE).min(width);
        let from = ((y * width + x0) * 3) as usize;
        let len = ((x1 - x0) * 3) as usize;
        let to = (row * RASTER_TILE_SIZE * 3) as usize;
        out[to..to + len].copy_from_slice(&rgb[from..from + len]);
    }
    out
}

/// Build an uncompressed tiled TIFF with `levels` 2x2-halved overview IFDs,
/// returning `(bytes, base_tile_byte_ranges, ifd_offsets)`.
#[expect(clippy::expect_used, reason = "synthetic test fixture builder")]
pub fn build_tiled_cog(
    width: u32,
    height: u32,
    levels: u32,
) -> (Vec<u8>, Vec<(u64, u64)>, Vec<u64>) {
    let mut file = Cursor::new(Vec::new());
    let mut base_tiles = Vec::new();
    let mut ifds = Vec::new();
    {
        let mut encoder = TiffEncoder::new(&mut file).expect("tiff encoder");
        let mut rgb = rgb_pattern(width, height);
        let (mut w, mut h) = (width, height);

        for level in 0..=levels {
            let mut dir = encoder.image_directory().expect("image_directory");
            let mut header = TiffIfdHeader::rgb8(w, h);
            header.is_overview = level > 0;
            write_ifd_header(&mut dir, &header);

            let (across, down) = (w.div_ceil(RASTER_TILE_SIZE), h.div_ceil(RASTER_TILE_SIZE));
            let ranges = write_tile_grid_u32(
                &mut dir,
                RASTER_TILE_SIZE,
                RASTER_TILE_SIZE,
                across,
                down,
                |tx, ty| tile_bytes(&rgb, w, h, tx, ty),
            );
            if level == 0 {
                base_tiles = ranges;
            }
            let finish = dir.finish_with_offsets().expect("finish ifd");
            ifds.push(u64::from(finish.offset));

            if level < levels {
                rgb = halve_rgb_linear(&rgb, w, h);
                w = level_size(w, 1);
                h = level_size(h, 1);
            }
        }
    }
    (file.into_inner(), base_tiles, ifds)
}

#[expect(clippy::expect_used, reason = "synthetic test fixture builder")]
pub fn build_stripped_tiff(width: u32, height: u32, rows_per_strip: u32) -> Vec<u8> {
    let mut file = Cursor::new(Vec::new());
    {
        let mut encoder = TiffEncoder::new(&mut file).expect("tiff encoder");
        let mut image = encoder
            .new_image::<colortype::RGB8>(width, height)
            .expect("new_image");
        image.rows_per_strip(rows_per_strip).expect("rows");
        image
            .write_data(&rgb_pattern(width, height))
            .expect("write stripped");
    }
    file.into_inner()
}

#[expect(clippy::expect_used, reason = "synthetic test fixture builder")]
pub fn build_multi_tile_tiff(tiles_x: u32, tiles_y: u32, chunk_side: u32) -> Vec<u8> {
    let width = tiles_x * chunk_side;
    let height = tiles_y * chunk_side;
    let mut file = Cursor::new(Vec::new());
    {
        let mut enc = TiffEncoder::new(&mut file).expect("enc");
        let mut dir = enc.image_directory().expect("dir");
        write_ifd_header(&mut dir, &TiffIfdHeader::rgb8(width, height));

        let chunk_bytes = (chunk_side * chunk_side * 3) as usize;
        let _ = write_tile_grid_u32(
            &mut dir,
            chunk_side,
            chunk_side,
            tiles_x,
            tiles_y,
            |tx, ty| vec![((tx * 37 + ty * 17) & 0xFF) as u8; chunk_bytes],
        );
        dir.finish().expect("finish");
    }
    file.into_inner()
}

/// Build a minimal classic little-endian single-strip TIFF with explicit IFD
/// entries (sorted by tag id).
pub fn build_raw_tiff(entries: &mut [(u16, u16, u32, Vec<u8>)], pixel_payload: &[u8]) -> Vec<u8> {
    entries.sort_by_key(|(tag, _, _, _)| *tag);
    let mut out = vec![b'I', b'I', 42, 0, 8, 0, 0, 0];
    let n_entries = entries.len() as u16;
    out.extend_from_slice(&n_entries.to_le_bytes());

    let ifd_size = 2 + entries.len() * 12 + 4;
    let extra_data_offset = (8 + ifd_size) as u32;
    let mut extra_blobs: Vec<u8> = Vec::new();

    // Reserve pixel_payload right after extra blobs.
    let mut inline_or_deferred: Vec<(u16, u16, u32, [u8; 4], bool)> = Vec::new();
    for (tag, ty, count, raw) in entries.iter() {
        if *tag == 273 {
            // StripOffsets placeholder (patched once extra_blobs finishes)
            inline_or_deferred.push((*tag, *ty, *count, [0; 4], true));
            continue;
        }
        if raw.len() <= 4 {
            let mut val = [0u8; 4];
            val[..raw.len()].copy_from_slice(raw);
            inline_or_deferred.push((*tag, *ty, *count, val, false));
        } else {
            let off = extra_data_offset + extra_blobs.len() as u32;
            extra_blobs.extend_from_slice(raw);
            if extra_blobs.len() % 2 == 1 {
                extra_blobs.push(0);
            }
            inline_or_deferred.push((*tag, *ty, *count, off.to_le_bytes(), false));
        }
    }

    let pixel_offset = extra_data_offset + extra_blobs.len() as u32;
    for (tag, ty, count, mut val, is_strip_off) in inline_or_deferred {
        if is_strip_off {
            val = pixel_offset.to_le_bytes();
        }
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&ty.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&val);
    }
    // Next IFD = 0
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&extra_blobs);
    out.extend_from_slice(pixel_payload);
    out
}

pub fn build_rgb_4x4_tiff(extra: &[(u16, u16, u32, Vec<u8>)], fill: u8) -> Vec<u8> {
    let payload = vec![fill; 4 * 4 * 3];
    let mut entries = vec![
        tag_u32(256, 4),
        tag_u32(257, 4),
        tag_u16_vec(258, &[8, 8, 8]),
        tag_u16(259, 1),
        tag_u16(262, 2),
        tag_u32(273, 0),
        tag_u16(277, 3),
        tag_u32(278, 4),
        tag_u32(279, payload.len() as u32),
        tag_u16(284, 1),
    ];
    entries.extend_from_slice(extra);
    build_raw_tiff(&mut entries, &payload)
}

pub fn tag_u16(tag: u16, v: u16) -> (u16, u16, u32, Vec<u8>) {
    (tag, 3, 1, v.to_le_bytes().to_vec())
}

pub fn tag_u16_vec(tag: u16, vals: &[u16]) -> (u16, u16, u32, Vec<u8>) {
    let mut b = Vec::with_capacity(vals.len() * 2);
    for v in vals {
        b.extend_from_slice(&v.to_le_bytes());
    }
    (tag, 3, vals.len() as u32, b)
}

pub fn tag_u32(tag: u16, v: u32) -> (u16, u16, u32, Vec<u8>) {
    (tag, 4, 1, v.to_le_bytes().to_vec())
}

pub fn tag_f64_vec(tag: u16, vals: &[f64]) -> (u16, u16, u32, Vec<u8>) {
    let mut b = Vec::with_capacity(vals.len() * 8);
    for v in vals {
        b.extend_from_slice(&v.to_le_bytes());
    }
    (tag, 12, vals.len() as u32, b)
}

pub fn tag_rational_vec(tag: u16, vals: &[(u32, u32)]) -> (u16, u16, u32, Vec<u8>) {
    let mut b = Vec::with_capacity(vals.len() * 8);
    for &(n, d) in vals {
        b.extend_from_slice(&n.to_le_bytes());
        b.extend_from_slice(&d.to_le_bytes());
    }
    (tag, 5, vals.len() as u32, b)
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
    let mut header = TiffIfdHeader::rgb8(w, h);
    header.is_overview = !is_base;
    try_write_ifd_header(&mut dir, &header)?;

    let cols = w.div_ceil(tile);
    let rows = h.div_ceil(tile);
    let tile_pixels = (tile as usize).saturating_mul(tile as usize);
    let mut tile_bytes = Vec::with_capacity(tile_pixels.saturating_mul(3));
    for _ in 0..tile_pixels {
        tile_bytes.extend_from_slice(&rgb);
    }
    try_write_tile_grid_u32(&mut dir, tile, tile, cols, rows, |_, _| tile_bytes.clone())?;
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
    try_write_ifd_header(
        &mut dir,
        &TiffIfdHeader {
            width,
            height,
            bits_per_sample: &[16, 16, 16, 16],
            samples_per_pixel: 4,
            ..TiffIfdHeader::rgb8(width, height)
        },
    )?;
    dir.write_tag(Tag::ExtraSamples, &[0u16][..])
        .map_err(tiff_io_err)?;
    let pixels = (width as usize).saturating_mul(height as usize);
    let mut bytes = Vec::with_capacity(pixels.saturating_mul(8));
    for _ in 0..pixels {
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
    }
    try_write_single_strip_u32(&mut dir, height, &bytes)?;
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
    try_write_ifd_header(&mut dir, &TiffIfdHeader::gray8(width, height))?;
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
    try_write_single_strip_u32(&mut dir, height, &bytes)?;
    write_utm37n_geotags(&mut dir)?;
    dir.finish().map_err(tiff_io_err)
}

fn write_tiled_f32_body<W: Write + Seek>(
    dir: &mut DirectoryEncoder<'_, W, TiffKindStandard>,
    width: u32,
    height: u32,
    tile: u32,
    pad_value: f32,
    mut pixel_fn: impl FnMut(u32, u32) -> f32,
) -> io::Result<()> {
    try_write_ifd_header(
        dir,
        &TiffIfdHeader {
            bits_per_sample: &[32],
            sample_format: Some(3),
            ..TiffIfdHeader::gray8(width, height)
        },
    )?;
    let cols = width.div_ceil(tile);
    let rows = height.div_ceil(tile);
    try_write_tile_grid_u32(dir, tile, tile, cols, rows, |tx, ty| {
        let mut buf = Vec::with_capacity((tile as usize) * (tile as usize) * 4);
        for ly in 0..tile {
            let py = ty * tile + ly;
            for lx in 0..tile {
                let px = tx * tile + lx;
                let v = if px < width && py < height {
                    pixel_fn(px, py)
                } else {
                    pad_value
                };
                buf.extend_from_slice(&v.to_le_bytes());
            }
        }
        buf
    })?;
    Ok(())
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
    pixel_fn: impl FnMut(u32, u32) -> f32,
) -> io::Result<()> {
    let mut file = File::create(path)?;
    let mut enc = TiffEncoder::new(&mut file).map_err(tiff_io_err)?;
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    write_tiled_f32_body(
        &mut dir,
        width,
        height,
        tile,
        nodata.unwrap_or(f32::NAN),
        pixel_fn,
    )?;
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
    try_write_ifd_header(
        &mut dir,
        &TiffIfdHeader {
            bits_per_sample: &[32],
            sample_format: Some(1),
            ..TiffIfdHeader::gray8(width, height)
        },
    )?;

    let strips = height.div_ceil(rows_per_strip);
    let mut offsets = Vec::with_capacity(strips as usize);
    let mut counts = Vec::with_capacity(strips as usize);
    dir.write_tag(Tag::RowsPerStrip, rows_per_strip)
        .map_err(tiff_io_err)?;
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
    try_write_ifd_header(&mut dir, &TiffIfdHeader::gray8(width, height))?;

    let cols = width.div_ceil(tile);
    let rows = height.div_ceil(tile);
    try_write_tile_grid_u32(&mut dir, tile, tile, cols, rows, |tx, ty| {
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
        buf
    })?;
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
    build_tiled_f32_epsg4326_point_cog_bytes_rect(lat_deg, lon_deg, size, size, tile, elev_fn)
}

/// Build an in-memory tiled `F32` `EPSG:4326` `PixelIsPoint` `1°×1°` COP-DEM
/// style COG with independent `(width, height)` (supporting COP-DEM latitude
/// bands such as `2401×3601` at `≥50°N`).
pub fn build_tiled_f32_epsg4326_point_cog_bytes_rect(
    lat_deg: i16,
    lon_deg: i16,
    width: u32,
    height: u32,
    tile: u32,
    elev_fn: impl Fn(f64, f64) -> f32,
) -> io::Result<Vec<u8>> {
    let mut cursor = Cursor::new(Vec::new());
    let mut enc = TiffEncoder::new(&mut cursor).map_err(tiff_io_err)?;
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    let step_x = 1.0 / f64::from(width.saturating_sub(1).max(1));
    let step_y = 1.0 / f64::from(height.saturating_sub(1).max(1));
    write_tiled_f32_body(&mut dir, width, height, tile, f32::NAN, |px, py| {
        let lat = f64::from(lat_deg + 1) - f64::from(py) * step_y;
        let lon = f64::from(lon_deg) + f64::from(px) * step_x;
        elev_fn(lat, lon)
    })?;

    // PixelIsPoint tie-point: pixel (0, 0) center sits at (lon_deg, lat_deg + 1).
    let scale: [f64; 3] = [step_x, step_y, 0.0];
    let tie: [f64; 6] = [
        0.0,
        0.0,
        0.0,
        f64::from(lon_deg),
        f64::from(lat_deg + 1),
        0.0,
    ];
    dir.write_tag(Tag::ModelPixelScaleTag, &scale[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::ModelTiepointTag, &tie[..])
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
    dir.write_tag(Tag::GeoKeyDirectoryTag, &geo_keys[..])
        .map_err(tiff_io_err)?;
    dir.finish().map_err(tiff_io_err)?;
    Ok(cursor.into_inner())
}

/// Build an in-memory tiled `F32` `EPSG:4326` `PixelIsPoint` `1°×1°` COG using
/// the exact AWS COP-DEM GLO-30 grid convention (`step_x = 1.0 / width`,
/// `step_y = 1.0 / height`, e.g. `3600×3600` below `50°` and `2400×3600` at
/// `50°–60°`).
pub fn build_tiled_f32_epsg4326_aws_cop_dem_cog_bytes(
    lat_deg: i16,
    lon_deg: i16,
    width: u32,
    height: u32,
    tile: u32,
    elev_fn: impl Fn(f64, f64) -> f32,
) -> io::Result<Vec<u8>> {
    let mut cursor = Cursor::new(Vec::new());
    let mut enc = TiffEncoder::new(&mut cursor).map_err(tiff_io_err)?;
    let mut dir = enc.image_directory().map_err(tiff_io_err)?;
    let step_x = 1.0 / f64::from(width.max(1));
    let step_y = 1.0 / f64::from(height.max(1));
    write_tiled_f32_body(&mut dir, width, height, tile, f32::NAN, |px, py| {
        let lat = f64::from(lat_deg + 1) - f64::from(py) * step_y;
        let lon = f64::from(lon_deg) + f64::from(px) * step_x;
        elev_fn(lat, lon)
    })?;

    let scale: [f64; 3] = [step_x, step_y, 0.0];
    let tie: [f64; 6] = [
        0.0,
        0.0,
        0.0,
        f64::from(lon_deg),
        f64::from(lat_deg + 1),
        0.0,
    ];
    dir.write_tag(Tag::ModelPixelScaleTag, &scale[..])
        .map_err(tiff_io_err)?;
    dir.write_tag(Tag::ModelTiepointTag, &tie[..])
        .map_err(tiff_io_err)?;
    let geo_keys: [u16; 24] = [
        1, 1, 0, 5, 1024, 0, 1, 2, 1025, 0, 1, 2, 2048, 0, 1, 4326, 4096, 0, 1, 3855, 4099, 0, 1,
        9001,
    ];
    dir.write_tag(Tag::GeoKeyDirectoryTag, &geo_keys[..])
        .map_err(tiff_io_err)?;
    dir.finish().map_err(tiff_io_err)?;
    Ok(cursor.into_inner())
}
