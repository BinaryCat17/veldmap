use veldmap_core::geo::Camera;

use crate::basemap::BasemapStatusSnapshot;
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect, find_text_rect,
    output_contains_text,
};

use super::*;

#[test]
fn remote_unavailable_cursor_readout_tooltip_explains_cache_only_zoom_behavior() {
    let base = CursorReadout {
        layer_name: "S2 Red".to_owned(),
        is_remote: true,
        pixel: Some((10, 20)),
        source_pixel_size_m: Some((10.0, 10.0)),
        units: None,
        has_affine_scaling: false,
        log10_db: false,
        provenance: None,
        value: CursorReadoutValue::Unavailable,
    };
    let (text, tip) = format_cursor_readout(&base, true);
    assert_eq!(text, "—");
    assert!(
        !text.contains("@ ("),
        "status bar readout must never emit raw pixel coordinates @ (x,y), got {text}"
    );
    assert!(tip.contains("cache-only"), "expected remote hint: {tip}");
    assert!(
        tip.contains("(10,20)"),
        "hover tooltip may still preserve pixel coords: {tip}"
    );

    let (inspect_text, inspect_tip) = format_cursor_readout(&base, false);
    assert_eq!(inspect_text, "n/a @ (10,20)");
    assert!(!inspect_tip.contains("cache-only"));
    assert!(inspect_tip.contains("failed or timed out"));

    let local = CursorReadout {
        is_remote: false,
        ..base.clone()
    };
    let (_, local_tip) = format_cursor_readout(&local, true);
    assert!(!local_tip.contains("cache-only"));

    let bm_scl_missing = CursorReadout {
        value: CursorReadoutValue::BandMath(BandMathReadout {
            formula_label: "NDVI".to_owned(),
            is_scalar: true,
            computed: Some(0.5),
            channels: vec![
                ("NIR".to_owned(), BandChannelSample::Value(0.6)),
                ("Red".to_owned(), BandChannelSample::Value(0.2)),
            ],
            qa_value: None,
            qa_label: None,
            qa_masked: false,
            qa_masked_by: None,
            qa_masked_label: None,
            has_unavailable: true,
        }),
        ..base
    };
    let (_, bm_tip) = format_cursor_readout(&bm_scl_missing, true);
    assert!(bm_tip.contains("cache-only"));
}

#[test]
fn status_bar_unified_network_pill_and_credits_render_and_toggle_cleanly() {
    let camera = Camera::at(42.03, -93.62, 9_500.0);
    let basemap_status = BasemapStatusSnapshot::default();

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);

        let make_inputs =
            |offline_mode: bool,
             offline_locked: bool,
             auto_stream_paused: bool,
             dev_remote: Option<&'static str>| StatusBarInputs {
                cursor_geo: Some((42.03, -93.62)),
                cursor_readout: None,
                topmost_source_px: Some((10.0, 10.0)),
                camera: &camera,
                viewport_height_px: f64::from(viewport.y),
                status_notice: None,
                offline_mode,
                offline_locked,
                auto_stream_paused,
                received_bytes: 2 * 1024 * 1024,
                network_activity: NetworkActivityBreakdown::default(),
                active_basemap_live: true,
                basemap_status: &basemap_status,
                basemap_attribution: Some("Imagery © NASA GIBS · EOX CC BY-NC-SA 4.0"),
                dev_remote_endpoint: dev_remote,
                timeline_rect: None,
                layers_open: true,
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
            };

        // 1. Online: renders "Online ▴" and "© Credits", opening popover toggles Metered & Offline.
        let settled = harness
            .run_two_frames(|ui| show_status_bar(ui, make_inputs(false, false, false, None)));
        assert!(output_contains_text(&settled.output.shapes, "Online ▴"));
        assert!(output_contains_text(&settled.output.shapes, "© Credits"));
        let cursor_rect = find_text_rect(&settled.output.shapes, "Cursor:").expect("Cursor: label");
        assert!(
            cursor_rect.left() >= 8.0,
            "Status bar Cursor: label must have >= 8 pt left margin, got {cursor_rect:?}"
        );

        // Click "Online ▴" to open unified network popover, then click Metered toggle.
        // Popover MUST stay open after toggling Metered so the user sees the mode switch
        // and can immediately toggle Offline without reopening!
        let _ = harness.click_text("Online ▴", |ui| {
            show_status_bar(ui, make_inputs(false, false, false, None))
        });
        let metered_act = harness.click_text("Metered (Pause background streaming)", |ui| {
            show_status_bar(ui, make_inputs(false, false, false, None))
        });
        assert_eq!(
            metered_act,
            Some(StatusBarAction::SetAutoStreamPaused(true))
        );

        // Popover stays open -> click Offline toggle directly without reopening!
        let offline_act = harness.click_text("Offline Mode (Cache only)", |ui| {
            show_status_bar(ui, make_inputs(false, false, true, None))
        });
        assert_eq!(offline_act, Some(StatusBarAction::SetOfflineMode(true)));
        let still_open = harness.run_frame(Vec::new(), |ui| {
            show_status_bar(ui, make_inputs(true, false, true, None))
        });
        assert!(
            output_contains_text(&still_open.output.shapes, "Offline Mode (Cache only)"),
            "Network popover must remain open after toggling Offline Mode"
        );

        // Click "© Credits" popover and verify basemap attribution text is visible.
        let _ = harness.click_text("© Credits", |ui| {
            show_status_bar(ui, make_inputs(false, false, false, None))
        });
        let credits_frame = harness.run_frame(Vec::new(), |ui| {
            show_status_bar(ui, make_inputs(false, false, false, None))
        });
        assert!(output_contains_text(
            &credits_frame.output.shapes,
            "Imagery © NASA GIBS"
        ));

        // 2. Metered state displays "Metered ▴".
        let metered_settled =
            harness.run_two_frames(|ui| show_status_bar(ui, make_inputs(false, false, true, None)));
        assert!(output_contains_text(
            &metered_settled.output.shapes,
            "Metered ▴"
        ));

        // 3. Air-gap locked displays disabled "Offline (locked)" + optional [REMOTE] badge.
        let locked_settled = harness.run_two_frames(|ui| {
            show_status_bar(ui, make_inputs(true, true, false, Some("127.0.0.1:49152")))
        });
        let locked_rect = find_text_rect(&locked_settled.output.shapes, "Offline (locked)")
            .expect("locked pill rect");
        assert_finite_panel_rect(locked_rect, viewport);
        let remote_rect =
            find_text_rect(&locked_settled.output.shapes, "[REMOTE]").expect("[REMOTE] badge rect");
        assert_finite_panel_rect(remote_rect, viewport);

        // 4. Unified Online (N) ▴ aggregates basemap + Sentinel-2 + DEM + STAC/COG and shows breakdown.
        let mut active_inputs = make_inputs(false, false, false, None);
        active_inputs.network_activity = NetworkActivityBreakdown {
            basemap: 2,
            catalog_mosaic: 5,
            dem_mosaic: 1,
            other_remote: 1,
        };
        assert_eq!(active_inputs.network_activity.total(), 9);
        let active_settled = harness.run_two_frames(|ui| show_status_bar(ui, active_inputs));
        assert!(
            output_contains_text(&active_settled.output.shapes, "Online (9) ▴"),
            "status bar must display unified Online (9) ▴ across all remote sources"
        );
        let _ = harness.click_text("Online (9) ▴", |ui| show_status_bar(ui, active_inputs));
        let pop_frame = harness.run_frame(Vec::new(), |ui| show_status_bar(ui, active_inputs));
        assert!(output_contains_text(
            &pop_frame.output.shapes,
            "Sentinel-2: 5"
        ));
        assert!(output_contains_text(&pop_frame.output.shapes, "DEM: 1"));
    }
}

#[test]
fn status_bar_off_globe_dim_cursor_atomic_shedding_and_network_popover_clears_timeline() {
    let camera = Camera::at(42.03, -93.62, 9_500.0);
    let basemap_status = BasemapStatusSnapshot::default();

    // 1. Off globe renders subtle "Cursor: —" and never "Off globe".
    let mut narrow = HeadlessUiHarness::narrow();
    let off_globe = narrow.run_two_frames(|ui| {
        show_status_bar(
            ui,
            StatusBarInputs {
                cursor_geo: None,
                cursor_readout: None,
                topmost_source_px: Some((10.0, 10.0)),
                camera: &camera,
                viewport_height_px: f64::from(VIEWPORT_NARROW.y),
                status_notice: None,
                offline_mode: false,
                offline_locked: false,
                auto_stream_paused: false,
                received_bytes: 0,
                network_activity: NetworkActivityBreakdown::default(),
                active_basemap_live: true,
                basemap_status: &basemap_status,
                basemap_attribution: None,
                dev_remote_endpoint: Some("127.0.0.1:49152"),
                timeline_rect: None,
                layers_open: true,
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
            },
        )
    });
    assert!(output_contains_text(&off_globe.output.shapes, "Cursor: —"));
    assert!(!output_contains_text(&off_globe.output.shapes, "Off globe"));

    // 2. At 1024 px with active cursor + [REMOTE], Center and Src shed atomically
    //    while GSD stays visible with clean clearance before [REMOTE].
    let vp_1024 = egui::vec2(1024.0, 700.0);
    let mut laptop = HeadlessUiHarness::new(vp_1024);
    let active_1024 = laptop.run_two_frames(|ui| {
        show_status_bar(
            ui,
            StatusBarInputs {
                cursor_geo: Some((42.03, -93.62)),
                cursor_readout: None,
                topmost_source_px: Some((10.0, 10.0)),
                camera: &camera,
                viewport_height_px: f64::from(vp_1024.y),
                status_notice: None,
                offline_mode: false,
                offline_locked: false,
                auto_stream_paused: false,
                received_bytes: 0,
                network_activity: NetworkActivityBreakdown::default(),
                active_basemap_live: true,
                basemap_status: &basemap_status,
                basemap_attribution: None,
                dev_remote_endpoint: Some("127.0.0.1:49152"),
                timeline_rect: None,
                layers_open: true,
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
            },
        )
    });
    assert!(!output_contains_text(&active_1024.output.shapes, "Center:"));
    assert!(!output_contains_text(&active_1024.output.shapes, "Src:"));
    let gsd_rect = find_text_rect(&active_1024.output.shapes, "GSD:").expect("GSD rect at 1024 px");
    let remote_rect =
        find_text_rect(&active_1024.output.shapes, "[REMOTE]").expect("[REMOTE] rect at 1024 px");
    assert!(
        gsd_rect.right() <= remote_rect.left() - 8.0,
        "left telemetry ({gsd_rect:?}) must keep clean clearance before [REMOTE] ({remote_rect:?})"
    );

    // At 900 px (< 940 pt threshold), GSD also sheds cleanly.
    let active_narrow = narrow.run_two_frames(|ui| {
        show_status_bar(
            ui,
            StatusBarInputs {
                cursor_geo: Some((42.03, -93.62)),
                cursor_readout: None,
                topmost_source_px: Some((10.0, 10.0)),
                camera: &camera,
                viewport_height_px: f64::from(VIEWPORT_NARROW.y),
                status_notice: None,
                offline_mode: false,
                offline_locked: false,
                auto_stream_paused: false,
                received_bytes: 0,
                network_activity: NetworkActivityBreakdown::default(),
                active_basemap_live: true,
                basemap_status: &basemap_status,
                basemap_attribution: None,
                dev_remote_endpoint: Some("127.0.0.1:49152"),
                timeline_rect: None,
                layers_open: true,
                active_basemap: BasemapSelection::BundledBlueMarble,
                custom_xyz_configured: false,
            },
        )
    });
    assert!(!output_contains_text(&active_narrow.output.shapes, "GSD:"));

    // 3. When Timeline overlaps the Online popover horizontally, the popover anchors
    //    cleanly ABOVE `timeline_rect.top() - 8.0`.
    let mut desktop = HeadlessUiHarness::desktop();
    let tl_rect = egui::Rect::from_min_max(
        egui::pos2(660.0, VIEWPORT_DESKTOP.y - 104.0),
        egui::pos2(VIEWPORT_DESKTOP.x - 16.0, VIEWPORT_DESKTOP.y - 34.0),
    );
    let make_tl_inputs = || StatusBarInputs {
        cursor_geo: None,
        cursor_readout: None,
        topmost_source_px: None,
        camera: &camera,
        viewport_height_px: f64::from(VIEWPORT_DESKTOP.y),
        status_notice: None,
        offline_mode: false,
        offline_locked: false,
        auto_stream_paused: false,
        received_bytes: 1024,
        network_activity: NetworkActivityBreakdown::default(),
        active_basemap_live: true,
        basemap_status: &basemap_status,
        basemap_attribution: None,
        dev_remote_endpoint: None,
        timeline_rect: Some(tl_rect),
        layers_open: true,
        active_basemap: BasemapSelection::BundledBlueMarble,
        custom_xyz_configured: false,
    };
    let _ = desktop.click_text("Online ▴", |ui| show_status_bar(ui, make_tl_inputs()));
    let pop = desktop.run_frame(Vec::new(), |ui| show_status_bar(ui, make_tl_inputs()));
    let offline_cb_rect = find_text_rect(&pop.output.shapes, "Offline Mode (Cache only)")
        .expect("network popover checkbox must render");
    assert!(
        offline_cb_rect.bottom() <= tl_rect.top(),
        "Network popover ({offline_cb_rect:?}) must sit cleanly above overlapping Timeline ({tl_rect:?})"
    );

    // 4. `© Credits` popover also anchors cleanly upward above an overlapping Timeline.
    let _ = desktop.click_text("© Credits", |ui| show_status_bar(ui, make_tl_inputs()));
    let credits_pop = desktop.run_frame(Vec::new(), |ui| show_status_bar(ui, make_tl_inputs()));
    let credits_hdr = find_text_rect(&credits_pop.output.shapes, "DATA & IMAGERY CREDITS")
        .expect("credits popover header must render");
    let credits_body = find_text_rect(&credits_pop.output.shapes, "Natural Earth")
        .expect("credits popover body must render");
    assert!(
        credits_body.bottom() <= tl_rect.top(),
        "Credits popover ({credits_body:?}) must sit cleanly above overlapping Timeline ({tl_rect:?})"
    );
    assert!(credits_hdr.right() <= VIEWPORT_DESKTOP.x);
}

#[test]
fn status_bar_formats_human_readable_scl_mask_reasons() {
    let base = CursorReadout {
        layer_name: "Sentinel-2 L2A".to_owned(),
        is_remote: true,
        pixel: Some((12, 34)),
        source_pixel_size_m: Some((10.0, 10.0)),
        units: None,
        has_affine_scaling: false,
        log10_db: false,
        provenance: None,
        value: CursorReadoutValue::Unavailable,
    };

    // SCL 0 (No Data) -> "NDVI: Masked (No data)" (never cryptic "nodata [masked] · QA 0").
    let no_data = CursorReadout {
        value: CursorReadoutValue::BandMath(BandMathReadout {
            formula_label: "NDVI".to_owned(),
            is_scalar: true,
            computed: None,
            channels: vec![
                ("NIR".to_owned(), BandChannelSample::Nodata),
                ("Red".to_owned(), BandChannelSample::Nodata),
            ],
            qa_value: Some(0),
            qa_label: Some("No Data".to_owned()),
            qa_masked: true,
            qa_masked_by: Some(0),
            qa_masked_label: Some("No Data".to_owned()),
            has_unavailable: false,
        }),
        ..base.clone()
    };
    let (txt_nd, tip_nd) = format_cursor_readout(&no_data, true);
    assert_eq!(txt_nd, "NDVI: Masked (No data)");
    assert!(!txt_nd.contains("QA 0"));
    assert!(tip_nd.contains("QA 0: No Data"));

    // SCL 9 (Cloud High Prob.) with computed scalar -> "NDVI: 0.12 · Masked (Cloud)".
    let cloud = CursorReadout {
        value: CursorReadoutValue::BandMath(BandMathReadout {
            formula_label: "NDVI".to_owned(),
            is_scalar: true,
            computed: Some(0.12),
            channels: vec![
                ("NIR".to_owned(), BandChannelSample::Value(0.8)),
                ("Red".to_owned(), BandChannelSample::Value(0.6)),
            ],
            qa_value: Some(9),
            qa_label: Some("Cloud High Prob.".to_owned()),
            qa_masked: true,
            qa_masked_by: Some(9),
            qa_masked_label: Some("Cloud High Prob.".to_owned()),
            has_unavailable: false,
        }),
        ..base.clone()
    };
    let (txt_cloud, _) = format_cursor_readout(&cloud, true);
    assert!(txt_cloud.contains("Masked (Cloud)"), "got {txt_cloud}");
    assert!(!txt_cloud.contains("[masked]"));

    // SCL 3 (Cloud Shadows) -> "Masked (Cloud shadow)".
    let shadow = CursorReadout {
        value: CursorReadoutValue::BandMath(BandMathReadout {
            formula_label: "NDVI".to_owned(),
            is_scalar: true,
            computed: None,
            channels: vec![],
            qa_value: Some(3),
            qa_label: Some("Cloud Shadows".to_owned()),
            qa_masked: true,
            qa_masked_by: Some(3),
            qa_masked_label: Some("Cloud Shadows".to_owned()),
            has_unavailable: false,
        }),
        ..base.clone()
    };
    let (txt_shadow, _) = format_cursor_readout(&shadow, true);
    assert_eq!(txt_shadow, "NDVI: Masked (Cloud shadow)");

    // Dilated cloud-edge masking on clear center Vegetation (SCL 4 masked by neighbor SCL 9):
    // primary readout MUST report the dilated trigger class ("Masked (Cloud edge)"),
    // NEVER the clear center class ("Masked (Vegetation)"), while hover_extra shows both.
    let dilated_cloud_edge = CursorReadout {
        value: CursorReadoutValue::BandMath(BandMathReadout {
            formula_label: "NDVI".to_owned(),
            is_scalar: true,
            computed: Some(0.62),
            channels: vec![
                ("NIR".to_owned(), BandChannelSample::Value(0.42)),
                ("Red".to_owned(), BandChannelSample::Value(0.10)),
            ],
            qa_value: Some(4),
            qa_label: Some("Vegetation".to_owned()),
            qa_masked: true,
            qa_masked_by: Some(9),
            qa_masked_label: Some("Cloud High Prob.".to_owned()),
            has_unavailable: false,
        }),
        ..base.clone()
    };
    let (txt_edge, tip_edge) = format_cursor_readout(&dilated_cloud_edge, true);
    assert!(
        txt_edge.contains("Masked (Cloud edge)"),
        "dilated cloud-edge readout must report trigger edge, got: {txt_edge}"
    );
    assert!(
        !txt_edge.contains("Masked (Vegetation)"),
        "dilated cloud-edge readout must NEVER claim Masked (Vegetation), got: {txt_edge}"
    );
    assert!(
        tip_edge.contains("QA 4: Vegetation · masked by Cloud High Prob. edge"),
        "hover tooltip must include both center and trigger edge class, got: {tip_edge}"
    );

    // Dilated cloud-shadow edge (SCL 4 center masked by SCL 3 shadow neighbor).
    let dilated_shadow_edge = CursorReadout {
        value: CursorReadoutValue::BandMath(BandMathReadout {
            formula_label: "NDVI".to_owned(),
            is_scalar: true,
            computed: None,
            channels: vec![],
            qa_value: Some(4),
            qa_label: Some("Vegetation".to_owned()),
            qa_masked: true,
            qa_masked_by: Some(3),
            qa_masked_label: Some("Cloud Shadows".to_owned()),
            has_unavailable: false,
        }),
        ..base
    };
    let (txt_sh_edge, tip_sh_edge) = format_cursor_readout(&dilated_shadow_edge, true);
    assert_eq!(txt_sh_edge, "NDVI: Masked (Cloud shadow edge)");
    assert!(tip_sh_edge.contains("QA 4: Vegetation · masked by Cloud Shadows edge"));
}

#[test]
fn status_bar_collapsed_layers_basemap_trigger_opens_popover_and_emits_selection() {
    let camera = Camera::at(42.03, -93.62, 9_500.0);
    let basemap_status = BasemapStatusSnapshot::default();
    let tl_rect = egui::Rect::from_min_max(
        egui::pos2(660.0, VIEWPORT_DESKTOP.y - 104.0),
        egui::pos2(VIEWPORT_DESKTOP.x - 16.0, VIEWPORT_DESKTOP.y - 34.0),
    );
    let make_inputs = |layers_open: bool| StatusBarInputs {
        cursor_geo: None,
        cursor_readout: None,
        topmost_source_px: None,
        camera: &camera,
        viewport_height_px: f64::from(VIEWPORT_DESKTOP.y),
        status_notice: None,
        offline_mode: false,
        offline_locked: false,
        auto_stream_paused: false,
        received_bytes: 0,
        network_activity: NetworkActivityBreakdown::default(),
        active_basemap_live: true,
        basemap_status: &basemap_status,
        basemap_attribution: None,
        dev_remote_endpoint: None,
        timeline_rect: Some(tl_rect),
        layers_open,
        active_basemap: BasemapSelection::EoxSentinel2Cloudless,
        custom_xyz_configured: false,
    };

    let mut harness = HeadlessUiHarness::desktop();

    // When Layers drawer is open, the collapsed-only StatusBar basemap pill stays hidden.
    let open_frame = harness.run_two_frames(|ui| show_status_bar(ui, make_inputs(true)));
    assert!(
        !output_contains_text(&open_frame.output.shapes, "Base: EOX ▾"),
        "Basemap StatusBar pill must hide while Layers drawer is open"
    );

    // When Layers drawer is collapsed, `Base: EOX ▾` appears right next to `© Credits`
    // and opens an upward basemap selector popover cleanly above Timeline.
    let collapsed = harness.run_two_frames(|ui| show_status_bar(ui, make_inputs(false)));
    let base_rect =
        find_text_rect(&collapsed.output.shapes, "Base: EOX ▾").expect("Base: EOX ▾ pill");
    let credits_rect =
        find_text_rect(&collapsed.output.shapes, "© Credits").expect("© Credits pill");
    assert!(
        base_rect.right() < credits_rect.left(),
        "Base: EOX ▾ ({base_rect:?}) should sit cleanly beside © Credits ({credits_rect:?})"
    );

    let _ = harness.click_text("Base: EOX ▾", |ui| {
        show_status_bar(ui, make_inputs(false))
    });
    let pop = harness.run_frame(Vec::new(), |ui| show_status_bar(ui, make_inputs(false)));
    let hdr_rect =
        find_text_rect(&pop.output.shapes, "MAP BASE").expect("basemap popover MAP BASE header");
    assert!(
        hdr_rect.bottom() <= tl_rect.top(),
        "Basemap popover ({hdr_rect:?}) must anchor strictly above overlapping Timeline ({tl_rect:?})"
    );

    let picked = harness.click_text(BasemapSelection::NasaGibsBlueMarble.label(), |ui| {
        show_status_bar(ui, make_inputs(false))
    });
    assert_eq!(
        picked,
        Some(StatusBarAction::SelectBasemap(
            BasemapSelection::NasaGibsBlueMarble
        ))
    );
}

#[test]
fn status_bar_never_emits_pixel_coords_or_contradictory_na_qa_and_keeps_center_stable() {
    let base = CursorReadout {
        layer_name: "Sentinel-2 L2A".to_owned(),
        is_remote: true,
        pixel: Some((4110, 6249)),
        source_pixel_size_m: Some((10.0, 10.0)),
        units: None,
        has_affine_scaling: false,
        log10_db: false,
        provenance: None,
        value: CursorReadoutValue::Unavailable,
    };

    // 1. Unavailable NDVI with cached SCL=4 Vegetation MUST suppress the QA suffix:
    //    NEVER emit "NDVI: n/a · Vegetation"!
    let ndvi_na_with_scl = CursorReadout {
        value: CursorReadoutValue::BandMath(BandMathReadout {
            formula_label: "NDVI".to_owned(),
            is_scalar: true,
            computed: None,
            channels: vec![
                ("NIR".to_owned(), BandChannelSample::Unavailable),
                ("Red".to_owned(), BandChannelSample::Unavailable),
            ],
            qa_value: Some(4),
            qa_label: Some("Vegetation".to_owned()),
            qa_masked: false,
            qa_masked_by: None,
            qa_masked_label: None,
            has_unavailable: true,
        }),
        ..base.clone()
    };
    let (ndvi_txt, _) = format_cursor_readout(&ndvi_na_with_scl, true);
    assert_eq!(ndvi_txt, "NDVI: —");
    assert!(!ndvi_txt.contains("n/a"));
    assert!(!ndvi_txt.contains("Vegetation"));

    // 2. NO status-bar readout variant may emit raw pixel coordinates `@ (col,row)`.
    let variants = [
        CursorReadoutValue::Rgba([120, 180, 90, 255]),
        CursorReadoutValue::Scalar {
            raw: 1450.0,
            physical: 1450.0,
        },
        CursorReadoutValue::Categorical {
            class_id: 4,
            class_name: Some("Vegetation"),
        },
        CursorReadoutValue::Pending,
        CursorReadoutValue::Nodata,
        CursorReadoutValue::Unavailable,
    ];
    for val in variants {
        let ro = CursorReadout {
            value: val,
            ..base.clone()
        };
        let (txt, _) = format_cursor_readout(&ro, true);
        assert!(
            !txt.contains("@ (") && !txt.contains("4110"),
            "status bar text must never contain raw pixel coordinates: {txt}"
        );
    }

    // 3. Full rendered status bar on wide desktop viewport: bare Unavailable readout omits
    //    `@ (4110,6249)` and `Center:` stays stable as cursor raster readout widths vary.
    let camera = Camera::at(42.03, -93.62, 9_500.0);
    let basemap_status = BasemapStatusSnapshot::default();
    let vp_wide = egui::vec2(1440.0, 800.0);
    let mut harness = HeadlessUiHarness::new(vp_wide);

    let render_with = |harness: &mut HeadlessUiHarness, ro: Option<&CursorReadout>| {
        harness.run_two_frames(|ui| {
            show_status_bar(
                ui,
                StatusBarInputs {
                    cursor_geo: Some((42.03, -93.62)),
                    cursor_readout: ro,
                    topmost_source_px: Some((10.0, 10.0)),
                    camera: &camera,
                    viewport_height_px: f64::from(vp_wide.y),
                    status_notice: None,
                    offline_mode: false,
                    offline_locked: false,
                    auto_stream_paused: false,
                    received_bytes: 0,
                    network_activity: NetworkActivityBreakdown::default(),
                    active_basemap_live: true,
                    basemap_status: &basemap_status,
                    basemap_attribution: None,
                    dev_remote_endpoint: None,
                    timeline_rect: None,
                    layers_open: true,
                    active_basemap: BasemapSelection::BundledBlueMarble,
                    custom_xyz_configured: false,
                },
            )
        })
    };

    let unavail_frame = render_with(&mut harness, Some(&base));
    assert!(!output_contains_text(
        &unavail_frame.output.shapes,
        "@ (4110"
    ));
    assert!(!output_contains_text(&unavail_frame.output.shapes, "n/a"));

    let short_ndvi = CursorReadout {
        value: CursorReadoutValue::BandMath(BandMathReadout {
            formula_label: "NDVI".to_owned(),
            is_scalar: true,
            computed: Some(0.42),
            channels: vec![],
            qa_value: Some(6),
            qa_label: Some("Water".to_owned()),
            qa_masked: false,
            qa_masked_by: None,
            qa_masked_label: None,
            has_unavailable: false,
        }),
        ..base.clone()
    };
    let longer_ndvi = CursorReadout {
        value: CursorReadoutValue::BandMath(BandMathReadout {
            formula_label: "NDVI".to_owned(),
            is_scalar: true,
            computed: Some(0.684),
            channels: vec![],
            qa_value: Some(4),
            qa_label: Some("Vegetation".to_owned()),
            qa_masked: false,
            qa_masked_by: None,
            qa_masked_label: None,
            has_unavailable: false,
        }),
        ..base
    };
    let f_short = render_with(&mut harness, Some(&short_ndvi));
    let f_long = render_with(&mut harness, Some(&longer_ndvi));
    assert_eq!(
        output_contains_text(&f_short.output.shapes, "Center:"),
        output_contains_text(&f_long.output.shapes, "Center:"),
        "Center: visibility must not flicker between adjacent raster pixel readouts"
    );
}
