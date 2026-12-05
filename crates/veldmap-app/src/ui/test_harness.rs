//! Shared headless `egui::Context::run_ui` 2-frame test harness and fixture
//! builders for presentation-only `ui/` tests.
//!
//! Strictly `ui_forbidden`-compliant (zero `wgpu`, `SceneState`, `VeldmapApp`,
//! or OS I/O references) and keeps `mod ui` private. Supports desktop
//! (`1440×900`) and narrow (`900×700`) viewports, finite panel-rect
//! assertions, and 2-pass synthetic pointer/click dispatch by coordinate or
//! rendered button text.

use std::path::PathBuf;

use eframe::egui;
use veldmap_core::geo::VectorMeshTruncation;
use veldmap_core::tile::{NodataOverride, TileStreamSpec};

use crate::colormap::ColormapId;
use crate::layers::{
    DemMosaicPreset, DemMosaicSummary, LayerId, LayerSummary, LayerSummaryKind, LocalLensSummary,
    ReliefSummary, SingleRasterSummary, TrackKind,
};
use crate::terrain::{ReliefBlendMode, ReliefMode};
use crate::vectors::{VectorFormatKind, VectorLayerId, VectorLayerSummary, VectorStyle};

/// Standard desktop viewport size (`1440×900` logical points).
pub(super) const VIEWPORT_DESKTOP: egui::Vec2 = egui::vec2(1440.0, 900.0);

/// Standard narrow/compact viewport size (`900×700` logical points).
pub(super) const VIEWPORT_NARROW: egui::Vec2 = egui::vec2(900.0, 700.0);

/// Result of running one headless `egui::Context::run_ui` frame.
pub(super) struct HeadlessFrameResult<R> {
    pub(super) value: R,
    pub(super) output: egui::FullOutput,
    pub(super) screen_rect: egui::Rect,
}

/// Stateful headless `egui` test harness driving `egui::Context::run_ui` with
/// deterministic synthetic time steps and viewport bounds.
pub(super) struct HeadlessUiHarness {
    ctx: egui::Context,
    viewport: egui::Vec2,
    time_sec: f64,
}

impl HeadlessUiHarness {
    /// Create a fresh headless harness for `viewport` logical points.
    pub(super) fn new(viewport: egui::Vec2) -> Self {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::build_font_definitions());
        Self {
            ctx,
            viewport,
            time_sec: 1.0,
        }
    }

    /// Create a headless harness configured for the desktop (`1440×900`) viewport.
    pub(super) fn desktop() -> Self {
        Self::new(VIEWPORT_DESKTOP)
    }

    /// Create a headless harness configured for the narrow (`900×700`) viewport.
    pub(super) fn narrow() -> Self {
        Self::new(VIEWPORT_NARROW)
    }

    /// Current logical viewport rect.
    pub(super) fn screen_rect(&self) -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, self.viewport)
    }

    /// Execute a single `egui::Context::run_ui` frame with explicit synthetic
    /// input `events`, asserting all tessellated shape bounds are finite.
    pub(super) fn run_frame<R>(
        &mut self,
        events: Vec<egui::Event>,
        mut build_ui: impl FnMut(&mut egui::Ui) -> R,
    ) -> HeadlessFrameResult<R> {
        let screen_rect = self.screen_rect();
        let raw_input = egui::RawInput {
            screen_rect: Some(screen_rect),
            time: Some(self.time_sec),
            predicted_dt: 1.0 / 60.0,
            events,
            ..Default::default()
        };
        self.time_sec += 1.0 / 60.0;

        let mut value: Option<R> = None;
        let mut output = self.ctx.run_ui(raw_input, |ui| {
            value = Some(build_ui(ui));
        });
        // `egui 0.37` asserts in `TexturesDelta::drop` unless deltas are
        // acknowledged/cleared in headless runs.
        output.textures_delta.clear();
        assert_all_shapes_finite(&output.shapes);
        HeadlessFrameResult {
            value: value.expect("run_ui closure must execute"),
            output,
            screen_rect,
        }
    }

    /// Execute a standard 2-frame layout settle pass (frame 1 measures, frame 2
    /// stabilizes panel/window geometry) and return frame 2's output.
    pub(super) fn run_two_frames<R>(
        &mut self,
        mut build_ui: impl FnMut(&mut egui::Ui) -> R,
    ) -> HeadlessFrameResult<R> {
        let _ = self.run_frame(Vec::new(), &mut build_ui);
        self.run_frame(Vec::new(), &mut build_ui)
    }

    /// Dispatch a synthetic 2-pass primary pointer click at logical position
    /// `pos` (pass 1: hover + press; pass 2: release) and return the actions
    /// captured on `(press_frame, release_frame)`.
    pub(super) fn click_at<R>(
        &mut self,
        pos: egui::Pos2,
        mut build_ui: impl FnMut(&mut egui::Ui) -> R,
    ) -> (HeadlessFrameResult<R>, HeadlessFrameResult<R>) {
        let press_events = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let release_events = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let press = self.run_frame(press_events, &mut build_ui);
        let release = self.run_frame(release_events, &mut build_ui);
        (press, release)
    }

    /// Locate a rendered widget/button whose text matches `needle` in a
    /// settled 2-frame pass, then dispatch a synthetic 2-pass pointer click at
    /// its center and return the first `Some(action)` emitted across press or
    /// release.
    pub(super) fn click_text<A>(
        &mut self,
        needle: &str,
        mut build_ui: impl FnMut(&mut egui::Ui) -> Option<A>,
    ) -> Option<A> {
        let settled = self.run_two_frames(&mut build_ui);
        let rect = find_text_rect(&settled.output.shapes, needle)
            .unwrap_or_else(|| panic!("expected rendered text matching '{needle}'"));
        assert_finite_panel_rect(rect, self.viewport);
        let (press, release) = self.click_at(rect.center(), &mut build_ui);
        press.value.or(release.value)
    }
}

/// Assert that a panel or widget [`egui::Rect`] has finite non-negative bounds
/// fitting within `viewport` (allowing a `1.0 pt` subpixel rounding slack).
pub(super) fn assert_finite_panel_rect(rect: egui::Rect, viewport: egui::Vec2) {
    assert!(
        rect.min.x.is_finite(),
        "rect.min.x must be finite: {rect:?}"
    );
    assert!(
        rect.min.y.is_finite(),
        "rect.min.y must be finite: {rect:?}"
    );
    assert!(
        rect.max.x.is_finite(),
        "rect.max.x must be finite: {rect:?}"
    );
    assert!(
        rect.max.y.is_finite(),
        "rect.max.y must be finite: {rect:?}"
    );
    assert!(
        rect.width() >= 0.0,
        "rect width must be non-negative: {rect:?}"
    );
    assert!(
        rect.height() >= 0.0,
        "rect height must be non-negative: {rect:?}"
    );
    assert!(
        rect.width() <= viewport.x + 1.0 && rect.height() <= viewport.y + 1.0,
        "rect {rect:?} exceeded viewport {viewport:?}"
    );
}

/// Assert that every painted clipped shape has finite clip-rect coordinates.
pub(super) fn assert_all_shapes_finite(shapes: &[egui::epaint::ClippedShape]) {
    for clipped in shapes {
        let r = clipped.clip_rect;
        assert!(
            r.min.x.is_finite()
                && r.min.y.is_finite()
                && r.max.x.is_finite()
                && r.max.y.is_finite(),
            "non-finite clip_rect in egui output: {r:?}"
        );
    }
}

/// Search painted `egui` shapes for a text galley matching `needle` (preferring
/// an exact trimmed match over substring match so e.g. `"Highlight"` never
/// accidentally hits `"Highlighted"`) and return its screen-space bounding
/// [`egui::Rect`].
pub(super) fn find_text_rect(
    shapes: &[egui::epaint::ClippedShape],
    needle: &str,
) -> Option<egui::Rect> {
    for clipped in shapes {
        if let Some(rect) = find_text_rect_in_shape(&clipped.shape, needle, true) {
            return Some(rect);
        }
    }
    for clipped in shapes {
        if let Some(rect) = find_text_rect_in_shape(&clipped.shape, needle, false) {
            return Some(rect);
        }
    }
    None
}

fn find_text_rect_in_shape(shape: &egui::Shape, needle: &str, exact: bool) -> Option<egui::Rect> {
    match shape {
        egui::Shape::Text(text_shape) => {
            let text = text_shape.galley.text();
            let matched = if exact {
                text.trim() == needle
            } else {
                text.contains(needle)
            };
            if matched {
                Some(text_shape.galley.rect.translate(text_shape.pos.to_vec2()))
            } else {
                None
            }
        }
        egui::Shape::Vec(children) => children
            .iter()
            .find_map(|child| find_text_rect_in_shape(child, needle, exact)),
        _ => None,
    }
}

/// Return `true` if any painted text galley in `shapes` contains `needle`.
pub(super) fn output_contains_text(shapes: &[egui::epaint::ClippedShape], needle: &str) -> bool {
    find_text_rect(shapes, needle).is_some()
}

/// Base [`LayerSummary`] fixture with sensible defaults for headless `ui/` tests.
pub(super) fn base_layer_summary(id: LayerId, name: &str, kind: LayerSummaryKind) -> LayerSummary {
    LayerSummary {
        id,
        name: name.to_owned(),
        is_remote: false,
        remote_url: None,
        visible: true,
        opacity: 1.0,
        source_pixel_size_m: None,
        footprint: None,
        in_flight: 0,
        pass_active: false,
        crs_label: "EPSG:4326".to_owned(),
        datum_warning: None,
        sample_info: String::new(),
        detail_limit_level: 0,
        last_error: None,
        can_move_up: false,
        can_move_down: false,
        kind,
    }
}

/// Base [`SingleRasterSummary`] fixture with empty optional overlays/lenses.
pub(super) fn base_single_raster_summary(
    path: &str,
    active_spec: TileStreamSpec,
    active_track: TrackKind,
) -> SingleRasterSummary {
    SingleRasterSummary {
        path: PathBuf::from(path),
        width: 512,
        height: 512,
        reloading: false,
        can_override_crs: true,
        has_crs_override: false,
        active_spec,
        active_track,
        nodata_override: NodataOverride::Source,
        source_nodata: None,
        band_options: Vec::new(),
        scientific: None,
        categorical: None,
        relief: None,
        vertical_geokey_label: None,
        local_lens: Box::new(LocalLensSummary {
            active_recipe_id: None,
            active_recipe_label: None,
            resolved_roles: Vec::new(),
            role_overrides: Vec::new(),
            available_recipe_ids: Vec::new(),
            style: None,
        }),
    }
}

/// Reusable COP-DEM GLO-30 [`LayerSummary`] fixture for terrain-drape and
/// cross-layer builder/stand-table UI tests.
pub(super) fn sample_cop_dem_layer(id: LayerId) -> LayerSummary {
    LayerSummary {
        is_remote: true,
        opacity: 0.45,
        source_pixel_size_m: Some((30.0, 30.0)),
        sample_info: "COP-DEM 30 m".to_owned(),
        ..base_layer_summary(
            id,
            "COP-DEM GLO-30",
            LayerSummaryKind::DemMosaic(Box::new(DemMosaicSummary {
                preset: DemMosaicPreset::CopDemGlo30,
                terrain_drape: true,
                open_geocells: 1,
                max_open_geocells: 72,
                visible_geocells: 1,
                visible_open_geocells: 1,
                visible_ocean_geocells: 0,
                regional_overview: false,
                loading_geocells: 0,
                ocean_geocells_cached: 0,
                failed_geocells: 0,
                last_error: None,
                too_coarse: false,
                is_offline: false,
                auto_stream_paused: false,
                relief: ReliefSummary {
                    mode: ReliefMode::Hillshade,
                    blend_mode: ReliefBlendMode::Multiply,
                    sun_azimuth_deg: 315.0,
                    sun_altitude_deg: 45.0,
                    z_factor: 1.0,
                    slope_max_deg: 45.0,
                    colormap: ColormapId::Inferno,
                    invert_colormap: false,
                    elev_min_m: 0.0,
                    elev_max_m: 4_500.0,
                    elev_colormap: ColormapId::Terrain,
                    elev_invert_colormap: false,
                    scale: 1.0,
                    offset: 0.0,
                    vertical_label: Some("m".to_owned()),
                    gutter_fallback: false,
                },
            })),
        )
    }
}

/// Base [`VectorLayerSummary`] fixture with sensible defaults for headless `ui/` tests.
pub(super) fn base_vector_summary(id: VectorLayerId, name: &str) -> VectorLayerSummary {
    VectorLayerSummary {
        id,
        name: name.to_owned(),
        path: PathBuf::new(),
        format: VectorFormatKind::GeoJson,
        source_crs_label: Some("EPSG:4326".to_owned()),
        datum_warning: None,
        is_web_mercator: false,
        visible: true,
        opacity: 1.0,
        outline_only: false,
        style: VectorStyle::default(),
        columns: Vec::new(),
        feature_count: 2,
        triangle_count: 4,
        line_segment_count: 8,
        point_count: 0,
        truncated: VectorMeshTruncation::default(),
        footprint: None,
        has_polygons: true,
        is_dirty: false,
        color_rgb: [72, 198, 255],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_harness_runs_two_frames_and_dispatches_click_at_both_viewports() {
        for (mut harness, viewport) in [
            (HeadlessUiHarness::desktop(), VIEWPORT_DESKTOP),
            (HeadlessUiHarness::narrow(), VIEWPORT_NARROW),
        ] {
            let mut panel_rect = egui::Rect::NOTHING;

            let settled = harness.run_two_frames(|ui| {
                let resp = egui::Panel::left("harness_test_left")
                    .default_size(240.0)
                    .show(ui, |ui| {
                        ui.label("Harness Probe");
                        ui.button("Trigger Action").clicked()
                    });
                panel_rect = resp.response.rect;
                resp.inner
            });
            assert!(!settled.value);
            assert_eq!(settled.screen_rect.size(), viewport);
            assert_finite_panel_rect(panel_rect, viewport);
            assert!(panel_rect.width() >= 100.0);
            assert!(output_contains_text(
                &settled.output.shapes,
                "Harness Probe"
            ));

            let clicked = harness.click_text("Trigger Action", |ui| {
                let mut emitted = None;
                egui::Panel::left("harness_test_left")
                    .default_size(240.0)
                    .show(ui, |ui| {
                        ui.label("Harness Probe");
                        if ui.button("Trigger Action").clicked() {
                            emitted = Some("clicked");
                        }
                    });
                emitted
            });
            assert_eq!(clicked, Some("clicked"));
        }
    }
}
