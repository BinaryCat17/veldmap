use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};
use veldmap_core::domain::QaMaskSchema;
use veldmap_core::expr::{BandExpr, DiffSign};
use veldmap_core::tile::NodataOverride;

use super::*;

#[test]
fn core_domain_types_serde_roundtrip() {
    let expr = BandExpr::evi();
    let json = serde_json::to_string(&expr).unwrap();
    let parsed: BandExpr = serde_json::from_str(&json).unwrap();
    let c1 = expr.compile().unwrap();
    let c2 = parsed.compile().unwrap();
    assert!((c1.eval_f64(&[0.5, 0.1, 0.05]) - c2.eval_f64(&[0.5, 0.1, 0.05])).abs() < 1e-12);

    for schema in [
        QaMaskSchema::sentinel2_scl(),
        QaMaskSchema::landsat_qa_pixel(),
    ] {
        let sj = serde_json::to_string(&schema).unwrap();
        let sb: QaMaskSchema = serde_json::from_str(&sj).unwrap();
        assert_eq!(sb, schema);
    }

    for sign in [DiffSign::PostMinusPre, DiffSign::PreMinusPost] {
        let j = serde_json::to_string(&sign).unwrap();
        let b: DiffSign = serde_json::from_str(&j).unwrap();
        assert_eq!(b, sign);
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
    // `auto_stream_paused` is strictly ephemeral and must never be serialized
    // into `SceneClockWire` or survive round-tripping across restarts.
    clock.set_auto_stream_paused(true);

    let w = SceneClockWire::from(&clock);
    let j = serde_json::to_string(&w).unwrap();
    assert!(
        !j.contains("auto_stream_paused"),
        "ephemeral auto_stream_paused must not appear in serialized SceneClockWire JSON: {j}"
    );
    let b: SceneClockWire = serde_json::from_str(&j).unwrap();
    let restored = SceneClock::from(&b);
    assert!(!restored.auto_stream_paused());
    assert_eq!(restored.active_unix_secs(), clock.active_unix_secs());
    assert_eq!(restored.mode(), clock.mode());
    assert_eq!(restored.comparison(), clock.comparison());

    let nd = NodataOverride::Value(-9999.0);
    let j = serde_json::to_string(&nd).unwrap();
    let b: NodataOverride = serde_json::from_str(&j).unwrap();
    assert_eq!(b, NodataOverride::Value(-9999.0));

    // Forward-compat unknown mode degrades to Source.
    let unknown: NodataOverride =
        serde_json::from_str(r#"{"mode":"future_range","min":0}"#).unwrap();
    assert_eq!(unknown, NodataOverride::Source);
}

#[test]
fn empty_and_partial_scene_clock_wire_fall_back_to_recent_live_never_2024() {
    let expected_live = UtcDate::today_utc().add_days(-2);

    // 1. Completely empty `{}` falls back to `SceneClock::recent_live()` (`today - 2d`, 14d composite).
    let empty_wire: SceneClockWire = serde_json::from_str("{}").unwrap();
    let from_empty = SceneClock::from(&empty_wire);
    assert!(
        (from_empty.active_date().days_since(expected_live)).abs() <= 1,
        "empty SceneClockWire must boot on recent_live(), got {}",
        from_empty.active_date_iso()
    );
    assert_ne!(from_empty.active_date_iso(), "2024-07-01");
    assert_eq!(
        from_empty.mode(),
        SceneTemporalMode::CloudFreeComposite { window_days: 14 }
    );

    // 2. Partial wire with only explicit mode keeps `recent_live()` date + requested mode.
    let mode_only: SceneClockWire =
        serde_json::from_str(r#"{"mode":{"mode":"single_pass"}}"#).unwrap();
    let from_mode_only = SceneClock::from(&mode_only);
    assert!((from_mode_only.active_date().days_since(expected_live)).abs() <= 1);
    assert_eq!(from_mode_only.mode(), SceneTemporalMode::SinglePass);

    // 3. Unknown future mode falls back cleanly to `recent_live()`'s composite mode.
    let future_mode: SceneClockWire =
        serde_json::from_str(r#"{"mode":{"mode":"future_ai_blend","k":3}}"#).unwrap();
    let from_future = SceneClock::from(&future_mode);
    assert_eq!(
        from_future.mode(),
        SceneTemporalMode::CloudFreeComposite { window_days: 14 }
    );

    // 4. Corrupt primitive mode MUST still fail deserialization.
    assert!(serde_json::from_str::<SceneClockWire>(r#"{"mode":123}"#).is_err());
    assert!(serde_json::from_str::<SceneClockWire>(r#"{"mode":"single_pass"}"#).is_err());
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
