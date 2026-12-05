//! Unified `session.json` / `.veldmap.json` snapshot persistence and restored
//! workspace queuing for [`VeldmapApp`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use veldmap_core::clock::SceneClock;
use veldmap_storage::wire::SceneClockWire;

use crate::analytics::{
    AnalyticsResult, AnalyticsViewConfig, ChoroplethMetric, DEFAULT_ANALYTICS_CHOROPLETH_ALPHA,
    build_zonal_choropleth_colors, build_zonal_summary_rows,
};
use crate::basemap::XyzOverlayOpenSpec;
use crate::format::display_name_from_path;
use crate::layers::LayerId;
use crate::scene::OpenLayerOutcome;
use crate::stac::{AuthTrust, sanitize_imported_auth_mode};
use crate::storage::project::ProjectFile;
use crate::storage::session::{
    CameraBookmark, SavedCameraPose, SavedLayerEntry, SavedSwipeState, SavedVectorEntry,
    WorkspaceSnapshot, assign_stable_layer_ids,
};
use crate::storage::settings::{BasemapSelection, sanitize_imported_xyz_overlay_profile};
use crate::ui::inspector::InspectorTab;

use super::close_guard::PendingDestructiveAction;
use super::dialogs::DialogHost;
use super::restore_requests::build_layer_open_spec;
use super::restore_tracker::SessionRestoreTracker;
use super::{GeoTiffPreviewKey, UiPanels, VeldmapApp};

/// Settle window after camera movement stops before automatically persisting
/// `last_camera` to `session.json` so crashes or force-kills never leave
/// `last_camera: null`.
pub(super) const CAMERA_AUTOSAVE_DEBOUNCE: Duration = Duration::from_secs(2);

/// Pure debouncer tracking camera pose stillness and triggering a single
/// `session.json` `last_camera` persist after `debounce` (2.0 s).
#[derive(Clone, Debug)]
pub(super) struct CameraAutosaveDebouncer {
    debounce: Duration,
    last_saved: Option<SavedCameraPose>,
    last_observed: SavedCameraPose,
    dirty_since: Option<Instant>,
}

impl CameraAutosaveDebouncer {
    pub(super) fn new(
        initial_saved: Option<SavedCameraPose>,
        initial_camera: SavedCameraPose,
        debounce: Duration,
    ) -> Self {
        Self {
            debounce,
            last_saved: initial_saved,
            last_observed: initial_camera,
            dirty_since: None,
        }
    }

    fn poses_match(a: SavedCameraPose, b: SavedCameraPose) -> bool {
        let height_tol = a.height_m.abs().max(1.0) * 1e-6 + 1e-3;
        (a.lat_deg - b.lat_deg).abs() <= 1e-6
            && (a.lon_deg - b.lon_deg).abs() <= 1e-6
            && (a.height_m - b.height_m).abs() <= height_tol
            && (a.heading_deg - b.heading_deg).abs() <= 1e-4
    }

    /// Record that `pose` was persisted to `session.json` and cancel any
    /// pending autosave timer.
    pub(super) fn mark_saved(&mut self, pose: SavedCameraPose) {
        self.last_saved = Some(pose);
        self.last_observed = pose;
        self.dirty_since = None;
    }

    /// Observe the current camera pose at `now`. Returns `Some(pose)` once the
    /// camera has settled (not flying and unchanged) for at least `debounce`
    /// and differs from `last_saved` (or `last_saved` is `None`).
    pub(super) fn poll(
        &mut self,
        pose: SavedCameraPose,
        is_flying: bool,
        now: Instant,
    ) -> Option<SavedCameraPose> {
        if is_flying {
            self.last_observed = pose;
            self.dirty_since = Some(now);
            return None;
        }
        let already_saved = self
            .last_saved
            .is_some_and(|saved| Self::poses_match(saved, pose));
        if already_saved {
            self.last_observed = pose;
            self.dirty_since = None;
            return None;
        }
        if !Self::poses_match(self.last_observed, pose) {
            self.last_observed = pose;
            self.dirty_since = Some(now);
            return None;
        }
        match self.dirty_since {
            None => {
                self.dirty_since = Some(now);
                None
            }
            Some(since) if now.saturating_duration_since(since) >= self.debounce => {
                self.last_saved = Some(pose);
                self.dirty_since = None;
                Some(pose)
            }
            Some(_) => None,
        }
    }

    /// Remaining duration before the debounced autosave fires, or `None` when
    /// no camera save is pending.
    pub(super) fn remaining_delay(&self, now: Instant) -> Option<Duration> {
        let since = self.dirty_since?;
        let elapsed = now.saturating_duration_since(since);
        Some(self.debounce.saturating_sub(elapsed))
    }
}

enum RestoreTrackerMode {
    SessionRestore,
    ReplaceProject,
}

/// Resolve the startup/restored `(SceneClock, scene_clock_user_set)` for a
/// loaded [`WorkspaceSnapshot`].
///
/// Only restores a persisted `SceneClockWire` when the workspace actually has
/// temporal context (at least one `CatalogMosaic`/`Timeline` layer or
/// `BasemapSelection::NasaGibsViirs`). Empty or static-only workspaces ALWAYS
/// boot fresh on [`SceneClock::recent_live`] so stale historical dates never
/// linger in `session.json`.
pub(super) fn resolve_restored_scene_clock(
    wire: Option<&SceneClockWire>,
    open_layers: &[SavedLayerEntry],
    effective_basemap: BasemapSelection,
) -> (SceneClock, bool) {
    let has_temporal_context = effective_basemap == BasemapSelection::NasaGibsViirs
        || open_layers.iter().any(SavedLayerEntry::is_temporal);
    match (wire, has_temporal_context) {
        (Some(w), true) => (SceneClock::from(w), true),
        _ => (SceneClock::recent_live(), false),
    }
}

/// Decide whether to serialize `scene_clock` into `session.json` /
/// `.veldmap.json`: omitted (`None`) when zero temporal layers exist, the
/// active basemap is not `NasaGibsViirs`, and the user has not explicitly
/// changed the date.
pub(super) fn resolve_persisted_scene_clock(
    clock: &SceneClock,
    open_layers: &[SavedLayerEntry],
    effective_basemap: BasemapSelection,
    scene_clock_user_set: bool,
) -> Option<SceneClockWire> {
    let has_temporal_context = effective_basemap == BasemapSelection::NasaGibsViirs
        || open_layers.iter().any(SavedLayerEntry::is_temporal);
    (scene_clock_user_set || has_temporal_context).then(|| SceneClockWire::from(clock))
}

/// Mutable workspace state targets cleared atomically by `File -> New Workspace`.
struct WorkspaceResetTargets<'a> {
    scene: &'a mut crate::scene::SceneState,
    panels: &'a mut UiPanels,
    dialogs: &'a DialogHost,
    restore_tracker: &'a mut SessionRestoreTracker,
    deferred_startup_session: &'a mut Option<WorkspaceSnapshot>,
    workspace_basemap_override: &'a mut Option<BasemapSelection>,
    analytics_view: &'a mut AnalyticsViewConfig,
    geotiff_preview_cache: &'a mut Option<(
        GeoTiffPreviewKey,
        Result<crate::export::GeoTiffExportPreview, String>,
    )>,
    click_inspect_anchor: &'a mut Option<eframe::egui::Pos2>,
    omnibar_anchor: &'a mut Option<(f64, f64)>,
    scene_clock_user_set: &'a mut bool,
    had_any_layers: &'a mut bool,
    camera: &'a mut veldmap_core::geo::Camera,
}

fn reset_workspace_subsystems(t: WorkspaceResetTargets<'_>) {
    t.scene.mutate_stac(|s| {
        s.cancel();
        let _ = s.clear_results();
        let _ = s.clear_aoi();
    });
    t.scene.cancel_geotiff_export();
    let _ = t.scene.clear_workspace_layers();
    let _ = t.scene.clear_vector_analytics_color_overrides();
    t.scene.clear_online_geocode();
    t.scene.clear_click_inspect();
    *t.click_inspect_anchor = None;
    *t.omnibar_anchor = None;
    t.panels.top_bar.omnibar.clear();
    *t.geotiff_preview_cache = None;
    *t.analytics_view = AnalyticsViewConfig::default();
    t.panels.stac_dialog_open = false;
    t.panels.band_math_builder.open = false;
    t.panels.export_geotiff.open = false;
    t.panels.inspector.table_search.clear();
    t.panels.inspector.table_filter_column = None;
    t.panels.inspector.table_vector_id = None;
    t.panels.inspector.analytics.selected_layer = None;
    t.panels.inspector.analytics.selected_vector_id = None;
    *t.deferred_startup_session = None;
    t.dialogs.cancel_pending_project_loads();
    t.restore_tracker
        .reset_for_project(None, AuthTrust::LocalSession);
    *t.workspace_basemap_override = None;
    t.scene.restore_scene_clock(SceneClock::recent_live());
    *t.scene_clock_user_set = false;
    *t.had_any_layers = false;
    *t.camera = veldmap_core::geo::Camera::default();
}

impl VeldmapApp {
    /// Return `true` when the active workspace currently has a temporal raster
    /// layer (`CatalogMosaic` or `Timeline`) or `BasemapSelection::NasaGibsViirs`.
    pub(super) fn has_temporal_context(&self) -> bool {
        self.effective_basemap() == BasemapSelection::NasaGibsViirs
            || self.scene.overlays().layer_summaries_arc().iter().any(|l| {
                matches!(
                    l.kind,
                    crate::layers::LayerSummaryKind::CatalogMosaic(_)
                        | crate::layers::LayerSummaryKind::Timeline(_)
                )
            })
    }

    /// Clear any ephemeral workspace basemap override, update persisted
    /// `active_basemap`, sync `SceneState`, and mirror the resolved selection
    /// back into the Settings modal draft.
    pub(super) fn apply_active_basemap(&mut self, selection: BasemapSelection) -> bool {
        let had_temporal = self.has_temporal_context();
        let mut changed = super::apply_explicit_basemap_selection(
            &mut self.storage,
            &mut self.workspace_basemap_override,
            &mut self.panels.settings,
            selection,
        );
        if selection == BasemapSelection::NasaGibsViirs
            && !self.scene_clock_user_set
            && !had_temporal
        {
            self.scene.restore_scene_clock(SceneClock::recent_live());
        }
        changed |= self.sync_scene_settings();
        changed
    }

    /// Automatically align Analytics `Ref:` epoch with Timeline `Epoch A` when
    /// Compare Mode is active (unless the user explicitly selected a different
    /// `Ref:` for the current zonal run).
    pub(super) fn sync_analytics_ref_epoch_with_compare(&mut self) -> bool {
        if !self.is_compare_mode_active() {
            return false;
        }
        let Some(cmp) = self.scene.scene_clock().comparison() else {
            return false;
        };
        let Some(AnalyticsResult::Zonal(zonal)) = self.scene.analytics().result() else {
            return false;
        };
        crate::analytics::sync_ref_epoch_with_compare_epoch_a(
            zonal,
            cmp.epoch_a_date(),
            &mut self.analytics_view,
        )
    }

    /// Synchronize ephemeral `< 1 ms` vector choropleth colors on the active
    /// zonal result's vector layer (honoring `outline_only: true` layers
    /// without mutating persisted `VectorStyle`).
    pub(super) fn sync_analytics_choropleth(&mut self) -> bool {
        let metric = self.analytics_view.choropleth_metric;
        let show_choropleth =
            self.panels.inspector.tab == InspectorTab::Analytics && metric != ChoroplethMetric::Off;

        if !show_choropleth {
            return self.scene.clear_vector_analytics_color_overrides();
        }
        let Some(vec_id) = self.scene.analytics().result_vector_id() else {
            return self.scene.clear_vector_analytics_color_overrides();
        };
        let Some(AnalyticsResult::Zonal(zonal)) = self.scene.analytics().result() else {
            return self.scene.clear_vector_analytics_color_overrides();
        };
        let Some(table) = self.scene.vectors().table(vec_id) else {
            return self.scene.clear_vector_analytics_color_overrides();
        };
        let rows = build_zonal_summary_rows(
            zonal,
            self.analytics_view.ref_epoch_pos,
            self.analytics_view.alert_config,
        );
        let colors = build_zonal_choropleth_colors(
            &rows,
            table.len(),
            metric,
            self.analytics_view.choropleth_colormap,
            DEFAULT_ANALYTICS_CHOROPLETH_ALPHA,
        )
        .map(std::sync::Arc::new);
        self.scene
            .set_vector_analytics_color_override(vec_id, colors)
    }

    /// Queue a persisted [`WorkspaceSnapshot`] (optional basemap, `SceneClock`,
    /// Pass-2 XYZ overlays, layers, vectors, and `BetweenLayers`/
    /// `IntraLayerEpochs` swipe state) strictly off the UI thread, restoring
    /// [`SceneClock`] before opening layers so live mosaics and timelines bind
    /// immediately.
    pub(super) fn queue_restored_session(
        &mut self,
        workspace: WorkspaceSnapshot,
        trust: AuthTrust,
    ) {
        let _ = self.restore_workspace_contents(
            workspace,
            trust,
            RestoreTrackerMode::SessionRestore,
            false,
        );
    }

    fn restore_workspace_contents(
        &mut self,
        mut workspace: WorkspaceSnapshot,
        trust: AuthTrust,
        tracker_mode: RestoreTrackerMode,
        apply_camera: bool,
    ) -> Vec<CameraBookmark> {
        let stac_settings = self.storage.settings().stac.clone();
        let xyz_settings = self.storage.settings().xyz.clone();
        if trust == AuthTrust::ImportedProject {
            for entry in &mut workspace.open_layers {
                entry.map_remote_auth_modes(|url, mode| {
                    sanitize_imported_auth_mode(url, mode, &stac_settings)
                });
            }
            for entry in &mut workspace.xyz_overlays {
                sanitize_imported_xyz_overlay_profile(
                    &entry.url_template,
                    &mut entry.profile_name,
                    &xyz_settings,
                );
            }
        }

        // Keep workspace basemap overrides strictly ephemeral so loading a
        // `.veldmap.json` project never mutates persisted `settings.json`, and
        // loading a project with `None` cleanly reverts to `settings.active_basemap`.
        self.workspace_basemap_override = workspace.basemap;
        let (restored_clock, user_set) = resolve_restored_scene_clock(
            workspace.scene_clock.as_ref(),
            &workspace.open_layers,
            self.effective_basemap(),
        );
        self.scene.restore_scene_clock(restored_clock);
        self.scene_clock_user_set = user_set;
        let _ = self.sync_scene_settings();
        for saved_xyz in workspace.xyz_overlays {
            self.scene
                .add_xyz_overlay(XyzOverlayOpenSpec::from_saved(&saved_xyz), &xyz_settings);
        }
        match tracker_mode {
            RestoreTrackerMode::SessionRestore => {
                self.restore_tracker
                    .begin_session_restore(workspace.swipe, trust);
            }
            RestoreTrackerMode::ReplaceProject => {
                self.restore_tracker
                    .reset_for_project(workspace.swipe, trust);
            }
        }
        if apply_camera && let Some(pose) = workspace.last_camera {
            self.camera = pose.to_camera();
        }
        assign_stable_layer_ids(&mut workspace.open_layers);
        let indexed_layers: Vec<(Option<usize>, SavedLayerEntry)> = workspace
            .open_layers
            .into_iter()
            .enumerate()
            .map(|(i, e)| (Some(i), e))
            .collect();
        self.queue_restored_entries(indexed_layers, workspace.open_vectors, trust);
        workspace.bookmarks
    }

    fn queue_restored_entries(
        &mut self,
        open_layers: Vec<(Option<usize>, SavedLayerEntry)>,
        open_vectors: Vec<SavedVectorEntry>,
        trust: AuthTrust,
    ) {
        let stac_settings = self.storage.settings().stac.clone();

        for (layer_idx, saved) in open_layers {
            let restore_id = self.restore_tracker.alloc_restore_id();
            let spec = build_layer_open_spec(&saved, restore_id, trust, &stac_settings);
            match self.scene.open_layer(spec) {
                Ok(OpenLayerOutcome::Queued) => {
                    self.restore_tracker
                        .push_layer(restore_id, layer_idx, saved);
                }
                Ok(OpenLayerOutcome::Opened(id)) => {
                    let saved_slot =
                        self.restore_tracker
                            .record_opened_layer(layer_idx, saved.id(), id);
                    self.place_restored_layer_in_order(id, saved_slot);
                }
                Err(err) => {
                    self.restore_tracker
                        .record_unavailable_layer(layer_idx, saved, err);
                }
            }
        }

        for saved_vec in open_vectors {
            match &saved_vec {
                SavedVectorEntry::File {
                    path,
                    layer_name,
                    visible,
                    opacity,
                    outline_only,
                    style,
                } => {
                    let restore_id = self.restore_tracker.alloc_restore_id();
                    match self
                        .scene
                        .begin_open_vector(crate::vectors::OpenVectorRequest {
                            path,
                            layer_name: layer_name.as_deref(),
                            fly_to: false,
                            visible: *visible,
                            opacity: *opacity,
                            outline_only: *outline_only,
                            style: style.clone(),
                            restore_id: Some(restore_id),
                        }) {
                        Ok(()) => self.restore_tracker.push_vector(restore_id, saved_vec),
                        Err(err) => self
                            .restore_tracker
                            .record_unavailable_vector(saved_vec, err),
                    }
                }
                SavedVectorEntry::InlineDraft {
                    id,
                    name,
                    visible,
                    opacity,
                    outline_only,
                    style,
                    geojson,
                } => {
                    if let Err(err) = self.scene.restore_inline_draft_vector(
                        crate::vectors::InlineDraftRestoreSpec {
                            draft_id: id.clone(),
                            name: name.clone(),
                            visible: *visible,
                            opacity: *opacity,
                            outline_only: *outline_only,
                            style: style.clone(),
                            geojson,
                        },
                    ) {
                        self.restore_tracker
                            .record_unavailable_vector(saved_vec, err);
                    }
                }
            }
        }
        // Synchronously restored `Timeline`, `DemMosaic`, and `CatalogMosaic`
        // layers may immediately satisfy a restored split-screen swipe layout
        // without emitting a deferred event.
        self.resolve_pending_swipe_if_ready();
    }

    pub(super) fn resolve_pending_swipe_if_ready(&mut self) {
        if let Some((split_t, target)) = self.restore_tracker.try_resolve_pending_swipe()
            && matches!(
                self.active_viewport_tool(),
                super::viewport_input::ViewportToolMode::Navigate
                    | super::viewport_input::ViewportToolMode::Swipe
            )
        {
            self.swipe.restore_target(split_t, target);
        }
    }

    pub(super) fn retry_unavailable_session_layers(&mut self) {
        let trust = self.restore_tracker.auth_trust();
        let (layers, vectors) = self.restore_tracker.take_unavailable_for_retry();
        self.queue_restored_entries(layers, vectors, trust);
    }

    /// Build a self-contained `v1` [`WorkspaceSnapshot`] capturing layers,
    /// vectors, Pass-2 XYZ overlays, bookmarks, camera pose, swipe state (both
    /// `BetweenLayers` and `IntraLayerEpochs`), and [`SceneClock`].
    pub(super) fn build_workspace_snapshot(&self, include_camera: bool) -> WorkspaceSnapshot {
        let (open_layers, open_vectors, swipe) = self.collect_workspace_state();
        let last_camera = if include_camera {
            Some(SavedCameraPose::from_camera(&self.camera))
        } else {
            self.storage.session().last_camera
        };
        let effective_basemap = self.effective_basemap();
        let scene_clock = resolve_persisted_scene_clock(
            &self.scene.scene_clock(),
            &open_layers,
            effective_basemap,
            self.scene_clock_user_set,
        );
        WorkspaceSnapshot {
            basemap: Some(effective_basemap),
            open_layers,
            open_vectors,
            xyz_overlays: self.scene.basemap().saved_xyz_overlays(),
            bookmarks: self.storage.session().bookmarks.clone(),
            last_camera,
            swipe,
            scene_clock,
        }
    }

    /// Snapshot live + preserved workspace state into a portable
    /// [`ProjectFile`] (ready for `.veldmap.json` export).
    pub(super) fn build_project_file(&self) -> ProjectFile {
        ProjectFile::from_workspace(self.build_workspace_snapshot(true))
    }

    /// Return `true` when any loaded vector layer has changes that are NOT
    /// persisted inside `session.json` / `.veldmap.json` (dirty external
    /// file-backed vector edits or an oversized `DrawnAoi` exceeding the inline
    /// persistence cap).
    pub(super) fn has_unsaved_vector_edits(&self) -> bool {
        self.scene.vectors().has_unpersisted_vector_edits()
    }

    /// Start a clean empty workspace (`File -> New Workspace`), intercepting via
    /// [`super::close_guard::CloseGuard`] if any external file-backed vector
    /// layer or oversized `DrawnAoi` has unpersisted edits.
    pub(super) fn request_new_workspace(&mut self) {
        let is_dirty = self.scene.vectors().has_unpersisted_vector_edits();
        if let Some(PendingDestructiveAction::NewWorkspace) = self
            .close_guard
            .request_action(PendingDestructiveAction::NewWorkspace, is_dirty)
        {
            self.reset_to_new_workspace_now();
        }
    }

    /// Immediately clear all layers, vectors, XYZ overlays, STAC state, active
    /// GeoTIFF export, Omnibar, dialogs, inspector selections, compare state,
    /// transient tools, deferred startup session, in-flight project loads,
    /// basemap override, and camera pose back to a fresh empty workspace and
    /// persist the clean session snapshot.
    pub(super) fn reset_to_new_workspace_now(&mut self) {
        self.reset_transient_tools();
        reset_workspace_subsystems(WorkspaceResetTargets {
            scene: &mut self.scene,
            panels: &mut self.panels,
            dialogs: &self.dialogs,
            restore_tracker: &mut self.restore_tracker,
            deferred_startup_session: &mut self.deferred_startup_session,
            workspace_basemap_override: &mut self.workspace_basemap_override,
            analytics_view: &mut self.analytics_view,
            geotiff_preview_cache: &mut self.geotiff_preview_cache,
            click_inspect_anchor: &mut self.click_inspect_anchor,
            omnibar_anchor: &mut self.omnibar_anchor,
            scene_clock_user_set: &mut self.scene_clock_user_set,
            had_any_layers: &mut self.had_any_layers,
            camera: &mut self.camera,
        });
        let _ = self.sync_scene_settings();
        self.persist_session_snapshot(&[]);
        self.set_status_notice("Started a new workspace".to_owned());
    }

    /// Replace the active workspace with a loaded `.veldmap.json` project file,
    /// intercepting via [`super::close_guard::CloseGuard`] when unpersisted
    /// vector edits exist.
    pub(super) fn apply_loaded_project(&mut self, project: ProjectFile, source_path: &Path) {
        let is_dirty = self.scene.vectors().has_unpersisted_vector_edits();
        if let Some(PendingDestructiveAction::ApplyProject {
            project,
            source_path,
        }) = self.close_guard.request_action(
            PendingDestructiveAction::ApplyProject {
                project: Box::new(project),
                source_path: source_path.to_path_buf(),
            },
            is_dirty,
        ) {
            self.apply_loaded_project_now(*project, &source_path);
        }
    }

    pub(super) fn apply_loaded_project_now(&mut self, project: ProjectFile, source_path: &Path) {
        self.apply_workspace_snapshot(
            project.workspace,
            AuthTrust::ImportedProject,
            std::slice::from_ref(&source_path.to_path_buf()),
        );
        let _ = self.scene.clear_vector_analytics_color_overrides();
        self.set_status_notice(format!(
            "Loaded project {}",
            display_name_from_path(source_path)
        ));
    }

    fn apply_workspace_snapshot(
        &mut self,
        workspace: WorkspaceSnapshot,
        trust: AuthTrust,
        recent_paths: &[PathBuf],
    ) {
        self.reset_transient_tools();
        let _ = self.scene.clear_workspace_layers();
        let bookmarks = self.restore_workspace_contents(
            workspace,
            trust,
            RestoreTrackerMode::ReplaceProject,
            true,
        );
        self.commit_workspace_to_session(Some(bookmarks), recent_paths);
    }

    fn collect_workspace_state(
        &self,
    ) -> (
        Vec<SavedLayerEntry>,
        Vec<SavedVectorEntry>,
        Option<SavedSwipeState>,
    ) {
        let live_entries: Vec<(LayerId, SavedLayerEntry)> =
            self.scene.overlays().saved_entries_iter().collect();
        let live_swipe = self
            .swipe
            .is_active()
            .then(|| (self.swipe.split_t(), self.swipe.target()));
        let (open_layers, swipe) = self
            .restore_tracker
            .assemble_layers_and_swipe(live_entries, live_swipe);

        let mut open_vectors: Vec<SavedVectorEntry> = self
            .scene
            .vectors()
            .saved_entries_iter()
            .map(|entry| match entry {
                crate::vectors::VectorPersistEntry::File {
                    path,
                    layer_name,
                    visible,
                    opacity,
                    outline_only,
                    style,
                } => SavedVectorEntry::File {
                    path: path.to_path_buf(),
                    layer_name: layer_name.map(str::to_owned),
                    visible,
                    opacity,
                    outline_only,
                    style: style.clone(),
                },
                crate::vectors::VectorPersistEntry::InlineDraft {
                    id,
                    name,
                    visible,
                    opacity,
                    outline_only,
                    style,
                    geojson,
                } => SavedVectorEntry::InlineDraft {
                    id: Some(id),
                    name: name.to_owned(),
                    visible,
                    opacity,
                    outline_only,
                    style: style.clone(),
                    geojson,
                },
            })
            .collect();
        open_vectors.extend(self.restore_tracker.preserved_vectors().cloned());

        (open_layers, open_vectors, swipe)
    }

    fn commit_workspace_to_session(
        &mut self,
        replace_bookmarks: Option<Vec<CameraBookmark>>,
        recent_paths: &[PathBuf],
    ) {
        let (open_layers, open_vectors, swipe) = self.collect_workspace_state();
        let cam_pose = SavedCameraPose::from_camera(&self.camera);
        let scene_clock = resolve_persisted_scene_clock(
            &self.scene.scene_clock(),
            &open_layers,
            self.effective_basemap(),
            self.scene_clock_user_set,
        );
        let xyz_overlays = self.scene.basemap().saved_xyz_overlays();
        let _ = self.storage.mutate_session(|s| {
            // Defensively keep `session.json` basemap unset so `settings.json`
            // remains the single source of truth for user basemap preference
            // across restarts (portable `.veldmap.json` projects carry their own `basemap`).
            s.basemap = None;
            s.open_layers = open_layers;
            s.open_vectors = open_vectors;
            s.xyz_overlays = xyz_overlays;
            if let Some(bookmarks) = replace_bookmarks {
                s.bookmarks = bookmarks;
            }
            s.last_camera = Some(cam_pose);
            s.swipe = swipe;
            s.scene_clock = scene_clock;
            for path in recent_paths {
                s.record_recent_file(path);
            }
        });
        self.camera_autosave.mark_saved(cam_pose);
    }

    /// Poll the debounced camera autosave timer and persist `last_camera` once
    /// the camera has settled for [`CAMERA_AUTOSAVE_DEBOUNCE`] (2.0 s).
    pub(super) fn poll_camera_autosave(&mut self) {
        if self.deferred_startup_session.is_some() {
            return;
        }
        let pose = SavedCameraPose::from_camera(&self.camera);
        if let Some(settled_pose) =
            self.camera_autosave
                .poll(pose, self.camera.is_flying(), Instant::now())
        {
            let _ = self.storage.mutate_session(|s| {
                s.last_camera = Some(settled_pose);
            });
        }
    }

    pub(super) fn persist_session_snapshot(&mut self, newly_opened: &[PathBuf]) {
        // While a startup CLI `.veldmap.json` load is still in flight, do not
        // overwrite `session.json`'s saved layers/vectors/swipe with an empty
        // pre-load workspace.
        if self.deferred_startup_session.is_some() {
            if !newly_opened.is_empty() {
                let _ = self.storage.mutate_session(|s| {
                    for path in newly_opened {
                        s.record_recent_file(path);
                    }
                });
            }
            return;
        }
        self.commit_workspace_to_session(None, newly_opened);
    }

    pub(super) fn place_restored_layer_in_order(&mut self, id: LayerId, saved_slot: Option<usize>) {
        if let Some(slot) = saved_slot {
            let live_ids = self.scene.overlays().layer_ids();
            let target_idx = self
                .restore_tracker
                .insertion_index_for_slot(&live_ids, id, slot);
            let _ = self.scene.move_overlay_to_index(id, target_idx);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use veldmap_core::geo::Camera;
    use veldmap_storage::StoragePaths;
    use veldmap_storage::test_support::TestTempDir;

    use super::{CAMERA_AUTOSAVE_DEBOUNCE, CameraAutosaveDebouncer};
    use crate::storage::AppStorage;
    use crate::storage::session::SavedCameraPose;

    #[test]
    fn camera_autosave_debouncer_persists_non_null_pose_after_2s_settle() {
        let tmp = TestTempDir::new("camera-autosave");
        let paths = StoragePaths::with_root(tmp.path());
        let mut storage = AppStorage::open(Arc::new(|| {}), Some(paths.clone()));
        assert!(
            storage.session().last_camera.is_none(),
            "fresh session starts with last_camera: null"
        );

        let initial_pose = SavedCameraPose::from_camera(&Camera::at(42.0, -93.6, 50_000.0));
        let mut debouncer = CameraAutosaveDebouncer::new(
            storage.session().last_camera,
            initial_pose,
            CAMERA_AUTOSAVE_DEBOUNCE,
        );
        let t0 = Instant::now();

        // First poll arms the 2.0 s settle timer without writing immediately.
        assert!(debouncer.poll(initial_pose, false, t0).is_none());
        assert_eq!(debouncer.remaining_delay(t0), Some(Duration::from_secs(2)));
        assert!(
            debouncer
                .poll(initial_pose, false, t0 + Duration::from_millis(1900))
                .is_none()
        );

        // Moving the camera or flying resets the settle timer.
        let moved_pose = SavedCameraPose::from_camera(&Camera::at(46.5, 8.5, 12_000.0));
        let t_move = t0 + Duration::from_millis(1950);
        assert!(debouncer.poll(moved_pose, true, t_move).is_none());
        assert!(
            debouncer
                .poll(moved_pose, false, t_move + Duration::from_millis(500))
                .is_none()
        );

        // After 2.0 s of stillness, debouncer fires once and persists to session.json.
        let settled = debouncer
            .poll(moved_pose, false, t_move + CAMERA_AUTOSAVE_DEBOUNCE)
            .expect("must persist non-null camera pose after 2.0 s settle");
        assert!((settled.lat_deg - 46.5).abs() < 1e-6);
        assert!((settled.lon_deg - 8.5).abs() < 1e-6);
        assert!(
            debouncer
                .remaining_delay(t_move + CAMERA_AUTOSAVE_DEBOUNCE)
                .is_none()
        );

        let _ = storage.mutate_session(|s| {
            s.last_camera = Some(settled);
        });
        storage.begin_shutdown();
        storage.finish_shutdown();

        // Reload from disk and verify last_camera is durably non-null!
        let mut reloaded = AppStorage::open(Arc::new(|| {}), Some(paths));
        let saved = reloaded
            .session()
            .last_camera
            .expect("reloaded session.json must have non-null last_camera");
        assert!((saved.lat_deg - 46.5).abs() < 1e-6);
        assert!((saved.lon_deg - 8.5).abs() < 1e-6);
        assert!((saved.height_m - 12_000.0).abs() < 1.0);
        reloaded.begin_shutdown();
        reloaded.finish_shutdown();
    }

    #[test]
    fn session_clock_persistence_omits_static_sessions_and_rescues_stale_2024_default() {
        use veldmap_core::clock::{SceneClock, SceneTemporalMode, UtcDate};
        use veldmap_storage::wire::SceneClockWire;

        use super::{resolve_persisted_scene_clock, resolve_restored_scene_clock};
        use crate::storage::session::SavedLayerEntry;
        use crate::storage::settings::BasemapSelection;

        let stale_2024 = SceneClock::from_utc_date(UtcDate::new(2024, 7, 1).expect("2024-07-01"));
        let stale_2024_wire = SceneClockWire::from(&stale_2024);
        let recent = SceneClock::recent_live();

        // 1. Static session (zero temporal layers, non-GIBS basemap, user did not touch clock):
        //    persisting MUST omit `scene_clock` (`None`) so stale dates never pollute session.json.
        assert_eq!(
            resolve_persisted_scene_clock(
                &stale_2024,
                &[],
                BasemapSelection::EoxSentinel2Cloudless,
                false,
            ),
            None,
            "static session with zero temporal layers must omit scene_clock on save"
        );

        // 2. Restoring a static session even if it had a legacy `2024-07-01` saved clock
        //    MUST boot on `SceneClock::recent_live()` and keep `user_set = false`.
        let (restored_static, user_set_static) = resolve_restored_scene_clock(
            Some(&stale_2024_wire),
            &[],
            BasemapSelection::BundledBlueMarble,
        );
        assert_eq!(restored_static, recent);
        assert!(!user_set_static);

        // 3. Restoring an empty (`None`) session with NASA GIBS VIIRS boots on `recent_live()`.
        let (restored_gibs_empty, user_set_gibs_empty) =
            resolve_restored_scene_clock(None, &[], BasemapSelection::NasaGibsViirs);
        assert_eq!(restored_gibs_empty, recent);
        assert!(!user_set_gibs_empty);

        // 4. When NASA GIBS VIIRS is active or a CatalogMosaic temporal layer is open,
        //    both persistence and restoration preserve the chosen SceneClock faithfully.
        let mut custom_clock =
            SceneClock::from_utc_date(UtcDate::new(2025, 8, 12).expect("2025-08-12"));
        custom_clock.set_mode(SceneTemporalMode::SinglePass);
        let custom_clock_wire = SceneClockWire::from(&custom_clock);

        assert_eq!(
            resolve_persisted_scene_clock(
                &custom_clock,
                &[],
                BasemapSelection::NasaGibsViirs,
                false,
            ),
            Some(custom_clock_wire.clone()),
            "GIBS VIIRS basemap is temporal and must persist scene_clock"
        );

        let s2_layer = SavedLayerEntry::CatalogMosaic(Box::default());
        assert!(s2_layer.is_temporal());
        assert_eq!(
            resolve_persisted_scene_clock(
                &custom_clock,
                std::slice::from_ref(&s2_layer),
                BasemapSelection::EoxSentinel2Cloudless,
                false,
            ),
            Some(custom_clock_wire.clone()),
            "temporal layer must persist scene_clock"
        );
        let (restored_temporal, user_set_temporal) = resolve_restored_scene_clock(
            Some(&custom_clock_wire),
            &[s2_layer],
            BasemapSelection::EoxSentinel2Cloudless,
        );
        assert_eq!(restored_temporal, custom_clock);
        assert!(user_set_temporal);
    }

    #[test]
    fn new_workspace_reset_clears_stac_omnibar_deferred_startup_and_writes_empty_session() {
        use std::path::PathBuf;

        use veldmap_core::budget::MemoryBudget;
        use veldmap_core::sync::Wakeup;

        use super::{
            WorkspaceResetTargets, reset_workspace_subsystems, resolve_persisted_scene_clock,
        };
        use crate::analytics::{AnalyticsViewConfig, ChoroplethMetric};
        use crate::app::UiPanels;
        use crate::app::dialogs::DialogHost;
        use crate::app::restore_tracker::SessionRestoreTracker;
        use crate::layers::LayerId;
        use crate::scene::{OfflinePolicy, SceneState};
        use crate::storage::session::{SavedLayerEntry, WorkspaceSnapshot};
        use crate::storage::settings::BasemapSelection;
        use crate::vectors::VectorLayerId;

        let tmp = TestTempDir::new("new-workspace-reset");
        let paths = StoragePaths::with_root(tmp.path());
        let wakeup: Wakeup = Arc::new(|| {});
        let mut storage = AppStorage::open(Arc::clone(&wakeup), Some(paths.clone()));

        // Seed non-empty persisted session.json on disk (simulating a workspace
        // before CLI startup project load / New Workspace).
        let seeded_layer = SavedLayerEntry::new(PathBuf::from("/tmp/old.tif"), true, 1.0, None);
        let _ = storage.mutate_session(|s| {
            s.open_layers = vec![seeded_layer.clone()];
        });

        let budget = MemoryBudget::default();
        let mut scene = SceneState::new(
            storage.settings().basemap_config(),
            None,
            storage.disk_cache(),
            storage.catalog_cache(),
            Arc::clone(&wakeup),
            &budget,
            OfflinePolicy::AirGapped,
        )
        .expect("scene init");
        scene.mutate_stac(|s| {
            s.set_aoi_bbox([8.0, 46.0, 9.0, 47.0], "Test AOI".to_owned());
        });
        assert!(scene.stac().has_aoi());

        let mut panels = UiPanels::new(storage.settings());
        panels.top_bar.omnibar.query = "Zurich".to_owned();
        panels.top_bar.omnibar.popup_open = true;
        panels.stac_dialog_open = true;
        panels.band_math_builder.open = true;
        panels.export_geotiff.open = true;
        panels.inspector.table_search = "parcel".to_owned();
        panels.inspector.table_filter_column = Some("crop".to_owned());
        panels.inspector.table_vector_id = Some(VectorLayerId::from_raw_for_test(7));
        panels.inspector.analytics.selected_layer = Some(LayerId::from_raw_for_test(3));
        panels.inspector.analytics.selected_vector_id = Some(VectorLayerId::from_raw_for_test(7));

        let dialogs = DialogHost::new(Arc::clone(&wakeup));
        let in_flight_seq = dialogs.latest_project_load_seq();

        let mut restore_tracker = SessionRestoreTracker::default();
        let mut deferred_startup_session = Some(WorkspaceSnapshot {
            open_layers: vec![seeded_layer],
            ..WorkspaceSnapshot::default()
        });
        let mut workspace_basemap_override = Some(BasemapSelection::NasaGibsViirs);
        let mut analytics_view = AnalyticsViewConfig {
            choropleth_metric: ChoroplethMetric::Off,
            ref_epoch_pos: Some(2),
            ref_epoch_user_overridden: true,
            ..AnalyticsViewConfig::default()
        };
        let mut geotiff_preview_cache = None;
        let mut click_inspect_anchor = Some(eframe::egui::pos2(120.0, 80.0));
        let mut omnibar_anchor = Some((47.37, 8.54));
        let mut scene_clock_user_set = true;
        let mut had_any_layers = true;
        let mut camera = Camera::at(47.37, 8.54, 15_000.0);

        // Run the exact workspace-reset helper invoked by `reset_to_new_workspace_now`.
        reset_workspace_subsystems(WorkspaceResetTargets {
            scene: &mut scene,
            panels: &mut panels,
            dialogs: &dialogs,
            restore_tracker: &mut restore_tracker,
            deferred_startup_session: &mut deferred_startup_session,
            workspace_basemap_override: &mut workspace_basemap_override,
            analytics_view: &mut analytics_view,
            geotiff_preview_cache: &mut geotiff_preview_cache,
            click_inspect_anchor: &mut click_inspect_anchor,
            omnibar_anchor: &mut omnibar_anchor,
            scene_clock_user_set: &mut scene_clock_user_set,
            had_any_layers: &mut had_any_layers,
            camera: &mut camera,
        });

        assert!(!scene.stac().has_aoi(), "STAC AOI must be cleared");
        assert!(
            scene
                .stac()
                .view_snapshot(&storage.settings().stac)
                .items
                .is_empty(),
            "STAC results must be cleared"
        );
        assert!(
            panels.top_bar.omnibar.query().is_empty() && !panels.top_bar.omnibar.popup_open,
            "Omnibar query and popup must be cleared"
        );
        assert!(!panels.stac_dialog_open);
        assert!(!panels.band_math_builder.open);
        assert!(!panels.export_geotiff.open);
        assert!(panels.inspector.table_search.is_empty());
        assert!(panels.inspector.table_filter_column.is_none());
        assert!(panels.inspector.table_vector_id.is_none());
        assert!(panels.inspector.analytics.selected_layer.is_none());
        assert!(panels.inspector.analytics.selected_vector_id.is_none());
        let def_view = AnalyticsViewConfig::default();
        assert_eq!(analytics_view.choropleth_metric, def_view.choropleth_metric);
        assert_eq!(analytics_view.ref_epoch_pos, None);
        assert!(!analytics_view.ref_epoch_user_overridden);
        assert!(click_inspect_anchor.is_none());
        assert!(omnibar_anchor.is_none());
        assert!(workspace_basemap_override.is_none());
        assert!(!scene_clock_user_set);
        assert!(!had_any_layers);
        assert!(
            deferred_startup_session.is_none(),
            "deferred_startup_session MUST be cleared before persist_session_snapshot"
        );
        assert!(
            dialogs.latest_project_load_seq() > in_flight_seq,
            "in-flight project load sequence must be superseded so late startup loads cannot clobber New Workspace"
        );

        // Because `deferred_startup_session` is now `None`, persisting the empty
        // snapshot writes an empty `session.json` durably to disk!
        let cam_pose = SavedCameraPose::from_camera(&camera);
        let clock_wire = resolve_persisted_scene_clock(
            &scene.scene_clock(),
            &[],
            storage.settings().active_basemap,
            scene_clock_user_set,
        );
        assert!(deferred_startup_session.is_none());
        let _ = storage.mutate_session(|s| {
            s.basemap = None;
            s.open_layers.clear();
            s.open_vectors.clear();
            s.xyz_overlays.clear();
            s.last_camera = Some(cam_pose);
            s.swipe = None;
            s.scene_clock = clock_wire;
        });

        scene.begin_shutdown();
        storage.begin_shutdown();
        scene.close_uploads();
        scene.finish_shutdown();
        storage.finish_shutdown();

        // Reload session.json from disk and verify it is completely empty.
        let mut reloaded = AppStorage::open(wakeup, Some(paths));
        assert!(reloaded.session().open_layers.is_empty());
        assert!(reloaded.session().open_vectors.is_empty());
        assert!(reloaded.session().xyz_overlays.is_empty());
        assert!(reloaded.session().swipe.is_none());
        assert!(reloaded.session().scene_clock.is_none());
        reloaded.begin_shutdown();
        reloaded.finish_shutdown();
    }
}
