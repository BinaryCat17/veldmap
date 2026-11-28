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
use super::layer::{LayerKind, OverlayLayer};
use super::style::LayerStyleSpec;
use super::timeline::{TimelineCompareMode, TimelineEpochPersistEntry};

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
        canonical_url: String,
        auth_mode: StacCogAuthMode,
        external_bands: Vec<ExternalBandMeta>,
        stac_item_href: Option<String>,
        asset_key: Option<String>,
        band_index: u16,
    },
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
        canonical_url: String,
        title: String,
        auth_mode: StacCogAuthMode,
        external_bands: Vec<ExternalBandMeta>,
        is_scl: bool,
        stac_item_href: Option<String>,
        asset_key: Option<String>,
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
    Timeline {
        title: String,
        visible: bool,
        opacity: f32,
        epochs: Vec<TimelineEpochPersistEntry>,
        recipe_preset: Option<BandMathPreset>,
        band_math_style: Option<BandMathStyleSpec>,
        single_style: Option<LayerStyleSpec>,
        active_idx: usize,
        compare: TimelineCompareMode,
        max_cloud_cover: Option<f32>,
        diff_colormap: ColormapId,
        diff_invert_colormap: bool,
        diff_stretch_min: f64,
        diff_stretch_max: f64,
    },
}

impl OverlayLayer {
    pub(super) fn saved_style(&self) -> Option<LayerStyleSpec> {
        match self.kind() {
            LayerKind::SingleRaster { asset, style, .. } => {
                style.saved_style(asset.source().as_ref(), asset.meta().spec)
            }
            LayerKind::BandMath(_) | LayerKind::Timeline(_) => None,
        }
    }

    pub(super) fn persist_entry(&self) -> OverlayPersistEntry {
        match self.kind() {
            LayerKind::SingleRaster { asset, .. } => match asset.origin() {
                LayerOrigin::Local { path } => OverlayPersistEntry::LocalRaster {
                    path: path.clone(),
                    visible: self.is_visible(),
                    opacity: self.opacity(),
                    crs_override: asset.geo().crs_override().cloned(),
                    style: self.saved_style(),
                },
                LayerOrigin::Remote { meta, .. } => OverlayPersistEntry::RemoteCog {
                    canonical_url: meta.canonical_url.clone(),
                    title: self.name().to_owned(),
                    auth_mode: meta.auth_mode,
                    external_bands: meta.external_bands.clone(),
                    is_scl: meta.is_scl,
                    stac_item_href: meta.stac_item_href.clone(),
                    asset_key: meta.asset_key.clone(),
                    visible: self.is_visible(),
                    opacity: self.opacity(),
                    style: self.saved_style(),
                },
            },
            LayerKind::BandMath(bm) => OverlayPersistEntry::BandMath {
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
            },
            LayerKind::Timeline(tl) => {
                tl.to_persist_entry(self.name().to_owned(), self.is_visible(), self.opacity())
            }
        }
    }
}
