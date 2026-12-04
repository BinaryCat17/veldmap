use super::{
    DEFAULT_COMPOSITE_WINDOW_DAYS, DEFAULT_SCENE_DATE, MAX_COMPOSITE_WINDOW_DAYS,
    MIN_COMPOSITE_WINDOW_DAYS, SECONDS_PER_DAY, SceneClock, SceneEpochComparison,
    SceneTemporalMode, UtcDate, civil_from_days, days_from_civil, days_in_month, is_leap_year,
    nearest_date_index,
};

#[test]
fn civil_date_round_trips_across_leap_years_and_centuries() {
    assert!(!is_leap_year(1900));
    assert!(is_leap_year(2000));
    assert!(is_leap_year(2024));
    assert!(!is_leap_year(2025));
    assert!(!is_leap_year(2100));

    assert_eq!(days_in_month(2024, 2), 29);
    assert_eq!(days_in_month(2025, 2), 28);
    assert_eq!(days_in_month(2025, 4), 30);
    assert_eq!(days_in_month(2025, 13), 0);

    let samples = [
        (1970, 1, 1, 0),
        (1970, 1, 2, 1),
        (2000, 2, 29, 11_016),
        (2000, 3, 1, 11_017),
        (2024, 2, 29, 19_782),
        (2024, 7, 1, 19_905),
        (2100, 12, 31, 47_846),
    ];
    for (y, m, d, expected_days) in samples {
        let days = days_from_civil(y, m, d);
        assert_eq!(days, expected_days, "days_from_civil({y}-{m}-{d})");
        assert_eq!(
            civil_from_days(days),
            (y as i32, m as u8, d as u8),
            "civil_from_days({days})"
        );
    }
}

#[test]
fn utc_date_parsing_formatting_and_arithmetic() {
    let d = UtcDate::parse_iso("2024-02-29").expect("valid leap date");
    assert_eq!(d.year(), 2024);
    assert_eq!(d.month(), 2);
    assert_eq!(d.day(), 29);
    assert_eq!(d.format_iso(), "2024-02-29");
    assert_eq!(d.to_string(), "2024-02-29");

    // Accepts RFC-3339 timestamp prefix.
    let from_rfc = UtcDate::parse_iso("2024-02-29T10:30:00Z").expect("valid rfc3339");
    assert_eq!(from_rfc, d);

    // Rejects non-leap Feb 29, signed digits, bad separators, and trailing garbage.
    assert!(UtcDate::parse_iso("2025-02-29").is_none());
    assert!(UtcDate::parse_iso("2024-+7-+1").is_none());
    assert!(UtcDate::parse_iso("+024-07-01").is_none());
    assert!(UtcDate::parse_iso("2024/02/29").is_none());
    assert!(UtcDate::parse_iso("2024-02-29x").is_none());
    assert!(UtcDate::parse_iso("1969-12-31").is_none());
    assert!(UtcDate::parse_iso("2101-01-01").is_none());

    assert_eq!(d.add_days(1), UtcDate::new(2024, 3, 1).expect("2024-03-01"));
    assert_eq!(
        d.add_days(-1),
        UtcDate::new(2024, 2, 28).expect("2024-02-28")
    );
    assert_eq!(d.add_days(366).days_since(d), 366);

    let unix = d.to_unix_secs_noon();
    assert_eq!(unix % SECONDS_PER_DAY, SECONDS_PER_DAY / 2);
    assert_eq!(UtcDate::from_unix_secs(unix), d);

    // Clamping at extreme unix/day boundaries never panics or wraps.
    let min = UtcDate::new(1970, 1, 1).expect("min");
    let max = UtcDate::new(2100, 12, 31).expect("max");
    assert_eq!(min.add_days(-50), min);
    assert_eq!(min.add_days(i64::MIN), min);
    assert_eq!(max.add_days(50), max);
    assert_eq!(max.add_days(i64::MAX), max);
    assert_eq!(UtcDate::from_unix_secs(i64::MIN), min);
    assert_eq!(UtcDate::from_unix_secs(-1), min);
    assert_eq!(UtcDate::from_unix_secs(i64::MAX), max);
}

#[test]
fn scene_clock_state_transitions_and_provenance_modes() {
    // Runtime `SceneClock::default()` must always boot on `recent_live()` (never `2024-07-01`).
    let runtime_default = SceneClock::default();
    let expected_live = UtcDate::today_utc().add_days(-2);
    assert!(
        (runtime_default.active_date().days_since(expected_live)).abs() <= 1,
        "SceneClock::default() must track today - 2d, got {}",
        runtime_default.active_date_iso()
    );
    assert_eq!(
        runtime_default.mode(),
        SceneTemporalMode::CloudFreeComposite {
            window_days: DEFAULT_COMPOSITE_WINDOW_DAYS,
        }
    );

    let mut clock = SceneClock::from_utc_date(DEFAULT_SCENE_DATE);
    assert_eq!(clock.active_date(), DEFAULT_SCENE_DATE);
    assert_eq!(clock.active_date_iso(), "2024-07-01");
    assert_eq!(clock.mode(), SceneTemporalMode::SinglePass);
    assert!(clock.mode().is_single_pass());
    assert_eq!(clock.mode().window_days(), None);
    assert!(clock.comparison().is_none());
    assert!(!clock.auto_stream_paused());

    assert!(!clock.set_active_date(DEFAULT_SCENE_DATE));
    assert!(clock.step_days(5));
    assert_eq!(clock.active_date_iso(), "2024-07-06");

    assert!(clock.set_mode(SceneTemporalMode::CloudFreeComposite { window_days: 0 }));
    assert_eq!(
        clock.mode(),
        SceneTemporalMode::CloudFreeComposite {
            window_days: MIN_COMPOSITE_WINDOW_DAYS,
        }
    );
    assert!(clock.set_mode(SceneTemporalMode::CloudFreeComposite { window_days: 9999 }));
    assert_eq!(
        clock.mode(),
        SceneTemporalMode::CloudFreeComposite {
            window_days: MAX_COMPOSITE_WINDOW_DAYS,
        }
    );
    assert!(clock.set_mode(SceneTemporalMode::cloud_free_composite(
        DEFAULT_COMPOSITE_WINDOW_DAYS
    )));
    assert_eq!(clock.mode().window_days(), Some(14));

    let a = UtcDate::new(2024, 5, 1).expect("a");
    let b = UtcDate::new(2024, 7, 1).expect("b");
    let comp = SceneEpochComparison::from_dates(a, b);
    assert!(clock.pin_comparison(comp));
    assert!(!clock.pin_comparison(comp));
    assert_eq!(clock.comparison().map(|c| c.epoch_a_date()), Some(a));
    assert_eq!(clock.comparison().map(|c| c.epoch_b_date()), Some(b));

    assert!(clock.swap_comparison());
    assert_eq!(clock.comparison().map(|c| c.epoch_a_date()), Some(b));
    assert_eq!(clock.comparison().map(|c| c.epoch_b_date()), Some(a));
    assert!(clock.clear_comparison());
    assert!(!clock.clear_comparison());

    assert!(clock.set_auto_stream_paused(true));
    assert!(clock.auto_stream_paused());
    assert!(!clock.set_auto_stream_paused(true));
}

#[test]
fn nearest_date_index_prefers_exact_then_closest_with_earlier_tie_break() {
    let d1 = UtcDate::new(2024, 6, 1).expect("d1");
    let d2 = UtcDate::new(2024, 6, 11).expect("d2");
    let d3 = UtcDate::new(2024, 6, 20).expect("d3");
    let dates = [None, Some(d1), Some(d2), None, Some(d3)];

    assert_eq!(nearest_date_index(d2, &dates), Some(2));
    // Equidistant between June 1 and June 11 (June 6 -> 5 days each): prefers <= target (June 1).
    let mid = UtcDate::new(2024, 6, 6).expect("mid");
    assert_eq!(nearest_date_index(mid, &dates), Some(1));
    // Closer to June 11 (June 7 -> 4 days vs 6 days).
    let closer_b = UtcDate::new(2024, 6, 7).expect("closer_b");
    assert_eq!(nearest_date_index(closer_b, &dates), Some(2));
    // All undated returns None.
    assert_eq!(nearest_date_index(mid, &[None, None]), None);
}

#[test]
fn recent_live_anchors_two_days_behind_with_14d_cloud_free_composite() {
    let sample_now = UtcDate::new(2026, 6, 10).expect("now").to_unix_secs_noon();
    let live = SceneClock::recent_live_from_unix_secs(sample_now);
    assert_eq!(
        live.active_date(),
        UtcDate::new(2026, 6, 8).expect("two days behind")
    );
    assert_eq!(
        live.mode(),
        SceneTemporalMode::CloudFreeComposite {
            window_days: DEFAULT_COMPOSITE_WINDOW_DAYS,
        }
    );
    assert!(live.comparison().is_none());
    assert!(!live.auto_stream_paused());

    // Live wall-clock helper agrees with `today_utc().add_days(-2)`.
    let real_live = SceneClock::recent_live();
    let expected = UtcDate::today_utc().add_days(-2);
    assert!((real_live.active_date().days_since(expected)).abs() <= 1);
    assert_eq!(
        real_live.mode(),
        SceneTemporalMode::CloudFreeComposite { window_days: 14 }
    );
}
