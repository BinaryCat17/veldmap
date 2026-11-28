//! Persisted named Custom STAC API profiles, authentication schemes, and
//! transparent legacy v0.5 single-endpoint migration.

use std::fmt;

use serde::{Deserialize, Serialize};
use veldmap_net::{
    StacAuth, StacCatalogConfig, is_valid_custom_header_name, is_valid_http_endpoint,
    sanitize_url_for_display,
};

use super::super::wire::deserialize_lossy_default;

/// Maximum number of named Custom STAC profiles persisted in `settings.json`.
const MAX_STAC_PROFILES: usize = 16;

/// Authentication mechanism for custom STAC API catalogs and their COG assets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StacAuthKind {
    #[default]
    None,
    Bearer,
    ApiKey,
    SasQuery,
}

impl StacAuthKind {
    pub(crate) const ALL: [Self; 4] = [Self::None, Self::Bearer, Self::ApiKey, Self::SasQuery];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::None => "None (Public)",
            Self::Bearer => "Bearer Token",
            Self::ApiKey => "API Key Header",
            Self::SasQuery => "SAS Query Token",
        }
    }
}

/// Single named Custom STAC API profile (endpoint, default collection, and
/// optional authentication credentials). Secrets and URL credentials/query
/// parameters are redacted in `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct StacProfile {
    pub(crate) name: String,
    pub(crate) endpoint: String,
    pub(crate) collection: String,
    #[serde(deserialize_with = "deserialize_lossy_default")]
    pub(crate) auth_kind: StacAuthKind,
    pub(crate) auth_header_name: String,
    pub(crate) auth_secret: String,
}

impl Default for StacProfile {
    fn default() -> Self {
        Self {
            name: "Custom STAC".to_owned(),
            endpoint: String::new(),
            collection: String::new(),
            auth_kind: StacAuthKind::None,
            auth_header_name: "x-api-key".to_owned(),
            auth_secret: String::new(),
        }
    }
}

impl StacProfile {
    /// Switch the authentication mode, scrubbing any previous secret whenever
    /// the mode changes so credentials never leak across auth schemes.
    pub(crate) fn set_auth_kind(&mut self, kind: StacAuthKind) {
        if self.auth_kind != kind {
            self.auth_kind = kind;
            self.auth_secret.clear();
        }
    }

    pub(crate) fn normalize(&mut self, fallback_index: usize) {
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() {
            self.name = format!("Custom Profile {}", fallback_index + 1);
        }
        self.endpoint = self.endpoint.trim().to_owned();
        self.collection = self.collection.trim().to_owned();
        self.auth_header_name = self.auth_header_name.trim().to_owned();
        if self.auth_kind == StacAuthKind::None {
            self.auth_secret.clear();
        } else {
            self.auth_secret = self.auth_secret.trim().to_owned();
        }
    }

    pub(crate) fn is_configured(&self) -> bool {
        !self.endpoint.trim().is_empty()
    }

    pub(crate) fn validation_error(&self) -> Option<String> {
        let ep = self.endpoint.trim();
        if !ep.is_empty() && !is_valid_http_endpoint(ep) {
            return Some(format!(
                "Profile '{}': STAC API URL must be a valid http:// or https:// URL.",
                self.name
            ));
        }
        if self.auth_kind == StacAuthKind::ApiKey {
            let hdr = self.auth_header_name.trim();
            if hdr.is_empty() || !is_valid_custom_header_name(hdr) {
                return Some(format!(
                    "Profile '{}': API key header name must be a valid non-protocol HTTP header (e.g. x-api-key).",
                    self.name
                ));
            }
        }
        None
    }

    pub(crate) fn to_stac_auth(&self) -> StacAuth {
        let secret = self.auth_secret.trim();
        if secret.is_empty() {
            return StacAuth::None;
        }
        match self.auth_kind {
            StacAuthKind::None => StacAuth::None,
            StacAuthKind::Bearer => StacAuth::Bearer(secret.to_owned()),
            StacAuthKind::ApiKey => StacAuth::ApiKey {
                header_name: self.auth_header_name.trim().to_owned(),
                value: secret.to_owned(),
            },
            StacAuthKind::SasQuery => StacAuth::SasQuery(secret.to_owned()),
        }
    }

    pub(crate) fn to_catalog_config(&self) -> StacCatalogConfig {
        StacCatalogConfig {
            endpoint: self.endpoint.trim().to_owned(),
            collection: self.collection.trim().to_owned(),
            auth: self.to_stac_auth(),
        }
    }
}

impl fmt::Debug for StacProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secret_label = if self.auth_secret.trim().is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        f.debug_struct("StacProfile")
            .field("name", &self.name)
            .field("endpoint", &sanitize_url_for_display(&self.endpoint))
            .field("collection", &self.collection)
            .field("auth_kind", &self.auth_kind)
            .field("auth_header_name", &self.auth_header_name)
            .field("auth_secret", &secret_label)
            .finish()
    }
}

/// Deserialization wire proxy for [`StacSettings`] that transparently migrates
/// legacy v0.5 single-endpoint flat fields into `profiles[0]` once on load.
#[derive(Deserialize)]
#[serde(default)]
struct StacSettingsWire {
    profiles: Vec<StacProfile>,
    active_profile: usize,
    #[serde(rename = "custom_endpoint")]
    legacy_custom_endpoint: String,
    #[serde(rename = "custom_collection")]
    legacy_custom_collection: String,
    #[serde(rename = "auth_kind", deserialize_with = "deserialize_lossy_default")]
    legacy_auth_kind: StacAuthKind,
    #[serde(rename = "auth_header_name")]
    legacy_auth_header_name: String,
    #[serde(rename = "auth_secret")]
    legacy_auth_secret: String,
}

impl Default for StacSettingsWire {
    fn default() -> Self {
        Self {
            profiles: Vec::new(),
            active_profile: 0,
            legacy_custom_endpoint: String::new(),
            legacy_custom_collection: String::new(),
            legacy_auth_kind: StacAuthKind::None,
            legacy_auth_header_name: "x-api-key".to_owned(),
            legacy_auth_secret: String::new(),
        }
    }
}

/// Persisted Custom STAC API profiles and optional authentication settings.
/// Transparently migrates legacy v0.5 single-endpoint fields on load.
/// Secrets and URL credentials/query parameters are redacted in `Debug`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StacSettingsWire")]
pub(crate) struct StacSettings {
    pub(crate) profiles: Vec<StacProfile>,
    pub(crate) active_profile: usize,
}

impl From<StacSettingsWire> for StacSettings {
    fn from(wire: StacSettingsWire) -> Self {
        let mut profiles = wire.profiles;
        let has_legacy = !wire.legacy_custom_endpoint.trim().is_empty()
            || !wire.legacy_custom_collection.trim().is_empty()
            || wire.legacy_auth_kind != StacAuthKind::None
            || !wire.legacy_auth_secret.trim().is_empty();
        if profiles.is_empty() && has_legacy {
            profiles.push(StacProfile {
                name: "Custom STAC".to_owned(),
                endpoint: wire.legacy_custom_endpoint,
                collection: wire.legacy_custom_collection,
                auth_kind: wire.legacy_auth_kind,
                auth_header_name: if wire.legacy_auth_header_name.trim().is_empty() {
                    "x-api-key".to_owned()
                } else {
                    wire.legacy_auth_header_name
                },
                auth_secret: wire.legacy_auth_secret,
            });
        }
        let mut settings = Self {
            profiles,
            active_profile: wire.active_profile,
        };
        settings.normalize();
        settings
    }
}

impl StacSettings {
    #[cfg(test)]
    pub(crate) fn from_single_profile(mut profile: StacProfile) -> Self {
        profile.normalize(0);
        Self {
            profiles: vec![profile],
            active_profile: 0,
        }
    }

    /// Cap `profiles`, trim whitespace, scrub unused secret material, and clamp
    /// `active_profile`.
    pub(crate) fn normalize(&mut self) {
        self.profiles.truncate(MAX_STAC_PROFILES);
        for (idx, profile) in self.profiles.iter_mut().enumerate() {
            profile.normalize(idx);
        }
        if self.profiles.is_empty() {
            self.active_profile = 0;
        } else if self.active_profile >= self.profiles.len() {
            self.active_profile = self.profiles.len() - 1;
        }
    }

    pub(crate) fn active_profile(&self) -> Option<&StacProfile> {
        self.profiles
            .get(self.active_profile)
            .or_else(|| self.profiles.first())
    }

    pub(crate) fn profile(&self, index: usize) -> Option<&StacProfile> {
        self.profiles.get(index)
    }

    /// Ensure at least one editable profile exists (used by the Settings UI)
    /// and return a mutable reference to the active profile.
    pub(crate) fn ensure_active_profile_mut(&mut self) -> &mut StacProfile {
        if self.profiles.is_empty() {
            self.profiles.push(StacProfile::default());
            self.active_profile = 0;
        } else if self.active_profile >= self.profiles.len() {
            self.active_profile = self.profiles.len() - 1;
        }
        &mut self.profiles[self.active_profile]
    }

    /// Add a new empty custom STAC profile (up to `MAX_STAC_PROFILES`) and
    /// select it.
    pub(crate) fn add_profile(&mut self) -> bool {
        if self.profiles.len() >= MAX_STAC_PROFILES {
            return false;
        }
        let mut next_num = 1usize;
        while self
            .profiles
            .iter()
            .any(|p| p.name.trim() == format!("Custom STAC {next_num}"))
        {
            next_num += 1;
        }
        self.profiles.push(StacProfile {
            name: format!("Custom STAC {next_num}"),
            ..StacProfile::default()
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
        if self.profiles.is_empty() {
            self.active_profile = 0;
        } else if self.active_profile >= self.profiles.len() {
            self.active_profile = self.profiles.len() - 1;
        }
        true
    }

    /// Find the first configured profile whose endpoint shares the exact HTTP
    /// origin with `url` (checking `active_profile` first).
    pub(crate) fn profile_matching_origin(&self, url: &str) -> Option<&StacProfile> {
        if let Some(active) = self.active_profile()
            && active.is_configured()
            && veldmap_net::same_http_origin(&active.endpoint, url)
        {
            return Some(active);
        }
        self.profiles
            .iter()
            .find(|p| p.is_configured() && veldmap_net::same_http_origin(&p.endpoint, url))
    }

    /// Return a human-readable validation error if any configured Custom STAC
    /// profile has an invalid endpoint URL or API-key header name.
    pub(crate) fn validation_error(&self) -> Option<String> {
        self.profiles.iter().find_map(StacProfile::validation_error)
    }

    pub(crate) fn to_stac_auth(&self) -> StacAuth {
        self.active_profile()
            .map_or(StacAuth::None, StacProfile::to_stac_auth)
    }
}

impl fmt::Debug for StacSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StacSettings")
            .field("active_profile", &self.active_profile)
            .field("profiles", &self.profiles)
            .finish()
    }
}
