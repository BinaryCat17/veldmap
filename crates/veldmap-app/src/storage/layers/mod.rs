//! Tagged v1 persisted raster layer entries (`local_raster`, `remote_cog`,
//! `band_math`, `timeline`, `dem_mosaic`, `catalog_mosaic`) shared between
//! `session.json` and portable `.veldmap.json` project files.

mod band_math;
mod catalog_mosaic;
mod dem_mosaic;
mod remote;
mod single;
mod timeline;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[cfg(test)]
use crate::layers::{CrsOverride, LayerStyleSpec};
use crate::layers::{OverlayPersistEntry, StacCogAuthMode};

#[cfg(test)]
use super::wire::{SavedCrsOverride, SavedLayerStyle};

pub(crate) use band_math::{SavedBandAssetSource, SavedBandMathEntry};
pub(crate) use catalog_mosaic::SavedCatalogMosaicEntry;
pub(crate) use dem_mosaic::SavedDemMosaicEntry;
pub(crate) use remote::SavedRemoteAssetRef;
pub(crate) use single::{SavedLocalRasterEntry, SavedRemoteCogEntry};
pub(crate) use timeline::{SavedTimelineEntry, SavedTimelineEpochSource};

pub(super) fn default_true() -> bool {
    true
}

pub(super) fn default_one_f32() -> f32 {
    1.0
}

pub(super) fn default_diff_min() -> f64 {
    -0.5
}

pub(super) fn default_diff_max() -> f64 {
    0.5
}

pub(super) fn sanitize_diff_stretch(min: &mut f64, max: &mut f64) {
    if !min.is_finite() || !max.is_finite() || (*max - *min).abs() <= 1e-12 {
        *min = -0.5;
        *max = 0.5;
    } else if *min > *max {
        std::mem::swap(min, max);
    }
}

/// Tagged v1 persisted raster layer entry in painter's order (bottom-to-top).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum SavedLayerEntry {
    LocalRaster(SavedLocalRasterEntry),
    RemoteCog(SavedRemoteCogEntry),
    BandMath(Box<SavedBandMathEntry>),
    Timeline(Box<SavedTimelineEntry>),
    DemMosaic(SavedDemMosaicEntry),
    CatalogMosaic(Box<SavedCatalogMosaicEntry>),
}

impl SavedLayerEntry {
    #[cfg(test)]
    pub(crate) fn new(
        path: PathBuf,
        visible: bool,
        opacity: f32,
        crs_override: Option<&CrsOverride>,
    ) -> Self {
        Self::with_style(path, visible, opacity, crs_override, None)
    }

    #[cfg(test)]
    pub(crate) fn with_style(
        path: PathBuf,
        visible: bool,
        opacity: f32,
        crs_override: Option<&CrsOverride>,
        style: Option<&LayerStyleSpec>,
    ) -> Self {
        Self::LocalRaster(SavedLocalRasterEntry {
            path,
            visible,
            opacity,
            crs_override: crs_override.map(SavedCrsOverride::from),
            style: style.map(SavedLayerStyle::from),
            local_lens: None,
        })
    }

    pub(crate) fn from_persist(entry: OverlayPersistEntry) -> Self {
        match entry {
            OverlayPersistEntry::LocalRaster {
                path,
                visible,
                opacity,
                crs_override,
                style,
                local_lens,
            } => Self::LocalRaster(SavedLocalRasterEntry::from_persist(
                path,
                visible,
                opacity,
                crs_override,
                style,
                local_lens,
            )),
            OverlayPersistEntry::RemoteCog {
                remote,
                title,
                is_scl,
                visible,
                opacity,
                style,
                local_lens,
            } => Self::RemoteCog(SavedRemoteCogEntry::from_persist(
                &remote, title, is_scl, visible, opacity, style, local_lens,
            )),
            OverlayPersistEntry::BandMath {
                title,
                visible,
                opacity,
                bands,
                qa,
                style,
            } => Self::BandMath(Box::new(SavedBandMathEntry::from_persist(
                title,
                visible,
                opacity,
                &bands,
                qa.as_ref(),
                &style,
            ))),
            OverlayPersistEntry::Timeline(entry) => {
                Self::Timeline(Box::new(SavedTimelineEntry::from_persist(*entry)))
            }
            OverlayPersistEntry::DemMosaic(entry) => {
                Self::DemMosaic(SavedDemMosaicEntry::from_persist(entry))
            }
            OverlayPersistEntry::CatalogMosaic(entry) => {
                Self::CatalogMosaic(Box::new(SavedCatalogMosaicEntry::from_persist(*entry)))
            }
        }
    }

    pub(crate) fn display_name(&self) -> String {
        match self {
            Self::LocalRaster(e) => crate::format::display_name_from_path(&e.path),
            Self::RemoteCog(e) => e.title.clone(),
            Self::BandMath(e) => e.title.clone(),
            Self::Timeline(e) => e.title.clone(),
            Self::DemMosaic(e) => e.title.clone(),
            Self::CatalogMosaic(e) => e.title.clone(),
        }
    }

    pub(crate) fn display_detail(&self) -> String {
        match self {
            Self::LocalRaster(e) => e.path.display().to_string(),
            Self::RemoteCog(e) => e.url().to_owned(),
            Self::BandMath(e) => {
                let n = e.bands.len();
                let qa_part = if e.qa.is_some() { " + QA" } else { "" };
                format!("Band Math ({n} bands{qa_part})")
            }
            Self::Timeline(e) => format!("Timeline ({} epochs)", e.epochs.len()),
            Self::DemMosaic(e) => format!("Global DEM ({})", e.preset().default_title()),
            Self::CatalogMosaic(e) => format!("Live Mosaic ({})", e.lens().label()),
        }
    }

    #[cfg(test)]
    pub(crate) fn crs_override(&self) -> Option<CrsOverride> {
        match self {
            Self::LocalRaster(e) => e.crs_override(),
            Self::RemoteCog(_)
            | Self::BandMath(_)
            | Self::Timeline(_)
            | Self::DemMosaic(_)
            | Self::CatalogMosaic(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn style(&self) -> Option<LayerStyleSpec> {
        match self {
            Self::LocalRaster(e) => e.style(),
            Self::RemoteCog(e) => e.style(),
            Self::BandMath(_) | Self::Timeline(_) | Self::DemMosaic(_) | Self::CatalogMosaic(_) => {
                None
            }
        }
    }

    pub(super) fn sanitize(&mut self) -> bool {
        match self {
            Self::LocalRaster(e) => e.sanitize(),
            Self::RemoteCog(e) => e.sanitize(),
            Self::BandMath(e) => e.sanitize(),
            Self::Timeline(e) => e.sanitize(),
            Self::DemMosaic(e) => e.sanitize(),
            Self::CatalogMosaic(e) => e.sanitize(),
        }
    }

    /// Visit every local filesystem [`PathBuf`] referenced by this layer entry
    /// (including constituent local assets inside `BandMath` and `Timeline`).
    pub(super) fn visit_local_paths_mut(&mut self, mut f: impl FnMut(&mut PathBuf)) {
        match self {
            Self::LocalRaster(e) => f(&mut e.path),
            Self::RemoteCog(_) | Self::DemMosaic(_) | Self::CatalogMosaic(_) => {}
            Self::BandMath(e) => {
                e.for_each_band_asset_mut(|src| src.visit_local_path_mut(&mut f));
            }
            Self::Timeline(e) => e.visit_local_paths_mut(f),
        }
    }

    /// Return `true` if this entry references any remote HTTP/STAC/DEM asset.
    pub(crate) fn has_remote_source(&self) -> bool {
        match self {
            Self::LocalRaster(_) => false,
            Self::RemoteCog(_) | Self::DemMosaic(_) | Self::CatalogMosaic(_) => true,
            Self::BandMath(e) => e.has_remote_asset(),
            Self::Timeline(e) => e.has_remote_asset(),
        }
    }

    /// Transform persisted `auth_mode` on every remote asset inside this entry
    /// using caller-supplied policy `map_mode` (keeping STAC origin-fencing
    /// rules outside `crate::storage`).
    pub(crate) fn map_remote_auth_modes(
        &mut self,
        mut map_mode: impl FnMut(&str, StacCogAuthMode) -> StacCogAuthMode,
    ) {
        match self {
            Self::LocalRaster(_) | Self::DemMosaic(_) | Self::CatalogMosaic(_) => {}
            Self::RemoteCog(e) => {
                e.remote.map_auth_mode(&mut map_mode);
            }
            Self::BandMath(e) => {
                e.for_each_band_asset_mut(|src| src.map_remote_auth_mode(&mut map_mode));
            }
            Self::Timeline(e) => e.map_remote_auth_modes(map_mode),
        }
    }
}
