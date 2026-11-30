//! Unified `session.json` / `.veldmap.json` snapshot persistence and restored
//! workspace queuing for [`VeldmapApp`].

use std::path::{Path, PathBuf};

use veldmap_core::clock::SceneClock;
use veldmap_storage::wire::SceneClockWire;

use crate::basemap::XyzOverlayOpenSpec;
use crate::display_name_from_path;
use crate::layers::LayerId;
use crate::scene::OpenLayerOutcome;
use crate::stac::{AuthTrust, sanitize_imported_auth_mode};
use crate::storage::project::ProjectFile;
use crate::storage::session::{
    CameraBookmark, SavedCameraPose, SavedLayerEntry, SavedSwipeState, SavedVectorEntry,
    SavedXyzOverlayEntry,
};
use crate::storage::settings::sanitize_imported_xyz_overlay_profile;

use super::VeldmapApp;
use super::restore_requests::build_layer_open_spec;

impl VeldmapApp {
    /// Queue persisted open layers (local rasters, sanitized remote COGs,
    /// `BandMath`, `Timeline`, `DemMosaic`, and `CatalogMosaic`) and vectors
    /// strictly off the UI thread, restoring any persisted [`SceneClock`]
    /// before opening layers so live mosaics and timelines bind to the saved
    /// date and comparison immediately.
    pub(super) fn queue_restored_session(
        &mut self,
        open_layers: Vec<SavedLayerEntry>,
        open_vectors: Vec<SavedVectorEntry>,
        xyz_overlays: Vec<SavedXyzOverlayEntry>,
        swipe: Option<SavedSwipeState>,
        scene_clock: Option<SceneClockWire>,
        trust: AuthTrust,
    ) {
        if let Some(clock_wire) = scene_clock {
            self.scene
                .restore_scene_clock(SceneClock::from(&clock_wire));
            self.clock_anchor_date = self.scene.scene_clock().active_date();
        }
        let xyz_settings = self.storage.settings().xyz.clone();
        for mut saved_xyz in xyz_overlays {
            if trust == AuthTrust::ImportedProject {
                sanitize_imported_xyz_overlay_profile(
                    &saved_xyz.url_template,
                    &mut saved_xyz.profile_name,
                    &xyz_settings,
                );
            }
            self.scene
                .add_xyz_overlay(XyzOverlayOpenSpec::from_saved(&saved_xyz), &xyz_settings);
        }
        self.restore_tracker.begin_session_restore(swipe, trust);
        let indexed_layers: Vec<(Option<usize>, SavedLayerEntry)> = open_layers
            .into_iter()
            .enumerate()
            .map(|(i, e)| (Some(i), e))
            .collect();
        self.queue_restored_entries(indexed_layers, open_vectors, trust);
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
                    let saved_slot = self.restore_tracker.record_opened_layer(layer_idx, id);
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
        if let Some((split_t, left, right)) = self.restore_tracker.try_resolve_pending_swipe()
            && matches!(
                self.active_viewport_tool(),
                super::viewport_input::ViewportToolMode::Navigate
                    | super::viewport_input::ViewportToolMode::Swipe
            )
        {
            self.swipe.restore(split_t, left, right);
        }
    }

    pub(super) fn retry_unavailable_session_layers(&mut self) {
        let trust = self.restore_tracker.auth_trust();
        let (layers, vectors) = self.restore_tracker.take_unavailable_for_retry();
        self.queue_restored_entries(layers, vectors, trust);
    }

    /// Snapshot live + preserved layers, vectors, bookmarks, camera pose,
    /// swipe layout, and [`SceneClock`] into a portable [`ProjectFile`] (ready
    /// for `.veldmap.json` export).
    pub(super) fn build_project_file(&self) -> ProjectFile {
        let (open_layers, open_vectors, swipe) = self.collect_workspace_state();
        let mut project = ProjectFile::default();
        project.open_layers = open_layers;
        project.open_vectors = open_vectors;
        project.xyz_overlays = self.scene.basemap().saved_xyz_overlays();
        project.bookmarks = self.storage.session().bookmarks.clone();
        project.last_camera = Some(SavedCameraPose::from_camera(&self.camera));
        project.swipe = swipe;
        project.scene_clock = Some(SceneClockWire::from(&self.scene.scene_clock()));
        project
    }

    /// Replace the active workspace with a loaded `.veldmap.json` project file,
    /// enforcing imported-project credential trust boundaries and emitting a
    /// single clean `session.json` snapshot.
    pub(super) fn apply_loaded_project(&mut self, mut project: ProjectFile, source_path: &Path) {
        // Downgrade untrusted cross-origin auth modes before queuing or
        // persisting into `session.json`.
        let stac_settings = self.storage.settings().stac.clone();
        let xyz_settings = self.storage.settings().xyz.clone();
        for entry in &mut project.open_layers {
            entry.map_remote_auth_modes(|url, mode| {
                sanitize_imported_auth_mode(url, mode, &stac_settings)
            });
        }
        for entry in &mut project.xyz_overlays {
            sanitize_imported_xyz_overlay_profile(
                &entry.url_template,
                &mut entry.profile_name,
                &xyz_settings,
            );
        }

        // Reset transient tools, UI error/picker state, and in-flight opens
        // cleanly without writing intermediate partial session snapshots.
        self.reset_transient_tools();

        let _ = self.scene.clear_workspace_layers();
        for entry in &project.workspace.xyz_overlays {
            self.scene
                .add_xyz_overlay(XyzOverlayOpenSpec::from_saved(entry), &xyz_settings);
        }
        if let Some(clock_wire) = &project.scene_clock {
            self.scene.restore_scene_clock(SceneClock::from(clock_wire));
            self.clock_anchor_date = self.scene.scene_clock().active_date();
        }
        self.restore_tracker
            .reset_for_project(project.swipe, AuthTrust::ImportedProject);
        if let Some(pose) = project.last_camera {
            self.camera = pose.to_camera();
        }
        let indexed_layers: Vec<(Option<usize>, SavedLayerEntry)> = project
            .workspace
            .open_layers
            .into_iter()
            .enumerate()
            .map(|(i, e)| (Some(i), e))
            .collect();
        self.queue_restored_entries(
            indexed_layers,
            project.workspace.open_vectors,
            AuthTrust::ImportedProject,
        );

        self.commit_workspace_to_session(
            true,
            Some(project.workspace.bookmarks),
            std::slice::from_ref(&source_path.to_path_buf()),
        );
        self.set_status_notice(format!(
            "Loaded project {}",
            display_name_from_path(source_path)
        ));
    }

    fn collect_workspace_state(
        &self,
    ) -> (
        Vec<SavedLayerEntry>,
        Vec<SavedVectorEntry>,
        Option<SavedSwipeState>,
    ) {
        let live_entries: Vec<(LayerId, SavedLayerEntry)> = self
            .scene
            .overlays()
            .saved_entries_iter()
            .map(|(id, entry)| (id, SavedLayerEntry::from_persist(entry)))
            .collect();
        let live_swipe = self.swipe.is_active().then(|| {
            (
                self.swipe.split_t(),
                self.swipe.left_layer(),
                self.swipe.right_layer(),
            )
        });
        let (open_layers, swipe) = self
            .restore_tracker
            .assemble_layers_and_swipe(live_entries, live_swipe);

        let mut open_vectors: Vec<SavedVectorEntry> = self
            .scene
            .vectors()
            .saved_entries_iter()
            .map(|entry| SavedVectorEntry {
                path: entry.path.to_path_buf(),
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
