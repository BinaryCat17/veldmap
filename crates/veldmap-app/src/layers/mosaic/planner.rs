//! Pure deterministic multi-scale cascade planner, visible MGRS tile
//! enumeration, `SinglePass` vs. `CloudFreeComposite` scene selector, pan/zoom
//! settle debouncer, and Sentinel-2 STAC asset mapper for
//! [`super::CatalogTemporalMosaic`].

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use veldmap_core::clock::{SceneTemporalMode, UtcDate};
use veldmap_core::domain::{ProductRecipe, SensorProfile, find_product_recipe};
use veldmap_core::geo::{
    Ball, Camera, CullFrustum, WGS84, mgrs_tile_geo_bounds, wgs84_to_mgrs_tile,
};
use veldmap_core::glam::DVec3;
use veldmap_net::{CatalogTickItem, StacAsset, StacItem, YearMonth};
use veldmap_raster::ExternalBandMeta;

use super::super::asset::StacCogAuthMode;
use super::super::{BandKey, BandMathAssetOpenSpec, RemoteCogSourceSpec};

/// Maximum viewport ground resolution (`m/px`) for entering the regional
/// overview (`1-COG Visual / TCI.tif`, depth-1 clearest pass) tier before
/// deferring to the planetary basemap.
pub(crate) const VISUAL_MAX_MPP: f64 = 300.0;

/// Hysteresis exit ground resolution (`m/px`) for leaving the regional
/// overview / visual tier (prevents zoom-boundary jitter).
pub(crate) const VISUAL_EXIT_MPP: f64 = 330.0;

/// Maximum simultaneously visible MGRS 100 km tiles for entering the regional
/// overview (`Visual` `TCI.tif`, single clearest depth-1 pass) tier.
pub(crate) const VISUAL_MAX_MGRS_TILES: usize = 16;

/// Hysteresis exit MGRS tile count for leaving the regional overview tier.
pub(crate) const VISUAL_EXIT_MGRS_TILES: usize = 20;

/// Maximum viewport ground resolution (`m/px`) for entering physical
/// multi-band Sentinel-2 L2A + `SCL` analytical lenses.
pub(crate) const ANALYTICAL_MAX_MPP: f64 = 150.0;

/// Hysteresis exit ground resolution (`m/px`) for leaving physical
/// multi-band Sentinel-2 L2A + `SCL` analytical streaming.
pub(crate) const ANALYTICAL_EXIT_MPP: f64 = 175.0;

/// Maximum simultaneously visible MGRS 100 km tiles for entering physical
/// multi-band Sentinel-2 L2A + `SCL` analytical lenses.
pub(crate) const ANALYTICAL_MAX_MGRS_TILES: usize = 9;

/// Hysteresis exit MGRS tile count for leaving physical multi-band analytical
/// streaming.
pub(crate) const ANALYTICAL_EXIT_MGRS_TILES: usize = 12;

/// Maximum viewport ground resolution (`m/px`) for keeping center-tile
/// Timeline discovery ticks alive when zoomed out past pixel streaming.
pub(crate) const TIMELINE_DISCOVERY_MAX_MPP: f64 = 1_000.0;

/// Pan/zoom settle debounce window before firing new Tier-1 STAC discovery,
/// Tier-2 hydration, or remote COG scene opens.
pub(crate) const MOSAIC_SETTLE_DEBOUNCE: Duration = Duration::from_millis(300);

/// Maximum concurrent multi-band (`BandSet`) scene opens (`<= 6` scenes).
pub(crate) const MAX_CONCURRENT_BANDSET_OPENS: usize = 6;

/// Maximum concurrent single-COG (`visual` `TCI.tif`) scene opens.
pub(crate) const MAX_CONCURRENT_VISUAL_OPENS: usize = 8;

/// Maximum scene cloud cover percentage (`0..=100`) eligible for the depth-1
/// clear-scene short-circuit in [`SceneTemporalMode::CloudFreeComposite`].
pub(crate) const CLEAR_SCENE_SHORT_CIRCUIT_MAX_CLOUD_PCT: f32 = 3.0;

/// Maximum `s2:nodata_pixel_percentage` (`0..=100`) eligible for the depth-1
/// clear-scene short-circuit in [`SceneTemporalMode::CloudFreeComposite`].
pub(crate) const CLEAR_SCENE_SHORT_CIRCUIT_MAX_NODATA_PCT: f32 = 5.0;

/// Maximum stacked fallback acquisitions per MGRS tile in
/// [`SceneTemporalMode::CloudFreeComposite`] mode (ordered back-to-front so
/// `SCL`-masked cloud holes fall through to clearer earlier acquisitions).
pub(crate) const MAX_COMPOSITE_STACK_PER_TILE: usize = 3;

/// Maximum `s2:nodata_pixel_percentage` (`0..=100`) considered a full-coverage
/// MGRS pass (scenes above this threshold are treated as partial swath slivers).
pub(crate) const SWATH_SLIVER_NODATA_PCT: f32 = 25.0;

/// Adaptive composite stack depth keeping `visible_mgrs * stack <= MAX_OPEN_CATALOG_SCENES`
/// (24) so narrow 1–4 tile viewports can stack up to 4 cloud-free fallback
/// passes while wide 7–9 tile viewports never thrash the scene LRU cache.
pub(crate) const fn composite_stack_cap_for_visible_tiles(visible_tile_count: usize) -> usize {
    if visible_tile_count <= 4 {
        4
    } else if visible_tile_count <= 6 {
        3
    } else {
        2
    }
}

/// Compute the strictly trailing inclusive lookback offset (days before
/// `target_date`) for [`SceneTemporalMode::CloudFreeComposite`]:
/// `[target_date - lookback ..= target_date]` (e.g. `14d` → `13` days back,
/// `1d` → `0` days back; NEVER selects acquisitions strictly after `target_date`).
pub(crate) const fn composite_trailing_lookback_days(window_days: u16) -> i64 {
    let span = if window_days < 1 { 1 } else { window_days } as i64;
    span - 1
}

/// Minimum viewport-local bbox overlap fraction (`0..=1`) required for a scene
/// to qualify as a full viewport-covering base pass when spatial bboxes are
/// available.
const FULL_VIEWPORT_COVERAGE_MIN: f32 = 0.85;

/// Maximum automatic trailing fallback lookback (days before `target_date`)
/// for swath-edge / cloudy tiles in [`SceneTemporalMode::CloudFreeComposite`]
/// mode (strictly backward in time; NEVER looks past `target_date`).
const MAX_COMPOSITE_FALLBACK_LOOKBACK_DAYS: i64 = 30;

/// Compute the expanded strictly-trailing fallback lookback (days before
/// `target_date`) inspected when the primary composite window lacks a full
/// clear base pass.
pub(crate) const fn composite_fallback_lookback_days(window_days: u16) -> i64 {
    let primary = composite_trailing_lookback_days(window_days);
    if primary > MAX_COMPOSITE_FALLBACK_LOOKBACK_DAYS {
        primary
    } else {
        MAX_COMPOSITE_FALLBACK_LOOKBACK_DAYS
    }
}

/// Default maximum scene cloud cover percentage (`0..=100`) accepted by
/// [`CatalogTemporalMosaic`](super::CatalogTemporalMosaic).
pub(crate) const DEFAULT_MOSAIC_MAX_CLOUD_COVER: f32 = 80.0;

/// Per-pixel scene provenance carried by open mosaic slots, `EvalLayerTarget`,
/// and `CursorReadout` / Click-to-Inspect.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SceneProvenance {
    pub(crate) scene_id: String,
    pub(crate) acquisition_utc: Option<String>,
    pub(crate) date_label: String,
    pub(crate) mgrs_tile: Option<String>,
    pub(crate) cloud_cover: Option<f32>,
}

impl SceneProvenance {
    pub(crate) fn from_tick(tick: &CatalogTickItem) -> Self {
        let date_label = tick
            .datetime
            .as_deref()
            .and_then(UtcDate::parse_iso)
            .map_or_else(|| tick.id.clone(), UtcDate::format_iso);
        Self {
            scene_id: tick.id.clone(),
            acquisition_utc: tick.datetime.clone(),
            date_label,
            mgrs_tile: tick
                .mgrs_tile
                .as_deref()
                .map(normalize_mgrs_code)
                .filter(|s| !s.is_empty()),
            cloud_cover: tick.cloud_cover,
        }
    }
}

/// Active rendering lens on a catalog-backed live mosaic.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "recipe_id", rename_all = "snake_case")]
pub(crate) enum CatalogMosaicLens {
    /// Commercial-safe true-color view: streams fast 1-COG `visual` (`TCI.tif`)
    /// at `<= 200 m/px` & `<= 9` MGRS tiles (or physical 3-band B04/B03/B02 +
    /// QA mask when cloud masking is enabled and zoomed to `<= 150 m/px` &
    /// `<= 6` tiles).
    #[default]
    TrueColor,
    /// Analytical physical-reflectance lens referencing a [`ProductRecipe`] ID
    /// (e.g. `"ndvi"`, `"ndre"`, `"ndmi"`, `"evi"`, `"savi"`, `"nbr"`, `"ndsi"`,
    /// `"false_color_nir"`, `"swir"`, `"true_color"`). Skips `visual` completely
    /// to avoid double downloads and activates strictly at `<= 150 m/px` & `<= 6`
    /// MGRS tiles.
    Analytical(String),
}

impl CatalogMosaicLens {
    pub(crate) fn analytical(recipe_id: impl Into<String>) -> Self {
        Self::Analytical(recipe_id.into())
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Self::TrueColor => "True Color".to_owned(),
            Self::Analytical(id) => find_product_recipe(id)
                .map(|r| r.short_label)
                .unwrap_or_else(|| id.clone()),
        }
    }

    /// Plain-English full label for open dropdown menus (e.g. `"NDVI (Vegetation)"`).
    pub(crate) fn menu_label(&self) -> String {
        match self {
            Self::TrueColor => "True Color".to_owned(),
            Self::Analytical(id) => find_product_recipe(id)
                .map(|r| r.label)
                .unwrap_or_else(|| id.clone()),
        }
    }

    pub(crate) const fn is_analytical(&self) -> bool {
        matches!(self, Self::Analytical(_))
    }

    /// Return the underlying [`ProductRecipe`] ID when streaming physical bands.
    pub(crate) fn physical_recipe_id(&self) -> &str {
        match self {
            Self::TrueColor => "true_color",
            Self::Analytical(id) => id.as_str(),
        }
    }
}

/// Concrete asset-stream kind opened for one catalog scene slot.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum CatalogStreamKind {
    /// Fast 1-COG 8-bit `visual` (`TCI.tif`).
    Visual,
    /// Physical multi-band `BandSet` + optional QA mask for a [`ProductRecipe`] ID.
    BandMath(String),
}

impl CatalogStreamKind {
    pub(crate) const fn max_concurrent_opens(&self) -> usize {
        match self {
            Self::Visual => MAX_CONCURRENT_VISUAL_OPENS,
            Self::BandMath(_) => MAX_CONCURRENT_BANDSET_OPENS,
        }
    }

    pub(crate) fn logical_band_weight(&self, qa_enabled: bool) -> usize {
        match self {
            Self::Visual => 1,
            Self::BandMath(recipe_id) => {
                let n = find_product_recipe(recipe_id)
                    .map_or(2, |r| r.required_roles.len().clamp(1, 4));
                n + usize::from(qa_enabled)
            }
        }
    }
}

/// Result of evaluating the commercial-safe dual GSD + MGRS-count cascade with
/// zoom hysteresis and regional overview fallback for a frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CatalogCascadeDecision {
    /// Camera is too coarse (orbital/continental zoom): zero pixel streaming;
    /// let the planetary basemap (`BundledBlueMarble` → `NASA GIBS`) cover the
    /// globe.
    TooCoarse {
        viewport_mpp: f64,
        visible_mgrs_count: usize,
        required_mpp: f64,
        max_tiles: usize,
    },
    /// Stream active scenes for `visible_mgrs` (sorted closest-to-center first).
    Stream {
        kind: CatalogStreamKind,
        visible_mgrs: Vec<String>,
        /// `true` when operating in the `150..=300 m/px` regional overview
        /// tier (single clearest depth-1 pass per tile).
        regional_overview: bool,
    },
    /// Soft zoom-out retention for analytical indices (`175..=300/330 m/px`):
    /// stop opening/hydrating NEW scenes while continuing to render coarse
    /// overviews of already-open ready scenes instead of wiping them abruptly.
    RetainExisting {
        kind: CatalogStreamKind,
        visible_mgrs: Vec<String>,
        viewport_mpp: f64,
        required_mpp: f64,
        max_tiles: usize,
    },
}

/// Pure dual GSD + visible-MGRS-count cascade planner (cold-start entry without
/// prior hysteresis state).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "convenience wrapper used in tests")
)]
pub(crate) fn plan_catalog_cascade(
    lens: &CatalogMosaicLens,
    qa_mask_enabled: bool,
    viewport_mpp: f64,
    visible_mgrs: Vec<String>,
) -> CatalogCascadeDecision {
    plan_catalog_cascade_with_hysteresis(
        lens,
        qa_mask_enabled,
        viewport_mpp,
        visible_mgrs,
        None,
        false,
    )
}

/// Pure dual GSD + visible-MGRS-count cascade planner with zoom hysteresis,
/// regional `Visual` overview tier (`150..=300 m/px`, exit `> 330 m/px`), and
/// smooth coarse-overview retention for already-open analytical scenes.
pub(crate) fn plan_catalog_cascade_with_hysteresis(
    lens: &CatalogMosaicLens,
    qa_mask_enabled: bool,
    viewport_mpp: f64,
    visible_mgrs: Vec<String>,
    previous: Option<&CatalogCascadeDecision>,
    has_ready_analytical: bool,
) -> CatalogCascadeDecision {
    if !viewport_mpp.is_finite() || viewport_mpp <= 0.0 || visible_mgrs.is_empty() {
        let (required_mpp, max_tiles) = match lens {
            CatalogMosaicLens::TrueColor => (VISUAL_MAX_MPP, VISUAL_MAX_MGRS_TILES),
            CatalogMosaicLens::Analytical(_) => (ANALYTICAL_MAX_MPP, ANALYTICAL_MAX_MGRS_TILES),
        };
        return CatalogCascadeDecision::TooCoarse {
            viewport_mpp,
            visible_mgrs_count: visible_mgrs.len(),
            required_mpp,
            max_tiles,
        };
    }

    let was_analytical = matches!(
        previous,
        Some(CatalogCascadeDecision::Stream {
            kind: CatalogStreamKind::BandMath(_),
            ..
        })
    );
    let was_streaming_or_overview = matches!(
        previous,
        Some(CatalogCascadeDecision::Stream { .. } | CatalogCascadeDecision::RetainExisting { .. })
    );
    let ana_mpp = if was_analytical {
        ANALYTICAL_EXIT_MPP
    } else {
        ANALYTICAL_MAX_MPP
    };
    let ana_tiles = if was_analytical {
        ANALYTICAL_EXIT_MGRS_TILES
    } else {
        ANALYTICAL_MAX_MGRS_TILES
    };
    let ov_mpp = if was_streaming_or_overview {
        VISUAL_EXIT_MPP
    } else {
        VISUAL_MAX_MPP
    };
    let ov_tiles = if was_streaming_or_overview {
        VISUAL_EXIT_MGRS_TILES
    } else {
        VISUAL_MAX_MGRS_TILES
    };

    let count = visible_mgrs.len();
    match lens {
        CatalogMosaicLens::Analytical(recipe_id) => {
            if viewport_mpp <= ana_mpp && count <= ana_tiles {
                CatalogCascadeDecision::Stream {
                    kind: CatalogStreamKind::BandMath(recipe_id.clone()),
                    visible_mgrs,
                    regional_overview: false,
                }
            } else if has_ready_analytical && viewport_mpp <= ov_mpp && count <= ov_tiles {
                CatalogCascadeDecision::RetainExisting {
                    kind: CatalogStreamKind::BandMath(recipe_id.clone()),
                    visible_mgrs,
                    viewport_mpp,
                    required_mpp: ANALYTICAL_MAX_MPP,
                    max_tiles: ANALYTICAL_MAX_MGRS_TILES,
                }
            } else {
                CatalogCascadeDecision::TooCoarse {
                    viewport_mpp,
                    visible_mgrs_count: count,
                    required_mpp: ANALYTICAL_MAX_MPP,
                    max_tiles: ANALYTICAL_MAX_MGRS_TILES,
                }
            }
        }
        CatalogMosaicLens::TrueColor => {
            if qa_mask_enabled && viewport_mpp <= ana_mpp && count <= ana_tiles {
                CatalogCascadeDecision::Stream {
                    kind: CatalogStreamKind::BandMath("true_color".to_owned()),
                    visible_mgrs,
                    regional_overview: false,
                }
            } else if viewport_mpp <= ov_mpp && count <= ov_tiles {
                let regional_overview = qa_mask_enabled
                    || viewport_mpp > ANALYTICAL_MAX_MPP
                    || count > ANALYTICAL_MAX_MGRS_TILES;
                CatalogCascadeDecision::Stream {
                    kind: CatalogStreamKind::Visual,
                    visible_mgrs,
                    regional_overview,
                }
            } else {
                CatalogCascadeDecision::TooCoarse {
                    viewport_mpp,
                    visible_mgrs_count: count,
                    required_mpp: VISUAL_MAX_MPP,
                    max_tiles: VISUAL_MAX_MGRS_TILES,
                }
            }
        }
    }
}

/// Normalize a raw MGRS tile code (stripping optional `"MGRS-"` or `"T"`
/// prefix and uppercasing, e.g. `"MGRS-32tls"` → `"32TLS"`).
pub(crate) fn normalize_mgrs_code(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_uppercase();
    let no_mgrs = trimmed.strip_prefix("MGRS-").unwrap_or(&trimmed);
    let no_t =
        if no_mgrs.starts_with('T') && no_mgrs.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
            &no_mgrs[1..]
        } else {
            no_mgrs
        };
    no_t.chars().filter(|c| !c.is_ascii_whitespace()).collect()
}

fn mgrs_bounding_ball(bbox: [f64; 4]) -> (Ball, DVec3) {
    let [w, s, e, n] = bbox;
    let mlat = 0.5 * (s + n);
    let mlon = 0.5 * (w + e);
    let samples = [
        (s, w),
        (s, mlon),
        (s, e),
        (mlat, w),
        (mlat, mlon),
        (mlat, e),
        (n, w),
        (n, mlon),
        (n, e),
    ];
    let mut low = DVec3::splat(f64::MAX);
    let mut high = DVec3::splat(f64::MIN);
    let mut pts = [DVec3::ZERO; 9];
    for (i, &(lat, lon)) in samples.iter().enumerate() {
        let (p, _) = WGS84.surface_ecef_and_normal(lat, lon);
        pts[i] = p;
        low = low.min(p);
        high = high.max(p);
    }
    let centre = (low + high) * 0.5;
    let radius = pts.iter().map(|&p| centre.distance(p)).fold(0.0, f64::max) + 2_000.0;
    (Ball { centre, radius }, pts[4])
}

/// Enumerate visible 100 km MGRS tiles intersecting `camera`'s frustum, pinning
/// the tile containing `camera.center()` at index `0` and sorting all remaining
/// visible tiles closest-to-camera-center first.
///
/// Returns an empty vector at coarse zoom (`viewport_mpp > VISUAL_EXIT_MPP * 1.1`)
/// or over UPS polar regions (`lat < -80°` or `lat > 84°`).
pub(crate) fn visible_mgrs_tiles_for_camera(
    camera: &Camera,
    frustum: &CullFrustum,
    viewport_mpp: f64,
    width_px: u32,
    height_px: u32,
) -> Vec<String> {
    if !viewport_mpp.is_finite()
        || viewport_mpp <= 0.0
        || viewport_mpp > VISUAL_EXIT_MPP * 1.1
        || width_px == 0
        || height_px == 0
    {
        return Vec::new();
    }

    let aspect = f64::from(width_px) / f64::from(height_px);
    let mut candidates: HashSet<String> = HashSet::new();

    // Probe a 7×7 screen grid in normalized [0, 1]^2 viewport coordinates
    // (covers corners, edges, and interior) and check tight +/-0.05 deg
    // (~5.5 km) offsets around each hit so narrow MGRS tile slivers near
    // viewport boundaries are caught without falsely inflating mid-zoom tile
    // counts into TooCoarse.
    const GRID: usize = 7;
    for iy in 0..GRID {
        let ny = iy as f64 / (GRID - 1) as f64;
        for ix in 0..GRID {
            let nx = ix as f64 / (GRID - 1) as f64;
            let Some((lat, lon)) = camera.probe(nx, ny, aspect) else {
                continue;
            };
            if let Some(code) = wgs84_to_mgrs_tile(lat, lon) {
                candidates.insert(code);
            }
            for (dlat, dlon) in [(-0.05, 0.0), (0.05, 0.0), (0.0, -0.05), (0.0, 0.05)] {
                if let Some(code) = wgs84_to_mgrs_tile(lat + dlat, lon + dlon) {
                    candidates.insert(code);
                }
            }
        }
    }

    let (clat, clon) = camera.center();
    let center_code = wgs84_to_mgrs_tile(clat, clon);
    if let Some(code) = center_code.as_ref() {
        candidates.insert(code.clone());
    }
    let (center_ecef, _) = WGS84.surface_ecef_and_normal(clat, clon);

    // Pin the exact MGRS tile containing `camera.center()` at index 0 so an
    // adjacent UTM-zone square whose unclipped 100 km UTM midpoint happens to
    // lie slightly closer across a 6° zone meridian (e.g. `38TKS` overtaking
    // `37TFM` over Rostov at 63 km) never steals center-tile identity.
    let mut ranked: Vec<(bool, f64, String)> = candidates
        .into_iter()
        .filter_map(|code| {
            let bbox = mgrs_tile_geo_bounds(&code)?;
            let (ball, mid_ecef) = mgrs_bounding_ball(bbox);
            if !frustum.admits(&ball) {
                return None;
            }
            let is_center = center_code.as_deref() == Some(code.as_str());
            let dist_sq = mid_ecef.distance_squared(center_ecef);
            Some((!is_center, dist_sq, code))
        })
        .collect();

    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.total_cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    ranked.into_iter().map(|(_, _, code)| code).collect()
}

/// Compute an axis-aligned `[min_lon, min_lat, max_lon, max_lat]` geographic
/// bounding box covering `camera`'s visible viewport for scene-footprint
/// intersection scoring.
///
/// Returns `None` when the viewport crosses the antimeridian, spans `>= 180°`
/// of longitude, or fails to intersect the ellipsoid cleanly so callers fall
/// back gracefully to tile-global `nodata` coverage.
pub(crate) fn viewport_geo_bbox_for_camera(
    camera: &Camera,
    width_px: u32,
    height_px: u32,
) -> Option<[f64; 4]> {
    if width_px == 0 || height_px == 0 {
        return None;
    }
    let aspect = f64::from(width_px) / f64::from(height_px);
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut lons: Vec<f64> = Vec::with_capacity(50);

    const GRID: usize = 7;
    for iy in 0..GRID {
        let ny = iy as f64 / (GRID - 1) as f64;
        for ix in 0..GRID {
            let nx = ix as f64 / (GRID - 1) as f64;
            if let Some((lat, lon)) = camera.probe(nx, ny, aspect)
                && lat.is_finite()
                && lon.is_finite()
            {
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                lons.push(lon);
            }
        }
    }
    let (clat, clon) = camera.center();
    if clat.is_finite() && clon.is_finite() {
        min_lat = min_lat.min(clat);
        max_lat = max_lat.max(clat);
        lons.push(clon);
    }

    if lons.len() < 2 || !min_lat.is_finite() || !max_lat.is_finite() || (max_lat - min_lat) <= 1e-6
    {
        return None;
    }

    lons.sort_by(f64::total_cmp);
    let mut max_gap = (lons[0] + 360.0) - lons[lons.len() - 1];
    let mut crosses_antimeridian = false;
    for i in 0..lons.len() - 1 {
        let gap = lons[i + 1] - lons[i];
        if gap > max_gap {
            max_gap = gap;
            crosses_antimeridian = true;
        }
    }
    let lon_span = 360.0 - max_gap;
    if crosses_antimeridian || lon_span <= 1e-6 || lon_span >= 180.0 {
        return None;
    }
    let min_lon = lons[0];
    let max_lon = lons[lons.len() - 1];
    if max_lon <= min_lon {
        return None;
    }
    Some([min_lon, min_lat, max_lon, max_lat])
}

/// Compute the calendar months needed to cover `target_date` under `mode`.
///
/// - [`SceneTemporalMode::SinglePass`]: strictly exact-date (`target_date`'s
///   single calendar month).
/// - [`SceneTemporalMode::CloudFreeComposite`]: strictly trailing
///   `[target_date - (window_days - 1) ..= target_date]` (never future months).
pub(crate) fn months_for_temporal_query(
    target_date: UtcDate,
    mode: SceneTemporalMode,
) -> Vec<YearMonth> {
    let (start, end) = match mode {
        SceneTemporalMode::SinglePass => (target_date, target_date),
        SceneTemporalMode::CloudFreeComposite { window_days } => {
            let lookback = composite_trailing_lookback_days(window_days);
            (target_date.add_days(-lookback), target_date)
        }
    };
    YearMonth::months_covering(start, end)
}

/// Compute the expanded calendar months inspected from local `discover_cache`
/// when planning scenes (allows [`SceneTemporalMode::CloudFreeComposite`] to
/// backfill swath-edge holes strictly backward in time from already-cached
/// earlier months without triggering extra Tier-1 network fetches or ever
/// pulling in acquisitions after `target_date`).
pub(crate) fn months_for_cached_scene_selection(
    target_date: UtcDate,
    mode: SceneTemporalMode,
) -> Vec<YearMonth> {
    let (start, end) = match mode {
        SceneTemporalMode::SinglePass => (target_date, target_date),
        SceneTemporalMode::CloudFreeComposite { window_days } => {
            let expanded = composite_fallback_lookback_days(window_days);
            (target_date.add_days(-expanded), target_date)
        }
    };
    YearMonth::months_covering(start, end)
}

pub(super) fn is_valid_non_antimeridian_bbox(bbox: [f64; 4]) -> bool {
    bbox.iter().all(|v| v.is_finite()) && bbox[0] < bbox[2] && bbox[1] < bbox[3]
}

pub(super) fn intersect_bboxes(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    if !is_valid_non_antimeridian_bbox(a) || !is_valid_non_antimeridian_bbox(b) {
        return None;
    }
    let w = a[0].max(b[0]);
    let s = a[1].max(b[1]);
    let e = a[2].min(b[2]);
    let n = a[3].min(b[3]);
    (w < e && s < n).then_some([w, s, e, n])
}

fn bbox_area(b: [f64; 4]) -> f64 {
    (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0)
}

/// Evaluate `(intersects_viewport, local_cov, is_full_vp)` for a single scene
/// on an MGRS tile.
///
/// Normalizes geometric overlap against `tile_in_vp = intersect(mgrs_tile_bbox, vp_bbox)`
/// (NOT the full multi-tile viewport area!) so zooming out across 2–16 MGRS tiles
/// accurately reports `geom_cov ≈ 1.0` for full passes, AND weights effective
/// coverage by `(1.0 - nodata / 100.0)` so diagonal 50%-empty swaths never
/// masquerade as `local_cov = 1.0`.
pub(super) fn viewport_overlap_metrics(
    tick_bbox: Option<[f64; 4]>,
    mgrs_tile_bbox: Option<[f64; 4]>,
    viewport_bbox: Option<[f64; 4]>,
    nodata_pct: Option<f32>,
) -> (bool, f32, bool) {
    let nodata_clamped = nodata_pct
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 100.0));
    let nodata_val = nodata_clamped.unwrap_or(0.0);
    let data_frac = nodata_clamped.map_or(1.0, |nd| (1.0 - nd / 100.0).clamp(0.0, 1.0));

    if let (Some(tb), Some(vp)) = (
        tick_bbox.filter(|&b| is_valid_non_antimeridian_bbox(b)),
        viewport_bbox.filter(|&b| is_valid_non_antimeridian_bbox(b)),
    ) {
        let Some(tb_in_vp) = intersect_bboxes(tb, vp) else {
            return (false, 0.0, false);
        };
        let ref_box = mgrs_tile_bbox
            .and_then(|tile_b| intersect_bboxes(tile_b, vp))
            .unwrap_or(vp);
        let geom_cov = match intersect_bboxes(tb, ref_box) {
            Some(inter) => {
                let ref_area = bbox_area(ref_box).max(1e-12);
                ((bbox_area(inter) / ref_area) as f32).clamp(1e-6, 1.0)
            }
            None => {
                let vp_area = bbox_area(vp).max(1e-12);
                ((bbox_area(tb_in_vp) / vp_area) as f32).clamp(1e-6, 1.0)
            }
        };
        let local_cov = (geom_cov * data_frac).clamp(1e-6, 1.0);
        let is_full_vp =
            geom_cov >= FULL_VIEWPORT_COVERAGE_MIN && nodata_val <= SWATH_SLIVER_NODATA_PCT;
        (true, local_cov, is_full_vp)
    } else {
        let local_cov = data_frac;
        let is_full_vp = nodata_val <= SWATH_SLIVER_NODATA_PCT;
        (true, local_cov, is_full_vp)
    }
}

/// Select winning acquisition(s) for a single MGRS tile from Tier-1 ticks in
/// **back-to-front painter's order** (the final element is the highest-priority
/// / clearest scene drawn on top, while earlier elements act as cloud-free
/// fallback layers beneath `SCL`-masked holes).
///
/// - [`SceneTemporalMode::SinglePass`]: strictly exact-date (`date == target_date`),
///   ignoring `max_cloud_cover` so the exact acquisition on `target_date` renders
///   honestly (and returning empty when zero passes exist on `target_date` —
///   NEVER silently substituting another date).
/// - [`SceneTemporalMode::CloudFreeComposite`]: strictly trailing
///   `[target_date - (window_days - 1) ..= target_date]` (expanding strictly
///   backward up to `target_date - max(window_days - 1, 30) ..= target_date`
///   when no full clear pass exists — NEVER selecting future acquisitions past
///   `target_date`), scored by `local_cov * (1 - cloud/100)` quantized into 2%
///   buckets, guaranteeing a full viewport-covering base pass at the bottom of
///   the stack whenever one exists.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "convenience wrapper used in tests")
)]
pub(crate) fn select_scenes_for_mgrs_tile(
    ticks: &[CatalogTickItem],
    mgrs_tile: &str,
    target_date: UtcDate,
    mode: SceneTemporalMode,
    max_cloud_cover: f32,
) -> Vec<CatalogTickItem> {
    select_scenes_for_mgrs_tile_with_cap(
        ticks,
        mgrs_tile,
        target_date,
        mode,
        max_cloud_cover,
        MAX_COMPOSITE_STACK_PER_TILE,
        None,
    )
}

/// Variant of [`select_scenes_for_mgrs_tile`] accepting an explicit
/// `max_composite_stack` cap and optional visible `viewport_bbox`
/// (`[min_lon, min_lat, max_lon, max_lat]`) for viewport-local swath scoring.
pub(crate) fn select_scenes_for_mgrs_tile_with_cap(
    ticks: &[CatalogTickItem],
    mgrs_tile: &str,
    target_date: UtcDate,
    mode: SceneTemporalMode,
    max_cloud_cover: f32,
    max_composite_stack: usize,
    viewport_bbox: Option<[f64; 4]>,
) -> Vec<CatalogTickItem> {
    struct Candidate<'a> {
        delta_days: i64,
        cc: f32,
        nodata_pct: Option<f32>,
        intersects: bool,
        local_cov: f32,
        is_full_vp: bool,
        eff_clear: f32,
        tick: &'a CatalogTickItem,
    }

    impl Candidate<'_> {
        fn is_clear_full_short_circuit(&self) -> bool {
            self.intersects
                && self.is_full_vp
                && self.cc <= CLEAR_SCENE_SHORT_CIRCUIT_MAX_CLOUD_PCT
                && self
                    .nodata_pct
                    .is_some_and(|v| v <= CLEAR_SCENE_SHORT_CIRCUIT_MAX_NODATA_PCT)
        }
    }

    let target_norm = normalize_mgrs_code(mgrs_tile);
    let mgrs_tile_bbox = mgrs_tile_geo_bounds(&target_norm);
    let max_cc = if max_cloud_cover.is_finite() {
        max_cloud_cover.clamp(0.0, 100.0)
    } else {
        100.0
    };
    let filter_by_cloud = !mode.is_single_pass();
    let valid_vp = viewport_bbox.filter(|&b| is_valid_non_antimeridian_bbox(b));

    let mut seen_ids: HashSet<&str> = HashSet::new();
    let mut all_eligible: Vec<Candidate<'_>> = Vec::new();
    for tick in ticks {
        if !seen_ids.insert(tick.id.as_str()) {
            continue;
        }
        if let Some(raw_tile) = tick.mgrs_tile.as_deref()
            && normalize_mgrs_code(raw_tile) != target_norm
        {
            continue;
        }
        let Some(date) = tick.datetime.as_deref().and_then(UtcDate::parse_iso) else {
            continue;
        };
        // Treat unknown cloud cover as 50% (neutral uncertainty), never 0% clear.
        let cc = tick
            .cloud_cover
            .filter(|v| v.is_finite())
            .unwrap_or(50.0)
            .clamp(0.0, 100.0);
        if filter_by_cloud && cc > max_cc + 1e-4 {
            continue;
        }
        let nodata_pct = tick
            .nodata_percentage
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0));
        let delta_days = date.days_since(target_date);
        let (intersects, local_cov, is_full_vp) =
            viewport_overlap_metrics(tick.bbox, mgrs_tile_bbox, valid_vp, nodata_pct);
        let eff_clear = local_cov * (1.0 - cc / 100.0);
        all_eligible.push(Candidate {
            delta_days,
            cc,
            nodata_pct,
            intersects,
            local_cov,
            is_full_vp,
            eff_clear,
            tick,
        });
    }

    match mode {
        SceneTemporalMode::SinglePass => {
            // Strictly exact-date: NEVER substitute a pass from another day.
            let mut candidates: Vec<Candidate<'_>> = all_eligible
                .into_iter()
                .filter(|c| c.delta_days == 0 && c.intersects)
                .collect();
            if candidates.is_empty() {
                return Vec::new();
            }
            candidates.sort_by(|a, b| {
                b.is_full_vp
                    .cmp(&a.is_full_vp)
                    .then_with(|| a.cc.total_cmp(&b.cc))
                    .then_with(|| b.local_cov.total_cmp(&a.local_cov))
                    .then_with(|| a.tick.id.cmp(&b.tick.id))
            });
            vec![candidates[0].tick.clone()]
        }
        SceneTemporalMode::CloudFreeComposite { window_days } => {
            let cap = max_composite_stack.max(1);
            let lookback = composite_trailing_lookback_days(window_days);
            let fallback_lookback = composite_fallback_lookback_days(window_days);

            let mut candidates: Vec<Candidate<'_>> = Vec::new();
            let mut fallback: Vec<Candidate<'_>> = Vec::new();
            for cand in all_eligible {
                // Strictly trailing: NEVER include acquisitions after `target_date`.
                if cand.delta_days > 0 {
                    continue;
                }
                if cand.delta_days >= -lookback {
                    candidates.push(cand);
                } else if cand.delta_days >= -fallback_lookback {
                    fallback.push(cand);
                }
            }

            let primary_has_full = candidates.iter().any(|c| c.intersects && c.is_full_vp);
            if !primary_has_full && !fallback.is_empty() {
                candidates.extend(fallback);
            }

            if candidates.is_empty() {
                return Vec::new();
            }

            // Strictly exclude scenes whose footprint does not intersect the
            // visible viewport whenever any viewport-intersecting scene exists.
            if candidates.iter().any(|c| c.intersects) {
                candidates.retain(|c| c.intersects);
            }

            // Rank best-first by viewport-local effective clear score quantized
            // into 2% buckets so near-equally clear scenes prefer closer dates
            // to `target_date`.
            candidates.sort_by(|a, b| {
                let bucket_a = (a.eff_clear * 50.0).floor() as i32;
                let bucket_b = (b.eff_clear * 50.0).floor() as i32;
                let da = a.delta_days.abs();
                let db = b.delta_days.abs();
                b.intersects
                    .cmp(&a.intersects)
                    .then_with(|| bucket_b.cmp(&bucket_a))
                    .then_with(|| da.cmp(&db))
                    .then_with(|| b.eff_clear.total_cmp(&a.eff_clear))
                    .then_with(|| a.cc.total_cmp(&b.cc))
                    .then_with(|| a.tick.id.cmp(&b.tick.id))
            });

            // Short-circuit to depth 1 when the top-ranked pass already covers
            // the tile cleanly (`cloud_cover <= 3%` and explicit finite
            // `nodata <= 5%`), avoiding 3-4x wasted downloads for occluded
            // fallback passes while never short-circuiting sensors that omit
            // `nodata_percentage`.
            if candidates[0].is_clear_full_short_circuit() {
                return vec![candidates[0].tick.clone()];
            }

            // Guarantee a full viewport-covering base scene (`local_cov >= 0.85`
            // and `nodata <= 25%`, or highest `local_cov`) at the bottom of the
            // stack (index 0 after `.reverse()`) whenever top-K would otherwise
            // omit it so swath edges never leave holes.
            let best_base_idx = candidates.iter().position(|c| c.is_full_vp).or_else(|| {
                candidates
                    .iter()
                    .enumerate()
                    .max_by(|(ia, a), (ib, b)| {
                        a.local_cov.total_cmp(&b.local_cov).then_with(|| ib.cmp(ia))
                    })
                    .map(|(i, _)| i)
            });
            let mut selected: Vec<&CatalogTickItem> =
                candidates.iter().take(cap).map(|c| c.tick).collect();
            if let Some(base_idx) = best_base_idx
                && base_idx >= selected.len()
                && let Some(last) = selected.last_mut()
            {
                *last = candidates[base_idx].tick;
            }

            // Reverse best-first into back-to-front painter's order so the base
            // fallback draws first (index 0) and the clearest/closest scene
            // draws last (on top).
            selected.reverse();
            selected.into_iter().cloned().collect()
        }
    }
}

/// Resolved remote COG opening spec for a hydrated catalog scene.
#[derive(Clone, Debug)]
pub(crate) enum CatalogSceneOpenSpec {
    Visual(RemoteCogSourceSpec),
    BandMath {
        bands: Vec<BandMathAssetOpenSpec>,
        qa: Option<BandMathAssetOpenSpec>,
    },
}

/// Project STAC `raster:bands` metadata from `asset` into [`ExternalBandMeta`]
/// records for COG decoding and physical scale/offset calibration.
pub(crate) fn external_bands_from_stac_asset(asset: &StacAsset) -> Vec<ExternalBandMeta> {
    asset
        .raster_bands
        .iter()
        .map(|b| ExternalBandMeta {
            scale: b.scale,
            offset: b.offset,
            nodata: b.nodata,
            unit: b.unit.clone(),
        })
        .collect()
}

fn remote_band_open_spec(
    label: &str,
    asset: &StacAsset,
    item_href: Option<&str>,
) -> BandMathAssetOpenSpec {
    BandMathAssetOpenSpec::Remote {
        label: label.to_owned(),
        remote: RemoteCogSourceSpec {
            url: asset.href.clone(),
            auth_mode: StacCogAuthMode::None,
            extra_headers: Vec::new(),
            external_bands: external_bands_from_stac_asset(asset),
            stac_item_href: item_href.map(str::to_owned),
            asset_key: Some(asset.key.clone()),
            refresh_policy: None,
        },
        band: BandKey::Index(0),
    }
}

/// Ordered `(role, asset)` pairs plus an optional QA mask asset resolved from a
/// STAC item against a [`SensorProfile`] and [`ProductRecipe`].
pub(crate) type ResolvedStacRecipeAssets<'a> =
    (Vec<(String, &'a StacAsset)>, Option<&'a StacAsset>);

/// Canonical profile-driven STAC item resolver shared by both
/// `CatalogTemporalMosaic` and `stac/views.rs` (eliminating band-alias & recipe
/// drift while keeping `layers/` free of `crate::stac`).
///
/// Returns `(ordered_role_assets, optional_qa_asset)` when every role required
/// by `recipe` is present on `item`.
pub(crate) fn resolve_stac_item_recipe_assets<'a>(
    profile: &SensorProfile,
    item: &'a StacItem,
    recipe: &ProductRecipe,
) -> Option<ResolvedStacRecipeAssets<'a>> {
    let mut resolved = Vec::with_capacity(recipe.required_roles.len());
    for role in &recipe.required_roles {
        let aliases = profile.aliases_for_role(role)?;
        let alias_refs: Vec<&str> = aliases.iter().map(String::as_str).collect();
        let asset = item.find_band_asset(&alias_refs)?;
        resolved.push((role.clone(), asset));
    }
    let qa = if recipe.use_qa_mask && !profile.qa_asset_aliases.is_empty() {
        let qa_refs: Vec<&str> = profile
            .qa_asset_aliases
            .iter()
            .map(String::as_str)
            .collect();
        let is_s2_scl = profile
            .qa_schema
            .as_ref()
            .is_some_and(|s| s.id() == "sentinel2_scl");
        item.find_band_asset(&qa_refs)
            .or_else(|| is_s2_scl.then(|| item.scl_asset()).flatten())
    } else {
        None
    };
    Some((resolved, qa))
}

/// Resolve a hydrated [`StacItem`] into concrete COG open spec(s) for
/// `stream_kind` using the canonical [`SensorProfile`] + [`ProductRecipe`].
pub(crate) fn resolve_stac_item_open_plan(
    profile: &SensorProfile,
    item: &StacItem,
    stream_kind: &CatalogStreamKind,
) -> Option<CatalogSceneOpenSpec> {
    let item_href = item.self_href.as_deref();
    match stream_kind {
        CatalogStreamKind::Visual => {
            let vis = item.assets.iter().find(|a| {
                profile
                    .visual_asset_aliases
                    .iter()
                    .any(|alias| a.key.eq_ignore_ascii_case(alias))
            })?;
            Some(CatalogSceneOpenSpec::Visual(RemoteCogSourceSpec {
                url: vis.href.clone(),
                auth_mode: StacCogAuthMode::None,
                extra_headers: Vec::new(),
                external_bands: external_bands_from_stac_asset(vis),
                stac_item_href: item_href.map(str::to_owned),
                asset_key: Some(vis.key.clone()),
                refresh_policy: None,
            }))
        }
        CatalogStreamKind::BandMath(recipe_id) => {
            let recipe = find_product_recipe(recipe_id)?;
            let (role_assets, qa_asset) = resolve_stac_item_recipe_assets(profile, item, &recipe)?;
            let bands = role_assets
                .into_iter()
                .map(|(role, asset)| {
                    remote_band_open_spec(&role.to_ascii_uppercase(), asset, item_href)
                })
                .collect();
            let qa = qa_asset.map(|a| {
                let qa_label = profile.qa_schema.as_ref().map_or("QA", |s| s.name());
                remote_band_open_spec(qa_label, a, item_href)
            });
            Some(CatalogSceneOpenSpec::BandMath { bands, qa })
        }
    }
}

/// Quantized camera signature + settle debounce tracker preventing STAC
/// discovery and COG open churn during rapid pan/zoom gestures.
#[derive(Clone, Debug)]
pub(crate) struct SettleDebouncer {
    debounce: Duration,
    last_signature: Option<(i32, i32, i32, Vec<String>)>,
    last_change_at: Option<Instant>,
    bypass_once: bool,
    pending_settle: bool,
}

impl SettleDebouncer {
    pub(crate) fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            last_signature: None,
            last_change_at: None,
            bypass_once: true,
            pending_settle: false,
        }
    }

    /// Force the next settle check to pass immediately (used after explicit
    /// `SceneClock` or Lens edits so scrubbing feels responsive).
    pub(crate) fn bypass_debounce(&mut self) {
        self.bypass_once = true;
        self.pending_settle = false;
    }

    /// Clear any armed settle trigger (e.g. when zoomed back out to `TooCoarse`).
    pub(crate) fn clear_pending_settle(&mut self) {
        self.pending_settle = false;
    }

    /// Observe the current camera state and return `true` if settled (or
    /// bypassed), or `false` if still inside the pan/zoom settle window.
    pub(crate) fn observe_and_check_settled(
        &mut self,
        lat_deg: f64,
        lon_deg: f64,
        viewport_mpp: f64,
        visible_mgrs: &[String],
        now: Instant,
    ) -> bool {
        let lat_q = (lat_deg * 200.0).round() as i32;
        let lon_q = (lon_deg * 200.0).round() as i32;
        let mpp_q = if viewport_mpp.is_finite() && viewport_mpp > 0.0 {
            (viewport_mpp.log2() * 16.0).round() as i32
        } else {
            0
        };
        let sig = (lat_q, lon_q, mpp_q, visible_mgrs.to_vec());
        if self.last_signature.as_ref() != Some(&sig) {
            self.last_signature = Some(sig);
            self.last_change_at = Some(now);
        }
        if self.bypass_once {
            self.bypass_once = false;
            self.pending_settle = false;
            return true;
        }
        let settled = match self.last_change_at {
            Some(ts) => now.saturating_duration_since(ts) >= self.debounce,
            None => true,
        };
        self.pending_settle = !settled;
        settled
    }

    /// Return `true` once when a previously armed pan/zoom settle window has
    /// elapsed so the scene scheduler marks dirty and fires post-settle work.
    pub(crate) fn take_elapsed_settle(&mut self, now: Instant) -> bool {
        if self.pending_settle && self.remaining_delay(now).is_none() {
            self.pending_settle = false;
            true
        } else {
            false
        }
    }

    /// Remaining settle delay if currently debouncing, or `None` when settled.
    pub(crate) fn remaining_delay(&self, now: Instant) -> Option<Duration> {
        if self.bypass_once {
            return None;
        }
        let ts = self.last_change_at?;
        let elapsed = now.saturating_duration_since(ts);
        (elapsed < self.debounce).then(|| self.debounce - elapsed)
    }
}
