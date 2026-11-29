//! Thin `eframe::App` shell coordinating globe input, GIS HUD layout,
//! collapsible `Layers` / `Cloud / STAC` workbench, split-screen swipe,
//! cartographic PNG export, `session.json` & `.veldmap.json` project
//! persistence, native file dialogs, geodesic measurement, AOI drawing, CRS
//! overrides, and [`SceneState`] frame updates.

mod actions;
mod dialog_events;
mod dialogs;
mod fonts;
mod io_events;
mod layout;
mod png_export;
mod restore_requests;
mod restore_tracker;
mod session_sync;
mod swipe;
mod tools;
mod viewport_bridge;
mod viewport_geo;
mod viewport_input;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use thiserror::Error;
use veldmap_core::geo::{Camera, FootprintBounds};
use veldmap_core::sync::Wakeup;
use veldmap_storage::detect_memory_budget;

use crate::export::{GeoTiffExportBounds, GeoTiffExportPreview};
use crate::gpu_tiles::UploadChannelClosed;
use crate::layers::LayerId;
use crate::scene::{SceneRepaintHint, SceneState};
use crate::stac::AuthTrust;
use crate::storage::AppStorage;
use crate::storage::project::is_project_path;
use crate::storage::session::{
    SavedCameraPose, SavedLayerEntry, SavedSwipeState, SavedVectorEntry,
};
use crate::storage::settings::AppSettings;
use crate::ui::analytics::AnalyticsPanelState;
use crate::ui::crs_picker::CrsPickerState;
use crate::ui::export_geotiff::ExportGeoTiffModalState;
use crate::ui::hud;
use crate::ui::layers::LayersPanelState;
use crate::ui::measure::MeasureUiState;
use crate::ui::settings::SettingsWindowState;
use crate::ui::stac::StacUiState;
use crate::ui::status_bar::{self, StatusBarInputs};
use crate::ui::toolbar::ToolbarState;
use crate::ui::workbench::WorkbenchTab;

use dialogs::DialogHost;
use fonts::build_font_definitions;
use png_export::PngExportController;
use restore_tracker::SessionRestoreTracker;
use swipe::SwipeState;
use viewport_bridge::{GpuFaultState, clamped_ppp, install_wgpu_resources, viewport_pixels};
use viewport_input::ViewportInteraction;

const STATUS_NOTICE_DURATION: Duration = Duration::from_secs(4);
const PNG_GPU_POLL_INTERVAL: Duration = Duration::from_millis(8);

/// Saved workspace snapshot deferred while a startup CLI `.veldmap.json`
/// project load is in flight, restored automatically if that project fails to
/// load.
struct DeferredStartupSession {
    open_layers: Vec<SavedLayerEntry>,
    open_vectors: Vec<SavedVectorEntry>,
    swipe: Option<SavedSwipeState>,
}

/// Auto-expiring status-bar toast notification.
#[derive(Default)]
struct StatusNotice {
    entry: Option<(String, Instant)>,
}

impl StatusNotice {
    fn set(&mut self, msg: String) {
        self.entry = Some((msg, Instant::now()));
    }

    fn active(&mut self) -> Option<&str> {
        if let Some((_, ts)) = &self.entry
            && ts.elapsed() >= STATUS_NOTICE_DURATION
        {
            self.entry = None;
        }
        self.entry.as_ref().map(|(s, _)| s.as_str())
    }

    fn remaining_duration(&self) -> Option<Duration> {
        self.entry
            .as_ref()
            .map(|(_, ts)| STATUS_NOTICE_DURATION.saturating_sub(ts.elapsed()))
    }
}

#[derive(Debug, Error)]
pub enum AppError {
    #[error("eframe did not provide a wgpu render state")]
    MissingWgpu,
    #[error("tile upload completion channel was closed during initialization")]
    UploadChannelClosed,
}

impl From<UploadChannelClosed> for AppError {
    fn from(_: UploadChannelClosed) -> Self {
        Self::UploadChannelClosed
    }
}

/// Transient UI state for all floating windows, panels, and toolbar inputs.
struct UiPanels {
    settings: SettingsWindowState,
    layers: LayersPanelState,
    stac: StacUiState,
    workbench_open: bool,
    workbench_tab: WorkbenchTab,
    draw_aoi_active: bool,
    crs_picker: CrsPickerState,
    measure: MeasureUiState,
    toolbar: ToolbarState,
    analytics: AnalyticsPanelState,
    export_geotiff: ExportGeoTiffModalState,
}

impl UiPanels {
    fn new(settings: &AppSettings) -> Self {
        Self {
            settings: SettingsWindowState::new(settings),
            layers: LayersPanelState::default(),
            stac: StacUiState::default(),
            workbench_open: false,
            workbench_tab: WorkbenchTab::Layers,
            draw_aoi_active: false,
            crs_picker: CrsPickerState::default(),
            measure: MeasureUiState::default(),
            toolbar: ToolbarState::default(),
            analytics: AnalyticsPanelState::default(),
            export_geotiff: ExportGeoTiffModalState::default(),
        }
    }
}

/// Memoization key for the Export GeoTIFF pre-flight preview so opening the
/// modal never projects AOI polygons or probes the viewport on every 60 FPS frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GeoTiffPreviewKey {
    scene_generation: u64,
    layer_id: LayerId,
    bounds: GeoTiffExportBounds,
    viewport_bbox_bits: Option<[u64; 4]>,
}

pub struct VeldmapApp {
    adapter_label: String,
    device: wgpu::Device,
    queue: wgpu::Queue,
    gpu_faults: Arc<GpuFaultState>,
    camera: Camera,
    scene: SceneState,
    storage: AppStorage,
    dialogs: DialogHost,
    panels: UiPanels,
    viewport: ViewportInteraction,
    restore_tracker: SessionRestoreTracker,
    deferred_startup_session: Option<DeferredStartupSession>,
    swipe: SwipeState,
    png_export: PngExportController,
    geotiff_preview_cache: Option<(GeoTiffPreviewKey, Result<GeoTiffExportPreview, String>)>,
    context_menu_geo: Option<(f64, f64)>,
    status_notice: StatusNotice,
}

impl Drop for VeldmapApp {
    fn drop(&mut self) {
        // Persist final camera pose & open layer/vector list before closing the
        // serialized disk worker so `session.json` drains durably before exit.
        self.persist_session_snapshot(true, &[]);

        // Deterministic 3-phase shutdown (canonical sequence in `docs/README.md`):
        // Phase 1: cancel/close channels (`dialogs`, `scene` incl. `veldmap-geotiff-export`, `storage`).
        // Phase 2: close `PendingUploads` and join `veldmap-png-export`.
        // Phase 3: join all scene workers (strictly before `NetContext::shutdown()`) -> join `DiskCacheWorker`.
        self.dialogs.begin_shutdown();
        self.scene.begin_shutdown();
        self.storage.begin_shutdown();
        self.scene.close_uploads();
        self.png_export.join_background_encode();
        self.scene.finish_shutdown();
        self.storage.finish_shutdown();
    }
}

impl VeldmapApp {
    pub fn new_with_startup_files(
        cc: &eframe::CreationContext<'_>,
        startup_files: Vec<PathBuf>,
    ) -> Result<Self, AppError> {
        // Install permissively licensed DejaVu Sans / Mono non-Latin fallback
        // fonts for Cyrillic, international file paths, and GIS symbols.
        cc.egui_ctx.set_fonts(build_font_definitions());

        let render_state = cc.wgpu_render_state.as_ref().ok_or(AppError::MissingWgpu)?;
        let info = render_state.adapter.get_info();
        let adapter_label = format!("{} ({:?})", info.name, info.backend);
        tracing::info!(
            adapter = %info.name,
            backend = ?info.backend,
            device_type = ?info.device_type,
            target_format = ?render_state.target_format,
            "Initialized wgpu render state"
        );

        let egui_ctx = cc.egui_ctx.clone();
        let wakeup: Wakeup = Arc::new(move || {
            egui_ctx.request_repaint();
        });

        let gpu_faults = Arc::new(GpuFaultState::default());
        install_wgpu_resources(render_state, &gpu_faults, &wakeup);

        let device = render_state.device.clone();
        let queue = render_state.queue.clone();

        let budget = detect_memory_budget();
        let storage = AppStorage::open(Arc::clone(&wakeup), None);
        let dialogs = DialogHost::new(Arc::clone(&wakeup));
        let png_export = PngExportController::new(Arc::clone(&wakeup));
        let settings = storage.settings();
        let scene = SceneState::new(
            settings.basemap_config(),
            settings.gpu_tile_cache_override_bytes(),
            storage.disk_cache(),
            wakeup,
            &budget,
        )?;
        let panels = UiPanels::new(settings);

        let restored_session = storage.session().clone();
        let camera = restored_session
            .last_camera
            .map_or_else(Camera::default, SavedCameraPose::to_camera);

        let mut app = Self {
            adapter_label,
            device,
            queue,
            gpu_faults,
            camera,
            scene,
            storage,
            dialogs,
            panels,
            viewport: ViewportInteraction::default(),
            restore_tracker: SessionRestoreTracker::default(),
            deferred_startup_session: None,
            swipe: SwipeState::default(),
            png_export,
            geotiff_preview_cache: None,
            context_menu_geo: None,
            status_notice: StatusNotice::default(),
        };

        if startup_files.iter().any(|p| is_project_path(p)) {
            app.deferred_startup_session = Some(DeferredStartupSession {
                open_layers: restored_session.open_layers,
                open_vectors: restored_session.open_vectors,
                swipe: restored_session.swipe,
            });
        } else {
            app.queue_restored_session(
                restored_session.open_layers,
                restored_session.open_vectors,
                restored_session.swipe,
                AuthTrust::LocalSession,
            );
        }
        app.open_user_paths(startup_files, None);

        Ok(app)
    }

    pub(super) fn set_status_notice(&mut self, msg: String) {
        self.status_notice.set(msg);
    }

    pub(super) fn report_layer_error(&mut self, err: String) {
        self.panels.layers.push_error(err);
        self.open_workbench_tab(WorkbenchTab::Layers);
    }

    pub(super) fn sync_scene_settings(&mut self) -> bool {
        let settings = self.storage.settings();
        self.scene.sync_settings(
            settings.basemap_config(),
            settings.gpu_tile_cache_override_bytes(),
        )
    }

    pub(super) fn default_export_caption(&self) -> String {
        if let Some(name) = self.scene.overlays().topmost_visible_layer_name() {
            return name;
        }
        let settings = self.storage.settings();
        if !settings.gibs_date.trim().is_empty() {
            return format!("VeldMap · {}", settings.gibs_date.trim());
        }
        "VeldMap".to_owned()
    }

    pub(super) fn focus_footprint(&mut self, bounds: FootprintBounds) {
        self.camera
            .focus(bounds.lat, bounds.lon, bounds.radius_deg.max(0.000_2));
    }

    pub(super) fn copy_coord_to_clipboard(
        &mut self,
        ctx: &egui::Context,
        label: &str,
        text: String,
    ) {
        ctx.copy_text(text.clone());
        self.set_status_notice(format!("Copied {label}: {text}"));
    }

    fn schedule_next_repaint(
        &self,
        ctx: &egui::Context,
        camera_before: Camera,
        rect_before: Option<egui::Rect>,
        needs_repaint: bool,
        scene_hint: SceneRepaintHint,
    ) {
        if self.camera.is_flying()
            || self.camera != camera_before
            || self.viewport.viewport_rect() != rect_before
            || needs_repaint
            || matches!(scene_hint, SceneRepaintHint::Immediate)
        {
            ctx.request_repaint();
            return;
        }
        let mut min_delay: Option<Duration> = match scene_hint {
            SceneRepaintHint::After(delay) => Some(delay),
            SceneRepaintHint::None | SceneRepaintHint::Immediate => None,
        };
        if self.png_export.needs_gpu_poll() {
            min_delay =
                Some(min_delay.map_or(PNG_GPU_POLL_INTERVAL, |d| d.min(PNG_GPU_POLL_INTERVAL)));
        }
        if let Some(remaining) = self.status_notice.remaining_duration() {
            min_delay = Some(min_delay.map_or(remaining, |d| d.min(remaining)));
        }
        if let Some(delay) = min_delay {
            ctx.request_repaint_after(delay);
        }
    }
}

impl eframe::App for VeldmapApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Drain native file dialogs, PNG readback/encode completions & scene I/O events BEFORE `begin_frame`.
        let mut needs_repaint = self.drain_file_dialog_events(&ctx);
        if let Some(done) = self.png_export.poll(&self.device) {
            match done.result {
                Ok(()) => self.set_status_notice(format!(
                    "Saved PNG {}",
                    crate::display_name_from_path(&done.path)
                )),
                Err(err) => self.set_status_notice(format!("PNG export failed: {err}")),
            }
            needs_repaint = true;
        }
        needs_repaint |= self.drain_scene_io_events();
        self.scene.begin_frame(&self.device, &self.queue);

        if self.storage.poll_clear_completed() {
            self.scene.retry_live_and_reconcile();
            needs_repaint = true;
        }

        needs_repaint |= self.handle_global_input_and_drops(&ctx);
        needs_repaint |= self.show_toolbar(ui, frame);
        needs_repaint |= self.show_system_fault_banner(ui);
        needs_repaint |= self.show_floating_windows(&ctx, frame);

        self.viewport.update_cursor_probe(&ctx, &self.camera);
        let cursor_geo = self.viewport.cursor_geo();
        let swipe_excluded_layer = if self.swipe.is_active()
            && let Some(cursor_pos) = self.viewport.cursor_screen_pos()
            && let Some(rect) = self.viewport.viewport_rect()
        {
            let vp = viewport_pixels(&ctx, rect);
            let ppp = clamped_ppp(&ctx);
            let cursor_x_px = cursor_pos.x * ppp - vp.left_px as f32;
            self.swipe
                .excluded_layer_for_cursor(cursor_x_px, vp.width_px)
        } else {
            None
        };
        let cursor_readout = self
            .scene
            .update_cursor_readout(cursor_geo, swipe_excluded_layer);
        let topmost_source_px = self.scene.overlays().topmost_visible_source_pixel_size_m();
        let camera_before = self.camera;
        let rect_before = self.viewport.viewport_rect();
        let status_notice = self.status_notice.active().map(str::to_owned);

        status_bar::show_status_bar(
            ui,
            StatusBarInputs {
                cursor_geo,
                cursor_readout: cursor_readout.as_ref(),
                topmost_source_px,
                camera: &self.camera,
                viewport_height_px: self.viewport.viewport_height_px(),
                status_notice: status_notice.as_deref(),
            },
        );

        needs_repaint |= self.show_workbench_if_open(&ctx, ui, frame);
        needs_repaint |= self.show_analytics_if_open(ui, frame);

        let (viewport_rect, viewport_repaint) = self.show_globe_viewport(&ctx, ui, frame);
        needs_repaint |= viewport_repaint;
        let scene_hint = self.scene.end_frame();

        // Floating North compass in its own Background-ordered Area (above the
        // globe, beneath floating windows; no pointer bleed).
        if let Some(rect) = viewport_rect {
            let (clicked, compass_rect) =
                hud::show_north_compass(&ctx, rect, self.camera.heading_deg());
            self.viewport.set_compass_rect(compass_rect);
            if clicked {
                self.camera.reset_north();
            }
        }

        self.schedule_next_repaint(&ctx, camera_before, rect_before, needs_repaint, scene_hint);
    }
}
