//! Forward-compatible serde wire proxies for `session.json` and `.veldmap.json`
//! layer styles, CRS overrides, external band metadata, and `BandMath` recipes.
//!
//! Kept private to `crate::storage` so internal wire enums never leak outside
//! persistence boundaries.

use serde::{Deserialize, Deserializer, Serialize};
use veldmap_core::geo::{CustomTmParams, DatumPreset, LinearUnit};
use veldmap_raster::ExternalBandMeta;

use crate::band_math::{BandMathFormula, clamp_rgb_gamma};
use crate::colormap::{CategoricalPaletteId, ColormapId};
use crate::layers::{
    BandMathPreset, BandMathStyleSpec, CrsOverride, DemMosaicPreset, LayerStyleSpec,
    ReliefStyleSpec, StacCogAuthMode, StretchPreset, TrackKind,
};
use crate::terrain::{
    ReliefBlendMode, ReliefMode, clamp_slope_max_deg, clamp_sun_altitude_deg,
    clamp_sun_azimuth_deg, clamp_z_factor,
};

fn deserialize_str_variant<T>(raw: &str) -> Option<T>
where
    T: for<'a> Deserialize<'a>,
{
    let de = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(raw);
    T::deserialize(de).ok()
}

/// Forward-compatible `Option<T>` deserializer for string-encoded style enums:
/// unknown variants written by newer versions fall back to `None` instead of
/// failing the entire `session.json` load into `.corrupt`.
pub(super) fn deserialize_lossy_opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: for<'a> Deserialize<'a>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.as_deref().and_then(deserialize_str_variant))
}

/// Forward-compatible deserializer for string-encoded settings enums: unknown
/// string variants written by newer versions warn and fall back to
/// `T::default()`, while non-string JSON still errors so corrupt
/// `settings.json` files trigger `.corrupt` backup recovery.
pub(super) fn deserialize_lossy_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + for<'a> Deserialize<'a>,
{
    let raw = String::deserialize(deserializer)?;
    Ok(deserialize_str_variant(&raw).unwrap_or_else(|| {
        tracing::warn!(
            variant = %raw,
            "Unknown settings enum variant in settings.json; falling back to default"
        );
        T::default()
    }))
}

macro_rules! wire_enum {
    ($wire:ident <-> $domain:ident { $($variant:ident),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub(super) enum $wire {
            $($variant,)+
        }

        impl From<$domain> for $wire {
            fn from(value: $domain) -> Self {
                match value {
                    $($domain::$variant => Self::$variant,)+
                }
            }
        }

        impl From<$wire> for $domain {
            fn from(value: $wire) -> Self {
                match value {
                    $($wire::$variant => Self::$variant,)+
                }
            }
        }
    };
}

wire_enum!(WireTrackKind <-> TrackKind {
    Display,
    Scientific,
    Categorical,
    Relief,
});

wire_enum!(WireReliefMode <-> ReliefMode {
    Hillshade,
    Slope,
    Aspect,
});

wire_enum!(WireReliefBlendMode <-> ReliefBlendMode {
    Normal,
    Multiply,
});

wire_enum!(WireDemMosaicPreset <-> DemMosaicPreset {
    CopDemGlo30,
});

wire_enum!(WireStretchPreset <-> StretchPreset {
    Percentile2_98,
    MinMax,
    Log10Db,
    Custom,
});

wire_enum!(WireColormapId <-> ColormapId {
    Grayscale,
    Viridis,
    Inferno,
    Plasma,
    Turbo,
    RdBu,
    RdYlGn,
    BrBG,
    Terrain,
});

wire_enum!(WireCategoricalPaletteId <-> CategoricalPaletteId {
    SourceColorMap,
    Sentinel2Scl,
    DistinctClasses,
});

wire_enum!(WireStacCogAuthMode <-> StacCogAuthMode {
    None,
    FromSearchResult,
    DirectCustom,
});

wire_enum!(WireBandMathFormula <-> BandMathFormula {
    NormalizedDiff,
    Difference,
    Ratio,
    RgbComposite,
});

wire_enum!(WireBandMathPreset <-> BandMathPreset {
    TrueColor,
    Ndvi,
    Ndwi,
    Nbr,
    Ndsi,
    FalseColorNir,
    Swir,
    CustomNormalizedDiff,
    CustomDifference,
    CustomRatio,
    CustomRgb,
});

/// Persisted decode-time user NoData / black-collar override.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(super) enum SavedNodataOverride {
    Value { value: f64 },
    Disabled,
}

#[derive(Deserialize)]
struct SavedNodataOverrideRaw {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    value: Option<f64>,
}

fn deserialize_nodata_override_opt<'de, D>(
    deserializer: D,
) -> Result<Option<SavedNodataOverride>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<SavedNodataOverrideRaw>::deserialize(deserializer)?;
    Ok(raw.and_then(|r| match r.mode.as_str() {
        "value" => r
            .value
            .filter(|v| v.is_finite())
            .map(|value| SavedNodataOverride::Value { value }),
        "disabled" => Some(SavedNodataOverride::Disabled),
        _ => None,
    }))
}

impl SavedNodataOverride {
    fn from_domain(nodata: veldmap_core::tile::NodataOverride) -> Option<Self> {
        match nodata.sanitized() {
            veldmap_core::tile::NodataOverride::Source => None,
            veldmap_core::tile::NodataOverride::Value(value) => Some(Self::Value { value }),
            veldmap_core::tile::NodataOverride::Disabled => Some(Self::Disabled),
        }
    }

    fn to_domain(self) -> veldmap_core::tile::NodataOverride {
        match self {
            Self::Value { value } => veldmap_core::tile::NodataOverride::value(value)
                .unwrap_or(veldmap_core::tile::NodataOverride::Source),
            Self::Disabled => veldmap_core::tile::NodataOverride::Disabled,
        }
    }
}

/// Forward-compatible wire proxy for [`ReliefStyleSpec`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SavedReliefStyle {
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    mode: Option<WireReliefMode>,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    blend_mode: Option<WireReliefBlendMode>,
    sun_azimuth_deg: Option<f32>,
    sun_altitude_deg: Option<f32>,
    z_factor: Option<f32>,
    slope_max_deg: Option<f32>,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    colormap: Option<WireColormapId>,
    invert_colormap: bool,
}

impl SavedReliefStyle {
    pub(super) fn sanitize(&mut self) {
        self.sun_azimuth_deg = self.sun_azimuth_deg.map(clamp_sun_azimuth_deg);
        self.sun_altitude_deg = self.sun_altitude_deg.map(clamp_sun_altitude_deg);
        self.z_factor = self.z_factor.map(clamp_z_factor);
        self.slope_max_deg = self.slope_max_deg.map(clamp_slope_max_deg);
    }
}

impl From<&ReliefStyleSpec> for SavedReliefStyle {
    fn from(spec: &ReliefStyleSpec) -> Self {
        Self {
            mode: spec.mode.map(WireReliefMode::from),
            blend_mode: spec.blend_mode.map(WireReliefBlendMode::from),
            sun_azimuth_deg: spec.sun_azimuth_deg,
            sun_altitude_deg: spec.sun_altitude_deg,
            z_factor: spec.z_factor,
            slope_max_deg: spec.slope_max_deg,
            colormap: spec.colormap.map(WireColormapId::from),
            invert_colormap: spec.invert_colormap,
        }
    }
}

impl From<&SavedReliefStyle> for ReliefStyleSpec {
    fn from(saved: &SavedReliefStyle) -> Self {
        Self {
            mode: saved.mode.map(ReliefMode::from),
            blend_mode: saved.blend_mode.map(ReliefBlendMode::from),
            sun_azimuth_deg: saved.sun_azimuth_deg,
            sun_altitude_deg: saved.sun_altitude_deg,
            z_factor: saved.z_factor,
            slope_max_deg: saved.slope_max_deg,
            colormap: saved.colormap.map(ColormapId::from),
            invert_colormap: saved.invert_colormap,
        }
    }
}

/// Forward-compatible `session.json` wire proxy for [`LayerStyleSpec`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SavedLayerStyle {
    band_index: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    band_name: Option<String>,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    track: Option<WireTrackKind>,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    stretch_preset: Option<WireStretchPreset>,
    stretch_min: Option<f64>,
    stretch_max: Option<f64>,
    #[serde(default)]
    custom_stretch_range: bool,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    colormap: Option<WireColormapId>,
    invert_colormap: bool,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    categorical_palette: Option<WireCategoricalPaletteId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relief: Option<SavedReliefStyle>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_nodata_override_opt"
    )]
    nodata_override: Option<SavedNodataOverride>,
}

impl SavedLayerStyle {
    pub(super) fn sanitize(&mut self) {
        self.band_name = self
            .band_name
            .take()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self.stretch_min = self.stretch_min.filter(|v| v.is_finite());
        self.stretch_max = self.stretch_max.filter(|v| v.is_finite());
        if let Some(relief) = &mut self.relief {
            relief.sanitize();
        }
        if matches!(
            self.nodata_override,
            Some(SavedNodataOverride::Value { value }) if !value.is_finite()
        ) {
            self.nodata_override = None;
        }
    }
}

impl From<&LayerStyleSpec> for SavedLayerStyle {
    fn from(spec: &LayerStyleSpec) -> Self {
        Self {
            band_index: spec.band_index,
            band_name: spec.band_name.clone(),
            track: spec.track.map(WireTrackKind::from),
            stretch_preset: spec.stretch_preset.map(WireStretchPreset::from),
            stretch_min: spec.stretch_min,
            stretch_max: spec.stretch_max,
            custom_stretch_range: spec.custom_stretch_range,
            colormap: spec.colormap.map(WireColormapId::from),
            invert_colormap: spec.invert_colormap,
            categorical_palette: spec.categorical_palette.map(WireCategoricalPaletteId::from),
            relief: spec.relief.as_ref().map(SavedReliefStyle::from),
            nodata_override: SavedNodataOverride::from_domain(spec.nodata_override),
        }
    }
}

impl From<&SavedLayerStyle> for LayerStyleSpec {
    fn from(saved: &SavedLayerStyle) -> Self {
        Self {
            band_index: saved.band_index,
            band_name: saved.band_name.clone(),
            track: saved.track.map(TrackKind::from),
            stretch_preset: saved.stretch_preset.map(StretchPreset::from),
            stretch_min: saved.stretch_min,
            stretch_max: saved.stretch_max,
            custom_stretch_range: saved.custom_stretch_range,
            colormap: saved.colormap.map(ColormapId::from),
            invert_colormap: saved.invert_colormap,
            categorical_palette: saved.categorical_palette.map(CategoricalPaletteId::from),
            relief: saved.relief.as_ref().map(ReliefStyleSpec::from),
            nodata_override: saved.nodata_override.map_or(
                veldmap_core::tile::NodataOverride::Source,
                SavedNodataOverride::to_domain,
            ),
        }
    }
}

/// Persisted per-band radiometric metadata (`scale`, `offset`, `nodata`, `unit`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SavedExternalBandMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) scale: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) offset: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) nodata: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) unit: Option<String>,
}

impl From<&ExternalBandMeta> for SavedExternalBandMeta {
    fn from(m: &ExternalBandMeta) -> Self {
        Self {
            scale: m.scale.filter(|v| v.is_finite()),
            offset: m.offset.filter(|v| v.is_finite()),
            nodata: m.nodata.filter(|v| v.is_finite()),
            unit: m.unit.clone(),
        }
    }
}

impl From<&SavedExternalBandMeta> for ExternalBandMeta {
    fn from(m: &SavedExternalBandMeta) -> Self {
        Self {
            scale: m.scale.filter(|v| v.is_finite()),
            offset: m.offset.filter(|v| v.is_finite()),
            nodata: m.nodata.filter(|v| v.is_finite()),
            unit: m.unit.clone(),
        }
    }
}

wire_enum!(WireLinearUnit <-> LinearUnit {
    Metre,
    InternationalFoot,
    UsSurveyFoot,
});

/// Wire proxy for [`DatumPreset`] (omitted `datum` in legacy `session.json`
/// files defaults to [`Self::Wgs84`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WireDatumPreset {
    #[default]
    Wgs84,
    Pulkovo1942,
}

impl From<DatumPreset> for WireDatumPreset {
    fn from(value: DatumPreset) -> Self {
        match value {
            DatumPreset::Wgs84 => Self::Wgs84,
            DatumPreset::Pulkovo1942 => Self::Pulkovo1942,
        }
    }
}

impl From<WireDatumPreset> for DatumPreset {
    fn from(value: WireDatumPreset) -> Self {
        match value {
            WireDatumPreset::Wgs84 => Self::Wgs84,
            WireDatumPreset::Pulkovo1942 => Self::Pulkovo1942,
        }
    }
}

/// Wire proxy for [`CustomTmParams`] preserving the exact `session.json` schema
/// (with omitted `datum` defaulting to `wgs84`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct SavedCustomTmParams {
    name: String,
    #[serde(default)]
    datum: WireDatumPreset,
    central_meridian_deg: f64,
    origin_lat_deg: f64,
    scale: f64,
    false_easting_m: f64,
    false_northing_m: f64,
    unit: WireLinearUnit,
}

impl From<&CustomTmParams> for SavedCustomTmParams {
    fn from(params: &CustomTmParams) -> Self {
        Self {
            name: params.name.clone(),
            datum: WireDatumPreset::from(params.datum),
            central_meridian_deg: params.central_meridian_deg,
            origin_lat_deg: params.origin_lat_deg,
            scale: params.scale,
            false_easting_m: params.false_easting_m,
            false_northing_m: params.false_northing_m,
            unit: WireLinearUnit::from(params.unit),
        }
    }
}

impl From<&SavedCustomTmParams> for CustomTmParams {
    fn from(saved: &SavedCustomTmParams) -> Self {
        Self {
            name: saved.name.clone(),
            datum: DatumPreset::from(saved.datum),
            central_meridian_deg: saved.central_meridian_deg,
            origin_lat_deg: saved.origin_lat_deg,
            scale: saved.scale,
            false_easting_m: saved.false_easting_m,
            false_northing_m: saved.false_northing_m,
            unit: LinearUnit::from(saved.unit),
        }
    }
}

/// Opaque transparent wrapper around [`SavedCrsOverride`] so `pub(crate)` enum
/// variants in `storage::layers` can embed it without leaking internal wire
/// variants outside `crate::storage`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct OpaqueCrsOverride(SavedCrsOverride);

impl From<&CrsOverride> for OpaqueCrsOverride {
    fn from(ov: &CrsOverride) -> Self {
        Self(SavedCrsOverride::from(ov))
    }
}

impl From<&OpaqueCrsOverride> for CrsOverride {
    fn from(saved: &OpaqueCrsOverride) -> Self {
        CrsOverride::from(&saved.0)
    }
}

/// Minimal serde proxy preserving the exact flat `session.json` wire format
/// (`{"kind": "...", ...}`) for [`CrsOverride`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum SavedCrsOverride {
    Epsg { code: u32 },
    Wkt { wkt: String },
    Proj { proj: String },
    CustomTm(SavedCustomTmParams),
}

impl From<&CrsOverride> for SavedCrsOverride {
    fn from(ov: &CrsOverride) -> Self {
        match ov {
            CrsOverride::Epsg(code) => Self::Epsg { code: *code },
            CrsOverride::Wkt(wkt) => Self::Wkt { wkt: wkt.clone() },
            CrsOverride::Proj(proj) => Self::Proj { proj: proj.clone() },
            CrsOverride::CustomTm(params) => Self::CustomTm(SavedCustomTmParams::from(params)),
        }
    }
}

impl From<&SavedCrsOverride> for CrsOverride {
    fn from(saved: &SavedCrsOverride) -> Self {
        match saved {
            SavedCrsOverride::Epsg { code } => Self::Epsg(*code),
            SavedCrsOverride::Wkt { wkt } => Self::Wkt(wkt.clone()),
            SavedCrsOverride::Proj { proj } => Self::Proj(proj.clone()),
            SavedCrsOverride::CustomTm(params) => Self::CustomTm(CustomTmParams::from(params)),
        }
    }
}

/// Persisted style payload for a `BandMath` layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SavedBandMathStyle {
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    preset: Option<WireBandMathPreset>,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    formula: Option<WireBandMathFormula>,
    recipe_label: String,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    colormap: Option<WireColormapId>,
    invert_colormap: bool,
    stretch_min: f64,
    stretch_max: f64,
    rgb_min: [f64; 3],
    rgb_max: [f64; 3],
    default_rgb_min: [f64; 3],
    default_rgb_max: [f64; 3],
    rgb_gamma: f32,
    scl_mask_enabled: bool,
    scl_mask_bits: u32,
}

impl Default for SavedBandMathStyle {
    fn default() -> Self {
        let (stretch_min, stretch_max) = BandMathPreset::Ndvi.default_scalar_range();
        Self {
            preset: Some(WireBandMathPreset::Ndvi),
            formula: Some(WireBandMathFormula::NormalizedDiff),
            recipe_label: BandMathPreset::Ndvi.short_label().to_owned(),
            colormap: Some(WireColormapId::from(
                BandMathPreset::Ndvi.default_colormap(),
            )),
            invert_colormap: false,
            stretch_min,
            stretch_max,
            rgb_min: [0.0; 3],
            rgb_max: [0.35; 3],
            default_rgb_min: [0.0; 3],
            default_rgb_max: [0.35; 3],
            rgb_gamma: 1.0,
            scl_mask_enabled: false,
            scl_mask_bits: 0,
        }
    }
}

impl From<&BandMathStyleSpec> for SavedBandMathStyle {
    fn from(spec: &BandMathStyleSpec) -> Self {
        Self {
            preset: Some(WireBandMathPreset::from(spec.preset)),
            formula: Some(WireBandMathFormula::from(spec.formula)),
            recipe_label: spec.recipe_label.clone(),
            colormap: Some(WireColormapId::from(spec.colormap)),
            invert_colormap: spec.invert_colormap,
            stretch_min: spec.stretch_min,
            stretch_max: spec.stretch_max,
            rgb_min: spec.rgb_min,
            rgb_max: spec.rgb_max,
            default_rgb_min: spec.default_rgb_range.0,
            default_rgb_max: spec.default_rgb_range.1,
            rgb_gamma: spec.rgb_gamma,
            scl_mask_enabled: spec.scl_mask_enabled,
            scl_mask_bits: spec.scl_mask_bits,
        }
    }
}

impl SavedBandMathStyle {
    pub(super) fn sanitize(&mut self) {
        let defaults = Self::default();
        if !self.stretch_min.is_finite() {
            self.stretch_min = defaults.stretch_min;
        }
        if !self.stretch_max.is_finite() {
            self.stretch_max = defaults.stretch_max;
        }
        for i in 0..3 {
            if !self.rgb_min[i].is_finite() {
                self.rgb_min[i] = defaults.rgb_min[i];
            }
            if !self.rgb_max[i].is_finite() {
                self.rgb_max[i] = defaults.rgb_max[i];
            }
            if !self.default_rgb_min[i].is_finite() {
                self.default_rgb_min[i] = defaults.default_rgb_min[i];
            }
            if !self.default_rgb_max[i].is_finite() {
                self.default_rgb_max[i] = defaults.default_rgb_max[i];
            }
        }
        self.rgb_gamma = clamp_rgb_gamma(self.rgb_gamma);
    }

    pub(super) fn to_spec(&self) -> BandMathStyleSpec {
        let preset = self
            .preset
            .map_or(BandMathPreset::CustomNormalizedDiff, BandMathPreset::from);
        let formula = self
            .formula
            .map_or_else(|| preset.formula(), BandMathFormula::from);
        let colormap = self
            .colormap
            .map_or_else(|| preset.default_colormap(), ColormapId::from);
        BandMathStyleSpec {
            preset,
            formula,
            recipe_label: self.recipe_label.clone(),
            colormap,
            invert_colormap: self.invert_colormap,
            stretch_min: self.stretch_min,
            stretch_max: self.stretch_max,
            rgb_min: self.rgb_min,
            rgb_max: self.rgb_max,
            default_rgb_range: (self.default_rgb_min, self.default_rgb_max),
            rgb_gamma: self.rgb_gamma,
            scl_mask_enabled: self.scl_mask_enabled,
            scl_mask_bits: self.scl_mask_bits,
        }
    }
}
