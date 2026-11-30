//! Pure deterministic multi-scale cascade planner, visible MGRS tile
//! enumeration, `SinglePass` vs. `CloudFreeComposite` scene selector, pan/zoom
//! settle debouncer, and Sentinel-2 STAC asset mapper for
//! [`super::CatalogTemporalMosaic`].

use std::collections::HashSet;
use std::time::{Duration, Instant};

use veldmap_core::clock::{SceneTemporalMode, UtcDate};
use veldmap_core::geo::{
    Ball, Camera, CullFrustum, WGS84, mgrs_tile_geo_bounds, wgs84_to_mgrs_tile,
};
use veldmap_core::glam::DVec3;
use veldmap_net::{CatalogTickItem, StacAsset, StacItem, YearMonth};
use veldmap_raster::ExternalBandMeta;

use super::super::asset::StacCogAuthMode;
use super::super::band_math::BandMathPreset;
use super::super::{BandMathAssetOpenSpec, RemoteCogSourceSpec};

/// Maximum viewport ground resolution (`m/px`) for streaming 1-COG Sentinel-2
/// L2A `visual` (`TCI.tif`) scenes before deferring to the planetary basemap.
pub(crate) const VISUAL_MAX_MPP: f64 = 200.0;

/// Maximum simultaneously visible MGRS 100 km tiles for streaming `visual`
/// (`TCI.tif`) scenes (dual GSD + tile-count cutoff preventing orbital STAC
/// traffic).
pub(crate) const VISUAL_MAX_MGRS_TILES: usize = 9;

/// Maximum viewport ground resolution (`m/px`) for streaming physical
/// multi-band Sentinel-2 L2A + `SCL` analytical lenses.
pub(crate) const ANALYTICAL_MAX_MPP: f64 = 150.0;

/// Maximum simultaneously visible MGRS 100 km tiles for streaming physical
/// multi-band Sentinel-2 L2A + `SCL` analytical lenses.
pub(crate) const ANALYTICAL_MAX_MGRS_TILES: usize = 6;

/// Pan/zoom settle debounce window before firing new Tier-1 STAC discovery,
/// Tier-2 hydration, or remote COG scene opens.
pub(crate) const MOSAIC_SETTLE_DEBOUNCE: Duration = Duration::from_millis(300);

/// Maximum concurrent multi-band (`BandSet`) scene opens (`<= 2` scenes =
/// `<= 8` COGs for 3 bands + `SCL`).
pub(crate) const MAX_CONCURRENT_BANDSET_OPENS: usize = 2;

/// Maximum concurrent single-COG (`visual` `TCI.tif`) scene opens.
pub(crate) const MAX_CONCURRENT_VISUAL_OPENS: usize = 4;

/// Maximum stacked fallback acquisitions per MGRS tile in
/// [`SceneTemporalMode::CloudFreeComposite`] mode (ordered back-to-front so
/// `SCL`-masked cloud holes fall through to clearer earlier acquisitions).
pub(crate) const MAX_COMPOSITE_STACK_PER_TILE: usize = 3;

/// Default half-window (days before/after `target_date`) searched for the
/// nearest acquisition in [`SceneTemporalMode::SinglePass`] mode.
pub(crate) const SINGLE_PASS_SEARCH_HALF_WINDOW_DAYS: i64 = 15;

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

/// Active rendering lens on a catalog-backed Sentinel-2 L2A mosaic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum CatalogMosaicLens {
    /// Commercial-safe true-color view: streams fast 1-COG `visual` (`TCI.tif`)
    /// at `<= 200 m/px` & `<= 9` MGRS tiles (or physical 3-band B04/B03/B02 +
    /// `SCL` when cloud masking is enabled and zoomed to `<= 150 m/px` & `<= 6`
    /// tiles).
    #[default]
    TrueColor,
    /// Analytical physical-reflectance lens (NDVI, NDWI, NBR, NDSI, False Color
    /// NIR, or explicit Physical True Color). Skips `visual` (`TCI.tif`)
    /// completely to avoid double downloads and activates strictly at
    /// `<= 150 m/px` & `<= 6` MGRS tiles.
    Analytical(BandMathPreset),
}

impl CatalogMosaicLens {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::TrueColor => "True Color",
            Self::Analytical(preset) => preset.short_label(),
        }
    }

    pub(crate) const fn is_analytical(self) -> bool {
        matches!(self, Self::Analytical(_))
    }

    /// Return the underlying [`BandMathPreset`] when streaming physical bands.
    pub(crate) const fn physical_preset(self) -> BandMathPreset {
        match self {
            Self::TrueColor => BandMathPreset::TrueColor,
            Self::Analytical(preset) => preset,
        }
    }
}

/// Concrete asset-stream kind opened for one catalog scene slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum CatalogStreamKind {
    /// Fast 1-COG 8-bit `visual` (`TCI.tif`).
    Visual,
    /// Physical multi-band Sentinel-2 L2A `BandSet` + optional `SCL`.
    BandMath(BandMathPreset),
}

impl CatalogStreamKind {
    pub(crate) const fn max_concurrent_opens(self) -> usize {
        match self {
            Self::Visual => MAX_CONCURRENT_VISUAL_OPENS,
            Self::BandMath(_) => MAX_CONCURRENT_BANDSET_OPENS,
        }
    }

    pub(crate) const fn logical_band_weight(self, scl_enabled: bool) -> usize {
        match self {
            Self::Visual => 1,
            Self::BandMath(preset) => {
                preset.formula().required_bands() + if scl_enabled { 1 } else { 0 }
            }
        }
    }
}

/// Result of evaluating the commercial-safe dual GSD + MGRS-count cutoff for a
/// frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CatalogCascadeDecision {
    /// Camera is too coarse (orbital/continental zoom): zero STAC traffic; let
    /// the planetary basemap (`BundledBlueMarble` → `NASA GIBS`) cover the globe.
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
    },
}

/// Pure dual GSD + visible-MGRS-count cascade planner.
///
/// Enforces:
/// - Analytical lenses (`NDVI`, `NDWI`, `NBR`, `NDSI`, `FalseColorNir`,
///   explicit physical `TrueColor`) **skip** `visual` (`TCI.tif`) completely
///   and activate only at `<= 150 m/px` & `<= 6` MGRS tiles.
/// - `TrueColor` lens streams 1-COG `visual` (`TCI.tif`) at `<= 200 m/px` &
///   `<= 9` MGRS tiles (or upgrades to physical `B04/B03/B02 + SCL` at
///   `<= 150 m/px` & `<= 6` MGRS tiles when `scl_mask_enabled` is `true`).
pub(crate) fn plan_catalog_cascade(
    lens: CatalogMosaicLens,
    scl_mask_enabled: bool,
    viewport_mpp: f64,
    visible_mgrs: Vec<String>,
) -> CatalogCascadeDecision {
    if !viewport_mpp.is_finite() || viewport_mpp <= 0.0 || visible_mgrs.is_empty() {
        let (required_mpp, max_tiles) = match lens {
            CatalogMosaicLens::TrueColor if !scl_mask_enabled => {
                (VISUAL_MAX_MPP, VISUAL_MAX_MGRS_TILES)
            }
            _ => (ANALYTICAL_MAX_MPP, ANALYTICAL_MAX_MGRS_TILES),
        };
        return CatalogCascadeDecision::TooCoarse {
            viewport_mpp,
            visible_mgrs_count: visible_mgrs.len(),
            required_mpp,
            max_tiles,
        };
    }

    let count = visible_mgrs.len();
    match lens {
        CatalogMosaicLens::Analytical(preset) => {
            if viewport_mpp <= ANALYTICAL_MAX_MPP && count <= ANALYTICAL_MAX_MGRS_TILES {
                CatalogCascadeDecision::Stream {
                    kind: CatalogStreamKind::BandMath(preset),
                    visible_mgrs,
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
            if scl_mask_enabled
                && viewport_mpp <= ANALYTICAL_MAX_MPP
                && count <= ANALYTICAL_MAX_MGRS_TILES
            {
                CatalogCascadeDecision::Stream {
                    kind: CatalogStreamKind::BandMath(BandMathPreset::TrueColor),
                    visible_mgrs,
                }
            } else if !scl_mask_enabled
                && viewport_mpp <= VISUAL_MAX_MPP
                && count <= VISUAL_MAX_MGRS_TILES
            {
                CatalogCascadeDecision::Stream {
                    kind: CatalogStreamKind::Visual,
                    visible_mgrs,
                }
            } else if scl_mask_enabled {
                // When cloud masking is explicitly enabled on True Color,
                // wait for the analytical physical-band + SCL cutoff rather
                // than downloading unmasked `TCI.tif` first.
                CatalogCascadeDecision::TooCoarse {
                    viewport_mpp,
                    visible_mgrs_count: count,
                    required_mpp: ANALYTICAL_MAX_MPP,
                    max_tiles: ANALYTICAL_MAX_MGRS_TILES,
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

/// Enumerate visible 100 km MGRS tiles intersecting `camera`'s frustum, sorted
/// closest-to-camera-center first.
///
/// Returns an empty vector at coarse zoom (`viewport_mpp > VISUAL_MAX_MPP * 1.25`)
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
        || viewport_mpp > VISUAL_MAX_MPP * 1.25
        || width_px == 0
        || height_px == 0
    {
        return Vec::new();
    }

    let aspect = f64::from(width_px) / f64::from(height_px);
    let mut candidates: HashSet<String> = HashSet::new();

    // Probe a 7×7 screen grid in normalized [0, 1]^2 viewport coordinates
    // (covers corners, edges, and interior) and check slight +/-0.25 deg
    // offsets around each hit so narrow MGRS tile slivers near viewport
    // boundaries are never missed.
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
            for (dlat, dlon) in [(-0.25, 0.0), (0.25, 0.0), (0.0, -0.25), (0.0, 0.25)] {
                if let Some(code) = wgs84_to_mgrs_tile(lat + dlat, lon + dlon) {
                    candidates.insert(code);
                }
            }
        }
    }

    let (clat, clon) = camera.center();
    if let Some(code) = wgs84_to_mgrs_tile(clat, clon) {
        candidates.insert(code);
    }
    let (center_ecef, _) = WGS84.surface_ecef_and_normal(clat, clon);

    let mut ranked: Vec<(f64, String)> = candidates
        .into_iter()
        .filter_map(|code| {
            let bbox = mgrs_tile_geo_bounds(&code)?;
            let (ball, mid_ecef) = mgrs_bounding_ball(bbox);
            if !frustum.admits(&ball) {
                return None;
            }
            let dist_sq = mid_ecef.distance_squared(center_ecef);
            Some((dist_sq, code))
        })
        .collect();

    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, code)| code).collect()
}

/// Compute the calendar months needed to cover `target_date` under `mode`.
pub(crate) fn months_for_temporal_query(
    target_date: UtcDate,
    mode: SceneTemporalMode,
) -> Vec<YearMonth> {
    let (start, end) = match mode {
        SceneTemporalMode::SinglePass => (
            target_date.add_days(-SINGLE_PASS_SEARCH_HALF_WINDOW_DAYS),
            target_date.add_days(SINGLE_PASS_SEARCH_HALF_WINDOW_DAYS),
        ),
        SceneTemporalMode::CloudFreeComposite { window_days } => {
            let span = i64::from(window_days.max(1));
            (target_date.add_days(-span), target_date)
        }
    };
    YearMonth::months_covering(start, end)
}

/// Select winning acquisition(s) for a single MGRS tile from Tier-1 ticks in
/// **back-to-front painter's order** (the final element is the highest-priority
/// / clearest scene drawn on top, while earlier elements act as cloud-free
/// fallback layers beneath `SCL`-masked holes).
///
/// - [`SceneTemporalMode::SinglePass`]: selects at most **1** acquisition
///   within `±SINGLE_PASS_SEARCH_HALF_WINDOW_DAYS` closest to `target_date`
///   (tie-break: `date <= target_date`, then lower `cloud_cover`, then `id`).
/// - [`SceneTemporalMode::CloudFreeComposite`]: selects up to
///   [`MAX_COMPOSITE_STACK_PER_TILE`] acquisitions inside
///   `[target_date - window_days, target_date]`, ordered back-to-front so the
///   clearest / closest-to-target scene renders last on top.
pub(crate) fn select_scenes_for_mgrs_tile(
    ticks: &[CatalogTickItem],
    mgrs_tile: &str,
    target_date: UtcDate,
    mode: SceneTemporalMode,
    max_cloud_cover: f32,
) -> Vec<CatalogTickItem> {
    let target_norm = normalize_mgrs_code(mgrs_tile);
    let max_cc = if max_cloud_cover.is_finite() {
        max_cloud_cover.clamp(0.0, 100.0)
    } else {
        100.0
    };

    let mut seen_ids: HashSet<&str> = HashSet::new();
    let mut candidates: Vec<(UtcDate, f32, &CatalogTickItem)> = Vec::new();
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
        let cc = tick
            .cloud_cover
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
            .clamp(0.0, 100.0);
        if cc > max_cc + 1e-4 {
            continue;
        }
        let delta_days = date.days_since(target_date);
        let in_window = match mode {
            SceneTemporalMode::SinglePass => {
                delta_days.abs() <= SINGLE_PASS_SEARCH_HALF_WINDOW_DAYS
            }
            SceneTemporalMode::CloudFreeComposite { window_days } => {
                delta_days <= 0 && delta_days >= -i64::from(window_days.max(1))
            }
        };
        if in_window {
            candidates.push((date, cc, tick));
        }
    }

    if candidates.is_empty() {
        return Vec::new();
    }

    match mode {
        SceneTemporalMode::SinglePass => {
            candidates.sort_by(|a, b| {
                let da = a.0.days_since(target_date).abs();
                let db = b.0.days_since(target_date).abs();
                let a_after = a.0 > target_date;
                let b_after = b.0 > target_date;
                da.cmp(&db)
                    .then_with(|| a_after.cmp(&b_after))
                    .then_with(|| a.1.total_cmp(&b.1))
                    .then_with(|| a.2.id.cmp(&b.2.id))
            });
            vec![candidates[0].2.clone()]
        }
        SceneTemporalMode::CloudFreeComposite { .. } => {
            // Rank best-first (lowest cloud cover, then closest to target_date,
            // then deterministic ID), keep top K, then reverse to back-to-front
            // painter's order so the clearest scene draws LAST (on top) and
            // earlier scenes fill `SCL`-masked cloud holes underneath.
            candidates.sort_by(|a, b| {
                // Bucket cloud cover to 2% bands so near-equally clear scenes
                // prefer closer acquisition dates to `target_date`.
                let cc_bucket_a = (a.1 * 0.5).floor() as i32;
                let cc_bucket_b = (b.1 * 0.5).floor() as i32;
                let da = a.0.days_since(target_date).abs();
                let db = b.0.days_since(target_date).abs();
                cc_bucket_a
                    .cmp(&cc_bucket_b)
                    .then_with(|| da.cmp(&db))
                    .then_with(|| a.1.total_cmp(&b.1))
                    .then_with(|| a.2.id.cmp(&b.2.id))
            });
            candidates.truncate(MAX_COMPOSITE_STACK_PER_TILE);
            candidates.reverse();
            candidates.into_iter().map(|(_, _, t)| t.clone()).collect()
        }
    }
}

/// Resolved remote COG opening spec for a hydrated catalog scene.
#[derive(Clone, Debug)]
pub(crate) enum CatalogSceneOpenSpec {
    Visual(RemoteCogSourceSpec),
    BandMath {
        bands: Vec<BandMathAssetOpenSpec>,
        scl: Option<BandMathAssetOpenSpec>,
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
        band_index: 0,
    }
}

/// Resolve a hydrated [`StacItem`] into concrete COG open spec(s) for
/// `stream_kind`.
pub(crate) fn resolve_stac_item_open_plan(
    item: &StacItem,
    stream_kind: CatalogStreamKind,
) -> Option<CatalogSceneOpenSpec> {
    let item_href = item.self_href.as_deref();
    match stream_kind {
        CatalogStreamKind::Visual => {
            let vis = item.assets.iter().find(|a| {
                a.key.eq_ignore_ascii_case("visual") || a.key.eq_ignore_ascii_case("tci")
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
        CatalogStreamKind::BandMath(preset) => {
            let red = item.find_band_asset(&["red", "B04", "b04"]);
            let green = item.find_band_asset(&["green", "B03", "b03"]);
            let blue = item.find_band_asset(&["blue", "B02", "b02"]);
            let nir = item.find_band_asset(&["nir", "B08", "b08", "nir08", "B8A", "b8a"]);
            let swir16 = item.find_band_asset(&["swir16", "B11", "b11"]);
            let swir22 = item.find_band_asset(&["swir22", "B12", "b12"]);
            let swir = swir22.or(swir16);
            let scl = item
                .scl_asset()
                .map(|a| remote_band_open_spec("SCL", a, item_href));

            let bands = match preset {
                BandMathPreset::TrueColor => {
                    let (r, g, b) = (red?, green?, blue?);
                    vec![
                        remote_band_open_spec("Red", r, item_href),
                        remote_band_open_spec("Green", g, item_href),
                        remote_band_open_spec("Blue", b, item_href),
                    ]
                }
                BandMathPreset::Ndvi => {
                    let (n, r) = (nir?, red?);
                    vec![
                        remote_band_open_spec("NIR", n, item_href),
                        remote_band_open_spec("Red", r, item_href),
                    ]
                }
                BandMathPreset::Ndwi => {
                    let (g, n) = (green?, nir?);
                    vec![
                        remote_band_open_spec("Green", g, item_href),
                        remote_band_open_spec("NIR", n, item_href),
                    ]
                }
                BandMathPreset::Nbr => {
                    let (n, s) = (nir?, swir?);
                    vec![
                        remote_band_open_spec("NIR", n, item_href),
                        remote_band_open_spec("SWIR", s, item_href),
                    ]
                }
                BandMathPreset::Ndsi => {
                    let (g, s) = (green?, swir16.or(swir22)?);
                    vec![
                        remote_band_open_spec("Green", g, item_href),
                        remote_band_open_spec("SWIR16", s, item_href),
                    ]
                }
                BandMathPreset::FalseColorNir => {
                    let (n, r, g) = (nir?, red?, green?);
                    vec![
                        remote_band_open_spec("NIR", n, item_href),
                        remote_band_open_spec("Red", r, item_href),
                        remote_band_open_spec("Green", g, item_href),
                    ]
                }
                BandMathPreset::Swir => {
                    let (s22, s16, r) = (swir22.or(swir16)?, swir16.or(swir22)?, red?);
                    vec![
                        remote_band_open_spec("SWIR22", s22, item_href),
                        remote_band_open_spec("SWIR16", s16, item_href),
                        remote_band_open_spec("Red", r, item_href),
                    ]
                }
                BandMathPreset::CustomNormalizedDiff
                | BandMathPreset::CustomDifference
                | BandMathPreset::CustomRatio
                | BandMathPreset::CustomRgb => return None,
            };
            Some(CatalogSceneOpenSpec::BandMath { bands, scl })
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
