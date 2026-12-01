//! Pure `#![forbid(unsafe_code)]` domain logic for VeldMap.
//!
//! Permanently free of UI, GPU, codec, SQLite, networking, and OS-probing
//! dependencies (`egui`, `eframe`, `wgpu`, `tokio`, `reqwest`, `image`,
//! `tiff`, `rusqlite`, `memmap2`).
//!
//! ## Modules
//! - [`budget`] — Pure host-RAM-scaled [`budget::MemoryBudget`] math.
//! - [`clock`] — Pure UTC date math and global [`clock::SceneClock`] temporal state.
//! - [`domain`] — Data-driven [`domain::QaMaskSchema`], [`domain::SensorProfile`],
//!   [`domain::ProductRecipe`], and [`domain::DomainPack`] registries.
//! - [`expr`] — Bounded stack-machine [`expr::BandExpr`] AST, compiler, and
//!   native-`f64` evaluator with [`expr::DiffSign`].
//! - [`geo`] — WGS84 geodesy, Krueger & pure-Rust `proj4rs`/`proj4wkt` CRS
//!   projections, MGRS/DD/DMS parsing & formatting, Karney geodesics & source-CRS
//!   planar shoelace area, GeoJSON/WKT/WKB, columnar [`geo::FeatureTable`] with
//!   3D unit-sphere `rstar` spatial indexing, spherical tessellation, encapsulated
//!   raster [`geo::Frame`] bindings, nadir `f64` Reverse-Z [`geo::Camera`], and
//!   oblate culling.
//! - [`io`] — Synchronous caller-buffered [`io::ByteSource`] &
//!   [`io::BufferedByteReader`] random-access I/O traits.
//! - [`sync`] — Zero-dependency [`sync::CancelToken`], [`sync::Wakeup`], and
//!   unpoisoned mutex helpers.
//! - [`tile`] — Unified [`tile::TileKey`]/[`tile::StreamKey`], LRU cache,
//!   adaptive planetary quadtree + Polar Stereographic caps, and overlay
//!   culling/warp-mesh generation.

#![forbid(unsafe_code)]

pub use glam;

pub const APP_NAME: &str = "VeldMap";

pub mod budget;
pub mod clock;
pub mod domain;
pub mod expr;
pub mod geo;
pub mod io;
pub mod sync;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod tile;
