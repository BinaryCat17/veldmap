use eframe::egui;
use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};
use veldmap_core::domain::QaMaskSchema;
use veldmap_core::expr::DiffSign;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, TileStreamSpec};

use crate::colormap::ColormapId;
use crate::layers::{
    BandMathSummary, CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicSummary,
    CatalogStreamKind, LayerId, LayerSummary, LayerSummaryKind, SingleRasterSummary, TrackKind,
};
use crate::storage::settings::BasemapSelection;
use crate::ui::hud::provenance::{format_provenance_pill, show_provenance_pill};
use crate::ui::shell::SafeViewportInsets;
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    base_layer_summary, base_single_raster_summary, find_text_rect, output_contains_text,
};

use super::*;

fn sample_catalog_layer(
    id: LayerId,
    lens: CatalogMosaicLens,
    too_coarse: bool,
    diff_sign: DiffSign,
    has_comparison: bool,
    compare: CatalogMosaicCompareMode,
) -> LayerSummary {
    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");
    let label = lens.label();
    LayerSummary {
        is_remote: true,
        source_pixel_size_m: Some((10.0, 10.0)),
        crs_label: "MGRS UTM (Live STAC)".to_owned(),
        sample_info: "Live S2".to_owned(),
        ..base_layer_summary(
            id,
            "Sentinel-2 L2A Live Mosaic",
            LayerSummaryKind::CatalogMosaic(Box::new(CatalogMosaicSummary {
                sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
                lens,
                active_stream_kind: (!too_coarse)
                    .then(|| CatalogStreamKind::BandMath("ndvi".to_owned())),
                too_coarse,
                required_mpp: 150.0,
                visible_mgrs_count: 1,
                max_tiles: 6,
                visible_open_scenes: usize::from(!too_coarse),
                loading_scenes: 0,
                discovering_pages: 0,
                hydrating_items: 0,
                failed_scenes: 0,
                max_cloud_cover: 35.0,
                compare,
                has_clock_comparison: has_comparison,
                epoch_a_date: has_comparison.then(|| "2024-07-05".to_owned()),
                epoch_b_date: "2024-07-15".to_owned(),
                temporal_mode: SceneTemporalMode::SinglePass,
                discovered_ticks: vec![(d1, Some(4.0)), (d2, Some(28.0)), (d3, Some(72.0))],
                winning_center_date: Some(d2),
                band_math: BandMathSummary {
                    width: 0,
                    height: 0,
                    is_scalar: true,
                    formula_display: "(b0 - b1) / (b0 + b1)".to_owned(),
                    diff_sign,
                    recipe_label: label,
                    colormap: ColormapId::RdYlGn,
                    invert_colormap: false,
                    stretch_min: -0.2,
                    stretch_max: 0.9,
                    rgb_min: [0.0; 3],
                    rgb_max: [0.3; 3],
                    rgb_gamma: 1.0,
                    has_qa: true,
                    qa_schema: QaMaskSchema::sentinel2_scl(),
                    qa_mask_enabled: true,
                    qa_mask_bits: QaMaskSchema::sentinel2_scl().default_masked_bits(),
                    inputs: Vec::new(),
                    qa_label: Some("Sentinel-2 SCL".to_owned()),
                    unit_warning: None,
                },
                diff_colormap: ColormapId::RdBu,
                diff_invert_colormap: false,
                diff_stretch_min: -0.5,
                diff_stretch_max: 0.8,
                last_error: None,
            })),
        )
    }
}

fn sample_local_ortho(id: LayerId) -> LayerSummary {
    let spec = TileStreamSpec::new(BandKey::Display, PixelFormat::Rgba8UnormSrgb, 0, 0);
    LayerSummary {
        source_pixel_size_m: Some((0.05, 0.05)),
        crs_label: "EPSG:32637".to_owned(),
        sample_info: "3 ch, U8".to_owned(),
        ..base_layer_summary(
            id,
            "drone_5cm.tif",
            LayerSummaryKind::SingleRaster(SingleRasterSummary {
                width: 4096,
                height: 4096,
                ..base_single_raster_summary("drone_5cm.tif", spec, TrackKind::Display)
            }),
        )
    }
}

#[test]
fn timeline_visibility_is_strictly_contextual_to_temporal_layers_or_gibs_viirs() {
    let local_only = vec![sample_local_ortho(LayerId::from_raw_for_test(1))];
    assert!(!should_show_timeline(
        &[],
        BasemapSelection::BundledBlueMarble
    ));
    assert!(!should_show_timeline(
        &local_only,
        BasemapSelection::EoxSentinel2Cloudless
    ));
    assert!(should_show_timeline(&[], BasemapSelection::NasaGibsViirs));

    let s2 = vec![sample_catalog_layer(
        LayerId::from_raw_for_test(2),
        CatalogMosaicLens::analytical("ndvi"),
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    assert!(should_show_timeline(
        &s2,
        BasemapSelection::BundledBlueMarble
    ));
}

#[test]
fn provenance_pill_hidden_on_static_basemap_and_handles_coarse_normal_submetre() {
    assert!(
        format_provenance_pill(100.0, &[]).is_none(),
        "provenance pill must stay hidden on static basemaps"
    );

    let cm_id = LayerId::from_raw_for_test(1);

    let coarse = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("ndvi"),
        true,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    let msg_coarse = format_provenance_pill(400.0, &coarse).expect("coarse pill");
    assert_eq!(msg_coarse.primary, "Zoom in to stream 10 m NDVI");
    assert!(msg_coarse.is_warn);
    assert!(msg_coarse.scale_hint.is_none());

    let active = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("ndvi"),
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    let msg_normal = format_provenance_pill(10.0, &active).expect("normal pill");
    assert_eq!(msg_normal.primary, "10 m Sentinel-2 · 2024-07-15");
    assert_eq!(msg_normal.lens_badge.as_deref(), Some("NDVI"));
    assert!(msg_normal.scale_hint.is_none());
    assert!(!msg_normal.is_warn);

    let msg_mismatch = format_provenance_pill(0.4, &active).expect("mismatch pill");
    assert_eq!(msg_mismatch.primary, "10 m Sentinel-2 · 2024-07-15");
    assert!(msg_mismatch.scale_hint.is_some());
    assert!(msg_mismatch.is_warn);

    let mut stacked = active;
    stacked.push(sample_local_ortho(LayerId::from_raw_for_test(2)));
    let msg_local = format_provenance_pill(0.4, &stacked).expect("local ortho pill");
    assert!(!msg_local.is_warn);
    assert!(msg_local.scale_hint.is_none());
    assert!(msg_local.primary.contains("drone_5cm.tif"));
}

#[test]
fn floating_timeline_and_provenance_pill_smoke_and_collision_avoidance() {
    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");
    let cm_id = LayerId::from_raw_for_test(5);
    let nbr_layers = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("nbr"),
        false,
        DiffSign::PreMinusPost,
        true,
        CatalogMosaicCompareMode::EpochSwipe,
    )];
    let ctx_proj = project_timeline_context(&nbr_layers);
    assert_eq!(ctx_proj.ticks.len(), 3);
    assert_eq!(ctx_proj.diff_sign, DiffSign::PreMinusPost);
    assert_eq!(ctx_proj.diff_label, "dNBR (A−B)");

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
        let safe = SafeViewportInsets {
            left: 0.0,
            right: 58.0,
            top: 54.0,
            bottom: 0.0,
        }
        .safe_rect(vp_rect);
        let mut clock = SceneClock::from_utc_date(d2);
        clock.set_mode(SceneTemporalMode::SinglePass);
        let mut state = TimelineState::default();

        let settled = harness.run_two_frames(|ui| {
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
        });
        assert!(settled.value.0.is_empty());
        assert_finite_panel_rect(settled.value.1, viewport);

        // Clicking Single Pass pill switches to Cloud-Free 14d.
        let mode_act = harness.click_text("Single Pass · 2024-07-15", |ui| {
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
            .0
            .into_iter()
            .next()
        });
        assert_eq!(
            mode_act,
            Some(TimelineAction::SetMode(
                SceneTemporalMode::cloud_free_composite(14)
            ))
        );

        // Clicking Compare A↔B emits ToggleCompare.
        let cmp_act = harness.click_text("Compare A↔B", |ui| {
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
            .0
            .into_iter()
            .next()
        });
        assert_eq!(cmp_act, Some(TimelineAction::ToggleCompare));

        // With pinned A↔B comparison on NBR (PreMinusPost), clicking "dNBR (A−B)" emits ScalarDiff.
        let mut cmp_clock = clock;
        cmp_clock.pin_comparison(SceneEpochComparison::from_dates(d1, d2));
        let diff_act = harness.click_text("dNBR (A−B)", |ui| {
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock: cmp_clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
            .0
            .into_iter()
            .next()
        });
        assert_eq!(
            diff_act,
            Some(TimelineAction::SetCompareChoice(
                TimelineCompareChoice::ScalarDiff
            ))
        );

        // Provenance pill shifts below an encroaching Mode Pill.
        let encroaching_mode_pill =
            egui::Rect::from_min_max(egui::pos2(80.0, 54.0), egui::pos2(520.0, 88.0));
        let prov = harness.run_two_frames(|ui| {
            show_provenance_pill(
                ui.ctx(),
                vp_rect,
                safe,
                Some(encroaching_mode_pill),
                10.0,
                &nbr_layers,
            )
        });
        let prov_rect = prov.value.expect("provenance pill must render for S2");
        assert!(
            prov_rect.top() >= encroaching_mode_pill.bottom() + 5.0,
            "provenance pill ({prov_rect:?}) must shift below encroaching mode pill ({encroaching_mode_pill:?})"
        );
        let cmp_prov = format_provenance_pill(10.0, &nbr_layers).expect("compare provenance");
        assert_eq!(cmp_prov.primary, "Compare A↔B · 2024-07-05 vs 2024-07-15");

        // When Compare A↔B is active on clock, Timeline Row 1 shows "Compare A↔B"
        // instead of contradictory "Single Pass · YYYY-MM-DD".
        let cmp_settled = harness.run_two_frames(|ui| {
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock: cmp_clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
        });
        assert!(!output_contains_text(
            &cmp_settled.output.shapes,
            "Single Pass ·"
        ));
    }
}

#[test]
fn visible_timeline_takes_precedence_over_hidden_catalog_mosaic_and_zero_day_track_stays_clamped() {
    use crate::layers::{TimelineEpochLoadState, TimelineEpochSummary, TimelineSummary};

    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let cm_id = LayerId::from_raw_for_test(10);
    let tl_id = LayerId::from_raw_for_test(20);

    let mut hidden_catalog = sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("ndvi"),
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    );
    hidden_catalog.visible = false;

    let hidden_only = project_timeline_context(&[hidden_catalog.clone()]);
    assert_eq!(hidden_only.active_temporal_layer, Some((cm_id, true)));
    assert_eq!(hidden_only.winning_center_date, None);

    let visible_timeline = LayerSummary {
        source_pixel_size_m: Some((0.5, 0.5)),
        crs_label: "EPSG:32637".to_owned(),
        sample_info: "3 ch, U8".to_owned(),
        ..base_layer_summary(
            tl_id,
            "Local Folder Timeline",
            LayerSummaryKind::Timeline(Box::new(TimelineSummary {
                width: Some(1024),
                height: Some(1024),
                epochs: vec![
                    TimelineEpochSummary {
                        label: "2024-07-05".to_owned(),
                        date_label: "2024-07-05".to_owned(),
                        cloud_cover: None,
                        load_state: TimelineEpochLoadState::Ready,
                        error: None,
                    },
                    TimelineEpochSummary {
                        label: "2024-07-15".to_owned(),
                        date_label: "2024-07-15".to_owned(),
                        cloud_cover: None,
                        load_state: TimelineEpochLoadState::Ready,
                        error: None,
                    },
                ],
                filtered_indices: vec![0, 1],
                active_idx: 1,
                compare: TimelineCompareMode::EpochSwipe { ref_idx: 0 },
                max_cloud_cover: None,
                has_cloud_cover_data: false,
                supports_scalar_diff: false,
                supports_cross_fade: true,
                diff_colormap: ColormapId::RdBu,
                diff_invert_colormap: false,
                diff_stretch_min: -0.5,
                diff_stretch_max: 0.5,
                band_math: None,
                scientific: None,
                categorical: None,
                is_display: true,
                nodata_override: NodataOverride::Source,
                source_nodata: None,
            })),
        )
    };
    let projected = project_timeline_context(&[visible_timeline, hidden_catalog]);
    assert_eq!(projected.active_temporal_layer, Some((tl_id, false)));
    assert_eq!(projected.compare_choice, TimelineCompareChoice::EpochSwipe);
    assert_eq!(projected.winning_center_date, None);

    let rect = egui::Rect::from_min_max(egui::pos2(10.0, 0.0), egui::pos2(210.0, 18.0));
    assert!((date_to_track_x(d1, d1, 0, rect) - rect.center().x).abs() < 1e-4);
    assert_eq!(track_x_to_date(rect.left(), d1, 0, rect), d1);
    assert_eq!(track_x_to_date(rect.right(), d1, 0, rect), d1);
    assert_ne!(
        track_x_to_date(rect.right(), d1, d2.days_since(d1), rect),
        d1
    );
}

#[test]
fn timeline_pre_post_focus_and_cloud_free_iso_date_with_no_stray_separator() {
    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");
    let lid = LayerId::from_raw_for_test(14);
    let mut clock = SceneClock::from_utc_date(d3);
    clock.pin_comparison(SceneEpochComparison::from_dates(d1, d3));
    let summaries = vec![sample_catalog_layer(
        lid,
        CatalogMosaicLens::analytical("nbr"),
        false,
        DiffSign::PreMinusPost,
        true,
        CatalogMosaicCompareMode::ScalarDiff,
    )];
    let ctx_proj = project_timeline_context(&summaries);
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let safe = SafeViewportInsets {
        left: 0.0,
        right: 58.0,
        top: 54.0,
        bottom: 0.0,
    }
    .safe_rect(vp_rect);

    let mut harness = HeadlessUiHarness::desktop();
    let mut state = TimelineState::default();
    let _ = harness.click_text("Pre (A) 2024-07-05", |ui| {
        let _ = show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        );
        Some(())
    });
    assert_eq!(state.compare_focus, CompareDateFocus::PreA);

    let step_act = harness.click_text("▶", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
        .0
        .into_iter()
        .next()
    });
    assert_eq!(step_act, Some(TimelineAction::StepEpochAAcquisition(1)));

    // Cloud-Free mode displays active ISO date and expanded shelf has no stray leading separator.
    let mut cf_clock = SceneClock::from_utc_date(d2);
    cf_clock.set_mode(SceneTemporalMode::cloud_free_composite(14));
    let empty_ctx = project_timeline_context(&[]);
    let mut cf_state = TimelineState {
        clouds_and_scenes_open: true,
        ..TimelineState::default()
    };
    let settled = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock: cf_clock,
                date_range: (d1, d3),
                context: &empty_ctx,
            },
            &mut cf_state,
        )
        .1
    });
    assert_finite_panel_rect(settled.value, VIEWPORT_DESKTOP);
    assert!(
        output_contains_text(&settled.output.shapes, "Cloud-Free (14d) · 2024-07-15"),
        "Cloud-Free provenance pill must display active ISO date"
    );
    let window_rect =
        find_text_rect(&settled.output.shapes, "Window").expect("Window label in expanded shelf");
    let has_leading_sep = settled.output.shapes.iter().any(|cs| {
        if let egui::Shape::LineSegment { points, .. } = cs.shape {
            let is_vertical =
                (points[0].x - points[1].x).abs() < 1.0 && (points[0].y - points[1].y).abs() >= 6.0;
            let same_row = points[0].y.min(points[1].y) <= window_rect.center().y
                && points[0].y.max(points[1].y) >= window_rect.center().y;
            is_vertical && same_row && points[0].x < window_rect.left()
        } else {
            false
        }
    });
    assert!(
        !has_leading_sep,
        "expanded Clouds & Scenes shelf must not paint a stray leading separator before Window"
    );
}
