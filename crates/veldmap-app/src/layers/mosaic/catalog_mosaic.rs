//! Live catalog-backed Sentinel-2 L2A multi-MGRS streaming mosaic
//! ([`CatalogTemporalMosaic`]) built over [`AsyncSlotCache`] + [`SceneContent`],
//! consuming `veldmap_net::CatalogProvider` directly (zero `layers -> stac`
//! back-edges).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use veldmap_core::clock::{SceneClock, SceneTemporalMode, UtcDate, current_unix_secs};
use veldmap_core::domain::{SensorProfile, find_sensor_profile};
use veldmap_core::geo::{Camera, CullFrustum};
use veldmap_core::sync::CancelToken;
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
    DEFAULT_MOSAIC_MAX_CLOUD_COVER, MAX_CONCURRENT_VISUAL_OPENS, MOSAIC_SETTLE_DEBOUNCE,
    SceneProvenance, SettleDebouncer, months_for_temporal_query, normalize_mgrs_code,
    plan_catalog_cascade, resolve_stac_item_open_plan, select_scenes_for_mgrs_tile,
    visible_mgrs_tiles_for_camera,
};

/// Maximum concurrently open catalog scenes retained in [`AsyncSlotCache`].
pub(crate) const MAX_OPEN_CATALOG_SCENES: usize = 12;

/// Maximum cached Tier-1 `(mgrs_tile, month)` discovery pages retained in memory.
const MAX_DISCOVER_CACHE_ENTRIES: usize = 256;

/// Maximum cached Tier-2 hydrated [`StacItem`] records retained in memory so
/// lens switches (`True Color <-> NDVI <-> NBR`) reuse metadata without extra
/// STAC `POST /search` calls.
const MAX_HYDRATED_ITEM_CACHE: usize = 128;

/// Default single-tile VRAM weight for 10 m Sentinel-2 `512×512` `R32Float`
/// mipmapped tiles (~1.4 MiB) used for band-scaled logical pyramid appetite.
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
    pub(in crate::layers) discovering_pages: usize,
    pub(in crate::layers) hydrating_items: usize,
    pub(in crate::layers) failed_scenes: usize,
    pub(in crate::layers) active_stream_count: usize,
    pub(in crate::layers) has_qa: bool,
    pub(in crate::layers) source_pixel_size_m_bits: Option<(u64, u64)>,
    pub(in crate::layers) has_last_error: bool,
    pub(in crate::layers) discovered_ticks_digest: u64,
    pub(in crate::layers) winning_center_date: Option<UtcDate>,
}

/// Presentation-only summary DTO for a live [`CatalogTemporalMosaic`] layer.
#[derive(Clone, Debug)]
pub(crate) struct CatalogMosaicSummary {
    pub(crate) sensor_profile_id: Option<String>,
    pub(crate) lens: CatalogMosaicLens,
    pub(crate) active_stream_kind: Option<CatalogStreamKind>,
    pub(crate) too_coarse: bool,
    pub(crate) required_mpp: f64,
    pub(crate) visible_mgrs_count: usize,
    pub(crate) max_tiles: usize,
    pub(crate) visible_open_scenes: usize,
    pub(crate) loading_scenes: usize,
    pub(crate) discovering_pages: usize,
    pub(crate) hydrating_items: usize,
    pub(crate) failed_scenes: usize,
    pub(crate) max_cloud_cover: f32,
    pub(crate) compare: CatalogMosaicCompareMode,
    pub(crate) has_clock_comparison: bool,
    pub(crate) epoch_a_date: Option<String>,
    pub(crate) epoch_b_date: String,
    pub(crate) temporal_mode: SceneTemporalMode,
    /// Sorted unique acquisition dates discovered for the active MGRS viewport
    /// paired with the clearest (minimum finite) cloud cover percentage on
    /// each date.
    pub(crate) discovered_ticks: Vec<(UtcDate, Option<f32>)>,
    /// Acquisition date of the winning (clearest, highest-priority) scene in
    /// the closest-to-center visible MGRS tile, if any.
    pub(crate) winning_center_date: Option<UtcDate>,
    pub(crate) band_math: BandMathSummary,
    pub(crate) diff_colormap: ColormapId,
    pub(crate) diff_invert_colormap: bool,
    pub(crate) diff_stretch_min: f64,
    pub(crate) diff_stretch_max: f64,
    pub(crate) last_error: Option<String>,
}

/// Pending Tier-1 discovery job emitted by [`CatalogTemporalMosaic::take_pending_work`].
pub(in crate::layers) struct PendingCatalogDiscover {
    pub(in crate::layers) mgrs_tile: String,
    pub(in crate::layers) month: YearMonth,
    pub(in crate::layers) allow_network: bool,
    pub(in crate::layers) cancel: CancelToken,
}

/// Pending Tier-2 batched item hydration job emitted by
/// [`CatalogTemporalMosaic::take_pending_work`].
pub(in crate::layers) struct PendingCatalogHydrate {
    pub(in crate::layers) seq: u64,
    pub(in crate::layers) item_ids: Vec<String>,
    pub(in crate::layers) cancel: CancelToken,
}

/// Pending remote COG / BandSet scene open emitted by
/// [`CatalogTemporalMosaic::take_pending_work`].
pub(in crate::layers) struct PendingCatalogSceneOpen {
    pub(in crate::layers) slot_key: CatalogSceneSlotKey,
    pub(in crate::layers) open_seq: u64,
    pub(in crate::layers) provenance: SceneProvenance,
    pub(in crate::layers) spec: CatalogSceneOpenSpec,
    pub(in crate::layers) cancel: CancelToken,
}

/// Combined async work batch produced by [`CatalogTemporalMosaic::take_pending_work`].
#[derive(Default)]
pub(in crate::layers) struct CatalogMosaicPendingWork {
    pub(in crate::layers) discovers: Vec<PendingCatalogDiscover>,
    pub(in crate::layers) hydrates: Vec<PendingCatalogHydrate>,
    pub(in crate::layers) scene_opens: Vec<PendingCatalogSceneOpen>,
}

/// Target scene reference planned for one epoch of a [`CatalogTemporalMosaic`].
#[derive(Clone, Debug)]
pub(in crate::layers) struct PlannedCatalogScene {
    pub(in crate::layers) key: CatalogSceneSlotKey,
    pub(in crate::layers) provenance: SceneProvenance,
}

fn default_diff_style_for_lens(lens: &CatalogMosaicLens) -> TimelineDiffStyle {
    default_diff_style_for_recipe(Some(lens.physical_recipe_id()))
}

fn resolve_sensor_profile_or_default(sensor_profile_id: Option<&str>) -> Option<SensorProfile> {
    sensor_profile_id
        .and_then(find_sensor_profile)
        .or_else(|| find_sensor_profile("sentinel-2-l2a"))
}

/// Live multi-MGRS Sentinel-2 L2A mosaic backed by `CatalogProvider` +
/// [`AsyncSlotCache`] + [`SceneContent`].
pub(in crate::layers) struct CatalogTemporalMosaic {
    sensor_profile_id: Option<String>,
    lens: CatalogMosaicLens,
    band_math_style: BandMathStyle,
    diff_style: TimelineDiffStyle,
    max_cloud_cover: f32,
    compare: CatalogMosaicCompareMode,
    clock_snapshot: SceneClock,
    debouncer: SettleDebouncer,
    last_viewport_mpp: f64,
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
    in_flight_discover: HashMap<(String, YearMonth), CancelToken>,
    failed_discover_pages: HashSet<(String, YearMonth)>,
    offline_missed_discover_pages: HashSet<(String, YearMonth)>,
    hydrated_cache: HashMap<String, StacItem>,
    hydrated_order: VecDeque<String>,
    in_flight_hydrate: HashMap<u64, (Vec<String>, CancelToken)>,
    in_flight_hydrate_ids: HashSet<String>,
    failed_hydrate_ids: HashSet<String>,
    last_error: Option<String>,
    observed_tile_bytes: usize,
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
        let diff_style = req
            .diff_style
            .unwrap_or_else(|| default_diff_style_for_lens(&req.lens));
        let mut mosaic = Self {
            sensor_profile_id,
            lens: req.lens,
            band_math_style,
            diff_style,
            max_cloud_cover: req.max_cloud_cover.clamp(0.0, 100.0),
            compare: CatalogMosaicCompareMode::Single,
            clock_snapshot: clock,
            debouncer: SettleDebouncer::new(MOSAIC_SETTLE_DEBOUNCE),
            last_viewport_mpp: f64::INFINITY,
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
            slots: AsyncSlotCache::new(MAX_OPEN_CATALOG_SCENES, MAX_CONCURRENT_VISUAL_OPENS),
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
            last_error: None,
            observed_tile_bytes: DEFAULT_CATALOG_MOSAIC_TILE_BYTES,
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

    pub(in crate::layers) fn settle_remaining_delay(&self, now: Instant) -> Option<Duration> {
        if self.is_too_coarse() {
            return None;
        }
        self.debouncer.remaining_delay(now)
    }

    /// Consume an elapsed pan/zoom settle trigger so the scene scheduler marks
    /// dirty once when the 300 ms debounce window expires.
    pub(in crate::layers) fn take_elapsed_settle(&mut self, now: Instant) -> bool {
        if self.is_too_coarse() {
            self.debouncer.clear_pending_settle();
            return false;
        }
        self.debouncer.take_elapsed_settle(now)
    }

    fn refresh_cascade_for_last_viewport(&mut self) {
        let decision = plan_catalog_cascade(
            &self.lens,
            self.band_math_style.qa_mask_enabled(),
            self.last_viewport_mpp,
            self.visible_mgrs.clone(),
        );
        self.last_decision = decision.clone();
        match decision {
            CatalogCascadeDecision::TooCoarse { .. } => {
                self.active_stream_kind = None;
                self.planned_epoch_a.clear();
                self.planned_epoch_b.clear();
                self.debouncer.clear_pending_settle();
            }
            CatalogCascadeDecision::Stream { kind, .. } => {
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
                self.band_math_style =
                    BandMathStyle::from_recipe_id(lens.physical_recipe_id(), qa_schema, qa_enabled);
                self.lens = lens;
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
                let changed = self.band_math_style.apply_edit(bm_edit);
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
                let cleared_offline = !self.offline_missed_discover_pages.is_empty();
                self.failed_hydrate_ids.clear();
                self.failed_discover_pages.clear();
                self.offline_missed_discover_pages.clear();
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
        match &self.lens {
            CatalogMosaicLens::TrueColor => true,
            CatalogMosaicLens::Analytical(_) => !self.band_math_style.is_scalar(),
        }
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
        let visible_mgrs =
            visible_mgrs_tiles_for_camera(camera, frustum, viewport_mpp, width_px, height_px);
        let decision = plan_catalog_cascade(
            &self.lens,
            self.band_math_style.qa_mask_enabled(),
            viewport_mpp,
            visible_mgrs,
        );
        self.last_viewport_mpp = viewport_mpp;
        self.last_decision = decision.clone();

        let (clat, clon) = camera.center();
        let settled = match &decision {
            CatalogCascadeDecision::TooCoarse { .. } => {
                self.visible_mgrs.clear();
                self.active_stream_kind = None;
                self.planned_epoch_a.clear();
                self.planned_epoch_b.clear();
                self.debouncer.clear_pending_settle();
                false
            }
            CatalogCascadeDecision::Stream { kind, visible_mgrs } => {
                self.visible_mgrs = visible_mgrs.clone();
                self.active_stream_kind = Some(kind.clone());
                self.recompute_planned_scenes();
                self.debouncer.observe_and_check_settled(
                    clat,
                    clon,
                    viewport_mpp,
                    visible_mgrs,
                    now,
                )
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

    fn visible_open_scenes(&self) -> usize {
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

    fn needed_discover_keys(&self) -> Vec<(String, YearMonth)> {
        if self.visible_mgrs.is_empty() || self.active_stream_kind.is_none() {
            return Vec::new();
        }
        let mode = self.clock_snapshot.mode();
        let (date_a, date_b) = self.target_dates();
        let mut months = months_for_temporal_query(date_b, mode);
        if let Some(da) = date_a {
            for m in months_for_temporal_query(da, mode) {
                if !months.contains(&m) {
                    months.push(m);
                }
            }
        }
        let mut out = Vec::with_capacity(self.visible_mgrs.len() * months.len());
        for tile in &self.visible_mgrs {
            for &month in &months {
                out.push((tile.clone(), month));
            }
        }
        out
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
            return;
        };
        if self.visible_mgrs.is_empty() {
            return;
        }
        let mode = self.clock_snapshot.mode();
        let (date_a, date_b) = self.target_dates();

        let build_for_date = |target_date: UtcDate| -> Vec<PlannedCatalogScene> {
            let months = months_for_temporal_query(target_date, mode);
            let mut planned = Vec::new();
            let mut seen_ids = HashSet::new();
            // Iterate MGRS tiles farthest-to-nearest (reverse of `visible_mgrs`
            // which is closest-to-center first) so center tiles draw on top on
            // tiny UTM-zone overlap wedges, and within each tile draw fallback
            // cloud-fill passes first and the clearest pass last.
            for tile in self.visible_mgrs.iter().rev() {
                let ticks = self.ticks_for_mgrs_tile(tile, &months);
                let winners = select_scenes_for_mgrs_tile(
                    &ticks,
                    tile,
                    target_date,
                    mode,
                    self.max_cloud_cover,
                );
                for tick in winners {
                    if !seen_ids.insert(tick.id.clone()) {
                        continue;
                    }
                    let provenance = SceneProvenance::from_tick(&tick);
                    planned.push(PlannedCatalogScene {
                        key: CatalogSceneSlotKey {
                            item_id: tick.id,
                            stream_kind: stream_kind.clone(),
                        },
                        provenance,
                    });
                }
            }
            planned
        };

        let next_b = build_for_date(date_b);
        let next_a = date_a.map(build_for_date).unwrap_or_default();
        self.planned_epoch_b = next_b;
        self.planned_epoch_a = next_a;
    }

    /// Cancel stale in-flight discovery/hydration/scene-open work and emit the
    /// next bounded batch of async work (honoring pan/zoom settle debounce and
    /// `<= 2` concurrent `BandSet` / `<= 4` `Visual` scene open caps, ordered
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
        let needed_pages = self.needed_discover_keys();
        let needed_page_set: HashSet<(String, YearMonth)> = needed_pages.iter().cloned().collect();
        self.in_flight_discover.retain(|key, tok| {
            if needed_page_set.contains(key) {
                true
            } else {
                tok.cancel();
                false
            }
        });
        self.failed_discover_pages
            .retain(|key| needed_page_set.contains(key));
        self.offline_missed_discover_pages
            .retain(|key| needed_page_set.contains(key));

        // 2. Cancel stale slot opens no longer planned.
        let active_keys = self.active_planned_key_set();
        self.slots.cancel_loading_except(&active_keys);
        self.slots.clear_failed_except(&active_keys);

        let Some(stream_kind) = self.active_stream_kind.clone() else {
            self.cancel_all_hydrates();
            return work;
        };
        if !settled {
            return work;
        }

        // 3. Emit missing or (when online) expired Tier-1 `(mgrs_tile, month)`
        //    discoveries (serving warm `catalog.sqlite3` pages even while
        //    offline, and preserving stale ticks via stale-while-revalidate).
        for (tile, month) in needed_pages {
            let key = (tile.clone(), month);
            if !self.discover_cache.needs_fetch(&key, now, allow_network)
                || self.in_flight_discover.contains_key(&key)
                || self.failed_discover_pages.contains(&key)
                || self.offline_missed_discover_pages.contains(&key)
            {
                continue;
            }
            let cancel = parent_cancel.child_token();
            self.in_flight_discover.insert(key, cancel.clone());
            work.discovers.push(PendingCatalogDiscover {
                mgrs_tile: tile,
                month,
                allow_network,
                cancel,
            });
        }

        // While runtime Offline Mode / Pause is active, stop before mutating
        // `in_flight_hydrate*` or transitioning slots into `SlotState::Loading`.
        if !allow_network {
            return work;
        }

        // 4. Prioritize scenes closest-to-center first (reverse of painter's
        //    order: topmost/clearest scenes in center tiles open first!).
        let prioritized: Vec<PlannedCatalogScene> = self
            .planned_epoch_b
            .iter()
            .rev()
            .chain(self.planned_epoch_a.iter().rev())
            .cloned()
            .collect();

        // 5. Batch missing Tier-2 hydrations into a single `hydrate_items` call.
        let mut to_hydrate = Vec::new();
        let mut seen_hyd = HashSet::new();
        for planned in &prioritized {
            let id = &planned.key.item_id;
            if self.hydrated_cache.contains_key(id)
                || self.in_flight_hydrate_ids.contains(id)
                || self.failed_hydrate_ids.contains(id)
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
                seq,
                item_ids: to_hydrate,
                cancel,
            });
        }

        // 6. Emit remote COG / BandSet scene opens up to `max_concurrent_opens`
        //    (`<= 2` for BandSet = `<= 8` COGs, `<= 4` for Visual 1-COG).
        let profile = self.sensor_profile();
        let max_in_flight = stream_kind.max_concurrent_opens();
        for planned in prioritized {
            if self.slots.in_flight_count() >= max_in_flight {
                break;
            }
            if !self.slots.is_unloaded(&planned.key) {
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
                cancel,
            });
        }

        work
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

    pub(in crate::layers) fn on_discover_complete(
        &mut self,
        mgrs_tile: String,
        month: YearMonth,
        result: Result<Arc<CatalogTickPage>, String>,
    ) -> bool {
        self.on_discover_complete_at(
            mgrs_tile,
            month,
            result,
            Instant::now(),
            current_unix_secs(),
        )
    }

    pub(super) fn on_discover_complete_at(
        &mut self,
        mgrs_tile: String,
        month: YearMonth,
        result: Result<Arc<CatalogTickPage>, String>,
        now: Instant,
        now_unix_secs: i64,
    ) -> bool {
        let key = (normalize_mgrs_code(&mgrs_tile), month);
        self.in_flight_discover.remove(&key);
        match result {
            Ok(page) => {
                self.failed_discover_pages.remove(&key);
                self.offline_missed_discover_pages.remove(&key);
                self.last_error = None;
                self.discover_cache.insert(key, page, now, now_unix_secs);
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

    pub(in crate::layers) fn on_hydrate_complete(
        &mut self,
        seq: u64,
        requested_ids: &[String],
        result: Result<Vec<StacItem>, String>,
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
                        self.failed_hydrate_ids.insert(req_id.clone());
                    }
                }
                for item in items {
                    let id = item.id.clone();
                    self.failed_hydrate_ids.remove(&id);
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
            CatalogStreamKind::Visual => super::planner::VISUAL_MAX_MPP - 10.0,
            CatalogStreamKind::BandMath(_) => super::planner::ANALYTICAL_MAX_MPP - 10.0,
        };
        self.visible_mgrs = visible_mgrs.clone();
        self.active_stream_kind = Some(stream_kind.clone());
        self.last_decision = CatalogCascadeDecision::Stream {
            kind: stream_kind,
            visible_mgrs,
        };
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
        self.last_decision = CatalogCascadeDecision::Stream {
            kind: key.stream_kind.clone(),
            visible_mgrs: self.visible_mgrs.clone(),
        };
        let planned = PlannedCatalogScene {
            key: key.clone(),
            provenance: provenance.clone(),
        };
        if epoch_a {
            self.planned_epoch_a.push(planned);
        } else {
            self.planned_epoch_b.push(planned);
        }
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
        let mut matched = false;
        for slot in self.slots.ready_values_mut() {
            matched |= slot.content.observe_stream_tile_bytes(stream, bytes);
        }
        if matched && bytes > self.observed_tile_bytes {
            self.observed_tile_bytes = bytes;
        }
    }

    pub(in crate::layers) fn observed_tile_bytes(&self) -> usize {
        self.observed_tile_bytes.max(1)
    }

    /// Band-scaled single logical pyramid VRAM appetite weight so multi-MGRS
    /// mosaics scale fairly with active band count without starving the
    /// planetary basemap.
    pub(in crate::layers) fn logical_appetite_weight_bytes(&self) -> u64 {
        if self.is_too_coarse() {
            return 0;
        }
        let bands = self.active_stream_kind.as_ref().map_or(1, |k| {
            k.logical_band_weight(self.band_math_style.qa_mask_enabled())
        });
        ((self.observed_tile_bytes as u64).saturating_mul(bands.max(1) as u64)).max(1024)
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
        self.planned_epoch_a.clear();
        self.planned_epoch_b.clear();
        self.deactivated_streams.clear();
        self.was_visible.clear();
        for (_, slot) in self.slots.ready_iter_mut() {
            slot.content.clear_wanted();
        }
    }

    pub(in crate::layers) fn cancel_all_loading(&mut self) {
        for (_, tok) in self.in_flight_discover.drain() {
            tok.cancel();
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
                    ScratchDemand::temporal_diff(
                        self.band_math_style.required_bands(),
                        any_qa(&ready_a) || any_qa(&ready_b),
                        ready_b.len() > 1,
                    )
                }
                _ => single_demand(&ready_b),
            },
            CatalogMosaicCompareMode::CrossFade { .. } => match kind {
                CatalogStreamKind::Visual => ScratchDemand::DUAL_RGBA,
                CatalogStreamKind::BandMath(_) if !self.band_math_style.is_scalar() => {
                    ScratchDemand::band_math_rgb_cross_fade(any_qa(&ready_a) || any_qa(&ready_b))
                }
                _ => single_demand(&ready_b),
            },
        }
    }

    fn cancel_all_hydrates(&mut self) {
        for (_, (_, tok)) in self.in_flight_hydrate.drain() {
            tok.cancel();
        }
        self.in_flight_hydrate_ids.clear();
    }

    /// Aggregate sorted unique `(UtcDate, Option<f32> cloud_cover)` acquisition
    /// ticks discovered for the visible MGRS tiles (falling back to all cached
    /// discovery pages when no tiles are currently visible, and merging planned
    /// scene dates as fallback). On dates with multiple acquisitions, retains
    /// the clearest (minimum finite) cloud cover percentage.
    pub(in crate::layers) fn discovered_ticks(&self) -> Vec<(UtcDate, Option<f32>)> {
        fn record(by_date: &mut BTreeMap<UtcDate, Option<f32>>, date: UtcDate, cloud: Option<f32>) {
            let finite_cloud = cloud.filter(|c| c.is_finite()).map(|c| c.clamp(0.0, 100.0));
            by_date
                .entry(date)
                .and_modify(|existing| match (*existing, finite_cloud) {
                    (Some(cur), Some(next)) if next < cur => *existing = Some(next),
                    (None, Some(next)) => *existing = Some(next),
                    _ => {}
                })
                .or_insert(finite_cloud);
        }

        let mut by_date: BTreeMap<UtcDate, Option<f32>> = BTreeMap::new();
        let filter_by_visible = !self.visible_mgrs.is_empty();
        let mut matched_visible = false;
        for ((tile, _month), page) in self.discover_cache.iter() {
            if filter_by_visible && !self.visible_mgrs.iter().any(|t| t == tile) {
                continue;
            }
            matched_visible = true;
            for item in &page.items {
                if let Some(date) = item.datetime.as_deref().and_then(UtcDate::parse_iso) {
                    record(&mut by_date, date, item.cloud_cover);
                }
            }
        }
        // If visible MGRS tiles have no cached pages yet (e.g., mid-pan),
        // fall back to planned scene provenance so ticks stay informative.
        if !matched_visible || by_date.is_empty() {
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
                    record(&mut by_date, d, planned.provenance.cloud_cover);
                }
            }
        }
        by_date.into_iter().collect()
    }

    /// Acquisition date of the winning (clearest, highest-priority) scene in
    /// the closest-to-center visible MGRS tile (`planned_epoch_b` is stored
    /// back-to-front painter's order, so the final element is the winning
    /// center-tile scene).
    pub(in crate::layers) fn winning_center_date(&self) -> Option<UtcDate> {
        let parse_prov = |p: &PlannedCatalogScene| {
            p.provenance
                .acquisition_utc
                .as_deref()
                .and_then(UtcDate::parse_iso)
                .or_else(|| UtcDate::parse_iso(&p.provenance.date_label))
        };
        if let Some(center_tile) = self.visible_mgrs.first()
            && let Some(date) = self
                .planned_epoch_b
                .iter()
                .rev()
                .find(|p| p.provenance.mgrs_tile.as_deref() == Some(center_tile.as_str()))
                .and_then(parse_prov)
        {
            return Some(date);
        }
        self.planned_epoch_b.iter().rev().find_map(parse_prov)
    }

    /// Combined `(min_date, max_date)` UTC span across discovered acquisition
    /// ticks for this live mosaic, if any.
    pub(in crate::layers) fn date_bounds(&self) -> Option<(UtcDate, UtcDate)> {
        let ticks = self.discovered_ticks();
        let first = ticks.first()?.0;
        let last = ticks.last()?.0;
        Some((first, last))
    }

    pub(in crate::layers) fn frame_snapshot(&self) -> CatalogMosaicFrameSnapshot {
        let (too_coarse, visible_mgrs_count) = match &self.last_decision {
            CatalogCascadeDecision::TooCoarse {
                visible_mgrs_count, ..
            } => (true, *visible_mgrs_count),
            CatalogCascadeDecision::Stream { visible_mgrs, .. } => (false, visible_mgrs.len()),
        };
        let has_qa = self
            .ready_epoch_b_iter()
            .any(|(_, s)| matches!(&s.content, SceneContent::BandSet { qa: Some(_), .. }));
        let discovered_ticks = self.discovered_ticks();
        let mut discovered_ticks_digest: u64 = 0xcbf2_9ce4_8422_2325;
        let mix_bytes = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        mix_bytes(
            &mut discovered_ticks_digest,
            &(discovered_ticks.len() as u64).to_le_bytes(),
        );
        for &(date, cloud) in &discovered_ticks {
            mix_bytes(
                &mut discovered_ticks_digest,
                &date.days_since_epoch().to_le_bytes(),
            );
            let cloud_tag: u64 = match cloud {
                Some(c) => (1u64 << 32) | u64::from(if c == 0.0 { 0.0_f32 } else { c }.to_bits()),
                None => 0,
            };
            mix_bytes(&mut discovered_ticks_digest, &cloud_tag.to_le_bytes());
        }
        CatalogMosaicFrameSnapshot {
            too_coarse,
            active_stream_kind: self.active_stream_kind.clone(),
            visible_mgrs_count,
            visible_open_scenes: self.visible_open_scenes(),
            loading_scenes: self.slots.in_flight_count(),
            discovering_pages: self.in_flight_discover.len(),
            hydrating_items: self.in_flight_hydrate_ids.len(),
            failed_scenes: self.slots.failed_count(),
            active_stream_count: self.active_stream_count(),
            has_qa,
            source_pixel_size_m_bits: self
                .source_pixel_size_m()
                .map(|(x, y)| (x.to_bits(), y.to_bits())),
            has_last_error: self.last_error.is_some(),
            discovered_ticks_digest,
            winning_center_date: self.winning_center_date(),
        }
    }

    pub(in crate::layers) fn to_summary(&self) -> CatalogMosaicSummary {
        let (too_coarse, required_mpp, visible_mgrs_count, max_tiles) = match &self.last_decision {
            CatalogCascadeDecision::TooCoarse {
                visible_mgrs_count,
                required_mpp,
                max_tiles,
                ..
            } => (true, *required_mpp, *visible_mgrs_count, *max_tiles),
            CatalogCascadeDecision::Stream { kind, visible_mgrs } => {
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
        };
        let visible_open_scenes = self.visible_open_scenes();
        let loading_scenes = self.slots.in_flight_count();
        let failed_scenes = self.slots.failed_count();
        let (date_a, date_b) = self.target_dates();
        let has_qa = self
            .ready_epoch_b_iter()
            .any(|(_, s)| matches!(&s.content, SceneContent::BandSet { qa: Some(_), .. }));
        let band_math = build_band_math_summary(&self.band_math_style, 0, 0, None, has_qa, None);
        let discovered_ticks = self.discovered_ticks();
        let winning_center_date = self.winning_center_date();
        CatalogMosaicSummary {
            sensor_profile_id: self.sensor_profile_id.clone(),
            lens: self.lens.clone(),
            active_stream_kind: self.active_stream_kind.clone(),
            too_coarse,
            required_mpp,
            visible_mgrs_count,
            max_tiles,
            visible_open_scenes,
            loading_scenes,
            discovering_pages: self.in_flight_discover.len(),
            hydrating_items: self.in_flight_hydrate_ids.len(),
            failed_scenes,
            max_cloud_cover: self.max_cloud_cover,
            compare: self.compare,
            has_clock_comparison: self.clock_snapshot.comparison().is_some(),
            epoch_a_date: date_a.map(UtcDate::format_iso),
            epoch_b_date: date_b.format_iso(),
            temporal_mode: self.clock_snapshot.mode(),
            discovered_ticks,
            winning_center_date,
            band_math,
            diff_colormap: self.diff_style.colormap,
            diff_invert_colormap: self.diff_style.invert_colormap,
            diff_stretch_min: self.diff_style.stretch_min,
            diff_stretch_max: self.diff_style.stretch_max,
            last_error: self.last_error.clone(),
        }
    }
}
