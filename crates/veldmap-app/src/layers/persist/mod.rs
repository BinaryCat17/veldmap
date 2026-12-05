//! Canonical tagged `v1` persisted raster layer entries (`local_raster`,
//! `remote_cog`, `band_math`, `timeline`, `dem_mosaic`, `catalog_mosaic`) and
//! [`OverlayLayer`] projection methods shared by `session.json` and portable
//! `.veldmap.json` project files.

mod band_math;
mod catalog_mosaic;
mod dem_mosaic;
mod remote;
mod single;
mod timeline;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use veldmap_core::tile::BandKey;

use crate::colormap::ColormapId;

use super::asset::{LayerOrigin, RasterAsset, StacCogAuthMode};
use super::band_math::BandMathOperand;
#[cfg(test)]
use super::crs_override::CrsOverride;
use super::layer::{LayerKind, OverlayLayer};
use super::style::LayerStyleSpec;
use super::timeline::TimelineDiffStyle;

pub(crate) use band_math::{SavedBandAssetSource, SavedBandMathEntry};
pub(crate) use catalog_mosaic::SavedCatalogMosaicEntry;
pub(crate) use dem_mosaic::SavedDemMosaicEntry;
pub(crate) use remote::SavedRemoteAssetRef;
pub(crate) use single::{SavedLocalRasterEntry, SavedRemoteCogEntry};
pub(crate) use timeline::{SavedTimelineEntry, SavedTimelineEpoch, SavedTimelineEpochSource};

pub(crate) fn default_true() -> bool {
    true
}

pub(crate) fn default_one_f32() -> f32 {
    1.0
}

pub(crate) fn is_true(v: &bool) -> bool {
    *v
}

pub(crate) fn is_default_opacity(v: &f32) -> bool {
    (*v - 1.0).abs() <= 1e-6
}

fn default_diff_min() -> f64 {
    -0.5
}

fn default_diff_max() -> f64 {
    0.5
}

/// Shared flat wire representation of a [`BandKey`] (`band_index` + raw
/// variable `band_name`, never persisting FNV-1a numeric hashes), shared by
/// [`SavedBandAssetSource`] and [`super::local_lens::LocalBandRoleOverride`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct BandKeyWire {
    #[serde(default)]
    pub(crate) band_index: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) band_name: Option<String>,
}

impl BandKeyWire {
    pub(crate) fn from_band(band: BandKey, band_name: Option<&str>) -> Self {
        match band {
            BandKey::Display => Self::default(),
            BandKey::Index(i) => Self {
                band_index: i,
                band_name: None,
            },
            BandKey::Named(_) => Self {
                band_index: 0,
                band_name: band_name
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned),
            },
        }
    }

    pub(crate) fn to_band_key(&self) -> BandKey {
        match self
            .band_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            Some(name) => BandKey::named(name),
            None => BandKey::Index(self.band_index),
        }
    }

    pub(crate) fn sanitize(&mut self) {
        self.band_name = self
            .band_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned);
    }
}

/// Persisted dual-epoch scalar-difference styling flattened into
/// [`SavedTimelineEntry`] and [`SavedCatalogMosaicEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedDiffStyle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) diff_colormap: Option<ColormapId>,
    #[serde(default)]
    pub(crate) diff_invert_colormap: bool,
    #[serde(default = "default_diff_min")]
    pub(crate) diff_stretch_min: f64,
    #[serde(default = "default_diff_max")]
    pub(crate) diff_stretch_max: f64,
}

impl Default for SavedDiffStyle {
    fn default() -> Self {
        Self {
            diff_colormap: Some(ColormapId::RdBu),
            diff_invert_colormap: false,
            diff_stretch_min: -0.5,
            diff_stretch_max: 0.5,
        }
    }
}

impl SavedDiffStyle {
    pub(crate) fn from_domain(style: TimelineDiffStyle) -> Self {
        Self {
            diff_colormap: Some(style.colormap),
            diff_invert_colormap: style.invert_colormap,
            diff_stretch_min: style.stretch_min,
            diff_stretch_max: style.stretch_max,
        }
    }

    pub(crate) fn colormap(self) -> ColormapId {
        self.diff_colormap.unwrap_or(ColormapId::RdBu)
    }

    pub(crate) fn to_domain(self) -> TimelineDiffStyle {
        TimelineDiffStyle {
            colormap: self.colormap(),
            invert_colormap: self.diff_invert_colormap,
            stretch_min: self.diff_stretch_min,
            stretch_max: self.diff_stretch_max,
        }
    }

    pub(crate) fn sanitize(&mut self) {
        if !self.diff_stretch_min.is_finite()
            || !self.diff_stretch_max.is_finite()
            || (self.diff_stretch_max - self.diff_stretch_min).abs() <= 1e-12
        {
            self.diff_stretch_min = -0.5;
            self.diff_stretch_max = 0.5;
        } else if self.diff_stretch_min > self.diff_stretch_max {
            std::mem::swap(&mut self.diff_stretch_min, &mut self.diff_stretch_max);
        }
    }
}

/// Tagged `v1` persisted raster layer entry in painter's order (bottom-to-top).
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
            id: None,
            path,
            visible,
            opacity,
            crs_override: crs_override.cloned(),
            style: style.cloned(),
            local_lens: None,
        })
    }

    /// Return `true` for time-series / temporal raster entries (`Timeline` or
    /// live `CatalogMosaic`) synced to `SceneClock`.
    pub(crate) const fn is_temporal(&self) -> bool {
        matches!(self, Self::Timeline(_) | Self::CatalogMosaic(_))
    }

    /// Return the stable persisted layer ID, if assigned.
    pub(crate) fn id(&self) -> Option<&str> {
        match self {
            Self::LocalRaster(e) => e.id.as_deref(),
            Self::RemoteCog(e) => e.id.as_deref(),
            Self::BandMath(e) => e.id.as_deref(),
            Self::Timeline(e) => e.id.as_deref(),
            Self::DemMosaic(e) => e.id.as_deref(),
            Self::CatalogMosaic(e) => e.id.as_deref(),
        }
    }

    fn id_mut(&mut self) -> &mut Option<String> {
        match self {
            Self::LocalRaster(e) => &mut e.id,
            Self::RemoteCog(e) => &mut e.id,
            Self::BandMath(e) => &mut e.id,
            Self::Timeline(e) => &mut e.id,
            Self::DemMosaic(e) => &mut e.id,
            Self::CatalogMosaic(e) => &mut e.id,
        }
    }

    /// Assign (or clear) this layer's stable persisted ID, normalizing
    /// whitespace-only IDs to `None`.
    pub(crate) fn set_id(&mut self, id: Option<String>) {
        *self.id_mut() = id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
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
            Self::LocalRaster(e) => e.crs_override.clone(),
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
            Self::LocalRaster(e) => e.style.clone(),
            Self::RemoteCog(e) => e.style.clone(),
            Self::BandMath(_) | Self::Timeline(_) | Self::DemMosaic(_) | Self::CatalogMosaic(_) => {
                None
            }
        }
    }

    pub(crate) fn sanitize(&mut self) -> bool {
        let cleaned_id = self
            .id()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        *self.id_mut() = cleaned_id;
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
    pub(crate) fn visit_local_paths_mut(&mut self, mut f: impl FnMut(&mut PathBuf)) {
        match self {
            Self::LocalRaster(e) => f(&mut e.path),
            Self::RemoteCog(_) | Self::DemMosaic(_) | Self::CatalogMosaic(_) => {}
            Self::BandMath(e) => {
                e.for_each_band_asset_mut(|src| src.visit_local_path_mut(&mut f));
            }
            Self::Timeline(e) => e.visit_local_paths_mut(f),
        }
    }

    /// Transform persisted `auth_mode` on every remote asset inside this entry
    /// using caller-supplied policy `map_mode` (keeping STAC origin-fencing
    /// rules outside persistence types).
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

impl OverlayLayer {
    pub(in crate::layers) fn saved_style(&self) -> Option<LayerStyleSpec> {
        match self.kind() {
            LayerKind::SingleRaster { asset, style, .. } => {
                style.saved_style(asset.source().as_ref(), asset.meta().spec)
            }
            LayerKind::BandMath(_)
            | LayerKind::Timeline(_)
            | LayerKind::DemMosaic(_)
            | LayerKind::CatalogMosaic(_) => None,
        }
    }

    pub(in crate::layers) fn persist_entry(&self) -> Option<SavedLayerEntry> {
        match self.kind() {
            LayerKind::SingleRaster { asset, .. } => Some(match asset.origin() {
                LayerOrigin::Local { path } => {
                    SavedLayerEntry::LocalRaster(SavedLocalRasterEntry {
                        id: None,
                        path: path.clone(),
                        visible: self.is_visible(),
                        opacity: self.opacity(),
                        crs_override: asset.geo().crs_override().cloned(),
                        style: self.saved_style(),
                        local_lens: self.saved_local_lens().map(Box::new),
                    })
                }
                LayerOrigin::Remote { meta, .. } => {
                    SavedLayerEntry::RemoteCog(SavedRemoteCogEntry {
                        id: None,
                        remote: meta.to_saved_ref(),
                        title: self.name().to_owned(),
                        visible: self.is_visible(),
                        opacity: self.opacity(),
                        style: self.saved_style(),
                        local_lens: self.saved_local_lens().map(Box::new),
                    })
                }
            }),
            LayerKind::BandMath(bm) => {
                Some(SavedLayerEntry::BandMath(Box::new(SavedBandMathEntry {
                    id: None,
                    title: self.name().to_owned(),
                    visible: self.is_visible(),
                    opacity: self.opacity(),
                    bands: bm
                        .bands
                        .iter()
                        .map(|b| match &b.operand {
                            BandMathOperand::Asset(a) => a.to_saved_band_asset(),
                            BandMathOperand::DemMosaic(dm) => SavedBandAssetSource::DemMosaic {
                                label: dm.preset().default_title().to_owned(),
                                preset: Some(dm.preset()),
                            },
                        })
                        .collect(),
                    qa: bm.qa.as_ref().map(RasterAsset::to_saved_band_asset),
                    style: bm.style.to_spec(bm.qa.is_some()),
                })))
            }
            LayerKind::Timeline(tl) => {
                Some(tl.to_saved_entry(self.name().to_owned(), self.is_visible(), self.opacity()))
            }
            LayerKind::DemMosaic(dm) => Some(SavedLayerEntry::DemMosaic(dm.to_saved_entry(
                self.name().to_owned(),
                self.is_visible(),
                self.opacity(),
            ))),
            LayerKind::CatalogMosaic(cm) => {
                let lens = cm.lens().clone();
                let compare = cm.compare();
                Some(SavedLayerEntry::CatalogMosaic(Box::new(
                    SavedCatalogMosaicEntry {
                        id: None,
                        title: self.name().to_owned(),
                        sensor_profile_id: cm.sensor_profile_id().map(str::to_owned),
                        lens: (lens != super::mosaic::CatalogMosaicLens::TrueColor).then_some(lens),
                        visible: self.is_visible(),
                        opacity: self.opacity(),
                        max_cloud_cover: cm.max_cloud_cover(),
                        compare: (compare != super::mosaic::CatalogMosaicCompareMode::Single)
                            .then_some(compare),
                        style: (!cm.is_style_default())
                            .then(|| cm.band_math_style().to_spec(cm.has_qa_support())),
                        qa_snow_user_overridden: cm.qa_snow_user_overridden().then_some(true),
                        diff: (!cm.is_diff_default())
                            .then(|| SavedDiffStyle::from_domain(cm.diff_style())),
                    },
                )))
            }
        }
    }
}
