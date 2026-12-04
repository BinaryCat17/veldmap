//! Single-pass pyramid band cascade (`Cascade`): builds every coarser pyramid
//! level from a top-to-bottom stream of base-level row bands with exact 2x2
//! block alignment, optional overlap buffering (`gutter = 1` with NaN OOB for
//! `R32Float` DEM relief streams; `gutter = 1..=2` with edge-clamped OOB for
//! categorical `R8Uint`/`R16Uint` QA mask streams), and predictable working
//! memory (`bytes`) across `Rgba8UnormSrgb`, `R32Float`, `R8Uint`, and
//! `R16Uint` tracks.

use veldmap_core::tile::{PixelFormat, RASTER_TILE_SIZE, grid_dim, tile_extent};

use crate::RasterError;

use super::resample::{
    UintResampleMode, bleed_alpha, halve_f32, halve_r16u, halve_rgba8, halve_uint_nearest,
};

/// Structured tile payload emitted by [`super::RasterSource::produce_pass`]
/// and internal pyramid drivers.
#[derive(Clone, Debug)]
pub struct EmittedTile {
    pub level: u8,
    pub x: u32,
    pub y: u32,
    /// Total encoded tile width in texels (`valid_w + 2 * gutter`).
    pub width: u32,
    /// Total encoded tile height in texels (`valid_h + 2 * gutter`).
    pub height: u32,
    /// Valid interior width in texels (excluding border gutters).
    pub valid_w: u32,
    /// Valid interior height in texels (excluding border gutters).
    pub valid_h: u32,
    /// Border gutter width in texels (`0` for standard tiles, `1` for DEM
    /// relief tiles, `2` for categorical QA mask tiles).
    pub gutter: u8,
    /// Tightly packed row-major pixel bytes (`width * height * bpp`).
    pub bytes: Vec<u8>,
}

impl EmittedTile {
    /// Construct an unguttered tile (`width == valid_w`, `height == valid_h`,
    /// `gutter == 0`).
    pub fn unguttered(level: u8, x: u32, y: u32, width: u32, height: u32, bytes: Vec<u8>) -> Self {
        Self {
            level,
            x,
            y,
            width,
            height,
            valid_w: width,
            valid_h: height,
            gutter: 0,
            bytes,
        }
    }
}

/// Callback invoked whenever a cascade or pointwise tile is completed.
pub type TileEmit<'a> = &'a mut dyn FnMut(EmittedTile) -> Result<(), RasterError>;

/// Wrap a display-track [`TileEmit`] callback so every emitted RGBA8 tile runs
/// [`bleed_alpha`] before delivery (kept composable outside [`Cascade`] so
/// non-display scientific/categorical tracks never bleed alpha).
pub(crate) fn bleed_display_emit<'a>(
    emit: TileEmit<'a>,
) -> impl FnMut(EmittedTile) -> Result<(), RasterError> + 'a {
    move |mut tile| {
        bleed_alpha(&mut tile.bytes, tile.width, tile.height);
        emit(tile)
    }
}

struct CascadeBand {
    level: u8,
    width: u32,
    height: u32,
    top: u32,
    filled: u32,
    buf: Vec<u8>,
    /// Saved last `prev_count` (`<= gutter`) rows of the previous flushed tile
    /// band for top-halo continuity (`0` bytes when `gutter == 0`).
    prev_rows: Vec<u8>,
    prev_count: u32,
    /// Buffered lookahead rows (`next_filled <= gutter`) from the next tile
    /// band for bottom-halo continuity (`0` bytes when `gutter == 0`).
    next_rows: Vec<u8>,
    next_filled: u32,
}

impl CascadeBand {
    fn new(level: u8, width: u32, height: u32, bpp: usize, gutter: u8) -> Self {
        let rows = height.min(RASTER_TILE_SIZE);
        let halo_bytes = (usize::from(gutter)) * (width as usize) * bpp;
        Self {
            level,
            width,
            height,
            top: 0,
            filled: 0,
            buf: vec![0; (width as usize) * (rows as usize) * bpp],
            prev_rows: vec![0; halo_bytes],
            prev_count: 0,
            next_rows: vec![0; halo_bytes],
            next_filled: 0,
        }
    }

    fn rows(&self) -> u32 {
        (self.height - self.top).min(RASTER_TILE_SIZE)
    }
}

/// Exact working memory in bytes required by [`Cascade`] for `(base_w, base_h)`
/// in `format` with `gutter` (`0..=2`).
pub(crate) fn bytes(base_w: u32, base_h: u32, format: PixelFormat, gutter: u8) -> u64 {
    let bpp = format.bytes_per_pixel() as u64;
    bands_bytes(base_w, base_h, bpp, gutter)
        .saturating_add(flush_bytes(base_w, base_h, bpp, gutter))
}

fn bands_bytes(base_w: u32, base_h: u32, bpp: u64, gutter: u8) -> u64 {
    let extra_rows = 2 * u64::from(gutter);
    levels(base_w, base_h)
        .map(|(w, h, _)| {
            let rows = u64::from(h.min(RASTER_TILE_SIZE)).saturating_add(extra_rows);
            u64::from(w).saturating_mul(rows).saturating_mul(bpp)
        })
        .sum()
}

fn flush_bytes(base_w: u32, base_h: u32, bpp: u64, gutter: u8) -> u64 {
    let pad = 2 * u64::from(gutter);
    let halves: u64 = levels(base_w, base_h)
        .filter(|(_, _, is_apex)| !is_apex)
        .map(|(w, h, _)| {
            let rows = u64::from(h.min(RASTER_TILE_SIZE));
            u64::from(w.div_ceil(2)) * rows.div_ceil(2) * bpp
        })
        .sum();
    let tile = levels(base_w, base_h)
        .map(|(w, h, _)| {
            let tw = u64::from(w.min(RASTER_TILE_SIZE)).saturating_add(pad);
            let th = u64::from(h.min(RASTER_TILE_SIZE)).saturating_add(pad);
            tw.saturating_mul(th).saturating_mul(bpp)
        })
        .max()
        .unwrap_or(0);
    halves.saturating_add(tile)
}

fn levels(base_w: u32, base_h: u32) -> impl Iterator<Item = (u32, u32, bool)> {
    let (mut w, mut h) = (base_w, base_h);
    let mut done = false;
    std::iter::from_fn(move || {
        if done || w == 0 || h == 0 {
            return None;
        }
        let is_apex = w.max(h) <= RASTER_TILE_SIZE;
        let item = (w, h, is_apex);
        done = is_apex;
        w = w.div_ceil(2);
        h = h.div_ceil(2);
        Some(item)
    })
}

/// Append one guttered row of length `tw + 2 * gutter` to `dst`:
/// - `nan_oob = true` (`R32Float` DEM relief) fills out-of-bounds halo texels
///   with `f32::NAN`.
/// - `nan_oob = false` (categorical `R8Uint`/`R16Uint` QA masks) edge-clamps
///   out-of-bounds halo texels to the nearest valid pixel, matching
///   `resample_uint_nearest_window`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal gutter row copy helper keeps explicit slice geometry parameters"
)]
fn push_gutter_row(
    dst: &mut Vec<u8>,
    src_row: Option<&[u8]>,
    x_start: usize,
    tw: usize,
    full_w: usize,
    bpp: usize,
    gutter: usize,
    nan_oob: bool,
) {
    let nan = f32::NAN.to_ne_bytes();
    let Some(row) = src_row else {
        debug_assert!(nan_oob && bpp == 4);
        for _ in 0..tw + 2 * gutter {
            dst.extend_from_slice(&nan);
        }
        return;
    };
    let last_px_off = (full_w - 1) * bpp;
    for step in (1..=gutter).rev() {
        if let Some(sx) = x_start.checked_sub(step) {
            let off = sx * bpp;
            dst.extend_from_slice(&row[off..off + bpp]);
        } else if nan_oob {
            dst.extend_from_slice(&nan);
        } else {
            dst.extend_from_slice(&row[0..bpp]);
        }
    }
    let body_off = x_start * bpp;
    dst.extend_from_slice(&row[body_off..body_off + tw * bpp]);
    let x_end = x_start + tw;
    for step in 0..gutter {
        let sx = x_end + step;
        if sx < full_w {
            let off = sx * bpp;
            dst.extend_from_slice(&row[off..off + bpp]);
        } else if nan_oob {
            dst.extend_from_slice(&nan);
        } else {
            dst.extend_from_slice(&row[last_px_off..last_px_off + bpp]);
        }
    }
}

/// Top-to-bottom streaming typed pyramid builder.
pub(crate) struct Cascade {
    format: PixelFormat,
    gutter: u8,
    uint_mode: UintResampleMode,
    bands: Vec<CascadeBand>,
}

impl Cascade {
    /// Allocate cascade bands for `format` and `gutter` (`0..=1` on `R32Float`,
    /// `0..=2` on categorical `R8Uint`/`R16Uint`) from `base_level` up to the
    /// single-tile apex, using nearest-neighbor resampling for `R8Uint`/`R16Uint`.
    pub(crate) fn new(
        base_level: u8,
        base_w: u32,
        base_h: u32,
        format: PixelFormat,
        gutter: u8,
    ) -> Self {
        Self::with_uint_mode(
            base_level,
            base_w,
            base_h,
            format,
            gutter,
            UintResampleMode::Nearest,
        )
    }

    /// Allocate cascade bands with explicit unsigned-integer resampling
    /// semantics (`Nearest` for categorical/QA vs `ScientificU16` for
    /// lossless scientific optical `R16Uint`).
    pub(crate) fn with_uint_mode(
        base_level: u8,
        base_w: u32,
        base_h: u32,
        format: PixelFormat,
        gutter: u8,
        uint_mode: UintResampleMode,
    ) -> Self {
        let effective_gutter = match (format, uint_mode, gutter) {
            (PixelFormat::R32Float, _, 1) => 1,
            (PixelFormat::R8Uint | PixelFormat::R16Uint, UintResampleMode::Nearest, 1 | 2) => {
                gutter
            }
            (_, _, 0) => 0,
            _ => {
                debug_assert_eq!(
                    gutter, 0,
                    "Cascade only supports gutter=1 on R32Float and gutter=1..=2 on categorical R8Uint/R16Uint"
                );
                0
            }
        };
        let bpp = format.bytes_per_pixel();
        let bands = levels(base_w, base_h)
            .enumerate()
            .map(|(idx, (w, h, _))| {
                CascadeBand::new(
                    base_level.saturating_add(idx as u8),
                    w,
                    h,
                    bpp,
                    effective_gutter,
                )
            })
            .collect();
        Self {
            format,
            gutter: effective_gutter,
            uint_mode,
            bands,
        }
    }

    /// Feed `nrows` contiguous rows at `base_level`.
    pub(crate) fn push_rows(
        &mut self,
        rows: &[u8],
        nrows: u32,
        emit: TileEmit<'_>,
    ) -> Result<(), RasterError> {
        if self.bands.is_empty() {
            return Ok(());
        }
        self.feed(0, rows, nrows, emit)
    }

    /// Flush all incomplete or lookahead-deferred bottom-edge bands top-down.
    pub(crate) fn finish(mut self, emit: TileEmit<'_>) -> Result<(), RasterError> {
        for i in 0..self.bands.len() {
            while self.bands[i].filled > 0 {
                self.flush(i, emit)?;
            }
        }
        Ok(())
    }

    fn feed(
        &mut self,
        i: usize,
        data: &[u8],
        nrows: u32,
        emit: TileEmit<'_>,
    ) -> Result<(), RasterError> {
        let bpp = self.format.bytes_per_pixel();
        let width = self.bands[i].width as usize;
        let row_bytes = width
            .checked_mul(bpp)
            .ok_or_else(|| RasterError::Decode("cascade row stride overflow".into()))?;
        let expected_len = (nrows as usize)
            .checked_mul(row_bytes)
            .ok_or_else(|| RasterError::Decode("cascade row slice size overflow".into()))?;
        if data.len() < expected_len {
            return Err(RasterError::Decode(format!(
                "cascade level {} expected at least {expected_len} bytes for {nrows} rows, got {}",
                self.bands[i].level,
                data.len()
            )));
        }
        let mut fed = 0u32;
        while fed < nrows {
            // If the prior full band was deferred waiting for its `gutter`-row
            // bottom-halo lookahead, buffer incoming rows into `next_rows`
            // until we have `need` rows, then flush and carry them into `buf`.
            if self.gutter > 0 && self.bands[i].filled == self.bands[i].rows() {
                let rem = self.bands[i]
                    .height
                    .saturating_sub(self.bands[i].top + self.bands[i].filled);
                let need = u32::from(self.gutter).min(rem);
                if need == 0 {
                    self.flush(i, emit)?;
                    continue;
                }
                let take = (need - self.bands[i].next_filled).min(nrows - fed);
                let src_start = (fed as usize) * row_bytes;
                let copy_len = (take as usize) * row_bytes;
                let dst_start = (self.bands[i].next_filled as usize) * row_bytes;
                self.bands[i].next_rows[dst_start..dst_start + copy_len]
                    .copy_from_slice(&data[src_start..src_start + copy_len]);
                self.bands[i].next_filled += take;
                fed += take;
                if self.bands[i].next_filled == need {
                    self.flush(i, emit)?;
                    let band = &self.bands[i];
                    if band.filled > 0
                        && band.filled == band.rows()
                        && band.top + band.filled >= band.height
                    {
                        self.flush(i, emit)?;
                    }
                }
                continue;
            }

            let band = &mut self.bands[i];
            let take = (band.rows() - band.filled).min(nrows - fed);
            if take == 0 {
                return Err(RasterError::Decode(format!(
                    "cascade level {} received more rows than declared height {}",
                    band.level, band.height
                )));
            }
            let src_start = (fed as usize) * row_bytes;
            let copy_len = (take as usize) * row_bytes;
            let dst_start = (band.filled as usize) * row_bytes;
            band.buf[dst_start..dst_start + copy_len]
                .copy_from_slice(&data[src_start..src_start + copy_len]);
            band.filled += take;
            fed += take;

            let ready_to_flush = band.filled == band.rows()
                && (self.gutter == 0 || band.top + band.filled >= band.height);
            if ready_to_flush {
                self.flush(i, emit)?;
            }
        }
        Ok(())
    }

    fn flush(&mut self, i: usize, emit: TileEmit<'_>) -> Result<(), RasterError> {
        let bpp = self.format.bytes_per_pixel();
        let (level, width, top, rows) = {
            let band = &self.bands[i];
            (band.level, band.width, band.top, band.filled)
        };
        if rows == 0 {
            return Ok(());
        }

        let ty = top / RASTER_TILE_SIZE;
        let width_usize = width as usize;
        let row_bytes = width_usize * bpp;

        if self.gutter == 0 {
            for tx in 0..grid_dim(width) {
                let tw = tile_extent(tx, width);
                let mut tile = Vec::with_capacity((tw as usize) * (rows as usize) * bpp);
                let buf = &self.bands[i].buf;
                for row in 0..rows as usize {
                    let from = (row * width_usize + (tx * RASTER_TILE_SIZE) as usize) * bpp;
                    tile.extend_from_slice(&buf[from..from + (tw as usize) * bpp]);
                }
                emit(EmittedTile::unguttered(level, tx, ty, tw, rows, tile))?;
            }
        } else {
            let g = u32::from(self.gutter);
            let g_usize = g as usize;
            let rows_usize = rows as usize;
            let nan_oob = self.format == PixelFormat::R32Float;
            for tx in 0..grid_dim(width) {
                let tw = tile_extent(tx, width);
                let out_w = tw + 2 * g;
                let out_h = rows + 2 * g;
                let x_start = (tx * RASTER_TILE_SIZE) as usize;
                let tw_usize = tw as usize;
                let mut tile = Vec::with_capacity((out_w as usize) * (out_h as usize) * bpp);
                let band = &self.bands[i];
                let prev_count = band.prev_count as usize;
                let next_count = band.next_filled as usize;
                let top_clamp_row = &band.buf[0..row_bytes];
                let bottom_clamp_row = if next_count > 0 {
                    let off = (next_count - 1) * row_bytes;
                    &band.next_rows[off..off + row_bytes]
                } else {
                    let off = (rows_usize - 1) * row_bytes;
                    &band.buf[off..off + row_bytes]
                };

                // Top halo rows (oldest to newest).
                for dist_above in (1..=g_usize).rev() {
                    let src_row = if dist_above <= prev_count {
                        let off = (prev_count - dist_above) * row_bytes;
                        Some(&band.prev_rows[off..off + row_bytes])
                    } else if nan_oob {
                        None
                    } else {
                        Some(top_clamp_row)
                    };
                    push_gutter_row(
                        &mut tile,
                        src_row,
                        x_start,
                        tw_usize,
                        width_usize,
                        bpp,
                        g_usize,
                        nan_oob,
                    );
                }
                // Interior rows.
                for row in 0..rows_usize {
                    let off = row * row_bytes;
                    let src_row = &band.buf[off..off + row_bytes];
                    push_gutter_row(
                        &mut tile,
                        Some(src_row),
                        x_start,
                        tw_usize,
                        width_usize,
                        bpp,
                        g_usize,
                        nan_oob,
                    );
                }
                // Bottom halo rows (closest to farthest).
                for dist_below in 0..g_usize {
                    let src_row = if dist_below < next_count {
                        let off = dist_below * row_bytes;
                        Some(&band.next_rows[off..off + row_bytes])
                    } else if nan_oob {
                        None
                    } else {
                        Some(bottom_clamp_row)
                    };
                    push_gutter_row(
                        &mut tile,
                        src_row,
                        x_start,
                        tw_usize,
                        width_usize,
                        bpp,
                        g_usize,
                        nan_oob,
                    );
                }

                emit(EmittedTile {
                    level,
                    x: tx,
                    y: ty,
                    width: out_w,
                    height: out_h,
                    valid_w: tw,
                    valid_h: rows,
                    gutter: self.gutter,
                    bytes: tile,
                })?;
            }
            let keep = rows.min(g);
            let keep_start = ((rows - keep) as usize) * row_bytes;
            let keep_len = (keep as usize) * row_bytes;
            let band = &mut self.bands[i];
            band.prev_rows[..keep_len]
                .copy_from_slice(&band.buf[keep_start..keep_start + keep_len]);
            band.prev_count = keep;
        }

        let half = if i + 1 < self.bands.len() {
            let band = &self.bands[i];
            let filled = &band.buf[..width_usize * (rows as usize) * bpp];
            debug_assert_eq!(width.div_ceil(2), self.bands[i + 1].width);
            let halved = match (self.format, self.uint_mode) {
                (PixelFormat::Rgba8UnormSrgb, _) => halve_rgba8(filled, width, rows),
                (PixelFormat::R32Float, _) => halve_f32(filled, width, rows),
                (PixelFormat::R16Uint, UintResampleMode::ScientificU16 { nodata }) => {
                    halve_r16u(filled, width, rows, nodata)
                }
                (PixelFormat::R8Uint | PixelFormat::R16Uint, _) => {
                    halve_uint_nearest(filled, width, rows, bpp)
                }
            };
            Some((halved, rows.div_ceil(2)))
        } else {
            None
        };

        {
            let band = &mut self.bands[i];
            band.top += rows;
            if band.next_filled > 0 {
                let carried = band.next_filled;
                let copy_len = (carried as usize) * row_bytes;
                band.buf[..copy_len].copy_from_slice(&band.next_rows[..copy_len]);
                band.filled = carried;
                band.next_filled = 0;
            } else {
                band.filled = 0;
            }
        }
        if let Some((half_buf, hrows)) = half {
            self.feed(i + 1, &half_buf, hrows, emit)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "cascade_tests.rs"]
mod tests;
