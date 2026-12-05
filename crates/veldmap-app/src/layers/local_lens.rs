//! Reversible multispectral [`LocalLensState`] inside `LayerKind::SingleRaster`.
//!
//! Resolves semantic band roles (`"red"`, `"green"`, `"blue"`, `"nir"`,
//! `"rededge"`, `"swir1"`, `"swir2"`) from `RasterDescription::data_bands()`
//! (`BandInfo::name`, which `TiffSource` merges from `GDAL_METADATA` +
//! `Photometric::Rgb` defaults) plus explicit `▸ Raw Bands` overrides, and
//! opens sibling scientific (`R16Uint`/`R32Float`) [`RasterAsset`] views sharing the parent layer's
//! single warm `Arc<dyn RasterSource>`, `SourceId`, `GeoBinding` (including
//! `CRS Override`), and `NodataOverride`.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use veldmap_core::domain::{ProductRecipe, builtin_product_recipes_ref, find_product_recipe};
use veldmap_core::geo::Frame;
use veldmap_core::tile::{BandKey, NodataOverride, SourceId, TileStreamSpec};
use veldmap_raster::{RasterDescription, preferred_scientific_stream_spec};

use crate::band_math::BandMathMode;

use super::CrsOverride;
use super::asset::RasterAsset;
use super::band_math::{BandMathStyle, BandMathStyleSpec, BandMathSummary};
use super::manager::BandMathEdit;
use super::persist::BandKeyWire;
use super::summary::build_band_math_summary;

/// Canonical band-role mapping override (`role -> band_key`) persisted alongside
/// a reversible [`LocalLensSpec`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalBandRoleOverride {
    pub(crate) role: String,
    pub(crate) band: BandKey,
    /// Raw variable name when `band` is [`BandKey::Named`] (persisted cleanly in JSON).
    pub(crate) band_name: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct LocalBandRoleOverrideWire {
    role: String,
    #[serde(flatten)]
    band: BandKeyWire,
}

impl Serialize for LocalBandRoleOverride {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        LocalBandRoleOverrideWire {
            role: self.role.clone(),
            band: BandKeyWire::from_band(self.band, self.band_name.as_deref()),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for LocalBandRoleOverride {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut wire = LocalBandRoleOverrideWire::deserialize(deserializer)?;
        wire.band.sanitize();
        let band = wire.band.to_band_key();
        Ok(Self {
            role: wire.role,
            band,
            band_name: wire.band.band_name,
        })
    }
}

/// Serializable/open-time specification of a reversible local multispectral
/// Lens attached to a [`super::layer::LayerKind::SingleRaster`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct LocalLensSpec {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) recipe_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) role_overrides: Vec<LocalBandRoleOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) style: Option<BandMathStyleSpec>,
}

impl LocalLensSpec {
    /// Construct a default local lens spec for `recipe_id` with no overrides.
    pub(crate) fn for_recipe(recipe_id: impl Into<String>) -> Self {
        Self {
            recipe_id: recipe_id.into(),
            role_overrides: Vec::new(),
            style: None,
        }
    }

    /// Normalize recipe ID, role overrides, and optional style. Returns `false`
    /// when both `recipe_id` and `role_overrides` are empty so the lens can be
    /// dropped cleanly during workspace sanitization.
    pub(crate) fn sanitize(&mut self) -> bool {
        self.recipe_id = self.recipe_id.trim().to_owned();
        self.role_overrides.retain_mut(|ov| {
            ov.role = ov.role.trim().to_ascii_lowercase();
            ov.band_name = ov
                .band_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(name) = ov.band_name.as_deref() {
                ov.band = BandKey::named(name);
            } else if matches!(ov.band, BandKey::Named(_)) {
                ov.band = BandKey::Index(0);
            }
            !ov.role.is_empty()
        });
        if self.recipe_id.is_empty() {
            self.style = None;
            return !self.role_overrides.is_empty();
        }
        if let Some(style) = &mut self.style {
            style.sanitize();
        }
        true
    }
}

/// Read-only UI summary of a single-raster layer's local multispectral lens
/// state and available recipes.
#[derive(Clone, Debug)]
pub(crate) struct LocalLensSummary {
    pub(crate) active_recipe_id: Option<String>,
    pub(crate) active_recipe_label: Option<String>,
    pub(crate) resolved_roles: Vec<(String, BandKey)>,
    pub(crate) role_overrides: Vec<LocalBandRoleOverride>,
    pub(crate) available_recipe_ids: Vec<String>,
    pub(crate) style: Option<BandMathSummary>,
}

/// Active reversible local multispectral lens embedded inside
/// `LayerKind::SingleRaster`.
pub(in crate::layers) struct LocalLensState {
    recipe_id: String,
    role_overrides: Vec<LocalBandRoleOverride>,
    band_assets: Vec<RasterAsset>,
    style: BandMathStyle,
}

impl LocalLensState {
    /// Activate a reversible local lens on `parent_asset` reusing its single
    /// warm `Arc<dyn RasterSource>`, `SourceId`, `GeoBinding` (`crs_override`),
    /// and `nodata_override`.
    pub(in crate::layers) fn from_asset(
        parent_asset: &RasterAsset,
        spec: LocalLensSpec,
    ) -> Result<Self, String> {
        let recipe = find_product_recipe(&spec.recipe_id)
            .ok_or_else(|| format!("unknown local lens recipe '{}'", spec.recipe_id))?;
        if recipe.is_cross_layer() {
            return Err(format!(
                "recipe '{}' requires separate elevation layers and cannot run as a single-file local lens",
                recipe.id
            ));
        }
        let desc = parent_asset.description();
        let role_map = resolve_local_band_roles(desc, &spec.role_overrides);
        let nodata = parent_asset.nodata_override();

        let mut band_assets = Vec::with_capacity(recipe.required_roles.len());
        for role in &recipe.required_roles {
            let Some(&band_key) = role_map.get(role.as_str()) else {
                return Err(format!(
                    "local raster '{}' is missing band role '{}' required for {}",
                    parent_asset.label(),
                    role,
                    recipe.short_label
                ));
            };
            let base_spec = preferred_scientific_stream_spec(desc, band_key, nodata);
            let label = desc
                .band_info(band_key)
                .and_then(|b| b.name.clone())
                .unwrap_or_else(|| role.clone());
            let sibling = parent_asset
                .clone_for_stream(label, base_spec)?
                .with_nodata_override(nodata);
            band_assets.push(sibling);
        }

        let is_unscaled_u8_rgb = !recipe.is_scalar()
            && !band_assets.is_empty()
            && band_assets
                .iter()
                .all(RasterAsset::is_unscaled_u8_srgb_band);

        let make_default_style = || {
            let mut s = BandMathStyle::from_recipe(&recipe, None, false);
            if is_unscaled_u8_rgb {
                s.set_default_rgb_range([0.0; 3], [255.0; 3]);
            }
            s
        };

        let mut style = if let Some(saved_style) = spec.style.as_ref() {
            let candidate = BandMathStyle::from_spec(saved_style, false);
            let recipe_matches = candidate
                .recipe_id()
                .is_none_or(|rid| rid.eq_ignore_ascii_case(&recipe.id));
            if candidate.required_bands() == band_assets.len()
                && candidate.is_scalar() == recipe.is_scalar()
                && recipe_matches
            {
                candidate
            } else {
                make_default_style()
            }
        } else {
            make_default_style()
        };
        if is_unscaled_u8_rgb && matches!(style.mode(), BandMathMode::Rgb) {
            style.set_default_rgb_reset_range([0.0; 3], [255.0; 3]);
        }

        Ok(Self {
            recipe_id: recipe.id,
            role_overrides: sanitize_role_overrides(desc, &spec.role_overrides),
            band_assets,
            style,
        })
    }

    pub(in crate::layers) fn recipe_id(&self) -> &str {
        &self.recipe_id
    }

    pub(in crate::layers) fn role_overrides(&self) -> &[LocalBandRoleOverride] {
        &self.role_overrides
    }

    pub(in crate::layers) fn band_assets(&self) -> &[RasterAsset] {
        &self.band_assets
    }

    pub(in crate::layers) fn band_assets_mut(&mut self) -> &mut [RasterAsset] {
        &mut self.band_assets
    }

    pub(in crate::layers) fn style(&self) -> &BandMathStyle {
        &self.style
    }

    pub(in crate::layers) fn clear_wanted(&mut self) {
        for asset in &mut self.band_assets {
            asset.clear_wanted();
        }
    }

    pub(in crate::layers) fn apply_rebound_frame(
        &mut self,
        frame: &Arc<Frame>,
        relaid: u64,
        crs_override: Option<CrsOverride>,
    ) {
        for asset in &mut self.band_assets {
            asset.apply_rebound_frame_arc(Arc::clone(frame), crs_override.clone(), relaid);
        }
    }

    pub(in crate::layers) fn set_nodata_override(
        &mut self,
        nodata: NodataOverride,
    ) -> Result<Vec<(SourceId, TileStreamSpec)>, String> {
        let mut superseded = Vec::new();
        for asset in &mut self.band_assets {
            if let Some(old) = asset.set_nodata_override(nodata, false)? {
                superseded.push(old);
            }
        }
        Ok(superseded)
    }

    pub(in crate::layers) fn apply_band_math_edit(&mut self, edit: BandMathEdit) -> bool {
        self.style.apply_edit(edit)
    }

    pub(in crate::layers) fn to_spec(&self) -> LocalLensSpec {
        LocalLensSpec {
            recipe_id: self.recipe_id.clone(),
            role_overrides: self.role_overrides.clone(),
            style: Some(self.style.to_spec(false)),
        }
    }

    pub(in crate::layers) fn summary(&self, desc: &RasterDescription) -> LocalLensSummary {
        build_local_lens_summary(desc, Some(self), &self.role_overrides)
    }
}

/// Build a presentation-only [`LocalLensSummary`] for any `SingleRaster` layer
/// (whether a local lens is currently active or raw bands are displayed).
pub(in crate::layers) fn build_local_lens_summary(
    desc: &RasterDescription,
    active: Option<&LocalLensState>,
    overrides: &[LocalBandRoleOverride],
) -> LocalLensSummary {
    let role_map = resolve_local_band_roles(desc, overrides);
    let available_recipe_ids = available_local_recipes(desc, overrides)
        .into_iter()
        .map(|r| r.id)
        .collect();
    LocalLensSummary {
        active_recipe_id: active.map(|l| l.recipe_id.clone()),
        active_recipe_label: active.map(|l| l.style.recipe_label().to_owned()),
        resolved_roles: role_map.into_iter().collect(),
        role_overrides: sanitize_role_overrides(desc, overrides),
        available_recipe_ids,
        style: active.map(|l| {
            build_band_math_summary(
                &l.style,
                desc.width,
                desc.height,
                Some((l.band_assets.as_slice(), None)),
                false,
                None,
            )
        }),
    }
}

pub(in crate::layers) fn sanitize_role_overrides(
    desc: &RasterDescription,
    overrides: &[LocalBandRoleOverride],
) -> Vec<LocalBandRoleOverride> {
    let mut out: Vec<LocalBandRoleOverride> = Vec::new();
    for ov in overrides {
        let role = ov.role.trim().to_ascii_lowercase();
        if role.is_empty() {
            continue;
        }
        let resolved_key = ov
            .band_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(BandKey::named)
            .unwrap_or(ov.band);
        if desc.data_bands().any(|b| b.band_key == resolved_key) {
            out.retain(|existing| existing.role != role);
            out.push(LocalBandRoleOverride {
                role,
                band: resolved_key,
                band_name: ov
                    .band_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            });
        }
    }
    out
}

/// Infer a canonical optical/multispectral band role from a `BandInfo::name`
/// string (covering `GDAL_METADATA`, `Photometric::Rgb` `"Red"`/`"Green"`/
/// `"Blue"`/`"NIR / Band 4"`, Sentinel-2 `B02`..`B12`, and common drone names).
fn infer_band_role_from_name(raw_name: &str) -> Option<&'static str> {
    let lower = raw_name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    // Tokenize on non-alphanumeric separators so e.g. `"NIR / Band 4"` yields
    // `["nir", "band", "4"]` and `"RedEdge"` / `"Red_Edge"` match cleanly
    // before `"red"`.
    if lower.contains("rededge")
        || lower.contains("red_edge")
        || lower.contains("red-edge")
        || lower.contains("red edge")
    {
        return Some("rededge1");
    }
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens
        .iter()
        .any(|t| matches!(*t, "re" | "b05" | "b5" | "rededge" | "rededge1"))
    {
        return Some("rededge1");
    }
    if tokens
        .iter()
        .any(|t| matches!(*t, "swir1" | "swir16" | "b11"))
        || lower.contains("swir 1")
        || lower.contains("swir_1")
    {
        return Some("swir16");
    }
    if tokens
        .iter()
        .any(|t| matches!(*t, "swir2" | "swir22" | "b12"))
        || lower.contains("swir 2")
        || lower.contains("swir_2")
    {
        return Some("swir22");
    }
    if tokens.iter().any(|t| {
        matches!(
            *t,
            "nir" | "b08" | "b8" | "b8a" | "nearinfrared" | "infrared"
        )
    }) || lower.contains("near infrared")
        || lower.contains("near-infrared")
        || lower.contains("near_infrared")
    {
        return Some("nir");
    }
    if tokens.contains(&"vv") {
        return Some("vv");
    }
    if tokens.contains(&"vh") {
        return Some("vh");
    }
    if tokens.iter().any(|t| matches!(*t, "red" | "b04" | "b4")) || lower == "r" {
        return Some("red");
    }
    if tokens.iter().any(|t| matches!(*t, "green" | "b03" | "b3")) || lower == "g" {
        return Some("green");
    }
    if tokens.iter().any(|t| matches!(*t, "blue" | "b02" | "b2")) || lower == "b" {
        return Some("blue");
    }
    None
}

/// Resolve semantic band roles (`role -> BandKey`) for a local multispectral
/// raster from `RasterDescription::data_bands()` merged with explicit user
/// `overrides` (`▸ Raw Bands` overrides take precedence).
pub(crate) fn resolve_local_band_roles(
    desc: &RasterDescription,
    overrides: &[LocalBandRoleOverride],
) -> BTreeMap<String, BandKey> {
    let mut roles = BTreeMap::new();
    for info in desc.data_bands() {
        if let Some(name) = info.name.as_deref()
            && let Some(role) = infer_band_role_from_name(name)
        {
            roles.entry(role.to_owned()).or_insert(info.band_key);
        }
    }
    for ov in sanitize_role_overrides(desc, overrides) {
        roles.insert(ov.role, ov.band);
    }
    roles
}

/// Return all built-in single-file compatible [`ProductRecipe`]s supported by
/// `desc`'s resolved band roles (filtering out cross-layer recipes like `"chm"`).
pub(crate) fn available_local_recipes(
    desc: &RasterDescription,
    overrides: &[LocalBandRoleOverride],
) -> Vec<ProductRecipe> {
    let role_map = resolve_local_band_roles(desc, overrides);
    if role_map.is_empty() {
        return Vec::new();
    }
    builtin_product_recipes_ref()
        .iter()
        .filter(|recipe| {
            !recipe.is_cross_layer()
                && !recipe.required_roles.is_empty()
                && recipe
                    .required_roles
                    .iter()
                    .all(|role| role_map.contains_key(role.as_str()))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
#[path = "local_lens_tests.rs"]
mod tests;
