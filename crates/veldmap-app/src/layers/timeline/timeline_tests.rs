use std::path::PathBuf;

use veldmap_core::clock::UtcDate;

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

    // SceneClock date synchronization snaps to the nearest filtered epoch.
    assert!(tl.sync_to_scene_date(UtcDate::new(2024, 6, 12).expect("date")));
    assert_eq!(tl.active_idx, 3);
    assert_eq!(
        tl.date_bounds(),
        Some((
            UtcDate::new(2024, 5, 1).expect("min"),
            UtcDate::new(2024, 6, 15).expect("max"),
        ))
    );

    // Tightening cloud filter leaves only epoch 0 (5%) -> compare gracefully
    // falls back to Single and active_idx snaps to 0.
    assert!(tl.set_cloud_filter(Some(8.0)));
    assert_eq!(tl.filtered_indices(), vec![0]);
    assert_eq!(tl.active_idx, 0);
    assert_eq!(tl.compare, TimelineCompareMode::Single);

    // Retrying a Failed epoch resets it to Unloaded.
    tl.slots
        .insert_failed_for_test(1, "network error".to_owned());
    assert!(tl.retry_epoch(1));
    assert!(tl.slots.is_unloaded(&1));

    // Recording a seen SourceId retains evicted sources in both `all_source_ids`
    // and `has_source` (O(1) HashSet lookup, preventing premature warm-tile purge
    // when sibling layers sharing a source are removed).
    let evicted_src = SourceId::new(777);
    tl.slots.record_seen_source(evicted_src);
    assert!(tl.all_source_ids().contains(&evicted_src));
    assert!(tl.has_source(evicted_src));
}

#[test]
fn evicting_band_stats_owner_epoch_cancels_and_unblocks_loading_style() {
    use std::sync::Arc;
    use veldmap_core::budget::MemoryBudget;
    use veldmap_core::io::testing::MemoryByteSource;
    use veldmap_core::tile::{BandKey, PixelFormat, SourceFingerprint};
    use veldmap_raster::test_support::build_tiled_f32_epsg4326_point_cog_bytes;
    use veldmap_raster::{RasterSource, TiffSource, frame_from_description, stream_spec_for_band};

    use crate::layers::asset::{GeoBinding, LayerOrigin, RasterAsset};
    use crate::layers::style::LayerStyle;

    let make_single = |tag: u8| -> (SceneContent, LayerStyle) {
        let budget = MemoryBudget::default();
        let cancel = CancelToken::new();
        let bytes = build_tiled_f32_epsg4326_point_cog_bytes(47, 10, 256, 256, |_, _| 42.0)
            .expect("build cog");
        let byte_src: Arc<dyn veldmap_core::io::ByteSource> =
            Arc::new(MemoryByteSource::new(bytes.into()));
        let mut digest = [0u8; 32];
        digest[0] = tag;
        let tiff = Arc::new(
            TiffSource::open(
                byte_src,
                SourceFingerprint::from_digest(digest),
                &budget,
                &cancel,
            )
            .expect("open tiff"),
        );
        let src: Arc<dyn RasterSource> = tiff;
        let desc = src.description();
        let frame = frame_from_description(desc).expect("frame");
        let spec = stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float);
        let meta = src.pyramid_meta(spec).expect("meta");
        let geo = GeoBinding::new(
            frame,
            desc.width,
            desc.height,
            meta.max_level(),
            None,
            u64::from(tag) + 1,
        );
        let asset = RasterAsset::new(
            format!("epoch_{tag}"),
            LayerOrigin::Local {
                path: PathBuf::from(format!("epoch_{tag}.tif")),
            },
            Arc::clone(&src),
            geo,
            meta,
        );
        let active_spec = asset.meta().spec;
        let style = LayerStyle::new(src.as_ref(), active_spec, active_spec, None);
        (SceneContent::Single(Box::new(asset)), style)
    };

    let total_epochs = MAX_OPEN_TIMELINE_EPOCHS + 2;
    let req = TimelineOpenRequest {
        active_idx: Some(0),
        fly_to: false,
        ..TimelineOpenRequest::new_default(
            "Single Raster Timeline".to_owned(),
            (0..total_epochs)
                .map(|i| make_dummy_epoch(&format!("2024-05-{:02}", i + 1), None))
                .collect(),
        )
    };
    let mut tl = TimelineLayerData::from_request(req);
    let parent_cancel = CancelToken::new();

    // Open epoch 0 and start an in-flight BandStats job owned by epoch 0.
    let seq0 = 1u64;
    let _ = tl
        .slots
        .begin_load(0, seq0, &parent_cancel)
        .expect("load 0");
    let (c0, s0) = make_single(10);
    tl.complete_epoch_open(
        0,
        seq0,
        TimelineEpochComplete::Ready(Box::new(ReadyTimelineEpoch {
            content: c0,
            initial_single_style: Some(s0),
            initial_band_math_style: None,
        })),
    );
    let stats_cancel = CancelToken::new();
    tl.begin_active_stats_job(99, stats_cancel.clone());
    assert!(
        tl.single_layer_style()
            .expect("style")
            .scientific()
            .is_loading()
    );
    assert!(!stats_cancel.is_cancelled());

    // Scrub far away and fill `MAX_OPEN_TIMELINE_EPOCHS` distinct ready slots
    // (epochs 2..total_epochs) so unpinned epoch 0 is LRU-evicted.
    assert!(tl.set_active_epoch(total_epochs - 1));
    for idx in 2..total_epochs {
        let seq = (idx as u64) + 10;
        let _ = tl
            .slots
            .begin_load(idx, seq, &parent_cancel)
            .expect("load idx");
        let (content, style) = make_single(10 + idx as u8);
        tl.complete_epoch_open(
            idx,
            seq,
            TimelineEpochComplete::Ready(Box::new(ReadyTimelineEpoch {
                content,
                initial_single_style: Some(style),
                initial_band_math_style: None,
            })),
        );
    }

    assert!(tl.epoch_content(0).is_none(), "epoch 0 must be LRU-evicted");
    assert!(
        stats_cancel.is_cancelled(),
        "evicting the stats-owner epoch must cancel its in-flight BandStats token"
    );
    let sci = tl.single_layer_style().expect("style").scientific();
    assert!(
        !sci.is_loading() && sci.needs_stats(),
        "shared single_layer_style must reset out of Loading so active epoch can request stats"
    );
}
