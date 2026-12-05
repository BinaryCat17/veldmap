//! Live catalog-backed Sentinel-2 L2A multi-MGRS streaming mosaic
//! ([`CatalogTemporalMosaic`]) built over [`AsyncSlotCache`] + [`SceneContent`],
//! consuming `veldmap_net::CatalogProvider` directly (zero `layers -> stac`
//! back-edges).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use veldmap_core::clock::{SceneClock, SceneTemporalMode, UtcDate, current_unix_secs};
use veldmap_core::domain::{SensorProfile, find_sensor_profile};
use veldmap_core::geo::{Camera, CullFrustum};
use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_core::tile::{SourceId, StreamKey};
use veldmap_net::{CatalogTickItem, CatalogTickPage, StacItem, YearMonth};

use crate::clamp_unit_ratio;
use crate::colormap::ColormapId;
use crate::render::ScratchDemand;

use super::super::asset::LayerStream;
use super::super::band_math::{BandMathStyle, BandMathSummary, default_diff_style_for_recipe};
use super::super::manager::BandMathEdit;
use super::super::remote_opener::OpenSlotError;
use super::super::scene_content::SceneContent;
use super::super::slot_cache::AsyncSlotCache;
use super::super::style::normalize_stretch_range;
use super::super::summary::build_band_math_summary;
use super::super::timeline::TimelineDiffStyle;
use super::discover_cache::DiscoverCache;
use super::planner::{
    CatalogCascadeDecision, CatalogMosaicLens, CatalogSceneOpenSpec, CatalogStreamKind,
    DEFAULT_MOSAIC_MAX_CLOUD_COVER, MAX_CONCURRENT_BANDSET_OPENS, MAX_CONCURRENT_VISUAL_OPENS,
    MOSAIC_SETTLE_DEBOUNCE, SceneProvenance, SettleDebouncer, TIMELINE_DISCOVERY_MAX_MPP,
    composite_stack_cap_for_visible_tiles, intersect_bboxes, is_valid_non_antimeridian_bbox,
    months_for_cached_scene_selection, months_for_temporal_query, normalize_mgrs_code,
    plan_catalog_cascade_with_hysteresis, resolve_stac_item_open_plan,
    select_scenes_for_mgrs_tile_with_cap, viewport_geo_bbox_for_camera,
    visible_mgrs_tiles_for_camera,
};

/// Maximum concurrently open catalog scenes retained in [`AsyncSlotCache`].
pub(crate) const MAX_OPEN_CATALOG_SCENES: usize = 64;

/// Maximum cached Tier-1 `(mgrs_tile, month)` discovery pages retained in memory.
const MAX_DISCOVER_CACHE_ENTRIES: usize = 512;

/// Maximum additional background months prefetched for Priority-2 timeline tick
/// enrichment on the center MGRS tile so panning never bursts STAC requests.
const MAX_PRIORITY2_PREFETCH_MONTHS: usize = 3;

/// Earliest Sentinel-2 L2A archive year accepted for automatic Priority-2
/// timeline tick enrichment.
const MIN_ARCHIVE_PREFETCH_YEAR: i32 = 2017;

/// Maximum cached Tier-2 hydrated [`StacItem`] records retained in memory so
/// lens switches (`True Color <-> NDVI <-> NBR`) reuse metadata without extra
/// STAC `POST /search` calls.
const MAX_HYDRATED_ITEM_CACHE: usize = 128;

/// Fallback single-tile VRAM weight (`512×512` 4-byte mipmapped tile, ~1.4 MiB)
/// used before any tile has been observed for the active catalog lens.
const DEFAULT_CATALOG_MOSAIC_TILE_BYTES: usize = 512 * 512 * 4 * 4 / 3;

/// Unique cache key for one open catalog scene in [`AsyncSlotCache`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CatalogSceneSlotKey {
    pub(crate) item_id: String,
    pub(crate) stream_kind: CatalogStreamKind,
}

/// Ready slot entry pairing asset-only [`SceneContent`] with exact scene
/// provenance (`scene_id`, UTC acquisition date, MGRS tile, cloud cover).
pub(crate) struct CatalogSceneSlot {
    pub(crate) content: SceneContent,
    pub(crate) provenance: SceneProvenance,
}

/// Comparison mode on a [`CatalogTemporalMosaic`] driven by
/// [`SceneClock::comparison`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum CatalogMosaicCompareMode {
    #[default]
    Single,
    ScalarDiff,
    CrossFade {
        blend_t: f32,
    },
    EpochSwipe,
}

/// Open request for creating a live Sentinel-2 L2A catalog mosaic layer.
#[derive(Clone, Debug)]
pub(crate) struct CatalogMosaicOpenRequest {
    pub(crate) title: String,
    pub(crate) sensor_profile_id: Option<String>,
    pub(crate) lens: CatalogMosaicLens,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) max_cloud_cover: f32,
    pub(crate) qa_mask_enabled: bool,
    pub(crate) qa_snow_user_overridden: Option<bool>,
    pub(crate) compare: CatalogMosaicCompareMode,
    pub(crate) style: Option<super::super::band_math::BandMathStyleSpec>,
    pub(crate) diff_style: Option<TimelineDiffStyle>,
}

impl Default for CatalogMosaicOpenRequest {
    fn default() -> Self {
        Self {
            title: "Sentinel-2 L2A Live Mosaic".to_owned(),
            sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
            lens: CatalogMosaicLens::TrueColor,
            visible: true,
            opacity: 1.0,
            max_cloud_cover: DEFAULT_MOSAIC_MAX_CLOUD_COVER,
            qa_mask_enabled: true,
            qa_snow_user_overridden: None,
            compare: CatalogMosaicCompareMode::Single,
            style: None,
            diff_style: None,
        }
    }
}

/// Mutation commands targeting a [`CatalogTemporalMosaic`] layer.
#[derive(Clone, Debug)]
pub(crate) enum CatalogMosaicEdit {
    SetLens(CatalogMosaicLens),
    SetMaxCloudCover(f32),
    SetCompareMode(CatalogMosaicCompareMode),
    SetBlendT(f32),
    BandMath(BandMathEdit),
    SetDiffColormap { colormap: ColormapId, invert: bool },
    SetDiffStretchRange { min: f64, max: f64 },
    RetryFailed,
}

/// Lightweight per-frame/per-sync state snapshot for detecting
/// [`CatalogTemporalMosaic`] summary or active-stream changes without
/// allocating full [`CatalogMosaicSummary`] DTOs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::layers) struct CatalogMosaicFrameSnapshot {
    pub(in crate::layers) too_coarse: bool,
    pub(in crate::layers) active_stream_kind: Option<CatalogStreamKind>,
    pub(in crate::layers) visible_mgrs_count: usize,
    pub(in crate::layers) visible_open_scenes: usize,
    pub(in crate::layers) loading_scenes: usize,
    pub(in crate::layers) primary_loading_scenes: usize,
    pub(in crate::layers) discovering_pages: usize,
    pub(in crate::layers) background_discovering_pages: usize,
    pub(in crate::layers) hydrating_items: usize,
    pub(in crate::layers) primary_hydrating_items: usize,
    pub(in crate::layers) failed_scenes: usize,
    pub(in crate::layers) active_stream_count: usize,
    pub(in crate::layers) has_qa: bool,
    pub(in crate::layers) source_pixel_size_m_bits: Option<(u64, u64)>,
    pub(in crate::layers) has_last_error: bool,
    pub(in crate::layers) discovered_ticks_digest: u64,
    pub(in crate::layers) winning_center_date: Option<UtcDate>,
    pub(in crate::layers) no_clear_imagery: bool,
    pub(in crate::layers) is_offline: bool,
    pub(in crate::layers) auto_stream_paused: bool,
}

/// Maximum `s2:nodata_pixel_percentage` (`0..=100`) considered a non-sliver
/// pass when aggregating per-date [`DiscoveredTick`] summaries (partial-swath
/// slivers above 75% nodata are excluded on any date that has a fuller pass).
const TICK_SLIVER_NODATA_PCT: f32 = 75.0;

/// Aggregated per-date acquisition metadata projected from Tier-1 catalog ticks
/// for the Timeline scrubber and Provenance Pill.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DiscoveredTick {
    pub(crate) date: UtcDate,
    pub(crate) cloud_cover: Option<f32>,
    pub(crate) snow_ice_percentage: Option<f32>,
    /// `true` when this pass satisfies the active `max_cloud_cover` filter
    /// (treating unknown cloud cover as `50%`).
    pub(crate) eligible: bool,
}

impl DiscoveredTick {
    pub(crate) fn new(
        date: UtcDate,
        cloud_cover: Option<f32>,
        snow_ice_percentage: Option<f32>,
        eligible: bool,
    ) -> Self {
        Self {
            date,
            cloud_cover,
            snow_ice_percentage,
            eligible,
        }
    }
}

/// Presentation-only summary DTO for a live [`CatalogTemporalMosaic`] layer.
#[derive(Clone, Debug)]
pub(crate) struct CatalogMosaicSummary {
    pub(crate) sensor_profile_id: Option<String>,
    pub(crate) lens: CatalogMosaicLens,
    pub(crate) active_stream_kind: Option<CatalogStreamKind>,
    pub(crate) too_coarse: bool,
    pub(crate) viewport_mpp: f64,
    pub(crate) required_mpp: f64,
    pub(crate) visible_mgrs_count: usize,
    pub(crate) max_tiles: usize,
    pub(crate) visible_open_scenes: usize,
    pub(crate) loading_scenes: usize,
    /// Depth-0 (topmost visible MGRS) scene opens currently in flight or queued
    /// (`Unloaded`) while online & unpaused.
    pub(crate) primary_loading_scenes: usize,
    /// Blocking Priority-1 discovery pages (active date/viewport with no cached
    /// page yet). Never includes Priority-2 browse-window prefetch or background
    /// stale-while-revalidate refreshes.
    pub(crate) discovering_pages: usize,
    /// Non-blocking background discovery pages (Priority-2 timeline months and
    /// stale-while-revalidate refreshes).
    pub(crate) background_discovering_pages: usize,
    pub(crate) hydrating_items: usize,
    /// Depth-0 (topmost visible MGRS) item hydrations currently in flight.
    pub(crate) primary_hydrating_items: usize,
    pub(crate) failed_scenes: usize,
    pub(crate) max_cloud_cover: f32,
    pub(crate) compare: CatalogMosaicCompareMode,
    pub(crate) has_clock_comparison: bool,
    pub(crate) epoch_a_date: Option<String>,
    pub(crate) epoch_b_date: String,
    pub(crate) temporal_mode: SceneTemporalMode,
    /// Sorted unique acquisition dates discovered for the active center MGRS
    /// viewport with cloud cover, snow/ice percentage, and cloud-filter
    /// eligibility status.
    pub(crate) discovered_ticks: Vec<DiscoveredTick>,
    /// Acquisition date of the winning (clearest, highest-priority) scene in
    /// the closest-to-center visible MGRS tile, if any.
    pub(crate) winning_center_date: Option<UtcDate>,
    /// `true` when discovery for the center MGRS tile has completed, the layer
    /// is at streaming zoom, and no clear scene is available on the active date
    /// (zero matching scenes or all center scenes fully cloud-covered).
    pub(crate) no_clear_imagery: bool,
    pub(crate) band_math: BandMathSummary,
    pub(crate) diff_colormap: ColormapId,
    pub(crate) diff_invert_colormap: bool,
    pub(crate) diff_stretch_min: f64,
    pub(crate) diff_stretch_max: f64,
    pub(crate) last_error: Option<String>,
    pub(crate) is_offline: bool,
    pub(crate) auto_stream_paused: bool,
}

impl CatalogMosaicSummary {
    /// Return `true` when foreground/primary mosaic work (blocking Priority-1
    /// discovery, primary depth-0 hydration, or primary depth-0 scene opens
    /// including queued `Unloaded` scenes while online & unpaused) is pending
    /// — ignoring background Priority-2 timeline prefetch, SWR revalidations,
    /// and occluded fallback stack opens.
    pub(crate) const fn is_primary_loading(&self) -> bool {
        self.discovering_pages > 0
            || self.primary_hydrating_items > 0
            || self.primary_loading_scenes > 0
    }
}

/// Pending Tier-1 discovery job emitted by [`CatalogTemporalMosaic::take_pending_work`].
pub(in crate::layers) struct PendingCatalogDiscover {
    pub(in crate::layers) sensor_profile_id: Option<String>,
    pub(in crate::layers) mgrs_tile: String,
    pub(in crate::layers) month: YearMonth,
    pub(in crate::layers) allow_network: bool,
    /// `true` when `discover_cache` already holds a stale page for this key
    /// and we are triggering a non-blocking background refresh from the network.
    pub(in crate::layers) revalidate: bool,
    pub(in crate::layers) cancel: CancelToken,
}

/// Pending Tier-2 batched item hydration job emitted by
/// [`CatalogTemporalMosaic::take_pending_work`].
pub(in crate::layers) struct PendingCatalogHydrate {
    pub(in crate::layers) sensor_profile_id: Option<String>,
    pub(in crate::layers) seq: u64,
    pub(in crate::layers) item_ids: Vec<String>,
    pub(in crate::layers) allow_network: bool,
    pub(in crate::layers) cancel: CancelToken,
}

/// Pending remote COG / BandSet scene open emitted by
/// [`CatalogTemporalMosaic::take_pending_work`].
pub(in crate::layers) struct PendingCatalogSceneOpen {
    pub(in crate::layers) slot_key: CatalogSceneSlotKey,
    pub(in crate::layers) open_seq: u64,
    pub(in crate::layers) provenance: SceneProvenance,
    pub(in crate::layers) spec: CatalogSceneOpenSpec,
    pub(in crate::layers) allow_network: bool,
    pub(in crate::layers) cancel: CancelToken,
}

/// Combined async work batch produced by [`CatalogTemporalMosaic::take_pending_work`].
#[derive(Default)]
pub(in crate::layers) struct CatalogMosaicPendingWork {
    pub(in crate::layers) discovers: Vec<PendingCatalogDiscover>,
    pub(in crate::layers) hydrates: Vec<PendingCatalogHydrate>,
    pub(in crate::layers) scene_opens: Vec<PendingCatalogSceneOpen>,
}

/// Two-tier Tier-1 discovery page key batch separating blocking active-date
/// viewport pages (`priority1`) from center-tile browse-window enrichment
/// (`priority2`).
#[derive(Default)]
struct TieredDiscoverKeys {
    priority1: Vec<(String, YearMonth)>,
    priority2: Vec<(String, YearMonth)>,
}

/// Target scene reference planned for one epoch of a [`CatalogTemporalMosaic`].
#[derive(Clone, Debug)]
pub(in crate::layers) struct PlannedCatalogScene {
    pub(in crate::layers) key: CatalogSceneSlotKey,
    pub(in crate::layers) provenance: SceneProvenance,
    pub(in crate::layers) bbox: Option<[f64; 4]>,
}

fn default_diff_style_for_lens(lens: &CatalogMosaicLens) -> TimelineDiffStyle {
    default_diff_style_for_recipe(Some(lens.physical_recipe_id()))
}

fn resolve_sensor_profile_or_default(sensor_profile_id: Option<&str>) -> Option<SensorProfile> {
    sensor_profile_id
        .and_then(find_sensor_profile)
        .or_else(|| find_sensor_profile("sentinel-2-l2a"))
}

/// Policy governing how requested IDs missing from a completed `Ok(items)`
/// Tier-2 hydration batch are classified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::layers) enum HydrateMissDisposition {
    /// Normal online hydration completed; mark unreturned IDs as failed (pruned
    /// automatically when panning away or via Retry).
    MarkFailed,
    /// Offline / paused cache-only hydration missed these IDs; suppress retries
    /// until auto-streaming resumes.
    MarkOfflineMissed,
    /// Cache-only hydration (`allow_network == false`) arrived after returning
    /// online (`!auto_streaming_halted`); leave missing IDs unmarked so they
    /// immediately re-hydrate online.
    RetryOnline,
}

struct InFlightDiscover {
    priority1: bool,
    revalidate: bool,
    cancel: CancelToken,
}

struct DiscoveredTicksCache {
    dirty: bool,
    used_fallback: bool,
    ticks: Vec<DiscoveredTick>,
    digest: u64,
    #[cfg(test)]
    recompute_count: u64,
}

impl Default for DiscoveredTicksCache {
    fn default() -> Self {
        Self {
            dirty: true,
            used_fallback: false,
            ticks: Vec::new(),
            digest: 0xcbf2_9ce4_8422_2325,
            #[cfg(test)]
            recompute_count: 0,
        }
    }
}

/// Live multi-MGRS Sentinel-2 L2A mosaic backed by `CatalogProvider` +
/// [`AsyncSlotCache`] + [`SceneContent`].
pub(in crate::layers) struct CatalogTemporalMosaic {
    sensor_profile_id: Option<String>,
    lens: CatalogMosaicLens,
    band_math_style: BandMathStyle,
    /// `true` once the user explicitly toggles the schema's Snow / Ice bit away
    /// from the active recipe's default (cleared again if they click "Default").
    qa_snow_user_overridden: bool,
    diff_style: TimelineDiffStyle,
    max_cloud_cover: f32,
    compare: CatalogMosaicCompareMode,
    clock_snapshot: SceneClock,
    browse_window: Option<(UtcDate, UtcDate)>,
    debouncer: SettleDebouncer,
    last_viewport_mpp: f64,
    camera_center: Option<(f64, f64)>,
    viewport_bbox: Option<[f64; 4]>,
    ticks_viewport_sig: Option<[i32; 4]>,
    center_mgrs: Option<String>,
    last_decision: CatalogCascadeDecision,
    visible_mgrs: Vec<String>,
    active_stream_kind: Option<CatalogStreamKind>,
    /// Planned scenes for Epoch B (or single-epoch active date), back-to-front.
    planned_epoch_b: Vec<PlannedCatalogScene>,
    /// Planned scenes for Epoch A (when `SceneClock::comparison()` is active),
    /// back-to-front.
    planned_epoch_a: Vec<PlannedCatalogScene>,
    slots: AsyncSlotCache<CatalogSceneSlotKey, CatalogSceneSlot>,
    was_visible: HashSet<CatalogSceneSlotKey>,
    deactivated_streams: Vec<StreamKey>,
    discover_cache: DiscoverCache,
    in_flight_discover: HashMap<(String, YearMonth), InFlightDiscover>,
    failed_discover_pages: HashSet<(String, YearMonth)>,
    offline_missed_discover_pages: HashSet<(String, YearMonth)>,
    hydrated_cache: HashMap<String, StacItem>,
    hydrated_order: VecDeque<String>,
    in_flight_hydrate: HashMap<u64, (Vec<String>, CancelToken)>,
    in_flight_hydrate_ids: HashSet<String>,
    failed_hydrate_ids: HashSet<String>,
    offline_missed_hydrate_ids: HashSet<String>,
    offline_missed_scene_keys: HashSet<CatalogSceneSlotKey>,
    last_error: Option<String>,
    observed_tile_bytes: Option<usize>,
    ticks_cache: Mutex<DiscoveredTicksCache>,
}

impl CatalogTemporalMosaic {
    pub(in crate::layers) fn from_request(
        req: CatalogMosaicOpenRequest,
        clock: SceneClock,
    ) -> Self {
        let sensor_profile_id = req
            .sensor_profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let qa_schema = resolve_sensor_profile_or_default(sensor_profile_id.as_deref())
            .and_then(|p| p.qa_schema);
        let has_qa = qa_schema.is_some();
        let band_math_style = if let Some(spec) = req.style.as_ref() {
            BandMathStyle::from_spec(spec, has_qa)
        } else {
            BandMathStyle::from_recipe_id(
                req.lens.physical_recipe_id(),
                qa_schema,
                req.qa_mask_enabled && has_qa,
            )
        };
        let snow_bit = band_math_style.qa_schema().snow_mask_bit();
        let default_bits = band_math_style
            .qa_schema()
            .default_masked_bits_for_recipe(req.lens.physical_recipe_id());
        let qa_snow_user_overridden = req.qa_snow_user_overridden.unwrap_or_else(|| {
            req.style.is_some()
                && snow_bit != 0
                && (band_math_style.qa_mask_bits() & snow_bit) != (default_bits & snow_bit)
        });
        let diff_style = req
            .diff_style
            .unwrap_or_else(|| default_diff_style_for_lens(&req.lens));
        let mut mosaic = Self {
            sensor_profile_id,
            lens: req.lens,
            band_math_style,
            qa_snow_user_overridden,
            diff_style,
            max_cloud_cover: req.max_cloud_cover.clamp(0.0, 100.0),
            compare: CatalogMosaicCompareMode::Single,
            clock_snapshot: clock,
            browse_window: None,
            debouncer: SettleDebouncer::new(MOSAIC_SETTLE_DEBOUNCE),
            last_viewport_mpp: f64::INFINITY,
            camera_center: None,
            viewport_bbox: None,
            ticks_viewport_sig: None,
            center_mgrs: None,
            last_decision: CatalogCascadeDecision::TooCoarse {
                viewport_mpp: f64::INFINITY,
                visible_mgrs_count: 0,
                required_mpp: super::planner::VISUAL_MAX_MPP,
                max_tiles: super::planner::VISUAL_MAX_MGRS_TILES,
            },
            visible_mgrs: Vec::new(),
            active_stream_kind: None,
            planned_epoch_b: Vec::new(),
            planned_epoch_a: Vec::new(),
            slots: AsyncSlotCache::new(
                MAX_OPEN_CATALOG_SCENES,
                MAX_CONCURRENT_VISUAL_OPENS.max(MAX_CONCURRENT_BANDSET_OPENS),
            ),
            was_visible: HashSet::new(),
            deactivated_streams: Vec::new(),
            discover_cache: DiscoverCache::new(MAX_DISCOVER_CACHE_ENTRIES),
            in_flight_discover: HashMap::new(),
            failed_discover_pages: HashSet::new(),
            offline_missed_discover_pages: HashSet::new(),
            hydrated_cache: HashMap::new(),
            hydrated_order: VecDeque::new(),
            in_flight_hydrate: HashMap::new(),
            in_flight_hydrate_ids: HashSet::new(),
            failed_hydrate_ids: HashSet::new(),
            offline_missed_hydrate_ids: HashSet::new(),
            offline_missed_scene_keys: HashSet::new(),
            last_error: None,
            observed_tile_bytes: None,
            ticks_cache: Mutex::new(DiscoveredTicksCache::default()),
        };
        if req.compare != CatalogMosaicCompareMode::Single {
            let _ = mosaic.apply_edit(CatalogMosaicEdit::SetCompareMode(req.compare));
        }
        mosaic
    }

    pub(in crate::layers) fn sensor_profile_id(&self) -> Option<&str> {
        self.sensor_profile_id.as_deref()
    }

    fn sensor_profile(&self) -> Option<SensorProfile> {
        resolve_sensor_profile_or_default(self.sensor_profile_id.as_deref())
    }

    pub(in crate::layers) fn lens(&self) -> &CatalogMosaicLens {
        &self.lens
    }

    pub(in crate::layers) fn active_stream_kind(&self) -> Option<&CatalogStreamKind> {
        self.active_stream_kind.as_ref()
    }

    pub(in crate::layers) const fn max_cloud_cover(&self) -> f32 {
        self.max_cloud_cover
    }

    pub(in crate::layers) const fn band_math_style(&self) -> &BandMathStyle {
        &self.band_math_style
    }

    pub(in crate::layers) const fn qa_snow_user_overridden(&self) -> bool {
        self.qa_snow_user_overridden
    }

    /// Return `true` when this mosaic's `BandMathStyle` matches the unmodified
    /// defaults for its active lens and sensor profile (allowing persistence to
    /// omit `style` completely).
    pub(in crate::layers) fn is_style_default(&self) -> bool {
        let qa_schema = resolve_sensor_profile_or_default(self.sensor_profile_id.as_deref())
            .and_then(|p| p.qa_schema);
        let has_qa = qa_schema.is_some();
        self.band_math_style.matches_recipe_defaults(
            self.lens.physical_recipe_id(),
            qa_schema,
            has_qa,
        )
    }

    /// Return `true` when this mosaic's `TimelineDiffStyle` matches the default
    /// diff style for its active lens (allowing persistence to omit `diff`).
    pub(in crate::layers) fn is_diff_default(&self) -> bool {
        let def = default_diff_style_for_lens(&self.lens);
        self.diff_style.colormap == def.colormap
            && self.diff_style.invert_colormap == def.invert_colormap
            && (self.diff_style.stretch_min - def.stretch_min).abs() <= 1e-12
            && (self.diff_style.stretch_max - def.stretch_max).abs() <= 1e-12
    }

    pub(in crate::layers) const fn diff_style(&self) -> TimelineDiffStyle {
        self.diff_style
    }

    pub(in crate::layers) const fn compare(&self) -> CatalogMosaicCompareMode {
        self.compare
    }

    pub(in crate::layers) fn has_active_comparison(&self) -> bool {
        self.clock_snapshot.comparison().is_some()
            && !matches!(self.compare, CatalogMosaicCompareMode::Single)
    }

    pub(in crate::layers) fn is_too_coarse(&self) -> bool {
        matches!(self.last_decision, CatalogCascadeDecision::TooCoarse { .. })
    }

    fn is_retaining_existing(&self) -> bool {
        matches!(
            self.last_decision,
            CatalogCascadeDecision::RetainExisting { .. }
        )
    }

    /// Downgrade an empty `RetainExisting` cascade decision cleanly to
    /// `TooCoarse` so changing date, cloud cover, or compare mode while zoomed
    /// out in soft overview retention never strands the mosaic empty with
    /// `too_coarse = false` or falsely emits `no_clear_imagery`.
    fn downgrade_empty_retain_to_too_coarse(&mut self) {
        if !self.planned_epoch_b.is_empty() || !self.planned_epoch_a.is_empty() {
            return;
        }
        let CatalogCascadeDecision::RetainExisting {
            visible_mgrs,
            viewport_mpp,
            required_mpp,
            max_tiles,
            ..
        } = &self.last_decision
        else {
            return;
        };
        self.last_decision = CatalogCascadeDecision::TooCoarse {
            viewport_mpp: *viewport_mpp,
            visible_mgrs_count: visible_mgrs.len(),
            required_mpp: *required_mpp,
            max_tiles: *max_tiles,
        };
        self.visible_mgrs.clear();
        self.active_stream_kind = None;
        if self.center_mgrs.is_none() {
            self.debouncer.clear_pending_settle();
        }
        self.invalidate_discovered_ticks_cache();
    }

    fn is_regional_overview(&self) -> bool {
        matches!(
            self.last_decision,
            CatalogCascadeDecision::Stream {
                regional_overview: true,
                ..
            }
        )
    }

    fn has_ready_slots_for_lens(&mut self, visible_mgrs: &[String]) -> bool {
        let CatalogMosaicLens::Analytical(recipe_id) = &self.lens else {
            return false;
        };
        let target_kind = CatalogStreamKind::BandMath(recipe_id.clone());
        self.slots.ready_iter_mut().any(|(k, slot)| {
            k.stream_kind == target_kind
                && slot
                    .provenance
                    .mgrs_tile
                    .as_deref()
                    .is_none_or(|t| visible_mgrs.iter().any(|v| v == t))
        })
    }

    pub(in crate::layers) fn settle_remaining_delay(&self, now: Instant) -> Option<Duration> {
        if self.is_too_coarse() && self.center_mgrs.is_none() {
            return None;
        }
        self.debouncer.remaining_delay(now)
    }

    /// Consume an elapsed pan/zoom settle trigger so the scene scheduler marks
    /// dirty once when the 300 ms debounce window expires.
    pub(in crate::layers) fn take_elapsed_settle(&mut self, now: Instant) -> bool {
        if self.is_too_coarse() && self.center_mgrs.is_none() {
            self.debouncer.clear_pending_settle();
            return false;
        }
        self.debouncer.take_elapsed_settle(now)
    }

    fn invalidate_discovered_ticks_cache(&mut self) {
        lock_unpoisoned(&self.ticks_cache).dirty = true;
    }

    fn invalidate_discovered_ticks_if_fallback(&mut self) {
        let mut cache = lock_unpoisoned(&self.ticks_cache);
        if cache.used_fallback || cache.ticks.is_empty() {
            cache.dirty = true;
        }
    }

    fn refresh_cascade_for_last_viewport(&mut self) {
        let was_too_coarse = self.is_too_coarse();
        let mgrs = self.visible_mgrs.clone();
        let has_ready_analytical = self.has_ready_slots_for_lens(&mgrs);
        let decision = plan_catalog_cascade_with_hysteresis(
            &self.lens,
            self.band_math_style.qa_mask_enabled(),
            self.last_viewport_mpp,
            mgrs,
            None,
            has_ready_analytical,
        );
        self.last_decision = decision.clone();
        if was_too_coarse != self.is_too_coarse() {
            self.invalidate_discovered_ticks_cache();
        }
        match decision {
            CatalogCascadeDecision::TooCoarse { .. } => {
                self.active_stream_kind = None;
                self.planned_epoch_a.clear();
                self.planned_epoch_b.clear();
                if self.center_mgrs.is_none() {
                    self.debouncer.clear_pending_settle();
                }
                self.invalidate_discovered_ticks_if_fallback();
            }
            CatalogCascadeDecision::Stream { kind, .. } => {
                if self
                    .active_stream_kind
                    .as_ref()
                    .is_some_and(|prev| prev != &kind)
                {
                    self.observed_tile_bytes = None;
                }
                self.active_stream_kind = Some(kind);
                self.recompute_planned_scenes();
            }
            CatalogCascadeDecision::RetainExisting { kind, .. } => {
                self.active_stream_kind = Some(kind);
                self.recompute_planned_scenes();
            }
        }
    }

    /// Synchronize the mosaic with the global [`SceneClock`] (active date,
    /// `SinglePass` vs `CloudFreeComposite`, and pinned `Epoch A <-> B`
    /// comparison). Bypasses pan/zoom debounce so explicit clock scrubs react
    /// immediately.
    pub(in crate::layers) fn sync_scene_clock(&mut self, clock: SceneClock) -> bool {
        if self.clock_snapshot == clock {
            return false;
        }
        let had_cmp = self.clock_snapshot.comparison().is_some();
        let has_cmp = clock.comparison().is_some();
        self.clock_snapshot = clock;
        if !has_cmp && had_cmp {
            self.compare = CatalogMosaicCompareMode::Single;
        }
        self.debouncer.bypass_debounce();
        self.recompute_planned_scenes();
        true
    }

    /// Update the active Timeline browse window `(browse_start, browse_end)`
    /// used for Priority-2 background tick enrichment on the center MGRS tile.
    pub(in crate::layers) fn set_browse_window(
        &mut self,
        window: Option<(UtcDate, UtcDate)>,
    ) -> bool {
        let normalized = window.map(|(a, b)| if a <= b { (a, b) } else { (b, a) });
        if self.browse_window == normalized {
            return false;
        }
        self.browse_window = normalized;
        true
    }

    /// Apply a user edit to this live catalog mosaic. Returns `(changed,
    /// disabled_qa_streams)`.
    pub(in crate::layers) fn apply_edit(
        &mut self,
        edit: CatalogMosaicEdit,
    ) -> (bool, Vec<StreamKey>) {
        match edit {
            CatalogMosaicEdit::SetLens(lens) => {
                if self.lens == lens {
                    return (false, Vec::new());
                }
                let qa_schema = self.sensor_profile().and_then(|p| p.qa_schema);
                let has_qa = qa_schema.is_some();
                let qa_enabled = self.band_math_style.qa_mask_enabled() && has_qa;
                let prev_bits = self.band_math_style.qa_mask_bits();
                let prev_dilation = self.band_math_style.qa_dilation_px();
                let mut next_style =
                    BandMathStyle::from_recipe_id(lens.physical_recipe_id(), qa_schema, qa_enabled);
                let _ = next_style.set_qa_dilation_px(prev_dilation);
                let snow_bit = next_style.qa_schema().snow_mask_bit();
                let next_default = next_style.default_qa_mask_bits();
                let next_bits = if self.qa_snow_user_overridden {
                    prev_bits
                } else {
                    // Preserve non-snow user toggles (e.g. Thin Cirrus) while
                    // adapting Snow / Ice to the new recipe's scientific default.
                    (prev_bits & !snow_bit) | (next_default & snow_bit)
                };
                let _ = next_style.set_qa_mask_bits(next_bits);
                self.band_math_style = next_style;
                self.lens = lens;
                self.observed_tile_bytes = None;
                self.diff_style = default_diff_style_for_lens(&self.lens);
                // Reset incompatible compare modes back to Single so app-level
                // `SwipeState` never desyncs with the layer's active compare mode.
                let invalid_scalar_diff =
                    matches!(self.compare, CatalogMosaicCompareMode::ScalarDiff)
                        && !self.supports_scalar_diff();
                let invalid_cross_fade =
                    matches!(self.compare, CatalogMosaicCompareMode::CrossFade { .. })
                        && !self.supports_cross_fade();
                if invalid_scalar_diff || invalid_cross_fade {
                    self.compare = CatalogMosaicCompareMode::Single;
                }
                self.debouncer.bypass_debounce();
                self.refresh_cascade_for_last_viewport();
                (true, Vec::new())
            }
            CatalogMosaicEdit::SetMaxCloudCover(cc) => {
                let clamped = if cc.is_finite() {
                    cc.clamp(0.0, 100.0)
                } else {
                    DEFAULT_MOSAIC_MAX_CLOUD_COVER
                };
                if (self.max_cloud_cover - clamped).abs() <= 1e-4 {
                    return (false, Vec::new());
                }
                self.max_cloud_cover = clamped;
                self.invalidate_discovered_ticks_cache();
                self.debouncer.bypass_debounce();
                self.recompute_planned_scenes();
                (true, Vec::new())
            }
            CatalogMosaicEdit::SetCompareMode(mode) => {
                let normalized = match mode {
                    CatalogMosaicCompareMode::Single => CatalogMosaicCompareMode::Single,
                    CatalogMosaicCompareMode::ScalarDiff => {
                        if !self.supports_scalar_diff()
                            || self.clock_snapshot.comparison().is_none()
                        {
                            return (false, Vec::new());
                        }
                        CatalogMosaicCompareMode::ScalarDiff
                    }
                    CatalogMosaicCompareMode::CrossFade { blend_t } => {
                        if !self.supports_cross_fade() || self.clock_snapshot.comparison().is_none()
                        {
                            return (false, Vec::new());
                        }
                        CatalogMosaicCompareMode::CrossFade {
                            blend_t: clamp_unit_ratio(blend_t),
                        }
                    }
                    CatalogMosaicCompareMode::EpochSwipe => {
                        if self.clock_snapshot.comparison().is_none() {
                            return (false, Vec::new());
                        }
                        CatalogMosaicCompareMode::EpochSwipe
                    }
                };
                if self.compare == normalized {
                    return (false, Vec::new());
                }
                self.compare = normalized;
                self.debouncer.bypass_debounce();
                self.recompute_planned_scenes();
                (true, Vec::new())
            }
            CatalogMosaicEdit::SetBlendT(blend_t) => {
                let CatalogMosaicCompareMode::CrossFade { blend_t: cur } = self.compare else {
                    return (false, Vec::new());
                };
                let next = clamp_unit_ratio(blend_t);
                if (cur - next).abs() <= 1e-4 {
                    return (false, Vec::new());
                }
                self.compare = CatalogMosaicCompareMode::CrossFade { blend_t: next };
                (true, Vec::new())
            }
            CatalogMosaicEdit::BandMath(bm_edit) => {
                let was_qa = self.band_math_style.qa_mask_enabled();
                let prev_bits = self.band_math_style.qa_mask_bits();
                let mut changed = self.band_math_style.apply_edit(bm_edit);
                if let BandMathEdit::SetQaMaskBits(new_bits) = bm_edit {
                    let snow_bit = self.band_math_style.qa_schema().snow_mask_bit();
                    let default_bits = self
                        .band_math_style
                        .qa_schema()
                        .default_masked_bits_for_recipe(self.lens.physical_recipe_id());
                    if new_bits == default_bits {
                        if self.qa_snow_user_overridden {
                            self.qa_snow_user_overridden = false;
                            changed = true;
                        }
                    } else if changed
                        && snow_bit != 0
                        && (prev_bits & snow_bit) != (new_bits & snow_bit)
                    {
                        self.qa_snow_user_overridden =
                            (new_bits & snow_bit) != (default_bits & snow_bit);
                    }
                }
                let mut disabled = Vec::new();
                if was_qa && !self.band_math_style.qa_mask_enabled() {
                    for (_, slot) in self.slots.ready_iter_mut() {
                        if let Some(sk) = slot.content.disable_qa_wanted() {
                            disabled.push(sk);
                        }
                    }
                }
                if was_qa != self.band_math_style.qa_mask_enabled() {
                    self.debouncer.bypass_debounce();
                    self.refresh_cascade_for_last_viewport();
                }
                (changed, disabled)
            }
            CatalogMosaicEdit::SetDiffColormap { colormap, invert } => {
                let changed = self.diff_style.colormap != colormap
                    || self.diff_style.invert_colormap != invert;
                self.diff_style.colormap = colormap;
                self.diff_style.invert_colormap = invert;
                (changed, Vec::new())
            }
            CatalogMosaicEdit::SetDiffStretchRange { min, max } => {
                let Some((lo, hi)) = normalize_stretch_range(
                    self.diff_style.stretch_min,
                    self.diff_style.stretch_max,
                    min,
                    max,
                ) else {
                    return (false, Vec::new());
                };
                self.diff_style.stretch_min = lo;
                self.diff_style.stretch_max = hi;
                (true, Vec::new())
            }
            CatalogMosaicEdit::RetryFailed => {
                let had_err = self.last_error.take().is_some();
                let cleared_slots = self.slots.clear_failed() > 0;
                let cleared_hyd = !self.failed_hydrate_ids.is_empty();
                let cleared_disc = !self.failed_discover_pages.is_empty();
                let cleared_offline = !self.offline_missed_discover_pages.is_empty()
                    || !self.offline_missed_hydrate_ids.is_empty()
                    || !self.offline_missed_scene_keys.is_empty();
                self.failed_hydrate_ids.clear();
                self.failed_discover_pages.clear();
                self.offline_missed_discover_pages.clear();
                self.offline_missed_hydrate_ids.clear();
                self.offline_missed_scene_keys.clear();
                self.debouncer.bypass_debounce();
                (
                    had_err || cleared_slots || cleared_hyd || cleared_disc || cleared_offline,
                    Vec::new(),
                )
            }
        }
    }

    pub(in crate::layers) fn supports_scalar_diff(&self) -> bool {
        match &self.lens {
            CatalogMosaicLens::TrueColor => false,
            CatalogMosaicLens::Analytical(_) => self.band_math_style.is_diffable(),
        }
    }

    pub(in crate::layers) fn supports_cross_fade(&self) -> bool {
        true
    }

    /// Update the visible MGRS tiles and dual GSD + tile-count cascade decision
    /// for the current frame, touching LRU ticks on visible scenes and queuing
    /// stream cancellations for any scene transitioning out of view.
    pub(in crate::layers) fn update_for_camera(
        &mut self,
        camera: &Camera,
        frustum: &CullFrustum,
        viewport_mpp: f64,
        width_px: u32,
        height_px: u32,
        now: Instant,
    ) -> bool {
        let was_too_coarse = self.is_too_coarse();
        let (clat, clon) = camera.center();
        self.camera_center = (clat.is_finite() && clon.is_finite()).then_some((clat, clon));
        let next_center_mgrs = if viewport_mpp.is_finite()
            && viewport_mpp > 0.0
            && viewport_mpp <= TIMELINE_DISCOVERY_MAX_MPP
        {
            veldmap_core::geo::wgs84_to_mgrs_tile(clat, clon)
        } else {
            None
        };
        let center_changed = self.center_mgrs != next_center_mgrs;
        self.center_mgrs = next_center_mgrs;

        let visible_mgrs =
            visible_mgrs_tiles_for_camera(camera, frustum, viewport_mpp, width_px, height_px);
        let has_ready_analytical = self.has_ready_slots_for_lens(&visible_mgrs);
        let decision = plan_catalog_cascade_with_hysteresis(
            &self.lens,
            self.band_math_style.qa_mask_enabled(),
            viewport_mpp,
            visible_mgrs,
            Some(&self.last_decision),
            has_ready_analytical,
        );
        self.last_viewport_mpp = viewport_mpp;
        self.last_decision = decision.clone();

        let next_vp_bbox = if self.center_mgrs.is_some()
            || !matches!(decision, CatalogCascadeDecision::TooCoarse { .. })
        {
            viewport_geo_bbox_for_camera(camera, width_px, height_px)
        } else {
            None
        };
        let next_vp_sig = next_vp_bbox.map(|b| b.map(|v| (v * 100.0).round() as i32));
        let vp_sig_changed = self.ticks_viewport_sig != next_vp_sig;
        self.viewport_bbox = next_vp_bbox;
        self.ticks_viewport_sig = next_vp_sig;

        let settled = match &decision {
            CatalogCascadeDecision::TooCoarse { .. } => {
                let mgrs_changed = !self.visible_mgrs.is_empty();
                self.visible_mgrs.clear();
                self.active_stream_kind = None;
                self.planned_epoch_a.clear();
                self.planned_epoch_b.clear();
                if !was_too_coarse || mgrs_changed || center_changed || vp_sig_changed {
                    self.invalidate_discovered_ticks_cache();
                }
                if let Some(center) = self.center_mgrs.as_ref() {
                    self.debouncer.observe_and_check_settled(
                        clat,
                        clon,
                        viewport_mpp,
                        std::slice::from_ref(center),
                        now,
                    )
                } else {
                    self.debouncer.clear_pending_settle();
                    false
                }
            }
            CatalogCascadeDecision::Stream {
                kind, visible_mgrs, ..
            } => {
                let mgrs_changed = self.visible_mgrs != *visible_mgrs;
                self.visible_mgrs = visible_mgrs.clone();
                if self
                    .active_stream_kind
                    .as_ref()
                    .is_some_and(|prev| prev != kind)
                {
                    self.observed_tile_bytes = None;
                }
                self.active_stream_kind = Some(kind.clone());
                if was_too_coarse || mgrs_changed || center_changed || vp_sig_changed {
                    self.invalidate_discovered_ticks_cache();
                }
                self.recompute_planned_scenes();
                self.debouncer.observe_and_check_settled(
                    clat,
                    clon,
                    viewport_mpp,
                    visible_mgrs,
                    now,
                )
            }
            CatalogCascadeDecision::RetainExisting {
                kind, visible_mgrs, ..
            } => {
                let mgrs_changed = self.visible_mgrs != *visible_mgrs;
                self.visible_mgrs = visible_mgrs.clone();
                self.active_stream_kind = Some(kind.clone());
                self.recompute_planned_scenes();
                if was_too_coarse != self.is_too_coarse()
                    || mgrs_changed
                    || center_changed
                    || vp_sig_changed
                {
                    self.invalidate_discovered_ticks_cache();
                }
                if let Some(center) = self.center_mgrs.as_ref() {
                    self.debouncer.observe_and_check_settled(
                        clat,
                        clon,
                        viewport_mpp,
                        std::slice::from_ref(center),
                        now,
                    )
                } else {
                    self.debouncer.clear_pending_settle();
                    false
                }
            }
        };

        for p in self
            .planned_epoch_b
            .iter()
            .chain(self.planned_epoch_a.iter())
        {
            self.slots.touch(&p.key);
        }

        let qa_enabled = self.band_math_style.qa_mask_enabled();
        let planned_b = &self.planned_epoch_b;
        let planned_a = &self.planned_epoch_a;
        let is_planned = |key: &CatalogSceneSlotKey| {
            planned_b.iter().any(|p| p.key == *key) || planned_a.iter().any(|p| p.key == *key)
        };
        for (key, slot) in self.slots.ready_iter_mut() {
            if is_planned(key) {
                self.was_visible.insert(key.clone());
            } else {
                if self.was_visible.remove(key) {
                    slot.content
                        .push_active_stream_keys(qa_enabled, &mut self.deactivated_streams);
                }
                slot.content.clear_wanted();
            }
        }

        settled
    }

    pub(in crate::layers) fn take_deactivated_streams(&mut self) -> Vec<StreamKey> {
        std::mem::take(&mut self.deactivated_streams)
    }

    fn active_planned_key_set(&self) -> HashSet<CatalogSceneSlotKey> {
        self.planned_epoch_b
            .iter()
            .chain(self.planned_epoch_a.iter())
            .map(|p| p.key.clone())
            .collect()
    }

    /// Iterate unique planned scene keys across Epoch B and Epoch A without
    /// allocating a temporary `HashSet` or cloning scene IDs.
    fn unique_planned_keys(&self) -> impl Iterator<Item = &CatalogSceneSlotKey> {
        self.planned_epoch_b.iter().map(|p| &p.key).chain(
            self.planned_epoch_a
                .iter()
                .map(|p| &p.key)
                .filter(|key| !self.planned_epoch_b.iter().any(|b| b.key == **key)),
        )
    }

    pub(in crate::layers) fn visible_open_scenes(&self) -> usize {
        self.unique_planned_keys()
            .filter(|k| self.slots.is_ready(k))
            .count()
    }

    pub(in crate::layers) fn target_dates(&self) -> (Option<UtcDate>, UtcDate) {
        if let Some(cmp) = self.clock_snapshot.comparison()
            && !matches!(self.compare, CatalogMosaicCompareMode::Single)
        {
            (Some(cmp.epoch_a_date()), cmp.epoch_b_date())
        } else {
            (None, self.clock_snapshot.active_date())
        }
    }

    /// Compute two-tier Tier-1 discovery page keys:
    /// - **Priority 1 (blocking render)**: Active target month(s) for ALL
    ///   `visible_mgrs` (and Epoch A months when comparing).
    /// - **Priority 2 (background timeline tick enrichment)**: Up to
    ///   [`MAX_PRIORITY2_PREFETCH_MONTHS`] (3) additional months inside the
    ///   active Timeline browse window for the **center MGRS tile ONLY**
    ///   (`visible_mgrs.first()`).
    fn needed_discover_keys_tiered(&self) -> TieredDiscoverKeys {
        let mode = self.clock_snapshot.mode();
        let (date_a, date_b) = self.target_dates();
        let mut active_months = months_for_temporal_query(date_b, mode);
        if let Some(da) = date_a {
            for m in months_for_temporal_query(da, mode) {
                if !active_months.contains(&m) {
                    active_months.push(m);
                }
            }
        }

        let actively_streaming = !self.visible_mgrs.is_empty()
            && self.active_stream_kind.is_some()
            && !self.is_retaining_existing();
        let center_tile = self.visible_mgrs.first().or(self.center_mgrs.as_ref());

        let mut priority1 = Vec::new();
        let mut priority2 = Vec::new();

        if actively_streaming {
            priority1.reserve(self.visible_mgrs.len() * active_months.len());
            for tile in &self.visible_mgrs {
                for &month in &active_months {
                    priority1.push((tile.clone(), month));
                }
            }
        } else if let Some(center) = center_tile {
            // Decoupled Timeline discovery (regional zoom-out up to 1,000 m/px
            // or soft analytical overview retention): keep center-tile active
            // months alive as non-blocking background discovery so zooming out
            // slightly NEVER wipes Timeline ticks.
            for &month in &active_months {
                priority2.push((center.clone(), month));
            }
        } else {
            return TieredDiscoverKeys::default();
        }

        if let (Some(center_tile), Some((b_start, b_end))) = (center_tile, self.browse_window) {
            let min_archive = UtcDate::new(MIN_ARCHIVE_PREFETCH_YEAR, 1, 1).unwrap_or(b_start);
            let today = UtcDate::today_utc();
            let lo = b_start.min(b_end).max(min_archive);
            let hi = b_start.max(b_end).min(today);
            if lo <= hi {
                let anchor = if date_b >= lo && date_b <= hi {
                    date_b
                } else {
                    let half = hi.days_since(lo) / 2;
                    lo.add_days(half)
                };
                let lo_idx = lo.year() * 12 + i32::from(lo.month() - 1);
                let hi_idx = hi.year() * 12 + i32::from(hi.month() - 1);
                let anchor_idx = anchor.year() * 12 + i32::from(anchor.month() - 1);
                let min_idx = lo_idx.max(anchor_idx - 12);
                let max_idx = hi_idx.min(anchor_idx + 12);

                let mut candidates = Vec::new();
                for idx in min_idx..=max_idx {
                    let y = idx.div_euclid(12);
                    if let Ok(m) = u8::try_from(idx.rem_euclid(12) + 1)
                        && let Some(ym) = YearMonth::new(y, m)
                        && !active_months.contains(&ym)
                    {
                        candidates.push(ym);
                    }
                }

                candidates.sort_by(|a, b| {
                    let ia = a.year() * 12 + i32::from(a.month() - 1);
                    let ib = b.year() * 12 + i32::from(b.month() - 1);
                    (ia - anchor_idx)
                        .abs()
                        .cmp(&(ib - anchor_idx).abs())
                        .then_with(|| b.cmp(a))
                });
                candidates.truncate(MAX_PRIORITY2_PREFETCH_MONTHS);
                for ym in candidates {
                    priority2.push((center_tile.clone(), ym));
                }
            }
        }

        TieredDiscoverKeys {
            priority1,
            priority2,
        }
    }

    fn ticks_for_mgrs_tile(&self, tile: &str, months: &[YearMonth]) -> Vec<CatalogTickItem> {
        let mut out = Vec::new();
        for &month in months {
            if let Some(page) = self.discover_cache.get(&(tile.to_owned(), month)) {
                out.extend(page.items.iter().cloned());
            }
        }
        out
    }

    /// Recompute `planned_epoch_b` (and `planned_epoch_a` when comparing) from
    /// currently cached Tier-1 ticks in back-to-front painter's order.
    fn recompute_planned_scenes(&mut self) {
        self.planned_epoch_a.clear();
        self.planned_epoch_b.clear();
        let Some(stream_kind) = self.active_stream_kind.clone() else {
            if self.is_retaining_existing() {
                self.downgrade_empty_retain_to_too_coarse();
            }
            return;
        };
        if self.visible_mgrs.is_empty() {
            if self.is_retaining_existing() {
                self.downgrade_empty_retain_to_too_coarse();
            }
            return;
        }
        let mode = self.clock_snapshot.mode();
        let (date_a, date_b) = self.target_dates();
        let stack_cap = if self.is_regional_overview() {
            1
        } else {
            composite_stack_cap_for_visible_tiles(self.visible_mgrs.len())
        };
        let retain_ready_only = self.is_retaining_existing();

        let build_for_date = |target_date: UtcDate| -> Vec<PlannedCatalogScene> {
            let months = months_for_cached_scene_selection(target_date, mode);
            let mut planned = Vec::new();
            let mut seen_ids = HashSet::new();
            // Iterate MGRS tiles farthest-to-nearest (reverse of `visible_mgrs`
            // which is closest-to-center first) so center tiles draw on top on
            // tiny UTM-zone overlap wedges, and within each tile draw fallback
            // cloud-fill passes first and the clearest pass last.
            for tile in self.visible_mgrs.iter().rev() {
                let ticks = self.ticks_for_mgrs_tile(tile, &months);
                let winners = select_scenes_for_mgrs_tile_with_cap(
                    &ticks,
                    tile,
                    target_date,
                    mode,
                    self.max_cloud_cover,
                    stack_cap,
                    self.viewport_bbox,
                );
                for tick in winners {
                    if !seen_ids.insert(tick.id.clone()) {
                        continue;
                    }
                    let key = CatalogSceneSlotKey {
                        item_id: tick.id.clone(),
                        stream_kind: stream_kind.clone(),
                    };
                    if retain_ready_only && !self.slots.is_ready(&key) {
                        continue;
                    }
                    let provenance = SceneProvenance::from_tick(&tick);
                    planned.push(PlannedCatalogScene {
                        key,
                        provenance,
                        bbox: tick.bbox,
                    });
                }
            }
            planned
        };

        let next_b = build_for_date(date_b);
        let next_a = date_a.map(build_for_date).unwrap_or_default();
        self.planned_epoch_b = next_b;
        self.planned_epoch_a = next_a;
        if self.is_retaining_existing()
            && self.planned_epoch_b.is_empty()
            && self.planned_epoch_a.is_empty()
        {
            self.downgrade_empty_retain_to_too_coarse();
        } else {
            self.invalidate_discovered_ticks_if_fallback();
        }
    }

    /// Cancel stale in-flight discovery/hydration/scene-open work and emit the
    /// next bounded batch of async work (honoring pan/zoom settle debounce and
    /// `<= 3` concurrent `BandSet` / `<= 4` `Visual` scene open caps, ordered
    /// closest-to-center first).
    pub(in crate::layers) fn take_pending_work(
        &mut self,
        settled: bool,
        allow_network: bool,
        parent_cancel: &CancelToken,
        alloc_seq: impl FnMut() -> u64,
    ) -> CatalogMosaicPendingWork {
        self.take_pending_work_at(
            settled,
            allow_network,
            Instant::now(),
            parent_cancel,
            alloc_seq,
        )
    }

    pub(super) fn take_pending_work_at(
        &mut self,
        settled: bool,
        allow_network: bool,
        now: Instant,
        parent_cancel: &CancelToken,
        mut alloc_seq: impl FnMut() -> u64,
    ) -> CatalogMosaicPendingWork {
        let mut work = CatalogMosaicPendingWork::default();

        // 1. Cancel stale Tier-1 discoveries no longer needed and prune off-screen
        //    failed/offline markers so panning away & back cleanly retries.
        let TieredDiscoverKeys {
            priority1: p1_pages,
            priority2: p2_pages,
        } = self.needed_discover_keys_tiered();
        let p1_page_set: HashSet<(String, YearMonth)> = p1_pages.iter().cloned().collect();
        let mut needed_page_set = p1_page_set.clone();
        if allow_network {
            needed_page_set.extend(p2_pages.iter().cloned());
        }
        self.in_flight_discover.retain(|key, entry| {
            if needed_page_set.contains(key) {
                entry.priority1 = p1_page_set.contains(key);
                true
            } else {
                entry.cancel.cancel();
                false
            }
        });
        self.failed_discover_pages
            .retain(|key| needed_page_set.contains(key));
        if allow_network {
            self.offline_missed_discover_pages.clear();
            self.offline_missed_hydrate_ids.clear();
            self.offline_missed_scene_keys.clear();
        } else {
            self.offline_missed_discover_pages
                .retain(|key| needed_page_set.contains(key));
        }

        // 2. Cancel stale slot opens no longer planned.
        let active_keys = self.active_planned_key_set();
        self.slots.cancel_loading_except(&active_keys);
        self.slots.clear_failed_except(&active_keys);
        self.offline_missed_scene_keys
            .retain(|key| active_keys.contains(key));
        let active_item_ids: HashSet<&str> =
            active_keys.iter().map(|k| k.item_id.as_str()).collect();
        self.failed_hydrate_ids
            .retain(|id| active_item_ids.contains(id.as_str()));
        self.offline_missed_hydrate_ids
            .retain(|id| active_item_ids.contains(id.as_str()));

        if !settled {
            if self.active_stream_kind.is_none() || self.is_retaining_existing() {
                self.cancel_all_hydrates();
            }
            return work;
        }

        // Check whether every Priority-1 page is already cached (fresh) or
        // already in-flight before emitting this frame's batch. Priority-2
        // background timeline enrichment runs strictly after Priority-1 pages
        // are satisfied/in-flight and never while Offline or Metered.
        let p1_all_cached_or_in_flight = p1_pages.iter().all(|key| {
            !self.discover_cache.needs_fetch(key, now, allow_network)
                || self.in_flight_discover.contains_key(key)
                || self.failed_discover_pages.contains(key)
                || self.offline_missed_discover_pages.contains(key)
        });

        // 3a. Emit missing or (when online) expired Priority-1 `(mgrs_tile, month)`
        //     discoveries (serving warm `catalog.sqlite3` pages even while
        //     offline, and triggering non-blocking background revalidation when
        //     a cached page is stale while online).
        for (tile, month) in p1_pages {
            let key = (tile.clone(), month);
            if !self.discover_cache.needs_fetch(&key, now, allow_network)
                || self.in_flight_discover.contains_key(&key)
                || self.failed_discover_pages.contains(&key)
                || self.offline_missed_discover_pages.contains(&key)
            {
                continue;
            }
            let revalidate = self.discover_cache.contains_key(&key);
            let cancel = parent_cancel.child_token();
            self.in_flight_discover.insert(
                key,
                InFlightDiscover {
                    priority1: true,
                    revalidate,
                    cancel: cancel.clone(),
                },
            );
            work.discovers.push(PendingCatalogDiscover {
                sensor_profile_id: self.sensor_profile_id.clone(),
                mgrs_tile: tile,
                month,
                allow_network,
                revalidate,
                cancel,
            });
        }

        // 3b. Priority-2 background timeline tick enrichment for the center
        //     MGRS tile ONLY (also active up to `TIMELINE_DISCOVERY_MAX_MPP`
        //     when zoomed out past pixel streaming), gated strictly on online &
        //     unpaused mode and all Priority-1 pages already cached or in-flight.
        if allow_network && p1_all_cached_or_in_flight {
            for (tile, month) in p2_pages {
                let key = (tile.clone(), month);
                if !self.discover_cache.needs_fetch(&key, now, true)
                    || self.in_flight_discover.contains_key(&key)
                    || self.failed_discover_pages.contains(&key)
                    || self.offline_missed_discover_pages.contains(&key)
                {
                    continue;
                }
                let revalidate = self.discover_cache.contains_key(&key);
                let cancel = parent_cancel.child_token();
                self.in_flight_discover.insert(
                    key,
                    InFlightDiscover {
                        priority1: false,
                        revalidate,
                        cancel: cancel.clone(),
                    },
                );
                work.discovers.push(PendingCatalogDiscover {
                    sensor_profile_id: self.sensor_profile_id.clone(),
                    mgrs_tile: tile,
                    month,
                    allow_network: true,
                    revalidate,
                    cancel,
                });
            }
        }

        // Stop before hydrating or opening NEW scenes when pixel streaming is
        // paused (`TooCoarse`) or holding already-open analytical overviews
        // (`RetainExisting`).
        let Some(stream_kind) = self.active_stream_kind.clone() else {
            self.cancel_all_hydrates();
            return work;
        };
        if self.is_retaining_existing() {
            self.cancel_all_hydrates();
            return work;
        }

        // 4. Prioritize scenes breadth-first across visible MGRS tiles (closest-to-center
        //    first): open the topmost/highest-priority scene for EVERY visible MGRS tile
        //    before opening fallback composite stack layers 2 & 3 so the entire viewport
        //    populates continuously instead of leaving adjacent tiles blank.
        let prioritized = self.prioritize_planned_breadth_first();

        // 5. Batch missing Tier-2 hydrations into a single `hydrate_items` call
        //    (when `!allow_network`, still probes persistent `stac_items` disk
        //    cache with zero HTTP and records misses in `offline_missed_hydrate_ids`).
        let mut to_hydrate = Vec::new();
        let mut seen_hyd = HashSet::new();
        for planned in &prioritized {
            let id = &planned.key.item_id;
            if self.hydrated_cache.contains_key(id)
                || self.in_flight_hydrate_ids.contains(id)
                || self.failed_hydrate_ids.contains(id)
                || self.offline_missed_hydrate_ids.contains(id)
                || !seen_hyd.insert(id.clone())
            {
                continue;
            }
            to_hydrate.push(id.clone());
        }
        if !to_hydrate.is_empty() {
            let seq = alloc_seq();
            let cancel = parent_cancel.child_token();
            for id in &to_hydrate {
                self.in_flight_hydrate_ids.insert(id.clone());
            }
            self.in_flight_hydrate
                .insert(seq, (to_hydrate.clone(), cancel.clone()));
            work.hydrates.push(PendingCatalogHydrate {
                sensor_profile_id: self.sensor_profile_id.clone(),
                seq,
                item_ids: to_hydrate,
                allow_network,
                cancel,
            });
        }

        // 6. Emit remote COG / BandSet scene opens up to `max_concurrent_opens`
        //    (`<= 3` for BandSet, `<= 4` for Visual 1-COG). Even when
        //    `!allow_network`, cached `cog_headers` open locally with zero HTTP
        //    while cache misses return `OpenSlotError::Offline` and suppress
        //    re-dispatch via `offline_missed_scene_keys`.
        let profile = self.sensor_profile();
        let max_in_flight = stream_kind.max_concurrent_opens();
        for planned in prioritized {
            if self.slots.in_flight_count() >= max_in_flight {
                break;
            }
            if !self.slots.is_unloaded(&planned.key)
                || self.offline_missed_scene_keys.contains(&planned.key)
            {
                continue;
            }
            let Some(item) = self.hydrated_cache.get(&planned.key.item_id) else {
                continue;
            };
            let Some(spec) = profile
                .as_ref()
                .and_then(|p| resolve_stac_item_open_plan(p, item, &planned.key.stream_kind))
            else {
                // Item lacks required bands for this lens — mark failed so we
                // don't spin re-checking it every frame.
                let open_seq = alloc_seq();
                if self
                    .slots
                    .begin_load(planned.key.clone(), open_seq, parent_cancel)
                    .is_some()
                {
                    let _ = self.slots.complete_err(
                        &planned.key,
                        open_seq,
                        format!(
                            "Scene {} lacks required assets for {}",
                            planned.key.item_id,
                            self.lens.label()
                        ),
                    );
                }
                continue;
            };
            let open_seq = alloc_seq();
            let Some(cancel) = self
                .slots
                .begin_load(planned.key.clone(), open_seq, parent_cancel)
            else {
                continue;
            };
            work.scene_opens.push(PendingCatalogSceneOpen {
                slot_key: planned.key,
                open_seq,
                provenance: planned.provenance,
                spec,
                allow_network,
                cancel,
            });
        }

        work
    }

    /// Order planned scenes breadth-first across visible MGRS tiles (closest-to-center
    /// first): depth 0 (topmost/highest-priority scene) of every visible tile first,
    /// followed by depth 1 fallback layers across all tiles, then depth 2, etc.
    fn prioritize_planned_breadth_first(&self) -> Vec<PlannedCatalogScene> {
        let group_top_first = |planned: &[PlannedCatalogScene]| -> Vec<Vec<PlannedCatalogScene>> {
            let mut groups: Vec<Vec<PlannedCatalogScene>> =
                vec![Vec::new(); self.visible_mgrs.len() + 1];
            // Iterate reversed (topmost/clearest first per tile) so within each
            // tile bucket index 0 is the highest-priority base/top scene.
            for scene in planned.iter().rev() {
                let bucket_idx = scene
                    .provenance
                    .mgrs_tile
                    .as_deref()
                    .and_then(|t| self.visible_mgrs.iter().position(|v| v == t))
                    .unwrap_or(self.visible_mgrs.len());
                groups[bucket_idx].push(scene.clone());
            }
            groups
        };

        let groups_b = group_top_first(&self.planned_epoch_b);
        let groups_a = group_top_first(&self.planned_epoch_a);
        let max_depth = groups_b
            .iter()
            .chain(groups_a.iter())
            .map(Vec::len)
            .max()
            .unwrap_or(0);

        let mut out = Vec::with_capacity(self.planned_epoch_b.len() + self.planned_epoch_a.len());
        for depth in 0..max_depth {
            for group in &groups_b {
                if let Some(scene) = group.get(depth) {
                    out.push(scene.clone());
                }
            }
            for group in &groups_a {
                if let Some(scene) = group.get(depth) {
                    out.push(scene.clone());
                }
            }
        }
        out
    }

    pub(in crate::layers) fn on_discover_aborted(&mut self, mgrs_tile: &str, month: YearMonth) {
        let key = (normalize_mgrs_code(mgrs_tile), month);
        self.in_flight_discover.remove(&key);
    }

    pub(in crate::layers) fn on_discover_offline_miss(
        &mut self,
        mgrs_tile: &str,
        month: YearMonth,
    ) {
        let key = (normalize_mgrs_code(mgrs_tile), month);
        self.in_flight_discover.remove(&key);
        self.offline_missed_discover_pages.insert(key);
    }

    pub(in crate::layers) fn on_hydrate_aborted(&mut self, seq: u64, requested_ids: &[String]) {
        self.in_flight_hydrate.remove(&seq);
        for id in requested_ids {
            self.in_flight_hydrate_ids.remove(id);
        }
    }

    pub(in crate::layers) fn on_hydrate_offline_miss(
        &mut self,
        seq: u64,
        requested_ids: &[String],
    ) {
        self.in_flight_hydrate.remove(&seq);
        for id in requested_ids {
            self.in_flight_hydrate_ids.remove(id);
            self.offline_missed_hydrate_ids.insert(id.clone());
        }
    }

    pub(in crate::layers) fn on_scene_open_offline_miss(
        &mut self,
        slot_key: CatalogSceneSlotKey,
        open_seq: u64,
    ) -> bool {
        let changed = self.slots.defer_retry(&slot_key, open_seq);
        self.offline_missed_scene_keys.insert(slot_key);
        changed
    }

    pub(in crate::layers) fn on_discover_complete(
        &mut self,
        mgrs_tile: String,
        month: YearMonth,
        result: Result<Arc<CatalogTickPage>, String>,
    ) -> bool {
        self.on_discover_complete_with_revalidate(
            mgrs_tile,
            month,
            false,
            result,
            Instant::now(),
            current_unix_secs(),
        )
    }

    pub(in crate::layers) fn on_discover_complete_with_revalidate(
        &mut self,
        mgrs_tile: String,
        month: YearMonth,
        revalidate: bool,
        result: Result<Arc<CatalogTickPage>, String>,
        now: Instant,
        now_unix_secs: i64,
    ) -> bool {
        let key = (normalize_mgrs_code(&mgrs_tile), month);
        let in_flight = self.in_flight_discover.remove(&key);
        let was_revalidate = revalidate || in_flight.is_some_and(|entry| entry.revalidate);
        match result {
            Ok(page) => {
                if was_revalidate && page.is_stale {
                    // Defense-in-depth: a background revalidation MUST NEVER
                    // re-arm a `Duration::ZERO` refetch spin-loop by inserting
                    // another stale page into `discover_cache`; retain existing
                    // stale ticks and suppress automatic retries until manual
                    // retry / viewport change.
                    self.failed_discover_pages.insert(key);
                    return true;
                }
                self.failed_discover_pages.remove(&key);
                self.offline_missed_discover_pages.remove(&key);
                self.last_error = None;
                self.discover_cache.insert(key, page, now, now_unix_secs);
                self.invalidate_discovered_ticks_cache();
                self.recompute_planned_scenes();
                true
            }
            Err(err) => {
                self.failed_discover_pages.insert(key);
                self.last_error = Some(err);
                true
            }
        }
    }

    #[cfg(test)]
    pub(super) fn on_discover_complete_at(
        &mut self,
        mgrs_tile: String,
        month: YearMonth,
        result: Result<Arc<CatalogTickPage>, String>,
        now: Instant,
        now_unix_secs: i64,
    ) -> bool {
        self.on_discover_complete_with_revalidate(
            mgrs_tile,
            month,
            false,
            result,
            now,
            now_unix_secs,
        )
    }

    pub(in crate::layers) fn on_hydrate_complete(
        &mut self,
        seq: u64,
        requested_ids: &[String],
        result: Result<Vec<StacItem>, String>,
    ) -> bool {
        self.on_hydrate_complete_with_policy(
            seq,
            requested_ids,
            result,
            HydrateMissDisposition::MarkFailed,
        )
    }

    pub(in crate::layers) fn on_hydrate_complete_with_policy(
        &mut self,
        seq: u64,
        requested_ids: &[String],
        result: Result<Vec<StacItem>, String>,
        miss_disposition: HydrateMissDisposition,
    ) -> bool {
        self.in_flight_hydrate.remove(&seq);
        for id in requested_ids {
            self.in_flight_hydrate_ids.remove(id);
        }
        match result {
            Ok(items) => {
                self.last_error = None;
                let returned: HashSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
                for req_id in requested_ids {
                    if !returned.contains(req_id.as_str()) {
                        match miss_disposition {
                            HydrateMissDisposition::MarkFailed => {
                                self.failed_hydrate_ids.insert(req_id.clone());
                            }
                            HydrateMissDisposition::MarkOfflineMissed => {
                                self.offline_missed_hydrate_ids.insert(req_id.clone());
                            }
                            HydrateMissDisposition::RetryOnline => {
                                // Cache-only partial hit arrived after returning
                                // online: leave missing IDs unmarked so they
                                // immediately re-hydrate online.
                            }
                        }
                    }
                }
                for item in items {
                    let id = item.id.clone();
                    self.failed_hydrate_ids.remove(&id);
                    self.offline_missed_hydrate_ids.remove(&id);
                    if !self.hydrated_cache.contains_key(&id) {
                        while self.hydrated_order.len() >= MAX_HYDRATED_ITEM_CACHE {
                            if let Some(old) = self.hydrated_order.pop_front() {
                                self.hydrated_cache.remove(&old);
                            }
                        }
                        self.hydrated_order.push_back(id.clone());
                    }
                    self.hydrated_cache.insert(id, item);
                }
                true
            }
            Err(err) => {
                for req_id in requested_ids {
                    self.failed_hydrate_ids.insert(req_id.clone());
                }
                self.last_error = Some(err);
                true
            }
        }
    }

    /// Complete a background scene open. Returns evicted `(key, slot)` entries
    /// whose tile streams and GPU cache entries must be purged cleanly.
    pub(in crate::layers) fn on_scene_open_complete(
        &mut self,
        slot_key: CatalogSceneSlotKey,
        open_seq: u64,
        provenance: SceneProvenance,
        outcome: Result<SceneContent, OpenSlotError>,
    ) -> (bool, Vec<CatalogSceneSlot>) {
        let pinned = self.active_planned_key_set();
        match outcome {
            Ok(content) => {
                content.record_seen_into(&mut self.slots);
                let slot = CatalogSceneSlot {
                    content,
                    provenance,
                };
                match self.slots.complete_ok(slot_key, open_seq, slot, &pinned) {
                    Ok(evicted) => {
                        let evicted_slots: Vec<CatalogSceneSlot> = evicted
                            .into_iter()
                            .map(|(k, v)| {
                                self.was_visible.remove(&k);
                                v
                            })
                            .collect();
                        (true, evicted_slots)
                    }
                    Err(_stale) => (false, Vec::new()),
                }
            }
            Err(OpenSlotError::Busy | OpenSlotError::Offline) => {
                let changed = self.slots.defer_retry(&slot_key, open_seq);
                (changed, Vec::new())
            }
            Err(OpenSlotError::NotFound(msg) | OpenSlotError::Failed(msg)) => {
                let changed = self.slots.complete_err(&slot_key, open_seq, msg);
                (changed, Vec::new())
            }
        }
    }

    pub(in crate::layers) fn planned_epoch_b(&self) -> &[PlannedCatalogScene] {
        &self.planned_epoch_b
    }

    pub(in crate::layers) fn planned_epoch_a(&self) -> &[PlannedCatalogScene] {
        &self.planned_epoch_a
    }

    pub(in crate::layers) fn ready_slot(
        &self,
        key: &CatalogSceneSlotKey,
    ) -> Option<&CatalogSceneSlot> {
        self.slots.get_ready(key)
    }

    pub(in crate::layers) fn ready_slot_mut(
        &mut self,
        key: &CatalogSceneSlotKey,
    ) -> Option<&mut CatalogSceneSlot> {
        self.slots.get_ready_mut(key)
    }

    /// Iterate ready scenes for Epoch B (or active single epoch) in
    /// back-to-front painter's order.
    pub(in crate::layers) fn ready_epoch_b_iter(
        &self,
    ) -> impl DoubleEndedIterator<Item = (&CatalogSceneSlotKey, &CatalogSceneSlot)> {
        self.planned_epoch_b
            .iter()
            .filter_map(|p| self.slots.get_ready(&p.key).map(|s| (&p.key, s)))
    }

    /// Iterate ready scenes for Epoch A (when comparing) in back-to-front
    /// painter's order.
    pub(in crate::layers) fn ready_epoch_a_iter(
        &self,
    ) -> impl DoubleEndedIterator<Item = (&CatalogSceneSlotKey, &CatalogSceneSlot)> {
        self.planned_epoch_a
            .iter()
            .filter_map(|p| self.slots.get_ready(&p.key).map(|s| (&p.key, s)))
    }

    #[cfg(test)]
    pub(in crate::layers) fn set_test_viewport_state(
        &mut self,
        visible_mgrs: Vec<String>,
        stream_kind: CatalogStreamKind,
    ) {
        self.last_viewport_mpp = match &stream_kind {
            CatalogStreamKind::Visual => super::planner::ANALYTICAL_MAX_MPP + 40.0,
            CatalogStreamKind::BandMath(_) => super::planner::ANALYTICAL_MAX_MPP - 10.0,
        };
        self.center_mgrs = visible_mgrs.first().cloned();
        self.visible_mgrs = visible_mgrs.clone();
        self.active_stream_kind = Some(stream_kind.clone());
        self.last_decision = CatalogCascadeDecision::Stream {
            kind: stream_kind,
            visible_mgrs,
            regional_overview: false,
        };
        self.invalidate_discovered_ticks_cache();
        self.recompute_planned_scenes();
    }

    #[cfg(test)]
    pub(super) fn set_test_viewport_bbox(&mut self, bbox: Option<[f64; 4]>) {
        self.viewport_bbox = bbox;
        self.ticks_viewport_sig = bbox.map(|b| b.map(|v| (v * 100.0).round() as i32));
        self.invalidate_discovered_ticks_cache();
        self.recompute_planned_scenes();
    }

    #[cfg(test)]
    pub(in crate::layers) fn insert_test_ready_scene(
        &mut self,
        epoch_a: bool,
        key: CatalogSceneSlotKey,
        content: SceneContent,
        provenance: SceneProvenance,
    ) {
        self.active_stream_kind = Some(key.stream_kind.clone());
        if let Some(mgrs) = provenance.mgrs_tile.as_deref()
            && !self.visible_mgrs.iter().any(|t| t == mgrs)
        {
            self.visible_mgrs.push(mgrs.to_owned());
        }
        self.center_mgrs = self.visible_mgrs.first().cloned();
        self.last_decision = CatalogCascadeDecision::Stream {
            kind: key.stream_kind.clone(),
            visible_mgrs: self.visible_mgrs.clone(),
            regional_overview: false,
        };
        let planned = PlannedCatalogScene {
            key: key.clone(),
            provenance: provenance.clone(),
            bbox: None,
        };
        if epoch_a {
            self.planned_epoch_a.push(planned);
        } else {
            self.planned_epoch_b.push(planned);
        }
        self.invalidate_discovered_ticks_cache();
        let pinned = self.active_planned_key_set();
        let cancel = CancelToken::new();
        let _ = self.slots.begin_load(key.clone(), 1, &cancel);
        let _ = self.slots.complete_ok(
            key,
            1,
            CatalogSceneSlot {
                content,
                provenance,
            },
            &pinned,
        );
    }

    pub(in crate::layers) fn active_streams(&self) -> Vec<&LayerStream> {
        let qa_enabled = self.band_math_style.qa_mask_enabled();
        let mut out = Vec::new();
        for key in self.unique_planned_keys() {
            if let Some(slot) = self.slots.get_ready(key) {
                slot.content.push_active_streams(qa_enabled, &mut out);
            }
        }
        out
    }

    pub(in crate::layers) fn active_stream_count(&self) -> usize {
        let qa_enabled = self.band_math_style.qa_mask_enabled();
        self.unique_planned_keys()
            .filter_map(|key| self.slots.get_ready(key))
            .map(|slot| slot.content.active_stream_count(qa_enabled))
            .sum()
    }

    pub(in crate::layers) fn all_source_ids(&self) -> Vec<SourceId> {
        self.slots.seen_source_ids()
    }

    pub(in crate::layers) fn has_source(&self, id: SourceId) -> bool {
        self.slots.has_seen_source(id)
    }

    pub(in crate::layers) fn all_stream_keys(&self) -> Vec<StreamKey> {
        self.slots.seen_stream_keys()
    }

    pub(in crate::layers) fn observe_stream_tile_bytes(&mut self, stream: StreamKey, bytes: usize) {
        let mut matched_active = false;
        for (key, slot) in self.slots.ready_iter_mut() {
            if slot.content.observe_stream_tile_bytes(stream, bytes)
                && self
                    .active_stream_kind
                    .as_ref()
                    .is_none_or(|active| active == &key.stream_kind)
            {
                matched_active = true;
            }
        }
        if matched_active && bytes > 0 {
            self.observed_tile_bytes = Some(
                self.observed_tile_bytes
                    .map_or(bytes, |prev| prev.max(bytes)),
            );
        }
    }

    pub(in crate::layers) fn observed_tile_bytes(&self) -> usize {
        self.observed_tile_bytes
            .unwrap_or(DEFAULT_CATALOG_MOSAIC_TILE_BYTES)
            .max(1)
    }

    /// Effective logical band multiplier for the currently active stream kind
    /// (including QA when enabled).
    pub(in crate::layers) fn active_band_weight(&self) -> usize {
        self.active_stream_kind.as_ref().map_or(1, |k| {
            k.logical_band_weight(self.band_math_style.qa_mask_enabled())
                .max(1)
        })
    }

    /// Band-scaled single logical pyramid VRAM appetite weight so multi-MGRS
    /// mosaics scale fairly with active band count without starving the
    /// planetary basemap.
    pub(in crate::layers) fn logical_appetite_weight_bytes(&self) -> u64 {
        if self.is_too_coarse() {
            return 0;
        }
        let bands = self.active_band_weight();
        ((self.observed_tile_bytes() as u64).saturating_mul(bands as u64)).max(1024)
    }

    pub(in crate::layers) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        if let Some((_, first)) = self.ready_epoch_b_iter().next_back()
            && let Some(gsd) = first.content.source_pixel_size_m()
        {
            return Some(gsd);
        }
        Some((10.0, 10.0))
    }

    pub(in crate::layers) fn clear_all_wanted(&mut self) {
        self.visible_mgrs.clear();
        self.center_mgrs = None;
        self.camera_center = None;
        self.viewport_bbox = None;
        self.ticks_viewport_sig = None;
        self.planned_epoch_a.clear();
        self.planned_epoch_b.clear();
        self.deactivated_streams.clear();
        self.was_visible.clear();
        self.invalidate_discovered_ticks_cache();
        for (_, slot) in self.slots.ready_iter_mut() {
            slot.content.clear_wanted();
        }
    }

    pub(in crate::layers) fn cancel_all_loading(&mut self) {
        for (_, entry) in self.in_flight_discover.drain() {
            entry.cancel.cancel();
        }
        self.cancel_all_hydrates();
        self.slots.cancel_all_loading();
    }

    pub(in crate::layers) fn scratch_requirements(&self) -> ScratchDemand {
        let Some(kind) = self.active_stream_kind.as_ref() else {
            return ScratchDemand::NONE;
        };
        let ready_b: Vec<&CatalogSceneSlot> = self.ready_epoch_b_iter().map(|(_, s)| s).collect();
        let ready_a: Vec<&CatalogSceneSlot> = self.ready_epoch_a_iter().map(|(_, s)| s).collect();
        if ready_b.is_empty() && ready_a.is_empty() {
            return ScratchDemand::NONE;
        }
        let qa_enabled = self.band_math_style.qa_mask_enabled();
        let any_qa = |slots: &[&CatalogSceneSlot]| -> bool {
            qa_enabled
                && slots
                    .iter()
                    .any(|s| matches!(&s.content, SceneContent::BandSet { qa: Some(_), .. }))
        };

        let single_demand = |slots: &[&CatalogSceneSlot]| -> ScratchDemand {
            if slots.is_empty() {
                return ScratchDemand::NONE;
            }
            match kind {
                CatalogStreamKind::Visual => {
                    if slots.len() > 1 {
                        ScratchDemand::SINGLE_RGBA
                    } else {
                        ScratchDemand::NONE
                    }
                }
                CatalogStreamKind::BandMath(_) => ScratchDemand::band_math(
                    self.band_math_style.required_bands(),
                    any_qa(slots),
                    slots.len() > 1,
                ),
            }
        };

        if !self.has_active_comparison() || ready_a.is_empty() {
            return single_demand(&ready_b);
        }

        match self.compare {
            CatalogMosaicCompareMode::Single => single_demand(&ready_b),
            CatalogMosaicCompareMode::EpochSwipe => {
                single_demand(&ready_a).merge(single_demand(&ready_b))
            }
            CatalogMosaicCompareMode::ScalarDiff => match kind {
                CatalogStreamKind::BandMath(_) if self.band_math_style.is_diffable() => {
                    let qa_a = any_qa(&ready_a);
                    let qa_b = any_qa(&ready_b);
                    ScratchDemand::temporal_diff(
                        self.band_math_style.required_bands(),
                        qa_a || qa_b,
                        ready_a.len() > 1 && qa_a,
                        ready_b.len() > 1,
                    )
                }
                _ => single_demand(&ready_b),
            },
            CatalogMosaicCompareMode::CrossFade { .. } => match kind {
                CatalogStreamKind::Visual => ScratchDemand::DUAL_RGBA,
                CatalogStreamKind::BandMath(_) => ScratchDemand::band_math_cross_fade(
                    self.band_math_style.required_bands(),
                    any_qa(&ready_a) || any_qa(&ready_b),
                ),
            },
        }
    }

    fn cancel_all_hydrates(&mut self) {
        for (_, (_, tok)) in self.in_flight_hydrate.drain() {
            tok.cancel();
        }
        self.in_flight_hydrate_ids.clear();
    }

    /// Count blocking Priority-1 discovery pages (active date/viewport with no
    /// cached page yet). Excludes Priority-2 timeline prefetch and background
    /// stale-while-revalidate refreshes so the loading badge never gets stuck.
    fn discovering_p1_blocking_count(&self) -> usize {
        self.in_flight_discover
            .values()
            .filter(|entry| entry.priority1 && !entry.revalidate)
            .count()
    }

    /// Count non-blocking background discovery pages (Priority-2 timeline
    /// enrichment and stale-while-revalidate refreshes).
    fn discovering_background_count(&self) -> usize {
        self.in_flight_discover
            .values()
            .filter(|entry| !entry.priority1 || entry.revalidate)
            .count()
    }

    /// Count depth-0 (topmost visible MGRS tile) primary hydrations and scene
    /// opens currently in flight (plus queued `Unloaded` depth-0 scenes while
    /// `allow_network` is `true` and not `OfflineMiss`/`Failed` so newly
    /// visible tiles never briefly flash `"Ready"` during debounce/open-queue
    /// wait) across the active epoch(s).
    fn primary_hydrating_and_loading_counts(&self, allow_network: bool) -> (usize, usize) {
        let mut primary_hydrate_ids: HashSet<&str> = HashSet::new();
        let mut primary_loading_keys: HashSet<&CatalogSceneSlotKey> = HashSet::new();
        let epochs: [&[PlannedCatalogScene]; 2] = if self.has_active_comparison() {
            [&self.planned_epoch_b, &self.planned_epoch_a]
        } else {
            [&self.planned_epoch_b, &[]]
        };
        for planned in epochs {
            let mut seen_tiles: HashSet<&str> = HashSet::new();
            for scene in planned.iter().rev() {
                let is_primary = match scene.provenance.mgrs_tile.as_deref() {
                    Some(tile) => seen_tiles.insert(tile),
                    None => true,
                };
                if !is_primary {
                    continue;
                }
                if self.in_flight_hydrate_ids.contains(&scene.key.item_id) {
                    primary_hydrate_ids.insert(scene.key.item_id.as_str());
                }
                if self.slots.is_loading(&scene.key)
                    || (allow_network
                        && self.slots.is_unloaded(&scene.key)
                        && !self.offline_missed_scene_keys.contains(&scene.key)
                        && !self.offline_missed_hydrate_ids.contains(&scene.key.item_id)
                        && !self.failed_hydrate_ids.contains(&scene.key.item_id))
                {
                    primary_loading_keys.insert(&scene.key);
                }
            }
        }
        (primary_hydrate_ids.len(), primary_loading_keys.len())
    }

    /// Total in-flight catalog async operations (P1 + P2/SWR discovery pages +
    /// hydration batches + scene opens) for unified network telemetry.
    pub(in crate::layers) fn active_network_ops(&self) -> usize {
        self.in_flight_discover.len() + self.in_flight_hydrate.len() + self.slots.in_flight_count()
    }

    /// Maximum stacked ready scene depth on any single MGRS tile across the
    /// active epoch(s), used to size `per_slot_tile_cap` fairly without
    /// penalizing spatially non-overlapping MGRS tiles.
    pub(in crate::layers) fn max_ready_overlap_depth(&self) -> usize {
        let mut counts: HashMap<Option<&str>, usize> = HashMap::new();
        for (_, slot) in self.ready_epoch_b_iter() {
            *counts
                .entry(slot.provenance.mgrs_tile.as_deref())
                .or_insert(0) += 1;
        }
        if self.has_active_comparison() {
            for (_, slot) in self.ready_epoch_a_iter() {
                *counts
                    .entry(slot.provenance.mgrs_tile.as_deref())
                    .or_insert(0) += 1;
            }
        }
        counts.values().copied().max().unwrap_or(1).max(1)
    }

    fn compute_discovered_ticks_uncached(&self) -> (Vec<DiscoveredTick>, bool) {
        let center_tile = self
            .visible_mgrs
            .first()
            .map(String::as_str)
            .or(self.center_mgrs.as_deref());
        let Some(center_tile) = center_tile else {
            return (Vec::new(), false);
        };

        let valid_vp = self
            .viewport_bbox
            .filter(|&b| is_valid_non_antimeridian_bbox(b));
        let max_cc = self.max_cloud_cover.clamp(0.0, 100.0);

        let item_matches_viewport = |item: &CatalogTickItem| -> Option<UtcDate> {
            let date = item.datetime.as_deref().and_then(UtcDate::parse_iso)?;
            // Filter out passes whose known footprint misses the visible viewport.
            if let (Some(vp), Some(tb)) = (
                valid_vp,
                item.bbox.filter(|&b| is_valid_non_antimeridian_bbox(b)),
            ) && intersect_bboxes(tb, vp).is_none()
            {
                return None;
            }
            Some(date)
        };

        let center_has_viewport_items = self
            .discover_cache
            .iter()
            .filter(|((tile, _), _)| tile == center_tile)
            .any(|(_, page)| {
                page.items
                    .iter()
                    .any(|item| item_matches_viewport(item).is_some())
            });

        let mut by_date: BTreeMap<UtcDate, Vec<&CatalogTickItem>> = BTreeMap::new();
        let mut matched_any_page = false;
        for ((tile, _month), page) in self.discover_cache.iter() {
            let include_tile = if center_has_viewport_items {
                tile == center_tile
            } else if !self.visible_mgrs.is_empty() {
                self.visible_mgrs.iter().any(|t| t == tile)
            } else {
                tile == center_tile
            };
            if !include_tile {
                continue;
            }
            matched_any_page = true;
            for item in &page.items {
                let Some(date) = item_matches_viewport(item) else {
                    continue;
                };
                by_date.entry(date).or_default().push(item);
            }
        }

        let mut out: Vec<DiscoveredTick> = Vec::with_capacity(by_date.len());
        for (date, mut items) in by_date {
            // Exclude partial-swath slivers (`nodata > 75%`) on any date that
            // has at least one fuller pass (`nodata <= 75%` or unknown).
            let has_fuller = items.iter().any(|it| {
                it.nodata_percentage
                    .filter(|v| v.is_finite())
                    .is_none_or(|nd| nd.clamp(0.0, 100.0) <= TICK_SLIVER_NODATA_PCT)
            });
            if has_fuller {
                items.retain(|it| {
                    it.nodata_percentage
                        .filter(|v| v.is_finite())
                        .is_none_or(|nd| nd.clamp(0.0, 100.0) <= TICK_SLIVER_NODATA_PCT)
                });
            }
            items.sort_by(|a, b| {
                let ca = a
                    .cloud_cover
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(0.0, 100.0));
                let cb = b
                    .cloud_cover
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(0.0, 100.0));
                let na = a
                    .nodata_percentage
                    .filter(|v| v.is_finite())
                    .map_or(50.0, |v| v.clamp(0.0, 100.0));
                let nb = b
                    .nodata_percentage
                    .filter(|v| v.is_finite())
                    .map_or(50.0, |v| v.clamp(0.0, 100.0));
                cb.is_some()
                    .cmp(&ca.is_some())
                    .then_with(|| ca.unwrap_or(101.0).total_cmp(&cb.unwrap_or(101.0)))
                    .then_with(|| na.total_cmp(&nb))
                    .then_with(|| a.id.cmp(&b.id))
            });
            if let Some(best) = items.first() {
                let cloud_cover = best
                    .cloud_cover
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(0.0, 100.0));
                let snow_ice_percentage = best
                    .snow_ice_percentage
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(0.0, 100.0));
                let eligible = cloud_cover.unwrap_or(50.0) <= max_cc + 1e-4;
                out.push(DiscoveredTick {
                    date,
                    cloud_cover,
                    snow_ice_percentage,
                    eligible,
                });
            }
        }

        // If center/visible MGRS tiles have no cached pages yet (e.g., mid-pan),
        // fall back to planned scene provenance so ticks stay informative.
        let used_fallback = !matched_any_page || out.is_empty();
        if used_fallback && out.is_empty() {
            let mut fallback_by_date: BTreeMap<UtcDate, Option<f32>> = BTreeMap::new();
            for planned in self
                .planned_epoch_b
                .iter()
                .chain(self.planned_epoch_a.iter())
            {
                let date = planned
                    .provenance
                    .acquisition_utc
                    .as_deref()
                    .and_then(UtcDate::parse_iso)
                    .or_else(|| UtcDate::parse_iso(&planned.provenance.date_label));
                if let Some(d) = date {
                    let finite_cloud = planned
                        .provenance
                        .cloud_cover
                        .filter(|c| c.is_finite())
                        .map(|c| c.clamp(0.0, 100.0));
                    fallback_by_date
                        .entry(d)
                        .and_modify(|existing| match (*existing, finite_cloud) {
                            (Some(cur), Some(next)) if next < cur => *existing = Some(next),
                            (None, Some(next)) => *existing = Some(next),
                            _ => {}
                        })
                        .or_insert(finite_cloud);
                }
            }
            out = fallback_by_date
                .into_iter()
                .map(|(date, cloud_cover)| DiscoveredTick {
                    date,
                    cloud_cover,
                    snow_ice_percentage: None,
                    eligible: cloud_cover.unwrap_or(50.0) <= max_cc + 1e-4,
                })
                .collect();
        }
        (out, used_fallback)
    }

    fn compute_ticks_digest(ticks: &[DiscoveredTick]) -> u64 {
        let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
        let mix_bytes = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        let encode_opt_f32 = |val: Option<f32>| -> u64 {
            match val {
                Some(c) => (1u64 << 32) | u64::from(if c == 0.0 { 0.0_f32 } else { c }.to_bits()),
                None => 0,
            }
        };
        mix_bytes(&mut digest, &(ticks.len() as u64).to_le_bytes());
        for tick in ticks {
            mix_bytes(&mut digest, &tick.date.days_since_epoch().to_le_bytes());
            mix_bytes(&mut digest, &encode_opt_f32(tick.cloud_cover).to_le_bytes());
            mix_bytes(
                &mut digest,
                &encode_opt_f32(tick.snow_ice_percentage).to_le_bytes(),
            );
            mix_bytes(&mut digest, &[u8::from(tick.eligible)]);
        }
        digest
    }

    fn refresh_discovered_ticks_cache(&self, cache: &mut DiscoveredTicksCache) {
        if !cache.dirty {
            return;
        }
        let (ticks, used_fallback) = self.compute_discovered_ticks_uncached();
        let digest = Self::compute_ticks_digest(&ticks);
        cache.ticks = ticks;
        cache.digest = digest;
        cache.used_fallback = used_fallback;
        cache.dirty = false;
        #[cfg(test)]
        {
            cache.recompute_count = cache.recompute_count.saturating_add(1);
        }
    }

    /// Aggregate sorted unique [`DiscoveredTick`] entries discovered for the
    /// center MGRS viewport (surviving regional zoom-out up to
    /// `TIMELINE_DISCOVERY_MAX_MPP`, returning empty at orbital zoom so stale
    /// ticks from another region never leak onto the Timeline). Cached with a
    /// dirty flag so repeated calls across a frame do not rescan `discover_cache`.
    pub(in crate::layers) fn discovered_ticks(&self) -> Vec<DiscoveredTick> {
        let mut cache = lock_unpoisoned(&self.ticks_cache);
        self.refresh_discovered_ticks_cache(&mut cache);
        cache.ticks.clone()
    }

    fn discovered_ticks_digest(&self) -> u64 {
        let mut cache = lock_unpoisoned(&self.ticks_cache);
        self.refresh_discovered_ticks_cache(&mut cache);
        cache.digest
    }

    #[cfg(test)]
    pub(super) fn discovered_ticks_recompute_count(&self) -> u64 {
        lock_unpoisoned(&self.ticks_cache).recompute_count
    }

    fn effective_center_lat_lon(&self) -> Option<(f64, f64)> {
        self.camera_center.or_else(|| {
            self.viewport_bbox
                .filter(|&b| is_valid_non_antimeridian_bbox(b))
                .map(|[w, s, e, n]| (0.5 * (s + n), 0.5 * (w + e)))
        })
    }

    /// Return `true` when `scene` belongs to `center_tile` OR its STAC
    /// footprint `bbox` covers the viewport center `(clat, clon)` (handling
    /// Sentinel-2's ~10 km MGRS overlap and UTM zone-boundary overlap wedges).
    fn scene_covers_center(&self, scene: &PlannedCatalogScene, center_tile: &str) -> bool {
        if scene.provenance.mgrs_tile.as_deref() == Some(center_tile) {
            return true;
        }
        if let (Some(bbox), Some((clat, clon))) = (scene.bbox, self.effective_center_lat_lon()) {
            return is_valid_non_antimeridian_bbox(bbox)
                && (bbox[0]..=bbox[2]).contains(&clon)
                && (bbox[1]..=bbox[3]).contains(&clat);
        }
        false
    }

    /// Acquisition date of the winning (clearest, highest-priority) scene
    /// covering the viewport center (`planned_epoch_b` is stored back-to-front
    /// painter's order, so the final matching element is the winning topmost
    /// scene).
    pub(in crate::layers) fn winning_center_date(&self) -> Option<UtcDate> {
        let parse_prov = |p: &PlannedCatalogScene| {
            p.provenance
                .acquisition_utc
                .as_deref()
                .and_then(UtcDate::parse_iso)
                .or_else(|| UtcDate::parse_iso(&p.provenance.date_label))
        };
        if let Some(center_tile) = self.visible_mgrs.first() {
            if let Some(date) = self
                .planned_epoch_b
                .iter()
                .rev()
                .find(|p| p.provenance.mgrs_tile.as_deref() == Some(center_tile.as_str()))
                .and_then(parse_prov)
            {
                return Some(date);
            }
            if let Some(date) = self
                .planned_epoch_b
                .iter()
                .rev()
                .find(|p| self.scene_covers_center(p, center_tile))
                .and_then(parse_prov)
            {
                return Some(date);
            }
        }
        self.planned_epoch_b.iter().rev().find_map(parse_prov)
    }

    /// Return `true` when discovery for the center MGRS tile has completed at
    /// streaming zoom, no async fetches/opens are in flight, and no clear
    /// planned scene covers the viewport center on the active date (zero
    /// planned scenes on `center_tile` or overlapping `(center_lat, center_lon)`,
    /// or all center-covering scenes are >= 95% cloud-covered under active SCL
    /// cloud masking in `BandMath` mode).
    fn has_no_clear_imagery(&self) -> bool {
        if self.is_too_coarse()
            || self.is_retaining_existing()
            || self.discovering_p1_blocking_count() > 0
            || !self.in_flight_hydrate_ids.is_empty()
            || self.slots.in_flight_count() > 0
            || self.slots.failed_count() > 0
        {
            return false;
        }
        let Some(center_tile) = self.visible_mgrs.first() else {
            return false;
        };
        let mode = self.clock_snapshot.mode();
        let (_, date_b) = self.target_dates();
        let active_months = months_for_temporal_query(date_b, mode);
        if active_months.is_empty() {
            return false;
        }
        let center_discovered = active_months
            .iter()
            .all(|&m| self.discover_cache.contains_key(&(center_tile.clone(), m)));
        if !center_discovered {
            return false;
        }
        let center_scenes: Vec<&PlannedCatalogScene> = self
            .planned_epoch_b
            .iter()
            .filter(|p| self.scene_covers_center(p, center_tile))
            .collect();
        if center_scenes.is_empty() {
            return true;
        }
        matches!(
            self.active_stream_kind,
            Some(CatalogStreamKind::BandMath(_))
        ) && self.band_math_style.qa_mask_enabled()
            && center_scenes
                .iter()
                .all(|p| p.provenance.cloud_cover.is_some_and(|cc| cc >= 95.0))
    }

    /// Combined `(min_date, max_date)` UTC span across discovered acquisition
    /// ticks for this live mosaic, if any.
    #[cfg(test)]
    pub(in crate::layers) fn date_bounds(&self) -> Option<(UtcDate, UtcDate)> {
        let ticks = self.discovered_ticks();
        let first = ticks.first()?.date;
        let last = ticks.last()?.date;
        Some((first, last))
    }

    #[cfg(test)]
    pub(in crate::layers) fn frame_snapshot(&self) -> CatalogMosaicFrameSnapshot {
        self.frame_snapshot_with_network(false, self.clock_snapshot.auto_stream_paused())
    }

    /// Return `true` when this catalog mosaic supports pixel quality masking —
    /// either because a ready Epoch B scene currently carries a QA band OR
    /// because the active sensor profile defines a QA schema (so unchecking
    /// `"Pixel Quality Mask"` on `TrueColor` / switching to `Visual` `TCI.tif`,
    /// loading states, and regional overview tiers never vanish the QA toggle).
    pub(in crate::layers) fn has_qa_support(&self) -> bool {
        let has_ready_qa = self
            .ready_epoch_b_iter()
            .any(|(_, s)| matches!(&s.content, SceneContent::BandSet { qa: Some(_), .. }));
        has_ready_qa || self.sensor_profile().is_some_and(|p| p.qa_schema.is_some())
    }

    pub(in crate::layers) fn frame_snapshot_with_network(
        &self,
        is_offline: bool,
        auto_stream_paused: bool,
    ) -> CatalogMosaicFrameSnapshot {
        let (too_coarse, visible_mgrs_count) = match &self.last_decision {
            CatalogCascadeDecision::TooCoarse {
                visible_mgrs_count, ..
            } => (true, *visible_mgrs_count),
            CatalogCascadeDecision::Stream { visible_mgrs, .. }
            | CatalogCascadeDecision::RetainExisting { visible_mgrs, .. } => {
                (false, visible_mgrs.len())
            }
        };
        let has_qa = self.has_qa_support();
        let discovered_ticks_digest = self.discovered_ticks_digest();
        let allow_network = !is_offline && !auto_stream_paused;
        let (primary_hydrating_items, primary_loading_scenes) =
            self.primary_hydrating_and_loading_counts(allow_network);
        CatalogMosaicFrameSnapshot {
            too_coarse,
            active_stream_kind: self.active_stream_kind.clone(),
            visible_mgrs_count,
            visible_open_scenes: self.visible_open_scenes(),
            loading_scenes: self.slots.in_flight_count(),
            primary_loading_scenes,
            discovering_pages: self.discovering_p1_blocking_count(),
            background_discovering_pages: self.discovering_background_count(),
            hydrating_items: self.in_flight_hydrate_ids.len(),
            primary_hydrating_items,
            failed_scenes: self.slots.failed_count(),
            active_stream_count: self.active_stream_count(),
            has_qa,
            source_pixel_size_m_bits: self
                .source_pixel_size_m()
                .map(|(x, y)| (x.to_bits(), y.to_bits())),
            has_last_error: self.last_error.is_some(),
            discovered_ticks_digest,
            winning_center_date: self.winning_center_date(),
            no_clear_imagery: self.has_no_clear_imagery(),
            is_offline,
            auto_stream_paused,
        }
    }

    #[cfg(test)]
    pub(in crate::layers) fn to_summary(&self) -> CatalogMosaicSummary {
        self.to_summary_with_network(false, self.clock_snapshot.auto_stream_paused())
    }

    pub(in crate::layers) fn to_summary_with_network(
        &self,
        is_offline: bool,
        auto_stream_paused: bool,
    ) -> CatalogMosaicSummary {
        let (too_coarse, required_mpp, visible_mgrs_count, max_tiles) = match &self.last_decision {
            CatalogCascadeDecision::TooCoarse {
                visible_mgrs_count,
                required_mpp,
                max_tiles,
                ..
            } => (true, *required_mpp, *visible_mgrs_count, *max_tiles),
            CatalogCascadeDecision::Stream {
                kind, visible_mgrs, ..
            } => {
                let (req_mpp, max_t) = match kind {
                    CatalogStreamKind::Visual => (
                        super::planner::VISUAL_MAX_MPP,
                        super::planner::VISUAL_MAX_MGRS_TILES,
                    ),
                    CatalogStreamKind::BandMath(_) => (
                        super::planner::ANALYTICAL_MAX_MPP,
                        super::planner::ANALYTICAL_MAX_MGRS_TILES,
                    ),
                };
                (false, req_mpp, visible_mgrs.len(), max_t)
            }
            CatalogCascadeDecision::RetainExisting {
                visible_mgrs,
                required_mpp,
                max_tiles,
                ..
            } => (false, *required_mpp, visible_mgrs.len(), *max_tiles),
        };
        let visible_open_scenes = self.visible_open_scenes();
        let loading_scenes = self.slots.in_flight_count();
        let failed_scenes = self.slots.failed_count();
        let (date_a, date_b) = self.target_dates();
        let has_qa = self.has_qa_support();
        let mut band_math =
            build_band_math_summary(&self.band_math_style, 0, 0, None, has_qa, None);
        band_math.qa_default_mask_bits = self
            .band_math_style
            .qa_schema()
            .default_masked_bits_for_recipe(self.lens.physical_recipe_id());
        band_math.qa_snow_user_overridden = self.qa_snow_user_overridden;
        let discovered_ticks = self.discovered_ticks();
        let winning_center_date = self.winning_center_date();
        let no_clear_imagery = self.has_no_clear_imagery();
        let allow_network = !is_offline && !auto_stream_paused;
        let (primary_hydrating_items, primary_loading_scenes) =
            self.primary_hydrating_and_loading_counts(allow_network);
        CatalogMosaicSummary {
            sensor_profile_id: self.sensor_profile_id.clone(),
            lens: self.lens.clone(),
            active_stream_kind: self.active_stream_kind.clone(),
            too_coarse,
            viewport_mpp: self.last_viewport_mpp,
            required_mpp,
            visible_mgrs_count,
            max_tiles,
            visible_open_scenes,
            loading_scenes,
            primary_loading_scenes,
            discovering_pages: self.discovering_p1_blocking_count(),
            background_discovering_pages: self.discovering_background_count(),
            hydrating_items: self.in_flight_hydrate_ids.len(),
            primary_hydrating_items,
            failed_scenes,
            max_cloud_cover: self.max_cloud_cover,
            compare: self.compare,
            has_clock_comparison: self.clock_snapshot.comparison().is_some(),
            epoch_a_date: date_a.map(UtcDate::format_iso),
            epoch_b_date: date_b.format_iso(),
            temporal_mode: self.clock_snapshot.mode(),
            discovered_ticks,
            winning_center_date,
            no_clear_imagery,
            band_math,
            diff_colormap: self.diff_style.colormap,
            diff_invert_colormap: self.diff_style.invert_colormap,
            diff_stretch_min: self.diff_style.stretch_min,
            diff_stretch_max: self.diff_style.stretch_max,
            last_error: self.last_error.clone(),
            is_offline,
            auto_stream_paused,
        }
    }
}
