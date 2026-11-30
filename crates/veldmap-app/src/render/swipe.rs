//! Split-screen swipe curtain state, HiDPI-exact physical pixel snapping, and
//! half-plane scissor intersection helpers for [`super::GlobeRenderer`].

/// Target mode for a split-screen swipe curtain: either clipping two distinct
/// layers against each other or splitting a single dual-epoch layer (`Epoch A`
/// vs `Epoch B`) with zero extra VRAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwipeTarget {
    /// Clip `left_layer` to `[0, split_x)` and `right_layer` to `[split_x, width)`.
    BetweenLayers {
        left_layer: Option<u64>,
        right_layer: Option<u64>,
    },
    /// Split a single dual-epoch layer (`DrawOverlayContent::TemporalEpochSwipe`)
    /// into `Epoch A` vs `Epoch B` using the same scratch targets.
    IntraLayerEpochs {
        layer_id: u64,
        /// When `false` (default), Epoch A renders on the Left and Epoch B on
        /// the Right. When `true`, Epoch B renders on the Left and Epoch A on
        /// the Right.
        swapped: bool,
    },
}

/// Normalized split-screen swipe curtain parameters passed outside
/// [`super::DrawSnapshot`] so dragging the curtain never rebuilds the globe
/// quadtree or overlay cull lists.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwipeRenderState {
    /// Normalized horizontal curtain position in `[0.0, 1.0]` across the
    /// viewport width (`0.0` = far left, `1.0` = far right).
    pub split_t: f32,
    /// Between-layers or intra-layer dual-epoch swipe target.
    pub target: SwipeTarget,
}

impl SwipeRenderState {
    /// Construct a between-layers swipe curtain state.
    pub const fn between_layers(
        split_t: f32,
        left_layer: Option<u64>,
        right_layer: Option<u64>,
    ) -> Self {
        Self {
            split_t,
            target: SwipeTarget::BetweenLayers {
                left_layer,
                right_layer,
            },
        }
    }

    /// Construct an intra-layer `Epoch A <-> B` swipe curtain state.
    pub const fn intra_layer_epochs(split_t: f32, layer_id: u64, swapped: bool) -> Self {
        Self {
            split_t,
            target: SwipeTarget::IntraLayerEpochs { layer_id, swapped },
        }
    }
}

/// Side of the split-screen swipe curtain (`Left` or `Right`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwipeSide {
    Left,
    Right,
}

/// Which half-plane an overlay layer occupies under an active swipe curtain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SwipeClip {
    /// Unclipped across the full viewport.
    Full,
    /// Clipped to `[0, 0, split_x, height]`.
    Left,
    /// Clipped to `[split_x, 0, width - split_x, height]`.
    Right,
}

/// Snap a normalized curtain position `split_t ∈ [0.0, 1.0]` to an exact
/// physical framebuffer X coordinate in `0..=width_px`.
///
/// Both `GlobePaintCallback::prepare()` and the `egui::Painter` divider use
/// this helper so the rendered scissor edge and UI divider never drift by 1 px
/// under fractional HiDPI scaling.
pub fn snap_split_x(split_t: f32, width_px: u32) -> u32 {
    let t = if split_t.is_finite() {
        f64::from(split_t.clamp(0.0, 1.0))
    } else {
        0.5
    };
    (t * f64::from(width_px))
        .round()
        .clamp(0.0, f64::from(width_px)) as u32
}

/// Resolved `(epoch_a_scissor, epoch_b_scissor)` pair for an active
/// intra-layer `Epoch A <-> B` swipe.
pub(super) type IntraLayerEpochScissors = (Option<[u32; 4]>, Option<[u32; 4]>);

/// Physical-pixel resolved swipe state used both for `LastRenderKey` dirty
/// checking and Pass-2 scissor enforcement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ResolvedSwipe {
    pub(super) split_x: u32,
    pub(super) target: SwipeTarget,
}

impl ResolvedSwipe {
    /// Resolve normalized [`SwipeRenderState`] against exact physical viewport
    /// width `width_px`.
    pub(super) fn from_state(state: SwipeRenderState, width_px: u32) -> Self {
        Self {
            split_x: snap_split_x(state.split_t, width_px),
            target: state.target,
        }
    }

    fn left_half_scissor(&self, width: u32, height: u32) -> Option<[u32; 4]> {
        if width == 0 || height == 0 {
            return None;
        }
        let w = self.split_x.min(width);
        (w > 0).then_some([0, 0, w, height])
    }

    fn right_half_scissor(&self, width: u32, height: u32) -> Option<[u32; 4]> {
        if width == 0 || height == 0 {
            return None;
        }
        let x = self.split_x.min(width);
        let w = width.saturating_sub(x);
        (w > 0).then_some([x, 0, w, height])
    }

    /// Determine which half-plane `layer_id` renders into for between-layers
    /// swiping.
    ///
    /// If `left_layer == right_layer` or the swipe targets intra-layer epochs,
    /// returns [`SwipeClip::Full`].
    pub(super) fn clip_for_layer(&self, layer_id: u64) -> SwipeClip {
        let SwipeTarget::BetweenLayers {
            left_layer,
            right_layer,
        } = self.target
        else {
            return SwipeClip::Full;
        };
        if left_layer == right_layer {
            return SwipeClip::Full;
        }
        if matches!(left_layer, Some(id) if id == layer_id) {
            SwipeClip::Left
        } else if matches!(right_layer, Some(id) if id == layer_id) {
            SwipeClip::Right
        } else {
            SwipeClip::Full
        }
    }

    /// Compute the physical scissor rectangle `[x, y, w, h]` for `layer_id`,
    /// returning `None` when the half-plane has zero width or height (so `wgpu`
    /// never receives a zero-sized scissor rect).
    pub(super) fn scissor_for_layer(
        &self,
        layer_id: u64,
        width: u32,
        height: u32,
    ) -> Option<[u32; 4]> {
        if width == 0 || height == 0 {
            return None;
        }
        match self.clip_for_layer(layer_id) {
            SwipeClip::Full => Some([0, 0, width, height]),
            SwipeClip::Left => self.left_half_scissor(width, height),
            SwipeClip::Right => self.right_half_scissor(width, height),
        }
    }

    /// If this swipe targets intra-layer epochs of `layer_id`, return
    /// `Some((epoch_a_scissor, epoch_b_scissor))` respecting `swapped` and
    /// never returning zero-sized scissor rectangles.
    pub(super) fn intra_layer_epoch_scissors(
        &self,
        layer_id: u64,
        width: u32,
        height: u32,
    ) -> Option<IntraLayerEpochScissors> {
        let SwipeTarget::IntraLayerEpochs {
            layer_id: target_id,
            swapped,
        } = self.target
        else {
            return None;
        };
        if target_id != layer_id {
            return None;
        }
        let left = self.left_half_scissor(width, height);
        let right = self.right_half_scissor(width, height);
        Some(if swapped {
            (right, left)
        } else {
            (left, right)
        })
    }
}

/// Return which swipe side is clipped away at viewport-local physical X
/// coordinate `cursor_x`, matching `ResolvedSwipe::scissor_for_layer` and
/// `ResolvedSwipe::intra_layer_epoch_scissors` identically (including
/// `split_x == 0`, `split_x >= width_px`, and same-layer full-viewport
/// collapse).
pub(crate) fn swipe_excluded_side_at_divider(
    state: &SwipeRenderState,
    cursor_x: f32,
    width_px: u32,
) -> Option<SwipeSide> {
    if width_px == 0 {
        return None;
    }
    if let SwipeTarget::BetweenLayers {
        left_layer,
        right_layer,
    } = state.target
        && left_layer == right_layer
    {
        return None;
    }
    let resolved = ResolvedSwipe::from_state(*state, width_px);
    if resolved.split_x == 0 {
        Some(SwipeSide::Left)
    } else if resolved.split_x >= width_px || cursor_x < resolved.split_x as f32 {
        Some(SwipeSide::Right)
    } else {
        Some(SwipeSide::Left)
    }
}

/// Intersect two `[x, y, width, height]` scissor rectangles, returning `None`
/// whenever the intersection is empty (zero width or zero height).
pub(super) fn intersect_scissor_rects(a: [u32; 4], b: [u32; 4]) -> Option<[u32; 4]> {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = a[0].saturating_add(a[2]).min(b[0].saturating_add(b[2]));
    let y1 = a[1].saturating_add(a[3]).min(b[1].saturating_add(b[3]));
    let w = x1.saturating_sub(x0);
    let h = y1.saturating_sub(y0);
    (w > 0 && h > 0).then_some([x0, y0, w, h])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_split_x_handles_bounds_and_non_finite_values() {
        assert_eq!(snap_split_x(0.0, 1000), 0);
        assert_eq!(snap_split_x(1.0, 1000), 1000);
        assert_eq!(snap_split_x(-0.5, 1000), 0);
        assert_eq!(snap_split_x(1.5, 1000), 1000);
        assert_eq!(snap_split_x(0.5, 1001), 501);
        assert_eq!(snap_split_x(f32::NAN, 800), 400);
    }

    #[test]
    fn resolved_swipe_scissors_and_intersections_never_produce_zero_rects() {
        let left =
            ResolvedSwipe::from_state(SwipeRenderState::between_layers(0.0, Some(1), Some(2)), 200);
        assert_eq!(left.scissor_for_layer(1, 200, 100), None);
        assert_eq!(left.scissor_for_layer(2, 200, 100), Some([0, 0, 200, 100]));
        assert_eq!(left.scissor_for_layer(3, 200, 100), Some([0, 0, 200, 100]));

        let right =
            ResolvedSwipe::from_state(SwipeRenderState::between_layers(1.0, Some(1), Some(2)), 200);
        assert_eq!(right.scissor_for_layer(1, 200, 100), Some([0, 0, 200, 100]));
        assert_eq!(right.scissor_for_layer(2, 200, 100), None);

        let mid =
            ResolvedSwipe::from_state(SwipeRenderState::between_layers(0.4, Some(1), Some(2)), 200);
        assert_eq!(mid.scissor_for_layer(1, 200, 100), Some([0, 0, 80, 100]));
        assert_eq!(mid.scissor_for_layer(2, 200, 100), Some([80, 0, 120, 100]));

        // Same layer on both sides collapses safely to Full.
        let same =
            ResolvedSwipe::from_state(SwipeRenderState::between_layers(0.5, Some(7), Some(7)), 200);
        assert_eq!(same.clip_for_layer(7), SwipeClip::Full);

        // Intra-layer epoch swipe splits Epoch A and Epoch B and respects swap.
        let intra =
            ResolvedSwipe::from_state(SwipeRenderState::intra_layer_epochs(0.4, 9, false), 200);
        assert_eq!(
            intra.intra_layer_epoch_scissors(9, 200, 100),
            Some((Some([0, 0, 80, 100]), Some([80, 0, 120, 100])))
        );
        assert_eq!(intra.intra_layer_epoch_scissors(8, 200, 100), None);

        let intra_swapped =
            ResolvedSwipe::from_state(SwipeRenderState::intra_layer_epochs(0.0, 9, true), 200);
        assert_eq!(
            intra_swapped.intra_layer_epoch_scissors(9, 200, 100),
            Some((Some([0, 0, 200, 100]), None))
        );

        // Disjoint and touching intersections return None.
        assert_eq!(
            intersect_scissor_rects([0, 0, 80, 100], [80, 0, 120, 100]),
            None
        );
        assert_eq!(
            intersect_scissor_rects([10, 20, 100, 50], [50, 30, 80, 100]),
            Some([50, 30, 60, 40])
        );
    }

    #[test]
    fn swipe_excluded_side_matches_resolved_scissor_boundaries() {
        let mid = SwipeRenderState::between_layers(0.4, Some(1), Some(2));
        assert_eq!(
            swipe_excluded_side_at_divider(&mid, 79.9, 200),
            Some(SwipeSide::Right)
        );
        assert_eq!(
            swipe_excluded_side_at_divider(&mid, 80.0, 200),
            Some(SwipeSide::Left)
        );
        assert_eq!(swipe_excluded_side_at_divider(&mid, 50.0, 0), None);

        let far_left = SwipeRenderState::between_layers(0.0, Some(1), Some(2));
        assert_eq!(
            swipe_excluded_side_at_divider(&far_left, 0.0, 200),
            Some(SwipeSide::Left)
        );

        let far_right = SwipeRenderState::between_layers(1.0, Some(1), Some(2));
        assert_eq!(
            swipe_excluded_side_at_divider(&far_right, 200.0, 200),
            Some(SwipeSide::Right)
        );

        let same = SwipeRenderState::between_layers(0.5, Some(7), Some(7));
        assert_eq!(swipe_excluded_side_at_divider(&same, 50.0, 200), None);

        let intra = SwipeRenderState::intra_layer_epochs(0.4, 9, false);
        assert_eq!(
            swipe_excluded_side_at_divider(&intra, 79.9, 200),
            Some(SwipeSide::Right)
        );
        assert_eq!(
            swipe_excluded_side_at_divider(&intra, 80.0, 200),
            Some(SwipeSide::Left)
        );
    }
}
