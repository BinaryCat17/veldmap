//! General pure-Rust PROJ.4 / WKT1 / WKT2 coordinate transforms
//! (`proj4rs` + `proj4wkt` + `crs-definitions`) targeting WGS84 geodetic
//! coordinates at the module boundary.
//!
//! Leaf module above [`super::datum`], [`super::error`], and
//! [`super::super::geodesy`] with no dependency on [`super::projection`] or
//! [`super::presets`].

use std::sync::OnceLock;

use proj4rs::proj::Proj;

use super::super::geodesy::WGS84;
use super::datum::DatumWarning;
use super::error::CrsError;

/// Strip any leading UTF-8 BOM and surrounding whitespace from a CRS definition.
pub fn trim_crs_text(text: &str) -> &str {
    text.trim().trim_start_matches('\u{FEFF}').trim()
}

/// Pure-Rust `proj4rs` coordinate system wrapper targeting WGS84 geodetic
/// coordinates at the module boundary.
#[derive(Debug)]
pub struct Proj4Projection {
    proj: Proj,
    label: String,
    proj_string: String,
    /// Standard EPSG code (`<= u16::MAX`), never set for regional pseudo-EPSG
    /// codes or arbitrary WKT/PROJ strings.
    epsg: Option<u16>,
    /// Original WKT1/WKT2 text when constructed via [`Self::from_wkt`].
    wkt: Option<String>,
    warning: Option<DatumWarning>,
}

impl PartialEq for Proj4Projection {
    fn eq(&self, other: &Self) -> bool {
        self.proj_string == other.proj_string
            && self.label == other.label
            && self.epsg == other.epsg
            && self.wkt == other.wkt
            && self.warning == other.warning
    }
}

fn wgs84_proj() -> &'static Proj {
    static WGS84_PROJ: OnceLock<Proj> = OnceLock::new();
    WGS84_PROJ.get_or_init(|| {
        // Constant valid PROJ.4 string for WGS84 geographic coordinates.
        #[expect(
            clippy::expect_used,
            reason = "static WGS84 PROJ definition is compile-time valid"
        )]
        Proj::from_proj_string("+proj=longlat +datum=WGS84 +no_defs")
            .expect("static WGS84 PROJ definition must parse")
    })
}

impl Proj4Projection {
    /// Construct from a PROJ.4 parameter string.
    pub(super) fn from_proj_string(
        proj_string: &str,
        label: Option<String>,
    ) -> Result<Self, CrsError> {
        let trimmed = proj_string.trim();
        let (proj, fallback_grid_shift) = match Proj::from_proj_string(trimmed) {
            Ok(proj) => (proj, false),
            Err(proj4rs::errors::Error::NadGridNotAvailable) => {
                let rewritten = rewrite_missing_nadgrid_proj(trimmed);
                let proj = Proj::from_proj_string(&rewritten)
                    .map_err(|e| CrsError::InvalidProj(e.to_string()))?;
                (proj, true)
            }
            Err(e) => return Err(CrsError::InvalidProj(e.to_string())),
        };
        if proj.is_geocent() {
            return Err(CrsError::InvalidProj(
                "3D geocentric CRS (+proj=geocent) is not supported as a 2D map CRS".to_string(),
            ));
        }
        if !proj.is_latlong() && (!proj.has_inverse() || !proj.has_forward()) {
            return Err(CrsError::NonInvertible);
        }
        let display_label = label.unwrap_or_else(|| trimmed.to_string());
        let warning = if fallback_grid_shift {
            Some(DatumWarning::GridShiftRecommended {
                label: display_label.clone(),
            })
        } else {
            detect_proj_datum_warning(&proj, trimmed, &display_label)
        };
        Ok(Self {
            proj,
            label: display_label,
            proj_string: trimmed.to_string(),
            epsg: None,
            wkt: None,
            warning,
        })
    }

    /// Construct from a WKT1 or WKT2 CRS string (such as a `.prj` sidecar).
    pub(super) fn from_wkt(wkt: &str) -> Result<Self, CrsError> {
        let trimmed = trim_crs_text(wkt);
        let proj_string = proj4wkt::wkt_to_projstring(trimmed)
            .map_err(|e| CrsError::InvalidWkt(e.to_string()))?;
        let label = extract_wkt_name(trimmed).unwrap_or_else(|| proj_string.clone());
        let mut out = Self::from_proj_string(&proj_string, Some(label.clone()))?;
        out.wkt = Some(trimmed.to_string());
        if out.warning.is_none() {
            out.warning = detect_wkt_datum_warning(trimmed, &proj_string, &label);
        }
        Ok(out)
    }

    /// Construct from an EPSG code backed by `crs-definitions`.
    pub(super) fn from_epsg(code: u32) -> Result<Self, CrsError> {
        let code16 = u16::try_from(code).map_err(|_| CrsError::UnsupportedEpsg(code))?;
        let def = crs_definitions::from_code(code16).ok_or(CrsError::UnsupportedEpsg(code))?;
        let label = format!("EPSG:{code}");
        let mut out = Self::from_proj_string(def.proj4, Some(label.clone()))?;
        out.epsg = Some(code16);
        if out.warning.is_none() && is_plate_fixed_grid_epsg(code) {
            out.warning = Some(DatumWarning::GridShiftRecommended { label });
        }
        Ok(out)
    }

    /// Whether this PROJ definition is geographic (longitude/latitude) rather
    /// than projected.
    pub(super) fn is_geographic(&self) -> bool {
        self.proj.is_latlong()
    }

    /// Human-readable CRS label.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Standard GeoTIFF-compatible EPSG code (`<= u16::MAX`) if constructed
    /// from an EPSG code.
    pub const fn epsg(&self) -> Option<u16> {
        self.epsg
    }

    /// Original WKT1/WKT2 CRS text if constructed from WKT.
    pub fn wkt(&self) -> Option<&str> {
        self.wkt.as_deref()
    }

    /// Retained OGC WKT1 CRS text (`PROJCS[`, `GEOGCS[`, `COMPD_CS[`, or
    /// `LOCAL_CS[`), returning `None` for WKT2 inputs, raw PROJ strings, and
    /// `crs-definitions` EPSG lookups that do not carry a WKT1 string.
    pub fn wkt1(&self) -> Option<&str> {
        let wkt = self.wkt.as_deref().map(trim_crs_text)?;
        const WKT1_PREFIXES: &[&str] = &["PROJCS[", "GEOGCS[", "COMPD_CS[", "LOCAL_CS["];
        WKT1_PREFIXES
            .iter()
            .any(|prefix| {
                wkt.get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            })
            .then_some(wkt)
    }

    pub(super) fn set_wkt(&mut self, wkt: String) {
        self.wkt = Some(wkt);
    }

    /// Raw trimmed PROJ.4 parameter string used to construct this projection.
    pub fn proj_string(&self) -> &str {
        &self.proj_string
    }

    /// Scale factor from this projection's linear units to metres (`1.0` for
    /// metres or geographic).
    pub(in crate::geo) fn unit_to_metres(&self) -> f64 {
        let m = self.proj.to_meter();
        if m.is_finite() && m > 0.0 { m } else { 1.0 }
    }

    /// Return `true` when this PROJ/WKT definition represents Spherical Web
    /// Mercator (`EPSG:3857` / `Pseudo-Mercator` / `Auxiliary Sphere`).
    pub(in crate::geo) fn is_web_mercator(&self) -> bool {
        if self.epsg == Some(3857) {
            return true;
        }
        let mut is_merc = false;
        let mut has_null_nadgrid = false;
        for tok in self.proj_string.split_whitespace() {
            let lower = tok.to_ascii_lowercase();
            if lower == "+proj=webmerc" {
                return true;
            }
            if lower == "+proj=merc" {
                is_merc = true;
            } else if lower == "+nadgrids=@null" {
                has_null_nadgrid = true;
            }
        }
        if !is_merc {
            return false;
        }
        let (a, b) = self.proj.ellipse_parameters();
        let is_sphere = (a - b).abs() <= 1.0;
        if is_sphere || has_null_nadgrid {
            return true;
        }
        let check_name = |s: &str| {
            let upper = s.to_ascii_uppercase();
            upper.contains("3857")
                || upper.contains("PSEUDO-MERCATOR")
                || upper.contains("PSEUDO_MERCATOR")
                || upper.contains("WEB_MERCATOR")
                || upper.contains("WEB MERCATOR")
                || upper.contains("AUXILIARY_SPHERE")
                || upper.contains("POPULAR_VISUALISATION")
        };
        check_name(&self.label) || self.wkt.as_deref().is_some_and(check_name)
    }

    /// Optional datum warning (unshifted foreign datum or missing shift grid).
    pub fn datum_warning(&self) -> Option<&DatumWarning> {
        self.warning.as_ref()
    }

    fn transform_pair_to_wgs84(&self, mut pt: (f64, f64)) -> (f64, f64) {
        if proj4rs::transform::transform(&self.proj, wgs84_proj(), &mut pt).is_err() {
            return (f64::NAN, f64::NAN);
        }
        let lon_deg = pt.0.to_degrees();
        let lat_deg = pt.1.to_degrees();
        if lat_deg.is_finite() && lon_deg.is_finite() {
            (lat_deg, lon_deg)
        } else {
            (f64::NAN, f64::NAN)
        }
    }

    fn transform_pair_from_wgs84(&self, lat_deg: f64, lon_deg: f64) -> Option<(f64, f64)> {
        if !(lat_deg.is_finite() && lon_deg.is_finite()) {
            return None;
        }
        let mut pt = (lon_deg.to_radians(), lat_deg.to_radians());
        proj4rs::transform::transform(wgs84_proj(), &self.proj, &mut pt)
            .ok()
            .map(|()| pt)
    }

    /// Convert projected `(x, y)` into WGS84 `(lat_deg, lon_deg)`.
    pub(in crate::geo) fn to_wgs84_geodetic(&self, x: f64, y: f64) -> (f64, f64) {
        debug_assert!(!self.proj.is_latlong());
        if !(x.is_finite() && y.is_finite()) {
            return (f64::NAN, f64::NAN);
        }
        self.transform_pair_to_wgs84((x, y))
    }

    /// Convert WGS84 `(lat_deg, lon_deg)` into projected `(x, y)`.
    pub(in crate::geo) fn transform_from_wgs84_geodetic(
        &self,
        lat_deg: f64,
        lon_deg: f64,
    ) -> (f64, f64) {
        debug_assert!(!self.proj.is_latlong());
        self.transform_pair_from_wgs84(lat_deg, lon_deg)
            .unwrap_or((f64::NAN, f64::NAN))
    }

    /// Convert source-datum geographic `(lat_deg, lon_deg)` into WGS84
    /// `(lat_deg, lon_deg)`.
    pub(in crate::geo) fn geographic_to_wgs84(&self, lat_deg: f64, lon_deg: f64) -> (f64, f64) {
        debug_assert!(self.proj.is_latlong());
        if !(lat_deg.is_finite() && lon_deg.is_finite()) {
            return (f64::NAN, f64::NAN);
        }
        self.transform_pair_to_wgs84((lon_deg.to_radians(), lat_deg.to_radians()))
    }

    /// Convert WGS84 `(lat_deg, lon_deg)` into source-datum geographic
    /// `(lat_deg, lon_deg)`.
    pub(in crate::geo) fn geographic_from_wgs84(&self, lat_deg: f64, lon_deg: f64) -> (f64, f64) {
        debug_assert!(self.proj.is_latlong());
        let Some((lon_rad, lat_rad)) = self.transform_pair_from_wgs84(lat_deg, lon_deg) else {
            return (f64::NAN, f64::NAN);
        };
        let lat = lat_rad.to_degrees();
        let lon = lon_rad.to_degrees();
        if lat.is_finite() && lon.is_finite() {
            (lat, lon)
        } else {
            (f64::NAN, f64::NAN)
        }
    }
}

/// Rewrite a PROJ string whose mandatory `+nadgrids=` or `+datum=NAD27` grid
/// files are not bundled, substituting a North-America mean 3-parameter Helmert
/// shift for NAD27 (`+ellps=clrk66 +towgs84=-8,160,176`) and stripping
/// unavailable `+nadgrids=` tokens so the CRS still opens with a visible
/// [`DatumWarning::GridShiftRecommended`] banner.
fn rewrite_missing_nadgrid_proj(proj_str: &str) -> String {
    let has_towgs84 = proj_str
        .split_whitespace()
        .any(|tok| tok.to_ascii_lowercase().starts_with("+towgs84="));
    let mut out = Vec::new();
    for tok in proj_str.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        if lower == "+datum=nad27" {
            out.push("+ellps=clrk66".to_string());
            if !has_towgs84 {
                out.push("+towgs84=-8,160,176".to_string());
            }
        } else if lower.starts_with("+nadgrids=") {
            if lower == "+nadgrids=@null" {
                out.push(tok.to_string());
            }
            // Drop unavailable shift-grid filenames; callers emit GridShiftRecommended.
        } else {
            out.push(tok.to_string());
        }
    }
    out.join(" ")
}

fn is_plate_fixed_grid_epsg(code: u32) -> bool {
    matches!(code, 2154 | 3035 | 4171 | 25_828..=25_838 | 3038..=3051)
}

fn extract_wkt_name(wkt: &str) -> Option<String> {
    let start = wkt.find('"')? + 1;
    let rest = wkt.get(start..)?;
    let end = rest.find('"')?;
    let name = rest.get(..end)?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn has_nonzero_towgs84(proj_lower: &str) -> bool {
    proj_lower.split_whitespace().any(|tok| {
        tok.strip_prefix("+towgs84=").is_some_and(|vals| {
            vals.split(',')
                .filter_map(|s| s.parse::<f64>().ok())
                .any(|v| v.is_finite() && v.abs() > 1e-12)
        })
    })
}

fn detect_proj_datum_warning(proj: &Proj, proj_str: &str, label: &str) -> Option<DatumWarning> {
    let lower = proj_str.to_ascii_lowercase();
    if lower.contains("+nadgrids=") && !lower.contains("+nadgrids=@null") {
        return Some(DatumWarning::GridShiftRecommended {
            label: label.to_string(),
        });
    }
    if lower.contains("+datum=nad27")
        || lower.contains("+datum=nad83")
        || lower.contains("+datum=osgb36")
    {
        return Some(DatumWarning::GridShiftRecommended {
            label: label.to_string(),
        });
    }
    let has_towgs84 = lower.contains("+towgs84=");
    let has_datum = lower.contains("+datum=");
    let has_null_nadgrid = lower.contains("+nadgrids=@null");
    if !has_towgs84 && !has_datum && !has_null_nadgrid {
        let (a, b) = proj.ellipse_parameters();
        let is_sphere = (a - b).abs() <= 1.0;
        let differs_from_wgs84 =
            (a - WGS84.semi_major_m).abs() > 1.0 || (b - WGS84.semi_minor_m()).abs() > 1.0;
        if !is_sphere && differs_from_wgs84 {
            return Some(DatumWarning::UnshiftedForeignDatum {
                label: label.to_string(),
            });
        }
    }
    None
}

fn is_itrf_aligned_wkt(wkt_upper: &str) -> bool {
    const ITRF_TOKENS: &[&str] = &[
        "WGS_1984",
        "WGS 84",
        "WORLD GEODETIC SYSTEM 1984",
        "ITRF",
        "GDA2020",
        "GDA_2020",
        "GEOCENTRIC_DATUM_OF_AUSTRALIA_2020",
        "SIRGAS",
        "NZGD2000",
        "NZGD_2000",
        "JGD2000",
        "JGD2011",
        "CGCS2000",
        "GSK-2011",
        "GSK_2011",
        "PZ-90.11",
    ];
    ITRF_TOKENS.iter().any(|tok| wkt_upper.contains(tok))
}

fn detect_wkt_datum_warning(wkt: &str, proj_str: &str, label: &str) -> Option<DatumWarning> {
    let wkt_upper = wkt.to_ascii_uppercase();
    let proj_lower = proj_str.to_ascii_lowercase();
    if is_itrf_aligned_wkt(&wkt_upper) || proj_lower.contains("+datum=wgs84") {
        return None;
    }
    if wkt_upper.contains("NAD83")
        || wkt_upper.contains("NORTH_AMERICAN_DATUM_1983")
        || wkt_upper.contains("NAD27")
        || wkt_upper.contains("OSGB_1936")
        || wkt_upper.contains("OSGB36")
        || wkt_upper.contains("ETRS89")
        || wkt_upper.contains("RGF93")
        || wkt_upper.contains("RESEAU_GEODESIQUE_FRANCAIS")
        || wkt_upper.contains("GDA94")
    {
        return Some(DatumWarning::GridShiftRecommended {
            label: label.to_string(),
        });
    }
    if !has_nonzero_towgs84(&proj_lower) {
        return Some(DatumWarning::UnshiftedForeignDatum {
            label: label.to_string(),
        });
    }
    None
}

#[cfg(test)]
#[path = "proj4_tests.rs"]
mod tests;
