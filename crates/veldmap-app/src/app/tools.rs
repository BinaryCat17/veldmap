//! Exclusive viewport tool transitions (`Navigate`, `DrawAoiBox`, `Measure`,
//! `Swipe`), workbench tab management, and Settings modal toggles for
//! [`VeldmapApp`].

use crate::measure::{MeasureMode, MeasureSession};
use crate::stac::StacSession;
use crate::ui::eo_tools::EoToolKind;
use crate::ui::settings::SettingsTab;
use crate::vectors::{VectorEditTool, VectorLayerId};

use super::VeldmapApp;
use super::viewport_input::ViewportToolMode;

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
        if self.panels.draw_aoi_active {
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
        self.panels.draw_aoi_active = false;
        self.viewport.cancel_aoi_drag();
        self.scene.mutate_stac(StacSession::clear_aoi_preview);
    }

    /// Activate zero-extra-VRAM intra-layer `Epoch A <-> B` swipe for
    /// `layer_id`, enforcing mutual exclusion with AOI/Measure tools.
    pub(super) fn activate_intra_layer_swipe(&mut self, layer_id: crate::layers::LayerId) {
        self.deactivate_draw_aoi();
        self.scene.stop_editing_vector_layer();
        self.viewport.cancel_edit_drag();
        self.scene.mutate_measure(|m| m.set_mode(MeasureMode::Off));
        self.restore_tracker.clear_pending_swipe();
        self.swipe.activate_intra_layer(layer_id);
        let _ = self
            .scene
            .edit_overlay(layer_id, crate::layers::OverlayEdit::SetVisible(true));
    }

    /// Deactivate split-screen swipe UI and drag state without writing
    /// `session.json`.
    fn deactivate_swipe_ui(&mut self) {
        if let Some(layer_id) = self.swipe.intra_layer_id() {
            let _ = self.scene.exit_epoch_swipe_if_active(layer_id);
        }
        self.swipe.deactivate();
        self.restore_tracker.clear_pending_swipe();
        self.viewport.cancel_swipe_drag();
        self.viewport.set_swipe_bar_rect(None);
    }

    /// Reset transient viewport tools and floating panel/picker errors without
    /// persisting an intermediate `session.json` snapshot.
    pub(super) fn reset_transient_tools(&mut self) {
        self.deactivate_draw_aoi();
        self.scene.stop_editing_vector_layer();
        self.viewport.cancel_edit_drag();
        self.panels.vector_editor.invalidate_drafts();
        self.scene.mutate_measure(|m| {
            m.clear();
            m.set_mode(MeasureMode::Off);
        });
        self.panels.measure.clear_notice();
        self.panels.layers.clear_error();
        self.panels.crs_picker.close();
        self.deactivate_swipe_ui();
        self.swipe.reset();
    }

    /// Single transition point enforcing mutual exclusion between `Navigate`,
    /// `DrawAoiBox`, `Measure`, `EditVector`, and `Swipe` (preserving remembered
    /// `last_active_mode` when `explicit_measure_mode` is `None`).
    pub(super) fn set_viewport_tool(
        &mut self,
        tool: ViewportToolMode,
        explicit_measure_mode: Option<MeasureMode>,
    ) {
        if tool != ViewportToolMode::DrawAoiBox {
            self.deactivate_draw_aoi();
        }
        if tool != ViewportToolMode::Measure {
            self.scene.mutate_measure(|m| m.set_mode(MeasureMode::Off));
        }
        if tool != ViewportToolMode::EditVector && self.scene.vector_edit().is_active() {
            self.scene.stop_editing_vector_layer();
            self.viewport.cancel_edit_drag();
        }
        if tool != ViewportToolMode::Swipe && self.swipe.is_active() {
            self.deactivate_swipe_ui();
            self.persist_session_snapshot(false, &[]);
        }
        match tool {
            ViewportToolMode::Navigate => {}
            ViewportToolMode::DrawAoiBox => {
                self.panels.draw_aoi_active = true;
            }
            ViewportToolMode::EditVector => {
                if !self.scene.vector_edit().is_active() {
                    if let Some(target_id) = self
                        .scene
                        .vector_edit()
                        .target_layer_id()
                        .filter(|&id| self.scene.vectors().table(id).is_some())
                        .or_else(|| self.scene.selected_feature().map(|f| f.layer_id))
                        .or_else(|| self.scene.vectors().last_layer_id())
                    {
                        self.scene
                            .start_editing_vector_layer(target_id, VectorEditTool::SelectAndEdit);
                    } else {
                        let _ = self
                            .scene
                            .create_and_edit_vector_layer(VectorEditTool::DrawPolygon);
                    }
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
                    self.swipe.activate(&entries);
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
        self.set_viewport_tool(ViewportToolMode::Navigate, None);
        self.scene.start_editing_vector_layer(id, tool);
        self.panels.vector_editor.invalidate_drafts();
    }

    /// Create a fresh editable boundary layer and immediately open the Boundary
    /// Editor in `tool` mode (e.g. `DrawPolygon`).
    pub(super) fn create_and_edit_vector_layer(&mut self, tool: VectorEditTool) {
        self.set_viewport_tool(ViewportToolMode::Navigate, None);
        let _ = self.scene.create_and_edit_vector_layer(tool);
        self.panels.vector_editor.invalidate_drafts();
    }

    /// Toggle split-screen swipe mode cleanly via unified tool transitions.
    pub(super) fn toggle_swipe_tool(&mut self) {
        if self.swipe.is_active() {
            self.set_viewport_tool(ViewportToolMode::Navigate, None);
        } else {
            self.set_viewport_tool(ViewportToolMode::Swipe, None);
        }
    }

    /// Enable or disable interactive AOI box drawing, enforcing mutual
    /// exclusion with geodesic measurement and swipe.
    pub(super) fn set_draw_aoi_active(&mut self, active: bool) {
        if active {
            self.set_viewport_tool(ViewportToolMode::DrawAoiBox, None);
        } else {
            self.deactivate_draw_aoi();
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
    /// preview, hovered footprint highlight) whenever leaving the STAC browser
    /// or closing EO Tools so orbit navigation and highlights never stick.
    pub(super) fn cleanup_stac_transient_modes(&mut self) {
        self.deactivate_draw_aoi();
        self.scene.mutate_stac(|s| s.set_hovered(None));
    }

    pub(super) fn open_sidebar(&mut self) {
        self.panels.sidebar_open = true;
    }

    pub(super) fn close_sidebar(&mut self) {
        self.panels.sidebar_open = false;
    }

    pub(super) fn toggle_sidebar(&mut self) {
        if self.panels.sidebar_open {
            self.close_sidebar();
        } else {
            self.panels.sidebar_open = true;
        }
    }

    pub(super) fn open_eo_tool(&mut self, tool: EoToolKind) {
        let leaving_stac = self.panels.eo_tools.is_tool_open(EoToolKind::StacBrowser)
            && tool != EoToolKind::StacBrowser;
        self.panels.eo_tools.open_tool(tool);
        if leaving_stac {
            self.cleanup_stac_transient_modes();
        }
    }

    pub(super) fn toggle_eo_tool(&mut self, tool: EoToolKind) {
        if self.panels.eo_tools.is_tool_open(tool) {
            self.close_eo_tools();
        } else {
            self.open_eo_tool(tool);
        }
    }

    pub(super) fn open_band_math_builder_for_recipe(&mut self, recipe_id: &str) {
        let leaving_stac = self.panels.eo_tools.is_tool_open(EoToolKind::StacBrowser);
        self.panels.layers.select_band_math_recipe(recipe_id);
        if recipe_id.eq_ignore_ascii_case("chm") {
            self.panels.eo_tools.open_chm_builder();
        } else {
            self.panels.eo_tools.open_tool(EoToolKind::BandMathBuilder);
        }
        if leaving_stac {
            self.cleanup_stac_transient_modes();
        }
    }

    pub(super) fn close_eo_tools(&mut self) {
        if self.panels.eo_tools.is_tool_open(EoToolKind::StacBrowser) {
            self.cleanup_stac_transient_modes();
        }
        self.panels.eo_tools.close();
    }
}
