//! Standalone `Order::Middle` creation & editing dialogs:
//! - `stac`: Standalone STAC Catalog Search dialog (`460 pt` max width, auto-collapses while drawing AOI box)
//! - `band_math_builder`: Standalone `"Band Math & CHM Builder"` dialog (`440 pt` max width)
//! - `vector_editor`: Anchored right-side Feature Properties card & blocking `CloseGuard` unsaved-changes modal

pub(crate) mod band_math_builder;
pub(crate) mod stac;
pub(crate) mod vector_editor;

/// Standalone data-creation dialog kinds launched from `Layers → + Add ▾` or
/// cross-panel workspace commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DataToolKind {
    StacSearch,
    BandMathBuilder,
}
