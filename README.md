# VeldMap

Fast, purely native Rust desktop **Analytical Earth-Observation & Precision-Imagery Workstation** built on a **Precision Nadir 3D WGS84 Globe**.

## Current Status & Roadmap

VeldMap is built in vertical slices tracked in [plan.md](plan.md):

- **Implemented (Slices 1–5B-1b / v0.2, v0.5 & v1.0 Analytical EO + Terrain Workstation):**
  - *Globe & Basemaps:* Interactive 3D WGS84 globe (`2 m` altitude floor, geodetic-nadir camera with heading rotation and keyboard nav, bidirectional MGRS/DD/DMS Go-To & coordinate copy, bookmarks, Polar Stereographic caps, procedural graticule), plus offline NASA Blue Marble and async live HTTP basemaps (NASA GIBS, EOX Sentinel-2 Cloudless, Custom XYZ/TMS) backed by SQLite WAL LRU disk caching.
  - *Local & Cloud Rasters:* Local and HTTP Range Cloud-Optimized GeoTIFF/BigTIFF (`Planar-1/2`, `ZSTD`/`YCbCr`/`WebP`, RGB+NIR, `Palette`), local world-file/`.prj` PNG/JPEG overlays, decode-time user NoData/black-collar overrides, and pure-Rust CRS support (`proj4rs`/`proj4wkt`/EPSG presets/custom TM).
  - *Analytical Terrain Relief & Global COP-DEM GLO-30:* Single-file local/cloud DEM/DSM and 1-click zero-auth global **COP-DEM GLO-30** (`1°×1°` virtual mosaic with bounded LRU, `404` ocean caching, and crack-/double-multiply-free scratch compositing) GPU hillshade (Normal & linear-light Multiply drape), slope, and aspect with automatic vertical-unit normalization (`4099`/`4096`/`UNITTYPE`/STAC `unit`) and quantitative `Elevation`/`Slope (°)`/`Aspect` readouts.
  - *Scientific, Band Math, Timeline, Swipe & Analytics:* Display, Scientific (`R32Float` with live linear/`log10` dB stretch, histogram, colorbar, and native-`f64` readouts), and Categorical (`R8Uint`/`R16Uint`) tracks; multi-asset GPU Band Math + `SCL` cloud masking (`NDVI`/`NDWI`/`NBR`/`NDSI`/RGB with linked & per-channel stretch); multi-temporal `Timeline` scrubbing with dual-epoch GPU scalar diffing & RGB cross-fade; multi-layer Click-to-Inspect (raster stack + GeoJSON `properties`); off-UI-thread multi-polygon AOI zonal stats (value/elevation & metre-normalized slope, including multi-geocell DEM mosaics), 1D pixel & parcel time-series charts, RFC 4180 CSV export, and split-screen swipe.
  - *Cloud STAC & Vectors:* Zero-auth AWS Earth Search (Sentinel-2 L2A & COP-DEM GLO-30) and named custom-auth STAC profiles (`Bearer`, `ApiKey`, `SasQuery`, pagination up to 500 items, singleflight `401`/`403` refresh) with 1-click recipes, polygon/bbox AOI tools (GeoJSON/WKT export), retained GeoJSON vector overlays, and Karney WGS84 geodesic measurement.
  - *Workspaces & Export:* Non-blocking OS file dialogs, collapsible `Layers` | `Cloud / STAC` workbench and Analytics drawer, unified Settings modal, durable `session.json` & portable `.veldmap.json` workspaces, cartographic PNG export (DejaVu Unicode typography via `skrifa`), and streaming Float32 GeoTIFF export (Active AOI / Current Viewport / Full Extent clipping, guardrails, cross-CRS diff export, single-geocell DEM mosaic export, atomic writes + companion `.prj`).
- **Planned (v1.0 Release Gate):** Versioning (`1.0.0`), `CHANGELOG.md`, cross-OS release packaging & legal bundle, and quick-start help popover.
- **Planned (v1.1):** Cloud-native ESA EOPF Zarr streaming & authenticated CDSE S3/resumable downloads (`4B-1`), local Sentinel-2 `.SAFE` JPEG 2000 (`3C-1`), Sentinel-5P/3 NetCDF-4/HDF5 (`6`), and optional 1:1 native-pixel 2D orthographic inspector (`3B-2`).

## Workspace Layout

- `crates/veldmap-core` — Pure `#![forbid(unsafe_code)]` domain logic (`geo` geodesy/projections/pure-Rust CRS/Karney geodesic tools/GeoJSON & WKT export/tessellation/encapsulated `Frame` bindings, `tile` keys/LRU/quadtree/overlay culling & RTC warp meshes, `budget`, `sync::{CancelToken, Wakeup}`, `io::{ByteSource, BufferedByteReader}`; zero OS probing, UI, GPU, image, or network dependencies).
- `crates/veldmap-raster` — Memory-bounded pure-`ByteSource` `SinglePassIfdReader` + direct raw-chunk GeoTIFF/BigTIFF/COG (`Planar-1/2`, `ZSTD`/`YCbCr`/`WebP`, RGB+NIR, `Palette`), PNG, and JPEG decoding with world-file/`.prj` sidecar loaders (`RasterSource`, `TiffSource`, `PngSource`, `JpegSource`, `SharedChunkCache`, versioned `TileScheduler`, typed Display/Scientific/Categorical pyramid/resampling/radiometry pipeline, base-IFD chunk/tile region reader & remote COG byte-range planning), lossless `Qoi`, byte-shuffled `Lz4Raw`, and `encode_png_rgba8` codec helpers, bounded CPU `DecodePool` / `TwoLaneDecodePool`, CPU linear-light & NaN-skipping mipmap generation, and virtual offline equirectangular basemap tiling.
- `crates/veldmap-storage` — Injectable `StoragePaths`, cross-OS host-RAM budget detection (`detect_memory_budget`), durable atomic file & JSON persistence (`write_atomic_durable`, `write_file_atomic_durable`, `write_json_durable`, `read_json_limited`, `read_json_or_default_with_backup`, `write_json_durable_private`), positioned `LocalFileSource`, bounded sampled BLAKE3 `LocalFingerprintCache`, and codec-free crash-safe vertically partitioned SQLite WAL LRU tile disk cache (`rusqlite` `prepare_cached`).
- `crates/veldmap-net` — Shared async `NetContext` (`tokio` + `reqwest`/`rustls` + `ring`), live HTTP tile streaming (`LiveTilePipeline`), HTTP Range COG random-access `ByteSource` (`HttpRangeSource` with 64 KiB LRU `RangeBlockPool`, `PrefetchBudget`, refcounted singleflight, and strong-ETag validation), zero-auth & custom-auth STAC API client (`StacClient`), per-host concurrency/cooldown limiting, pluggable `TileDecodeExecutor`/`TileBlobStore` seams, and NASA GIBS / EOX / Custom XYZ/TMS specs.
- `crates/veldmap-app` — Native `eframe`/`egui` + `wgpu` desktop application (`[lib]` + `[[bin]]` `veldmap` so rendering and shader tests run headlessly), including depth-less post-body display/scientific/categorical/analytical terrain relief (`overlay_relief.wgsl`) & global `DemMosaic` scratch-composited rasters, multi-asset screen-space GPU Band Math + `SCL` masking, multi-temporal `Timeline` dual-epoch GPU scalar diff & RGB cross-fade, split-screen swipe scissors, cartographic PNG export (DejaVu `skrifa` typography) & streaming Float32 GeoTIFF export (`export/`), and HiDPI ribbon/hatch vector overlay draping, `LayerStack` / `OverlayManager` / `layers::{dem_mosaic,eval,cursor}`, off-UI-thread `analytics/` (zonal value/elevation & slope stats, 1D time-series & CSV export) + `ui/analytics/` charts, `StacSession` / Cloud workbench, CRS picker & measurement tools, non-blocking OS file dialogs, unified user settings, session & `.veldmap.json` project persistence (`storage/{settings/,session.rs,project.rs,layers/}`), and runtime storage/decode/network wiring.
- `assets/` — Public-domain bundled assets and provenance notes ([assets/README.md](assets/README.md)).
- `docs/` — Build guide, design decisions, glossary, and current limitations ([docs/README.md](docs/README.md)).
- `plan.md` — Executable vertical-slice roadmap and exit-criteria tracker ([plan.md](plan.md)).

## Quick Start

Requires Rust `1.95` or newer (pinned via `rust-toolchain.toml`) and a Vulkan, DX12, or Metal GPU driver. See [docs/building.md](docs/building.md) for platform prerequisites, verification commands, and environment overrides (`WGPU_BACKEND`, `WGPU_POWER_PREF`, `RUST_LOG`).

```bash
cargo run -p veldmap-app
cargo test --workspace
```

## Contributing & Security

- Contribution workflow and code hygiene rules: [CONTRIBUTING.md](CONTRIBUTING.md)
- Vulnerability reporting and security posture: [SECURITY.md](SECURITY.md)
- License and third-party attributions: [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
