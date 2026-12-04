//! Domain model for multi-band analytical Band Math & RGB Composite layers
//! (`BandMathStyle`, `BandMathLayerData`, `BandMathOperand`), backed by
//! `veldmap_core::expr::BandExpr`, `DiffSign`, `QaMaskSchema`, and
//! `ProductRecipe`.

use serde::{Deserialize, Deserializer, Serialize};
use veldmap_core::domain::{
    DEFAULT_QA_DILATION_PX, ProductRecipe, QaMaskSchema, RecipeKind, clamp_qa_dilation_px,
    default_ndvi_recipe, find_product_recipe,
};
use veldmap_core::expr::{CompiledBandExpr, DiffSign};
use veldmap_core::geo::{CullFrustum, FootprintBounds};
use veldmap_core::tile::StreamKey;
use veldmap_storage::wire::{deserialize_lossy_opt, deserialize_lossy_tagged_default};

use crate::band_math::{BandMathMode, clamp_rgb_gamma, colormap_id_from_name};
use crate::colormap::ColormapId;
use crate::render::{DrawBandMathMode, DrawQaMaskConfig, ScratchDemand};

use super::asset::{RasterAsset, resolve_vertical_to_metres};
use super::dem_mosaic::DemMosaicLayerData;
use super::manager::BandMathEdit;
use super::style::{ensure_non_degenerate_max, normalize_stretch_range};

/// Return the nodata value to discard in GPU QA mask rasterization
/// (`band_math_mask.wgsl`).
///
/// Any TIFF/STAC declared nodata value that is actively masked by `schema` +
/// `mask_bits` (notably Sentinel-2 `SCL` class `0` = ESA "No Data" and Landsat
/// C2 `QA_PIXEL` Fill bit `1`) is **not** discarded so the fragment writes
/// `1u` (masked) rather than falling through to `0u` (clear/uncovered).
pub(super) fn qa_gpu_nodata_value(
    asset: &RasterAsset,
    schema: &QaMaskSchema,
    mask_bits: u32,
) -> Option<u32> {
    asset
        .categorical_nodata_value()
        .filter(|&nd| !schema.covers_nodata(nd, mask_bits))
}

/// Complementary CPU evaluation helper: when a QA asset declares a value as
/// TIFF/STAC nodata that is actively masked by `schema` + `mask_bits`, return
/// it so CPU readouts/analytics recover that value from `BandSample::Nodata`
/// as masked (matching GPU masking pixel-for-pixel).
pub(super) fn qa_cpu_maskable_nodata_value(
    asset: &RasterAsset,
    schema: &QaMaskSchema,
    mask_bits: u32,
) -> Option<u32> {
    asset
        .categorical_nodata_value()
        .filter(|&nd| schema.covers_nodata(nd, mask_bits))
}

fn deserialize_band_math_colormap<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<ColormapId, D::Error> {
    Ok(deserialize_lossy_opt(deserializer)?.unwrap_or(ColormapId::RdYlGn))
}

fn deserialize_default_scalar_range<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<(f64, f64), D::Error> {
    Ok(Option::<(f64, f64)>::deserialize(deserializer)?.unwrap_or((f64::NAN, f64::NAN)))
}

fn default_qa_dilation_px() -> u8 {
    DEFAULT_QA_DILATION_PX
}

fn deserialize_qa_schema<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<QaMaskSchema, D::Error> {
    Ok(deserialize_lossy_opt::<D, QaMaskSchema>(deserializer)?
        .unwrap_or_else(QaMaskSchema::sentinel2_scl))
}

/// Canonical persisted style descriptor for [`BandMathStyle`] (analogous to
/// [`super::LayerStyleSpec`]), round-tripping arbitrary
/// [`veldmap_core::expr::BandExpr`], [`DiffSign`], [`QaMaskSchema`], stretch
/// ranges, colormaps, and gamma directly in `v1` `WorkspaceSnapshot`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct BandMathStyleSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recipe_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_tagged_default")]
    pub(crate) mode: BandMathMode,
    pub(crate) recipe_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) output_unit: Option<String>,
    #[serde(default)]
    pub(crate) requires_vertical_metres: bool,
    #[serde(deserialize_with = "deserialize_band_math_colormap")]
    pub(crate) colormap: ColormapId,
    pub(crate) invert_colormap: bool,
    pub(crate) stretch_min: f64,
    pub(crate) stretch_max: f64,
    #[serde(deserialize_with = "deserialize_default_scalar_range")]
    pub(crate) default_scalar_range: (f64, f64),
    pub(crate) rgb_min: [f64; 3],
    pub(crate) rgb_max: [f64; 3],
    pub(crate) default_rgb_range: ([f64; 3], [f64; 3]),
    pub(crate) rgb_gamma: f32,
    #[serde(
        default = "QaMaskSchema::sentinel2_scl",
        deserialize_with = "deserialize_qa_schema"
    )]
    pub(crate) qa_schema: QaMaskSchema,
    pub(crate) qa_mask_enabled: bool,
    pub(crate) qa_mask_bits: u32,
    #[serde(default = "default_qa_dilation_px")]
    pub(crate) qa_dilation_px: u8,
}

impl Default for BandMathStyleSpec {
    fn default() -> Self {
        Self {
            recipe_id: Some("ndvi".to_owned()),
            mode: BandMathMode::default(),
            recipe_label: "NDVI".to_owned(),
            output_unit: None,
            requires_vertical_metres: false,
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
            stretch_min: -0.2,
            stretch_max: 0.9,
            default_scalar_range: (-0.2, 0.9),
            rgb_min: [0.0; 3],
            rgb_max: [0.35; 3],
            default_rgb_range: ([0.0; 3], [0.35; 3]),
            rgb_gamma: 1.0,
            qa_schema: QaMaskSchema::sentinel2_scl(),
            qa_mask_enabled: false,
            qa_mask_bits: 0,
            qa_dilation_px: DEFAULT_QA_DILATION_PX,
        }
    }
}

fn resolve_band_math_output_units_str(
    output_unit: Option<&str>,
    requires_vertical_metres: bool,
    preserves_band_units: bool,
    ref_band_units: Option<&str>,
) -> Option<String> {
    if let Some(u) = output_unit {
        return Some(u.to_owned());
    }
    if requires_vertical_metres {
        return Some("m".to_owned());
    }
    preserves_band_units
        .then(|| ref_band_units.map(str::to_owned))
        .flatten()
}

impl BandMathStyleSpec {
    /// Normalize non-finite numeric fields, trim string fields, and populate
    /// missing `recipe_label` from the recipe registry or formula.
    pub(crate) fn sanitize(&mut self) {
        let defaults = Self::default();
        if !self.stretch_min.is_finite() {
            self.stretch_min = defaults.stretch_min;
        }
        if !self.stretch_max.is_finite() {
            self.stretch_max = defaults.stretch_max;
        }
        if !self.default_scalar_range.0.is_finite() || !self.default_scalar_range.1.is_finite() {
            self.default_scalar_range = (self.stretch_min, self.stretch_max);
        }
        for i in 0..3 {
            if !self.rgb_min[i].is_finite() {
                self.rgb_min[i] = defaults.rgb_min[i];
            }
            if !self.rgb_max[i].is_finite() {
                self.rgb_max[i] = defaults.rgb_max[i];
            }
            if !self.default_rgb_range.0[i].is_finite() {
                self.default_rgb_range.0[i] = defaults.default_rgb_range.0[i];
            }
            if !self.default_rgb_range.1[i].is_finite() {
                self.default_rgb_range.1[i] = defaults.default_rgb_range.1[i];
            }
        }
        self.rgb_gamma = clamp_rgb_gamma(self.rgb_gamma);
        self.qa_dilation_px = clamp_qa_dilation_px(self.qa_dilation_px);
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
                .unwrap_or_else(|| match &self.mode {
                    BandMathMode::Scalar { expr, .. } => expr.format_expr(),
                    BandMathMode::Rgb => "RGB Composite".to_owned(),
                });
        }
    }

    /// Resolve the canonical output physical unit string from an optional
    /// reference band's native unit (matching [`BandMathStyle::resolve_output_units_str`]).
    pub(super) fn resolve_output_units_str(&self, ref_band_units: Option<&str>) -> Option<String> {
        resolve_band_math_output_units_str(
            self.output_unit.as_deref(),
            self.requires_vertical_metres,
            self.mode.preserves_band_units(),
            ref_band_units,
        )
    }
}

/// Resolve the default temporal-difference colormap and stretch range from a
/// [`ProductRecipe`] ID (honoring `ProductRecipe::diff_range` and
/// `ProductRecipe::diff_colormap` so e.g. `nbr` uses `(-0.5, 0.8)` and `ndre`
/// uses `(-0.4, 0.4)` instead of a hardcoded `(-0.5, 0.5)` fallback).
pub(in crate::layers) fn default_diff_style_for_recipe(
    recipe_id: Option<&str>,
) -> super::timeline::TimelineDiffStyle {
    let recipe = recipe_id.and_then(find_product_recipe);
    let (stretch_min, stretch_max) = recipe
        .as_ref()
        .and_then(ProductRecipe::diff_range)
        .map(|(lo, hi)| (f64::from(lo), f64::from(hi)))
        .unwrap_or((-0.5, 0.5));
    let colormap = recipe
        .as_ref()
        .and_then(ProductRecipe::diff_colormap)
        .map(colormap_id_from_name)
        .unwrap_or(ColormapId::RdBu);
    super::timeline::TimelineDiffStyle {
        colormap,
        invert_colormap: false,
        stretch_min,
        stretch_max,
    }
}

/// Live GPU styling, stretch, colormap, [`veldmap_core::expr::BandExpr`], and [`QaMaskSchema`]
/// configuration for a [`BandMathLayerData`] / `Timeline` / `CatalogTemporalMosaic`
/// layer.
#[derive(Clone, Debug)]
pub(super) struct BandMathStyle {
    recipe_id: Option<String>,
    mode: BandMathMode,
    compiled_expr: Option<CompiledBandExpr>,
    recipe_label: String,
    output_unit: Option<String>,
    requires_vertical_metres: bool,
    colormap: ColormapId,
    invert_colormap: bool,
    stretch_min: f64,
    stretch_max: f64,
    default_scalar_range: (f64, f64),
    rgb_min: [f64; 3],
    rgb_max: [f64; 3],
    default_rgb_range: ([f64; 3], [f64; 3]),
    rgb_gamma: f32,
    qa_schema: QaMaskSchema,
    qa_mask_enabled: bool,
    qa_mask_bits: u32,
    qa_dilation_px: u8,
    style_rev: u64,
}

impl BandMathStyle {
    /// Construct from a built-in or user [`ProductRecipe`] plus optional sensor
    /// [`QaMaskSchema`].
    pub(super) fn from_recipe(
        recipe: &ProductRecipe,
        qa_schema: Option<QaMaskSchema>,
        has_qa: bool,
    ) -> Self {
        let schema = qa_schema.unwrap_or_else(QaMaskSchema::sentinel2_scl);
        let default_bits = recipe.default_qa_mask_bits(&schema);
        match &recipe.kind {
            RecipeKind::Scalar {
                expr,
                diff_sign,
                default_range,
                default_colormap,
                output_unit,
                requires_vertical_metres,
                ..
            } => {
                let mode = BandMathMode::scalar(expr.clone(), *diff_sign);
                let compiled_expr = mode.compile_scalar();
                let lo = f64::from(default_range.0);
                let hi = f64::from(default_range.1);
                Self {
                    recipe_id: Some(recipe.id.clone()),
                    mode,
                    compiled_expr,
                    recipe_label: recipe.short_label.clone(),
                    output_unit: output_unit.clone(),
                    requires_vertical_metres: *requires_vertical_metres,
                    colormap: colormap_id_from_name(default_colormap),
                    invert_colormap: false,
                    stretch_min: lo,
                    stretch_max: hi,
                    default_scalar_range: (lo, hi),
                    rgb_min: [0.0; 3],
                    rgb_max: [1.0; 3],
                    default_rgb_range: ([0.0; 3], [1.0; 3]),
                    rgb_gamma: 1.0,
                    qa_schema: schema,
                    qa_mask_enabled: has_qa && recipe.use_qa_mask,
                    qa_mask_bits: default_bits,
                    qa_dilation_px: DEFAULT_QA_DILATION_PX,
                    style_rev: 1,
                }
            }
            RecipeKind::Rgb {
                default_range,
                default_gamma,
            } => {
                let lo = [f64::from(default_range.0); 3];
                let hi = [f64::from(default_range.1); 3];
                Self {
                    recipe_id: Some(recipe.id.clone()),
                    mode: BandMathMode::Rgb,
                    compiled_expr: None,
                    recipe_label: recipe.short_label.clone(),
                    output_unit: None,
                    requires_vertical_metres: false,
                    colormap: ColormapId::Viridis,
                    invert_colormap: false,
                    stretch_min: 0.0,
                    stretch_max: 0.35,
                    default_scalar_range: (0.0, 0.35),
                    rgb_min: lo,
                    rgb_max: hi,
                    default_rgb_range: (lo, hi),
                    rgb_gamma: clamp_rgb_gamma(*default_gamma),
                    qa_schema: schema,
                    qa_mask_enabled: has_qa && recipe.use_qa_mask,
                    qa_mask_bits: default_bits,
                    qa_dilation_px: DEFAULT_QA_DILATION_PX,
                    style_rev: 1,
                }
            }
        }
    }

    /// Construct from a built-in recipe ID (falling back to `"ndvi"` if unknown).
    pub(super) fn from_recipe_id(
        recipe_id: &str,
        qa_schema: Option<QaMaskSchema>,
        has_qa: bool,
    ) -> Self {
        let recipe = find_product_recipe(recipe_id).unwrap_or_else(default_ndvi_recipe);
        Self::from_recipe(&recipe, qa_schema, has_qa)
    }

    /// Construct a custom band-math style (either custom [`veldmap_core::expr::BandExpr`] or RGB).
    pub(super) fn for_custom(
        mode: BandMathMode,
        recipe_label: impl Into<String>,
        qa_schema: Option<QaMaskSchema>,
        has_qa: bool,
        rgb_max_hint: Option<f64>,
    ) -> Self {
        let schema = qa_schema.unwrap_or_else(QaMaskSchema::sentinel2_scl);
        let default_bits = schema.default_masked_bits();
        let compiled_expr = mode.compile_scalar();
        let (default_scalar_range, colormap) = match &mode {
            BandMathMode::Scalar { expr, .. } => {
                if expr.preserves_band_units() {
                    ((-0.5, 0.5), ColormapId::RdBu)
                } else {
                    ((-1.0, 1.0), ColormapId::RdYlGn)
                }
            }
            BandMathMode::Rgb => ((0.0, 0.35), ColormapId::Viridis),
        };
        let hi_rgb = rgb_max_hint
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.35);
        let rgb_min = [0.0; 3];
        let rgb_max = [hi_rgb; 3];
        Self {
            recipe_id: None,
            mode,
            compiled_expr,
            recipe_label: recipe_label.into(),
            output_unit: None,
            requires_vertical_metres: false,
            colormap,
            invert_colormap: false,
            stretch_min: default_scalar_range.0,
            stretch_max: default_scalar_range.1,
            default_scalar_range,
            rgb_min,
            rgb_max,
            default_rgb_range: (rgb_min, rgb_max),
            rgb_gamma: 1.0,
            qa_schema: schema,
            qa_mask_enabled: has_qa,
            qa_mask_bits: default_bits,
            qa_dilation_px: DEFAULT_QA_DILATION_PX,
            style_rev: 1,
        }
    }

    /// Reconstruct a live [`BandMathStyle`] from a saved [`BandMathStyleSpec`],
    /// sanitizing non-finite or inverted ranges while preserving valid values.
    pub(super) fn from_spec(spec: &BandMathStyleSpec, has_qa: bool) -> Self {
        let mut style = if let Some(rid) = spec.recipe_id.as_deref()
            && let Some(recipe) = find_product_recipe(rid)
        {
            Self::from_recipe(&recipe, Some(spec.qa_schema.clone()), has_qa)
        } else {
            Self::for_custom(
                spec.mode.clone(),
                spec.recipe_label.clone(),
                Some(spec.qa_schema.clone()),
                has_qa,
                None,
            )
        };
        style.recipe_id = spec.recipe_id.clone();
        style.mode = spec.mode.clone();
        style.compiled_expr = style.mode.compile_scalar();
        if !spec.recipe_label.trim().is_empty() {
            style.recipe_label = spec.recipe_label.trim().to_owned();
        }
        style.output_unit = spec.output_unit.clone();
        style.requires_vertical_metres = spec.requires_vertical_metres;
        style.colormap = spec.colormap;
        style.invert_colormap = spec.invert_colormap;
        if spec.default_scalar_range.0.is_finite()
            && spec.default_scalar_range.1.is_finite()
            && spec.default_scalar_range.1 > spec.default_scalar_range.0
        {
            style.default_scalar_range = spec.default_scalar_range;
        }
        if spec.stretch_min.is_finite()
            && spec.stretch_max.is_finite()
            && spec.stretch_max > spec.stretch_min
        {
            style.stretch_min = spec.stretch_min;
            style.stretch_max = spec.stretch_max;
        }
        if spec.rgb_min.iter().all(|v| v.is_finite())
            && spec.rgb_max.iter().all(|v| v.is_finite())
            && (0..3).all(|i| spec.rgb_max[i] > spec.rgb_min[i])
        {
            style.rgb_min = spec.rgb_min;
            style.rgb_max = spec.rgb_max;
        }
        if spec.default_rgb_range.0.iter().all(|v| v.is_finite())
            && spec.default_rgb_range.1.iter().all(|v| v.is_finite())
            && (0..3).all(|i| spec.default_rgb_range.1[i] > spec.default_rgb_range.0[i])
        {
            style.default_rgb_range = spec.default_rgb_range;
        }
        if spec.rgb_gamma.is_finite() && spec.rgb_gamma > 0.0 {
            style.rgb_gamma = clamp_rgb_gamma(spec.rgb_gamma);
        }
        style.qa_schema = spec.qa_schema.clone();
        style.qa_mask_enabled = has_qa && spec.qa_mask_enabled;
        style.qa_mask_bits = spec.qa_mask_bits;
        style.qa_dilation_px = clamp_qa_dilation_px(spec.qa_dilation_px);
        style
    }

    pub(super) fn to_spec(&self) -> BandMathStyleSpec {
        BandMathStyleSpec {
            recipe_id: self.recipe_id.clone(),
            mode: self.mode.clone(),
            recipe_label: self.recipe_label.clone(),
            output_unit: self.output_unit.clone(),
            requires_vertical_metres: self.requires_vertical_metres,
            colormap: self.colormap,
            invert_colormap: self.invert_colormap,
            stretch_min: self.stretch_min,
            stretch_max: self.stretch_max,
            default_scalar_range: self.default_scalar_range,
            rgb_min: self.rgb_min,
            rgb_max: self.rgb_max,
            default_rgb_range: self.default_rgb_range,
            rgb_gamma: self.rgb_gamma,
            qa_schema: self.qa_schema.clone(),
            qa_mask_enabled: self.qa_mask_enabled,
            qa_mask_bits: self.qa_mask_bits,
            qa_dilation_px: self.qa_dilation_px,
        }
    }

    pub(super) fn recipe_id(&self) -> Option<&str> {
        self.recipe_id.as_deref()
    }

    pub(super) fn required_bands(&self) -> usize {
        self.mode.required_bands()
    }

    pub(super) const fn is_scalar(&self) -> bool {
        self.mode.is_scalar()
    }

    pub(super) fn is_diffable(&self) -> bool {
        self.mode.is_diffable()
    }

    pub(super) const fn diff_sign(&self) -> DiffSign {
        self.mode.diff_sign()
    }

    pub(super) const fn compiled_expr(&self) -> Option<CompiledBandExpr> {
        self.compiled_expr
    }

    pub(super) fn draw_mode(&self) -> DrawBandMathMode {
        match (&self.mode, self.compiled_expr) {
            (BandMathMode::Scalar { .. }, Some(c)) => DrawBandMathMode::scalar(c),
            (BandMathMode::Scalar { .. }, None) => {
                DrawBandMathMode::from_band_math_mode(&self.mode)
            }
            (BandMathMode::Rgb, _) => DrawBandMathMode::Rgb,
        }
    }

    pub(super) fn draw_qa_mask(&self) -> DrawQaMaskConfig {
        DrawQaMaskConfig {
            enabled: self.qa_mask_enabled,
            gpu_mode: self.qa_schema.gpu_mode(),
            mask_bits: self.qa_mask_bits,
            dilate_mask_bits: self.qa_schema.dilatable_mask_bits(self.qa_mask_bits),
            dilate_radius_px: self.qa_dilation_px,
        }
    }

    pub(super) fn recipe_label(&self) -> &str {
        &self.recipe_label
    }

    pub(super) fn output_unit(&self) -> Option<&str> {
        self.output_unit.as_deref()
    }

    pub(super) fn preserves_band_units(&self) -> bool {
        self.mode.preserves_band_units()
    }

    /// Resolve the canonical output physical unit string from an optional
    /// reference band's native unit (`output_unit` override → `"m"` when
    /// `requires_vertical_metres` → reference band unit when unit-preserving).
    pub(super) fn resolve_output_units_str(&self, ref_band_units: Option<&str>) -> Option<String> {
        resolve_band_math_output_units_str(
            self.output_unit(),
            self.requires_vertical_metres,
            self.preserves_band_units(),
            ref_band_units,
        )
    }

    /// Resolve the canonical output physical unit string given the finest-GSD
    /// reference [`RasterAsset`].
    pub(super) fn resolve_output_units(&self, ref_asset: Option<&RasterAsset>) -> Option<String> {
        let ref_units = ref_asset.and_then(RasterAsset::band_units);
        self.resolve_output_units_str(ref_units.as_deref())
    }

    pub(super) fn formula_display(&self) -> String {
        self.mode.formula_display()
    }

    pub(super) const fn requires_vertical_metres(&self) -> bool {
        self.requires_vertical_metres
    }

    pub(super) const fn colormap(&self) -> ColormapId {
        self.colormap
    }

    pub(super) const fn invert_colormap(&self) -> bool {
        self.invert_colormap
    }

    pub(super) const fn stretch_min(&self) -> f64 {
        self.stretch_min
    }

    pub(super) const fn stretch_max(&self) -> f64 {
        self.stretch_max
    }

    pub(super) const fn rgb_min(&self) -> [f64; 3] {
        self.rgb_min
    }

    pub(super) const fn rgb_max(&self) -> [f64; 3] {
        self.rgb_max
    }

    pub(super) const fn rgb_gamma(&self) -> f32 {
        self.rgb_gamma
    }

    pub(super) fn qa_schema(&self) -> &QaMaskSchema {
        &self.qa_schema
    }

    pub(super) const fn qa_mask_enabled(&self) -> bool {
        self.qa_mask_enabled
    }

    pub(super) const fn qa_mask_bits(&self) -> u32 {
        self.qa_mask_bits
    }

    pub(super) fn default_qa_mask_bits(&self) -> u32 {
        match self.recipe_id.as_deref() {
            Some(rid) => self.qa_schema.default_masked_bits_for_recipe(rid),
            None => self.qa_schema.default_masked_bits(),
        }
    }

    pub(super) const fn qa_dilation_px(&self) -> u8 {
        self.qa_dilation_px
    }

    pub(super) const fn style_rev(&self) -> u64 {
        self.style_rev
    }

    pub(super) fn apply_edit(&mut self, edit: BandMathEdit) -> bool {
        match edit {
            BandMathEdit::SetStretchRange { min, max } => self.set_stretch_range(min, max),
            BandMathEdit::SetColormap { colormap, invert } => self.set_colormap(colormap, invert),
            BandMathEdit::SetRgbStretch { min, max, gamma } => {
                self.set_rgb_stretch(min, max, gamma)
            }
            BandMathEdit::ResetStretch => self.reset_stretch(),
            BandMathEdit::SetQaMaskEnabled(enabled) => self.set_qa_mask_enabled(enabled),
            BandMathEdit::SetQaMaskBits(bits) => self.set_qa_mask_bits(bits),
            BandMathEdit::SetQaDilationPx(px) => self.set_qa_dilation_px(px),
        }
    }

    fn bump_rev(&mut self) {
        self.style_rev = self.style_rev.wrapping_add(1);
    }

    pub(super) fn set_stretch_range(&mut self, min: f64, max: f64) -> bool {
        let Some((lo, hi)) = normalize_stretch_range(self.stretch_min, self.stretch_max, min, max)
        else {
            return false;
        };
        self.stretch_min = lo;
        self.stretch_max = hi;
        true
    }

    pub(super) fn set_rgb_stretch(&mut self, min: [f64; 3], max: [f64; 3], gamma: f32) -> bool {
        if !min.iter().all(|v| v.is_finite())
            || !max.iter().all(|v| v.is_finite())
            || !gamma.is_finite()
        {
            return false;
        }
        let gamma = clamp_rgb_gamma(gamma);
        let mut next_max = max;
        for i in 0..3 {
            next_max[i] = ensure_non_degenerate_max(min[i], next_max[i]);
        }
        if self.rgb_min == min
            && self.rgb_max == next_max
            && (self.rgb_gamma - gamma).abs() <= f32::EPSILON
        {
            return false;
        }
        self.rgb_min = min;
        self.rgb_max = next_max;
        self.rgb_gamma = gamma;
        true
    }

    pub(super) fn set_colormap(&mut self, colormap: ColormapId, invert: bool) -> bool {
        if self.colormap == colormap && self.invert_colormap == invert {
            return false;
        }
        self.colormap = colormap;
        self.invert_colormap = invert;
        true
    }

    pub(super) fn set_qa_mask_enabled(&mut self, enabled: bool) -> bool {
        if self.qa_mask_enabled == enabled {
            return false;
        }
        self.qa_mask_enabled = enabled;
        self.bump_rev();
        true
    }

    pub(super) fn set_qa_mask_bits(&mut self, bits: u32) -> bool {
        if self.qa_mask_bits == bits {
            return false;
        }
        self.qa_mask_bits = bits;
        self.bump_rev();
        true
    }

    pub(super) fn set_qa_dilation_px(&mut self, px: u8) -> bool {
        let clamped = clamp_qa_dilation_px(px);
        if self.qa_dilation_px == clamped {
            return false;
        }
        self.qa_dilation_px = clamped;
        self.bump_rev();
        true
    }

    pub(super) fn set_unit_overrides(
        &mut self,
        requires_vertical_metres: bool,
        output_unit: Option<String>,
    ) {
        if requires_vertical_metres {
            self.requires_vertical_metres = true;
        }
        if output_unit.is_some() {
            self.output_unit = output_unit;
        }
    }

    pub(super) fn set_default_rgb_range(&mut self, min: [f64; 3], max: [f64; 3]) {
        if min.iter().all(|v| v.is_finite())
            && max.iter().all(|v| v.is_finite())
            && (0..3).all(|i| max[i] > min[i])
        {
            self.rgb_min = min;
            self.rgb_max = max;
            self.default_rgb_range = (min, max);
        }
    }

    pub(super) fn reset_stretch(&mut self) -> bool {
        if self.mode.is_scalar() {
            let (lo, hi) = self.default_scalar_range;
            self.set_stretch_range(lo, hi)
        } else {
            let (lo, hi) = self.default_rgb_range;
            self.set_rgb_stretch(lo, hi, 1.0)
        }
    }
}

/// One float input operand in a [`BandMathLayerData`] layer: either a concrete
/// local/remote [`RasterAsset`] or a live virtual [`DemMosaicLayerData`]
/// (unlocking Forestry `CHM = Local DSM - Global COP-DEM`).
pub(super) enum BandMathOperand {
    Asset(Box<RasterAsset>),
    DemMosaic(Box<DemMosaicLayerData>),
}

/// One input slot of [`BandMathLayerData`] paired with its optional
/// vertical-unit-to-metres normalization multiplier (`1.0` when not normalizing).
pub(super) struct BandMathBand {
    pub(super) operand: BandMathOperand,
    pub(super) value_scale: f64,
    pub(super) vertical_unit_label: Option<String>,
}

impl BandMathBand {
    pub(super) fn from_asset(asset: RasterAsset, normalize_vertical_metres: bool) -> Self {
        let desc = asset.description();
        let band = asset.meta().spec.band;
        let vertical_unit_label = desc.vertical_unit_for_band(band).map(str::to_owned);
        let value_scale = if normalize_vertical_metres {
            resolve_vertical_to_metres(desc, band)
        } else {
            1.0
        };
        Self {
            operand: BandMathOperand::Asset(Box::new(asset)),
            value_scale,
            vertical_unit_label,
        }
    }

    pub(super) fn from_dem_mosaic(dem: DemMosaicLayerData) -> Self {
        Self {
            operand: BandMathOperand::DemMosaic(Box::new(dem)),
            value_scale: 1.0,
            vertical_unit_label: Some("m".to_owned()),
        }
    }

    pub(super) fn as_asset(&self) -> Option<&RasterAsset> {
        match &self.operand {
            BandMathOperand::Asset(a) => Some(a),
            BandMathOperand::DemMosaic(_) => None,
        }
    }

    #[cfg(test)]
    pub(super) fn as_asset_mut(&mut self) -> Option<&mut RasterAsset> {
        match &mut self.operand {
            BandMathOperand::Asset(a) => Some(a),
            BandMathOperand::DemMosaic(_) => None,
        }
    }

    pub(super) fn as_dem_mosaic(&self) -> Option<&DemMosaicLayerData> {
        match &self.operand {
            BandMathOperand::DemMosaic(d) => Some(d),
            BandMathOperand::Asset(_) => None,
        }
    }

    pub(super) fn as_dem_mosaic_mut(&mut self) -> Option<&mut DemMosaicLayerData> {
        match &mut self.operand {
            BandMathOperand::DemMosaic(d) => Some(d),
            BandMathOperand::Asset(_) => None,
        }
    }

    pub(super) fn label(&self) -> String {
        match &self.operand {
            BandMathOperand::Asset(a) => a.label().to_owned(),
            BandMathOperand::DemMosaic(d) => d.preset().default_title().to_owned(),
        }
    }

    pub(super) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        match &self.operand {
            BandMathOperand::Asset(a) => a.geo().source_pixel_size_m(),
            BandMathOperand::DemMosaic(d) => d.source_pixel_size_m().or(Some((30.0, 30.0))),
        }
    }
}

/// Compute a unit-mismatch or unknown-vertical-unit warning when combining
/// vertical elevation operands (e.g. `CHM = Local DSM - COP-DEM`).
pub(super) fn compute_vertical_unit_warning(
    bands: &[BandMathBand],
    requires_vertical_metres: bool,
) -> Option<String> {
    if !requires_vertical_metres || bands.len() < 2 {
        return None;
    }
    let mut missing = Vec::new();
    let mut distinct_units: Vec<&str> = Vec::new();
    for (idx, b) in bands.iter().enumerate() {
        match b.vertical_unit_label.as_deref() {
            Some(u) => {
                if !distinct_units.iter().any(|d| d.eq_ignore_ascii_case(u)) {
                    distinct_units.push(u);
                }
            }
            None => missing.push(format!("b{idx}")),
        }
    }
    if !missing.is_empty() {
        return Some(format!(
            "Vertical unit metadata missing on {}; assuming metres",
            missing.join(", ")
        ));
    }
    if distinct_units.len() > 1 {
        return Some(format!(
            "Mixed vertical units ({}) normalized to metres",
            distinct_units.join(" vs ")
        ));
    }
    None
}

fn asset_pixel_area_m2(asset: &RasterAsset) -> Option<f64> {
    let (px_x, px_y) = asset.geo().source_pixel_size_m()?;
    let area = px_x * px_y;
    (area.is_finite() && area > 0.0).then_some(area)
}

/// Choose the index of the finest-GSD concrete [`RasterAsset`] band (`min` of
/// horizontal pixel area `dx * dy` in `m²`, matching `layers::eval`), falling
/// back to the first concrete asset band.
pub(super) fn finest_gsd_band_index(bands: &[BandMathBand]) -> usize {
    let mut best_idx = bands
        .iter()
        .position(|b| b.as_asset().is_some())
        .unwrap_or(0);
    let mut best_area = f64::INFINITY;
    for (idx, b) in bands.iter().enumerate() {
        if let Some(asset) = b.as_asset()
            && let Some(area) = asset_pixel_area_m2(asset)
            && area < best_area
        {
            best_area = area;
            best_idx = idx;
        }
    }
    best_idx
}

/// Choose the finest-GSD index (`min` pixel area `dx * dy` in `m²`) among a
/// slice of concrete [`RasterAsset`]s.
pub(super) fn finest_gsd_asset_index(assets: &[RasterAsset]) -> usize {
    let mut best_idx = 0usize;
    let mut best_area = f64::INFINITY;
    for (idx, asset) in assets.iter().enumerate() {
        if let Some(area) = asset_pixel_area_m2(asset)
            && area < best_area
        {
            best_area = area;
            best_idx = idx;
        }
    }
    best_idx
}

/// Multi-asset data owned by [`super::layer::LayerKind::BandMath`].
pub(super) struct BandMathLayerData {
    /// Active float band operands (`1..=4` for scalar [`veldmap_core::expr::BandExpr`], `3` for RGB).
    pub(super) bands: Vec<BandMathBand>,
    /// Optional nearest-neighbor `R8Uint`/`R16Uint` QA mask (`SCL` / `QA_PIXEL`).
    pub(super) qa: Option<RasterAsset>,
    pub(super) style: BandMathStyle,
    /// Optional vertical-unit normalization notice (e.g. `ft` DSM vs `m` COP-DEM).
    pub(super) unit_warning: Option<String>,
}

impl BandMathLayerData {
    pub(super) fn new(
        bands: Vec<BandMathBand>,
        qa: Option<RasterAsset>,
        style: BandMathStyle,
    ) -> Self {
        let unit_warning = compute_vertical_unit_warning(&bands, style.requires_vertical_metres());
        Self {
            bands,
            qa,
            style,
            unit_warning,
        }
    }

    #[cfg(test)]
    pub(super) fn from_assets(
        assets: Vec<RasterAsset>,
        qa: Option<RasterAsset>,
        style: BandMathStyle,
    ) -> Self {
        let norm = style.requires_vertical_metres();
        let bands = assets
            .into_iter()
            .map(|a| BandMathBand::from_asset(a, norm))
            .collect();
        Self::new(bands, qa, style)
    }

    pub(super) fn canonical_band_idx(&self) -> usize {
        finest_gsd_band_index(&self.bands)
    }

    /// Return the finest-GSD concrete [`RasterAsset`], or `None` if all
    /// operands are virtual mosaics.
    pub(super) fn reference_asset(&self) -> Option<&RasterAsset> {
        let idx = self.canonical_band_idx();
        self.bands
            .get(idx)
            .and_then(BandMathBand::as_asset)
            .or_else(|| self.bands.iter().find_map(BandMathBand::as_asset))
    }

    pub(super) fn footprint(&self) -> Option<FootprintBounds> {
        self.reference_asset()?.geo().footprint()
    }

    pub(super) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        self.reference_asset()?.geo().source_pixel_size_m()
    }

    pub(super) fn output_units(&self) -> Option<String> {
        self.style.resolve_output_units(self.reference_asset())
    }

    pub(super) fn has_dem_mosaic_operand(&self) -> bool {
        self.bands.iter().any(|b| b.as_dem_mosaic().is_some())
    }

    pub(super) fn assets(&self) -> Vec<&RasterAsset> {
        let mut out = Vec::with_capacity(self.bands.len() + usize::from(self.qa.is_some()));
        for b in &self.bands {
            match &b.operand {
                BandMathOperand::Asset(a) => out.push(a.as_ref()),
                BandMathOperand::DemMosaic(d) => out.extend(d.visible_open_assets()),
            }
        }
        if let Some(qa) = &self.qa {
            out.push(qa);
        }
        out
    }

    pub(super) fn all_assets_mut(&mut self) -> Vec<&mut RasterAsset> {
        let mut out = Vec::with_capacity(self.bands.len() + usize::from(self.qa.is_some()));
        for b in &mut self.bands {
            match &mut b.operand {
                BandMathOperand::Asset(a) => out.push(a.as_mut()),
                BandMathOperand::DemMosaic(d) => out.extend(d.all_open_assets_mut()),
            }
        }
        if let Some(qa) = &mut self.qa {
            out.push(qa);
        }
        out
    }

    pub(super) fn active_stream_count(&self) -> usize {
        self.bands.len() + usize::from(self.qa.is_some() && self.style.qa_mask_enabled())
    }

    pub(super) fn scratch_requirements(&self) -> ScratchDemand {
        ScratchDemand::band_math(
            self.style.required_bands().min(self.bands.len()),
            self.qa.is_some() && self.style.qa_mask_enabled(),
            false,
        )
    }

    pub(super) fn intersects_frustum(&mut self, frustum: &CullFrustum) -> bool {
        self.bands.iter_mut().any(|b| match &mut b.operand {
            BandMathOperand::Asset(a) => a.geo_mut().intersects_frustum(frustum),
            BandMathOperand::DemMosaic(_) => true,
        }) || (self.style.qa_mask_enabled()
            && self
                .qa
                .as_mut()
                .is_some_and(|s| s.geo_mut().intersects_frustum(frustum)))
    }

    pub(super) fn clear_wanted(&mut self) {
        for b in &mut self.bands {
            match &mut b.operand {
                BandMathOperand::Asset(a) => a.clear_wanted(),
                BandMathOperand::DemMosaic(d) => d.clear_wanted(),
            }
        }
        if let Some(qa) = &mut self.qa {
            qa.clear_wanted();
        }
    }

    pub(super) fn disable_qa_wanted(&mut self) -> Option<StreamKey> {
        let qa = self.qa.as_mut()?;
        qa.clear_wanted();
        Some(qa.meta().stream_key())
    }
}

/// Summary of one constituent input band in a `BandMath` layer, projected into
/// [`BandMathSummary`] for the Layer Card UI.
#[derive(Clone, Debug)]
pub(crate) struct BandMathInputSummary {
    pub(crate) slot_name: String,
    pub(crate) label: String,
    pub(crate) source_pixel_size_m: Option<(f64, f64)>,
}

/// Read-only UI summary of a `BandMath` layer projected into
/// [`super::LayerSummary`].
#[derive(Clone, Debug)]
pub(crate) struct BandMathSummary {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) is_scalar: bool,
    pub(crate) formula_display: String,
    pub(crate) diff_sign: DiffSign,
    pub(crate) recipe_label: String,
    pub(crate) colormap: ColormapId,
    pub(crate) invert_colormap: bool,
    pub(crate) stretch_min: f64,
    pub(crate) stretch_max: f64,
    pub(crate) rgb_min: [f64; 3],
    pub(crate) rgb_max: [f64; 3],
    pub(crate) rgb_gamma: f32,
    pub(crate) has_qa: bool,
    pub(crate) qa_schema: QaMaskSchema,
    pub(crate) qa_mask_enabled: bool,
    pub(crate) qa_mask_bits: u32,
    pub(crate) qa_default_mask_bits: u32,
    /// `true` on `CatalogTemporalMosaic` when the user explicitly overrode the
    /// Snow/Ice QA toggle so the `"Default"` reset button stays visible even
    /// after switching onto a lens whose default bits match the current mask.
    pub(crate) qa_snow_user_overridden: bool,
    pub(crate) qa_dilation_px: u8,
    pub(crate) inputs: Vec<BandMathInputSummary>,
    pub(crate) qa_label: Option<String>,
    pub(crate) unit_warning: Option<String>,
}

/// Per-channel sample state in a [`BandMathReadout`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BandChannelSample {
    Value(f64),
    Nodata,
    Unavailable,
}

impl BandChannelSample {
    pub(crate) const fn value(self) -> Option<f64> {
        match self {
            Self::Value(v) => Some(v),
            Self::Nodata | Self::Unavailable => None,
        }
    }
}

/// Zoom-invariant CPU readout payload for a `BandMath` layer at the cursor.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BandMathReadout {
    pub(crate) formula_label: String,
    pub(crate) is_scalar: bool,
    pub(crate) computed: Option<f64>,
    pub(crate) channels: Vec<(String, BandChannelSample)>,
    pub(crate) qa_value: Option<u32>,
    pub(crate) qa_label: Option<String>,
    pub(crate) qa_masked: bool,
    /// Raw QA value that caused masking (`Some(center)` if directly masked,
    /// `Some(neighbor)` if masked via cloud-edge dilation, `None` if unmasked).
    pub(crate) qa_masked_by: Option<u32>,
    /// Human-readable label resolved via `qa_schema.describe_value(masked_by)`.
    pub(crate) qa_masked_label: Option<String>,
    pub(crate) has_unavailable: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn band_math_style_recipes_qa_and_reset_work() {
        let mut ndvi = BandMathStyle::from_recipe_id("ndvi", None, true);
        assert!(ndvi.is_scalar());
        assert_eq!(ndvi.required_bands(), 2);
        assert_eq!(ndvi.diff_sign(), DiffSign::PostMinusPre);
        assert_eq!(ndvi.qa_mask_bits(), 2827);
        assert_eq!(ndvi.qa_dilation_px(), 1);
        assert!(ndvi.qa_schema().is_value_masked(9, ndvi.qa_mask_bits()));
        assert!(ndvi.qa_schema().is_value_masked(11, ndvi.qa_mask_bits()));
        assert!(!ndvi.qa_schema().is_value_masked(4, ndvi.qa_mask_bits()));
        assert_eq!(ndvi.draw_qa_mask().dilate_radius_px, 1);
        assert_eq!(ndvi.draw_qa_mask().dilate_mask_bits, 2827 & !1);
        ndvi.set_qa_mask_enabled(false);
        assert!(!ndvi.qa_mask_enabled());

        // True Color and NDSI keep SCL=11 Snow unmasked by default (779).
        let tc = BandMathStyle::from_recipe_id("true_color", None, true);
        assert_eq!(tc.qa_mask_bits(), 779);
        assert!(!tc.qa_schema().is_value_masked(11, tc.qa_mask_bits()));
        let ndsi = BandMathStyle::from_recipe_id("ndsi", None, true);
        assert_eq!(ndsi.qa_mask_bits(), 779);
        assert!(!ndsi.qa_schema().is_value_masked(11, ndsi.qa_mask_bits()));

        // NBR defaults to PreMinusPost (dNBR = Pre - Post).
        let nbr = BandMathStyle::from_recipe_id("nbr", None, true);
        assert_eq!(nbr.diff_sign(), DiffSign::PreMinusPost);

        // EVI uses 3 bands and is diffable.
        let evi = BandMathStyle::from_recipe_id("evi", None, true);
        assert_eq!(evi.required_bands(), 3);
        assert!(evi.is_diffable());

        // Landsat QA_PIXEL BitfieldMask works cleanly.
        let landsat =
            BandMathStyle::from_recipe_id("ndvi", Some(QaMaskSchema::landsat_qa_pixel()), true);
        assert_eq!(landsat.draw_qa_mask().gpu_mode, 1);
        assert!(landsat.qa_schema().covers_nodata(1, landsat.qa_mask_bits()));

        // Custom U8 RGB retains 0..255 default range across Reset.
        let mut rgb = BandMathStyle::for_custom(BandMathMode::Rgb, "RGB", None, false, Some(255.0));
        assert_eq!(rgb.rgb_max(), [255.0; 3]);
        rgb.set_rgb_stretch([10.0; 3], [120.0; 3], 1.5);
        assert!(rgb.reset_stretch());
        assert_eq!(rgb.rgb_min(), [0.0; 3]);
        assert_eq!(rgb.rgb_max(), [255.0; 3]);
        assert_eq!(rgb.rgb_gamma(), 1.0);
    }
}
