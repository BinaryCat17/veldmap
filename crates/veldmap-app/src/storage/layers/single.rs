//! Persisted single-raster entries (`SavedLocalRasterEntry` and
//! `SavedRemoteCogEntry`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::clamp_opacity;
#[cfg(test)]
use crate::layers::StacCogAuthMode;
use crate::layers::{CrsOverride, LayerStyleSpec, RemoteAssetPersistInfo};

use super::super::wire::{SavedCrsOverride, SavedLayerStyle};
use super::remote::SavedRemoteAssetRef;
use super::{default_one_f32, default_true};

/// Saved local single-raster entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedLocalRasterEntry {
    pub(crate) path: PathBuf,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) crs_override: Option<SavedCrsOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) style: Option<SavedLayerStyle>,
}

impl Default for SavedLocalRasterEntry {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            visible: true,
            opacity: 1.0,
            crs_override: None,
            style: None,
        }
    }
}

impl SavedLocalRasterEntry {
    pub(super) fn from_persist(
        path: PathBuf,
        visible: bool,
        opacity: f32,
        crs_override: Option<CrsOverride>,
        style: Option<LayerStyleSpec>,
    ) -> Self {
        Self {
            path,
            visible,
            opacity,
            crs_override: crs_override.as_ref().map(SavedCrsOverride::from),
            style: style.as_ref().map(SavedLayerStyle::from),
        }
    }

    pub(crate) fn crs_override(&self) -> Option<CrsOverride> {
        self.crs_override.as_ref().map(CrsOverride::from)
    }

    pub(crate) fn style(&self) -> Option<LayerStyleSpec> {
        self.style.as_ref().map(LayerStyleSpec::from)
    }

    pub(super) fn sanitize(&mut self) -> bool {
        if self.path.as_os_str().is_empty() {
            return false;
        }
        self.opacity = clamp_opacity(self.opacity);
        if let Some(style) = &mut self.style {
            style.sanitize();
        }
        true
    }
}

/// Saved sanitized remote Cloud-Optimized GeoTIFF entry (never stores query
/// strings, presigned tokens, `user:pass@`, or custom auth headers).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedRemoteCogEntry {
    #[serde(flatten)]
    pub(crate) remote: SavedRemoteAssetRef,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) is_scl: bool,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) style: Option<SavedLayerStyle>,
}

impl Default for SavedRemoteCogEntry {
    fn default() -> Self {
        Self {
            remote: SavedRemoteAssetRef::default(),
            title: String::new(),
            is_scl: false,
            visible: true,
            opacity: 1.0,
            style: None,
        }
    }
}

impl SavedRemoteCogEntry {
    pub(super) fn from_persist(
        remote: &RemoteAssetPersistInfo,
        title: String,
        is_scl: bool,
        visible: bool,
        opacity: f32,
        style: Option<LayerStyleSpec>,
    ) -> Self {
        Self {
            remote: SavedRemoteAssetRef::from_persist(remote),
            title,
            is_scl,
            visible,
            opacity,
            style: style.as_ref().map(SavedLayerStyle::from),
        }
    }

    pub(crate) fn url(&self) -> &str {
        self.remote.url()
    }

    #[cfg(test)]
    pub(crate) fn auth_mode(&self) -> StacCogAuthMode {
        self.remote.auth_mode()
    }

    #[cfg(test)]
    pub(crate) fn stac_item_href(&self) -> Option<&str> {
        self.remote.stac_item_href()
    }

    #[cfg(test)]
    pub(crate) fn asset_key(&self) -> Option<&str> {
        self.remote.asset_key()
    }

    pub(crate) fn style(&self) -> Option<LayerStyleSpec> {
        self.style.as_ref().map(LayerStyleSpec::from)
    }

    pub(super) fn sanitize(&mut self) -> bool {
        if !self.remote.sanitize() {
            return false;
        }
        self.opacity = clamp_opacity(self.opacity);
        if let Some(style) = &mut self.style {
            style.sanitize();
        }
        if self.title.trim().is_empty() {
            self.title = self.remote.url().to_owned();
        }
        true
    }
}
