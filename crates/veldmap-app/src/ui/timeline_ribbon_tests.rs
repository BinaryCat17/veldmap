use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};
use veldmap_core::domain::QaMaskSchema;
use veldmap_core::expr::DiffSign;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, TileStreamSpec};

use crate::colormap::ColormapId;
use crate::layers::{
    BandMathSummary, CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicSummary,
    CatalogStreamKind, LayerId, LayerSummary, LayerSummaryKind, SingleRasterSummary, TrackKind,
};
use crate::ui::resolution_hud::{
    ResolutionHudInputs, format_resolution_hud, show_resolution_metered_hud,
};
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    base_layer_summary, base_single_raster_summary, output_contains_text,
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
fn format_resolution_hud_handles_too_coarse_normal_and_submetre_scale_mismatch() {
    let cm_id = LayerId::from_raw_for_test(1);

    // 1. Coarse zoom -> "Zoom in to stream 10 m NDVI"
    let coarse = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("ndvi"),
        true,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    let msg_coarse = format_resolution_hud(400.0, &coarse, "NASA GIBS");
    assert_eq!(msg_coarse.primary, "Zoom in to stream 10 m NDVI");
    assert!(msg_coarse.is_warn);
    assert!(msg_coarse.scale_hint.is_none());

    // 2. Normal Sentinel-2 streaming at 10 m/px -> "10 m Sentinel-2 · 2024-07-15"
    let active = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("ndvi"),
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    let msg_normal = format_resolution_hud(10.0, &active, "NASA GIBS");
    assert_eq!(msg_normal.primary, "10 m Sentinel-2 · 2024-07-15");
    assert_eq!(msg_normal.lens_badge.as_deref(), Some("NDVI"));
    assert!(msg_normal.scale_hint.is_none());
    assert!(!msg_normal.is_warn);

    // 3. Sub-metre zoom (< 1 m/px) over Sentinel-2 -> scale-mismatch hint.
    let msg_mismatch = format_resolution_hud(0.4, &active, "NASA GIBS");
    assert_eq!(msg_mismatch.primary, "10 m Sentinel-2 · 2024-07-15");
    assert!(msg_mismatch.scale_hint.is_some());
    assert!(msg_mismatch.is_warn);

    // 4. Local 5 cm orthophoto stacked above Sentinel-2 suppresses scale-mismatch warning.
    let mut stacked = active;
    stacked.push(sample_local_ortho(LayerId::from_raw_for_test(2)));
    let msg_local = format_resolution_hud(0.4, &stacked, "NASA GIBS");
    assert!(!msg_local.is_warn);
    assert!(msg_local.scale_hint.is_none());
    assert!(msg_local.primary.contains("drone_5cm.tif"));
}

#[test]
fn timeline_ribbon_and_hud_pill_headless_smoke_and_actions_at_both_viewports() {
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
    let ctx_proj = project_timeline_ribbon_context(&nbr_layers);
    assert_eq!(ctx_proj.ticks.len(), 3);
    assert_eq!(ctx_proj.diff_sign, DiffSign::PreMinusPost);
    assert_eq!(ctx_proj.diff_label, "dNBR (A−B)");

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut clock = SceneClock::from_utc_date(d2);
        clock.set_mode(SceneTemporalMode::SinglePass);
        let mut ribbon_state = TimelineRibbonState::default();

        // 1. Settle Timeline Ribbon and assert finite rect + expected provenance pill.
        let settled = harness.run_two_frames(|ui| {
            let (actions, rect) = show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut ribbon_state,
            );
            (actions, rect)
        });
        assert!(settled.value.0.is_empty());
        assert_finite_panel_rect(settled.value.1, viewport);

        // 2. Clicking "Single Pass · 2024-07-15" switches to Cloud-Free · 14d.
        let mode_act = harness.click_text("Single Pass · 2024-07-15", |ui| {
            let (actions, _) = show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut ribbon_state,
            );
            actions.into_iter().next()
        });
        assert_eq!(
            mode_act,
            Some(TimelineRibbonAction::SetMode(
                SceneTemporalMode::cloud_free_composite(14)
            ))
        );

        // 3. Clicking "Compare A↔B" emits ToggleCompare.
        let cmp_act = harness.click_text("Compare A↔B", |ui| {
            let (actions, _) = show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut ribbon_state,
            );
            actions.into_iter().next()
        });
        assert_eq!(cmp_act, Some(TimelineRibbonAction::ToggleCompare));

        // 4. With pinned A↔B comparison on NBR (PreMinusPost), clicking "dNBR (A−B)" emits ScalarDiff.
        let mut cmp_clock = clock;
        cmp_clock.pin_comparison(SceneEpochComparison::from_dates(d1, d2));
        let diff_act = harness.click_text("dNBR (A−B)", |ui| {
            let (actions, _) = show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock: cmp_clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut ribbon_state,
            );
            actions.into_iter().next()
        });
        assert_eq!(
            diff_act,
            Some(TimelineRibbonAction::SetCompareChoice(
                RibbonCompareChoice::ScalarDiff
            ))
        );

        // 5. Clicking "▸ Clouds & Scenes" expands the cloud filter shelf cleanly.
        let _ = harness.click_text("▸ Clouds & Scenes", |ui| {
            let _ = show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock: cmp_clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut ribbon_state,
            );
            Some(())
        });
        assert!(ribbon_state.clouds_and_scenes_open);
        let expanded = harness.run_two_frames(|ui| {
            let (_, rect) = show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock: cmp_clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut ribbon_state,
            );
            rect
        });
        assert_finite_panel_rect(expanded.value, viewport);
        assert!(output_contains_text(&expanded.output.shapes, "Max cloud"));

        // 6. Resolution / Metered HUD pill renders cleanly and emits SetAutoStreamPaused(true).
        let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
        let hud_settled = harness.run_two_frames(|ui| {
            let (_, rect) = show_resolution_metered_hud(
                ui.ctx(),
                vp_rect,
                ResolutionHudInputs {
                    viewport_mpp: 10.0,
                    layers: &nbr_layers,
                    basemap_label: "NASA GIBS",
                    auto_stream_paused: false,
                    offline_mode: false,
                    offline_locked: false,
                    received_bytes: 12 * 1024 * 1024,
                    swipe_active: false,
                },
            );
            rect
        });
        assert_finite_panel_rect(hud_settled.value, viewport);
        assert!(output_contains_text(
            &hud_settled.output.shapes,
            "10 m Sentinel-2 · 2024-07-15"
        ));

        let pause_act = harness.click_text("Pause / Metered", |ui| {
            let (act, _) = show_resolution_metered_hud(
                ui.ctx(),
                vp_rect,
                ResolutionHudInputs {
                    viewport_mpp: 10.0,
                    layers: &nbr_layers,
                    basemap_label: "NASA GIBS",
                    auto_stream_paused: false,
                    offline_mode: false,
                    offline_locked: false,
                    received_bytes: 12 * 1024 * 1024,
                    swipe_active: false,
                },
            );
            act
        });
        assert_eq!(
            pause_act,
            Some(TimelineRibbonAction::SetAutoStreamPaused(true))
        );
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

    // 1. Hidden CatalogMosaic alone must not override active_date via winning_center_date.
    let hidden_only = project_timeline_ribbon_context(&[hidden_catalog.clone()]);
    assert_eq!(hidden_only.active_temporal_layer, Some((cm_id, true)));
    assert_eq!(hidden_only.winning_center_date, None);

    // 2. Visible Timeline below a hidden CatalogMosaic must win primary temporal selection.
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
    let projected = project_timeline_ribbon_context(&[visible_timeline, hidden_catalog]);
    assert_eq!(projected.active_temporal_layer, Some((tl_id, false)));
    assert_eq!(projected.compare_choice, RibbonCompareChoice::EpochSwipe);
    assert_eq!(projected.winning_center_date, None);

    // 3. Zero-day date span (d1 == d1) centers the tick and never scrubs past d1.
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
fn timeline_ribbon_compact_mode_renders_smaller_and_finite_at_both_viewports() {
    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");
    let lid = LayerId::from_raw_for_test(9);
    let clock = SceneClock::from_utc_date(d2);
    let summaries = vec![sample_catalog_layer(
        lid,
        CatalogMosaicLens::analytical("ndvi"),
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::default(),
    )];
    let ctx_proj = project_timeline_ribbon_context(&summaries);

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut h_full = HeadlessUiHarness::new(viewport);
        let mut s_full = TimelineRibbonState {
            compact: false,
            ..TimelineRibbonState::default()
        };
        let full = h_full.run_two_frames(|ui| {
            show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut s_full,
            )
            .1
        });

        let mut h_compact = HeadlessUiHarness::new(viewport);
        let mut s_compact = TimelineRibbonState {
            compact: true,
            ..TimelineRibbonState::default()
        };
        let compact = h_compact.run_two_frames(|ui| {
            show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut s_compact,
            )
            .1
        });

        let r_full = full.value;
        let r_compact = compact.value;
        assert_finite_panel_rect(r_full, viewport);
        assert_finite_panel_rect(r_compact, viewport);
        assert!(
            r_compact.height() <= r_full.height(),
            "compact ribbon ({}) should not exceed full ribbon ({}) at {viewport:?}",
            r_compact.height(),
            r_full.height()
        );
    }
}

#[test]
fn timeline_ribbon_pre_post_focus_toggle_assigns_epoch_a_directly_at_both_viewports() {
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
    let ctx_proj = project_timeline_ribbon_context(&summaries);

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut state = TimelineRibbonState::default();
        assert_eq!(state.compare_focus, CompareDateFocus::PostB);

        // 1. Settle and verify Pre (A) and Post (B) focus toggles render.
        let settled = harness.run_two_frames(|ui| {
            show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
            .1
        });
        assert_finite_panel_rect(settled.value, viewport);

        // 2. Click "Pre (A) 2024-07-05" to focus Epoch A.
        let _ = harness.click_text("Pre (A) 2024-07-05", |ui| {
            let _ = show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            );
            Some(())
        });
        assert_eq!(state.compare_focus, CompareDateFocus::PreA);

        // 3. Clicking the middle of the tick track (d2 = 2024-07-15) emits SetEpochA(d2)!
        let panel_rect = settled.value;
        let track_click_pos = egui::pos2(panel_rect.center().x, panel_rect.bottom() - 12.0);
        let (press, release) = harness.click_at(track_click_pos, |ui| {
            show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
            .0
        });
        let emitted: Vec<TimelineRibbonAction> =
            press.value.into_iter().chain(release.value).collect();
        assert!(
            emitted.contains(&TimelineRibbonAction::SetEpochA(d2)),
            "clicking middle tick in Pre (A) focus must emit SetEpochA(2024-07-15), got {emitted:?}"
        );

        // 4. Clicking "▶" in Pre (A) focus snaps Epoch A to next acquisition rather than Post B.
        let step_act = harness.click_text("▶", |ui| {
            show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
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
            step_act,
            Some(TimelineRibbonAction::StepEpochAAcquisition(1))
        );

        // 4b. Holding Shift while clicking "▶" steps Epoch A by +1 calendar day.
        let next_rect = crate::ui::test_harness::find_text_rect(&settled.output.shapes, "▶")
            .expect("next step button rect");
        let shift_press = harness.run_frame(
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::SHIFT),
                egui::Event::PointerMoved(next_rect.center()),
                egui::Event::PointerButton {
                    pos: next_rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::SHIFT,
                },
            ],
            |ui| {
                show_timeline_ribbon(
                    ui,
                    TimelineRibbonInputs {
                        clock,
                        date_range: (d1, d3),
                        context: &ctx_proj,
                    },
                    &mut state,
                )
                .0
            },
        );
        let shift_release = harness.run_frame(
            vec![
                egui::Event::PointerMoved(next_rect.center()),
                egui::Event::PointerButton {
                    pos: next_rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::SHIFT,
                },
            ],
            |ui| {
                show_timeline_ribbon(
                    ui,
                    TimelineRibbonInputs {
                        clock,
                        date_range: (d1, d3),
                        context: &ctx_proj,
                    },
                    &mut state,
                )
                .0
            },
        );
        let _ = harness.run_frame(
            vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)],
            |ui| {
                let _ = show_timeline_ribbon(
                    ui,
                    TimelineRibbonInputs {
                        clock,
                        date_range: (d1, d3),
                        context: &ctx_proj,
                    },
                    &mut state,
                );
            },
        );
        let shift_emitted: Vec<TimelineRibbonAction> = shift_press
            .value
            .into_iter()
            .chain(shift_release.value)
            .collect();
        assert!(
            shift_emitted.contains(&TimelineRibbonAction::StepEpochADays(1)),
            "Shift+▶ in Pre (A) focus must emit StepEpochADays(1), got {shift_emitted:?}"
        );

        // 5. Switch back to Post (B) and click middle tick -> emits SetDate(d2).
        let _ = harness.click_text("Post (B) 2024-07-25", |ui| {
            let _ = show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            );
            Some(())
        });
        assert_eq!(state.compare_focus, CompareDateFocus::PostB);
        let (p2, r2) = harness.click_at(track_click_pos, |ui| {
            show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
            .0
        });
        let emitted2: Vec<TimelineRibbonAction> = p2.value.into_iter().chain(r2.value).collect();
        assert!(
            emitted2.contains(&TimelineRibbonAction::SetDate(d2)),
            "clicking middle tick in Post (B) focus must emit SetDate(2024-07-15), got {emitted2:?}"
        );
    }
}

#[test]
fn cloud_free_mode_displays_active_iso_date_and_expanded_shelf_has_no_leading_separator() {
    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");
    let mut clock = SceneClock::from_utc_date(d2);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));
    let empty_ctx = project_timeline_ribbon_context(&[]);
    assert!(empty_ctx.active_temporal_layer.is_none());

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut state = TimelineRibbonState {
            clouds_and_scenes_open: true,
            ..TimelineRibbonState::default()
        };
        let settled = harness.run_two_frames(|ui| {
            show_timeline_ribbon(
                ui,
                TimelineRibbonInputs {
                    clock,
                    date_range: (d1, d3),
                    context: &empty_ctx,
                },
                &mut state,
            )
            .1
        });
        assert_finite_panel_rect(settled.value, viewport);
        assert!(
            output_contains_text(&settled.output.shapes, "Cloud-Free (14d) · 2024-07-15"),
            "Cloud-Free provenance pill must display active ISO date"
        );
        let window_rect = crate::ui::test_harness::find_text_rect(&settled.output.shapes, "Window")
            .expect("Window label in expanded Cloud-Free shelf");
        // Verify no stray vertical separator line is drawn immediately to the left of `Window`.
        let has_leading_sep = settled.output.shapes.iter().any(|cs| {
            if let egui::Shape::LineSegment { points, .. } = cs.shape {
                let is_vertical = (points[0].x - points[1].x).abs() < 1.0
                    && (points[0].y - points[1].y).abs() >= 6.0;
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
}
