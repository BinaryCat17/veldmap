//! Pure chunk-grid geometry, overview selection, fractional source-window
//! mapping, and working-memory peak estimation (`Grid`, `Overview`,
//! `Footprint`, `Region`, `region_of`).

use veldmap_core::budget::{BudgetError, MemoryBudget};
use veldmap_core::tile::{PixelFormat, RASTER_TILE_SIZE, level_size};

use super::cascade;
use super::peak::DecodePeak;
use super::resample::Window;

/// Minimum chunk pixel area eligible for pointwise random access.
const MIN_CHUNK_PIXELS: u64 = 32 * 32;

/// Working memory in bytes for decoding a `dw x dh` chunk with `depth` raw
/// bytes/pixel plus `output_bpp` converted output bytes/pixel (`0` for raw-only
/// statistics sampling, `4` for RGBA8/R32Float, `2` for R16Uint, `1` for R8Uint).
pub(crate) fn chunk_working_bytes(dw: u32, dh: u32, depth: u32, output_bpp: u32) -> u64 {
    let per_pixel = u64::from(depth).saturating_add(u64::from(output_bpp));
    u64::from(dw)
        .saturating_mul(u64::from(dh))
        .saturating_mul(per_pixel)
}

/// Validate a single fresh chunk's working memory against `limit_bytes`,
/// returning a structured [`BudgetError::ExceedsCap`] when refused.
pub(crate) fn admit_chunk_working_bytes(
    dw: u32,
    dh: u32,
    depth: u32,
    output_bpp: u32,
    limit_bytes: u64,
) -> Result<(), BudgetError> {
    DecodePeak::new()
        .with(
            "fresh chunk",
            chunk_working_bytes(dw, dh, depth, output_bpp),
        )
        .admit(limit_bytes)
}

/// Cost of reading one tile at a pointwise level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Footprint {
    image: usize,
    region_pixels: u64,
}

/// Reduced overview IFD inside a multi-resolution source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Overview {
    pub(crate) image: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) chunk: (u32, u32),
}

/// Chunk layout of a raster source (base image + overviews).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Grid {
    pub(crate) chunk: (u32, u32),
    pub(crate) overviews: Vec<Overview>,
    /// Bytes per pixel in raw encoded samples (`channels * sample_bytes`).
    pub(crate) depth: u32,
}

impl Grid {
    /// Return the chunk grid `(cw, ch)` for `image` (`0` = base IFD).
    pub(super) fn chunk_of(&self, image: usize) -> (u32, u32) {
        self.overviews
            .iter()
            .find(|o| o.image == image)
            .map_or(self.chunk, |o| o.chunk)
    }

    /// Choose the smallest overview covering `(level_width, level_height)`
    /// within the 1-pixel rounding tolerance between `ceil(side / 2^k)` and
    /// GDAL's `floor(side / 2)`.
    pub(super) fn source_for(
        &self,
        base: (u32, u32),
        level_width: u32,
        level_height: u32,
    ) -> (usize, u32, u32) {
        let fits = |copy: u32, level: u32| {
            copy >= level.saturating_sub(1) && u64::from(copy) * 2 > u64::from(level)
        };

        let mut best = (0usize, base.0, base.1);
        for overview in &self.overviews {
            if fits(overview.width, level_width)
                && fits(overview.height, level_height)
                && (overview.width, overview.height) < (best.1, best.2)
            {
                best = (overview.image, overview.width, overview.height);
            }
        }
        best
    }

    /// Compute the pointwise reading footprint for `level`, `format`, and
    /// `gutter`, or `None` when the level must be served via sequential pass.
    pub(super) fn footprint(
        &self,
        base: (u32, u32),
        level: u8,
        format: PixelFormat,
        gutter: u8,
        budget: &MemoryBudget,
    ) -> Option<Footprint> {
        if base.0 == 0 || base.1 == 0 {
            return None;
        }
        let lw = level_size(base.0, u32::from(level)).max(1);
        let lh = level_size(base.1, u32::from(level)).max(1);
        let (image, sw, sh) = self.source_for(base, lw, lh);
        if sw == 0 || sh == 0 {
            return None;
        }
        let (cw, ch) = self.chunk_of(image);
        if cw == 0 || ch == 0 || u64::from(cw) * u64::from(ch) < MIN_CHUNK_PIXELS {
            return None;
        }
        let ((num_x, den_x), (num_y, den_y)) = source_scale(base, (sw, sh), level);
        let aligned_x = sw == lw && num_x == den_x;
        let aligned_y = sh == lh && num_y == den_y;
        let tile_side = u128::from(RASTER_TILE_SIZE) + 2 * u128::from(gutter);

        let side = |num: u128, den: u128, source_side: u32, aligned: bool| -> u64 {
            let ideal = (tile_side * num).div_ceil(den);
            let span = if aligned { ideal } else { ideal + 1 };
            span.min(u128::from(source_side)) as u64
        };
        let rw = side(num_x, den_x, sw, aligned_x);
        let rh = side(num_y, den_y, sh, aligned_y);
        let region_pixels = rw.saturating_mul(rh);
        if region_pixels > budget.region_cap_pixels_for(format) {
            return None;
        }

        let bpp = format.bytes_per_pixel() as u64;
        let held_pixels = spanned(rw, cw, sw, aligned_x, gutter)
            .saturating_mul(spanned(rh, ch, sh, aligned_y, gutter));
        if held_pixels.saturating_mul(bpp) > budget.decoded_chunk_cache_bytes as u64 {
            return None;
        }
        Some(Footprint {
            image,
            region_pixels,
        })
    }

    /// Peak memory of decoding one fresh chunk `(cw, ch)` into `format`.
    fn chunk_bytes(&self, chunk: (u32, u32), format: PixelFormat) -> u64 {
        chunk_working_bytes(
            chunk.0,
            chunk.1,
            self.depth,
            format.bytes_per_pixel() as u32,
        )
    }

    /// Estimated per-operation working memory peak for an already-computed
    /// pointwise [`Footprint`] (`region + fresh chunk + output tile`; excludes
    /// the independent fixed-cap global [`super::chunk_cache::SharedChunkCache`]).
    pub(super) fn direct_peak_for_footprint(
        &self,
        fp: &Footprint,
        format: PixelFormat,
        gutter: u8,
    ) -> DecodePeak {
        let bpp = format.bytes_per_pixel() as u64;
        let tile_side = u64::from(RASTER_TILE_SIZE) + 2 * u64::from(gutter);
        let tile = tile_side * tile_side * bpp;
        DecodePeak::new()
            .with("region", fp.region_pixels.saturating_mul(bpp))
            .with(
                "fresh chunk",
                self.chunk_bytes(self.chunk_of(fp.image), format),
            )
            .with("tile", tile)
    }

    /// Estimated per-operation working memory peak for pointwise reading at
    /// `level`.
    #[cfg(test)]
    fn direct_peak(
        &self,
        base: (u32, u32),
        level: u8,
        budget: &MemoryBudget,
    ) -> Option<DecodePeak> {
        let fp = self.footprint(base, level, PixelFormat::Rgba8UnormSrgb, 0, budget)?;
        Some(self.direct_peak_for_footprint(&fp, PixelFormat::Rgba8UnormSrgb, 0))
    }

    /// Estimated working memory peak for a full sequential pass over `base`
    /// in `format` with `gutter`.
    pub(super) fn pass_peak(
        &self,
        base: (u32, u32),
        format: PixelFormat,
        gutter: u8,
    ) -> DecodePeak {
        let (width, height) = base;
        let bpp = format.bytes_per_pixel() as u64;
        DecodePeak::new()
            .with(
                "band",
                u64::from(width)
                    .saturating_mul(u64::from(self.chunk.1))
                    .saturating_mul(bpp),
            )
            .with("fresh chunk", self.chunk_bytes(self.chunk, format))
            .with("cascade", cascade::bytes(width, height, format, gutter))
    }

    /// Estimated working memory peak in bytes for a full sequential pass over
    /// `base` in `format` with `gutter`.
    pub(crate) fn pass_peak_bytes(&self, base: (u32, u32), format: PixelFormat, gutter: u8) -> u64 {
        self.pass_peak(base, format, gutter).total()
    }

    /// Validate a full sequential pass's working memory peak against
    /// `limit_bytes`, returning the total peak bytes when admitted.
    pub(crate) fn admit_pass_peak(
        &self,
        base: (u32, u32),
        format: PixelFormat,
        gutter: u8,
        limit_bytes: u64,
    ) -> Result<u64, BudgetError> {
        let peak = self.pass_peak(base, format, gutter);
        peak.admit(limit_bytes)?;
        Ok(peak.total())
    }
}

fn spanned(side: u64, chunk: u32, source: u32, aligned: bool, gutter: u8) -> u64 {
    if side == 0 {
        return 0;
    }
    let chunk = u64::from(chunk.max(1));
    let tile = u64::from(RASTER_TILE_SIZE);
    // Any non-zero gutter shifts interior tile starts by `-gutter`, landing at
    // offset `chunk - 1` inside the preceding chunk, so flush alignment cannot
    // be assumed (e.g., `514×514` spans `3×3 = 9` `512×512` chunks or `4×4 = 16`
    // `256×256` chunks).
    let flush = gutter == 0 && aligned && (chunk % tile == 0 || tile % chunk == 0);
    let offset = if flush {
        chunk - tile.min(chunk)
    } else {
        chunk - 1
    };
    let touched = ((offset + side - 1) / chunk + 1).min(u64::from(source).div_ceil(chunk));
    touched.saturating_mul(chunk)
}

/// Exact rational `(num, den)` source pixels per level-`level` texel along `(x, y)`
/// matching `veldmap_core::tile::cell_uv_rect`'s `2^level` base-pixel stride across
/// exact, `ceil`, and GDAL `floor` overviews.
fn source_scale(base: (u32, u32), source: (u32, u32), level: u8) -> ((u128, u128), (u128, u128)) {
    let (bw, bh) = base;
    let (sw, sh) = source;
    let lvl = u32::from(level).min(62);
    let lw = level_size(bw, lvl).max(1);
    let lh = level_size(bh, lvl).max(1);

    if sw == lw && sh == lh {
        return ((1, 1), (1, 1));
    }

    for k in 0..=lvl {
        if sw == level_size(bw, k) && sh == level_size(bh, k) {
            let stride = 1u128 << (lvl - k);
            return ((stride, 1), (stride, 1));
        }
    }

    let step = 1u128 << lvl;
    (
        (u128::from(sw) * step, u128::from(bw.max(1))),
        (u128::from(sh) * step, u128::from(bh.max(1))),
    )
}

pub(super) struct Region {
    pub(super) sx0: u64,
    pub(super) sx1: u64,
    pub(super) sy0: u64,
    pub(super) sy1: u64,
    pub(super) window: Window,
}

#[inline]
fn div_ceil_i128(num: i128, den: i128) -> i128 {
    debug_assert!(den > 0);
    if num >= 0 {
        (num + den - 1) / den
    } else {
        num / den
    }
}

pub(super) fn region_of(
    (tx, ty): (u32, u32),
    (tw, th): (u32, u32),
    base: (u32, u32),
    source: (u32, u32),
    level: u8,
    gutter: u8,
) -> Region {
    let (sw, sh) = source;
    let ((num_x, den_x), (num_y, den_y)) = source_scale(base, source, level);
    let g = i128::from(gutter);
    let x0 = i128::from(tx) * i128::from(RASTER_TILE_SIZE) - g;
    let y0 = i128::from(ty) * i128::from(RASTER_TILE_SIZE) - g;
    let out_w = i128::from(tw) + 2 * g;
    let out_h = i128::from(th) + 2 * g;

    if gutter == 0 && num_x == den_x && num_y == den_y {
        let sx0 = (x0 as u128).min(u128::from(sw).saturating_sub(1)) as u64;
        let sy0 = (y0 as u128).min(u128::from(sh).saturating_sub(1)) as u64;
        let sx1 = (u128::from(sx0) + u128::from(tw)).min(u128::from(sw)) as u64;
        let sy1 = (u128::from(sy0) + u128::from(th)).min(u128::from(sh)) as u64;
        let window = Window {
            x0: 0.0,
            y0: 0.0,
            x1: (sx1 - sx0) as f64,
            y1: (sy1 - sy0) as f64,
        };
        return Region {
            sx0,
            sx1,
            sy0,
            sy1,
            window,
        };
    }

    let axis =
        |start_t: i128, extent_t: i128, num: u128, den: u128, side: u32| -> (u64, u64, f64, f64) {
            let num_i = num as i128;
            let den_i = den as i128;
            let end_t = start_t + extent_t;
            let start_num = start_t * num_i;
            let end_num = end_t * num_i;
            let side_i = i128::from(side);
            let max_start = side_i.saturating_sub(1);
            let s0 = start_num.div_euclid(den_i).clamp(0, max_start);
            let s1 = div_ceil_i128(end_num, den_i).clamp(0, side_i).max(s0);
            let s0_num = s0 * den_i;
            let w0 = ((start_num - s0_num) as f64) / (den_i as f64);
            let w1 = ((end_num - s0_num) as f64) / (den_i as f64);
            (s0 as u64, s1 as u64, w0, w1)
        };

    let (sx0, sx1, x0_win, x1_win) = axis(x0, out_w, num_x, den_x, sw);
    let (sy0, sy1, y0_win, y1_win) = axis(y0, out_h, num_y, den_y, sh);
    Region {
        sx0,
        sx1,
        sy0,
        sy1,
        window: Window {
            x0: x0_win,
            y0: y0_win,
            x1: x1_win,
            y1: y1_win,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_for_and_region_of_align_npot_base_ceil_and_gdal_floor_overviews() {
        // Narrow 1x2048 raster: overview (1, 1024) has equal width to base, must still be picked.
        let narrow = Grid {
            chunk: (1, 512),
            overviews: vec![Overview {
                image: 1,
                width: 1,
                height: 1024,
                chunk: (1, 512),
            }],
            depth: 4,
        };
        assert_eq!(narrow.source_for((1, 2048), 1, 1024), (1, 1, 1024));

        // 8000x5000 at level 4 (lw=500, lh=313, 2^4 = 16):
        // 1) Base IFD (8000x5000): window.y1 = 313 * 16 = 5008.0 so row 312 spans [4992, 5000).
        let r_base = region_of((0, 0), (500, 313), (8000, 5000), (8000, 5000), 4, 0);
        assert_eq!(
            (r_base.sx0, r_base.sx1, r_base.sy0, r_base.sy1),
            (0, 8000, 0, 5000)
        );
        assert!((r_base.window.y1 - 5008.0).abs() < 1e-12);

        // 2) VeldMap `ceil` overview at level 3 (1000x625): window.y1 = 313 * 2 = 626.0.
        let r_ceil = region_of((0, 0), (500, 313), (8000, 5000), (1000, 625), 4, 0);
        assert!((r_ceil.window.y1 - 626.0).abs() < 1e-12);

        // 3) GDAL `floor` overview at level 4 (500x312): 312 rows cover 5000 base px (312.5 level-4 texels),
        // so 313 level-4 texels span `313 * 312 * 16 / 5000 = 312.4992` overview rows.
        let r_gdal = region_of((0, 0), (500, 313), (8000, 5000), (500, 312), 4, 0);
        assert_eq!(r_gdal.sy1, 312);
        assert!((r_gdal.window.y1 - 312.4992).abs() < 1e-9);

        // 4) `gutter = 1` signed halo coordinates at tile (0, 0) and interior tile (1, 0).
        let r_g0 = region_of((0, 0), (512, 512), (2048, 2048), (2048, 2048), 0, 1);
        assert_eq!((r_g0.sx0, r_g0.sx1, r_g0.sy0, r_g0.sy1), (0, 513, 0, 513));
        assert!((r_g0.window.x0 - (-1.0)).abs() < 1e-12);
        assert!((r_g0.window.x1 - 513.0).abs() < 1e-12);

        let r_g1 = region_of((1, 0), (512, 512), (2048, 2048), (2048, 2048), 0, 1);
        assert_eq!(
            (r_g1.sx0, r_g1.sx1, r_g1.sy0, r_g1.sy1),
            (511, 1025, 0, 513)
        );
        assert!((r_g1.window.x0 - 0.0).abs() < 1e-12);
        assert!((r_g1.window.x1 - 514.0).abs() < 1e-12);
    }

    #[test]
    fn gutter1_forces_non_flush_chunk_spanning_in_footprint_budget() {
        // 512x512 chunks: gutter=0 flush-aligns to 1x1=1 chunk (1 MiB in R32Float),
        // while gutter=1 spans 3x3=9 chunks (9 MiB in R32Float).
        let g512 = Grid {
            chunk: (512, 512),
            overviews: Vec::new(),
            depth: 4,
        };
        let mut budget = MemoryBudget::for_host_ram(8 * 1024 * 1024 * 1024);
        budget.decoded_chunk_cache_bytes = 8 * 1024 * 1024; // fits 4 chunks (4 MiB), rejects 9 chunks (9 MiB)
        budget.region_cap_bytes = 4 * 1024 * 1024;
        assert!(
            g512.footprint((4096, 4096), 0, PixelFormat::R32Float, 0, &budget)
                .is_some()
        );
        assert!(
            g512.footprint((4096, 4096), 0, PixelFormat::R32Float, 1, &budget)
                .is_none(),
            "gutter=1 must account 3x3=9 spanned 512x512 chunks (9 MiB > 8 MiB)"
        );
        budget.decoded_chunk_cache_bytes = 9 * 1024 * 1024;
        assert!(
            g512.footprint((4096, 4096), 0, PixelFormat::R32Float, 1, &budget)
                .is_some()
        );

        // 256x256 chunks: gutter=1 spans 4x4=16 chunks (4 MiB in R32Float).
        assert_eq!(spanned(514, 256, 4096, true, 1), 4 * 256);
        assert_eq!(spanned(514, 512, 4096, true, 1), 3 * 512);
    }

    #[test]
    fn direct_peak_does_not_double_count_global_chunk_cache() {
        let mut budget = MemoryBudget::for_host_ram(16 * 1024 * 1024 * 1024);
        // Even when decode_working_bytes <= decoded_chunk_cache_bytes, a small
        // tiled 1024x1024 source must still fit pointwise because SharedChunkCache
        // has its own independent startup cap.
        budget.decoded_chunk_cache_bytes = 64 * 1024 * 1024;
        budget.decode_working_bytes = 32 * 1024 * 1024;
        let g = Grid {
            chunk: (256, 256),
            overviews: Vec::new(),
            depth: 4,
        };
        let peak = g
            .direct_peak((1024, 1024), 0, &budget)
            .expect("level 0 qualifies pointwise");
        assert!(
            peak.total() < 8 * 1024 * 1024,
            "direct_peak must not include 64 MiB global chunk cache; got {} B ({})",
            peak.total(),
            peak.note()
        );
        assert!(peak.fits(budget.decode_working_bytes));
    }
}
