//! Topmost overlay hit-testing, single-pass [`ResolvedProbe`] resolution,
//! cache-key generation, and [`CursorReadout`] metadata construction.

use veldmap_core::expr::DiffSign;
use veldmap_core::tile::PixelFormat;

use crate::colormap::CategoricalPaletteId;

use super::super::LayerId;
use super::super::asset::{RasterAsset, has_affine_scaling};
use super::super::band_math::{
    BandMathBand, BandMathOperand, BandMathStyle, finest_gsd_asset_index, finest_gsd_band_index,
};
use super::super::dem_mosaic::GeocellCoord;
pub(super) use super::super::eval::asset_pixel_at;
use super::super::layer::{LayerKind, OverlayLayer};
use super::super::mosaic::{
    CatalogMosaicCompareMode, CatalogSceneSlot, CatalogSceneSlotKey, SceneProvenance,
};
use super::super::scene_content::SceneContent;
use super::super::stack::LayerStack;
use super::super::style::LayerStyle;
use super::super::timeline::{TimelineCompareMode, TimelineEpoch, TimelineLayerData};
use super::{
    BandProbeKey, CursorEpochSide, CursorReadout, CursorReadoutValue, CursorSwipeFilter, ProbeKey,
    SceneProbeKey,
};

#[derive(Clone, Copy)]
pub(super) struct ProbeTarget {
    pub(super) pixel: (u32, u32),
    pub(super) lat_deg: f64,
    pub(super) lon_deg: f64,
}

/// One resolved band slot inside [`ResolvedSceneContent::Bands`]: either an
/// open raster asset with its physical value scale (`1.0`, `value_scale`, or
/// `vertical_to_metres * value_scale` for open `DemMosaic` geocells) or an
/// unavailable virtual geocell placeholder.
#[derive(Clone)]
pub(super) enum ResolvedBandSlot<'a> {
    Open {
        asset: &'a RasterAsset,
        value_scale: f64,
    },
    Unavailable {
        label: String,
    },
}

impl<'a> ResolvedBandSlot<'a> {
    pub(super) fn asset(&self) -> Option<&'a RasterAsset> {
        match self {
            Self::Open { asset, .. } => Some(asset),
            Self::Unavailable { .. } => None,
        }
    }
}

/// Borrowed raster content for one scene inside a [`ResolvedScene`].
///
/// Virtual `BandMathOperand::DemMosaic` bands are resolved at `(lat_deg, lon_deg)`
/// during probe resolution so downstream key generation and sampling see one
/// uniform [`Self::Bands`] representation.
#[derive(Clone)]
pub(super) enum ResolvedSceneContent<'a> {
    Single(&'a RasterAsset),
    Bands {
        bands: Vec<ResolvedBandSlot<'a>>,
        qa: Option<&'a RasterAsset>,
        ref_band_idx: usize,
        is_remote: bool,
    },
}

impl<'a> ResolvedSceneContent<'a> {
    fn from_band_assets(bands: &'a [RasterAsset], qa: Option<&'a RasterAsset>) -> Self {
        let ref_band_idx = finest_gsd_asset_index(bands);
        let is_remote = bands.iter().chain(qa).any(|a| a.source().is_remote());
        Self::Bands {
            bands: bands
                .iter()
                .map(|asset| ResolvedBandSlot::Open {
                    asset,
                    value_scale: 1.0,
                })
                .collect(),
            qa,
            ref_band_idx,
            is_remote,
        }
    }

    fn from_scene_content(content: &'a SceneContent) -> Self {
        match content {
            SceneContent::Single(asset) => Self::Single(asset),
            SceneContent::BandSet { bands, qa } => {
                Self::from_band_assets(bands.as_slice(), qa.as_deref())
            }
        }
    }

    fn from_band_operands(
        bands: &'a [BandMathBand],
        qa: Option<&'a RasterAsset>,
        lat_deg: f64,
        lon_deg: f64,
    ) -> Self {
        let coord = GeocellCoord::from_lat_lon(lat_deg, lon_deg);
        let ref_band_idx = finest_gsd_band_index(bands);
        let is_remote = bands.iter().any(|b| match &b.operand {
            BandMathOperand::Asset(a) => a.source().is_remote(),
            BandMathOperand::DemMosaic(_) => true,
        }) || qa.is_some_and(|a| a.source().is_remote());
        let resolved = bands
            .iter()
            .map(|b| match &b.operand {
                BandMathOperand::Asset(asset) => ResolvedBandSlot::Open {
                    asset,
                    value_scale: b.value_scale,
                },
                BandMathOperand::DemMosaic(dm) => {
                    if let Some(c) = coord
                        && let Some(asset) = dm.open_asset(c)
                    {
                        ResolvedBandSlot::Open {
                            asset,
                            value_scale: asset.vertical_to_metres() * b.value_scale,
                        }
                    } else {
                        ResolvedBandSlot::Unavailable { label: b.label() }
                    }
                }
            })
            .collect();
        Self::Bands {
            bands: resolved,
            qa,
            ref_band_idx,
            is_remote,
        }
    }

    pub(super) fn reference_asset(&self) -> Option<&'a RasterAsset> {
        match self {
            Self::Single(asset) => Some(asset),
            Self::Bands {
                bands,
                ref_band_idx,
                ..
            } => bands
                .get(*ref_band_idx)
                .and_then(ResolvedBandSlot::asset)
                .or_else(|| bands.iter().find_map(ResolvedBandSlot::asset)),
        }
    }

    pub(super) fn is_remote(&self) -> bool {
        match self {
            Self::Single(asset) => asset.source().is_remote(),
            Self::Bands { is_remote, .. } => *is_remote,
        }
    }

    fn for_each_open_asset(&self, mut f: impl FnMut(&'a RasterAsset)) {
        match self {
            Self::Single(asset) => f(asset),
            Self::Bands { bands, qa, .. } => {
                for slot in bands {
                    if let ResolvedBandSlot::Open { asset, .. } = slot {
                        f(asset);
                    }
                }
                if let Some(q) = qa {
                    f(q);
                }
            }
        }
    }

    fn output_units(&self, band_math_style: Option<&BandMathStyle>) -> Option<String> {
        match self {
            Self::Single(asset) => asset.band_units(),
            Self::Bands {
                bands,
                ref_band_idx,
                ..
            } => {
                let style = band_math_style?;
                let ref_asset = bands.get(*ref_band_idx).and_then(ResolvedBandSlot::asset);
                style.resolve_output_units(ref_asset)
            }
        }
    }
}

/// Backing DEM raster source for an analytical `3×3` terrain probe: either an
/// open local/remote asset or an unopened `DemMosaic` geocell URL opened lazily
/// on Click-to-Inspect.
pub(super) enum TerrainProbeSource<'a> {
    Open(&'a RasterAsset),
    LazyGeocellUrl(String),
}

/// One resolved scene in a single-epoch [`ResolvedProbeTarget::SceneStack`] or
/// dual-epoch [`ResolvedProbeTarget::DiffStack`], ordered topmost-first.
pub(super) struct ResolvedScene<'a> {
    pub(super) content: ResolvedSceneContent<'a>,
    pub(super) pixel: Option<(u32, u32)>,
    pub(super) provenance: Option<SceneProvenance>,
}

/// Unified 3-way probe target resolved once from `LayerStack` so cache key
/// generation, readout metadata construction, and background job submission
/// never re-dispatch across `LayerKind` / `Timeline` / mosaic variants.
pub(super) enum ResolvedProbeTarget<'a> {
    /// 1 scene (`SingleRaster`, `BandMath`, non-diff `Timeline`) or 1..N
    /// topmost-first scenes (`CatalogMosaic`) with cloud-hole/nodata fallthrough.
    SceneStack {
        scenes: Vec<ResolvedScene<'a>>,
        band_math_style: Option<&'a BandMathStyle>,
        style_rev: u64,
        categorical_palette: Option<CategoricalPaletteId>,
        has_affine_scaling: bool,
        log10_db: bool,
        source_pixel_size_m: Option<(f64, f64)>,
    },
    /// Dual-epoch scalar difference (`B - A` or `A - B` per `diff_sign`):
    /// 1-element stacks for `Timeline` `ScalarDiff`, or 1..N topmost-first
    /// stacks for `CatalogMosaicDiff`.
    DiffStack {
        label_a: String,
        label_b: String,
        diff_sign: DiffSign,
        scenes_a: Vec<ResolvedScene<'a>>,
        scenes_b: Vec<ResolvedScene<'a>>,
        band_math_style: Option<&'a BandMathStyle>,
        style_rev: u64,
        source_pixel_size_m: Option<(f64, f64)>,
    },
    /// Analytical `3×3` terrain relief (`Elevation`, `Slope (°)`, `Aspect`):
    /// local/remote DEM relief, open `DemMosaic` geocell, or lazy unopened
    /// `DemMosaic` geocell URL (Click-to-Inspect only).
    Terrain {
        source: TerrainProbeSource<'a>,
        units: Option<String>,
        has_affine_scaling: bool,
        log10_db: bool,
        vertical_label: Option<String>,
    },
}

pub(in crate::layers) struct ResolvedProbe<'a> {
    pub(in crate::layers) layer_id: LayerId,
    pub(in crate::layers) supports_scalar_time_series: bool,
    pub(super) display_name: String,
    pub(super) is_remote: bool,
    pub(super) target: ProbeTarget,
    pub(super) provenance: Option<SceneProvenance>,
    pub(super) kind: ResolvedProbeTarget<'a>,
}

fn layer_supports_scalar_time_series(layer: &OverlayLayer) -> bool {
    match layer.kind() {
        LayerKind::SingleRaster {
            asset, local_lens, ..
        } => match local_lens.as_deref() {
            Some(lens) => lens.style().is_scalar(),
            None => match asset.meta().spec.band {
                veldmap_core::tile::BandKey::Index(_) | veldmap_core::tile::BandKey::Named(_) => {
                    true
                }
                veldmap_core::tile::BandKey::Display => {
                    asset.source().description().data_bands().next().is_some()
                }
            },
        },
        LayerKind::BandMath(bm) => bm.style.is_scalar(),
        LayerKind::Timeline(tl) => tl.band_math_style().is_none_or(|s| s.is_scalar()),
        LayerKind::DemMosaic(_) => true,
        LayerKind::CatalogMosaic(cm) => {
            cm.lens().is_analytical() && cm.band_math_style().is_scalar()
        }
    }
}

fn content_is_remote(content: &SceneContent) -> bool {
    content.any_asset(|a| a.source().is_remote())
}

fn timeline_epoch_provenance(epoch: &TimelineEpoch) -> SceneProvenance {
    SceneProvenance {
        scene_id: epoch.label().to_owned(),
        acquisition_utc: Some(epoch.sort_key().to_owned()),
        date_label: epoch.date_label().to_owned(),
        mgrs_tile: None,
        cloud_cover: epoch.cloud_cover(),
    }
}

fn resolve_single_asset_target<'a>(
    asset: &'a RasterAsset,
    style: &'a LayerStyle,
    pixel: (u32, u32),
    provenance: Option<SceneProvenance>,
) -> ResolvedProbeTarget<'a> {
    let spec = asset.meta().spec;
    let band_info = asset.description().band_info(spec.band);
    let has_affine = band_info.is_some_and(has_affine_scaling);
    let log10_db =
        spec.format == PixelFormat::R32Float && style.scientific().preset().is_log10_db();
    if style.is_relief() && spec.format == PixelFormat::R32Float {
        ResolvedProbeTarget::Terrain {
            source: TerrainProbeSource::Open(asset),
            units: band_info.and_then(|b| b.units.clone()),
            has_affine_scaling: has_affine,
            log10_db,
            vertical_label: asset.vertical_label(),
        }
    } else {
        ResolvedProbeTarget::SceneStack {
            scenes: vec![ResolvedScene {
                content: ResolvedSceneContent::Single(asset),
                pixel: Some(pixel),
                provenance,
            }],
            band_math_style: None,
            style_rev: 0,
            categorical_palette: Some(style.categorical_palette()),
            has_affine_scaling: has_affine,
            log10_db,
            source_pixel_size_m: asset.geo().source_pixel_size_m(),
        }
    }
}

fn timeline_probe_epoch(
    tl: &TimelineLayerData,
    forced_side: Option<CursorEpochSide>,
) -> Option<(&TimelineEpoch, &SceneContent)> {
    let pick = |idx: usize| {
        let epoch = tl.epoch(idx)?;
        let content = tl.epoch_content(idx)?;
        Some((epoch, content))
    };
    let active_idx = tl.active_idx();
    if let Some(side) = forced_side {
        let ref_idx = match tl.compare() {
            TimelineCompareMode::EpochSwipe { ref_idx }
            | TimelineCompareMode::ScalarDiff { ref_idx }
            | TimelineCompareMode::CrossFade { ref_idx, .. } => Some(ref_idx),
            TimelineCompareMode::Single => None,
        };
        return match (side, ref_idx) {
            (CursorEpochSide::EpochA, Some(ri)) => pick(ri),
            (CursorEpochSide::EpochB, _) | (CursorEpochSide::EpochA, None) => pick(active_idx),
        };
    }
    match tl.compare() {
        TimelineCompareMode::CrossFade {
            ref_idx, blend_t, ..
        } if blend_t < 0.5 && ref_idx != active_idx => pick(ref_idx).or_else(|| pick(active_idx)),
        _ => pick(active_idx),
    }
}

fn collect_covering_catalog_scenes<'a>(
    iter: impl DoubleEndedIterator<Item = (&'a CatalogSceneSlotKey, &'a CatalogSceneSlot)>,
    lat_deg: f64,
    lon_deg: f64,
) -> Vec<ResolvedScene<'a>> {
    // Reverse back-to-front painter's order so index 0 is the topmost/last-drawn
    // scene, matching GPU fragment-`discard` precedence pixel-for-pixel.
    iter.rev()
        .filter_map(|(_, slot)| {
            let pixel = asset_pixel_at(slot.content.reference_asset(), lat_deg, lon_deg)?;
            Some(ResolvedScene {
                content: ResolvedSceneContent::from_scene_content(&slot.content),
                pixel: Some(pixel),
                provenance: Some(slot.provenance.clone()),
            })
        })
        .collect()
}

fn resolve_layer_probe(
    layer: &OverlayLayer,
    lat_deg: f64,
    lon_deg: f64,
    allow_unopened_mosaic: bool,
    forced_epoch_side: Option<CursorEpochSide>,
) -> Option<ResolvedProbe<'_>> {
    let layer_id = layer.id();
    let supports_scalar_time_series = layer_supports_scalar_time_series(layer);
    match layer.kind() {
        LayerKind::SingleRaster {
            asset,
            style,
            local_lens,
            ..
        } => {
            if let Some(lens) = local_lens.as_deref() {
                let ref_asset = lens.band_assets().first().unwrap_or(asset);
                let pixel = asset_pixel_at(ref_asset, lat_deg, lon_deg)?;
                return Some(ResolvedProbe {
                    layer_id,
                    supports_scalar_time_series,
                    display_name: layer.name().to_owned(),
                    is_remote: layer.is_remote(),
                    target: ProbeTarget {
                        pixel,
                        lat_deg,
                        lon_deg,
                    },
                    provenance: None,
                    kind: ResolvedProbeTarget::SceneStack {
                        scenes: vec![ResolvedScene {
                            content: ResolvedSceneContent::from_band_assets(
                                lens.band_assets(),
                                None,
                            ),
                            pixel: Some(pixel),
                            provenance: None,
                        }],
                        band_math_style: Some(lens.style()),
                        style_rev: lens.style().style_rev(),
                        categorical_palette: None,
                        has_affine_scaling: false,
                        log10_db: false,
                        source_pixel_size_m: ref_asset.geo().source_pixel_size_m(),
                    },
                });
            }
            let pixel = asset_pixel_at(asset, lat_deg, lon_deg)?;
            Some(ResolvedProbe {
                layer_id,
                supports_scalar_time_series,
                display_name: layer.name().to_owned(),
                is_remote: layer.is_remote(),
                target: ProbeTarget {
                    pixel,
                    lat_deg,
                    lon_deg,
                },
                provenance: None,
                kind: resolve_single_asset_target(asset, style, pixel, None),
            })
        }
        LayerKind::BandMath(bm) => {
            let ref_asset = bm.reference_asset()?;
            let pixel = asset_pixel_at(ref_asset, lat_deg, lon_deg)?;
            Some(ResolvedProbe {
                layer_id,
                supports_scalar_time_series,
                display_name: layer.name().to_owned(),
                is_remote: layer.is_remote(),
                target: ProbeTarget {
                    pixel,
                    lat_deg,
                    lon_deg,
                },
                provenance: None,
                kind: ResolvedProbeTarget::SceneStack {
                    scenes: vec![ResolvedScene {
                        content: ResolvedSceneContent::from_band_operands(
                            bm.bands.as_slice(),
                            bm.qa.as_ref(),
                            lat_deg,
                            lon_deg,
                        ),
                        pixel: Some(pixel),
                        provenance: None,
                    }],
                    band_math_style: Some(&bm.style),
                    style_rev: bm.style.style_rev(),
                    categorical_palette: None,
                    has_affine_scaling: false,
                    log10_db: false,
                    source_pixel_size_m: ref_asset.geo().source_pixel_size_m(),
                },
            })
        }
        LayerKind::Timeline(tl) => {
            let (epoch, content) = timeline_probe_epoch(tl, forced_epoch_side)?;
            let pixel = asset_pixel_at(content.reference_asset(), lat_deg, lon_deg)?;
            let target = ProbeTarget {
                pixel,
                lat_deg,
                lon_deg,
            };

            if forced_epoch_side.is_none()
                && tl.is_scalar_diff_ready()
                && let TimelineCompareMode::ScalarDiff { ref_idx } = tl.compare()
                && let Some((content_b, content_a)) = tl.active_and_ref_content()
            {
                let date_tag = tl
                    .active_epoch()
                    .map(|e| format!(" [{}]", e.date_label()))
                    .unwrap_or_default();
                let display_name = format!("{}{date_tag}", layer.name());
                let is_remote = content_is_remote(content_a) || content_is_remote(content_b);
                let label_a = tl
                    .epoch(ref_idx)
                    .map_or("A", TimelineEpoch::date_label)
                    .to_owned();
                let label_b = tl
                    .active_epoch()
                    .map_or("B", TimelineEpoch::date_label)
                    .to_owned();
                let style_rev = tl.band_math_style().map_or(0, BandMathStyle::style_rev);
                let diff_sign = tl
                    .band_math_style()
                    .map_or(DiffSign::PostMinusPre, BandMathStyle::diff_sign);
                let prov_a = tl.epoch(ref_idx).map(timeline_epoch_provenance);
                let prov_b = tl.active_epoch().map(timeline_epoch_provenance);
                let pixel_a = asset_pixel_at(content_a.reference_asset(), lat_deg, lon_deg);
                return Some(ResolvedProbe {
                    layer_id,
                    supports_scalar_time_series,
                    display_name,
                    is_remote,
                    target,
                    provenance: prov_b.clone(),
                    kind: ResolvedProbeTarget::DiffStack {
                        label_a,
                        label_b,
                        diff_sign,
                        scenes_a: vec![ResolvedScene {
                            content: ResolvedSceneContent::from_scene_content(content_a),
                            pixel: pixel_a,
                            provenance: prov_a,
                        }],
                        scenes_b: vec![ResolvedScene {
                            content: ResolvedSceneContent::from_scene_content(content_b),
                            pixel: Some(pixel),
                            provenance: prov_b,
                        }],
                        band_math_style: tl.band_math_style(),
                        style_rev,
                        source_pixel_size_m: tl.source_pixel_size_m(),
                    },
                });
            }

            let display_name = format!("{} [{}]", layer.name(), epoch.date_label());
            let is_remote = content_is_remote(content);
            let prov = timeline_epoch_provenance(epoch);
            let kind = match content {
                SceneContent::Single(asset) => resolve_single_asset_target(
                    asset,
                    tl.single_layer_style()?,
                    pixel,
                    Some(prov.clone()),
                ),
                SceneContent::BandSet { bands, qa } => {
                    let style = tl.band_math_style()?;
                    ResolvedProbeTarget::SceneStack {
                        scenes: vec![ResolvedScene {
                            content: ResolvedSceneContent::from_band_assets(
                                bands.as_slice(),
                                qa.as_deref(),
                            ),
                            pixel: Some(pixel),
                            provenance: Some(prov.clone()),
                        }],
                        band_math_style: Some(style),
                        style_rev: style.style_rev(),
                        categorical_palette: None,
                        has_affine_scaling: false,
                        log10_db: false,
                        source_pixel_size_m: content.source_pixel_size_m(),
                    }
                }
            };
            Some(ResolvedProbe {
                layer_id,
                supports_scalar_time_series,
                display_name,
                is_remote,
                target,
                provenance: Some(prov),
                kind,
            })
        }
        LayerKind::DemMosaic(dm) => {
            let coord = GeocellCoord::from_lat_lon(lat_deg, lon_deg)?;
            let display_name = format!("{} [{}]", layer.name(), coord.short_label());
            if let Some(asset) = dm.open_asset(coord) {
                let pixel = asset_pixel_at(asset, lat_deg, lon_deg)?;
                return Some(ResolvedProbe {
                    layer_id,
                    supports_scalar_time_series,
                    display_name,
                    is_remote: true,
                    target: ProbeTarget {
                        pixel,
                        lat_deg,
                        lon_deg,
                    },
                    provenance: None,
                    kind: ResolvedProbeTarget::Terrain {
                        source: TerrainProbeSource::Open(asset),
                        units: Some("m".to_owned()),
                        has_affine_scaling: false,
                        log10_db: false,
                        vertical_label: asset
                            .vertical_label()
                            .or_else(|| Some(dm.vertical_label().to_owned())),
                    },
                });
            }
            if !allow_unopened_mosaic || dm.is_negative_ocean(coord) {
                return None;
            }
            Some(ResolvedProbe {
                layer_id,
                supports_scalar_time_series,
                display_name,
                is_remote: true,
                target: ProbeTarget {
                    pixel: (0, 0),
                    lat_deg,
                    lon_deg,
                },
                provenance: None,
                kind: ResolvedProbeTarget::Terrain {
                    source: TerrainProbeSource::LazyGeocellUrl(dm.geocell_url(coord)),
                    units: Some("m".to_owned()),
                    has_affine_scaling: false,
                    log10_db: false,
                    vertical_label: Some(dm.vertical_label().to_owned()),
                },
            })
        }
        LayerKind::CatalogMosaic(cm) => {
            if cm.is_too_coarse() {
                return None;
            }
            let style = cm.band_math_style();
            let style_rev = style.style_rev();
            let source_pixel_size_m = cm.source_pixel_size_m();
            let (date_a_opt, date_b_utc) = cm.target_dates();
            let date_b = date_b_utc.format_iso();
            let date_a = date_a_opt.map(veldmap_core::clock::UtcDate::format_iso);

            // ScalarDiff (when not overridden by an intra-layer Epoch A/B swipe).
            if forced_epoch_side.is_none()
                && cm.compare() == CatalogMosaicCompareMode::ScalarDiff
                && cm.has_active_comparison()
                && cm.supports_scalar_diff()
            {
                let scenes_a =
                    collect_covering_catalog_scenes(cm.ready_epoch_a_iter(), lat_deg, lon_deg);
                let scenes_b =
                    collect_covering_catalog_scenes(cm.ready_epoch_b_iter(), lat_deg, lon_deg);
                if scenes_a.is_empty() && scenes_b.is_empty() {
                    return None;
                }
                let primary = scenes_b.first().or_else(|| scenes_a.first())?;
                let is_remote = scenes_a
                    .iter()
                    .chain(scenes_b.iter())
                    .any(|s| s.content.is_remote());
                let label_a = scenes_a
                    .first()
                    .and_then(|s| s.provenance.as_ref())
                    .map(|p| p.date_label.clone())
                    .filter(|d| !d.is_empty())
                    .or(date_a)
                    .unwrap_or_else(|| "A".to_owned());
                let label_b = scenes_b
                    .first()
                    .and_then(|s| s.provenance.as_ref())
                    .map(|p| p.date_label.clone())
                    .filter(|d| !d.is_empty())
                    .unwrap_or(date_b);
                let diff_sign = style.diff_sign();
                let diff_pair = match diff_sign {
                    DiffSign::PostMinusPre => format!("{label_b} - {label_a}"),
                    DiffSign::PreMinusPost => format!("{label_a} - {label_b}"),
                };
                let display_name = format!("{} [Δ {diff_pair}]", layer.name());
                return Some(ResolvedProbe {
                    layer_id,
                    supports_scalar_time_series,
                    display_name,
                    is_remote,
                    target: ProbeTarget {
                        pixel: primary.pixel?,
                        lat_deg,
                        lon_deg,
                    },
                    provenance: primary.provenance.clone(),
                    kind: ResolvedProbeTarget::DiffStack {
                        label_a,
                        label_b,
                        diff_sign,
                        scenes_a,
                        scenes_b,
                        band_math_style: Some(style),
                        style_rev,
                        source_pixel_size_m,
                    },
                });
            }

            // Single-epoch or per-side swipe stack.
            let use_epoch_a = match forced_epoch_side {
                Some(CursorEpochSide::EpochA) => cm.has_active_comparison(),
                Some(CursorEpochSide::EpochB) => false,
                None => matches!(
                    cm.compare(),
                    CatalogMosaicCompareMode::CrossFade { blend_t }
                        if blend_t < 0.5 && cm.has_active_comparison()
                ),
            };
            let (scenes, date_tag) = if use_epoch_a {
                let s = collect_covering_catalog_scenes(cm.ready_epoch_a_iter(), lat_deg, lon_deg);
                (s, date_a.unwrap_or(date_b))
            } else {
                let s = collect_covering_catalog_scenes(cm.ready_epoch_b_iter(), lat_deg, lon_deg);
                (s, date_b)
            };
            let first = scenes.first()?;
            let first_pixel = first.pixel?;
            let first_prov = first.provenance.clone();
            let is_remote = scenes.iter().any(|s| s.content.is_remote());
            let actual_date_tag = first_prov
                .as_ref()
                .map(|p| p.date_label.as_str())
                .filter(|d| !d.is_empty())
                .unwrap_or(date_tag.as_str());
            let display_name = format!("{} [{actual_date_tag}]", layer.name());
            Some(ResolvedProbe {
                layer_id,
                supports_scalar_time_series,
                display_name,
                is_remote,
                target: ProbeTarget {
                    pixel: first_pixel,
                    lat_deg,
                    lon_deg,
                },
                provenance: first_prov,
                kind: ResolvedProbeTarget::SceneStack {
                    scenes,
                    band_math_style: Some(style),
                    style_rev,
                    categorical_palette: None,
                    has_affine_scaling: false,
                    log10_db: false,
                    source_pixel_size_m,
                },
            })
        }
    }
}

fn filter_for_layer(
    layer: &OverlayLayer,
    swipe_filter: Option<CursorSwipeFilter>,
) -> Option<Option<CursorEpochSide>> {
    if !layer.is_active() {
        return None;
    }
    match swipe_filter {
        Some(CursorSwipeFilter::ExcludeLayer(id)) if id == layer.id() => None,
        Some(CursorSwipeFilter::IntraLayerEpoch { layer_id, side }) if layer_id == layer.id() => {
            Some(Some(side))
        }
        _ => Some(None),
    }
}

pub(in crate::layers) fn resolve_topmost_probe(
    stack: &LayerStack,
    lat_deg: f64,
    lon_deg: f64,
    swipe_filter: Option<CursorSwipeFilter>,
) -> Option<ResolvedProbe<'_>> {
    // Primary hover pass lets translucent `Hillshade + Multiply` terrain drape
    // fall through to the underlying optical/analytical Lens so hovering shows
    // NDVI/reflectance rather than getting hijacked by the shading modifier.
    let primary = stack
        .iter_effective_top_to_bottom()
        .filter(|layer| !layer.is_multiply_hillshade())
        .find_map(|layer| {
            let forced_side = filter_for_layer(layer, swipe_filter)?;
            resolve_layer_probe(layer, lat_deg, lon_deg, false, forced_side)
        });
    if primary.is_some() {
        return primary;
    }
    // Fallback: if no optical/analytical layer covers the cursor, report the
    // bare `Hillshade + Multiply` terrain readout.
    stack
        .iter_effective_top_to_bottom()
        .filter(|layer| layer.is_multiply_hillshade())
        .find_map(|layer| {
            let forced_side = filter_for_layer(layer, swipe_filter)?;
            resolve_layer_probe(layer, lat_deg, lon_deg, false, forced_side)
        })
}

/// Resolve every active raster layer covering `(lat_deg, lon_deg)` in
/// effective visual top-to-bottom order (honoring `swipe_filter` for both
/// between-layer and intra-layer `Epoch A <-> B` swipe curtains, and reporting
/// both Terrain Drape and underlying optical/analytical Lenses).
pub(in crate::layers) fn resolve_all_layer_probes(
    stack: &LayerStack,
    lat_deg: f64,
    lon_deg: f64,
    swipe_filter: Option<CursorSwipeFilter>,
) -> Vec<ResolvedProbe<'_>> {
    stack
        .iter_effective_top_to_bottom()
        .filter_map(|layer| {
            let forced_side = filter_for_layer(layer, swipe_filter)?;
            resolve_layer_probe(layer, lat_deg, lon_deg, true, forced_side)
        })
        .collect()
}

fn band_probe_key(asset: &RasterAsset, pixel: (u32, u32)) -> BandProbeKey {
    let spec = asset.meta().spec;
    BandProbeKey {
        source: asset.source_id(),
        relaid: asset.geo().relaid(),
        band: spec.band,
        format: spec.format,
        decode_rev: spec.decode_rev,
        pixel,
    }
}

fn scene_probe_key(scene: &ResolvedScene<'_>, target: ProbeTarget) -> SceneProbeKey {
    let mut bands = [None; 5];
    let mut idx = 0usize;
    scene.content.for_each_open_asset(|asset| {
        if idx < 5 {
            let pixel = asset_pixel_at(asset, target.lat_deg, target.lon_deg);
            if let Some(px) = pixel {
                bands[idx] = Some(band_probe_key(asset, px));
            }
            idx += 1;
        }
    });
    SceneProbeKey { bands }
}

impl ResolvedProbe<'_> {
    pub(super) fn probe_key(&self) -> Option<ProbeKey> {
        match &self.kind {
            ResolvedProbeTarget::SceneStack {
                scenes,
                style_rev,
                categorical_palette,
                ..
            } => Some(ProbeKey::SceneStack {
                layer_id: self.layer_id,
                style_rev: *style_rev,
                categorical_palette: *categorical_palette,
                scenes: scenes
                    .iter()
                    .map(|s| scene_probe_key(s, self.target))
                    .collect(),
            }),
            ResolvedProbeTarget::DiffStack {
                scenes_a,
                scenes_b,
                style_rev,
                ..
            } => Some(ProbeKey::DiffStack {
                layer_id: self.layer_id,
                style_rev: *style_rev,
                scenes_a: scenes_a
                    .iter()
                    .map(|s| scene_probe_key(s, self.target))
                    .collect(),
                scenes_b: scenes_b
                    .iter()
                    .map(|s| scene_probe_key(s, self.target))
                    .collect(),
            }),
            ResolvedProbeTarget::Terrain { source, .. } => match source {
                TerrainProbeSource::Open(asset) => Some(ProbeKey::Terrain {
                    band: band_probe_key(asset, self.target.pixel),
                }),
                TerrainProbeSource::LazyGeocellUrl(_) => None,
            },
        }
    }

    pub(super) fn build_readout(&self, value: CursorReadoutValue) -> CursorReadout {
        let provenance = self.provenance.clone();
        match &self.kind {
            ResolvedProbeTarget::SceneStack {
                scenes,
                band_math_style,
                has_affine_scaling,
                log10_db,
                source_pixel_size_m,
                ..
            } => {
                let units = scenes
                    .first()
                    .and_then(|s| s.content.output_units(*band_math_style));
                CursorReadout {
                    layer_name: self.display_name.clone(),
                    is_remote: self.is_remote,
                    pixel: Some(self.target.pixel),
                    source_pixel_size_m: *source_pixel_size_m,
                    units,
                    has_affine_scaling: *has_affine_scaling,
                    log10_db: *log10_db,
                    provenance,
                    value,
                }
            }
            ResolvedProbeTarget::DiffStack {
                scenes_b,
                band_math_style,
                source_pixel_size_m,
                ..
            } => {
                let units = scenes_b
                    .first()
                    .and_then(|s| s.content.output_units(*band_math_style));
                CursorReadout {
                    layer_name: self.display_name.clone(),
                    is_remote: self.is_remote,
                    pixel: Some(self.target.pixel),
                    source_pixel_size_m: *source_pixel_size_m,
                    units,
                    has_affine_scaling: false,
                    log10_db: false,
                    provenance,
                    value,
                }
            }
            ResolvedProbeTarget::Terrain {
                source,
                units,
                has_affine_scaling,
                log10_db,
                ..
            } => {
                let (pixel, source_pixel_size_m) = match source {
                    TerrainProbeSource::Open(asset) => {
                        (Some(self.target.pixel), asset.geo().source_pixel_size_m())
                    }
                    TerrainProbeSource::LazyGeocellUrl(_) => (None, None),
                };
                CursorReadout {
                    layer_name: self.display_name.clone(),
                    is_remote: self.is_remote,
                    pixel,
                    source_pixel_size_m,
                    units: units.clone(),
                    has_affine_scaling: *has_affine_scaling,
                    log10_db: *log10_db,
                    provenance,
                    value,
                }
            }
        }
    }
}
