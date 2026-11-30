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
use super::super::scene_content::SceneContent;
use super::super::stack::LayerStack;
use super::super::style::LayerStyle;
use super::super::timeline::{TimelineCompareMode, TimelineEpoch, TimelineLayerData};
use super::{CursorReadout, CursorReadoutValue, ProbeKey};

#[derive(Clone, Copy)]
pub(super) struct ProbeTarget {
    pub(super) pixel: (u32, u32),
    pub(super) lat_deg: f64,
    pub(super) lon_deg: f64,
}

/// Unified probe target resolved once from `LayerStack` so cache key generation,
/// readout metadata construction, and background job submission never re-dispatch
/// across `LayerKind` / `Timeline` variants.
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
}

pub(super) struct ResolvedProbe<'a> {
    pub(super) layer_id: LayerId,
    pub(super) display_name: String,
    pub(super) is_remote: bool,
    pub(super) target: ProbeTarget,
    pub(super) kind: ResolvedProbeTarget<'a>,
}

pub(super) fn content_is_remote(content: &SceneContent) -> bool {
    content.any_asset(|a| a.source().is_remote())
}

fn timeline_probe_epoch(tl: &TimelineLayerData) -> Option<(&TimelineEpoch, &SceneContent)> {
    let pick = |idx: usize| {
        let epoch = tl.epoch(idx)?;
        let content = tl.epoch_content(idx)?;
        Some((epoch, content))
    };
    let active_idx = tl.active_idx();
    match tl.compare() {
        TimelineCompareMode::CrossFade {
            ref_idx, blend_t, ..
        } if blend_t < 0.5 && ref_idx != active_idx => pick(ref_idx).or_else(|| pick(active_idx)),
        _ => pick(active_idx),
    }
}

fn resolve_layer_probe(
    layer: &OverlayLayer,
    lat_deg: f64,
    lon_deg: f64,
    allow_unopened_mosaic: bool,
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
                kind: ResolvedProbeTarget::BandMath {
                    bands: bm.bands.as_slice(),
                    scl: bm.scl.as_ref(),
                    style: &bm.style,
                },
            })
        }
        LayerKind::Timeline(tl) => {
            let (epoch, content) = timeline_probe_epoch(tl)?;
            let pixel = asset_pixel_at(content.reference_asset(), lat_deg, lon_deg)?;
            let target = ProbeTarget {
                pixel,
                lat_deg,
                lon_deg,
            };

            if tl.is_scalar_diff_ready()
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
                    display_name,
                    is_remote: true,
                    target: ProbeTarget {
                        pixel,
                        lat_deg,
                        lon_deg,
                    },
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
                kind: ResolvedProbeTarget::DemMosaicUnopened {
                    url: dm.geocell_url(coord),
                    vertical_label: dm.vertical_label(),
                },
            })
        }
    }
}

pub(super) fn resolve_topmost_probe(
    stack: &LayerStack,
    lat_deg: f64,
    lon_deg: f64,
    excluded_layer: Option<LayerId>,
) -> Option<ResolvedProbe<'_>> {
    stack.layers().iter().rev().find_map(|layer| {
        if !layer.is_active() || excluded_layer == Some(layer.id()) {
            return None;
        }
        resolve_layer_probe(layer, lat_deg, lon_deg, false)
    })
}

/// Resolve every active raster layer covering `(lat_deg, lon_deg)` in
/// top-to-bottom painter's order (excluding `excluded_layer` when Swipe hides
/// one side of the curtain).
pub(super) fn resolve_all_layer_probes(
    stack: &LayerStack,
    lat_deg: f64,
    lon_deg: f64,
    excluded_layer: Option<LayerId>,
) -> Vec<ResolvedProbe<'_>> {
    stack
        .layers()
        .iter()
        .rev()
        .filter_map(|layer| {
            if !layer.is_active() || excluded_layer == Some(layer.id()) {
                return None;
            }
            resolve_layer_probe(layer, lat_deg, lon_deg, true)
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
        }
    }

    pub(super) fn build_readout(&self, value: CursorReadoutValue) -> CursorReadout {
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
                value,
            },
        }
    }
}
