use super::*;

fn test_wakeup() -> Wakeup {
    Arc::new(|| {})
}

fn test_spec() -> CartographicOverlaySpec {
    CartographicOverlaySpec {
        pixels_per_point: 1.0,
        m_per_pt: 10.0,
        heading_deg: 0.0,
        include_scale_bar: true,
        include_north_arrow: true,
        include_colorbar: false,
        colorbar: None,
        caption: None,
    }
}

#[test]
fn abort_unsubmitted_capture_aborts_armed_only_and_ignores_submitted() {
    let mut ctrl = PngExportController::new(test_wakeup());
    assert!(ctrl.abort_unsubmitted_capture("collapsed").is_none());

    assert!(ctrl.begin_capture(PathBuf::from("out.png"), test_spec()));
    assert!(ctrl.is_busy());
    assert!(ctrl.needs_gpu_poll());

    let msg = ctrl
        .abort_unsubmitted_capture("Viewport is collapsed")
        .expect("armed capture must abort");
    assert!(msg.contains("Viewport is collapsed"));
    assert!(!ctrl.is_busy());
    assert!(!ctrl.needs_gpu_poll());
    assert_eq!(ctrl.last_notice(), Some(msg.as_str()));

    // Once submitted to the GPU paint callback, abort_unsubmitted_capture is a no-op.
    assert!(ctrl.begin_capture(PathBuf::from("out2.png"), test_spec()));
    let _bridge = ctrl
        .take_bridge_for_callback()
        .expect("first callback handoff");
    assert!(ctrl.abort_unsubmitted_capture("collapsed").is_none());
    assert!(ctrl.is_busy());
    assert!(ctrl.needs_gpu_poll());
}

#[test]
fn state_transitions_handle_modal_refresh_submission_and_bridge_errors() {
    let mut ctrl = PngExportController::new(test_wakeup());
    ctrl.open_modal("Sentinel-2".to_owned());
    assert_eq!(ctrl.options().caption_text, "Sentinel-2");
    // Non-empty caption is preserved on reopen.
    ctrl.open_modal("Other".to_owned());
    assert_eq!(ctrl.options().caption_text, "Sentinel-2");

    assert!(ctrl.begin_capture(PathBuf::from("scene.png"), test_spec()));
    ctrl.refresh_capture_metrics(2.0, 25.0, 45.0);
    // Duplicate begin_capture while busy returns false and is ignored.
    assert!(!ctrl.begin_capture(PathBuf::from("ignored.png"), test_spec()));
    assert_eq!(
        ctrl.active_capture.as_ref().map(|c| c.path.as_path()),
        Some(std::path::Path::new("scene.png"))
    );
    assert_eq!(
        ctrl.active_capture
            .as_ref()
            .map(|c| c.spec.pixels_per_point),
        Some(2.0)
    );

    let bridge = ctrl
        .take_bridge_for_callback()
        .expect("bridge handed to callback");
    assert!(ctrl.take_bridge_for_callback().is_none());
    // Metrics are frozen after GPU submission.
    ctrl.refresh_capture_metrics(3.0, 99.0, 180.0);
    assert_eq!(
        ctrl.active_capture
            .as_ref()
            .map(|c| c.spec.pixels_per_point),
        Some(2.0)
    );
    // While callback still holds the bridge with no completion yet, poll waits.
    assert!(ctrl.advance_capture_state().is_none());
    assert!(ctrl.is_busy());

    // Capture error completes cleanly and clears busy state.
    lock_unpoisoned(&bridge).capture_error = Some("offscreen unavailable".to_owned());
    let done = ctrl.advance_capture_state().expect("capture error done");
    assert_eq!(done.path, PathBuf::from("scene.png"));
    assert!(done.result.is_err());
    assert!(!ctrl.is_busy());
    assert!(!ctrl.needs_gpu_poll());

    // Mapped error also completes cleanly.
    assert!(ctrl.begin_capture(PathBuf::from("scene2.png"), test_spec()));
    let bridge2 = ctrl.take_bridge_for_callback().expect("second bridge");
    lock_unpoisoned(&bridge2).mapped = Some(Err("buffer map failed".to_owned()));
    let done2 = ctrl.advance_capture_state().expect("mapped error done");
    assert_eq!(done2.path, PathBuf::from("scene2.png"));
    assert!(done2.result.is_err());
    assert!(!ctrl.is_busy());
}

#[test]
fn rearm_attempt_cap_rearms_twice_then_fails_cleanly() {
    let mut ctrl = PngExportController::new(test_wakeup());
    assert!(ctrl.begin_capture(PathBuf::from("capture.png"), test_spec()));

    // 1st dropped callback -> transparent re-arm #1.
    let b0 = ctrl.take_bridge_for_callback().expect("handoff 0");
    drop(b0);
    assert!(ctrl.advance_capture_state().is_none());
    assert!(ctrl.is_busy());

    // 2nd dropped callback -> transparent re-arm #2.
    let b1 = ctrl.take_bridge_for_callback().expect("handoff 1");
    drop(b1);
    assert!(ctrl.advance_capture_state().is_none());
    assert!(ctrl.is_busy());

    // 3rd dropped callback -> hits attempt cap (2) and fails without spinning.
    let b2 = ctrl.take_bridge_for_callback().expect("handoff 2");
    drop(b2);
    let done = ctrl
        .advance_capture_state()
        .expect("must fail cleanly after 2 re-arm attempts");
    assert_eq!(done.path, PathBuf::from("capture.png"));
    let err = done.result.expect_err("expected skipped-callback error");
    assert!(err.contains("skipped"));
    assert!(!ctrl.is_busy());
    assert!(!ctrl.needs_gpu_poll());
    assert!(
        ctrl.last_notice()
            .is_some_and(|n| n.contains("Export failed"))
    );
}
