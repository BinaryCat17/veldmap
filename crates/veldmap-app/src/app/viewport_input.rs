//! Viewport pointer probing, camera drag/heading-rotation/zoom/keyboard input
//! handling, measurement vertex clicks, STAC AOI box drag capture / viewport
//! bounding-box extraction, and viewport/compass geometry tracking
//! (`ViewportInteraction`).

use eframe::egui;
use veldmap_core::geo::{Camera, GeoPoint, ZOOM_PER_CLICK};

use crate::ui::timeline::TimelineAction;
use crate::vectors::{
    EDIT_HANDLE_HIT_RADIUS_PT, EDIT_SNAP_CLOSE_RADIUS_PT, EditHandleKind, ProjectedEditHandle,
    VectorEditSession, VectorLayerId,
};

use super::viewport_geo::{aoi_drag_bbox, compute_viewport_bbox};

/// Logical scroll points mapped to one discrete globe zoom notch.
const SCROLL_PT_PER_STEP: f64 = 48.0;

/// Maximum discrete zoom steps accepted from a single frame's scroll/pinch
/// burst (`1.25^2.8 ≈ 1.87×` max altitude ratio per frame so rapid multi-tick
/// wheel flicks never teleport across orders of magnitude in one frame).
const MAX_SCROLL_STEPS_PER_FRAME: f64 = 2.8;

/// Maximum accumulated smooth-zoom backlog in discrete steps (large enough to
/// accommodate rapid `2×` double-click or `+`/`−` button taps without lag).
const MAX_SMOOTH_ZOOM_QUEUE_STEPS: f64 = 6.5;

/// Exponential easing time constant for smooth scroll / double-click / rail
/// zoom (`3 * τ ≈ 135 ms` to settle 95% of target altitude).
const SMOOTH_ZOOM_TAU_S: f64 = 0.045;

/// Snap threshold in discrete zoom steps below which remaining easing finishes
/// cleanly so the app returns to zero idle repaints.
const SMOOTH_ZOOM_SNAP_STEPS: f64 = 0.004;

/// Radians of clockwise heading rotation per logical drag point.
const ROTATE_RAD_PER_PT: f64 = 0.006;

/// Keyboard pan speed in viewport-height fractions per second.
const KEY_PAN_FRAC_PER_S: f64 = 0.65;

/// Keyboard zoom speed in scroll notches per second.
const KEY_ZOOM_STEPS_PER_S: f64 = 4.5;

/// Keyboard heading rotation speed in radians per second (`Q` / `E`).
const KEY_ROTATE_RAD_PER_S: f64 = 1.4;

/// Convert a multiplicative zoom factor (e.g. `2.0` for 2× zoom) into discrete
/// [`ZOOM_PER_CLICK`] camera steps.
pub(super) fn zoom_steps_for_factor(factor: f64) -> f64 {
    if !factor.is_finite() || factor <= 0.0 {
        return 0.0;
    }
    factor.ln() / ZOOM_PER_CLICK.ln()
}

/// Compute discrete zoom notches from `egui` scroll and pinch/`Ctrl+scroll`
/// deltas, clamped per frame to `±MAX_SCROLL_STEPS_PER_FRAME` (`~1.87×`).
/// When an active pinch/zoom gesture is present, it takes precedence over
/// decaying `smooth_scroll_delta` momentum so the two do not double-count.
fn zoom_steps_from_input(scroll_y: f32, zoom_delta: f32) -> f64 {
    let raw = if zoom_delta.is_finite() && zoom_delta > 0.0 && (zoom_delta - 1.0).abs() > 1e-6 {
        f64::from(zoom_delta).ln() / ZOOM_PER_CLICK.ln()
    } else if scroll_y.is_finite() {
        f64::from(scroll_y) / SCROLL_PT_PER_STEP
    } else {
        0.0
    };
    raw.clamp(-MAX_SCROLL_STEPS_PER_FRAME, MAX_SCROLL_STEPS_PER_FRAME)
}

/// Consume Timeline pass-stepping keyboard shortcuts (`[` / `]` or
/// `Alt+Left` / `Alt+Right`) when `timeline_active` is `true`, no text input
/// wants keyboard focus, and no popup menu is open.
///
/// Emits [`TimelineAction::StepAcquisition`] (or
/// [`TimelineAction::StepEpochAAcquisition`] when Compare `PreA` has focus)
/// without interfering with globe keyboard panning.
pub(crate) fn timeline_step_action_from_input(
    ctx: &egui::Context,
    timeline_active: bool,
    editing_pre_a: bool,
) -> Option<TimelineAction> {
    if !timeline_active || ctx.egui_wants_keyboard_input() || egui::Popup::is_any_open(ctx) {
        return None;
    }
    let dir = ctx.input_mut(|i| {
        if i.consume_key(egui::Modifiers::NONE, egui::Key::OpenBracket)
            || i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowLeft)
        {
            Some(-1i8)
        } else if i.consume_key(egui::Modifiers::NONE, egui::Key::CloseBracket)
            || i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowRight)
        {
            Some(1i8)
        } else {
            None
        }
    })?;
    Some(if editing_pre_a {
        TimelineAction::StepEpochAAcquisition(dir)
    } else {
        TimelineAction::StepAcquisition(dir)
    })
}

/// Standard desktop file/window keyboard shortcuts (`Ctrl/Cmd+O`, `Ctrl/Cmd+S`,
/// `Ctrl/Cmd+Q`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DesktopFileShortcut {
    OpenFiles,
    Save,
    Quit,
}

/// Consume standard desktop file shortcuts (`Ctrl/Cmd+O`, `Ctrl/Cmd+S`,
/// `Ctrl/Cmd+Q`) when no blocking modal, text input, or open popup menu holds
/// focus.
pub(crate) fn desktop_file_shortcut_from_input(
    ctx: &egui::Context,
    blocked: bool,
) -> Option<DesktopFileShortcut> {
    if blocked || ctx.egui_wants_keyboard_input() || egui::Popup::is_any_open(ctx) {
        return None;
    }
    ctx.input_mut(|i| {
        let idx = i.events.iter().position(|ev| {
            matches!(
                ev,
                egui::Event::Key {
                    key: egui::Key::O | egui::Key::S | egui::Key::Q,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } if (modifiers.ctrl || modifiers.command) && !modifiers.shift && !modifiers.alt
            )
        })?;
        let egui::Event::Key { key, .. } = i.events.remove(idx) else {
            return None;
        };
        match key {
            egui::Key::O => Some(DesktopFileShortcut::OpenFiles),
            egui::Key::S => Some(DesktopFileShortcut::Save),
            egui::Key::Q => Some(DesktopFileShortcut::Quit),
            _ => None,
        }
    })
}

/// Pure routing decision for `Ctrl+S` / `Cmd+S`: save the active edited
/// file-backed vector layer (or an oversized non-file-backed `DrawnAoi` that
/// exceeds the inline persistence cap) when Boundary Edit is active; otherwise
/// save the workspace project (`.veldmap.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CtrlSSaveTarget {
    ActiveVectorInPlace,
    ActiveVectorSaveAs(VectorLayerId),
    Project,
}

pub(crate) const fn resolve_ctrl_s_save_target(
    editing_active: bool,
    target_vector_id: Option<VectorLayerId>,
    is_file_backed: bool,
    in_place_allowed: bool,
    can_persist_inline: bool,
) -> CtrlSSaveTarget {
    if editing_active && let Some(id) = target_vector_id {
        if is_file_backed {
            if in_place_allowed {
                CtrlSSaveTarget::ActiveVectorInPlace
            } else {
                CtrlSSaveTarget::ActiveVectorSaveAs(id)
            }
        } else if !can_persist_inline {
            CtrlSSaveTarget::ActiveVectorSaveAs(id)
        } else {
            CtrlSSaveTarget::Project
        }
    } else {
        CtrlSSaveTarget::Project
    }
}

/// Active primary-pointer interaction mode on the 3D globe viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ViewportToolMode {
    #[default]
    Navigate,
    Measure,
    DrawAoiBox,
    Swipe,
    EditVector,
}

/// Interactive geodetic or swipe event captured by
/// [`ViewportInteraction::handle_viewport_input`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum ViewportEvent {
    MeasurePoint(GeoPoint),
    MapClick {
        point: GeoPoint,
        screen_pos: egui::Pos2,
        /// `true` when the user held `Alt+Click` to explicitly inspect
        /// coordinates even over bare basemap.
        explicit_inspect: bool,
    },
    /// User double-clicked the globe in `Navigate` mode to smoothly zoom 2×,
    /// so any transient Click-1 `Point Readout` / probe should be cleared.
    DoubleClickZoom,
    EditVectorClick {
        point: GeoPoint,
        screen_pos: egui::Pos2,
    },
    EditVectorFinishDraft {
        final_point: Option<GeoPoint>,
    },
    EditVertexDrag {
        vertex_index: usize,
        point: GeoPoint,
        started: bool,
        finished: bool,
    },
    EditVertexDragCancelled,
    AoiBox {
        bbox: [f64; 4],
        finished: bool,
    },
    AoiBoxCancelled,
    SwipeSplitT {
        split_t: f32,
        finished: bool,
    },
}

/// Per-frame viewport geometry and interaction context passed to
/// [`ViewportInteraction::handle_viewport_input`].
#[derive(Clone, Copy)]
pub(crate) struct ViewportInputCtx<'a> {
    pub(crate) ctx: &'a egui::Context,
    pub(crate) response: &'a egui::Response,
    pub(crate) rect: egui::Rect,
    pub(crate) tool_mode: ViewportToolMode,
    pub(crate) swipe_divider_x: Option<f32>,
    pub(crate) edit_handles: &'a [ProjectedEditHandle],
    pub(crate) edit_draw_crosshair: bool,
}

/// Half-width hit radius (logical points) for split-screen swipe divider
/// hover highlighting, resize cursor, and drag capture.
const SWIPE_HIT_HALF_PT: f32 = 14.0;

/// Primary-pointer drag deadzone (logical points) in `EditVector` mode before
/// camera orbit engages, so hand micro-jitter during a double-click never
/// orbits the globe or cancels `double_clicked_by(Primary)`.
const EDIT_ORBIT_DRAG_DEADZONE_PT: f32 = 5.0;

/// Maximum screen distance (logical points) between Click 1 and Click 2 of a
/// vector-drafting double-click (tolerates slight hand jitter without adding a
/// duplicate micro-offset vertex).
const EDIT_DOUBLE_CLICK_RADIUS_PT: f32 = 8.0;

/// Maximum interval (seconds) between two clicks at the same screen position to
/// treat Click 2 as a double-click finish even if a frame stall exceeds egui's
/// shorter built-in 300 ms threshold.
const EDIT_DOUBLE_CLICK_MAX_SECS: f64 = 0.55;

/// Hit-test bounding rectangles for every floating dark-glass `Area` and
/// painted HUD card overlaid on the full-bleed globe viewport so pointer
/// clicks, drags, hovers, and scroll gestures never bleed through onto the globe.
#[derive(Default)]
struct HudBounds {
    hud_rects: Vec<egui::Rect>,
}

impl HudBounds {
    fn clear(&mut self) {
        self.hud_rects.clear();
    }

    fn push(&mut self, rect: egui::Rect) {
        if rect.is_positive() {
            self.hud_rects.push(rect);
        }
    }

    fn contains(&self, pos: egui::Pos2) -> bool {
        self.hud_rects.iter().any(|r| r.contains(pos))
    }
}

/// Exponentially-eased cursor-anchored zoom animation (~110–140 ms settle)
/// preserving heading and cursor lock across frames with zero idle CPU.
#[derive(Clone, Copy, Debug)]
struct SmoothZoomState {
    remaining_steps: f64,
    hold_x: f64,
    hold_y: f64,
}

/// Tracks globe viewport geometry, floating HUD/card bounds, safe unobstructed
/// globe rect, hovered geodetic cursor coordinates, and pointer/keyboard
/// navigation gestures.
pub(crate) struct ViewportInteraction {
    cursor_geo: Option<(f64, f64)>,
    cursor_screen_pos: Option<egui::Pos2>,
    aoi_drag_start: Option<(f64, f64)>,
    swipe_dragging: bool,
    edit_handle_dragging: Option<usize>,
    edit_orbit_dragging: bool,
    last_edit_click: Option<(egui::Pos2, f64)>,
    smooth_zoom: Option<SmoothZoomState>,
    last_viewport_rect: Option<egui::Rect>,
    last_safe_rect: Option<egui::Rect>,
    last_mode_pill_rect: Option<egui::Rect>,
    last_timeline_rect: Option<egui::Rect>,
    last_bottom_left_hud_rect: Option<egui::Rect>,
    hud_bounds: HudBounds,
    last_viewport_height_px: f64,
    last_viewport_aspect: f64,
}

impl Default for ViewportInteraction {
    fn default() -> Self {
        Self {
            cursor_geo: None,
            cursor_screen_pos: None,
            aoi_drag_start: None,
            swipe_dragging: false,
            edit_handle_dragging: None,
            edit_orbit_dragging: false,
            last_edit_click: None,
            smooth_zoom: None,
            last_viewport_rect: None,
            last_safe_rect: None,
            last_mode_pill_rect: None,
            last_timeline_rect: None,
            last_bottom_left_hud_rect: None,
            hud_bounds: HudBounds::default(),
            last_viewport_height_px: 800.0,
            last_viewport_aspect: 1.6,
        }
    }
}

impl ViewportInteraction {
    pub(super) fn cursor_geo(&self) -> Option<(f64, f64)> {
        self.cursor_geo
    }

    pub(super) fn viewport_rect(&self) -> Option<egui::Rect> {
        self.last_viewport_rect
    }

    pub(super) fn safe_rect(&self) -> Option<egui::Rect> {
        self.last_safe_rect
    }

    pub(super) fn mode_pill_rect(&self) -> Option<egui::Rect> {
        self.last_mode_pill_rect
    }

    pub(super) fn timeline_rect(&self) -> Option<egui::Rect> {
        self.last_timeline_rect
    }

    pub(super) fn bottom_left_hud_rect(&self) -> Option<egui::Rect> {
        self.last_bottom_left_hud_rect
    }

    pub(super) fn viewport_height_px(&self) -> f64 {
        self.last_viewport_height_px
    }

    pub(crate) fn record_viewport(&mut self, rect: egui::Rect, height_px: u32, aspect: f64) {
        self.last_viewport_rect = Some(rect);
        self.last_viewport_height_px = f64::from(height_px);
        self.last_viewport_aspect = aspect;
    }

    pub(super) fn record_safe_rect(&mut self, rect: egui::Rect) {
        self.last_safe_rect = Some(rect);
    }

    pub(super) fn record_mode_pill_rect(&mut self, rect: Option<egui::Rect>) -> bool {
        let changed = self.last_mode_pill_rect != rect;
        self.last_mode_pill_rect = rect;
        changed
    }

    pub(super) fn record_timeline_rect(&mut self, rect: Option<egui::Rect>) {
        self.last_timeline_rect = rect;
    }

    pub(super) fn record_bottom_left_hud_rect(&mut self, rect: Option<egui::Rect>) {
        self.last_bottom_left_hud_rect = rect;
    }

    pub(super) fn clear_viewport(&mut self) {
        self.last_viewport_rect = None;
        self.last_safe_rect = None;
        self.last_mode_pill_rect = None;
        self.last_timeline_rect = None;
        self.last_bottom_left_hud_rect = None;
        self.hud_bounds.clear();
        self.swipe_dragging = false;
        self.edit_handle_dragging = None;
        self.edit_orbit_dragging = false;
        self.last_edit_click = None;
        self.smooth_zoom = None;
    }

    pub(super) fn is_smooth_zooming(&self) -> bool {
        self.smooth_zoom.is_some()
    }

    pub(super) fn cancel_smooth_zoom(&mut self) {
        self.smooth_zoom = None;
    }

    /// Enqueue smooth cursor-anchored zoom `steps` and apply the immediate
    /// first-frame easing slice so input feels crisp with zero 1-frame latency.
    pub(super) fn enqueue_smooth_zoom(
        &mut self,
        camera: &mut Camera,
        steps: f64,
        hold_x: f64,
        hold_y: f64,
        immediate_dt_s: f64,
    ) {
        if !(steps.is_finite() && hold_x.is_finite() && hold_y.is_finite()) || steps.abs() < 1e-6 {
            return;
        }
        let next_remaining = match self.smooth_zoom {
            Some(prev) if prev.remaining_steps.signum() == steps.signum() => (prev.remaining_steps
                + steps)
                .clamp(-MAX_SMOOTH_ZOOM_QUEUE_STEPS, MAX_SMOOTH_ZOOM_QUEUE_STEPS),
            _ => steps.clamp(-MAX_SMOOTH_ZOOM_QUEUE_STEPS, MAX_SMOOTH_ZOOM_QUEUE_STEPS),
        };
        self.smooth_zoom = Some(SmoothZoomState {
            remaining_steps: next_remaining,
            hold_x,
            hold_y,
        });
        let _ = self.advance_smooth_zoom(camera, immediate_dt_s.clamp(1.0 / 120.0, 0.05));
    }

    /// Trigger a smooth `2×` zoom in (`zoom_in == true`) or `2×` zoom out
    /// anchored at `(hold_x, hold_y)` (normalized viewport-height offsets).
    pub(super) fn trigger_smooth_zoom_2x(
        &mut self,
        camera: &mut Camera,
        zoom_in: bool,
        hold_x: f64,
        hold_y: f64,
    ) {
        let dir = if zoom_in { 1.0 } else { -1.0 };
        self.enqueue_smooth_zoom(
            camera,
            dir * zoom_steps_for_factor(2.0),
            hold_x,
            hold_y,
            1.0 / 60.0,
        );
    }

    /// Advance any active smooth exponential zoom animation by `dt_s` seconds,
    /// cancelling cleanly if a camera flight takes over or altitude hits bounds.
    /// Returns `true` if the camera moved on this tick.
    pub(super) fn advance_smooth_zoom(&mut self, camera: &mut Camera, dt_s: f64) -> bool {
        if camera.is_flying() {
            self.smooth_zoom = None;
            return false;
        }
        let Some(mut state) = self.smooth_zoom else {
            return false;
        };
        let dt = dt_s.clamp(0.0, 0.05);
        if dt <= 0.0 {
            return false;
        }
        let height_before = camera.height_m();
        let alpha = 1.0 - (-dt / SMOOTH_ZOOM_TAU_S).exp();
        let step = if state.remaining_steps.abs() <= SMOOTH_ZOOM_SNAP_STEPS {
            state.remaining_steps
        } else {
            state.remaining_steps * alpha
        };
        camera.zoom_at(step, state.hold_x, state.hold_y);
        if (camera.height_m() - height_before).abs() <= 1e-12 {
            self.smooth_zoom = None;
            return false;
        }
        state.remaining_steps -= step;
        if state.remaining_steps.abs() <= 1e-6 {
            self.smooth_zoom = None;
        } else {
            self.smooth_zoom = Some(state);
        }
        true
    }

    pub(crate) fn clear_hud_rects(&mut self) {
        self.hud_bounds.clear();
    }

    pub(crate) fn push_hud_rect(&mut self, rect: egui::Rect) {
        self.hud_bounds.push(rect);
    }

    pub(super) fn is_swipe_dragging(&self) -> bool {
        self.swipe_dragging
    }

    pub(super) fn cancel_swipe_drag(&mut self) {
        self.swipe_dragging = false;
    }

    pub(super) fn cancel_edit_drag(&mut self) {
        self.edit_handle_dragging = None;
        self.edit_orbit_dragging = false;
        self.last_edit_click = None;
        self.smooth_zoom = None;
    }

    pub(super) fn is_over_hud(&self, pos: egui::Pos2) -> bool {
        self.hud_bounds.contains(pos)
    }

    /// Return `true` only when `pos` is NOT inside any collected floating card
    /// / painted HUD rect AND `egui`'s topmost hit-test layer at `pos` is
    /// strictly the full-bleed globe `CentralPanel` (`LayerId::background()`).
    pub(super) fn is_unobstructed_globe_pos(&self, ctx: &egui::Context, pos: egui::Pos2) -> bool {
        !self.is_over_hud(pos) && ctx.layer_id_at(pos) == Some(egui::LayerId::background())
    }

    pub(super) fn cursor_screen_pos(&self) -> Option<egui::Pos2> {
        self.cursor_screen_pos
    }

    pub(super) fn is_hovering_swipe_divider(&self, response: &egui::Response, div_x: f32) -> bool {
        response.hover_pos().is_some_and(|p| {
            self.is_unobstructed_globe_pos(&response.ctx, p)
                && (p.x - div_x).abs() <= SWIPE_HIT_HALF_PT
        })
    }

    pub(super) fn probe_screen_pos(
        &self,
        camera: &Camera,
        rect: egui::Rect,
        pos: egui::Pos2,
    ) -> Option<(f64, f64)> {
        let width_pt = f64::from(rect.width()).max(1.0);
        let height_pt = f64::from(rect.height()).max(1.0);
        let nx = f64::from(pos.x - rect.left()) / width_pt;
        let ny = f64::from(pos.y - rect.top()) / height_pt;
        camera.probe(nx, ny, self.last_viewport_aspect)
    }

    /// Probe the current pointer against the previous frame's viewport rect
    /// before laying out the bottom status bar so hover readouts stay in sync
    /// without scheduling a duplicate repaint on every mouse move.
    pub(super) fn update_cursor_probe(&mut self, ctx: &egui::Context, camera: &Camera) {
        if let Some(rect) = self.last_viewport_rect.filter(|r| r.is_positive()) {
            let hover_pos = ctx.input(|i| i.pointer.hover_pos());
            let mut valid_pos = None;
            self.cursor_geo = hover_pos.and_then(|pos| {
                let over_globe = rect.contains(pos) && self.is_unobstructed_globe_pos(ctx, pos);
                if over_globe {
                    valid_pos = Some(pos);
                }
                over_globe
                    .then(|| self.probe_screen_pos(camera, rect, pos))
                    .flatten()
            });
            self.cursor_screen_pos = valid_pos;
        } else {
            self.cursor_geo = None;
            self.cursor_screen_pos = None;
        }
    }

    /// Apply keyboard navigation (`WASD`/Arrow pan, `+`/`=`/`-` zoom, `Q`/`E`
    /// heading rotation, `N` reset North) when no text field holds focus.
    /// Returns `true` if any continuous navigation key is held so the app can
    /// schedule another frame.
    pub(super) fn handle_keyboard_navigation(
        &mut self,
        ctx: &egui::Context,
        camera: &mut Camera,
        dt_s: f64,
    ) -> bool {
        if ctx.egui_wants_keyboard_input() {
            return false;
        }
        let mut active = false;
        let mut cancel_zoom = false;
        ctx.input(|i| {
            let any_modified_key_event = i.events.iter().any(|ev| {
                matches!(
                    ev,
                    egui::Event::Key {
                        pressed: true,
                        modifiers,
                        ..
                    } if modifiers.ctrl || modifiers.command || modifiers.alt
                )
            });
            if i.modifiers.ctrl || i.modifiers.command || i.modifiers.alt || any_modified_key_event
            {
                return;
            }
            if i.key_pressed(egui::Key::N) && i.modifiers.is_none() {
                camera.reset_north();
                cancel_zoom = true;
            }

            let mut pan_x = 0.0_f64;
            let mut pan_y = 0.0_f64;
            if i.key_down(egui::Key::ArrowLeft) || i.key_down(egui::Key::A) {
                pan_x += 1.0;
            }
            if i.key_down(egui::Key::ArrowRight) || i.key_down(egui::Key::D) {
                pan_x -= 1.0;
            }
            if i.key_down(egui::Key::ArrowUp) || i.key_down(egui::Key::W) {
                pan_y += 1.0;
            }
            if i.key_down(egui::Key::ArrowDown) || i.key_down(egui::Key::S) {
                pan_y -= 1.0;
            }
            if pan_x != 0.0 || pan_y != 0.0 {
                let norm = pan_x.hypot(pan_y);
                let step = KEY_PAN_FRAC_PER_S * dt_s;
                camera.orbit((pan_x / norm) * step, (pan_y / norm) * step);
                active = true;
                cancel_zoom = true;
            }

            let mut zoom_dir = 0.0_f64;
            if i.key_down(egui::Key::Plus) || i.key_down(egui::Key::Equals) {
                zoom_dir += 1.0;
            }
            if i.key_down(egui::Key::Minus) {
                zoom_dir -= 1.0;
            }
            if zoom_dir != 0.0 {
                camera.zoom_at(zoom_dir * KEY_ZOOM_STEPS_PER_S * dt_s, 0.0, 0.0);
                active = true;
                cancel_zoom = true;
            }

            let mut rot_dir = 0.0_f64;
            if i.key_down(egui::Key::Q) {
                rot_dir -= 1.0;
            }
            if i.key_down(egui::Key::E) {
                rot_dir += 1.0;
            }
            if rot_dir != 0.0 {
                camera.rotate_heading(rot_dir * KEY_ROTATE_RAD_PER_S * dt_s);
                active = true;
                cancel_zoom = true;
            }
        });
        if cancel_zoom {
            self.cancel_smooth_zoom();
        }
        active
    }

    /// Cancel any in-progress AOI box drag anchor.
    pub(super) fn cancel_aoi_drag(&mut self) {
        self.aoi_drag_start = None;
    }

    /// Compute `[west, south, east, north]` covering the current visible globe
    /// viewport by probing a 9×9 screen grid, tracing off-globe rays back to
    /// the visible horizon limb, and handling visible poles cleanly.
    pub(super) fn viewport_bbox(&self, camera: &Camera) -> Option<[f64; 4]> {
        compute_viewport_bbox(camera, self.last_viewport_aspect)
    }

    fn handle_swipe_drag(
        &mut self,
        input: ViewportInputCtx<'_>,
        shift_held: bool,
    ) -> Option<ViewportEvent> {
        let Some(div_x) = input
            .swipe_divider_x
            .filter(|_| input.tool_mode == ViewportToolMode::Swipe)
        else {
            self.swipe_dragging = false;
            return None;
        };

        let width_pt = input.rect.width().max(1.0);
        if !self.swipe_dragging
            && !shift_held
            && input.response.drag_started_by(egui::PointerButton::Primary)
            && let Some(pos) = input
                .ctx
                .input(|i| i.pointer.press_origin())
                .or_else(|| input.response.interact_pointer_pos())
            && self.is_unobstructed_globe_pos(input.ctx, pos)
            && (pos.x - div_x).abs() <= SWIPE_HIT_HALF_PT
        {
            self.swipe_dragging = true;
        }
        if !self.swipe_dragging {
            return None;
        }

        input
            .ctx
            .set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        if input.response.dragged_by(egui::PointerButton::Primary)
            && let Some(pos) = input.response.interact_pointer_pos()
        {
            let split_t = ((pos.x - input.rect.left()) / width_pt).clamp(0.0, 1.0);
            Some(ViewportEvent::SwipeSplitT {
                split_t,
                finished: false,
            })
        } else if input.response.drag_stopped_by(egui::PointerButton::Primary)
            || !input.ctx.input(|i| i.pointer.primary_down())
        {
            self.swipe_dragging = false;
            let split_t = input.response.interact_pointer_pos().map_or(
                ((div_x - input.rect.left()) / width_pt).clamp(0.0, 1.0),
                |pos| ((pos.x - input.rect.left()) / width_pt).clamp(0.0, 1.0),
            );
            Some(ViewportEvent::SwipeSplitT {
                split_t,
                finished: true,
            })
        } else {
            None
        }
    }

    fn handle_aoi_drag(
        &mut self,
        camera: &Camera,
        input: ViewportInputCtx<'_>,
        shift_held: bool,
    ) -> Option<ViewportEvent> {
        if input.tool_mode != ViewportToolMode::DrawAoiBox || shift_held {
            return self
                .aoi_drag_start
                .take()
                .map(|_| ViewportEvent::AoiBoxCancelled);
        }

        if input.response.hovered() || self.aoi_drag_start.is_some() {
            input.ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        if input.response.drag_started_by(egui::PointerButton::Primary)
            && let Some(pos) = input
                .ctx
                .input(|i| i.pointer.press_origin())
                .or_else(|| input.response.interact_pointer_pos())
            && self.is_unobstructed_globe_pos(input.ctx, pos)
        {
            self.aoi_drag_start = self.probe_screen_pos(camera, input.rect, pos);
        }
        let start = self.aoi_drag_start?;
        if input.response.dragged_by(egui::PointerButton::Primary)
            && let Some(pos) = input.response.interact_pointer_pos()
            && let Some(cur) = self.probe_screen_pos(camera, input.rect, pos)
        {
            aoi_drag_bbox(start, cur).map(|bbox| ViewportEvent::AoiBox {
                bbox,
                finished: false,
            })
        } else if input.response.drag_stopped_by(egui::PointerButton::Primary)
            || !input.ctx.input(|i| i.pointer.primary_down())
        {
            self.aoi_drag_start = None;
            let final_bbox = input
                .response
                .interact_pointer_pos()
                .and_then(|pos| self.probe_screen_pos(camera, input.rect, pos))
                .and_then(|end| aoi_drag_bbox(start, end));
            Some(match final_bbox {
                Some(bbox) => ViewportEvent::AoiBox {
                    bbox,
                    finished: true,
                },
                None => ViewportEvent::AoiBoxCancelled,
            })
        } else {
            None
        }
    }

    fn handle_edit_vertex_drag(
        &mut self,
        camera: &Camera,
        input: ViewportInputCtx<'_>,
        shift_held: bool,
    ) -> Option<ViewportEvent> {
        if input.tool_mode != ViewportToolMode::EditVector {
            return self
                .edit_handle_dragging
                .take()
                .map(|_| ViewportEvent::EditVertexDragCancelled);
        }

        let mut just_started = false;
        if self.edit_handle_dragging.is_none()
            && !shift_held
            && input.response.drag_started_by(egui::PointerButton::Primary)
            && let Some(origin) = input
                .ctx
                .input(|i| i.pointer.press_origin())
                .or_else(|| input.response.interact_pointer_pos())
            && self.is_unobstructed_globe_pos(input.ctx, origin)
            && let Some(EditHandleKind::Vertex { vertex_index }) =
                VectorEditSession::hit_test_handle(
                    input.edit_handles,
                    [origin.x, origin.y],
                    EDIT_HANDLE_HIT_RADIUS_PT,
                )
        {
            self.edit_handle_dragging = Some(vertex_index);
            just_started = true;
        }

        let vertex_index = self.edit_handle_dragging?;
        input.ctx.set_cursor_icon(egui::CursorIcon::Grabbing);

        if input.response.dragged_by(egui::PointerButton::Primary)
            && let Some(pos) = input.response.interact_pointer_pos()
            && let Some((lat, lon)) = self.probe_screen_pos(camera, input.rect, pos)
        {
            Some(ViewportEvent::EditVertexDrag {
                vertex_index,
                point: GeoPoint::new(lat, lon),
                started: just_started,
                finished: false,
            })
        } else if input.response.drag_stopped_by(egui::PointerButton::Primary)
            || !input.ctx.input(|i| i.pointer.primary_down())
        {
            self.edit_handle_dragging = None;
            let final_pt = input
                .response
                .interact_pointer_pos()
                .and_then(|pos| self.probe_screen_pos(camera, input.rect, pos))
                .map(|(lat, lon)| GeoPoint::new(lat, lon));
            Some(match final_pt {
                Some(point) => ViewportEvent::EditVertexDrag {
                    vertex_index,
                    point,
                    started: just_started,
                    finished: true,
                },
                None => ViewportEvent::EditVertexDragCancelled,
            })
        } else {
            None
        }
    }

    fn handle_camera_gestures(
        &mut self,
        camera: &mut Camera,
        input: ViewportInputCtx<'_>,
        height_pt: f64,
        rotating: bool,
    ) {
        let press_origin = input.ctx.input(|i| i.pointer.press_origin());
        let primary_down = input.ctx.input(|i| i.pointer.primary_down());
        if input.tool_mode != ViewportToolMode::EditVector || !primary_down {
            self.edit_orbit_dragging = false;
        }
        let drag_origin = press_origin.or_else(|| input.response.interact_pointer_pos());
        let drag_origin_unobstructed =
            drag_origin.is_some_and(|pos| self.is_unobstructed_globe_pos(input.ctx, pos));

        if rotating {
            if !drag_origin_unobstructed {
                return;
            }
            input
                .ctx
                .set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            let delta = input.response.drag_delta();
            if delta.x != 0.0 {
                self.cancel_smooth_zoom();
                camera.rotate_heading(f64::from(delta.x) * ROTATE_RAD_PER_PT);
            }
        } else if input.tool_mode != ViewportToolMode::DrawAoiBox
            && !self.swipe_dragging
            && self.edit_handle_dragging.is_none()
        {
            if input.response.dragged_by(egui::PointerButton::Primary) {
                if !drag_origin_unobstructed {
                    return;
                }
                if input.tool_mode == ViewportToolMode::EditVector && !self.edit_orbit_dragging {
                    let cur_pos = input
                        .response
                        .interact_pointer_pos()
                        .or_else(|| input.ctx.input(|i| i.pointer.latest_pos()));
                    let moved = press_origin
                        .zip(cur_pos)
                        .map_or(0.0, |(origin, cur)| origin.distance(cur));
                    if moved < EDIT_ORBIT_DRAG_DEADZONE_PT {
                        return;
                    }
                    self.edit_orbit_dragging = true;
                }
                input.ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                let delta = input.response.drag_delta();
                if delta != egui::Vec2::ZERO {
                    self.cancel_smooth_zoom();
                    camera.orbit(
                        f64::from(delta.x) / height_pt,
                        f64::from(delta.y) / height_pt,
                    );
                }
            } else if input.response.hovered()
                && let Some(hover_pos) = input.response.hover_pos()
                && self.is_unobstructed_globe_pos(input.ctx, hover_pos)
            {
                let over_swipe_handle = input.tool_mode == ViewportToolMode::Swipe
                    && input
                        .swipe_divider_x
                        .is_some_and(|div_x| self.is_hovering_swipe_divider(input.response, div_x));
                let over_edit_handle = input.tool_mode == ViewportToolMode::EditVector
                    && (VectorEditSession::hit_test_handle(
                        input.edit_handles,
                        [hover_pos.x, hover_pos.y],
                        EDIT_HANDLE_HIT_RADIUS_PT,
                    )
                    .is_some()
                        || VectorEditSession::hit_test_snap_close(
                            input.edit_handles,
                            [hover_pos.x, hover_pos.y],
                            EDIT_SNAP_CLOSE_RADIUS_PT,
                        ));
                input.ctx.set_cursor_icon(if over_swipe_handle {
                    egui::CursorIcon::ResizeHorizontal
                } else if over_edit_handle {
                    egui::CursorIcon::PointingHand
                } else if input.tool_mode == ViewportToolMode::Measure || input.edit_draw_crosshair
                {
                    egui::CursorIcon::Crosshair
                } else {
                    egui::CursorIcon::Grab
                });
            }
        }
    }

    fn handle_scroll_zoom(
        &mut self,
        camera: &mut Camera,
        input: ViewportInputCtx<'_>,
        height_pt: f64,
    ) {
        if !input.response.hovered() {
            return;
        }
        let Some(pos) = input
            .response
            .hover_pos()
            .or_else(|| input.ctx.input(|i| i.pointer.hover_pos()))
        else {
            return;
        };
        if !self.is_unobstructed_globe_pos(input.ctx, pos) {
            return;
        }
        let (scroll_y, zoom_delta, dt_s) = input.ctx.input(|i| {
            (
                i.smooth_scroll_delta.y,
                i.zoom_delta(),
                f64::from(i.stable_dt),
            )
        });
        let steps = zoom_steps_from_input(scroll_y, zoom_delta);
        if steps.abs() > 0.0 {
            let hold_x = f64::from(pos.x - input.rect.center().x) / height_pt;
            let hold_y = f64::from(pos.y - input.rect.center().y) / height_pt;
            self.enqueue_smooth_zoom(camera, steps, hold_x, hold_y, dt_s);
        }
    }

    /// Apply primary-button orbit dragging, split-screen swipe curtain dragging,
    /// secondary / `Shift+Primary` manual heading rotation, scroll/pinch
    /// cursor-anchored zoom, and optional measurement click or AOI box drag
    /// capture to `camera`.
    pub(crate) fn handle_viewport_input(
        &mut self,
        camera: &mut Camera,
        input: ViewportInputCtx<'_>,
    ) -> Option<ViewportEvent> {
        let shift_held = input.ctx.input(|i| {
            i.modifiers.shift
                || i.events.iter().any(|ev| {
                    matches!(
                        ev,
                        egui::Event::PointerButton { modifiers, .. } if modifiers.shift
                    )
                })
        });
        let height_pt = f64::from(input.rect.height()).max(1.0);

        // Split-screen swipe curtain drag capture (within ±SWIPE_HIT_HALF_PT of
        // divider). An already-started drag continues until release even if
        // `Shift` is pressed mid-drag so session persistence is never skipped.
        let swipe_ev = self.handle_swipe_drag(input, shift_held);

        // Handle-scoped vertex drag capture in `EditVector` mode: only drags
        // initiated on an active vertex handle capture pointer drag; off-handle
        // drags fall through cleanly to globe orbit.
        let edit_drag_ev = self.handle_edit_vertex_drag(camera, input, shift_held);

        let rotating = input.response.dragged_by(egui::PointerButton::Secondary)
            || (!self.swipe_dragging
                && self.edit_handle_dragging.is_none()
                && shift_held
                && input.response.dragged_by(egui::PointerButton::Primary));

        let aoi_ev = self.handle_aoi_drag(camera, input, shift_held);
        let captured_event = edit_drag_ev.or(aoi_ev).or(swipe_ev);

        self.handle_camera_gestures(camera, input, height_pt, rotating);
        self.handle_scroll_zoom(camera, input, height_pt);

        if input.tool_mode != ViewportToolMode::EditVector {
            self.last_edit_click = None;
        }

        if captured_event.is_some() {
            return captured_event;
        }

        let now_s = input.ctx.input(|i| i.time);

        // Double-click finishes an in-progress polygon or line draft cleanly.
        // If Click 1 already added a vertex at this location (within 8 pt),
        // finish without duplicating it; if the double-click arrived on a
        // brand-new vertex not yet added by Click 1 (e.g., batched input),
        // carry that final vertex so it is appended before committing.
        if input.tool_mode == ViewportToolMode::EditVector
            && !shift_held
            && let Some(pos) = input
                .response
                .interact_pointer_pos()
                .or_else(|| input.ctx.input(|i| i.pointer.latest_pos()))
            && input.rect.contains(pos)
            && self.is_unobstructed_globe_pos(input.ctx, pos)
        {
            let same_frame_double_click = input.edit_draw_crosshair
                && input.ctx.input(|i| {
                    let mut first_release: Option<egui::Pos2> = None;
                    for ev in &i.events {
                        if let egui::Event::PointerButton {
                            pos: ev_pos,
                            button: egui::PointerButton::Primary,
                            pressed: false,
                            ..
                        } = *ev
                        {
                            if let Some(prev) = first_release {
                                if prev.distance(ev_pos) <= EDIT_DOUBLE_CLICK_RADIUS_PT {
                                    return true;
                                }
                            } else {
                                first_release = Some(ev_pos);
                            }
                        }
                    }
                    false
                });
            let is_egui_double = input
                .response
                .double_clicked_by(egui::PointerButton::Primary)
                || (input.edit_draw_crosshair
                    && input.ctx.input(|i| {
                        i.pointer
                            .button_double_clicked(egui::PointerButton::Primary)
                    }))
                || same_frame_double_click;
            let is_rapid_repeat = input.edit_draw_crosshair
                && input.response.clicked_by(egui::PointerButton::Primary)
                && self.last_edit_click.is_some_and(|(prev_pos, prev_t)| {
                    let dt = now_s - prev_t;
                    dt > 0.0
                        && dt <= EDIT_DOUBLE_CLICK_MAX_SECS
                        && prev_pos.distance(pos) <= EDIT_DOUBLE_CLICK_RADIUS_PT
                });
            if is_egui_double || is_rapid_repeat {
                let already_added_here = self.last_edit_click.is_some_and(|(prev_pos, prev_t)| {
                    let dt = now_s - prev_t;
                    (0.0..=EDIT_DOUBLE_CLICK_MAX_SECS + 0.05).contains(&dt)
                        && prev_pos.distance(pos) <= EDIT_DOUBLE_CLICK_RADIUS_PT
                });
                self.last_edit_click = None;
                let final_point = if already_added_here {
                    None
                } else {
                    self.probe_screen_pos(camera, input.rect, pos)
                        .map(|(lat, lon)| GeoPoint::new(lat, lon))
                };
                return Some(ViewportEvent::EditVectorFinishDraft { final_point });
            }
        }

        // Double-click in `Navigate` mode smoothly zooms in 2× (or out 2× with
        // `Shift+double-click`) anchored at the clicked globe point.
        if input.tool_mode == ViewportToolMode::Navigate
            && !input.edit_draw_crosshair
            && !self.swipe_dragging
            && input
                .response
                .double_clicked_by(egui::PointerButton::Primary)
            && let Some(pos) = input
                .response
                .interact_pointer_pos()
                .or_else(|| input.ctx.input(|i| i.pointer.latest_pos()))
            && input.rect.contains(pos)
            && self.is_unobstructed_globe_pos(input.ctx, pos)
        {
            let hold_x = f64::from(pos.x - input.rect.center().x) / height_pt;
            let hold_y = f64::from(pos.y - input.rect.center().y) / height_pt;
            self.trigger_smooth_zoom_2x(camera, !shift_held, hold_x, hold_y);
            return Some(ViewportEvent::DoubleClickZoom);
        }

        let alt_held = input.ctx.input(|i| {
            i.modifiers.alt
                || i.events.iter().any(|ev| {
                    matches!(
                        ev,
                        egui::Event::PointerButton { modifiers, .. } if modifiers.alt
                    )
                })
        });
        if input.response.clicked_by(egui::PointerButton::Primary)
            && !shift_held
            && let Some(pos) = input.response.interact_pointer_pos()
            && self.is_unobstructed_globe_pos(input.ctx, pos)
            && let Some((lat, lon)) = self.probe_screen_pos(camera, input.rect, pos)
        {
            match input.tool_mode {
                ViewportToolMode::Measure => {
                    return Some(ViewportEvent::MeasurePoint(GeoPoint::new(lat, lon)));
                }
                ViewportToolMode::EditVector => {
                    if VectorEditSession::hit_test_snap_close(
                        input.edit_handles,
                        [pos.x, pos.y],
                        EDIT_SNAP_CLOSE_RADIUS_PT,
                    ) {
                        self.last_edit_click = None;
                        return Some(ViewportEvent::EditVectorFinishDraft { final_point: None });
                    }
                    self.last_edit_click = Some((pos, now_s));
                    return Some(ViewportEvent::EditVectorClick {
                        point: GeoPoint::new(lat, lon),
                        screen_pos: pos,
                    });
                }
                ViewportToolMode::Navigate => {
                    return Some(ViewportEvent::MapClick {
                        point: GeoPoint::new(lat, lon),
                        screen_pos: pos,
                        explicit_inspect: alt_held,
                    });
                }
                ViewportToolMode::Swipe => {
                    let over_divider = input
                        .swipe_divider_x
                        .is_some_and(|div_x| (pos.x - div_x).abs() <= SWIPE_HIT_HALF_PT);
                    if !over_divider {
                        return Some(ViewportEvent::MapClick {
                            point: GeoPoint::new(lat, lon),
                            screen_pos: pos,
                            explicit_inspect: alt_held,
                        });
                    }
                }
                ViewportToolMode::DrawAoiBox => {}
            }
        }
        None
    }
}

#[cfg(test)]
#[path = "viewport_input_tests.rs"]
mod tests;
