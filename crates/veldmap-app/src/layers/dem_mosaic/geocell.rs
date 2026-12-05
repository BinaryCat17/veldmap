//! Deterministic `1°×1°` WGS84 geocell addressing, COP-DEM GLO-30 URL
//! formatting, half-open `PixelIsPoint` seam ownership, and camera-frustum
//! visible geocell resolution.

use std::collections::HashSet;

use veldmap_core::geo::{Ball, Camera, CullFrustum, WGS84};
use veldmap_core::glam::{DMat4, DVec3, DVec4};

/// Detailed-tier visible geocell cap: full-resolution pyramid selection stays
/// active up to this many visible `1°×1°` geocells.
pub(crate) const MAX_VISIBLE_GEOCELLS: usize = 16;

/// Detailed-tier ground resolution threshold (`m/px`) above which COP-DEM
/// steps down to the coarse regional overview tier (`level >= 3`).
pub(crate) const MAX_DEM_MOSAIC_LOAD_MPP: f64 = 650.0;

/// Detailed-tier exit hysteresis ground resolution threshold (`m/px`) when
/// already streaming in `Detailed` tier so zooming around 650 m/px never flickers.
pub(crate) const MAX_DEM_MOSAIC_DETAILED_EXIT_MPP: f64 = 715.0;

/// Detailed-tier exit hysteresis geocell cap (`<= 18` geocells) when already
/// streaming in `Detailed` tier.
pub(crate) const MAX_DEM_MOSAIC_DETAILED_EXIT_GEOCELLS: usize = 18;

/// Regional overview tier entry threshold (`m/px`): keeps mountain ranges and
/// terrain relief crisp at regional (~500 km) altitudes using coarse overviews.
pub(crate) const MAX_DEM_MOSAIC_REGIONAL_MPP: f64 = 1_500.0;

/// Regional overview tier hysteresis exit threshold (`m/px`) when already
/// actively streaming so zooming right around 1,500 m/px never flickers.
pub(crate) const MAX_DEM_MOSAIC_REGIONAL_EXIT_MPP: f64 = 1_650.0;

/// Regional overview tier entry geocell cap (`<= 64` geocells so wide-aspect
/// 500 km regional views such as `1280×800` / `1920×1200` at 45°N stream
/// cleanly without tripping `TooCoarse`).
pub(crate) const MAX_DEM_MOSAIC_REGIONAL_GEOCELLS: usize = 64;

/// Regional overview tier hysteresis exit geocell cap (`<= 72` geocells) when
/// already actively streaming.
pub(crate) const MAX_DEM_MOSAIC_REGIONAL_EXIT_GEOCELLS: usize = 72;

/// Minimum pyramid level enforced during `RegionalOverview` streaming when
/// `visible_geocells <= 36` so regional views fetch only coarse COG overviews
/// (`level >= 3`).
const REGIONAL_OVERVIEW_MIN_LEVEL: u8 = 3;

/// Visible geocell count above which `RegionalOverview` steps down one extra
/// pyramid level (`level >= 4`) so wide 37..=72 geocell regional views keep
/// VRAM `<= 40–60 MiB`.
const REGIONAL_WIDE_OVERVIEW_GEOCELLS: usize = 36;

/// Minimum pyramid level enforced during wide `RegionalOverview` streaming
/// (`visible_geocells > 36`).
const REGIONAL_WIDE_OVERVIEW_MIN_LEVEL: u8 = 4;

/// Minimum pyramid level enforced for a DEM mosaic LOD tier and visible
/// geocell count:
/// - `Detailed` / `TooCoarse`: `0` (full native 30 m pyramid)
/// - `RegionalOverview` (`<= 36` visible geocells): `3`
/// - `RegionalOverview` (`> 36` visible geocells): `4` (bounding wide regional
///   views to `<= 40–60 MiB` VRAM).
pub(crate) const fn min_pyramid_level_for_tier(
    tier: DemMosaicLodTier,
    visible_geocells: usize,
) -> u8 {
    match tier {
        DemMosaicLodTier::RegionalOverview => {
            if visible_geocells > REGIONAL_WIDE_OVERVIEW_GEOCELLS {
                REGIONAL_WIDE_OVERVIEW_MIN_LEVEL
            } else {
                REGIONAL_OVERVIEW_MIN_LEVEL
            }
        }
        DemMosaicLodTier::Detailed | DemMosaicLodTier::TooCoarse => 0,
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

    /// Tight viewport intersection test for a `1°×1°` geocell: unconditionally
    /// admits the geocell containing `(center_lat, center_lon)`, rejects cells
    /// whose projected 3×3 surface grid plus antimeridian-safe clamped closest
    /// point to `(center_lat, center_lon)` lies completely outside `[-1, 1]^2`
    /// NDC (avoiding the ~70 km conservative sphere overshoot of
    /// [`Self::bounding_ball`] that otherwise pulls an entire off-screen border
    /// ring of geocells), while falling back conservatively to
    /// `frustum.admits(&self.bounding_ball())` whenever any sample falls near
    /// or behind the camera plane.
    pub(crate) fn intersects_viewport(
        self,
        vp: &DMat4,
        eye: DVec3,
        frustum: &CullFrustum,
        center_lat: f64,
        center_lon: f64,
    ) -> bool {
        let (s, w, n, e) = self.bounds_deg();
        let mlat = 0.5 * (s + n);
        let mlon = 0.5 * (w + e);
        let has_finite_center = center_lat.is_finite() && center_lon.is_finite();
        let dlon_from_mid = if has_finite_center {
            (center_lon - mlon + 540.0).rem_euclid(360.0) - 180.0
        } else {
            0.0
        };
        if has_finite_center && center_lat >= s && center_lat <= n && dlon_from_mid.abs() <= 0.5 {
            return true;
        }
        if !frustum.admits(&self.bounding_ball()) {
            return false;
        }
        let closest_sample = if has_finite_center {
            (
                center_lat.clamp(s, n),
                mlon + dlon_from_mid.clamp(-0.5, 0.5),
            )
        } else {
            (mlat, mlon)
        };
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
            closest_sample,
        ];
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut any_front = false;
        for (lat, lon) in samples {
            let (p, normal) = WGS84.surface_ecef_and_normal(lat, lon);
            let rel = p - eye;
            if normal.dot(-rel) > 0.0 {
                any_front = true;
            }
            let clip = *vp * DVec4::new(rel.x, rel.y, rel.z, 1.0);
            if !clip.w.is_finite() || clip.w <= 1e-3 {
                // Straddles near plane (very close zoom) -> trust frustum ball.
                return true;
            }
            let inv_w = 1.0 / clip.w;
            let nx = clip.x * inv_w;
            let ny = clip.y * inv_w;
            min_x = min_x.min(nx);
            max_x = max_x.max(nx);
            min_y = min_y.min(ny);
            max_y = max_y.max(ny);
        }
        any_front && max_x >= -1.0 && min_x <= 1.0 && max_y >= -1.0 && min_y <= 1.0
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

        let w_wrapped = ((west + 180.0).rem_euclid(360.0)) - 180.0;
        let lon_start = w_wrapped.floor() as i32;
        let lon_end = if lon_span <= 0.0 {
            lon_start
        } else if lon_span >= 360.0 - 1e-9 {
            lon_start + 359
        } else {
            let e_unwound = w_wrapped + lon_span;
            let e_adj = if (e_unwound - e_unwound.floor()).abs() <= 1e-12 {
                (e_unwound.floor() as i32) - 1
            } else {
                e_unwound.floor() as i32
            };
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

/// Total number of `1°×1°` WGS84 geocells covering the entire planet
/// (`lat_deg ∈ -90..=89`, `lon_deg ∈ -180..=179`).
const TOTAL_PLANET_GEOCELLS: usize = 180 * 360;

/// Number of `u64` words required to store one bit per `1°×1°` geocell
/// (`ceil(64_800 / 64) = 1_013` words = `8,104` bytes).
const GEOCELL_BITSET_WORDS: usize = TOTAL_PLANET_GEOCELLS.div_ceil(64);

/// Runtime-populated full-planet `180×360` geocell membership bitset
/// (`8,104` B heap-allocated, zero eviction, `O(1)` lookup/insert/len).
///
/// Populated lazily from HTTP `404` responses rather than a hardcoded static
/// mask so custom COP-DEM mirrors and synthetic mock servers retain exact
/// per-endpoint ocean/absence semantics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GeocellBitset {
    words: Box<[u64]>,
    count: usize,
}

impl Default for GeocellBitset {
    fn default() -> Self {
        Self::new()
    }
}

impl GeocellBitset {
    /// Create an empty full-planet geocell bitset (`8,104` B heap allocation).
    pub(crate) fn new() -> Self {
        Self {
            words: vec![0u64; GEOCELL_BITSET_WORDS].into_boxed_slice(),
            count: 0,
        }
    }

    #[inline]
    fn bit_pos(coord: GeocellCoord) -> Option<(usize, u64)> {
        if !(-90..=89).contains(&coord.lat_deg) || !(-180..=179).contains(&coord.lon_deg) {
            return None;
        }
        let lat_idx = (i32::from(coord.lat_deg) + 90) as usize;
        let lon_idx = (i32::from(coord.lon_deg) + 180) as usize;
        let bit = lat_idx * 360 + lon_idx;
        Some((bit >> 6, 1u64 << (bit & 63)))
    }

    /// Return whether `coord` is present in the bitset (`O(1)`).
    #[inline]
    pub(crate) fn contains(&self, coord: &GeocellCoord) -> bool {
        let Some((word, mask)) = Self::bit_pos(*coord) else {
            return false;
        };
        (self.words[word] & mask) != 0
    }

    /// Insert `coord` into the bitset; returns `true` if it was newly inserted.
    #[inline]
    pub(crate) fn insert(&mut self, coord: GeocellCoord) -> bool {
        let Some((word, mask)) = Self::bit_pos(coord) else {
            return false;
        };
        let slot = &mut self.words[word];
        if (*slot & mask) != 0 {
            return false;
        }
        *slot |= mask;
        self.count += 1;
        true
    }

    /// Number of marked geocells (`O(1)`).
    #[inline]
    pub(crate) const fn len(&self) -> usize {
        self.count
    }
}

/// Active streaming detail tier resolved for the current camera frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DemMosaicLodTier {
    /// Full-resolution 30 m streaming (`<= 650 m/px` and `<= 16` geocells,
    /// with exit hysteresis up to `715 m/px` / `18` geocells).
    Detailed,
    /// Coarse overview-only regional tier (`650..=1,500 m/px` or `17..=64`
    /// geocells, with exit hysteresis up to `1,650 m/px` / `72` geocells),
    /// clamping pyramid selection to `level >= 3` (`level >= 4` when
    /// `visible_geocells > 36`).
    RegionalOverview,
    /// Zoomed out past the regional cutoff; pause streaming and hide colorbar.
    #[default]
    TooCoarse,
}

/// Result of resolving visible `1°×1°` geocells for the current camera frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VisibleGeocellQuery {
    /// Camera is zoomed out past the regional cutoff (`viewport_mpp` or
    /// visible geocell count exceeds budget); pause new opens until zoomed in.
    TooCoarse,
    /// Deterministic list of visible geocells sorted closest-to-camera-center
    /// first, tagged with the active detail tier (`Detailed` vs `RegionalOverview`).
    Geocells {
        coords: Vec<GeocellCoord>,
        tier: DemMosaicLodTier,
    },
}

/// Resolve all `1°×1°` geocells visible in the current camera frustum using
/// cold entry thresholds (`prev_tier = DemMosaicLodTier::TooCoarse`).
#[cfg(test)]
pub(crate) fn visible_geocells_for_camera(
    camera: &Camera,
    frustum: &CullFrustum,
    viewport_mpp: f64,
    width_px: u32,
    height_px: u32,
) -> VisibleGeocellQuery {
    visible_geocells_for_camera_with_hysteresis(
        camera,
        frustum,
        viewport_mpp,
        width_px,
        height_px,
        DemMosaicLodTier::TooCoarse,
    )
}

/// Resolve all `1°×1°` geocells visible in the current camera frustum with
/// two-band hysteresis driven by `prev_tier`:
/// - `Detailed -> RegionalOverview` exit extends from `650 m/px` / `16`
///   geocells to `715 m/px` / `18` geocells;
/// - active -> `TooCoarse` exit extends from `1,500 m/px` / `64` geocells to
///   `1,650 m/px` / `72` geocells.
///
/// Results are sorted closest-to-center first.
pub(crate) fn visible_geocells_for_camera_with_hysteresis(
    camera: &Camera,
    frustum: &CullFrustum,
    viewport_mpp: f64,
    width_px: u32,
    height_px: u32,
    prev_tier: DemMosaicLodTier,
) -> VisibleGeocellQuery {
    let was_active = !matches!(prev_tier, DemMosaicLodTier::TooCoarse);
    let max_mpp = if was_active {
        MAX_DEM_MOSAIC_REGIONAL_EXIT_MPP
    } else {
        MAX_DEM_MOSAIC_REGIONAL_MPP
    };
    let max_cells = if was_active {
        MAX_DEM_MOSAIC_REGIONAL_EXIT_GEOCELLS
    } else {
        MAX_DEM_MOSAIC_REGIONAL_GEOCELLS
    };
    if !viewport_mpp.is_finite() || viewport_mpp > max_mpp {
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
    let mut probe_hits = HashSet::new();
    if let Some(center_cell) = GeocellCoord::from_lat_lon(center_lat, center_lon) {
        probe_hits.insert(center_cell);
    }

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
                if let Some(cell) = GeocellCoord::from_lat_lon(lat, lon) {
                    probe_hits.insert(cell);
                }
            } else {
                missed_any = true;
            }
        }
    }
    if missed_any {
        return VisibleGeocellQuery::TooCoarse;
    }

    // Small sagitta margin (~2.2 km, >8x geodesic chord bow across 5×5 edge
    // probes) without needlessly pulling extra off-screen degree rows/cols.
    let pad = 0.02;
    let lat_lo = (min_lat - pad).clamp(-90.0, 90.0);
    let lat_hi = (max_lat + pad).clamp(-90.0, 90.0);
    let lon_span = (max_dlon - min_dlon) + 2.0 * pad;
    if (lat_hi - lat_lo) > 16.0 || lon_span > 32.0 {
        return VisibleGeocellQuery::TooCoarse;
    }

    let lat_min_i = (lat_lo.floor() as i32).clamp(-90, 89);
    let lat_max_i = (lat_hi.floor() as i32).clamp(lat_min_i, 89);
    let lon_start = (center_lon + min_dlon - pad).floor() as i32;
    let lon_end = (center_lon + max_dlon + pad).floor() as i32;
    let wrap_lon_i = |v: i32| -> i16 { ((v + 180).rem_euclid(360) - 180) as i16 };

    let vp = camera.view_projection(aspect);
    let eye = camera.eye_ecef();
    let mut seen = HashSet::new();
    let mut visible = Vec::new();
    for lat_i in lat_min_i..=lat_max_i {
        for lon_raw in lon_start..=lon_end {
            let coord = GeocellCoord {
                lat_deg: lat_i as i16,
                lon_deg: wrap_lon_i(lon_raw),
            };
            if seen.insert(coord)
                && (probe_hits.contains(&coord)
                    || coord.intersects_viewport(&vp, eye, frustum, center_lat, center_lon))
            {
                visible.push(coord);
                if visible.len() > max_cells {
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

    let (detailed_mpp, detailed_cells) = if matches!(prev_tier, DemMosaicLodTier::Detailed) {
        (
            MAX_DEM_MOSAIC_DETAILED_EXIT_MPP,
            MAX_DEM_MOSAIC_DETAILED_EXIT_GEOCELLS,
        )
    } else {
        (MAX_DEM_MOSAIC_LOAD_MPP, MAX_VISIBLE_GEOCELLS)
    };
    let tier = if viewport_mpp <= detailed_mpp && visible.len() <= detailed_cells {
        DemMosaicLodTier::Detailed
    } else {
        DemMosaicLodTier::RegionalOverview
    };

    VisibleGeocellQuery::Geocells {
        coords: visible,
        tier,
    }
}
