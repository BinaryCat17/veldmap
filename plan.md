# VeldMap Development Plan

## Goal

Build VeldMap as a fast, purely native Rust desktop **Analytical Earth-Observation & Precision-Imagery Workstation** on a **Precision Nadir 3D WGS84 Globe**—accessible across domains (Agronomy, Forestry, Cadastral & Land Management, and EO Research) without sacrificing scientific rigor:
- **v0.2–v0.5 (Completed Foundation):** Interactive WGS84 planetary viewing (bundled + live basemaps and local GeoTIFF/BigTIFF/COG/PNG/JPEG overlays down to centimetre-scale orthophotos), zero-auth & custom-header STAC/COG HTTP Range streaming, GPU scientific/categorical tracks (`R32Float`/`R8Uint`/`R16Uint`) with interactive band math (`NDVI`/`NDWI`/`NBR`/`NDSI`/false-color + `SCL` cloud masking), split-screen swipe & cloud workspace sessions, multi-temporal timeline diffing, 1D pixel & multi-polygon AOI zonal statistics/time-series inspection, analytical UX & Float32 GeoTIFF export, and analytical terrain relief (single-file local DEM/DSM + COP-DEM GLO-30 virtual mosaic).
- **v0.8 (Schema-Defining Engine Unification & Live Streaming):** Immediate EOX `CC BY-NC-SA 4.0` attribution fix & two-layer `Offline Mode`, unified `ObjectStore`/`PrefetchPlan`/`RemotePrefetcher` transport, `BandKey::Named` & multi-file `DatasetContainer`, `CatalogProvider` + SQLite `CatalogCacheStore` + real-time `DynamicSceneMosaic` (commercial-safe multi-scale cascade & cloud-free fragment-`discard` compositing) + global `SceneClock`, bounded `BandExpr` (`<= 4` single / `<= 3` diffable bands) + `QaMaskSchema` + `SensorProfile`/`DomainPack` structs, Pass-2 transparent XYZ overlays, and pure-Rust GeoPackage (`.gpkg`) + `rstar` spatial index + per-feature vector styling & projected labels.
- **v0.9 (Seamless Multi-Domain Product Shell & Unified Schema `v3`):** First-class `Site / Entry View`, Lenses & Sources sidebar, Viewport-Docked Global Timeline Ribbon, 5-tier Local-First Omnibar with bundled offline gazetteer + opt-in Enter-only online geocoder, declarative Domain Packs (`Explore`, `Agronomy`, `Forestry`, `Cadastral`) + 1-click `Guided <-> Pro / EO Mode`, lightweight non-topological boundary authoring (QGIS `.gpkg` companion), printable map export templates, and unified `v3` persistence schema (retaining `v1`/`v2` read-compatibility).
- **v1.0 (Release Readiness):** Freeze the unified `v3` `session.json` / `.veldmap.json` schema contract, bump `0.5.0` → `1.0.0`, publish `CHANGELOG.md` and legal notices, and ship cross-OS installers.
- **v1.0.x (Additive Vector & Overlay Extensions):** Pure-Rust `.shp` & `.fgb` readers, OGC WMS/WMTS `GetCapabilities` Pass-2 overlays, and chunked tiled tessellation for 100k+ parcel datasets.
- **v1.1 (Cloud-Native EOPF Zarr, Authenticated CDSE & Archive Codecs):** Cloud-native ESA EOPF Zarr streaming & authenticated Copernicus Data Space (CDSE) S3/resumable downloads, local Sentinel-2 `.SAFE` JPEG 2000, Sentinel-5P/3 NetCDF-4/HDF5 + `NaN`-safe indexed ECEF `TieGrid`, and an optional 1:1 native-pixel 2D orthographic inspector.

A simplified browser/mobile companion is intentionally deferred to a separate project later (enabled by keeping `veldmap-core` permanently UI/GPU/network/C-free).

> **Document lifecycle:** `plan.md` is the vertical-slice roadmap and exit-criteria tracker (update `Next Step` as each slice closes). Upcoming slices (`v0.8`–`v1.1`) are **working design hypotheses**—revise them freely as real code and benchmarks prove better designs. Settled "why not X" decisions and hard cross-slice invariants live in [docs/decisions.md](docs/decisions.md) once implemented; module details live in Rust `//!` docstrings (`cargo doc --document-private-items`).

---

## Working Cross-Slice Principles

Implemented decisions and hard cross-slice invariants are maintained in [docs/decisions.md](docs/decisions.md) (§1–§19). Working principles for upcoming slices:

1. **Natural workspace crate boundaries (CI-enforced):**
   - Keep `veldmap-core` a permanently pure, C-free leaf (`geo`, `tile` keys/LRU, std-only `sync`/`io` traits/`MemoryBudget`, `clock`/`expr`/`domain`/pure-Rust `rstar` vector table, `#![forbid(unsafe_code)]`, zero OS probing or `tokio`/`reqwest`/`image`/`tiff`/`rusqlite`/`zstd`/`egui`/`wgpu`/`rfd`/`directories`; binary decompression & bundled gazetteer assets stay in `veldmap-storage`; `serde_json` stays confined to `veldmap-core` GeoJSON interop / `veldmap-net` / `veldmap-storage` and out of `veldmap-app`).
   - Keep zero horizontal dependencies among middle crates (`veldmap-raster`, `veldmap-storage`, `veldmap-net`—define `CatalogProvider`/`CatalogCacheStore` ports in `veldmap-net` implemented by `veldmap-storage`, mirroring `TileBlobStore`), keep `tiff` strictly optional/test-support-only in `veldmap-raster` (absent from default production builds), keep `veldmap-app::ui` presentation-only (zero `veldmap-net`/`veldmap-raster`/`veldmap-storage`/runtime-worker/OS-IO imports), keep `veldmap-app::render` decoupled from `layers`/`stac`/`basemap`/`egui`, and keep `veldmap-app::layers` acyclic with `veldmap-app::stac` (zero `layers -> stac` back-edges; `DynamicSceneMosaic` consumes `veldmap-net::CatalogProvider` directly).
   - Keep `veldmap-app` unified (avoid speculative crate splits while internal module boundaries and headless `test-support` GPU tests remain clean).
2. **Deadlock-free memory & deduplication invariants:**
   - Bound CPU caches with startup host-RAM-scaled fixed per-cache caps (avoiding lock-reentrant cross-cache shrinking).
   - Track dynamic viewport/scratch GPU VRAM in `veldmap-app` via typed `ScratchDemand` against `GpuTileCache`'s effective budget with a hard `64 MiB` minimum floor (keeping `veldmap-core::MemoryBudget` pure/static), and scale GPU tile VRAM appetite proportionally for multi-band EO working sets.
   - Bound decode working memory and queued upload bytes so small tiled reads never stall behind full-image decodes and large passes never starve; deduplicate concurrent chunk/block fetches with panic/cancel-safe singleflight.
3. **Codec safety & durability invariants:**
   - Decoders enforce explicit dimension/memory/IFD/filter limits, panic isolation, and thread-safety audits before multi-threaded decode.
   - Inject `StoragePaths`; use durable fsync'd atomic writes (closing handles before rename on Windows) for user/session/project state and crash-safe vertically partitioned (`tile_meta`/`tile_blobs`) SQLite WAL persistence for ephemeral tile caches.
   - Add traits only where there is a real second implementation (`ByteSource`, `Signer`, raster decoders, tile providers).
   - Keep default builds free of external C system-library setup requirements (self-contained `cc`-compiled crates like bundled SQLite, `ring`, or `zstd-sys` are acceptable when justified; external `libgdal`/`libproj`/`libhdf5` and CMake-required codecs like `blosc-src` are avoided in default builds). Note: `deny.toml`'s `all-features = true` activates all features of *workspace* crates (not unrequested optional features of third-party crates imported with `default-features = false`), so any optional workspace feature (e.g., an optional C fallback) is still checked by `cargo-deny`.
4. **Legacy reference retired (pre-retirement commit `9cd029f`):** The legacy `old/` reference tree was retired in commit `0f5ff4d` at the close of Slice 3A-1b; remaining v1.1 (`4B-1`, `3C-1`, `6`) porting hazard checklists live at the bottom of this document. Pre-deletion state remains in git history at commit `9cd029f` (`0f5ff4d~1`, immediately before `0f5ff4d`; consult `git show 9cd029f:old/...` on demand). Design native modules cleanly rather than porting WASI-era decomposition verbatim.
5. **Code & test hygiene (every slice):** English only across the entire repository (CI-enforced). Follow the 3-tier Rust test placement policy:
   - **Inline `#[cfg(test)] mod tests`:** Short single-module white-box unit checks (`<= ~100 LOC`).
   - **Sibling `#[cfg(test)] #[path = "*_tests.rs"]`:** Larger single-module unit suites (`> ~100 LOC`) or unit suites needing private access/fixtures without widening `pub`.
   - **Grouped `tests/integration/main.rs`:** Cross-module, public-API contract, synthetic-file, mock-HTTP, `naga` shader codegen, and headless GPU smoke tests (never widen `pub` or `test-support` solely to relocate a white-box unit test).
   - Verified on Rust 2024 against the full CI gate suite in [docs/building.md](docs/building.md) (`cargo fmt`, production & all-target `clippy -D warnings`, workspace & isolated headless crate tests, `cargo doc --document-private-items -D warnings`, workspace DAG & internal `veldmap-app` isolation checks, `cargo-deny`, `naga` SPV/HLSL/MSL codegen, headless offscreen `wgpu` smoke tests, and offline `lychee` link checks).

---

## Completed Foundation `[x]`

*(Settled rationale and cross-slice invariants live in [docs/decisions.md](docs/decisions.md) §1–§18.)*

| Milestone / Slice | Scope Delivered | Decisions |
|---|---|---|
| **Phase 0 & 0.5** `[x]` | Native Rust 2024 workspace (`eframe 0.37` / `wgpu 30` / Rust `1.95`), workspace lints, `cargo-deny`, English-only & offline `lychee` CI | §1–§2 |
| **v0.2 — Slice 1** `[x]` | `veldmap-core::geo` (WGS84 geodesy, Krueger projections/Helmert datums, MGRS/DD/DMS parsing, `f64` Reverse-Z `Camera` with `MIN_HEIGHT_M = 2.0` m, oblate `CullFrustum`), offscreen `wgpu` renderer (`Rgba8UnormSrgb` + `Depth32Float`), baseline HUD, 3-OS CI + `naga` + GPU smoke | §3–§4 |
| **v0.2 — Slice 2A** `[x]` | `f64` ECEF metres + Fukushima 3D inverse + geodetic nadir aim, decoupled geometry/texture quadtree + Polar Stereographic caps, per-tile CPU `f64` RTC + procedural graticule, `TileKey` (`gutter: u8`), `TileCache`/`GpuTileCache`/`PendingUploads`, bundled NASA Blue Marble | §5 |
| **v0.2 — Slice 2B** `[x]` | `veldmap-storage` (durable private atomic JSON, vertically partitioned `tile_meta`/`tile_blobs` SQLite WAL LRU cache), `veldmap-net` (`tokio` + `reqwest`/`rustls` + `ring`, NASA GIBS / EOX / Custom XYZ/TMS), `TwoLaneDecodePool`, `SceneState`/`SnapshotKey`, host-RAM-scaled `MemoryBudget` | §6 |
| **v0.2 — Slice 3A-1** `[x]` | Safe positioned `ByteSource` (zero `memmap2`), sampled BLAKE3 `SourceFingerprint`, cross-OS `detect_memory_budget`, memory-bounded `TiffSource`, `DecodeBudgetTracker`, `SharedChunkCache`, `TileScheduler`, `layers/` + `CursorProber`, depth-less Pass 2 warp-mesh draping (`< 2 mm` accuracy benchmarks), QOI tile cache, `old/` retirement (`0f5ff4d`) | §7–§8 |
| **v0.2 — Slice 3A-2** `[x]` | Pure-Rust `proj4rs`/`proj4wkt`/`crs-definitions` + `HelmertConvention`, TIFF `YCbCr`/`WebP`, `PngSource`/`JpegSource` + world-file/`.prj` sidecars, Karney geodesic measurement, pole-safe Pass-2 vectors, non-blocking `rfd` dialogs, heading rotation & keyboard nav, `dejavu` fallback fonts, `session.json` persistence | §9 |
| **v0.5 — Slice 3B** `[x]` | `StreamKey`-keyed uploads & multi-band VRAM appetite budgeting (`128–4096 MiB`), hoisted `TileBindGroupCache`, Display/Scientific (`R32Float` NaN-skipping mips, 8-tap nodata-trilinear WGSL, linear/`log10` dB stretch, histogram, colorbar, native-`f64` local cursor readout)/Categorical (`R8Uint`/`R16Uint`) tracks, lock-free direct raw-chunk GeoTIFF decoding (`Planar-1/2`, RGB+NIR, `Palette`, `ZSTD`/`YCbCr`/`WebP`), byte-shuffled `Lz4Raw` disk cache | §10 |
| **v0.5 — Slice 4A** `[x]` | Shared `NetContext` (split identity/gzip clients, split timeouts, host-scoped cooldowns, 64 KiB `RangeBlockPool` & `PrefetchBudget`), `HttpRangeSource` (1-RTT `0..256 KiB` head probe, strong-ETag `If-Match`, refcounted singleflight, pinned coalesced prefetch), pure-`ByteSource` `SinglePassIfdReader` (`tiff` dev-only), isolated `veldmap-remote-io` + offloaded `veldmap-tile-write`, AWS Earth Search Sentinel-2 L2A & COP-DEM GLO-30 + custom-auth STAC + sample scenes, retained vector AOIs + GeoJSON/WKT export, HiDPI ribbon/hatch globe footprints, 3-tab Settings modal, collapsible `Layers` \| `Cloud / STAC` workbench | §11 |
| **v0.5 — Slice 5A-1** `[x]` | Tagged `LayerKind::{SingleRaster, BandMath}` + `RasterAsset`, presentation-only `ui/` over STAC view DTOs, lazy shared quiet-`NaN`-filled `R32Float` + `R8Uint` `SCL` scratch pool (`ScratchDemand`) with co-grid MRT & clamped scissor bounds, floored dynamic target VRAM accounting (`64 MiB` floor), per-band GDAL/STAC 1.0 & 1.1 `(scale, offset, nodata, unit)` propagation, 1-click STAC Scene Recipes + local Band Math builder, `RdYlGn`/`BrBG` colormaps, zoom-invariant `BandMath` CPU cursor readouts | §12 |
| **v0.5 — Slice 5A-2** `[x]` | Split-screen swipe curtain (`SwipeRenderState` outside `DrawSnapshot`, physical `split_x` in `LastRenderKey`, pre-scratch `BandMath` scissor intersection, swipe-aware cursor readout), tagged v2 `session.json` & portable `.veldmap.json` project files (relative paths, sanitized URLs, same-origin imported-project credential boundary, offline-resilient slot-preserving `SessionRestoreTracker`), pure-Rust WGS84 → MGRS formatter & DD/DMS/MGRS copy, single-line fixed-height status bar, vector `"Outline only"`, Measure-to-STAC-AOI, rolling 90d UTC STAC defaults, `NBR`/`NDSI` 1-click STAC recipes, clean-frame `COPY_SRC` non-blocking cartographic PNG export via `veldmap-raster`, workspace bumped to `0.5.0` | §13 |
| **v1.0 — Pre-5B & Slice 5B-2a** `[x]` | Pre-5B capability refactor (`LayerSummaryKind`, nested `OverlayEdit`, tagged `RemoteLayerKind`, `OverlayLayer::contribute_appetite`, `compute_patch_sets_scissor_rect`, split `storage/layers.rs`), STAC `sortby` & bounded `GET`/`POST`+`merge` `links[rel="next"]` pagination (500 cap), named Custom STAC profiles + `30d`/`90d`/`1y` presets + collection override, origin-fenced singleflight `401`/`403` `stac_item_href` restore refresh, `LayerKind::Timeline` (STAC MGRS-tile L2A grouping, local dated-folder `ISO -> TIFF Tag 306 -> lexicographic` scan, bounded LRU open epochs, cloud filter, adjacent-date prefetch-wanted protection, zero-purge scrub, dual-epoch CPU cursor readout & tagged persistence), and unified offscreen dual-epoch GPU scalar diff (`band_math_reduce.wgsl`, `N = 1..=3` shader capacity, `N = 1..=2` active scalar formulas) + 0%-bleed-through RGB cross-fade (`rgba_targets: 0..=2` on `@group(3)`) within `downlevel_defaults()` | §14 |
| **v1.0 — Slice 5B-2b** `[x]` | Shared CPU evaluation seam (`layers::eval` powering both `CursorProber` & analytics), `RasterSource` chunk/tile region reader (`ChunkCachePolicy::{ReadOnly, ReadWrite}`, native-`f64` bypass for `U32`/`I32`/`F64`, `chunk_working_bytes` budgeting), `<= cap / 2` single-pin remote COG chunk batching + structured `IoError::HttpStatus` 1-retry mid-scan `401`/`403` refresh, workspace-epoch off-UI `Timeline` epoch streaming without GPU LRU thrash, RFC 7946 `Feature.id` + combined multi-polygon STAC AOI + `"Draw Polygon AOI"` / `"Use as Zonal AOI"`, canonical `bands[0]` pixel-center scanline rasterizer (holes + direct same-CRS pixel-to-pixel affines), bounded weighted West-Welford + deterministic A-Res reservoir quantiles (`MAX_AOI_PIXELS_PER_EPOCH` guardrail), presentation-only `egui::Painter` 1D time-series & box-and-whisker charts with linked globe highlight, progress/cancel/partial-failure resilience, and RFC 4180 CRLF CSV export | §15 |
| **v1.0 — Slice 5B-2c** `[x]` | Per-channel R/G/B stretch toggle shared across `BandMath` & `Timeline` cards, decode-time per-layer user `NodataOverride` (`Source`/`Value`/`Disabled` + deterministic `TileStreamSpec::decode_rev`, Categorical shader-nodata alignment, `TileScheduler::cancel_stream_rev`, `PendingUploads::clear_stream_spec`, commit-only UI & forward-compatible persistence), multi-layer Click-to-Inspect popover (covering raster stack with `veldmap-remote-io` single-chunk native-`f64` probing + `veldmap-core` formatted GeoJSON `properties` while keeping hover cache-only), DejaVu `skrifa` anti-aliased Unicode PNG export typography, CRS provenance (`ExportCrs`/`FrameExportGeoref` with MSK-61 `> u16::MAX` user-defined TM + `.prj` WKT & explicit `DenseTieGrid` handling), self-contained native striped Float32 GeoTIFF writer (`veldmap-raster::Float32GeoTiffWriter`, `Deflate`+`Predictor=3` default, `Zstd`/`None`, checked Classic TIFF `u32` bounds, `tiff` dev-only) + `veldmap-storage::write_file_atomic_durable`, hoisted `layers::eval/{batch.rs,polygon_mask.rs}` (CI-enforced zero `export -> analytics` coupling), and off-UI streaming Float32 GeoTIFF export engine/modal (`ActiveAoi`/`CurrentViewport`/`FullExtent` defaults & guardrails, Epoch B canonical cross-CRS diff export, Phase 3 shutdown join before `NetContext::shutdown()`) | §16 |
| **v1.0 — Slice 5B-1a** `[x]` | Structured `EmittedTile`, `gutter = 1` 1-mip (`514×514`) `R32Float` tile pipeline (non-flush chunk span, `Cascade` 1-row overlap, `floor`-overview `NaN` halo guards, stream-wide `gutter = 0` fallback, exact 1-mip VRAM sizing), GeoTIFF vertical GeoKeys (`4096`–`4099`) & datum/unit labels, `veldmap-core` 56 B contravariant ECEF tangent warp meshes (polar- & cm-DSM-safe), analytical GPU `overlay_relief.wgsl` (`Hillshade` Normal / linear-light Multiply drape, `Slope`, `Aspect` within `<= 4` bind groups), 3×3 CPU cursor & Click-to-Inspect `Elevation`/`Slope`/`Aspect` readouts honoring `NodataOverride`, reusable `ReliefEdit` UI controls, and sanitized forward-compatible relief persistence | §17 |
| **v1.0 — Slice 5B-1b** `[x]` | Releasable `HttpRangeSource` initial head pin (complete `64 KiB` + exact-EOF block migration into `RangeBlockPool` before clearing, invoked post-IFD-open across all remote COGs), automatic vertical-unit normalization to metres (`4099`/`4096`/`GDAL_METADATA UNITTYPE`/STAC `unit` -> `1.0`) shared across GPU relief, CPU inspect, and zonal slope, crack-/double-multiply-free `Rgba8UnormSrgb` relief scratch compositing (`+4 B/px`, `blend: None` overwrite + single fullscreen Multiply/Alpha composite with pre-scratch swipe scissor within `<= 4` bind groups), 1-click zero-auth global COP-DEM GLO-30 `DemMosaicLayer` (`1°×1°` deterministic geocell resolution, bounded `16`-geocell LRU, bounded `1,024`-entry `404` ocean negative cache, coarse-zoom cutoff, `1` logical pyramid appetite, `pin_root = false`, historical `SourceId` purge, tagged `dem_mosaic` persistence, excluded from Band Math builder), multi-geocell hover/Click-to-Inspect, half-open 1-ULP-safe multi-geocell AOI zonal elevation & slope (`°`) stats, and single-geocell Float32 GeoTIFF export (explicitly rejecting multi-geocell stitching) | §18 |

---

## Upcoming Vertical Slices (`v0.8` → `v1.1`)

> **Execution order:** Slices are grouped into shippable milestones (`v0.8` → `v0.9` → `v1.0` → `v1.0.x` → `v1.1`). Because `Cargo.toml` is still `0.5.0` and the `v1.0` persistence schema is not yet frozen, schema-defining engine seams (`v0.8`) and the seamless multi-domain UX shell (`v0.9`) land *before* locking the `v1.0` schema contract and implementing `v1.1` mission codecs (`4B-1`, `3C-1`, `6`, `3B-2`). Strictly additive readers/protocols live in `v1.0.x` to keep `v0.8` lean.

---

### Milestone v0.8 — Schema-Defining Engine Unification & Live Streaming

#### Slice 6A-1 — EOX License Fix, Two-Layer `Offline Mode`, Unified `ObjectStore`/`PrefetchPlan` & `DatasetContainer` `[x]`
- [x] **Immediate EOX attribution & license fix (4 files):** Reclassify `s2cloudless-2023_3857` from `CC BY 4.0` to **`CC BY-NC-SA 4.0 (Non-Commercial)`** with verbatim EOX attribution in `crates/veldmap-net/src/basemap.rs`, `crates/veldmap-net/src/basemap_tests.rs`, `crates/veldmap-app/src/storage/settings/basemap.rs`, and `crates/veldmap-app/src/ui/hud/mod.rs` (keeping EOX presets strictly opt-in; note `s2cloudless_3857` 2016 and `s2cloudless-2017_3857` 2017 are `CC BY 4.0`, though `tiles.maps.eox.at` carries no commercial SLA).
- [x] **Two-layer `Offline Mode`:**
  - Startup air-gap lock (`--offline` CLI flag / `VELDMAP_OFFLINE=1` parsed in `main.rs` before `SceneState::new(..., offline_mode)`): when locked, `NetContext::new` is never constructed (zero Tokio network runtime, zero sockets, zero DNS).
  - Runtime UI toggle (`settings.offline_mode`): starting offline defers `NetContext` creation until switched online (`attach_net(Arc<NetContext>)` on `BasemapManager`/`OverlayManager`/`StacSession`); switching Online → Offline flips an `AtomicBool` network gate inside `NetContext` and cancels in-flight HTTP jobs while continuing to serve warm SQLite caches.
- [x] **Unified transport & prefetch seam (`veldmap-core` / `veldmap-raster` / `veldmap-net` / `veldmap-storage` / `veldmap-app`):**
  - Add narrow sync `ObjectStore` trait in `veldmap-core::io`, implemented by `HttpObjectStore` (`veldmap-net`) and `LocalObjectStore` (`veldmap-storage`).
  - Replace raw `Vec<ByteRange>` in `RasterSource::plan_*` and `RegionChunkPlan` with opaque `PrefetchPlan { None, ByteRanges(Vec<ByteRange>), ObjectKeys(Vec<String>) }`.
  - Replace direct `HttpRangeSource` / `PrefetchPin` coupling across all **13 production files in 8 `layers/` subsystems** (`asset.rs`, `opener.rs`, `layer/mod.rs`, `cursor/{inspect,sample}.rs`, `eval/{mod,batch}.rs`, `jobs/{mod,band_stats,pointwise}.rs`, `remote_opener/{mod,single,dem_mosaic}.rs`) with a unified `RemotePrefetcher` + opaque `RemotePin` guard.
- [x] **`BandKey::Named` & multi-file `DatasetContainer`:**
  - Add `BandKey::Named(u64)` (FNV-1a hash) encoded as `(band_kind = 2, hash as i64)` in `veldmap-storage::tile_cache::key` (persisting the raw variable `String`, not the hash, in session/project JSON).
  - Add `FormatRegistry` + multi-file `DatasetContainer` in `veldmap-raster` yielding semantic `BandMeta { key, name, common_name, wavelength_nm, qa_schema }`.
- [x] **Tests & docs:** Unit/integration tests for `--offline` zero-`NetContext` startup, runtime `Offline Mode` cache-preserving toggle, `PrefetchPlan`/`RemotePrefetcher` parity across pointwise/stats/eval/inspect, `BandKey::Named` SQLite round-trip, and EOX attribution; update `docs/decisions.md`.
- **Exit criteria:**
  - *Automated CI:* Full 3-OS CI passes with zero `HttpRangeSource` leakage outside `RemotePrefetcher` and offline air-gap tests green.
  - *Manual QA:* `--offline` launches with zero network connections; runtime toggle cancels in-flight fetches while rendering cached tiles seamlessly.

#### Slice 6A-2 — `CatalogProvider`, SQLite `CatalogCacheStore`, `DynamicSceneMosaic` & Global `SceneClock` `[ ]`
- [ ] **Catalog abstraction & SQLite spatial-temporal cache (`veldmap-net` / `veldmap-storage`):**
  - Define `CatalogProvider` and `CatalogCacheStore` port traits in `veldmap-net` (implemented by SQLite in `veldmap-storage`, zero horizontal crate deps).
  - Cache catalog pages by **grid cell (`1°×1°` or MGRS tile) × calendar month** (`14–30 d` TTL for months `> 14 d` old; `30 min` TTL for the active 14-day window).
  - Implement Earth Search v1 two-tier discovery: Tier-1 timeline ticks via `POST /v1/search` with `fields.exclude: ["assets","geometry","links","stac_extensions"]` (`~355 B`/item); Tier-2 active-scene hydration via 1 batched `POST /v1/search` with `ids: [...]` + `fields.exclude: ["geometry","links","stac_extensions"]` (avoiding uncached CloudFront item `GET`s), `400 ms` pan/zoom debounce, and `1–2` STAC discovery permits (preserving `NetContext`'s `6` per-host COG permits).
- [ ] **`DynamicSceneMosaic` & commercial-safe multi-scale cascade (`layers/` / `render/`):**
  - Generalize `DemMosaicLayer` into `DynamicSceneMosaic` inside `layers/` with `StaticGridResolver` (COP-DEM) and `CatalogTemporalResolver` (consuming `veldmap_net::CatalogProvider` directly—zero `layers -> stac` back-edges), solving single-MGRS tile seams.
  - Commercial-safe resolution cascade with **dual GSD + visible-MGRS-count cutoffs**: Public Domain `NASA GIBS Blue Marble` (`z = 0..8`) over zero-flash `BundledBlueMarble` (`z = 0..3`) → optional Public Domain `NASA GIBS VIIRS/MODIS` (`z = 9`, synced to `SceneClock`) → AWS S2 L2A `visual` (`TCI.tif`, 1 COG/scene) at `<= 200 m/px` & `<= 9` MGRS tiles → physical multi-band S2 + `SCL` at `<= 120–150 m/px` & `<= 6` MGRS tiles (cloud/coverage-gap scene selection + band-scaled VRAM appetite).
  - Cloud-free multi-scene GPU compositing within `downlevel_defaults()` (`<= 4` `R32Float`, `<= 4` bind groups, `<= 25 B/px`): back-to-front fragment **`discard`** on masked/`NaN` pixels (never `return qnan` overwrite) into `rgba_scratch[0]` + single passthrough; for dual-epoch mosaic diffs (`N <= 3`), accumulate Epoch A back-to-front into `float_views[N]` with `discard`, then evaluate `Epoch B_scene - float_views[N]` per Epoch B scene back-to-front into `rgba_scratch[0]` with `discard`.
- [ ] **Global `SceneClock`:** Lift active timestamp, date window, and pinned `Epoch A <-> Epoch B` comparison state into `SceneState`, synchronizing `DynamicSceneMosaic`s, dated basemaps (`NASA GIBS {time}`), and local dated folders.
- [ ] **Tests & docs:** Mock STAC two-tier batch hydration & SQLite cache TTL tests, multi-MGRS mosaic seam tests, `naga` + headless `wgpu` fragment-`discard` cloud-free compositing & 3-band dual-epoch mosaic diff tests; update `docs/decisions.md`.
- **Exit criteria:**
  - *Automated CI:* Two-tier catalog cache, dual-cutoff planner, `naga` codegen, and headless GPU fragment-`discard` mosaic tests pass.
  - *Manual QA:* Panning across MGRS boundaries and scrubbing `SceneClock` streams cloud-masked 10 m Sentinel-2 seamlessly with zero STAC traffic at orbital zoom.

#### Slice 6A-3 — Bounded `BandExpr`, `QaMaskSchema`, `SensorProfile` & `DomainPack` Engine `[ ]`
- [ ] **Bounded stack-machine `BandExpr` (`veldmap-core` / `render/` / `layers::eval`):**
  - Replace closed `BandMathFormula`/`BandMathPreset` enums with a pure AST in `veldmap-core::expr`, strictly bounded to **`<= 4` inputs single-epoch** and **`<= 3` inputs dual-epoch diffable** (honoring `ScratchTargetPool` and `downlevel_defaults()`).
  - Compile to a fixed-size WGSL uniform instruction buffer + identical native-`f64` CPU evaluator in `layers::eval`, unlocking `EVI` (3), `SAVI`/`MSAVI` (2), `NDRE` (2), `NDMI` (2), `NBR`/`dNBR` (2), `SAR VV/VH` (2), `CHM = DSM - DEM` (2), and custom user formulas.
- [ ] **Data-driven `QaMaskSchema` & `SensorProfile` / `DomainPack` registries:**
  - Generalize hardcoded Sentinel-2 `SCL` masking to `QaMaskSchema` (`ClassIndexMask` for ESA `SCL` + `BitfieldMask` for Landsat `QA_PIXEL` & MODIS QA) on existing `R8Uint`/`R16Uint` categorical scratch targets.
  - Define `SensorProfile`, `ProductRecipe`, and `DomainPack` structs in `veldmap-core`, loaded from embedded defaults or user JSON via `veldmap-storage` (zero `serde_json` in `veldmap-app`).
- [ ] **Tests & docs:** `BandExpr` GPU/CPU `f64` parity tests (`EVI`, `SAVI`, `NDRE`, `NDMI`, `dNBR`), `BitfieldMask` & `ClassIndexMask` tests, and `SensorProfile`/`DomainPack` loader tests; update `docs/decisions.md`.
- **Exit criteria:**
  - *Automated CI:* `BandExpr` WGSL/CPU parity, `QaMaskSchema`, and `naga` SPV/HLSL/MSL checks pass.
  - *Manual QA:* Switching Agronomy/Forestry lenses (`NDVI`, `NDRE`, `NDMI`, `EVI`, `NBR`) re-renders live scenes using warm shared band streams.

#### Slice 6A-4 — Pass-2 Transparent XYZ Overlays, GeoPackage (`.gpkg`) & Scalable Styled Vectors `[ ]`
- [ ] **Pass-2 transparent planetary XYZ overlays (`veldmap-net` / `basemap/` / `render/`):**
  - Generalize `BasemapManager` into a multi-source `TileStreamManager` supporting 1 Pass-1 opaque basemap + multiple stacked Pass-2 transparent XYZ tile overlays (cadastral boundaries, street/label feeds) rendered above analytical rasters in `GlobeRenderer`.
- [ ] **Pure-Rust GeoPackage (`.gpkg`) & `rstar` vector engine (`veldmap-core` / `veldmap-storage` / `veldmap-app`):**
  - Implement pure-Rust `.gpkg` read/write in `veldmap-storage` over existing bundled `rusqlite 0.43.0` + pure-Rust WKB in `veldmap-core`.
  - Add pure-Rust `rstar` (`0.14.0`, `MIT OR Apache-2.0`, `default-features = false`) spatial index + columnar `FeatureTable` in `veldmap-core` for instant hit-testing, ID/attribute search, and filtering.
  - Upgrade `DrawVectorLayer` / `vector.wgsl` from single layer uniform colors to per-vertex/per-batch RGBA styling (choropleths & rule-based parcel/field classes) and add a projected, bounding-box de-collided `egui::Painter` label pass.
- [ ] **Tests & docs:** `.gpkg` WKB/attribute round-trip tests (verified for QGIS compatibility), `rstar` hit-test & attribute filter tests, per-vertex RGBA vector & Pass-2 XYZ headless GPU tests; update `docs/decisions.md`.
- **Exit criteria:**
  - *Automated CI:* `.gpkg`, `rstar`, Pass-2 transparent XYZ overlay, and headless GPU styled-vector smoke tests pass.
  - *Manual QA:* Multi-polygon `.gpkg` field/parcel files open with rule-based colors, crisp de-collided labels, and stacked transparent XYZ overlays.

---

### Milestone v0.9 — Seamless Multi-Domain Product Shell & Unified Schema `v3`

#### Slice 6B-1 — `Site / Entry View`, Lenses & Sources Sidebar, Timeline Ribbon & Local-First Omnibar `[ ]`
- [ ] **`Site / Entry View` model & cold-start defaults:**
  - Unify Entry Camera/AOI extent, active `DomainPack`, attached vector layers, checked sources & active Lens, and `SceneClock` / pinned A↔B dates into first-class saved Sites (plus free *Explore Mode* with 1-click *Pin as Site*).
  - Default cold start to commercial-safe `NASA GIBS Blue Marble` over zero-flash `BundledBlueMarble`, with a quiet status-bar `Offline Mode` toggle pill.
- [ ] **Lenses & Sources Sidebar + Viewport-Docked Timeline Ribbon:**
  - Replace raw protocol tabs with a clean left **Lenses & Sources Sidebar** (domain-localized 1-click Lens radio list mutating the active `DynamicSceneMosaic` recipe with warm shared band streams + Source checkboxes with optional raw-channel/QA expansion).
  - Dock a global **Timeline Ribbon** at the bottom of the globe viewport with cloud-coded acquisition ticks, real-time scrub across all checked time-aware sources, and 1-click **`Compare A <-> B`** (Swipe or `Δ` Change Map).
- [ ] **5-Tier Local-First Omnibar:**
  - Replace raw `Go to:` with instant (`< 1 ms`, 0 HTTP) local autocomplete across: (1) Coords/MGRS → (2) Saved Sites/Bookmarks → (3) Loaded Vector Parcel/Field IDs → (4) Bundled offline gazetteer (`Natural Earth 1:10m` Admin + `GeoNames cities15000`, `~400–600 KiB` `.bin.zst` decompressed via `OnceLock` in `veldmap-storage`, keeping `veldmap-core` C-free and using `\u{...}` escapes in any Cyrillic unit tests for CI hygiene) → (5) Strictly opt-in, Enter-only configurable online geocoder (disabled by default & in `Offline Mode`, zero autocomplete, `1 req/s` `HostLimiters` + SQLite cache).
- [ ] **Tests & docs:** Omnibar 5-tier ranking & offline-guarantee tests, `Site` state binding tests, presentation-only `ui/` isolation check; update `docs/decisions.md`.
- **Exit criteria:**
  - *Automated CI:* All CI isolation/English-only/Omnibar/Site tests pass.
  - *Manual QA:* Cold start opens crisp global imagery; typing a city or parcel ID flies there in `< 1 ms`, live 10 m Sentinel-2 streams automatically, and scrubbing the bottom Timeline Ribbon updates imagery smoothly.

#### Slice 6B-2 — Domain Packs, Guided ↔ Pro Mode, Lightweight Boundary Authoring, Printable Maps & Schema `v3` `[ ]`
- [ ] **Declarative Domain Packs & 1-Click `Guided <-> Pro / EO Mode`:**
  - Ship built-in Domain Packs (`Explore`, `Agronomy`, `Forestry`, `Cadastral`) tailoring default sources, Lenses, and Context KPI cards/tables (Agronomy ranked field health & `ΔNDVI`, Forestry stand slope/burn/harvest summaries, Cadastral Attribute Table & local CRS badge).
  - 1-click **`Pro / EO Mode`** toggle revealing 100% of VeldMap's scientific controls (manual STAC search, custom `BandExpr` editor, per-channel R/G/B stretch & histograms, raw QA bitmasks, `NodataOverride`, CRS override, `f64` Click-to-Inspect, Float32 GeoTIFF export).
- [ ] **Lightweight non-topological boundary authoring & Printable Maps (QGIS Companion):**
  - Add simple polygon/line/point creation & vertex editing (extending `measure.rs`), simple attribute editing, live Karney area/perimeter, promotion to Zonal Analytics, and `.gpkg`/`.geojson` save (explicitly excluding shared-edge topological splits/merges, COGO traverses, NTv2/NADCON5 datum grids, and multi-user PostGIS locking).
  - Extend off-thread `skrifa`+DejaVu PNG export with printable map templates (title, legend, KPI table, scale bar, north arrow, CRS badge).
- [ ] **Unified `v3` persistence schema:** Persist Sites, Domain Packs, `SceneClock`, `DynamicSceneMosaic`, `BandExpr`, `QaMaskSchema`, `BandKey::Named` strings, and Pass-2 tile overlays in `v3` `session.json` / `.veldmap.json` while retaining lossless `v1`/`v2` read-compatibility.
- [ ] **Tests & docs:** `v1`/`v2`/`v3` session round-trip & migration tests, boundary authoring `.gpkg` round-trip tests, printable map export tests; update `docs/decisions.md` and `docs/limitations.md`.
- **Exit criteria:**
  - *Automated CI:* Schema migration, boundary authoring, printable map export, and full 3-OS CI pass.
  - *Manual QA:* Agronomy, Forestry, and Cadastral workflows succeed end-to-end in Guided Mode with zero raw STAC menus, and `Pro Mode` preserves full EO workstation depth.

---

### Milestone v1.0 — Release Readiness

#### v1.0 Release Readiness Gate `[ ]`
- [ ] **Versioning, schema freeze & release packaging:**
  - Bump workspace version `0.5.0` → `1.0.0`, publish `CHANGELOG.md`, and freeze the unified `v3` `session.json` / `.veldmap.json` schema compatibility contract.
  - Add tag-triggered cross-OS release packaging workflows (Windows archive/installer with `longPathAware` manifest & app icon, macOS `.app`/`.dmg`, Linux tarball/AppImage + `.desktop`).
  - **Legal compliance gate:** Bundle `LICENSE`, `THIRD_PARTY_NOTICES.md` (including Ubuntu Font License, GeoNames `CC BY 4.0` if bundled, and EOX `CC BY-NC-SA 4.0` notices), and `UFL.txt` in every release archive.
  - Add a lean in-app keyboard-shortcuts / quick-start help popover.

---

### Milestone v1.0.x — Additive Vector & Planetary Overlay Extensions

#### Slice 6C-1 — Shapefile (`.shp`), FlatGeobuf (`.fgb`), OGC WMS/WMTS & Large-Parcel Chunked Tessellation `[ ]`
- [ ] **Additive pure-Rust vector readers (`veldmap-storage`):** Integrate `shapefile` + `dbase` (`MIT`, `default = []`) and `flatgeobuf` (`BSD-2-Clause`, **`default-features = false`** to exclude `http`/`default-tls` while keeping `geozero` minimal and `memmap2`-free).
- [ ] **OGC WMS / WMTS `GetCapabilities` Pass-2 overlays (`veldmap-net`):** Parse standard WMS/WMTS capabilities documents into Pass-2 transparent overlay specs (supporting municipal cadastral & national mapping servers).
- [ ] **Chunked tiled vector tessellation:** Add viewport-culled spatial-tile tessellation on top of `rstar` for smooth loading and rendering of 100k+ parcel cadastral files.
- [ ] **Tests & docs:** `.shp`/`.fgb` golden fixtures, mock WMS/WMTS `GetCapabilities` tests, 100k-polygon load/pan benchmark; update `docs/decisions.md` and `docs/limitations.md`.

---

### Milestone v1.1 — Cloud-Native EOPF Zarr, Authenticated CDSE & Archive Codecs

#### Slice 4B-1 — ESA EOPF Zarr Cloud Streaming & Authenticated CDSE S3 / Resumable Downloads `[ ]`
- [ ] **EOPF Zarr streaming provider (`veldmap-raster` / `veldmap-net`):**
  - Integrate pure-Rust **`zarrs`** (`MIT OR Apache-2.0`, `default-features = false`, no `blosc` or `filesystem` features) on top of the `v0.8` `ObjectStore` + `PrefetchPlan` + `RemotePrefetcher` + `DatasetContainer` seams.
  - **Verified Blosc1 constraint:** Because `zarrs/blosc` pulls CMake-dependent `blosc-src` on desktop platforms (`blusc` is gated strictly to `cfg(target_arch = "wasm32")` in `zarrs`), register a custom `zarrs_codec` Blosc1 plugin over workspace `zstd` / `lz4_flex` / `flate2` (or `blusc` directly, `BSD-3-Clause`) so default builds stay CMake-free (replacing legacy remote HTTP JP2 packet-surgery, which measured `70–77 s` and `255` HTTP requests/band).
- [ ] **CDSE OData/STAC/S3 SigV4 provider, local library & resumable `.part` downloads (`veldmap-net` / `veldmap-storage`):**
  - Implement CDSE OData/S3/SigV4 (`Signer`) behind `CatalogProvider`, multi-band Sentinel-2 `.SAFE`/EOPF asset discovery (including `MTD_MSIL2A.xml` DN-space `BOA_ADD_OFFSET` normalized to `offset = BOA_ADD_OFFSET / QUANTIFICATION_VALUE`), epoch-based singleflight 401/403 re-sign, and `DynamicSceneMosaic` + `SceneClock` integration.
  - Implement local catalog, hardened resumable `.part` downloads (resolving every legacy hazard below), and an in-app credentials/cache dialog writing `ProjectDirs/.env` (`0600` on Unix) with mandatory credential/SigV4 redaction in logs/errors and anonymous search without keys.
- [ ] **Tests & docs:** EOPF Zarr chunk-streaming tests, CDSE provider + mock 401/403 + `.part` crash-resume + secret-redaction tests; update `docs/decisions.md` and `docs/limitations.md`.
- **Exit criteria:**
  - *Automated CI:* EOPF Zarr streaming, CDSE provider, mock 401/403 & `.part` resume, and secret-redaction log tests pass.
  - *Manual QA:* Stream EOPF Zarr scenes directly in Agronomy/Forestry/Pro modes and browse/download/pause/resume CDSE archives reliably.

#### Slice 3C-1 — Local Sentinel-2 `.SAFE` JPEG 2000 `[ ]`
*(Scoped strictly to local offline `.SAFE` JP2 archives dropping into the `v0.8` `DatasetContainer`; cloud Sentinel-2 streams via COG and EOPF Zarr rather than remote HTTP JP2 packet-surgery.)*
- [ ] **Evaluate and select JP2 decoder:** Carry out a pre-implementation benchmark/soundness evaluation and record the decision in `docs/decisions.md`, comparing: (1) pure-Rust tile/ROI-capable decoders (`rust-j2k` `MIT OR Apache-2.0` with zero deps, `hayro-jpeg2000` `Apache-2.0 OR MIT` if single-tile + resolution-level random-access decoding is supported, or `openjp2` `BSD-2-Clause` audited under Miri/ASan/multi-thread/fuzzing for `c2rust` soundness), and (2) `openjpeg-sys` (only if updated to OpenJPEG `>= 2.5.4` patching `CVE-2025-54874`, or a maintained self-contained `cc` wrapper; verify `deny.toml` `all-features = true`).
- [ ] **Implement & harden local JP2 adapter (`veldmap-raster`):** Implement local `.SAFE` JP2 decoding + `DatasetContainer` product discovery and GMLJP2 parsing (`roxmltree`/`quick-xml`), resolving every applicable legacy hazard below (only keeping local tile-part excerpting if required by the selected decoder for single-tile ROI reads).
- [ ] **Tests & docs:** Adapt `jp2_tests.rs` (and `excerpt_tests.rs` if applicable) + 5/3 reversible round-trip and malformed/truncated-input fuzz tests; update `docs/decisions.md` and `docs/limitations.md`.
- **Exit criteria:**
  - *Automated CI:* 5/3 JP2 round-trip and malformed/truncated-input tests pass with zero panics or UB.
  - *Manual QA:* Drag-and-dropping a local Sentinel-2 `.SAFE` folder opens as a unified multispectral scene on the globe.

#### Slice 6 — NetCDF-4 (Sentinel-5P TROPOMI & Historical Sentinel-3) `[ ]`
- [ ] **Evaluate and select HDF5/NetCDF-4 reader:** Run an early spike against real ESA Sentinel-3/5P NetCDF-4 files auditing `deny.toml`-compliant pure-Rust candidates—specifically **`hdf5-pure`** (`MIT OR Apache-2.0`, zero `memmap2`) and **`rustyhdf5` directly with `default-features = false`** (`MIT`, disabling `mmap`)—for `Send + Sync`, superblock v2/v3, extensible/fixed-array chunk indices, Shuffle+Deflate+Fletcher32, `f64` coordinates/scaling, and raw typed integer reads. *(Verified disqualified under `deny.toml`: `oxih5`, `netcdf-reader`, and `rustyhdf5-netcdf4` all pull `memmap2` unconditionally.)* Keep an optional C `libhdf5` fallback strictly as a last resort (requires NCSA license clarification, CMake build support, and scoped CI feature flags).
- [ ] **Implement NetCDF-4 adapter (`veldmap-raster` / `veldmap-app`):**
  - Resolve every legacy hazard below, integrate with `v0.8`'s `DatasetContainer` + `BandKey::Named` (and existing `TileScheduler::reset_stream`), add local `.SAFE` sibling geolocation, NetCDF variable switcher UI, and document or resample `DenseTieGrid` on Float32 GeoTIFF export.
  - Upgrade `TieGrid` (`veldmap-core::geo::binding::tie_grid`) with `NaN`-safe construction & `unwind()` tolerance, spatial indexing (`fraction_at` off `O(rows × cols)`), and unit-sphere/ECEF polar interpolation (eliminating UI-thread scans in `CursorProber`, pole-crossing longitude jumps, and all-or-nothing rejection of Sentinel-3 SLSTR / Sentinel-5P TROPOMI `NaN` swath edges).
- [ ] **Tests & docs:** Adapt NetCDF tests + malformed-input tests; update `docs/decisions.md`, `docs/limitations.md`, and `README.md`.
- **Exit criteria:**
  - *Automated CI:* Full 3-OS CI passes with NetCDF `f64`/fill-value/malformed-input and `TieGrid` `NaN`-edge/polar tests green.
  - *Manual QA:* Local Sentinel-3/5P NetCDF-4 files open, switch variables, and render cleanly.

#### Slice 3B-2 — Optional 1:1 Native-Pixel / Raw-Sensor 2D Inspector (`Image2DRenderer`) `[ ]`
*(Independent power-user sub-slice surfaced inside `Pro / EO Mode` for ungeoreferenced / 1:1 native-pixel inspection and linked side-by-side multi-view; can land anytime.)*
- [ ] Dedicated orthographic **`Image2DRenderer`** in `CallbackResources` sharing immutable `Arc<GpuTile>` textures and the hoisted `TileBindGroupCache` with `GlobeRenderer`:
  - Hoist `TileBindGroupCache` MRT-epoch tracking to once per UI frame / monotonic frame ID so dual viewports never prematurely evict each other's MRT bind groups.
  - Map composite UVs against unclamped vs. clamped viewport rects so partially off-screen panels never stretch.
  - Union 2D `wanted` + `carrier_keys` into `SceneState` so 3D frames never evict active 2D tiles, and add synchronized zoom-invariant CPU raw DN & physical-unit cursor readout.
- [ ] **Docs:** Update `docs/decisions.md` and `docs/limitations.md`.
- **Exit criteria:**
  - *Automated CI:* `Image2DRenderer` UV clamping / partial-offscreen tests, dual-viewport `TileBindGroupCache` MRT-epoch isolation tests, `SceneState` unioned `wanted`/`carrier_keys` protection tests, `naga` SPV/HLSL/MSL, and headless GPU smoke tests pass.
  - *Manual QA:* Ungeoreferenced and georeferenced rasters open in 1:1 native-pixel view alongside the 3D globe with zero texture duplication, zero cross-viewport tile eviction, and accurate synchronized DN/physical readouts.

---

## Migrated Legacy Porting Hazard Checklists (Pre-Retirement Commit `9cd029f`)

Audited safety, correctness, and architecture hazards preserved from retired `old/README.md` (consult `git show 9cd029f:old/...` on demand; `9cd029f` is `0f5ff4d~1`, immediately before commit `0f5ff4d` retired `old/`). Do not port legacy code verbatim—resolve every item below when implementing the corresponding v1.1 slice:

- **Slice 4B-1 (`old/code/network/download.rs`, `old/code/library/*`, `old/code/provider/*`):** Drop WASI `queued_sidecars` / async rescan state machines in favor of serialized sync `std::fs` metadata; enforce S3 path sanitization, Windows `\\?\` extended-length paths (`longPathAware`), unsigned `Range` header invariant on 401/403 re-sign, persisted `ETag` `If-Range`, HTTP 416 recovery, `File::try_lock()` + in-process lock map + explicit `unlock()`, `downloaded == total_size`, and credential/SigV4 redaction in `tracing` logs/errors.
- **Slice 3C-1 (`old/code/tiler/adapters/{codec,excerpt,jp2}.rs`):** Audit `openjp2` for `static mut` thread safety/soundness if evaluated; fix Stacked Borrows / drop-order UB (`Box::into_raw` + explicit `Drop`), `usize::MAX` EOF + `ErrorKind::Interrupted` retry, `catch_unwind` on `extern "C"` callbacks, `skip()` EOF bounds check, `COD` `levels <= 32` shift-overflow guard, worker panic isolation, and gating zero-as-nodata on Sentinel-2 heuristics rather than all GMLJP2 (plus PLT varint & TLM checked arithmetic + `keep <= part.len` + `MAX_PAD` cap if local tile-part excerpting is retained).
- **Slice 6 (`old/code/tiler/adapters/netcdf.rs`):** Read coordinates and `scale_factor`/`add_offset` in `f64`; check raw typed `_FillValue`/`missing_value`/`valid_range` *before* unpacking (mapping fill to `f32::NAN`); fail fast on unsupported HDF5 filters at `describe`; bound `Hdf5HandleCache` (`METADATA_CACHE` + `ROW_CACHE_CAP`) with fixed host-RAM-scaled caps.

---

## Next Step

- **Current state:** Milestones **v0.2** (`1`–`3A-2`), **v0.5** (`3B`, `4A`, `5A-1`, `5A-2`), **v0.5/v1.0 Foundation (`Pre-5B`, `5B-2a`–`5B-2c`, `5B-1a`–`5B-1b`)**, and **v0.8 — Slice 6A-1** are complete (see [docs/decisions.md](docs/decisions.md) §1–§19).
- **Immediate task:** Execute **v0.8 — Slice 6A-2** (`CatalogProvider`, SQLite `CatalogCacheStore`, `DynamicSceneMosaic` with commercial-safe multi-scale cascade and cloud-free fragment-`discard` compositing, and global `SceneClock`).
