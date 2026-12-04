//! Shared 2x box downsamplers and CPU mipmap generation across raster tracks:
//! - Linear-light alpha-weighted downsampling & mipmaps for `Rgba8UnormSrgb`
//! - NaN-skipping `f64`-accumulated downsampling & mipmaps for `R32Float`
//! - Nodata-skipping `u16` box downsampling & mipmaps for lossless scientific `R16Uint`
//! - 1-mip clearing for discrete `R8Uint`/`R16Uint` categorical tiles.
//!
//! Kept at crate root above [`crate::color`] so both `basemap/` and `pipeline/`
//! depend unidirectionally on this pixel leaf without layering inversions.

use veldmap_core::tile::{
    DecodedTile, PixelFormat, TileStreamSpec, max_mip_levels, mip_dimensions,
};

use crate::color::{
    LINEAR_TO_SRGB_LUT_LEN, average_premul_srgb_rgba8_block, average_srgb_rgba8_block,
    linear_to_srgb_lut, srgb_to_linear_lut,
};

/// Target-dimension rounding policy for 2x box downsampling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DownsampleRounding {
    /// GPU mipmap chain convention (`max(side / 2, 1)`), folding any trailing
    /// odd row or column into the final destination texel (`1..=3` footprint).
    Floor,
    /// Raster pyramid cascade convention (`ceil(side / 2)`), keeping strict
    /// `1..=2` footprints aligned to `2^k` base-pixel blocks.
    Ceil,
}

impl DownsampleRounding {
    const fn target_dim(self, side: u32) -> u32 {
        match self {
            Self::Floor => {
                let half = side / 2;
                if half > 0 { half } else { 1 }
            }
            Self::Ceil => side.div_ceil(2),
        }
    }

    #[inline]
    fn span(self, d: u32, dst: u32, src: u32) -> (u32, u32) {
        let start = d * 2;
        let end = match self {
            Self::Floor if d + 1 == dst => src,
            Self::Floor | Self::Ceil => (start + 2).min(src),
        };
        (start, end)
    }
}

fn downsample_rgba8_2x_with<F>(
    src: &[u8],
    w: u32,
    h: u32,
    rounding: DownsampleRounding,
    mut avg_block: F,
) -> Vec<u8>
where
    F: FnMut(&[u8], &[usize], &[f32; 256], &[u8; LINEAR_TO_SRGB_LUT_LEN], &mut [u8]),
{
    if w == 0 || h == 0 {
        return Vec::new();
    }
    debug_assert_eq!(src.len(), (w as usize) * (h as usize) * 4);

    let to_lin = srgb_to_linear_lut();
    let to_srgb = linear_to_srgb_lut();
    let (dw, dh) = (rounding.target_dim(w), rounding.target_dim(h));
    let mut out = vec![0u8; (dw as usize) * (dh as usize) * 4];
    for dy in 0..dh {
        let (y0, y1) = rounding.span(dy, dh, h);
        for dx in 0..dw {
            let (x0, x1) = rounding.span(dx, dw, w);
            // Both `Ceil` (`1..=2`) and `Floor` (`1..=3`) produce at most `3 * 3 = 9` samples.
            let mut offsets = [0usize; 9];
            let mut n = 0usize;
            for y in y0..y1 {
                let row = (y as usize) * (w as usize);
                for x in x0..x1 {
                    offsets[n] = (row + (x as usize)) * 4;
                    n += 1;
                }
            }
            let out_px = ((dy as usize) * (dw as usize) + (dx as usize)) * 4;
            avg_block(
                src,
                &offsets[..n],
                to_lin,
                to_srgb,
                &mut out[out_px..out_px + 4],
            );
        }
    }
    out
}

/// Alpha-weighted linear-light 2x box downsample for `Rgba8UnormSrgb` under
/// `rounding` (`Ceil` for `1..=2` pyramid cascades; `Floor` for `1..=3` GPU
/// mipmap chains folding trailing odd edges).
///
/// Keeps fully transparent blocks deterministic `[0, 0, 0, 0]`.
pub(crate) fn downsample_rgba8_2x(
    src: &[u8],
    w: u32,
    h: u32,
    rounding: DownsampleRounding,
) -> Vec<u8> {
    downsample_rgba8_2x_with(src, w, h, rounding, average_srgb_rgba8_block)
}

#[inline]
pub(crate) fn read_f32_ne(buf: &[u8], pixel_index: usize) -> f32 {
    let off = pixel_index * 4;
    f32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
pub(crate) fn write_f32_ne(buf: &mut [u8], pixel_index: usize, val: f32) {
    let off = pixel_index * 4;
    buf[off..off + 4].copy_from_slice(&val.to_ne_bytes());
}

#[inline]
pub(crate) fn read_u16_ne(buf: &[u8], pixel_index: usize) -> u16 {
    let off = pixel_index * 2;
    u16::from_ne_bytes([buf[off], buf[off + 1]])
}

#[inline]
pub(crate) fn write_u16_ne(buf: &mut [u8], pixel_index: usize, val: u16) {
    let off = pixel_index * 2;
    buf[off..off + 2].copy_from_slice(&val.to_ne_bytes());
}

/// Prevent a valid rounded `u16` mean from accidentally colliding with an
/// interior `nodata` sentinel (`1..=65534`), nudging by ±1 when needed.
/// (For boundary sentinels `0` and `65535`, the rounded mean of valid values
/// strictly outside the sentinel can never equal the sentinel.)
#[inline]
pub(crate) const fn avoid_nodata_collision_u16(val: u16, nodata: Option<u16>) -> u16 {
    match nodata {
        Some(nd) if val == nd => {
            if nd < u16::MAX {
                nd + 1
            } else {
                nd - 1
            }
        }
        _ => val,
    }
}

/// Nodata-skipping 2x box downsample for lossless scientific `R16Uint` under
/// `rounding` (`Ceil` for `1..=2` pyramid cascades; `Floor` for `1..=3` GPU
/// mipmap chains).
///
/// Valid samples (not equal to `nodata`) are averaged in `u64` and rounded to
/// the nearest `u16`; all-nodata blocks emit `nodata.unwrap_or(0)`.
pub(crate) fn downsample_r16u_2x(
    src: &[u8],
    w: u32,
    h: u32,
    nodata: Option<u16>,
    rounding: DownsampleRounding,
) -> Vec<u8> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    debug_assert_eq!(src.len(), (w as usize) * (h as usize) * 2);
    let (dw, dh) = (rounding.target_dim(w), rounding.target_dim(h));
    let mut out = vec![0u8; (dw as usize) * (dh as usize) * 2];
    let nodata_fill = nodata.unwrap_or(0);
    for dy in 0..dh {
        let (y0, y1) = rounding.span(dy, dh, h);
        for dx in 0..dw {
            let (x0, x1) = rounding.span(dx, dw, w);
            let mut sum = 0u64;
            let mut count = 0u64;
            for y in y0..y1 {
                let row = (y as usize) * (w as usize);
                for x in x0..x1 {
                    let v = read_u16_ne(src, row + (x as usize));
                    if nodata != Some(v) {
                        sum += u64::from(v);
                        count += 1;
                    }
                }
            }
            let val = match (sum + (count / 2)).checked_div(count) {
                Some(avg) => avoid_nodata_collision_u16(avg as u16, nodata),
                None => nodata_fill,
            };
            write_u16_ne(&mut out, (dy as usize) * (dw as usize) + (dx as usize), val);
        }
    }
    out
}

/// NaN-skipping 2x box downsample for `R32Float` under `rounding` (`Ceil` for
/// `1..=2` pyramid cascades; `Floor` for `1..=3` GPU mipmap chains).
///
/// Finite samples are averaged in `f64`; all-non-finite blocks emit `f32::NAN`.
pub(crate) fn downsample_r32f_2x(
    src: &[u8],
    w: u32,
    h: u32,
    rounding: DownsampleRounding,
) -> Vec<u8> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    debug_assert_eq!(src.len(), (w as usize) * (h as usize) * 4);
    let (dw, dh) = (rounding.target_dim(w), rounding.target_dim(h));
    let mut out = vec![0u8; (dw as usize) * (dh as usize) * 4];
    for dy in 0..dh {
        let (y0, y1) = rounding.span(dy, dh, h);
        for dx in 0..dw {
            let (x0, x1) = rounding.span(dx, dw, w);
            let mut sum = 0.0f64;
            let mut count = 0u32;
            for y in y0..y1 {
                let row = (y as usize) * (w as usize);
                for x in x0..x1 {
                    let v = read_f32_ne(src, row + (x as usize));
                    if v.is_finite() {
                        sum += f64::from(v);
                        count += 1;
                    }
                }
            }
            let val = if count > 0 {
                (sum / f64::from(count)) as f32
            } else {
                f32::NAN
            };
            write_f32_ne(&mut out, (dy as usize) * (dw as usize) + (dx as usize), val);
        }
    }
    out
}

fn generate_mips_with(
    tile: &mut DecodedTile,
    expected_format: PixelFormat,
    mut step: impl FnMut(&[u8], u32, u32) -> Vec<u8>,
) {
    tile.clear_mips();
    let width = tile.width();
    let height = tile.height();
    if tile.format() != expected_format
        || tile.gutter() != 0
        || tile.valid_w() != width
        || tile.valid_h() != height
    {
        return;
    }

    let total_levels = max_mip_levels(width, height);
    if total_levels <= 1 {
        return;
    }

    let mut mips: Vec<Vec<u8>> = Vec::with_capacity((total_levels - 1) as usize);
    let mut prev_w = width;
    let mut prev_h = height;
    for level in 1..total_levels {
        let (dst_w, dst_h) = mip_dimensions(width, height, level);
        debug_assert_eq!(dst_w, (prev_w / 2).max(1));
        debug_assert_eq!(dst_h, (prev_h / 2).max(1));
        let src = if level == 1 {
            tile.data()
        } else {
            mips[(level - 2) as usize].as_slice()
        };
        mips.push(step(src, prev_w, prev_h));
        prev_w = dst_w;
        prev_h = dst_h;
    }
    let res = tile.try_set_mips(mips);
    debug_assert!(
        res.is_ok(),
        "generated mip chain must match tile layout: {res:?}"
    );
}

/// Populate the complete CPU linear-light mipmap chain on `tile` when
/// `tile.format() == PixelFormat::Rgba8UnormSrgb`, `tile.gutter() == 0`, the
/// valid interior covers the full texture (`tile.valid_w() == tile.width() &&
/// tile.valid_h() == tile.height()`), and `tile.data()` matches
/// `width x height x 4`.
///
/// Non-display formats (`R32Float`, `R8Uint`, `R16Uint`), guttered tiles, and
/// padded partial-edge tiles are left untouched with `mips` cleared so 2x box
/// filtering never shifts gutters or bleeds padding into valid pixels.
fn generate_linear_mipmaps(tile: &mut DecodedTile) {
    generate_mips_with(tile, PixelFormat::Rgba8UnormSrgb, |src, pw, ph| {
        downsample_rgba8_2x(src, pw, ph, DownsampleRounding::Floor)
    });
}

/// Populate the complete CPU NaN-skipping mipmap chain on an unguttered,
/// unpadded `R32Float` scientific tile (`gutter == 0`, `valid_w == width`,
/// `valid_h == height`, including NPOT clipped edge tiles).
///
/// Finite samples inside each downsample footprint are averaged in `f64`, while
/// `NaN` / non-finite nodata samples are excluded; a footprint containing only
/// non-finite samples produces `f32::NAN`.
fn generate_scientific_mipmaps(tile: &mut DecodedTile) {
    generate_mips_with(tile, PixelFormat::R32Float, |src, pw, ph| {
        downsample_r32f_2x(src, pw, ph, DownsampleRounding::Floor)
    });
}

/// Linear-light 2x box downsample for **premultiplied-alpha** `Rgba8UnormSrgb`
/// tiles under `rounding`.
///
/// Averages premultiplied linear RGB and alpha directly without re-dividing by
/// alpha so hardware `FilterMode::Linear` sampling across mip levels remains
/// fringe-free.
fn downsample_premul_rgba8_2x(src: &[u8], w: u32, h: u32, rounding: DownsampleRounding) -> Vec<u8> {
    downsample_rgba8_2x_with(src, w, h, rounding, average_premul_srgb_rgba8_block)
}

/// Populate the complete CPU premultiplied linear-light mipmap chain on `tile`
/// (assumes level 0 in `tile.data()` is already premultiplied in linear light
/// and sRGB-encoded).
pub(crate) fn generate_premultiplied_linear_mipmaps(tile: &mut DecodedTile) {
    generate_mips_with(tile, PixelFormat::Rgba8UnormSrgb, |src, pw, ph| {
        downsample_premul_rgba8_2x(src, pw, ph, DownsampleRounding::Floor)
    });
}

/// Populate the complete CPU nodata-skipping mipmap chain on an unguttered,
/// unpadded scientific `R16Uint` tile (`gutter == 0`, `valid_w == width`,
/// `valid_h == height`, including NPOT clipped edge tiles).
///
/// Valid samples (not equal to `nodata`) inside each downsample footprint are
/// averaged and rounded to nearest `u16`; an all-nodata footprint emits
/// `nodata.unwrap_or(0)`.
pub fn generate_r16u_scientific_mipmaps(tile: &mut DecodedTile, nodata: Option<u16>) {
    generate_mips_with(tile, PixelFormat::R16Uint, |src, pw, ph| {
        downsample_r16u_2x(src, pw, ph, nodata, DownsampleRounding::Floor)
    });
}

/// Generate stream-appropriate CPU mipmaps on `tile`:
/// - Scientific `R16Uint` (`spec.is_scientific_u16()`): nodata-skipping `u16`
///   box-downsample mip chain using `scientific_u16_nodata`
/// - `Rgba8UnormSrgb` / `R32Float` / categorical `R8Uint` & `R16Uint`:
///   delegates to [`generate_tile_mipmaps`].
pub fn generate_stream_tile_mipmaps(
    tile: &mut DecodedTile,
    spec: TileStreamSpec,
    scientific_u16_nodata: Option<u16>,
) {
    if spec.is_scientific_u16() {
        generate_r16u_scientific_mipmaps(tile, scientific_u16_nodata);
    } else {
        generate_tile_mipmaps(tile);
    }
}

/// Generate format-appropriate CPU mipmaps on `tile`:
/// - `Rgba8UnormSrgb`: linear-light alpha-weighted mip chain
/// - `R32Float`: NaN-skipping numeric mip chain
/// - `R8Uint` / `R16Uint`: 1 mip only (discrete class IDs are never averaged)
pub fn generate_tile_mipmaps(tile: &mut DecodedTile) {
    match tile.format() {
        PixelFormat::Rgba8UnormSrgb => generate_linear_mipmaps(tile),
        PixelFormat::R32Float => generate_scientific_mipmaps(tile),
        PixelFormat::R8Uint | PixelFormat::R16Uint => tile.clear_mips(),
    }
}

#[cfg(test)]
#[path = "mipmap_tests.rs"]
mod tests;
