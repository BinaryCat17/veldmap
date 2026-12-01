//! Library surface of `veldmap-app` exposing [`VeldmapApp`], [`AppError`],
//! and [`clamp_to_primary_backends`] for the binary entry point, plus a
//! `test-support`-gated headless rendering/upload harness for GPU smoke tests
//! and `naga` shader validation.
//!
//! ## Internal Modules
//! - `analytics` — Off-UI-thread multi-polygon AOI zonal statistics, 1D pixel
//!   time-series, bounded-memory quantiles, and RFC 4180 CSV export.
//! - `app` — Top-level `eframe::App` shell, input/tool state, native `rfd`
//!   dialogs, `egui_wgpu::CallbackResources` bridge, and session restoration.
//! - `band_math` — Dependency-free Band Math formula contract and shared RGB
//!   gamma bounds.
//! - `basemap` — Bundled NASA Blue Marble & live HTTP basemap policy/streaming.
//! - `colormap` — Linear-light scientific colormaps & categorical palettes.
//! - `export` — Pure-Rust CPU cartographic PNG overlay compositor (metric scale
//!   bar, rotated North arrow, scientific colorbar, and caption pill).
//! - `format` — Pure-Rust GIS display formatters (coordinates, MGRS, metric
//!   distances, GSD, areas, and 1–2–5 scale bar geometry).
//! - `gpu_tiles` — Bounded `GpuTileCache` and enqueue-bounded `PendingUploads`.
//! - `layers` — `OverlayManager`, `LayerStack`, multi-asset `BandMath`,
//!   multi-temporal `Timeline`, background I/O/decode/tile-write orchestration,
//!   and CPU cursor probing.
//! - `measure` — Interactive Karney WGS84 distance/area measurement session.
//! - `omnibar` — 5-Tier Local-First Omnibar orchestrator and opt-in Enter-only
//!   online Nominatim geocoder controller.
//! - `render` — Offscreen two-pass `wgpu` `GlobeRenderer` (Pass 1
//!   body + segmented depth-less Pass 2 overlays, `BandMath` / `TemporalDiff` /
//!   `TemporalCrossFade` scratch pool, split-screen swipe scissors, vectors,
//!   and procedural graticule).
//! - `scene` — `SceneState` mediator coordinating camera snapshots, caches,
//!   VRAM budgeting, and deterministic shutdown.
//! - `stac` — Cloud/STAC search session, named profiles & `401`/`403` refresh,
//!   MGRS-tile timeline grouping, AOI state, and read-only UI DTOs.
//! - `storage` — `settings.json`, `session.json`, portable `.veldmap.json`
//!   project files, tagged layer schemas, and `DiskCacheWorker`.
//! - `terrain` — Dependency-free analytical terrain relief domain types
//!   (`ReliefMode`, `ReliefBlendMode`) and parameter clamping helpers.
//! - `ui` — Presentation-only `egui` views emitting typed actions (zero
//!   `veldmap-net`/`veldmap-raster`/`veldmap-storage` imports).
//! - `vectors` — Retained GeoJSON vector layers and background tessellation.
//! - `worker` — Lightweight single-thread background worker primitive.

#![forbid(unsafe_code)]

use std::path::Path;

mod analytics;
mod app;
mod band_math;
mod basemap;
mod colormap;
mod export;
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
mod ui;
mod vectors;
mod worker;

pub use app::{AppError, CliOutcome, StartupOptions, VeldmapApp, parse_cli_args};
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

/// Extract a human-readable display name from `path` (falling back to its full
/// display string when no valid UTF-8 filename component is present).
pub(crate) fn display_name_from_path(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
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
