//! Library surface of `veldmap-app` exposing [`VeldmapApp`], [`AppError`],
//! [`StartupOptions`], [`CliOutcome`], [`parse_cli_args`], and
//! [`clamp_to_primary_backends`] for the binary entry point, plus a
//! `test-support`-gated headless rendering/upload harness for GPU smoke tests
//! and `naga` shader validation.
//!
//! `veldmap-app` owns the desktop `eframe`/`egui` shell, offscreen two-pass
//! `wgpu` globe renderer, multi-layer raster/vector/STAC orchestration,
//! background analytics and PNG/GeoTIFF export workers, and canonical `v1`
//! workspace persistence. See `docs/README.md` for the full architecture
//! overview and module map.

#![forbid(unsafe_code)]

mod analytics;
mod app;
mod band_math;
mod basemap;
mod colormap;
mod export;
mod fonts;
mod format;
#[cfg(not(any(test, feature = "test-support")))]
mod gpu_tiles;
#[cfg(any(test, feature = "test-support"))]
pub mod gpu_tiles;
mod layers;
mod measure;
mod omnibar;
#[cfg(not(any(test, feature = "test-support")))]
mod render;
#[cfg(any(test, feature = "test-support"))]
pub mod render;
mod scene;
mod stac;
mod storage;
mod terrain;
pub(crate) mod tile_writer;
mod ui;
mod vectors;
mod worker;

pub use app::{AppError, CliOutcome, StartupOptions, VeldmapApp, parse_cli_args};
#[cfg(any(debug_assertions, feature = "dev-remote"))]
pub use app::{DevRemoteStartup, parse_cli_args_with_dev_remote};
/// Narrow public surface of the opt-in Dev Remote Control bridge (compiled by
/// default in debug builds and via `--features dev-remote` in release builds)
/// used by the companion `veldmap-ctl` binary.
#[cfg(any(debug_assertions, feature = "dev-remote"))]
pub mod dev_remote {
    pub use crate::app::dev_remote::{client, protocol};
}
#[cfg(any(test, feature = "test-support"))]
pub use basemap::policy as basemap_policy;
#[cfg(any(test, feature = "test-support"))]
pub use basemap::{BUNDLED_BASEMAP_CONFIG, BUNDLED_BASEMAP_JPEG, BUNDLED_MAX_LEVEL};
pub use render::clamp_to_primary_backends;

/// Clamp a display opacity into `0.0..=1.0`, falling back to `1.0` for
/// non-finite values (`NaN` / infinities) so `f32::NAN.clamp(0.0, 1.0)` can
/// never propagate `NaN` into layer or renderer state.
pub(crate) fn clamp_opacity(opacity: f32) -> f32 {
    if opacity.is_finite() {
        opacity.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// Clamp a normalized split/blend ratio into `0.0..=1.0`, falling back to `0.5`
/// for non-finite values (`NaN` / infinities).
pub(crate) fn clamp_unit_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.5
    }
}

#[cfg(test)]
mod tests {
    use super::{clamp_opacity, clamp_unit_ratio};

    #[test]
    fn clamp_opacity_clamps_and_guards_non_finite_values() {
        assert_eq!(clamp_opacity(0.4), 0.4);
        assert_eq!(clamp_opacity(-0.5), 0.0);
        assert_eq!(clamp_opacity(1.5), 1.0);
        assert_eq!(clamp_opacity(f32::NAN), 1.0);
        assert_eq!(clamp_opacity(f32::INFINITY), 1.0);
        assert_eq!(clamp_opacity(f32::NEG_INFINITY), 1.0);
    }

    #[test]
    fn clamp_unit_ratio_clamps_and_defaults_non_finite_to_half() {
        assert_eq!(clamp_unit_ratio(0.25), 0.25);
        assert_eq!(clamp_unit_ratio(-1.0), 0.0);
        assert_eq!(clamp_unit_ratio(2.0), 1.0);
        assert_eq!(clamp_unit_ratio(f32::NAN), 0.5);
        assert_eq!(clamp_unit_ratio(f32::INFINITY), 0.5);
        assert_eq!(clamp_unit_ratio(f32::NEG_INFINITY), 0.5);
    }
}
