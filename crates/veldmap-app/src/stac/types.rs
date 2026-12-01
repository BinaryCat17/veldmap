//! UI-safe STAC catalog presets, server-side sort options, profile views, and
//! search-request DTOs shared between `ui::stac` and [`super::StacSession`].

use std::sync::OnceLock;

use veldmap_core::domain::{SensorProfile, builtin_sensor_profiles_ref};
use veldmap_net::{StacAuth, StacCatalogConfig, StacSearchQuery, StacSortBy};

use crate::storage::settings::StacSettings;

use super::aoi::AoiState;

/// Read-only UI summary of one configured Custom STAC profile (never exposes
/// credentials).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StacProfileView {
    pub(crate) index: usize,
    pub(crate) name: String,
    pub(crate) default_collection: String,
    pub(crate) configured: bool,
}

/// UI-safe server-side sort selector for STAC `/search` `sortby` (decoupling
/// `ui::stac` from `veldmap-net`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StacSortOption {
    #[default]
    Default,
    Newest,
    LeastCloud,
}

impl StacSortOption {
    pub(crate) const ALL: [Self; 3] = [Self::Default, Self::Newest, Self::LeastCloud];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Default => "Catalog Default",
            Self::Newest => "Newest First",
            Self::LeastCloud => "Lowest Cloud %",
        }
    }

    const fn to_net_sort(self) -> Option<StacSortBy> {
        match self {
            Self::Default => None,
            Self::Newest => Some(StacSortBy::Newest),
            Self::LeastCloud => Some(StacSortBy::LeastCloud),
        }
    }
}

/// Selectable STAC catalog preset inside the Cloud / STAC panel.
///
/// Built-in zero-auth presets are derived directly from
/// [`builtin_sensor_profiles_ref`] filtered by [`SensorProfile::zero_auth_public`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StacCatalogPreset {
    Builtin(&'static str),
    CustomProfile(usize),
}

impl Default for StacCatalogPreset {
    fn default() -> Self {
        Self::builtin_presets()
            .first()
            .copied()
            .unwrap_or(Self::CustomProfile(0))
    }
}

impl StacCatalogPreset {
    /// Cached slice of zero-auth public built-in STAC presets derived from
    /// [`builtin_sensor_profiles_ref`].
    pub(crate) fn builtin_presets() -> &'static [Self] {
        static PRESETS: OnceLock<Vec<StacCatalogPreset>> = OnceLock::new();
        PRESETS.get_or_init(|| {
            builtin_sensor_profiles_ref()
                .iter()
                .filter(|p| {
                    p.zero_auth_public && p.endpoint_url.is_some() && p.collection_id.is_some()
                })
                .map(|p| Self::Builtin(p.id.as_str()))
                .collect()
        })
    }

    fn sensor_profile(self) -> Option<&'static SensorProfile> {
        let Self::Builtin(id) = self else {
            return None;
        };
        builtin_sensor_profiles_ref().iter().find(|p| p.id == id)
    }

    pub(crate) fn builtin_label(self) -> String {
        match self.sensor_profile() {
            Some(p) => format!("{} (Zero-Auth)", p.name),
            None => "Custom STAC Profile".to_owned(),
        }
    }

    pub(crate) fn default_collection(self) -> &'static str {
        self.sensor_profile()
            .and_then(|p| p.collection_id.as_deref())
            .unwrap_or("")
    }

    pub(crate) const fn is_custom(self) -> bool {
        matches!(self, Self::CustomProfile(_))
    }

    /// Return whether date-range and cloud-cover filters apply to this preset
    /// (false for static global elevation mosaics such as COP-DEM GLO-30).
    pub(crate) fn supports_temporal_and_cloud_filters(self) -> bool {
        match self {
            Self::Builtin(_) => self.sensor_profile().is_some_and(|p| p.supports_temporal),
            Self::CustomProfile(_) => true,
        }
    }

    pub(super) fn to_catalog_config(
        self,
        collection_override: &str,
        stac_settings: &StacSettings,
    ) -> Result<StacCatalogConfig, String> {
        let mut cfg = match self {
            Self::Builtin(id) => {
                let Some(profile) = self.sensor_profile() else {
                    return Err(format!("Unknown built-in STAC sensor profile '{id}'."));
                };
                let Some(endpoint) = profile.endpoint_url.as_deref() else {
                    return Err(format!(
                        "Built-in sensor profile '{}' has no STAC endpoint.",
                        profile.name
                    ));
                };
                StacCatalogConfig {
                    endpoint: endpoint.to_owned(),
                    collection: profile.collection_id.clone().unwrap_or_default(),
                    auth: StacAuth::None,
                }
            }
            Self::CustomProfile(idx) => {
                let Some(profile) = stac_settings
                    .profile(idx)
                    .or_else(|| stac_settings.active_profile())
                else {
                    return Err(
                        "No Custom STAC profile configured in Settings → STAC / Cloud.".to_owned(),
                    );
                };
                profile.to_catalog_config()
            }
        };
        let ov = collection_override.trim();
        if !ov.is_empty() {
            cfg.collection = ov.to_owned();
        }
        Ok(cfg)
    }

    /// Build a [`StacSearchQuery`] honoring preset-specific filter rules.
    ///
    /// Uses native STAC `"bbox"` when the AOI originated from a bounding box
    /// (avoiding OGC touching-polygon issues and spherical geodesic bow on wide
    /// boxes), and `"intersects"` for drawn/imported arbitrary geometries.
    pub(super) fn build_search_query(
        self,
        aoi: &AoiState,
        request: &StacSearchRequest,
    ) -> StacSearchQuery {
        let dt = request.datetime_input.trim();
        let temporal = self.supports_temporal_and_cloud_filters();
        let (bbox, intersects) = match aoi.query_bbox() {
            Some(b) => (Some(b), None),
            None => (None, aoi.geometry().cloned()),
        };
        StacSearchQuery {
            bbox,
            intersects,
            datetime: (temporal && !dt.is_empty()).then(|| dt.to_owned()),
            max_cloud_cover: (temporal && request.filter_clouds).then_some(request.max_cloud_cover),
            sort_by: temporal.then(|| request.sort_by.to_net_sort()).flatten(),
            limit: request.limit,
            ..StacSearchQuery::default()
        }
    }
}

/// Search parameters emitted by the Cloud / STAC UI form so
/// [`super::StacSession`] constructs [`StacSearchQuery`] from its own canonical
/// AOI inside `crate::stac`.
#[derive(Clone, Debug)]
pub(crate) struct StacSearchRequest {
    pub(crate) preset: StacCatalogPreset,
    pub(crate) collection_override: String,
    pub(crate) datetime_input: String,
    pub(crate) filter_clouds: bool,
    pub(crate) max_cloud_cover: f32,
    pub(crate) sort_by: StacSortOption,
    pub(crate) limit: usize,
}
