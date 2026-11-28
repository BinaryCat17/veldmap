use std::path::PathBuf;

use super::epoch::TimelineEpochState;
use super::*;

fn make_dummy_epoch(date: &str, cloud: Option<f32>) -> TimelineEpochSpec {
    TimelineEpochSpec {
        label: format!("scene_{date}"),
        date_label: date.to_owned(),
        sort_key: format!("0:{date}"),
        cloud_cover: cloud,
        source: TimelineEpochSourceSpec::LocalSingle {
            path: PathBuf::from(format!("{date}.tif")),
            crs_override: None,
        },
    }
}

#[test]
fn cloud_filter_and_adjacent_prefetch_indices_skip_cloudy_epochs() {
    let req = TimelineOpenRequest {
        recipe_preset: Some(BandMathPreset::Ndvi),
        active_idx: Some(2),
        max_cloud_cover: Some(20.0),
        fly_to: false,
        ..TimelineOpenRequest::new_default(
            "Test Timeline".to_owned(),
            vec![
                make_dummy_epoch("2024-05-01", Some(5.0)),
                make_dummy_epoch("2024-05-15", Some(80.0)), // filtered out under <=20%
                make_dummy_epoch("2024-06-01", Some(10.0)),
                make_dummy_epoch("2024-06-15", Some(15.0)),
            ],
        )
    };
    let mut tl = TimelineLayerData::from_request(req);
    assert_eq!(tl.filtered_indices(), vec![0, 2, 3]);
    assert_eq!(tl.active_idx, 2);
    // Adjacent filtered epochs around 2 are 0 (skipping cloudy 1) and 3!
    assert_eq!(tl.adjacent_prefetch_indices(), [Some(0), Some(3)]);

    // Stepping backwards from 2 skips cloudy index 1 and lands on 0.
    assert!(tl.step_epoch(-1));
    assert_eq!(tl.active_idx, 0);
    assert_eq!(tl.adjacent_prefetch_indices(), [None, Some(2)]);

    // Switching to ScalarDiff picks a distinct filtered ref_idx (2 != 0).
    assert!(tl.set_compare_mode(TimelineCompareMode::ScalarDiff { ref_idx: 0 }));
    assert_eq!(tl.compare, TimelineCompareMode::ScalarDiff { ref_idx: 2 });

    // Scrubbing active_idx onto ref_idx swaps ref_idx to previous active_idx
    // so `active_idx != ref_idx` stays invariant.
    assert!(tl.set_active_epoch(2));
    assert_eq!(tl.active_idx, 2);
    assert_eq!(tl.compare, TimelineCompareMode::ScalarDiff { ref_idx: 0 });

    // Tightening cloud filter leaves only epoch 0 (5%) -> compare gracefully
    // falls back to Single and active_idx snaps to 0.
    assert!(tl.set_cloud_filter(Some(8.0)));
    assert_eq!(tl.filtered_indices(), vec![0]);
    assert_eq!(tl.active_idx, 0);
    assert_eq!(tl.compare, TimelineCompareMode::Single);

    // Retrying a Failed epoch resets it to Unloaded.
    tl.epochs[1].state = TimelineEpochState::Failed("network error".to_owned());
    assert!(tl.retry_epoch(1));
    assert!(matches!(tl.epochs[1].state, TimelineEpochState::Unloaded));

    // Recording a seen SourceId ensures `all_source_ids` retains evicted sources
    // while `has_source` only reports currently ready epochs.
    let evicted_src = SourceId::new(777);
    tl.seen_source_ids.push(evicted_src);
    assert!(tl.all_source_ids().contains(&evicted_src));
    assert!(!tl.has_source(evicted_src));
}
