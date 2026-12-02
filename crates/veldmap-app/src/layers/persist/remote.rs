//! Shared sanitized remote COG asset persistence fields (`url`, `auth_mode`,
//! `external_bands`, `stac_item_href`, `asset_key`) flattened into
//! [`super::SavedRemoteCogEntry`], [`super::SavedBandAssetSource::Remote`], and
//! [`super::SavedTimelineEpochSource::RemoteSingle`].

use serde::{Deserialize, Serialize};
use veldmap_net::sanitize_url_for_persistence;
use veldmap_raster::ExternalBandMeta;
use veldmap_storage::wire::deserialize_lossy_opt;

use super::super::asset::StacCogAuthMode;

/// Persisted remote COG identity, auth mode, external band metadata, and STAC
/// item-refresh coordinates (never stores query tokens, `user:pass@`, or
/// custom auth headers).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedRemoteAssetRef {
    pub(crate) url: String,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    pub(crate) auth_mode: Option<StacCogAuthMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) external_bands: Vec<ExternalBandMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stac_item_href: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) asset_key: Option<String>,
}

impl Default for SavedRemoteAssetRef {
    fn default() -> Self {
        Self {
            url: String::new(),
            auth_mode: Some(StacCogAuthMode::None),
            external_bands: Vec::new(),
            stac_item_href: None,
            asset_key: None,
        }
    }
}

impl SavedRemoteAssetRef {
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn auth_mode(&self) -> StacCogAuthMode {
        self.auth_mode.unwrap_or(StacCogAuthMode::None)
    }

    pub(crate) fn external_band_metas(&self) -> Vec<ExternalBandMeta> {
        self.external_bands.clone()
    }

    pub(crate) fn stac_item_href(&self) -> Option<&str> {
        self.stac_item_href.as_deref()
    }

    pub(crate) fn asset_key(&self) -> Option<&str> {
        self.asset_key.as_deref()
    }

    pub(super) fn sanitize(&mut self) -> bool {
        let Some(clean) = sanitize_url_for_persistence(&self.url) else {
            return false;
        };
        self.url = clean;
        self.stac_item_href = self
            .stac_item_href
            .as_deref()
            .and_then(sanitize_url_for_persistence);
        for band in &mut self.external_bands {
            *band = band.sanitized();
        }
        true
    }

    pub(super) fn map_auth_mode(
        &mut self,
        map_mode: &mut impl FnMut(&str, StacCogAuthMode) -> StacCogAuthMode,
    ) {
        let next = map_mode(&self.url, self.auth_mode());
        self.auth_mode = Some(next);
    }
}
