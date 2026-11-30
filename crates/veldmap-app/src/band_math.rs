//! Dependency-free analytical Band Math mode contract, colormap name lookup,
//! and shared RGB gamma bounds used across `layers/`, `render/`, `storage/`,
//! and `ui/`.
//!
//! Kept at crate root so `render/`, `layers/`, `storage/`, and `ui/` never
//! introduce cyclic module edges.

use veldmap_core::expr::{BandExpr, CompiledBandExpr, DiffSign, MAX_EXPR_BANDS_SINGLE};

use crate::colormap::ColormapId;
use crate::render::DrawBandMathMode;

/// Minimum supported RGB composite display gamma.
const MIN_RGB_GAMMA: f32 = 0.2;
/// Maximum supported RGB composite display gamma.
const MAX_RGB_GAMMA: f32 = 4.0;

/// Clamp an RGB composite gamma into `0.2..=4.0`, falling back to `1.0` for
/// non-finite or non-positive values across live styling, GPU rendering, and
/// persisted session/project normalization.
pub(crate) fn clamp_rgb_gamma(gamma: f32) -> f32 {
    if gamma.is_finite() && gamma > 0.0 {
        gamma.clamp(MIN_RGB_GAMMA, MAX_RGB_GAMMA)
    } else {
        1.0
    }
}

/// Map a canonical colormap name (from [`veldmap_core::domain::ProductRecipe`])
/// into [`ColormapId`], falling back to [`ColormapId::Viridis`].
pub(crate) fn colormap_id_from_name(name: &str) -> ColormapId {
    match name.trim().to_ascii_lowercase().as_str() {
        "rdylgn" => ColormapId::RdYlGn,
        "brbg" => ColormapId::BrBG,
        "rdbu" | "coolwarm" => ColormapId::RdBu,
        "plasma" => ColormapId::Plasma,
        "inferno" | "magma" => ColormapId::Inferno,
        "terrain" => ColormapId::Terrain,
        "turbo" => ColormapId::Turbo,
        "grayscale" | "gray" | "grey" => ColormapId::Grayscale,
        _ => ColormapId::Viridis,
    }
}

/// Analytical band-combination mode replacing closed `BandMathFormula` enums:
/// either a bounded scalar [`BandExpr`] (`<= 4` single / `<= 3` diffable bands)
/// with [`DiffSign`], or a 3-band physical RGB composite.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BandMathMode {
    Scalar { expr: BandExpr, diff_sign: DiffSign },
    Rgb,
}

impl BandMathMode {
    /// Construct a validated scalar mode (defaulting to [`DiffSign::PostMinusPre`]).
    pub(crate) fn scalar(expr: BandExpr, diff_sign: DiffSign) -> Self {
        Self::Scalar { expr, diff_sign }
    }

    /// Number of float input bands required (`1..=4` for scalar, `3` for RGB).
    pub(crate) fn required_bands(&self) -> usize {
        match self {
            Self::Scalar { expr, .. } => expr.required_bands().clamp(1, MAX_EXPR_BANDS_SINGLE),
            Self::Rgb => 3,
        }
    }

    /// Return whether this mode outputs a 1-channel scalar (styled via colormap LUT).
    pub(crate) const fn is_scalar(&self) -> bool {
        matches!(self, Self::Scalar { .. })
    }

    /// Return whether this mode supports dual-epoch scalar differencing (`<= 3` bands).
    pub(crate) fn is_diffable(&self) -> bool {
        match self {
            Self::Scalar { expr, .. } => expr.is_diffable(),
            Self::Rgb => false,
        }
    }

    /// Return the [`DiffSign`] (defaults to [`DiffSign::PostMinusPre`] for RGB).
    pub(crate) const fn diff_sign(&self) -> DiffSign {
        match self {
            Self::Scalar { diff_sign, .. } => *diff_sign,
            Self::Rgb => DiffSign::PostMinusPre,
        }
    }

    /// Return whether this expression preserves its inputs' physical units.
    pub(crate) fn preserves_band_units(&self) -> bool {
        match self {
            Self::Scalar { expr, .. } => expr.preserves_band_units(),
            Self::Rgb => false,
        }
    }

    /// Compile the scalar [`BandExpr`] (returns `None` for RGB or invalid expr).
    pub(crate) fn compile_scalar(&self) -> Option<CompiledBandExpr> {
        match self {
            Self::Scalar { expr, .. } => expr.compile().ok(),
            Self::Rgb => None,
        }
    }

    /// Convert to the GPU [`DrawBandMathMode`] (falls back to `b0` passthrough
    /// only if an AST somehow failed validation).
    pub(crate) fn to_draw_mode(&self) -> DrawBandMathMode {
        match self {
            Self::Scalar { expr, .. } => {
                let compiled = expr
                    .compile()
                    .unwrap_or_else(|_| CompiledBandExpr::single_band());
                DrawBandMathMode::Scalar(Box::new(compiled))
            }
            Self::Rgb => DrawBandMathMode::Rgb,
        }
    }

    /// Human-readable default slot labels for the band inputs.
    #[cfg(test)]
    pub(crate) fn default_slot_names(&self) -> Vec<String> {
        match self {
            Self::Rgb => vec!["Red".to_owned(), "Green".to_owned(), "Blue".to_owned()],
            Self::Scalar { expr, .. } => (0..expr.required_bands().clamp(1, MAX_EXPR_BANDS_SINGLE))
                .map(|i| format!("b{i}"))
                .collect(),
        }
    }

    /// Compact formula display string (e.g. `"(b0 - b1) / (b0 + b1)"` or `"RGB"`).
    pub(crate) fn formula_display(&self) -> String {
        match self {
            Self::Scalar { expr, .. } => expr.format_expr(),
            Self::Rgb => "RGB (R, G, B)".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_rgb_gamma_bounds_and_sanitizes_invalid_values() {
        assert_eq!(clamp_rgb_gamma(1.5), 1.5);
        assert_eq!(clamp_rgb_gamma(0.05), 0.2);
        assert_eq!(clamp_rgb_gamma(5.0), 4.0);
        assert_eq!(clamp_rgb_gamma(0.0), 1.0);
        assert_eq!(clamp_rgb_gamma(-1.0), 1.0);
        assert_eq!(clamp_rgb_gamma(f32::NAN), 1.0);
        assert_eq!(clamp_rgb_gamma(f32::INFINITY), 1.0);
    }

    #[test]
    fn band_math_mode_slot_names_match_required_bands() {
        for mode in [
            BandMathMode::scalar(BandExpr::normalized_diff(0, 1), DiffSign::PostMinusPre),
            BandMathMode::scalar(BandExpr::evi(), DiffSign::PostMinusPre),
            BandMathMode::scalar(
                BandExpr::parse("b0 + b1 + b2 + b3").unwrap(),
                DiffSign::PostMinusPre,
            ),
            BandMathMode::Rgb,
        ] {
            assert_eq!(mode.default_slot_names().len(), mode.required_bands());
        }
    }
}
