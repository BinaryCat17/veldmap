//! Shared sanitized remote COG asset persistence fields (`url`, `auth_mode`,
//! `external_bands`, `stac_item_href`, `asset_key`) flattened into
//! [`super::SavedRemoteCogEntry`], [`super::SavedBandAssetSource::Remote`], and
//! [`super::SavedTimelineEpochSource::RemoteSingle`].

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use veldmap_net::sanitize_url_for_persistence;
use veldmap_raster::ExternalBandMeta;
use veldmap_storage::wire::deserialize_lossy_opt;

use super::super::asset::StacCogAuthMode;

mod serde_external_bands {
    use super::*;

    #[derive(Default, Serialize, Deserialize)]
    #[serde(default)]
    struct Wire {
        #[serde(skip_serializing_if = "Option::is_none")]
        scale: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        offset: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        nodata: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        unit: Option<String>,
    }

    pub(super) fn serialize<S: Serializer>(
        bands: &[ExternalBandMeta],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let wires: Vec<Wire> = bands
            .iter()
            .map(|m| Wire {
                scale: m.scale.filter(|v| v.is_finite()),
                offset: m.offset.filter(|v| v.is_finite()),
                nodata: m.nodata.filter(|v| v.is_finite()),
                unit: m.unit.clone(),
            })
            .collect();
        wires.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<ExternalBandMeta>, D::Error> {
        let wires = Vec::<Wire>::deserialize(deserializer)?;
        Ok(wires
            .into_iter()
            .map(|m| ExternalBandMeta {
                scale: m.scale.filter(|v| v.is_finite()),
                offset: m.offset.filter(|v| v.is_finite()),
                nodata: m.nodata.filter(|v| v.is_finite()),
                unit: m.unit,
            })
            .collect())
    }
}

/// Persisted remote COG identity, auth mode, external band metadata, and STAC
/// item-refresh coordinates (never stores query tokens, `user:pass@`, or
/// custom auth headers).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedRemoteAssetRef {
    pub(crate) url: String,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    pub(crate) auth_mode: Option<StacCogAuthMode>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        with = "serde_external_bands"
    )]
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
            band.scale = band.scale.filter(|v| v.is_finite());
            band.offset = band.offset.filter(|v| v.is_finite());
            band.nodata = band.nodata.filter(|v| v.is_finite());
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
