//! Read-only STAC UI view projections (`build_item_view`, data-driven 1-click
//! Band Math scene recipes resolved from [`SensorProfile`] + [`veldmap_core::domain::ProductRecipe`])
//! and built-in zero-auth AWS Open Data onboarding sample scenes and multi-band
//! recipes.

use std::sync::OnceLock;

use veldmap_core::domain::{
    QaMaskSchema, SensorProfile, builtin_product_recipes_ref, builtin_sensor_profiles_ref,
    find_sensor_profile_by_collection, find_sensor_profile_by_platform,
};
use veldmap_core::geo::GeoJsonGeometry;
use veldmap_net::{StacAsset, StacItem};
use veldmap_raster::ExternalBandMeta;

use crate::layers::{external_bands_from_stac_asset, resolve_stac_item_recipe_assets};

use super::aoi::{footprint_bounds_from_bbox, render_geometry_from_bbox};
use super::{
    RedactedUrl, SampleRecipeView, SampleSceneView, StacCogAssetView, StacItemView,
    StacRecipeAssetView, StacRecipeView,
};

const S2_ALPS_B08_URL: &str = "https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/32/T/LS/2025/9/S2B_32TLS_20250920_0_L2A/B08.tif";
const S2_ALPS_B04_URL: &str = "https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/32/T/LS/2025/9/S2B_32TLS_20250920_0_L2A/B04.tif";
const S2_ALPS_B03_URL: &str = "https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/32/T/LS/2025/9/S2B_32TLS_20250920_0_L2A/B03.tif";
const S2_ALPS_SCL_URL: &str = "https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/32/T/LS/2025/9/S2B_32TLS_20250920_0_L2A/SCL.tif";
const S2_ALPS_TCI_URL: &str = "https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/32/T/LS/2025/9/S2B_32TLS_20250920_0_L2A/TCI.tif";
const COP_DEM_MATTERHORN_URL: &str = "https://copernicus-dem-30m.s3.amazonaws.com/Copernicus_DSM_COG_10_N46_00_E007_00_DEM/Copernicus_DSM_COG_10_N46_00_E007_00_DEM.tif";

fn external_bands_from_sample(
    band_count: u8,
    scale: Option<f64>,
    offset: Option<f64>,
    nodata: Option<f64>,
    unit: Option<&str>,
) -> Vec<ExternalBandMeta> {
    let meta = ExternalBandMeta {
        scale,
        offset,
        nodata,
        unit: unit.map(str::to_owned),
    };
    if meta.has_any() {
        vec![meta; usize::from(band_count.max(1))]
    } else {
        Vec::new()
    }
}

fn s2_reflectance_band(label: &str, url: &str) -> StacRecipeAssetView {
    StacRecipeAssetView {
        label: label.to_owned(),
        href: RedactedUrl::new(url),
        external_bands: external_bands_from_sample(
            1,
            Some(0.0001),
            Some(-0.1),
            Some(0.0),
            Some("reflectance"),
        ),
        stac_item_href: None,
        asset_key: None,
    }
}

/// Cached UI-facing catalog of built-in zero-auth Sentinel-2 L2A & COP-DEM
/// GLO-30 COG sample scenes hosted on public AWS Open Data buckets.
pub(super) fn builtin_sample_scene_views() -> &'static [SampleSceneView] {
    static VIEWS: OnceLock<Vec<SampleSceneView>> = OnceLock::new();
    VIEWS.get_or_init(|| {
        vec![
            SampleSceneView {
                title: "Sentinel-2 L2A True Color (Swiss Alps)",
                description: "10 m Sentinel-2 L2A Cloud-Optimized GeoTIFF visual mosaic over the Swiss Alps (AWS Earth Search public bucket).",
                cog_url: S2_ALPS_TCI_URL,
                external_bands: external_bands_from_sample(3, None, None, Some(0.0), None),
            },
            SampleSceneView {
                title: "Sentinel-2 L2A Band 8 NIR (Swiss Alps)",
                description: "10 m scientific 16-bit NIR reflectance COG (scale=0.0001, offset=-0.1) over the Swiss Alps.",
                cog_url: S2_ALPS_B08_URL,
                external_bands: external_bands_from_sample(
                    1,
                    Some(0.0001),
                    Some(-0.1),
                    Some(0.0),
                    Some("reflectance"),
                ),
            },
            SampleSceneView {
                title: "COP-DEM GLO-30 Elevation (Matterhorn / Zermatt)",
                description: "30 m Float32 Copernicus DEM GLO-30 COG tile (N46 E007, metres EGM2008).",
                cog_url: COP_DEM_MATTERHORN_URL,
                external_bands: external_bands_from_sample(
                    1,
                    Some(1.0),
                    Some(0.0),
                    None,
                    Some("m"),
                ),
            },
        ]
    })
}

/// Cached UI-facing catalog of built-in zero-auth multi-band Sentinel-2 L2A
/// recipes (`NDVI + SCL`, `False Color NIR + SCL`) over the Swiss Alps.
pub(super) fn builtin_sample_recipe_views() -> &'static [SampleRecipeView] {
    static VIEWS: OnceLock<Vec<SampleRecipeView>> = OnceLock::new();
    VIEWS.get_or_init(|| {
        let b08 = s2_reflectance_band("B08 (NIR)", S2_ALPS_B08_URL);
        let b04 = s2_reflectance_band("B04 (Red)", S2_ALPS_B04_URL);
        let b03 = s2_reflectance_band("B03 (Green)", S2_ALPS_B03_URL);
        let scl = StacRecipeAssetView {
            label: "SCL".to_owned(),
            href: RedactedUrl::new(S2_ALPS_SCL_URL),
            external_bands: Vec::new(),
            stac_item_href: None,
            asset_key: None,
        };
        let scl_schema = Some(QaMaskSchema::sentinel2_scl());
        vec![
            SampleRecipeView {
                title: "Sentinel-2 L2A NDVI + SCL (Swiss Alps)",
                description: "10 m B08/B04 NDVI in physical BOA reflectance with 20 m ESA SCL cloud/shadow masking.",
                recipe_id: "ndvi",
                bands: vec![b08.clone(), b04.clone()],
                qa: Some(scl.clone()),
                qa_schema: scl_schema.clone(),
            },
            SampleRecipeView {
                title: "Sentinel-2 L2A False Color NIR + SCL (Swiss Alps)",
                description: "10 m B08/B04/B03 NIR false-color composite with 20 m ESA SCL cloud/shadow masking.",
                recipe_id: "false_color_nir",
                bands: vec![b08, b04, b03],
                qa: Some(scl),
                qa_schema: scl_schema,
            },
        ]
    })
}

fn role_display_name(role: &str) -> &str {
    match role {
        "red" => "Red",
        "green" => "Green",
        "blue" => "Blue",
        "nir" => "NIR",
        "rededge1" => "Red Edge 1",
        "rededge2" => "Red Edge 2",
        "swir16" => "SWIR-1",
        "swir22" => "SWIR-2",
        "vv" => "VV",
        "vh" => "VH",
        "dsm" => "DSM",
        "dem" => "DEM",
        other => other,
    }
}

fn format_recipe_band_label(key: &str, role: &str) -> String {
    let display = role_display_name(role);
    if key.eq_ignore_ascii_case(display) || key.eq_ignore_ascii_case(role) {
        display.to_owned()
    } else {
        format!("{key} ({display})")
    }
}

fn build_asset_view(asset: &StacAsset) -> StacCogAssetView {
    StacCogAssetView {
        key: asset.key.clone(),
        title: asset.title.clone(),
        href: RedactedUrl::new(asset.href.clone()),
        gsd: asset.gsd,
        external_bands: external_bands_from_stac_asset(asset),
        is_scl: asset.is_scl_asset(),
    }
}

fn recipe_asset_from_stac(
    label: &str,
    asset: &StacAsset,
    item_href: Option<&str>,
) -> StacRecipeAssetView {
    StacRecipeAssetView {
        label: label.to_owned(),
        href: RedactedUrl::new(asset.href.clone()),
        external_bands: external_bands_from_stac_asset(asset),
        stac_item_href: item_href.map(str::to_owned),
        asset_key: Some(asset.key.clone()),
    }
}

fn resolve_sensor_profile(item: &StacItem) -> Option<SensorProfile> {
    if let Some(col) = item.collection.as_deref()
        && let Some(profile) = find_sensor_profile_by_collection(col)
    {
        return Some(profile);
    }
    item.platform
        .as_deref()
        .and_then(find_sensor_profile_by_platform)
}

fn find_fallback_role_asset<'a>(
    item: &'a StacItem,
    role: &str,
    all_profiles: &[SensorProfile],
) -> Option<&'a StacAsset> {
    for profile in all_profiles {
        if let Some(aliases) = profile.aliases_for_role(role) {
            let alias_refs: Vec<&str> = aliases.iter().map(String::as_str).collect();
            if let Some(asset) = item.find_band_asset(&alias_refs) {
                return Some(asset);
            }
        }
    }
    item.find_band_asset(&[role])
}

fn resolve_fallback_qa<'a>(
    item: &'a StacItem,
    all_profiles: &[SensorProfile],
) -> (Option<&'a StacAsset>, Option<QaMaskSchema>) {
    for profile in all_profiles {
        if !profile.qa_asset_aliases.is_empty() {
            let refs: Vec<&str> = profile
                .qa_asset_aliases
                .iter()
                .map(String::as_str)
                .collect();
            if let Some(asset) = item.find_band_asset(&refs) {
                return (Some(asset), profile.qa_schema.clone());
            }
        }
    }
    if let Some(scl) = item.scl_asset() {
        return (Some(scl), Some(QaMaskSchema::sentinel2_scl()));
    }
    (None, None)
}

fn build_item_recipes(item: &StacItem) -> Vec<StacRecipeView> {
    let item_href = item.self_href.as_deref();
    let all_profiles = builtin_sensor_profiles_ref();
    let primary_profile = resolve_sensor_profile(item);
    let fallback_qa = if primary_profile.is_none() {
        resolve_fallback_qa(item, all_profiles)
    } else {
        (None, None)
    };

    let mut recipes = Vec::new();
    for recipe in builtin_product_recipes_ref() {
        if recipe.required_roles.is_empty() {
            continue;
        }
        let (resolved, qa_asset, qa_schema) = if let Some(profile) = primary_profile.as_ref() {
            if !profile.supports_recipe(recipe) {
                continue;
            }
            let Some((role_assets, qa_asset)) =
                resolve_stac_item_recipe_assets(profile, item, recipe)
            else {
                continue;
            };
            (role_assets, qa_asset, profile.qa_schema.clone())
        } else {
            let mut role_assets = Vec::with_capacity(recipe.required_roles.len());
            let mut all_found = true;
            for role in &recipe.required_roles {
                if let Some(asset) = find_fallback_role_asset(item, role, all_profiles) {
                    role_assets.push((role.clone(), asset));
                } else {
                    all_found = false;
                    break;
                }
            }
            if !all_found {
                continue;
            }
            let qa_asset = recipe.use_qa_mask.then_some(fallback_qa.0).flatten();
            (role_assets, qa_asset, fallback_qa.1.clone())
        };

        let qa_short = qa_schema.as_ref().map_or("QA", QaMaskSchema::short_name);
        let qa_view = qa_asset.map(|a| recipe_asset_from_stac(qa_short, a, item_href));
        let attach_qa = recipe.use_qa_mask && qa_view.is_some();
        let qa_tag = if attach_qa {
            format!(" + {qa_short}")
        } else {
            String::new()
        };
        let keys_joined: Vec<&str> = resolved.iter().map(|(_, a)| a.key.as_str()).collect();
        let tooltip = format!(
            "{} ({}){qa_tag}",
            recipe.description,
            keys_joined.join(", ")
        );
        recipes.push(StacRecipeView {
            recipe_id: recipe.id.clone(),
            short_label: recipe.short_label.clone(),
            button_label: format!("{}{qa_tag}", recipe.short_label),
            tooltip,
            bands: resolved
                .iter()
                .map(|(role, asset)| {
                    recipe_asset_from_stac(
                        &format_recipe_band_label(&asset.key, role),
                        asset,
                        item_href,
                    )
                })
                .collect(),
            qa: attach_qa.then_some(qa_view).flatten(),
            qa_schema: attach_qa.then_some(qa_schema).flatten(),
        });
    }
    recipes
}

fn is_surface_reflectance_level(level: &str) -> bool {
    let lower = level.to_ascii_lowercase();
    lower.contains("l2a") || lower.contains("l2") || lower.contains("boa")
}

pub(super) fn build_item_view(item: &StacItem) -> StacItemView {
    let short_date = item.datetime.as_deref().map(super::short_iso_date);
    let mut meta_parts = Vec::with_capacity(3);
    if let Some(date) = short_date {
        meta_parts.push(date.to_owned());
    }
    if let Some(cc) = item.cloud_cover {
        meta_parts.push(format!("{cc:.1}% cloud"));
    }
    if let Some(tile) = &item.mgrs_tile {
        meta_parts.push(tile.clone());
    }
    let meta_line = (!meta_parts.is_empty()).then(|| meta_parts.join(" · "));

    let preferred_cog = item.preferred_cog_asset().map(build_asset_view);
    let recipes = build_item_recipes(item);
    let cog_assets = item
        .cog_assets()
        .into_iter()
        .map(build_asset_view)
        .collect();
    let zoom_bounds = item
        .bbox
        .or_else(|| item.geometry.as_ref().and_then(GeoJsonGeometry::bbox))
        .and_then(footprint_bounds_from_bbox);
    let is_surface_reflectance = item
        .processing_level
        .as_deref()
        .is_some_and(is_surface_reflectance_level);
    StacItemView {
        id: item.id.clone(),
        self_href: item.self_href.clone(),
        meta_line,
        platform: item.platform.clone(),
        processing_level: item.processing_level.clone(),
        is_surface_reflectance,
        preferred_cog,
        recipes,
        cog_assets,
        zoom_bounds,
    }
}

pub(super) fn item_geometry(item: &StacItem) -> Option<GeoJsonGeometry> {
    if let Some(geom) = &item.geometry {
        Some(geom.clone())
    } else {
        item.bbox.and_then(render_geometry_from_bbox)
    }
}

#[cfg(test)]
#[path = "views_tests.rs"]
mod tests;
