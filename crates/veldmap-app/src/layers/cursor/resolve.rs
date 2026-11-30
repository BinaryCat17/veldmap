//! Topmost overlay hit-testing, single-pass [`ResolvedProbe`] resolution,
//! cache-key generation, and [`CursorReadout`] metadata construction.

use veldmap_core::tile::{PixelFormat, SourceId};

use crate::colormap::CategoricalPaletteId;

use super::super::LayerId;
use super::super::asset::{RasterAsset, has_affine_scaling};
use super::super::band_math::BandMathStyle;
use super::super::dem_mosaic::GeocellCoord;
pub(super) use super::super::eval::asset_pixel_at;
use super::super::layer::{LayerKind, OverlayLayer};
use super::super::mosaic::{
    CatalogMosaicCompareMode, CatalogSceneSlot, DynamicSceneMosaic, SceneProvenance,
};
use super::super::scene_content::SceneContent;
use super::super::stack::LayerStack;
use super::super::style::LayerStyle;
use super::super::timeline::{TimelineCompareMode, TimelineEpoch, TimelineLayerData};
use super::{
    CatalogSceneProbeKey, CursorEpochSide, CursorReadout, CursorReadoutValue, CursorSwipeFilter,
    ProbeKey,
};

#[derive(Clone, Copy)]
pub(super) struct ProbeTarget {
    pub(super) pixel: (u32, u32),
    pub(super) lat_deg: f64,
    pub(super) lon_deg: f64,
}

/// One ready covering scene in a `CatalogTemporalMosaic` ordered topmost-first.
pub(super) struct CatalogCoveringScene<'a> {
    pub(super) slot: &'a CatalogSceneSlot,
    pub(super) pixel: (u32, u32),
}

/// Unified probe target resolved once from `LayerStack` so cache key generation,
/// readout metadata construction, and background job submission never re-dispatch
/// across `LayerKind` / `Timeline` / `DynamicSceneMosaic` variants.
pub(super) enum ResolvedProbeTarget<'a> {
    Single {
        asset: &'a RasterAsset,
        style: &'a LayerStyle,
    },
    BandMath {
        bands: &'a [RasterAsset],
        scl: Option<&'a RasterAsset>,
        style: &'a BandMathStyle,
    },
    TemporalDiff {
        label_a: &'a str,
        label_b: &'a str,
        content_a: &'a SceneContent,
        content_b: &'a SceneContent,
        band_math_style: Option<&'a BandMathStyle>,
        style_rev: u64,
        source_pixel_size_m: Option<(f64, f64)>,
    },
    DemMosaicOpen {
        asset: &'a RasterAsset,
        vertical_label: &'static str,
    },
    DemMosaicUnopened {
        url: String,
        vertical_label: &'static str,
    },
    /// Multi-scene catalog mosaic single-epoch stack ordered **topmost-first**
    /// (matching GPU fragment-`discard` precedence).
    CatalogMosaic {
        scenes: Vec<CatalogCoveringScene<'a>>,
        band_math_style: &'a BandMathStyle,
        style_rev: u64,
        source_pixel_size_m: Option<(f64, f64)>,
    },
    /// Multi-scene catalog mosaic dual-epoch `ScalarDiff` (`Δ = B − A`) where
    /// each epoch's covering stack is ordered **topmost-first**.
    CatalogMosaicDiff {
        label_a: String,
        label_b: String,
        scenes_a: Vec<CatalogCoveringScene<'a>>,
        scenes_b: Vec<CatalogCoveringScene<'a>>,
        band_math_style: &'a BandMathStyle,
        style_rev: u64,
        source_pixel_size_m: Option<(f64, f64)>,
    },
}

pub(super) struct ResolvedProbe<'a> {
    pub(super) layer_id: LayerId,
    pub(super) display_name: String,
    pub(super) is_remote: bool,
    pub(super) target: ProbeTarget,
    pub(super) provenance: Option<SceneProvenance>,
    pub(super) kind: ResolvedProbeTarget<'a>,
}

pub(super) fn content_is_remote(content: &SceneContent) -> bool {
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
    iter: impl DoubleEndedIterator<
        Item = (
            &'a super::super::mosaic::CatalogSceneSlotKey,
            &'a CatalogSceneSlot,
        ),
    >,
    lat_deg: f64,
    lon_deg: f64,
) -> Vec<CatalogCoveringScene<'a>> {
    // Reverse back-to-front painter's order so index 0 is the topmost/last-drawn
    // scene, matching GPU fragment-`discard` precedence pixel-for-pixel.
    iter.rev()
        .filter_map(|(_, slot)| {
            let pixel = asset_pixel_at(slot.content.reference_asset(), lat_deg, lon_deg)?;
            Some(CatalogCoveringScene { slot, pixel })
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
    match layer.kind() {
        LayerKind::SingleRaster { asset, style } => {
            let pixel = asset_pixel_at(asset, lat_deg, lon_deg)?;
            Some(ResolvedProbe {
                layer_id,
                display_name: layer.name().to_owned(),
                is_remote: layer.is_remote(),
                target: ProbeTarget {
                    pixel,
                    lat_deg,
                    lon_deg,
                },
                provenance: None,
                kind: ResolvedProbeTarget::Single { asset, style },
            })
        }
        LayerKind::BandMath(bm) => {
            let pixel = asset_pixel_at(bm.reference_asset(), lat_deg, lon_deg)?;
            Some(ResolvedProbe {
                layer_id,
                display_name: layer.name().to_owned(),
                is_remote: layer.is_remote(),
                target: ProbeTarget {
                    pixel,
                    lat_deg,
                    lon_deg,
                },
                provenance: None,
                kind: ResolvedProbeTarget::BandMath {
                    bands: bm.bands.as_slice(),
                    scl: bm.scl.as_ref(),
                    style: &bm.style,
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
                let label_a = tl.epoch(ref_idx).map_or("A", TimelineEpoch::date_label);
                let label_b = tl.active_epoch().map_or("B", TimelineEpoch::date_label);
                let style_rev = tl.band_math_style().map_or(0, |s| s.style_rev());
                return Some(ResolvedProbe {
                    layer_id,
                    display_name,
                    is_remote,
                    target,
                    provenance: tl.active_epoch().map(timeline_epoch_provenance),
                    kind: ResolvedProbeTarget::TemporalDiff {
                        label_a,
                        label_b,
                        content_a,
                        content_b,
                        band_math_style: tl.band_math_style(),
                        style_rev,
                        source_pixel_size_m: tl.source_pixel_size_m(),
                    },
                });
            }

            let display_name = format!("{} [{}]", layer.name(), epoch.date_label());
            let is_remote = content_is_remote(content);
            let kind = match content {
                SceneContent::Single(asset) => ResolvedProbeTarget::Single {
                    asset,
                    style: tl.single_layer_style()?,
                },
                SceneContent::BandSet { bands, scl } => ResolvedProbeTarget::BandMath {
                    bands: bands.as_slice(),
                    scl: scl.as_deref(),
                    style: tl.band_math_style()?,
                },
            };
            Some(ResolvedProbe {
                layer_id,
                display_name,
                is_remote,
                target,
                provenance: Some(timeline_epoch_provenance(epoch)),
                kind,
            })
        }
        LayerKind::DynamicMosaic(mosaic) => match mosaic.as_ref() {
            DynamicSceneMosaic::StaticGrid(dm) => {
                let coord = GeocellCoord::from_lat_lon(lat_deg, lon_deg)?;
                let display_name = format!("{} [{}]", layer.name(), coord.short_label());
                if let Some(asset) = dm.open_asset(coord) {
                    let pixel = asset_pixel_at(asset, lat_deg, lon_deg)?;
                    return Some(ResolvedProbe {
                        layer_id,
                        display_name,
                        is_remote: true,
                        target: ProbeTarget {
                            pixel,
                            lat_deg,
                            lon_deg,
                        },
                        provenance: None,
                        kind: ResolvedProbeTarget::DemMosaicOpen {
                            asset,
                            vertical_label: dm.vertical_label(),
                        },
                    });
                }
                if !allow_unopened_mosaic || dm.is_negative_ocean(coord) {
                    return None;
                }
                Some(ResolvedProbe {
                    layer_id,
                    display_name,
                    is_remote: true,
                    target: ProbeTarget {
                        pixel: (0, 0),
                        lat_deg,
                        lon_deg,
                    },
                    provenance: None,
                    kind: ResolvedProbeTarget::DemMosaicUnopened {
                        url: dm.geocell_url(coord),
                        vertical_label: dm.vertical_label(),
                    },
                })
            }
            DynamicSceneMosaic::CatalogTemporal(cm) => {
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
                        .any(|s| content_is_remote(&s.slot.content));
                    let label_a = date_a.unwrap_or_else(|| "A".to_owned());
                    let label_b = date_b.clone();
                    let display_name = format!("{} [Δ {label_b} - {label_a}]", layer.name());
                    return Some(ResolvedProbe {
                        layer_id,
                        display_name,
                        is_remote,
                        target: ProbeTarget {
                            pixel: primary.pixel,
                            lat_deg,
                            lon_deg,
                        },
                        provenance: Some(primary.slot.provenance.clone()),
                        kind: ResolvedProbeTarget::CatalogMosaicDiff {
                            label_a,
                            label_b,
                            scenes_a,
                            scenes_b,
                            band_math_style: style,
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
                    let s =
                        collect_covering_catalog_scenes(cm.ready_epoch_a_iter(), lat_deg, lon_deg);
                    (s, date_a.unwrap_or(date_b))
                } else {
                    let s =
                        collect_covering_catalog_scenes(cm.ready_epoch_b_iter(), lat_deg, lon_deg);
                    (s, date_b)
                };
                let first = scenes.first()?;
                let is_remote = scenes.iter().any(|s| content_is_remote(&s.slot.content));
                let display_name = format!("{} [{date_tag}]", layer.name());
                Some(ResolvedProbe {
                    layer_id,
                    display_name,
                    is_remote,
                    target: ProbeTarget {
                        pixel: first.pixel,
                        lat_deg,
                        lon_deg,
                    },
                    provenance: Some(first.slot.provenance.clone()),
                    kind: ResolvedProbeTarget::CatalogMosaic {
                        scenes,
                        band_math_style: style,
                        style_rev,
                        source_pixel_size_m,
                    },
                })
            }
        },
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

pub(super) fn resolve_topmost_probe(
    stack: &LayerStack,
    lat_deg: f64,
    lon_deg: f64,
    swipe_filter: Option<CursorSwipeFilter>,
) -> Option<ResolvedProbe<'_>> {
    stack.layers().iter().rev().find_map(|layer| {
        let forced_side = filter_for_layer(layer, swipe_filter)?;
        resolve_layer_probe(layer, lat_deg, lon_deg, false, forced_side)
    })
}

/// Resolve every active raster layer covering `(lat_deg, lon_deg)` in
/// top-to-bottom painter's order (honoring `swipe_filter` for both
/// between-layer and intra-layer `Epoch A <-> B` swipe curtains).
pub(super) fn resolve_all_layer_probes(
    stack: &LayerStack,
    lat_deg: f64,
    lon_deg: f64,
    swipe_filter: Option<CursorSwipeFilter>,
) -> Vec<ResolvedProbe<'_>> {
    stack
        .layers()
        .iter()
        .rev()
        .filter_map(|layer| {
            let forced_side = filter_for_layer(layer, swipe_filter)?;
            resolve_layer_probe(layer, lat_deg, lon_deg, true, forced_side)
        })
        .collect()
}

type EpochKeySlots = ([Option<SourceId>; 4], [Option<(u32, u32)>; 4]);

fn fill_epoch_key_slots(content: &SceneContent, target: ProbeTarget) -> EpochKeySlots {
    let mut sources = [None; 4];
    let mut pixels = [None; 4];
    let mut idx = 0usize;
    content.for_each_asset(|asset| {
        if idx < 4 {
            sources[idx] = Some(asset.source_id());
            pixels[idx] = asset_pixel_at(asset, target.lat_deg, target.lon_deg);
            idx += 1;
        }
    });
    (sources, pixels)
}

fn catalog_scene_key(
    scene: &CatalogCoveringScene<'_>,
    target: ProbeTarget,
) -> CatalogSceneProbeKey {
    let mut sources = [None; 5];
    let mut pixels = [None; 5];
    let mut idx = 0usize;
    scene.slot.content.for_each_asset(|asset| {
        if idx < 5 {
            sources[idx] = Some(asset.source_id());
            pixels[idx] = if idx == 0 {
                Some(scene.pixel)
            } else {
                asset_pixel_at(asset, target.lat_deg, target.lon_deg)
            };
            idx += 1;
        }
    });
    CatalogSceneProbeKey { sources, pixels }
}

impl ResolvedProbe<'_> {
    pub(super) fn probe_key(&self) -> Option<ProbeKey> {
        match &self.kind {
            ResolvedProbeTarget::Single { asset, style } => {
                let spec = asset.meta().spec;
                let is_scl_palette =
                    style.categorical_palette() == CategoricalPaletteId::Sentinel2Scl;
                Some(ProbeKey::Single {
                    source: asset.source_id(),
                    relaid: asset.geo().relaid(),
                    band: spec.band,
                    format: spec.format,
                    decode_rev: spec.decode_rev,
                    is_scl_palette,
                    is_relief: style.is_relief(),
                    x: self.target.pixel.0,
                    y: self.target.pixel.1,
                })
            }
            ResolvedProbeTarget::BandMath { bands, scl, style } => {
                let mut sources = [None; 5];
                let mut pixels = [None; 5];
                for (idx, asset) in bands.iter().chain(scl.iter().copied()).take(5).enumerate() {
                    sources[idx] = Some(asset.source_id());
                    pixels[idx] = if idx == 0 {
                        Some(self.target.pixel)
                    } else {
                        asset_pixel_at(asset, self.target.lat_deg, self.target.lon_deg)
                    };
                }
                Some(ProbeKey::BandMath {
                    layer_id: self.layer_id,
                    style_rev: style.style_rev(),
                    sources,
                    pixels,
                })
            }
            ResolvedProbeTarget::TemporalDiff {
                content_a,
                content_b,
                style_rev,
                ..
            } => {
                let (sources_a, pixels_a) = fill_epoch_key_slots(content_a, self.target);
                let (sources_b, pixels_b) = fill_epoch_key_slots(content_b, self.target);
                Some(ProbeKey::TemporalDiff {
                    layer_id: self.layer_id,
                    style_rev: *style_rev,
                    sources_a,
                    sources_b,
                    pixels_a,
                    pixels_b,
                })
            }
            ResolvedProbeTarget::DemMosaicOpen { asset, .. } => {
                let spec = asset.meta().spec;
                Some(ProbeKey::Single {
                    source: asset.source_id(),
                    relaid: asset.geo().relaid(),
                    band: spec.band,
                    format: spec.format,
                    decode_rev: spec.decode_rev,
                    is_scl_palette: false,
                    is_relief: true,
                    x: self.target.pixel.0,
                    y: self.target.pixel.1,
                })
            }
            ResolvedProbeTarget::DemMosaicUnopened { .. } => None,
            ResolvedProbeTarget::CatalogMosaic {
                scenes, style_rev, ..
            } => Some(ProbeKey::CatalogMosaic {
                layer_id: self.layer_id,
                style_rev: *style_rev,
                is_scalar_diff: false,
                scenes_b: scenes
                    .iter()
                    .map(|s| catalog_scene_key(s, self.target))
                    .collect(),
                scenes_a: Vec::new(),
            }),
            ResolvedProbeTarget::CatalogMosaicDiff {
                scenes_a,
                scenes_b,
                style_rev,
                ..
            } => Some(ProbeKey::CatalogMosaic {
                layer_id: self.layer_id,
                style_rev: *style_rev,
                is_scalar_diff: true,
                scenes_b: scenes_b
                    .iter()
                    .map(|s| catalog_scene_key(s, self.target))
                    .collect(),
                scenes_a: scenes_a
                    .iter()
                    .map(|s| catalog_scene_key(s, self.target))
                    .collect(),
            }),
        }
    }

    pub(super) fn build_readout(&self, value: CursorReadoutValue) -> CursorReadout {
        let provenance = self.provenance.clone();
        match &self.kind {
            ResolvedProbeTarget::Single { asset, style } => {
                let spec = asset.meta().spec;
                let band_info = asset.source().description().band_info(spec.band);
                CursorReadout {
                    layer_name: self.display_name.clone(),
                    is_remote: self.is_remote,
                    pixel: Some(self.target.pixel),
                    source_pixel_size_m: asset.geo().source_pixel_size_m(),
                    units: band_info.and_then(|b| b.units.clone()),
                    has_affine_scaling: band_info.is_some_and(has_affine_scaling),
                    log10_db: spec.format == PixelFormat::R32Float
                        && style.scientific().preset().is_log10_db(),
                    provenance,
                    value,
                }
            }
            ResolvedProbeTarget::BandMath { bands, style, .. } => {
                let units = (style.formula() == crate::band_math::BandMathFormula::Difference)
                    .then(|| bands.first().and_then(RasterAsset::band_units))
                    .flatten();
                CursorReadout {
                    layer_name: self.display_name.clone(),
                    is_remote: self.is_remote,
                    pixel: Some(self.target.pixel),
                    source_pixel_size_m: bands.first().and_then(|a| a.geo().source_pixel_size_m()),
                    units,
                    has_affine_scaling: false,
                    log10_db: false,
                    provenance,
                    value,
                }
            }
            ResolvedProbeTarget::TemporalDiff {
                content_b,
                band_math_style,
                source_pixel_size_m,
                ..
            } => {
                let units = content_b.output_units(*band_math_style);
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
            ResolvedProbeTarget::DemMosaicOpen { asset, .. } => CursorReadout {
                layer_name: self.display_name.clone(),
                is_remote: true,
                pixel: Some(self.target.pixel),
                source_pixel_size_m: asset.geo().source_pixel_size_m(),
                units: Some("m".to_owned()),
                has_affine_scaling: false,
                log10_db: false,
                provenance,
                value,
            },
            ResolvedProbeTarget::DemMosaicUnopened { .. } => CursorReadout {
                layer_name: self.display_name.clone(),
                is_remote: true,
                pixel: None,
                source_pixel_size_m: None,
                units: Some("m".to_owned()),
                has_affine_scaling: false,
                log10_db: false,
                provenance,
                value,
            },
            ResolvedProbeTarget::CatalogMosaic {
                scenes,
                band_math_style,
                source_pixel_size_m,
                ..
            } => {
                let units = scenes
                    .first()
                    .and_then(|s| s.slot.content.output_units(Some(band_math_style)));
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
            ResolvedProbeTarget::CatalogMosaicDiff {
                scenes_b,
                band_math_style,
                source_pixel_size_m,
                ..
            } => {
                let units = scenes_b
                    .first()
                    .and_then(|s| s.slot.content.output_units(Some(band_math_style)));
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
        }
    }
}
