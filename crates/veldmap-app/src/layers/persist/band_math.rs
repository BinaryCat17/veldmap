//! Persisted multi-asset `BandMath` entries (`SavedBandAssetSource` and
//! `SavedBandMathEntry`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use veldmap_core::tile::BandKey;
use veldmap_storage::wire::deserialize_lossy_opt;

use crate::clamp_opacity;

use super::super::asset::StacCogAuthMode;
use super::super::band_math::BandMathStyleSpec;
use super::super::crs_override::CrsOverride;
use super::super::dem_mosaic::DemMosaicPreset;
use super::remote::SavedRemoteAssetRef;
use super::{BandKeyWire, default_one_f32, default_true};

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
        crs_override: Option<CrsOverride>,
        #[serde(flatten)]
        band: BandKeyWire,
    },
    Remote {
        label: String,
        #[serde(flatten)]
        remote: SavedRemoteAssetRef,
        #[serde(flatten)]
        band: BandKeyWire,
    },
    DemMosaic {
        label: String,
        #[serde(default, deserialize_with = "deserialize_lossy_opt")]
        preset: Option<DemMosaicPreset>,
    },
}

impl SavedBandAssetSource {
    pub(crate) fn band_key(&self) -> BandKey {
        match self {
            Self::Local { band, .. } | Self::Remote { band, .. } => band.to_band_key(),
            Self::DemMosaic { .. } => BandKey::Index(0),
        }
    }

    pub(crate) fn local_crs_override(&self) -> Option<CrsOverride> {
        match self {
            Self::Local { crs_override, .. } => crs_override.clone(),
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
            Self::Local { path, band, .. } => {
                band.sanitize();
                !path.as_os_str().is_empty()
            }
            Self::Remote { remote, band, .. } => {
                band.sanitize();
                remote.sanitize()
            }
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
    pub(crate) style: BandMathStyleSpec,
}

impl Default for SavedBandMathEntry {
    fn default() -> Self {
        Self {
            title: String::new(),
            visible: true,
            opacity: 1.0,
            bands: Vec::new(),
            qa: None,
            style: BandMathStyleSpec::default(),
        }
    }
}

impl SavedBandMathEntry {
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
        self.style.sanitize();
        if self.bands.len() != self.style.mode.required_bands() {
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
            self.title = self.style.recipe_label.clone();
        }
        true
    }
}
