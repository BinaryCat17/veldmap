//! Persisted planetary basemap selection, named BYOK Custom XYZ / TMS
//! profiles (stored privately in `0600` `settings.json`), origin-fenced
//! API-key resolution, and UI-safe validators.

use std::fmt;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use veldmap_net::{
    CUSTOM_MAX_LEVEL_MAX, CUSTOM_MAX_LEVEL_MIN, CustomBasemapConfig, same_xyz_template_origin,
};

use super::{ProfileCollection, SettingsProfile};

/// Allowed slider range for Custom XYZ / TMS maximum zoom levels.
pub(crate) const CUSTOM_MAX_LEVEL_RANGE: RangeInclusive<u8> =
    CUSTOM_MAX_LEVEL_MIN..=CUSTOM_MAX_LEVEL_MAX;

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

    /// Full human-readable label for basemap dropdown menus and settings UI
    /// (explicitly noting Non-Commercial license terms where applicable).
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::BundledBlueMarble => "Blue Marble (Offline)",
            Self::NasaGibsBlueMarble => "NASA GIBS Relief",
            Self::NasaGibsViirs => "NASA GIBS Daily (VIIRS)",
            Self::EoxSentinel2Cloudless => "EOX Sentinel-2 Cloudless (Non-Commercial)",
            Self::CustomXyz => "Custom Tile Layer",
            Self::EllipsoidOnly => "Ellipsoid-only",
        }
    }

    /// Compact single-line label for closed dropdown trigger buttons, matching
    /// [`Self::label`] verbatim except omitting the parenthetical license note
    /// so narrow drawers never clip.
    pub(crate) const fn short_label(self) -> &'static str {
        match self {
            Self::EoxSentinel2Cloudless => "EOX Sentinel-2 Cloudless",
            other => other.label(),
        }
    }

    /// Ultra-compact pill name for the collapsed-Layers bottom StatusBar trigger
    /// (e.g., `"Base: EOX ▾"`).
    pub(crate) const fn status_bar_label(self) -> &'static str {
        match self {
            Self::BundledBlueMarble => "Blue Marble",
            Self::NasaGibsBlueMarble => "NASA Relief",
            Self::NasaGibsViirs => "VIIRS Daily",
            Self::EoxSentinel2Cloudless => "EOX",
            Self::CustomXyz => "Custom XYZ",
            Self::EllipsoidOnly => "Ellipsoid",
        }
    }

    /// Detailed attribution / license hover tooltip for basemap selectors.
    pub(crate) const fn tooltip(self) -> &'static str {
        match self {
            Self::BundledBlueMarble => "Bundled offline NASA Blue Marble Next Generation",
            Self::NasaGibsBlueMarble => "Live NASA GIBS Blue Marble Shaded Relief + Bathymetry",
            Self::NasaGibsViirs => "Live daily NASA GIBS VIIRS True Color (dated)",
            Self::EoxSentinel2Cloudless => {
                "Live EOX Sentinel-2 Cloudless (CC BY-NC-SA 4.0 Non-Commercial)"
            }
            Self::CustomXyz => "User-configured Custom Tile Layer (XYZ / TMS)",
            Self::EllipsoidOnly => "Untextured WGS84 reference ellipsoid",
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

impl SettingsProfile for XyzProfile {
    const DEFAULT_NAME_PREFIX: &'static str = "Custom XYZ";
    const COLLECTION_DEBUG_NAME: &'static str = "XyzSettings";

    fn name(&self) -> &str {
        &self.name
    }

    fn set_name(&mut self, name: String) {
        self.name = name;
    }

    fn normalize(&mut self, fallback_index: usize) {
        XyzProfile::normalize(self, fallback_index);
    }

    fn is_configured(&self) -> bool {
        XyzProfile::is_configured(self)
    }

    fn validation_error(&self) -> Option<String> {
        XyzProfile::validation_error(self)
    }
}

/// Persisted named BYOK Custom XYZ / TMS profiles mirroring
/// [`super::StacSettings`].
pub(crate) type XyzSettings = ProfileCollection<XyzProfile>;

impl XyzSettings {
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
        self.find_matching_configured(|p| same_xyz_template_origin(url_template, &p.url_template))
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
    pub(crate) xyz: &'a XyzSettings,
}
