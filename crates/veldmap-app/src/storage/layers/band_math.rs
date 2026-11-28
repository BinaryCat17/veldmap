//! Persisted multi-asset `BandMath` entries (`SavedBandAssetSource` and
//! `SavedBandMathEntry`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::clamp_opacity;
use crate::layers::{BandAssetPersistEntry, BandMathStyleSpec, CrsOverride, StacCogAuthMode};

use super::super::wire::{OpaqueCrsOverride, SavedBandMathStyle};
use super::remote::SavedRemoteAssetRef;
use super::{default_one_f32, default_true};

/// Constituent local or sanitized remote band asset inside
/// [`SavedBandMathEntry`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub(crate) enum SavedBandAssetSource {
    Local {
        label: String,
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crs_override: Option<OpaqueCrsOverride>,
        #[serde(default)]
        band_index: u16,
    },
    Remote {
        label: String,
        #[serde(flatten)]
        remote: SavedRemoteAssetRef,
        #[serde(default)]
        band_index: u16,
    },
}

impl SavedBandAssetSource {
    pub(super) fn from_persist(entry: &BandAssetPersistEntry) -> Self {
        match entry {
            BandAssetPersistEntry::Local {
                label,
                path,
                crs_override,
                band_index,
            } => Self::Local {
                label: label.clone(),
                path: path.clone(),
                crs_override: crs_override.as_ref().map(OpaqueCrsOverride::from),
                band_index: *band_index,
            },
            BandAssetPersistEntry::Remote {
                label,
                remote,
                band_index,
            } => Self::Remote {
                label: label.clone(),
                remote: SavedRemoteAssetRef::from_persist(remote),
                band_index: *band_index,
            },
        }
    }

    pub(crate) fn local_crs_override(&self) -> Option<CrsOverride> {
        match self {
            Self::Local { crs_override, .. } => crs_override.as_ref().map(CrsOverride::from),
            Self::Remote { .. } => None,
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
        }
    }
}

/// Saved multi-asset Band Math / RGB Composite recipe (supporting local,
/// remote, and heterogeneous local + remote assets).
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
    pub(crate) scl: Option<SavedBandAssetSource>,
    pub(super) style: SavedBandMathStyle,
}

impl Default for SavedBandMathEntry {
    fn default() -> Self {
        Self {
            title: String::new(),
            visible: true,
            opacity: 1.0,
            bands: Vec::new(),
            scl: None,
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
        scl: Option<&BandAssetPersistEntry>,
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
            scl: scl.map(SavedBandAssetSource::from_persist),
            style: SavedBandMathStyle::from(style),
        }
    }

    pub(crate) fn style(&self) -> BandMathStyleSpec {
        self.style.to_spec()
    }

    pub(super) fn for_each_band_asset_mut(&mut self, mut f: impl FnMut(&mut SavedBandAssetSource)) {
        for src in self.bands.iter_mut().chain(self.scl.iter_mut()) {
            f(src);
        }
    }

    pub(super) fn sanitize(&mut self) -> bool {
        self.opacity = clamp_opacity(self.opacity);
        self.style.sanitize();
        let spec = self.style.to_spec();
        if self.bands.len() != spec.formula.required_bands() {
            return false;
        }
        if !self.bands.iter_mut().all(SavedBandAssetSource::sanitize) {
            return false;
        }
        if let Some(scl) = &mut self.scl
            && !scl.sanitize()
        {
            self.scl = None;
        }
        if self.title.trim().is_empty() {
            self.title = spec.recipe_label;
        }
        true
    }
}
