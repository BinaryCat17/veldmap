//! Live split-screen swipe curtain state owned by `VeldmapApp` (kept outside
//! `DrawSnapshot` so dragging the curtain at 120 Hz never rebuilds the globe
//! quadtree or overlay cull lists).

use crate::clamp_unit_ratio;
use crate::layers::{CursorEpochSide, CursorSwipeFilter, LayerId, LayerListEntry};
use crate::render::{SwipeRenderState, SwipeSide, swipe_excluded_side_at_divider};

/// App-level swipe target mode: either comparing two distinct raster layers
/// (or a layer against the basemap) or splitting a single dual-epoch layer
/// (`Epoch A <-> B`) with zero extra VRAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AppSwipeTarget {
    BetweenLayers {
        left_layer: Option<LayerId>,
        right_layer: Option<LayerId>,
    },
    IntraLayerEpochs {
        layer_id: LayerId,
        swapped: bool,
    },
}

impl Default for AppSwipeTarget {
    fn default() -> Self {
        Self::BetweenLayers {
            left_layer: None,
            right_layer: None,
        }
    }
}

/// Interactive split-screen swipe curtain state comparing any two loaded raster
/// layers (or one raster layer against the underlying stack / basemap) or
/// comparing `Epoch A <-> B` within a single dual-epoch layer.
#[derive(Clone, Debug)]
pub(super) struct SwipeState {
    active: bool,
    split_t: f32,
    target: AppSwipeTarget,
}

impl Default for SwipeState {
    fn default() -> Self {
        Self {
            active: false,
            split_t: 0.5,
            target: AppSwipeTarget::default(),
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

    pub(super) const fn target(&self) -> AppSwipeTarget {
        self.target
    }

    #[cfg(test)]
    pub(super) const fn left_layer(&self) -> Option<LayerId> {
        match self.target {
            AppSwipeTarget::BetweenLayers { left_layer, .. } => left_layer,
            AppSwipeTarget::IntraLayerEpochs { .. } => None,
        }
    }

    #[cfg(test)]
    pub(super) const fn right_layer(&self) -> Option<LayerId> {
        match self.target {
            AppSwipeTarget::BetweenLayers { right_layer, .. } => right_layer,
            AppSwipeTarget::IntraLayerEpochs { .. } => None,
        }
    }

    pub(super) const fn intra_layer_id(&self) -> Option<LayerId> {
        match self.target {
            AppSwipeTarget::IntraLayerEpochs { layer_id, .. } if self.active => Some(layer_id),
            _ => None,
        }
    }

    pub(super) fn set_split_t(&mut self, t: f32) -> bool {
        let clamped = clamp_unit_ratio(t);
        if (self.split_t - clamped).abs() <= f32::EPSILON {
            return false;
        }
        self.split_t = clamped;
        true
    }

    pub(super) fn set_left_layer(&mut self, id: Option<LayerId>) -> bool {
        match &mut self.target {
            AppSwipeTarget::BetweenLayers { left_layer, .. } => {
                if *left_layer == id {
                    return false;
                }
                *left_layer = id;
                true
            }
            AppSwipeTarget::IntraLayerEpochs { .. } => {
                self.target = AppSwipeTarget::BetweenLayers {
                    left_layer: id,
                    right_layer: None,
                };
                true
            }
        }
    }

    pub(super) fn set_right_layer(&mut self, id: Option<LayerId>) -> bool {
        match &mut self.target {
            AppSwipeTarget::BetweenLayers { right_layer, .. } => {
                if *right_layer == id {
                    return false;
                }
                *right_layer = id;
                true
            }
            AppSwipeTarget::IntraLayerEpochs { .. } => {
                self.target = AppSwipeTarget::BetweenLayers {
                    left_layer: None,
                    right_layer: id,
                };
                true
            }
        }
    }

    pub(super) fn swap_sides(&mut self) {
        match &mut self.target {
            AppSwipeTarget::BetweenLayers {
                left_layer,
                right_layer,
            } => std::mem::swap(left_layer, right_layer),
            AppSwipeTarget::IntraLayerEpochs { swapped, .. } => {
                *swapped = !*swapped;
            }
        }
    }

    pub(super) fn activate(&mut self, layers: &[LayerListEntry]) {
        self.active = true;
        if matches!(self.target, AppSwipeTarget::IntraLayerEpochs { .. }) {
            self.target = AppSwipeTarget::default();
        }
        self.reconcile_layers(layers);
        if let AppSwipeTarget::BetweenLayers {
            left_layer,
            right_layer,
        } = &mut self.target
            && left_layer.is_none()
            && right_layer.is_none()
        {
            // Auto-select top two visible non-Terrain-Drape layers (falling back
            // to non-drape layers, then any layer only if none else exist).
            let mut visible_top: Vec<LayerId> = layers
                .iter()
                .rev()
                .filter(|l| l.visible && !l.is_terrain_drape)
                .map(|l| l.id)
                .collect();
            if visible_top.is_empty() {
                visible_top = layers
                    .iter()
                    .rev()
                    .filter(|l| !l.is_terrain_drape)
                    .map(|l| l.id)
                    .collect();
            }
            if visible_top.is_empty() {
                visible_top = layers.iter().rev().map(|l| l.id).collect();
            }
            *left_layer = visible_top.first().copied();
            *right_layer = visible_top.get(1).copied();
        }
    }

    /// Activate zero-extra-VRAM intra-layer `Epoch A <-> B` swipe on `layer_id`.
    pub(super) fn activate_intra_layer(&mut self, layer_id: LayerId) {
        let already_same = matches!(
            self.target,
            AppSwipeTarget::IntraLayerEpochs {
                layer_id: existing,
                ..
            } if existing == layer_id
        );
        self.active = true;
        if !already_same {
            self.target = AppSwipeTarget::IntraLayerEpochs {
                layer_id,
                swapped: false,
            };
        }
    }

    pub(super) fn deactivate(&mut self) {
        self.active = false;
    }

    #[cfg(test)]
    pub(super) fn restore(
        &mut self,
        split_t: f32,
        left_layer: Option<LayerId>,
        right_layer: Option<LayerId>,
    ) {
        self.restore_target(
            split_t,
            AppSwipeTarget::BetweenLayers {
                left_layer,
                right_layer,
            },
        );
    }

    /// Restore an active swipe curtain for either [`AppSwipeTarget::BetweenLayers`]
    /// or [`AppSwipeTarget::IntraLayerEpochs`] (e.g., from `session.json`,
    /// `.veldmap.json`, or a saved Site).
    pub(super) fn restore_target(&mut self, split_t: f32, target: AppSwipeTarget) {
        self.active = true;
        self.split_t = clamp_unit_ratio(split_t);
        self.target = target;
    }

    pub(super) fn reset(&mut self) {
        self.active = false;
        self.split_t = 0.5;
        self.target = AppSwipeTarget::default();
    }

    /// Reconcile selected layer IDs against the currently loaded raster stack,
    /// clearing removed layers and exiting swipe cleanly if no raster layers
    /// remain or if removing selected layer(s) leaves both sides unselected.
    /// Returns `true` when active swipe state changed.
    pub(super) fn reconcile_layers(&mut self, layers: &[LayerListEntry]) -> bool {
        match &mut self.target {
            AppSwipeTarget::BetweenLayers {
                left_layer,
                right_layer,
            } => {
                let mut removed_any = false;
                if let Some(id) = *left_layer
                    && !layers.iter().any(|l| l.id == id)
                {
                    *left_layer = None;
                    removed_any = true;
                }
                if let Some(id) = *right_layer
                    && !layers.iter().any(|l| l.id == id)
                {
                    *right_layer = None;
                    removed_any = true;
                }
                if self.active
                    && (layers.is_empty()
                        || (removed_any && left_layer.is_none() && right_layer.is_none()))
                {
                    self.active = false;
                    return true;
                }
                removed_any
            }
            AppSwipeTarget::IntraLayerEpochs { layer_id, .. } => {
                if !layers.iter().any(|l| l.id == *layer_id) {
                    self.active = false;
                    self.target = AppSwipeTarget::default();
                    return true;
                }
                false
            }
        }
    }

    /// Return the cursor/inspect swipe filter for viewport-local physical pixel
    /// X coordinate `cursor_x_px`, handling both between-layer clipping and
    /// intra-layer `Epoch A <-> B` side selection (respecting `swapped`).
    pub(super) fn cursor_filter(
        &self,
        cursor_x_px: f32,
        width_px: u32,
    ) -> Option<CursorSwipeFilter> {
        let state = self.to_render_state()?;
        let excluded_side = swipe_excluded_side_at_divider(&state, cursor_x_px, width_px)?;
        match self.target {
            AppSwipeTarget::BetweenLayers {
                left_layer,
                right_layer,
            } => {
                let excluded = match excluded_side {
                    SwipeSide::Left => left_layer,
                    SwipeSide::Right => right_layer,
                }?;
                Some(CursorSwipeFilter::ExcludeLayer(excluded))
            }
            AppSwipeTarget::IntraLayerEpochs { layer_id, swapped } => {
                // `excluded_side == Right` means cursor is on the LEFT half:
                // normal shows Epoch A on left, swapped shows Epoch B on left.
                // `excluded_side == Left` means cursor is on the RIGHT half:
                // normal shows Epoch B on right, swapped shows Epoch A on right.
                let side = match (excluded_side, swapped) {
                    (SwipeSide::Right, false) | (SwipeSide::Left, true) => CursorEpochSide::EpochA,
                    (SwipeSide::Left, false) | (SwipeSide::Right, true) => CursorEpochSide::EpochB,
                };
                Some(CursorSwipeFilter::IntraLayerEpoch { layer_id, side })
            }
        }
    }

    /// Return the layer ID clipped away by the active between-layers swipe
    /// curtain at viewport-local physical pixel X coordinate `cursor_x_px`.
    #[cfg(test)]
    pub(super) fn excluded_layer_for_cursor(
        &self,
        cursor_x_px: f32,
        width_px: u32,
    ) -> Option<LayerId> {
        match self.cursor_filter(cursor_x_px, width_px)? {
            CursorSwipeFilter::ExcludeLayer(id) => Some(id),
            CursorSwipeFilter::IntraLayerEpoch { .. } => None,
        }
    }

    /// Produce the renderer-facing [`SwipeRenderState`] when Swipe is active.
    pub(super) fn to_render_state(&self) -> Option<SwipeRenderState> {
        self.active.then(|| match self.target {
            AppSwipeTarget::BetweenLayers {
                left_layer,
                right_layer,
            } => SwipeRenderState::between_layers(
                self.split_t,
                left_layer.map(LayerId::raw),
                right_layer.map(LayerId::raw),
            ),
            AppSwipeTarget::IntraLayerEpochs { layer_id, swapped } => {
                SwipeRenderState::intra_layer_epochs(self.split_t, layer_id.raw(), swapped)
            }
        })
    }
}

#[cfg(test)]
#[path = "swipe_tests.rs"]
mod tests;
