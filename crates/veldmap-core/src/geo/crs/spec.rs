//! Unified CRS specification ([`CrsSpec`]), text syntax classification
//! ([`CrsTextKind`]), and custom Transverse Mercator parameters
//! ([`CustomTmParams`]).

use std::sync::Arc;

use super::super::shapes::GeoPoint;
use super::datum::{
    Datum, DatumWarning, LinearUnit, PULKOVO_1942, WGS84_DATUM, known_geographic_epsg,
};
use super::error::CrsError;
use super::proj4::{Proj4Projection, trim_crs_text};
use super::projection::{MSK61_ZONE_1, Projection, System};

/// Parse an `EPSG:<code>`, `epsg:<code>`, or bare numeric EPSG shorthand.
pub(super) fn parse_epsg_shorthand(trimmed: &str) -> Option<u32> {
    if let Some(rest) = trimmed
        .strip_prefix("EPSG:")
        .or_else(|| trimmed.strip_prefix("epsg:"))
    {
        return rest.trim().parse::<u32>().ok();
    }
    trimmed.parse::<u32>().ok()
}

/// Return whether `text` begins with a WKT1/WKT2 CRS root keyword (ignoring a
/// leading UTF-8 BOM and ASCII whitespace).
pub(super) fn looks_like_wkt(text: &str) -> bool {
    const WKT_PREFIXES: &[&str] = &[
        "PROJCS[",
        "GEOGCS[",
        "PROJCRS[",
        "GEOGCRS[",
        "BOUNDCRS[",
        "COMPOUNDCRS[",
        "COMPD_CS[",
        "LOCAL_CS[",
    ];
    let trimmed = trim_crs_text(text);
    WKT_PREFIXES.iter().any(|prefix| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

/// Syntax kind detected by [`CrsSpec::parse_text`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CrsTextKind {
    /// WKT1 or WKT2 CRS definition.
    Wkt,
    /// `EPSG:<code>` or bare numeric EPSG shorthand.
    Epsg(u32),
    /// PROJ.4 parameter string.
    Proj,
}

/// Parsed CRS specification covering both projected and geographic coordinate
/// reference systems (including foreign-datum geographic bindings).
#[derive(Clone, Debug, PartialEq)]
pub enum CrsSpec {
    /// Projected coordinate system mapping `(x, y)` in CRS linear units to/from
    /// WGS84 `(lat_deg, lon_deg)`.
    Projected(Projection),
    /// Geographic coordinate system on a known static 7-parameter [`Datum`].
    Geographic {
        datum: Datum,
        /// Standard EPSG code (`<= u16::MAX`, e.g. `4326`, `4284`) if known.
        epsg: Option<u16>,
        label: String,
        warning: Option<DatumWarning>,
    },
    /// General geographic coordinate system backed by `proj4rs` (e.g., from a
    /// `.prj` WKT file with custom `TOWGS84` or ellipsoid).
    GeographicProj(Arc<Proj4Projection>),
}

impl CrsSpec {
    /// Canonical WGS 84 geographic CRS (`EPSG:4326`).
    pub fn wgs84() -> Self {
        Self::Geographic {
            datum: WGS84_DATUM,
            epsg: Some(4326),
            label: "WGS 84 (EPSG:4326)".to_string(),
            warning: None,
        }
    }

    /// Resolve any supported EPSG (or MSK-61 `633610x`) code into a [`CrsSpec`].
    pub fn from_epsg(code: u32) -> Result<Self, CrsError> {
        if let Some((datum, label, warning)) = known_geographic_epsg(code) {
            return Ok(Self::Geographic {
                datum,
                epsg: u16::try_from(code).ok(),
                label,
                warning,
            });
        }
        if let Some(proj) = Projection::from_epsg_in_house(code) {
            return Ok(Self::Projected(proj));
        }
        Ok(Self::from_proj4(Proj4Projection::from_epsg(code)?))
    }

    /// Parse a WKT1 or WKT2 CRS string (such as a `.prj` sidecar).
    pub fn from_wkt(wkt: &str) -> Result<Self, CrsError> {
        Ok(Self::from_proj4(Proj4Projection::from_wkt(wkt)?))
    }

    /// Parse a PROJ.4 parameter string with an optional display label.
    pub fn from_proj_string_labeled(
        proj_string: &str,
        label: Option<String>,
    ) -> Result<Self, CrsError> {
        Ok(Self::from_proj4(Proj4Projection::from_proj_string(
            proj_string,
            label,
        )?))
    }

    /// Parse a CRS string that may be WKT1/WKT2, a PROJ.4 string, or an
    /// `EPSG:<code>` shorthand, returning both the resolved [`CrsSpec`] and
    /// which syntax matched ([`CrsTextKind`]).
    ///
    /// Inputs starting with a WKT root keyword are parsed strictly as WKT so
    /// malformed WKT definitions report [`CrsError::InvalidWkt`] rather than a
    /// misleading PROJ error.
    pub fn parse_text(input: &str) -> Result<(Self, CrsTextKind), CrsError> {
        let trimmed = trim_crs_text(input);
        if looks_like_wkt(trimmed) {
            return Self::from_wkt(trimmed).map(|crs| (crs, CrsTextKind::Wkt));
        }
        if let Some(code) = parse_epsg_shorthand(trimmed) {
            return Self::from_epsg(code).map(|crs| (crs, CrsTextKind::Epsg(code)));
        }
        if trimmed.starts_with('+') {
            return Self::from_proj_string_labeled(trimmed, None)
                .map(|crs| (crs, CrsTextKind::Proj));
        }
        if let Ok(crs) = Self::from_wkt(trimmed) {
            return Ok((crs, CrsTextKind::Wkt));
        }
        Self::from_proj_string_labeled(trimmed, None).map(|crs| (crs, CrsTextKind::Proj))
    }

    fn from_proj4(p4: Proj4Projection) -> Self {
        if p4.is_geographic() {
            Self::GeographicProj(Arc::new(p4))
        } else {
            Self::Projected(Projection::Proj4(Arc::new(p4)))
        }
    }

    /// Whether this CRS is geographic (lon/lat degrees) rather than projected.
    pub const fn is_geographic(&self) -> bool {
        matches!(self, Self::Geographic { .. } | Self::GeographicProj(_))
    }

    /// Human-readable CRS label.
    pub fn label(&self) -> String {
        match self {
            Self::Projected(p) => p.label(),
            Self::Geographic { label, .. } => label.clone(),
            Self::GeographicProj(p) => p.label().to_string(),
        }
    }

    /// Optional datum shift warning.
    pub fn datum_warning(&self) -> Option<&DatumWarning> {
        match self {
            Self::Projected(p) => p.datum_warning(),
            Self::Geographic { warning, .. } => warning.as_ref(),
            Self::GeographicProj(p) => p.datum_warning(),
        }
    }

    /// Standard GeoTIFF/GeoPackage-compatible EPSG code (`<= u16::MAX`), if known.
    pub fn standard_epsg(&self) -> Option<u16> {
        match self {
            Self::Projected(p) => p.standard_epsg(),
            Self::Geographic { epsg, .. } => *epsg,
            Self::GeographicProj(p) => p.epsg(),
        }
    }

    /// Optional WKT1/WKT2 CRS definition preserved from WKT input or synthesized
    /// for custom in-house Transverse Mercator systems.
    pub fn wkt(&self) -> Option<String> {
        match self {
            Self::Projected(p) => p.wkt(),
            Self::Geographic { .. } => None,
            Self::GeographicProj(p) => p.wkt().map(str::to_owned),
        }
    }

    /// Synthesize or return a valid OGC WKT1 (`GEOGCS[...]` / `PROJCS[...]`)
    /// definition satisfying OGC GeoPackage 1.2+ Requirement 11.
    ///
    /// Covers WGS 84 and non-4326 [`Self::Geographic`] datums,
    /// [`Projection::WebMercator`], all [`Projection::Transverse`] systems
    /// (UTM, Pulkovo GK, MSK-61, and custom TM with `AUTHORITY` when standard),
    /// and retained WKT1 on `Proj4`-backed CRSs. Returns `None` for
    /// `Proj4Projection::from_epsg`, raw PROJ strings, or WKT2 definitions that
    /// lack a WKT1 representation.
    pub fn to_wkt1(&self) -> Option<String> {
        match self {
            Self::Projected(p) => p.to_wkt1(),
            Self::Geographic {
                datum, epsg, label, ..
            } => Some(format_geographic_wkt1(*datum, *epsg, label)),
            Self::GeographicProj(p) => p.wkt1().map(str::to_owned),
        }
    }

    /// Retain a validated OGC WKT1 definition on a `Proj4`-backed CRS that
    /// otherwise lacks one (e.g., an EPSG or WKT2 row read from a GeoPackage
    /// whose `gpkg_spatial_ref_sys.definition` column carries valid WKT1).
    ///
    /// Leaves CRSs that already produce WKT1 unchanged, and ignores empty,
    /// `"undefined"`, non-WKT1, unparseable, or geographic/projected-mismatched
    /// text.
    pub fn with_retained_wkt1(self, wkt1: &str) -> Self {
        if self.to_wkt1().is_some() {
            return self;
        }
        let trimmed = trim_crs_text(wkt1);
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("undefined") {
            return self;
        }
        let Ok(parsed) = Self::from_wkt(trimmed) else {
            return self;
        };
        if parsed.to_wkt1().is_none() || parsed.is_geographic() != self.is_geographic() {
            return self;
        }
        match self {
            Self::Projected(Projection::Proj4(arc)) => match Arc::try_unwrap(arc) {
                Ok(mut p4) => {
                    p4.set_wkt(trimmed.to_owned());
                    Self::Projected(Projection::Proj4(Arc::new(p4)))
                }
                Err(arc) => Self::Projected(Projection::Proj4(arc)),
            },
            Self::GeographicProj(arc) => match Arc::try_unwrap(arc) {
                Ok(mut p4) => {
                    p4.set_wkt(trimmed.to_owned());
                    Self::GeographicProj(Arc::new(p4))
                }
                Err(arc) => Self::GeographicProj(arc),
            },
            other => other,
        }
    }

    /// Scale factor from this CRS's native linear units to metres, or `None`
    /// for geographic (degree-based) coordinate systems.
    pub fn linear_unit_to_metres(&self) -> Option<f64> {
        match self {
            Self::Projected(p) => Some(p.unit_to_metres()),
            Self::Geographic { .. } | Self::GeographicProj(_) => None,
        }
    }

    /// Return `true` when this CRS is Spherical Web Mercator (`EPSG:3857`),
    /// covering both [`Projection::WebMercator`] and WKT/PROJ-loaded
    /// [`Projection::Proj4`] definitions.
    pub fn is_web_mercator(&self) -> bool {
        match self {
            Self::Projected(p) => p.is_web_mercator(),
            Self::Geographic { .. } | Self::GeographicProj(_) => false,
        }
    }

    /// Convert a coordinate `(x, y)` in this CRS's native units into a WGS84
    /// [`GeoPoint`].
    ///
    /// - For projected CRSs, `(x, y)` is `(easting, northing)` in the CRS's
    ///   native linear units.
    /// - For geographic CRSs, `(x, y)` is `(lon_deg, lat_deg)` following OGC /
    ///   WKB / Shapefile `(X = lon, Y = lat)` axis order.
    ///
    /// Returns `None` if inputs or transformed coordinates are non-finite.
    pub fn to_wgs84(&self, x: f64, y: f64) -> Option<GeoPoint> {
        if !(x.is_finite() && y.is_finite()) {
            return None;
        }
        let (lat, lon) = match self {
            Self::Projected(p) => p.to_geodetic(x, y),
            Self::Geographic { datum, .. } => datum.to_wgs84(y, x),
            Self::GeographicProj(p) => p.geographic_to_wgs84(y, x),
        };
        let pt = GeoPoint::new(lat, lon);
        pt.is_finite().then_some(pt)
    }

    /// Convert a WGS84 [`GeoPoint`] into `(x, y)` in this CRS's native units.
    ///
    /// - For projected CRSs, returns `(easting, northing)` in native linear
    ///   units (using strict forward projection so polar latitudes `±90°` on
    ///   Web Mercator return `None` rather than clamping).
    /// - For geographic CRSs, returns `(lon_deg, lat_deg)` in `(X = lon, Y = lat)`
    ///   axis order.
    ///
    /// Returns `None` if inputs or transformed coordinates are non-finite.
    pub fn from_wgs84(&self, pt: GeoPoint) -> Option<(f64, f64)> {
        if !pt.is_finite() {
            return None;
        }
        let (x, y) = match self {
            Self::Projected(p) => p.project_geodetic_strict(pt.lat, pt.lon)?,
            Self::Geographic { datum, .. } => {
                let (lat, lon) = datum.shift_from_wgs84(pt.lat, pt.lon);
                (lon, lat)
            }
            Self::GeographicProj(p) => {
                let (lat, lon) = p.geographic_from_wgs84(pt.lat, pt.lon);
                (lon, lat)
            }
        };
        (x.is_finite() && y.is_finite()).then_some((x, y))
    }
}

/// Canonical OGC WKT1 definition for WGS 84 (`EPSG:4326`).
pub const WGS84_GEOG_WKT1: &str = r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]]"#;

fn format_geographic_wkt1(datum: Datum, epsg: Option<u16>, label: &str) -> String {
    if epsg == Some(4326) && datum.is_wgs84() {
        return WGS84_GEOG_WKT1.to_owned();
    }
    let (geog_name, datum_name, sph_name) = match epsg {
        Some(4284) => ("Pulkovo 1942", "Pulkovo_1942", "Krassowsky 1940"),
        Some(4269) => ("NAD83", "North_American_Datum_1983", "GRS 1980"),
        Some(4258) => (
            "ETRS89",
            "European_Terrestrial_Reference_System_1989",
            "GRS 1980",
        ),
        Some(4277) => ("OSGB36", "OSGB_1936", "Airy 1830"),
        _ if datum.is_wgs84() => ("WGS 84", "WGS_1984", "WGS 84"),
        _ if datum.same_datum(&PULKOVO_1942) => ("Pulkovo 1942", "Pulkovo_1942", "Krassowsky 1940"),
        _ => (label.trim(), "User_Datum", "User_Ellipsoid"),
    };
    let clean_name = if geog_name.is_empty() {
        "User Geographic".to_owned()
    } else {
        geog_name.replace('"', "'")
    };
    let a = datum.ellipsoid.semi_major_m;
    let inv_f = if datum.ellipsoid.flattening > 0.0 {
        1.0 / datum.ellipsoid.flattening
    } else {
        0.0
    };
    let tw = datum.to_towgs84();
    let towgs = if datum.is_wgs84() {
        String::new()
    } else {
        format!(
            ",TOWGS84[{},{},{},{},{},{},{}]",
            tw[0], tw[1], tw[2], tw[3], tw[4], tw[5], tw[6]
        )
    };
    let auth = epsg
        .map(|code| format!(r#",AUTHORITY["EPSG","{code}"]"#))
        .unwrap_or_default();
    format!(
        r#"GEOGCS["{clean_name}",DATUM["{datum_name}",SPHEROID["{sph_name}",{a},{inv_f}]{towgs}],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]]{auth}]"#
    )
}

/// Datum preset choice for custom Transverse Mercator definitions (e.g., MSK-xx).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatumPreset {
    #[default]
    Wgs84,
    Pulkovo1942,
}

impl DatumPreset {
    const fn to_datum(self) -> Datum {
        match self {
            Self::Wgs84 => WGS84_DATUM,
            Self::Pulkovo1942 => PULKOVO_1942,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Wgs84 => "WGS 84",
            Self::Pulkovo1942 => "Pulkovo 1942 (SK-42, GOST R 51794-2008)",
        }
    }
}

/// User-configurable Transverse Mercator projection parameters (unlocking all
/// regional MSK-xx zones, custom survey grids, and GeoTIFF user-defined TM).
#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct CustomTmParams {
    pub name: String,
    #[serde(default)]
    pub datum: DatumPreset,
    pub central_meridian_deg: f64,
    pub origin_lat_deg: f64,
    pub scale: f64,
    pub false_easting_m: f64,
    pub false_northing_m: f64,
    pub unit: LinearUnit,
}

impl Default for CustomTmParams {
    fn default() -> Self {
        Self {
            name: "Custom Transverse Mercator".to_string(),
            datum: DatumPreset::Pulkovo1942,
            central_meridian_deg: MSK61_ZONE_1.central_meridian_deg,
            origin_lat_deg: MSK61_ZONE_1.origin_lat_deg,
            scale: MSK61_ZONE_1.scale,
            false_easting_m: MSK61_ZONE_1.false_easting_m,
            false_northing_m: MSK61_ZONE_1.false_northing_m,
            unit: LinearUnit::Metre,
        }
    }
}

impl CustomTmParams {
    /// Validate and convert into an exact in-house [`System`].
    fn to_system(&self) -> Result<System, CrsError> {
        if !self.central_meridian_deg.is_finite()
            || !(-180.0..=180.0).contains(&self.central_meridian_deg)
        {
            return Err(CrsError::InvalidCustomTm(
                "central meridian must be within [-180, 180] deg".to_string(),
            ));
        }
        if !self.origin_lat_deg.is_finite() || !(-90.0..=90.0).contains(&self.origin_lat_deg) {
            return Err(CrsError::InvalidCustomTm(
                "origin latitude must be within [-90, 90] deg".to_string(),
            ));
        }
        if !self.scale.is_finite() || self.scale <= 0.0 || self.scale > 2.0 {
            return Err(CrsError::InvalidCustomTm(
                "scale factor must be finite and in (0, 2]".to_string(),
            ));
        }
        if !(self.false_easting_m.is_finite() && self.false_northing_m.is_finite()) {
            return Err(CrsError::InvalidCustomTm(
                "false easting/northing must be finite".to_string(),
            ));
        }
        Ok(System {
            datum: self.datum.to_datum(),
            central_meridian_deg: self.central_meridian_deg,
            origin_lat_deg: self.origin_lat_deg,
            scale: self.scale,
            false_easting_m: self.false_easting_m,
            false_northing_m: self.false_northing_m,
            unit_to_metres: self.unit.to_metres(),
        })
    }

    /// Validate and convert into a named [`Projection::Transverse`], preserving
    /// [`Self::name`] in UI labels and metadata inspectors.
    pub fn to_projection(&self) -> Result<Projection, CrsError> {
        let sys = self.to_system()?;
        Ok(Projection::transverse_named(sys, self.name.as_str()))
    }
}
