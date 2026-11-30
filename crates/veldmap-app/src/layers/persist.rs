//! Owned persistence snapshot DTOs ([`BandAssetPersistEntry`],
//! [`OverlayPersistEntry`]) and [`OverlayLayer`] projection methods for
//! `session.json` and `.veldmap.json` serialization without coupling `layers/`
//! to `crate::storage`.

use std::path::PathBuf;

use veldmap_raster::ExternalBandMeta;

use crate::colormap::ColormapId;

use super::asset::{LayerOrigin, RasterAsset, StacCogAuthMode};
use super::band_math::{BandMathPreset, BandMathStyleSpec};
use super::crs_override::CrsOverride;
use super::dem_mosaic::DemMosaicPersistEntry;
use super::layer::{LayerKind, OverlayLayer};
use super::style::LayerStyleSpec;
use super::timeline::{TimelineCompareMode, TimelineEpochPersistEntry};

/// Shared sanitized remote COG persistence fields embedded across
/// [`OverlayPersistEntry::RemoteCog`], [`BandAssetPersistEntry::Remote`], and
/// [`super::timeline::TimelineEpochPersistSource::RemoteSingle`].
#[derive(Clone, Debug)]
pub(crate) struct RemoteAssetPersistInfo {
    pub(crate) canonical_url: String,
    pub(crate) auth_mode: StacCogAuthMode,
    pub(crate) external_bands: Vec<ExternalBandMeta>,
    pub(crate) stac_item_href: Option<String>,
    pub(crate) asset_key: Option<String>,
}

/// Constituent local or remote asset snapshot inside
/// [`OverlayPersistEntry::BandMath`].
#[derive(Clone, Debug)]
pub(crate) enum BandAssetPersistEntry {
    Local {
        label: String,
        path: PathBuf,
        crs_override: Option<CrsOverride>,
        band_index: u16,
    },
    Remote {
        label: String,
        remote: RemoteAssetPersistInfo,
        band_index: u16,
    },
}

/// Owned persistence snapshot payload for a multi-temporal `Timeline` layer
/// inside [`OverlayPersistEntry::Timeline`].
#[derive(Clone, Debug)]
pub(crate) struct TimelinePersistEntry {
    pub(crate) title: String,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) epochs: Vec<TimelineEpochPersistEntry>,
    pub(crate) recipe_preset: Option<BandMathPreset>,
    pub(crate) band_math_style: Option<BandMathStyleSpec>,
    pub(crate) single_style: Option<LayerStyleSpec>,
    pub(crate) active_idx: usize,
    pub(crate) compare: TimelineCompareMode,
    pub(crate) max_cloud_cover: Option<f32>,
    pub(crate) diff_colormap: ColormapId,
    pub(crate) diff_invert_colormap: bool,
    pub(crate) diff_stretch_min: f64,
    pub(crate) diff_stretch_max: f64,
}

/// Owned persistence snapshot of a loaded raster overlay layer (local raster,
/// remote COG, multi-asset `BandMath` recipe, or multi-temporal `Timeline`)
/// for `session.json` and `.veldmap.json` serialization without coupling
/// `layers` to `crate::storage::wire` or `crate::storage::layers`.
#[derive(Clone, Debug)]
pub(crate) enum OverlayPersistEntry {
    LocalRaster {
        path: PathBuf,
        visible: bool,
        opacity: f32,
        crs_override: Option<CrsOverride>,
        style: Option<LayerStyleSpec>,
    },
    RemoteCog {
        remote: RemoteAssetPersistInfo,
        title: String,
        is_scl: bool,
        visible: bool,
        opacity: f32,
        style: Option<LayerStyleSpec>,
    },
    BandMath {
        title: String,
        visible: bool,
        opacity: f32,
        bands: Vec<BandAssetPersistEntry>,
        scl: Option<BandAssetPersistEntry>,
        style: BandMathStyleSpec,
    },
    Timeline(Box<TimelinePersistEntry>),
    DemMosaic(DemMosaicPersistEntry),
}

impl OverlayLayer {
    pub(super) fn saved_style(&self) -> Option<LayerStyleSpec> {
        match self.kind() {
            LayerKind::SingleRaster { asset, style, .. } => {
                style.saved_style(asset.source().as_ref(), asset.meta().spec)
            }
            LayerKind::BandMath(_) | LayerKind::Timeline(_) | LayerKind::DynamicMosaic(_) => None,
        }
    }

    pub(super) fn persist_entry(&self) -> Option<OverlayPersistEntry> {
        match self.kind() {
            LayerKind::SingleRaster { asset, .. } => Some(match asset.origin() {
                LayerOrigin::Local { path } => OverlayPersistEntry::LocalRaster {
                    path: path.clone(),
                    visible: self.is_visible(),
                    opacity: self.opacity(),
                    crs_override: asset.geo().crs_override().cloned(),
                    style: self.saved_style(),
                },
                LayerOrigin::Remote { meta, .. } => OverlayPersistEntry::RemoteCog {
                    remote: meta.to_persist_info(),
                    title: self.name().to_owned(),
                    is_scl: meta.is_scl,
                    visible: self.is_visible(),
                    opacity: self.opacity(),
                    style: self.saved_style(),
                },
            }),
            LayerKind::BandMath(bm) => Some(OverlayPersistEntry::BandMath {
                title: self.name().to_owned(),
                visible: self.is_visible(),
                opacity: self.opacity(),
                bands: bm
                    .bands
                    .iter()
                    .map(RasterAsset::persist_band_asset)
                    .collect(),
                scl: bm.scl.as_ref().map(RasterAsset::persist_band_asset),
                style: bm.style.to_spec(),
            }),
            LayerKind::Timeline(tl) => {
                Some(tl.to_persist_entry(self.name().to_owned(), self.is_visible(), self.opacity()))
            }
            LayerKind::DynamicMosaic(mosaic) => mosaic.as_static_grid().map(|dm| {
                OverlayPersistEntry::DemMosaic(dm.to_persist_entry(
                    self.name().to_owned(),
                    self.is_visible(),
                    self.opacity(),
                ))
            }),
        }
    }
}
