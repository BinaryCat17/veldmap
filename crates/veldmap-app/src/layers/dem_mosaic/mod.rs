//! Global COP-DEM GLO-30 virtual mosaic (`DemMosaicLayer`) domain model,
//! deterministic `1°×1°` `PixelIsPoint` geocell resolution, coarse-zoom
//! cutoff, bounded open-geocell LRU (`<= 16`), bounded `404` ocean negative
//! cache, and single-logical-pyramid VRAM appetite accounting.

use std::collections::{HashMap, HashSet, VecDeque};

use veldmap_core::geo::{Ball, Camera, CullFrustum, FootprintBounds, WGS84};
use veldmap_core::glam::DVec3;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{SourceId, StreamKey};

use crate::render::ScratchDemand;
use crate::terrain::{ReliefBlendMode, ReliefMode};

use super::asset::{LayerStream, RasterAsset};
use super::manager::ReliefEdit;
use super::style::{ReliefStyle, ReliefStyleSpec};
use super::summary::ReliefSummary;

/// Default public zero-auth AWS Open Data bucket hosting Copernicus DEM GLO-30
/// Cloud-Optimized GeoTIFFs (`1°×1°` `PixelIsPoint` geocells, metres EGM2008).
pub(crate) const DEFAULT_COP_DEM_GLO30_BASE_URL: &str =
    "https://copernicus-dem-30m.s3.amazonaws.com";

/// Maximum concurrently open `1°×1°` remote DEM geocells per mosaic layer.
pub(crate) const MAX_OPEN_GEOCELLS: usize = 16;

/// Coarse-zoom geocell cutoff: stop opening new `1°×1°` geocells when the
/// visible viewport covers more than this many geocells.
pub(crate) const MAX_VISIBLE_GEOCELLS: usize = 16;

/// Coarse-zoom ground resolution cutoff (`m/px`) above which new `1°×1°`
/// COP-DEM geocell opens pause until the user zooms in.
pub(crate) const MAX_DEM_MOSAIC_LOAD_MPP: f64 = 650.0;

/// Maximum simultaneous in-flight geocell HTTP opens per mosaic layer.
pub(crate) const MAX_IN_FLIGHT_GEOCELL_OPENS: usize = 4;

/// Maximum negative-cached `404` ocean/absent geocells retained per mosaic.
pub(crate) const MAX_NEGATIVE_CACHE_ENTRIES: usize = 1024;

/// Default single-tile VRAM weight for 1-mip `gutter = 1` (`514×514`) `R32Float`
/// DEM tiles (`1,056,784` B) used for single-logical-pyramid appetite accounting.
pub(crate) const DEFAULT_MOSAIC_LOGICAL_TILE_BYTES: usize = 514 * 514 * 4;

/// Supported global virtual DEM mosaic presets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum DemMosaicPreset {
    #[default]
    CopDemGlo30,
}

impl DemMosaicPreset {
    pub(crate) const fn default_title(self) -> &'static str {
        match self {
            Self::CopDemGlo30 => "COP-DEM GLO-30 (Global 30 m)",
        }
    }

    pub(crate) const fn default_base_url(self) -> &'static str {
        match self {
            Self::CopDemGlo30 => DEFAULT_COP_DEM_GLO30_BASE_URL,
        }
    }

    pub(crate) const fn vertical_label(self) -> &'static str {
        match self {
            Self::CopDemGlo30 => "m EGM2008",
        }
    }

    pub(crate) fn geocell_url(self, base_url: &str, coord: GeocellCoord) -> String {
        match self {
            Self::CopDemGlo30 => coord.cop_dem_glo30_url(base_url),
        }
    }
}

/// Deterministic `1°×1°` geographic geocell addressed by its southwest integer
/// degree corner `(lat_deg ∈ -90..=89, lon_deg ∈ -180..=179)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct GeocellCoord {
    pub(crate) lat_deg: i16,
    pub(crate) lon_deg: i16,
}

impl GeocellCoord {
    #[cfg(test)]
    pub(crate) fn new(lat_deg: i16, lon_deg: i16) -> Option<Self> {
        if !(-90..=89).contains(&lat_deg) || !(-180..=179).contains(&lon_deg) {
            return None;
        }
        Some(Self { lat_deg, lon_deg })
    }

    /// Resolve the covering `1°×1°` geocell for WGS84 `(lat_deg, lon_deg)`.
    pub(crate) fn from_lat_lon(lat_deg: f64, lon_deg: f64) -> Option<Self> {
        if !(lat_deg.is_finite() && lon_deg.is_finite()) {
            return None;
        }
        let lat_clamped = lat_deg.clamp(-90.0, 90.0);
        let lat_i = (lat_clamped.floor() as i16).clamp(-90, 89);
        let lon_wrapped = ((lon_deg + 180.0).rem_euclid(360.0)) - 180.0;
        let lon_i = (lon_wrapped.floor() as i16).clamp(-180, 179);
        Some(Self {
            lat_deg: lat_i,
            lon_deg: lon_i,
        })
    }

    /// Geographic bounds `(south, west, north, east)` in degrees.
    pub(crate) fn bounds_deg(self) -> (f64, f64, f64, f64) {
        let s = f64::from(self.lat_deg);
        let w = f64::from(self.lon_deg);
        (s, w, s + 1.0, w + 1.0)
    }

    /// Half-open geocell ownership predicate (`[west, east) × [south, north)`,
    /// including `lat == 90.0` in `lat_deg == 89`) preventing double-counting
    /// across adjacent `PixelIsPoint` `±0.5 px` integer-degree boundaries during
    /// multi-geocell AOI zonal accumulation.
    pub(crate) fn owns_point_half_open(self, lat_deg: f64, lon_deg: f64) -> bool {
        if !(lat_deg.is_finite() && lon_deg.is_finite()) {
            return false;
        }
        // Snap IEEE-754 1-ULP affine drift (~1e-15 deg) within 1e-9 deg (~0.1 mm
        // on WGS84, 3e5x finer than 30 m pixel spacing) to exact integer degrees
        // so PixelIsPoint seam rows/columns are neither dropped nor double-counted.
        let snap_int = |v: f64| -> f64 {
            let r = v.round();
            if (v - r).abs() <= 1e-9 { r } else { v }
        };
        let lat_s = snap_int(lat_deg);
        let s = f64::from(self.lat_deg);
        let n = s + 1.0;
        let lat_ok = if self.lat_deg == 89 {
            lat_s >= s && lat_s <= 90.0
        } else {
            lat_s >= s && lat_s < n
        };
        if !lat_ok {
            return false;
        }
        let lon_w = ((snap_int(lon_deg) + 180.0).rem_euclid(360.0)) - 180.0;
        let w = f64::from(self.lon_deg);
        let e = w + 1.0;
        lon_w >= w && lon_w < e
    }

    /// Conservative WGS84 ECEF bounding ball covering this `1°×1°` geocell
    /// for [`CullFrustum::admits`].
    pub(crate) fn bounding_ball(self) -> Ball {
        let (s, w, n, e) = self.bounds_deg();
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
        let radius = pts.iter().map(|&p| centre.distance(p)).fold(0.0, f64::max) + 500.0;
        Ball { centre, radius }
    }

    /// Deterministic AWS Open Data COP-DEM GLO-30 COG URL for this geocell.
    pub(crate) fn cop_dem_glo30_url(self, base_url: &str) -> String {
        let base = base_url.trim_end_matches('/');
        let ns = if self.lat_deg >= 0 {
            format!("N{:02}_00", self.lat_deg)
        } else {
            format!("S{:02}_00", self.lat_deg.unsigned_abs())
        };
        let ew = if self.lon_deg >= 0 {
            format!("E{:03}_00", self.lon_deg)
        } else {
            format!("W{:03}_00", self.lon_deg.unsigned_abs())
        };
        format!(
            "{base}/Copernicus_DSM_COG_10_{ns}_{ew}_DEM/Copernicus_DSM_COG_10_{ns}_{ew}_DEM.tif"
        )
    }

    /// Concise human-readable geocell identifier (e.g., `"N46 E007"`).
    pub(crate) fn short_label(self) -> String {
        let ns = if self.lat_deg >= 0 {
            format!("N{:02}", self.lat_deg)
        } else {
            format!("S{:02}", self.lat_deg.unsigned_abs())
        };
        let ew = if self.lon_deg >= 0 {
            format!("E{:03}", self.lon_deg)
        } else {
            format!("W{:03}", self.lon_deg.unsigned_abs())
        };
        format!("{ns} {ew}")
    }

    /// Enumerate all `1°×1°` geocells intersecting a WGS84 bounding box
    /// `(west, south, east, north)` (handling `west > east` antimeridian wraps),
    /// returning `Err(estimated_count)` if more than `max_cells` geocells are
    /// covered.
    pub(crate) fn geocells_for_bbox(
        west: f64,
        south: f64,
        east: f64,
        north: f64,
        max_cells: usize,
    ) -> Result<Vec<Self>, usize> {
        if !(west.is_finite() && south.is_finite() && east.is_finite() && north.is_finite()) {
            return Ok(Vec::new());
        }
        let s = south.clamp(-90.0, 90.0);
        let n = north.clamp(-90.0, 90.0);
        if n < s {
            return Ok(Vec::new());
        }
        let lat_min = (s.floor() as i32).clamp(-90, 89);
        // Avoid pulling an adjacent northern geocell when `n` lands strictly on
        // an integer degree boundary and `n > s`.
        let n_adj = if n > s && (n - n.floor()).abs() <= 1e-12 {
            (n.floor() as i32) - 1
        } else {
            n.floor() as i32
        };
        let lat_max = n_adj.clamp(lat_min, 89);

        let wrap_lon_i = |v: i32| -> i16 { ((v + 180).rem_euclid(360) - 180) as i16 };
        let lon_span = if east >= west {
            east - west
        } else {
            (east + 360.0) - west
        };
        if lon_span <= 0.0 {
            let Some(c) = Self::from_lat_lon(s, west) else {
                return Ok(Vec::new());
            };
            return Ok(vec![c]);
        }

        let w_wrapped = ((west + 180.0).rem_euclid(360.0)) - 180.0;
        let lon_start = w_wrapped.floor() as i32;
        let e_unwound = w_wrapped + lon_span.min(360.0);
        let e_adj = if (e_unwound - e_unwound.floor()).abs() <= 1e-12 && lon_span < 360.0 {
            (e_unwound.floor() as i32) - 1
        } else {
            e_unwound.floor() as i32
        };
        let lon_end = if lon_span >= 360.0 - 1e-9 {
            lon_start + 359
        } else {
            e_adj.max(lon_start)
        };

        let n_lats = (lat_max - lat_min + 1) as usize;
        let n_lons = (lon_end - lon_start + 1).min(360) as usize;
        let total = n_lats.saturating_mul(n_lons);
        if total > max_cells {
            return Err(total);
        }

        let mut out = Vec::with_capacity(total);
        let mut seen = HashSet::with_capacity(total);
        for lat_i in lat_min..=lat_max {
            for lon_raw in lon_start..=lon_end {
                let coord = Self {
                    lat_deg: lat_i as i16,
                    lon_deg: wrap_lon_i(lon_raw),
                };
                if seen.insert(coord) {
                    out.push(coord);
                }
            }
        }
        Ok(out)
    }
}

/// Result of resolving visible `1°×1°` geocells for the current camera frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VisibleGeocellQuery {
    /// Camera is zoomed out past the coarse-zoom cutoff (`viewport_mpp` or
    /// visible geocell count exceeds budget); pause new opens until zoomed in.
    TooCoarse,
    /// Deterministic list of visible geocells sorted closest-to-camera-center first.
    Geocells(Vec<GeocellCoord>),
}

/// Resolve all `1°×1°` geocells visible in the current camera frustum,
/// enforcing [`MAX_DEM_MOSAIC_LOAD_MPP`] and [`MAX_VISIBLE_GEOCELLS`] cutoffs
/// and sorting closest-to-center first.
pub(crate) fn visible_geocells_for_camera(
    camera: &Camera,
    frustum: &CullFrustum,
    viewport_mpp: f64,
    width_px: u32,
    height_px: u32,
) -> VisibleGeocellQuery {
    if !viewport_mpp.is_finite() || viewport_mpp > MAX_DEM_MOSAIC_LOAD_MPP {
        return VisibleGeocellQuery::TooCoarse;
    }
    let aspect = f64::from(width_px.max(1)) / f64::from(height_px.max(1));
    let (center_lat, center_lon) = camera.center();
    if !(center_lat.is_finite() && center_lon.is_finite()) {
        return VisibleGeocellQuery::TooCoarse;
    }

    let mut min_lat = center_lat;
    let mut max_lat = center_lat;
    let mut min_dlon = 0.0_f64;
    let mut max_dlon = 0.0_f64;
    let mut missed_any = false;

    const STEPS: u32 = 4;
    for gy in 0..=STEPS {
        let ny = f64::from(gy) / f64::from(STEPS);
        for gx in 0..=STEPS {
            let nx = f64::from(gx) / f64::from(STEPS);
            if let Some((lat, lon)) = camera.probe(nx, ny, aspect) {
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                let dlon = (lon - center_lon + 540.0).rem_euclid(360.0) - 180.0;
                min_dlon = min_dlon.min(dlon);
                max_dlon = max_dlon.max(dlon);
            } else {
                missed_any = true;
            }
        }
    }
    if missed_any {
        return VisibleGeocellQuery::TooCoarse;
    }

    // Pad slightly so geocell edges between 5×5 probe rays are never missed.
    let pad = 0.15;
    let lat_lo = (min_lat - pad).clamp(-90.0, 90.0);
    let lat_hi = (max_lat + pad).clamp(-90.0, 90.0);
    let lon_span = (max_dlon - min_dlon) + 2.0 * pad;
    if (lat_hi - lat_lo) > 8.0 || lon_span > 16.0 {
        return VisibleGeocellQuery::TooCoarse;
    }

    let lat_min_i = (lat_lo.floor() as i32).clamp(-90, 89);
    let lat_max_i = (lat_hi.floor() as i32).clamp(lat_min_i, 89);
    let lon_start = (center_lon + min_dlon - pad).floor() as i32;
    let lon_end = (center_lon + max_dlon + pad).floor() as i32;
    let wrap_lon_i = |v: i32| -> i16 { ((v + 180).rem_euclid(360) - 180) as i16 };

    let mut seen = HashSet::new();
    let mut visible = Vec::new();
    for lat_i in lat_min_i..=lat_max_i {
        for lon_raw in lon_start..=lon_end {
            let coord = GeocellCoord {
                lat_deg: lat_i as i16,
                lon_deg: wrap_lon_i(lon_raw),
            };
            if seen.insert(coord) && frustum.admits(&coord.bounding_ball()) {
                visible.push(coord);
                if visible.len() > MAX_VISIBLE_GEOCELLS {
                    return VisibleGeocellQuery::TooCoarse;
                }
            }
        }
    }

    visible.sort_by(|a, b| {
        let dist_sq = |c: GeocellCoord| {
            let dlat = (f64::from(c.lat_deg) + 0.5) - center_lat;
            let dlon = (((f64::from(c.lon_deg) + 0.5) - center_lon + 540.0).rem_euclid(360.0)
                - 180.0)
                * center_lat.to_radians().cos().abs().max(0.05);
            dlat * dlat + dlon * dlon
        };
        dist_sq(*a).total_cmp(&dist_sq(*b)).then_with(|| a.cmp(b))
    });

    VisibleGeocellQuery::Geocells(visible)
}

/// Request payload for opening or restoring a global virtual DEM mosaic layer.
#[derive(Clone, Debug)]
pub(crate) struct DemMosaicOpenRequest {
    pub(crate) title: Option<String>,
    pub(crate) preset: DemMosaicPreset,
    /// Optional custom base URL overriding `preset.default_base_url()` (used
    /// for offline mock-HTTP tests or private COP-DEM mirrors).
    pub(crate) custom_base_url: Option<String>,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) relief: Option<ReliefStyleSpec>,
}

impl DemMosaicOpenRequest {
    /// 1-click public zero-auth COP-DEM GLO-30 global mosaic request defaulting
    /// to shadow-calibrated Hillshade Multiply drape over optical imagery.
    pub(crate) fn cop_dem_glo30() -> Self {
        Self {
            title: None,
            preset: DemMosaicPreset::CopDemGlo30,
            custom_base_url: None,
            visible: true,
            opacity: 1.0,
            relief: Some(ReliefStyleSpec {
                mode: Some(ReliefMode::Hillshade),
                blend_mode: Some(ReliefBlendMode::Multiply),
                ..ReliefStyleSpec::default()
            }),
        }
    }
}

/// Owned persistence snapshot for `LayerKind::DemMosaic` (`"kind": "dem_mosaic"`).
#[derive(Clone, Debug)]
pub(crate) struct DemMosaicPersistEntry {
    pub(crate) title: String,
    pub(crate) preset: DemMosaicPreset,
    pub(crate) custom_base_url: Option<String>,
    pub(crate) visible: bool,
    pub(crate) opacity: f32,
    pub(crate) relief: ReliefStyleSpec,
}

/// Read-only UI summary projected into `LayerSummaryKind::DemMosaic`.
#[derive(Clone, Debug)]
pub(crate) struct DemMosaicSummary {
    pub(crate) preset: DemMosaicPreset,
    pub(crate) relief: ReliefSummary,
    pub(crate) open_geocells: usize,
    pub(crate) loading_geocells: usize,
    pub(crate) ocean_geocells_cached: usize,
    pub(crate) failed_geocells: usize,
    pub(crate) visible_geocells: usize,
    pub(crate) too_coarse: bool,
    pub(crate) max_open_geocells: usize,
}

/// Non-blocking geocell open job emitted by [`DemMosaicLayerData::take_geocells_to_load`].
pub(in crate::layers) struct PendingGeocellLoad {
    pub(in crate::layers) coord: GeocellCoord,
    pub(in crate::layers) open_seq: u64,
    pub(in crate::layers) url: String,
    pub(in crate::layers) cancel: CancelToken,
}

/// Outcome of a completed geocell open passed into [`DemMosaicLayerData::complete_geocell_open`].
pub(in crate::layers) enum DemMosaicGeocellComplete {
    Opened(Box<RasterAsset>),
    NotFound,
    Failed(String),
}

/// Side effects emitted when a geocell open settles.
pub(in crate::layers) struct CompletedGeocellOpen {
    pub(in crate::layers) evicted_streams: Vec<StreamKey>,
}

struct OpenGeocell {
    asset: RasterAsset,
    last_used_tick: u64,
}

struct LoadingGeocell {
    open_seq: u64,
    cancel: CancelToken,
}

/// Core state for a global virtual `1°×1°` DEM mosaic layer (`LayerKind::DemMosaic`).
pub(in crate::layers) struct DemMosaicLayerData {
    preset: DemMosaicPreset,
    base_url: String,
    custom_base_url: Option<String>,
    style: ReliefStyle,
    open_geocells: HashMap<GeocellCoord, OpenGeocell>,
    loading_geocells: HashMap<GeocellCoord, LoadingGeocell>,
    negative_ocean_order: VecDeque<GeocellCoord>,
    negative_ocean_set: HashSet<GeocellCoord>,
    failed_geocells: HashMap<GeocellCoord, String>,
    visible_geocells: Vec<GeocellCoord>,
    too_coarse: bool,
    lru_tick: u64,
    observed_tile_bytes: usize,
    seen_source_ids: Vec<SourceId>,
    seen_stream_keys: Vec<StreamKey>,
}

impl DemMosaicLayerData {
    pub(in crate::layers) fn from_request(req: DemMosaicOpenRequest) -> Self {
        let mut style = ReliefStyle::default();
        // Default 1-click COP-DEM GLO-30 to Multiply drape so it blends cleanly
        // over basemaps & optical imagery out of the box.
        let _ = style.apply_edit(ReliefEdit::BlendMode(ReliefBlendMode::Multiply));
        if let Some(saved) = &req.relief {
            style.apply_saved(saved);
        }
        let custom_base_url = req
            .custom_base_url
            .map(|u| u.trim().trim_end_matches('/').to_owned())
            .filter(|u| !u.is_empty() && u != req.preset.default_base_url());
        let base_url = custom_base_url
            .clone()
            .unwrap_or_else(|| req.preset.default_base_url().to_owned());

        Self {
            preset: req.preset,
            base_url,
            custom_base_url,
            style,
            open_geocells: HashMap::new(),
            loading_geocells: HashMap::new(),
            negative_ocean_order: VecDeque::new(),
            negative_ocean_set: HashSet::new(),
            failed_geocells: HashMap::new(),
            visible_geocells: Vec::new(),
            too_coarse: false,
            lru_tick: 0,
            observed_tile_bytes: DEFAULT_MOSAIC_LOGICAL_TILE_BYTES,
            seen_source_ids: Vec::new(),
            seen_stream_keys: Vec::new(),
        }
    }

    pub(in crate::layers) const fn preset(&self) -> DemMosaicPreset {
        self.preset
    }

    pub(in crate::layers) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(in crate::layers) fn geocell_url(&self, coord: GeocellCoord) -> String {
        self.preset.geocell_url(&self.base_url, coord)
    }

    pub(in crate::layers) const fn style(&self) -> &ReliefStyle {
        &self.style
    }

    pub(in crate::layers) fn apply_relief_edit(&mut self, edit: ReliefEdit) -> bool {
        self.style.apply_edit(edit)
    }

    pub(in crate::layers) fn retry_failed(&mut self) -> bool {
        if self.failed_geocells.is_empty() {
            return false;
        }
        self.failed_geocells.clear();
        true
    }

    pub(in crate::layers) fn vertical_label(&self) -> &'static str {
        self.preset.vertical_label()
    }

    pub(in crate::layers) fn is_negative_ocean(&self, coord: GeocellCoord) -> bool {
        self.negative_ocean_set.contains(&coord)
    }

    pub(in crate::layers) fn negative_ocean_snapshot(&self) -> HashSet<GeocellCoord> {
        self.negative_ocean_set.clone()
    }

    pub(in crate::layers) fn open_asset(&self, coord: GeocellCoord) -> Option<&RasterAsset> {
        self.open_geocells.get(&coord).map(|g| &g.asset)
    }

    pub(in crate::layers) fn open_asset_mut(
        &mut self,
        coord: GeocellCoord,
    ) -> Option<&mut RasterAsset> {
        self.open_geocells.get_mut(&coord).map(|g| &mut g.asset)
    }

    pub(in crate::layers) fn open_assets_iter(
        &self,
    ) -> impl Iterator<Item = (GeocellCoord, &RasterAsset)> {
        self.open_geocells.iter().map(|(&c, g)| (c, &g.asset))
    }

    pub(in crate::layers) fn visible_geocells(&self) -> &[GeocellCoord] {
        &self.visible_geocells
    }

    pub(in crate::layers) const fn too_coarse(&self) -> bool {
        self.too_coarse
    }

    pub(in crate::layers) fn visible_open_count(&self) -> usize {
        if self.too_coarse {
            return 0;
        }
        self.visible_geocells
            .iter()
            .filter(|c| self.open_geocells.contains_key(c))
            .count()
    }

    /// Update the frame's visible geocell set and touch LRU ticks for every
    /// visible open geocell, clearing `wanted` on off-screen open geocells.
    pub(in crate::layers) fn update_visible_geocells(&mut self, query: VisibleGeocellQuery) {
        match query {
            VisibleGeocellQuery::TooCoarse => {
                self.too_coarse = true;
                self.visible_geocells.clear();
                for g in self.open_geocells.values_mut() {
                    g.asset.clear_wanted();
                }
            }
            VisibleGeocellQuery::Geocells(coords) => {
                self.too_coarse = false;
                self.visible_geocells = coords;
                self.lru_tick = self.lru_tick.saturating_add(1);
                let tick = self.lru_tick;
                for (&coord, g) in &mut self.open_geocells {
                    if self.visible_geocells.contains(&coord) {
                        g.last_used_tick = tick;
                    } else {
                        g.asset.clear_wanted();
                    }
                }
            }
        }
    }

    /// Cancel any in-flight geocell opens that have panned out of view and
    /// enqueue up to [`MAX_IN_FLIGHT_GEOCELL_OPENS`] closest visible geocells.
    pub(in crate::layers) fn take_geocells_to_load(
        &mut self,
        parent_cancel: &CancelToken,
        mut alloc_seq: impl FnMut() -> u64,
    ) -> Vec<PendingGeocellLoad> {
        // Cancel stale in-flight opens no longer visible (or when too coarse).
        self.loading_geocells.retain(|coord, entry| {
            let keep = !self.too_coarse && self.visible_geocells.contains(coord);
            if !keep {
                entry.cancel.cancel();
            }
            keep
        });
        // Drop transient errors for geocells that panned away so panning back
        // retries cleanly without requiring a manual click.
        if !self.failed_geocells.is_empty() {
            self.failed_geocells
                .retain(|coord, _| self.visible_geocells.contains(coord));
        }

        if self.too_coarse {
            return Vec::new();
        }

        let mut to_spawn = Vec::new();
        for &coord in &self.visible_geocells {
            if self.loading_geocells.len() >= MAX_IN_FLIGHT_GEOCELL_OPENS {
                break;
            }
            if self.open_geocells.contains_key(&coord)
                || self.loading_geocells.contains_key(&coord)
                || self.negative_ocean_set.contains(&coord)
                || self.failed_geocells.contains_key(&coord)
            {
                continue;
            }
            let open_seq = alloc_seq();
            let cancel = parent_cancel.child_token();
            let url = self.geocell_url(coord);
            self.loading_geocells.insert(
                coord,
                LoadingGeocell {
                    open_seq,
                    cancel: cancel.clone(),
                },
            );
            to_spawn.push(PendingGeocellLoad {
                coord,
                open_seq,
                url,
                cancel,
            });
        }
        to_spawn
    }

    pub(in crate::layers) fn has_loading_seq(&self, coord: GeocellCoord, open_seq: u64) -> bool {
        self.loading_geocells
            .get(&coord)
            .is_some_and(|e| e.open_seq == open_seq)
    }

    /// Record completion of an asynchronous geocell open, updating the open LRU,
    /// bounded `404` ocean negative cache, or transient failure map.
    pub(in crate::layers) fn complete_geocell_open(
        &mut self,
        coord: GeocellCoord,
        open_seq: u64,
        outcome: DemMosaicGeocellComplete,
    ) -> Option<CompletedGeocellOpen> {
        let matches = self.has_loading_seq(coord, open_seq);
        if !matches {
            return None;
        }
        self.loading_geocells.remove(&coord);

        let mut evicted_streams = Vec::new();
        match outcome {
            DemMosaicGeocellComplete::Opened(asset) => {
                let src_id = asset.source_id();
                let sk = asset.meta().stream_key();
                if !self.seen_source_ids.contains(&src_id) {
                    self.seen_source_ids.push(src_id);
                }
                if !self.seen_stream_keys.contains(&sk) {
                    self.seen_stream_keys.push(sk);
                }
                self.failed_geocells.remove(&coord);
                self.lru_tick = self.lru_tick.saturating_add(1);
                let tick = self.lru_tick;
                self.open_geocells.insert(
                    coord,
                    OpenGeocell {
                        asset: *asset,
                        last_used_tick: tick,
                    },
                );
                self.evict_excess_open_geocells(&mut evicted_streams);
            }
            DemMosaicGeocellComplete::NotFound => {
                self.failed_geocells.remove(&coord);
                self.record_negative_ocean(coord);
            }
            DemMosaicGeocellComplete::Failed(err) => {
                self.failed_geocells.insert(coord, err);
            }
        }
        Some(CompletedGeocellOpen { evicted_streams })
    }

    pub(in crate::layers) fn mark_geocell_failed(
        &mut self,
        coord: GeocellCoord,
        open_seq: u64,
        err: String,
    ) -> bool {
        if !self.has_loading_seq(coord, open_seq) {
            return false;
        }
        self.loading_geocells.remove(&coord);
        self.failed_geocells.insert(coord, err);
        true
    }

    fn record_negative_ocean(&mut self, coord: GeocellCoord) {
        if !self.negative_ocean_set.insert(coord) {
            return;
        }
        self.negative_ocean_order.push_back(coord);
        while self.negative_ocean_order.len() > MAX_NEGATIVE_CACHE_ENTRIES {
            if let Some(oldest) = self.negative_ocean_order.pop_front() {
                self.negative_ocean_set.remove(&oldest);
            }
        }
    }

    fn evict_excess_open_geocells(&mut self, evicted_streams: &mut Vec<StreamKey>) {
        while self.open_geocells.len() > MAX_OPEN_GEOCELLS {
            // Prefer evicting non-visible geocells first; fall back to oldest
            // overall if all open geocells are visible (invariant: visible <= 16).
            let victim = self
                .open_geocells
                .iter()
                .filter(|(c, _)| !self.visible_geocells.contains(c))
                .min_by_key(|(c, g)| (g.last_used_tick, **c))
                .map(|(&c, _)| c)
                .or_else(|| {
                    self.open_geocells
                        .iter()
                        .min_by_key(|(c, g)| (g.last_used_tick, **c))
                        .map(|(&c, _)| c)
                });
            let Some(victim_coord) = victim else {
                break;
            };
            if let Some(removed) = self.open_geocells.remove(&victim_coord) {
                evicted_streams.push(removed.asset.meta().stream_key());
            }
        }
    }

    pub(in crate::layers) fn cancel_all_loading(&mut self) {
        for (_, entry) in self.loading_geocells.drain() {
            entry.cancel.cancel();
        }
    }

    pub(in crate::layers) fn clear_all_wanted(&mut self) {
        for g in self.open_geocells.values_mut() {
            g.asset.clear_wanted();
        }
    }

    /// Active streams belonging to currently visible open geocells.
    pub(in crate::layers) fn active_streams(&self) -> Vec<&LayerStream> {
        if self.too_coarse {
            return Vec::new();
        }
        self.visible_geocells
            .iter()
            .filter_map(|c| self.open_geocells.get(c).map(|g| g.asset.stream()))
            .collect()
    }

    pub(in crate::layers) fn active_stream_count(&self) -> usize {
        self.visible_open_count()
    }

    pub(in crate::layers) fn all_source_ids(&self) -> Vec<SourceId> {
        self.seen_source_ids.clone()
    }

    pub(in crate::layers) fn all_stream_keys(&self) -> Vec<StreamKey> {
        self.seen_stream_keys.clone()
    }

    pub(in crate::layers) fn has_source(&self, source_id: SourceId) -> bool {
        self.seen_source_ids.contains(&source_id)
    }

    pub(in crate::layers) fn observe_stream_tile_bytes(&mut self, stream: StreamKey, bytes: usize) {
        let mut matched = false;
        for g in self.open_geocells.values_mut() {
            if g.asset.stream().stream_key() == stream {
                g.asset.observe_stream_tile_bytes(stream, bytes);
                matched = true;
            }
        }
        if matched && bytes > self.observed_tile_bytes {
            self.observed_tile_bytes = bytes;
        }
    }

    /// Single-logical-pyramid VRAM appetite weight (bounded to 1 pyramid
    /// regardless of how many `1°×1°` geocells are concurrently open).
    pub(in crate::layers) fn logical_appetite_weight_bytes(&self) -> u64 {
        (self.observed_tile_bytes as u64).max(1024)
    }

    pub(in crate::layers) fn observed_tile_bytes(&self) -> usize {
        self.observed_tile_bytes.max(1)
    }

    pub(in crate::layers) fn scratch_requirements(&self) -> ScratchDemand {
        if self.visible_open_count() == 0 {
            ScratchDemand::NONE
        } else {
            ScratchDemand {
                float_bands: 0,
                needs_u8_mask: false,
                rgba_targets: 1,
            }
        }
    }

    pub(in crate::layers) fn source_pixel_size_m(&self) -> Option<(f64, f64)> {
        if let Some(first) = self
            .visible_geocells
            .iter()
            .find_map(|c| self.open_geocells.get(c))
            && let Some(gsd) = first.asset.geo().source_pixel_size_m()
        {
            return Some(gsd);
        }
        Some((30.0, 30.0))
    }

    pub(in crate::layers) fn footprint(&self) -> Option<FootprintBounds> {
        None
    }

    pub(in crate::layers) fn to_summary(&self) -> DemMosaicSummary {
        let gutter_fallback = self
            .open_geocells
            .values()
            .any(|g| g.asset.meta().spec.gutter == 0);
        DemMosaicSummary {
            preset: self.preset,
            relief: ReliefSummary {
                mode: self.style.mode(),
                blend_mode: self.style.blend_mode(),
                sun_azimuth_deg: self.style.sun_azimuth_deg(),
                sun_altitude_deg: self.style.sun_altitude_deg(),
                z_factor: self.style.z_factor(),
                slope_max_deg: self.style.slope_max_deg(),
                colormap: self.style.colormap(),
                invert_colormap: self.style.invert_colormap(),
                scale: 1.0,
                offset: 0.0,
                vertical_label: Some(self.preset.vertical_label().to_owned()),
                gutter_fallback,
            },
            open_geocells: self.open_geocells.len(),
            loading_geocells: self.loading_geocells.len(),
            ocean_geocells_cached: self.negative_ocean_set.len(),
            failed_geocells: self.failed_geocells.len(),
            visible_geocells: self.visible_geocells.len(),
            too_coarse: self.too_coarse,
            max_open_geocells: MAX_OPEN_GEOCELLS,
        }
    }

    pub(in crate::layers) fn to_persist_entry(
        &self,
        title: String,
        visible: bool,
        opacity: f32,
    ) -> DemMosaicPersistEntry {
        DemMosaicPersistEntry {
            title,
            preset: self.preset,
            custom_base_url: self.custom_base_url.clone(),
            visible,
            opacity,
            relief: self.style.to_spec(),
        }
    }
}

#[cfg(test)]
#[path = "dem_mosaic_tests.rs"]
mod tests;
