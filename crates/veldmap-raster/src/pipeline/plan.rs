//! Static pyramid serving plans (`ServeMode`, `LevelPlan`, `PyramidMeta`)
//! and chunked level-table planning derived from [`Grid`] and [`MemoryBudget`].

use std::collections::HashSet;

use veldmap_core::budget::MemoryBudget;
use veldmap_core::tile::{
    BandKey, NodataOverride, PixelFormat, SCIENTIFIC_U16_REV_BIT, SourceId, StreamKey, TileKey,
    TileScheme, TileStreamSpec, level_count,
};

use crate::RasterError;

use super::grid::Grid;
use super::metadata::RasterDescription;

/// Maximum raster side dimension accepted for untiled/stripped rasters and
/// full-frame PNG sources.
///
/// Tiled TIFFs/COGs may exceed this limit provided their chunk grid and at
/// least one pyramid level fit within [`MemoryBudget`].
pub const MAX_SOURCE_SIDE: u32 = 65_536;

/// Current display decode revision encoded into analytical display `TileKey`s.
const DISPLAY_DECODE_REV: u32 = 2;

/// Current scientific/categorical decode revision encoded into `TileKey`s.
const TRACK_DECODE_REV: u32 = 2;

/// Canonical display stream spec shared across analytical display decoders
/// (`TiffSource`, `PngSource`, `JpegSource`).
pub const DISPLAY_STREAM_SPEC: TileStreamSpec = TileStreamSpec::new(
    BandKey::Display,
    PixelFormat::Rgba8UnormSrgb,
    0,
    DISPLAY_DECODE_REV,
);

/// Construct the canonical [`TileStreamSpec`] for `(band, format)` (`gutter = 0`).
pub const fn stream_spec_for_band(band: BandKey, format: PixelFormat) -> TileStreamSpec {
    let rev = match format {
        PixelFormat::Rgba8UnormSrgb => DISPLAY_DECODE_REV,
        PixelFormat::R32Float | PixelFormat::R8Uint | PixelFormat::R16Uint => TRACK_DECODE_REV,
    };
    TileStreamSpec::new(band, format, 0, rev)
}

/// Construct the canonical lossless scientific `R16Uint` [`TileStreamSpec`]
/// for `band` (`gutter = 0`, `SCIENTIFIC_U16_REV_BIT` set in `decode_rev`).
pub const fn scientific_r16u_stream_spec_for_band(band: BandKey) -> TileStreamSpec {
    TileStreamSpec::new(
        band,
        PixelFormat::R16Uint,
        0,
        TRACK_DECODE_REV | SCIENTIFIC_U16_REV_BIT,
    )
}

/// Select the preferred scientific [`TileStreamSpec`] for `(desc, band,
/// nodata_override)`: lossless `R16Uint` when eligible (`SampleType::U16`,
/// non-palette, effective nodata in `Option<u16>`), else `R32Float`.
pub fn preferred_scientific_stream_spec(
    desc: &RasterDescription,
    band: BandKey,
    nodata_override: NodataOverride,
) -> TileStreamSpec {
    if desc.scientific_r16u_nodata(band, nodata_override).is_some() {
        scientific_r16u_stream_spec_for_band(band).with_nodata_override(nodata_override)
    } else {
        stream_spec_for_band(band, PixelFormat::R32Float).with_nodata_override(nodata_override)
    }
}

/// Border gutter width (in QA texels) for native-resolution categorical QA mask
/// tiles (`516×516` `R8Uint` / `R16Uint`), supporting seamless cross-tile
/// `0 / 1 / 2 px` morphological dilation (`0 / 20 m / 40 m` on Sentinel-2 `SCL`).
pub const QA_MASK_GUTTER_PX: u8 = 2;

/// Construct the canonical `gutter = 1` terrain-relief [`TileStreamSpec`]
/// (`R32Float`, `514×514` 1-mip tiles) for `band`.
pub const fn relief_stream_spec_for_band(band: BandKey) -> TileStreamSpec {
    TileStreamSpec::new(band, PixelFormat::R32Float, 1, TRACK_DECODE_REV)
}

/// Construct the canonical `gutter = 2` categorical QA mask [`TileStreamSpec`]
/// (`R8Uint` or `R16Uint`, `516×516` 1-mip tiles) for `band`.
pub const fn qa_stream_spec_for_band(band: BandKey, format: PixelFormat) -> TileStreamSpec {
    let gutter = match format {
        PixelFormat::R8Uint | PixelFormat::R16Uint => QA_MASK_GUTTER_PX,
        PixelFormat::Rgba8UnormSrgb | PixelFormat::R32Float => 0,
    };
    let rev = match format {
        PixelFormat::Rgba8UnormSrgb => DISPLAY_DECODE_REV,
        PixelFormat::R32Float | PixelFormat::R8Uint | PixelFormat::R16Uint => TRACK_DECODE_REV,
    };
    TileStreamSpec::new(band, format, gutter, rev)
}

/// Enforce [`MAX_SOURCE_SIDE`] on untiled/full-frame raster dimensions.
pub(crate) fn check_max_source_side(width: u32, height: u32) -> Result<(), RasterError> {
    if width > MAX_SOURCE_SIDE || height > MAX_SOURCE_SIDE {
        return Err(RasterError::LimitExceeded {
            width,
            height,
            estimated_bytes: u64::from(width)
                .saturating_mul(u64::from(height))
                .saturating_mul(4),
            limit_bytes: u64::from(MAX_SOURCE_SIDE)
                .saturating_mul(u64::from(MAX_SOURCE_SIDE))
                .saturating_mul(4),
        });
    }
    Ok(())
}

/// How one pyramid level is produced from its underlying source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServeMode {
    /// Only chunks intersecting requested tiles are decoded.
    Pointwise,
    /// Sequential pass starting from level `from` producing `from..=max_level`
    /// together in one cascade pass.
    Pass { from: u8 },
}

/// Cost and execution plan for one pyramid level (`0` = finest native).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LevelPlan {
    pub serve: ServeMode,
    /// Estimated working memory peak in bytes.
    pub estimated_peak_bytes: u64,
    /// Whether this level fits inside the configured memory budget.
    pub fits: bool,
}

/// Scheduler-facing description of one raster pyramid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyramidMeta {
    pub source: SourceId,
    pub spec: TileStreamSpec,
    /// Level plans ordered from `0` (finest native) to `max_level` (coarsest
    /// single-tile apex).
    pub levels: Vec<LevelPlan>,
}

impl PyramidMeta {
    /// Return the [`StreamKey`] identifying this pyramid stream.
    pub const fn stream_key(&self) -> StreamKey {
        StreamKey::from_spec(self.source, self.spec)
    }

    /// Coarsest apex level index (`levels.len().saturating_sub(1)`).
    pub fn max_level(&self) -> u8 {
        self.levels.len().saturating_sub(1).min(u8::MAX as usize) as u8
    }

    /// Corresponding [`TileScheme::RasterPyramid`].
    pub fn scheme(&self) -> TileScheme {
        TileScheme::RasterPyramid {
            max_level: self.max_level(),
        }
    }

    /// Finest level index whose `LevelPlan::fits` is `true`, or `None` when
    /// no level fits within the configured memory budget.
    pub fn finest_fitting_level(&self) -> Option<u8> {
        self.levels
            .iter()
            .position(|row| row.fits)
            .map(|idx| idx as u8)
    }

    /// Return the [`LevelPlan`] for `level`, if in range.
    pub fn level(&self, level: u8) -> Option<LevelPlan> {
        self.levels.get(level as usize).copied()
    }

    /// Progressive ladder of fitting levels from `max_level()` down to
    /// `target_level` (clamped to `[finest_fitting_level, max_level()]`),
    /// keeping at most one coarsest representative per distinct `ServeMode::Pass`
    /// cascade so redundant full-file passes are skipped.
    ///
    /// Returns an empty `Vec` when no level has `fits == true`.
    pub fn ladder(&self, target_level: u8) -> Vec<u8> {
        let Some(min_fit) = self.finest_fitting_level() else {
            return Vec::new();
        };
        let top = self.max_level();
        let target = target_level.clamp(min_fit, top);
        let target_plan = match self.level(target) {
            Some(plan) if plan.fits => Some(plan),
            _ => None,
        };
        let goal_pass = target_plan.and_then(|plan| match plan.serve {
            ServeMode::Pass { from } => Some(from),
            ServeMode::Pointwise => None,
        });

        let mut rungs = Vec::new();
        let mut seen_passes = HashSet::new();
        if target < top {
            for lvl_u16 in (u16::from(target) + 1..=u16::from(top)).rev() {
                let lvl = lvl_u16 as u8;
                let Some(plan) = self.level(lvl) else {
                    continue;
                };
                if !plan.fits {
                    continue;
                }
                match plan.serve {
                    ServeMode::Pointwise => rungs.push(lvl),
                    ServeMode::Pass { from } => {
                        if Some(from) != goal_pass && seen_passes.insert(from) {
                            rungs.push(lvl);
                        }
                    }
                }
            }
        }
        if target_plan.is_some() {
            rungs.push(target);
        }
        rungs
    }

    /// Construct the canonical [`TileKey`] for `(level, x, y)`.
    pub fn tile_key(&self, level: u8, x: u32, y: u32) -> TileKey {
        TileKey::from_stream(self.source, self.spec, self.scheme(), level, x, y)
    }
}

/// Build the per-level serving plan (`0..level_count`) for a chunked raster in
/// `format` with `gutter` (`0` for standard tiles, `1` for DEM relief tiles,
/// `2` for categorical QA mask tiles).
///
/// When `allow_pass` is `false` (remote HTTP COGs), levels that cannot be
/// served pointwise are marked `fits = false` so the scheduler never falls back
/// to whole-file sequential downloads.
pub(crate) fn build_chunked_level_table(
    grid: &Grid,
    width: u32,
    height: u32,
    format: PixelFormat,
    gutter: u8,
    budget: &MemoryBudget,
    allow_pass: bool,
) -> Vec<LevelPlan> {
    let base = (width, height);
    let count = level_count(width, height).min(u32::from(u8::MAX));

    (0..count)
        .map(|lvl_u32| {
            let level = lvl_u32 as u8;
            match grid.footprint(base, level, format, gutter, budget) {
                Some(fp) => {
                    let peak = grid.direct_peak_for_footprint(&fp, format, gutter).total();
                    LevelPlan {
                        serve: ServeMode::Pointwise,
                        estimated_peak_bytes: peak,
                        fits: peak <= budget.decode_working_bytes,
                    }
                }
                None => {
                    let peak = grid.pass_peak(base, format, gutter).total();
                    LevelPlan {
                        serve: ServeMode::Pass { from: 0 },
                        estimated_peak_bytes: peak,
                        fits: allow_pass && peak <= budget.decode_working_bytes,
                    }
                }
            }
        })
        .collect()
}

/// Resolve a chunked pyramid plan for `(spec, allow_pass)`, falling back
/// **stream-wide** to `gutter = 0` whenever `spec.gutter > 0` degrades any
/// level's admissibility or pointwise eligibility compared to `gutter = 0` so
/// pyramid ancestor walks stay consistent across every level.
pub(crate) fn resolve_chunked_pyramid_plan(
    grid: &Grid,
    width: u32,
    height: u32,
    spec: TileStreamSpec,
    budget: &MemoryBudget,
    allow_pass: bool,
) -> (TileStreamSpec, Vec<LevelPlan>) {
    if spec.gutter == 0 {
        let levels =
            build_chunked_level_table(grid, width, height, spec.format, 0, budget, allow_pass);
        return (spec, levels);
    }
    let guttered = build_chunked_level_table(
        grid,
        width,
        height,
        spec.format,
        spec.gutter,
        budget,
        allow_pass,
    );
    let unguttered =
        build_chunked_level_table(grid, width, height, spec.format, 0, budget, allow_pass);
    let regressed = unguttered.iter().zip(&guttered).any(|(u, g)| {
        (u.fits && !g.fits)
            || (u.fits
                && matches!(u.serve, ServeMode::Pointwise)
                && !matches!(g.serve, ServeMode::Pointwise))
    });
    if regressed {
        (spec.with_gutter(0), unguttered)
    } else {
        (spec, guttered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_table_assigns_pass_when_chunk_exceeds_decoded_chunk_cache_cap() {
        let tiny_budget = MemoryBudget::for_host_ram(1024 * 1024 * 1024);
        let grid = Grid {
            chunk: (8192, 4096), // 33.5M px * 4 B = 134 MB > 64 MiB chunk cache
            overviews: Vec::new(),
            depth: 3,
        };
        let tbl = build_chunked_level_table(
            &grid,
            8192,
            8192,
            PixelFormat::Rgba8UnormSrgb,
            0,
            &tiny_budget,
            true,
        );
        assert!(!tbl.is_empty());
        assert!(matches!(tbl[0].serve, ServeMode::Pass { from: 0 }));

        let remote_tbl = build_chunked_level_table(
            &grid,
            8192,
            8192,
            PixelFormat::Rgba8UnormSrgb,
            0,
            &tiny_budget,
            false,
        );
        assert!(remote_tbl.iter().all(|row| !row.fits));
    }

    #[test]
    fn resolve_chunked_pyramid_plan_falls_back_stream_wide_to_gutter0_on_oversized_chunks() {
        let mut budget = MemoryBudget::for_host_ram(8 * 1024 * 1024 * 1024);
        // 512x512 chunks fit 1x1=1 MiB at gutter=0, but 3x3=9 MiB exceeds a 6 MiB cache cap.
        budget.decoded_chunk_cache_bytes = 6 * 1024 * 1024;
        budget.region_cap_bytes = 3 * 1024 * 1024;
        let grid = Grid {
            chunk: (512, 512),
            overviews: Vec::new(),
            depth: 4,
        };
        let req = relief_stream_spec_for_band(BandKey::Index(0));
        let (resolved, levels) =
            resolve_chunked_pyramid_plan(&grid, 2048, 2048, req, &budget, true);
        assert_eq!(
            resolved.gutter, 0,
            "oversized chunks degrading level 0 from Pointwise to Pass must fall back stream-wide to gutter=0"
        );
        assert!(matches!(levels[0].serve, ServeMode::Pointwise));
    }
}
