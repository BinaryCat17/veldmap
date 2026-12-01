use veldmap_net::{StacAsset, StacItem, StacRasterBandMeta};

use super::*;

fn cog_asset(key: &str, eo_bands: &[&str], roles: &[&str]) -> StacAsset {
    StacAsset {
        key: key.to_owned(),
        title: Some(key.to_owned()),
        href: format!("https://example.org/{key}.tif"),
        media_type: Some("image/tiff; application=geotiff; profile=cloud-optimized".to_owned()),
        roles: roles.iter().map(|s| (*s).to_owned()).collect(),
        eo_bands: eo_bands.iter().map(|s| (*s).to_owned()).collect(),
        gsd: Some(10.0),
        raster_bands: vec![StacRasterBandMeta {
            scale: Some(0.0001),
            offset: Some(-0.1),
            nodata: Some(0.0),
            unit: Some("reflectance".to_owned()),
        }],
    }
}

#[test]
fn build_item_view_generates_seven_stac_recipes_badges_and_scl_detection() {
    let item = StacItem {
        id: "S2B_32TMS_20240801_0_L2A".to_owned(),
        collection: Some("sentinel-2-l2a".to_owned()),
        self_href: Some("https://earth-search.aws.element84.com/v1/collections/sentinel-2-l2a/items/S2B_32TMS_20240801_0_L2A".to_owned()),
        datetime: Some("2024-08-01T10:15:00Z".to_owned()),
        cloud_cover: Some(2.5),
        platform: Some("sentinel-2b".to_owned()),
        processing_level: Some("L2A".to_owned()),
        bbox: Some([7.5, 45.8, 9.2, 47.1]),
        geometry: None,
        mgrs_tile: Some("32TMS".to_owned()),
        assets: vec![
            cog_asset("blue", &["blue", "B02"], &["data"]),
            cog_asset("green", &["green", "B03"], &["data"]),
            cog_asset("red", &["red", "B04"], &["data"]),
            cog_asset("nir", &["nir", "B08"], &["data"]),
            cog_asset("swir16", &["swir16", "B11"], &["data"]),
            cog_asset("swir22", &["swir22", "B12"], &["data"]),
            cog_asset("scl", &[], &["data", "scl"]),
        ],
    };

    let view = build_item_view(&item);
    assert_eq!(view.processing_level.as_deref(), Some("L2A"));
    assert!(view.is_surface_reflectance);
    assert_eq!(view.platform.as_deref(), Some("sentinel-2b"));
    assert_eq!(
        view.meta_line.as_deref(),
        Some("2024-08-01 · 2.5% cloud · 32TMS")
    );
    let recipe_ids: Vec<&str> = view.recipes.iter().map(|r| r.recipe_id.as_str()).collect();
    for expected in [
        "true_color",
        "ndvi",
        "ndmi",
        "evi",
        "savi",
        "msavi",
        "ndwi",
        "nbr",
        "ndsi",
        "false_color_nir",
        "swir",
    ] {
        assert!(
            recipe_ids.contains(&expected),
            "expected recipe '{expected}' in {recipe_ids:?}"
        );
    }
    let ndvi = view
        .recipes
        .iter()
        .find(|r| r.recipe_id == "ndvi")
        .expect("ndvi recipe");
    assert!(ndvi.button_label.contains("SCL"));
    assert_eq!(ndvi.bands.len(), 2);
    assert!(ndvi.qa.is_some());
    assert_eq!(
        ndvi.qa_schema.as_ref().map(|s| s.id()),
        Some("sentinel2_scl")
    );
    assert!(
        view.cog_assets
            .iter()
            .find(|a| a.key == "scl")
            .is_some_and(|a| a.is_scl)
    );
}

#[test]
fn build_item_view_resolves_landsat_c2_recipes_with_qa_pixel_bitfield_schema() {
    let item = StacItem {
        id: "LC09_L2SP_195028_20240801_02_T1".to_owned(),
        collection: Some("landsat-c2-l2".to_owned()),
        self_href: None,
        datetime: Some("2024-08-01T10:15:00Z".to_owned()),
        cloud_cover: Some(4.0),
        platform: Some("landsat-9".to_owned()),
        processing_level: Some("L2SP".to_owned()),
        bbox: Some([7.5, 45.8, 9.2, 47.1]),
        geometry: None,
        mgrs_tile: None,
        assets: vec![
            cog_asset("blue", &["blue"], &["data"]),
            cog_asset("green", &["green"], &["data"]),
            cog_asset("red", &["red"], &["data"]),
            cog_asset("B05", &["nir08"], &["data"]),
            cog_asset("swir16", &["swir16"], &["data"]),
            cog_asset("swir22", &["swir22"], &["data"]),
            cog_asset("qa_pixel", &[], &["cloud"]),
        ],
    };
    let view = build_item_view(&item);
    let ndvi = view
        .recipes
        .iter()
        .find(|r| r.recipe_id == "ndvi")
        .expect("landsat ndvi");
    assert!(ndvi.button_label.contains("QA_PIXEL"));
    assert!(ndvi.qa.is_some());
    assert_eq!(
        ndvi.qa_schema.as_ref().map(|s| s.id()),
        Some("landsat_qa_pixel")
    );
    assert!(view.recipes.iter().any(|r| r.recipe_id == "evi"));
    // Landsat B05 (NIR) must NEVER cross-contaminate into Sentinel-2 B05 (rededge1) to fabricate NDRE!
    assert!(
        !view.recipes.iter().any(|r| r.recipe_id == "ndre"),
        "Landsat C2 L2 has no rededge1 band and must not surface NDRE: {:?}",
        view.recipes
            .iter()
            .map(|r| &r.recipe_id)
            .collect::<Vec<_>>()
    );

    // Sentinel-1 platform fallback must resolve the built-in `sentinel-1-rtc` profile and SAR VV/VH ratio.
    let s1_item = StacItem {
        id: "S1A_IW_GRDH_20250715".to_owned(),
        collection: None,
        datetime: Some("2025-07-15T05:00:00Z".to_owned()),
        cloud_cover: None,
        platform: Some("sentinel-1a".to_owned()),
        processing_level: None,
        self_href: None,
        bbox: Some([10.0, 45.0, 11.0, 46.0]),
        geometry: None,
        mgrs_tile: None,
        assets: vec![
            cog_asset("vv", &["vv"], &["data"]),
            cog_asset("vh", &["vh"], &["data"]),
        ],
    };
    let s1_view = build_item_view(&s1_item);
    assert!(
        s1_view
            .recipes
            .iter()
            .any(|r| r.recipe_id == "sar_vv_vh_db"),
        "Sentinel-1 platform fallback must resolve sar_vv_vh_db recipe"
    );
}

#[test]
fn builtin_samples_and_recipes_use_https_cog_urls() {
    let samples = builtin_sample_scene_views();
    assert!(samples.len() >= 3);
    for s in samples {
        assert!(s.cog_url.starts_with("https://"), "bad URL: {}", s.cog_url);
        assert!(s.cog_url.ends_with(".tif"), "bad URL: {}", s.cog_url);
    }

    let recipes = builtin_sample_recipe_views();
    assert!(!recipes.is_empty());
    let mut s2_prefixes = std::collections::HashSet::new();
    for r in recipes {
        assert!(!r.bands.is_empty());
        for b in &r.bands {
            assert!(b.href.as_str().starts_with("https://"));
            assert!(b.href.as_str().ends_with(".tif"));
            if let Some((prefix, _)) = b.href.as_str().rsplit_once('/')
                && prefix.contains("sentinel-s2-l2a-cogs")
            {
                s2_prefixes.insert(prefix.to_owned());
            }
        }
        if let Some(qa) = &r.qa {
            assert!(qa.href.as_str().starts_with("https://"));
            assert!(qa.href.as_str().ends_with(".tif"));
            if let Some((prefix, _)) = qa.href.as_str().rsplit_once('/')
                && prefix.contains("sentinel-s2-l2a-cogs")
            {
                s2_prefixes.insert(prefix.to_owned());
            }
        }
    }
    assert_eq!(
        s2_prefixes.len(),
        1,
        "all Alps Sentinel-2 sample recipes should reference one consistent scene: {s2_prefixes:?}"
    );
}

#[test]
fn stac_catalog_presets_derive_from_zero_auth_sensor_profiles() {
    use super::super::StacCatalogPreset;
    use crate::storage::settings::StacSettings;

    let presets = StacCatalogPreset::builtin_presets();
    assert_eq!(
        presets,
        &[
            StacCatalogPreset::Builtin("sentinel-2-l2a"),
            StacCatalogPreset::Builtin("cop-dem-glo-30"),
        ]
    );
    assert_eq!(StacCatalogPreset::default(), presets[0]);

    let s2 = presets[0];
    let dem = presets[1];
    assert_eq!(s2.default_collection(), "sentinel-2-l2a");
    assert!(s2.supports_temporal_and_cloud_filters());
    assert_eq!(dem.default_collection(), "cop-dem-glo-30");
    assert!(!dem.supports_temporal_and_cloud_filters());

    let cfg = s2
        .to_catalog_config("", &StacSettings::default())
        .expect("s2 catalog config");
    assert_eq!(cfg.endpoint, "https://earth-search.aws.element84.com/v1");
    assert_eq!(cfg.collection, "sentinel-2-l2a");

    let dem_cfg = dem
        .to_catalog_config("", &StacSettings::default())
        .expect("dem catalog config");
    assert_eq!(
        dem_cfg.endpoint,
        "https://earth-search.aws.element84.com/v1"
    );
    assert_eq!(dem_cfg.collection, "cop-dem-glo-30");
}
