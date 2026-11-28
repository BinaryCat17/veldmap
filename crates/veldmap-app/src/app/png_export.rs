//! Non-blocking offscreen cartographic PNG export coordinator for
//! [`super::VeldmapApp`].
//!
//! Never calls blocking `device.poll(Wait)` on the UI thread: GPU readback uses
//! `map_async` + `Wakeup`, and cartographic overlay compositing + PNG encoding
//! (`veldmap_raster::encode_png_rgba8`) + durable atomic write execute on a
//! tracked background thread joined cleanly on completion or shutdown.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use veldmap_core::sync::{Wakeup, lock_unpoisoned};

use crate::export::{
    CartographicExportOptions, CartographicOverlaySpec, composite_cartographic_overlays,
};

use super::viewport_bridge::PngReadbackBridge;

struct ActiveCapture {
    path: PathBuf,
    spec: CartographicOverlaySpec,
    bridge: Arc<Mutex<PngReadbackBridge>>,
    submitted_to_gpu: bool,
    rearm_attempts: u8,
}

/// Completed off-UI-thread PNG encode/write outcome.
pub(super) struct PngExportDone {
    pub(super) path: PathBuf,
    pub(super) result: Result<(), String>,
}

/// Coordinates non-blocking GPU readback staging and tracked off-UI-thread
/// cartographic overlay compositing + PNG encoding.
pub(super) struct PngExportController {
    modal_open: bool,
    options: CartographicExportOptions,
    active_capture: Option<ActiveCapture>,
    encode_thread: Option<JoinHandle<()>>,
    encode_tx: Sender<PngExportDone>,
    encode_rx: Receiver<PngExportDone>,
    wakeup: Wakeup,
    last_notice: Option<String>,
}

impl PngExportController {
    pub(super) fn new(wakeup: Wakeup) -> Self {
        let (encode_tx, encode_rx) = mpsc::channel();
        Self {
            modal_open: false,
            options: CartographicExportOptions::default(),
            active_capture: None,
            encode_thread: None,
            encode_tx,
            encode_rx,
            wakeup,
            last_notice: None,
        }
    }

    pub(super) fn open_modal(&mut self, suggested_caption: String) {
        self.modal_open = true;
        self.last_notice = None;
        if self.options.caption_text.trim().is_empty() && !suggested_caption.is_empty() {
            self.options.caption_text = suggested_caption;
        }
    }

    pub(super) const fn options(&self) -> &CartographicExportOptions {
        &self.options
    }

    pub(super) fn modal_state_mut(&mut self) -> (&mut bool, &mut CartographicExportOptions) {
        (&mut self.modal_open, &mut self.options)
    }

    pub(super) fn last_notice(&self) -> Option<&str> {
        self.last_notice.as_deref()
    }

    /// Return `true` while either GPU readback or background CPU PNG encoding
    /// is in flight (disables concurrent export triggers and displays spinner).
    pub(super) fn is_busy(&self) -> bool {
        self.active_capture.is_some() || self.encode_thread.is_some()
    }

    /// Return `true` strictly while waiting on `wgpu` GPU readback / `map_async`
    /// completion so `schedule_next_repaint` polls `device.poll(Poll)` without
    /// spinning during CPU background encoding (which wakes via `Wakeup`).
    pub(super) fn needs_gpu_poll(&self) -> bool {
        self.active_capture.is_some()
    }

    /// Arm a clean-frame-safe GPU readback for the next paint callback.
    pub(super) fn begin_capture(&mut self, path: PathBuf, spec: CartographicOverlaySpec) {
        if self.is_busy() {
            return;
        }
        self.last_notice = Some("Capturing viewport…".to_owned());
        self.active_capture = Some(ActiveCapture {
            path,
            spec,
            bridge: PngReadbackBridge::new(Arc::clone(&self.wakeup)),
            submitted_to_gpu: false,
            rearm_attempts: 0,
        });
    }

    /// Refresh viewport-dependent cartographic metrics right before arming the
    /// paint callback so scale bar and North arrow match the exact captured
    /// framebuffer even if the window resized while the Save dialog was open.
    pub(super) fn refresh_capture_metrics(
        &mut self,
        pixels_per_point: f32,
        m_per_pt: f64,
        heading_deg: f64,
    ) {
        if let Some(capture) = self.active_capture.as_mut()
            && !capture.submitted_to_gpu
        {
            capture.spec.pixels_per_point = pixels_per_point;
            capture.spec.m_per_pt = m_per_pt;
            capture.spec.heading_deg = heading_deg;
        }
    }

    /// Abort an armed capture that has not yet been submitted to the GPU (for
    /// example when the viewport collapses/minimizes before the paint callback
    /// runs), preventing an indefinite repaint spin loop.
    pub(super) fn abort_unsubmitted_capture(&mut self, reason: &str) -> Option<String> {
        let should_abort = self
            .active_capture
            .as_ref()
            .is_some_and(|c| !c.submitted_to_gpu);
        if !should_abort {
            return None;
        }
        self.active_capture = None;
        let msg = format!("Export failed: {reason}");
        self.last_notice = Some(msg.clone());
        Some(msg)
    }

    /// Hand the shared [`PngReadbackBridge`] to `GlobePaintCallback` exactly
    /// once so `prepare()` records `copy_texture_to_buffer` and starts
    /// `map_async`.
    pub(super) fn take_bridge_for_callback(&mut self) -> Option<Arc<Mutex<PngReadbackBridge>>> {
        let capture = self.active_capture.as_mut()?;
        if capture.submitted_to_gpu {
            return None;
        }
        capture.submitted_to_gpu = true;
        Some(Arc::clone(&capture.bridge))
    }

    /// Advance non-blocking `map_async` completion (`PollType::Poll`) and drain
    /// finished background PNG writes.
    pub(super) fn poll(&mut self, device: &wgpu::Device) -> Option<PngExportDone> {
        if self
            .active_capture
            .as_ref()
            .is_some_and(|c| c.submitted_to_gpu)
        {
            let _ = device.poll(wgpu::PollType::Poll);
        }
        self.advance_capture_state()
    }

    fn advance_capture_state(&mut self) -> Option<PngExportDone> {
        enum PollAction {
            Waiting,
            Ready,
            Rearm,
            Dropped,
        }

        let action = if let Some(capture) = &self.active_capture
            && capture.submitted_to_gpu
        {
            let guard = lock_unpoisoned(&capture.bridge);
            if guard.capture_error.is_some() || guard.mapped.is_some() {
                PollAction::Ready
            } else if Arc::strong_count(&capture.bridge) == 1 && guard.readback.is_none() {
                // `GlobePaintCallback` was dropped without running `prepare()`
                // (e.g. an `egui` multi-pass layout discard or minimized frame).
                // Allow two transparent re-arms before failing cleanly so
                // multi-pass frames succeed while minimized windows never spin.
                if capture.rearm_attempts < 2 {
                    PollAction::Rearm
                } else {
                    PollAction::Dropped
                }
            } else {
                PollAction::Waiting
            }
        } else {
            PollAction::Waiting
        };

        match action {
            PollAction::Waiting => {}
            PollAction::Rearm => {
                if let Some(capture) = self.active_capture.as_mut() {
                    capture.submitted_to_gpu = false;
                    capture.rearm_attempts = capture.rearm_attempts.saturating_add(1);
                }
            }
            PollAction::Dropped => {
                let capture = self.active_capture.take()?;
                let err =
                    "Viewport paint callback was skipped; cannot capture screenshot.".to_owned();
                self.last_notice = Some(format!("Export failed: {err}"));
                return Some(PngExportDone {
                    path: capture.path,
                    result: Err(err),
                });
            }
            PollAction::Ready => {
                let capture = self.active_capture.take()?;
                let mut guard = lock_unpoisoned(&capture.bridge);
                if let Some(err) = guard.capture_error.take() {
                    self.last_notice = Some(format!("Export failed: {err}"));
                    return Some(PngExportDone {
                        path: capture.path,
                        result: Err(err),
                    });
                }
                match guard.mapped.take() {
                    Some(Ok(())) => {
                        if let Some(readback) = guard.readback.take() {
                            let width = readback.width();
                            let height = readback.height();
                            drop(guard);
                            match readback.read_tight_rgba8() {
                                Ok(rgba) => {
                                    self.spawn_background_encode(
                                        capture.path,
                                        width,
                                        height,
                                        rgba,
                                        capture.spec,
                                    );
                                }
                                Err(err) => {
                                    self.last_notice = Some(format!("GPU readback failed: {err}"));
                                    return Some(PngExportDone {
                                        path: capture.path,
                                        result: Err(err),
                                    });
                                }
                            }
                        }
                    }
                    Some(Err(err)) => {
                        self.last_notice = Some(format!("GPU readback failed: {err}"));
                        return Some(PngExportDone {
                            path: capture.path,
                            result: Err(err),
                        });
                    }
                    None => {}
                }
            }
        }

        if let Ok(done) = self.encode_rx.try_recv() {
            if let Some(handle) = self.encode_thread.take() {
                let _ = handle.join();
            }
            match &done.result {
                Ok(()) => {
                    self.last_notice = Some(format!("Saved PNG to {}", done.path.display()));
                }
                Err(err) => {
                    self.last_notice = Some(format!("PNG export failed: {err}"));
                }
            }
            return Some(done);
        }
        None
    }

    /// Join any in-flight background PNG encode/write thread deterministically
    /// on application exit so a large PNG save is never truncated mid-write.
    pub(super) fn join_background_encode(&mut self) {
        self.active_capture = None;
        if let Some(handle) = self.encode_thread.take() {
            let _ = handle.join();
        }
    }

    fn spawn_background_encode(
        &mut self,
        path: PathBuf,
        width: u32,
        height: u32,
        mut pixels: Vec<u8>,
        spec: CartographicOverlaySpec,
    ) {
        if let Some(prev) = self.encode_thread.take() {
            let _ = prev.join();
        }
        self.last_notice = Some("Encoding PNG…".to_owned());
        let tx = self.encode_tx.clone();
        let wakeup = Arc::clone(&self.wakeup);
        let thread_path = path.clone();
        let spawned = thread::Builder::new()
            .name("veldmap-png-export".to_owned())
            .spawn(move || {
                composite_cartographic_overlays(width, height, &mut pixels, &spec);
                let result = veldmap_raster::encode_png_rgba8(width, height, &pixels)
                    .map_err(|e| format!("PNG encoding failed: {e}"))
                    .and_then(|bytes| {
                        veldmap_storage::write_atomic_durable(&thread_path, &bytes).map_err(|e| {
                            format!("failed to write '{}': {e}", thread_path.display())
                        })
                    });
                let _ = tx.send(PngExportDone {
                    path: thread_path,
                    result,
                });
                (wakeup)();
            });
        match spawned {
            Ok(handle) => {
                self.encode_thread = Some(handle);
            }
            Err(err) => {
                let _ = self.encode_tx.send(PngExportDone {
                    path,
                    result: Err(format!("failed to spawn PNG export worker: {err}")),
                });
                (self.wakeup)();
            }
        }
    }
}

#[cfg(test)]
mod tests {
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

        ctrl.begin_capture(PathBuf::from("out.png"), test_spec());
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
        ctrl.begin_capture(PathBuf::from("out2.png"), test_spec());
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

        ctrl.begin_capture(PathBuf::from("scene.png"), test_spec());
        ctrl.refresh_capture_metrics(2.0, 25.0, 45.0);
        // Duplicate begin_capture while busy is ignored.
        ctrl.begin_capture(PathBuf::from("ignored.png"), test_spec());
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
        ctrl.begin_capture(PathBuf::from("scene2.png"), test_spec());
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
        ctrl.begin_capture(PathBuf::from("capture.png"), test_spec());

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
}
