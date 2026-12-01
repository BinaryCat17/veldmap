//! Chunk/tile-iterating region reader primitives and remote COG prefetch
//! batching helpers for off-UI-thread analytical scans (zonal statistics, 1D
//! time-series, and Float32 GeoTIFF export).
//!
//! ## Precision & Cache Policy
//! - [`ChunkCachePolicy::ReadOnly`] consults [`super::SharedChunkCache`] for
//!   existing hits on lossless sample types (`U8`/`I8`/`U16`/`I16`/`F16`/`F32`
//!   scientific and all `R8Uint`/`R16Uint` categorical streams) without
//!   inserting bulk region chunks, avoiding evicting active viewport tiles.
//! - [`ChunkCachePolicy::ReadWrite`] routes lossless chunks through
//!   `SharedChunkCache::get_or_decode` (ideal for single-pixel 1D probes).
//! - Scientific `R32Float` reads on `U32`/`I32`/`F64` rasters always bypass
//!   `f32` `SharedChunkCache` and decode native `f64` samples directly (both
//!   local and prefetched remote COGs), preserving full 53-bit IEEE-754
//!   precision.

use std::collections::HashSet;
use std::ops::Range;

use super::source::{ByteRange, DEFAULT_COALESCE_MAX_SPAN_BYTES, PrefetchPlan};

/// Pixel-space rectangle `[x0, x0 + width) x [y0, y0 + height)` on the base
/// (level-0) raster grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    pub x0: u32,
    pub y0: u32,
    pub width: u32,
    pub height: u32,
}

impl PixelRect {
    /// Construct a pixel rectangle from origin `(x0, y0)` and `(width, height)`.
    pub const fn new(x0: u32, y0: u32, width: u32, height: u32) -> Self {
        Self {
            x0,
            y0,
            width,
            height,
        }
    }

    /// Construct a pixel rectangle covering `[x0, x1) x [y0, y1)`.
    pub const fn from_bounds(x0: u32, y0: u32, x1: u32, y1: u32) -> Self {
        Self {
            x0,
            y0,
            width: x1.saturating_sub(x0),
            height: y1.saturating_sub(y0),
        }
    }

    /// Exclusive right pixel boundary `x0 + width`.
    pub const fn x1(&self) -> u32 {
        self.x0.saturating_add(self.width)
    }

    /// Exclusive bottom pixel boundary `y0 + height`.
    pub const fn y1(&self) -> u32 {
        self.y0.saturating_add(self.height)
    }

    /// Return `true` when either dimension is zero.
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Clamp this rectangle to the raster bounds `[0, raster_w) x [0, raster_h)`.
    pub fn clamp_to(&self, raster_w: u32, raster_h: u32) -> Self {
        let x0 = self.x0.min(raster_w);
        let y0 = self.y0.min(raster_h);
        let x1 = self.x1().min(raster_w);
        let y1 = self.y1().min(raster_h);
        Self::from_bounds(x0, y0, x1, y1)
    }

    /// Return `true` when pixel `(px, py)` lies inside `[x0, x1) x [y0, y1)`.
    #[inline]
    #[must_use]
    pub const fn contains(&self, px: u32, py: u32) -> bool {
        px >= self.x0 && px < self.x1() && py >= self.y0 && py < self.y1()
    }

    /// Return `true` when `self` and `other` share at least one pixel.
    #[inline]
    #[must_use]
    pub const fn intersects(&self, other: Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.x0 < other.x1()
            && other.x0 < self.x1()
            && self.y0 < other.y1()
            && other.y0 < self.y1()
    }

    /// Return the non-empty intersection of `self` and `other`, or `None` if
    /// they do not overlap.
    #[inline]
    #[must_use]
    pub fn intersect(&self, other: Self) -> Option<Self> {
        let x0 = self.x0.max(other.x0);
        let y0 = self.y0.max(other.y0);
        let x1 = self.x1().min(other.x1());
        let y1 = self.y1().min(other.y1());
        (x0 < x1 && y0 < y1).then(|| Self::from_bounds(x0, y0, x1, y1))
    }

    /// Construct the clamped `3×3` pixel neighborhood centered at `(px, py)`
    /// inside a raster of dimensions `(raster_w, raster_h)`.
    ///
    /// Returns an empty rectangle if `raster_w == 0`, `raster_h == 0`, or
    /// `(px, py)` lies outside `[0, raster_w) x [0, raster_h)`.
    #[inline]
    #[must_use]
    pub fn neighborhood_3x3(px: u32, py: u32, raster_w: u32, raster_h: u32) -> Self {
        if raster_w == 0 || raster_h == 0 || px >= raster_w || py >= raster_h {
            return Self::new(0, 0, 0, 0);
        }
        let x0 = px.saturating_sub(1);
        let y0 = py.saturating_sub(1);
        let x1 = px.saturating_add(1).min(raster_w - 1).saturating_add(1);
        let y1 = py.saturating_add(1).min(raster_h - 1).saturating_add(1);
        Self::from_bounds(x0, y0, x1, y1)
    }
}

/// Controls how [`super::RasterSource::read_region_chunk`] interacts with
/// [`super::SharedChunkCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkCachePolicy {
    /// Reuse already-cached lossless chunks if present, but decode misses
    /// uncached (bounded by `DecodeBudgetTracker`) so bulk AOI/export scans
    /// never evict active viewport tiles.
    ReadOnly,
    /// Route lossless chunks through `SharedChunkCache::get_or_decode` (ideal
    /// for 1D single-pixel probes so repeated/hover queries hit immediately).
    ReadWrite,
}

/// Planned base-IFD chunk intersecting a requested [`PixelRect`], together with
/// its opaque [`PrefetchPlan`] for optional remote batch prefetching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionChunkPlan {
    pub chunk_index: u32,
    pub rect: PixelRect,
    pub prefetch: PrefetchPlan,
}

/// Typed base-IFD sample payload returned by
/// [`super::RasterSource::read_region_chunk`].
#[derive(Clone, Debug, PartialEq)]
pub enum RegionChunkValues {
    /// Physical scientific values (`raw * scale + offset`) in row-major order
    /// of length `rect.width * rect.height`, with declared nodata, non-finite
    /// samples, and sparse TIFF chunks encoded as `f64::NAN`.
    ScalarF64(Vec<f64>),
    /// Raw categorical `u16` class values in row-major order (empty when
    /// `is_sparse == true`), keeping declared `nodata` (such as ESA `SCL`
    /// class `0`) distinct from uncovered sparse TIFF chunks.
    CategoricalU16 {
        values: Vec<u16>,
        nodata: Option<u32>,
        is_sparse: bool,
    },
}

/// Decoded base-IFD chunk covering [`Self::rect`].
#[derive(Clone, Debug, PartialEq)]
pub struct RegionChunk {
    pub chunk_index: u32,
    pub rect: PixelRect,
    pub values: RegionChunkValues,
}

impl RegionChunk {
    /// Look up a physical finite `f64` scalar sample at raster pixel `(px, py)`
    /// (`None` if out of bounds, nodata/`NaN`, or categorical).
    #[inline]
    pub fn sample_f64(&self, px: u32, py: u32) -> Option<f64> {
        let RegionChunkValues::ScalarF64(vals) = &self.values else {
            return None;
        };
        let lx = px.checked_sub(self.rect.x0)?;
        let ly = py.checked_sub(self.rect.y0)?;
        if lx >= self.rect.width || ly >= self.rect.height {
            return None;
        }
        let idx = (ly as usize)
            .checked_mul(self.rect.width as usize)?
            .checked_add(lx as usize)?;
        let v = *vals.get(idx)?;
        v.is_finite().then_some(v)
    }

    /// Look up a raw categorical `u16` class at raster pixel `(px, py)`.
    ///
    /// Returns `None` if out of bounds, scalar, or inside a sparse TIFF chunk.
    /// Non-sparse pixels with a value matching `nodata` (e.g. ESA `SCL` class
    /// `0`) still return `Some(raw)` so callers can apply maskable `< 32` rules.
    #[inline]
    pub fn sample_u16_raw(&self, px: u32, py: u32) -> Option<u16> {
        let RegionChunkValues::CategoricalU16 {
            values, is_sparse, ..
        } = &self.values
        else {
            return None;
        };
        if *is_sparse {
            return None;
        }
        let lx = px.checked_sub(self.rect.x0)?;
        let ly = py.checked_sub(self.rect.y0)?;
        if lx >= self.rect.width || ly >= self.rect.height {
            return None;
        }
        let idx = (ly as usize)
            .checked_mul(self.rect.width as usize)?
            .checked_add(lx as usize)?;
        values.get(idx).copied()
    }
}

fn insert_aligned_blocks(ranges: &[ByteRange], block_size: u64, blocks: &mut HashSet<u64>) {
    for r in ranges {
        if r.len == 0 {
            continue;
        }
        let first = r.offset / block_size;
        let last = r.offset.saturating_add(r.len - 1) / block_size;
        for blk in first..=last {
            blocks.insert(blk);
        }
    }
}

/// Conservative aligned-block byte footprint upper bound of `ranges` under a
/// fixed `block_size` (e.g. `veldmap_net::RANGE_BLOCK_SIZE = 64 KiB`), bounding
/// remote prefetch budget accounting.
pub fn aligned_block_footprint_bytes(ranges: &[ByteRange], block_size: usize) -> usize {
    let blk = (block_size as u64).max(1);
    let mut blocks = HashSet::new();
    insert_aligned_blocks(ranges, blk, &mut blocks);
    blocks.len().saturating_mul(blk as usize)
}

/// Conservative aligned-block byte footprint upper bound of a [`PrefetchPlan`]
/// under `block_size` (exact unique aligned blocks for [`PrefetchPlan::ByteRanges`],
/// and `0` for [`PrefetchPlan::None`]).
pub fn prefetch_plan_footprint_bytes(plan: &PrefetchPlan, block_size: usize) -> usize {
    match plan {
        PrefetchPlan::None => 0,
        PrefetchPlan::ByteRanges(ranges) => aligned_block_footprint_bytes(ranges, block_size),
    }
}

/// Partition `plans` into contiguous batches whose combined unique aligned
/// `block_size`-byte footprint stays `<= max_batch_bytes` (always advancing at
/// least 1 chunk per batch so progress is guaranteed).
///
/// Callers targeting remote sources should pass `max_batch_bytes = cap / 2`
/// (half of `NetContext::prefetch_budget_cap_bytes()`) so region scans never
/// hit `PrefetchBudget` `InvalidInput` rejections or starve live viewport tiles.
pub fn batch_region_chunk_plans(
    plans: &[RegionChunkPlan],
    max_batch_bytes: usize,
    block_size: usize,
) -> Vec<Range<usize>> {
    if plans.is_empty() {
        return Vec::new();
    }
    let blk = (block_size as u64).max(1);
    let max_blocks = (max_batch_bytes / (blk as usize)).max(1);

    let mut batches = Vec::new();
    let mut start = 0usize;
    while start < plans.len() {
        let mut batch_blocks = HashSet::new();
        match &plans[start].prefetch {
            PrefetchPlan::None => {}
            PrefetchPlan::ByteRanges(ranges) => {
                insert_aligned_blocks(ranges, blk, &mut batch_blocks);
            }
        }
        let mut end = start + 1;
        while end < plans.len() {
            let mut probe_blocks = Vec::new();
            let mut exceeded = false;
            match &plans[end].prefetch {
                PrefetchPlan::None => {}
                PrefetchPlan::ByteRanges(ranges) => {
                    for r in ranges {
                        if r.len == 0 {
                            continue;
                        }
                        let first = r.offset / blk;
                        let last = r.offset.saturating_add(r.len - 1) / blk;
                        let span_blocks = last.saturating_sub(first).saturating_add(1);
                        if span_blocks > max_blocks as u64 {
                            exceeded = true;
                            break;
                        }
                        for b in first..=last {
                            if !batch_blocks.contains(&b) {
                                probe_blocks.push(b);
                            }
                        }
                    }
                }
            }
            if exceeded {
                break;
            }
            probe_blocks.sort_unstable();
            probe_blocks.dedup();
            let next_units = batch_blocks.len().saturating_add(probe_blocks.len());
            if next_units > max_blocks {
                break;
            }
            for b in probe_blocks {
                batch_blocks.insert(b);
            }
            end += 1;
        }
        batches.push(start..end);
        start = end;
    }
    batches
}

/// Collect and coalesce [`PrefetchPlan`] entries across `plans[batch_range]`
/// (`gap = 0`) so the aligned footprint matches [`batch_region_chunk_plans`]
/// without pinning intervening gap blocks past `PrefetchBudget`.
pub fn collect_batch_prefetch_plan(
    plans: &[RegionChunkPlan],
    batch_range: Range<usize>,
) -> PrefetchPlan {
    let mut out = PrefetchPlan::None;
    for plan in &plans[batch_range] {
        out.extend(plan.prefetch.clone());
    }
    out.coalesce(0, DEFAULT_COALESCE_MAX_SPAN_BYTES);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_region_chunk_plans_respects_aligned_block_cap_and_makes_progress() {
        let blk = 64 * 1024usize;
        let plans = vec![
            RegionChunkPlan {
                chunk_index: 0,
                rect: PixelRect::new(0, 0, 256, 256),
                prefetch: PrefetchPlan::ByteRanges(vec![ByteRange {
                    offset: 0,
                    len: 100 * 1024, // 2 blocks
                }]),
            },
            RegionChunkPlan {
                chunk_index: 1,
                rect: PixelRect::new(256, 0, 256, 256),
                prefetch: PrefetchPlan::ByteRanges(vec![ByteRange {
                    offset: 100 * 1024, // shares block 1, adds block 2 (total 3 blocks)
                    len: 60 * 1024,
                }]),
            },
            RegionChunkPlan {
                chunk_index: 2,
                rect: PixelRect::new(512, 0, 256, 256),
                prefetch: PrefetchPlan::ByteRanges(vec![ByteRange {
                    offset: 300 * 1024, // blocks 4..=6 (3 new blocks -> exceeds 4-block cap)
                    len: 140 * 1024,
                }]),
            },
        ];

        // Cap = 4 blocks (256 KiB): chunks 0+1 fit in 3 blocks, chunk 2 splits to batch 2.
        let batches = batch_region_chunk_plans(&plans, 4 * blk, blk);
        assert_eq!(batches, vec![0..2, 2..3]);

        // Even if cap is smaller than a single chunk, batching still makes forward progress.
        let tiny_batches = batch_region_chunk_plans(&plans, blk, blk);
        assert_eq!(tiny_batches, vec![0..1, 1..2, 2..3]);

        assert_eq!(
            collect_batch_prefetch_plan(&plans, 0..2),
            PrefetchPlan::ByteRanges(vec![ByteRange {
                offset: 0,
                len: 160 * 1024,
            }])
        );
    }

    #[test]
    fn pixel_rect_geometry_helpers_handle_overlap_empty_and_neighborhood() {
        let a = PixelRect::new(10, 20, 30, 40);
        let b = PixelRect::new(25, 30, 20, 50);
        let disjoint = PixelRect::new(40, 20, 10, 10);
        let empty = PixelRect::new(15, 25, 0, 10);

        assert!(a.contains(10, 20));
        assert!(a.contains(39, 59));
        assert!(!a.contains(40, 20));
        assert!(!a.contains(10, 60));
        assert!(!empty.contains(15, 25));

        assert!(a.intersects(b));
        assert_eq!(a.intersect(b), Some(PixelRect::new(25, 30, 15, 30)));
        assert!(!a.intersects(disjoint));
        assert_eq!(a.intersect(disjoint), None);
        assert!(!a.intersects(empty));
        assert_eq!(a.intersect(empty), None);

        assert_eq!(
            PixelRect::neighborhood_3x3(0, 0, 10, 10),
            PixelRect::new(0, 0, 2, 2)
        );
        assert_eq!(
            PixelRect::neighborhood_3x3(5, 5, 10, 10),
            PixelRect::new(4, 4, 3, 3)
        );
        assert_eq!(
            PixelRect::neighborhood_3x3(9, 9, 10, 10),
            PixelRect::new(8, 8, 2, 2)
        );
        assert_eq!(
            PixelRect::neighborhood_3x3(0, 0, 1, 1),
            PixelRect::new(0, 0, 1, 1)
        );
        assert!(PixelRect::neighborhood_3x3(10, 5, 10, 10).is_empty());
        assert!(PixelRect::neighborhood_3x3(0, 0, 0, 10).is_empty());
    }
}
