//! Live split-screen swipe curtain state owned by `VeldmapApp` (kept outside
//! `DrawSnapshot` so dragging the curtain at 120 Hz never rebuilds the globe
//! quadtree or overlay cull lists).

use crate::layers::{LayerId, LayerSummary};
use crate::render::{SwipeRenderState, SwipeSide, swipe_excluded_side_at_divider};

/// Interactive split-screen swipe curtain state comparing any two loaded raster
/// layers (or one raster layer against the underlying stack / basemap).
#[derive(Clone, Debug)]
pub(super) struct SwipeState {
    active: bool,
    split_t: f32,
    left_layer: Option<LayerId>,
    right_layer: Option<LayerId>,
}

impl Default for SwipeState {
    fn default() -> Self {
        Self {
            active: false,
            split_t: 0.5,
            left_layer: None,
            right_layer: None,
        }
    }
}

impl SwipeState {
    pub(super) const fn is_active(&self) -> bool {
        self.active
    }

    pub(super) const fn split_t(&self) -> f32 {
        self.split_t
    }

    pub(super) const fn left_layer(&self) -> Option<LayerId> {
        self.left_layer
    }

    pub(super) const fn right_layer(&self) -> Option<LayerId> {
        self.right_layer
    }

    pub(super) fn set_split_t(&mut self, t: f32) -> bool {
        let clamped = if t.is_finite() {
            t.clamp(0.0, 1.0)
        } else {
            0.5
        };
        if (self.split_t - clamped).abs() <= f32::EPSILON {
            return false;
        }
        self.split_t = clamped;
        true
    }

    pub(super) fn set_left_layer(&mut self, id: Option<LayerId>) -> bool {
        if self.left_layer == id {
            return false;
        }
        self.left_layer = id;
        true
    }

    pub(super) fn set_right_layer(&mut self, id: Option<LayerId>) -> bool {
        if self.right_layer == id {
            return false;
        }
        self.right_layer = id;
        true
    }

    pub(super) fn swap_sides(&mut self) {
        std::mem::swap(&mut self.left_layer, &mut self.right_layer);
    }

    pub(super) fn activate(&mut self, layers: &[LayerSummary]) {
        self.active = true;
        self.reconcile_layers(layers);
        if self.left_layer.is_none() && self.right_layer.is_none() {
            // Auto-select top two visible layers (or top two layers, or top
            // layer vs basemap when only one raster is loaded).
            let mut visible_top: Vec<LayerId> = layers
                .iter()
                .rev()
                .filter(|l| l.visible)
                .map(|l| l.id)
                .collect();
            if visible_top.is_empty() {
                visible_top = layers.iter().rev().map(|l| l.id).collect();
            }
            self.left_layer = visible_top.first().copied();
            self.right_layer = visible_top.get(1).copied();
        }
    }

    pub(super) fn deactivate(&mut self) {
        self.active = false;
    }

    pub(super) fn restore(
        &mut self,
        split_t: f32,
        left_layer: Option<LayerId>,
        right_layer: Option<LayerId>,
    ) {
        self.active = true;
        self.split_t = if split_t.is_finite() {
            split_t.clamp(0.0, 1.0)
        } else {
            0.5
        };
        self.left_layer = left_layer;
        self.right_layer = right_layer;
    }

    pub(super) fn reset(&mut self) {
        self.active = false;
        self.split_t = 0.5;
        self.left_layer = None;
        self.right_layer = None;
    }

    /// Reconcile selected layer IDs against the currently loaded raster stack,
    /// clearing removed layers and exiting swipe cleanly if no raster layers
    /// remain or if removing selected layer(s) leaves both sides unselected.
    /// Returns `true` when active swipe state changed.
    pub(super) fn reconcile_layers(&mut self, layers: &[LayerSummary]) -> bool {
        let mut removed_any = false;
        if let Some(id) = self.left_layer
            && !layers.iter().any(|l| l.id == id)
        {
            self.left_layer = None;
            removed_any = true;
        }
        if let Some(id) = self.right_layer
            && !layers.iter().any(|l| l.id == id)
        {
            self.right_layer = None;
            removed_any = true;
        }
        if self.active
            && (layers.is_empty()
                || (removed_any && self.left_layer.is_none() && self.right_layer.is_none()))
        {
            self.active = false;
            return true;
        }
        removed_any
    }

    /// Return the layer ID clipped away by the active swipe curtain at
    /// viewport-local physical pixel X coordinate `cursor_x_px`, delegating to
    /// [`swipe_excluded_side_at_divider`] so cursor probing matches
    /// `ResolvedSwipe::scissor_for_layer` identically (including `split_x == 0`,
    /// `split_x >= width_px`, and same-layer full-viewport collapse).
    pub(super) fn excluded_layer_for_cursor(
        &self,
        cursor_x_px: f32,
        width_px: u32,
    ) -> Option<LayerId> {
        let state = self.to_render_state()?;
        match swipe_excluded_side_at_divider(&state, cursor_x_px, width_px)? {
            SwipeSide::Left => self.left_layer,
            SwipeSide::Right => self.right_layer,
        }
    }

    /// Produce the renderer-facing [`SwipeRenderState`] when Swipe is active.
    pub(super) fn to_render_state(&self) -> Option<SwipeRenderState> {
        self.active.then(|| SwipeRenderState {
            split_t: self.split_t,
            left_layer: self.left_layer.map(LayerId::raw),
            right_layer: self.right_layer.map(LayerId::raw),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layers::{ColormapId, LayerSummaryKind, TimelineCompareMode, TimelineSummary};

    fn test_layer(raw_id: u64, visible: bool) -> LayerSummary {
        LayerSummary {
            id: LayerId::from_raw_for_test(raw_id),
            name: format!("Layer {raw_id}"),
            is_remote: false,
            remote_url: None,
            visible,
            opacity: 1.0,
            source_pixel_size_m: None,
            footprint: None,
            in_flight: 0,
            pass_active: false,
            crs_label: "EPSG:4326".to_owned(),
            datum_warning: None,
            sample_info: "RGBA8".to_owned(),
            detail_limit_level: 0,
            last_error: None,
            can_move_up: false,
            can_move_down: false,
            kind: LayerSummaryKind::Timeline(Box::new(TimelineSummary {
                width: None,
                height: None,
                epochs: Vec::new(),
                filtered_indices: Vec::new(),
                active_idx: 0,
                compare: TimelineCompareMode::Single,
                max_cloud_cover: None,
                has_cloud_cover_data: false,
                supports_scalar_diff: false,
                supports_cross_fade: false,
                diff_colormap: ColormapId::RdBu,
                diff_invert_colormap: false,
                diff_stretch_min: -1.0,
                diff_stretch_max: 1.0,
                band_math: None,
                scientific: None,
                categorical: None,
            })),
        }
    }

    #[test]
    fn activate_picks_top_two_visible_or_falls_back_to_hidden_and_basemap() {
        let layers = vec![
            test_layer(1, true),
            test_layer(2, false),
            test_layer(3, true),
        ];
        let mut swipe = SwipeState::default();
        swipe.activate(&layers);
        assert!(swipe.is_active());
        assert_eq!(swipe.left_layer(), Some(LayerId::from_raw_for_test(3)));
        assert_eq!(swipe.right_layer(), Some(LayerId::from_raw_for_test(1)));

        // Re-activating preserves existing valid selection.
        swipe.swap_sides();
        swipe.deactivate();
        swipe.activate(&layers);
        assert_eq!(swipe.left_layer(), Some(LayerId::from_raw_for_test(1)));
        assert_eq!(swipe.right_layer(), Some(LayerId::from_raw_for_test(3)));

        // When all layers are hidden, falls back to top two in reverse order.
        let hidden = vec![test_layer(10, false), test_layer(20, false)];
        let mut swipe_hidden = SwipeState::default();
        swipe_hidden.activate(&hidden);
        assert_eq!(
            swipe_hidden.left_layer(),
            Some(LayerId::from_raw_for_test(20))
        );
        assert_eq!(
            swipe_hidden.right_layer(),
            Some(LayerId::from_raw_for_test(10))
        );

        // Single layer compares against Basemap (`None`).
        let single = vec![test_layer(7, true)];
        let mut swipe_single = SwipeState::default();
        swipe_single.activate(&single);
        assert_eq!(
            swipe_single.left_layer(),
            Some(LayerId::from_raw_for_test(7))
        );
        assert_eq!(swipe_single.right_layer(), None);
    }

    #[test]
    fn reconcile_layers_clears_removed_sides_and_exits_when_empty_or_both_removed() {
        let l1 = test_layer(1, true);
        let l2 = test_layer(2, true);
        let l3 = test_layer(3, true);

        let mut swipe = SwipeState::default();
        swipe.restore(
            0.5,
            Some(LayerId::from_raw_for_test(1)),
            Some(LayerId::from_raw_for_test(2)),
        );

        // Unchanged stack reports no mutation.
        assert!(!swipe.reconcile_layers(&[l1.clone(), l2.clone(), l3.clone()]));
        assert!(swipe.is_active());

        // Removing only the left layer clears it while keeping swipe active.
        assert!(swipe.reconcile_layers(&[l2, l3.clone()]));
        assert!(swipe.is_active());
        assert_eq!(swipe.left_layer(), None);
        assert_eq!(swipe.right_layer(), Some(LayerId::from_raw_for_test(2)));

        // Removing the remaining selected right layer deactivates swipe even if other layers remain.
        assert!(swipe.reconcile_layers(&[l3]));
        assert!(!swipe.is_active());
        assert_eq!(swipe.left_layer(), None);
        assert_eq!(swipe.right_layer(), None);

        // Removing all layers deactivates an active Basemap-vs-Basemap swipe.
        swipe.restore(0.5, None, None);
        assert!(swipe.reconcile_layers(&[]));
        assert!(!swipe.is_active());
    }

    #[test]
    fn excluded_layer_for_cursor_matches_edges_midpoint_and_same_layer() {
        let id_l = LayerId::from_raw_for_test(1);
        let id_r = LayerId::from_raw_for_test(2);
        let mut swipe = SwipeState::default();

        // Inactive swipe never excludes any layer.
        assert_eq!(swipe.excluded_layer_for_cursor(50.0, 200), None);

        // Midpoint `split_t = 0.4` on `width_px = 200` -> `split_x = 80`.
        swipe.restore(0.4, Some(id_l), Some(id_r));
        assert_eq!(swipe.excluded_layer_for_cursor(79.9, 200), Some(id_r));
        assert_eq!(swipe.excluded_layer_for_cursor(80.0, 200), Some(id_l));
        assert_eq!(swipe.excluded_layer_for_cursor(80.0, 0), None);

        // Far-left edge (`split_t = 0.0`): left layer has 0-width scissor everywhere.
        assert!(swipe.set_split_t(0.0));
        assert_eq!(swipe.excluded_layer_for_cursor(0.0, 200), Some(id_l));
        assert_eq!(swipe.excluded_layer_for_cursor(199.0, 200), Some(id_l));

        // Far-right edge (`split_t = 1.0`): right layer has 0-width scissor everywhere.
        assert!(swipe.set_split_t(1.0));
        assert_eq!(swipe.excluded_layer_for_cursor(0.0, 200), Some(id_r));
        assert_eq!(swipe.excluded_layer_for_cursor(200.0, 200), Some(id_r));

        // NaN split_t resets cleanly to 0.5.
        assert!(swipe.set_split_t(f32::NAN));
        assert_eq!(swipe.split_t(), 0.5);

        // Same layer on both sides collapses to full viewport (neither excluded).
        assert!(swipe.set_right_layer(Some(id_l)));
        assert_eq!(swipe.excluded_layer_for_cursor(50.0, 200), None);
        assert_eq!(swipe.excluded_layer_for_cursor(150.0, 200), None);

        // Layer vs Basemap (`None` on right): left half excludes `None`, right half excludes `Some(id_l)`.
        assert!(swipe.set_right_layer(None));
        assert_eq!(swipe.excluded_layer_for_cursor(50.0, 200), None);
        assert_eq!(swipe.excluded_layer_for_cursor(150.0, 200), Some(id_l));
    }
}
