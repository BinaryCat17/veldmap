//! Persisted multi-asset `BandMath` entries (`SavedBandAssetSource` and
//! `SavedBandMathEntry`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use veldmap_core::tile::BandKey;

use crate::clamp_opacity;
use crate::layers::{
    BandAssetPersistEntry, BandMathStyleSpec, CrsOverride, DemMosaicPreset, StacCogAuthMode,
};

use super::super::wire::{SavedBandMathStyle, SavedCrsOverride, deserialize_lossy_opt};
use super::remote::SavedRemoteAssetRef;
use super::{default_one_f32, default_true};

fn split_band_key(band: BandKey, band_name: Option<&str>) -> (u16, Option<String>) {
    match band {
        BandKey::Display => (0, None),
        BandKey::Index(i) => (i, None),
        BandKey::Named(_) => (
            0,
            band_name
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_owned),
        ),
    }
}

fn join_band_key(band_index: u16, band_name: Option<&str>) -> BandKey {
    match band_name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => BandKey::named(name),
        None => BandKey::Index(band_index),
    }
}

/// Constituent local, sanitized remote, or virtual `DemMosaic` band operand
/// inside [`SavedBandMathEntry`] or [`super::SavedTimelineEpochSource`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub(crate) enum SavedBandAssetSource {
    Local {
        label: String,
        path: PathBuf,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_lossy_opt"
        )]
        crs_override: Option<SavedCrsOverride>,
        #[serde(default)]
        band_index: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        band_name: Option<String>,
    },
    Remote {
        label: String,
        #[serde(flatten)]
        remote: SavedRemoteAssetRef,
        #[serde(default)]
        band_index: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        band_name: Option<String>,
    },
    DemMosaic {
        label: String,
        #[serde(default, deserialize_with = "deserialize_lossy_opt")]
        preset: Option<DemMosaicPreset>,
    },
}

impl SavedBandAssetSource {
    pub(super) fn from_persist(entry: &BandAssetPersistEntry) -> Self {
        match entry {
            BandAssetPersistEntry::Local {
                label,
                path,
                crs_override,
                band,
                band_name,
            } => {
                let (band_index, band_name) = split_band_key(*band, band_name.as_deref());
                Self::Local {
                    label: label.clone(),
                    path: path.clone(),
                    crs_override: crs_override.as_ref().map(SavedCrsOverride::from),
                    band_index,
                    band_name,
                }
            }
            BandAssetPersistEntry::Remote {
                label,
                remote,
                band,
                band_name,
            } => {
                let (band_index, band_name) = split_band_key(*band, band_name.as_deref());
                Self::Remote {
                    label: label.clone(),
                    remote: SavedRemoteAssetRef::from_persist(remote),
                    band_index,
                    band_name,
                }
            }
            BandAssetPersistEntry::DemMosaic { label, preset } => Self::DemMosaic {
                label: label.clone(),
                preset: Some(*preset),
            },
        }
    }

    pub(crate) fn band_key(&self) -> BandKey {
        match self {
            Self::Local {
                band_index,
                band_name,
                ..
            }
            | Self::Remote {
                band_index,
                band_name,
                ..
            } => join_band_key(*band_index, band_name.as_deref()),
            Self::DemMosaic { .. } => BandKey::Index(0),
        }
    }

    pub(crate) fn local_crs_override(&self) -> Option<CrsOverride> {
        match self {
            Self::Local { crs_override, .. } => crs_override.as_ref().map(CrsOverride::from),
            Self::Remote { .. } | Self::DemMosaic { .. } => None,
        }
    }

    pub(super) fn visit_local_path_mut(&mut self, mut f: impl FnMut(&mut PathBuf)) {
        if let Self::Local { path, .. } = self {
            f(path);
        }
    }

    pub(super) fn map_remote_auth_mode(
        &mut self,
        map_mode: &mut impl FnMut(&str, StacCogAuthMode) -> StacCogAuthMode,
    ) {
        if let Self::Remote { remote, .. } = self {
            remote.map_auth_mode(map_mode);
        }
    }

    pub(super) fn sanitize(&mut self) -> bool {
        match self {
            Self::Local { path, .. } => !path.as_os_str().is_empty(),
            Self::Remote { remote, .. } => remote.sanitize(),
            Self::DemMosaic { label, preset } => {
                let p = preset.unwrap_or(DemMosaicPreset::CopDemGlo30);
                *preset = Some(p);
                if label.trim().is_empty() {
                    *label = p.default_title().to_owned();
                }
                true
            }
        }
    }
}

/// Saved multi-asset Band Math / RGB Composite recipe (supporting local,
/// remote, virtual DEM mosaic, and heterogeneous operand combinations).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedBandMathEntry {
    pub(crate) title: String,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    pub(crate) bands: Vec<SavedBandAssetSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) qa: Option<SavedBandAssetSource>,
    pub(in crate::storage) style: SavedBandMathStyle,
}

impl Default for SavedBandMathEntry {
    fn default() -> Self {
        Self {
            title: String::new(),
            visible: true,
            opacity: 1.0,
            bands: Vec::new(),
            qa: None,
            style: SavedBandMathStyle::default(),
        }
    }
}

impl SavedBandMathEntry {
    pub(super) fn from_persist(
        title: String,
        visible: bool,
        opacity: f32,
        bands: &[BandAssetPersistEntry],
        qa: Option<&BandAssetPersistEntry>,
        style: &BandMathStyleSpec,
    ) -> Self {
        Self {
            title,
            visible,
            opacity,
            bands: bands
                .iter()
                .map(SavedBandAssetSource::from_persist)
                .collect(),
            qa: qa.map(SavedBandAssetSource::from_persist),
            style: SavedBandMathStyle::from(style),
        }
    }

    pub(crate) fn style(&self) -> BandMathStyleSpec {
        self.style.to_spec()
    }

    pub(super) fn for_each_band_asset_mut(&mut self, mut f: impl FnMut(&mut SavedBandAssetSource)) {
        for src in self.bands.iter_mut().chain(self.qa.iter_mut()) {
            f(src);
        }
    }

    pub(crate) fn has_remote_asset(&self) -> bool {
        self.bands.iter().chain(self.qa.iter()).any(|src| {
            matches!(
                src,
                SavedBandAssetSource::Remote { .. } | SavedBandAssetSource::DemMosaic { .. }
            )
        })
    }

    pub(super) fn sanitize(&mut self) -> bool {
        self.opacity = clamp_opacity(self.opacity);
        if !self.style.sanitize() {
            return false;
        }
        let spec = self.style.to_spec();
        if self.bands.len() != spec.mode.required_bands() {
            return false;
        }
        if !self.bands.iter_mut().all(SavedBandAssetSource::sanitize) {
            return false;
        }
        if let Some(qa) = &mut self.qa
            && !qa.sanitize()
        {
            self.qa = None;
        }
        if self.title.trim().is_empty() {
            self.title = spec.recipe_label;
        }
        true
    }
}
