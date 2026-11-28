//! Chunk/tile-iterating base-IFD region planning and decoding for
//! [`super::TiffSource`].
//!
//! Reuses `SharedChunkCache` according to [`ChunkCachePolicy`] for sample types
//! lossless in `R32Float` / `R8Uint` / `R16Uint`, while decoding `U32`/`I32`/`F64`
//! scientific rasters directly in native `f64` (preserving full 53-bit
//! precision on both local and prefetched remote COGs). Reserves
//! `chunk_working_bytes` on `DecodeBudgetTracker` (including full-width strips
//! on stripped local TIFFs) without holding leases across `SharedChunkCache`.

use veldmap_core::tile::{BandKey, PixelFormat, TileStreamSpec};

use crate::RasterError;
use crate::pipeline::{
    ByteRange, ChunkCachePolicy, ChunkKey, Chunked as _, DecodeContext, PixelRect, RegionChunk,
    RegionChunkPlan, RegionChunkValues, SampleType, chunk_working_bytes,
};

use super::chunk_convert::{
    CategoricalFormat, convert_categorical_chunk, for_each_band_sample_f64,
};
use super::chunk_reader::{ChunkReadMode, TiffChunkReader};
use super::ifd::{CachedIfd, ChunkDims};
use super::raw_decode::{RawChunkPayload, decode_raw_chunk};
use super::view::{TiffSourceView, resolve_band_index};

/// Plan all base-IFD chunks intersecting `rect` for `(band, format)`, along
/// with each chunk's validated byte ranges for remote COG prefetch batching.
pub(super) fn plan_tiff_region_chunks(
    view: TiffSourceView<'_>,
    band: BandKey,
    format: PixelFormat,
    rect: PixelRect,
) -> Result<Vec<RegionChunkPlan>, RasterError> {
    if !matches!(
        format,
        PixelFormat::R32Float | PixelFormat::R8Uint | PixelFormat::R16Uint
    ) {
        return Err(RasterError::Decode(format!(
            "region chunk planning requires scientific or categorical format, got {format:?}"
        )));
    }
    let base = view.base_ifd();
    let band_idx = resolve_band_index(base, band)?;
    let clamped = rect.clamp_to(base.width, base.height);
    if clamped.is_empty() || base.chunks_across == 0 {
        return Ok(Vec::new());
    }

    let cw = base.chunk_w.max(1);
    let ch = base.chunk_h.max(1);
    let cx0 = clamped.x0 / cw;
    let cx1 = (clamped.x1() - 1) / cw;
    let cy0 = clamped.y0 / ch;
    let cy1 = (clamped.y1() - 1) / ch;

    let plane = base.band_plane(band_idx);
    let file_len = view.access.byte_source.len();
    let max_chunk_bytes = view.access.max_chunk_bytes;
    let est_chunks = ((cx1 - cx0 + 1) as usize).saturating_mul((cy1 - cy0 + 1) as usize);
    let mut plans = Vec::with_capacity(est_chunks);

    for cy in cy0..=cy1 {
        for cx in cx0..=cx1 {
            let chunk_index = cy
                .checked_mul(base.chunks_across)
                .and_then(|row| row.checked_add(cx))
                .ok_or_else(|| RasterError::Decode("chunk index overflow".to_owned()))?;
            let Some(dims) = base.chunk_dims(chunk_index) else {
                continue;
            };
            let chunk_rect = PixelRect::new(cx * cw, cy * ch, dims.data_w, dims.data_h);
            let mut byte_ranges = Vec::new();
            if let Some(span) =
                base.validated_chunk_span(plane, chunk_index, dims, max_chunk_bytes, file_len)?
            {
                byte_ranges.push(ByteRange {
                    offset: span.offset,
                    len: span.byte_count,
                });
            }
            plans.push(RegionChunkPlan {
                chunk_index,
                rect: chunk_rect,
                byte_ranges,
            });
        }
    }
    Ok(plans)
}

fn chunk_rect_for_index(
    base: &CachedIfd,
    chunk_index: u32,
) -> Result<(PixelRect, ChunkDims), RasterError> {
    let dims = base.chunk_dims(chunk_index).ok_or_else(|| {
        RasterError::Decode(format!(
            "chunk index {chunk_index} out of range for base IFD ({} chunks)",
            base.chunks_per_plane
        ))
    })?;
    let cx = chunk_index % base.chunks_across;
    let cy = chunk_index / base.chunks_across;
    let rect = PixelRect::new(
        cx.saturating_mul(base.chunk_w),
        cy.saturating_mul(base.chunk_h),
        dims.data_w,
        dims.data_h,
    );
    Ok((rect, dims))
}

fn unpack_cached_r32f_to_physical_f64(
    bytes: &[u8],
    pixels: usize,
    scale: f64,
    offset: f64,
) -> Vec<f64> {
    let mut out = Vec::with_capacity(pixels);
    for chunk in bytes.chunks_exact(4).take(pixels) {
        let raw = f64::from(f32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        if raw.is_finite() {
            let phys = raw.mul_add(scale, offset);
            out.push(if phys.is_finite() { phys } else { f64::NAN });
        } else {
            out.push(f64::NAN);
        }
    }
    out.resize(pixels, f64::NAN);
    out
}

fn unpack_cached_categorical_to_u16(bytes: &[u8], format: PixelFormat, pixels: usize) -> Vec<u16> {
    match format {
        PixelFormat::R8Uint => {
            let mut out: Vec<u16> = bytes.iter().take(pixels).map(|&b| u16::from(b)).collect();
            out.resize(pixels, 0);
            out
        }
        PixelFormat::R16Uint => {
            let mut out: Vec<u16> = bytes
                .chunks_exact(2)
                .take(pixels)
                .map(|c| u16::from_ne_bytes([c[0], c[1]]))
                .collect();
            out.resize(pixels, 0);
            out
        }
        _ => vec![0u16; pixels],
    }
}

/// Decode a single base-IFD chunk for `(spec, band_idx)` into physical `f64`
/// scalar values or raw `u16` categorical class IDs.
pub(super) fn read_tiff_region_chunk(
    view: TiffSourceView<'_>,
    spec: TileStreamSpec,
    band_idx: usize,
    (scale, offset): (f64, f64),
    chunk_index: u32,
    cache_policy: ChunkCachePolicy,
    ctx: &DecodeContext<'_>,
) -> Result<RegionChunk, RasterError> {
    if ctx.cancel.is_cancelled() {
        return Err(RasterError::Cancelled);
    }
    let base = view.base_ifd();
    let (rect, dims) = chunk_rect_for_index(base, chunk_index)?;
    let pixels = (dims.data_w as usize).saturating_mul(dims.data_h as usize);

    match spec.format {
        PixelFormat::R32Float => {
            // `U32`/`I32`/`F64` exceed `f32`'s 24-bit mantissa, so always
            // decode them natively in `f64` instead of reading `R32Float` cache.
            let lossless_in_f32 = !matches!(
                base.sample_type,
                SampleType::U32 | SampleType::I32 | SampleType::F64
            );
            if lossless_in_f32 {
                let key = ChunkKey::from_spec(view.source_id, spec, 0, chunk_index);
                if let Some(cached) = ctx.chunk_cache.get_cached(&key) {
                    let values = unpack_cached_r32f_to_physical_f64(
                        &cached.data,
                        pixels,
                        scale,
                        offset,
                    );
                    return Ok(RegionChunk {
                        chunk_index,
                        rect,
                        values: RegionChunkValues::ScalarF64(values),
                    });
                }
                if cache_policy == ChunkCachePolicy::ReadWrite {
                    let mut reader = TiffChunkReader::new(
                        view,
                        spec,
                        None,
                        ChunkReadMode::Pointwise {
                            chunk_cache: ctx.chunk_cache,
                            budget_tracker: ctx.budget_tracker,
                        },
                    );
                    let cached = reader.chunk(0, chunk_index, ctx.cancel)?;
                    let values = unpack_cached_r32f_to_physical_f64(
                        &cached.data,
                        pixels,
                        scale,
                        offset,
                    );
                    return Ok(RegionChunk {
                        chunk_index,
                        rect,
                        values: RegionChunkValues::ScalarF64(values),
                    });
                }
            }

            // Direct native `f64` decode (uncached, FIFO budget-bounded).
            let est_bytes = chunk_working_bytes(
                dims.stored_w,
                dims.stored_h,
                base.band_raw_pixel_bytes(),
                8,
            );
            let _lease = ctx
                .budget_tracker
                .reserve_blocking(est_bytes, ctx.cancel)?;
            let (_dw, _dh, payload) = decode_raw_chunk(
                view.access,
                base,
                base.band_plane(band_idx),
                chunk_index,
                ctx.cancel,
            )?;
            let values = match payload {
                RawChunkPayload::Sparse => vec![f64::NAN; pixels],
                RawChunkPayload::Bytes(data) => {
                    let mut out = Vec::with_capacity(pixels);
                    let nodata = view.nodata_for_band(band_idx);
                    for_each_band_sample_f64(&data, base, band_idx, pixels, 1, nodata, |sample| {
                        let v = match sample {
                            Some(raw) => {
                                let phys = raw.mul_add(scale, offset);
                                if phys.is_finite() { phys } else { f64::NAN }
                            }
                            None => f64::NAN,
                        };
                        out.push(v);
                    });
                    out.resize(pixels, f64::NAN);
                    out
                }
            };
            Ok(RegionChunk {
                chunk_index,
                rect,
                values: RegionChunkValues::ScalarF64(values),
            })
        }
        PixelFormat::R8Uint | PixelFormat::R16Uint => {
            let nodata = view
                .nodata_for_band(band_idx)
                .filter(|v| v.is_finite() && *v >= 0.0 && *v <= f64::from(u32::MAX))
                .map(|v| v.round() as u32);
            let key = ChunkKey::from_spec(view.source_id, spec, 0, chunk_index);
            if let Some(cached) = ctx.chunk_cache.get_cached(&key) {
                let values = unpack_cached_categorical_to_u16(&cached.data, spec.format, pixels);
                return Ok(RegionChunk {
                    chunk_index,
                    rect,
                    values: RegionChunkValues::CategoricalU16 {
                        values,
                        nodata,
                        is_sparse: false,
                    },
                });
            }
            if cache_policy == ChunkCachePolicy::ReadWrite {
                let mut reader = TiffChunkReader::new(
                    view,
                    spec,
                    None,
                    ChunkReadMode::Pointwise {
                        chunk_cache: ctx.chunk_cache,
                        budget_tracker: ctx.budget_tracker,
                    },
                );
                let cached = reader.chunk(0, chunk_index, ctx.cancel)?;
                let values = unpack_cached_categorical_to_u16(&cached.data, spec.format, pixels);
                return Ok(RegionChunk {
                    chunk_index,
                    rect,
                    values: RegionChunkValues::CategoricalU16 {
                        values,
                        nodata,
                        is_sparse: false,
                    },
                });
            }

            let est_bytes = chunk_working_bytes(
                dims.stored_w,
                dims.stored_h,
                base.band_raw_pixel_bytes(),
                2,
            );
            let _lease = ctx
                .budget_tracker
                .reserve_blocking(est_bytes, ctx.cancel)?;
            let (_dw, _dh, payload) = decode_raw_chunk(
                view.access,
                base,
                base.band_plane(band_idx),
                chunk_index,
                ctx.cancel,
            )?;
            let values = match payload {
                RawChunkPayload::Sparse => RegionChunkValues::CategoricalU16 {
                    values: Vec::new(),
                    nodata,
                    is_sparse: true,
                },
                RawChunkPayload::Bytes(data) => {
                    let bytes =
                        convert_categorical_chunk(data, base, band_idx, pixels, CategoricalFormat::U16)?;
                    let values =
                        unpack_cached_categorical_to_u16(&bytes, PixelFormat::R16Uint, pixels);
                    RegionChunkValues::CategoricalU16 {
                        values,
                        nodata,
                        is_sparse: false,
                    }
                }
            };
            Ok(RegionChunk {
                chunk_index,
                rect,
                values,
            })
        }
        PixelFormat::Rgba8UnormSrgb => Err(RasterError::Decode(
            "region chunk reader only supports Scientific (R32Float) and Categorical (R8Uint/R16Uint) formats"
                .to_owned(),
        )),
    }
}
