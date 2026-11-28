//! Shared sanitized remote COG asset persistence fields (`url`, `auth_mode`,
//! `external_bands`, `stac_item_href`, `asset_key`) flattened into
//! [`super::SavedRemoteCogEntry`], [`super::SavedBandAssetSource::Remote`], and
//! [`super::SavedTimelineEpochSource::RemoteSingle`].

use serde::{Deserialize, Serialize};
use veldmap_net::sanitize_url_for_persistence;
use veldmap_raster::ExternalBandMeta;

use crate::layers::StacCogAuthMode;

use super::super::wire::{SavedExternalBandMeta, WireStacCogAuthMode, deserialize_lossy_opt};

/// Persisted remote COG identity, auth mode, external band metadata, and STAC
/// item-refresh coordinates (never stores query tokens, `user:pass@`, or
/// custom auth headers).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedRemoteAssetRef {
    url: String,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    auth_mode: Option<WireStacCogAuthMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    external_bands: Vec<SavedExternalBandMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stac_item_href: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asset_key: Option<String>,
}

impl Default for SavedRemoteAssetRef {
    fn default() -> Self {
        Self {
            url: String::new(),
            auth_mode: Some(WireStacCogAuthMode::None),
            external_bands: Vec::new(),
            stac_item_href: None,
            asset_key: None,
        }
    }
}

impl SavedRemoteAssetRef {
    pub(super) fn from_persist_parts(
        url: String,
        auth_mode: StacCogAuthMode,
        external_bands: &[ExternalBandMeta],
        stac_item_href: Option<String>,
        asset_key: Option<String>,
    ) -> Self {
        Self {
            url,
            auth_mode: Some(WireStacCogAuthMode::from(auth_mode)),
            external_bands: external_bands
                .iter()
                .map(SavedExternalBandMeta::from)
                .collect(),
            stac_item_href,
            asset_key,
        }
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn auth_mode(&self) -> StacCogAuthMode {
        self.auth_mode
            .map_or(StacCogAuthMode::None, StacCogAuthMode::from)
    }

    pub(crate) fn external_band_metas(&self) -> Vec<ExternalBandMeta> {
        self.external_bands
            .iter()
            .map(ExternalBandMeta::from)
            .collect()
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
        true
    }

    pub(super) fn map_auth_mode(
        &mut self,
        map_mode: &mut impl FnMut(&str, StacCogAuthMode) -> StacCogAuthMode,
    ) {
        let next = map_mode(&self.url, self.auth_mode());
        self.auth_mode = Some(WireStacCogAuthMode::from(next));
    }
}
