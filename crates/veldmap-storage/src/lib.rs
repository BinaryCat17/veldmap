//! Durable atomic state persistence, forward-compatible `serde` wire helpers,
//! injectable storage paths, platform host RAM probing, positioned local file
//! I/O, BLAKE3 fingerprinting, and crash-safe SQLite WAL LRU tile & catalog
//! disk caching for VeldMap.
//!
//! Application-level preference, session, and project schemas live in
//! `veldmap-app`, embed [`wire`] DTOs, and persist through
//! [`read_json_or_default_with_backup`], [`write_json_durable_private`],
//! [`read_json_limited`], and [`write_json_durable`].
//!
//! ## Internal Modules
//! - `atomic` — Durable fsync'd atomic file and private (`0600`) JSON helpers.
//! - `catalog_cache` — Dedicated crash-safe SQLite WAL spatial-temporal catalog
//!   cache (`catalog.sqlite3`).
//! - `file_source` — Safe positioned local `ByteSource` (`pread`/`seek_read`).
//! - `fingerprint` — Sampled BLAKE3 fingerprinting and bounded stat cache.
//! - `gazetteer` — Offline `.bin.zst` gazetteer schema, bounded `zstd`
//!   decompressor, `OnceLock` loader, and Unicode-aware prefix ranker.
//! - `gpkg` — Pure-Rust OGC GeoPackage (`.gpkg`) vector reader/writer with
//!   QGIS-compatible R-Tree trigger functions and `?immutable=1` URI fallback.
//! - `host` — Cross-OS physical RAM detection (`detect_memory_budget`).
//! - `paths` — Injectable OS-native `StoragePaths` directories.
//! - `shapefile` — Pure-Rust read-only ESRI Shapefile (`.shp`) reader with
//!   `.prj` CRS reprojection, `.cpg`/LDID encodings, and ring containment.
//! - `sqlite_util` — Shared SQLite WAL pragmas, schema upgrade/recreation, and
//!   monotonic LRU timestamp helpers for [`TileDiskCache`] and
//!   [`CatalogDiskCache`].
//! - `tile_cache` — Crash-safe vertically partitioned SQLite WAL LRU cache.
//! - [`wire`] — Canonical `serde` wire DTOs for `veldmap-core` domain types.

#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]
#![cfg_attr(target_os = "windows", deny(unsafe_code))]

use thiserror::Error;
use veldmap_core::io::IoError;

mod atomic;
mod catalog_cache;
mod file_source;
mod fingerprint;
pub mod gazetteer;
pub mod gpkg;
mod host;
mod paths;
pub mod shapefile;
mod sqlite_util;
mod tile_cache;
pub mod wire;

pub use atomic::{
    VersionedJsonLoad, generate_ephemeral_token, read_json_limited,
    read_json_or_default_with_backup, read_versioned_json_limited,
    read_versioned_json_or_default_with_backup, write_atomic_durable, write_file_atomic_durable,
    write_json_durable, write_json_durable_private,
};
pub use catalog_cache::{
    CachedCogHeader, CachedStacItem, CatalogCacheLimits, CatalogDiskCache, CatalogDiskEntry,
    CatalogDiskStats, DEFAULT_CATALOG_CACHE_MAX_BYTES, DEFAULT_MAX_COG_HEADERS,
    DEFAULT_MAX_COG_HEADERS_BYTES, DEFAULT_MAX_STAC_ITEMS, DEFAULT_MAX_STAC_ITEMS_BYTES,
    MAX_COG_HEAD_PROBE_BYTES,
};
pub use file_source::{
    LocalFileSource, read_regular_file_bytes_limited, read_regular_file_utf8_limited,
};
pub use fingerprint::LocalFingerprintCache;
#[cfg(any(test, feature = "test-support"))]
pub use fingerprint::fingerprint_byte_source;
pub use gazetteer::{
    GAZETTEER_MAGIC, GAZETTEER_VERSION, GazetteerEntry, GazetteerError, GazetteerIndex,
    GazetteerKind, GazetteerMatch, MAX_GAZETTEER_COMPRESSED_BYTES, MAX_GAZETTEER_ENTRIES,
    MAX_GAZETTEER_NAME_BYTES, MAX_GAZETTEER_UNCOMPRESSED_BYTES,
};
pub use gpkg::{
    GpkgError, GpkgLayerInfo, GpkgOverwriteSafety, GpkgReadOptions, GpkgWriteOptions,
    MAX_GPKG_FEATURES, MAX_GPKG_FILE_BYTES, MAX_GPKG_GEOMETRY_BYTES, inspect_gpkg_overwrite_safety,
    list_gpkg_layers, open_gpkg_readwrite, read_gpkg, register_gpkg_rtree_functions, write_gpkg,
};
pub use host::detect_memory_budget;
pub use paths::StoragePaths;
pub use shapefile::{
    MAX_SHAPEFILE_BYTES, MAX_SHAPEFILE_FEATURES, ShapefileError, ShapefileReadOptions,
    read_shapefile,
};
pub use tile_cache::{DiskCacheStats, DiskTileEntry, DiskTileKey, TileBlobEncoding, TileDiskCache};

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

/// Errors produced by durable storage and disk cache operations.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage operation cancelled")]
    Cancelled,
    #[error("unable to determine platform application directories")]
    NoPlatformDirs,
    #[error("invalid storage path: {0}")]
    InvalidPath(String),
    #[error("file '{path}' exceeds {limit_bytes} B limit")]
    FileTooLarge { path: String, limit_bytes: u64 },
    #[error("invalid tile cache source key: '{0}'")]
    InvalidSourceKey(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(String),
    #[error(
        "unsupported schema version v{found} (this version of VeldMap supports up to v{max_supported}; please upgrade VeldMap)"
    )]
    UnsupportedSchemaVersion { found: u32, max_supported: u32 },
    #[error("SQLite cache error: {0}")]
    Sqlite(String),
}

impl StorageError {
    /// Return whether this error represents task cancellation.
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err.to_string())
    }
}

impl From<rusqlite::Error> for StorageError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err.to_string())
    }
}

impl From<IoError> for StorageError {
    fn from(err: IoError) -> Self {
        match err {
            IoError::Cancelled => Self::Cancelled,
            IoError::Io(io_err) => Self::Io(io_err),
            other => Self::Io(other.into_std_io()),
        }
    }
}
