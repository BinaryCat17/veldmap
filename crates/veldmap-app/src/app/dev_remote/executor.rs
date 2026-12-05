//! Multi-frame UI-thread command executor for the Dev Remote Control bridge.
//!
//! Splits command execution cleanly across `eframe::App` lifecycle phases:
//! - [`DevRemoteExecutor::on_raw_input`] (`raw_input_hook`): injects synthetic
//!   `egui::Event` steps without advancing while `update_logic_only` is active.
//! - [`DevRemoteExecutor::on_logic`] (`App::logic`, pass 0): requests
//!   `ViewportCommand::RequestPaintWhileHidden` whenever commands are pending
//!   so minimized/occluded windows still complete UI and screenshot passes.
//! - [`DevRemoteExecutor::on_ui_pre_layout`] (top of `App::ui`, pass 0):
//!   applies mutating semantic commands (`SetCamera`, `OpenPath`, `Resize`) so
//!   the current frame renders them immediately.
//! - [`DevRemoteExecutor::on_ui_post_layout`] (bottom of `App::ui`): paints
//!   the optional screenshot coordinate grid on the exact capture frame across
//!   **all** `egui` passes, and on pass 0 snapshots `State`, advances input and
//!   settle steps, and drives the 3-phase `Screenshot` state machine with
//!   non-blocking `wgpu::Device::poll(PollType::Poll)`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use veldmap_core::geo::Camera;
use veldmap_core::sync::Wakeup;
use veldmap_raster::encode_png_rgba8;
use veldmap_storage::write_atomic_durable;

use super::grid_overlay;
use super::protocol::{
    AppStateSnapshot, CameraSnapshot, DEFAULT_GRID_STEP, LayerStateEntry, LogicalRectSnapshot,
    MAX_GRID_STEP, MAX_RESIZE_HEIGHT, MAX_RESIZE_WIDTH, MAX_TYPE_TEXT_BYTES, MAX_WAIT_FRAMES,
    MIN_GRID_STEP, MIN_RESIZE_HEIGHT, MIN_RESIZE_WIDTH, PROTOCOL_VERSION, PanelsSnapshot,
    RemoteCommand, RemoteResponse, RemoteResult, RemoteScrollUnit, VectorStateEntry,
    parse_egui_key,
};
use super::server::QueuedCommand;
use crate::app::VeldmapApp;
use crate::layers::LayerSummaryKind;

const SCREENSHOT_READBACK_TIMEOUT: Duration = Duration::from_secs(5);
const RESIZE_MAX_WAIT_FRAMES: u32 = 12;
const RESIZE_TIMEOUT: Duration = Duration::from_millis(500);
const RESIZE_TOLERANCE_PT: f32 = 2.0;
const MIN_DRAG_STEPS: u32 = 2;
const MAX_DRAG_STEPS: u32 = 120;
const DEFAULT_DRAG_STEPS: u32 = 10;

static SCREENSHOT_SEQ: AtomicU64 = AtomicU64::new(0);

/// One frame's batch of synthetic `egui::Event`s produced by [`build_input_steps`].
#[derive(Clone, Debug, PartialEq)]
pub(super) struct InputStep {
    pub(super) events: Vec<egui::Event>,
    pub(super) force_focus: bool,
}

/// Repaint requirement reported to [`VeldmapApp::schedule_next_repaint`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum RemoteRepaintNeed {
    None,
    /// Step next frame immediately (active input script, settle, or resize).
    Immediate,
    /// Poll GPU screenshot readback or off-thread PNG encode at `8 ms`.
    GpuPoll,
}

enum ScreenshotPhase {
    Arming,
    CaptureFrame {
        rx: Receiver<Arc<egui::ColorImage>>,
    },
    WaitingReadback {
        rx: Receiver<Arc<egui::ColorImage>>,
        deadline: Instant,
    },
}

struct ActiveCommand {
    cancelled: Arc<AtomicBool>,
    state: ActiveState,
}

enum ActiveState {
    /// Multi-frame synthetic input sequence injected inside `raw_input_hook`.
    InputScript {
        steps: Vec<InputStep>,
        next_step: usize,
        reply_tx: SyncSender<RemoteResponse>,
    },
    /// Immediate semantic commands resolved inside `App::ui`.
    Ping {
        reply_tx: SyncSender<RemoteResponse>,
    },
    State {
        reply_tx: SyncSender<RemoteResponse>,
    },
    SetCamera {
        lat: f64,
        lon: f64,
        height_m: Option<f64>,
        radius_deg: Option<f64>,
        heading_deg: Option<f64>,
        applied: bool,
        reply_tx: SyncSender<RemoteResponse>,
    },
    OpenPath {
        path: PathBuf,
        reply_tx: SyncSender<RemoteResponse>,
    },
    Resize {
        target: egui::Vec2,
        sent_frame: Option<u64>,
        frames_waited: u32,
        settle_after_match: bool,
        deadline: Option<Instant>,
        reply_tx: SyncSender<RemoteResponse>,
    },
    WaitFrames {
        remaining: u32,
        reply_tx: SyncSender<RemoteResponse>,
    },
    Screenshot {
        requested_path: Option<PathBuf>,
        resolved_path: Option<PathBuf>,
        grid: bool,
        grid_step: u32,
        /// Target `ctx.cumulative_frame_nr()` captured by `eframe` (persists
        /// across pass 0 -> pass 1 even after `CaptureFrame` transitions to
        /// `WaitingReadback`, so `max_passes = 2` discards never drop the grid).
        capture_frame: Option<u64>,
        captured_logical_size: Option<egui::Vec2>,
        captured_ppp: Option<f32>,
        phase: ScreenshotPhase,
        reply_tx: Option<SyncSender<RemoteResponse>>,
    },
}

/// UI-thread executor driving one remote command at a time across frames.
pub(super) struct DevRemoteExecutor {
    cmd_rx: Option<Receiver<QueuedCommand>>,
    has_queued: Arc<AtomicBool>,
    wakeup_root: Wakeup,
    active: Option<ActiveCommand>,
    /// True once `on_raw_input` injected the current `InputScript` step into
    /// `RawInput`, preventing `eframe`'s hidden `update_logic_only` pass from
    /// injecting the next step before `App::ui` consumes the current one.
    injected_pending_ui: bool,
    /// Set by `on_logic` when `ViewportCommand::RequestPaintWhileHidden` is
    /// queued so `on_raw_input` injects steps even while `viewport().visible()`
    /// remains `Some(false)` on a hidden/minimized window.
    paint_while_hidden_armed: bool,
    encode_thread: Option<JoinHandle<()>>,
    encode_done: Arc<AtomicBool>,
}

impl DevRemoteExecutor {
    /// Create a new UI-thread executor reading from `cmd_rx`.
    pub(super) fn new(
        cmd_rx: Receiver<QueuedCommand>,
        has_queued: Arc<AtomicBool>,
        wakeup_root: Wakeup,
    ) -> Self {
        Self {
            cmd_rx: Some(cmd_rx),
            has_queued,
            wakeup_root,
            active: None,
            injected_pending_ui: false,
            paint_while_hidden_armed: false,
            encode_thread: None,
            encode_done: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Return `true` when any command is queued, active, or encoding a PNG.
    pub(super) fn has_pending_work(&self) -> bool {
        self.active.is_some()
            || self.has_queued.load(Ordering::Acquire)
            || self.encode_thread.is_some()
    }

    /// Return the repaint cadence needed by the executor for the next frame.
    pub(super) fn repaint_need(&self) -> RemoteRepaintNeed {
        if self.has_queued.load(Ordering::Acquire) {
            return RemoteRepaintNeed::Immediate;
        }
        match self.active.as_ref().map(|a| &a.state) {
            None => {
                if self.encode_thread.is_some() {
                    RemoteRepaintNeed::GpuPoll
                } else {
                    RemoteRepaintNeed::None
                }
            }
            Some(ActiveState::Screenshot {
                phase: ScreenshotPhase::WaitingReadback { .. },
                ..
            }) => RemoteRepaintNeed::GpuPoll,
            Some(_) => RemoteRepaintNeed::Immediate,
        }
    }

    /// Reap any completed background screenshot PNG encode thread.
    fn poll_encode_thread(&mut self) {
        if self.encode_thread.is_some() && self.encode_done.load(Ordering::Acquire) {
            if let Some(handle) = self.encode_thread.take() {
                let _ = handle.join();
            }
            self.encode_done.store(false, Ordering::Release);
        }
    }

    /// Drop the active command if the client timed out or disconnected (never
    /// mid-press of an `InputScript`, which finishes its release/settle steps
    /// cleanly so no synthetic key or button can ever stay stuck).
    fn abort_if_cancelled(&mut self) {
        let should_abort = match &self.active {
            Some(active) if active.cancelled.load(Ordering::Acquire) => {
                !matches!(active.state, ActiveState::InputScript { next_step, .. } if next_step > 0 || self.injected_pending_ui)
            }
            _ => false,
        };
        if should_abort {
            self.active = None;
            self.injected_pending_ui = false;
        }
    }

    /// Try to pop and validate the next queued command when idle.
    fn try_dequeue_if_idle(&mut self) {
        self.abort_if_cancelled();
        if self.active.is_some() {
            return;
        }
        let Some(rx) = &self.cmd_rx else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(queued) => {
                    self.has_queued.store(false, Ordering::Release);
                    if queued.cancelled.load(Ordering::Acquire) {
                        continue;
                    }
                    match validate_and_activate(queued.command, queued.reply_tx) {
                        Ok(state) => {
                            self.active = Some(ActiveCommand {
                                cancelled: queued.cancelled,
                                state,
                            });
                            self.injected_pending_ui = false;
                            return;
                        }
                        Err((reply_tx, err_msg)) => {
                            let _ = reply_tx.send(RemoteResponse::err(err_msg));
                        }
                    }
                }
                Err(TryRecvError::Empty) => {
                    self.has_queued.store(false, Ordering::Release);
                    return;
                }
                Err(TryRecvError::Disconnected) => {
                    self.has_queued.store(false, Ordering::Release);
                    self.cmd_rx = None;
                    return;
                }
            }
        }
    }

    /// Inject the current frame's synthetic `egui::Event`s inside
    /// `eframe::App::raw_input_hook`.
    ///
    /// Never advances `InputScript::next_step` here: advancement occurs strictly
    /// inside `on_ui_post_layout` (`pass == 0`) so `update_logic_only` hidden
    /// frames cannot collapse multiple gesture steps into `pending_raw_input`.
    pub(super) fn on_raw_input(&mut self, raw_input: &mut egui::RawInput) {
        self.poll_encode_thread();
        if self.injected_pending_ui {
            // Preserve `force_focus` across merged `pending_raw_input` frames
            // because `RawInput::append` overwrites `self.focused` with the
            // latest frame's unfocused flag.
            if let Some(ActiveCommand {
                state:
                    ActiveState::InputScript {
                        steps, next_step, ..
                    },
                ..
            }) = &self.active
                && steps.get(*next_step).is_some_and(|step| step.force_focus)
            {
                raw_input.focused = true;
            }
            return;
        }
        if raw_input.viewport().visible() == Some(false) && !self.paint_while_hidden_armed {
            return;
        }
        self.paint_while_hidden_armed = false;
        self.try_dequeue_if_idle();

        if let Some(ActiveCommand {
            state: ActiveState::InputScript {
                steps, next_step, ..
            },
            ..
        }) = &self.active
            && let Some(step) = steps.get(*next_step)
        {
            raw_input.events.extend(step.events.iter().cloned());
            if step.force_focus {
                raw_input.focused = true;
            }
            self.injected_pending_ui = true;
        }
    }

    /// Run inside `eframe::App::logic` to ensure hidden or minimized windows
    /// still schedule a painted frame while remote work is pending.
    pub(super) fn on_logic(&mut self, ctx: &egui::Context, allow_close_in_progress: bool) {
        if ctx.current_pass_index() != 0 {
            return;
        }
        self.poll_encode_thread();
        self.abort_if_cancelled();
        if !allow_close_in_progress && self.has_pending_work() {
            self.paint_while_hidden_armed = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }
    }

    /// Run at the top of `eframe::App::ui` (before layout/viewport) so mutating
    /// semantic commands take effect on the current frame.
    pub(super) fn on_ui_pre_layout(&mut self, app: &mut VeldmapApp, ctx: &egui::Context) -> bool {
        if ctx.current_pass_index() != 0 {
            return false;
        }
        self.poll_encode_thread();
        self.try_dequeue_if_idle();

        let Some(ActiveCommand { cancelled, state }) = self.active.take() else {
            return false;
        };

        let frame_nr = ctx.cumulative_frame_nr();
        match state {
            ActiveState::SetCamera {
                lat,
                lon,
                height_m,
                radius_deg,
                heading_deg,
                applied: false,
                reply_tx,
            } => {
                apply_camera_snap(app, lat, lon, height_m, radius_deg, heading_deg);
                self.active = Some(ActiveCommand {
                    cancelled,
                    state: ActiveState::SetCamera {
                        lat,
                        lon,
                        height_m,
                        radius_deg,
                        heading_deg,
                        applied: true,
                        reply_tx,
                    },
                });
                true
            }
            ActiveState::OpenPath { path, reply_tx } => {
                match validate_open_path(&path) {
                    Ok(()) => {
                        app.open_user_paths(vec![path], None);
                        let _ = reply_tx.send(RemoteResponse::ok(RemoteResult::Ack));
                    }
                    Err(msg) => {
                        let _ = reply_tx.send(RemoteResponse::err(msg));
                    }
                }
                true
            }
            ActiveState::Resize {
                target,
                sent_frame: None,
                frames_waited,
                settle_after_match,
                deadline: _,
                reply_tx,
            } => {
                let (is_max, is_fs) = ctx.input(|i| {
                    let vp = i.viewport();
                    (vp.maximized == Some(true), vp.fullscreen == Some(true))
                });
                let current = ctx.content_rect().size();
                if !is_max
                    && !is_fs
                    && (current.x - target.x).abs() <= RESIZE_TOLERANCE_PT
                    && (current.y - target.y).abs() <= RESIZE_TOLERANCE_PT
                {
                    let _ = reply_tx.send(RemoteResponse::ok(RemoteResult::Resized {
                        logical_width: current.x,
                        logical_height: current.y,
                    }));
                    return false;
                }
                if is_max {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
                }
                if is_fs {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(target));
                self.active = Some(ActiveCommand {
                    cancelled,
                    state: ActiveState::Resize {
                        target,
                        sent_frame: Some(frame_nr),
                        frames_waited,
                        settle_after_match,
                        deadline: Some(Instant::now() + RESIZE_TIMEOUT),
                        reply_tx,
                    },
                });
                true
            }
            ActiveState::Screenshot {
                requested_path,
                resolved_path: None,
                grid,
                grid_step,
                capture_frame,
                captured_logical_size,
                captured_ppp,
                phase,
                reply_tx,
            } => {
                let default_cache_dir = app.storage.paths().map(|p| p.cache_dir.as_path());
                match resolve_and_validate_screenshot_path(
                    requested_path.as_deref(),
                    default_cache_dir,
                ) {
                    Ok(valid_path) => {
                        self.active = Some(ActiveCommand {
                            cancelled,
                            state: ActiveState::Screenshot {
                                requested_path,
                                resolved_path: Some(valid_path),
                                grid,
                                grid_step,
                                capture_frame,
                                captured_logical_size,
                                captured_ppp,
                                phase,
                                reply_tx,
                            },
                        });
                        true
                    }
                    Err(msg) => {
                        if let Some(tx) = reply_tx {
                            let _ = tx.send(RemoteResponse::err(msg));
                        }
                        false
                    }
                }
            }
            other => {
                self.active = Some(ActiveCommand {
                    cancelled,
                    state: other,
                });
                false
            }
        }
    }

    /// Run at the bottom of `eframe::App::ui` (after panels, floating windows,
    /// globe viewport, and HUDs).
    ///
    /// Note: the optional screenshot coordinate grid paints on **all** `egui`
    /// passes of `capture_frame` (including pass 1 after pass 0 transitions
    /// `CaptureFrame` -> `WaitingReadback`) so `max_passes = 2` discards never
    /// strip it; all state-machine transitions run strictly on
    /// `current_pass_index() == 0`.
    pub(super) fn on_ui_post_layout(&mut self, app: &mut VeldmapApp, ctx: &egui::Context) -> bool {
        let frame_nr = ctx.cumulative_frame_nr();

        // Paint optional coordinate grid on ALL passes of the exact capture frame.
        if let Some(ActiveCommand {
            state:
                ActiveState::Screenshot {
                    grid: true,
                    grid_step,
                    capture_frame: Some(cf),
                    ..
                },
            ..
        }) = &self.active
            && frame_nr == *cf
        {
            grid_overlay::paint_coordinate_grid(ctx, *grid_step);
        }

        if ctx.current_pass_index() != 0 {
            return false;
        }

        self.abort_if_cancelled();
        let Some(ActiveCommand { cancelled, state }) = self.active.take() else {
            self.injected_pending_ui = false;
            return false;
        };

        match state {
            ActiveState::InputScript {
                steps,
                mut next_step,
                reply_tx,
            } => {
                if self.injected_pending_ui {
                    self.injected_pending_ui = false;
                    next_step = next_step.saturating_add(1);
                }
                if next_step >= steps.len() {
                    let _ = reply_tx.send(RemoteResponse::ok(RemoteResult::Ack));
                    false
                } else {
                    self.active = Some(ActiveCommand {
                        cancelled,
                        state: ActiveState::InputScript {
                            steps,
                            next_step,
                            reply_tx,
                        },
                    });
                    true
                }
            }
            ActiveState::Ping { reply_tx } => {
                let _ = reply_tx.send(RemoteResponse::ok(RemoteResult::Pong {
                    protocol_version: PROTOCOL_VERSION,
                    pid: std::process::id(),
                }));
                false
            }
            ActiveState::State { reply_tx } => {
                let snap = capture_app_state(app, ctx);
                let _ = reply_tx.send(RemoteResponse::ok(RemoteResult::State(Box::new(snap))));
                false
            }
            ActiveState::SetCamera {
                applied: true,
                reply_tx,
                ..
            } => {
                let _ = reply_tx.send(RemoteResponse::ok(RemoteResult::Ack));
                false
            }
            ActiveState::Resize {
                target,
                sent_frame: Some(sf),
                mut frames_waited,
                mut settle_after_match,
                deadline,
                reply_tx,
            } => {
                // `ViewportCommand::InnerSize` is dispatched to `winit` after
                // this frame finishes; do not count or match on `sent_frame`.
                if frame_nr == sf {
                    self.active = Some(ActiveCommand {
                        cancelled,
                        state: ActiveState::Resize {
                            target,
                            sent_frame: Some(sf),
                            frames_waited,
                            settle_after_match,
                            deadline,
                            reply_tx,
                        },
                    });
                    return true;
                }
                let (is_max, is_fs) = ctx.input(|i| {
                    let vp = i.viewport();
                    (vp.maximized == Some(true), vp.fullscreen == Some(true))
                });
                let current = ctx.content_rect().size();
                let matched = !is_max
                    && !is_fs
                    && (current.x - target.x).abs() <= RESIZE_TOLERANCE_PT
                    && (current.y - target.y).abs() <= RESIZE_TOLERANCE_PT;
                frames_waited = frames_waited.saturating_add(1);
                let expired = deadline.is_some_and(|d| Instant::now() >= d);
                if settle_after_match {
                    let _ = reply_tx.send(RemoteResponse::ok(RemoteResult::Resized {
                        logical_width: current.x,
                        logical_height: current.y,
                    }));
                    false
                } else if matched {
                    // Render 1 extra frame after the new size arrives so
                    // responsive panel collapse and GlobeRenderer settle.
                    settle_after_match = true;
                    self.active = Some(ActiveCommand {
                        cancelled,
                        state: ActiveState::Resize {
                            target,
                            sent_frame: Some(sf),
                            frames_waited,
                            settle_after_match,
                            deadline,
                            reply_tx,
                        },
                    });
                    true
                } else if frames_waited >= RESIZE_MAX_WAIT_FRAMES || expired {
                    // OS may have clamped to monitor work area; return actual size.
                    let _ = reply_tx.send(RemoteResponse::ok(RemoteResult::Resized {
                        logical_width: current.x,
                        logical_height: current.y,
                    }));
                    false
                } else {
                    self.active = Some(ActiveCommand {
                        cancelled,
                        state: ActiveState::Resize {
                            target,
                            sent_frame: Some(sf),
                            frames_waited,
                            settle_after_match,
                            deadline,
                            reply_tx,
                        },
                    });
                    true
                }
            }
            ActiveState::WaitFrames {
                mut remaining,
                reply_tx,
            } => {
                remaining = remaining.saturating_sub(1);
                if remaining == 0 {
                    let _ = reply_tx.send(RemoteResponse::ok(RemoteResult::Ack));
                    false
                } else {
                    self.active = Some(ActiveCommand {
                        cancelled,
                        state: ActiveState::WaitFrames {
                            remaining,
                            reply_tx,
                        },
                    });
                    true
                }
            }
            ActiveState::Screenshot {
                requested_path,
                resolved_path,
                grid,
                grid_step,
                mut capture_frame,
                mut captured_logical_size,
                mut captured_ppp,
                phase,
                mut reply_tx,
            } => match phase {
                ScreenshotPhase::Arming => {
                    let (tx, rx) = mpsc::sync_channel::<Arc<egui::ColorImage>>(1);
                    let wakeup = Arc::clone(&self.wakeup_root);
                    capture_frame = Some(frame_nr.saturating_add(1));
                    ctx.request_screenshot(move |image| {
                        let _ = tx.send(image);
                        (wakeup)();
                    });
                    self.active = Some(ActiveCommand {
                        cancelled,
                        state: ActiveState::Screenshot {
                            requested_path,
                            resolved_path,
                            grid,
                            grid_step,
                            capture_frame,
                            captured_logical_size,
                            captured_ppp,
                            phase: ScreenshotPhase::CaptureFrame { rx },
                            reply_tx,
                        },
                    });
                    true
                }
                ScreenshotPhase::CaptureFrame { rx } => {
                    let reached_capture = capture_frame.is_some_and(|cf| frame_nr >= cf);
                    if reached_capture {
                        captured_logical_size = Some(ctx.content_rect().size());
                        captured_ppp = Some(ctx.pixels_per_point().max(0.5));
                        self.active = Some(ActiveCommand {
                            cancelled,
                            state: ActiveState::Screenshot {
                                requested_path,
                                resolved_path,
                                grid,
                                grid_step,
                                capture_frame,
                                captured_logical_size,
                                captured_ppp,
                                phase: ScreenshotPhase::WaitingReadback {
                                    rx,
                                    deadline: Instant::now() + SCREENSHOT_READBACK_TIMEOUT,
                                },
                                reply_tx,
                            },
                        });
                    } else {
                        self.active = Some(ActiveCommand {
                            cancelled,
                            state: ActiveState::Screenshot {
                                requested_path,
                                resolved_path,
                                grid,
                                grid_step,
                                capture_frame,
                                captured_logical_size,
                                captured_ppp,
                                phase: ScreenshotPhase::CaptureFrame { rx },
                                reply_tx,
                            },
                        });
                    }
                    true
                }
                ScreenshotPhase::WaitingReadback { rx, deadline } => {
                    // Non-blocking poll drives `wgpu-core 30` `Device::maintain`
                    // so `egui-wgpu`'s `map_async` screenshot callback fires even
                    // when the app is otherwise idle.
                    let _ = app.device.poll(wgpu::PollType::Poll);
                    match rx.try_recv() {
                        Ok(image) => {
                            let Some(out_path) = resolved_path else {
                                if let Some(tx) = reply_tx.take() {
                                    let _ = tx.send(RemoteResponse::err(
                                        "internal error: screenshot output path unresolved",
                                    ));
                                }
                                return false;
                            };
                            let Some(tx) = reply_tx.take() else {
                                return false;
                            };
                            let logical_size =
                                captured_logical_size.unwrap_or_else(|| ctx.content_rect().size());
                            let ppp =
                                captured_ppp.unwrap_or_else(|| ctx.pixels_per_point().max(0.5));
                            self.spawn_png_encode(image, out_path, ppp, logical_size, tx);
                            false
                        }
                        Err(TryRecvError::Disconnected) => {
                            if let Some(tx) = reply_tx.take() {
                                let _ = tx.send(RemoteResponse::err(
                                    "screenshot callback was dropped by the GPU backend (window may be 0x0 or framebuffer format unsupported)",
                                ));
                            }
                            false
                        }
                        Err(TryRecvError::Empty) => {
                            if Instant::now() >= deadline {
                                if let Some(tx) = reply_tx.take() {
                                    let _ = tx.send(RemoteResponse::err(
                                        "timed out waiting for GPU screenshot readback",
                                    ));
                                }
                                false
                            } else {
                                self.active = Some(ActiveCommand {
                                    cancelled,
                                    state: ActiveState::Screenshot {
                                        requested_path,
                                        resolved_path,
                                        grid,
                                        grid_step,
                                        capture_frame,
                                        captured_logical_size,
                                        captured_ppp,
                                        phase: ScreenshotPhase::WaitingReadback { rx, deadline },
                                        reply_tx,
                                    },
                                });
                                false
                            }
                        }
                    }
                }
            },
            other => {
                self.active = Some(ActiveCommand {
                    cancelled,
                    state: other,
                });
                true
            }
        }
    }

    fn spawn_png_encode(
        &mut self,
        image: Arc<egui::ColorImage>,
        out_path: PathBuf,
        pixels_per_point: f32,
        logical_size: egui::Vec2,
        reply_tx: SyncSender<RemoteResponse>,
    ) {
        // Join any completed previous encode handle before spawning a new one.
        if let Some(prev) = self.encode_thread.take() {
            let _ = prev.join();
        }
        self.encode_done.store(false, Ordering::Release);
        let done_flag = Arc::clone(&self.encode_done);
        let wakeup = Arc::clone(&self.wakeup_root);

        let thread_reply_tx = reply_tx.clone();
        match thread::Builder::new()
            .name("veldmap-dev-remote-png".to_owned())
            .spawn(move || {
                let response =
                    encode_and_write_screenshot(&image, out_path, pixels_per_point, logical_size);
                let _ = thread_reply_tx.send(response);
                done_flag.store(true, Ordering::Release);
                (wakeup)();
            }) {
            Ok(handle) => {
                self.encode_thread = Some(handle);
            }
            Err(err) => {
                let _ = reply_tx.send(RemoteResponse::err(format!(
                    "failed to spawn screenshot PNG encoder thread: {err}"
                )));
            }
        }
    }

    /// Immediately fail any active and queued commands, drop `cmd_rx`, and join
    /// any in-flight PNG encode thread so the TCP server unblocks cleanly during
    /// [`VeldmapApp`] shutdown.
    pub(super) fn fail_all_pending_and_join(&mut self) {
        if let Some(active) = self.active.take() {
            fail_active_state(active.state, "VeldMap is shutting down");
        }
        self.injected_pending_ui = false;
        self.paint_while_hidden_armed = false;
        if let Some(rx) = self.cmd_rx.take() {
            while let Ok(queued) = rx.try_recv() {
                let _ = queued
                    .reply_tx
                    .send(RemoteResponse::err("VeldMap is shutting down"));
            }
        }
        self.has_queued.store(false, Ordering::Release);
        if let Some(handle) = self.encode_thread.take() {
            let _ = handle.join();
        }
        self.encode_done.store(false, Ordering::Release);
    }
}

fn fail_active_state(active: ActiveState, msg: &str) {
    let reply_tx = match active {
        ActiveState::InputScript { reply_tx, .. }
        | ActiveState::Ping { reply_tx }
        | ActiveState::State { reply_tx }
        | ActiveState::SetCamera { reply_tx, .. }
        | ActiveState::OpenPath { reply_tx, .. }
        | ActiveState::Resize { reply_tx, .. }
        | ActiveState::WaitFrames { reply_tx, .. } => Some(reply_tx),
        ActiveState::Screenshot { reply_tx, .. } => reply_tx,
    };
    if let Some(tx) = reply_tx {
        let _ = tx.send(RemoteResponse::err(msg));
    }
}

fn validate_finite_pos(x: f32, y: f32) -> Result<egui::Pos2, String> {
    if !x.is_finite() || !y.is_finite() {
        return Err(format!("non-finite pointer coordinate ({x}, {y})"));
    }
    Ok(egui::pos2(x, y))
}

/// Build the deterministic multi-frame synthetic input steps for any pointer or
/// keyboard [`RemoteCommand`]. Exposed `pub(super)` for direct unit testing.
pub(super) fn build_input_steps(command: &RemoteCommand) -> Result<Option<Vec<InputStep>>, String> {
    match command {
        RemoteCommand::Move { x, y } => {
            let pos = validate_finite_pos(*x, *y)?;
            Ok(Some(vec![
                InputStep {
                    events: vec![egui::Event::PointerMoved(pos)],
                    force_focus: false,
                },
                InputStep {
                    events: Vec::new(),
                    force_focus: false,
                },
            ]))
        }
        RemoteCommand::Click {
            x,
            y,
            button,
            double,
            modifiers,
        } => {
            let pos = validate_finite_pos(*x, *y)?;
            let btn = button.unwrap_or_default().to_egui();
            let mods_raw = modifiers.unwrap_or_default();
            let mods = mods_raw.to_egui();
            let is_double = double.unwrap_or(false);

            let mut steps = Vec::with_capacity(if is_double { 6 } else { 4 });
            // Frame 0: pre-hover at `pos` so `pointer.delta()` is zero on the
            // press frame and hover/cursor probes settle before pressing.
            steps.push(InputStep {
                events: vec![egui::Event::PointerMoved(pos)],
                force_focus: false,
            });
            let mut press_events = Vec::with_capacity(3);
            if mods_raw.any() {
                press_events.push(egui::Event::ModifiersChanged(mods));
            }
            press_events.push(egui::Event::PointerMoved(pos));
            press_events.push(egui::Event::PointerButton {
                pos,
                button: btn,
                pressed: true,
                modifiers: mods,
            });
            steps.push(InputStep {
                events: press_events,
                force_focus: false,
            });

            if is_double {
                steps.push(InputStep {
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: btn,
                            pressed: false,
                            modifiers: mods,
                        },
                    ],
                    force_focus: false,
                });
                steps.push(InputStep {
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: btn,
                            pressed: true,
                            modifiers: mods,
                        },
                    ],
                    force_focus: false,
                });
            }

            // Keep `Modifiers` active through the release/click frame itself,
            // then reset to `Modifiers::NONE` on the trailing settle frame.
            steps.push(InputStep {
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: btn,
                        pressed: false,
                        modifiers: mods,
                    },
                ],
                force_focus: false,
            });
            let settle_events = if mods_raw.any() {
                vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]
            } else {
                Vec::new()
            };
            steps.push(InputStep {
                events: settle_events,
                force_focus: false,
            });
            Ok(Some(steps))
        }
        RemoteCommand::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            button,
            steps,
            modifiers,
        } => {
            let from = validate_finite_pos(*from_x, *from_y)?;
            let to = validate_finite_pos(*to_x, *to_y)?;
            let btn = button.unwrap_or_default().to_egui();
            let step_count = steps
                .unwrap_or(DEFAULT_DRAG_STEPS)
                .clamp(MIN_DRAG_STEPS, MAX_DRAG_STEPS);
            let mods_raw = modifiers.unwrap_or_default();
            let mods = mods_raw.to_egui();

            let mut out = Vec::with_capacity(step_count as usize + 4);
            // Frame 0: pre-hover at `from` so `pointer.delta()` is zero on the press frame.
            out.push(InputStep {
                events: vec![egui::Event::PointerMoved(from)],
                force_focus: false,
            });
            // Frame 1: press at `from`.
            let mut press_events = Vec::with_capacity(3);
            if mods_raw.any() {
                press_events.push(egui::Event::ModifiersChanged(mods));
            }
            press_events.push(egui::Event::PointerMoved(from));
            press_events.push(egui::Event::PointerButton {
                pos: from,
                button: btn,
                pressed: true,
                modifiers: mods,
            });
            out.push(InputStep {
                events: press_events,
                force_focus: false,
            });
            // Intermediate drag frames.
            for idx in 1..=step_count {
                let t = idx as f32 / step_count as f32;
                let pos = egui::pos2(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t);
                out.push(InputStep {
                    events: vec![egui::Event::PointerMoved(pos)],
                    force_focus: false,
                });
            }
            // Release at `to`, keeping modifiers active through release and
            // resetting to `Modifiers::NONE` on the trailing settle frame.
            out.push(InputStep {
                events: vec![
                    egui::Event::PointerMoved(to),
                    egui::Event::PointerButton {
                        pos: to,
                        button: btn,
                        pressed: false,
                        modifiers: mods,
                    },
                ],
                force_focus: false,
            });
            let settle_events = if mods_raw.any() {
                vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]
            } else {
                Vec::new()
            };
            out.push(InputStep {
                events: settle_events,
                force_focus: false,
            });
            Ok(Some(out))
        }
        RemoteCommand::Scroll {
            x,
            y,
            dx,
            dy,
            unit,
            modifiers,
        } => {
            let pos = validate_finite_pos(*x, *y)?;
            if !dx.is_finite() || !dy.is_finite() {
                return Err(format!("non-finite scroll delta ({dx}, {dy})"));
            }
            let egui_unit = unit.unwrap_or(RemoteScrollUnit::Point).to_egui();
            let mods_raw = modifiers.unwrap_or_default();
            let mods = mods_raw.to_egui();
            let delta = egui::vec2(*dx, *dy);

            // Use a Start -> Move -> End Trackpad gesture so `egui 0.37`'s
            // `WheelState` enters `InTouch` (`is_smooth == true`) and applies
            // 100% of `delta` to `smooth_scroll_delta` in one deterministic frame.
            let mut wheel_events = Vec::with_capacity(4);
            if mods_raw.any() {
                wheel_events.push(egui::Event::ModifiersChanged(mods));
            }
            wheel_events.push(egui::Event::PointerMoved(pos));
            wheel_events.push(egui::Event::MouseWheel {
                unit: egui_unit,
                delta: egui::Vec2::ZERO,
                phase: egui::TouchPhase::Start,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: mods,
            });
            wheel_events.push(egui::Event::MouseWheel {
                unit: egui_unit,
                delta,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: mods,
            });

            let mut end_events = vec![egui::Event::MouseWheel {
                unit: egui_unit,
                delta: egui::Vec2::ZERO,
                phase: egui::TouchPhase::End,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: egui::Modifiers::NONE,
            }];
            if mods_raw.any() {
                end_events.push(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
            }

            Ok(Some(vec![
                InputStep {
                    events: vec![egui::Event::PointerMoved(pos)],
                    force_focus: false,
                },
                InputStep {
                    events: wheel_events,
                    force_focus: false,
                },
                InputStep {
                    events: end_events,
                    force_focus: false,
                },
            ]))
        }
        RemoteCommand::Key { key, modifiers } => {
            let parsed =
                parse_egui_key(key).ok_or_else(|| format!("unrecognized egui key name '{key}'"))?;
            let mods_raw = modifiers.unwrap_or_default();
            let mods = mods_raw.to_egui();

            let mut down_events = Vec::with_capacity(2);
            if mods_raw.any() {
                down_events.push(egui::Event::ModifiersChanged(mods));
            }
            down_events.push(egui::Event::Key {
                key: parsed,
                physical_key: Some(parsed),
                pressed: true,
                repeat: false,
                modifiers: mods,
            });

            let up_events = vec![egui::Event::Key {
                key: parsed,
                physical_key: Some(parsed),
                pressed: false,
                repeat: false,
                modifiers: mods,
            }];
            let settle_events = if mods_raw.any() {
                vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]
            } else {
                Vec::new()
            };

            Ok(Some(vec![
                InputStep {
                    events: down_events,
                    force_focus: true,
                },
                InputStep {
                    events: up_events,
                    force_focus: true,
                },
                InputStep {
                    events: settle_events,
                    force_focus: false,
                },
            ]))
        }
        RemoteCommand::Type { text } => {
            if text.len() > MAX_TYPE_TEXT_BYTES {
                return Err(format!(
                    "type text length {} exceeds {MAX_TYPE_TEXT_BYTES}-byte limit",
                    text.len()
                ));
            }
            Ok(Some(vec![
                InputStep {
                    events: vec![egui::Event::Text(text.clone())],
                    force_focus: true,
                },
                InputStep {
                    events: Vec::new(),
                    force_focus: false,
                },
            ]))
        }
        _ => Ok(None),
    }
}

fn validate_and_activate(
    command: RemoteCommand,
    reply_tx: SyncSender<RemoteResponse>,
) -> Result<ActiveState, (SyncSender<RemoteResponse>, String)> {
    match build_input_steps(&command) {
        Ok(Some(steps)) => {
            return Ok(ActiveState::InputScript {
                steps,
                next_step: 0,
                reply_tx,
            });
        }
        Err(err) => return Err((reply_tx, err)),
        Ok(None) => {}
    }

    match command {
        RemoteCommand::Ping => Ok(ActiveState::Ping { reply_tx }),
        RemoteCommand::State => Ok(ActiveState::State { reply_tx }),
        RemoteCommand::Screenshot {
            path,
            grid,
            grid_step,
        } => {
            let step = grid_step
                .unwrap_or(DEFAULT_GRID_STEP)
                .clamp(MIN_GRID_STEP, MAX_GRID_STEP);
            Ok(ActiveState::Screenshot {
                requested_path: path,
                resolved_path: None,
                grid: grid.unwrap_or(false),
                grid_step: step,
                capture_frame: None,
                captured_logical_size: None,
                captured_ppp: None,
                phase: ScreenshotPhase::Arming,
                reply_tx: Some(reply_tx),
            })
        }
        RemoteCommand::SetCamera {
            lat,
            lon,
            height_m,
            radius_deg,
            heading_deg,
        } => {
            if !lat.is_finite() || !(-90.0..=90.0).contains(&lat) {
                return Err((reply_tx, format!("lat {lat} out of range [-90, 90]")));
            }
            if !lon.is_finite() || !(-180.0..=180.0).contains(&lon) {
                return Err((reply_tx, format!("lon {lon} out of range [-180, 180]")));
            }
            if height_m.is_some() && radius_deg.is_some() {
                return Err((
                    reply_tx,
                    "specify either height_m or radius_deg, not both".to_owned(),
                ));
            }
            if let Some(h) = height_m
                && (!h.is_finite() || h <= 0.0)
            {
                return Err((
                    reply_tx,
                    format!("height_m must be finite and > 0 (got {h})"),
                ));
            }
            if let Some(r) = radius_deg
                && (!r.is_finite() || r <= 0.0 || r > 180.0)
            {
                return Err((
                    reply_tx,
                    format!("radius_deg must be finite in (0, 180] (got {r})"),
                ));
            }
            if let Some(hdg) = heading_deg
                && !hdg.is_finite()
            {
                return Err((reply_tx, format!("heading_deg must be finite (got {hdg})")));
            }
            Ok(ActiveState::SetCamera {
                lat,
                lon,
                height_m,
                radius_deg,
                heading_deg,
                applied: false,
                reply_tx,
            })
        }
        RemoteCommand::OpenPath { path } => Ok(ActiveState::OpenPath { path, reply_tx }),
        RemoteCommand::Resize { width, height } => {
            if !width.is_finite()
                || !height.is_finite()
                || !(MIN_RESIZE_WIDTH..=MAX_RESIZE_WIDTH).contains(&width)
                || !(MIN_RESIZE_HEIGHT..=MAX_RESIZE_HEIGHT).contains(&height)
            {
                return Err((
                    reply_tx,
                    format!(
                        "resize ({width}x{height}) outside allowed range [{MIN_RESIZE_WIDTH}..={MAX_RESIZE_WIDTH}] x [{MIN_RESIZE_HEIGHT}..={MAX_RESIZE_HEIGHT}]"
                    ),
                ));
            }
            Ok(ActiveState::Resize {
                target: egui::vec2(width, height),
                sent_frame: None,
                frames_waited: 0,
                settle_after_match: false,
                deadline: None,
                reply_tx,
            })
        }
        RemoteCommand::WaitFrames { count } => {
            if count == 0 || count > MAX_WAIT_FRAMES {
                return Err((
                    reply_tx,
                    format!("wait_frames count must be in 1..={MAX_WAIT_FRAMES} (got {count})"),
                ));
            }
            Ok(ActiveState::WaitFrames {
                remaining: count,
                reply_tx,
            })
        }
        // Already handled by `build_input_steps`.
        RemoteCommand::Move { .. }
        | RemoteCommand::Click { .. }
        | RemoteCommand::Drag { .. }
        | RemoteCommand::Scroll { .. }
        | RemoteCommand::Key { .. }
        | RemoteCommand::Type { .. } => Err((
            reply_tx,
            "internal error: input command fell through".to_owned(),
        )),
    }
}

fn apply_camera_snap(
    app: &mut VeldmapApp,
    lat: f64,
    lon: f64,
    height_m: Option<f64>,
    radius_deg: Option<f64>,
    heading_deg: Option<f64>,
) {
    app.viewport.cancel_smooth_zoom();
    let target_heading_deg = heading_deg.unwrap_or_else(|| app.camera.heading_deg());
    if let Some(radius) = radius_deg {
        app.camera.focus(lat, lon, radius.max(0.000_2));
        // Complete `Camera::focus`'s 0.6 s flight synchronously so immediate
        // screenshots reflect the snapped pose.
        app.camera.advance(1.0);
        if target_heading_deg.abs() > 1e-6 {
            app.camera.rotate_heading(target_heading_deg.to_radians());
        }
    } else {
        let target_height = height_m.unwrap_or_else(|| app.camera.height_m());
        let mut cam = Camera::at(lat, lon, target_height);
        if target_heading_deg.abs() > 1e-6 {
            cam.rotate_heading(target_heading_deg.to_radians());
        }
        app.camera = cam;
    }
}

fn validate_open_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("open_path requires a non-empty file path".to_owned());
    }
    let meta =
        fs::metadata(path).map_err(|err| format!("cannot access '{}': {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("'{}' is not a regular file", path.display()));
    }
    Ok(())
}

pub(super) fn resolve_and_validate_screenshot_path(
    requested: Option<&Path>,
    default_cache_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let path = match requested {
        Some(p) => p.to_path_buf(),
        None => {
            let Some(cache_dir) = default_cache_dir else {
                return Err(
                    "no default cache directory available; pass an explicit absolute .png path"
                        .to_owned(),
                );
            };
            let ts_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            let seq = SCREENSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
            cache_dir
                .join("dev-remote-screenshots")
                .join(format!("screenshot-{ts_ms}-{seq}.png"))
        }
    };

    if path.as_os_str().is_empty() {
        return Err("screenshot path cannot be empty".to_owned());
    }
    if !path.is_absolute() {
        return Err(format!(
            "screenshot path '{}' must be absolute",
            path.display()
        ));
    }
    if path.file_name().is_none() {
        return Err(format!(
            "screenshot path '{}' must include a filename",
            path.display()
        ));
    }
    let has_png_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if !has_png_ext {
        return Err(format!(
            "screenshot path '{}' must end with .png",
            path.display()
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to overwrite symlink screenshot path '{}'",
                path.display()
            ));
        }
        if meta.is_dir() {
            return Err(format!(
                "screenshot path '{}' is an existing directory",
                path.display()
            ));
        }
    }
    Ok(path)
}

fn encode_and_write_screenshot(
    image: &egui::ColorImage,
    out_path: PathBuf,
    pixels_per_point: f32,
    logical_size: egui::Vec2,
) -> RemoteResponse {
    let Ok(width_px) = u32::try_from(image.width()) else {
        return RemoteResponse::err("screenshot width exceeds u32");
    };
    let Ok(height_px) = u32::try_from(image.height()) else {
        return RemoteResponse::err("screenshot height exceeds u32");
    };
    if width_px == 0 || height_px == 0 {
        return RemoteResponse::err("captured screenshot image has zero dimensions");
    }

    // `egui-wgpu`'s `ColorImage` stores premultiplied sRGBA; convert to
    // straight RGBA8 before PNG encoding (`png::ColorType::Rgba`).
    let mut rgba = Vec::with_capacity(image.pixels.len().saturating_mul(4));
    for px in &image.pixels {
        rgba.extend_from_slice(&px.to_srgba_unmultiplied());
    }

    let png_bytes = match encode_png_rgba8(width_px, height_px, &rgba) {
        Ok(bytes) => bytes,
        Err(err) => return RemoteResponse::err(format!("PNG encode failed: {err}")),
    };
    if let Err(err) = write_atomic_durable(&out_path, &png_bytes) {
        return RemoteResponse::err(format!(
            "failed to write screenshot '{}': {err}",
            out_path.display()
        ));
    }

    RemoteResponse::ok(RemoteResult::Screenshot {
        path: out_path,
        width_px,
        height_px,
        pixels_per_point,
        logical_width: logical_size.x,
        logical_height: logical_size.y,
    })
}

pub(super) fn classify_catalog_mosaic_state(
    cm: &crate::layers::CatalogMosaicSummary,
    tiles_in_flight: bool,
    is_offline: bool,
    auto_stream_paused: bool,
) -> &'static str {
    if cm.too_coarse {
        "too_coarse"
    } else if cm.is_primary_loading() || tiles_in_flight {
        "loading"
    } else if cm.no_clear_imagery {
        "no_clear"
    } else if cm.visible_open_scenes > 0 {
        "ready"
    } else if cm.last_error.is_some() || cm.failed_scenes > 0 {
        "error"
    } else if is_offline {
        "offline"
    } else if auto_stream_paused {
        "paused"
    } else {
        "loading"
    }
}

fn capture_app_state(app: &mut VeldmapApp, ctx: &egui::Context) -> AppStateSnapshot {
    let screen = ctx.content_rect();
    let (lat, lon) = app.camera.center();
    let summaries = app.scene.overlays().layer_summaries_arc();
    let raster_layers = summaries
        .iter()
        .map(|layer| LayerStateEntry {
            name: layer.name.clone(),
            visible: layer.visible,
            kind: match &layer.kind {
                LayerSummaryKind::SingleRaster(_) => "single_raster",
                LayerSummaryKind::BandMath(_) => "band_math",
                LayerSummaryKind::Timeline(_) => "timeline",
                LayerSummaryKind::DemMosaic(_) => "dem_mosaic",
                LayerSummaryKind::CatalogMosaic(_) => "catalog_mosaic",
            }
            .to_owned(),
        })
        .collect();

    let is_offline = app.scene.is_offline();
    let auto_stream_paused = app.scene.scene_clock().auto_stream_paused();
    let (mosaic_state, winning_date) = summaries
        .iter()
        .rev()
        .find_map(|layer| {
            if !layer.visible {
                return None;
            }
            let LayerSummaryKind::CatalogMosaic(cm) = &layer.kind else {
                return None;
            };
            let state = classify_catalog_mosaic_state(
                cm,
                layer.in_flight > 0 || layer.pass_active,
                is_offline,
                auto_stream_paused,
            );
            let winning = cm
                .winning_center_date
                .map(veldmap_core::clock::UtcDate::format_iso);
            Some((Some(state.to_owned()), winning))
        })
        .unwrap_or((None, None));

    let vector_layers = app
        .scene
        .vectors()
        .summaries()
        .into_iter()
        .map(|vec_layer| VectorStateEntry {
            name: vec_layer.name,
            visible: vec_layer.visible,
            feature_count: vec_layer.feature_count,
            dirty: vec_layer.is_dirty,
        })
        .collect();

    AppStateSnapshot {
        logical_width: screen.width(),
        logical_height: screen.height(),
        pixels_per_point: ctx.pixels_per_point().max(0.5),
        globe_rect: app
            .viewport
            .viewport_rect()
            .map(LogicalRectSnapshot::from_egui),
        safe_globe_rect: app.viewport.safe_rect().map(LogicalRectSnapshot::from_egui),
        camera: CameraSnapshot {
            lat,
            lon,
            height_m: app.camera.height_m(),
            heading_deg: app.camera.heading_deg(),
            is_flying: app.camera.is_flying(),
        },
        active_basemap: format!("{:?}", app.effective_basemap()),
        offline_mode: app.scene.is_offline(),
        offline_locked: app.scene.is_offline_locked(),
        panels: PanelsSnapshot {
            layers_panel_open: app.panels.layers_open,
            inspector_open: app.panels.inspector.open,
            inspector_tab: app.panels.inspector.tab.label().to_owned(),
            stac_dialog_open: app.panels.stac_dialog_open,
            band_math_dialog_open: app.panels.band_math_builder.open,
            settings_open: app.panels.settings.is_open(),
            quick_help_open: app.panels.quick_help_open,
            crs_picker_open: app.panels.crs_picker.is_open(),
            export_png_open: app.png_export.is_modal_open(),
            export_geotiff_open: app.panels.export_geotiff.open,
            measure_active: app.scene.measure().is_active(),
            vector_edit_active: app.scene.vector_edit().is_active(),
            swipe_active: app.swipe.is_active(),
            click_inspect_open: app.scene.click_inspect_state().is_some(),
            close_guard_prompt_open: app.close_guard.pending().is_some(),
        },
        raster_layers,
        vector_layers,
        status_notice: app.status_notice.active().map(str::to_owned),
        gpu_fault: app.gpu_faults.summary().map(|(msg, _)| msg),
        persistence_fault: app.storage.persistence_fault_summary(),
        network_active_requests: app.scene.network_activity().total(),
        session_received_bytes: app.scene.received_bytes(),
        active_date: Some(app.scene.scene_clock().active_date().format_iso()),
        mosaic_state,
        winning_date,
    }
}
