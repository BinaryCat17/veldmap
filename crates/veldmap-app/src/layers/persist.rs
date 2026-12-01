//! Owned persistence snapshot DTOs ([`BandAssetPersistEntry`],
//! [`OverlayPersistEntry`], [`CatalogMosaicPersistEntry`]) and [`OverlayLayer`]
//! projection methods for `session.json` and `.veldmap.json` serialization
//! without coupling `layers/` to `crate::storage`.

use std::path::PathBuf;

use veldmap_core::tile::BandKey;
use veldmap_raster::ExternalBandMeta;

use crate::colormap::ColormapId;

use super::asset::{LayerOrigin, RasterAsset, StacCogAuthMode};
use super::band_math::{BandMathOperand, BandMathStyleSpec};
use super::crs_override::CrsOverride;
use super::dem_mosaic::{DemMosaicPersistEntry, DemMosaicPreset};
use super::layer::{LayerKind, OverlayLayer};
use super::local_lens::LocalLensSpec;
use super::mosaic::{CatalogMosaicCompareMode, CatalogMosaicLens, DynamicSceneMosaic};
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

/// Constituent local, remote, or virtual DEM mosaic operand snapshot inside
/// [`OverlayPersistEntry::BandMath`].
#[derive(Clone, Debug)]
pub(crate) enum BandAssetPersistEntry {
    Local {
        label: String,
        path: PathBuf,
        crs_override: Option<CrsOverride>,
        band: BandKey,
        band_name: Option<String>,
    },
    Remote {
        label: String,
        remote: RemoteAssetPersistInfo,
        band: BandKey,
        band_name: Option<String>,
    },
    DemMosaic {
        label: String,
        preset: DemMosaicPreset,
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
    pub(crate) recipe_id: Option<String>,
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

/// Owned persistence snapshot payload for a live [`super::mosaic::CatalogTemporalMosaic`]
/// layer inside [`OverlayPersistEntry::CatalogMosaic`].
#[derive(Clone, Debug)]
pub(crate) struct CatalogMosaicPersistEntry {
    pub(crate) title: String,
    pub(crate) sensor_profile_id: Option<String>,
    pub(crate) lens: CatalogMosaicLens,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) max_cloud_cover: f32,
    pub(crate) compare: CatalogMosaicCompareMode,
    pub(crate) style: BandMathStyleSpec,
    pub(crate) diff_colormap: ColormapId,
    pub(crate) diff_invert_colormap: bool,
    pub(crate) diff_stretch_min: f64,
    pub(crate) diff_stretch_max: f64,
}

/// Owned persistence snapshot of a loaded raster overlay layer (local raster,
/// remote COG, multi-asset `BandMath` recipe, multi-temporal `Timeline`,
/// `DemMosaic`, or `CatalogMosaic`) for `session.json` and `.veldmap.json`
/// serialization without coupling `layers` to `crate::storage`.
#[derive(Clone, Debug)]
pub(crate) enum OverlayPersistEntry {
    LocalRaster {
        path: PathBuf,
        visible: bool,
        opacity: f32,
        crs_override: Option<CrsOverride>,
        style: Option<LayerStyleSpec>,
        local_lens: Option<Box<LocalLensSpec>>,
    },
    RemoteCog {
        remote: RemoteAssetPersistInfo,
        title: String,
        is_scl: bool,
        visible: bool,
        opacity: f32,
        style: Option<LayerStyleSpec>,
        local_lens: Option<Box<LocalLensSpec>>,
    },
    BandMath {
        title: String,
        visible: bool,
        opacity: f32,
        bands: Vec<BandAssetPersistEntry>,
        qa: Option<BandAssetPersistEntry>,
        style: Box<BandMathStyleSpec>,
    },
    Timeline(Box<TimelinePersistEntry>),
    DemMosaic(DemMosaicPersistEntry),
    CatalogMosaic(Box<CatalogMosaicPersistEntry>),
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
                    local_lens: self.saved_local_lens().map(Box::new),
                },
                LayerOrigin::Remote { meta, .. } => OverlayPersistEntry::RemoteCog {
                    remote: meta.to_persist_info(),
                    title: self.name().to_owned(),
                    is_scl: meta.is_scl,
                    visible: self.is_visible(),
                    opacity: self.opacity(),
                    style: self.saved_style(),
                    local_lens: self.saved_local_lens().map(Box::new),
                },
            }),
            LayerKind::BandMath(bm) => Some(OverlayPersistEntry::BandMath {
                title: self.name().to_owned(),
                visible: self.is_visible(),
                opacity: self.opacity(),
                bands: bm
                    .bands
                    .iter()
                    .map(|b| match &b.operand {
                        BandMathOperand::Asset(a) => a.persist_band_asset(),
                        BandMathOperand::DemMosaic(dm) => BandAssetPersistEntry::DemMosaic {
                            label: dm.preset().default_title().to_owned(),
                            preset: dm.preset(),
                        },
                    })
                    .collect(),
                qa: bm.qa.as_ref().map(RasterAsset::persist_band_asset),
                style: Box::new(bm.style.to_spec()),
            }),
            LayerKind::Timeline(tl) => {
                Some(tl.to_persist_entry(self.name().to_owned(), self.is_visible(), self.opacity()))
            }
            LayerKind::DynamicMosaic(mosaic) => match mosaic.as_ref() {
                DynamicSceneMosaic::StaticGrid(dm) => Some(OverlayPersistEntry::DemMosaic(
                    dm.to_persist_entry(self.name().to_owned(), self.is_visible(), self.opacity()),
                )),
                DynamicSceneMosaic::CatalogTemporal(cm) => {
                    let diff = cm.diff_style();
                    Some(OverlayPersistEntry::CatalogMosaic(Box::new(
                        CatalogMosaicPersistEntry {
                            title: self.name().to_owned(),
                            sensor_profile_id: cm.sensor_profile_id().map(str::to_owned),
                            lens: cm.lens().clone(),
                            visible: self.is_visible(),
                            opacity: self.opacity(),
                            max_cloud_cover: cm.max_cloud_cover(),
                            compare: cm.compare(),
                            style: cm.band_math_style().to_spec(),
                            diff_colormap: diff.colormap,
                            diff_invert_colormap: diff.invert_colormap,
                            diff_stretch_min: diff.stretch_min,
                            diff_stretch_max: diff.stretch_max,
                        },
                    )))
                }
            },
        }
    }
}
