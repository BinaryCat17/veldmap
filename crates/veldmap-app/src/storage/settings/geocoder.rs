//! Persistent opt-in online geocoder settings (Nominatim `format=jsonv2`
//! base URL and optional explicit `User-Agent`), disabled by default and
//! hard-blocked in Offline Mode.

use std::fmt;

use serde::{Deserialize, Serialize};
use veldmap_net::{
    DEFAULT_GEOCODE_CACHE_TTL_SECS, DEFAULT_GEOCODE_LIMIT, DEFAULT_GEOCODE_MIN_INTERVAL,
    DEFAULT_NOMINATIM_BASE_URL, GeocodeConfig, is_valid_http_endpoint, is_valid_user_agent,
    sanitize_url_for_display,
};

/// Persistent settings for the strictly opt-in, Enter-only online Nominatim
/// geocoder (Tier 5 of the Local-First Omnibar).
///
/// Custom `Debug` redacts any URL credentials or query parameters embedded in
/// `base_url`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct GeocoderSettings {
    /// Disabled by default (`false`). When disabled, pressing Enter in the
    /// Omnibar never issues online geocode requests.
    pub(crate) enabled: bool,
    /// Nominatim-compatible `format=jsonv2` base URL.
    pub(crate) base_url: String,
    /// Optional custom HTTP `User-Agent` header (empty uses VeldMap's default
    /// compliant `User-Agent`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) user_agent: String,
}

impl fmt::Debug for GeocoderSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeocoderSettings")
            .field("enabled", &self.enabled)
            .field("base_url", &sanitize_url_for_display(&self.base_url))
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

impl Default for GeocoderSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: DEFAULT_NOMINATIM_BASE_URL.to_owned(),
            user_agent: String::new(),
        }
    }
}

impl GeocoderSettings {
    /// Trim persisted strings and restore the default Nominatim endpoint if
    /// left blank (stripping trailing `/` only from the path component so
    /// query-parameter values are preserved intact).
    pub(crate) fn normalize(&mut self) {
        let trimmed = self.base_url.trim();
        let normalized = if trimmed.contains(['?', '#']) {
            trimmed.to_owned()
        } else {
            trimmed.trim_end_matches('/').to_owned()
        };
        if normalized.is_empty() {
            self.base_url = DEFAULT_NOMINATIM_BASE_URL.to_owned();
        } else {
            self.base_url = normalized;
        }
        self.user_agent = self.user_agent.trim().to_owned();
    }

    /// Return a human-readable validation error if the draft endpoint URL or
    /// custom `User-Agent` is malformed.
    pub(crate) fn validation_error(&self) -> Option<String> {
        let url = self.base_url.trim();
        if url.is_empty() {
            if self.enabled {
                return Some("Geocoder base URL must not be empty.".to_owned());
            }
        } else if !is_valid_http_endpoint(url) {
            return Some("Geocoder base URL must be a valid http(s):// endpoint.".to_owned());
        }
        let ua = self.user_agent.trim();
        if !ua.is_empty() && !is_valid_user_agent(ua) {
            return Some(
                "Geocoder User-Agent must be valid ASCII header text (<= 256 B).".to_owned(),
            );
        }
        None
    }

    /// Build a runtime [`GeocodeConfig`] for `veldmap-net::GeocoderClient`.
    pub(crate) fn to_net_config(&self) -> GeocodeConfig {
        let mut cfg = GeocodeConfig {
            enabled: self.enabled,
            base_url: {
                let trimmed = self.base_url.trim();
                if trimmed.is_empty() {
                    DEFAULT_NOMINATIM_BASE_URL.to_owned()
                } else {
                    trimmed.to_owned()
                }
            },
            limit: DEFAULT_GEOCODE_LIMIT,
            min_interval: DEFAULT_GEOCODE_MIN_INTERVAL,
            cache_ttl_secs: DEFAULT_GEOCODE_CACHE_TTL_SECS,
            ..GeocodeConfig::default()
        };
        let ua = self.user_agent.trim();
        if !ua.is_empty() {
            cfg.user_agent = ua.to_owned();
        }
        cfg
    }
}
