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
    // Class 10 ("Thin Cirrus") and Class 11 ("Snow / Ice") are opt-in, NOT masked by default.
    assert_eq!(bits & (1 << 10), 0);
    assert!(!scl.is_value_masked(10, bits));
    assert!(!scl.is_value_masked(11, bits));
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
    assert_eq!(s2.collection_id.as_deref(), Some("sentinel-2-c1-l2a"));
    assert_eq!(
        find_sensor_profile_by_collection("sentinel-2-c1-l2a")
            .unwrap()
            .id,
        "sentinel-2-l2a"
    );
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
}

#[test]
fn recipe_aware_qa_defaults_and_dilatable_bits() {
    let scl = QaMaskSchema::sentinel2_scl();
    let landsat = QaMaskSchema::landsat_qa_pixel();

    assert_eq!(DEFAULT_SENTINEL2_SCL_MASK_BITS, 779);
    assert_eq!(SENTINEL2_SCL_SNOW_ICE_BIT, 1 << 11);
    assert_eq!(scl.snow_mask_bit(), 1 << 11);
    assert_eq!(landsat.snow_mask_bit(), 1 << 5);
    assert_eq!(scl.swath_nodata_mask_bit(), 1 << 0);
    assert_eq!(landsat.swath_nodata_mask_bit(), 1 << 0);

    // Visual RGB composites and NDSI keep Snow / Ice unmasked by default.
    for id in [
        "true_color",
        "ndsi",
        "false_color_nir",
        "swir",
        "swir_false_color",
    ] {
        assert_eq!(
            scl.default_masked_bits_for_recipe(id),
            779,
            "recipe `{id}` must keep SCL=11 Snow unmasked"
        );
        assert_eq!(
            landsat.default_masked_bits_for_recipe(id),
            DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS,
            "recipe `{id}` must keep Landsat Snow unmasked"
        );
        assert!(!recipe_masks_snow_by_default(id));
    }

    // Analytical scalar vegetation/water/burn indices mask Snow / Ice by default.
    for id in [
        "ndvi", "ndre", "ndmi", "evi", "savi", "msavi", "nbr", "dnbr", "ndwi",
    ] {
        let scl_bits = scl.default_masked_bits_for_recipe(id);
        assert_eq!(
            scl_bits, 2827,
            "recipe `{id}` must mask SCL=11 Snow by default (779 | 2048 = 2827)"
        );
        assert!(scl.is_value_masked(11, scl_bits));
        // Unclassified (7) and Thin Cirrus (10) stay opt-in (OFF by default).
        assert!(!scl.is_value_masked(7, scl_bits));
        assert!(!scl.is_value_masked(10, scl_bits));

        let ls_bits = landsat.default_masked_bits_for_recipe(id);
        assert_eq!(ls_bits, DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS | (1 << 5));
        assert!(recipe_masks_snow_by_default(id));
    }

    // ProductRecipe::default_qa_mask_bits agrees with QaMaskSchema::default_masked_bits_for_recipe.
    for recipe in builtin_product_recipes_ref() {
        assert_eq!(
            recipe.default_qa_mask_bits(&scl),
            scl.default_masked_bits_for_recipe(&recipe.id),
            "mismatch for recipe `{}`",
            recipe.id
        );
    }

    // Dilatable bits strip swath-border NoData / Fill (bit 0) while preserving clouds/snow.
    assert_eq!(scl.dilatable_mask_bits(2827), 2827 & !1);
    assert!(!scl.is_value_masked(0, scl.dilatable_mask_bits(2827)));
    assert!(scl.is_value_masked(9, scl.dilatable_mask_bits(2827)));
    assert!(scl.is_value_masked(11, scl.dilatable_mask_bits(2827)));
    assert_eq!(
        landsat.dilatable_mask_bits(DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS),
        DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS & !1
    );

    // Dilation radius clamping.
    assert_eq!(DEFAULT_QA_DILATION_PX, 1);
    assert_eq!(MAX_QA_DILATION_PX, 2);
    assert_eq!(clamp_qa_dilation_px(0), 0);
    assert_eq!(clamp_qa_dilation_px(1), 1);
    assert_eq!(clamp_qa_dilation_px(2), 2);
    assert_eq!(clamp_qa_dilation_px(7), 2);

    assert_eq!(QaMaskSchema::by_id("sentinel2_scl"), Some(scl));
    assert_eq!(QaMaskSchema::by_id("  LANDSAT_QA_PIXEL "), Some(landsat));
    assert_eq!(QaMaskSchema::by_id("unknown_qa"), None);
}
