//! Persisted single-raster entries (`SavedLocalRasterEntry` and
//! `SavedRemoteCogEntry`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::clamp_opacity;
#[cfg(test)]
use crate::layers::StacCogAuthMode;
use crate::layers::{
    CrsOverride, LayerStyleSpec, LocalBandRoleOverride, LocalLensSpec, RemoteAssetPersistInfo,
};
use veldmap_core::tile::BandKey;

use super::super::wire::{
    SavedBandMathStyle, SavedCrsOverride, SavedLayerStyle, deserialize_lossy_opt,
};
use super::remote::SavedRemoteAssetRef;
use super::{default_one_f32, default_true};

/// Saved `▸ Raw Bands` role override entry (`role -> band_index / band_name`)
/// persisted additively inside [`SavedLocalLens`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedBandRoleOverride {
    pub(crate) role: String,
    #[serde(default)]
    pub(crate) band_index: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) band_name: Option<String>,
}

impl From<&LocalBandRoleOverride> for SavedBandRoleOverride {
    fn from(ov: &LocalBandRoleOverride) -> Self {
        let (band_index, band_name) = match ov.band {
            BandKey::Display => (0, None),
            BandKey::Index(i) => (i, None),
            BandKey::Named(_) => (
                0,
                ov.band_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            ),
        };
        Self {
            role: ov.role.clone(),
            band_index,
            band_name,
        }
    }
}

impl SavedBandRoleOverride {
    fn to_domain(&self) -> Option<LocalBandRoleOverride> {
        let role = self.role.trim().to_ascii_lowercase();
        if role.is_empty() {
            return None;
        }
        let band_name = self
            .band_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let band = match band_name.as_deref() {
            Some(name) => BandKey::named(name),
            None => BandKey::Index(self.band_index),
        };
        Some(LocalBandRoleOverride {
            role,
            band,
            band_name,
        })
    }
}

/// Persisted reversible local multispectral Lens state attached additively to
/// [`SavedLocalRasterEntry`] and [`SavedRemoteCogEntry`] so single-handle
/// session restore preserves the active Lens (or retained `▸ Raw Bands` role
/// overrides when reverted to raw bands) alongside `CRS Override` and
/// `NodataOverride`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedLocalLens {
    /// Active recipe ID (`""` when reverted to raw bands while retaining custom
    /// `role_overrides`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) recipe_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) role_overrides: Vec<SavedBandRoleOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) style: Option<SavedBandMathStyle>,
}

impl From<&LocalLensSpec> for SavedLocalLens {
    fn from(spec: &LocalLensSpec) -> Self {
        let recipe_id = spec.recipe_id.trim().to_owned();
        Self {
            style: (!recipe_id.is_empty())
                .then(|| spec.style.as_ref().map(SavedBandMathStyle::from))
                .flatten(),
            recipe_id,
            role_overrides: spec
                .role_overrides
                .iter()
                .map(SavedBandRoleOverride::from)
                .collect(),
        }
    }
}

impl SavedLocalLens {
    fn to_spec(&self) -> Option<LocalLensSpec> {
        let recipe_id = self.recipe_id.trim().to_owned();
        let role_overrides: Vec<LocalBandRoleOverride> = self
            .role_overrides
            .iter()
            .filter_map(SavedBandRoleOverride::to_domain)
            .collect();
        if recipe_id.is_empty() && role_overrides.is_empty() {
            return None;
        }
        let style = (!recipe_id.is_empty())
            .then(|| self.style.as_ref().map(SavedBandMathStyle::to_spec))
            .flatten();
        Some(LocalLensSpec {
            recipe_id,
            role_overrides,
            style,
        })
    }

    fn sanitize(&mut self) -> bool {
        self.recipe_id = self.recipe_id.trim().to_owned();
        self.role_overrides.retain_mut(|ov| {
            ov.role = ov.role.trim().to_ascii_lowercase();
            ov.band_name = ov
                .band_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            !ov.role.is_empty()
        });
        if self.recipe_id.is_empty() {
            self.style = None;
            return !self.role_overrides.is_empty();
        }
        if let Some(style) = &mut self.style
            && !style.sanitize()
        {
            self.style = None;
        }
        true
    }
}

/// Saved local single-raster entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedLocalRasterEntry {
    pub(crate) path: PathBuf,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lossy_opt"
    )]
    pub(super) crs_override: Option<SavedCrsOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) style: Option<SavedLayerStyle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) local_lens: Option<Box<SavedLocalLens>>,
}

impl Default for SavedLocalRasterEntry {
    fn default() -> Self {
        Self {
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
    pub(super) fn from_persist(
        path: PathBuf,
        visible: bool,
        opacity: f32,
        crs_override: Option<CrsOverride>,
        style: Option<LayerStyleSpec>,
        local_lens: Option<Box<LocalLensSpec>>,
    ) -> Self {
        Self {
            path,
            visible,
            opacity,
            crs_override: crs_override.as_ref().map(SavedCrsOverride::from),
            style: style.as_ref().map(SavedLayerStyle::from),
            local_lens: local_lens
                .as_deref()
                .map(SavedLocalLens::from)
                .map(Box::new),
        }
    }

    pub(crate) fn crs_override(&self) -> Option<CrsOverride> {
        self.crs_override.as_ref().map(CrsOverride::from)
    }

    pub(crate) fn style(&self) -> Option<LayerStyleSpec> {
        self.style.as_ref().map(LayerStyleSpec::from)
    }

    pub(crate) fn local_lens(&self) -> Option<LocalLensSpec> {
        self.local_lens.as_deref().and_then(SavedLocalLens::to_spec)
    }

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) local_lens: Option<Box<SavedLocalLens>>,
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
            local_lens: None,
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
        local_lens: Option<Box<LocalLensSpec>>,
    ) -> Self {
        Self {
            remote: SavedRemoteAssetRef::from_persist(remote),
            title,
            is_scl,
            visible,
            opacity,
            style: style.as_ref().map(SavedLayerStyle::from),
            local_lens: local_lens
                .as_deref()
                .map(SavedLocalLens::from)
                .map(Box::new),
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

    pub(crate) fn local_lens(&self) -> Option<LocalLensSpec> {
        self.local_lens.as_deref().and_then(SavedLocalLens::to_spec)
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
