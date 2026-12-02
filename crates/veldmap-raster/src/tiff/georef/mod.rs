//! Pure GeoTIFF georeference parsing: `GeoKeyDirectoryTag` (`34735`–`34737`),
//! pixel-to-model affine & tie-point synthesis, and user-defined CRS/datum
//! resolution from plain pre-extracted TIFF tag payloads.

mod crs;
pub(super) mod geokeys;

use veldmap_core::geo::CrsSpec;

use crate::pipeline::{GeoPlacement, GeoTie, PlacementCrs, is_valid_lat_lon};
use crate::sidecar::{SidecarGeoref, missing_prj_trouble};

use crs::{build_user_defined_projected_crs, resolve_geographic_crs};
use geokeys::{
    EPSG_UNIT_CM, EPSG_UNIT_FOOT, EPSG_UNIT_KILOMETRE, EPSG_UNIT_METRE, EPSG_UNIT_MM,
    EPSG_UNIT_US_SURVEY_FOOT, EPSG_WGS84_3D_GEOGRAPHIC, GEOKEY_UNDEFINED, GEOKEY_USER_DEFINED,
    GEOKEY_VERTICAL_CITATION, GEOKEY_VERTICAL_CS_TYPE, GEOKEY_VERTICAL_DATUM,
    GEOKEY_VERTICAL_UNITS, GeoKeyParams, MODEL_TYPE_GEOGRAPHIC, MODEL_TYPE_PROJECTED,
    parse_geokeys,
};

/// Plain pre-extracted GeoTIFF tag payloads consumed by [`parse_georef`],
/// keeping `georef/` pure and decoupled from IFD wire/I/O readers.
pub(super) struct RawGeoTiffTags {
    pub(super) raw_keys: Vec<u16>,
    pub(super) double_params: Vec<f64>,
    /// Raw NUL-truncated bytes of `GeoAsciiParamsTag` (`34737`), preserved as
    /// bytes until `GeoKeyDirectoryTag` byte-offset slicing completes so
    /// non-UTF-8 Latin-1 bytes never shift subsequent key offsets.
    pub(super) ascii_params: Vec<u8>,
    pub(super) points: Vec<f64>,
    pub(super) scale: Vec<f64>,
    pub(super) matrix: Vec<f64>,
}

pub(super) struct ParsedGeoref {
    pub(super) ties: Vec<GeoTie>,
    pub(super) placement: Option<GeoPlacement>,
    /// Embedded pixel affine from `ModelTiepoint`/`ModelPixelScale`/`ModelTransformation`
    /// even when no CRS GeoKeys were present (enabling `.prj`-only sidecars).
    pub(super) embedded_affine: Option<[f64; 6]>,
    pub(super) geographic_crs: Option<CrsSpec>,
    pub(super) vertical_datum: Option<String>,
    pub(super) vertical_units: Option<String>,
    /// `true` when `vertical_units` came directly from `VerticalUnitsGeoKey`
    /// (`4099`); `false` when inferred from `VerticalCSTypeGeoKey` (`4096`).
    pub(super) vertical_units_explicit: bool,
    pub(super) trouble: Option<String>,
}

/// Resolve a GeoTIFF `VerticalCSTypeGeoKey` (`4096`) code (EPSG VerticalCRS or
/// legacy GeoTIFF 1.0 ellipsoid vertical CS) to a concise human-readable label.
fn vertical_cs_label(code: u16) -> Option<&'static str> {
    match code {
        3855 => Some("EGM2008"),
        5773 => Some("EGM96"),
        5703 | 6360 | 8228 => Some("NAVD88"),
        5702 => Some("NGVD29"),
        5714 => Some("MSL"),
        5715 => Some("MSL depth"),
        5701 => Some("ODN"),
        5730 => Some("EVRF2000"),
        5621 => Some("EVRF2007"),
        7837 => Some("DHHN2016"),
        5705 => Some("Baltic 1977"),
        // Legacy GeoTIFF 1.0 ellipsoid vertical CS codes (not EPSG codes).
        5030 => Some("WGS84 ellipsoid"),
        5019 => Some("GRS80 ellipsoid"),
        _ => None,
    }
}

/// Infer canonical vertical units defined by an EPSG `VerticalCSTypeGeoKey`
/// (`4096`) when `VerticalUnitsGeoKey` (`4099`) is omitted.
fn vertical_cs_default_unit(code: u16) -> Option<&'static str> {
    match code {
        6360 | 5702 => Some("US ft"),
        8228 => Some("ft"),
        3855 | 5773 | 5703 | 5714 | 5715 | 5701 | 5730 | 5621 | 7837 | 5705 | 5030 | 5019 => {
            Some("m")
        }
        _ => None,
    }
}

/// Resolve a GeoTIFF `VerticalDatumGeoKey` (`4098`) EPSG VerticalDatum code to
/// a concise human-readable label.
fn vertical_datum_label(code: u16) -> Option<&'static str> {
    match code {
        1027 => Some("EGM2008"),
        5171 => Some("EGM96"),
        5103 => Some("NAVD88"),
        5102 => Some("NGVD29"),
        5100 => Some("MSL"),
        5101 => Some("ODN"),
        5129 => Some("EVRF2000"),
        5215 => Some("EVRF2007"),
        1170 => Some("DHHN2016"),
        5105 => Some("Baltic 1977"),
        _ => None,
    }
}

fn vertical_unit_label(code: u16) -> Option<&'static str> {
    match code {
        EPSG_UNIT_METRE => Some("m"),
        EPSG_UNIT_FOOT => Some("ft"),
        EPSG_UNIT_US_SURVEY_FOOT => Some("US ft"),
        EPSG_UNIT_KILOMETRE => Some("km"),
        EPSG_UNIT_CM => Some("cm"),
        EPSG_UNIT_MM => Some("mm"),
        _ => None,
    }
}

fn parse_vertical_meta(geo_params: &GeoKeyParams) -> (Option<String>, Option<String>, bool) {
    let (vertical_units, vertical_units_explicit) = match geo_params.get_u16(GEOKEY_VERTICAL_UNITS)
    {
        Some(code) if code != GEOKEY_UNDEFINED => {
            let label = vertical_unit_label(code).map(str::to_owned);
            let explicit = label.is_some();
            (label, explicit)
        }
        _ => (
            geo_params
                .get_u16(GEOKEY_VERTICAL_CS_TYPE)
                .and_then(vertical_cs_default_unit)
                .map(str::to_owned),
            false,
        ),
    };

    let datum = geo_params
        .get_u16(GEOKEY_VERTICAL_CS_TYPE)
        .filter(|&c| c != GEOKEY_UNDEFINED && c != GEOKEY_USER_DEFINED)
        .map(|code| {
            vertical_cs_label(code)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("EPSG:{code}"))
        })
        .or_else(|| {
            geo_params
                .get_u16(GEOKEY_VERTICAL_DATUM)
                .filter(|&c| c != GEOKEY_UNDEFINED && c != GEOKEY_USER_DEFINED)
                .and_then(vertical_datum_label)
                .map(str::to_owned)
        })
        .or_else(|| {
            geo_params
                .get_ascii(GEOKEY_VERTICAL_CITATION)
                .map(|s| s.trim_matches(['|', '\0', ' ', '\t', '\r', '\n']))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            (geo_params.geographic_crs == Some(EPSG_WGS84_3D_GEOGRAPHIC))
                .then(|| "WGS84 ellipsoid".to_owned())
        });

    (datum, vertical_units, vertical_units_explicit)
}

pub(super) fn parse_georef(tags: &RawGeoTiffTags, width: u32, height: u32) -> ParsedGeoref {
    let geo_params = parse_geokeys(&tags.raw_keys, &tags.double_params, &tags.ascii_params);
    let points = &tags.points;
    let scale = &tags.scale;
    let matrix = &tags.matrix;

    let placement = geo_placement(&geo_params, points, scale, matrix, width, height);
    let ties = geo_ties(&geo_params, points, scale, matrix, width, height);
    let embedded_affine = if placement.is_none() && points.len() <= 6 {
        affine_from_tags(
            points,
            scale,
            matrix,
            geo_params.raster_type.half_pixel_shift(),
        )
    } else {
        None
    };
    let geographic_crs = if !ties.is_empty() {
        resolve_geographic_crs(&geo_params)
    } else {
        None
    };
    let (vertical_datum, vertical_units, vertical_units_explicit) =
        parse_vertical_meta(&geo_params);

    let carries = !points.is_empty() || !scale.is_empty() || !matrix.is_empty();
    let taken = !ties.is_empty() || placement.is_some();
    let trouble = (carries && !taken).then(|| {
        let named = |opt: Option<u16>| opt.map_or_else(|| "unnamed".to_string(), |v| v.to_string());
        format!(
            "raster carries georeference tags, but could not be bound: model {}, projected {}, tie points {}",
            named(geo_params.model_type),
            named(geo_params.projected_crs),
            points.len() / 6
        )
    });

    ParsedGeoref {
        ties,
        placement,
        embedded_affine,
        geographic_crs,
        vertical_datum,
        vertical_units,
        vertical_units_explicit,
        trouble,
    }
}

/// Merge parsed embedded GeoTIFF georeferencing with optional external
/// world-file/`.prj` sidecar data when no embedded placement or tie-point grid
/// was resolved.
pub(super) fn merge_georef_with_sidecar(
    placement: Option<GeoPlacement>,
    ties_empty: bool,
    embedded_affine: Option<[f64; 6]>,
    trouble: Option<String>,
    sidecar: Option<SidecarGeoref>,
) -> (Option<GeoPlacement>, Option<String>) {
    if placement.is_some() || !ties_empty {
        return (placement, trouble);
    }
    let Some(sc) = sidecar else {
        let fallback_placement = embedded_affine.map(|affine| GeoPlacement { crs: None, affine });
        return (fallback_placement, trouble);
    };
    let Some(affine) = sc.affine.or(embedded_affine) else {
        return (None, trouble);
    };
    let has_crs = sc.crs.is_some();
    let merged_placement = Some(GeoPlacement {
        crs: sc
            .crs
            .map(|crs| PlacementCrs::Resolved { crs, warning: None }),
        affine,
    });
    let merged_trouble = if has_crs {
        None
    } else {
        trouble.or_else(|| {
            Some(missing_prj_trouble(
                "TIFF has pixel affine / world file (.tfw/.wld)",
            ))
        })
    };
    (merged_placement, merged_trouble)
}

fn usable_step(scale: &[f64]) -> bool {
    matches!(scale.get(..2), Some([x, y]) if x.is_finite() && y.is_finite() && *x != 0.0 && *y != 0.0)
}

fn affine_from_matrix(matrix: &[f64], half: f64) -> Option<[f64; 6]> {
    if matrix.len() != 16 {
        return None;
    }
    let a = matrix.get(..8)?;
    if !a.iter().all(|v| v.is_finite()) || a[0] * a[5] - a[1] * a[4] == 0.0 {
        return None;
    }
    Some([
        a[0],
        a[1],
        a[3] - (a[0] + a[1]) * half,
        a[4],
        a[5],
        a[7] - (a[4] + a[5]) * half,
    ])
}

fn affine_from_tags(points: &[f64], scale: &[f64], matrix: &[f64], half: f64) -> Option<[f64; 6]> {
    // Prefer `ModelTransformationTag` when it carries non-zero rotation/shear
    // (which `ModelTiepointTag + ModelPixelScaleTag` cannot represent).
    if let Some(mat_affine) = affine_from_matrix(matrix, half)
        && (mat_affine[1] != 0.0 || mat_affine[3] != 0.0)
    {
        return Some(mat_affine);
    }
    if let (Some(tie), true) = (points.get(..6), usable_step(scale)) {
        let affine = [
            scale[0],
            0.0,
            tie[3] - (tie[0] + half) * scale[0],
            0.0,
            -scale[1],
            tie[4] + (tie[1] + half) * scale[1],
        ];
        if affine.iter().all(|v| v.is_finite()) {
            return Some(affine);
        }
    }
    affine_from_matrix(matrix, half)
}

fn geo_placement(
    geo_params: &GeoKeyParams,
    points: &[f64],
    scale: &[f64],
    matrix: &[f64],
    width: u32,
    height: u32,
) -> Option<GeoPlacement> {
    if geo_params.model_type != Some(MODEL_TYPE_PROJECTED) || points.len() > 6 {
        return None;
    }
    let crs = match geo_params.projected_crs {
        Some(GEOKEY_USER_DEFINED | GEOKEY_UNDEFINED) | None => {
            let (crs, warning) = build_user_defined_projected_crs(geo_params)?;
            PlacementCrs::Resolved { crs, warning }
        }
        Some(code) => PlacementCrs::Epsg(u32::from(code)),
    };

    let half = geo_params.raster_type.half_pixel_shift();
    let affine = affine_from_tags(points, scale, matrix, half)?;

    let (right, bottom) = (f64::from(width), f64::from(height));
    let corner = [
        affine[0] * right + affine[1] * bottom + affine[2],
        affine[3] * right + affine[4] * bottom + affine[5],
    ];
    if !affine.iter().chain(corner.iter()).all(|v| v.is_finite()) {
        return None;
    }

    Some(GeoPlacement {
        crs: Some(crs),
        affine,
    })
}

fn synthesize_affine_ties(a: [f64; 6], width: u32, height: u32, half: f64) -> Vec<GeoTie> {
    veldmap_core::geo::TieGrid::sample_geographic_affine_pixels(
        a,
        width,
        height,
        half,
        veldmap_core::geo::SingletonAxisPolicy::SnapBounds,
    )
    .unwrap_or_default()
    .into_iter()
    .map(|s| GeoTie {
        px: s.px,
        py: s.py,
        lon: s.lon,
        lat: s.lat,
    })
    .collect()
}

fn geo_ties(
    geo_params: &GeoKeyParams,
    points: &[f64],
    scale: &[f64],
    matrix: &[f64],
    width: u32,
    height: u32,
) -> Vec<GeoTie> {
    if geo_params.model_type != Some(MODEL_TYPE_GEOGRAPHIC) {
        return Vec::new();
    }
    let half = geo_params.raster_type.half_pixel_shift();
    let finite_ties = |ties: Vec<GeoTie>| -> Vec<GeoTie> {
        let valid = ties
            .iter()
            .all(|t| t.px.is_finite() && t.py.is_finite() && is_valid_lat_lon(t.lat, t.lon));
        if valid { ties } else { Vec::new() }
    };

    if points.len() > 6 {
        let ties: Vec<GeoTie> = points
            .as_chunks::<6>()
            .0
            .iter()
            .map(|tie| GeoTie {
                px: tie[0] + half,
                py: tie[1] + half,
                lon: tie[3],
                lat: tie[4],
            })
            .collect();
        return finite_ties(ties);
    }

    if let Some(a) = affine_from_tags(points, scale, matrix, half) {
        return finite_ties(synthesize_affine_ties(a, width, height, half));
    }

    Vec::new()
}

#[cfg(test)]
#[path = "georef_tests.rs"]
mod tests;
