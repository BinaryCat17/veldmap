//! Tagged persisted raster layer entries (`local_raster`, `remote_cog`,
//! `band_math`, `timeline`) shared between `session.json` and portable
//! `.veldmap.json` project files.

mod band_math;
mod dem_mosaic;
mod remote;
mod single;
mod timeline;

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[cfg(test)]
use crate::layers::{CrsOverride, LayerStyleSpec};
use crate::layers::{OverlayPersistEntry, StacCogAuthMode};

#[cfg(test)]
use super::wire::{SavedCrsOverride, SavedLayerStyle};

pub(crate) use band_math::{SavedBandAssetSource, SavedBandMathEntry};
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

/// Tagged persisted raster layer entry in painter's order (bottom-to-top).
///
/// Serializes strictly as tagged JSON (`"kind": "local_raster" | "remote_cog" | "band_math" | "timeline"`),
/// while deserializing both the tagged v2 schema and legacy v1 untagged local
/// raster entries seamlessly.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SavedLayerEntry {
    LocalRaster(SavedLocalRasterEntry),
    RemoteCog(SavedRemoteCogEntry),
    BandMath(SavedBandMathEntry),
    Timeline(Box<SavedTimelineEntry>),
    DemMosaic(SavedDemMosaicEntry),
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SavedLayerEntryRef<'a> {
    LocalRaster(&'a SavedLocalRasterEntry),
    RemoteCog(&'a SavedRemoteCogEntry),
    BandMath(&'a SavedBandMathEntry),
    Timeline(&'a SavedTimelineEntry),
    DemMosaic(&'a SavedDemMosaicEntry),
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SavedLayerEntryTagged {
    LocalRaster(SavedLocalRasterEntry),
    RemoteCog(SavedRemoteCogEntry),
    BandMath(SavedBandMathEntry),
    Timeline(Box<SavedTimelineEntry>),
    DemMosaic(SavedDemMosaicEntry),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SavedLayerEntryWire {
    Tagged(SavedLayerEntryTagged),
    LegacyLocal(SavedLocalRasterEntry),
}

impl Serialize for SavedLayerEntry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let tagged = match self {
            Self::LocalRaster(e) => SavedLayerEntryRef::LocalRaster(e),
            Self::RemoteCog(e) => SavedLayerEntryRef::RemoteCog(e),
            Self::BandMath(e) => SavedLayerEntryRef::BandMath(e),
            Self::Timeline(e) => SavedLayerEntryRef::Timeline(e),
            Self::DemMosaic(e) => SavedLayerEntryRef::DemMosaic(e),
        };
        tagged.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SavedLayerEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SavedLayerEntryWire::deserialize(deserializer)?;
        Ok(match wire {
            SavedLayerEntryWire::Tagged(SavedLayerEntryTagged::LocalRaster(e))
            | SavedLayerEntryWire::LegacyLocal(e) => Self::LocalRaster(e),
            SavedLayerEntryWire::Tagged(SavedLayerEntryTagged::RemoteCog(e)) => Self::RemoteCog(e),
            SavedLayerEntryWire::Tagged(SavedLayerEntryTagged::BandMath(e)) => Self::BandMath(e),
            SavedLayerEntryWire::Tagged(SavedLayerEntryTagged::Timeline(e)) => Self::Timeline(e),
            SavedLayerEntryWire::Tagged(SavedLayerEntryTagged::DemMosaic(e)) => Self::DemMosaic(e),
        })
    }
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
            } => Self::LocalRaster(SavedLocalRasterEntry::from_persist(
                path,
                visible,
                opacity,
                crs_override,
                style,
            )),
            OverlayPersistEntry::RemoteCog {
                remote,
                title,
                is_scl,
                visible,
                opacity,
                style,
            } => Self::RemoteCog(SavedRemoteCogEntry::from_persist(
                &remote, title, is_scl, visible, opacity, style,
            )),
            OverlayPersistEntry::BandMath {
                title,
                visible,
                opacity,
                bands,
                scl,
                style,
            } => Self::BandMath(SavedBandMathEntry::from_persist(
                title,
                visible,
                opacity,
                &bands,
                scl.as_ref(),
                &style,
            )),
            OverlayPersistEntry::Timeline(entry) => {
                Self::Timeline(Box::new(SavedTimelineEntry::from_persist(*entry)))
            }
            OverlayPersistEntry::DemMosaic(entry) => {
                Self::DemMosaic(SavedDemMosaicEntry::from_persist(entry))
            }
        }
    }

    pub(crate) fn display_name(&self) -> String {
        match self {
            Self::LocalRaster(e) => crate::display_name_from_path(&e.path),
            Self::RemoteCog(e) => e.title.clone(),
            Self::BandMath(e) => e.title.clone(),
            Self::Timeline(e) => e.title.clone(),
            Self::DemMosaic(e) => e.title.clone(),
        }
    }

    pub(crate) fn display_detail(&self) -> String {
        match self {
            Self::LocalRaster(e) => e.path.display().to_string(),
            Self::RemoteCog(e) => e.url().to_owned(),
            Self::BandMath(e) => {
                let n = e.bands.len();
                let scl_part = if e.scl.is_some() { " + SCL" } else { "" };
                format!("Band Math ({n} bands{scl_part})")
            }
            Self::Timeline(e) => format!("Timeline ({} epochs)", e.epochs.len()),
            Self::DemMosaic(e) => format!("Global DEM ({})", e.preset().default_title()),
        }
    }

    #[cfg(test)]
    pub(crate) fn crs_override(&self) -> Option<CrsOverride> {
        match self {
            Self::LocalRaster(e) => e.crs_override(),
            Self::RemoteCog(_) | Self::BandMath(_) | Self::Timeline(_) | Self::DemMosaic(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn style(&self) -> Option<LayerStyleSpec> {
        match self {
            Self::LocalRaster(e) => e.style(),
            Self::RemoteCog(e) => e.style(),
            Self::BandMath(_) | Self::Timeline(_) | Self::DemMosaic(_) => None,
        }
    }

    pub(super) fn sanitize(&mut self) -> bool {
        match self {
            Self::LocalRaster(e) => e.sanitize(),
            Self::RemoteCog(e) => e.sanitize(),
            Self::BandMath(e) => e.sanitize(),
            Self::Timeline(e) => e.sanitize(),
            Self::DemMosaic(e) => e.sanitize(),
        }
    }

    /// Visit every local filesystem [`PathBuf`] referenced by this layer entry
    /// (including constituent local assets inside `BandMath` and `Timeline`).
    pub(super) fn visit_local_paths_mut(&mut self, mut f: impl FnMut(&mut PathBuf)) {
        match self {
            Self::LocalRaster(e) => f(&mut e.path),
            Self::RemoteCog(_) | Self::DemMosaic(_) => {}
            Self::BandMath(e) => {
                e.for_each_band_asset_mut(|src| src.visit_local_path_mut(&mut f));
            }
            Self::Timeline(e) => e.visit_local_paths_mut(f),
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
            Self::LocalRaster(_) | Self::DemMosaic(_) => {}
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
