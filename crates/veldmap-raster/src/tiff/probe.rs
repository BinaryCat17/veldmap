//! Zoom-invariant base-IFD cursor pixel probing for GeoTIFF sources.
//!
//! Strictly unidirectional helper module above [`super::ifd`],
//! [`super::chunk_reader`], and [`super::raw_decode`]. Reuses
//! `SharedChunkCache` for sample types lossless in `Rgba8UnormSrgb`,
//! `R32Float`, `R8Uint`, and `R16Uint`, while falling back to direct raw-chunk
//! `f64` reads for `U32`/`I32`/`F64` rasters whose precision exceeds `f32`'s
//! 24-bit mantissa.

use std::sync::Arc;

use veldmap_core::tile::{PixelFormat, TileStreamSpec};

use crate::RasterError;
use crate::pipeline::{
    BandSample, ChunkCachePolicy, ChunkKey, DecodeContext, DecodedChunk, DisplayMapping,
    SampleType, chunk_working_bytes, is_data_f64, read_native_sample_f64,
};

use super::chunk_reader::fetch_base_chunk_with_policy;
use super::ifd::{CachedIfd, ChunkDims, ChunkPixelLoc};
use super::raw_decode::{RawChunkPayload, decode_raw_chunk};
use super::view::TiffSourceView;

/// Maximum decoded bytes allowed for a single base-IFD chunk during interactive
/// cursor readouts (`16 MiB`).
const MAX_CURSOR_CHUNK_BYTES: u64 = 16 * 1024 * 1024;

fn admit_cursor_chunk_bytes(
    ctx: &DecodeContext<'_>,
    dims: ChunkDims,
    raw_depth: u32,
    out_bpp: Option<u32>,
) -> Result<u64, RasterError> {
    let chunk_cap = (ctx.budget.decoded_chunk_cache_bytes as u64).min(MAX_CURSOR_CHUNK_BYTES);
    match out_bpp {
        Some(bpp) => {
            let out_bytes = u64::from(dims.data_w)
                .saturating_mul(u64::from(dims.data_h))
                .saturating_mul(u64::from(bpp));
            if out_bytes > chunk_cap {
                return Err(RasterError::LimitExceeded {
                    width: dims.data_w,
                    height: dims.data_h,
                    estimated_bytes: out_bytes,
                    limit_bytes: chunk_cap,
                });
            }
            let working_bytes = chunk_working_bytes(dims.stored_w, dims.stored_h, raw_depth, bpp);
            if working_bytes > ctx.budget.decode_working_bytes {
                return Err(RasterError::LimitExceeded {
                    width: dims.stored_w,
                    height: dims.stored_h,
                    estimated_bytes: working_bytes,
                    limit_bytes: ctx.budget.decode_working_bytes,
                });
            }
            Ok(working_bytes)
        }
        None => {
            let raw_bytes = u64::from(dims.stored_w)
                .saturating_mul(u64::from(dims.stored_h))
                .saturating_mul(u64::from(raw_depth));
            let cap = chunk_cap.min(ctx.budget.decode_working_bytes);
            if raw_bytes > cap {
                return Err(RasterError::LimitExceeded {
                    width: dims.stored_w,
                    height: dims.stored_h,
                    estimated_bytes: raw_bytes,
                    limit_bytes: cap,
                });
            }
            Ok(raw_bytes)
        }
    }
}

/// Extract pixel bytes `(chunk, off, end)` from an already-decoded chunk at
/// `(local_x, local_y)`, returning `None` if out of bounds.
fn slice_chunk_pixel(
    chunk: Arc<DecodedChunk>,
    local_x: u32,
    local_y: u32,
    bpp: usize,
) -> Option<(Arc<DecodedChunk>, usize, usize)> {
    if local_x >= chunk.width || local_y >= chunk.height {
        return None;
    }
    let off = (local_y as usize)
        .saturating_mul(chunk.width as usize)
        .saturating_add(local_x as usize)
        .saturating_mul(bpp);
    let end = off.saturating_add(bpp);
    if end > chunk.data.len() {
        return None;
    }
    Some((chunk, off, end))
}

/// Read-only overview-IFD fallback in `SharedChunkCache`: when base IFD `0`
/// misses under `ChunkCachePolicy::ReadOnly` (e.g. while hovering at 10–63 km
/// zoom where only overview IFDs have been decoded), walk overview IFDs
/// finest-resolution first and return the first cached pixel with zero I/O.
fn fetch_cached_overview_pixel_bytes(
    view: TiffSourceView<'_>,
    spec: TileStreamSpec,
    (px, py): (u32, u32),
    ctx: &DecodeContext<'_>,
) -> Option<(Arc<DecodedChunk>, usize, usize)> {
    if ctx.cancel.is_cancelled() || view.ifds.len() <= 1 {
        return None;
    }
    let base = view.base_ifd();
    if base.width == 0 || base.height == 0 {
        return None;
    }
    let bpp = spec.format.bytes_per_pixel();
    let mut candidates: Vec<&CachedIfd> = view.ifds[1..]
        .iter()
        .filter(|ifd| ifd.image > 0 && ifd.width > 0 && ifd.height > 0)
        .collect();
    // Finest overview first (largest pixel area).
    candidates.sort_by(|a, b| {
        let area_a = u64::from(a.width).saturating_mul(u64::from(a.height));
        let area_b = u64::from(b.width).saturating_mul(u64::from(b.height));
        area_b.cmp(&area_a).then_with(|| a.image.cmp(&b.image))
    });
    let base_cx = f64::from(px) + 0.5;
    let base_cy = f64::from(py) + 0.5;
    let base_w = f64::from(base.width);
    let base_h = f64::from(base.height);
    let nodata_key = view.nodata_override.cache_key();

    for ov_ifd in candidates {
        let ov_x = ((base_cx * f64::from(ov_ifd.width) / base_w).floor() as u32)
            .min(ov_ifd.width.saturating_sub(1));
        let ov_y = ((base_cy * f64::from(ov_ifd.height) / base_h).floor() as u32)
            .min(ov_ifd.height.saturating_sub(1));
        let Ok(ov_loc) = ov_ifd.chunk_loc(ov_x, ov_y) else {
            continue;
        };
        let key = ChunkKey::from_spec(
            view.source_id,
            spec,
            nodata_key,
            ov_ifd.image,
            ov_loc.chunk_index,
        );
        if let Some(chunk) = ctx.chunk_cache.get_cached(&key)
            && let Some(hit) = slice_chunk_pixel(chunk, ov_loc.local_x, ov_loc.local_y, bpp)
        {
            return Some(hit);
        }
    }
    None
}

/// Fetch a base-IFD cached chunk and extract the byte slice for the pixel at
/// `loc`, returning `Ok(None)` when the chunk is unavailable or out of bounds.
///
/// When `allow_overview_fallback` is `true` and base IFD `0` misses under
/// `ChunkCachePolicy::ReadOnly`, walks cached overview IFDs finest-first with
/// zero I/O.
#[expect(
    clippy::too_many_arguments,
    reason = "pixel byte fetch threads view, stream spec, base pixel, chunk location, raw depth, remote/overview flags, lazy display mapping, and decode context"
)]
fn fetch_cached_pixel_bytes(
    view: TiffSourceView<'_>,
    spec: TileStreamSpec,
    base_px: (u32, u32),
    loc: ChunkPixelLoc,
    raw_depth: u32,
    allow_remote_io: bool,
    allow_overview_fallback: bool,
    get_mapping: impl FnOnce() -> Result<Option<DisplayMapping>, RasterError>,
    ctx: &DecodeContext<'_>,
) -> Result<Option<(Arc<DecodedChunk>, usize, usize)>, RasterError> {
    let bpp = spec.format.bytes_per_pixel();
    admit_cursor_chunk_bytes(ctx, loc.dims, raw_depth, Some(bpp as u32))?;
    let policy = if view.access.byte_source.is_remote() && !allow_remote_io {
        ChunkCachePolicy::ReadOnly
    } else {
        ChunkCachePolicy::ReadWrite
    };
    if let Some(chunk) =
        fetch_base_chunk_with_policy(view, spec, loc.chunk_index, policy, get_mapping, ctx)?
    {
        return Ok(slice_chunk_pixel(chunk, loc.local_x, loc.local_y, bpp));
    }
    if policy == ChunkCachePolicy::ReadOnly && allow_overview_fallback {
        return Ok(fetch_cached_overview_pixel_bytes(view, spec, base_px, ctx));
    }
    Ok(None)
}

fn scalar_sample(raw: f64, nodata: Option<f64>, scale: f64, offset: f64) -> BandSample {
    if !is_data_f64(raw, nodata) {
        return BandSample::Nodata;
    }
    BandSample::Scalar {
        raw,
        physical: raw.mul_add(scale, offset),
    }
}

fn categorical_sample(value: u32, nodata: Option<f64>) -> BandSample {
    if !is_data_f64(f64::from(value), nodata) {
        BandSample::Nodata
    } else {
        BandSample::Categorical(value)
    }
}

/// Sample one rendered display RGBA8 pixel at `(px, py)` from the base IFD
/// (falling back to the finest cached overview IFD in `SharedChunkCache` when
/// `allow_overview_fallback` is `true` and base IFD 0 is uncached).
///
/// Evaluates `get_mapping` lazily only after cursor chunk budget admission
/// succeeds, preventing stretch I/O on probes rejected by `LimitExceeded`.
pub(super) fn sample_display_rgba(
    view: TiffSourceView<'_>,
    spec: TileStreamSpec,
    (px, py): (u32, u32),
    allow_remote_io: bool,
    allow_overview_fallback: bool,
    get_mapping: impl FnOnce() -> Result<DisplayMapping, RasterError>,
    ctx: &DecodeContext<'_>,
) -> Result<BandSample, RasterError> {
    let base = view.base_ifd();
    let loc = base.chunk_loc(px, py)?;
    let Some((chunk, off, end)) = fetch_cached_pixel_bytes(
        view,
        spec,
        (px, py),
        loc,
        base.raw_pixel_bytes(),
        allow_remote_io,
        allow_overview_fallback,
        || get_mapping().map(Some),
        ctx,
    )?
    else {
        return Ok(BandSample::Unavailable);
    };
    let px_bytes = &chunk.data[off..end];
    let rgba = [px_bytes[0], px_bytes[1], px_bytes[2], px_bytes[3]];
    Ok(if rgba[3] > 0 {
        BandSample::Rgba(rgba)
    } else {
        BandSample::Nodata
    })
}

/// Sample one scientific or categorical band pixel at `(px, py)` from the base
/// IFD, using `SharedChunkCache` whenever lossless and falling back to direct
/// native `f64` reads for `U32`/`I32`/`F64` scientific rasters.
///
/// When `allow_remote_io` is `false`, remote sources stay strictly cache-only
/// so interactive hover probes never block on uncached HTTP Range reads; when
/// `allow_overview_fallback` is also `true`, misses on base IFD `0` check
/// cached overview IFDs finest-first in `SharedChunkCache`.
#[expect(
    clippy::too_many_arguments,
    reason = "indexed band probe threads view, stream spec, band index, affine scaling, pixel coords, remote/overview flags, and decode context"
)]
pub(super) fn sample_indexed_band(
    view: TiffSourceView<'_>,
    spec: TileStreamSpec,
    band_idx: usize,
    scale_offset: (f64, f64),
    (px, py): (u32, u32),
    allow_remote_io: bool,
    allow_overview_fallback: bool,
    ctx: &DecodeContext<'_>,
) -> Result<BandSample, RasterError> {
    let base = view.base_ifd();
    let loc = base.chunk_loc(px, py)?;
    // Detect sparse TIFF chunks upfront before consulting `SharedChunkCache` so
    // sparse categorical chunks with `nodata == None` return `Nodata` rather
    // than dense zero-fill `Categorical(0)` (matching `region.rs`).
    let (chunk_off, chunk_len) = base.chunk_span(base.band_plane(band_idx), loc.chunk_index)?;
    if chunk_off == 0 || chunk_len == 0 {
        return Ok(BandSample::Nodata);
    }
    let is_remote = view.access.byte_source.is_remote();
    let needs_raw_f64 = (!is_remote || allow_remote_io)
        && spec.format == PixelFormat::R32Float
        && matches!(
            base.sample_type,
            SampleType::U32 | SampleType::I32 | SampleType::F64
        );
    if needs_raw_f64 {
        sample_raw_f64_band(view, base, band_idx, scale_offset, loc, ctx)
    } else {
        sample_cached_band(
            view,
            spec,
            band_idx,
            scale_offset,
            (px, py),
            loc,
            allow_remote_io,
            allow_overview_fallback,
            ctx,
        )
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "cached band probe threads view, stream spec, band index, affine scaling, base pixel, chunk location, remote/overview flags, and decode context"
)]
fn sample_cached_band(
    view: TiffSourceView<'_>,
    spec: TileStreamSpec,
    band_idx: usize,
    (scale, offset): (f64, f64),
    base_px: (u32, u32),
    loc: ChunkPixelLoc,
    allow_remote_io: bool,
    allow_overview_fallback: bool,
    ctx: &DecodeContext<'_>,
) -> Result<BandSample, RasterError> {
    let base = view.base_ifd();
    let Some((chunk, off, end)) = fetch_cached_pixel_bytes(
        view,
        spec,
        base_px,
        loc,
        base.band_raw_pixel_bytes(),
        allow_remote_io,
        allow_overview_fallback,
        || Ok(None),
        ctx,
    )?
    else {
        return Ok(BandSample::Unavailable);
    };
    let slice = &chunk.data[off..end];
    let band_nodata = view.nodata_for_band(band_idx);
    match spec.format {
        PixelFormat::R8Uint => Ok(categorical_sample(u32::from(slice[0]), band_nodata)),
        PixelFormat::R16Uint => {
            let v = u16::from_ne_bytes([slice[0], slice[1]]);
            if spec.is_scientific_u16() {
                Ok(scalar_sample(f64::from(v), band_nodata, scale, offset))
            } else {
                Ok(categorical_sample(u32::from(v), band_nodata))
            }
        }
        PixelFormat::R32Float => {
            let raw = f64::from(f32::from_ne_bytes([slice[0], slice[1], slice[2], slice[3]]));
            // Cached R32Float chunks already map declared nodata to `f32::NAN`,
            // so pass `nodata = None` (checking finiteness only).
            Ok(scalar_sample(raw, None, scale, offset))
        }
        PixelFormat::Rgba8UnormSrgb => Ok(BandSample::Unavailable),
    }
}

fn sample_raw_f64_band(
    view: TiffSourceView<'_>,
    base: &CachedIfd,
    band_idx: usize,
    (scale, offset): (f64, f64),
    loc: ChunkPixelLoc,
    ctx: &DecodeContext<'_>,
) -> Result<BandSample, RasterError> {
    let chunk_raw_bytes =
        admit_cursor_chunk_bytes(ctx, loc.dims, base.band_raw_pixel_bytes(), None)?;
    let _lease = ctx
        .budget_tracker
        .reserve_blocking(chunk_raw_bytes, ctx.cancel)?;
    let (cdw, cdh, payload) = decode_raw_chunk(
        view.access,
        base,
        base.band_plane(band_idx),
        loc.chunk_index,
        ctx.cancel,
    )?;
    let RawChunkPayload::Bytes(data) = payload else {
        return Ok(BandSample::Nodata);
    };
    let lx = loc.local_x as usize;
    let ly = loc.local_y as usize;
    if lx >= cdw as usize || ly >= cdh as usize {
        return Ok(BandSample::Unavailable);
    }
    let (stride, ch_off) = base.band_stride_offset(band_idx);
    let sample_idx = (ly * (cdw as usize) + lx) * stride + ch_off;
    let Some(raw) = read_native_sample_f64(&data, base.sample_type, sample_idx) else {
        return Ok(BandSample::Unavailable);
    };
    Ok(scalar_sample(
        raw,
        view.nodata_for_band(band_idx),
        scale,
        offset,
    ))
}
