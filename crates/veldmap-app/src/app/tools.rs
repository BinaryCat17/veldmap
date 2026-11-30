//! Exclusive viewport tool transitions (`Navigate`, `DrawAoiBox`, `Measure`,
//! `Swipe`), workbench tab management, and Settings modal toggles for
//! [`VeldmapApp`].

use crate::measure::{MeasureMode, MeasureSession};
use crate::stac::StacSession;
use crate::ui::settings::SettingsTab;
use crate::ui::workbench::WorkbenchTab;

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
            let _ = self.scene.edit_overlay(
                layer_id,
                crate::layers::OverlayEdit::Timeline(crate::layers::TimelineEdit::SetCompareMode(
                    crate::layers::TimelineCompareMode::Single,
                )),
            );
            let _ = self.scene.edit_overlay(
                layer_id,
                crate::layers::OverlayEdit::CatalogMosaic(
                    crate::layers::CatalogMosaicEdit::SetCompareMode(
                        crate::layers::CatalogMosaicCompareMode::Single,
                    ),
                ),
            );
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
    /// `DrawAoiBox`, `Measure`, and `Swipe` (preserving remembered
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
        if tool != ViewportToolMode::Swipe && self.swipe.is_active() {
            self.deactivate_swipe_ui();
            self.persist_session_snapshot(false, &[]);
        }
        match tool {
            ViewportToolMode::Navigate => {}
            ViewportToolMode::DrawAoiBox => {
                self.panels.draw_aoi_active = true;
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
    /// preview, hovered footprint highlight) whenever leaving the STAC tab or
    /// closing the workbench so orbit navigation and highlights never stick.
    fn cleanup_stac_transient_modes(&mut self) {
        self.deactivate_draw_aoi();
        self.scene.mutate_stac(|s| s.set_hovered(None));
    }

    pub(super) fn open_workbench_tab(&mut self, tab: WorkbenchTab) {
        let leaving_stac = self.panels.workbench_open
            && self.panels.workbench_tab == WorkbenchTab::CloudStac
            && tab != WorkbenchTab::CloudStac;
        self.panels.workbench_open = true;
        self.panels.workbench_tab = tab;
        if leaving_stac {
            self.cleanup_stac_transient_modes();
        }
    }

    fn close_workbench(&mut self) {
        if self.panels.workbench_open {
            self.panels.workbench_open = false;
            self.cleanup_stac_transient_modes();
        }
    }

    pub(super) fn toggle_workbench_tab(&mut self, tab: WorkbenchTab) {
        if self.panels.workbench_open && self.panels.workbench_tab == tab {
            self.close_workbench();
        } else {
            self.open_workbench_tab(tab);
        }
    }
}
