# VeldMap Documentation

Build instructions, design decisions, domain glossary, and current limitations. Module-level implementation details live in Rust `//!` docstrings (`cargo doc`).

## Index

- [Building & Running](building.md) — Rust toolchain, platform dependencies, runtime environment variables, and verification commands.
- [Design Decisions](decisions.md) — Implemented architectural tradeoffs ("why not X") and cross-slice accuracy/safety invariants.
- [Glossary](glossary.md) — Canonical English domain vocabulary shared across code, UI, and documentation.
- [Known Limitations](limitations.md) — Explicit v1 scope boundaries and current implementation limits.

## Document Lifecycle

- [plan.md](../plan.md) tracks the vertical-slice roadmap and working hypotheses for upcoming slices.
- [decisions.md](decisions.md) records decisions only after they are proven in code (or for hard cross-slice invariants).

## Workspace Architecture Overview

VeldMap is a strict 3-tier acyclic workspace with zero horizontal dependencies among middle crates:

```text
                       veldmap-core (pure leaf; #![forbid(unsafe_code)])
                      /              |               \
                     v               v                v
          veldmap-raster      veldmap-storage      veldmap-net
      (GeoTIFF/PNG/JPEG,    (SQLite WAL cache,   (tokio, reqwest,
       QOI/Lz4Raw, Pool)    atomic JSON, I/O)     rustls + ring)
                      \              |               /
                       v             v              v
                     veldmap-app (eframe/egui + wgpu)
```

### Runtime Tile & Frame Dataflow (`veldmap-app`)

1. **UI / Input (`app/*`, `ui/*`):** Action-only views (top toolbar, collapsible `Layers` / `Cloud / STAC` workbench, collapsible bottom `Analytics` drawer, Click-to-Inspect popover, tabbed Settings modal, Export PNG / Export Float32 GeoTIFF modals, and Swipe HUD controls) emit typed UI actions (`ToolbarAction`, `BasemapUiAction`, `SettingsAction`, `LayerUiAction`, `StacUiAction`, `AnalyticsUiAction`, `CrsPickerAction`, `MeasureAction`, `ExportPngUiAction`, `ExportGeoTiffAction`, `InspectPopoverAction`, `SwipeHudAction`) into `SceneState` / `VeldmapApp` with zero `veldmap-net`, `veldmap-raster`, or `veldmap-storage` imports in `ui/`.
2. **Scene Mediator (`scene/`):** Coordinates `Camera`, shared `Arc<NetContext>`, `BasemapManager`, `OverlayManager`, `VectorManager`, `StacSession`, `AnalyticsController`, `GeoTiffExportController`, `GpuTileCache`, and `PendingUploads`, computing proportional VRAM appetite caps, `ScratchDemand`-adjusted target VRAM budgets, and an immutable `DrawSnapshot` (`SnapshotKey`).
3. **Background Work:**
   - Local raster opens/reloads (`LocalFingerprintCache` → `LocalFileSource` → `SinglePassIfdReader` / `TiffSource` / `PngSource` / `JpegSource` + sidecars → `Frame`) run off the UI thread on the overlay I/O `SingleThreadWorker` (`spawn_overlay_io_worker`); GeoJSON vector loads/tessellations run independently on the vector I/O `SingleThreadWorker` (`spawn_vector_io_worker`); multi-polygon zonal statistics and 1D time-series scans run on the dedicated `veldmap-analytics` `SingleThreadWorker`; streaming Float32 GeoTIFF exports run on the dedicated `veldmap-geotiff-export` `SingleThreadWorker`.
   - Remote COG opens (`HttpRangeSource` 1-RTT head probe on `NetContext` → `SinglePassIfdReader` IFD parsing on dedicated `veldmap-remote-io`), remote `band_stats`, cache-only remote hover probes, on-click remote Click-to-Inspect single-chunk probes, and `StacClient` searches stay strictly isolated from local SSD decodes.
   - Local tile decodes and remote pinned-prefetch CPU decodes run on `TwoLaneDecodePool` (`fast` for pointwise tiles/probes, `bulk` for sequential passes), backed by `SharedChunkCache` and `TileDiskCache` (SQLite WAL), with pointwise QOI/LZ4 encoding and batched SQLite commits offloaded to `veldmap-tile-write` *after* GPU upload delivery.
   - Completed `DecodedTile`s enter enqueue-bounded `PendingUploads` and upload into `GpuTileCache` on the next frame.
4. **Two-Pass Offscreen Renderer (`render/*` via `egui_wgpu::CallbackResources`):**
   ```text
   DrawSnapshot (immutable Arc) + SwipeRenderState ──► GlobePaintCallback::prepare (app/viewport_bridge.rs)
     ├─ Pass 1 (Opaque Body): Rgba8UnormSrgb (Clear, COPY_SRC) + Depth32Float Reverse-Z (TRANSIENT, Discard)
     ├─ Pass 2 (Segmented, depth_stencil: None, LoadOp::Load, painter's order):
     │    ├─ BandMath layer     ─► Swipe-intersected ScratchTargetPool (1..=4 R32Float NaN-fill + MRT/per-band + R8Uint SCL)
     │    │                     ─► Scissored fullscreen BandMath composite into color target
     │    ├─ TemporalDiff layer ─► Epoch A R32Float+SCL ─► band_math_reduce.wgsl ─► Epoch B R32Float+SCL ─► Diff composite
     │    ├─ TemporalCrossFade  ─► Epoch A/B bake into 0..=2 Rgba8UnormSrgb scratch targets (@group(3)) ─► 0%-bleed cross-fade
     │    ├─ DemMosaic layer    ─► Visible 1°×1° geocells into rgba_scratch[0] (blend: None) ─► Single Multiply/Alpha composite
     │    ├─ Direct overlays    ─► Swipe-scissored Display / Scientific (R32Float) / Categorical (R8/R16Uint) / Relief (56 B tangent)
     │    └─ Tail (full vp)     ─► Draped GeoJSON / Measure / STAC ribbon-hatch vectors + fwidth() graticule
     ├─ Optional clean-frame COPY_SRC OffscreenReadback ─► app/png_export.rs + export/ (veldmap-png-export)
     └─ GlobePaintCallback::paint ─► 1:1 FilterMode::Nearest sRGB composite into egui swapchain
   ```
5. **Deterministic Shutdown (canonical sequence):** Persist final `session.json` snapshot → Phase 1 cancels dialog (`dialogs.begin_shutdown()`), overlay, vector, `analytics`, `geotiff_export`, basemap, `StacSession`, and `decode_shutdown` tokens, calls `NetContext::signal_shutdown()`, and closes overlay I/O, vector I/O, `veldmap-analytics`, `veldmap-geotiff-export`, `veldmap-tile-write`, & `DiskCacheWorker` channels → Phase 2 closes `PendingUploads` and joins `veldmap-png-export` (`png_export.join_background_encode()`) → Phase 3 joins `veldmap-analytics` and `veldmap-geotiff-export`, joins `TwoLaneDecodePool` (`fast` then `bulk`), joins `veldmap-remote-io`, overlay I/O, `veldmap-tile-write`, and vector I/O workers, shuts down `LiveTilePipeline` → shuts down `NetContext` (`tokio::Runtime`) → joins `DiskCacheWorker`.

### `veldmap-app` Module Map

| Module | Responsibility |
|---|---|
| `analytics/` | Off-UI-thread `AnalyticsController` & scan engine (`engine.rs`, `stats.rs`, `csv.rs`, presentation-safe `types.rs`) for multi-polygon AOI zonal stats (value/elevation & metre-normalized slope), multi-geocell `DemMosaic` scans, 1D pixel & parcel time-series, linked globe highlight, and RFC 4180 CSV export |
| `app/` | `eframe::App` shell (`VeldmapApp`), keyboard/mouse input, non-blocking `rfd` dialogs (including `.veldmap.json` save/load), split-screen swipe controller (`swipe.rs`), async PNG export controller (`png_export.rs`), `egui_wgpu::CallbackResources` bridge, `session.json` sync & restore tracker |
| `band_math.rs` | Dependency-free Band Math formula contract and shared RGB gamma bounds |
| `basemap/` | Bundled NASA Blue Marble & live HTTP basemap policy, tile-carrier selection, and decode/disk adapters |
| `colormap.rs` | Linear-light scientific colormaps (`Grayscale`, `Viridis`, `RdYlGn`, `BrBG`, etc.) & categorical palettes (`SCL`, source LUT, hash) |
| `export/` | Off-UI-thread cartographic PNG compositor (`mod.rs`, `skrifa` DejaVu typography in `font.rs`, backed by `veldmap-raster::encode_png_rgba8`) and streaming Float32 GeoTIFF export engine/controller (`geotiff.rs`, presentation-safe `geotiff_types.rs`, backed by `veldmap-raster::Float32GeoTiffWriter`) |
| `format.rs` | Pure-Rust GIS display formatters (coordinates, MGRS, metric distances, GSD, areas, and 1–2–5 scale bar geometry) |
| `gpu_tiles/` | Bounded `GpuTileCache` and enqueue-bounded `PendingUploads` coarsest-first uploader |
| `layers/` | `OverlayManager`, `LayerStack`, `OverlayLayer` (`layer/`), `RasterAsset`, multi-asset `BandMath`, multi-temporal `Timeline` (`timeline/`), global virtual `DemMosaic` (`dem_mosaic/`), shared CPU evaluation / batching / polygon-mask seam (`eval/`), background I/O/decode/tile-write workers, and CPU `CursorProber` / `ClickInspector` (`cursor/`) |
| `measure.rs` | Interactive Karney WGS84 geodesic distance/area measurement session & GeoJSON export |
| `render/` | Offscreen `GlobeRenderer`, `OverlayRenderer`, `VectorRenderer`, `ScratchTargetPool` (`R32Float`, `R8Uint`, and `Rgba8UnormSrgb` targets), analytical `Relief` (`overlay_relief.wgsl`) & `DemMosaic` scratch compositing, `TemporalDiff`/`TemporalCrossFade` (`band_math_reduce.wgsl`), `SwipeRenderState`/`ResolvedSwipe`, `OffscreenReadback`, `DynamicUniformArena`, `TileBindGroupCache`, and `DrawSnapshot` (`snapshot/`) |
| `scene/` | `SceneState` mediator owning caches, dynamic VRAM accounting (`vram.rs`), per-frame upload/snapshot orchestration (`frame.rs`), decode pool, shared `NetContext`, managers, and deterministic shutdown |
| `stac/` | `StacSession` async catalog search (`sortby`, bounded `GET`/`POST`+`merge` pagination), named profiles & `401`/`403` refresh policies, MGRS-tile `Timeline` grouping (`timeline.rs`), AOI state, and read-only UI DTOs |
| `storage/` | `settings.json` (`settings/`), `session.json`, portable `.veldmap.json` (`project.rs`), tagged layer schemas (`layers/`, `wire.rs`), and async `DiskCacheWorker` |
| `terrain.rs` | Dependency-free analytical terrain relief modes (`Hillshade`, `Slope`, `Aspect`), blend modes, and parameter clampers |
| `ui/` | Presentation-only `egui` views emitting typed actions (zero `veldmap-net`/`veldmap-raster`/`veldmap-storage` imports) |
| `vectors.rs` | Retained GeoJSON vector layers and off-UI-thread spherical tessellation |
| `worker.rs` | Lightweight single-thread background worker primitive |
