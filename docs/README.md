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
      (GeoTIFF/PNG/JPEG/    (tiles.sqlite3 +     (tokio, reqwest,
       WebP, QOI/Lz4Raw,     catalog.sqlite3,     rustls+ring, STAC,
       Pool, PNG encode)     .gpkg/.shp, zstd     CatalogProvider,
                             gazetteer, wire)     Geocoder, XYZ)
                      \              |               /
                       v             v              v
                     veldmap-app (eframe/egui + wgpu)
```

### Runtime Tile & Frame Dataflow (`veldmap-app`)

1. **UI / Input (`app/*`, `ui/*`):** Presentation-only views over a full-bleed 3D WGS84 globe (`ui/theme.rs` unmultiplied sRGB dark-glass tokens + `ui/icons.rs` geometric icons, non-wrapping 3-zone floating Top Bar with Local-First Omnibar, left floating `Layers` card with `+ Add ▾` / layer-owned inline `Index` / `▸ Adjust` / `▸ Overrides` / pinned `Basemap & Terrain` footer, right-edge Control Column with North Compass + vertical Tool Rail, unified Top-Center Mode Pill for `Measure` / `Swipe` / `Draw/Edit` / `Draw STAC Box`, universal resizable right floating `Inspector` with `Analytics | Table`, contextual bottom-center floating `Timeline`, standalone `Order::Middle` `STAC Catalog Search` & `Band Math & CHM Builder` dialogs, centered modals for `Quick-Start & Shortcuts` / `Settings` / `Export PNG` / `Export GeoTIFF` / `CRS Picker` / `Point Readout`, and slim `24 pt` bottom `StatusBar` with `© Credits` & unified `[Online / Metered / Offline ▾]` Network pill) emit typed UI actions into `SceneState` / `VeldmapApp` with zero `veldmap-net`, `veldmap-raster`, or `veldmap-storage` imports in `ui/` (CI-enforced).
2. **Scene Mediator (`scene/`):** Coordinates `Camera`, global `SceneClock`, optional `Arc<NetContext>` (never constructed under `--offline` / `VELDMAP_OFFLINE=1`), `Arc<dyn CatalogProvider>` (bridged to `veldmap-storage::CatalogDiskCache` on `catalog.sqlite3`), `TileStreamManager` (Pass-1 basemap + multi-source Pass-2 transparent XYZ overlays), `OverlayManager`, `VectorManager` + `VectorEditSession`, `StacSession`, `GeocoderController`, `AnalyticsController`, `GeoTiffExportController`, `GpuTileCache`, and `PendingUploads`, computing proportional VRAM appetite caps, `ScratchDemand`-adjusted target VRAM budgets (with a `64 MiB` floor), and an immutable `DrawSnapshot` (`SnapshotKey`).
3. **Background Work:**
   - Local raster opens/reloads (`LocalFingerprintCache` → `LocalFileSource` → `SinglePassIfdReader` / `TiffSource` / `PngSource` / `JpegSource` + sidecars → `Frame`) dispatch sequentially off the UI thread through `LocalOverlayIoQueue` onto `TwoLaneDecodePool`'s `bulk` lane; GeoJSON/`.gpkg`/`.shp` vector loads, `FeatureTable`/`rstar` indexing, and tessellations run independently on the vector I/O `SingleThreadWorker` (`spawn_vector_io_worker`); multi-polygon zonal statistics, Forestry 2-layer native-grid joins, and 1D time-series scans run on the dedicated `veldmap-analytics` `SingleThreadWorker`; streaming Float32 GeoTIFF exports run on the dedicated `veldmap-geotiff-export` `SingleThreadWorker`.
   - Remote COG opens (`RemotePrefetcher` / `HttpRangeSource` 1-RTT head probe on `NetContext` → `SinglePassIfdReader` IFD parsing on dedicated `veldmap-remote-io`), two-tier `CatalogProvider` discovery/hydration (`SingleflightTtlCache` + `catalog.sqlite3`), remote `band_stats`, cache-only remote hover probes, on-click remote Click-to-Inspect single-chunk probes, `StacClient` searches, and opt-in Enter-only `1 req/s` Nominatim geocoding stay strictly isolated from local SSD decodes.
   - Local tile decodes and remote pinned-prefetch CPU decodes run on `TwoLaneDecodePool` (`fast` for pointwise tiles/probes, `bulk` for sequential passes), backed by `SharedChunkCache` and `TileDiskCache` (`tiles.sqlite3` SQLite WAL), with pointwise QOI/LZ4 encoding and batched SQLite commits offloaded to `veldmap-tile-write` *after* GPU upload delivery.
   - Completed `DecodedTile`s enter enqueue-bounded `PendingUploads` and upload into `GpuTileCache` on the next frame.
4. **Two-Pass Offscreen Renderer (`render/*` via `egui_wgpu::CallbackResources`):**
   ```text
   DrawSnapshot (immutable Arc) + SwipeRenderState ──► GlobePaintCallback::prepare (app/viewport_bridge.rs)
     ├─ Pass 1 (Opaque Body): Rgba8UnormSrgb (Clear, COPY_SRC) + Depth32Float Reverse-Z (TRANSIENT, Discard)
     ├─ Pass 2 (Segmented, depth_stencil: None, LoadOp::Load, painter's order; IntraLayerEpochs reuses scratch A then B):
     │    ├─ BandMath / LocalLens / CatalogMosaic
     │    │                     ─► Swipe-intersected ScratchTargetPool (1..=4 R32Float NaN-fill + boolean R8Uint QA mask)
     │    │                     ─► Multi-scene fragment-discard bake into rgba_views[0] ─► scratch_present.wgsl composite
     │    ├─ TemporalDiff layer ─► Epoch A R32Float+QA ─► band_math_reduce.wgsl ─► Epoch B R32Float+QA ─► Diff composite
     │    ├─ TemporalCrossFade  ─► Epoch A/B bake into rgba_views[0..2] ─► scratch_present.wgsl 0%-bleed cross-fade
     │    ├─ Terrain Drape / DemMosaic (pinned above optical Lenses)
     │    │                     ─► Visible 1°×1° geocells into rgba_views[0] (blend: None) ─► Single Multiply/Alpha composite
     │    ├─ Direct overlays    ─► Swipe-scissored Display / Scientific (R32Float) / Categorical (R8/R16Uint) / Relief (56 B tangent)
     │    ├─ Pass-2 XYZ layers  ─► Independent WebMercator traversal, skirt-free surface_indices(), premultiplied-alpha blend
     │    └─ Tail (full vp)     ─► Per-vertex Unorm8x4 styled vectors / EditOverlay / Measure / STAC ribbon-hatch + fwidth() graticule
     ├─ Optional clean-frame COPY_SRC OffscreenReadback ─► app/png_export.rs + export/ (veldmap-png-export, Quick & Printable Template)
     └─ GlobePaintCallback::paint ─► 1:1 FilterMode::Nearest sRGB composite into egui swapchain
   ```
5. **Deterministic Shutdown (canonical sequence):** Persist final `session.json` snapshot → Phase 1 cancels dialog (`dialogs.begin_shutdown()`), overlay, vector, `analytics`, `geotiff_export`, basemap, `StacSession`, `geocoder` (`self.geocoder.cancel()`), and `decode_shutdown` tokens, calls `NetContext::signal_shutdown()`, clears pending `LocalOverlayIoQueue` overflow, and closes vector I/O, `veldmap-analytics`, `veldmap-geotiff-export`, `veldmap-tile-write`, & `DiskCacheWorker` channels → Phase 2 closes `PendingUploads` and joins `veldmap-png-export` (`png_export.join_background_encode()`) → Phase 3 joins `veldmap-analytics` and `veldmap-geotiff-export`, joins `TwoLaneDecodePool` (`fast` then `bulk`), joins `veldmap-remote-io` and vector I/O workers, shuts down `LiveTilePipeline`, releases `self.catalog_provider` (`catalog_provider.take()`), shuts down `NetContext` (`tokio::Runtime`), joins `veldmap-tile-write`, and finally joins `DiskCacheWorker`.

### `veldmap-app` Module Map

| Module | Responsibility |
|---|---|
| `analytics/` | Off-UI-thread `AnalyticsController` & scan engine (`engine/`, `stats.rs`, `kpi.rs`, `csv.rs`, presentation-safe `types.rs`) for multi-polygon AOI zonal stats (value/elevation, pixelwise co-valid `dNBR` diff, metre-normalized slope), Forestry 2-layer native-grid zonal joins, bounded live `CatalogMosaicSeriesPlan` multi-epoch series, Agronomy Field Leaderboard / Forestry Stand KPIs & `< 1 ms` choropleth colors, 1D pixel/parcel time-series, and RFC 4180 CSV export |
| `app/` | `eframe::App` shell (`VeldmapApp` with `App::logic` `CloseGuard` / `CancelClose` interception), z-ordered global `Escape` priority stack, keyboard/mouse input (`ViewportInteraction` with `hud_rects` + `layer_id_at` guards), non-blocking `rfd` dialogs (including `.veldmap.json` save/load and vector `.gpkg`/`.geojson` save), split-screen swipe controller (`swipe.rs` `BetweenLayers` + `IntraLayerEpochs`), async PNG export controller & active-Inspector-driven template DTO assembly (`png_export.rs`), `egui_wgpu::CallbackResources` bridge, `session.json` sync & restore tracker |
| `band_math.rs` | Dependency-free `BandMathMode` (`BandExpr` + `DiffSign` / RGB) contract, recipe lookup, and shared RGB gamma bounds |
| `basemap/` | `TileStreamManager` managing Pass-1 bundled/live basemaps + multi-source Pass-2 transparent XYZ overlays (independent WebMercator traversal, premultiplied-alpha VRAM partitioning, BYOK credential resolution), tile-carrier selection, and decode/disk adapters |
| `colormap.rs` | Linear-light scientific colormaps (`Grayscale`, `Viridis`, `RdYlGn`, `BrBG`, `AspectCyclic`, etc.) & categorical palettes (`SCL`, source LUT, hash) |
| `export/` | Off-UI-thread cartographic PNG compositor (`png.rs`, presentation-safe `png_types.rs`, `skrifa` DejaVu Sans & Sans Mono typography in `font.rs` for quick viewport and printable framed-template exports backed by `veldmap-raster::encode_png_rgba8`) and streaming Float32 GeoTIFF export engine/controller (`geotiff.rs`, presentation-safe `geotiff_types.rs`, backed by `veldmap-raster::Float32GeoTiffWriter`) |
| `fonts.rs` | Pure leaf building bundled DejaVu Sans / Sans Mono `egui::FontDefinitions` plus optional user fallback font loading (`<= 64 MiB` TTF/OTF/TTC via `skrifa::FontRef`, shared with headless `ui/test_harness.rs`; zero `epaint_default_fonts`) |
| `format.rs` | Pure-Rust GIS display formatters (coordinates, MGRS, metric distances, GSD, areas, and 1–2–5 scale bar geometry) |
| `gpu_tiles/` | Bounded `GpuTileCache` and enqueue-bounded `PendingUploads` coarsest-first uploader |
| `layers/` | `OverlayManager`, `LayerStack`, `OverlayLayer` (`layer/`, flat `LayerKind::{SingleRaster, BandMath, Timeline, DemMosaic, CatalogMosaic}`), `RasterAsset`, live remote refresh handle (`live_remote.rs`), unified `RemotePrefetcher` seam (`prefetch.rs`), reversible `LocalLens` (`local_lens.rs`), composition-only `AsyncSlotCache` (`slot_cache.rs`) & asset-only `SceneContent` (`scene_content.rs`), multi-asset `BandMath` (including `DemMosaic` operands), multi-temporal `Timeline` (`timeline/`), live `CatalogTemporalMosaic` (`mosaic/`) & global `DemMosaicLayerData` (`dem_mosaic/`), canonical `v1` `SavedLayerEntry` schemas (`persist/`), shared CPU evaluation / batching / polygon-mask seam (`eval/`), background I/O/decode orchestration, and CPU `CursorProber` / `ClickInspector` (`cursor/`) |
| `measure.rs` | Interactive Karney WGS84 geodesic distance/area measurement session & GeoJSON export |
| `omnibar/` | Local-First Omnibar orchestrator (coordinates/MGRS, Camera Bookmarks, loaded vector IDs, `veldmap-storage` Natural Earth 1:10m `.bin.zst` offline gazetteer) and opt-in Enter-only `1 req/s` online Nominatim `GeocoderController` |
| `render/` | Offscreen `GlobeRenderer`, `OverlayRenderer`, `VectorRenderer` (slot-1 per-vertex `Unorm8x4` RGBA buffer), `ScratchTargetPool` (`R32Float`, boolean `R8Uint` QA, and `Rgba8UnormSrgb` targets), `scratch_present.wgsl`, bounded `BandExpr` VM & boolean-`R8Uint` `QaMaskSchema`, analytical `Relief` (`overlay_relief.wgsl`) & Terrain Drape compositing, `TemporalDiff`/`TemporalCrossFade` (`band_math_reduce.wgsl`), skirt-free Pass-2 XYZ overlay shader, `SwipeRenderState`/`ResolvedSwipe` (`BetweenLayers` + zero-VRAM `IntraLayerEpochs`), `OffscreenReadback`, single-source `define_uniforms!`, `TileBindGroupCache`, and `DrawSnapshot` (`snapshot/`) |
| `scene/` | `SceneState` mediator owning caches, global `SceneClock`, dynamic VRAM accounting (`vram.rs`), per-frame upload/snapshot orchestration (`frame.rs`), decode pool, optional `NetContext` (two-layer `Offline Mode`), `CatalogProvider`, managers, and deterministic shutdown |
| `stac/` | `StacSession` async catalog search (`sortby`, bounded `GET`/`POST`+`merge` pagination), `SqliteCatalogCacheStore` bridge (`catalog_cache.rs` → `catalog.sqlite3`), named profiles & `401`/`403` refresh policies, MGRS-tile `Timeline` grouping (`timeline.rs`), AOI state, and read-only UI DTOs |
| `storage/` | `0600` `settings.json` (`settings/`, including Custom Tile Layer XYZ profiles, Custom STAC profiles, Offline Mode, opt-in Geocoder, and optional CJK fallback font settings), unified `v1` `WorkspaceSnapshot` shared strictly by `session.json` and portable `.veldmap.json` (`project.rs`, with Camera Bookmarks and re-exporting `layers/persist/` schemas and `veldmap-storage::wire`), and async `DiskCacheWorker` |
| `terrain.rs` | Dependency-free analytical terrain relief modes (`Hillshade`, `Slope`, `Aspect`), blend modes, and parameter clampers |
| `tile_writer.rs` | Unified batched SQLite tile persistence worker (`TileWriteWorker` / `TileWriteHandle`) shared by pointwise overlays and live basemap / Pass-2 XYZ tile streams |
| `ui/` | Presentation-only `egui` views emitting typed actions (zero `veldmap-net`/`veldmap-raster`/`veldmap-storage` imports), including dark-glass `theme.rs` & geometric `icons.rs`, `SafeViewportInsets` + `shell.rs` (Right Control Column, unified Mode Pill), 3-zone floating `top_bar.rs` + Omnibar, unified left `layers/` card, universal resizable right `inspector/` (`Analytics | Table`), contextual floating `timeline.rs`, slim `status_bar.rs` (`© Credits` + unified Network pill), standalone `tools/` (`stac/`, `band_math_builder.rs`, `vector_editor.rs`), centered `dialogs/` (`settings/`, `quick_help.rs`, `export_png.rs`, `export_geotiff.rs`, `crs_picker.rs`, `inspect_popover.rs`), and shared headless `egui::Context::run_ui` test harness (`test_harness.rs`) |
| `vectors/` | Multi-format vector overlay subsystem (`mod.rs`, `loader.rs`, `style.rs`, `labels.rs`, `table_view.rs`, `edit/`) supporting `.geojson`/`.gpkg`/`.shp` backed by `FeatureTable` + `rstar`, `< 1 ms` per-feature GPU restyling, de-collided projected labels, virtual-scrolled Cadastral `ParcelTableView` (`Arc<FeatureTable>`), and lightweight non-topological boundary authoring (`VectorEditSession`) |
| `worker.rs` | Lightweight single-thread background worker (`SingleThreadWorker`) and reusable `JobController` primitive |
