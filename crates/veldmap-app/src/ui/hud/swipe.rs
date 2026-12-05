//! Split-screen Swipe curtain divider and inset-aware side-label badges.
//!
//! Interactive Swipe mode controls live in the unified top-center Mode Pill
//! (`ui/shell.rs`) so there is never a duplicate floating bar + pill.

use eframe::egui;
use veldmap_core::expr::DiffSign;

use crate::colormap::ColormapId;
use crate::layers::{LayerId, LayerListEntry};
use crate::ui::theme;

use super::paint_hud_card;

/// Sub-mode selectable in `Dates` Compare Mode on the unified Top-Center
/// Compare Bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompareDatesChoice {
    Swipe,
    Fade,
    ScalarDiff,
}

/// Active `Dates` comparison sub-mode payload rendered inline on the Top-Center
/// Compare Bar.
#[derive(Clone, Debug)]
pub(crate) enum CompareDatesMode {
    Swipe {
        left_label: String,
        right_label: String,
        swapped: bool,
    },
    Fade {
        blend_t: f32,
        date_a: String,
        date_b: String,
    },
    ScalarDiff {
        diff_sign: DiffSign,
        colormap: ColormapId,
        invert_colormap: bool,
    },
}

impl CompareDatesMode {
    pub(crate) const fn choice(&self) -> CompareDatesChoice {
        match self {
            Self::Swipe { .. } => CompareDatesChoice::Swipe,
            Self::Fade { .. } => CompareDatesChoice::Fade,
            Self::ScalarDiff { .. } => CompareDatesChoice::ScalarDiff,
        }
    }
}

/// Presentation-only payload rendered by the unified Top-Center Compare Bar
/// (stays open across `Layers` Swipe, `Dates` Swipe, `Dates` Fade, and `Dates`
/// Δ Diff so `Done` always exits Compare cleanly).
#[derive(Clone, Debug)]
pub(crate) enum CompareBarMode {
    Layers {
        left: Option<LayerId>,
        right: Option<LayerId>,
    },
    Dates {
        layer_id: LayerId,
        is_catalog: bool,
        supports_scalar_diff: bool,
        supports_cross_fade: bool,
        mode: CompareDatesMode,
    },
}

/// User action emitted by the unified Top-Center Compare Bar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SwipeHudAction {
    SetLeft(Option<LayerId>),
    SetRight(Option<LayerId>),
    SwitchToBetweenLayers,
    SwitchToIntraLayerEpochs(LayerId),
    SetDatesMode {
        layer_id: LayerId,
        choice: CompareDatesChoice,
    },
    SetCrossFadeBlend {
        layer_id: LayerId,
        is_catalog: bool,
        blend_t: f32,
        commit: bool,
    },
    SetDiffColormap {
        layer_id: LayerId,
        is_catalog: bool,
        colormap: ColormapId,
        invert: bool,
    },
    Swap,
    Close,
}

/// Presentation-only mode for the split-screen Swipe curtain badges and PNG export.
#[derive(Clone, Debug)]
pub(crate) enum SwipeHudMode {
    BetweenLayers {
        left: Option<LayerId>,
        right: Option<LayerId>,
    },
    IntraLayerEpochs {
        left_label: String,
        right_label: String,
    },
}

impl SwipeHudMode {
    /// Resolve the `(left, right)` badge labels for the active swipe curtain
    /// (shared by the live HUD and off-thread cartographic PNG export).
    pub(crate) fn side_labels(&self, layers: &[LayerListEntry]) -> (String, String) {
        match self {
            Self::BetweenLayers { left, right } => (
                format!("A (Left): {}", format_swipe_side_label(*left, layers)),
                format!("B (Right): {}", format_swipe_side_label(*right, layers)),
            ),
            Self::IntraLayerEpochs {
                left_label,
                right_label,
                ..
            } => (left_label.clone(), right_label.clone()),
        }
    }
}

/// Paint the HiDPI-snapped split-screen swipe curtain divider line, inset-aware
/// draggable grip handle, and side-label badges onto `painter`.
///
/// `mode_pill_bottom` supplies the live bottom Y coordinate of the Top-Center
/// Mode Pill so the Left/Right canvas badges always sit cleanly at
/// `mode_pill_bottom.max(safe_rect.top()) + 8.0` and never collide behind the pill.
#[expect(
    clippy::too_many_arguments,
    reason = "pure HUD painter taking viewport, safe rect, live mode-pill clearance, divider X, layers, swipe mode, and hover flag"
)]
pub(crate) fn paint_swipe_curtain(
    painter: &egui::Painter,
    viewport_rect: egui::Rect,
    safe_rect: egui::Rect,
    mode_pill_bottom: Option<f32>,
    divider_x: f32,
    layers: &[LayerListEntry],
    mode: &SwipeHudMode,
    hovered_or_dragging: bool,
) {
    let x = divider_x.clamp(viewport_rect.left(), viewport_rect.right());
    // Subtle dark outer halo for contrast over bright clouds/snow.
    painter.line_segment(
        [
            egui::pos2(x, viewport_rect.top()),
            egui::pos2(x, viewport_rect.bottom()),
        ],
        egui::Stroke::new(3.5, egui::Color32::from_black_alpha(150)),
    );
    painter.line_segment(
        [
            egui::pos2(x, viewport_rect.top()),
            egui::pos2(x, viewport_rect.bottom()),
        ],
        egui::Stroke::new(1.5, theme::TEXT_PRIMARY),
    );

    // Draggable circular grip handle vertically centered in `safe_rect` and
    // clamped horizontally into `safe_rect` so it stays visible even when a
    // floating side card is open.
    let handle_r = if hovered_or_dragging { 16.0 } else { 14.0 };
    let handle_x = if safe_rect.width() > handle_r * 2.0 + 8.0 {
        x.clamp(
            safe_rect.left() + handle_r + 4.0,
            safe_rect.right() - handle_r - 4.0,
        )
    } else {
        x
    };
    let handle_y = safe_rect.center().y.clamp(
        viewport_rect.top() + handle_r + 8.0,
        viewport_rect.bottom() - handle_r - 8.0,
    );
    let center = egui::pos2(handle_x, handle_y);
    painter.circle_filled(
        center,
        handle_r,
        if hovered_or_dragging {
            theme::SURFACE_HOVER
        } else {
            theme::GLASS_PANEL_BG
        },
    );
    painter.circle_stroke(
        center,
        handle_r,
        egui::Stroke::new(
            1.5,
            if hovered_or_dragging {
                theme::ACTIVE_BORDER
            } else {
                theme::TEXT_PRIMARY
            },
        ),
    );
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        "◀ ▶",
        egui::FontId::proportional(10.0),
        theme::TEXT_PRIMARY,
    );

    // Compact Left / Right side label badges flanking the divider cleanly
    // inside `safe_rect` with guaranteed 8 pt clearance below the live Mode Pill.
    let pill_bottom = mode_pill_bottom.unwrap_or(safe_rect.top() + 36.0);
    let label_y = (pill_bottom.max(safe_rect.top()) + 8.0).min(safe_rect.bottom() - 28.0);
    let font = egui::FontId::proportional(11.0);
    let pad = egui::vec2(6.0, 3.0);
    let paint_side = |text: &str, anchor_x: f32, align_right: bool| {
        if text.is_empty() {
            return;
        }
        let clipped = truncate_badge_label(text, 26);
        let galley = painter.layout_no_wrap(clipped, font.clone(), theme::TEXT_PRIMARY);
        let size = galley.size() + pad * 2.0;
        let min_x = if align_right {
            anchor_x - size.x - 10.0
        } else {
            anchor_x + 10.0
        };
        let pill = egui::Rect::from_min_size(egui::pos2(min_x, label_y), size);
        if pill.left() >= safe_rect.left() + 8.0 && pill.right() <= safe_rect.right() - 8.0 {
            paint_hud_card(painter, pill);
            painter.galley(pill.min + pad, galley, egui::Color32::WHITE);
        }
    };
    let (left_label, right_label) = mode.side_labels(layers);
    paint_side(&left_label, x, true);
    paint_side(&right_label, x, false);
}

pub(crate) fn truncate_badge_label(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut indices = text.char_indices();
    match indices.nth(max_chars) {
        None => text.to_owned(),
        Some(_) => {
            let cut = text
                .char_indices()
                .nth(max_chars.saturating_sub(1))
                .map_or(0, |(idx, _)| idx);
            let mut out = String::with_capacity(cut + '…'.len_utf8());
            out.push_str(&text[..cut]);
            out.push('…');
            out
        }
    }
}

pub(crate) fn format_swipe_layer_label(layer: &LayerListEntry) -> String {
    if layer.visible {
        layer.name.clone()
    } else {
        format!("{} (hidden)", layer.name)
    }
}

pub(crate) fn format_swipe_side_label(
    selected: Option<LayerId>,
    layers: &[LayerListEntry],
) -> String {
    selected
        .and_then(|target| layers.iter().find(|l| l.id == target))
        .map_or_else(|| "Basemap".to_owned(), format_swipe_layer_label)
}
