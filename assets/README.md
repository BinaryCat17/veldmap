# Bundled Assets

## `basemap/blue_marble_ng.jpg`

- **Dataset:** NASA Blue Marble Next Generation + Topography + Bathymetry (global equirectangular Plate Carrée composite, `-180°..+180°`, `+90°..-90°`).
- **Author / Source:** Reto Stöckli, NASA Earth Observatory (distributed via Wikimedia Commons: `File:Blue_Marble_Next_Generation_+_topography_+_bathymetry.jpg`).
- **License:** Public Domain (work of the United States Federal Government / NASA).
- **Dimensions:** `3600 x 1800` pixels (JPEG, ~1.93 MiB).
- **SHA-256:** `062582f953750c05c12514b9ff498b8db5b2c68e1e0563b0bea2f3385be9f5db`
- **Usage in VeldMap:** Embedded via `include_bytes!` as the zero-network offline fallback basemap, served lazily (`OnceLock`) as virtual `z = 0..3` `Geodetic`/`WebMercator` tiles and `z = 0` Polar Stereographic cap tiles through `veldmap_raster::BundledBasemap` on the shared `TwoLaneDecodePool::fast()` lane → `PendingUploads` → `GpuTileCache`.

## `gazetteer/natural_earth_10m.bin.zst`

- **Dataset:** Natural Earth 1:10m Populated Places (`ne_10m_populated_places`, version `5.1.2`, `7,342` world cities, towns, and capitals with `NAME_RU` / `NAMEALT` / `NAMEPAR` aliases, `ISO_A2`, and `POP_MAX`).
- **Source:** Natural Earth (`https://www.naturalearthdata.com/`, `https://naciscdn.org/naturalearth/10m/cultural/ne_10m_populated_places.zip`).
- **License:** Public Domain (`CC0` — *"Made with Natural Earth. Free vector and raster map data @ naturalearthdata.com"*).
- **Size:** `214,262` bytes (~209 KiB, `VMGZ` v1 `zstd`-compressed).
- **SHA-256:** `dfe57b22009056fcf79f14cd050e0c329e5a51fbb0df4cab489dc571e33bcf8b`
- **Reproducible build:** `cargo run --locked --release -p veldmap-storage --example build_gazetteer -- path/to/ne_10m_populated_places.shp assets/gazetteer/natural_earth_10m.bin.zst`
- **Usage in VeldMap:** Embedded via `include_bytes!` and lazily decompressed on first Omnibar query via `veldmap_storage::GazetteerIndex::builtin()` (or overridden at startup by a user-supplied `gazetteer.bin.zst` in VeldMap's config directory).
