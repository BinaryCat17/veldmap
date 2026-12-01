//! Forward-compatible serde wire proxies for `session.json` and `.veldmap.json`
//! layer styles, CRS overrides, external band metadata, and `BandMath` recipes.
//!
//! Core `serde`-free domain wire DTOs live once in [`veldmap_storage::wire`]
//! and are re-exported here; `veldmap-app`-owned domain enums derive `Serialize`
//! and `Deserialize` directly. Kept private to `crate::storage` (aside from
//! `SavedCrsOverride`) so internal wire types never leak outside persistence.

use serde::{Deserialize, Serialize};
use veldmap_core::domain::{QaMaskSchema, find_product_recipe};
use veldmap_core::expr::{BandExpr, DiffSign};
use veldmap_core::geo::CustomTmParams;
use veldmap_raster::ExternalBandMeta;

pub(super) use veldmap_storage::wire::{
    BandExprWire, CustomTmParamsWire, DiffSignWire, NodataOverrideWire, QaMaskSchemaWire,
    SceneClockWire, deserialize_lossy_opt, deserialize_lossy_str_default,
    deserialize_lossy_tagged_default, deserialize_lossy_tagged_vec_slots,
};

use crate::band_math::{BandMathMode, clamp_rgb_gamma};
use crate::colormap::{CategoricalPaletteId, ColormapId};
use crate::layers::{
    BandMathStyleSpec, CrsOverride, LayerStyleSpec, ReliefStyleSpec, StretchPreset, TrackKind,
};
use crate::terrain::{
    ReliefBlendMode, ReliefMode, clamp_slope_max_deg, clamp_sun_altitude_deg,
    clamp_sun_azimuth_deg, clamp_z_factor,
};

/// Forward-compatible wire proxy for [`ReliefStyleSpec`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SavedReliefStyle {
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    mode: Option<ReliefMode>,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    blend_mode: Option<ReliefBlendMode>,
    sun_azimuth_deg: Option<f32>,
    sun_altitude_deg: Option<f32>,
    z_factor: Option<f32>,
    slope_max_deg: Option<f32>,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    colormap: Option<ColormapId>,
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
            mode: spec.mode,
            blend_mode: spec.blend_mode,
            sun_azimuth_deg: spec.sun_azimuth_deg,
            sun_altitude_deg: spec.sun_altitude_deg,
            z_factor: spec.z_factor,
            slope_max_deg: spec.slope_max_deg,
            colormap: spec.colormap,
            invert_colormap: spec.invert_colormap,
        }
    }
}

impl From<&SavedReliefStyle> for ReliefStyleSpec {
    fn from(saved: &SavedReliefStyle) -> Self {
        Self {
            mode: saved.mode,
            blend_mode: saved.blend_mode,
            sun_azimuth_deg: saved.sun_azimuth_deg,
            sun_altitude_deg: saved.sun_altitude_deg,
            z_factor: saved.z_factor,
            slope_max_deg: saved.slope_max_deg,
            colormap: saved.colormap,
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
    track: Option<TrackKind>,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    stretch_preset: Option<StretchPreset>,
    stretch_min: Option<f64>,
    stretch_max: Option<f64>,
    #[serde(default)]
    custom_stretch_range: bool,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    colormap: Option<ColormapId>,
    invert_colormap: bool,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    categorical_palette: Option<CategoricalPaletteId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relief: Option<SavedReliefStyle>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lossy_opt"
    )]
    nodata_override: Option<NodataOverrideWire>,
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
        if matches!(self.nodata_override, Some(NodataOverrideWire::Source))
            || matches!(
                self.nodata_override,
                Some(NodataOverrideWire::Value { value }) if !value.is_finite()
            )
        {
            self.nodata_override = None;
        }
    }
}

impl From<&LayerStyleSpec> for SavedLayerStyle {
    fn from(spec: &LayerStyleSpec) -> Self {
        let nodata = NodataOverrideWire::from_domain(spec.nodata_override);
        Self {
            band_index: spec.band_index,
            band_name: spec.band_name.clone(),
            track: spec.track,
            stretch_preset: spec.stretch_preset,
            stretch_min: spec.stretch_min,
            stretch_max: spec.stretch_max,
            custom_stretch_range: spec.custom_stretch_range,
            colormap: spec.colormap,
            invert_colormap: spec.invert_colormap,
            categorical_palette: spec.categorical_palette,
            relief: spec.relief.as_ref().map(SavedReliefStyle::from),
            nodata_override: (!nodata.is_source()).then_some(nodata),
        }
    }
}

impl From<&SavedLayerStyle> for LayerStyleSpec {
    fn from(saved: &SavedLayerStyle) -> Self {
        Self {
            band_index: saved.band_index,
            band_name: saved.band_name.clone(),
            track: saved.track,
            stretch_preset: saved.stretch_preset,
            stretch_min: saved.stretch_min,
            stretch_max: saved.stretch_max,
            custom_stretch_range: saved.custom_stretch_range,
            colormap: saved.colormap,
            invert_colormap: saved.invert_colormap,
            categorical_palette: saved.categorical_palette,
            relief: saved.relief.as_ref().map(ReliefStyleSpec::from),
            nodata_override: saved.nodata_override.map_or(
                veldmap_core::tile::NodataOverride::Source,
                NodataOverrideWire::to_domain,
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

/// Minimal serde proxy preserving the exact flat `session.json` wire format
/// (`{"kind": "...", ...}`) for [`CrsOverride`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum SavedCrsOverride {
    Epsg { code: u32 },
    Wkt { wkt: String },
    Proj { proj: String },
    CustomTm(CustomTmParamsWire),
}

impl From<&CrsOverride> for SavedCrsOverride {
    fn from(ov: &CrsOverride) -> Self {
        match ov {
            CrsOverride::Epsg(code) => Self::Epsg { code: *code },
            CrsOverride::Wkt(wkt) => Self::Wkt { wkt: wkt.clone() },
            CrsOverride::Proj(proj) => Self::Proj { proj: proj.clone() },
            CrsOverride::CustomTm(params) => Self::CustomTm(CustomTmParamsWire::from(params)),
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

/// Persisted evaluation mode inside [`SavedBandMathStyle`] (`scalar` with a
/// bounded [`BandExprWire`] + [`DiffSignWire`], or `rgb` 3-band composite).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum SavedBandMathMode {
    Scalar {
        expr: BandExprWire,
        #[serde(default, deserialize_with = "deserialize_lossy_str_default")]
        diff_sign: DiffSignWire,
    },
    Rgb,
}

impl Default for SavedBandMathMode {
    fn default() -> Self {
        Self::Scalar {
            expr: BandExprWire::from_expr(&BandExpr::normalized_diff(0, 1)),
            diff_sign: DiffSignWire::PostMinusPre,
        }
    }
}

impl From<&BandMathMode> for SavedBandMathMode {
    fn from(mode: &BandMathMode) -> Self {
        match mode {
            BandMathMode::Scalar { expr, diff_sign } => Self::Scalar {
                expr: BandExprWire::from_expr(expr),
                diff_sign: DiffSignWire::from(*diff_sign),
            },
            BandMathMode::Rgb => Self::Rgb,
        }
    }
}

impl SavedBandMathMode {
    pub(super) fn to_domain(&self) -> Option<BandMathMode> {
        match self {
            Self::Scalar { expr, diff_sign } => expr.to_expr().ok().map(|e| BandMathMode::Scalar {
                expr: e,
                diff_sign: DiffSign::from(*diff_sign),
            }),
            Self::Rgb => Some(BandMathMode::Rgb),
        }
    }
}

/// Persisted v1 style payload for a `BandMath`, `Timeline` BandMath, or
/// `CatalogMosaic` layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SavedBandMathStyle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) recipe_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_tagged_default")]
    pub(super) mode: SavedBandMathMode,
    pub(super) recipe_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) output_unit: Option<String>,
    #[serde(default)]
    pub(super) requires_vertical_metres: bool,
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    pub(super) colormap: Option<ColormapId>,
    pub(super) invert_colormap: bool,
    pub(super) stretch_min: f64,
    pub(super) stretch_max: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) default_scalar_range: Option<(f64, f64)>,
    pub(super) rgb_min: [f64; 3],
    pub(super) rgb_max: [f64; 3],
    pub(super) default_rgb_min: [f64; 3],
    pub(super) default_rgb_max: [f64; 3],
    pub(super) rgb_gamma: f32,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lossy_opt"
    )]
    pub(super) qa_schema: Option<QaMaskSchemaWire>,
    pub(super) qa_mask_enabled: bool,
    pub(super) qa_mask_bits: u32,
}

impl Default for SavedBandMathStyle {
    fn default() -> Self {
        Self {
            recipe_id: Some("ndvi".to_owned()),
            mode: SavedBandMathMode::default(),
            recipe_label: "NDVI".to_owned(),
            output_unit: None,
            requires_vertical_metres: false,
            colormap: Some(ColormapId::RdYlGn),
            invert_colormap: false,
            stretch_min: -0.2,
            stretch_max: 0.9,
            default_scalar_range: Some((-0.2, 0.9)),
            rgb_min: [0.0; 3],
            rgb_max: [0.35; 3],
            default_rgb_min: [0.0; 3],
            default_rgb_max: [0.35; 3],
            rgb_gamma: 1.0,
            qa_schema: Some(QaMaskSchemaWire::from(&QaMaskSchema::sentinel2_scl())),
            qa_mask_enabled: false,
            qa_mask_bits: 0,
        }
    }
}

impl From<&BandMathStyleSpec> for SavedBandMathStyle {
    fn from(spec: &BandMathStyleSpec) -> Self {
        Self {
            recipe_id: spec.recipe_id.clone(),
            mode: SavedBandMathMode::from(&spec.mode),
            recipe_label: spec.recipe_label.clone(),
            output_unit: spec.output_unit.clone(),
            requires_vertical_metres: spec.requires_vertical_metres,
            colormap: Some(spec.colormap),
            invert_colormap: spec.invert_colormap,
            stretch_min: spec.stretch_min,
            stretch_max: spec.stretch_max,
            default_scalar_range: Some(spec.default_scalar_range),
            rgb_min: spec.rgb_min,
            rgb_max: spec.rgb_max,
            default_rgb_min: spec.default_rgb_range.0,
            default_rgb_max: spec.default_rgb_range.1,
            rgb_gamma: spec.rgb_gamma,
            qa_schema: Some(QaMaskSchemaWire::from(&spec.qa_schema)),
            qa_mask_enabled: spec.qa_mask_enabled,
            qa_mask_bits: spec.qa_mask_bits,
        }
    }
}

impl SavedBandMathStyle {
    pub(super) fn sanitize(&mut self) -> bool {
        let Some(mode) = self.mode.to_domain() else {
            return false;
        };
        let defaults = Self::default();
        if !self.stretch_min.is_finite() {
            self.stretch_min = defaults.stretch_min;
        }
        if !self.stretch_max.is_finite() {
            self.stretch_max = defaults.stretch_max;
        }
        self.default_scalar_range = self
            .default_scalar_range
            .filter(|(lo, hi)| lo.is_finite() && hi.is_finite());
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
        self.recipe_id = self
            .recipe_id
            .take()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self.output_unit = self
            .output_unit
            .take()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if self.recipe_label.trim().is_empty() {
            self.recipe_label = self
                .recipe_id
                .as_deref()
                .and_then(find_product_recipe)
                .map(|r| r.short_label)
                .unwrap_or_else(|| match &mode {
                    BandMathMode::Scalar { expr, .. } => expr.format_expr(),
                    BandMathMode::Rgb => "RGB Composite".to_owned(),
                });
        }
        true
    }

    pub(super) fn to_spec(&self) -> BandMathStyleSpec {
        let mode = self.mode.to_domain().unwrap_or_else(|| {
            BandMathMode::scalar(BandExpr::normalized_diff(0, 1), DiffSign::PostMinusPre)
        });
        let colormap = self.colormap.unwrap_or(match &mode {
            BandMathMode::Scalar { .. } => ColormapId::RdYlGn,
            BandMathMode::Rgb => ColormapId::Viridis,
        });
        let default_scalar_range = self
            .default_scalar_range
            .filter(|(lo, hi)| lo.is_finite() && hi.is_finite())
            .unwrap_or((self.stretch_min, self.stretch_max));
        let qa_schema = self
            .qa_schema
            .as_ref()
            .map(QaMaskSchema::from)
            .unwrap_or_else(QaMaskSchema::sentinel2_scl);
        BandMathStyleSpec {
            recipe_id: self.recipe_id.clone(),
            mode,
            recipe_label: self.recipe_label.clone(),
            output_unit: self.output_unit.clone(),
            requires_vertical_metres: self.requires_vertical_metres,
            colormap,
            invert_colormap: self.invert_colormap,
            stretch_min: self.stretch_min,
            stretch_max: self.stretch_max,
            default_scalar_range,
            rgb_min: self.rgb_min,
            rgb_max: self.rgb_max,
            default_rgb_range: (self.default_rgb_min, self.default_rgb_max),
            rgb_gamma: self.rgb_gamma,
            qa_schema,
            qa_mask_enabled: self.qa_mask_enabled,
            qa_mask_bits: self.qa_mask_bits,
        }
    }
}
