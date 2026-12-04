//! Unified `session.json` / `.veldmap.json` snapshot persistence and restored
//! workspace queuing for [`VeldmapApp`].

use std::path::{Path, PathBuf};

use veldmap_core::clock::SceneClock;
use veldmap_storage::wire::SceneClockWire;

use crate::analytics::{
    AnalyticsResult, ChoroplethMetric, DEFAULT_ANALYTICS_CHOROPLETH_ALPHA,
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

use super::VeldmapApp;
use super::close_guard::PendingDestructiveAction;
use super::restore_requests::build_layer_open_spec;

enum RestoreTrackerMode {
    SessionRestore,
    ReplaceProject,
}

impl VeldmapApp {
    /// Clear any ephemeral workspace basemap override, update persisted
    /// `active_basemap`, sync `SceneState`, and mirror the resolved selection
    /// back into the Settings modal draft.
    pub(super) fn apply_active_basemap(&mut self, selection: BasemapSelection) -> bool {
        let mut changed = super::apply_explicit_basemap_selection(
            &mut self.storage,
            &mut self.workspace_basemap_override,
            &mut self.panels.settings,
            selection,
        );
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
        let _ = self.sync_scene_settings();
        if let Some(clock_wire) = workspace.scene_clock {
            self.scene
                .restore_scene_clock(SceneClock::from(&clock_wire));
        }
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
            let restore_id = self.restore_tracker.alloc_restore_id();
            match self
                .scene
                .begin_open_vector(crate::vectors::OpenVectorRequest {
                    path: &saved_vec.path,
                    layer_name: saved_vec.layer_name.as_deref(),
                    fly_to: false,
                    visible: saved_vec.visible,
                    opacity: saved_vec.opacity,
                    outline_only: saved_vec.outline_only,
                    style: saved_vec.style.clone(),
                    restore_id: Some(restore_id),
                }) {
                Ok(()) => self.restore_tracker.push_vector(restore_id, saved_vec),
                Err(err) => self
                    .restore_tracker
                    .record_unavailable_vector(saved_vec, err),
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
        WorkspaceSnapshot {
            basemap: Some(self.effective_basemap()),
            open_layers,
            open_vectors,
            xyz_overlays: self.scene.basemap().saved_xyz_overlays(),
            bookmarks: self.storage.session().bookmarks.clone(),
            last_camera,
            swipe,
            scene_clock: Some(SceneClockWire::from(&self.scene.scene_clock())),
        }
    }

    /// Snapshot live + preserved workspace state into a portable
    /// [`ProjectFile`] (ready for `.veldmap.json` export).
    pub(super) fn build_project_file(&self) -> ProjectFile {
        ProjectFile::from_workspace(self.build_workspace_snapshot(true))
    }

    /// Return `true` when any loaded vector layer has unsaved boundary edits
    /// or is an unsaved `DrawnAoi` excluded from `session.json` / `.veldmap.json`
    /// persistence until saved to disk.
    pub(super) fn has_unsaved_vector_edits(&self) -> bool {
        self.scene.vectors().has_dirty_layers() || self.scene.vectors().has_unsaved_drawn_aoi()
    }

    /// Replace the active workspace with a loaded `.veldmap.json` project file,
    /// intercepting via [`super::close_guard::CloseGuard`] when unsaved boundary edits exist.
    pub(super) fn apply_loaded_project(&mut self, project: ProjectFile, source_path: &Path) {
        let is_dirty = self.scene.vectors().has_dirty_layers();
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
        self.commit_workspace_to_session(true, Some(bookmarks), recent_paths);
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
        let (mut open_layers, mut swipe) = self
            .restore_tracker
            .assemble_layers_and_swipe(live_entries, live_swipe);
        assign_stable_layer_ids(&mut open_layers, swipe.as_mut());

        let mut open_vectors: Vec<SavedVectorEntry> = self
            .scene
            .vectors()
            .saved_entries_iter()
            .map(|entry| SavedVectorEntry {
                path: entry.path.to_path_buf(),
                layer_name: entry.layer_name.map(str::to_owned),
                visible: entry.visible,
                opacity: entry.opacity,
                outline_only: entry.outline_only,
                style: entry.style.clone(),
            })
            .collect();
        open_vectors.extend(self.restore_tracker.preserved_vectors().cloned());

        (open_layers, open_vectors, swipe)
    }

    fn commit_workspace_to_session(
        &mut self,
        include_camera: bool,
        replace_bookmarks: Option<Vec<CameraBookmark>>,
        recent_paths: &[PathBuf],
    ) {
        let (open_layers, open_vectors, swipe) = self.collect_workspace_state();
        let cam_pose = if include_camera {
            Some(SavedCameraPose::from_camera(&self.camera))
        } else {
            self.storage.session().last_camera
        };
        let scene_clock = Some(SceneClockWire::from(&self.scene.scene_clock()));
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
            s.last_camera = cam_pose;
            s.swipe = swipe;
            s.scene_clock = scene_clock;
            for path in recent_paths {
                s.record_recent_file(path);
            }
        });
    }

    pub(super) fn persist_session_snapshot(
        &mut self,
        include_camera: bool,
        newly_opened: &[PathBuf],
    ) {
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
        self.commit_workspace_to_session(include_camera, None, newly_opened);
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
