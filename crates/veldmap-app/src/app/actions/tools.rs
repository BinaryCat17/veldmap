//! Interactive viewport tool action dispatch (geodesic Measurement, Analytics,
//! unified globe pointer events, and split-screen Swipe HUD) for
//! [`VeldmapApp`].

use eframe::egui;

use crate::analytics::AnalyticsMode;
use crate::layers::{LayerId, OverlayEdit};
use crate::measure::{MeasureMode, MeasureSession};
use crate::ui::analytics::AnalyticsUiAction;
use crate::ui::hud::SwipeHudAction;
use crate::ui::measure::MeasureAction;
use crate::ui::sidebar::SidebarView;

use super::super::VeldmapApp;
use super::super::viewport_input::{ViewportEvent, ViewportToolMode};

impl VeldmapApp {
    pub(in crate::app) fn apply_measure_action(
        &mut self,
        action: MeasureAction,
        frame: &eframe::Frame,
    ) -> bool {
        match action {
            MeasureAction::SetMode(mode) => {
                self.set_measure_mode(mode);
                true
            }
            MeasureAction::Undo => {
                self.scene.mutate_measure(MeasureSession::undo);
                self.panels.measure.clear_notice();
                true
            }
            MeasureAction::Clear => {
                self.scene.mutate_measure(MeasureSession::clear);
                self.panels.measure.clear_notice();
                true
            }
            MeasureAction::Close => {
                self.set_measure_mode(MeasureMode::Off);
                true
            }
            MeasureAction::ExportGeoJson => {
                if let Some(payload) = self.scene.measure().export_geojson_string() {
                    self.trigger_save_geojson_dialog(payload, frame);
                }
                true
            }
            MeasureAction::UseAsStacAoi => {
                if let Some(poly) = self.scene.measure().polygon_geometry() {
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    self.panels.stac.clear_copy_notice();
                    self.scene
                        .mutate_stac(|s| s.set_aoi_geometry(poly, "Measured Area".to_owned()));
                    self.open_sidebar_view(SidebarView::StacBrowser);
                    self.set_status_notice("Measured polygon set as STAC AOI.".to_owned());
                }
                true
            }
            MeasureAction::UseAsZonalAoi => {
                if let Some(poly) = self.scene.measure().polygon_geometry() {
                    self.scene.mutate_measure(|m| m.clear());
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                    let (vec_id, name, _) = self.scene.add_drawn_polygon_aoi(poly);
                    self.panels.analytics.open = true;
                    self.panels.analytics.mode = AnalyticsMode::ZonalAoi;
                    self.panels.analytics.selected_vector_id = Some(vec_id);
                    self.set_status_notice(format!("Saved '{name}' for Zonal Stats."));
                }
                true
            }
        }
    }

    pub(in crate::app) fn apply_analytics_actions(
        &mut self,
        actions: Vec<AnalyticsUiAction>,
        frame: &eframe::Frame,
    ) -> bool {
        let mut needs_repaint = false;
        for action in actions {
            match action {
                AnalyticsUiAction::Close => {
                    self.panels.analytics.open = false;
                    self.scene.mutate_analytics(|a| a.clear_highlight());
                    needs_repaint = true;
                }
                AnalyticsUiAction::ModeChanged => {
                    needs_repaint |= self.scene.mutate_analytics(|a| a.clear_highlight());
                }
                AnalyticsUiAction::RunZonal {
                    layer_id,
                    vector_layer_id,
                    weighting,
                    metric,
                } => {
                    if let Err(err) = self.scene.start_zonal_analytics(
                        layer_id,
                        vector_layer_id,
                        weighting,
                        metric,
                    ) {
                        self.set_status_notice(err);
                    }
                    needs_repaint = true;
                }
                AnalyticsUiAction::RunPixel { layer_id, metric } => {
                    if let Some(pt) = self.scene.analytics().picked_point()
                        && let Err(err) = self.scene.start_pixel_analytics(layer_id, pt, metric)
                    {
                        self.set_status_notice(err);
                    }
                    needs_repaint = true;
                }
                AnalyticsUiAction::Cancel => {
                    self.scene.mutate_analytics(|a| a.cancel_active());
                    needs_repaint = true;
                }
                AnalyticsUiAction::DrawPolygonAoi => {
                    self.set_measure_mode(MeasureMode::Area);
                    self.set_status_notice(
                        "Click vertices on the globe, then click 'Use as Zonal AOI'.".to_owned(),
                    );
                    needs_repaint = true;
                }
                AnalyticsUiAction::ExportCsv => {
                    if let Some((default_name, payload)) = self.scene.analytics().export_csv() {
                        self.trigger_save_csv_dialog(&default_name, payload, frame);
                    }
                    needs_repaint = true;
                }
                AnalyticsUiAction::HoverPolygon(idx) => {
                    needs_repaint |= self.scene.mutate_analytics(|a| a.set_hovered_polygon(idx));
                }
                AnalyticsUiAction::SelectPolygon(idx) => {
                    needs_repaint |= self.scene.mutate_analytics(|a| a.set_selected_polygon(idx));
                }
            }
        }
        needs_repaint
    }

    pub(in crate::app) fn apply_viewport_event(
        &mut self,
        ctx: &egui::Context,
        ev: ViewportEvent,
    ) -> bool {
        match ev {
            ViewportEvent::MeasurePoint(clicked_pt) => {
                self.scene.mutate_measure(|m| m.add_point(clicked_pt));
                self.panels.measure.clear_notice();
                true
            }
            ViewportEvent::MapClick {
                point: clicked_pt,
                screen_pos,
            } => {
                // Unified non-hijacking click routing: always highlight any hit
                // vector feature (`FeatureRef`) and open Click-to-Inspect with
                // pixel + attribute + acquisition-date provenance and an
                // explicit "Plot 1D Time-Series" button.
                let ppp = super::super::clamped_ppp(ctx);
                let vp_h_pt = self
                    .viewport
                    .viewport_rect()
                    .map_or(self.viewport.viewport_height_px() / f64::from(ppp), |r| {
                        f64::from(r.height())
                    })
                    .max(1.0);
                let tol_m = (self.camera.metres_per_pixel(vp_h_pt) * 8.0).clamp(1.0, 50_000.0);
                let swipe_filter = self.swipe_cursor_filter_at(ctx, screen_pos);
                self.scene
                    .start_click_inspect(clicked_pt, tol_m, swipe_filter);
                if self.panels.analytics.open
                    && self.panels.analytics.mode == AnalyticsMode::ZonalAoi
                {
                    let _ = self
                        .scene
                        .mutate_analytics(|a| a.try_select_zonal_polygon_at(clicked_pt));
                }
                true
            }
            ViewportEvent::AoiBox { bbox, finished } => {
                if finished {
                    self.scene
                        .mutate_stac(|s| s.set_aoi_bbox(bbox, "Drawn Box".to_owned()));
                    self.set_viewport_tool(ViewportToolMode::Navigate, None);
                } else {
                    self.scene.mutate_stac(|s| s.set_aoi_preview_bbox(bbox));
                }
                true
            }
            ViewportEvent::AoiBoxCancelled => {
                self.set_viewport_tool(ViewportToolMode::Navigate, None);
                true
            }
            ViewportEvent::SwipeSplitT { split_t, finished } => {
                self.restore_tracker.clear_pending_swipe();
                self.swipe.set_split_t(split_t);
                if finished {
                    self.persist_session_snapshot(false, &[]);
                }
                true
            }
        }
    }

    fn set_swipe_side(&mut self, is_left: bool, id: Option<LayerId>) -> bool {
        self.restore_tracker.clear_pending_swipe();
        let mut changed = if is_left {
            self.swipe.set_left_layer(id)
        } else {
            self.swipe.set_right_layer(id)
        };
        if let Some(lid) = id {
            changed |= self.scene.edit_overlay(lid, OverlayEdit::SetVisible(true));
        }
        if changed {
            self.persist_session_snapshot(false, &[]);
        }
        changed
    }

    pub(in crate::app) fn apply_swipe_action(&mut self, act: SwipeHudAction) -> bool {
        match act {
            SwipeHudAction::SetLeft(id) => self.set_swipe_side(true, id),
            SwipeHudAction::SetRight(id) => self.set_swipe_side(false, id),
            SwipeHudAction::Swap => {
                self.restore_tracker.clear_pending_swipe();
                self.swipe.swap_sides();
                self.persist_session_snapshot(false, &[]);
                true
            }
            SwipeHudAction::Close => {
                self.set_viewport_tool(ViewportToolMode::Navigate, None);
                true
            }
        }
    }
}
