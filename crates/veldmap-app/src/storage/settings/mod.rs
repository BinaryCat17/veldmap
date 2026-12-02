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

use std::fmt;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use veldmap_storage::wire::deserialize_lossy_str_default;
use veldmap_storage::{StorageError, StoragePaths, write_json_durable_private};

use crate::layers::default_true;

use super::session::deserialize_v1_version;

use basemap::DEFAULT_GIBS_DATE;
pub(crate) use basemap::{
    BasemapConfigView, BasemapSelection, CUSTOM_MAX_LEVEL_RANGE, XyzProfile, XyzSettings,
    resolve_xyz_overlay_api_key, sanitize_imported_xyz_overlay_profile, validate_gibs_date,
};
pub(crate) use geocoder::GeocoderSettings;
pub(crate) use stac::{StacAuthKind, StacProfile, StacSettings};

/// Maximum number of named profiles persisted inside a [`ProfileCollection`].
const MAX_SETTINGS_PROFILES: usize = 16;

/// Contract implemented by named settings profiles (`XyzProfile`, `StacProfile`)
/// stored inside a normalized [`ProfileCollection`].
pub(crate) trait SettingsProfile: Default {
    /// Prefix used when synthesizing default names (`"<prefix> 1"`, `"<prefix> 2"`, …).
    const DEFAULT_NAME_PREFIX: &'static str;
    /// Struct name emitted by the redacting [`fmt::Debug`] impl of [`ProfileCollection`].
    const COLLECTION_DEBUG_NAME: &'static str;

    fn name(&self) -> &str;
    fn set_name(&mut self, name: String);
    fn normalize(&mut self, fallback_index: usize);
    fn is_configured(&self) -> bool;
    fn validation_error(&self) -> Option<String>;
}

/// Normalized collection of named settings profiles sharing the exact
/// `settings.json` wire shape (`profiles`, `active_profile`) and redacting
/// `Debug` output across [`XyzSettings`] and [`StacSettings`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ProfileCollection<P> {
    pub(crate) profiles: Vec<P>,
    pub(crate) active_profile: usize,
}

impl<P> Default for ProfileCollection<P> {
    fn default() -> Self {
        Self {
            profiles: Vec::new(),
            active_profile: 0,
        }
    }
}

impl<P: SettingsProfile> ProfileCollection<P> {
    #[cfg(test)]
    pub(crate) fn from_single_profile(mut profile: P) -> Self {
        profile.normalize(0);
        Self {
            profiles: vec![profile],
            active_profile: 0,
        }
    }

    fn clamp_active_profile(&mut self) {
        if self.profiles.is_empty() {
            self.active_profile = 0;
        } else if self.active_profile >= self.profiles.len() {
            self.active_profile = self.profiles.len() - 1;
        }
    }

    /// Cap `profiles`, normalize each entry, and clamp `active_profile`.
    pub(crate) fn normalize(&mut self) {
        self.profiles.truncate(MAX_SETTINGS_PROFILES);
        for (idx, profile) in self.profiles.iter_mut().enumerate() {
            profile.normalize(idx);
        }
        self.clamp_active_profile();
    }

    /// Borrow the active profile (falling back to the first profile when
    /// `active_profile` is out of bounds).
    pub(crate) fn active_profile(&self) -> Option<&P> {
        self.profiles
            .get(self.active_profile)
            .or_else(|| self.profiles.first())
    }

    /// Ensure at least one editable profile exists and return a mutable
    /// reference to the active profile.
    pub(crate) fn ensure_active_profile_mut(&mut self) -> &mut P {
        if self.profiles.is_empty() {
            self.profiles.push(P::default());
        }
        self.clamp_active_profile();
        &mut self.profiles[self.active_profile]
    }

    /// Add a new empty named profile (up to `MAX_SETTINGS_PROFILES`) and select it.
    pub(crate) fn add_profile(&mut self) -> bool {
        if self.profiles.len() >= MAX_SETTINGS_PROFILES {
            return false;
        }
        let mut next_num = 1usize;
        while self
            .profiles
            .iter()
            .any(|p| p.name().trim() == format!("{} {next_num}", P::DEFAULT_NAME_PREFIX))
        {
            next_num += 1;
        }
        let mut profile = P::default();
        profile.set_name(format!("{} {next_num}", P::DEFAULT_NAME_PREFIX));
        self.profiles.push(profile);
        self.active_profile = self.profiles.len() - 1;
        true
    }

    /// Remove the currently selected profile, keeping `active_profile` valid.
    pub(crate) fn remove_active_profile(&mut self) -> bool {
        if self.profiles.is_empty() {
            return false;
        }
        let idx = self.active_profile.min(self.profiles.len() - 1);
        self.profiles.remove(idx);
        self.clamp_active_profile();
        true
    }

    /// Find the first configured profile matching `predicate`, checking
    /// `active_profile` first.
    pub(super) fn find_matching_configured(&self, predicate: impl Fn(&P) -> bool) -> Option<&P> {
        if let Some(active) = self.active_profile()
            && active.is_configured()
            && predicate(active)
        {
            return Some(active);
        }
        self.profiles
            .iter()
            .find(|p| p.is_configured() && predicate(p))
    }

    /// Return the first validation error across all configured profiles.
    pub(crate) fn validation_error(&self) -> Option<String> {
        self.profiles.iter().find_map(P::validation_error)
    }
}

impl<P: SettingsProfile + fmt::Debug> fmt::Debug for ProfileCollection<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(P::COLLECTION_DEBUG_NAME)
            .field("active_profile", &self.active_profile)
            .field("profiles", &self.profiles)
            .finish()
    }
}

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
    pub(crate) fallback_font_path: String,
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
            fallback_font_path: settings
                .fallback_font_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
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
        let trimmed_font = self.fallback_font_path.trim();
        target.fallback_font_path = (!trimmed_font.is_empty()).then(|| PathBuf::from(trimmed_font));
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
    /// Optional user-supplied TrueType/OpenType/TTC fallback font file path
    /// (for CJK / Indic scripts in both UI and off-thread PNG map exports).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fallback_font_path: Option<PathBuf>,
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
            fallback_font_path: None,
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
        self.fallback_font_path = self.fallback_font_path.take().and_then(|p| {
            let trimmed = p.to_string_lossy();
            let trimmed = trimmed.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        });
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

    /// Load settings from `paths.settings_path()`, backing up corrupt JSON to
    /// `settings.json.corrupt` while leaving newer-schema files untouched.
    pub(super) fn load_or_default_checked(
        paths: &StoragePaths,
    ) -> veldmap_storage::VersionedJsonLoad<Self> {
        let mut loaded: veldmap_storage::VersionedJsonLoad<Self> =
            veldmap_storage::read_versioned_json_or_default_with_backup(
                &paths.settings_path(),
                SETTINGS_SCHEMA_VERSION,
            );
        loaded.value.normalize();
        loaded
    }

    /// Load settings from `paths.settings_path()`, falling back to defaults if
    /// missing or malformed (backing up corrupt JSON to `settings.json.corrupt`).
    #[cfg(test)]
    pub(super) fn load_or_default(paths: &StoragePaths) -> Self {
        Self::load_or_default_checked(paths).value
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
