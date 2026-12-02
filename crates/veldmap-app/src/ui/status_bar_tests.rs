use veldmap_core::geo::Camera;

use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect, find_text_rect,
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
    assert!(
        !inspect_tip.contains("cache-only"),
        "inspect popover must not show cache-only hover hint: {inspect_tip}"
    );
    assert!(
        inspect_tip.contains("failed or timed out"),
        "inspect popover should explain remote read failure: {inspect_tip}"
    );

    let local = CursorReadout {
        is_remote: false,
        ..base.clone()
    };
    let (_, local_tip) = format_cursor_readout(&local, true);
    assert!(!local_tip.contains("cache-only"));

    // BandMath where float bands are cached but active remote SCL mask is uncached.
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
    assert!(
        bm_tip.contains("cache-only"),
        "expected remote cache-only hint when BandMath has_unavailable is true: {bm_tip}"
    );
}

#[test]
fn status_bar_offline_pill_smoke_and_toggle_at_desktop_and_narrow_viewports() {
    let camera = Camera::at(42.03, -93.62, 9_500.0);

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);

        // 1. Online -> clicking "Online" emits SetOfflineMode(true).
        let to_offline = harness.click_text("Online", |ui| {
            show_status_bar(
                ui,
                StatusBarInputs {
                    cursor_geo: Some((42.03, -93.62)),
                    cursor_readout: None,
                    topmost_source_px: Some((10.0, 10.0)),
                    camera: &camera,
                    viewport_height_px: f64::from(viewport.y),
                    status_notice: None,
                    offline_mode: false,
                    offline_locked: false,
                    dev_remote_endpoint: None,
                },
            )
        });
        assert_eq!(to_offline, Some(StatusBarAction::SetOfflineMode(true)));

        // 2. Offline -> clicking "Offline" emits SetOfflineMode(false).
        let to_online = harness.click_text("Offline", |ui| {
            show_status_bar(
                ui,
                StatusBarInputs {
                    cursor_geo: Some((42.03, -93.62)),
                    cursor_readout: None,
                    topmost_source_px: Some((10.0, 10.0)),
                    camera: &camera,
                    viewport_height_px: f64::from(viewport.y),
                    status_notice: Some("Switched to Offline Mode."),
                    offline_mode: true,
                    offline_locked: false,
                    dev_remote_endpoint: None,
                },
            )
        });
        assert_eq!(to_online, Some(StatusBarAction::SetOfflineMode(false)));

        // 3. Air-gap locked -> renders "Offline (locked)" disabled pill, emits None on click.
        let locked_settled = harness.run_two_frames(|ui| {
            show_status_bar(
                ui,
                StatusBarInputs {
                    cursor_geo: None,
                    cursor_readout: None,
                    topmost_source_px: None,
                    camera: &camera,
                    viewport_height_px: f64::from(viewport.y),
                    status_notice: None,
                    offline_mode: true,
                    offline_locked: true,
                    dev_remote_endpoint: None,
                },
            )
        });
        let pill_rect = find_text_rect(&locked_settled.output.shapes, "Offline (locked)")
            .expect("locked pill rect");
        assert_finite_panel_rect(pill_rect, viewport);
        let (p, r) = harness.click_at(pill_rect.center(), |ui| {
            show_status_bar(
                ui,
                StatusBarInputs {
                    cursor_geo: None,
                    cursor_readout: None,
                    topmost_source_px: None,
                    camera: &camera,
                    viewport_height_px: f64::from(viewport.y),
                    status_notice: None,
                    offline_mode: true,
                    offline_locked: true,
                    dev_remote_endpoint: None,
                },
            )
        });
        assert_eq!(p.value, None);
        assert_eq!(r.value, None);

        // 4. Active dev-remote badge renders cleanly alongside Offline (locked).
        let remote_settled = harness.run_two_frames(|ui| {
            show_status_bar(
                ui,
                StatusBarInputs {
                    cursor_geo: None,
                    cursor_readout: None,
                    topmost_source_px: None,
                    camera: &camera,
                    viewport_height_px: f64::from(viewport.y),
                    status_notice: None,
                    offline_mode: true,
                    offline_locked: true,
                    dev_remote_endpoint: Some("127.0.0.1:49152"),
                },
            )
        });
        let remote_rect =
            find_text_rect(&remote_settled.output.shapes, "[REMOTE]").expect("[REMOTE] badge rect");
        assert_finite_panel_rect(remote_rect, viewport);
        let locked_with_remote = find_text_rect(&remote_settled.output.shapes, "Offline (locked)")
            .expect("locked pill rect alongside [REMOTE]");
        assert_finite_panel_rect(locked_with_remote, viewport);
    }
}
