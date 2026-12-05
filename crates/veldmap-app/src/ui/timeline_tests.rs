use eframe::egui;
use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};
use veldmap_core::domain::QaMaskSchema;
use veldmap_core::expr::DiffSign;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, TileStreamSpec};

use crate::colormap::ColormapId;
use crate::layers::{
    BandMathSummary, CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicSummary,
    CatalogStreamKind, DiscoveredTick, LayerId, LayerSummary, LayerSummaryKind,
    SingleRasterSummary, TimelineCompareMode, TrackKind,
};
use crate::storage::settings::BasemapSelection;
use crate::ui::hud::provenance::{
    ProvenancePillAction, format_provenance_pill, show_provenance_pill,
};
use crate::ui::layers::catalog_mosaic::format_catalog_mosaic_status;
use crate::ui::shell::SafeViewportInsets;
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
                viewport_mpp: if too_coarse { 400.0 } else { 20.0 },
                required_mpp: 150.0,
                visible_mgrs_count: 1,
                max_tiles: 9,
                visible_open_scenes: usize::from(!too_coarse),
                loading_scenes: 0,
                primary_loading_scenes: 0,
                discovering_pages: 0,
                background_discovering_pages: 0,
                hydrating_items: 0,
                primary_hydrating_items: 0,
                failed_scenes: 0,
                max_cloud_cover: 35.0,
                compare,
                has_clock_comparison: has_comparison,
                epoch_a_date: has_comparison.then(|| "2024-07-05".to_owned()),
                epoch_b_date: "2024-07-15".to_owned(),
                temporal_mode: SceneTemporalMode::SinglePass,
                discovered_ticks: if too_coarse {
                    Vec::new()
                } else {
                    vec![
                        DiscoveredTick::new(d1, Some(4.0), None, true),
                        DiscoveredTick::new(d2, Some(28.0), Some(12.0), true),
                        DiscoveredTick::new(d3, Some(72.0), None, false),
                    ]
                },
                winning_center_date: Some(d2),
                no_clear_imagery: false,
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
                    qa_default_mask_bits: QaMaskSchema::sentinel2_scl().default_masked_bits(),
                    qa_snow_user_overridden: false,
                    qa_dilation_px: 1,
                    inputs: Vec::new(),
                    qa_label: Some("Sentinel-2 SCL".to_owned()),
                    unit_warning: None,
                },
                diff_colormap: ColormapId::RdBu,
                diff_invert_colormap: false,
                diff_stretch_min: -0.5,
                diff_stretch_max: 0.8,
                last_error: None,
                is_offline: false,
                auto_stream_paused: false,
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
fn provenance_pill_handles_coarse_tile_limit_cloud_free_no_clear_and_submetre() {
    assert!(
        format_provenance_pill(100.0, &[]).is_none(),
        "provenance pill must stay hidden on static basemaps"
    );

    let cm_id = LayerId::from_raw_for_test(1);

    // 1. GSD-limited too_coarse emits accurate message + [Zoom in] CTA.
    let coarse = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("ndvi"),
        true,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    let msg_coarse = format_provenance_pill(400.0, &coarse).expect("coarse pill");
    assert_eq!(
        msg_coarse.primary,
        "Zoom in closer to stream 10 m Sentinel-2"
    );
    assert!(msg_coarse.is_warn);
    assert_eq!(
        msg_coarse.inline_action,
        Some((
            "Zoom in".to_owned(),
            ProvenancePillAction::ZoomInToLayer(cm_id)
        ))
    );

    // 2. Tile-count-limited too_coarse (viewport_mpp already <= required_mpp!)
    //    must state "(too many tiles in view)" without contradicting GSD.
    let mut tile_limited = coarse.clone();
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut tile_limited[0].kind {
        cm.viewport_mpp = 34.0;
        cm.visible_mgrs_count = 12;
        cm.max_tiles = 9;
    }
    let msg_tiles = format_provenance_pill(34.0, &tile_limited).expect("tile-limited pill");
    assert_eq!(
        msg_tiles.primary,
        "Zoom in closer to load 10 m Sentinel-2 (too many tiles in view)"
    );
    assert!(!msg_tiles.tooltip.contains("Zoom in to ≤150"));
    assert_eq!(
        msg_tiles.inline_action,
        Some((
            "Zoom in".to_owned(),
            ProvenancePillAction::ZoomInToLayer(cm_id)
        ))
    );

    // 3. Normal SinglePass & CloudFreeComposite formatting.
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

    let mut composite = active.clone();
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut composite[0].kind {
        cm.temporal_mode = SceneTemporalMode::cloud_free_composite(14);
        cm.winning_center_date = UtcDate::new(2024, 7, 12);
    }
    let msg_cf = format_provenance_pill(10.0, &composite).expect("cloud-free pill");
    assert_eq!(msg_cf.primary, "Cloud-Free 14d · latest 2024-07-12");

    // 4. No clear imagery on selected date offers [Nearest clear pass];
    //    exact-date SinglePass with zero open scenes reports "No pass on this date".
    let mut no_clear = active.clone();
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut no_clear[0].kind {
        cm.no_clear_imagery = true;
        cm.winning_center_date = None;
        cm.epoch_b_date = "2024-07-25".to_owned();
    }
    let msg_nc = format_provenance_pill(10.0, &no_clear).expect("no-clear pill");
    assert_eq!(msg_nc.primary, "No clear imagery on this date");
    assert!(msg_nc.is_warn);
    assert_eq!(
        msg_nc.inline_action,
        Some((
            "Nearest clear pass".to_owned(),
            ProvenancePillAction::JumpToDate(UtcDate::new(2024, 7, 15).expect("nearest clear"))
        ))
    );

    let mut no_pass = no_clear.clone();
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut no_pass[0].kind {
        cm.visible_open_scenes = 0;
    }
    let msg_np = format_provenance_pill(10.0, &no_pass).expect("no-pass pill");
    assert_eq!(msg_np.primary, "No pass on this date");
    assert!(msg_np.is_warn);

    // 5. Sub-metre scale hint and local ortho precedence.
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

    // 6. `format_catalog_mosaic_status` uses clean human labels (never raw Rust Debug `BandMath("...")`).
    if let LayerSummaryKind::CatalogMosaic(mut cm) = coarse[0].kind.clone() {
        cm.too_coarse = false;
        cm.active_stream_kind = Some(CatalogStreamKind::BandMath("true_color".to_owned()));
        let status = format_catalog_mosaic_status(&cm);
        assert!(status.contains("True Color"), "got {status}");
        assert!(!status.contains("BandMath"), "raw Debug leaked: {status}");
    }
}

#[test]
fn floating_timeline_and_provenance_pill_smoke_and_collision_avoidance() {
    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");
    let archive_bounds = (
        SENTINEL2_ARCHIVE_MIN,
        UtcDate::new(2026, 12, 1).expect("max"),
    );
    let cm_id = LayerId::from_raw_for_test(5);
    let nbr_layers = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("nbr"),
        false,
        DiffSign::PreMinusPost,
        true,
        CatalogMosaicCompareMode::EpochSwipe,
    )];
    let single_layers = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("nbr"),
        false,
        DiffSign::PreMinusPost,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    let ctx_proj = project_timeline_context(&nbr_layers);
    assert_eq!(ctx_proj.ticks.len(), 3);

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
                    archive_bounds,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
        });
        assert!(settled.value.0.is_empty());
        assert_finite_panel_rect(settled.value.1, viewport);

        // Clicking explicit `Cloud-Free 14d ▾` button switches from SinglePass to CloudFreeComposite(14).
        let mode_act = harness.click_text("Cloud-Free 14d ▾", |ui| {
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock,
                    archive_bounds,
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

        // Clicking Compare emits ToggleCompare.
        let cmp_act = harness.click_text("Compare", |ui| {
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock,
                    archive_bounds,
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

        // Provenance pill hides cleanly while Compare Mode is active so it never
        // collides with the Compare Bar or L/R swipe curtain badges.
        assert!(
            format_provenance_pill(10.0, &nbr_layers).is_none(),
            "provenance pill must hide while Compare Mode is active"
        );

        // When NOT comparing, provenance pill shifts below an encroaching Mode Pill.
        let encroaching_mode_pill =
            egui::Rect::from_min_max(egui::pos2(80.0, 54.0), egui::pos2(520.0, 88.0));
        let prov = harness.run_two_frames(|ui| {
            show_provenance_pill(
                ui.ctx(),
                vp_rect,
                safe,
                Some(encroaching_mode_pill),
                10.0,
                &single_layers,
            )
        });
        let prov_rect = prov.value.0.expect("provenance pill must render for S2");
        assert!(
            prov_rect.top() >= encroaching_mode_pill.bottom() + 5.0,
            "provenance pill ({prov_rect:?}) must shift below encroaching mode pill ({encroaching_mode_pill:?})"
        );

        // When Compare is active on clock, Row 2 focuses strictly on Date A / Date B
        // chips + labeled A/B track handles without duplicating Swipe / Fade / Δ mode toggles.
        let mut cmp_clock = clock;
        cmp_clock.pin_comparison(SceneEpochComparison::from_dates(d1, d2));
        let cmp_settled = harness.run_two_frames(|ui| {
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock: cmp_clock,
                    archive_bounds,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
        });
        assert!(output_contains_text(
            &cmp_settled.output.shapes,
            "2024-07-15 ▾"
        ));
        assert!(output_contains_text(
            &cmp_settled.output.shapes,
            "A (Left): 2024-07-05"
        ));
        assert!(output_contains_text(
            &cmp_settled.output.shapes,
            "B (Right): 2024-07-15"
        ));
        assert!(!output_contains_text(&cmp_settled.output.shapes, "Swipe"));
        assert!(!output_contains_text(&cmp_settled.output.shapes, "Fade"));
        assert!(!output_contains_text(
            &cmp_settled.output.shapes,
            "dNBR (A−B)"
        ));
        assert!(!output_contains_text(
            &cmp_settled.output.shapes,
            "Compare A↔B"
        ));
    }
}

#[test]
fn timeline_browse_state_decouples_window_and_supports_shifting_and_recentering() {
    let min_d = SENTINEL2_ARCHIVE_MIN;
    let max_d = UtcDate::new(2026, 12, 4).expect("max");
    let active = UtcDate::new(2026, 12, 2).expect("active");
    let mut browse = TimelineBrowseState::default();

    // Default 1M (30-day) window ends cleanly at max_d (today) with ZERO future padding.
    assert_eq!(DEFAULT_BROWSE_SPAN_DAYS, 30);
    let (lo, hi) = browse.resolve_window(active, min_d, max_d, None);
    assert_eq!(hi, max_d);
    assert_eq!(hi.days_since(lo), 30);
    assert_eq!(lo, max_d.add_days(-30));

    // TimelineState initializes picker_year & picker_month from UtcDate::today_utc() (never 2024).
    let state = TimelineState::default();
    let today = UtcDate::today_utc();
    assert_eq!(state.picker_year, today.year());
    assert_eq!(state.picker_month, today.month());

    // Shifting backward via `«` moves the browse window while keeping `active` unchanged.
    browse.shift_window(-1, active, min_d, max_d);
    let (shifted_lo, shifted_hi) = browse.resolve_window(active, min_d, max_d, None);
    assert!(shifted_hi < hi);
    assert_eq!(shifted_hi, lo);
    assert_eq!(shifted_hi.days_since(shifted_lo), 30);

    // Changing `active_date` outside the shifted window auto-recenters around the new active date.
    let jumped = UtcDate::new(2022, 6, 15).expect("jumped");
    let (rec_lo, rec_hi) = browse.resolve_window(jumped, min_d, max_d, None);
    assert!(rec_lo <= jumped && jumped <= rec_hi);
    assert_eq!(rec_hi.days_since(rec_lo), 30);

    // Switching to 1Y span updates window width to 365 days.
    browse.set_span_days(365, jumped, min_d, max_d);
    let (y_lo, y_hi) = browse.resolve_window(jumped, min_d, max_d, None);
    assert_eq!(y_hi.days_since(y_lo), 365);
    assert!(y_lo <= jumped && jumped <= y_hi);
}

#[test]
fn timeline_source_adaptive_modes_and_too_coarse_track_hint() {
    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");
    let archive_bounds = (
        GIBS_VIIRS_ARCHIVE_MIN,
        UtcDate::new(2026, 12, 3).expect("max"),
    );
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let safe = SafeViewportInsets {
        left: 0.0,
        right: 58.0,
        top: 54.0,
        bottom: 0.0,
    }
    .safe_rect(vp_rect);
    let mut harness = HeadlessUiHarness::desktop();

    // 1. NASA GIBS VIIRS only: hides Single/Cloud-Free, Clouds, and Compare.
    let gibs_ctx = project_timeline_context(&[]);
    assert_eq!(gibs_ctx.source_kind, TimelineSourceKind::GibsViirsOnly);
    let mut gibs_state = TimelineState::default();
    let gibs_settled = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock: SceneClock::from_utc_date(d2),
                archive_bounds,
                date_range: (d1, d3),
                context: &gibs_ctx,
            },
            &mut gibs_state,
        )
    });
    assert!(output_contains_text(
        &gibs_settled.output.shapes,
        "2024-07-15 ▾"
    ));
    assert!(output_contains_text(
        &gibs_settled.output.shapes,
        "NASA GIBS VIIRS"
    ));
    assert!(!output_contains_text(
        &gibs_settled.output.shapes,
        "Cloud-Free"
    ));
    assert!(!output_contains_text(
        &gibs_settled.output.shapes,
        "Compare"
    ));
    assert!(!output_contains_text(&gibs_settled.output.shapes, "Clouds"));

    // 2. CatalogMosaic `too_coarse`: suppresses stale ticks and shows "Zoom in to view acquisitions here" + [Zoom in].
    let cm_id = LayerId::from_raw_for_test(99);
    let coarse_layers = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::TrueColor,
        true,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    let coarse_ctx = project_timeline_context(&coarse_layers);
    assert!(coarse_ctx.too_coarse);
    assert!(
        coarse_ctx.ticks.is_empty(),
        "too_coarse catalog mosaic must not project stale ticks"
    );
    let mut coarse_state = TimelineState::default();
    let zoom_act = harness.click_text("Zoom in", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock: SceneClock::from_utc_date(d2),
                archive_bounds: (
                    SENTINEL2_ARCHIVE_MIN,
                    UtcDate::new(2026, 12, 3).expect("max"),
                ),
                date_range: (d1, d3),
                context: &coarse_ctx,
            },
            &mut coarse_state,
        )
        .0
        .into_iter()
        .next()
    });
    assert_eq!(
        zoom_act,
        Some(TimelineAction::ZoomToStreamingAltitude(cm_id))
    );

    // 3. Regional zoom-out (`too_coarse == true`, `<= 1,000 m/px`) WITH retained
    //    center-tile ticks must keep Timeline ticks alive instead of wiping the track!
    let mut regional_layers = coarse_layers;
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut regional_layers[0].kind {
        cm.viewport_mpp = 600.0;
        cm.discovered_ticks = vec![
            DiscoveredTick::new(d1, Some(4.0), Some(0.5), true),
            DiscoveredTick::new(d2, Some(28.0), Some(85.0), true),
        ];
    }
    let regional_ctx = project_timeline_context(&regional_layers);
    assert!(regional_ctx.too_coarse);
    assert_eq!(
        regional_ctx.ticks.len(),
        2,
        "regional zoom-out must retain center-tile ticks on the Timeline"
    );
    let regional_frame = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock: SceneClock::from_utc_date(d2),
                archive_bounds: (
                    SENTINEL2_ARCHIVE_MIN,
                    UtcDate::new(2026, 12, 3).expect("max"),
                ),
                date_range: (d1, d3),
                context: &regional_ctx,
            },
            &mut coarse_state,
        )
    });
    assert!(
        !output_contains_text(
            &regional_frame.output.shapes,
            "Zoom in to load Sentinel-2 passes"
        ),
        "regional zoom-out with center-tile ticks must render the tick track rather than replacing it with the empty orbital hint"
    );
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
    assert_eq!(projected.source_kind, TimelineSourceKind::LocalTimeline);
    assert_eq!(projected.active_temporal_layer, Some((tl_id, false)));
    assert_eq!(projected.winning_center_date, None);
    assert_eq!(projected.local_date_bounds, Some((d1, d2)));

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
fn timeline_pre_post_focus_updates_date_pill_emits_epoch_a_and_clouds_popover_stays_pinned() {
    use crate::ui::test_harness::find_text_rect;

    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");
    let archive_bounds = (
        SENTINEL2_ARCHIVE_MIN,
        UtcDate::new(2026, 12, 4).expect("max"),
    );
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

    // 1. Focus Epoch A -> Row 1 date pill immediately shows `A: 2024-07-05 ▾` (NOT Epoch B!).
    let _ = harness.click_text("A (Left): 2024-07-05", |ui| {
        let _ = show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        );
        Some(())
    });
    assert_eq!(state.compare_focus, CompareDateFocus::PreA);

    let pre_a_frame = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    assert!(
        output_contains_text(&pre_a_frame.output.shapes, "A: 2024-07-05 ▾"),
        "Compare PreA focus must display Epoch A inside the Row 1 date pill"
    );

    // 2. Clicking `Next ▶` while focused on PreA emits StepEpochAAcquisition(1).
    let step_act = harness.click_text("Next ▶", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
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

    // 3. Opening the Date Calendar Popover while PreA is focused and clicking day `15`
    //    MUST emit `SetEpochA(2024-07-15)` (NOT `SetDate`).
    let _ = harness.click_text("A: 2024-07-05 ▾", |ui| {
        let _ = show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        );
        Some(())
    });
    let cal_open = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    assert!(output_contains_text(
        &cal_open.output.shapes,
        "SELECT DATE A"
    ));
    let pick_a_act = harness.click_text("15", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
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
        pick_a_act,
        Some(TimelineAction::SetEpochA(
            UtcDate::new(2024, 7, 15).expect("july 15")
        )),
        "picking a calendar day while PreA is focused must emit SetEpochA, never SetDate"
    );

    // 4. Opening the unified `Clouds & Mask` upward popover keeps the Timeline pill & button
    //    at the EXACT same vertical position (zero jumping drawer!) and shows clean status.
    let before_clouds = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let pill_before = before_clouds.value.1;
    let clouds_btn_rect_before = find_text_rect(&before_clouds.output.shapes, "☁ Clouds ≤35%")
        .or_else(|| find_text_rect(&before_clouds.output.shapes, "☁ ≤35%"))
        .expect("Clouds & Mask trigger button");

    let _ = harness.click_at(clouds_btn_rect_before.center(), |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let after_clouds = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let pill_after = after_clouds.value.1;
    assert_finite_panel_rect(pill_after, VIEWPORT_DESKTOP);
    assert!(
        (pill_before.top() - pill_after.top()).abs() <= 0.5
            && (pill_before.bottom() - pill_after.bottom()).abs() <= 0.5,
        "opening Clouds & Mask upward popover must NOT jump or resize the Timeline pill: before={pill_before:?}, after={pill_after:?}"
    );
    let popover_hdr = find_text_rect(&after_clouds.output.shapes, "CLOUDS & MASK")
        .expect("CLOUDS & MASK popover header");
    assert!(
        popover_hdr.bottom() <= clouds_btn_rect_before.top(),
        "Clouds & Mask popover ({popover_hdr:?}) must anchor strictly ABOVE its trigger button ({clouds_btn_rect_before:?})"
    );
    assert!(output_contains_text(
        &after_clouds.output.shapes,
        "3 acquisitions"
    ));
    assert!(!output_contains_text(
        &after_clouds.output.shapes,
        "BandMath("
    ));
}

#[test]
fn provenance_nearest_clear_tick_respects_strict_max_cloud_cover_threshold() {
    let cm_id = LayerId::from_raw_for_test(42);
    let d_clear_5pct = UtcDate::new(2024, 7, 5).expect("5% tick");
    let d_cloudy_25pct = UtcDate::new(2024, 7, 20).expect("25% tick");
    let d_target = UtcDate::new(2024, 7, 25).expect("target date");

    let mut layers = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::analytical("ndvi"),
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut layers[0].kind {
        cm.max_cloud_cover = 15.0;
        cm.no_clear_imagery = true;
        cm.winning_center_date = None;
        cm.epoch_b_date = d_target.format_iso();
        // 25% tick is much closer (5 days) than 5% tick (20 days), but exceeds max_cloud_cover=15%.
        cm.discovered_ticks = vec![
            DiscoveredTick::new(d_clear_5pct, Some(5.0), None, true),
            DiscoveredTick::new(d_cloudy_25pct, Some(25.0), None, false),
            DiscoveredTick::new(d_target, Some(90.0), None, false),
        ];
    }

    let msg = format_provenance_pill(10.0, &layers).expect("provenance pill");
    assert_eq!(
        msg.inline_action,
        Some((
            "Nearest clear pass".to_owned(),
            ProvenancePillAction::JumpToDate(d_clear_5pct),
        )),
        "strict max_cloud_cover=15% must jump to 5% tick rather than closer 25% tick"
    );
}

#[test]
fn date_period_popover_rejects_inverted_custom_range_without_updating() {
    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");
    let archive_bounds = (
        SENTINEL2_ARCHIVE_MIN,
        UtcDate::new(2026, 12, 3).expect("max"),
    );
    let cm_id = LayerId::from_raw_for_test(43);
    let layers = vec![sample_catalog_layer(
        cm_id,
        CatalogMosaicLens::TrueColor,
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    )];
    let ctx_proj = project_timeline_context(&layers);
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let safe = SafeViewportInsets {
        left: 0.0,
        right: 58.0,
        top: 54.0,
        bottom: 0.0,
    }
    .safe_rect(vp_rect);
    let clock = SceneClock::from_utc_date(d2);
    let mut state = TimelineState::default();
    let mut harness = HeadlessUiHarness::desktop();

    // Popover must start closed before clicking the date anchor.
    let initial = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    assert!(
        !output_contains_text(&initial.output.shapes, "SELECT DATE"),
        "date calendar popover must start closed"
    );

    // Open the Date Calendar popover via the date anchor button.
    let _ = harness.click_text("2024-07-15 ▾", |ui| {
        let _ = show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        );
        Some(())
    });
    let opened = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    assert!(
        output_contains_text(&opened.output.shapes, "SELECT DATE"),
        "date calendar popover must be open"
    );

    // Enter an inverted Start > End range outside the active focus date and click Apply.
    state.custom_start_input = "2024-08-10".to_owned();
    state.custom_end_input = "2024-08-01".to_owned();
    let browse_before = state.browse.clone();

    let emitted = harness.click_text("Apply", |ui| {
        Some(
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock,
                    archive_bounds,
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
            .0,
        )
    });
    assert_eq!(
        emitted,
        Some(Vec::new()),
        "inverted custom range must not emit a date/range update action"
    );
    assert_eq!(
        state.browse, browse_before,
        "inverted custom range must not mutate browse state"
    );
    assert_eq!(
        state.custom_range_error.as_deref(),
        Some("Start date must be on or before end date.")
    );

    let after = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds,
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    assert!(
        output_contains_text(
            &after.output.shapes,
            "Start date must be on or before end date."
        ),
        "popover must remain open and display the inline validation error"
    );
}

#[test]
fn timeline_narrow_safe_width_400_keeps_header_controls_strictly_non_overlapping() {
    use crate::ui::test_harness::find_text_rect;

    let d1 = UtcDate::new(2024, 7, 1).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 30).expect("d3");
    let layer = sample_catalog_layer(
        LayerId::from_raw_for_test(44),
        CatalogMosaicLens::TrueColor,
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    );
    let ctx_proj = project_timeline_context(std::slice::from_ref(&layer));

    let mut clock = SceneClock::from_utc_date(d2);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let narrow_vp = egui::vec2(720.0, 800.0);
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, narrow_vp);
    let safe_rect = egui::Rect::from_min_size(egui::pos2(280.0, 54.0), egui::vec2(400.0, 710.0));
    let mut harness = HeadlessUiHarness::new(narrow_vp);
    let mut state = TimelineState::default();

    let settled = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe_rect,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, d3),
                date_range: (d1, d3),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let pill_rect = settled.value.1;
    assert!(
        pill_rect.left() >= safe_rect.left() && pill_rect.right() <= safe_rect.right(),
        "narrow safe_rect={safe_rect:?} must strictly contain pill_rect={pill_rect:?} without overlapping Layers or Right Tool Rail"
    );

    let r_date = find_text_rect(&settled.output.shapes, "2024-07-15 ▾").expect("date button");
    let r_1m = find_text_rect(&settled.output.shapes, "1M").expect("1M span button");
    let r_single = find_text_rect(&settled.output.shapes, "Single").expect("Single button");
    let r_cf = find_text_rect(&settled.output.shapes, "Cloud-Free 14d ▾")
        .or_else(|| find_text_rect(&settled.output.shapes, "CF 14d ▾"))
        .expect("Cloud-Free button");
    let r_compare = find_text_rect(&settled.output.shapes, "Compare").expect("Compare button");
    let r_clouds = find_text_rect(&settled.output.shapes, "☁ ≤35%")
        .or_else(|| find_text_rect(&settled.output.shapes, "☁ Clouds ≤35%"))
        .expect("Clouds button");

    let rects = [
        ("Date", r_date),
        ("1M", r_1m),
        ("Single", r_single),
        ("Cloud-Free", r_cf),
        ("Compare", r_compare),
        ("Clouds", r_clouds),
    ];
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            let (la, ra) = rects[i];
            let (lb, rb) = rects[j];
            assert!(
                !ra.intersects(rb),
                "Timeline narrow-width controls '{la}' ({ra:?}) and '{lb}' ({rb:?}) must NOT overlap!"
            );
        }
    }
}

#[test]
fn timeline_calendar_grid_renders_exact_month_days_and_emits_clicked_day() {
    // Verify weekday calculation on known Gregorian dates (including leap day).
    assert_eq!(
        iso_weekday_zero_based(UtcDate::new(1970, 1, 1).expect("epoch")),
        3
    ); // Thu
    assert_eq!(
        iso_weekday_zero_based(UtcDate::new(2024, 2, 29).expect("leap")),
        3
    ); // Thu
    assert_eq!(
        iso_weekday_zero_based(UtcDate::new(2024, 7, 1).expect("july 1")),
        0
    ); // Mon
    assert_eq!(
        iso_weekday_zero_based(UtcDate::new(2026, 12, 4).expect("dec 4")),
        4
    ); // Fri

    // Open calendar in leap-year February 2024 and verify Mon..Sun, day 29 exists, day 30 does NOT.
    let feb_1 = UtcDate::new(2024, 2, 1).expect("feb 1");
    let feb_14 = UtcDate::new(2024, 2, 14).expect("feb 14");
    let feb_29 = UtcDate::new(2024, 2, 29).expect("feb 29");
    let mut layer = sample_catalog_layer(
        LayerId::from_raw_for_test(51),
        CatalogMosaicLens::TrueColor,
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    );
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut layer.kind {
        cm.discovered_ticks = vec![
            DiscoveredTick::new(feb_14, Some(8.0), Some(62.0), true),
            DiscoveredTick::new(feb_29, Some(0.0), None, true),
        ];
    }
    let ctx_proj = project_timeline_context(std::slice::from_ref(&layer));
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let safe = SafeViewportInsets {
        left: 0.0,
        right: 58.0,
        top: 54.0,
        bottom: 0.0,
    }
    .safe_rect(vp_rect);
    let clock = SceneClock::from_utc_date(feb_14);
    let mut state = TimelineState::default();
    let mut harness = HeadlessUiHarness::desktop();

    let _ = harness.click_text("2024-02-14 ▾", |ui| {
        let _ = show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (
                    SENTINEL2_ARCHIVE_MIN,
                    UtcDate::new(2026, 12, 4).expect("max"),
                ),
                date_range: (feb_1, feb_29),
                context: &ctx_proj,
            },
            &mut state,
        );
        Some(())
    });
    let cal_frame = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (
                    SENTINEL2_ARCHIVE_MIN,
                    UtcDate::new(2026, 12, 4).expect("max"),
                ),
                date_range: (feb_1, feb_29),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    for wd in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] {
        assert!(
            output_contains_text(&cal_frame.output.shapes, wd),
            "calendar header missing weekday '{wd}'"
        );
    }
    assert!(output_contains_text(&cal_frame.output.shapes, "February"));
    assert!(output_contains_text(&cal_frame.output.shapes, "29"));
    assert!(
        !output_contains_text(&cal_frame.output.shapes, "30"),
        "February 2024 must not render day 30"
    );
    assert!(output_contains_text(&cal_frame.output.shapes, "Today"));

    // Clicking day `29` emits exact `SetDate(2024-02-29)`.
    let picked = harness.click_text("29", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (
                    SENTINEL2_ARCHIVE_MIN,
                    UtcDate::new(2026, 12, 4).expect("max"),
                ),
                date_range: (feb_1, feb_29),
                context: &ctx_proj,
            },
            &mut state,
        )
        .0
        .into_iter()
        .next()
    });
    assert_eq!(picked, Some(TimelineAction::SetDate(feb_29)));
}

#[test]
fn timeline_clouds_and_mask_popover_emits_plain_english_qa_bits_and_edge_buffer() {
    use crate::ui::test_harness::find_text_rect;

    let d1 = UtcDate::new(2026, 11, 10).expect("d1");
    let d2 = UtcDate::new(2026, 11, 28).expect("d2");
    let today = UtcDate::new(2026, 12, 4).expect("today");
    let lid = LayerId::from_raw_for_test(77);
    let layer = sample_catalog_layer(
        lid,
        CatalogMosaicLens::analytical("ndvi"),
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    );
    let ctx_proj = project_timeline_context(std::slice::from_ref(&layer));
    let qa = ctx_proj
        .qa
        .as_ref()
        .expect("catalog mosaic projects QA context");
    let initial_bits = qa.mask_bits;
    assert_eq!(qa.dilation_px, 1);

    // Verify plain-English bitmask groups for Sentinel-2 SCL and Landsat QA_PIXEL.
    let scl_groups = plain_english_qa_groups(&QaMaskSchema::sentinel2_scl()).expect("S2 groups");
    assert_eq!(scl_groups[0].0, "Clouds & Shadows");
    assert_eq!(scl_groups[0].1, (1 << 3) | (1 << 8) | (1 << 9));
    assert_eq!(scl_groups[1].0, "Thin Cirrus");
    assert_eq!(scl_groups[1].1, 1 << 10);
    assert_eq!(scl_groups[2].0, "Snow / Ice");
    assert_eq!(scl_groups[2].1, 1 << 11);

    let landsat_groups =
        plain_english_qa_groups(&QaMaskSchema::landsat_qa_pixel()).expect("Landsat groups");
    assert_eq!(landsat_groups[0].1, (1 << 1) | (1 << 3) | (1 << 4));
    assert_eq!(landsat_groups[1].1, 1 << 2);
    assert_eq!(landsat_groups[2].1, 1 << 5);

    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let safe = SafeViewportInsets {
        left: 0.0,
        right: 58.0,
        top: 54.0,
        bottom: 0.0,
    }
    .safe_rect(vp_rect);
    let clock = SceneClock::from_utc_date(d2);
    let mut state = TimelineState::default();
    let mut harness = HeadlessUiHarness::desktop();

    // Open `Clouds & Mask` popover.
    let initial = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let trigger = find_text_rect(&initial.output.shapes, "☁ Clouds ≤35%")
        .or_else(|| find_text_rect(&initial.output.shapes, "☁ ≤35%"))
        .expect("Clouds & Mask button");
    let _ = harness.click_at(trigger.center(), |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let open = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    for expected in [
        "Max Cloud Cover",
        "Clouds & Shadows",
        "Thin Cirrus",
        "Snow / Ice",
        "Edge buffer",
        "0 m",
        "20 m",
        "40 m",
        "Advanced SCL classes…",
    ] {
        assert!(
            output_contains_text(&open.output.shapes, expected),
            "Clouds & Mask popover missing '{expected}'"
        );
    }

    // 1. Toggle `Clouds & Shadows` -> clears SCL bits 3, 8, 9.
    let clouds_act = harness.click_text("Clouds & Shadows", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
        .0
        .into_iter()
        .next()
    });
    assert_eq!(
        clouds_act,
        Some(TimelineAction::SetQaMaskBits {
            layer_id: lid,
            is_catalog: true,
            mask_bits: initial_bits & !((1 << 3) | (1 << 8) | (1 << 9)),
        })
    );

    // 2. Toggle `Thin Cirrus` -> sets SCL bit 10.
    let cirrus_act = harness.click_text("Thin Cirrus", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
        .0
        .into_iter()
        .next()
    });
    assert_eq!(
        cirrus_act,
        Some(TimelineAction::SetQaMaskBits {
            layer_id: lid,
            is_catalog: true,
            mask_bits: initial_bits | (1 << 10),
        })
    );

    // 3. Toggle `Snow / Ice` -> sets SCL bit 11.
    let snow_act = harness.click_text("Snow / Ice", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
        .0
        .into_iter()
        .next()
    });
    assert_eq!(
        snow_act,
        Some(TimelineAction::SetQaMaskBits {
            layer_id: lid,
            is_catalog: true,
            mask_bits: initial_bits | (1 << 11),
        })
    );

    // 4. Click Edge buffer `40 m` -> emits SetQaDilationPx(2).
    let buf_act = harness.click_text("40 m", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
        .0
        .into_iter()
        .next()
    });
    assert_eq!(
        buf_act,
        Some(TimelineAction::SetQaDilationPx {
            layer_id: lid,
            is_catalog: true,
            dilation_px: 2,
        })
    );

    // 5. Clicking on the `Max Cloud Cover` slider rail emits `SetMaxCloudCover`.
    let lbl_rect =
        find_text_rect(&open.output.shapes, "Max Cloud Cover").expect("Max Cloud Cover label");
    let slider_click = egui::pos2(lbl_rect.right() + 72.0, lbl_rect.center().y);
    let (press, release) = harness.click_at(slider_click, |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
        .0
    });
    let cloud_action = press
        .value
        .into_iter()
        .chain(release.value)
        .find(|a| matches!(a, TimelineAction::SetMaxCloudCover { .. }));
    assert!(
        matches!(
            cloud_action,
            Some(TimelineAction::SetMaxCloudCover {
                layer_id,
                is_catalog: true,
                ..
            }) if layer_id == lid
        ),
        "expected SetMaxCloudCover action from Max Cloud Cover slider, got {cloud_action:?}"
    );
}

#[test]
fn timeline_zero_dead_click_buttons_disable_next_at_latest_pass_and_format_honest_tooltips() {
    let d1 = UtcDate::new(2026, 11, 18).expect("d1");
    let d2 = UtcDate::new(2026, 11, 28).expect("d2");
    let d_cloudy = UtcDate::new(2026, 11, 29).expect("d_cloudy");
    let d_active = UtcDate::new(2026, 12, 2).expect("d_active");
    let today = UtcDate::new(2026, 12, 4).expect("today");

    let mut layer = sample_catalog_layer(
        LayerId::from_raw_for_test(88),
        CatalogMosaicLens::TrueColor,
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    );
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut layer.kind {
        cm.max_cloud_cover = 80.0;
        cm.temporal_mode = SceneTemporalMode::cloud_free_composite(14);
        cm.winning_center_date = Some(d2);
        cm.discovered_ticks = vec![
            DiscoveredTick::new(d1, Some(4.0), None, true),
            DiscoveredTick::new(d2, Some(0.0), Some(93.0), true),
            DiscoveredTick::new(d_cloudy, Some(100.0), None, false),
        ];
    }
    let ctx_proj = project_timeline_context(std::slice::from_ref(&layer));

    let mut clock = SceneClock::from_utc_date(d_active);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    // Verify honest hover tooltip formatting (snow >= 5% & Cloud-Free exclusion explanation).
    let snow_tip = format_tick_hover_tooltip(
        ctx_proj.ticks[1],
        clock,
        TimelineSourceKind::CatalogMosaic,
        CompareDateFocus::PostB,
        Some(80.0),
    );
    assert_eq!(snow_tip, "2026-11-28 · 0% cloud · 93% snow (click to view)");
    let excl_tip = format_tick_hover_tooltip(
        ctx_proj.ticks[2],
        clock,
        TimelineSourceKind::CatalogMosaic,
        CompareDateFocus::PostB,
        Some(80.0),
    );
    assert_eq!(
        excl_tip,
        "2026-11-29 · 100% cloud (excluded by ≤80% filter · click in Single mode to view)"
    );
    // LocalTimeline with a CloudFreeComposite clock must NOT show bogus "click in Single mode to view" copy.
    let local_excl_tip = format_tick_hover_tooltip(
        ctx_proj.ticks[2],
        clock,
        TimelineSourceKind::LocalTimeline,
        CompareDateFocus::PostB,
        Some(80.0),
    );
    assert_eq!(
        local_excl_tip,
        "2026-11-29 · 100% cloud (exceeds ≤80% filter · click to view)"
    );

    // Verify `Next ▶` is DISABLED at latest eligible pass (d2) so clicking emits zero actions,
    // while `◀ Prev` is enabled and emits StepAcquisition(-1).
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let safe = SafeViewportInsets {
        left: 0.0,
        right: 58.0,
        top: 54.0,
        bottom: 0.0,
    }
    .safe_rect(vp_rect);
    let mut state = TimelineState::default();
    let mut harness = HeadlessUiHarness::desktop();

    let next_act = harness.click_text("Next ▶", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (today.add_days(-30), today),
                context: &ctx_proj,
            },
            &mut state,
        )
        .0
        .into_iter()
        .next()
    });
    assert_eq!(
        next_act, None,
        "Next ▶ must be disabled at the latest eligible pass (never crawling onto empty 2026-12-03)"
    );

    let prev_act = harness.click_text("◀ Prev", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (today.add_days(-30), today),
                context: &ctx_proj,
            },
            &mut state,
        )
        .0
        .into_iter()
        .next()
    });
    assert_eq!(prev_act, Some(TimelineAction::StepAcquisition(-1)));
}

#[test]
fn timeline_track_tick_hover_tooltip_anchors_strictly_above_pill_and_near_tick_x() {
    use crate::ui::test_harness::find_text_rect;

    let d1 = UtcDate::new(2026, 11, 10).expect("d1");
    let d2 = UtcDate::new(2026, 11, 19).expect("d2");
    let d3 = UtcDate::new(2026, 11, 28).expect("d3");
    let today = UtcDate::new(2026, 12, 4).expect("today");

    let mut layer = sample_catalog_layer(
        LayerId::from_raw_for_test(91),
        CatalogMosaicLens::TrueColor,
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    );
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut layer.kind {
        cm.max_cloud_cover = 80.0;
        cm.temporal_mode = SceneTemporalMode::cloud_free_composite(14);
        cm.winning_center_date = Some(d3);
        cm.discovered_ticks = vec![
            DiscoveredTick::new(d1, Some(4.0), None, true),
            DiscoveredTick::new(d2, Some(12.0), Some(93.0), true),
            DiscoveredTick::new(d3, Some(0.0), None, true),
        ];
    }
    let ctx_proj = project_timeline_context(std::slice::from_ref(&layer));
    let mut clock = SceneClock::from_utc_date(d3);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let safe = SafeViewportInsets {
        left: 0.0,
        right: 58.0,
        top: 54.0,
        bottom: 0.0,
    }
    .safe_rect(vp_rect);
    let mut state = TimelineState::default();
    let mut harness = HeadlessUiHarness::desktop();

    let settled = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (today.add_days(-30), today),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let pill_rect = settled.value.1;
    assert!(
        (84.0..=104.0).contains(&pill_rect.height()),
        "spacious timeline dock height should be ~88–96 pt, got {:.1} pt",
        pill_rect.height()
    );

    // Hover directly over `d2` (`2026-11-19`, exact midpoint of the 30-day window).
    let hover_pos = egui::pos2(pill_rect.center().x, pill_rect.bottom() - 24.0);
    let _ = harness.run_frame(vec![egui::Event::PointerMoved(hover_pos)], |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (today.add_days(-30), today),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let hovered = harness.run_frame(vec![egui::Event::PointerMoved(hover_pos)], |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (today.add_days(-30), today),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let tip_rect = find_text_rect(
        &hovered.output.shapes,
        "2026-11-19 · 12% cloud · 93% snow (click to view)",
    )
    .expect("hovering pass tick must paint tick-anchored hover tooltip with cloud & snow %");
    assert!(
        tip_rect.bottom() <= pill_rect.top(),
        "track hover tooltip ({tip_rect:?}) must render strictly ABOVE the Timeline pill ({pill_rect:?}), never over the Status Bar"
    );
    assert!(
        (tip_rect.center().x - hover_pos.x).abs() <= 20.0,
        "track hover tooltip ({tip_rect:?}) must anchor horizontally above the hovered tick x={}",
        hover_pos.x
    );
    assert!(
        tip_rect.left() >= safe.left() && tip_rect.right() <= safe.right(),
        "track hover tooltip ({tip_rect:?}) must clamp inside safe_rect ({safe:?})"
    );
}

#[test]
fn clouds_mask_popover_expanded_advanced_scl_fits_inside_900x700_viewport() {
    use crate::ui::shell::TOP_CHROME_OFFSET_PT;
    use crate::ui::test_harness::find_text_rect;

    let d1 = UtcDate::new(2026, 11, 10).expect("d1");
    let d2 = UtcDate::new(2026, 11, 28).expect("d2");
    let today = UtcDate::new(2026, 12, 4).expect("today");
    let layer = sample_catalog_layer(
        LayerId::from_raw_for_test(92),
        CatalogMosaicLens::analytical("ndvi"),
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    );
    let ctx_proj = project_timeline_context(std::slice::from_ref(&layer));
    let clock = SceneClock::from_utc_date(d2);

    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_NARROW);
    let safe = SafeViewportInsets {
        left: 261.0,
        right: 58.0,
        top: TOP_CHROME_OFFSET_PT,
        bottom: 0.0,
    }
    .safe_rect(vp_rect);
    let mut state = TimelineState::default();
    let mut harness = HeadlessUiHarness::narrow();
    let _ = harness.run_frame(Vec::new(), |ui| theme::apply_veldmap_theme(ui.ctx()));

    let initial = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let trigger_rect = find_text_rect(&initial.output.shapes, "☁ Clouds ≤35%")
        .or_else(|| find_text_rect(&initial.output.shapes, "☁ ≤35%"))
        .expect("Clouds & Mask trigger button");

    let _ = harness.click_at(trigger_rect.center(), |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        )
    });

    // Expand "Advanced SCL classes…" (all 12 Sentinel-2 SCL checkboxes).
    let _ = harness.click_text("Advanced SCL classes…", |ui| {
        let _ = show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        );
        Some(())
    });

    let mut popover_rect: Option<egui::Rect> = None;
    let expanded = harness.run_two_frames(|ui| {
        let res = show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (d1, today),
                context: &ctx_proj,
            },
            &mut state,
        );
        popover_rect = ui
            .ctx()
            .memory(|m| m.area_rect(egui::Id::unique("timeline_clouds_mask_popover")));
        res
    });
    assert!(
        output_contains_text(&expanded.output.shapes, "CLOUDS & MASK"),
        "expanded Clouds & Mask popover must remain open"
    );
    assert!(
        output_contains_text(&expanded.output.shapes, "0 No Data"),
        "expanding Advanced SCL classes… must reveal individual SCL class toggles"
    );
    let pop_rect = popover_rect.expect("Clouds & Mask popover area rect must be recorded");
    assert_finite_panel_rect(pop_rect, VIEWPORT_NARROW);
    assert!(
        pop_rect.top() >= vp_rect.top() + TOP_CHROME_OFFSET_PT,
        "expanded Clouds & Mask popover ({pop_rect:?}) must not intrude into top chrome (top >= {})",
        vp_rect.top() + TOP_CHROME_OFFSET_PT
    );
    assert!(
        pop_rect.bottom() <= trigger_rect.top(),
        "expanded Clouds & Mask popover ({pop_rect:?}) must stay strictly above trigger ({trigger_rect:?})"
    );
}

#[test]
fn long_tick_hover_tooltip_wraps_within_narrow_safe_rect() {
    let d1 = UtcDate::new(2026, 11, 10).expect("d1");
    let d_excl = UtcDate::new(2026, 11, 19).expect("d_excl");
    let d3 = UtcDate::new(2026, 11, 28).expect("d3");
    let today = UtcDate::new(2026, 12, 4).expect("today");

    let mut layer = sample_catalog_layer(
        LayerId::from_raw_for_test(93),
        CatalogMosaicLens::TrueColor,
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    );
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut layer.kind {
        cm.max_cloud_cover = 80.0;
        cm.temporal_mode = SceneTemporalMode::cloud_free_composite(14);
        cm.winning_center_date = Some(d3);
        cm.discovered_ticks = vec![
            DiscoveredTick::new(d1, Some(4.0), None, true),
            DiscoveredTick::new(d_excl, Some(100.0), Some(93.0), false),
            DiscoveredTick::new(d3, Some(0.0), None, true),
        ];
    }
    let ctx_proj = project_timeline_context(std::slice::from_ref(&layer));
    let mut clock = SceneClock::from_utc_date(d3);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let narrow_vp = egui::vec2(720.0, 800.0);
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, narrow_vp);
    let safe = egui::Rect::from_min_size(egui::pos2(280.0, 54.0), egui::vec2(400.0, 710.0));
    let mut state = TimelineState::default();
    let mut harness = HeadlessUiHarness::new(narrow_vp);
    let _ = harness.run_frame(Vec::new(), |ui| theme::apply_veldmap_theme(ui.ctx()));

    let settled = harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                date_range: (today.add_days(-30), today),
                context: &ctx_proj,
            },
            &mut state,
        )
    });
    let pill_rect = settled.value.1;
    let hover_pos = egui::pos2(pill_rect.center().x, pill_rect.bottom() - 24.0);
    let mut tip_area_rect: Option<egui::Rect> = None;
    for _ in 0..2 {
        let _ = harness.run_frame(vec![egui::Event::PointerMoved(hover_pos)], |ui| {
            let res = show_timeline(
                ui.ctx(),
                vp_rect,
                safe,
                TimelineInputs {
                    clock,
                    archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                    date_range: (today.add_days(-30), today),
                    context: &ctx_proj,
                },
                &mut state,
            );
            tip_area_rect = ui
                .ctx()
                .memory(|m| m.area_rect(egui::Id::unique("timeline_tick_hover_tooltip")));
            res
        });
    }
    let tip_rect = tip_area_rect.expect("tick hover tooltip area must be painted");
    assert!(
        tip_rect.left() >= safe.left() && tip_rect.right() <= safe.right(),
        "long exclusion hover tooltip ({tip_rect:?}) must wrap cleanly inside narrow safe_rect ({safe:?})"
    );
    assert!(
        tip_rect.bottom() <= pill_rect.top(),
        "wrapped hover tooltip ({tip_rect:?}) must stay strictly above Timeline pill ({pill_rect:?})"
    );
}

#[test]
fn compare_buttons_disable_at_opposite_epoch_and_local_timeline_hides_cloud_slider_without_metadata()
 {
    use crate::layers::{TimelineEpochLoadState, TimelineEpochSummary, TimelineSummary};
    use crate::ui::test_harness::find_text_rect;

    let d1 = UtcDate::new(2024, 7, 5).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 25).expect("d3");

    // 1. Compare buttons enforce strict PreA < PostB bounds.
    let mut layer = sample_catalog_layer(
        LayerId::from_raw_for_test(94),
        CatalogMosaicLens::analytical("ndvi"),
        false,
        DiffSign::PostMinusPre,
        true,
        CatalogMosaicCompareMode::EpochSwipe,
    );
    if let LayerSummaryKind::CatalogMosaic(cm) = &mut layer.kind {
        cm.discovered_ticks = vec![
            DiscoveredTick::new(d1, Some(4.0), None, true),
            DiscoveredTick::new(d2, Some(10.0), None, true),
            DiscoveredTick::new(d3, Some(6.0), None, true),
        ];
    }
    let ctx_proj = project_timeline_context(std::slice::from_ref(&layer));
    let mut clock = SceneClock::from_utc_date(d2);
    clock.pin_comparison(SceneEpochComparison::from_dates(d1, d2));

    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let safe = SafeViewportInsets {
        left: 0.0,
        right: 58.0,
        top: 54.0,
        bottom: 0.0,
    }
    .safe_rect(vp_rect);
    let mut state = TimelineState {
        compare_focus: CompareDateFocus::PreA,
        ..TimelineState::default()
    };
    let mut harness = HeadlessUiHarness::desktop();

    let next_a = harness.click_text("Next ▶", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, d3),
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
        next_a, None,
        "PreA Next ▶ must be disabled when no eligible pass < epoch_b_date exists"
    );

    state.compare_focus = CompareDateFocus::PostB;
    let prev_b = harness.click_text("◀ Prev", |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock,
                archive_bounds: (SENTINEL2_ARCHIVE_MIN, d3),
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
        prev_b, None,
        "PostB ◀ Prev must be disabled when no eligible pass > epoch_a_date exists"
    );

    // 2. LocalTimeline with `!has_cloud_cover_data` hides "Max Cloud Cover" inside Clouds & Mask.
    let local_tl = LayerSummary {
        source_pixel_size_m: Some((0.5, 0.5)),
        crs_label: "EPSG:32637".to_owned(),
        sample_info: "3 ch, U8".to_owned(),
        ..base_layer_summary(
            LayerId::from_raw_for_test(95),
            "Drone Survey Dates",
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
                compare: TimelineCompareMode::Single,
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
    let local_ctx = project_timeline_context(&[local_tl]);
    assert!(!local_ctx.has_cloud_cover_data);

    let mut local_state = TimelineState::default();
    let mut local_harness = HeadlessUiHarness::desktop();
    let before = local_harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock: SceneClock::from_utc_date(d2),
                archive_bounds: (d1, d2),
                date_range: (d1, d2),
                context: &local_ctx,
            },
            &mut local_state,
        )
    });
    let btn = find_text_rect(&before.output.shapes, "☁ Clouds & Mask")
        .expect("Clouds & Mask button for LocalTimeline");
    let _ = local_harness.click_at(btn.center(), |ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock: SceneClock::from_utc_date(d2),
                archive_bounds: (d1, d2),
                date_range: (d1, d2),
                context: &local_ctx,
            },
            &mut local_state,
        )
    });
    let opened = local_harness.run_two_frames(|ui| {
        show_timeline(
            ui.ctx(),
            vp_rect,
            safe,
            TimelineInputs {
                clock: SceneClock::from_utc_date(d2),
                archive_bounds: (d1, d2),
                date_range: (d1, d2),
                context: &local_ctx,
            },
            &mut local_state,
        )
    });
    assert!(output_contains_text(&opened.output.shapes, "CLOUDS & MASK"));
    assert!(
        !output_contains_text(&opened.output.shapes, "Max Cloud Cover"),
        "LocalTimeline without cloud cover metadata must hide the Max Cloud Cover slider"
    );
}

#[test]
fn themed_row1_layout_1280x800_layers_and_inspector_and_900x700_layers_open() {
    use crate::ui::shell::{
        RIGHT_CONTROL_COLUMN_WIDTH_PT, RIGHT_INSPECTOR_DEFAULT_WIDTH_PT, SHELL_MARGIN_PT,
        TOP_CHROME_OFFSET_PT, floating_left_panel_width, floating_right_panel_width,
    };
    use crate::ui::test_harness::find_text_rect;

    let d1 = UtcDate::new(2024, 7, 1).expect("d1");
    let d2 = UtcDate::new(2024, 7, 15).expect("d2");
    let d3 = UtcDate::new(2024, 7, 30).expect("d3");
    let layer = sample_catalog_layer(
        LayerId::from_raw_for_test(96),
        CatalogMosaicLens::TrueColor,
        false,
        DiffSign::PostMinusPre,
        false,
        CatalogMosaicCompareMode::Single,
    );
    let ctx_proj = project_timeline_context(std::slice::from_ref(&layer));
    let mut clock = SceneClock::from_utc_date(d2);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let left_inset = |vp_w: f32| SHELL_MARGIN_PT + floating_left_panel_width(vp_w) + 8.0;
    let right_col_only = SHELL_MARGIN_PT + RIGHT_CONTROL_COLUMN_WIDTH_PT + 8.0;
    let right_with_inspector = |vp_w: f32| {
        SHELL_MARGIN_PT
            + floating_right_panel_width(vp_w, RIGHT_INSPECTOR_DEFAULT_WIDTH_PT)
            + SHELL_MARGIN_PT
            + RIGHT_CONTROL_COLUMN_WIDTH_PT
            + 8.0
    };

    let scenarios = [
        (
            "1280x800 (Layers + Inspector)",
            egui::vec2(1280.0, 800.0),
            SafeViewportInsets {
                left: left_inset(1280.0),
                right: right_with_inspector(1280.0),
                top: TOP_CHROME_OFFSET_PT,
                bottom: 0.0,
            },
        ),
        (
            "1280x800 (Layers open)",
            egui::vec2(1280.0, 800.0),
            SafeViewportInsets {
                left: left_inset(1280.0),
                right: right_col_only,
                top: TOP_CHROME_OFFSET_PT,
                bottom: 0.0,
            },
        ),
        (
            "900x700 (Layers open)",
            VIEWPORT_NARROW,
            SafeViewportInsets {
                left: left_inset(VIEWPORT_NARROW.x),
                right: right_col_only,
                top: TOP_CHROME_OFFSET_PT,
                bottom: 0.0,
            },
        ),
    ];

    for (label, vp_size, insets) in scenarios {
        let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, vp_size);
        let safe_rect = insets.safe_rect(vp_rect);
        let mut harness = HeadlessUiHarness::new(vp_size);
        let _ = harness.run_frame(Vec::new(), |ui| theme::apply_veldmap_theme(ui.ctx()));
        let mut state = TimelineState::default();

        let settled = harness.run_two_frames(|ui| {
            show_timeline(
                ui.ctx(),
                vp_rect,
                safe_rect,
                TimelineInputs {
                    clock,
                    archive_bounds: (SENTINEL2_ARCHIVE_MIN, d3),
                    date_range: (d1, d3),
                    context: &ctx_proj,
                },
                &mut state,
            )
        });
        let pill_rect = settled.value.1;
        assert_finite_panel_rect(pill_rect, vp_size);
        assert!(
            pill_rect.left() >= safe_rect.left() && pill_rect.right() <= safe_rect.right(),
            "{label}: pill_rect ({pill_rect:?}) must fit strictly within safe_rect ({safe_rect:?})"
        );

        let r_date = find_text_rect(&settled.output.shapes, "2024-07-15 ▾")
            .unwrap_or_else(|| panic!("{label}: missing date pill"));
        let r_1m = find_text_rect(&settled.output.shapes, "1M")
            .unwrap_or_else(|| panic!("{label}: missing 1M span pill"));
        let r_single = find_text_rect(&settled.output.shapes, "Single")
            .unwrap_or_else(|| panic!("{label}: missing Single toggle"));
        let r_cf = find_text_rect(&settled.output.shapes, "Cloud-Free 14d ▾")
            .unwrap_or_else(|| panic!("{label}: missing Cloud-Free toggle"));
        let r_compare = find_text_rect(&settled.output.shapes, "Compare")
            .unwrap_or_else(|| panic!("{label}: missing Compare button"));
        let r_clouds = find_text_rect(&settled.output.shapes, "☁ Clouds ≤35%")
            .or_else(|| find_text_rect(&settled.output.shapes, "☁ ≤35%"))
            .unwrap_or_else(|| panic!("{label}: missing Clouds button"));

        let rects = [
            ("Date", r_date),
            ("1M", r_1m),
            ("Single", r_single),
            ("Cloud-Free", r_cf),
            ("Compare", r_compare),
            ("Clouds", r_clouds),
        ];
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let (la, ra) = rects[i];
                let (lb, rb) = rects[j];
                assert!(
                    !ra.intersects(rb),
                    "{label}: themed controls '{la}' ({ra:?}) and '{lb}' ({rb:?}) must NOT overlap"
                );
            }
        }
    }
}

#[test]
fn timeline_prev_and_next_buttons_never_shift_horizontally_when_showing_date_toggles() {
    use crate::ui::shell::{
        RIGHT_CONTROL_COLUMN_WIDTH_PT, SHELL_MARGIN_PT, TOP_CHROME_OFFSET_PT,
        floating_left_panel_width,
    };
    use crate::ui::test_harness::find_text_rect;

    let d_earlier = UtcDate::new(2026, 11, 15).expect("earlier");
    let d_active = UtcDate::new(2026, 11, 22).expect("active");
    let today = UtcDate::new(2026, 12, 4).expect("today");

    let make_ctx = |winning: Option<UtcDate>, max_cc: f32| {
        let mut layer = sample_catalog_layer(
            LayerId::from_raw_for_test(99),
            CatalogMosaicLens::TrueColor,
            false,
            DiffSign::PostMinusPre,
            false,
            CatalogMosaicCompareMode::Single,
        );
        if let LayerSummaryKind::CatalogMosaic(cm) = &mut layer.kind {
            cm.max_cloud_cover = max_cc;
            cm.temporal_mode = SceneTemporalMode::cloud_free_composite(14);
            cm.winning_center_date = winning;
            cm.discovered_ticks = vec![
                DiscoveredTick::new(d_earlier, Some(2.0), None, true),
                DiscoveredTick::new(d_active, Some(5.0), None, true),
            ];
        }
        project_timeline_context(std::slice::from_ref(&layer))
    };

    let ctx_same_80 = make_ctx(Some(d_active), 80.0);
    let ctx_earlier_80 = make_ctx(Some(d_earlier), 80.0);
    let ctx_same_100 = make_ctx(Some(d_active), 100.0);
    let ctx_earlier_100 = make_ctx(Some(d_earlier), 100.0);

    let mut clock = SceneClock::from_utc_date(d_active);
    clock.set_mode(SceneTemporalMode::cloud_free_composite(14));

    let left_inset = |vp_w: f32| SHELL_MARGIN_PT + floating_left_panel_width(vp_w) + 8.0;
    let right_col = SHELL_MARGIN_PT + RIGHT_CONTROL_COLUMN_WIDTH_PT + 8.0;

    let scenarios = [
        (
            "1440x900 (Layers open)",
            VIEWPORT_DESKTOP,
            SafeViewportInsets {
                left: left_inset(VIEWPORT_DESKTOP.x),
                right: right_col,
                top: TOP_CHROME_OFFSET_PT,
                bottom: 0.0,
            },
            &ctx_same_80,
            &ctx_earlier_80,
            true,
        ),
        (
            "1440x900 (Layers closed)",
            VIEWPORT_DESKTOP,
            SafeViewportInsets {
                left: SHELL_MARGIN_PT,
                right: right_col,
                top: TOP_CHROME_OFFSET_PT,
                bottom: 0.0,
            },
            &ctx_same_80,
            &ctx_earlier_80,
            true,
        ),
        (
            "1280x800 (Layers open)",
            egui::vec2(1280.0, 800.0),
            SafeViewportInsets {
                left: left_inset(1280.0),
                right: right_col,
                top: TOP_CHROME_OFFSET_PT,
                bottom: 0.0,
            },
            &ctx_same_80,
            &ctx_earlier_80,
            true,
        ),
        (
            "1254x800 (exact inner_w=840 threshold, 100% cloud)",
            egui::vec2(1254.0, 800.0),
            SafeViewportInsets {
                left: left_inset(1254.0),
                right: right_col,
                top: TOP_CHROME_OFFSET_PT,
                bottom: 0.0,
            },
            &ctx_same_100,
            &ctx_earlier_100,
            true,
        ),
    ];

    for (label, vp_size, insets, ctx_same, ctx_earlier, expect_showing) in scenarios {
        let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, vp_size);
        let safe_rect = insets.safe_rect(vp_rect);
        let mut harness = HeadlessUiHarness::new(vp_size);
        let _ = harness.run_frame(Vec::new(), |ui| theme::apply_veldmap_theme(ui.ctx()));
        let mut state = TimelineState::default();

        let render = |harness: &mut HeadlessUiHarness,
                      state: &mut TimelineState,
                      context: &TimelineContext| {
            harness.run_two_frames(|ui| {
                show_timeline(
                    ui.ctx(),
                    vp_rect,
                    safe_rect,
                    TimelineInputs {
                        clock,
                        archive_bounds: (SENTINEL2_ARCHIVE_MIN, today),
                        date_range: (today.add_days(-30), today),
                        context,
                    },
                    state,
                )
            })
        };

        let same_frame = render(&mut harness, &mut state, ctx_same);
        let pill_same = same_frame.value.1;
        let prev_same = find_text_rect(&same_frame.output.shapes, "◀ Prev")
            .unwrap_or_else(|| panic!("{label}: missing ◀ Prev (same date)"));
        let next_same = find_text_rect(&same_frame.output.shapes, "Next ▶")
            .unwrap_or_else(|| panic!("{label}: missing Next ▶ (same date)"));
        let r_1m_same = find_text_rect(&same_frame.output.shapes, "1M").expect("1M same");
        let r_cf_same =
            find_text_rect(&same_frame.output.shapes, "Cloud-Free 14d ▾").expect("CF same");
        let r_cmp_same =
            find_text_rect(&same_frame.output.shapes, "Compare").expect("Compare same");

        let earlier_frame = render(&mut harness, &mut state, ctx_earlier);
        let pill_earlier = earlier_frame.value.1;
        let prev_earlier = find_text_rect(&earlier_frame.output.shapes, "◀ Prev")
            .unwrap_or_else(|| panic!("{label}: missing ◀ Prev (earlier date)"));
        let next_earlier = find_text_rect(&earlier_frame.output.shapes, "Next ▶")
            .unwrap_or_else(|| panic!("{label}: missing Next ▶ (earlier date)"));
        let r_1m_earlier = find_text_rect(&earlier_frame.output.shapes, "1M").expect("1M earlier");
        let r_cf_earlier =
            find_text_rect(&earlier_frame.output.shapes, "Cloud-Free 14d ▾").expect("CF earlier");
        let r_cmp_earlier =
            find_text_rect(&earlier_frame.output.shapes, "Compare").expect("Compare earlier");

        assert_eq!(
            (pill_same.width() - pill_earlier.width()).abs(),
            0.0,
            "{label}: Timeline dock width drifted from {:.2} to {:.2} when Showing <date> toggled",
            pill_same.width(),
            pill_earlier.width(),
        );
        assert_eq!(
            (prev_same.left() - prev_earlier.left()).abs(),
            0.0,
            "{label}: ◀ Prev shifted horizontally from {:.2} to {:.2} when Showing <date> toggled",
            prev_same.left(),
            prev_earlier.left(),
        );
        assert_eq!(
            (next_same.left() - next_earlier.left()).abs(),
            0.0,
            "{label}: Next ▶ shifted horizontally from {:.2} to {:.2} when Showing <date> toggled",
            next_same.left(),
            next_earlier.left(),
        );
        assert_eq!(
            (r_1m_same.left() - r_1m_earlier.left()).abs(),
            0.0,
            "{label}: 1M span button shifted horizontally from {:.2} to {:.2}",
            r_1m_same.left(),
            r_1m_earlier.left(),
        );
        assert_eq!(
            (r_cf_same.left() - r_cf_earlier.left()).abs(),
            0.0,
            "{label}: Cloud-Free button shifted horizontally from {:.2} to {:.2}",
            r_cf_same.left(),
            r_cf_earlier.left(),
        );
        assert_eq!(
            (r_cmp_same.left() - r_cmp_earlier.left()).abs(),
            0.0,
            "{label}: Compare button shifted horizontally from {:.2} to {:.2}",
            r_cmp_same.left(),
            r_cmp_earlier.left(),
        );

        let showing_opt = find_text_rect(&earlier_frame.output.shapes, "Showing Nov 15");
        if expect_showing {
            let showing_rect = showing_opt
                .unwrap_or_else(|| panic!("{label}: expected 'Showing Nov 15' on wide desktop"));
            assert!(
                showing_rect.left() >= next_earlier.right(),
                "{label}: 'Showing Nov 15' ({showing_rect:?}) must appear to the right of Next ▶ ({next_earlier:?})"
            );
            let r_single = find_text_rect(&earlier_frame.output.shapes, "Single").expect("Single");
            let r_clouds = find_text_rect(&earlier_frame.output.shapes, "☁ Clouds ≤80%")
                .or_else(|| find_text_rect(&earlier_frame.output.shapes, "☁ Clouds ≤100%"))
                .or_else(|| find_text_rect(&earlier_frame.output.shapes, "☁ ≤80%"))
                .or_else(|| find_text_rect(&earlier_frame.output.shapes, "☁ ≤100%"))
                .expect("Clouds");
            let rects = [
                ("◀ Prev", prev_earlier),
                ("Next ▶", next_earlier),
                ("1M", r_1m_earlier),
                ("Single", r_single),
                ("Cloud-Free", r_cf_earlier),
                ("Showing", showing_rect),
                ("Clouds", r_clouds),
                ("Compare", r_cmp_earlier),
            ];
            for i in 0..rects.len() {
                for j in (i + 1)..rects.len() {
                    let (la, ra) = rects[i];
                    let (lb, rb) = rects[j];
                    assert!(
                        !ra.intersects(rb),
                        "{label}: Row 1 controls '{la}' ({ra:?}) and '{lb}' ({rb:?}) must NOT overlap!"
                    );
                }
            }
        }
    }
}
