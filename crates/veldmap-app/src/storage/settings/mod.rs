//! Persistent user application settings (active basemap, NASA GIBS date,
//! Custom XYZ/TMS template & API key, disk/GPU cache budgets, graticule toggle,
//! and named Custom STAC profiles & auth credentials) stored via
//! `veldmap-storage`'s durable private atomic JSON I/O.
//!
//! Kept in `veldmap-app` rather than `veldmap-storage` so the low-level
//! persistence crate stays free of UI and basemap domain schemas while
//! settings normalization and redacted `Debug` formatting delegate directly to
//! `veldmap-net`'s canonical constants and validators.

mod basemap;
mod geocoder;
mod stac;

use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use veldmap_storage::{
    StorageError, StoragePaths, read_json_or_default_with_backup, write_json_durable_private,
};

use super::layers::default_true;
use super::session::deserialize_v1_version;
use super::wire::deserialize_lossy_str_default;

use basemap::DEFAULT_GIBS_DATE;
pub(crate) use basemap::{
    BasemapConfigView, BasemapSelection, CUSTOM_MAX_LEVEL_RANGE, XyzProfile, XyzSettings,
    resolve_xyz_overlay_api_key, sanitize_imported_xyz_overlay_profile, validate_gibs_date,
};
pub(crate) use geocoder::GeocoderSettings;
pub(crate) use stac::{StacAuthKind, StacProfile, StacSettings};

/// Default disk cache cap in mebibytes (`512 MiB`).
const DEFAULT_DISK_CACHE_MAX_MB: u64 = 512;

/// Minimum configurable disk cache cap in mebibytes (`16 MiB`).
const MIN_DISK_CACHE_MAX_MB: u64 = 16;

/// Maximum configurable disk cache cap in mebibytes (`16 GiB`).
const MAX_DISK_CACHE_MAX_MB: u64 = 16 * 1024;

/// Allowed slider range for the SQLite WAL tile disk cache budget in MiB.
pub(crate) const DISK_CACHE_MAX_MB_RANGE: RangeInclusive<u64> =
    MIN_DISK_CACHE_MAX_MB..=MAX_DISK_CACHE_MAX_MB;

/// Minimum optional user override for the GPU tile cache cap (`128 MiB`).
const MIN_GPU_CACHE_MAX_MB: u64 = 128;

/// Maximum optional user override for the GPU tile cache cap (`4096 MiB`).
const MAX_GPU_CACHE_MAX_MB: u64 = 4096;

/// Default value pre-filled when the user enables a custom GPU VRAM cap (`512 MiB`).
pub(crate) const DEFAULT_CUSTOM_GPU_CACHE_MAX_MB: u64 = 512;

/// Allowed slider range for optional user GPU tile VRAM cap in MiB.
pub(crate) const GPU_CACHE_MAX_MB_RANGE: RangeInclusive<u64> =
    MIN_GPU_CACHE_MAX_MB..=MAX_GPU_CACHE_MAX_MB;

/// Current JSON schema version for [`AppSettings`].
const SETTINGS_SCHEMA_VERSION: u32 = 1;

/// Scoped editable slice of [`AppSettings`] for the unified Settings modal
/// (Basemap, Cache & GPU, and STAC / Cloud tabs).
///
/// Keeping this slice and its merge/validation rules alongside [`AppSettings`]
/// guarantees saving settings can never silently clobber unrelated fields
/// (such as `show_graticule`) or overwrite valid saved values with half-typed
/// invalid inputs while keeping `ui/` free of persistence rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppSettingsDraft {
    pub(crate) active_basemap: BasemapSelection,
    pub(crate) gibs_date: String,
    pub(crate) xyz: XyzSettings,
    pub(crate) disk_cache_max_mb: u64,
    pub(crate) gpu_tile_cache_max_mb: Option<u64>,
    pub(crate) offline_mode: bool,
    pub(crate) stac: StacSettings,
    pub(crate) geocoder: GeocoderSettings,
}

impl AppSettingsDraft {
    pub(crate) fn from_settings(settings: &AppSettings) -> Self {
        Self {
            active_basemap: settings.active_basemap,
            gibs_date: settings.gibs_date.clone(),
            xyz: settings.xyz.clone(),
            disk_cache_max_mb: settings.disk_cache_max_mb,
            gpu_tile_cache_max_mb: settings.gpu_tile_cache_max_mb,
            offline_mode: settings.offline_mode,
            stac: settings.stac.clone(),
            geocoder: settings.geocoder.clone(),
        }
    }

    pub(crate) fn apply_into(&self, target: &mut AppSettings) {
        target.active_basemap = self.active_basemap;
        // Never overwrite a valid persisted GIBS date with a half-typed invalid
        // string when saving unrelated settings (e.g. disk cache cap or Custom XYZ).
        if validate_gibs_date(&self.gibs_date)
            || self.active_basemap == BasemapSelection::NasaGibsViirs
        {
            target.gibs_date = self.gibs_date.clone();
        }
        // Never overwrite valid persisted BYOK XYZ profiles with half-typed
        // invalid URL templates when saving unrelated settings.
        if self.xyz.validation_error().is_none() {
            let mut xyz = self.xyz.clone();
            xyz.normalize();
            target.xyz = xyz;
        }
        target.disk_cache_max_mb = self.disk_cache_max_mb;
        target.gpu_tile_cache_max_mb = self.gpu_tile_cache_max_mb;
        target.offline_mode = self.offline_mode;
        if self.stac.validation_error().is_none() {
            let mut stac = self.stac.clone();
            stac.normalize();
            target.stac = stac;
        }
        if self.geocoder.validation_error().is_none() {
            let mut geocoder = self.geocoder.clone();
            geocoder.normalize();
            target.geocoder = geocoder;
        }
    }
}

fn default_gibs_date() -> String {
    DEFAULT_GIBS_DATE.to_owned()
}

const fn default_disk_cache_max_mb() -> u64 {
    DEFAULT_DISK_CACHE_MAX_MB
}

/// Durable user application settings saved at `StoragePaths::settings_path()`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AppSettings {
    #[serde(deserialize_with = "deserialize_v1_version")]
    pub(super) version: u32,
    #[serde(default, deserialize_with = "deserialize_lossy_str_default")]
    pub(crate) active_basemap: BasemapSelection,
    #[serde(default = "default_gibs_date")]
    pub(crate) gibs_date: String,
    #[serde(default)]
    pub(crate) xyz: XyzSettings,
    #[serde(default = "default_disk_cache_max_mb")]
    pub(crate) disk_cache_max_mb: u64,
    /// Optional user GPU tile cache cap in MiB (`None` = host-RAM-scaled auto cap).
    #[serde(default)]
    pub(crate) gpu_tile_cache_max_mb: Option<u64>,
    #[serde(default = "default_true")]
    pub(crate) show_graticule: bool,
    /// Runtime Offline Mode preference (defers `NetContext` at startup or gates
    /// outgoing HTTP while continuing to serve warm SQLite caches).
    #[serde(default)]
    pub(crate) offline_mode: bool,
    #[serde(default)]
    pub(crate) stac: StacSettings,
    #[serde(default)]
    pub(crate) geocoder: GeocoderSettings,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            version: SETTINGS_SCHEMA_VERSION,
            active_basemap: BasemapSelection::BundledBlueMarble,
            gibs_date: DEFAULT_GIBS_DATE.to_owned(),
            xyz: XyzSettings::default(),
            disk_cache_max_mb: DEFAULT_DISK_CACHE_MAX_MB,
            gpu_tile_cache_max_mb: None,
            show_graticule: true,
            offline_mode: false,
            stac: StacSettings::default(),
            geocoder: GeocoderSettings::default(),
        }
    }
}

impl AppSettings {
    /// Borrow the basemap-specific subset of settings for `TileStreamManager`.
    pub(crate) fn basemap_config(&self) -> BasemapConfigView<'_> {
        BasemapConfigView {
            active_basemap: self.active_basemap,
            gibs_date: &self.gibs_date,
            xyz: &self.xyz,
        }
    }

    /// Clamp numeric settings and sanitize fields loaded from disk.
    pub(super) fn normalize(&mut self) {
        self.version = SETTINGS_SCHEMA_VERSION;
        self.xyz.normalize();
        self.disk_cache_max_mb = self
            .disk_cache_max_mb
            .clamp(MIN_DISK_CACHE_MAX_MB, MAX_DISK_CACHE_MAX_MB);
        self.gpu_tile_cache_max_mb = self
            .gpu_tile_cache_max_mb
            .map(|mb| mb.clamp(MIN_GPU_CACHE_MAX_MB, MAX_GPU_CACHE_MAX_MB));
        let trimmed = self.gibs_date.trim();
        if trimmed.is_empty() {
            self.gibs_date = DEFAULT_GIBS_DATE.to_owned();
        } else if trimmed.len() != self.gibs_date.len() {
            self.gibs_date = trimmed.to_owned();
        }
        self.stac.normalize();
        self.geocoder.normalize();
    }

    /// Optional user GPU tile cache cap override in bytes (`None` = auto
    /// host-RAM budget owned by `SceneState`).
    pub(crate) fn gpu_tile_cache_override_bytes(&self) -> Option<usize> {
        self.gpu_tile_cache_max_mb.map(|mb| {
            usize::try_from(
                mb.clamp(MIN_GPU_CACHE_MAX_MB, MAX_GPU_CACHE_MAX_MB)
                    .saturating_mul(1024 * 1024),
            )
            .unwrap_or(usize::MAX)
        })
    }

    /// Configured disk cache cap in bytes.
    pub(super) fn disk_cache_max_bytes(&self) -> u64 {
        self.disk_cache_max_mb
            .clamp(MIN_DISK_CACHE_MAX_MB, MAX_DISK_CACHE_MAX_MB)
            .saturating_mul(1024 * 1024)
    }

    /// Load settings from `paths.settings_path()`, falling back to defaults if
    /// missing or malformed (backing up corrupt JSON to `settings.json.corrupt`).
    pub(super) fn load_or_default(paths: &StoragePaths) -> Self {
        let mut settings: Self = read_json_or_default_with_backup(&paths.settings_path());
        settings.normalize();
        settings
    }

    /// Persist settings durably via `write_json_durable_private` (`0600` on
    /// Unix so optional Custom XYZ API keys and Custom STAC auth secrets are
    /// owner-readable only).
    pub(super) fn save(&self, paths: &StoragePaths) -> Result<(), StorageError> {
        let mut normalized = self.clone();
        normalized.normalize();
        write_json_durable_private(&paths.settings_path(), &normalized)
    }

    #[cfg(test)]
    pub(crate) fn save_for_test(&self, paths: &StoragePaths) -> Result<(), StorageError> {
        self.save(paths)
    }
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
