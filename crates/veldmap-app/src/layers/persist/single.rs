//! Persisted single-raster entries (`SavedLocalRasterEntry` and
//! `SavedRemoteCogEntry`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::clamp_opacity;

#[cfg(test)]
use super::super::asset::StacCogAuthMode;
use super::super::crs_override::CrsOverride;
use super::super::local_lens::LocalLensSpec;
use super::super::style::LayerStyleSpec;
use super::remote::SavedRemoteAssetRef;
use super::{default_one_f32, default_true, is_default_opacity, is_true};

/// Saved local single-raster entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedLocalRasterEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    pub(crate) path: PathBuf,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub(crate) visible: bool,
    #[serde(
        default = "default_one_f32",
        skip_serializing_if = "is_default_opacity"
    )]
    pub(crate) opacity: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) crs_override: Option<CrsOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) style: Option<LayerStyleSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) local_lens: Option<Box<LocalLensSpec>>,
}

impl Default for SavedLocalRasterEntry {
    fn default() -> Self {
        Self {
            id: None,
            path: PathBuf::new(),
            visible: true,
            opacity: 1.0,
            crs_override: None,
            style: None,
            local_lens: None,
        }
    }
}

impl SavedLocalRasterEntry {
    pub(super) fn sanitize(&mut self) -> bool {
        if self.path.as_os_str().is_empty() {
            return false;
        }
        self.opacity = clamp_opacity(self.opacity);
        if let Some(style) = &mut self.style {
            style.sanitize();
        }
        if let Some(lens) = &mut self.local_lens
            && !lens.sanitize()
        {
            self.local_lens = None;
        }
        true
    }
}

/// Saved sanitized remote Cloud-Optimized GeoTIFF entry (never stores query
/// strings, presigned tokens, `user:pass@`, or custom auth headers).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedRemoteCogEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    #[serde(flatten)]
    pub(crate) remote: SavedRemoteAssetRef,
    pub(crate) title: String,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub(crate) visible: bool,
    #[serde(
        default = "default_one_f32",
        skip_serializing_if = "is_default_opacity"
    )]
    pub(crate) opacity: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) style: Option<LayerStyleSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) local_lens: Option<Box<LocalLensSpec>>,
}

impl Default for SavedRemoteCogEntry {
    fn default() -> Self {
        Self {
            id: None,
            remote: SavedRemoteAssetRef::default(),
            title: String::new(),
            visible: true,
            opacity: 1.0,
            style: None,
            local_lens: None,
        }
    }
}

impl SavedRemoteCogEntry {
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

    pub(super) fn sanitize(&mut self) -> bool {
        if !self.remote.sanitize() {
            return false;
        }
        self.opacity = clamp_opacity(self.opacity);
        if let Some(style) = &mut self.style {
            style.sanitize();
        }
        if let Some(lens) = &mut self.local_lens
            && !lens.sanitize()
        {
            self.local_lens = None;
        }
        if self.title.trim().is_empty() {
            self.title = self.remote.url().to_owned();
        }
        true
    }
}
