use crate::export::{CartographicExportOptions, ExportMapLayout};
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect,
    output_contains_text,
};

use super::{ExportPngUiAction, ExportPngWindowInputs, show_export_png_window};

#[test]
fn export_png_modal_renders_finite_rect_and_emits_actions_at_both_viewports() {
    for (mut harness, viewport) in [
        (HeadlessUiHarness::desktop(), VIEWPORT_DESKTOP),
        (HeadlessUiHarness::narrow(), VIEWPORT_NARROW),
    ] {
        let mut open = true;
        let mut options = CartographicExportOptions {
            layout: ExportMapLayout::PrintableTemplate,
            caption_text: "Sentinel-2 NDVI \u{00B7} 2024-07-15".to_owned(),
            ..CartographicExportOptions::default()
        };
        let inputs = ExportPngWindowInputs {
            viewport_px: Some((1280, 800)),
            has_colorbar: true,
            has_legend: true,
            has_kpi_table: true,
            kpi_table_title: Some("AOI Zonal Summary"),
            provenance_preview: Some("Sentinel-2 L2A \u{00B7} Single Pass \u{00B7} 2024-07-15"),
            crs_preview: Some("CRS: MGRS UTM \u{00B7} Vectors: EPSG:32632"),
            busy: false,
            last_notice: None,
        };

        let settled = harness
            .run_two_frames(|ui| show_export_png_window(ui.ctx(), &mut open, &mut options, inputs));
        assert!(open);
        assert_eq!(settled.value.0, None);
        let modal_rect = settled
            .value
            .1
            .expect("open Export PNG modal must return a finite rect");
        assert_finite_panel_rect(modal_rect, viewport);
        assert!(modal_rect.width() >= 200.0);
        assert!(modal_rect.height() >= 140.0);
        assert!(output_contains_text(
            &settled.output.shapes,
            "Printable Template"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "Viewport size: 1280 × 800 px"
        ));
        assert!(!output_contains_text(
            &settled.output.shapes,
            "composited off the UI thread"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "AOI Zonal Summary"
        ));

        let reset_act = harness.click_text("Reset", |ui| {
            show_export_png_window(ui.ctx(), &mut open, &mut options, inputs).0
        });
        assert_eq!(reset_act, Some(ExportPngUiAction::ResetCaption));

        let save_act = harness.click_text("Save PNG\u{2026}", |ui| {
            show_export_png_window(ui.ctx(), &mut open, &mut options, inputs).0
        });
        assert_eq!(save_act, Some(ExportPngUiAction::SaveAs));
    }
}

#[test]
fn export_png_modal_closed_returns_none_rect_and_switches_layout_mode() {
    let mut harness = HeadlessUiHarness::desktop();
    let mut open = false;
    let mut options = CartographicExportOptions::default();
    let inputs = ExportPngWindowInputs {
        viewport_px: Some((1280, 800)),
        has_colorbar: false,
        has_legend: false,
        has_kpi_table: false,
        kpi_table_title: None,
        provenance_preview: None,
        crs_preview: None,
        busy: false,
        last_notice: Some("Saved PNG map.png"),
    };

    let closed = harness
        .run_two_frames(|ui| show_export_png_window(ui.ctx(), &mut open, &mut options, inputs));
    assert_eq!(closed.value, (None, None));

    open = true;
    assert_eq!(options.layout, ExportMapLayout::ViewportOverlay);
    let _ = harness.click_text("Printable Template", |ui| {
        show_export_png_window(ui.ctx(), &mut open, &mut options, inputs).0
    });
    assert_eq!(options.layout, ExportMapLayout::PrintableTemplate);

    // Switching to 2× Print updates scale_factor and displays doubled output pixels.
    let _ = harness.click_text("2× Print", |ui| {
        show_export_png_window(ui.ctx(), &mut open, &mut options, inputs).0
    });
    assert_eq!(
        options.scale_factor,
        crate::export::ExportScaleFactor::Print2x
    );
    let scaled = harness
        .run_two_frames(|ui| show_export_png_window(ui.ctx(), &mut open, &mut options, inputs));
    assert!(output_contains_text(
        &scaled.output.shapes,
        "2560 × 1600 px"
    ));
}

#[test]
fn export_png_modal_guards_backdrop_and_escape_while_busy() {
    use eframe::egui;

    let mut harness = HeadlessUiHarness::desktop();
    let mut open = true;
    let mut options = CartographicExportOptions::default();
    let busy_inputs = ExportPngWindowInputs {
        viewport_px: Some((1280, 800)),
        has_colorbar: false,
        has_legend: false,
        has_kpi_table: false,
        kpi_table_title: None,
        provenance_preview: None,
        crs_preview: None,
        busy: true,
        last_notice: None,
    };

    let settled = harness.run_two_frames(|ui| {
        show_export_png_window(ui.ctx(), &mut open, &mut options, busy_inputs)
    });
    assert!(open);
    let modal_rect = settled.value.1.expect("busy Export PNG modal rect");

    // Backdrop click outside modal must NOT close while busy.
    let outside = egui::pos2(24.0, 24.0);
    assert!(!modal_rect.contains(outside));
    let _ = harness.click_at(outside, |ui| {
        show_export_png_window(ui.ctx(), &mut open, &mut options, busy_inputs)
    });
    assert!(open, "backdrop click must not close busy Export PNG modal");

    // Pressing Escape must NOT close while busy.
    let esc_event = egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let _ = harness.run_frame(vec![esc_event.clone()], |ui| {
        show_export_png_window(ui.ctx(), &mut open, &mut options, busy_inputs)
    });
    assert!(open, "Escape must not close busy Export PNG modal");

    // Once idle (`busy: false`), Escape closes the modal cleanly.
    let idle_inputs = ExportPngWindowInputs {
        busy: false,
        ..busy_inputs
    };
    let _ = harness.run_frame(vec![esc_event], |ui| {
        show_export_png_window(ui.ctx(), &mut open, &mut options, idle_inputs)
    });
    assert!(!open, "Escape must close idle Export PNG modal");
}

#[test]
fn export_png_modal_preflight_warns_and_disables_save_when_print_2x_exceeds_bounds() {
    let mut harness = HeadlessUiHarness::desktop();
    let mut open = true;
    let mut options = CartographicExportOptions {
        layout: ExportMapLayout::PrintableTemplate,
        scale_factor: crate::export::ExportScaleFactor::Print2x,
        caption_text: "Oversized Sheet".to_owned(),
        ..CartographicExportOptions::default()
    };
    let inputs = ExportPngWindowInputs {
        viewport_px: Some((5000, 3600)),
        has_colorbar: true,
        has_legend: true,
        has_kpi_table: true,
        kpi_table_title: Some("AOI Summary"),
        provenance_preview: Some("Sentinel-2 L2A"),
        crs_preview: Some("CRS: EPSG:4326"),
        busy: false,
        last_notice: None,
    };

    let warned = harness
        .run_two_frames(|ui| show_export_png_window(ui.ctx(), &mut open, &mut options, inputs));
    assert!(
        output_contains_text(&warned.output.shapes, "Switch Scale to 1× Screen"),
        "oversized Print2x must display amber hint suggesting 1× Screen"
    );

    // Clicking disabled "Save PNG…" must NOT emit SaveAs.
    let blocked_act = harness.click_text("Save PNG\u{2026}", |ui| {
        show_export_png_window(ui.ctx(), &mut open, &mut options, inputs).0
    });
    assert_eq!(
        blocked_act, None,
        "Save PNG button must be disabled when pre-flight bounds check fails"
    );

    // Switching back to 1× Screen clears warning and re-enables Save PNG….
    let _ = harness.click_text("1× Screen", |ui| {
        show_export_png_window(ui.ctx(), &mut open, &mut options, inputs).0
    });
    assert_eq!(
        options.scale_factor,
        crate::export::ExportScaleFactor::Screen1x
    );
    let ok_frame = harness
        .run_two_frames(|ui| show_export_png_window(ui.ctx(), &mut open, &mut options, inputs));
    assert!(!output_contains_text(
        &ok_frame.output.shapes,
        "Switch Scale to 1× Screen"
    ));
    let save_act = harness.click_text("Save PNG\u{2026}", |ui| {
        show_export_png_window(ui.ctx(), &mut open, &mut options, inputs).0
    });
    assert_eq!(save_act, Some(ExportPngUiAction::SaveAs));
}
