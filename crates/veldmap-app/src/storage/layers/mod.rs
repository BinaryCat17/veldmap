//! Tagged persisted raster layer entries (`local_raster`, `remote_cog`,
//! `band_math`, `timeline`) shared between `session.json` and portable
//! `.veldmap.json` project files.

mod band_math;
mod remote;
mod single;
mod timeline;

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::clamp_opacity;
#[cfg(test)]
use crate::layers::{CrsOverride, LayerStyleSpec};
use crate::layers::{OverlayPersistEntry, StacCogAuthMode, TimelineEpochPersistEntry};

use super::wire::{
    SavedBandMathStyle, SavedCrsOverride, SavedLayerStyle, WireBandMathPreset, WireColormapId,
};

pub(crate) use band_math::{SavedBandAssetSource, SavedBandMathEntry};
pub(crate) use remote::SavedRemoteAssetRef;
pub(crate) use single::{SavedLocalRasterEntry, SavedRemoteCogEntry};
pub(crate) use timeline::{
    SavedTimelineCompareMode, SavedTimelineEntry, SavedTimelineEpoch, SavedTimelineEpochSource,
};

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
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SavedLayerEntryRef<'a> {
    LocalRaster(&'a SavedLocalRasterEntry),
    RemoteCog(&'a SavedRemoteCogEntry),
    BandMath(&'a SavedBandMathEntry),
    Timeline(&'a SavedTimelineEntry),
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SavedLayerEntryTagged {
    LocalRaster(SavedLocalRasterEntry),
    RemoteCog(SavedRemoteCogEntry),
    BandMath(SavedBandMathEntry),
    Timeline(Box<SavedTimelineEntry>),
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
            } => Self::LocalRaster(SavedLocalRasterEntry {
                path,
                visible,
                opacity,
                crs_override: crs_override.as_ref().map(SavedCrsOverride::from),
                style: style.as_ref().map(SavedLayerStyle::from),
            }),
            OverlayPersistEntry::RemoteCog {
                canonical_url,
                title,
                auth_mode,
                external_bands,
                is_scl,
                stac_item_href,
                asset_key,
                visible,
                opacity,
                style,
            } => Self::RemoteCog(SavedRemoteCogEntry {
                remote: SavedRemoteAssetRef::from_persist_parts(
                    canonical_url,
                    auth_mode,
                    &external_bands,
                    stac_item_href,
                    asset_key,
                ),
                title,
                is_scl,
                visible,
                opacity,
                style: style.as_ref().map(SavedLayerStyle::from),
            }),
            OverlayPersistEntry::BandMath {
                title,
                visible,
                opacity,
                bands,
                scl,
                style,
            } => Self::BandMath(SavedBandMathEntry {
                title,
                visible,
                opacity,
                bands: bands
                    .iter()
                    .map(SavedBandAssetSource::from_persist)
                    .collect(),
                scl: scl.as_ref().map(SavedBandAssetSource::from_persist),
                style: SavedBandMathStyle::from(&style),
            }),
            OverlayPersistEntry::Timeline {
                title,
                visible,
                opacity,
                epochs,
                recipe_preset,
                band_math_style,
                single_style,
                active_idx,
                compare,
                max_cloud_cover,
                diff_colormap,
                diff_invert_colormap,
                diff_stretch_min,
                diff_stretch_max,
            } => Self::Timeline(Box::new(SavedTimelineEntry {
                title,
                visible,
                opacity,
                epochs: epochs
                    .iter()
                    .map(|e: &TimelineEpochPersistEntry| SavedTimelineEpoch {
                        label: e.label.clone(),
                        date_label: e.date_label.clone(),
                        sort_key: e.sort_key.clone(),
                        cloud_cover: e.cloud_cover,
                        source: SavedTimelineEpochSource::from_persist(&e.source),
                    })
                    .collect(),
                recipe_preset: recipe_preset.map(WireBandMathPreset::from),
                band_math_style: band_math_style.as_ref().map(SavedBandMathStyle::from),
                single_style: single_style.as_ref().map(SavedLayerStyle::from),
                active_idx,
                compare: SavedTimelineCompareMode::from(compare),
                max_cloud_cover,
                diff_colormap: Some(WireColormapId::from(diff_colormap)),
                diff_invert_colormap,
                diff_stretch_min,
                diff_stretch_max,
            })),
        }
    }

    pub(crate) fn display_name(&self) -> String {
        match self {
            Self::LocalRaster(e) => crate::display_name_from_path(&e.path),
            Self::RemoteCog(e) => e.title.clone(),
            Self::BandMath(e) => e.title.clone(),
            Self::Timeline(e) => e.title.clone(),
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
        }
    }

    #[cfg(test)]
    pub(crate) fn crs_override(&self) -> Option<CrsOverride> {
        match self {
            Self::LocalRaster(e) => e.crs_override(),
            Self::RemoteCog(_) | Self::BandMath(_) | Self::Timeline(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn style(&self) -> Option<LayerStyleSpec> {
        match self {
            Self::LocalRaster(e) => e.style(),
            Self::RemoteCog(e) => e.style(),
            Self::BandMath(_) | Self::Timeline(_) => None,
        }
    }

    pub(super) fn sanitize(&mut self) -> bool {
        match self {
            Self::LocalRaster(e) => {
                if e.path.as_os_str().is_empty() {
                    return false;
                }
                e.opacity = clamp_opacity(e.opacity);
                true
            }
            Self::RemoteCog(e) => e.sanitize(),
            Self::BandMath(e) => e.sanitize(),
            Self::Timeline(e) => e.sanitize(),
        }
    }

    /// Visit every local filesystem [`PathBuf`] referenced by this layer entry
    /// (including constituent local assets inside `BandMath` and `Timeline`).
    pub(super) fn visit_local_paths_mut(&mut self, mut f: impl FnMut(&mut PathBuf)) {
        match self {
            Self::LocalRaster(e) => f(&mut e.path),
            Self::RemoteCog(_) => {}
            Self::BandMath(e) => {
                e.for_each_band_asset_mut(|src| src.visit_local_path_mut(&mut f));
            }
            Self::Timeline(e) => {
                for epoch in &mut e.epochs {
                    match &mut epoch.source {
                        SavedTimelineEpochSource::LocalSingle { path, .. } => f(path),
                        SavedTimelineEpochSource::RemoteSingle { .. } => {}
                        src @ SavedTimelineEpochSource::BandMath { .. } => {
                            src.for_each_band_asset_mut(|asset| {
                                asset.visit_local_path_mut(&mut f);
                            });
                        }
                    }
                }
            }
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
            Self::LocalRaster(_) => {}
            Self::RemoteCog(e) => {
                e.remote.map_auth_mode(&mut map_mode);
            }
            Self::BandMath(e) => {
                e.for_each_band_asset_mut(|src| src.map_remote_auth_mode(&mut map_mode));
            }
            Self::Timeline(e) => {
                for epoch in &mut e.epochs {
                    match &mut epoch.source {
                        SavedTimelineEpochSource::LocalSingle { .. } => {}
                        SavedTimelineEpochSource::RemoteSingle { remote, .. } => {
                            remote.map_auth_mode(&mut map_mode);
                        }
                        src @ SavedTimelineEpochSource::BandMath { .. } => {
                            src.for_each_band_asset_mut(|asset| {
                                asset.map_remote_auth_mode(&mut map_mode);
                            });
                        }
                    }
                }
            }
        }
    }
}
