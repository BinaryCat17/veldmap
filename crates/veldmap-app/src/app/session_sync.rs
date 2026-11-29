//! Unified `session.json` / `.veldmap.json` snapshot persistence and restored
//! workspace queuing for [`VeldmapApp`].

use std::path::{Path, PathBuf};

use crate::display_name_from_path;
use crate::layers::LayerId;
use crate::stac::{AuthTrust, sanitize_imported_auth_mode};
use crate::storage::project::ProjectFile;
use crate::storage::session::{
    CameraBookmark, SavedCameraPose, SavedLayerEntry, SavedSwipeState, SavedVectorEntry,
};

use super::VeldmapApp;
use super::restore_requests::{
    build_dem_mosaic_open_request, build_local_open_request, build_remote_band_math_request,
    build_remote_cog_request, build_timeline_open_request,
};

impl VeldmapApp {
    /// Queue persisted open layers (local rasters, sanitized remote COGs, and
    /// heterogeneous `BandMath` / `Timeline` recipes) and vectors strictly off
    /// the UI thread.
    pub(super) fn queue_restored_session(
        &mut self,
        open_layers: Vec<SavedLayerEntry>,
        open_vectors: Vec<SavedVectorEntry>,
        swipe: Option<SavedSwipeState>,
        trust: AuthTrust,
    ) {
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
            let (restore_id, res) = match &saved {
                SavedLayerEntry::LocalRaster(entry) => {
                    let restore_id = self.restore_tracker.alloc_restore_id();
                    let res = self
                        .scene
                        .begin_open_overlay(build_local_open_request(entry, restore_id));
                    (restore_id, res)
                }
                SavedLayerEntry::RemoteCog(entry) => {
                    let restore_id = self.restore_tracker.alloc_restore_id();
                    let res = self.scene.begin_open_remote_cog(build_remote_cog_request(
                        entry,
                        restore_id,
                        trust,
                        &stac_settings,
                    ));
                    (restore_id, res)
                }
                SavedLayerEntry::BandMath(entry) => {
                    let restore_id = self.restore_tracker.alloc_restore_id();
                    let res =
                        self.scene
                            .begin_open_remote_band_math(build_remote_band_math_request(
                                entry,
                                restore_id,
                                trust,
                                &stac_settings,
                            ));
                    (restore_id, res)
                }
                SavedLayerEntry::Timeline(entry) => {
                    let req = build_timeline_open_request(entry, trust, &stac_settings);
                    match self.scene.open_timeline(req) {
                        Ok(id) => {
                            let saved_slot =
                                self.restore_tracker.record_opened_layer(layer_idx, id);
                            self.place_restored_layer_in_order(id, saved_slot);
                        }
                        Err(err) => {
                            self.restore_tracker
                                .record_unavailable_layer(layer_idx, saved, err);
                        }
                    }
                    continue;
                }
                SavedLayerEntry::DemMosaic(entry) => {
                    let req = build_dem_mosaic_open_request(entry);
                    match self.scene.open_dem_mosaic(req) {
                        Ok(id) => {
                            let saved_slot =
                                self.restore_tracker.record_opened_layer(layer_idx, id);
                            self.place_restored_layer_in_order(id, saved_slot);
                        }
                        Err(err) => {
                            self.restore_tracker
                                .record_unavailable_layer(layer_idx, saved, err);
                        }
                    }
                    continue;
                }
            };
            match res {
                Ok(()) => self
                    .restore_tracker
                    .push_layer(restore_id, layer_idx, saved),
                Err(err) => self
                    .restore_tracker
                    .record_unavailable_layer(layer_idx, saved, err),
            }
        }

        for saved_vec in open_vectors {
            let restore_id = self.restore_tracker.alloc_restore_id();
            match self.scene.begin_open_vector(
                &saved_vec.path,
                false,
                saved_vec.visible,
                saved_vec.opacity,
                saved_vec.outline_only,
                Some(restore_id),
            ) {
                Ok(()) => self.restore_tracker.push_vector(restore_id, saved_vec),
                Err(err) => self
                    .restore_tracker
                    .record_unavailable_vector(saved_vec, err),
            }
        }
        // Synchronously restored `Timeline` and `DemMosaic` layers may
        // immediately satisfy a restored split-screen swipe layout without
        // emitting a deferred event.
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

    /// Snapshot live + preserved layers, vectors, bookmarks, camera pose, and
    /// swipe layout into a portable [`ProjectFile`] (ready for `.veldmap.json`
    /// export).
    pub(super) fn build_project_file(&self) -> ProjectFile {
        let (open_layers, open_vectors, swipe) = self.collect_workspace_state();
        let mut project = ProjectFile::default();
        project.open_layers = open_layers;
        project.open_vectors = open_vectors;
        project.bookmarks = self.storage.session().bookmarks.clone();
        project.last_camera = Some(SavedCameraPose::from_camera(&self.camera));
        project.swipe = swipe;
        project
    }

    /// Replace the active workspace with a loaded `.veldmap.json` project file,
    /// enforcing imported-project credential trust boundaries and emitting a
    /// single clean `session.json` snapshot.
    pub(super) fn apply_loaded_project(&mut self, mut project: ProjectFile, source_path: &Path) {
        // Downgrade untrusted cross-origin auth modes before queuing or
        // persisting into `session.json`.
        let stac_settings = self.storage.settings().stac.clone();
        for entry in &mut project.open_layers {
            entry.map_remote_auth_modes(|url, mode| {
                sanitize_imported_auth_mode(url, mode, &stac_settings)
            });
        }

        // Reset transient tools, UI error/picker state, and in-flight opens
        // cleanly without writing intermediate partial session snapshots.
        self.reset_transient_tools();

        let _ = self.scene.clear_workspace_layers();
        self.restore_tracker
            .reset_for_project(project.swipe, AuthTrust::ImportedProject);
        if let Some(pose) = project.last_camera {
            self.camera = pose.to_camera();
        }
        let indexed_layers: Vec<(Option<usize>, SavedLayerEntry)> = project
            .open_layers
            .into_iter()
            .enumerate()
            .map(|(i, e)| (Some(i), e))
            .collect();
        self.queue_restored_entries(
            indexed_layers,
            project.open_vectors,
            AuthTrust::ImportedProject,
        );

        self.commit_workspace_to_session(
            true,
            Some(project.bookmarks),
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
        let _ = self.storage.mutate_session(|s| {
            s.open_layers = open_layers;
            s.open_vectors = open_vectors;
            if let Some(bookmarks) = replace_bookmarks {
                s.bookmarks = bookmarks;
            }
            s.last_camera = cam_pose;
            s.swipe = swipe;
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
