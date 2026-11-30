use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};
use veldmap_core::domain::{
    DomainPack, ProductRecipe, QaMaskSchema, SensorProfile, builtin_domain_packs,
    builtin_product_recipes, builtin_sensor_profiles,
};
use veldmap_core::expr::{BandExpr, DiffSign};
use veldmap_core::tile::NodataOverride;

use super::*;

#[test]
fn band_expr_and_qa_schema_wire_roundtrip() {
    let expr = BandExpr::evi();
    let wire = BandExprWire::from(&expr);
    let json = serde_json::to_string(&wire).unwrap();
    let back: BandExprWire = serde_json::from_str(&json).unwrap();
    let parsed = BandExpr::try_from(&back).unwrap();
    let c1 = expr.compile().unwrap();
    let c2 = parsed.compile().unwrap();
    assert!((c1.eval_f64(&[0.5, 0.1, 0.05]) - c2.eval_f64(&[0.5, 0.1, 0.05])).abs() < 1e-12);

    for schema in [
        QaMaskSchema::sentinel2_scl(),
        QaMaskSchema::landsat_qa_pixel(),
    ] {
        let sw = QaMaskSchemaWire::from(&schema);
        let sj = serde_json::to_string(&sw).unwrap();
        let sb: QaMaskSchemaWire = serde_json::from_str(&sj).unwrap();
        assert_eq!(QaMaskSchema::from(&sb), schema);
    }

    for sign in [DiffSign::PostMinusPre, DiffSign::PreMinusPost] {
        let w = DiffSignWire::from(sign);
        let j = serde_json::to_string(&w).unwrap();
        let b: DiffSignWire = serde_json::from_str(&j).unwrap();
        assert_eq!(DiffSign::from(b), sign);
    }
}

#[test]
fn sensor_profile_recipe_and_domain_pack_wire_roundtrip() {
    for sensor in builtin_sensor_profiles() {
        let w = SensorProfileWire::from(&sensor);
        let j = serde_json::to_string(&w).unwrap();
        let b: SensorProfileWire = serde_json::from_str(&j).unwrap();
        assert_eq!(SensorProfile::from(&b), sensor);
    }
    for recipe in builtin_product_recipes() {
        let w = ProductRecipeWire::from(&recipe);
        let j = serde_json::to_string(&w).unwrap();
        let b: ProductRecipeWire = serde_json::from_str(&j).unwrap();
        let back = ProductRecipe::try_from(&b).unwrap();
        assert_eq!(back.id, recipe.id);
        assert_eq!(back.diff_sign(), recipe.diff_sign());
        assert_eq!(back.required_roles, recipe.required_roles);
    }
    for pack in builtin_domain_packs() {
        let w = DomainPackWire::from(&pack);
        let j = serde_json::to_string(&w).unwrap();
        let b: DomainPackWire = serde_json::from_str(&j).unwrap();
        assert_eq!(DomainPack::from(&b), pack);
    }
}

#[test]
fn scene_clock_and_nodata_wire_roundtrip() {
    let mut clock = SceneClock::from_utc_date(UtcDate::new(2025, 8, 15).unwrap());
    clock.set_mode(SceneTemporalMode::cloud_free_composite(21));
    clock.pin_comparison(SceneEpochComparison::from_dates(
        UtcDate::new(2025, 6, 1).unwrap(),
        UtcDate::new(2025, 8, 15).unwrap(),
    ));
    clock.set_auto_stream_paused(true);

    let w = SceneClockWire::from(&clock);
    let j = serde_json::to_string(&w).unwrap();
    let b: SceneClockWire = serde_json::from_str(&j).unwrap();
    assert_eq!(SceneClock::from(&b), clock);

    let nd = NodataOverrideWire::from_domain(NodataOverride::Value(-9999.0));
    let j = serde_json::to_string(&nd).unwrap();
    let b: NodataOverrideWire = serde_json::from_str(&j).unwrap();
    assert_eq!(b.to_domain(), NodataOverride::Value(-9999.0));

    // Forward-compat unknown mode degrades to Source.
    let unknown: NodataOverrideWire =
        serde_json::from_str(r#"{"mode":"future_range","min":0}"#).unwrap();
    assert_eq!(unknown.to_domain(), NodataOverride::Source);
}

#[test]
fn lossy_deserializers_warn_on_unknown_and_reject_primitive_mismatches() {
    #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum SampleStrEnum {
        #[default]
        Alpha,
        Beta,
    }

    #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
    #[serde(tag = "mode", rename_all = "snake_case")]
    enum SampleTaggedEnum {
        #[default]
        Single,
        Pair {
            count: u32,
        },
    }

    #[derive(Debug, Deserialize)]
    struct Harness {
        #[serde(default, deserialize_with = "deserialize_lossy_opt")]
        opt_enum: Option<SampleStrEnum>,
        #[serde(default, deserialize_with = "deserialize_lossy_str_default")]
        str_enum: SampleStrEnum,
        #[serde(default, deserialize_with = "deserialize_lossy_tagged_default")]
        tagged_enum: SampleTaggedEnum,
    }

    // Valid values parse cleanly.
    let ok: Harness = serde_json::from_str(
        r#"{"opt_enum":"beta","str_enum":"beta","tagged_enum":{"mode":"pair","count":2}}"#,
    )
    .unwrap();
    assert_eq!(ok.opt_enum, Some(SampleStrEnum::Beta));
    assert_eq!(ok.str_enum, SampleStrEnum::Beta);
    assert_eq!(ok.tagged_enum, SampleTaggedEnum::Pair { count: 2 });

    // Unknown string/object variants fall back cleanly; null opt_enum becomes None.
    let unknown: Harness = serde_json::from_str(
        r#"{"opt_enum":"future_variant","str_enum":"future_variant","tagged_enum":{"mode":"future_mode","x":1}}"#,
    )
    .unwrap();
    assert_eq!(unknown.opt_enum, None);
    assert_eq!(unknown.str_enum, SampleStrEnum::Alpha);
    assert_eq!(unknown.tagged_enum, SampleTaggedEnum::Single);

    let null_opt: Harness = serde_json::from_str(r#"{"opt_enum":null}"#).unwrap();
    assert_eq!(null_opt.opt_enum, None);

    // Primitive type mismatches MUST error on all three helpers.
    for corrupt in [
        r#"{"opt_enum":123}"#,
        r#"{"opt_enum":true}"#,
        r#"{"opt_enum":[1,2]}"#,
        r#"{"str_enum":123}"#,
        r#"{"str_enum":{"a":1}}"#,
        r#"{"tagged_enum":123}"#,
        r#"{"tagged_enum":false}"#,
        r#"{"tagged_enum":["pair"]}"#,
    ] {
        assert!(
            serde_json::from_str::<Harness>(corrupt).is_err(),
            "corrupt payload must fail deserialization: {corrupt}"
        );
    }
}
