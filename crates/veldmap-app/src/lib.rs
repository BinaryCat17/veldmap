//! Library surface of `veldmap-app` exposing [`VeldmapApp`], [`AppError`],
//! and [`clamp_to_primary_backends`] for the binary entry point, plus a
//! `test-support`-gated headless rendering/upload harness for GPU smoke tests
//! and `naga` shader validation.
//!
//! ## Internal Modules
//! - `analytics` — Off-UI-thread multi-polygon AOI zonal statistics (including
//!   pixelwise co-valid `dNBR` diff, Forestry 2-layer native-grid joins, and
//!   bounded live `CatalogMosaicSeriesPlan` multi-epoch series), Agronomy
//!   Leaderboard / Forestry Stand KPIs & `< 1 ms` choropleths, 1D pixel
//!   time-series, bounded-memory quantiles, and RFC 4180 CSV export.
//! - `app` — Top-level `eframe::App` shell (`VeldmapApp` with `App::logic`
//!   `CloseGuard`), input/tool state, non-blocking `rfd` dialogs, PNG export
//!   coordinator & printable template DTO assembly, split-screen swipe,
//!   `egui_wgpu::CallbackResources` bridge, and `v1` session/Site restoration.
//! - `band_math` — Dependency-free `BandMathMode` (`BandExpr` + `DiffSign` /
//!   RGB) contract and shared RGB gamma bounds.
//! - `basemap` — `TileStreamManager` managing Pass-1 bundled/live basemaps and
//!   multi-source Pass-2 transparent XYZ overlays with BYOK profiles.
//! - `colormap` — Linear-light scientific colormaps & categorical palettes.
//! - `export` — Off-UI-thread cartographic PNG compositor (quick viewport
//!   overlay & printable framed map templates via `skrifa` + bundled DejaVu
//!   Sans / Sans Mono) and streaming Float32 GeoTIFF export engine.
//! - `fonts` — Pure leaf building bundled DejaVu Sans / Sans Mono
//!   `egui::FontDefinitions` (primary and sole UI fonts; zero default fonts).
//! - `format` — Pure-Rust GIS display formatters (coordinates, MGRS, metric
//!   distances, GSD, areas, and 1–2–5 scale bar geometry).
//! - `gpu_tiles` — Bounded `GpuTileCache` and enqueue-bounded `PendingUploads`.
//! - `layers` — `OverlayManager`, `LayerStack`, unified `RemotePrefetcher`,
//!   reversible `LocalLens`, composition-only `AsyncSlotCache` / asset-only
//!   `SceneContent`, multi-asset `BandMath` (including `DemMosaic` operands),
//!   multi-temporal `Timeline`, live `DynamicSceneMosaic` (`CatalogTemporalMosaic`
//!   and `DemMosaic`), shared `eval/` seam, background I/O/decode/tile-write
//!   orchestration, and CPU cursor probing / Click-to-Inspect.
//! - `measure` — Interactive Karney WGS84 distance/area measurement session.
//! - `omnibar` — 5-Tier Local-First Omnibar orchestrator and opt-in Enter-only
//!   online Nominatim geocoder controller.
//! - `render` — Offscreen two-pass `wgpu` `GlobeRenderer` (Pass 1 body +
//!   segmented depth-less Pass 2 overlays, `BandExpr` VM & boolean-`R8Uint`
//!   `QaMaskSchema` scratch pool, `scratch_present.wgsl`, analytical `Relief`
//!   & Terrain Drape, skirt-free Pass-2 XYZ overlays, `BetweenLayers` +
//!   zero-VRAM `IntraLayerEpochs` swipe scissors, per-vertex `Unorm8x4` styled
//!   vectors, and procedural graticule).
//! - `scene` — `SceneState` mediator coordinating `SceneClock`, camera
//!   snapshots, caches, VRAM budgeting, two-layer `Offline Mode`, and
//!   deterministic shutdown.
//! - `stac` — Cloud/STAC search session, `SqliteCatalogCacheStore` bridge
//!   (`catalog.sqlite3`), named profiles & `401`/`403` refresh, MGRS-tile
//!   timeline grouping, AOI state, and read-only UI DTOs.
//! - `storage` — `0600` `settings.json`, `sites.json`, unified `v1` `WorkspaceSnapshot`
//!   (`session.json`, portable `.veldmap.json` projects, `SavedSite` & curated
//!   starter Sites), tagged layer schemas, and `DiskCacheWorker`.
//! - `terrain` — Dependency-free analytical terrain relief domain types
//!   (`ReliefMode`, `ReliefBlendMode`) and parameter clamping helpers.
//! - `ui` — Presentation-only `egui` views emitting typed actions (zero
//!   `veldmap-net`/`veldmap-raster`/`veldmap-storage` imports) and shared
//!   headless `egui::Context::run_ui` test harness.
//! - `vectors` — Multi-format vector overlay subsystem (`.geojson`/`.gpkg`/
//!   `.shp`), `FeatureTable` + `rstar` hit-testing, `< 1 ms` per-feature GPU
//!   restyling, de-collided projected labels, Cadastral Parcel Table views,
//!   and lightweight non-topological boundary authoring (`VectorEditSession`).
//! - `worker` — Lightweight single-thread background worker (`SingleThreadWorker`)
//!   and `JobController` primitive.

#![forbid(unsafe_code)]

use std::path::Path;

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
