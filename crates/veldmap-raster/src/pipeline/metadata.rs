//! Unified raster band metadata (`BandInfo`), sample types, and georeference
//! models (`GeoTie`, `PlacementCrs`, `GeoPlacement`, `RasterDescription`).
//!
//! Raw GeoTIFF binary tag parsing (`GeoKeyDirectoryTag` / `34735`–`34737`)
//! lives in `crate::tiff::georef`.

use veldmap_core::geo::{CrsSpec, DatumWarning};
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat};

use super::plan::LevelPlan;

/// Raw numeric sample storage type of a decoded raster band.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleType {
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    F16,
    F32,
    F64,
}

impl SampleType {
    /// Storage width of one sample in bytes.
    pub const fn byte_size(self) -> usize {
        match self {
            Self::U8 | Self::I8 => 1,
            Self::U16 | Self::I16 | Self::F16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }

    /// Return whether this sample type maps losslessly into an unsigned 8- or
    /// 16-bit categorical GPU track (`R8Uint` / `R16Uint`).
    pub const fn categorical_pixel_format(self) -> Option<PixelFormat> {
        match self {
            Self::U8 => Some(PixelFormat::R8Uint),
            Self::U16 => Some(PixelFormat::R16Uint),
            _ => None,
        }
    }
}

/// Zoom-invariant native-resolution CPU sample readout for a raster band.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BandSample {
    /// Display composite `RGBA8` pixel.
    Rgba([u8; 4]),
    /// Scientific scalar pixel with raw source value and physical `raw * scale + offset`.
    Scalar { raw: f64, physical: f64 },
    /// Categorical discrete class or QA bitmask value.
    Categorical(u32),
    /// Pixel lies inside raster bounds but carries declared nodata / NaN / alpha = 0.
    Nodata,
    /// Pixel lies outside raster bounds or source cannot sample pointwise.
    Unavailable,
}

/// Number of histogram bins exposed in [`BandStats`].
pub const HISTOGRAM_BINS: usize = 64;

/// Sampled band statistics and histograms in physical value space (`val * scale + offset`).
#[derive(Clone, Debug, PartialEq)]
pub struct BandStats {
    pub min: f64,
    pub max: f64,
    pub p2: f64,
    pub p98: f64,
    pub db_min: Option<f64>,
    pub db_max: Option<f64>,
    pub db_p2: Option<f64>,
    pub db_p98: Option<f64>,
    pub sample_count: u64,
    pub histogram: [u32; HISTOGRAM_BINS],
    pub db_histogram: [u32; HISTOGRAM_BINS],
}

fn is_none_or_non_finite(v: &Option<f64>) -> bool {
    v.is_none_or(|x| !x.is_finite())
}

fn deserialize_opt_finite_f64<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    use serde::Deserialize;
    Ok(Option::<f64>::deserialize(deserializer)?.filter(|v| v.is_finite()))
}

/// External per-band radiometric metadata (e.g., from STAC `raster:bands`)
/// applied to bands of a GeoTIFF/COG source whose embedded metadata did not
/// declare the corresponding fields.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ExternalBandMeta {
    #[serde(
        skip_serializing_if = "is_none_or_non_finite",
        deserialize_with = "deserialize_opt_finite_f64"
    )]
    pub scale: Option<f64>,
    #[serde(
        skip_serializing_if = "is_none_or_non_finite",
        deserialize_with = "deserialize_opt_finite_f64"
    )]
    pub offset: Option<f64>,
    #[serde(
        skip_serializing_if = "is_none_or_non_finite",
        deserialize_with = "deserialize_opt_finite_f64"
    )]
    pub nodata: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

impl ExternalBandMeta {
    /// Return a sanitized copy with non-finite floats cleared and blank units omitted.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        Self {
            scale: self.scale.filter(|v| v.is_finite()),
            offset: self.offset.filter(|v| v.is_finite()),
            nodata: self.nodata.filter(|v| v.is_finite()),
            unit: self
                .unit
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(str::to_owned),
        }
    }

    /// Return whether at least one external metadata field is populated.
    pub fn has_any(&self) -> bool {
        self.scale.is_some()
            || self.offset.is_some()
            || self.nodata.is_some()
            || self.unit.as_deref().is_some_and(|u| !u.trim().is_empty())
    }
}

/// Metadata for one display composite or scientific/categorical band in a
/// raster source.
#[derive(Clone, Debug, PartialEq)]
pub struct BandInfo {
    pub band_key: BandKey,
    pub index: u16,
    pub name: Option<String>,
    pub units: Option<String>,
    pub pixel_format: PixelFormat,
    pub sample_type: SampleType,
    pub scale: f64,
    pub offset: f64,
    /// True when the raster container explicitly declared `SCALE` or `OFFSET`
    /// metadata for this band (even if equal to identity `1.0` / `0.0`), so
    /// external STAC `raster:bands` overrides never clobber embedded metadata.
    pub has_embedded_scale_offset: bool,
    pub nodata: Option<f64>,
    pub channels: usize,
    pub has_alpha: bool,
    /// True when any chunk belonging to this band (across base and overview
    /// IFDs) is sparse (`offset == 0 || byte_count == 0`). Sparse bands require
    /// an explicit `Some(nodata_u16)` sentinel to use lossless scientific
    /// `R16Uint`; otherwise they fall back to `R32Float` so sparse chunks
    /// decode to `f32::NAN` matching CPU probes.
    pub has_sparse_chunks: bool,
}

impl BandInfo {
    /// Construct a standard display-composite band entry (`BandKey::Display`).
    pub(crate) fn display(
        sample_type: SampleType,
        channels: usize,
        has_alpha: bool,
        nodata: Option<f64>,
    ) -> Self {
        Self {
            band_key: BandKey::Display,
            index: 0,
            name: None,
            units: None,
            pixel_format: PixelFormat::Rgba8UnormSrgb,
            sample_type,
            scale: 1.0,
            offset: 0.0,
            has_embedded_scale_offset: false,
            nodata,
            channels,
            has_alpha,
            has_sparse_chunks: false,
        }
    }
}

/// Single georeference tie point mapping raster pixel `(px, py)` to geographic
/// `(lat, lon)` degrees.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeoTie {
    pub px: f64,
    pub py: f64,
    pub lat: f64,
    pub lon: f64,
}

/// Validate that `(lat, lon)` falls within geographic bounds (`|lat| <= 90`,
/// `|lon| <= 360`, both finite) so out-of-range or NaN/Inf tie tags never reach
/// globe geometry.
pub(crate) fn is_valid_lat_lon(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-360.0..=360.0).contains(&lon)
}

/// Coordinate reference system associated with a [`GeoPlacement`].
#[derive(Clone, Debug, PartialEq)]
pub enum PlacementCrs {
    /// Standard EPSG (or MSK-61 regional pseudo-EPSG) code resolved via
    /// [`CrsSpec::from_epsg`].
    Epsg(u32),
    /// Pre-resolved CRS specification (from user-defined GeoTIFF GeoKeys,
    /// `.prj` WKT1/WKT2 sidecars, or an explicit user override) paired with an
    /// optional datum diagnostic warning.
    Resolved {
        crs: CrsSpec,
        warning: Option<DatumWarning>,
    },
}

/// Projected or affine-georeferenced raster binding: optional CRS and
/// pixel-to-CRS affine transform.
#[derive(Clone, Debug, PartialEq)]
pub struct GeoPlacement {
    /// Optional CRS associated with [`Self::affine`]. `None` when a world file
    /// or embedded pixel affine lacks a CRS specification.
    pub crs: Option<PlacementCrs>,
    /// `x = a[0] * i + a[1] * j + a[2]`, `y = a[3] * i + a[4] * j + a[5]`,
    /// where `(i, j)` are pixel top-left corner coordinates (`j` increasing
    /// southward, with `PixelIsPoint` half-pixel shift already removed).
    pub affine: [f64; 6],
}

/// Header-derived description of an opened raster source.
#[derive(Clone, Debug)]
pub struct RasterDescription {
    pub width: u32,
    pub height: u32,
    pub bands: Vec<BandInfo>,
    pub ties: Vec<GeoTie>,
    pub placement: Option<GeoPlacement>,
    /// Resolved geographic CRS for tie-point grid bindings (`None` implies
    /// default WGS 84 / EPSG:4326).
    pub geographic_crs: Option<CrsSpec>,
    /// Optional vertical datum/CRS label extracted from GeoTIFF vertical
    /// GeoKeys (`4096`–`4098`, e.g. `"EGM2008"`, `"EGM96"`, `"NAVD88"`).
    pub vertical_datum: Option<String>,
    /// Optional vertical linear unit label extracted from GeoTIFF
    /// `VerticalUnitsGeoKey` (`4099`, e.g. `"m"`, `"ft"`) or inferred from
    /// `VerticalCSTypeGeoKey` (`4096`, e.g. EPSG `6360` → `"US ft"`).
    pub vertical_units: Option<String>,
    /// `true` when [`Self::vertical_units`] came explicitly from
    /// `VerticalUnitsGeoKey` (`4099`); `false` when inferred from
    /// `VerticalCSTypeGeoKey` (`4096`) or absent.
    pub vertical_units_explicit: bool,
    pub binding_trouble: Option<String>,
    pub levels: Vec<LevelPlan>,
}

impl RasterDescription {
    /// Return trimmed vertical unit candidates for `band` in canonical
    /// precedence order:
    /// 1. Explicit GeoTIFF `VerticalUnitsGeoKey` (`4099`)
    /// 2. Per-band `GDAL_METADATA UNITTYPE` / STAC `raster:bands[].unit`
    /// 3. Inferred EPSG `VerticalCSTypeGeoKey` (`4096`) default unit
    pub fn vertical_unit_candidates_for_band(&self, band: BandKey) -> [Option<&str>; 3] {
        let geokey_unit = self
            .vertical_units
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let band_unit = self
            .band_info(band)
            .and_then(|b| b.units.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if self.vertical_units_explicit {
            [geokey_unit, band_unit, None]
        } else {
            [None, band_unit, geokey_unit]
        }
    }

    /// Resolve the canonical vertical unit label for `band` using
    /// [`Self::vertical_unit_candidates_for_band`].
    pub fn vertical_unit_for_band(&self, band: BandKey) -> Option<&str> {
        self.vertical_unit_candidates_for_band(band)
            .into_iter()
            .flatten()
            .next()
    }

    /// Return a concise human-readable vertical elevation unit & datum label
    /// for `band` (e.g., `"m EGM2008"`, `"ft NAVD88"`, `"m"`, or `None` when
    /// neither unit nor vertical datum metadata is embedded).
    pub fn vertical_label_for_band(&self, band: BandKey) -> Option<String> {
        let unit = self.vertical_unit_for_band(band);
        let datum = self
            .vertical_datum
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (unit, datum) {
            (Some(u), Some(d)) => {
                let unit_tokens: Vec<&str> = u
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|t| !t.is_empty())
                    .collect();
                let datum_tokens: Vec<&str> = d
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|t| !t.is_empty())
                    .collect();
                let has_unit_token = if unit_tokens.is_empty() {
                    d.contains(u)
                } else {
                    datum_tokens.windows(unit_tokens.len()).any(|win| {
                        win.iter()
                            .zip(&unit_tokens)
                            .all(|(a, b)| a.eq_ignore_ascii_case(b))
                    })
                };
                if has_unit_token {
                    Some(d.to_owned())
                } else {
                    Some(format!("{u} {d}"))
                }
            }
            (Some(u), None) => Some(u.to_owned()),
            (None, Some(d)) => Some(d.to_owned()),
            (None, None) => None,
        }
    }
    /// Return whether this raster carries enough pixel-to-coordinate geometry
    /// (an affine placement or tie-point grid) for a CRS override to bind it.
    pub fn can_override_crs(&self) -> bool {
        self.placement.is_some() || !self.ties.is_empty()
    }

    /// Look up band metadata by [`BandKey`].
    pub fn band_info(&self, band: BandKey) -> Option<&BandInfo> {
        self.bands.iter().find(|b| b.band_key == band)
    }

    /// If `band` (under `nodata_override`) is eligible for the lossless
    /// scientific `R16Uint` optical pipeline, returns `Some(nodata_u16)` where
    /// `nodata_u16` is the exact `Option<u16>` nodata sentinel (`Some(0)` for
    /// Sentinel-2 L2A / Landsat C2, `None` when nodata is absent or disabled).
    /// Returns `None` when the band must remain `R32Float`.
    pub fn scientific_r16u_nodata(
        &self,
        band: BandKey,
        nodata_override: NodataOverride,
    ) -> Option<Option<u16>> {
        let info = self.band_info(band)?;
        scientific_r16u_nodata(info, nodata_override)
    }

    /// Iterate over individual indexed bands (`BandKey::Index(_)`).
    pub fn indexed_bands(&self) -> impl Iterator<Item = &BandInfo> {
        self.bands
            .iter()
            .filter(|b| matches!(b.band_key, BandKey::Index(_)))
    }

    /// Iterate over all individual scientific/categorical data bands
    /// (`BandKey::Index(_)` and `BandKey::Named(_)`), excluding display
    /// composites (`BandKey::Display`).
    pub fn data_bands(&self) -> impl Iterator<Item = &BandInfo> {
        self.bands
            .iter()
            .filter(|b| matches!(b.band_key, BandKey::Index(_) | BandKey::Named(_)))
    }
}

/// Return `Some(nodata_u16)` when `effective_nodata` can be represented
/// losslessly in an unsigned 16-bit scientific `R16Uint` stream (`None`, or an
/// exact finite integer in `0..=65535`). Returns `None` when `effective_nodata`
/// is negative, fractional, non-finite, or `> 65535` (requiring `R32Float`).
pub fn lossless_r16u_nodata(effective_nodata: Option<f64>) -> Option<Option<u16>> {
    match effective_nodata {
        None => Some(None),
        Some(v)
            if v.is_finite() && v.fract() == 0.0 && (0.0..=f64::from(u16::MAX)).contains(&v) =>
        {
            Some(Some(v as u16))
        }
        Some(_) => None,
    }
}

/// Return `Some(nodata_u16)` when `info` under `nodata_override` is eligible
/// for the lossless scientific `R16Uint` optical pipeline:
/// - native sample type is unsigned 16-bit integer (`SampleType::U16`),
/// - scientific numeric band (`info.pixel_format == PixelFormat::R32Float`,
///   excluding `Palette` / `Display` / discrete categorical tracks),
/// - effective nodata after `nodata_override` is representable as `Option<u16>`,
/// - if the band contains sparse TIFF chunks (`info.has_sparse_chunks`),
///   effective nodata is `Some(_)` so sparse chunks fill with the nodata
///   sentinel instead of colliding with valid `0` pixels (falling back to
///   `R32Float` where sparse chunks decode to `f32::NAN`).
pub fn scientific_r16u_nodata(
    info: &BandInfo,
    nodata_override: NodataOverride,
) -> Option<Option<u16>> {
    if info.sample_type != SampleType::U16 || info.pixel_format != PixelFormat::R32Float {
        return None;
    }
    let effective_nodata = nodata_override.resolve(info.nodata);
    if info.has_sparse_chunks && effective_nodata.is_none() {
        return None;
    }
    lossless_r16u_nodata(effective_nodata)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc_with_vertical(units: Option<&str>, datum: Option<&str>) -> RasterDescription {
        RasterDescription {
            width: 16,
            height: 16,
            bands: vec![BandInfo {
                band_key: BandKey::Index(0),
                index: 0,
                name: None,
                units: None,
                pixel_format: PixelFormat::R32Float,
                sample_type: SampleType::F32,
                scale: 1.0,
                offset: 0.0,
                has_embedded_scale_offset: false,
                nodata: None,
                channels: 1,
                has_alpha: false,
                has_sparse_chunks: false,
            }],
            ties: Vec::new(),
            placement: None,
            geographic_crs: None,
            vertical_datum: datum.map(str::to_owned),
            vertical_units: units.map(str::to_owned),
            vertical_units_explicit: units.is_some(),
            binding_trouble: None,
            levels: Vec::new(),
        }
    }

    #[test]
    fn vertical_label_for_band_matches_whole_unit_tokens_not_substrings() {
        assert_eq!(
            desc_with_vertical(Some("m"), Some("EGM2008"))
                .vertical_label_for_band(BandKey::Index(0)),
            Some("m EGM2008".to_owned())
        );
        assert_eq!(
            desc_with_vertical(Some("m"), Some("EGM96")).vertical_label_for_band(BandKey::Index(0)),
            Some("m EGM96".to_owned())
        );
        assert_eq!(
            desc_with_vertical(Some("m"), Some("MSL")).vertical_label_for_band(BandKey::Index(0)),
            Some("m MSL".to_owned())
        );
        assert_eq!(
            desc_with_vertical(Some("m"), Some("EGM2008 (m)"))
                .vertical_label_for_band(BandKey::Index(0)),
            Some("EGM2008 (m)".to_owned())
        );
        assert_eq!(
            desc_with_vertical(Some("ft"), Some("NAVD88"))
                .vertical_label_for_band(BandKey::Index(0)),
            Some("ft NAVD88".to_owned())
        );

        // Precedence: explicit 4099 > band.units > inferred 4096 default.
        let mut explicit_beats_band = desc_with_vertical(Some("ft"), Some("NAVD88"));
        explicit_beats_band.bands[0].units = Some("m".to_owned());
        assert_eq!(
            explicit_beats_band.vertical_unit_for_band(BandKey::Index(0)),
            Some("ft")
        );
        assert_eq!(
            explicit_beats_band.vertical_label_for_band(BandKey::Index(0)),
            Some("ft NAVD88".to_owned())
        );

        let mut band_beats_inferred = desc_with_vertical(Some("m"), Some("WGS84 ellipsoid"));
        band_beats_inferred.vertical_units_explicit = false;
        band_beats_inferred.bands[0].units = Some("ft".to_owned());
        assert_eq!(
            band_beats_inferred.vertical_unit_for_band(BandKey::Index(0)),
            Some("ft")
        );
        assert_eq!(
            band_beats_inferred.vertical_label_for_band(BandKey::Index(0)),
            Some("ft WGS84 ellipsoid".to_owned())
        );
    }

    #[test]
    fn scientific_r16u_nodata_gates_sparse_bands_without_effective_nodata() {
        let mut band = BandInfo {
            band_key: BandKey::Index(0),
            index: 0,
            name: None,
            units: None,
            pixel_format: PixelFormat::R32Float,
            sample_type: SampleType::U16,
            scale: 1.0,
            offset: 0.0,
            has_embedded_scale_offset: false,
            nodata: Some(0.0),
            channels: 1,
            has_alpha: false,
            has_sparse_chunks: true,
        };
        // Sparse U16 band with effective nodata = Some(0) stays lossless R16Uint.
        assert_eq!(
            scientific_r16u_nodata(&band, NodataOverride::Source),
            Some(Some(0))
        );
        assert_eq!(
            scientific_r16u_nodata(&band, NodataOverride::Value(65535.0)),
            Some(Some(65535))
        );
        // Disabling nodata on a sparse U16 band must fall back to R32Float.
        assert_eq!(
            scientific_r16u_nodata(&band, NodataOverride::Disabled),
            None
        );

        // Sparse U16 band with no source nodata falls back to R32Float unless
        // an explicit u16 NodataOverride::Value is applied.
        band.nodata = None;
        assert_eq!(scientific_r16u_nodata(&band, NodataOverride::Source), None);
        assert_eq!(
            scientific_r16u_nodata(&band, NodataOverride::Disabled),
            None
        );
        assert_eq!(
            scientific_r16u_nodata(&band, NodataOverride::Value(0.0)),
            Some(Some(0))
        );

        // Non-sparse U16 band with no nodata stays R16Uint (nodata = None).
        band.has_sparse_chunks = false;
        assert_eq!(
            scientific_r16u_nodata(&band, NodataOverride::Source),
            Some(None)
        );
        assert_eq!(
            scientific_r16u_nodata(&band, NodataOverride::Disabled),
            Some(None)
        );
    }
}
