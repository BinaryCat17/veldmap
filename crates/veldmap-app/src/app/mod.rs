//! Thin `eframe::App` shell coordinating full-bleed globe input, floating
//! dark-glass workstation chrome (`Top Bar`, left `Layers` card, right
//! `Inspector` card, right-edge Compass & Tool Rail, top-center Mode Pill,
//! top-left Provenance Pill, contextual bottom `Timeline`, and bottom GIS
//! Status Bar), split-screen swipe, cartographic PNG/GeoTIFF export,
//! `session.json` / `.veldmap.json` persistence, native file dialogs, geodesic
//! measurement, vector/AOI editing, CRS overrides, and [`SceneState`] frame
//! updates.

mod actions;
mod close_guard;
#[cfg(any(debug_assertions, feature = "dev-remote"))]
pub(crate) mod dev_remote;
mod dialog_events;
mod dialogs;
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
#[cfg(test)]
pub(crate) mod viewport_input;
#[cfg(not(test))]
mod viewport_input;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use thiserror::Error;
use veldmap_core::geo::{Camera, FootprintBounds};
use veldmap_core::sync::Wakeup;
use veldmap_storage::detect_memory_budget;

use crate::analytics::AnalyticsViewConfig;
use crate::export::{GeoTiffExportBounds, GeoTiffExportPreview};
use crate::fonts::{build_font_definitions_with_fallback, load_fallback_font_bytes};
use crate::gpu_tiles::UploadChannelClosed;
use crate::layers::LayerId;
use crate::omnibar::OmnibarController;
use crate::scene::{OfflinePolicy, SceneRepaintHint, SceneState};
use crate::stac::AuthTrust;
use crate::storage::AppStorage;
use crate::storage::project::is_project_path;
use crate::storage::session::{SavedCameraPose, WorkspaceSnapshot};
use crate::storage::settings::{AppSettings, AppSettingsDraft, BasemapSelection};
use crate::ui::dialogs::crs_picker::CrsPickerState;
use crate::ui::dialogs::export_geotiff::ExportGeoTiffModalState;
use crate::ui::dialogs::settings::SettingsWindowState;
use crate::ui::inspector::{InspectorState, InspectorTab};
use crate::ui::layers::LayersPanelState;
use crate::ui::shell::{MeasureUiState, PanelAutoCollapseState};
use crate::ui::status_bar::{self, NetworkActivityBreakdown, StatusBarInputs};
use crate::ui::theme;
use crate::ui::timeline::TimelineState;
use crate::ui::tools::band_math_builder::BandMathBuilderState;
use crate::ui::tools::stac::StacUiState;
use crate::ui::tools::vector_editor::VectorEditorUiState;
use crate::ui::top_bar::TopBarState;

use close_guard::{CloseDecision, CloseGuard};
#[cfg(any(debug_assertions, feature = "dev-remote"))]
pub use dev_remote::DevRemoteStartup;
#[cfg(any(debug_assertions, feature = "dev-remote"))]
use dev_remote::{DevRemoteController, RemoteRepaintNeed};
use dialogs::DialogHost;
use png_export::PngExportController;
use restore_tracker::SessionRestoreTracker;
use session_sync::{CAMERA_AUTOSAVE_DEBOUNCE, CameraAutosaveDebouncer};
use swipe::SwipeState;
use tools::ActiveTool;
use viewport_bridge::{GpuFaultState, clamped_ppp, install_wgpu_resources, viewport_pixels};
use viewport_input::ViewportInteraction;

const STATUS_NOTICE_DURATION: Duration = Duration::from_secs(4);
const PNG_GPU_POLL_INTERVAL: Duration = Duration::from_millis(8);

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
    #[cfg(any(debug_assertions, feature = "dev-remote"))]
    #[error("dev-remote bridge failed: {0}")]
    DevRemote(String),
}

impl From<UploadChannelClosed> for AppError {
    fn from(_: UploadChannelClosed) -> Self {
        Self::UploadChannelClosed
    }
}

/// Transient UI state for all floating windows, panels, and toolbar inputs.
struct UiPanels {
    settings: SettingsWindowState,
    layers_open: bool,
    layers: LayersPanelState,
    inspector: InspectorState,
    stac_dialog_open: bool,
    stac: StacUiState,
    band_math_builder: BandMathBuilderState,
    quick_help_open: bool,
    panel_collapse: PanelAutoCollapseState,
    timeline: TimelineState,
    crs_picker: CrsPickerState,
    measure: MeasureUiState,
    vector_editor: VectorEditorUiState,
    top_bar: TopBarState,
    export_geotiff: ExportGeoTiffModalState,
    low_alt_basemap_banner_dismissed: bool,
}

impl UiPanels {
    fn new(settings: &AppSettings) -> Self {
        Self {
            settings: SettingsWindowState::new(settings),
            layers_open: true,
            layers: LayersPanelState::default(),
            inspector: InspectorState::default(),
            stac_dialog_open: false,
            stac: StacUiState::default(),
            band_math_builder: BandMathBuilderState::default(),
            quick_help_open: false,
            panel_collapse: PanelAutoCollapseState::default(),
            timeline: TimelineState::default(),
            crs_picker: CrsPickerState::default(),
            measure: MeasureUiState::default(),
            vector_editor: VectorEditorUiState::default(),
            top_bar: TopBarState::default(),
            export_geotiff: ExportGeoTiffModalState::default(),
            low_alt_basemap_banner_dismissed: false,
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
    omnibar: OmnibarController,
    viewport: ViewportInteraction,
    restore_tracker: SessionRestoreTracker,
    deferred_startup_session: Option<WorkspaceSnapshot>,
    workspace_basemap_override: Option<BasemapSelection>,
    analytics_view: AnalyticsViewConfig,
    last_synced_analytics_gen: u64,
    active_tool: ActiveTool,
    swipe: SwipeState,
    suspended_compare_dates: Option<veldmap_core::clock::SceneEpochComparison>,
    png_export: PngExportController,
    geotiff_preview_cache: Option<(GeoTiffPreviewKey, Result<GeoTiffExportPreview, String>)>,
    context_menu_geo: Option<(f64, f64)>,
    click_inspect_anchor: Option<egui::Pos2>,
    status_notice: StatusNotice,
    omnibar_anchor: Option<(f64, f64)>,
    had_any_layers: bool,
    scene_clock_user_set: bool,
    camera_autosave: CameraAutosaveDebouncer,
    close_guard: CloseGuard,
    fallback_font_bytes: Option<Arc<[u8]>>,
    loaded_fallback_font_path: Option<PathBuf>,
    #[cfg(any(debug_assertions, feature = "dev-remote"))]
    dev_remote: Option<DevRemoteController>,
}

impl Drop for VeldmapApp {
    fn drop(&mut self) {
        // Persist final camera pose & open layer/vector list before closing the
        // serialized disk worker so `session.json` drains durably before exit.
        self.persist_session_snapshot(&[]);

        // Deterministic 3-phase shutdown (canonical sequence in `docs/README.md`):
        // Phase 1: cancel/close channels (`dialogs`, `scene` incl. `veldmap-geotiff-export`, `storage`).
        // Phase 2: close `PendingUploads`, shut down optional dev-remote bridge, and join `veldmap-png-export`.
        // Phase 3: join all scene workers (strictly before `NetContext::shutdown()`) -> join `DiskCacheWorker`.
        self.dialogs.begin_shutdown();
        self.scene.begin_shutdown();
        self.storage.begin_shutdown();
        #[cfg(any(debug_assertions, feature = "dev-remote"))]
        if let Some(remote) = &mut self.dev_remote {
            remote.shutdown();
        }
        self.scene.close_uploads();
        self.png_export.join_background_encode();
        self.scene.finish_shutdown();
        self.storage.finish_shutdown();
    }
}

/// Process startup options parsed before constructing [`VeldmapApp`] and
/// the scene state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartupOptions {
    pub startup_files: Vec<PathBuf>,
    /// True when launched with `--offline` or `VELDMAP_OFFLINE=1` (hard air-gap
    /// lock: `NetContext::new` is never constructed).
    pub offline_locked: bool,
    /// Present when launched with `--dev-remote[=<path>]` or
    /// `VELDMAP_DEV_REMOTE=1` under the `dev-remote` Cargo feature.
    #[cfg(any(debug_assertions, feature = "dev-remote"))]
    pub dev_remote: Option<DevRemoteStartup>,
}

/// Result of parsing process CLI arguments and `VELDMAP_OFFLINE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliOutcome {
    /// Launch the GUI with the parsed [`StartupOptions`].
    Run(StartupOptions),
    /// Print message and exit cleanly with status 0 (`--help` / `--version`).
    ExitWithMessage(String),
}

/// Interpret `VELDMAP_OFFLINE` environment variable values.
fn parse_offline_env(val: Option<&str>) -> bool {
    let Some(raw) = val else {
        return false;
    };
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Parse CLI arguments and optional `VELDMAP_OFFLINE` environment variable into
/// a [`CliOutcome`].
pub fn parse_cli_args(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    offline_env: Option<&str>,
) -> CliOutcome {
    #[cfg(any(debug_assertions, feature = "dev-remote"))]
    {
        parse_cli_args_with_dev_remote(args, offline_env, None, None)
    }
    #[cfg(not(any(debug_assertions, feature = "dev-remote")))]
    {
        parse_cli_args_impl(args, offline_env)
    }
}

/// Parse CLI arguments alongside `VELDMAP_OFFLINE`, `VELDMAP_DEV_REMOTE`, and
/// `VELDMAP_DEV_REMOTE_FILE` environment variables (available under the
/// `dev-remote` Cargo feature).
#[cfg(any(debug_assertions, feature = "dev-remote"))]
pub fn parse_cli_args_with_dev_remote(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    offline_env: Option<&str>,
    dev_remote_env: Option<&str>,
    dev_remote_file_env: Option<&str>,
) -> CliOutcome {
    let mut startup_files = Vec::new();
    let mut offline_locked = parse_offline_env(offline_env);
    let mut dev_remote_enabled = parse_offline_env(dev_remote_env);
    let mut dev_remote_path = dev_remote_file_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut positional_only = false;

    for arg in args {
        if !positional_only && let Some(flag) = arg.to_str() {
            if flag == "--" {
                positional_only = true;
                continue;
            }
            if flag == "--offline" {
                offline_locked = true;
                continue;
            }
            if flag == "--dev-remote" {
                dev_remote_enabled = true;
                continue;
            }
            if let Some(raw_path) = flag.strip_prefix("--dev-remote=") {
                let trimmed = raw_path.trim();
                if trimmed.is_empty() {
                    tracing::warn!("Ignoring empty --dev-remote= path override");
                } else {
                    dev_remote_enabled = true;
                    dev_remote_path = Some(PathBuf::from(trimmed));
                }
                continue;
            }
            if flag == "-h" || flag == "--help" {
                return CliOutcome::ExitWithMessage(
                    "Usage: veldmap [OPTIONS] [FILE_PATH...]\n\
                     \n\
                     Supported files: GeoTIFF/BigTIFF/COG, PNG/JPEG (with world-file/.prj sidecars), GeoJSON, .veldmap.json projects.\n\
                     \n\
                     Options:\n\
                       --offline                 Air-gap offline mode (never initializes networking; overrides settings)\n\
                       --dev-remote[=<path>]     Enable loopback dev remote-control bridge (writes private discovery JSON)\n\
                       -h, --help                Print this help message\n\
                       -V, --version             Print version information\n\
                       --                        Treat remaining arguments as file paths"
                        .to_owned(),
                );
            }
            if flag == "-V" || flag == "--version" {
                return CliOutcome::ExitWithMessage(format!(
                    "{} {}",
                    veldmap_core::APP_NAME,
                    env!("CARGO_PKG_VERSION")
                ));
            }
            // Skip unknown flags and macOS Finder launch arguments (`-psn_*`).
            if flag.starts_with('-') {
                tracing::warn!(flag, "Ignoring unrecognized CLI flag");
                continue;
            }
        }
        startup_files.push(PathBuf::from(arg));
    }

    let dev_remote = dev_remote_enabled.then_some(DevRemoteStartup {
        discovery_path: dev_remote_path,
    });
    CliOutcome::Run(StartupOptions {
        startup_files,
        offline_locked,
        dev_remote,
    })
}

#[cfg(not(any(debug_assertions, feature = "dev-remote")))]
fn parse_cli_args_impl(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    offline_env: Option<&str>,
) -> CliOutcome {
    let mut startup_files = Vec::new();
    let mut offline_locked = parse_offline_env(offline_env);
    let mut positional_only = false;

    for arg in args {
        if !positional_only && let Some(flag) = arg.to_str() {
            if flag == "--" {
                positional_only = true;
                continue;
            }
            if flag == "--offline" {
                offline_locked = true;
                continue;
            }
            if flag == "-h" || flag == "--help" {
                return CliOutcome::ExitWithMessage(
                    "Usage: veldmap [OPTIONS] [FILE_PATH...]\n\
                     \n\
                     Supported files: GeoTIFF/BigTIFF/COG, PNG/JPEG (with world-file/.prj sidecars), GeoJSON, .veldmap.json projects.\n\
                     \n\
                     Options:\n\
                       --offline      Air-gap offline mode (never initializes networking; overrides settings)\n\
                       -h, --help     Print this help message\n\
                       -V, --version  Print version information\n\
                       --             Treat remaining arguments as file paths"
                        .to_owned(),
                );
            }
            if flag == "-V" || flag == "--version" {
                return CliOutcome::ExitWithMessage(format!(
                    "{} {}",
                    veldmap_core::APP_NAME,
                    env!("CARGO_PKG_VERSION")
                ));
            }
            // Skip unknown flags and macOS Finder launch arguments (`-psn_*`).
            if flag.starts_with('-') {
                tracing::warn!(flag, "Ignoring unrecognized CLI flag");
                continue;
            }
        }
        startup_files.push(PathBuf::from(arg));
    }

    CliOutcome::Run(StartupOptions {
        startup_files,
        offline_locked,
    })
}

/// Resolve the effective active basemap for the current session: an ephemeral
/// workspace override (from an opened `.veldmap.json` project) takes precedence
/// over persisted `settings.active_basemap` without mutating global
/// `settings.json`.
pub(super) fn effective_basemap_selection(
    settings_basemap: BasemapSelection,
    workspace_override: Option<BasemapSelection>,
) -> BasemapSelection {
    workspace_override.unwrap_or(settings_basemap)
}

/// Apply an [`AppSettingsDraft`] to persisted `storage`.
///
/// When `apply_basemap_selection` is `true`, commits `draft.active_basemap`
/// and clears any ephemeral `workspace_basemap_override` (even if the chosen
/// basemap matches the prior persisted preference). When `false`, preserves
/// both persisted `active_basemap` and any active `workspace_basemap_override`
/// so saving unrelated Settings tabs or adding a Pass-2 XYZ overlay never
/// disturbs the active Pass-1 basemap.
pub(super) fn apply_settings_draft(
    storage: &mut AppStorage,
    workspace_basemap_override: &mut Option<BasemapSelection>,
    draft: &AppSettingsDraft,
    apply_basemap_selection: bool,
) -> bool {
    let mut changed = storage.mutate_settings(|s| {
        let prev_basemap = s.active_basemap;
        draft.apply_into(s);
        if !apply_basemap_selection {
            s.active_basemap = prev_basemap;
        }
    });
    if apply_basemap_selection && workspace_basemap_override.take().is_some() {
        changed = true;
    }
    changed
}

/// Apply an explicit user basemap choice (e.g. from the toolbar dropdown):
/// clears any ephemeral workspace override, persists `selection` to
/// `settings.json`, and mirrors it into the Settings modal draft.
pub(super) fn apply_explicit_basemap_selection(
    storage: &mut AppStorage,
    workspace_basemap_override: &mut Option<BasemapSelection>,
    settings_ui: &mut SettingsWindowState,
    selection: BasemapSelection,
) -> bool {
    let mut changed = workspace_basemap_override.take().is_some();
    changed |= storage.mutate_settings(|s| s.active_basemap = selection);
    let active_basemap = storage.settings().active_basemap;
    settings_ui.set_draft_active_basemap(active_basemap);
    changed
}

/// Reconcile `storage.settings().offline_mode` against the live scene's offline
/// state when not air-gap locked, reverting persisted settings and the Settings
/// modal draft back to `actual_offline` if `apply_offline_mode` returns
/// `Err((err, actual_offline))`.
fn reconcile_settings_offline_mode(
    storage: &mut AppStorage,
    settings_ui: &mut SettingsWindowState,
    offline_locked: bool,
    apply_offline_mode: impl FnOnce(bool) -> Result<bool, (String, bool)>,
) -> (bool, Option<String>) {
    if offline_locked {
        return (false, None);
    }
    let desired_offline = storage.settings().offline_mode;
    match apply_offline_mode(desired_offline) {
        Ok(offline_changed) => (offline_changed, None),
        Err((err, actual_offline)) => {
            let _ = storage.mutate_settings(|s| s.offline_mode = actual_offline);
            settings_ui.set_draft_offline_mode(actual_offline);
            (true, Some(err))
        }
    }
}

impl VeldmapApp {
    pub fn new_with_startup_options(
        cc: &eframe::CreationContext<'_>,
        startup: StartupOptions,
    ) -> Result<Self, AppError> {
        let StartupOptions {
            startup_files,
            offline_locked,
            #[cfg(any(debug_assertions, feature = "dev-remote"))]
                dev_remote: dev_remote_startup,
        } = startup;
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

        // Install bundled DejaVu Sans / Mono plus optional user fallback font.
        let loaded_fallback_font_path = settings.fallback_font_path.clone();
        let (fallback_font_bytes, fallback_font_err) = match loaded_fallback_font_path.as_deref() {
            Some(path) => match load_fallback_font_bytes(path) {
                Ok(bytes) => (Some(bytes), None),
                Err(err) => {
                    tracing::warn!(error = %err, "Ignoring invalid startup fallback font");
                    (None, Some(err))
                }
            },
            None => (None, None),
        };
        cc.egui_ctx.set_fonts(build_font_definitions_with_fallback(
            fallback_font_bytes.as_ref(),
        ));
        theme::apply_veldmap_theme(&cc.egui_ctx);

        let offline_policy = OfflinePolicy::from_flags(offline_locked, settings.offline_mode);
        let scene = SceneState::new(
            settings.basemap_config(),
            settings.gpu_tile_cache_override_bytes(),
            storage.disk_cache(),
            storage.catalog_cache(),
            wakeup,
            &budget,
            offline_policy,
        )?;
        let mut panels = UiPanels::new(settings);
        panels.settings.set_fallback_font_error(fallback_font_err);
        let gazetteer_override_path = storage
            .paths()
            .map(veldmap_storage::StoragePaths::gazetteer_override_path);

        let restored_session = storage.session().clone();
        let camera = restored_session
            .last_camera
            .map_or_else(Camera::default, SavedCameraPose::to_camera);
        let camera_autosave = CameraAutosaveDebouncer::new(
            restored_session.last_camera,
            SavedCameraPose::from_camera(&camera),
            CAMERA_AUTOSAVE_DEBOUNCE,
        );

        #[cfg(any(debug_assertions, feature = "dev-remote"))]
        let dev_remote = match dev_remote_startup {
            Some(ref cfg) => Some(
                DevRemoteController::start(cfg, storage.paths(), cc.egui_ctx.clone())
                    .map_err(AppError::DevRemote)?,
            ),
            None => None,
        };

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
            omnibar: gazetteer_override_path.as_deref().map_or_else(
                OmnibarController::new,
                OmnibarController::with_override_path,
            ),
            viewport: ViewportInteraction::default(),
            restore_tracker: SessionRestoreTracker::default(),
            deferred_startup_session: None,
            workspace_basemap_override: None,
            analytics_view: AnalyticsViewConfig::default(),
            last_synced_analytics_gen: 0,
            active_tool: ActiveTool::Navigate,
            swipe: SwipeState::default(),
            suspended_compare_dates: None,
            png_export,
            geotiff_preview_cache: None,
            context_menu_geo: None,
            click_inspect_anchor: None,
            status_notice: StatusNotice::default(),
            omnibar_anchor: None,
            had_any_layers: false,
            scene_clock_user_set: false,
            camera_autosave,
            close_guard: CloseGuard::default(),
            fallback_font_bytes,
            loaded_fallback_font_path,
            #[cfg(any(debug_assertions, feature = "dev-remote"))]
            dev_remote,
        };

        if startup_files.iter().any(|p| is_project_path(p)) {
            app.deferred_startup_session = Some(restored_session.workspace);
        } else {
            app.queue_restored_session(restored_session.workspace, AuthTrust::LocalSession);
        }
        app.open_user_paths(startup_files, None);

        Ok(app)
    }

    pub(super) fn set_status_notice(&mut self, msg: String) {
        self.status_notice.set(msg);
    }

    pub(super) fn report_layer_error(&mut self, err: String) {
        self.panels.layers.push_error(err);
        self.open_layers_panel();
    }

    /// Effective active basemap for the current session (ephemeral workspace
    /// override when set, otherwise persisted `settings.active_basemap`).
    pub(super) fn effective_basemap(&self) -> BasemapSelection {
        effective_basemap_selection(
            self.storage.settings().active_basemap,
            self.workspace_basemap_override,
        )
    }

    pub(super) fn sync_scene_settings(&mut self) -> bool {
        let offline_locked = self.scene.is_offline_locked();
        let (mut changed, err_notice) = reconcile_settings_offline_mode(
            &mut self.storage,
            &mut self.panels.settings,
            offline_locked,
            |desired| {
                self.scene
                    .set_offline_mode(desired)
                    .map_err(|err| (err, self.scene.is_offline()))
            },
        );
        if let Some(err) = err_notice {
            self.set_status_notice(err);
        }
        let effective_basemap = self.effective_basemap();
        let settings = self.storage.settings();
        if !settings.geocoder.enabled {
            self.scene.clear_online_geocode();
        }
        let mut basemap_cfg = settings.basemap_config();
        basemap_cfg.active_basemap = effective_basemap;
        changed |= self
            .scene
            .sync_settings(basemap_cfg, settings.gpu_tile_cache_override_bytes());
        changed
    }

    pub(super) fn default_export_caption_and_provenance(&self) -> (String, Option<String>) {
        let layers = self.scene.overlays().layer_summaries_arc();
        let clock = self.scene.scene_clock();
        let swipe = self.swipe.is_active().then(|| self.swipe.target());
        png_export::build_default_export_caption_and_provenance(
            &layers,
            &clock,
            self.effective_basemap(),
            swipe,
        )
    }

    pub(super) fn default_export_caption(&self) -> String {
        self.default_export_caption_and_provenance().0
    }

    /// Assemble the current printable template DTOs (`legend`, `kpi_table`,
    /// `provenance`, `crs`) strictly in `app/` (keeping `export/` decoupled
    /// from `analytics` and `vectors`).
    pub(super) fn build_pending_png_export(&mut self) -> crate::export::PendingPngExport {
        let layers = self.scene.overlays().layer_summaries_arc();
        let vectors = self.scene.vectors().summaries();
        let colorbar = self.scene.overlays().topmost_colorbar_info();
        let (_, provenance) = self.default_export_caption_and_provenance();
        let legend = png_export::build_export_legend(colorbar, &vectors);
        let crs = png_export::build_export_crs_provenance(&layers, &vectors);

        let parcel_vec_id = self
            .panels
            .inspector
            .table_vector_id
            .filter(|id| vectors.iter().any(|v| v.id == *id))
            .or_else(|| vectors.iter().rev().find(|v| v.visible).map(|v| v.id));
        let parcel_snap =
            parcel_vec_id.and_then(|vec_id| self.scene.vectors().parcel_table_view(vec_id));

        let av = &self.analytics_view;
        let kpi_table = png_export::build_export_kpi_table(png_export::ExportKpiInputs {
            is_parcel_table_active: self.panels.inspector.tab == InspectorTab::Table,
            analytics_result: self.scene.analytics().result(),
            ref_epoch_pos: av.ref_epoch_pos,
            alert_config: av.alert_config,
            zonal_sort: (av.zonal_sort_col, av.zonal_sort_asc),
            parcel_table: parcel_snap.as_ref(),
        });
        png_export::freeze_pending_png_export(
            self.png_export.options(),
            legend,
            kpi_table,
            provenance,
            crs,
        )
    }
}

/// Compute a North-up `(lat, lon, height_m)` camera target that frames a circle
/// of `radius_deg` around `(lat, lon)` cleanly centered inside `safe_rect`
/// within `viewport_rect`, so tight AOIs never tuck underneath an open floating
/// `Layers` or `Inspector` card.
pub(super) fn compute_safe_focus_pose(
    lat: f64,
    lon: f64,
    radius_deg: f64,
    viewport_rect: Option<egui::Rect>,
    safe_rect: Option<egui::Rect>,
) -> Option<(f64, f64, f64)> {
    let vp = viewport_rect.filter(|r| r.is_positive())?;
    let safe = safe_rect.filter(|r| r.width() >= 120.0 && r.height() >= 120.0)?;
    if !lat.is_finite() || !lon.is_finite() || !radius_deg.is_finite() || lat.abs() > 85.0 {
        return None;
    }
    let scale_x = (f64::from(vp.width()) / f64::from(safe.width()).max(1.0)).clamp(1.0, 2.5);
    let scale_y = (f64::from(vp.height()) / f64::from(safe.height()).max(1.0)).clamp(1.0, 2.5);
    let eff_radius = radius_deg.max(0.000_2) * scale_x.max(scale_y);
    if eff_radius > 35.0 {
        return None;
    }

    let mut scratch = Camera::default();
    scratch.focus(lat, lon, eff_radius);
    scratch.advance(1.0);

    let dx = f64::from(safe.center().x - vp.center().x) / f64::from(vp.height()).max(1.0);
    let dy = f64::from(safe.center().y - vp.center().y) / f64::from(vp.height()).max(1.0);
    if dx.abs() > 1e-4 || dy.abs() > 1e-4 {
        scratch.orbit(dx, dy);
    }
    if scratch.heading_deg().abs() > 5.0 {
        return None;
    }
    let (target_lat, target_lon) = scratch.center();
    Some((target_lat, target_lon, scratch.height_m()))
}

impl VeldmapApp {
    /// Reconcile `< 1180 pt` opposite-panel auto-collapse against the current
    /// viewport width, closing the Right Floating Panel (`Inspector` or docked
    /// `STAC Search`) cleanly if collapsed.
    pub(super) fn reconcile_narrow_panels(&mut self, ctx: &egui::Context) -> bool {
        let screen_width = ctx.content_rect().width();
        let stac_visible =
            self.panels.stac_dialog_open && self.active_tool != ActiveTool::DrawStacBox;
        let mut right_open = self.panels.inspector.open || stac_visible;
        if self.panels.panel_collapse.reconcile(
            screen_width,
            &mut self.panels.layers_open,
            &mut right_open,
        ) {
            if !right_open {
                if self.panels.inspector.open {
                    self.close_inspector();
                }
                if stac_visible {
                    self.close_stac_dialog();
                }
            }
            true
        } else {
            false
        }
    }

    pub(super) fn focus_in_safe_rect(&mut self, lat: f64, lon: f64, radius_deg: f64) {
        self.focus_in_safe_rect_with_max_height(lat, lon, radius_deg, None);
    }

    /// Focus `(lat, lon)` framing `radius_deg` inside `safe_rect`, optionally
    /// capping the resulting camera altitude to `max_height_m` (e.g. `<= 22 km`
    /// for cities/places so users land directly inside 10 m Sentinel-2
    /// streaming altitude).
    pub(super) fn focus_in_safe_rect_with_max_height(
        &mut self,
        lat: f64,
        lon: f64,
        radius_deg: f64,
        max_height_m: Option<f64>,
    ) {
        self.viewport.cancel_smooth_zoom();
        let clamped_radius = radius_deg.max(0.000_2);
        if let Some((target_lat, target_lon, height_m)) = compute_safe_focus_pose(
            lat,
            lon,
            clamped_radius,
            self.viewport.viewport_rect(),
            self.viewport.safe_rect(),
        ) {
            let final_h = match max_height_m {
                Some(cap) if cap.is_finite() && cap > 0.0 => height_m.min(cap),
                _ => height_m,
            };
            self.camera
                .fly_to_pose(target_lat, target_lon, final_h, 0.0);
        } else if let Some(cap) = max_height_m.filter(|c| c.is_finite() && *c > 0.0) {
            let mut scratch = Camera::default();
            scratch.focus(lat, lon, clamped_radius);
            scratch.advance(1.0);
            let final_h = scratch.height_m().min(cap);
            self.camera.fly_to_pose(lat, lon, final_h, 0.0);
        } else {
            self.camera.focus(lat, lon, clamped_radius);
        }
    }

    /// Smoothly fly straight down over the current globe center to a reliable
    /// streaming altitude (`~25 km` for 10 m Sentinel-2 `CatalogMosaic`,
    /// `~120 km` for 30 m COP-DEM `DemMosaic`, also bounded to yield
    /// `<= required_mpp * 0.5`).
    pub(super) fn zoom_in_to_streaming_altitude(&mut self, layer_id: Option<LayerId>) {
        self.viewport.cancel_smooth_zoom();
        let summaries = self.scene.overlays().layer_summaries_arc();
        let target_layer = layer_id
            .and_then(|id| summaries.iter().find(|l| l.id == id))
            .or_else(|| {
                summaries.iter().rev().find(|l| {
                    matches!(
                        l.kind,
                        crate::layers::LayerSummaryKind::CatalogMosaic(_)
                            | crate::layers::LayerSummaryKind::DemMosaic(_)
                    )
                })
            });
        let (default_h, required_mpp) = match target_layer.map(|l| &l.kind) {
            Some(crate::layers::LayerSummaryKind::DemMosaic(_)) => (120_000.0_f64, 500.0_f64),
            Some(crate::layers::LayerSummaryKind::CatalogMosaic(cm)) => {
                (25_000.0_f64, cm.required_mpp)
            }
            _ => (25_000.0_f64, 150.0_f64),
        };
        let vh_px = self.viewport.viewport_height_px().max(240.0);
        let half_fov_tan = (25.0_f64).to_radians().tan();
        let mpp_height = (required_mpp * 0.5 * vh_px) / (2.0 * half_fov_tan);
        let streaming_h = default_h.min(mpp_height).max(2_000.0);
        let (lat, lon) = self.camera.center();
        let next_h = self.camera.height_m().min(streaming_h);
        self.camera
            .fly_to_pose(lat, lon, next_h, self.camera.heading_deg());
    }

    /// Clear stale Omnibar query text when the Omnibar does not have keyboard
    /// focus and either all layers were removed or the camera moved `> 2×`
    /// current viewport span away from the last selected Omnibar destination.
    pub(super) fn reconcile_stale_omnibar_query(&mut self) {
        let has_any_layers = self.scene.overlays().layer_count() > 0
            || self.scene.vectors().len() > 0
            || self.scene.basemap().has_active_xyz_overlays();
        let all_cleared = self.had_any_layers && !has_any_layers;
        self.had_any_layers = has_any_layers;

        if self.panels.top_bar.omnibar.has_focus || self.panels.top_bar.omnibar.popup_open {
            return;
        }
        if self.panels.top_bar.omnibar.query.trim().is_empty() {
            self.omnibar_anchor = None;
            return;
        }
        if all_cleared {
            self.panels.top_bar.omnibar.clear();
            self.scene.clear_online_geocode();
            self.omnibar_anchor = None;
            return;
        }
        if self.camera.is_flying() {
            return;
        }
        if let Some((anchor_lat, anchor_lon)) = self.omnibar_anchor {
            let (cur_lat, cur_lon) = self.camera.center();
            let dlat = cur_lat - anchor_lat;
            let dlon = (cur_lon - anchor_lon + 540.0).rem_euclid(360.0) - 180.0;
            let cos_lat = ((cur_lat + anchor_lat) * 0.5)
                .to_radians()
                .cos()
                .abs()
                .max(0.1);
            let dist_deg = dlat.hypot(dlon * cos_lat);
            let vh_px = self.viewport.viewport_height_px().max(240.0);
            let span_deg = (self.camera.metres_per_pixel(vh_px) * vh_px) / 111_320.0;
            if dist_deg > (2.0 * span_deg).max(0.05) {
                self.panels.top_bar.omnibar.clear();
                self.scene.clear_online_geocode();
                self.omnibar_anchor = None;
            }
        }
    }

    pub(super) fn focus_footprint(&mut self, bounds: FootprintBounds) {
        self.focus_in_safe_rect(bounds.lat, bounds.lon, bounds.radius_deg.max(0.000_2));
    }

    pub(super) fn swipe_cursor_filter_at(
        &self,
        ctx: &egui::Context,
        screen_pos: egui::Pos2,
    ) -> Option<crate::layers::CursorSwipeFilter> {
        if !self.swipe.is_active() {
            return None;
        }
        let rect = self.viewport.viewport_rect()?;
        let vp = viewport_pixels(ctx, rect);
        let ppp = clamped_ppp(ctx);
        let cursor_x_px = screen_pos.x * ppp - vp.left_px as f32;
        self.swipe.cursor_filter(cursor_x_px, vp.width_px)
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

    #[cfg(any(debug_assertions, feature = "dev-remote"))]
    fn with_dev_remote(
        &mut self,
        f: impl FnOnce(&mut DevRemoteController, &mut Self) -> bool,
    ) -> bool {
        let Some(mut remote) = self.dev_remote.take() else {
            return false;
        };
        let needs_repaint = f(&mut remote, self);
        self.dev_remote = Some(remote);
        needs_repaint
    }

    fn schedule_next_repaint(
        &self,
        ctx: &egui::Context,
        camera_before: Camera,
        rect_before: Option<egui::Rect>,
        needs_repaint: bool,
        scene_hint: SceneRepaintHint,
    ) {
        #[cfg(any(debug_assertions, feature = "dev-remote"))]
        let remote_need = self
            .dev_remote
            .as_ref()
            .map_or(RemoteRepaintNeed::None, DevRemoteController::repaint_need);
        #[cfg(any(debug_assertions, feature = "dev-remote"))]
        let remote_immediate = remote_need == RemoteRepaintNeed::Immediate;
        #[cfg(not(any(debug_assertions, feature = "dev-remote")))]
        let remote_immediate = false;

        if self.camera.is_flying()
            || self.viewport.is_smooth_zooming()
            || self.camera != camera_before
            || self.viewport.viewport_rect() != rect_before
            || needs_repaint
            || remote_immediate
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
        #[cfg(any(debug_assertions, feature = "dev-remote"))]
        if remote_need == RemoteRepaintNeed::GpuPoll {
            min_delay =
                Some(min_delay.map_or(PNG_GPU_POLL_INTERVAL, |d| d.min(PNG_GPU_POLL_INTERVAL)));
        }
        if let Some(remaining) = self.status_notice.remaining_duration() {
            min_delay = Some(min_delay.map_or(remaining, |d| d.min(remaining)));
        }
        if self.deferred_startup_session.is_none()
            && let Some(cam_delay) = self.camera_autosave.remaining_delay(Instant::now())
        {
            min_delay = Some(min_delay.map_or(cam_delay, |d| d.min(cam_delay)));
        }
        if let Some(delay) = min_delay {
            ctx.request_repaint_after(delay);
        }
    }
}

impl eframe::App for VeldmapApp {
    #[cfg(any(debug_assertions, feature = "dev-remote"))]
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(remote) = &mut self.dev_remote {
            remote.on_raw_input(raw_input);
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Intercept OS window close inside `App::logic` (not solely `App::ui`)
        // because `eframe 0.37`'s `update_logic_only` skips `App::ui` when the
        // root window is minimized/occluded on taskbar/Dock close.
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        let mut allow_close_in_progress = false;
        if close_requested {
            let has_unsaved = self.scene.vectors().has_unpersisted_vector_edits();
            match self.close_guard.on_close_requested(has_unsaved) {
                CloseDecision::CancelCloseAndPrompt => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.request_repaint();
                }
                CloseDecision::AllowClose => {
                    allow_close_in_progress = true;
                }
            }
        }
        #[cfg(any(debug_assertions, feature = "dev-remote"))]
        if let Some(remote) = &mut self.dev_remote {
            remote.on_logic(ctx, allow_close_in_progress);
        }
        #[cfg(not(any(debug_assertions, feature = "dev-remote")))]
        let _ = allow_close_in_progress;
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Drain native file dialogs, PNG readback/encode completions & scene I/O events BEFORE `begin_frame`.
        let mut needs_repaint = self.drain_file_dialog_events(&ctx);
        #[cfg(any(debug_assertions, feature = "dev-remote"))]
        {
            needs_repaint |= self.with_dev_remote(|r, app| r.on_ui_pre_layout(app, &ctx));
        }
        if let Some(done) = self.png_export.poll(&self.device) {
            match done.result {
                Ok(()) => self.set_status_notice(format!(
                    "Saved PNG {}",
                    crate::format::display_name_from_path(&done.path)
                )),
                Err(err) => self.set_status_notice(format!("PNG export failed: {err}")),
            }
            needs_repaint = true;
        }
        needs_repaint |= self.drain_scene_io_events();
        self.scene.begin_frame(&self.device, &self.queue);

        if self.storage.poll_clear_completed() {
            self.scene.on_disk_cache_cleared();
            needs_repaint = true;
        }

        needs_repaint |= self.handle_global_input_and_drops(&ctx, frame);
        needs_repaint |= self.show_system_fault_banner(ui);

        self.viewport.update_cursor_probe(&ctx, &self.camera);
        let cursor_geo = self.viewport.cursor_geo();
        let swipe_cursor_filter = self
            .viewport
            .cursor_screen_pos()
            .and_then(|pos| self.swipe_cursor_filter_at(&ctx, pos));
        let cursor_readout = self
            .scene
            .update_cursor_readout(cursor_geo, swipe_cursor_filter);
        let topmost_source_px = self.scene.overlays().topmost_visible_source_pixel_size_m();
        let camera_before = self.camera;
        let rect_before = self.viewport.viewport_rect();
        let status_notice = self.status_notice.active().map(str::to_owned);
        let basemap_status = self.scene.basemap().status_snapshot();
        let basemap_attribution = self.scene.basemap().attribution();
        let scene_net_activity = self.scene.network_activity();
        let network_activity = NetworkActivityBreakdown {
            basemap: scene_net_activity.basemap,
            catalog_mosaic: scene_net_activity.catalog_mosaic,
            dem_mosaic: scene_net_activity.dem_mosaic,
            other_remote: scene_net_activity.other_remote,
        };

        #[cfg(any(debug_assertions, feature = "dev-remote"))]
        let dev_remote_endpoint = self
            .dev_remote
            .as_ref()
            .map(|r| r.endpoint_label().to_owned());
        #[cfg(not(any(debug_assertions, feature = "dev-remote")))]
        let dev_remote_endpoint: Option<String> = None;

        let active_basemap = self.effective_basemap();
        let custom_xyz_configured = self
            .storage
            .settings()
            .xyz
            .active_profile()
            .is_some_and(crate::storage::settings::XyzProfile::is_configured);

        if let Some(status_action) = status_bar::show_status_bar(
            ui,
            StatusBarInputs {
                cursor_geo,
                cursor_readout: cursor_readout.as_ref(),
                topmost_source_px,
                camera: &self.camera,
                viewport_height_px: self.viewport.viewport_height_px(),
                status_notice: status_notice.as_deref(),
                offline_mode: self.scene.is_offline(),
                offline_locked: self.scene.is_offline_locked(),
                auto_stream_paused: self.scene.scene_clock().auto_stream_paused(),
                received_bytes: self.scene.received_bytes(),
                network_activity,
                layers_open: self.panels.layers_open,
                active_basemap,
                custom_xyz_configured,
                active_basemap_live: active_basemap.is_live(),
                basemap_status: &basemap_status,
                basemap_attribution: basemap_attribution.as_deref(),
                dev_remote_endpoint: dev_remote_endpoint.as_deref(),
                timeline_rect: self.viewport.timeline_rect(),
            },
        ) {
            needs_repaint |= self.apply_status_bar_action(status_action);
        }

        // Pure `< 1180 pt` opposite-panel auto-collapse (triggers on open
        // transitions and width crossings, never clamping statelessly).
        needs_repaint |= self.reconcile_narrow_panels(&ctx);

        // 100% Full-bleed 3D WGS84 globe `CentralPanel` (never resizes on panel toggles).
        let globe_frame = self.show_globe_viewport(&ctx, ui, frame);
        needs_repaint |= globe_frame.needs_repaint;

        // ALL floating dark-glass shell chrome (`Order::Background` + `.interactable(true)`)
        // registered strictly AFTER `CentralPanel`, anchored to `viewport_rect`.
        if let Some(rect) = globe_frame.viewport_rect {
            needs_repaint |= self.show_floating_shell_chrome(
                &ctx,
                rect,
                frame,
                &globe_frame.swipe_entries,
                globe_frame.swipe_hud_mode.as_ref(),
                globe_frame.m_per_pt,
            );
        }

        let analytics_gen = self.scene.analytics().result_gen();
        if analytics_gen != self.last_synced_analytics_gen {
            self.last_synced_analytics_gen = analytics_gen;
            self.analytics_view.ref_epoch_user_overridden = false;
            self.analytics_view.ref_epoch_pos = None;
            needs_repaint |= self.sync_analytics_ref_epoch_with_compare();
            needs_repaint |= self.sync_analytics_choropleth();
        } else if self.sync_analytics_ref_epoch_with_compare() {
            needs_repaint |= self.sync_analytics_choropleth();
        }

        // Floating `Order::Middle` dialogs & blocking modals.
        needs_repaint |= self.show_floating_windows(&ctx, frame);

        let scene_hint = self.scene.end_frame();

        #[cfg(any(debug_assertions, feature = "dev-remote"))]
        {
            needs_repaint |= self.with_dev_remote(|r, app| r.on_ui_post_layout(app, &ctx));
        }

        self.poll_camera_autosave();
        self.schedule_next_repaint(&ctx, camera_before, rect_before, needs_repaint, scene_hint);
    }
}

#[cfg(test)]
mod cli_tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::{CliOutcome, parse_cli_args, parse_offline_env};

    #[test]
    fn parses_offline_cli_flag_and_env_var() {
        assert!(parse_offline_env(Some("1")));
        assert!(parse_offline_env(Some("TRUE")));
        assert!(parse_offline_env(Some(" yes ")));
        assert!(parse_offline_env(Some("on")));
        assert!(!parse_offline_env(Some("0")));
        assert!(!parse_offline_env(Some("false")));
        assert!(!parse_offline_env(None));

        let CliOutcome::Run(opts) = parse_cli_args(
            [OsString::from("--offline"), OsString::from("scene.tif")],
            None,
        ) else {
            panic!("expected Run");
        };
        assert!(opts.offline_locked);
        assert_eq!(opts.startup_files, vec![PathBuf::from("scene.tif")]);

        let CliOutcome::Run(env_opts) = parse_cli_args([OsString::from("a.tif")], Some("1")) else {
            panic!("expected Run");
        };
        assert!(env_opts.offline_locked);
        assert_eq!(env_opts.startup_files, vec![PathBuf::from("a.tif")]);

        // After `--`, `--offline` is treated as a literal filename.
        let CliOutcome::Run(pos_opts) =
            parse_cli_args([OsString::from("--"), OsString::from("--offline")], None)
        else {
            panic!("expected Run");
        };
        assert!(!pos_opts.offline_locked);
        assert_eq!(pos_opts.startup_files, vec![PathBuf::from("--offline")]);

        let CliOutcome::ExitWithMessage(help) = parse_cli_args([OsString::from("--help")], None)
        else {
            panic!("expected ExitWithMessage for --help");
        };
        assert!(help.contains("--offline"));

        let CliOutcome::ExitWithMessage(ver) = parse_cli_args([OsString::from("--version")], None)
        else {
            panic!("expected ExitWithMessage for --version");
        };
        assert!(ver.contains(veldmap_core::APP_NAME));
    }

    #[cfg(any(debug_assertions, feature = "dev-remote"))]
    #[test]
    fn parses_dev_remote_cli_flags_and_env_vars() {
        use super::{DevRemoteStartup, parse_cli_args_with_dev_remote};

        let CliOutcome::Run(opts) = parse_cli_args_with_dev_remote(
            [OsString::from("--dev-remote"), OsString::from("scene.tif")],
            None,
            None,
            None,
        ) else {
            panic!("expected Run");
        };
        assert_eq!(
            opts.dev_remote,
            Some(DevRemoteStartup {
                discovery_path: None
            })
        );
        assert_eq!(opts.startup_files, vec![PathBuf::from("scene.tif")]);

        let CliOutcome::Run(path_opts) = parse_cli_args_with_dev_remote(
            [OsString::from("--dev-remote=/tmp/custom-remote.json")],
            None,
            None,
            None,
        ) else {
            panic!("expected Run");
        };
        assert_eq!(
            path_opts.dev_remote,
            Some(DevRemoteStartup {
                discovery_path: Some(PathBuf::from("/tmp/custom-remote.json")),
            })
        );

        let CliOutcome::Run(env_opts) =
            parse_cli_args_with_dev_remote([], None, Some("1"), Some("/tmp/env-remote.json"))
        else {
            panic!("expected Run");
        };
        assert_eq!(
            env_opts.dev_remote,
            Some(DevRemoteStartup {
                discovery_path: Some(PathBuf::from("/tmp/env-remote.json")),
            })
        );

        // `VELDMAP_DEV_REMOTE_FILE` alone must NOT silently activate the server.
        let CliOutcome::Run(file_only_opts) =
            parse_cli_args_with_dev_remote([], None, Some("0"), Some("/tmp/env-remote.json"))
        else {
            panic!("expected Run");
        };
        assert_eq!(file_only_opts.dev_remote, None);

        // After `--`, `--dev-remote` is treated as a literal filename.
        let CliOutcome::Run(pos_opts) = parse_cli_args_with_dev_remote(
            [OsString::from("--"), OsString::from("--dev-remote")],
            None,
            None,
            None,
        ) else {
            panic!("expected Run");
        };
        assert_eq!(pos_opts.dev_remote, None);
        assert_eq!(pos_opts.startup_files, vec![PathBuf::from("--dev-remote")]);

        let CliOutcome::ExitWithMessage(help) =
            parse_cli_args_with_dev_remote([OsString::from("--help")], None, None, None)
        else {
            panic!("expected Help");
        };
        assert!(help.contains("--dev-remote"));
    }

    #[test]
    fn reconcile_settings_offline_mode_reverts_persisted_settings_and_draft_on_error() {
        use std::sync::Arc;
        use veldmap_core::sync::Wakeup;
        use veldmap_storage::StoragePaths;
        use veldmap_storage::test_support::TestTempDir;

        use super::reconcile_settings_offline_mode;
        use crate::storage::AppStorage;
        use crate::storage::settings::{AppSettings, AppSettingsDraft};
        use crate::ui::dialogs::settings::SettingsWindowState;

        let dir = TestTempDir::new("reconcile-offline-revert");
        let paths = StoragePaths::with_root(dir.path());
        let mut initial = AppSettings::default();
        initial.offline_mode = true;
        initial
            .save_for_test(&paths)
            .expect("save initial settings");

        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(wakeup, Some(paths.clone()));
        let mut settings_ui = SettingsWindowState::new(storage.settings());
        assert!(storage.settings().offline_mode);
        assert!(settings_ui.draft_offline_mode());

        // Simulate `SettingsAction::ApplyDraft` unchecking Offline Mode.
        let mut draft = AppSettingsDraft::from_settings(storage.settings());
        draft.offline_mode = false;
        assert!(storage.mutate_settings(|s| draft.apply_into(s)));
        settings_ui.sync_from_settings(storage.settings());
        assert!(!storage.settings().offline_mode);
        assert!(!settings_ui.draft_offline_mode());

        // When `SceneState::set_offline_mode(false)` returns `Err` (e.g.
        // `NetContext::new` failure), both persisted settings and the Settings
        // modal draft must revert to `scene.is_offline()` (`true`).
        let (changed, err_notice) =
            reconcile_settings_offline_mode(&mut storage, &mut settings_ui, false, |desired| {
                assert!(!desired);
                Err((
                    "Failed to initialize network context: simulated TLS init error".to_owned(),
                    true,
                ))
            });
        assert!(changed);
        assert!(
            err_notice
                .as_deref()
                .is_some_and(|m| m.contains("simulated TLS init error"))
        );
        assert!(
            storage.settings().offline_mode,
            "AppStorage settings must revert offline_mode back to true"
        );
        assert!(
            settings_ui.draft_offline_mode(),
            "SettingsWindowState draft must revert offline_mode back to true"
        );

        // When air-gap locked, `reconcile_settings_offline_mode` is a no-op
        // that never calls `apply_offline_mode` or overwrites persisted prefs.
        let (locked_changed, locked_err) =
            reconcile_settings_offline_mode(&mut storage, &mut settings_ui, true, |_| {
                panic!("apply_offline_mode must not run when air-gap locked")
            });
        assert!(!locked_changed);
        assert!(locked_err.is_none());

        // Flush background persistence worker and verify `settings.json` on
        // disk holds the reverted `offline_mode = true`.
        storage.begin_shutdown();
        storage.finish_shutdown();
        let mut reopened = AppStorage::open(Arc::new(|| {}), Some(paths));
        assert!(
            reopened.settings().offline_mode,
            "persisted settings.json on disk must reflect reverted offline_mode=true"
        );
        reopened.begin_shutdown();
        reopened.finish_shutdown();
    }

    #[test]
    fn workspace_basemap_override_decouples_sites_from_settings_json_and_handles_clearing() {
        use std::sync::Arc;
        use veldmap_core::clock::SceneClock;
        use veldmap_storage::StoragePaths;
        use veldmap_storage::test_support::TestTempDir;

        use super::{
            apply_explicit_basemap_selection, apply_settings_draft, effective_basemap_selection,
            png_export,
        };
        use crate::storage::AppStorage;
        use crate::storage::settings::{AppSettings, AppSettingsDraft, BasemapSelection};
        use crate::ui::dialogs::settings::SettingsWindowState;

        assert_eq!(
            AppSettings::default().active_basemap,
            BasemapSelection::BundledBlueMarble
        );
        let dir = TestTempDir::new("workspace-basemap-override");
        let paths = StoragePaths::with_root(dir.path());
        let mut storage = AppStorage::open(Arc::new(|| {}), Some(paths.clone()));
        let mut settings_ui = SettingsWindowState::new(storage.settings());
        let mut workspace_override = Some(BasemapSelection::EllipsoidOnly);

        // Effective basemap honors the workspace override without mutating settings.json,
        // and PNG export provenance reflects the effective basemap.
        let eff =
            effective_basemap_selection(storage.settings().active_basemap, workspace_override);
        assert_eq!(eff, BasemapSelection::EllipsoidOnly);
        assert_eq!(
            storage.settings().active_basemap,
            BasemapSelection::BundledBlueMarble
        );
        let (_, prov) = png_export::build_default_export_caption_and_provenance(
            &[],
            &SceneClock::default(),
            eff,
            None,
        );
        assert!(
            prov.as_deref()
                .is_some_and(|p| p.contains("Ellipsoid-only"))
        );

        // Unrelated Settings draft (`apply_basemap_selection = false`) keeps both
        // persisted `active_basemap` and the active workspace override intact.
        let mut unrelated = AppSettingsDraft::from_settings(storage.settings());
        unrelated.disk_cache_max_mb = 256;
        unrelated.active_basemap = BasemapSelection::CustomXyz;
        assert!(apply_settings_draft(
            &mut storage,
            &mut workspace_override,
            &unrelated,
            false,
        ));
        assert_eq!(workspace_override, Some(BasemapSelection::EllipsoidOnly));
        assert_eq!(
            storage.settings().active_basemap,
            BasemapSelection::BundledBlueMarble
        );

        // Toolbar selection clears override even when picking the prior persisted basemap.
        assert!(apply_explicit_basemap_selection(
            &mut storage,
            &mut workspace_override,
            &mut settings_ui,
            BasemapSelection::BundledBlueMarble,
        ));
        assert_eq!(workspace_override, None);

        // Explicit Settings basemap commit (`apply_basemap_selection = true`) persists
        // and clears override even when selecting the same basemap as persisted settings.
        let mut custom = AppSettingsDraft::from_settings(storage.settings());
        custom.xyz.add_profile();
        custom.xyz.ensure_active_profile_mut().url_template =
            "https://tiles.example.org/{z}/{x}/{y}.png".to_owned();
        custom.active_basemap = BasemapSelection::CustomXyz;
        assert!(apply_settings_draft(
            &mut storage,
            &mut workspace_override,
            &custom,
            true,
        ));
        assert_eq!(
            storage.settings().active_basemap,
            BasemapSelection::CustomXyz
        );
        workspace_override = Some(BasemapSelection::NasaGibsBlueMarble);
        let same_custom = AppSettingsDraft::from_settings(storage.settings());
        assert!(apply_settings_draft(
            &mut storage,
            &mut workspace_override,
            &same_custom,
            true,
        ));
        assert_eq!(workspace_override, None);

        // Persisted settings.json survives restart without leaking an ephemeral override.
        let mut ellipsoid = AppSettingsDraft::from_settings(storage.settings());
        ellipsoid.active_basemap = BasemapSelection::EllipsoidOnly;
        assert!(apply_settings_draft(
            &mut storage,
            &mut workspace_override,
            &ellipsoid,
            true,
        ));
        let _ephemeral = Some(BasemapSelection::NasaGibsViirs);
        assert_eq!(
            effective_basemap_selection(storage.settings().active_basemap, _ephemeral),
            BasemapSelection::NasaGibsViirs
        );
        storage.begin_shutdown();
        storage.finish_shutdown();

        let mut reopened = AppStorage::open(Arc::new(|| {}), Some(paths));
        assert_eq!(
            reopened.settings().active_basemap,
            BasemapSelection::EllipsoidOnly
        );
        reopened.begin_shutdown();
        reopened.finish_shutdown();
    }

    #[test]
    fn compute_safe_focus_pose_centers_target_inside_unobstructed_safe_rect() {
        use eframe::egui;
        use veldmap_core::geo::Camera;

        use super::compute_safe_focus_pose;

        // 1280×776 full-bleed viewport with 276 pt left Layers panel open -> safe_rect shifted right.
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 776.0));
        let safe = egui::Rect::from_min_max(egui::pos2(294.0, 54.0), egui::pos2(1222.0, 776.0));
        let target_lat = 46.52;
        let target_lon = 7.98;
        let (cam_lat, cam_lon, height_m) =
            compute_safe_focus_pose(target_lat, target_lon, 0.05, Some(vp), Some(safe))
                .expect("safe focus pose");
        // Camera center must shift west of target_lon so target_lon sits right of viewport center (inside safe_rect!).
        assert!(
            cam_lon < target_lon,
            "expected camera center lon ({cam_lon}) west of target ({target_lon}) when left Layers panel is open"
        );
        let cam = Camera::at(cam_lat, cam_lon, height_m);
        let nx = f64::from(safe.center().x - vp.left()) / f64::from(vp.width());
        let ny = f64::from(safe.center().y - vp.top()) / f64::from(vp.height());
        let aspect = f64::from(vp.width()) / f64::from(vp.height());
        let (probed_lat, probed_lon) = cam.probe(nx, ny, aspect).expect("probe safe center");
        assert!(
            (probed_lat - target_lat).abs() < 0.01 && (probed_lon - target_lon).abs() < 0.01,
            "probed safe_rect center ({probed_lat:.4}, {probed_lon:.4}) must land on target ({target_lat:.4}, {target_lon:.4})"
        );
    }

    #[test]
    fn compute_safe_focus_pose_falls_back_cleanly_at_poles_and_wide_post_scale_radii() {
        use eframe::egui;

        use super::compute_safe_focus_pose;

        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 776.0));
        // Left Layers + narrow safe_rect -> scale_x ≈ 1.38.
        let safe = egui::Rect::from_min_max(egui::pos2(294.0, 54.0), egui::pos2(1222.0, 776.0));

        // 1. High-latitude polar targets (`|lat| > 85°`) fall back to `None` (direct camera.focus).
        assert_eq!(
            compute_safe_focus_pose(89.5, 10.0, 0.2, Some(vp), Some(safe)),
            None
        );
        assert_eq!(
            compute_safe_focus_pose(-86.0, -45.0, 0.2, Some(vp), Some(safe)),
            None
        );

        // 2. Post-scale effective radius exceeding 35° falls back even when raw radius <= 35°.
        assert_eq!(
            compute_safe_focus_pose(20.0, 10.0, 28.0, Some(vp), Some(safe)),
            None
        );

        // 3. Large lateral orbit near the pole that induces > 5° heading drift falls back cleanly.
        assert_eq!(
            compute_safe_focus_pose(84.5, 0.0, 8.0, Some(vp), Some(safe)),
            None
        );
    }
}
