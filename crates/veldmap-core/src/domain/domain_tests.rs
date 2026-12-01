use super::*;
use crate::expr::DiffSign;

#[test]
fn qa_mask_schema_class_index_and_bitfield_semantics() {
    let scl = QaMaskSchema::sentinel2_scl();
    let bits = scl.default_masked_bits();
    assert_eq!(bits, DEFAULT_SENTINEL2_SCL_MASK_BITS);
    assert_eq!(scl.gpu_mode(), 0);
    // Class 0 ("No Data", often GDAL_NODATA = 0) MUST be masked and covered.
    assert!(scl.is_value_masked(0, bits));
    assert!(scl.covers_nodata(0, bits));
    assert!(scl.is_value_masked(9, bits));
    assert!(!scl.is_value_masked(4, bits));
    assert!(!scl.is_value_masked(255, bits));
    assert_eq!(scl.describe_value(9).as_deref(), Some("Cloud High Prob."));

    let qa = QaMaskSchema::landsat_qa_pixel();
    let qa_bits = qa.default_masked_bits();
    assert_eq!(qa_bits, DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS);
    assert_eq!(qa.gpu_mode(), 1);
    // Fill bit (bit 0 = 1, GDAL_NODATA = 1 on Landsat C2 QA_PIXEL) MUST be masked.
    assert!(qa.is_value_masked(1, qa_bits));
    assert!(qa.covers_nodata(1, qa_bits));
    // Clear pixel (bit 6 = 64, 0x5440 = 21568 with clear bit set, no cloud/fill bits)
    assert!(!qa.is_value_masked(1 << 6, qa_bits));
    // Cloud + Cloud Shadow (bits 3 + 4 = 24)
    assert!(qa.is_value_masked((1 << 3) | (1 << 4), qa_bits));
    assert_eq!(
        qa.describe_value((1 << 3) | (1 << 4)).as_deref(),
        Some("Cloud + Cloud Shadow")
    );

    // Short human-readable labels for built-in schemas and custom fallback.
    assert_eq!(scl.short_name(), "SCL");
    assert_eq!(qa.short_name(), "QA_PIXEL");
    let custom = QaMaskSchema::BitfieldMask {
        id: "custom_sensor_qa".to_owned(),
        name: "Custom Sensor QA".to_owned(),
        bits: Vec::new(),
        default_masked_bits: 0,
    };
    assert_eq!(custom.short_name(), "Custom Sensor QA");
}

#[test]
fn builtin_registries_are_valid_and_consistent() {
    let sensors = builtin_sensor_profiles();
    let recipes = builtin_product_recipes();
    let packs = builtin_domain_packs();

    // Every scalar recipe compiles and matches its required_roles length.
    for recipe in &recipes {
        match &recipe.kind {
            RecipeKind::Scalar { expr, .. } => {
                let compiled = expr.compile().expect("recipe expr must compile");
                assert!(
                    compiled.required_bands() <= recipe.required_roles.len(),
                    "recipe `{}` references more bands than required_roles",
                    recipe.id
                );
            }
            RecipeKind::Rgb { .. } => {
                assert_eq!(recipe.required_roles.len(), 3, "RGB recipe `{}`", recipe.id);
            }
        }
    }

    // NBR uses USGS/EFFIS PreMinusPost convention; NDVI uses PostMinusPre.
    assert_eq!(
        find_product_recipe("nbr").unwrap().diff_sign(),
        DiffSign::PreMinusPost
    );
    assert_eq!(
        find_product_recipe("ndvi").unwrap().diff_sign(),
        DiffSign::PostMinusPre
    );
    let chm = find_product_recipe("chm").unwrap();
    assert!(chm.requires_vertical_metres());
    assert!(chm.is_cross_layer());
    assert!(!find_product_recipe("ndvi").unwrap().is_cross_layer());

    // Sentinel-2 supports NDRE (rededge1) and EVI (3 bands); Landsat does not have rededge1.
    let s2 = find_sensor_profile("sentinel-2-l2a").unwrap();
    let landsat = find_sensor_profile("landsat-c2-l2").unwrap();
    let ndre = find_product_recipe("ndre").unwrap();
    let evi = find_product_recipe("evi").unwrap();
    assert!(s2.supports_recipe(&ndre));
    assert!(s2.supports_recipe(&evi));
    assert!(!landsat.supports_recipe(&ndre));
    assert!(landsat.supports_recipe(&evi));
    assert_eq!(
        find_sensor_profile_by_collection("sentinel-2-l2a")
            .unwrap()
            .id,
        "sentinel-2-l2a"
    );

    // Platform lookup covers Sentinel-2, Landsat, Sentinel-1, and unknown platforms.
    assert_eq!(
        find_sensor_profile_by_platform("sentinel-2a").unwrap().id,
        "sentinel-2-l2a"
    );
    assert_eq!(
        find_sensor_profile_by_platform("landsat-9").unwrap().id,
        "landsat-c2-l2"
    );
    assert_eq!(
        find_sensor_profile_by_platform("sentinel-1a").unwrap().id,
        "sentinel-1-rtc"
    );
    assert!(find_sensor_profile_by_platform("unknown-sat-99").is_none());

    // Zero-auth public flags match public AWS Open Data vs Requester-Pays collections.
    assert!(s2.zero_auth_public);
    assert!(
        find_sensor_profile("cop-dem-glo-30")
            .unwrap()
            .zero_auth_public
    );
    assert!(!landsat.zero_auth_public);
    assert!(
        !find_sensor_profile("sentinel-1-rtc")
            .unwrap()
            .zero_auth_public
    );

    // Canonical optical band roles and human-readable display names.
    assert_eq!(OPTICAL_BAND_ROLES.len(), 7);
    assert_eq!(band_role_display_name("nir"), "NIR");
    assert_eq!(band_role_display_name("rededge1"), "Red Edge 1");
    assert_eq!(band_role_display_name("swir16"), "SWIR-1");
    assert_eq!(band_role_display_name("swir22"), "SWIR-2");
    assert_eq!(band_role_display_name("custom_band"), "custom_band");

    // OnceLock-backed borrowed registries match the owned constructors.
    assert_eq!(builtin_sensor_profiles_ref(), sensors.as_slice());
    assert_eq!(builtin_product_recipes_ref(), recipes.as_slice());
    assert_eq!(builtin_domain_packs_ref(), packs.as_slice());
    assert!(
        builtin_qa_schemas_ref()
            .iter()
            .any(|s| s.id() == "sentinel2_scl")
    );
    assert!(
        builtin_qa_schemas_ref()
            .iter()
            .any(|s| s.id() == "landsat_qa_pixel")
    );

    // Every DomainPack references valid sensor + recipe IDs.
    for pack in &packs {
        assert!(
            sensors.iter().any(|s| s.id == pack.default_sensor_id),
            "unknown sensor `{}` in pack `{}`",
            pack.default_sensor_id,
            pack.id
        );
        assert!(
            recipes.iter().any(|r| r.id == pack.default_recipe_id),
            "unknown default recipe `{}` in pack `{}`",
            pack.default_recipe_id,
            pack.id
        );
        for rid in &pack.recipe_ids {
            assert!(
                recipes.iter().any(|r| &r.id == rid),
                "unknown recipe `{rid}` in pack `{}`",
                pack.id
            );
        }
    }
}
