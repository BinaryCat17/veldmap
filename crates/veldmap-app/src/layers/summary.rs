//! Read-only UI and HUD projections (`LayerSummary`, `ScientificSummary`,
//! `CategoricalSummary`, `ReliefSummary`, `ColorbarInfo`) derived from
//! [`super::layer::OverlayLayer`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use veldmap_core::expr::DiffSign;
use veldmap_core::geo::FootprintBounds;
use veldmap_core::tile::{PixelFormat, TileStreamSpec};
use veldmap_raster::{BandStats, RasterDescription};

use crate::colormap::{CategoricalPaletteId, ColorbarInfo, ColormapId};
use crate::terrain::{ReliefBlendMode, ReliefMode};

use super::LayerId;
use super::asset::{RasterAsset, is_non_identity_affine};
use super::band_math::{
    BandMathBand, BandMathInputSummary, BandMathLayerData, BandMathStyle, BandMathSummary,
};
use super::dem_mosaic::{DemMosaicLayerData, DemMosaicSummary};
use super::layer::{LayerKind, OverlayLayer};
use super::local_lens::{LocalLensState, LocalLensSummary, build_local_lens_summary};
use super::mosaic::{CatalogMosaicCompareMode, CatalogMosaicSummary, CatalogTemporalMosaic};
use super::scene_content::SceneContent;
use super::style::{
    LayerBandOption, LayerStyle, ReliefStyle, StretchPreset, TrackKind, format_band_label,
};
use super::timeline::{TimelineCompareMode, TimelineEpoch, TimelineLayerData, TimelineSummary};

/// Read-only scientific track summary projected into [`LayerSummary`].
#[derive(Clone, Debug)]
pub(crate) struct ScientificSummary {
    pub(crate) preset: StretchPreset,
    pub(crate) min: f64,
    pub(crate) max: f64,
    pub(crate) colormap: ColormapId,
    pub(crate) invert_colormap: bool,
    pub(crate) units: Option<String>,
    pub(crate) scale: f64,
    pub(crate) offset: f64,
    pub(crate) stats: Option<Arc<BandStats>>,
    pub(crate) stats_loading: bool,
}

impl ScientificSummary {
    pub(crate) fn has_affine_scaling(&self) -> bool {
        is_non_identity_affine(self.scale, self.offset)
    }
}

/// Read-only categorical track summary projected into [`LayerSummary`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CategoricalSummary {
    pub(crate) palette: CategoricalPaletteId,
    pub(crate) has_source_color_map: bool,
    pub(crate) nodata_value: Option<u32>,
}

/// Read-only terrain relief track summary projected into [`LayerSummary`].
#[derive(Clone, Debug)]
pub(crate) struct ReliefSummary {
    pub(crate) mode: ReliefMode,
    pub(crate) blend_mode: ReliefBlendMode,
    pub(crate) sun_azimuth_deg: f32,
    pub(crate) sun_altitude_deg: f32,
    pub(crate) z_factor: f32,
    pub(crate) slope_max_deg: f32,
    pub(crate) colormap: ColormapId,
    pub(crate) invert_colormap: bool,
    pub(crate) elev_min_m: f32,
    pub(crate) elev_max_m: f32,
    pub(crate) elev_colormap: ColormapId,
    pub(crate) elev_invert_colormap: bool,
    pub(crate) scale: f64,
    pub(crate) offset: f64,
    pub(crate) vertical_label: Option<String>,
    pub(crate) gutter_fallback: bool,
}

impl ReliefSummary {
    pub(crate) fn has_affine_scaling(&self) -> bool {
        is_non_identity_affine(self.scale, self.offset)
    }
}

/// Read-only `SingleRaster`-specific summary fields inside [`LayerSummaryKind`].
#[derive(Clone, Debug)]
pub(crate) struct SingleRasterSummary {
    pub(crate) path: PathBuf,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) reloading: bool,
    pub(crate) can_override_crs: bool,
    pub(crate) has_crs_override: bool,
    pub(crate) active_spec: TileStreamSpec,
    pub(crate) active_track: TrackKind,
    pub(crate) nodata_override: veldmap_core::tile::NodataOverride,
    pub(crate) source_nodata: Option<f64>,
    pub(crate) band_options: Vec<LayerBandOption>,
    pub(crate) scientific: Option<ScientificSummary>,
    pub(crate) categorical: Option<CategoricalSummary>,
    pub(crate) relief: Option<ReliefSummary>,
    /// Embedded GeoTIFF vertical datum/unit label (populated only when
    /// vertical GeoKeys `4096`–`4099` are present on the source).
    pub(crate) vertical_geokey_label: Option<String>,
    /// Reversible local multispectral lens summary (available recipes, resolved
    /// band roles, and active lens state if any).
    pub(crate) local_lens: Box<LocalLensSummary>,
}

/// Tagged kind-specific UI projection embedded in [`LayerSummary`].
#[derive(Clone, Debug)]
pub(crate) enum LayerSummaryKind {
    SingleRaster(SingleRasterSummary),
    BandMath(BandMathSummary),
    Timeline(Box<TimelineSummary>),
    DemMosaic(Box<DemMosaicSummary>),
    CatalogMosaic(Box<CatalogMosaicSummary>),
}

/// Read-only summary of an overlay layer rendered in the Layer List UI.
#[derive(Clone, Debug)]
pub(crate) struct LayerSummary {
    pub(crate) id: LayerId,
    pub(crate) name: String,
    pub(crate) is_remote: bool,
    pub(crate) remote_url: Option<String>,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) source_pixel_size_m: Option<(f64, f64)>,
    pub(crate) footprint: Option<FootprintBounds>,
    pub(crate) in_flight: usize,
    pub(crate) pass_active: bool,
    pub(crate) crs_label: String,
    pub(crate) datum_warning: Option<String>,
    pub(crate) sample_info: String,
    pub(crate) detail_limit_level: u8,
    pub(crate) last_error: Option<String>,
    pub(crate) can_move_up: bool,
    pub(crate) can_move_down: bool,
    pub(crate) kind: LayerSummaryKind,
}

impl LayerSummary {
    pub(crate) fn is_terrain_drape(&self) -> bool {
        matches!(
            &self.kind,
            LayerSummaryKind::DemMosaic(dm)
                if dm.terrain_drape
                    && dm.relief.mode == ReliefMode::Hillshade
                    && dm.relief.blend_mode == ReliefBlendMode::Multiply
        )
    }

    pub(crate) fn is_reloading(&self) -> bool {
        match &self.kind {
            LayerSummaryKind::SingleRaster(s) => s.reloading,
            LayerSummaryKind::BandMath(_)
            | LayerSummaryKind::Timeline(_)
            | LayerSummaryKind::DemMosaic(_)
            | LayerSummaryKind::CatalogMosaic(_) => false,
        }
    }

    pub(crate) fn dimensions(&self) -> Option<(u32, u32)> {
        match &self.kind {
            LayerSummaryKind::SingleRaster(s) => Some((s.width, s.height)),
            LayerSummaryKind::BandMath(bm) => Some((bm.width, bm.height)),
            LayerSummaryKind::Timeline(tl) => tl.width.zip(tl.height),
            LayerSummaryKind::DemMosaic(_) | LayerSummaryKind::CatalogMosaic(_) => None,
        }
    }
}

/// Shared + kind-specific fields assembled cleanly by
/// [`single_raster_summary_fields`], [`band_math_summary_fields`], and
/// [`timeline_summary_fields`].
struct LayerKindSummaryFields {
    is_remote: bool,
    remote_url: Option<String>,
    source_pixel_size_m: Option<(f64, f64)>,
    footprint: Option<FootprintBounds>,
    crs_label: String,
    datum_warning: Option<String>,
    sample_info: String,
    detail_limit_level: u8,
    kind: LayerSummaryKind,
}

fn band_slot_name(style: &BandMathStyle, idx: usize) -> String {
    if !style.is_scalar() {
        return match idx {
            0 => "Red".to_owned(),
            1 => "Green".to_owned(),
            2 => "Blue".to_owned(),
            _ => format!("b{idx}"),
        };
    }
    if let Some(rid) = style.recipe_id()
        && let Some(recipe) = veldmap_core::domain::find_product_recipe(rid)
        && let Some(role) = recipe.required_roles.get(idx)
    {
        return format!("b{idx} ({role})");
    }
    format!("b{idx}")
}

/// Project the active stream's optional scientific and categorical summaries
/// shared by `SingleRaster` layers and single-asset `Timeline` epochs.
pub(super) fn build_scientific_categorical_summaries(
    asset: &RasterAsset,
    style: &LayerStyle,
) -> (Option<ScientificSummary>, Option<CategoricalSummary>) {
    let active_spec = asset.meta().spec;
    let desc = asset.description();
    let active_band_info = desc.band_info(active_spec.band);
    let sci = style.scientific();
    let scientific = (active_spec.is_scientific() && !style.is_relief()).then(|| {
        let (scale, offset) = active_band_info.map_or((1.0, 0.0), |b| (b.scale, b.offset));
        ScientificSummary {
            preset: sci.preset(),
            min: sci.min(),
            max: sci.max(),
            colormap: sci.colormap(),
            invert_colormap: sci.invert_colormap(),
            units: active_band_info.and_then(|b| b.units.clone()),
            scale,
            offset,
            stats: sci.stats().map(Arc::clone),
            stats_loading: sci.is_loading(),
        }
    });
    let categorical = (!active_spec.is_scientific_u16()
        && matches!(
            active_spec.format,
            PixelFormat::R8Uint | PixelFormat::R16Uint
        ))
    .then(|| CategoricalSummary {
        palette: style.categorical_palette(),
        has_source_color_map: style.has_source_color_map(),
        nodata_value: asset.categorical_nodata_value(),
    });
    (scientific, categorical)
}

/// Project a [`BandMathSummary`] shared by `BandMath` layers, BandMath
/// `Timeline` layers, and `CatalogTemporalMosaic` layers.
pub(super) fn build_band_math_summary(
    style: &BandMathStyle,
    width: u32,
    height: u32,
    ready_assets: Option<(&[RasterAsset], Option<&RasterAsset>)>,
    fallback_has_qa: bool,
    unit_warning: Option<String>,
) -> BandMathSummary {
    let has_qa = ready_assets.map_or(fallback_has_qa, |(_, qa)| qa.is_some());
    let inputs = ready_assets
        .map(|(bands, _)| {
            bands
                .iter()
                .enumerate()
                .map(|(idx, a)| BandMathInputSummary {
                    slot_name: band_slot_name(style, idx),
                    label: a.label().to_owned(),
                    source_pixel_size_m: a.geo().source_pixel_size_m(),
                })
                .collect()
        })
        .unwrap_or_default();
    let qa_label = ready_assets
        .and_then(|(_, qa)| qa.map(|a| a.label().to_owned()))
        .or_else(|| has_qa.then(|| style.qa_schema().name().to_owned()));
    build_band_math_summary_from_inputs(
        style,
        width,
        height,
        inputs,
        has_qa,
        qa_label,
        unit_warning,
    )
}

fn build_band_math_summary_from_operands(
    style: &BandMathStyle,
    width: u32,
    height: u32,
    bands: &[BandMathBand],
    qa: Option<&RasterAsset>,
    unit_warning: Option<String>,
) -> BandMathSummary {
    let inputs = bands
        .iter()
        .enumerate()
        .map(|(idx, b)| BandMathInputSummary {
            slot_name: band_slot_name(style, idx),
            label: b.label(),
            source_pixel_size_m: b.source_pixel_size_m(),
        })
        .collect();
    let has_qa = qa.is_some();
    let qa_label = qa.map(|a| a.label().to_owned());
    build_band_math_summary_from_inputs(
        style,
        width,
        height,
        inputs,
        has_qa,
        qa_label,
        unit_warning,
    )
}

fn build_band_math_summary_from_inputs(
    style: &BandMathStyle,
    width: u32,
    height: u32,
    inputs: Vec<BandMathInputSummary>,
    has_qa: bool,
    qa_label: Option<String>,
    unit_warning: Option<String>,
) -> BandMathSummary {
    BandMathSummary {
        width,
        height,
        is_scalar: style.is_scalar(),
        formula_display: style.formula_display(),
        diff_sign: style.diff_sign(),
        recipe_label: style.recipe_label().to_owned(),
        colormap: style.colormap(),
        invert_colormap: style.invert_colormap(),
        stretch_min: style.stretch_min(),
        stretch_max: style.stretch_max(),
        rgb_min: style.rgb_min(),
        rgb_max: style.rgb_max(),
        rgb_gamma: style.rgb_gamma(),
        has_qa,
        qa_schema: style.qa_schema().clone(),
        qa_mask_enabled: style.qa_mask_enabled(),
        qa_mask_bits: style.qa_mask_bits(),
        qa_default_mask_bits: style.default_qa_mask_bits(),
        qa_snow_user_overridden: false,
        qa_dilation_px: style.qa_dilation_px(),
        inputs,
        qa_label,
        unit_warning,
    }
}

fn single_raster_summary_fields(
    layer: &OverlayLayer,
    asset: &RasterAsset,
    style: &LayerStyle,
    local_lens: Option<&LocalLensState>,
    role_overrides: &[super::local_lens::LocalBandRoleOverride],
    desc: &RasterDescription,
) -> LayerKindSummaryFields {
    let geo = asset.geo();
    let active_spec = asset.meta().spec;
    let sample_info = desc.bands.first().map_or_else(
        || "Display RGBA".to_owned(),
        |b| {
            let nodata_str = b
                .nodata
                .map(|v| format!(", nodata={v}"))
                .unwrap_or_default();
            format!("{} ch, {:?}{nodata_str}", b.channels, b.sample_type)
        },
    );
    let (scientific, categorical) = build_scientific_categorical_summaries(asset, style);
    let relief = (active_spec.format == PixelFormat::R32Float && style.is_relief()).then(|| {
        let (scale, offset) = asset.band_scale_offset();
        style.relief().to_summary(
            scale,
            offset,
            asset.vertical_label(),
            active_spec.gutter == 0,
        )
    });
    let vertical_geokey_label = (desc.vertical_datum.is_some() || desc.vertical_units.is_some())
        .then(|| asset.vertical_label())
        .flatten();
    LayerKindSummaryFields {
        is_remote: asset.is_remote(),
        remote_url: asset.remote_url().map(str::to_owned),
        source_pixel_size_m: geo.source_pixel_size_m(),
        footprint: geo.footprint(),
        crs_label: geo.frame().crs_label(),
        datum_warning: geo.frame().datum_warning().map(|w| w.message()),
        sample_info,
        detail_limit_level: asset
            .meta()
            .finest_fitting_level()
            .unwrap_or(asset.meta().max_level()),
        kind: LayerSummaryKind::SingleRaster(SingleRasterSummary {
            path: asset
                .local_path()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
            width: desc.width,
            height: desc.height,
            reloading: layer.is_reloading(),
            can_override_crs: desc.can_override_crs(),
            has_crs_override: geo.crs_override().is_some(),
            active_spec,
            active_track: style.active_track(),
            nodata_override: asset.nodata_override(),
            source_nodata: desc
                .band_info(active_spec.band)
                .and_then(|b| b.nodata)
                .or_else(|| desc.bands.first().and_then(|b| b.nodata)),
            band_options: style.band_options().to_vec(),
            scientific,
            categorical,
            relief,
            vertical_geokey_label,
            local_lens: Box::new(match local_lens {
                Some(lens) => lens.summary(desc),
                None => build_local_lens_summary(desc, None, role_overrides),
            }),
        }),
    }
}

fn band_math_summary_fields(
    layer: &OverlayLayer,
    bm: &BandMathLayerData,
) -> LayerKindSummaryFields {
    let (width, height, source_pixel_size_m, footprint, crs_label, datum_warning) =
        if let Some(ref_asset) = bm.reference_asset() {
            let ref_desc = ref_asset.description();
            let ref_geo = ref_asset.geo();
            (
                ref_desc.width,
                ref_desc.height,
                ref_geo.source_pixel_size_m(),
                ref_geo.footprint(),
                ref_geo.frame().crs_label(),
                ref_geo.frame().datum_warning().map(|w| w.message()),
            )
        } else {
            (0, 0, None, None, String::new(), None)
        };
    let detail_limit_level = bm
        .assets()
        .into_iter()
        .map(|a| {
            a.meta()
                .finest_fitting_level()
                .unwrap_or(a.meta().max_level())
        })
        .max()
        .unwrap_or(0);
    let sample_info = format!(
        "{} ({} bands{})",
        bm.style.recipe_label(),
        bm.bands.len(),
        if bm.qa.is_some() {
            format!(" + {}", bm.style.qa_schema().name())
        } else {
            String::new()
        }
    );
    let summary = build_band_math_summary_from_operands(
        &bm.style,
        width,
        height,
        bm.bands.as_slice(),
        bm.qa.as_ref(),
        bm.unit_warning.clone(),
    );
    LayerKindSummaryFields {
        is_remote: layer.is_remote(),
        remote_url: layer.remote_url().map(str::to_owned),
        source_pixel_size_m,
        footprint,
        crs_label,
        datum_warning,
        sample_info,
        detail_limit_level,
        kind: LayerSummaryKind::BandMath(summary),
    }
}

fn timeline_summary_fields(layer: &OverlayLayer, tl: &TimelineLayerData) -> LayerKindSummaryFields {
    let ref_asset = tl.any_ready_content().map(SceneContent::reference_asset);
    let crs_label = ref_asset
        .map(|a| a.geo().frame().crs_label())
        .unwrap_or_else(|| "Loading…".to_owned());
    let datum_warning =
        ref_asset.and_then(|a| a.geo().frame().datum_warning().map(|w| w.message()));
    let detail_limit_level = tl
        .active_ready_content()
        .map(|c| {
            let mut max_lvl = 0u8;
            c.for_each_asset(|a| {
                max_lvl = max_lvl.max(
                    a.meta()
                        .finest_fitting_level()
                        .unwrap_or(a.meta().max_level()),
                );
            });
            max_lvl
        })
        .unwrap_or(0);
    let tl_summary = tl.to_summary();
    let sample_info = format!(
        "Timeline · {} epochs{}",
        tl_summary.epochs.len(),
        tl_summary
            .band_math
            .as_ref()
            .map(|bm| format!(" ({})", bm.recipe_label))
            .unwrap_or_default()
    );
    LayerKindSummaryFields {
        is_remote: layer.is_remote(),
        remote_url: layer.remote_url().map(str::to_owned),
        source_pixel_size_m: tl.source_pixel_size_m(),
        footprint: tl.footprint(),
        crs_label,
        datum_warning,
        sample_info,
        detail_limit_level,
        kind: LayerSummaryKind::Timeline(Box::new(tl_summary)),
    }
}

fn dem_mosaic_summary_fields(
    layer: &OverlayLayer,
    dm: &DemMosaicLayerData,
    is_offline: bool,
    auto_stream_paused: bool,
) -> LayerKindSummaryFields {
    let summary = dm.to_summary_with_network(is_offline, auto_stream_paused);
    let sample_info = format!(
        "Global 1°×1° DEM Mosaic · {} · {}/{} open",
        dm.vertical_label(),
        summary.open_geocells,
        summary.max_open_geocells
    );
    LayerKindSummaryFields {
        is_remote: layer.is_remote(),
        remote_url: layer.remote_url().map(str::to_owned),
        source_pixel_size_m: dm.source_pixel_size_m(),
        footprint: None,
        crs_label: "EPSG:4326 (WGS84 / EGM2008)".to_owned(),
        datum_warning: None,
        sample_info,
        detail_limit_level: 0,
        kind: LayerSummaryKind::DemMosaic(Box::new(summary)),
    }
}

fn catalog_mosaic_summary_fields(
    layer: &OverlayLayer,
    cm: &CatalogTemporalMosaic,
    is_offline: bool,
    auto_stream_paused: bool,
) -> LayerKindSummaryFields {
    let summary = cm.to_summary_with_network(is_offline, auto_stream_paused);
    let sample_info = if summary.too_coarse {
        format!(
            "Zoom in to ≤{:.0} m/px (≤{} MGRS tiles) to stream 10 m {}",
            summary.required_mpp,
            summary.max_tiles,
            summary.lens.label()
        )
    } else {
        format!(
            "{} · {} open / {} MGRS tiles",
            summary.lens.label(),
            summary.visible_open_scenes,
            summary.visible_mgrs_count
        )
    };
    LayerKindSummaryFields {
        is_remote: true,
        remote_url: None,
        source_pixel_size_m: layer.source_pixel_size_m(),
        footprint: None,
        crs_label: "MGRS UTM (Live STAC)".to_owned(),
        datum_warning: None,
        sample_info,
        detail_limit_level: 0,
        kind: LayerSummaryKind::CatalogMosaic(Box::new(summary)),
    }
}

fn relief_colorbar(title: String, relief: &ReliefStyle) -> Option<ColorbarInfo> {
    match relief.mode() {
        ReliefMode::Hillshade => None,
        ReliefMode::Slope => Some(ColorbarInfo {
            title: format!("{title} · Slope"),
            units: Some("°".to_owned()),
            min: 0.0,
            max: f64::from(relief.slope_max_deg()),
            log10_db: false,
            colormap: relief.colormap(),
            invert_colormap: relief.invert_colormap(),
        }),
        ReliefMode::Aspect => Some(ColorbarInfo {
            title: format!("{title} · Aspect"),
            units: Some("°".to_owned()),
            min: 0.0,
            max: 360.0,
            log10_db: false,
            colormap: ColormapId::AspectCyclic,
            invert_colormap: false,
        }),
        ReliefMode::Elevation => Some(ColorbarInfo {
            title: format!("{title} · Elevation"),
            units: Some("m".to_owned()),
            min: f64::from(relief.elev_min_m()),
            max: f64::from(relief.elev_max_m()),
            log10_db: false,
            colormap: relief.elev_colormap(),
            invert_colormap: relief.elev_invert_colormap(),
        }),
    }
}

fn single_colorbar_info(
    title: String,
    asset: &RasterAsset,
    style: &LayerStyle,
) -> Option<ColorbarInfo> {
    if !asset.meta().spec.is_scientific() {
        return None;
    }
    if style.is_relief() {
        return relief_colorbar(title, style.relief());
    }
    let sci = style.scientific();
    Some(ColorbarInfo {
        title,
        units: asset.band_units(),
        min: sci.min(),
        max: sci.max(),
        log10_db: sci.preset().is_log10_db(),
        colormap: sci.colormap(),
        invert_colormap: sci.invert_colormap(),
    })
}

fn band_math_colorbar_info(
    title: String,
    style: &BandMathStyle,
    units: Option<String>,
) -> Option<ColorbarInfo> {
    if !style.is_scalar() {
        return None;
    }
    Some(ColorbarInfo {
        title,
        units,
        min: style.stretch_min(),
        max: style.stretch_max(),
        log10_db: false,
        colormap: style.colormap(),
        invert_colormap: style.invert_colormap(),
    })
}

impl OverlayLayer {
    pub(super) fn colorbar_info(&self) -> Option<ColorbarInfo> {
        if !self.is_active() {
            return None;
        }
        match self.kind() {
            LayerKind::SingleRaster {
                asset,
                style,
                local_lens,
                ..
            } => {
                if let Some(lens) = local_lens.as_deref() {
                    return band_math_colorbar_info(
                        format!("{} · {}", self.name(), lens.style().recipe_label()),
                        lens.style(),
                        lens.style()
                            .resolve_output_units(lens.band_assets().first()),
                    );
                }
                let spec = asset.meta().spec;
                let info = asset.description().band_info(spec.band);
                let title = match info.map(format_band_label) {
                    Some(bt) => format!("{} · {bt}", self.name()),
                    None => self.name().to_owned(),
                };
                single_colorbar_info(title, asset, style)
            }
            LayerKind::BandMath(bm) => band_math_colorbar_info(
                format!("{} · {}", self.name(), bm.style.recipe_label()),
                &bm.style,
                bm.output_units(),
            ),
            LayerKind::Timeline(tl) => match tl.compare() {
                TimelineCompareMode::ScalarDiff { ref_idx } if tl.is_scalar_diff_ready() => {
                    let a_date = tl.epoch(ref_idx).map_or("A", TimelineEpoch::date_label);
                    let b_date = tl.active_epoch().map_or("B", TimelineEpoch::date_label);
                    let diff_sign = tl
                        .band_math_style()
                        .map_or(DiffSign::PostMinusPre, BandMathStyle::diff_sign);
                    let diff_pair = match diff_sign {
                        DiffSign::PostMinusPre => format!("{b_date} − {a_date}"),
                        DiffSign::PreMinusPost => format!("{a_date} − {b_date}"),
                    };
                    let units = tl
                        .active_ready_content()
                        .and_then(|c| c.output_units(tl.band_math_style()));
                    let diff = tl.diff_style();
                    Some(ColorbarInfo {
                        title: format!("Δ {} ({diff_pair})", self.name()),
                        units,
                        min: diff.stretch_min,
                        max: diff.stretch_max,
                        log10_db: false,
                        colormap: diff.colormap,
                        invert_colormap: diff.invert_colormap,
                    })
                }
                TimelineCompareMode::Single
                | TimelineCompareMode::ScalarDiff { .. }
                | TimelineCompareMode::EpochSwipe { .. } => {
                    let active = tl.active_ready_content()?;
                    let date = tl.active_epoch().map_or("", TimelineEpoch::date_label);
                    let title = format!("{} [{date}]", self.name());
                    match active {
                        SceneContent::BandSet { .. } => {
                            let style = tl.band_math_style()?;
                            band_math_colorbar_info(title, style, active.output_units(Some(style)))
                        }
                        SceneContent::Single(asset) => {
                            let style = tl.single_layer_style()?;
                            single_colorbar_info(title, asset, style)
                        }
                    }
                }
                TimelineCompareMode::CrossFade { .. } => None,
            },
            LayerKind::DemMosaic(dm) => {
                if dm.too_coarse() {
                    return None;
                }
                relief_colorbar(self.name().to_owned(), dm.style())
            }
            LayerKind::CatalogMosaic(cm) => {
                if cm.is_too_coarse() || cm.visible_open_scenes() == 0 {
                    return None;
                }
                let style = cm.band_math_style();
                if cm.has_active_comparison()
                    && matches!(cm.compare(), CatalogMosaicCompareMode::ScalarDiff)
                    && style.is_diffable()
                {
                    let diff = cm.diff_style();
                    return Some(ColorbarInfo {
                        title: format!("Δ {} ({})", self.name(), cm.lens().label()),
                        units: style.resolve_output_units(None),
                        min: diff.stretch_min,
                        max: diff.stretch_max,
                        log10_db: false,
                        colormap: diff.colormap,
                        invert_colormap: diff.invert_colormap,
                    });
                }
                if cm.lens().is_analytical() && style.is_scalar() {
                    band_math_colorbar_info(
                        format!("{} · {}", self.name(), cm.lens().label()),
                        style,
                        style.resolve_output_units(None),
                    )
                } else {
                    None
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn to_summary(
        &self,
        in_flight: usize,
        pass_active: bool,
        can_move_up: bool,
        can_move_down: bool,
    ) -> LayerSummary {
        self.to_summary_with_network(
            in_flight,
            pass_active,
            can_move_up,
            can_move_down,
            false,
            false,
        )
    }

    pub(super) fn to_summary_with_network(
        &self,
        in_flight: usize,
        pass_active: bool,
        can_move_up: bool,
        can_move_down: bool,
        is_offline: bool,
        auto_stream_paused: bool,
    ) -> LayerSummary {
        let kind_fields = match self.kind() {
            LayerKind::SingleRaster {
                asset,
                style,
                local_lens,
                role_overrides,
            } => {
                let desc = asset.description();
                single_raster_summary_fields(
                    self,
                    asset,
                    style,
                    local_lens.as_deref(),
                    role_overrides,
                    desc,
                )
            }
            LayerKind::BandMath(bm) => band_math_summary_fields(self, bm),
            LayerKind::Timeline(tl) => timeline_summary_fields(self, tl),
            LayerKind::DemMosaic(dm) => {
                dem_mosaic_summary_fields(self, dm, is_offline, auto_stream_paused)
            }
            LayerKind::CatalogMosaic(cm) => {
                catalog_mosaic_summary_fields(self, cm, is_offline, auto_stream_paused)
            }
        };

        LayerSummary {
            id: self.id(),
            name: self.name().to_owned(),
            is_remote: kind_fields.is_remote,
            remote_url: kind_fields.remote_url,
            visible: self.is_visible(),
            opacity: self.opacity(),
            source_pixel_size_m: kind_fields.source_pixel_size_m,
            footprint: kind_fields.footprint,
            in_flight,
            pass_active,
            crs_label: kind_fields.crs_label,
            datum_warning: kind_fields.datum_warning,
            sample_info: kind_fields.sample_info,
            detail_limit_level: kind_fields.detail_limit_level,
            last_error: self.last_error().map(str::to_owned),
            can_move_up,
            can_move_down,
            kind: kind_fields.kind,
        }
    }
}

/// Return the primary temporal layer from bottom-to-top painter's-order
/// `layers`: prefers the topmost visible `CatalogMosaic` or `Timeline`, falling
/// back to the topmost hidden temporal layer when all are hidden.
pub(crate) fn find_primary_temporal_layer(layers: &[LayerSummary]) -> Option<&LayerSummary> {
    let is_temporal = |layer: &&LayerSummary| {
        matches!(
            layer.kind,
            LayerSummaryKind::CatalogMosaic(_) | LayerSummaryKind::Timeline(_)
        )
    };
    layers
        .iter()
        .rev()
        .find(|layer| layer.visible && is_temporal(layer))
        .or_else(|| layers.iter().rev().find(is_temporal))
}
