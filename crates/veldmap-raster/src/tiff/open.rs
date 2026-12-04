//! Single-pass header/IFD discovery, cached chunk-table validation,
//! `GDAL_METADATA` parsing, remote COG enforcement, and overview scanning for
//! [`super::TiffSource::open`].

use std::sync::Arc;

use veldmap_core::budget::MemoryBudget;
use veldmap_core::geo::CrsSpec;
use veldmap_core::io::ByteSource;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{PixelFormat, SourceFingerprint, SourceId};

use crate::RasterError;
use crate::pipeline::{
    ExternalBandMeta, GeoPlacement, GeoTie, Grid, LevelPlan, Overview, RasterDescription,
    ServeMode, build_chunked_level_table, check_max_source_side,
};

use super::bands::{BandsAndStretch, build_bands_and_stretch};
use super::gdal_meta::{GdalMetadata, parse_gdal_metadata, parse_gdal_nodata};
use super::georef::{ParsedGeoref, RawGeoTiffTags, merge_georef_with_sidecar, parse_georef};
use super::ifd::{
    CachedIfd, IfdDirectory, IfdParseBudget, MAX_SINGLE_CHUNK_BYTES, Photometric,
    SinglePassIfdReader, is_overview, parse_cached_ifd,
};
use super::stretch::{BandStatsCache, StretchCache};
use super::tag_ids::{
    TAG_DATETIME, TAG_GDAL_METADATA, TAG_GDAL_NODATA, TAG_GEO_ASCII_PARAMS, TAG_GEO_DOUBLE_PARAMS,
    TAG_GEO_KEY_DIRECTORY, TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT, TAG_MODEL_TRANSFORMATION,
    TAG_NEW_SUBFILE_TYPE,
};
use super::view::RawTiffAccess;
use super::{MAX_IFDS, TiffSource};

const BASE_METADATA_TAGS: &[u16] = &[
    TAG_GDAL_NODATA,
    TAG_GDAL_METADATA,
    TAG_GEO_KEY_DIRECTORY,
    TAG_GEO_DOUBLE_PARAMS,
    TAG_GEO_ASCII_PARAMS,
    TAG_MODEL_TIEPOINT,
    TAG_MODEL_PIXEL_SCALE,
    TAG_MODEL_TRANSFORMATION,
];

fn read_geotiff_tags(dir: &IfdDirectory, reader: &SinglePassIfdReader) -> RawGeoTiffTags {
    RawGeoTiffTags {
        raw_keys: dir.read_u16_vec_opt(reader, TAG_GEO_KEY_DIRECTORY),
        double_params: dir.read_f64_vec_opt(reader, TAG_GEO_DOUBLE_PARAMS),
        ascii_params: dir.read_ascii_bytes_opt(reader, TAG_GEO_ASCII_PARAMS),
        points: dir.read_f64_vec_opt(reader, TAG_MODEL_TIEPOINT),
        scale: dir.read_f64_vec_opt(reader, TAG_MODEL_PIXEL_SCALE),
        matrix: dir.read_f64_vec_opt(reader, TAG_MODEL_TRANSFORMATION),
    }
}

struct BaseMetadata {
    nodata_f64: Option<f64>,
    gdal_meta: GdalMetadata,
    ties: Vec<GeoTie>,
    placement: Option<GeoPlacement>,
    geographic_crs: Option<CrsSpec>,
    vertical_datum: Option<String>,
    vertical_units: Option<String>,
    vertical_units_explicit: bool,
    binding_trouble: Option<String>,
}

fn read_base_metadata_and_georef(
    base_dir: &mut IfdDirectory,
    reader: &mut SinglePassIfdReader,
    base_ifd: &CachedIfd,
    parse_budget: IfdParseBudget<'_>,
    sidecar: Option<crate::sidecar::SidecarGeoref>,
    cancel: &CancelToken,
) -> Result<BaseMetadata, RasterError> {
    let meta_cap = parse_budget.metadata_prefetch_cap(reader);
    base_dir.prefetch_tags(reader, BASE_METADATA_TAGS, meta_cap, cancel)?;

    let nodata_raw = base_dir.read_ascii_opt(reader, TAG_GDAL_NODATA);
    let nodata_f64 = parse_gdal_nodata(&nodata_raw);
    let gdal_xml = base_dir.read_ascii_opt(reader, TAG_GDAL_METADATA);
    let gdal_meta = if gdal_xml.is_empty() {
        GdalMetadata::default()
    } else {
        parse_gdal_metadata(&gdal_xml)
    };

    let raw_geotiff_tags = read_geotiff_tags(base_dir, reader);
    let ParsedGeoref {
        ties,
        placement,
        embedded_affine,
        geographic_crs,
        vertical_datum,
        vertical_units,
        vertical_units_explicit,
        trouble,
    } = parse_georef(&raw_geotiff_tags, base_ifd.width, base_ifd.height);

    let (placement, binding_trouble) = merge_georef_with_sidecar(
        placement,
        ties.is_empty(),
        embedded_affine,
        trouble,
        sidecar,
    );

    Ok(BaseMetadata {
        nodata_f64,
        gdal_meta,
        ties,
        placement,
        geographic_crs,
        vertical_datum,
        vertical_units,
        vertical_units_explicit,
        binding_trouble,
    })
}

fn plan_and_validate_levels(
    grid: &Grid,
    width: u32,
    height: u32,
    budget: &MemoryBudget,
    is_remote: bool,
) -> Result<Vec<LevelPlan>, RasterError> {
    let levels = build_chunked_level_table(
        grid,
        width,
        height,
        PixelFormat::Rgba8UnormSrgb,
        0,
        budget,
        !is_remote,
    );
    if is_remote
        && (levels.is_empty()
            || levels
                .iter()
                .any(|row| !matches!(row.serve, ServeMode::Pointwise) || !row.fits))
    {
        return Err(RasterError::RemotePassUnsupported(
            "remote GeoTIFF cannot be streamed pointwise within memory budget (missing coarse overviews or unsupported tile geometry)"
                .to_owned(),
        ));
    }
    if levels.is_empty() || levels.iter().all(|row| !row.fits) {
        let max_peak = levels.last().map_or(0, |row| row.estimated_peak_bytes);
        return Err(RasterError::LimitExceeded {
            width,
            height,
            estimated_bytes: max_peak,
            limit_bytes: budget.decode_working_bytes,
        });
    }
    Ok(levels)
}

fn is_fatal_overview_err(err: &RasterError) -> bool {
    matches!(
        err,
        RasterError::Cancelled | RasterError::Io(_) | RasterError::DecoderLimitsExceeded(_)
    )
}

fn is_compatible_overview(base_ifd: &CachedIfd, overview_ifd: &CachedIfd) -> bool {
    let photo_compat = overview_ifd.photometric == base_ifd.photometric
        || (base_ifd.photometric == Photometric::Rgb
            && overview_ifd.photometric == Photometric::YCbCr);
    photo_compat
        && overview_ifd.samples_per_pixel == base_ifd.samples_per_pixel
        && overview_ifd.sample_type == base_ifd.sample_type
        && overview_ifd.alpha_channel() == base_ifd.alpha_channel()
}

fn scan_overviews(
    reader: &mut SinglePassIfdReader,
    mut next_ifd: u64,
    base_ifd: &CachedIfd,
    mut parse_budget: IfdParseBudget<'_>,
    cancel: &CancelToken,
) -> Result<(Vec<Overview>, Vec<CachedIfd>), RasterError> {
    let mut overviews = Vec::new();
    let mut cached_overviews = Vec::new();
    let mut ifd_index = 0usize;

    while ifd_index + 1 < MAX_IFDS && next_ifd != 0 {
        if cancel.is_cancelled() {
            return Err(RasterError::Cancelled);
        }
        let mut dir = match reader.read_directory(next_ifd, cancel) {
            Ok(dir) => dir,
            Err(err) if is_fatal_overview_err(&err) => return Err(err),
            Err(err) => {
                tracing::debug!(error = %err, "Stopped scanning TIFF overviews");
                break;
            }
        };
        next_ifd = dir.next_ifd();
        ifd_index += 1;

        // `NewSubfileType` is inline; skip non-overview IFDs (e.g. transparency
        // masks) before fetching any out-of-line offset/table tags.
        let subfile = dir.read_u32_opt(reader, TAG_NEW_SUBFILE_TYPE).unwrap_or(0);
        if !is_overview(subfile) {
            continue;
        }
        let overview_ifd = match parse_cached_ifd(&mut dir, reader, ifd_index, parse_budget, cancel)
        {
            Ok(ifd) => ifd,
            Err(err) if is_fatal_overview_err(&err) => return Err(err),
            Err(RasterError::LimitExceeded { .. }) => break,
            Err(_) => continue,
        };
        if !is_compatible_overview(base_ifd, &overview_ifd) {
            continue;
        }
        parse_budget.charge_ifd(&overview_ifd);
        overviews.push(Overview {
            image: ifd_index,
            width: overview_ifd.width,
            height: overview_ifd.height,
            chunk: (overview_ifd.chunk_w, overview_ifd.chunk_h),
        });
        cached_overviews.push(overview_ifd);
    }
    Ok((overviews, cached_overviews))
}

impl TiffSource {
    /// Open and describe a GeoTIFF/BigTIFF/COG from `byte_source` using
    /// `fingerprint`, `budget`, and `cancel` without reading base-level pixels.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open(
        byte_source: Arc<dyn ByteSource>,
        fingerprint: SourceFingerprint,
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<Self, RasterError> {
        Self::open_with_options(byte_source, fingerprint, None, &[], budget, cancel)
    }

    /// Open a GeoTIFF/BigTIFF/COG with optional sidecar georeferencing and
    /// external per-band radiometric metadata merged before nodata and stretch
    /// initialization.
    pub(crate) fn open_with_options(
        byte_source: Arc<dyn ByteSource>,
        fingerprint: SourceFingerprint,
        sidecar: Option<crate::sidecar::SidecarGeoref>,
        external_bands: &[ExternalBandMeta],
        budget: &MemoryBudget,
        cancel: &CancelToken,
    ) -> Result<Self, RasterError> {
        if cancel.is_cancelled() {
            return Err(RasterError::Cancelled);
        }
        let is_remote = byte_source.is_remote();
        let max_fetch_bytes = if is_remote {
            budget.remote_ifd_limit_bytes
        } else {
            u64::MAX
        };
        let mut reader =
            SinglePassIfdReader::open(Arc::clone(&byte_source), max_fetch_bytes, cancel)?;
        let byte_order = reader.byte_order;
        let first_ifd = reader.first_ifd;

        let mut base_dir = reader.read_directory(first_ifd, cancel)?;
        let next_ifd = base_dir.next_ifd();

        let mut parse_budget = IfdParseBudget::new(budget, is_remote);
        let base_ifd = parse_cached_ifd(&mut base_dir, &mut reader, 0, parse_budget, cancel)?;
        if !base_ifd.tiled {
            if is_remote {
                return Err(RasterError::RemotePassUnsupported(
                    "remote GeoTIFF is stripped rather than tiled (not a Cloud-Optimized GeoTIFF)"
                        .to_owned(),
                ));
            }
            check_max_source_side(base_ifd.width, base_ifd.height)?;
        }
        parse_budget.charge_ifd(&base_ifd);

        let meta = read_base_metadata_and_georef(
            &mut base_dir,
            &mut reader,
            &base_ifd,
            parse_budget,
            sidecar,
            cancel,
        )?;
        let (overviews, cached_overviews) =
            scan_overviews(&mut reader, next_ifd, &base_ifd, parse_budget, cancel)?;
        drop(reader);

        let (width, height) = (base_ifd.width, base_ifd.height);
        let grid = Grid {
            chunk: (base_ifd.chunk_w, base_ifd.chunk_h),
            overviews,
            depth: base_ifd.raw_pixel_bytes(),
        };
        let levels = plan_and_validate_levels(&grid, width, height, budget, is_remote)?;
        let stats_ifd = grid
            .overviews
            .iter()
            .min_by_key(|o| o.width)
            .map_or(0, |o| o.image);

        let BandsAndStretch {
            bands,
            per_band_nodata,
            display_nodata,
            initial_mapping,
        } = build_bands_and_stretch(
            &base_ifd,
            &cached_overviews,
            meta.nodata_f64,
            &meta.gdal_meta,
            external_bands,
        );

        let mut ifds = Vec::with_capacity(1 + cached_overviews.len());
        ifds.push(base_ifd);
        ifds.extend(cached_overviews);

        let description = RasterDescription {
            width,
            height,
            bands,
            ties: meta.ties,
            placement: meta.placement,
            geographic_crs: meta.geographic_crs,
            vertical_datum: meta.vertical_datum,
            vertical_units: meta.vertical_units,
            vertical_units_explicit: meta.vertical_units_explicit,
            binding_trouble: meta.binding_trouble,
            levels,
        };

        let access = RawTiffAccess {
            byte_source,
            byte_order,
            max_chunk_bytes: budget.decode_working_bytes.min(MAX_SINGLE_CHUNK_BYTES) as usize,
        };

        Ok(Self {
            access,
            fingerprint,
            source_id: SourceId::from_fingerprint(&fingerprint),
            description,
            grid,
            ifds,
            nodata_f64: display_nodata,
            per_band_nodata,
            stats_ifd,
            budget_snapshot: *budget,
            stretch: StretchCache::new(initial_mapping),
            band_stats: BandStatsCache::new(),
        })
    }
}

/// Read the base IFD's TIFF `DateTime` ASCII tag (`306`) without decoding
/// image tiles or scanning overviews, returning the trimmed non-empty tag
/// value if present (e.g. `"2024:06:15 10:30:00"`).
pub fn read_tiff_datetime(
    byte_source: Arc<dyn ByteSource>,
    cancel: &CancelToken,
) -> Option<String> {
    const INITIAL_PREFIX_BYTES: usize = 4096;
    const MAX_IFD_PROBE_BYTES: u64 = 128 * 1024;
    const MAX_DATETIME_TAG_BYTES: u64 = 1024;
    let mut reader = SinglePassIfdReader::open_with_prefix(
        byte_source,
        INITIAL_PREFIX_BYTES,
        MAX_IFD_PROBE_BYTES,
        cancel,
    )
    .ok()?;
    let first_ifd = reader.first_ifd;
    let mut base_dir = reader.read_directory(first_ifd, cancel).ok()?;
    let tag_cap = reader.remaining_fetch_budget().min(MAX_DATETIME_TAG_BYTES);
    base_dir
        .prefetch_tags(&mut reader, &[TAG_DATETIME], tag_cap, cancel)
        .ok()?;
    let raw = base_dir.read_ascii_opt(&reader, TAG_DATETIME);
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
