//! Immutable off-UI-thread evaluation target snapshots for `crate::analytics`
//! and `crate::export::geotiff`.
//!
//! Snapshots capture `Arc`-shared `RasterSource`s, geodetic `Frame`s, active
//! stream specs, and shared runtime handles without borrowing `LayerStack` so
//! background workers never contend with UI state mutations.

use std::collections::HashMap;
use std::sync::Arc;

use veldmap_core::clock::UtcDate;
use veldmap_core::expr::DiffSign;
use veldmap_core::geo::{Frame, FrameExportGeoref};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat};
use veldmap_net::{CatalogProvider, NetContext, StacItemFlightCache};
use veldmap_raster::DecodeContext;

use super::super::LayerId;
use super::super::band_math::BandMathStyleSpec;
use super::super::dem_mosaic::{DemMosaicLayerData, DemMosaicPreset, GeocellBitset, GeocellCoord};
use super::super::layer::{LayerKind, OverlayLayer};
use super::super::mosaic::{
    CatalogMosaicCompareMode, CatalogSceneSlot, CatalogSceneSlotKey, CatalogTemporalMosaic,
    SceneProvenance,
};
use super::super::runtime::OverlayRuntime;
use super::super::scene_content::SceneContent;
use super::super::timeline::{TimelineCompareMode, TimelineEpochSourceSpec, TimelineLayerData};
use super::{BandInputSpec, ScalarEvalSpec};

/// One chronological epoch entry inside [`AnalyticsTargetKind::Timeline`].
#[derive(Clone)]
pub(crate) struct AnalyticsEpochPlan {
    pub(crate) epoch_idx: usize,
    pub(crate) label: String,
    pub(crate) date_label: String,
    pub(crate) sort_key: String,
    pub(crate) cloud_cover: Option<f32>,
    /// Already-open epoch content cloned from `LayerStack` (avoids re-opening
    /// epochs currently resident in the interactive 6-epoch LRU).
    pub(crate) ready: Option<ScalarEvalSpec>,
    /// Source descriptor used to stream unopened epochs sequentially off the UI
    /// thread without mutating `LayerStack` or thrashing the 6-epoch GPU LRU.
    pub(crate) source: TimelineEpochSourceSpec,
}

/// Shared `DemMosaic` evaluation target snapshot (used by both Analytics and
/// Float32 GeoTIFF export).
#[derive(Clone)]
pub(crate) struct DemMosaicTarget {
    pub(crate) preset: DemMosaicPreset,
    pub(crate) base_url: String,
    pub(crate) open_geocells: HashMap<GeocellCoord, BandInputSpec>,
    pub(crate) negative_ocean: GeocellBitset,
}

impl DemMosaicTarget {
    /// Resolve `coord` from this mosaic snapshot: returns `Ok(None)` when
    /// `coord` is in `negative_ocean` or returns HTTP `404` ocean on open,
    /// `Ok(Some(band))` from `open_geocells` or on-demand HTTP COG open, or
    /// `Err` on cancellation / transport failure.
    pub(crate) fn resolve_geocell(
        &self,
        eval_ctx: &EvalRuntimeCtx,
        coord: GeocellCoord,
        cancel: &CancelToken,
    ) -> Result<Option<BandInputSpec>, String> {
        if self.negative_ocean.contains(&coord) {
            return Ok(None);
        }
        if let Some(open) = self.open_geocells.get(&coord) {
            return Ok(Some(open.clone()));
        }
        super::open_dem_mosaic_geocell_for_eval(
            eval_ctx,
            self.preset,
            &self.base_url,
            coord,
            cancel,
        )
    }
}

/// One ready scene inside [`CatalogMosaicEvalTarget`] paired with exact
/// provenance (`scene_id`, UTC acquisition timestamp, MGRS tile, cloud cover).
#[derive(Clone)]
pub(crate) struct CatalogMosaicEvalScene {
    pub(crate) provenance: SceneProvenance,
    pub(crate) spec: ScalarEvalSpec,
}

/// Shared live `CatalogTemporalMosaic` evaluation target snapshot (used by both
/// Analytics and Float32 GeoTIFF export), with scenes ordered **topmost-first**
/// matching GPU fragment-`discard` precedence.
#[derive(Clone)]
pub(crate) struct CatalogMosaicEvalTarget {
    /// Ready scenes for Epoch B (or active single date), ordered topmost-first.
    pub(crate) scenes_b: Vec<CatalogMosaicEvalScene>,
    /// Ready scenes for Epoch A (when comparing), ordered topmost-first.
    pub(crate) scenes_a: Vec<CatalogMosaicEvalScene>,
    pub(crate) is_scalar_diff: bool,
    pub(crate) diff_sign: DiffSign,
    pub(crate) epoch_a_label: Option<String>,
    pub(crate) epoch_b_label: String,
    pub(crate) formula_label: String,
}

/// Maximum acquisition dates evaluated in one bounded seasonal
/// [`CatalogMosaicSeriesPlan`] analytics scan.
pub(crate) const MAX_CATALOG_SERIES_EPOCHS: usize = 24;

/// Maximum distinct 100 km MGRS tiles discovered in one bounded
/// [`CatalogMosaicSeriesPlan`] analytics scan.
pub(crate) const MAX_CATALOG_SERIES_MGRS_TILES: usize = 4;

/// Default trailing seasonal lookback window (days) ending at the active
/// `SceneClock` date for live `CatalogTemporalMosaic` time-series scans (`90d`).
pub(crate) const DEFAULT_CATALOG_SERIES_LOOKBACK_DAYS: i64 = 90;

/// Default acquisition epoch cap for the `90d` lookback window.
pub(crate) const DEFAULT_CATALOG_SERIES_EPOCHS: usize = 14;

/// Analytics-only bounded seasonal series plan for live
/// [`CatalogTemporalMosaic`] layers, keeping [`CatalogMosaicEvalTarget`] lean
/// for single-state GPU-parity evaluation and Float32 GeoTIFF export.
#[derive(Clone, Debug)]
pub(crate) struct CatalogMosaicSeriesPlan {
    pub(crate) sensor_profile_id: Option<String>,
    pub(crate) recipe_id: String,
    pub(crate) formula_label: String,
    pub(crate) band_math_style: BandMathStyleSpec,
    pub(crate) max_cloud_cover: f32,
    pub(crate) anchor_date: UtcDate,
    pub(crate) reference_date: Option<UtcDate>,
    /// When `true`, AOI Zonal evaluates ONLY the active date / trailing
    /// composite (reusing already-open `scenes_b` with zero multi-month STAC
    /// discovery).
    pub(crate) current_date_only: bool,
    pub(crate) lookback_days: i64,
    pub(crate) max_epochs: usize,
    pub(crate) max_mgrs_tiles: usize,
}

/// Target evaluation topology snapshotted from [`super::super::OverlayManager`]
/// for analytics.
#[derive(Clone)]
pub(crate) enum AnalyticsTargetKind {
    Static(ScalarEvalSpec),
    Timeline {
        epochs: Vec<AnalyticsEpochPlan>,
        active_epoch_idx: usize,
        current_date_only: bool,
        band_math_style: Option<BandMathStyleSpec>,
        band_math_formula_label: Option<String>,
        preferred_band: Option<BandKey>,
        single_nodata_override: NodataOverride,
    },
    DemMosaic(DemMosaicTarget),
    CatalogMosaic {
        eval: CatalogMosaicEvalTarget,
        series: Box<CatalogMosaicSeriesPlan>,
    },
}

/// Shared off-UI-thread runtime context handed to analytical scan and Float32
/// GeoTIFF export workers so both share `SharedChunkCache`, `MemoryBudget`,
/// `NetContext`, `CatalogProvider`, and workspace `StacItemFlightCache` without
/// borrowing `LayerStack`.
#[derive(Clone)]
pub(crate) struct EvalRuntimeCtx {
    pub(super) workspace_epoch: u64,
    pub(super) flight_cache: StacItemFlightCache,
    pub(super) runtime: Arc<OverlayRuntime>,
}

impl EvalRuntimeCtx {
    pub(in crate::layers) fn new(
        workspace_epoch: u64,
        flight_cache: StacItemFlightCache,
        runtime: Arc<OverlayRuntime>,
    ) -> Self {
        Self {
            workspace_epoch,
            flight_cache,
            runtime,
        }
    }

    pub(in crate::layers) fn runtime(&self) -> &Arc<OverlayRuntime> {
        &self.runtime
    }

    /// Build a [`DecodeContext`] borrowing the shared `SharedChunkCache`,
    /// `DecodeBudgetTracker`, and `MemoryBudget` with the caller's `cancel`.
    pub(crate) fn decode_context<'a>(&'a self, cancel: &'a CancelToken) -> DecodeContext<'a> {
        self.runtime.decode_context(cancel)
    }

    /// Optional shared [`NetContext`] for async remote prefetching and STAC
    /// epoch streaming.
    pub(crate) fn net(&self) -> Option<Arc<NetContext>> {
        self.runtime.net()
    }

    /// Resolve the registered [`CatalogProvider`] for `sensor_profile_id`
    /// (falling back to the default provider when `None`) for bounded seasonal
    /// multi-epoch discovery in live `CatalogTemporalMosaic` analytics.
    pub(crate) fn catalog_provider(
        &self,
        sensor_profile_id: Option<&str>,
    ) -> Option<Arc<dyn CatalogProvider>> {
        self.runtime.resolve_catalog_provider(sensor_profile_id)
    }
}

/// Immutable, `Send + 'static` layer snapshot handed to off-UI-thread
/// evaluation workers (`crate::analytics` and `crate::export::geotiff`).
#[derive(Clone)]
pub(crate) struct EvalLayerTarget<K> {
    pub(crate) layer_id: LayerId,
    pub(crate) layer_name: String,
    pub(crate) ctx: EvalRuntimeCtx,
    pub(crate) kind: K,
}

impl<K> EvalLayerTarget<K> {
    /// Build a [`DecodeContext`] borrowing the shared `SharedChunkCache`,
    /// `DecodeBudgetTracker`, and `MemoryBudget` with the caller's `cancel`.
    pub(crate) fn decode_context<'a>(&'a self, cancel: &'a CancelToken) -> DecodeContext<'a> {
        self.ctx.decode_context(cancel)
    }

    /// Optional shared [`NetContext`] for async remote prefetching and STAC
    /// epoch streaming.
    pub(crate) fn net(&self) -> Option<Arc<NetContext>> {
        self.ctx.net()
    }
}

impl EvalLayerTarget<AnalyticsTargetKind> {
    /// Apply explicit temporal scope (`Current Date` vs `Time Series`) and
    /// lookback range presets (`30d` / `90d` / `6M` / `1Y`) to temporal
    /// analytics targets before worker dispatch.
    pub(crate) fn configure_temporal_series(
        &mut self,
        current_date_only: bool,
        lookback_days: i64,
        max_epochs: usize,
    ) {
        match &mut self.kind {
            AnalyticsTargetKind::CatalogMosaic { series, .. } => {
                series.current_date_only = current_date_only;
                series.lookback_days = lookback_days.clamp(7, 366);
                series.max_epochs = max_epochs.clamp(1, MAX_CATALOG_SERIES_EPOCHS);
            }
            AnalyticsTargetKind::Timeline {
                current_date_only: tl_current_only,
                ..
            } => {
                *tl_current_only = current_date_only;
            }
            AnalyticsTargetKind::Static(_) | AnalyticsTargetKind::DemMosaic(_) => {}
        }
    }
}

/// Evaluation payload for a Float32 GeoTIFF export target.
#[derive(Clone)]
pub(crate) enum GeoTiffExportKind {
    /// Single scientific band or scalar Band Math recipe (including Timeline
    /// active single epoch).
    Single(Box<ScalarEvalSpec>),
    /// Dual-epoch temporal difference (`B - A` or `A - B` per `diff_sign`)
    /// rendered onto **Epoch B's** canonical finest-GSD `Frame` and pixel grid,
    /// resampling Epoch A via `Frame` (same-CRS affine or cross-CRS `geodetic ->
    /// fraction_at`) and applying independent QA masks on both epochs.
    TemporalDiff {
        epoch_a: Box<ScalarEvalSpec>,
        epoch_b: Box<ScalarEvalSpec>,
        diff_sign: DiffSign,
        label_a: String,
        label_b: String,
    },
    /// Global virtual DEM mosaic (`LayerKind::DemMosaic`) — supports single-
    /// and multi-geocell (`1..=16`) Float32 GeoTIFF export clipped to Active
    /// AOI or Current Viewport.
    DemMosaic(DemMosaicTarget),
    /// Resolved multi-geocell (`2..=16`) stitched `EPSG:4326` DEM mosaic grid
    /// spanning the selected geocells at their finest `(dx, dy)`.
    StitchedDemMosaic {
        target: DemMosaicTarget,
        selected_cells: Vec<GeocellCoord>,
        frame: Arc<Frame>,
        width: u32,
        height: u32,
        description: String,
    },
    /// Live Sentinel-2 L2A catalog mosaic (`LayerKind::CatalogMosaic`) —
    /// supports single-scene (or single-scene `ScalarDiff`) Float32 GeoTIFF
    /// export clipped to Active AOI or Current Viewport; rejects multi-scene
    /// stitching explicitly.
    CatalogMosaic(CatalogMosaicEvalTarget),
}

impl GeoTiffExportKind {
    /// Canonical output reference band (`bands[0]` of the exported grid: for
    /// [`Self::TemporalDiff`], this is always Epoch B's reference band; `None`
    /// for unresolved [`Self::DemMosaic`], [`Self::StitchedDemMosaic`], or
    /// [`Self::CatalogMosaic`]).
    pub(crate) fn canonical_reference(&self) -> Option<&BandInputSpec> {
        match self {
            Self::Single(spec) => Some(spec.reference_input()),
            Self::TemporalDiff { epoch_b, .. } => Some(epoch_b.reference_input()),
            Self::DemMosaic(_) | Self::StitchedDemMosaic { .. } | Self::CatalogMosaic(_) => None,
        }
    }

    pub(crate) fn is_remote(&self) -> bool {
        match self {
            Self::Single(spec) => spec.is_remote(),
            Self::TemporalDiff {
                epoch_a, epoch_b, ..
            } => epoch_a.is_remote() || epoch_b.is_remote(),
            Self::DemMosaic(_) | Self::StitchedDemMosaic { .. } => true,
            Self::CatalogMosaic(cm) => cm
                .scenes_b
                .iter()
                .chain(cm.scenes_a.iter())
                .any(|s| s.spec.is_remote()),
        }
    }

    pub(crate) fn output_units(&self) -> Option<String> {
        match self {
            Self::Single(spec) => spec.output_units(),
            Self::TemporalDiff { epoch_b, .. } => epoch_b.output_units(),
            Self::DemMosaic(_) | Self::StitchedDemMosaic { .. } => Some("m".to_owned()),
            Self::CatalogMosaic(cm) => cm.scenes_b.first().and_then(|s| s.spec.output_units()),
        }
    }

    pub(crate) fn description(&self) -> String {
        match self {
            Self::Single(spec) => spec.formula_or_band_label(),
            Self::TemporalDiff {
                epoch_b,
                diff_sign,
                label_a,
                label_b,
                ..
            } => {
                let pair = match diff_sign {
                    DiffSign::PostMinusPre => format!("{label_b} - {label_a}"),
                    DiffSign::PreMinusPost => format!("{label_a} - {label_b}"),
                };
                format!("{} delta ({pair})", epoch_b.formula_or_band_label())
            }
            Self::DemMosaic(dm) => format!("Elevation · {}", dm.preset.default_title()),
            Self::StitchedDemMosaic { description, .. } => description.clone(),
            Self::CatalogMosaic(cm) => {
                if cm.is_scalar_diff
                    && let Some(la) = &cm.epoch_a_label
                {
                    let pair = match cm.diff_sign {
                        DiffSign::PostMinusPre => format!("{} - {la}", cm.epoch_b_label),
                        DiffSign::PreMinusPost => format!("{la} - {}", cm.epoch_b_label),
                    };
                    format!("{} delta ({pair})", cm.formula_label)
                } else {
                    format!("{} ({})", cm.formula_label, cm.epoch_b_label)
                }
            }
        }
    }
}

impl EvalLayerTarget<GeoTiffExportKind> {
    /// Canonical output raster dimensions `(width, height)` in pixels (`None`
    /// for unresolved `DemMosaic` or `CatalogMosaic`).
    pub(crate) fn dimensions(&self) -> Option<(u32, u32)> {
        if let GeoTiffExportKind::StitchedDemMosaic { width, height, .. } = &self.kind {
            return Some((*width, *height));
        }
        let r = self.kind.canonical_reference()?;
        Some((r.width(), r.height()))
    }

    /// Canonical output georeference frame (`None` for unresolved `DemMosaic`
    /// or `CatalogMosaic`).
    pub(crate) fn frame(&self) -> Option<&Arc<Frame>> {
        if let GeoTiffExportKind::StitchedDemMosaic { frame, .. } = &self.kind {
            return Some(frame);
        }
        Some(&self.kind.canonical_reference()?.frame)
    }

    /// Extract exportable CRS provenance & top-left `PixelIsArea` affine (or
    /// [`FrameExportGeoref::DenseTieGrid`] for curvilinear swaths).
    pub(crate) fn export_georef(&self) -> Option<FrameExportGeoref> {
        let (w, h) = self.dimensions()?;
        Some(self.frame()?.export_georef(w, h))
    }

    /// Whether any source band involved in this export is backed by a remote
    /// HTTP Range COG.
    pub(crate) fn is_remote(&self) -> bool {
        self.kind.is_remote()
    }
}

fn snapshot_dem_mosaic_open_geocells(
    dm: &DemMosaicLayerData,
) -> HashMap<GeocellCoord, BandInputSpec> {
    dm.open_assets_iter()
        .map(|(coord, asset)| {
            let input = BandInputSpec::from_asset(
                asset,
                BandKey::Index(0),
                PixelFormat::R32Float,
                None,
                None,
            );
            (coord, input)
        })
        .collect()
}

pub(in crate::layers) fn snapshot_dem_mosaic_target(dm: &DemMosaicLayerData) -> DemMosaicTarget {
    DemMosaicTarget {
        preset: dm.preset(),
        base_url: dm.base_url().to_owned(),
        open_geocells: snapshot_dem_mosaic_open_geocells(dm),
        negative_ocean: dm.negative_ocean_snapshot(),
    }
}

fn snapshot_catalog_mosaic_target(
    cm: &CatalogTemporalMosaic,
    allow_empty_scenes: bool,
) -> Result<CatalogMosaicEvalTarget, String> {
    let style = cm.band_math_style();
    if !cm.lens().is_analytical() || !style.is_scalar() {
        return Err(format!(
            "'{}' is an RGB / visual view; switch to a scalar analytical lens (NDVI, NDRE, NDMI, EVI, SAVI, NBR, or NDSI) for quantitative statistics and Float32 GeoTIFF export",
            cm.lens().label()
        ));
    }

    let collect_scenes = |iter: Box<
        dyn DoubleEndedIterator<Item = (&CatalogSceneSlotKey, &CatalogSceneSlot)> + '_,
    >|
     -> Result<Vec<CatalogMosaicEvalScene>, String> {
        let mut out = Vec::new();
        // Reverse back-to-front painter's order so index 0 is topmost/last-drawn.
        for (_, slot) in iter.rev() {
            let spec = match &slot.content {
                SceneContent::BandSet { bands, qa } => {
                    ScalarEvalSpec::from_band_set(bands, qa.as_deref(), style, &[], None)?
                }
                SceneContent::Single(asset) => ScalarEvalSpec::from_single_asset(asset, None)?,
            };
            out.push(CatalogMosaicEvalScene {
                provenance: slot.provenance.clone(),
                spec,
            });
        }
        Ok(out)
    };

    let scenes_b = collect_scenes(Box::new(cm.ready_epoch_b_iter()))?;
    if !allow_empty_scenes && scenes_b.is_empty() {
        return Err(
            "No open catalog mosaic scenes cover this area yet; zoom in to <= 150 m/px and wait for analytical scenes to load."
                .to_owned(),
        );
    }

    let is_scalar_diff =
        cm.compare() == CatalogMosaicCompareMode::ScalarDiff && cm.has_active_comparison();
    let scenes_a = if cm.has_active_comparison() {
        collect_scenes(Box::new(cm.ready_epoch_a_iter()))?
    } else {
        Vec::new()
    };
    if !allow_empty_scenes && is_scalar_diff && scenes_a.is_empty() {
        return Err(
            "Reference Epoch A scenes are still loading; wait for both epochs to finish loading before exporting diff."
                .to_owned(),
        );
    }

    let (date_a_opt, date_b_utc) = cm.target_dates();
    let epoch_b_label = date_b_utc.format_iso();
    let epoch_a_label = date_a_opt.map(UtcDate::format_iso);
    Ok(CatalogMosaicEvalTarget {
        scenes_b,
        scenes_a,
        is_scalar_diff,
        diff_sign: style.diff_sign(),
        epoch_a_label,
        epoch_b_label,
        formula_label: style.recipe_label().to_owned(),
    })
}

fn snapshot_catalog_mosaic_for_analytics(
    cm: &CatalogTemporalMosaic,
) -> Result<AnalyticsTargetKind, String> {
    let eval = snapshot_catalog_mosaic_target(cm, true)?;
    let (reference_date, anchor_date) = cm.target_dates();
    let style = cm.band_math_style();
    let series = Box::new(CatalogMosaicSeriesPlan {
        sensor_profile_id: cm.sensor_profile_id().map(str::to_owned),
        recipe_id: cm.lens().physical_recipe_id().to_owned(),
        formula_label: style.recipe_label().to_owned(),
        band_math_style: style.to_spec(cm.has_qa_support()),
        max_cloud_cover: cm.max_cloud_cover(),
        anchor_date,
        reference_date,
        current_date_only: false,
        lookback_days: DEFAULT_CATALOG_SERIES_LOOKBACK_DAYS,
        max_epochs: DEFAULT_CATALOG_SERIES_EPOCHS,
        max_mgrs_tiles: MAX_CATALOG_SERIES_MGRS_TILES,
    });
    Ok(AnalyticsTargetKind::CatalogMosaic { eval, series })
}

struct LayerTargetMappers<K> {
    single: fn(ScalarEvalSpec) -> K,
    dem: fn(DemMosaicTarget) -> K,
    catalog: fn(&CatalogTemporalMosaic) -> Result<K, String>,
    timeline: fn(&TimelineLayerData) -> Result<K, String>,
}

fn snapshot_layer_target<K>(
    layer: &OverlayLayer,
    workspace_epoch: u64,
    flight_cache: StacItemFlightCache,
    runtime: Arc<OverlayRuntime>,
    mappers: LayerTargetMappers<K>,
) -> Result<EvalLayerTarget<K>, String> {
    let kind = match layer.kind() {
        LayerKind::SingleRaster {
            asset, local_lens, ..
        } => match local_lens.as_deref() {
            Some(lens) => (mappers.single)(ScalarEvalSpec::from_band_set(
                lens.band_assets(),
                None,
                lens.style(),
                &[],
                None,
            )?),
            None => (mappers.single)(ScalarEvalSpec::from_single_asset(asset, None)?),
        },
        LayerKind::BandMath(bm) => (mappers.single)(ScalarEvalSpec::from_band_math(bm, &[], None)?),
        LayerKind::Timeline(tl) => (mappers.timeline)(tl)?,
        LayerKind::DemMosaic(dm) => (mappers.dem)(snapshot_dem_mosaic_target(dm)),
        LayerKind::CatalogMosaic(cm) => (mappers.catalog)(cm)?,
    };
    Ok(EvalLayerTarget {
        layer_id: layer.id(),
        layer_name: layer.name().to_owned(),
        ctx: EvalRuntimeCtx {
            workspace_epoch,
            flight_cache,
            runtime,
        },
        kind,
    })
}

/// Snapshot an [`OverlayLayer`] into an immutable [`EvalLayerTarget<GeoTiffExportKind>`]
/// for Float32 GeoTIFF export.
pub(in crate::layers) fn snapshot_layer_for_geotiff_export(
    layer: &OverlayLayer,
    workspace_epoch: u64,
    flight_cache: StacItemFlightCache,
    runtime: Arc<OverlayRuntime>,
) -> Result<EvalLayerTarget<GeoTiffExportKind>, String> {
    snapshot_layer_target(
        layer,
        workspace_epoch,
        flight_cache,
        runtime,
        LayerTargetMappers {
            single: |s| GeoTiffExportKind::Single(Box::new(s)),
            dem: GeoTiffExportKind::DemMosaic,
            catalog: |cm| {
                snapshot_catalog_mosaic_target(cm, false).map(GeoTiffExportKind::CatalogMosaic)
            },
            timeline: snapshot_timeline_for_geotiff_export,
        },
    )
}

fn snapshot_timeline_for_geotiff_export(
    tl: &TimelineLayerData,
) -> Result<GeoTiffExportKind, String> {
    if let Some(style) = tl.band_math_style()
        && !style.is_scalar()
    {
        return Err(format!(
            "Timeline '{}' uses RGB composite '{}'; Float32 GeoTIFF export requires a scalar formula or scientific band",
            style.recipe_label(),
            style.formula_display()
        ));
    }
    let active_idx = tl.active_idx();
    let active_ep = tl
        .epoch(active_idx)
        .ok_or_else(|| "Timeline has no active epoch to export".to_owned())?;
    let active_content = tl.epoch_content(active_idx).ok_or_else(|| {
        format!(
            "Active epoch '{}' is still loading; wait for it to finish opening before exporting",
            active_ep.date_label()
        )
    })?;
    let active_spec = ScalarEvalSpec::from_timeline_content(
        active_content,
        tl.band_math_style(),
        active_ep.source(),
    )?;

    match tl.compare() {
        TimelineCompareMode::ScalarDiff { ref_idx } if ref_idx != active_idx => {
            let ref_ep = tl
                .epoch(ref_idx)
                .ok_or_else(|| "Timeline reference epoch A is missing".to_owned())?;
            let ref_content = tl.epoch_content(ref_idx).ok_or_else(|| {
                format!(
                    "Reference epoch '{}' is still loading; wait for both epochs to finish opening before exporting diff",
                    ref_ep.date_label()
                )
            })?;
            let ref_spec = ScalarEvalSpec::from_timeline_content(
                ref_content,
                tl.band_math_style(),
                ref_ep.source(),
            )?;
            let diff_sign = active_spec.diff_sign();
            Ok(GeoTiffExportKind::TemporalDiff {
                epoch_a: Box::new(ref_spec),
                epoch_b: Box::new(active_spec),
                diff_sign,
                label_a: ref_ep.date_label().to_owned(),
                label_b: active_ep.date_label().to_owned(),
            })
        }
        TimelineCompareMode::Single
        | TimelineCompareMode::ScalarDiff { .. }
        | TimelineCompareMode::CrossFade { .. }
        | TimelineCompareMode::EpochSwipe { .. } => {
            Ok(GeoTiffExportKind::Single(Box::new(active_spec)))
        }
    }
}

/// Snapshot an [`OverlayLayer`] into an immutable [`EvalLayerTarget<AnalyticsTargetKind>`].
pub(in crate::layers) fn snapshot_layer_for_analytics(
    layer: &OverlayLayer,
    workspace_epoch: u64,
    flight_cache: StacItemFlightCache,
    runtime: Arc<OverlayRuntime>,
) -> Result<EvalLayerTarget<AnalyticsTargetKind>, String> {
    snapshot_layer_target(
        layer,
        workspace_epoch,
        flight_cache,
        runtime,
        LayerTargetMappers {
            single: AnalyticsTargetKind::Static,
            dem: AnalyticsTargetKind::DemMosaic,
            catalog: snapshot_catalog_mosaic_for_analytics,
            timeline: snapshot_timeline_for_analytics,
        },
    )
}

fn snapshot_timeline_for_analytics(tl: &TimelineLayerData) -> Result<AnalyticsTargetKind, String> {
    if let Some(style) = tl.band_math_style()
        && !style.is_scalar()
    {
        return Err(format!(
            "Timeline '{}' uses RGB composite '{}'; select a scalar timeline (e.g. NDVI/NDRE/NDMI/EVI/NBR/NDSI or single-band scientific) for quantitative analytics",
            style.recipe_label(),
            style.formula_display()
        ));
    }
    let filtered = tl.filtered_indices();
    if filtered.is_empty() {
        return Err("Timeline has no epochs matching the current filter".to_owned());
    }
    let has_qa = tl.has_any_qa_source();
    let band_math_style = tl.band_math_style().map(|s| s.to_spec(has_qa));
    let band_math_formula_label = tl.band_math_style().map(|s| s.recipe_label().to_owned());
    let preferred_band = tl.single_style().and_then(|s| {
        s.band_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(BandKey::named)
            .or_else(|| s.band_index.map(BandKey::Index))
    });

    let mut epochs = Vec::with_capacity(filtered.len());
    for idx in filtered {
        let Some(ep) = tl.epoch(idx) else {
            continue;
        };
        let ready = tl.epoch_content(idx).and_then(|c| {
            ScalarEvalSpec::from_timeline_content(c, tl.band_math_style(), ep.source()).ok()
        });
        epochs.push(AnalyticsEpochPlan {
            epoch_idx: idx,
            label: ep.label().to_owned(),
            date_label: ep.date_label().to_owned(),
            sort_key: ep.sort_key().to_owned(),
            cloud_cover: ep.cloud_cover(),
            ready,
            source: ep.source().clone(),
        });
    }
    let single_nodata_override = tl
        .single_style()
        .map_or(NodataOverride::Source, |s| s.nodata_override.sanitized());
    Ok(AnalyticsTargetKind::Timeline {
        epochs,
        active_epoch_idx: tl.active_idx(),
        current_date_only: false,
        band_math_style,
        band_math_formula_label,
        preferred_band,
        single_nodata_override,
    })
}
