//! Exclusive viewport tool transitions (`Navigate`, `DrawAoiBox`, `Measure`,
//! `Swipe`), workbench tab management, and Settings modal toggles for
//! [`VeldmapApp`].

use veldmap_core::geo::GeoPoint;

use crate::analytics::AnalyticsMode;
use crate::layers::{
    CatalogMosaicCompareMode, CatalogMosaicEdit, LayerId, LayerSummaryKind, OverlayEdit,
    TimelineCompareMode, TimelineEdit,
};
use crate::measure::{MeasureMode, MeasureSession};
use crate::scene::SceneState;
use crate::stac::StacSession;
use crate::ui::dialogs::settings::SettingsTab;
use crate::ui::inspector::InspectorTab;
use crate::ui::tools::DataToolKind;
use crate::vectors::{VectorEdit, VectorEditTool, VectorFormatKind, VectorLayerId, VectorManager};

use super::VeldmapApp;
use super::swipe::SwipeState;
use super::viewport_input::ViewportToolMode;

/// Return `true` when `id` is a `CatalogMosaic` or `Timeline` currently in a
/// non-swipe dual-epoch comparison mode (`ScalarDiff` or `CrossFade`), so
/// exiting the Swipe curtain preserves `scene_clock.comparison()` during mode
/// switches while clearing it on genuine Swipe dismissal (`Esc` / toolbar).
fn layer_has_non_swipe_comparison(scene: &SceneState, id: LayerId) -> bool {
    scene
        .overlays()
        .layer_summaries_arc()
        .iter()
        .find(|s| s.id == id)
        .is_some_and(|s| match &s.kind {
            LayerSummaryKind::CatalogMosaic(cm) => matches!(
                cm.compare,
                CatalogMosaicCompareMode::ScalarDiff | CatalogMosaicCompareMode::CrossFade { .. }
            ),
            LayerSummaryKind::Timeline(tl) => matches!(
                tl.compare,
                TimelineCompareMode::ScalarDiff { .. } | TimelineCompareMode::CrossFade { .. }
            ),
            _ => false,
        })
}

/// Resolve the initial boundary-editing sub-tool when entering Edit mode on
/// `id`: default to [`VectorEditTool::DrawPolygon`] on 0-feature layers so the
/// analyst can draw immediately instead of landing in `Select / Vertices` with
/// zero selectable features.
fn initial_vector_edit_tool(
    vectors: &VectorManager,
    id: VectorLayerId,
    requested: VectorEditTool,
) -> VectorEditTool {
    if requested == VectorEditTool::SelectAndEdit && vectors.table(id).is_some_and(|t| t.is_empty())
    {
        VectorEditTool::DrawPolygon
    } else {
        requested
    }
}

/// Return `true` when `id` is an untouched 0-feature auto-created `Drawn AOI`
/// layer (no backing file, not dirty, zero features).
fn is_untouched_empty_drawn_aoi(vectors: &VectorManager, id: VectorLayerId) -> bool {
    let Some((path, format, dirty, _name)) = vectors.layer_meta(id) else {
        return false;
    };
    let is_empty = vectors.table(id).is_some_and(|t| t.is_empty());
    format == VectorFormatKind::DrawnAoi && path.as_os_str().is_empty() && !dirty && is_empty
}

/// Exit interactive vector editing and auto-discard an untouched 0-feature
/// auto-created `Drawn AOI` target layer so toggling Edit on/off leaves zero
/// ghost layers behind.
fn stop_editing_and_discard_empty_drawn_aoi(scene: &mut SceneState) {
    if !scene.vector_edit().is_active() {
        return;
    }
    let active_target = scene.vector_edit().target_layer_id();
    scene.stop_editing_vector_layer();
    if let Some(id) = active_target
        && is_untouched_empty_drawn_aoi(scene.vectors(), id)
    {
        let _ = scene.edit_vector(id, VectorEdit::Remove);
    }
}

/// Reset every `CatalogMosaic` and `Timeline` layer back to `Single` compare
/// mode and clear `scene_clock.comparison()`.
pub(super) fn exit_all_temporal_comparisons(scene: &mut SceneState) -> bool {
    let comparing_ids: Vec<(LayerId, bool)> = scene
        .overlays()
        .layer_summaries_arc()
        .iter()
        .filter_map(|s| match &s.kind {
            LayerSummaryKind::CatalogMosaic(cm)
                if !matches!(cm.compare, CatalogMosaicCompareMode::Single) =>
            {
                Some((s.id, true))
            }
            LayerSummaryKind::Timeline(tl)
                if !matches!(tl.compare, TimelineCompareMode::Single) =>
            {
                Some((s.id, false))
            }
            _ => None,
        })
        .collect();
    let mut changed = false;
    for (id, is_catalog) in comparing_ids {
        let edit = if is_catalog {
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
                CatalogMosaicCompareMode::Single,
            ))
        } else {
            OverlayEdit::Timeline(TimelineEdit::SetCompareMode(TimelineCompareMode::Single))
        };
        changed |= scene.edit_overlay(id, edit);
    }
    changed |= scene.clear_scene_clock_comparison();
    changed
}

/// Deactivate intra-layer / between-layer swipe scene state and clear
/// `scene_clock.comparison()` unless the intra-layer target transitioned to a
/// non-swipe dual-epoch mode (`ScalarDiff` / `CrossFade`).
fn deactivate_swipe_scene_state(scene: &mut SceneState, swipe: &mut SwipeState) {
    if let Some(layer_id) = swipe.intra_layer_id() {
        let _ = scene.exit_epoch_swipe_if_active(layer_id);
        if !layer_has_non_swipe_comparison(scene, layer_id) {
            let _ = scene.clear_scene_clock_comparison();
        }
    }
    swipe.deactivate();
}

/// Enter `EditVector` mode targeting an existing vector layer (defaulting to
/// `DrawPolygon` on 0-feature layers) or auto-creating a fresh `Drawn AOI`
/// layer when none exist.
fn enter_edit_vector_mode(scene: &mut SceneState) {
    if scene.vector_edit().is_active() {
        return;
    }
    if let Some(target_id) = scene
        .vector_edit()
        .target_layer_id()
        .filter(|&id| scene.vectors().table(id).is_some())
        .or_else(|| scene.selected_feature().map(|f| f.layer_id))
        .or_else(|| scene.vectors().last_layer_id())
    {
        let initial_tool =
            initial_vector_edit_tool(scene.vectors(), target_id, VectorEditTool::SelectAndEdit);
        scene.start_editing_vector_layer(target_id, initial_tool);
    } else {
        let _ = scene.create_and_edit_vector_layer(VectorEditTool::DrawPolygon);
    }
}

/// Tear down every exclusive viewport interaction tool in scene/swipe/viewport
/// state other than `keep`, clearing `click_inspect_state` whenever entering
/// an exclusive viewport tool (`Measure` / `EditVector` / `Swipe` / `DrawAoiBox`).
/// Returns `true` if an active swipe session was deactivated.
fn teardown_exclusive_scene_tools_except(
    scene: &mut SceneState,
    swipe: &mut SwipeState,
    draw_aoi_active: &mut bool,
    viewport: &mut super::viewport_input::ViewportInteraction,
    restore_tracker: &mut super::restore_tracker::SessionRestoreTracker,
    keep: ViewportToolMode,
) -> bool {
    if keep != ViewportToolMode::Navigate {
        scene.clear_click_inspect();
    }
    if keep != ViewportToolMode::DrawAoiBox {
        *draw_aoi_active = false;
        viewport.cancel_aoi_drag();
        scene.mutate_stac(StacSession::clear_aoi_preview);
    }
    if keep != ViewportToolMode::Measure {
        scene.mutate_measure(|m| m.set_mode(MeasureMode::Off));
    }
    if keep != ViewportToolMode::EditVector && scene.vector_edit().is_active() {
        stop_editing_and_discard_empty_drawn_aoi(scene);
        viewport.cancel_edit_drag();
    }
    if keep != ViewportToolMode::Swipe && swipe.is_active() {
        deactivate_swipe_scene_state(scene, swipe);
        restore_tracker.clear_pending_swipe();
        viewport.cancel_swipe_drag();
        true
    } else {
        false
    }
}

impl VeldmapApp {
    /// Open the unified Settings modal on `tab`, synchronizing the draft when
    /// newly opened, refreshing disk cache statistics, and clearing any stale
    /// disk-cache notice.
    pub(super) fn open_settings_tab(&mut self, tab: SettingsTab) {
        self.panels.settings.open_tab(self.storage.settings(), tab);
        self.storage.maybe_refresh_disk_stats(true);
        self.storage.clear_disk_cache_notice();
    }

    /// Toggle the unified Settings modal open or closed from the toolbar,
    /// preserving the last selected tab when reopening.
    pub(super) fn toggle_settings(&mut self) {
        if self.panels.settings.is_open() {
            self.panels.settings.close();
        } else {
            let tab = self.panels.settings.active_tab();
            self.open_settings_tab(tab);
        }
    }

    /// Currently active exclusive viewport interaction tool.
    pub(super) fn active_viewport_tool(&self) -> ViewportToolMode {
        if self.draw_aoi_active {
            ViewportToolMode::DrawAoiBox
        } else if self.scene.vector_edit().is_active() {
            ViewportToolMode::EditVector
        } else if self.scene.measure().is_active() {
            ViewportToolMode::Measure
        } else if self.swipe.is_active() {
            ViewportToolMode::Swipe
        } else {
            ViewportToolMode::Navigate
        }
    }

    /// Clear AOI box drawing state, active drag, and live preview without
    /// disturbing an unrelated active measurement session.
    pub(super) fn deactivate_draw_aoi(&mut self) {
        self.draw_aoi_active = false;
        self.viewport.cancel_aoi_drag();
        self.scene.mutate_stac(StacSession::clear_aoi_preview);
    }

    /// Tear down every exclusive viewport interaction tool other than `keep`.
    fn teardown_exclusive_tools_except(
        &mut self,
        keep: ViewportToolMode,
        persist_swipe_exit: bool,
    ) {
        let deactivated_swipe = teardown_exclusive_scene_tools_except(
            &mut self.scene,
            &mut self.swipe,
            &mut self.draw_aoi_active,
            &mut self.viewport,
            &mut self.restore_tracker,
            keep,
        );
        if keep != ViewportToolMode::Navigate {
            self.click_inspect_anchor = None;
            self.panels.inspector.analytics.picking_pixel_point = false;
        }
        if keep != ViewportToolMode::EditVector {
            self.panels.vector_editor.attributes_open = false;
        }
        if deactivated_swipe && persist_swipe_exit {
            self.persist_session_snapshot(false, &[]);
        }
    }

    /// Activate zero-extra-VRAM intra-layer `Epoch A <-> B` swipe for
    /// `layer_id`, enforcing mutual exclusion with AOI/Measure/EditVector tools.
    pub(super) fn activate_intra_layer_swipe(&mut self, layer_id: LayerId) {
        self.teardown_exclusive_tools_except(ViewportToolMode::Swipe, false);
        if let Some(prev_id) = self.swipe.intra_layer_id()
            && prev_id != layer_id
        {
            let _ = self.scene.exit_epoch_swipe_if_active(prev_id);
        }
        self.restore_tracker.clear_pending_swipe();
        self.swipe.activate_intra_layer(layer_id);
        let _ = self
            .scene
            .edit_overlay(layer_id, crate::layers::OverlayEdit::SetVisible(true));
    }

    /// Return `true` when Compare Mode is active (either split-screen Swipe
    /// curtain OR dual-epoch `Fade` / `Δ Diff` with pinned `scene_clock` dates).
    pub(super) fn is_compare_mode_active(&self) -> bool {
        if self.swipe.is_active() {
            return true;
        }
        if self.scene.scene_clock().comparison().is_none() {
            return false;
        }
        self.scene
            .overlays()
            .layer_summaries_arc()
            .iter()
            .any(|s| match &s.kind {
                LayerSummaryKind::CatalogMosaic(cm) => {
                    !matches!(cm.compare, CatalogMosaicCompareMode::Single)
                }
                LayerSummaryKind::Timeline(tl) => {
                    !matches!(tl.compare, TimelineCompareMode::Single)
                }
                _ => false,
            })
    }

    /// Hide the split-screen swipe curtain while keeping pinned `Dates` A/B
    /// comparison intact (used when switching `Dates` → `Fade` or `Δ Diff`).
    pub(super) fn deactivate_swipe_curtain_preserving_dates(&mut self) {
        self.swipe.deactivate();
        self.restore_tracker.clear_pending_swipe();
        self.viewport.cancel_swipe_drag();
    }

    /// Exit Compare Mode cleanly across `Layers` Swipe, `Dates` Swipe, `Dates`
    /// Fade, and `Dates` Δ Diff, clearing pinned and suspended comparison dates.
    pub(super) fn exit_compare_mode(&mut self) -> bool {
        let mut changed = self.swipe.is_active();
        self.swipe.deactivate();
        self.restore_tracker.clear_pending_swipe();
        self.viewport.cancel_swipe_drag();
        changed |= exit_all_temporal_comparisons(&mut self.scene);
        self.suspended_compare_dates = None;
        if changed {
            self.persist_session_snapshot(false, &[]);
        }
        changed
    }

    /// Reset transient viewport tools and floating panel/picker errors without
    /// persisting an intermediate `session.json` snapshot.
    pub(super) fn reset_transient_tools(&mut self) {
        self.teardown_exclusive_tools_except(ViewportToolMode::Navigate, false);
        self.panels.vector_editor.invalidate_drafts();
        self.scene.mutate_measure(MeasureSession::clear);
        self.panels.measure.clear_notice();
        self.panels.layers.clear_error();
        self.panels.crs_picker.close();
        self.restore_tracker.clear_pending_swipe();
        self.swipe.reset();
        self.suspended_compare_dates = None;
    }

    /// Single transition point enforcing mutual exclusion between `Navigate`,
    /// `DrawAoiBox`, `Measure`, `EditVector`, and `Swipe` (preserving remembered
    /// `last_active_mode` when `explicit_measure_mode` is `None`).
    pub(super) fn set_viewport_tool(
        &mut self,
        tool: ViewportToolMode,
        explicit_measure_mode: Option<MeasureMode>,
    ) {
        self.teardown_exclusive_tools_except(tool, true);
        match tool {
            ViewportToolMode::Navigate => {
                if self.is_compare_mode_active() {
                    let _ = self.exit_compare_mode();
                }
            }
            ViewportToolMode::DrawAoiBox => {
                self.draw_aoi_active = true;
            }
            ViewportToolMode::EditVector => {
                if !self.scene.vector_edit().is_active() {
                    enter_edit_vector_mode(&mut self.scene);
                    self.panels.vector_editor.invalidate_drafts();
                }
            }
            ViewportToolMode::Measure => match explicit_measure_mode {
                Some(mode) => {
                    self.scene.mutate_measure(|m| m.set_mode(mode));
                }
                None => {
                    if !self.scene.measure().is_active() {
                        self.scene.mutate_measure(MeasureSession::toggle);
                    }
                }
            },
            ViewportToolMode::Swipe => {
                let entries = self.scene.overlays().layer_list_entries();
                if !entries.is_empty() {
                    self.restore_tracker.clear_pending_swipe();
                    // When a single non-drape temporal raster is loaded,
                    // default Tool Rail `Swipe` directly into `Dates A↔B`
                    // Epoch Swipe (with 1-click switch to `Layers / vs Basemap`).
                    let non_drape: Vec<_> =
                        entries.iter().filter(|l| !l.is_terrain_drape).collect();
                    let single_temporal_id = if non_drape.len() == 1 {
                        let candidate = non_drape[0].id;
                        let summaries = self.scene.overlays().layer_summaries_arc();
                        summaries
                            .iter()
                            .find(|s| s.id == candidate)
                            .and_then(|s| match &s.kind {
                                LayerSummaryKind::CatalogMosaic(_) => Some(candidate),
                                LayerSummaryKind::Timeline(tl) if tl.epochs.len() > 1 => {
                                    Some(candidate)
                                }
                                _ => None,
                            })
                    } else {
                        None
                    };
                    if let Some(temporal_id) = single_temporal_id {
                        let _ = self.activate_temporal_epoch_swipe(temporal_id);
                    } else {
                        self.swipe.activate(&entries);
                    }
                    self.persist_session_snapshot(false, &[]);
                }
            }
        }
    }

    /// Toggle the lightweight Boundary Editor window/tool on or off.
    pub(super) fn toggle_vector_editor(&mut self) {
        if self.scene.vector_edit().is_active() {
            self.set_viewport_tool(ViewportToolMode::Navigate, None);
        } else {
            self.set_viewport_tool(ViewportToolMode::EditVector, None);
        }
    }

    /// Open the Boundary Editor on a specific loaded vector layer `id`.
    pub(super) fn start_editing_vector_layer(&mut self, id: VectorLayerId, tool: VectorEditTool) {
        let keep = if self.scene.vector_edit().target_layer_id() == Some(id) {
            ViewportToolMode::EditVector
        } else {
            ViewportToolMode::Navigate
        };
        self.teardown_exclusive_tools_except(keep, true);
        self.scene.clear_click_inspect();
        let effective_tool = initial_vector_edit_tool(self.scene.vectors(), id, tool);
        self.scene.start_editing_vector_layer(id, effective_tool);
        self.panels.vector_editor.invalidate_drafts();
    }

    /// Create a fresh editable boundary layer and immediately open the Boundary
    /// Editor in `tool` mode (e.g. `DrawPolygon`).
    pub(super) fn create_and_edit_vector_layer(&mut self, tool: VectorEditTool) {
        self.teardown_exclusive_tools_except(ViewportToolMode::Navigate, true);
        self.scene.clear_click_inspect();
        let _ = self.scene.create_and_edit_vector_layer(tool);
        self.panels.vector_editor.invalidate_drafts();
    }

    /// Toggle Compare / Split-Screen Swipe mode cleanly via unified transitions.
    pub(super) fn toggle_swipe_tool(&mut self) {
        if self.is_compare_mode_active() {
            let _ = self.exit_compare_mode();
        } else {
            self.set_viewport_tool(ViewportToolMode::Swipe, None);
        }
    }

    /// Enable or disable interactive AOI box drawing, enforcing mutual
    /// exclusion with geodesic measurement, boundary editing, and swipe.
    pub(super) fn set_draw_aoi_active(&mut self, active: bool) {
        if active {
            self.set_viewport_tool(ViewportToolMode::DrawAoiBox, None);
        } else {
            self.deactivate_draw_aoi();
        }
    }

    /// Toggle interactive STAC AOI box drawing on or off.
    pub(super) fn toggle_draw_aoi(&mut self) {
        self.set_draw_aoi_active(!self.draw_aoi_active);
    }

    /// Return `true` when Inspector → Analytics → 1D Pixel has armed direct
    /// map point picking.
    pub(super) fn is_pixel_pick_armed(&self) -> bool {
        self.panels.inspector.open
            && self.panels.inspector.tab == InspectorTab::Analytics
            && self.panels.inspector.analytics.mode == AnalyticsMode::PixelSeries
            && self.panels.inspector.analytics.picking_pixel_point
            && self.panels.inspector.analytics.selected_layer.is_some()
    }

    /// Open the Right Floating Inspector (auto-closing STAC Search so both
    /// right-side docked panels remain mutually exclusive).
    pub(super) fn open_inspector(&mut self) {
        self.close_stac_dialog();
        self.panels.inspector.open = true;
    }

    /// Close the Right Floating Inspector and clear any transient analytics hover
    /// highlight on the globe.
    pub(super) fn close_inspector(&mut self) {
        self.panels.inspector.open = false;
        self.panels.inspector.analytics.picking_pixel_point = false;
        self.scene.mutate_analytics(|a| a.clear_highlight());
    }

    /// Open the Right Inspector in Table mode targeting `layer_id`.
    pub(super) fn open_inspector_table_for_layer(&mut self, layer_id: VectorLayerId) {
        let prev_tab = self.panels.inspector.tab;
        self.open_inspector();
        self.panels.inspector.tab = InspectorTab::Table;
        self.panels.inspector.table_vector_id = Some(layer_id);
        if prev_tab != InspectorTab::Table {
            let _ = self.sync_analytics_choropleth();
        }
    }

    /// Open the Right Inspector in Table mode targeting `feature_ref` and
    /// highlight that feature on the globe.
    pub(super) fn open_inspector_table_for_feature(
        &mut self,
        feature_ref: crate::vectors::FeatureRef,
    ) {
        let _ = self.scene.select_feature(Some(feature_ref));
        self.open_inspector_table_for_layer(feature_ref.layer_id);
    }

    /// Open the Right Inspector in Zonal Analytics mode, optionally targeting
    /// `vector_id`, and sync vector choropleth colors if switching tabs.
    pub(super) fn open_analytics_zonal(&mut self, vector_id: Option<VectorLayerId>) {
        let prev_tab = self.panels.inspector.tab;
        self.open_inspector();
        self.panels.inspector.tab = InspectorTab::Analytics;
        self.panels.inspector.analytics.mode = AnalyticsMode::ZonalAoi;
        if let Some(id) = vector_id {
            self.panels.inspector.analytics.selected_vector_id = Some(id);
        }
        if prev_tab != InspectorTab::Analytics {
            let _ = self.sync_analytics_choropleth();
        }
    }

    /// Open the Right Inspector in 1D Pixel Time-Series mode for
    /// `(layer_id, point)` and kick off the background pixel scan.
    pub(super) fn open_analytics_pixel(&mut self, layer_id: LayerId, point: GeoPoint) {
        let prev_tab = self.panels.inspector.tab;
        self.open_inspector();
        self.panels.inspector.tab = InspectorTab::Analytics;
        self.panels.inspector.analytics.mode = AnalyticsMode::PixelSeries;
        self.panels.inspector.analytics.selected_layer = Some(layer_id);
        let layer_summaries = self.scene.overlays().layer_summaries_arc();
        let layers = self.scene.overlays().layer_list_entries();
        self.panels
            .inspector
            .analytics
            .reconcile_layers(&layer_summaries, &layers);
        let metric = self.panels.inspector.analytics.metric;
        if prev_tab != InspectorTab::Analytics {
            let _ = self.sync_analytics_choropleth();
        }
        if let Err(err) = self.scene.start_pixel_analytics(layer_id, point, metric) {
            self.set_status_notice(err);
        }
    }

    /// Open the Float32 GeoTIFF export modal, keeping an in-flight export
    /// progress view intact or pre-selecting `preferred_layer` (defaulting to
    /// the topmost visible analytical optical/scalar raster over DEMs).
    pub(super) fn open_export_geotiff(&mut self, preferred_layer: Option<LayerId>) {
        if self.scene.geotiff_export().progress().is_some() {
            self.panels.export_geotiff.open = true;
        } else {
            let aois = self.scene.vectors().polygon_aoi_options();
            let summaries = self.scene.overlays().layer_summaries_arc();
            let entries = self.scene.overlays().layer_list_entries();
            let target_layer = preferred_layer.or_else(|| {
                crate::ui::dialogs::export_geotiff::preferred_default_geotiff_layer(
                    &summaries, &entries,
                )
            });
            self.scene.clear_geotiff_export_outcome();
            self.panels
                .export_geotiff
                .open_for_layer(target_layer, &aois);
        }
    }

    /// Toggle geodesic measurement mode while preserving
    /// [`MeasureSession`]'s remembered `last_active_mode`.
    pub(super) fn toggle_measure_tool(&mut self) {
        if self.scene.measure().is_active() {
            self.set_viewport_tool(ViewportToolMode::Navigate, None);
        } else {
            self.set_viewport_tool(ViewportToolMode::Measure, None);
        }
    }

    /// Set geodesic measurement mode explicitly (`Distance`, `Area`, or `Off`),
    /// enforcing mutual exclusion with AOI box drawing and swipe.
    pub(super) fn set_measure_mode(&mut self, mode: MeasureMode) {
        if mode == MeasureMode::Off {
            self.set_viewport_tool(ViewportToolMode::Navigate, None);
        } else {
            self.set_viewport_tool(ViewportToolMode::Measure, Some(mode));
        }
    }

    /// Clear transient Cloud/STAC interaction modes (AOI drag, live drag
    /// preview, hovered footprint highlight, and search footprint overlays)
    /// whenever closing the STAC panel so orbit navigation and globe overlays
    /// never stick.
    pub(super) fn cleanup_stac_transient_modes(&mut self) {
        self.deactivate_draw_aoi();
        self.scene.mutate_stac(|s| {
            let _ = s.set_hovered(None);
            let _ = s.clear_results();
        });
    }

    pub(super) fn open_layers_panel(&mut self) {
        self.panels.layers_open = true;
    }

    pub(super) fn close_layers_panel(&mut self) {
        self.panels.layers_open = false;
    }

    pub(super) fn toggle_layers_panel(&mut self) {
        if self.panels.layers_open {
            self.close_layers_panel();
        } else {
            self.panels.layers_open = true;
        }
    }

    pub(super) fn open_data_tool(&mut self, tool: DataToolKind) {
        match tool {
            DataToolKind::StacSearch => {
                self.close_inspector();
                self.panels.stac_dialog_open = true;
            }
            DataToolKind::BandMathBuilder => {
                self.panels.band_math_builder.open = true;
            }
        }
    }

    pub(super) fn close_stac_dialog(&mut self) {
        if self.panels.stac_dialog_open {
            self.panels.stac_dialog_open = false;
            self.cleanup_stac_transient_modes();
        }
    }

    pub(super) fn close_band_math_dialog(&mut self) {
        self.panels.band_math_builder.open = false;
        self.panels.band_math_builder.clear_error();
    }
}

#[cfg(test)]
mod tool_state_contract_tests {
    use std::sync::Arc;

    use veldmap_core::budget::MemoryBudget;
    use veldmap_core::clock::UtcDate;
    use veldmap_core::geo::GeoPoint;
    use veldmap_core::sync::Wakeup;
    use veldmap_storage::StoragePaths;
    use veldmap_storage::test_support::TestTempDir;

    use crate::app::restore_tracker::SessionRestoreTracker;
    use crate::app::swipe::SwipeState;
    use crate::app::viewport_input::{ViewportInteraction, ViewportToolMode};
    use crate::layers::{
        CatalogMosaicCompareMode, CatalogMosaicEdit, CatalogMosaicLens, CatalogMosaicOpenRequest,
        OverlayEdit,
    };
    use crate::scene::{OfflinePolicy, SceneState};
    use crate::storage::AppStorage;
    use crate::vectors::VectorEditTool;

    use super::{
        deactivate_swipe_scene_state, enter_edit_vector_mode, initial_vector_edit_tool,
        stop_editing_and_discard_empty_drawn_aoi, teardown_exclusive_scene_tools_except,
    };

    struct TestSceneHarness {
        _dir: TestTempDir,
        storage: AppStorage,
        scene: SceneState,
    }

    impl TestSceneHarness {
        fn new(label: &str) -> Self {
            let dir = TestTempDir::new(label);
            let paths = StoragePaths::with_root(dir.path());
            let wakeup: Wakeup = Arc::new(|| {});
            let storage = AppStorage::open(Arc::clone(&wakeup), Some(paths));
            let budget = MemoryBudget::default();
            let scene = SceneState::new(
                storage.settings().basemap_config(),
                None,
                storage.disk_cache(),
                storage.catalog_cache(),
                wakeup,
                &budget,
                OfflinePolicy::AirGapped,
            )
            .expect("test scene init");
            Self {
                _dir: dir,
                storage,
                scene,
            }
        }
    }

    impl Drop for TestSceneHarness {
        fn drop(&mut self) {
            self.scene.begin_shutdown();
            self.storage.begin_shutdown();
            self.scene.close_uploads();
            self.scene.finish_shutdown();
            self.storage.finish_shutdown();
        }
    }

    #[test]
    fn deactivate_swipe_clears_scene_clock_comparison_but_preserves_scalar_diff() {
        let mut h = TestSceneHarness::new("tools-swipe-comparison");
        let layer_id = h
            .scene
            .open_catalog_mosaic(CatalogMosaicOpenRequest {
                lens: CatalogMosaicLens::analytical("ndvi"),
                ..CatalogMosaicOpenRequest::default()
            })
            .expect("open catalog mosaic");

        let d_a = UtcDate::new(2024, 6, 1).expect("d_a");
        let d_b = UtcDate::new(2024, 7, 1).expect("d_b");
        assert!(h.scene.pin_scene_clock_comparison(d_a, d_b));
        assert!(h.scene.edit_overlay(
            layer_id,
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
                CatalogMosaicCompareMode::EpochSwipe
            )),
        ));
        let mut swipe = SwipeState::default();
        swipe.activate_intra_layer(layer_id);

        // Exiting Swipe via Esc / toolbar clears scene_clock.comparison() so Compare A↔B is never stranded.
        deactivate_swipe_scene_state(&mut h.scene, &mut swipe);
        assert!(!swipe.is_active());
        assert_eq!(
            h.scene.scene_clock().comparison(),
            None,
            "exiting EpochSwipe must clear scene_clock.comparison()"
        );

        // Transitioning from EpochSwipe -> ScalarDiff before deactivating Swipe must preserve comparison.
        assert!(h.scene.pin_scene_clock_comparison(d_a, d_b));
        assert!(h.scene.edit_overlay(
            layer_id,
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
                CatalogMosaicCompareMode::EpochSwipe
            )),
        ));
        swipe.activate_intra_layer(layer_id);
        assert!(h.scene.edit_overlay(
            layer_id,
            OverlayEdit::CatalogMosaic(CatalogMosaicEdit::SetCompareMode(
                CatalogMosaicCompareMode::ScalarDiff
            )),
        ));
        deactivate_swipe_scene_state(&mut h.scene, &mut swipe);
        assert!(!swipe.is_active());
        assert!(
            h.scene.scene_clock().comparison().is_some(),
            "switching from EpochSwipe to ScalarDiff must preserve scene_clock.comparison()"
        );
    }

    #[test]
    fn teardown_exclusive_tools_clears_click_inspect_state_when_entering_exclusive_tool() {
        let mut h = TestSceneHarness::new("tools-clear-inspect");
        let mut swipe = SwipeState::default();
        let mut draw_aoi_active = false;
        let mut viewport = ViewportInteraction::default();
        let mut restore_tracker = SessionRestoreTracker::default();

        for tool in [
            ViewportToolMode::Measure,
            ViewportToolMode::EditVector,
            ViewportToolMode::Swipe,
            ViewportToolMode::DrawAoiBox,
        ] {
            h.scene
                .start_click_inspect(GeoPoint::new(47.2, 39.7), 100.0, None);
            assert!(h.scene.click_inspect_state().is_some());

            let _ = teardown_exclusive_scene_tools_except(
                &mut h.scene,
                &mut swipe,
                &mut draw_aoi_active,
                &mut viewport,
                &mut restore_tracker,
                tool,
            );
            assert!(
                h.scene.click_inspect_state().is_none(),
                "entering exclusive tool {tool:?} must clear click_inspect_state"
            );
        }
    }

    #[test]
    fn edit_mode_defaults_to_draw_polygon_on_empty_layer_and_discards_untouched_drawn_aoi() {
        let mut h = TestSceneHarness::new("tools-edit-empty-aoi");
        assert_eq!(h.scene.vectors().len(), 0);

        // 1. Entering Edit with no vector layers auto-creates a Drawn AOI in DrawPolygon mode.
        enter_edit_vector_mode(&mut h.scene);
        assert!(h.scene.vector_edit().is_active());
        assert_eq!(h.scene.vector_edit().tool(), VectorEditTool::DrawPolygon);
        assert_eq!(h.scene.vectors().len(), 1);

        // 2. Exiting Edit without drawing any feature auto-discards the ghost Drawn AOI.
        stop_editing_and_discard_empty_drawn_aoi(&mut h.scene);
        assert!(!h.scene.vector_edit().is_active());
        assert_eq!(
            h.scene.vectors().len(),
            0,
            "exiting Edit without drawing must leave zero ghost Drawn AOI layers behind"
        );

        // 3. Re-entering Edit and drawing a real polygon retains the layer on exit,
        //    and re-entering Edit on that non-empty layer defaults to SelectAndEdit.
        enter_edit_vector_mode(&mut h.scene);
        let id = h
            .scene
            .vector_edit()
            .target_layer_id()
            .expect("auto-created target id");
        let _ = h.scene.mutate_vector_edit(|ed, vecs| {
            ed.handle_map_click(GeoPoint::new(47.0, 39.0), [0.0, 0.0], 100.0, &[], vecs);
            ed.handle_map_click(GeoPoint::new(47.1, 39.0), [10.0, 0.0], 100.0, &[], vecs);
            ed.handle_map_click(GeoPoint::new(47.1, 39.1), [10.0, 10.0], 100.0, &[], vecs);
            ed.finish_draft(vecs)
        });
        stop_editing_and_discard_empty_drawn_aoi(&mut h.scene);
        assert_eq!(
            h.scene.vectors().len(),
            1,
            "Drawn AOI with drawn polygon must be retained on Edit exit"
        );
        assert_eq!(
            initial_vector_edit_tool(h.scene.vectors(), id, VectorEditTool::SelectAndEdit),
            VectorEditTool::SelectAndEdit
        );

        // 4. Entering Edit on an existing 0-feature vector layer defaults to DrawPolygon.
        let empty_id = h
            .scene
            .create_and_edit_vector_layer(VectorEditTool::SelectAndEdit);
        h.scene.stop_editing_vector_layer();
        assert_eq!(
            initial_vector_edit_tool(h.scene.vectors(), empty_id, VectorEditTool::SelectAndEdit),
            VectorEditTool::DrawPolygon
        );
        enter_edit_vector_mode(&mut h.scene);
        assert_eq!(h.scene.vector_edit().tool(), VectorEditTool::DrawPolygon);
    }

    #[test]
    fn edit_exit_preserves_zero_feature_geojson_and_dirty_drawn_aoi_layers() {
        use crate::vectors::VectorFormatKind;

        let mut h = TestSceneHarness::new("tools-edit-preserve-non-ghosts");

        // 1. A 0-feature file-backed GeoJSON layer must default to DrawPolygon on
        //    entry AND must NOT be discarded on Edit exit.
        let geojson_id = h
            .scene
            .create_and_edit_vector_layer(VectorEditTool::DrawPolygon);
        let geojson_path = h._dir.path().join("empty_parcels.geojson");
        assert!(h.scene.mutate_vector_edit(|_, vecs| {
            vecs.mark_layer_saved(geojson_id, geojson_path, VectorFormatKind::GeoJson, true)
        }));
        stop_editing_and_discard_empty_drawn_aoi(&mut h.scene);
        assert_eq!(
            h.scene.vectors().len(),
            1,
            "0-feature GeoJSON file layer must NOT be auto-discarded on Edit exit"
        );
        assert!(
            h.scene
                .vectors()
                .table(geojson_id)
                .is_some_and(|t| t.is_empty())
        );
        assert_eq!(
            initial_vector_edit_tool(h.scene.vectors(), geojson_id, VectorEditTool::SelectAndEdit),
            VectorEditTool::DrawPolygon
        );

        // 2. A 0-feature dirty DrawnAoi (user drew a feature and then deleted it,
        //    leaving feature_count == 0 with dirty == true) must NOT be discarded on Edit exit.
        let dirty_id = h
            .scene
            .create_and_edit_vector_layer(VectorEditTool::DrawPolygon);
        let _ = h.scene.mutate_vector_edit(|ed, vecs| {
            ed.handle_map_click(GeoPoint::new(47.0, 39.0), [0.0, 0.0], 100.0, &[], vecs);
            ed.handle_map_click(GeoPoint::new(47.1, 39.0), [10.0, 0.0], 100.0, &[], vecs);
            ed.handle_map_click(GeoPoint::new(47.1, 39.1), [10.0, 10.0], 100.0, &[], vecs);
            let _ = ed.finish_draft(vecs);
            ed.delete_selected_feature(vecs)
        });
        assert!(h.scene.vectors().is_layer_dirty(dirty_id));
        assert!(
            h.scene
                .vectors()
                .table(dirty_id)
                .is_some_and(|t| t.is_empty())
        );
        stop_editing_and_discard_empty_drawn_aoi(&mut h.scene);
        assert_eq!(
            h.scene.vectors().len(),
            2,
            "0-feature dirty DrawnAoi must NOT be auto-discarded on Edit exit"
        );
        assert!(h.scene.vectors().table(dirty_id).is_some());
    }
}
