//! Asset-only leaf scene content (`SceneContent`) shared across multi-temporal
//! `Timeline`, `DemMosaic`, and `DynamicSceneMosaic` slot caches.
//!
//! Styling (`LayerStyle`, `BandMathStyle`, `ReliefStyle`) lives once on the
//! owning parent layer rather than being duplicated per scene/epoch.

use std::hash::Hash;

use veldmap_core::geo::{CullFrustum, FootprintBounds};
use veldmap_core::tile::{PixelFormat, StreamKey};

use crate::render::ScratchDemand;

use super::asset::{LayerStream, RasterAsset};
use super::band_math::BandMathStyle;
use super::slot_cache::AsyncSlotCache;

/// Asset-only scene payload stored inside an [`AsyncSlotCache`] slot.
pub(in crate::layers) enum SceneContent {
    Single(Box<RasterAsset>),
    BandSet {
        bands: Vec<RasterAsset>,
        scl: Option<Box<RasterAsset>>,
    },
}

impl SceneContent {
    pub(in crate::layers) fn single_asset(&self) -> Option<&RasterAsset> {
        match self {
            Self::Single(asset) => Some(asset),
            Self::BandSet { .. } => None,
        }
    }

    pub(in crate::layers) fn single_asset_mut(&mut self) -> Option<&mut RasterAsset> {
        match self {
            Self::Single(asset) => Some(asset),
            Self::BandSet { .. } => None,
        }
    }

    /// Primary reference asset (single asset or `bands[0]` for a `BandSet`).
    pub(in crate::layers) fn reference_asset(&self) -> &RasterAsset {
        match self {
            Self::Single(asset) => asset,
            Self::BandSet { bands, .. } => &bands[0],
        }
    }

    pub(in crate::layers) fn footprint(&self) -> Option<FootprintBounds> {
        self.reference_asset().geo().footprint()
    }

    pub(in crate::layers) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        self.reference_asset().geo().source_pixel_size_m()
    }

    pub(in crate::layers) fn any_asset(&self, mut f: impl FnMut(&RasterAsset) -> bool) -> bool {
        match self {
            Self::Single(asset) => f(asset),
            Self::BandSet { bands, scl } => {
                bands.iter().any(&mut f) || scl.as_deref().is_some_and(f)
            }
        }
    }

    pub(in crate::layers) fn for_each_asset(&self, mut f: impl FnMut(&RasterAsset)) {
        match self {
            Self::Single(asset) => f(asset),
            Self::BandSet { bands, scl } => {
                for a in bands {
                    f(a);
                }
                if let Some(s) = scl {
                    f(s);
                }
            }
        }
    }

    pub(in crate::layers) fn for_each_asset_mut(&mut self, mut f: impl FnMut(&mut RasterAsset)) {
        match self {
            Self::Single(asset) => f(asset),
            Self::BandSet { bands, scl } => {
                for a in bands {
                    f(a);
                }
                if let Some(s) = scl {
                    f(s);
                }
            }
        }
    }

    /// Push every active [`LayerStream`] (omitting `SCL` when `scl_enabled` is
    /// `false`).
    pub(in crate::layers) fn push_active_streams<'a>(
        &'a self,
        scl_enabled: bool,
        out: &mut Vec<&'a LayerStream>,
    ) {
        match self {
            Self::Single(asset) => out.push(asset.stream()),
            Self::BandSet { bands, scl } => {
                for b in bands {
                    out.push(b.stream());
                }
                if scl_enabled && let Some(s) = scl {
                    out.push(s.stream());
                }
            }
        }
    }

    /// Push every active [`StreamKey`] (omitting `SCL` when `scl_enabled` is
    /// `false`) directly into `out` without an intermediate `Vec<&LayerStream>`.
    pub(in crate::layers) fn push_active_stream_keys(
        &self,
        scl_enabled: bool,
        out: &mut Vec<StreamKey>,
    ) {
        match self {
            Self::Single(asset) => out.push(asset.meta().stream_key()),
            Self::BandSet { bands, scl } => {
                for b in bands {
                    out.push(b.meta().stream_key());
                }
                if scl_enabled && let Some(s) = scl {
                    out.push(s.meta().stream_key());
                }
            }
        }
    }

    /// Update observed tile bytes on every constituent asset matching `stream`,
    /// returning `true` if any asset matched.
    pub(in crate::layers) fn observe_stream_tile_bytes(
        &mut self,
        stream: StreamKey,
        bytes: usize,
    ) -> bool {
        let mut matched = false;
        self.for_each_asset_mut(|asset| {
            matched |= asset.observe_stream_tile_bytes(stream, bytes);
        });
        matched
    }

    pub(in crate::layers) fn active_stream_count(&self, scl_enabled: bool) -> usize {
        match self {
            Self::Single(_) => 1,
            Self::BandSet { bands, scl } => bands.len() + usize::from(scl_enabled && scl.is_some()),
        }
    }

    pub(in crate::layers) fn scratch_requirements(
        &self,
        band_math_style: Option<&BandMathStyle>,
    ) -> ScratchDemand {
        match self {
            Self::Single(_) => ScratchDemand::NONE,
            Self::BandSet { bands, scl } => {
                let Some(style) = band_math_style else {
                    return ScratchDemand::NONE;
                };
                ScratchDemand {
                    float_bands: bands.len().min(4),
                    needs_u8_mask: style.scl_mask_enabled() && scl.is_some(),
                    rgba_targets: 0,
                }
            }
        }
    }

    pub(in crate::layers) fn output_units(
        &self,
        band_math_style: Option<&BandMathStyle>,
    ) -> Option<String> {
        match self {
            Self::Single(asset) => asset.band_units(),
            Self::BandSet { bands, .. } => {
                let style = band_math_style?;
                (style.formula() == crate::band_math::BandMathFormula::Difference)
                    .then(|| bands.first().and_then(RasterAsset::band_units))
                    .flatten()
            }
        }
    }

    pub(in crate::layers) fn intersects_frustum(&mut self, frustum: &CullFrustum) -> bool {
        match self {
            Self::Single(asset) => asset.geo_mut().intersects_frustum(frustum),
            Self::BandSet { bands, scl } => {
                let any_band = bands
                    .iter_mut()
                    .any(|b| b.geo_mut().intersects_frustum(frustum));
                let any_scl = scl
                    .as_mut()
                    .is_some_and(|s| s.geo_mut().intersects_frustum(frustum));
                any_band || any_scl
            }
        }
    }

    pub(in crate::layers) fn clear_wanted(&mut self) {
        self.for_each_asset_mut(RasterAsset::clear_wanted);
    }

    /// Clear `wanted` on the optional `SCL` mask asset (if present) and return
    /// its [`StreamKey`] so the manager can cancel any in-flight mask jobs.
    pub(in crate::layers) fn disable_scl_wanted(&mut self) -> Option<StreamKey> {
        if let Self::BandSet { scl: Some(scl), .. } = self {
            scl.clear_wanted();
            Some(scl.meta().stream_key())
        } else {
            None
        }
    }

    pub(in crate::layers) fn supports_scalar_diff(
        &self,
        band_math_style: Option<&BandMathStyle>,
    ) -> bool {
        match self {
            Self::Single(asset) => asset.meta().spec.format == PixelFormat::R32Float,
            Self::BandSet { .. } => band_math_style.is_some_and(|s| s.formula().is_scalar()),
        }
    }

    pub(in crate::layers) fn supports_cross_fade(
        &self,
        band_math_style: Option<&BandMathStyle>,
    ) -> bool {
        match self {
            Self::Single(asset) => asset.meta().spec.format == PixelFormat::Rgba8UnormSrgb,
            Self::BandSet { bands, .. } => {
                bands.len() >= 3 && band_math_style.is_some_and(|s| !s.formula().is_scalar())
            }
        }
    }

    /// Record every constituent asset's [`veldmap_core::tile::SourceId`] and
    /// [`StreamKey`] into `cache`'s historical tracking sets.
    pub(in crate::layers) fn record_seen_into<K: Eq + Hash + Clone + Ord, V>(
        &self,
        cache: &mut AsyncSlotCache<K, V>,
    ) {
        self.for_each_asset(|a| {
            cache.record_seen_source(a.source_id());
            cache.record_seen_stream(a.meta().stream_key());
        });
    }
}
