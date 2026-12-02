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
    assert_eq!(text, "n/a @ (10,20)");
    assert!(tip.contains("cache-only"), "expected remote hint: {tip}");

    let (_, inspect_tip) = format_cursor_readout(&base, false);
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
                active_basemap_live: true,
                basemap_status: &basemap_status,
                basemap_attribution: Some("Imagery © NASA GIBS · EOX CC BY-NC-SA 4.0"),
                dev_remote_endpoint: dev_remote,
            };

        // 1. Online: renders "Online ▾" and "© Credits", opening popover toggles Metered & Offline.
        let settled = harness
            .run_two_frames(|ui| show_status_bar(ui, make_inputs(false, false, false, None)));
        assert!(output_contains_text(&settled.output.shapes, "Online ▾"));
        assert!(output_contains_text(&settled.output.shapes, "© Credits"));

        // Click "Online ▾" to open unified network popover, then click Metered toggle.
        let _ = harness.click_text("Online ▾", |ui| {
            show_status_bar(ui, make_inputs(false, false, false, None))
        });
        let metered_act = harness.click_text("Metered (Pause background streaming)", |ui| {
            show_status_bar(ui, make_inputs(false, false, false, None))
        });
        assert_eq!(
            metered_act,
            Some(StatusBarAction::SetAutoStreamPaused(true))
        );

        // Reopen unified network popover and click Offline toggle -> emits SetOfflineMode(true).
        let _ = harness.click_text("Online ▾", |ui| {
            show_status_bar(ui, make_inputs(false, false, false, None))
        });
        let offline_act = harness.click_text("Offline Mode (Cache only)", |ui| {
            show_status_bar(ui, make_inputs(false, false, false, None))
        });
        assert_eq!(offline_act, Some(StatusBarAction::SetOfflineMode(true)));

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

        // 2. Metered state displays "Metered ▾".
        let metered_settled =
            harness.run_two_frames(|ui| show_status_bar(ui, make_inputs(false, false, true, None)));
        assert!(output_contains_text(
            &metered_settled.output.shapes,
            "Metered ▾"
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
    }
}
