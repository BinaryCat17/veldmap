//! Persisted planetary basemap selection, NASA GIBS date, named BYOK Custom
//! XYZ / TMS profiles (stored privately in `0600` `settings.json`), origin-
//! fenced API-key resolution, and UI-safe validators.

use std::fmt;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use veldmap_net::{
    CUSTOM_MAX_LEVEL_MAX, CUSTOM_MAX_LEVEL_MIN, CustomBasemapConfig, is_valid_gibs_date,
    same_xyz_template_origin,
};

/// Allowed slider range for Custom XYZ / TMS maximum zoom levels.
pub(crate) const CUSTOM_MAX_LEVEL_RANGE: RangeInclusive<u8> =
    CUSTOM_MAX_LEVEL_MIN..=CUSTOM_MAX_LEVEL_MAX;

/// Maximum number of named BYOK Custom XYZ / TMS profiles persisted in
/// `settings.json`.
const MAX_XYZ_PROFILES: usize = 16;

/// Default explicit UTC date (`YYYY-MM-DD`) for NASA GIBS daily reflectance
/// layers.
pub(super) const DEFAULT_GIBS_DATE: &str = "2024-07-01";

/// Validate an explicit `YYYY-MM-DD` UTC date string for NASA GIBS daily layers.
pub(crate) fn validate_gibs_date(date: &str) -> bool {
    is_valid_gibs_date(date.trim())
}

/// Validate a user-supplied Custom XYZ / TMS URL template without exposing
/// `veldmap-net` directly to UI widgets.
pub(crate) fn validate_custom_url_template(template: &str) -> Result<(), String> {
    veldmap_net::validate_custom_url_template(template)
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// Active planetary basemap selection persisted across sessions.
///
/// Unknown string variants encountered when loading settings written by a newer
/// version fall back to [`Self::BundledBlueMarble`] with a warning instead of
/// discarding the entire `settings.json` file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BasemapSelection {
    /// Bundled public-domain NASA Blue Marble (`z = 0..3` Geodetic + `z = 0` PolarCap).
    #[default]
    BundledBlueMarble,
    /// Live NASA GIBS Blue Marble Shaded Relief + Bathymetry (`GoogleMapsCompatible_Level8`).
    NasaGibsBlueMarble,
    /// Live NASA GIBS VIIRS SNPP Corrected Reflectance True Color (`GoogleMapsCompatible_Level9`, dated).
    NasaGibsViirs,
    /// Live EOX Sentinel-2 Cloudless (`WebMercator`, CC BY-NC-SA 4.0 Non-Commercial, `max_level = 14`).
    EoxSentinel2Cloudless,
    /// User-supplied Custom XYZ or TMS tile template (active profile from [`XyzSettings`]).
    CustomXyz,
    /// Untextured WGS84 ellipsoid rendered through the exact same quadtree.
    EllipsoidOnly,
}

impl BasemapSelection {
    /// All selectable basemap presets in toolbar display order.
    pub(crate) const ALL: [Self; 6] = [
        Self::BundledBlueMarble,
        Self::NasaGibsBlueMarble,
        Self::NasaGibsViirs,
        Self::EoxSentinel2Cloudless,
        Self::CustomXyz,
        Self::EllipsoidOnly,
    ];

    /// Short human-readable label for toolbar dropdowns and settings UI.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::BundledBlueMarble => "Offline Blue Marble",
            Self::NasaGibsBlueMarble => "NASA GIBS Blue Marble",
            Self::NasaGibsViirs => "NASA GIBS VIIRS True Color",
            Self::EoxSentinel2Cloudless => "EOX Sentinel-2 Cloudless (Non-Commercial)",
            Self::CustomXyz => "Custom XYZ / TMS",
            Self::EllipsoidOnly => "Ellipsoid-only",
        }
    }

    /// Whether this selection streams tiles over HTTP(S).
    pub(crate) const fn is_live(self) -> bool {
        matches!(
            self,
            Self::NasaGibsBlueMarble
                | Self::NasaGibsViirs
                | Self::EoxSentinel2Cloudless
                | Self::CustomXyz
        )
    }
}

/// Named BYOK Custom XYZ / TMS profile persisted privately inside `0600`
/// `settings.json` (used for both Pass-1 Custom XYZ basemaps and Pass-2
/// transparent XYZ overlays).
///
/// Secrets and URL credentials/query parameters are redacted in `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct XyzProfile {
    pub(crate) name: String,
    pub(crate) url_template: String,
    pub(crate) api_key: String,
    pub(crate) tms_flip_y: bool,
    pub(crate) max_level: u8,
    pub(crate) attribution: String,
}

impl Default for XyzProfile {
    fn default() -> Self {
        Self {
            name: "Custom XYZ".to_owned(),
            url_template: String::new(),
            api_key: String::new(),
            tms_flip_y: false,
            max_level: 14,
            attribution: String::new(),
        }
    }
}

impl XyzProfile {
    /// Normalize name, whitespace, and zoom bounds.
    pub(crate) fn normalize(&mut self, fallback_index: usize) {
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() {
            self.name = format!("Custom XYZ {}", fallback_index + 1);
        }
        self.url_template = self.url_template.trim().to_owned();
        self.api_key = self.api_key.trim().to_owned();
        self.attribution = self.attribution.trim().to_owned();
        self.max_level = self
            .max_level
            .clamp(CUSTOM_MAX_LEVEL_MIN, CUSTOM_MAX_LEVEL_MAX);
    }

    /// Whether this profile has a non-empty URL template.
    pub(crate) fn is_configured(&self) -> bool {
        !self.url_template.trim().is_empty()
    }

    /// Validate `url_template` when non-empty, returning a user-facing error.
    pub(crate) fn validation_error(&self) -> Option<String> {
        if !self.is_configured() {
            return None;
        }
        validate_custom_url_template(&self.url_template)
            .err()
            .map(|err| format!("Profile '{}': {err}", self.name))
    }

    /// Borrow fields as a `veldmap-net` [`CustomBasemapConfig`].
    pub(crate) fn as_net_config(&self) -> CustomBasemapConfig<'_> {
        CustomBasemapConfig {
            name: &self.name,
            url_template: &self.url_template,
            api_key: &self.api_key,
            tms_flip_y: self.tms_flip_y,
            max_level: self.max_level,
            attribution: &self.attribution,
        }
    }
}

impl fmt::Debug for XyzProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.as_net_config(), f)
    }
}

/// Persisted named BYOK Custom XYZ / TMS profiles mirroring
/// [`super::StacSettings`].
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct XyzSettings {
    pub(crate) profiles: Vec<XyzProfile>,
    pub(crate) active_profile: usize,
}

impl XyzSettings {
    #[cfg(test)]
    pub(crate) fn from_single_profile(mut profile: XyzProfile) -> Self {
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
        self.profiles.truncate(MAX_XYZ_PROFILES);
        for (idx, profile) in self.profiles.iter_mut().enumerate() {
            profile.normalize(idx);
        }
        self.clamp_active_profile();
    }

    /// Borrow the active Custom XYZ profile (used for Pass-1 `CustomXyz`
    /// basemaps and highlighted in the Settings modal).
    pub(crate) fn active_profile(&self) -> Option<&XyzProfile> {
        self.profiles
            .get(self.active_profile)
            .or_else(|| self.profiles.first())
    }

    /// Ensure at least one editable profile exists and return a mutable
    /// reference to the active profile.
    pub(crate) fn ensure_active_profile_mut(&mut self) -> &mut XyzProfile {
        if self.profiles.is_empty() {
            self.profiles.push(XyzProfile::default());
        }
        self.clamp_active_profile();
        &mut self.profiles[self.active_profile]
    }

    /// Add a new empty named BYOK XYZ profile (up to `MAX_XYZ_PROFILES`) and
    /// select it.
    pub(crate) fn add_profile(&mut self) -> bool {
        if self.profiles.len() >= MAX_XYZ_PROFILES {
            return false;
        }
        let mut next_num = 1usize;
        while self
            .profiles
            .iter()
            .any(|p| p.name.trim() == format!("Custom XYZ {next_num}"))
        {
            next_num += 1;
        }
        self.profiles.push(XyzProfile {
            name: format!("Custom XYZ {next_num}"),
            ..XyzProfile::default()
        });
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

    /// Find a configured profile by exact trimmed name.
    pub(crate) fn profile_by_name(&self, name: &str) -> Option<&XyzProfile> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.profiles.iter().find(|p| p.name.trim() == trimmed)
    }

    /// Find the first configured profile whose template origin covers every
    /// host reachable by `url_template` (checking `active_profile` first).
    pub(crate) fn profile_matching_origin(&self, url_template: &str) -> Option<&XyzProfile> {
        if let Some(active) = self.active_profile()
            && active.is_configured()
            && same_xyz_template_origin(url_template, &active.url_template)
        {
            return Some(active);
        }
        self.profiles
            .iter()
            .find(|p| p.is_configured() && same_xyz_template_origin(url_template, &p.url_template))
    }

    /// Return names of all configured profiles with valid URL templates (for
    /// Layers UI quick-add Pass-2 overlay menus).
    pub(crate) fn configured_profile_names(&self) -> Vec<String> {
        self.profiles
            .iter()
            .filter(|p| p.is_configured() && p.validation_error().is_none())
            .map(|p| p.name.clone())
            .collect()
    }

    /// Return the first validation error across all configured profiles.
    pub(crate) fn validation_error(&self) -> Option<String> {
        self.profiles.iter().find_map(XyzProfile::validation_error)
    }
}

impl fmt::Debug for XyzSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XyzSettings")
            .field("active_profile", &self.active_profile)
            .field("profiles", &self.profiles)
            .finish()
    }
}

/// Resolve a private `api_key` from `xyz_settings` (`0600` `settings.json`)
/// for a Pass-2 XYZ overlay URL template and optional `profile_name`, enforcing
/// strict origin fencing so cross-origin templates can never exfiltrate a
/// private API key.
pub(crate) fn resolve_xyz_overlay_api_key<'a>(
    url_template: &str,
    profile_name: Option<&str>,
    xyz_settings: &'a XyzSettings,
) -> &'a str {
    let matched = if let Some(name) = profile_name.map(str::trim).filter(|s| !s.is_empty()) {
        xyz_settings.profile_by_name(name).filter(|p| {
            p.is_configured() && same_xyz_template_origin(url_template, &p.url_template)
        })
    } else {
        xyz_settings.profile_matching_origin(url_template)
    };
    matched.map_or("", |p| p.api_key.trim())
}

/// Fence an imported `.veldmap.json` Pass-2 XYZ overlay's `profile_name`
/// against local `xyz_settings`: clears `profile_name` whenever no local
/// profile with that name shares the overlay template's exact HTTP origin,
/// preventing a later profile edit/rename from escalating into cross-origin
/// API-key attachment across `session.json` restarts.
pub(crate) fn sanitize_imported_xyz_overlay_profile(
    url_template: &str,
    profile_name: &mut Option<String>,
    xyz_settings: &XyzSettings,
) {
    let Some(name) = profile_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        *profile_name = None;
        return;
    };
    let trusted = xyz_settings.profile_by_name(name).is_some_and(|p| {
        p.is_configured() && same_xyz_template_origin(url_template, &p.url_template)
    });
    if !trusted {
        *profile_name = None;
    }
}

/// Borrowed basemap-specific view of [`super::AppSettings`] passed into
/// `TileStreamManager` so the tile-stream coordinator stays decoupled from
/// unrelated UI and cache-budget preferences.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BasemapConfigView<'a> {
    pub(crate) active_basemap: BasemapSelection,
    pub(crate) gibs_date: &'a str,
    pub(crate) xyz: &'a XyzSettings,
}
