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
fn scene_clock_and_nodata_wire_roundtrip_uses_clean_iso_dates() {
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
    assert!(
        !j.contains("unix_secs"),
        "SceneClockWire must not emit opaque unix_secs integers: {j}"
    );
    assert!(j.contains(r#""active_date":"2025-08-15""#), "json={j}");
    assert!(
        j.contains(r#""compare_dates":{"a":"2025-06-01","b":"2025-08-15"}"#),
        "json={j}"
    );

    let b: SceneClockWire = serde_json::from_str(&j).unwrap();
    let restored = SceneClock::from(&b);
    assert!(!restored.auto_stream_paused());
    assert_eq!(restored.active_date(), clock.active_date());
    assert_eq!(restored.mode(), clock.mode());
    assert_eq!(restored.comparison(), clock.comparison());

    // Default 14-day cloud-free composite omits `mode` for lean JSON and restores identically.
    let mut live_clock = SceneClock::from_utc_date(UtcDate::new(2025, 9, 10).unwrap());
    live_clock.set_mode(SceneTemporalMode::cloud_free_composite(14));
    let live_wire = SceneClockWire::from(&live_clock);
    let live_json = serde_json::to_string(&live_wire).unwrap();
    assert_eq!(live_json, r#"{"active_date":"2025-09-10"}"#);
    let live_restored =
        SceneClock::from(&serde_json::from_str::<SceneClockWire>(&live_json).unwrap());
    assert_eq!(live_restored.active_date(), live_clock.active_date());
    assert_eq!(live_restored.mode(), live_clock.mode());
    assert_eq!(live_restored.comparison(), None);

    // Explicit SinglePass persists its mode and round-trips cleanly.
    let single_clock = SceneClock::from_utc_date(UtcDate::new(2025, 9, 10).unwrap());
    let single_json = serde_json::to_string(&SceneClockWire::from(&single_clock)).unwrap();
    let single_restored =
        SceneClock::from(&serde_json::from_str::<SceneClockWire>(&single_json).unwrap());
    assert_eq!(single_restored.mode(), SceneTemporalMode::SinglePass);

    let nd = NodataOverride::Value(-9999.0);
    let j = serde_json::to_string(&nd).unwrap();
    let b: NodataOverride = serde_json::from_str(&j).unwrap();
    assert_eq!(b, NodataOverride::Value(-9999.0));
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

    // 3. Malformed mode MUST fail deserialization cleanly.
    assert!(serde_json::from_str::<SceneClockWire>(r#"{"mode":123}"#).is_err());
    assert!(serde_json::from_str::<SceneClockWire>(r#"{"mode":"single_pass"}"#).is_err());
}
