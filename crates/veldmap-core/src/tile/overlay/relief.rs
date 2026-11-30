//! Analytical terrain relief geometry: per-vertex contravariant 3D ECEF
//! tangent vectors (`[T^x, T^y] = J_base (J_base^T J_base)^(-1)`) and CPU `f64`
//! elevation/slope/aspect evaluation over a 3×3 pixel neighborhood.

use glam::DVec3;

use crate::geo::{Frame, WGS84, unwind_lon_deg};

use super::grid::MAX_WARP_SEGMENTS;
use super::warp::{WarpPatch, build_warp_patch_with_geodetic};

/// Minimum squared metric norm `(m / base-px)^2` (`1 um/px` squared) below
/// which a Jacobian axis is treated as degenerate.
///
/// Kept scale-invariant relative to `1e-12` rather than a hard determinant
/// threshold so cm-scale drone DSMs (`det ~ 1e-8..1e-11`) are never falsely
/// zeroed while polar `lat = ±90 deg` `g00 -> 0` collapse is still clamped.
const MIN_METRIC_G: f64 = 1e-12;

/// Minimum relative squared sine (`det / (g00 * g11)`) below which the two
/// image axes are treated as collinear/degenerate.
const REL_DET_EPS: f64 = 1e-10;

/// Latitude threshold (degrees) above which the Jacobian switches from
/// geodetic `(dlat, dlon)` metric tangents to direct ECEF chord differences
/// so smooth polar projections (e.g. Polar Stereographic) cross `±90 deg`
/// without a longitude branch cut.
const POLAR_ECEF_FALLBACK_LAT_DEG: f64 = 89.9;

/// Minimum dimensionless gradient magnitude (`tan(slope)`) required to define
/// a meaningful downslope compass aspect.
const FLAT_GRADIENT_EPS: f64 = 1e-6;

/// CPU `f64` RTC warp-mesh patch augmented with per-vertex contravariant 3D
/// ECEF tangent vectors (`[T^x, T^y]`, units `base-px / m`) for analytical GPU
/// hillshade, slope, and aspect shading.
#[derive(Clone, Debug)]
pub struct ReliefWarpPatch {
    /// Base position, normal, origin, and winding payload.
    pub warp: WarpPatch,
    /// Row-major `(segments + 1)^2` contravariant X tangent `T^x` in
    /// `base-px / m` (zeroed at degenerate/polar singularities).
    pub tangent_x: Vec<[f32; 3]>,
    /// Row-major `(segments + 1)^2` contravariant Y tangent `T^y` in
    /// `base-px / m` (zeroed at degenerate/polar singularities).
    pub tangent_y: Vec<[f32; 3]>,
}

/// Quantitative CPU terrain sample evaluated at a single base-image pixel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainSample {
    /// Physical elevation at the center pixel (in source vertical units).
    pub elevation: f64,
    /// Terrain slope angle in degrees `[0, 90]`, or `None` if isolated/degenerate.
    pub slope_deg: Option<f64>,
    /// Downslope compass azimuth in degrees `[0, 360)` clockwise from geodetic
    /// North (`0 = N`, `90 = E`, `180 = S`, `270 = W`), or `None` if flat or
    /// undefined (e.g. exact pole).
    pub aspect_deg: Option<f64>,
}

/// Format an aspect azimuth in degrees `[0, 360)` as an 8-wind compass label
/// (`N`, `NE`, `E`, `SE`, `S`, `SW`, `W`, `NW`).
pub fn aspect_compass_label(aspect_deg: f64) -> &'static str {
    const LABELS: [&str; 8] = ["N", "NE", "E", "SE", "S", "SW", "W", "NW"];
    if !aspect_deg.is_finite() {
        return "—";
    }
    let idx = (((aspect_deg.rem_euclid(360.0) + 22.5) / 45.0).floor() as usize) & 7;
    LABELS[idx]
}

/// Evaluate the forward surface Jacobian `J_base = [dP/dx_base, dP/dy_base]`
/// (in `m / base-px`) and outward unit WGS84 normal at base-image coordinate
/// `(x_px, y_px)`.
fn forward_jacobian_and_normal(
    frame: &Frame,
    width: u32,
    height: u32,
    x_px: f64,
    y_px: f64,
) -> (DVec3, DVec3, DVec3) {
    forward_jacobian_from_center(frame, width, height, x_px, y_px, None)
}

fn forward_jacobian_from_center(
    frame: &Frame,
    width: u32,
    height: u32,
    x_px: f64,
    y_px: f64,
    cached_center: Option<(f64, f64)>,
) -> (DVec3, DVec3, DVec3) {
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    let x = x_px.clamp(0.0, w);
    let y = y_px.clamp(0.0, h);
    let hx = 0.5_f64.min(w * 0.25);
    let hy = 0.5_f64.min(h * 0.25);

    let (x_lo, x_hi) = axis_stencil(x, hx, w);
    let (y_lo, y_hi) = axis_stencil(y, hy, h);
    let span_x = x_hi - x_lo;
    let span_y = y_hi - y_lo;
    if span_x <= 0.0 || span_y <= 0.0 {
        return (DVec3::ZERO, DVec3::ZERO, DVec3::Z);
    }

    let (lat0, lon0) = cached_center
        .filter(|_| x == x_px && y == y_px)
        .unwrap_or_else(|| frame.geodetic(x / w, y / h));
    if !(lat0.is_finite() && lon0.is_finite()) {
        return (DVec3::ZERO, DVec3::ZERO, DVec3::Z);
    }

    let (lat_x0, lon_x0) = frame.geodetic(x_lo / w, y / h);
    let (lat_x1, lon_x1) = frame.geodetic(x_hi / w, y / h);
    let (lat_y0, lon_y0) = frame.geodetic(x / w, y_lo / h);
    let (lat_y1, lon_y1) = frame.geodetic(x / w, y_hi / h);

    if !(lat_x0.is_finite()
        && lon_x0.is_finite()
        && lat_x1.is_finite()
        && lon_x1.is_finite()
        && lat_y0.is_finite()
        && lon_y0.is_finite()
        && lat_y1.is_finite()
        && lon_y1.is_finite())
    {
        return (DVec3::ZERO, DVec3::ZERO, DVec3::Z);
    }

    let max_abs_lat = lat0
        .abs()
        .max(lat_x0.abs())
        .max(lat_x1.abs())
        .max(lat_y0.abs())
        .max(lat_y1.abs());
    let dlon_x_deg = unwind_lon_deg(0.0, lon_x1 - lon_x0);
    let dlon_y_deg = unwind_lon_deg(0.0, lon_y1 - lon_y0);
    let use_ecef_chord = max_abs_lat > POLAR_ECEF_FALLBACK_LAT_DEG
        || (max_abs_lat > 80.0 && (dlon_x_deg.abs() > 30.0 || dlon_y_deg.abs() > 30.0));

    if !use_ecef_chord {
        let (dp_dlat, dp_dlon, normal) = WGS84.surface_metric_tangents(lat0, lon0);
        let dlat_dx = (lat_x1 - lat_x0).to_radians() / span_x;
        let dlon_dx = dlon_x_deg.to_radians() / span_x;
        let dlat_dy = (lat_y1 - lat_y0).to_radians() / span_y;
        let dlon_dy = dlon_y_deg.to_radians() / span_y;
        let j_x = dp_dlat * dlat_dx + dp_dlon * dlon_dx;
        let j_y = dp_dlat * dlat_dy + dp_dlon * dlon_dy;
        (j_x, j_y, normal)
    } else {
        let (_, normal) = WGS84.surface_ecef_and_normal(lat0, lon0);
        let (px0, _) = WGS84.surface_ecef_and_normal(lat_x0, lon_x0);
        let (px1, _) = WGS84.surface_ecef_and_normal(lat_x1, lon_x1);
        let (py0, _) = WGS84.surface_ecef_and_normal(lat_y0, lon_y0);
        let (py1, _) = WGS84.surface_ecef_and_normal(lat_y1, lon_y1);
        let raw_jx = (px1 - px0) / span_x;
        let raw_jy = (py1 - py0) / span_y;
        let j_x = raw_jx - normal * raw_jx.dot(normal);
        let j_y = raw_jy - normal * raw_jy.dot(normal);
        (j_x, j_y, normal)
    }
}

#[inline]
fn axis_stencil(pos: f64, step: f64, limit: f64) -> (f64, f64) {
    if pos >= step && pos + step <= limit {
        (pos - step, pos + step)
    } else if pos < step {
        (0.0, (step * 2.0).min(limit))
    } else {
        ((limit - step * 2.0).max(0.0), limit)
    }
}

/// Invert a `3×2` tangent Jacobian `J = [j_x, j_y]` into its contravariant
/// dual vectors `[T^x, T^y] = J (J^T J)^(-1)` using a scale-invariant and
/// polar-safe degeneracy guard.
fn invert_jacobian_dual(j_x: DVec3, j_y: DVec3) -> (DVec3, DVec3) {
    let g00 = j_x.dot(j_x);
    let g01 = j_x.dot(j_y);
    let g11 = j_y.dot(j_y);
    let det = g00 * g11 - g01 * g01;
    if !det.is_finite()
        || g00 <= MIN_METRIC_G
        || g11 <= MIN_METRIC_G
        || det <= REL_DET_EPS * g00 * g11
    {
        return (DVec3::ZERO, DVec3::ZERO);
    }
    let inv_det = 1.0 / det;
    let t_x = (j_x * g11 - j_y * g01) * inv_det;
    let t_y = (j_y * g00 - j_x * g01) * inv_det;
    if !(t_x.is_finite() && t_y.is_finite()) {
        return (DVec3::ZERO, DVec3::ZERO);
    }
    (t_x, t_y)
}

/// Compute the contravariant 3D ECEF dual tangent vectors `[T^x, T^y]` (in
/// `base-px / m`) with respect to base-image pixels at `(x_px, y_px)`.
///
/// Returns `(DVec3::ZERO, DVec3::ZERO)` at degenerate or polar singularities.
pub fn contravariant_tangents_at(
    frame: &Frame,
    width: u32,
    height: u32,
    x_px: f64,
    y_px: f64,
) -> (DVec3, DVec3) {
    let (j_x, j_y, _) = forward_jacobian_and_normal(frame, width, height, x_px, y_px);
    invert_jacobian_dual(j_x, j_y)
}

/// Build a [`ReliefWarpPatch`] for a raster cell covering `cell_rect =
/// [x0, y0, x1, y1]` inside a `(width, height)` raster with `segments`
/// subdivisions per side.
///
/// Contravariant tangents are computed with respect to base-image pixel
/// coordinates so the 56 B vertex buffer remains invariant across clipped
/// edge cells and carrier LOD upgrades.
pub fn build_relief_warp_patch(
    frame: &Frame,
    width: u32,
    height: u32,
    cell_rect: [f64; 4],
    segments: u32,
) -> ReliefWarpPatch {
    let segs = segments.clamp(1, MAX_WARP_SEGMENTS);
    let side = (segs + 1) as usize;
    let total = side * side;
    let mut geodetic = vec![(0.0_f64, 0.0_f64); total];
    let warp =
        build_warp_patch_with_geodetic(frame, width, height, cell_rect, segs, Some(&mut geodetic));
    let mut tangent_x = Vec::with_capacity(total);
    let mut tangent_y = Vec::with_capacity(total);

    let denom = f64::from(segs);
    let along = |from: f64, to: f64, step: usize| {
        if step == 0 {
            from
        } else if step + 1 == side {
            to
        } else {
            from + (to - from) * (step as f64 / denom)
        }
    };

    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    let hx = 0.5_f64.min(w * 0.25);
    let hy = 0.5_f64.min(h * 0.25);
    let cell_in_bounds = (0.0..=w).contains(&cell_rect[0])
        && (0.0..=w).contains(&cell_rect[2])
        && (0.0..=h).contains(&cell_rect[1])
        && (0.0..=h).contains(&cell_rect[3]);

    if frame.axial() && cell_in_bounds {
        if let Some((dlon_dx_rad, dlat_dy_base_rad, scale_cos)) =
            frame.axial_1d_deriv_params(width, height)
        {
            let max_patch_abs_lat = geodetic[0].0.abs().max(geodetic[(side - 1) * side].0.abs());
            let max_dlat_deg = (2.0 * hy * dlat_dy_base_rad.abs()).to_degrees();
            let max_dlon_deg = (2.0 * hx * dlon_dx_rad.abs()).to_degrees();
            if max_patch_abs_lat + max_dlat_deg <= 80.0 && max_dlon_deg <= 30.0 {
                for &(lat0, lon0) in &geodetic {
                    if !(lat0.is_finite() && lon0.is_finite()) {
                        tangent_x.push([0.0; 3]);
                        tangent_y.push([0.0; 3]);
                        continue;
                    }
                    let (dp_dlat, dp_dlon, _) = WGS84.surface_metric_tangents(lat0, lon0);
                    let dlat_dy = if scale_cos {
                        dlat_dy_base_rad * lat0.to_radians().cos()
                    } else {
                        dlat_dy_base_rad
                    };
                    let j_x = dp_dlon * dlon_dx_rad;
                    let j_y = dp_dlat * dlat_dy;
                    let (tx, ty) = invert_jacobian_dual(j_x, j_y);
                    tangent_x.push(tx.as_vec3().to_array());
                    tangent_y.push(ty.as_vec3().to_array());
                }
                return ReliefWarpPatch {
                    warp,
                    tangent_x,
                    tangent_y,
                };
            }
        }

        // Axial 1D stencil fallback: preserves exact POLAR_ECEF_FALLBACK_LAT_DEG (89.9°)
        // and >80° / >30° ECEF chord path as well as axial TieGrids using O(side)
        // Frame::geodetic calls.
        const MAX_STACK_SIDE: usize = MAX_WARP_SEGMENTS as usize + 1;
        debug_assert!(side <= MAX_STACK_SIDE);
        let mut lat_y0 = [0.0_f64; MAX_STACK_SIDE];
        let mut lat_y1 = [0.0_f64; MAX_STACK_SIDE];
        let mut span_y = [0.0_f64; MAX_STACK_SIDE];
        let mut lon_x0 = [0.0_f64; MAX_STACK_SIDE];
        let mut lon_x1 = [0.0_f64; MAX_STACK_SIDE];
        let mut span_x = [0.0_f64; MAX_STACK_SIDE];

        for row in 0..side {
            let y = along(cell_rect[1], cell_rect[3], row);
            let (y_lo, y_hi) = axis_stencil(y, hy, h);
            lat_y0[row] = frame.geodetic(0.5, y_lo / h).0;
            lat_y1[row] = frame.geodetic(0.5, y_hi / h).0;
            span_y[row] = y_hi - y_lo;
        }
        for col in 0..side {
            let x = along(cell_rect[0], cell_rect[2], col);
            let (x_lo, x_hi) = axis_stencil(x, hx, w);
            lon_x0[col] = frame.geodetic(x_lo / w, 0.5).1;
            lon_x1[col] = frame.geodetic(x_hi / w, 0.5).1;
            span_x[col] = x_hi - x_lo;
        }

        for row in 0..side {
            let ly0 = lat_y0[row];
            let ly1 = lat_y1[row];
            let sy = span_y[row];
            for col in 0..side {
                let (lat0, lon0) = geodetic[row * side + col];
                let lx0 = lon_x0[col];
                let lx1 = lon_x1[col];
                let sx = span_x[col];
                if sx <= 0.0
                    || sy <= 0.0
                    || !(lat0.is_finite()
                        && lon0.is_finite()
                        && lx0.is_finite()
                        && lx1.is_finite()
                        && ly0.is_finite()
                        && ly1.is_finite())
                {
                    tangent_x.push([0.0; 3]);
                    tangent_y.push([0.0; 3]);
                    continue;
                }
                let max_abs_lat = lat0.abs().max(ly0.abs()).max(ly1.abs());
                let dlon_x_deg = unwind_lon_deg(0.0, lx1 - lx0);
                let use_ecef_chord = max_abs_lat > POLAR_ECEF_FALLBACK_LAT_DEG
                    || (max_abs_lat > 80.0 && dlon_x_deg.abs() > 30.0);
                let (j_x, j_y) = if !use_ecef_chord {
                    let (dp_dlat, dp_dlon, _) = WGS84.surface_metric_tangents(lat0, lon0);
                    (
                        dp_dlon * (dlon_x_deg.to_radians() / sx),
                        dp_dlat * ((ly1 - ly0).to_radians() / sy),
                    )
                } else {
                    let (_, normal) = WGS84.surface_ecef_and_normal(lat0, lon0);
                    let (px0, _) = WGS84.surface_ecef_and_normal(lat0, lx0);
                    let (px1, _) = WGS84.surface_ecef_and_normal(lat0, lx1);
                    let (py0, _) = WGS84.surface_ecef_and_normal(ly0, lon0);
                    let (py1, _) = WGS84.surface_ecef_and_normal(ly1, lon0);
                    let raw_jx = (px1 - px0) / sx;
                    let raw_jy = (py1 - py0) / sy;
                    (
                        raw_jx - normal * raw_jx.dot(normal),
                        raw_jy - normal * raw_jy.dot(normal),
                    )
                };
                let (tx, ty) = invert_jacobian_dual(j_x, j_y);
                tangent_x.push(tx.as_vec3().to_array());
                tangent_y.push(ty.as_vec3().to_array());
            }
        }
    } else {
        for row in 0..side {
            let y_px = along(cell_rect[1], cell_rect[3], row);
            for col in 0..side {
                let x_px = along(cell_rect[0], cell_rect[2], col);
                let idx = row * side + col;
                let (j_x, j_y, _) = forward_jacobian_from_center(
                    frame,
                    width,
                    height,
                    x_px,
                    y_px,
                    Some(geodetic[idx]),
                );
                let (tx, ty) = invert_jacobian_dual(j_x, j_y);
                tangent_x.push(tx.as_vec3().to_array());
                tangent_y.push(ty.as_vec3().to_array());
            }
        }
    }

    ReliefWarpPatch {
        warp,
        tangent_x,
        tangent_y,
    }
}

#[inline]
fn finite_opt(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite())
}

/// Convert a vertical unit string (from GeoTIFF `VerticalUnitsGeoKey` `4099`,
/// `VerticalCSTypeGeoKey` `4096`, `GDAL_METADATA UNITTYPE`, or STAC
/// `raster:bands[].unit`) into its exact scale factor to metres (`m / unit`).
///
/// Returns `None` for empty or unrecognized unit labels (callers fall back to
/// `1.0`).
pub fn vertical_unit_to_metres(unit: &str) -> Option<f64> {
    let norm = unit.trim().to_ascii_lowercase();
    match norm.as_str() {
        "m" | "meter" | "meters" | "metre" | "metres" | "linear_meter" | "linear_metre" => {
            Some(1.0)
        }
        "ft" | "foot" | "feet" | "int ft" | "international foot" | "international feet"
        | "linear_foot" => Some(0.3048),
        "us ft"
        | "us_ft"
        | "us-ft"
        | "ft_us"
        | "ft-us"
        | "ftus"
        | "foot_us"
        | "us_survey_foot"
        | "us_survey_feet"
        | "us survey foot"
        | "us survey feet"
        | "u.s. survey foot"
        | "linear_foot_us_survey" => Some(1200.0 / 3937.0),
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" | "linear_kilometer"
        | "linear_kilometre" => Some(1000.0),
        "cm" | "centimeter" | "centimeters" | "centimetre" | "centimetres" => Some(0.01),
        "mm" | "millimeter" | "millimeters" | "millimetre" | "millimetres" => Some(0.001),
        _ => None,
    }
}

/// Evaluate quantitative elevation (in source vertical units), metre-normalized
/// slope (degrees), and downslope compass aspect (degrees clockwise from
/// geodetic North) at base-image pixel `(px, py)` from a `3×3` physical
/// elevation neighborhood (`window[dy + 1][dx + 1]`).
///
/// `z_to_metres` converts vertical elevation units into metres before computing
/// `dz/dx` and `dz/dy` so non-metre DEMs (e.g. `ft NAVD88`, `US ft`) produce
/// exact physical slopes while keeping [`TerrainSample::elevation`] in the
/// raster's native physical units.
///
/// Uses Horn's `3×3` weighted gradient when all 8 outer neighbors are valid,
/// and falls back cleanly to cardinal central / one-sided differences when any
/// neighbor is `None` (NoData or raster boundary).
pub fn sample_terrain_from_3x3(
    frame: &Frame,
    width: u32,
    height: u32,
    px: u32,
    py: u32,
    window: [[Option<f64>; 3]; 3],
    z_to_metres: f64,
) -> Option<TerrainSample> {
    let center = finite_opt(window[1][1])?;
    let z_scale = if z_to_metres.is_finite() && z_to_metres > 0.0 {
        z_to_metres
    } else {
        1.0
    };
    let x_px = f64::from(px) + 0.5;
    let y_px = f64::from(py) + 0.5;

    let (j_x, j_y, normal) = forward_jacobian_and_normal(frame, width, height, x_px, y_px);
    let (t_x, t_y) = invert_jacobian_dual(j_x, j_y);
    if t_x == DVec3::ZERO && t_y == DVec3::ZERO {
        return Some(TerrainSample {
            elevation: center,
            slope_deg: None,
            aspect_deg: None,
        });
    }

    let z00 = finite_opt(window[0][0]);
    let z01 = finite_opt(window[0][1]);
    let z02 = finite_opt(window[0][2]);
    let z10 = finite_opt(window[1][0]);
    let z12 = finite_opt(window[1][2]);
    let z20 = finite_opt(window[2][0]);
    let z21 = finite_opt(window[2][1]);
    let z22 = finite_opt(window[2][2]);

    let (dz_dx, dz_dy) = match (z00, z01, z02, z10, z12, z20, z21, z22) {
        (Some(a), Some(b), Some(c), Some(d), Some(f), Some(g), Some(h), Some(i)) => (
            ((c + 2.0 * f + i) - (a + 2.0 * d + g)) / 8.0,
            ((g + 2.0 * h + i) - (a + 2.0 * b + c)) / 8.0,
        ),
        _ => {
            let dx = match (z10, z12) {
                (Some(l), Some(r)) => Some((r - l) * 0.5),
                (None, Some(r)) => Some(r - center),
                (Some(l), None) => Some(center - l),
                (None, None) => None,
            };
            let dy = match (z01, z21) {
                (Some(u), Some(d)) => Some((d - u) * 0.5),
                (None, Some(d)) => Some(d - center),
                (Some(u), None) => Some(center - u),
                (None, None) => None,
            };
            match (dx, dy) {
                (None, None) => {
                    return Some(TerrainSample {
                        elevation: center,
                        slope_deg: None,
                        aspect_deg: None,
                    });
                }
                (dx_opt, dy_opt) => (dx_opt.unwrap_or(0.0), dy_opt.unwrap_or(0.0)),
            }
        }
    };

    let raw_grad = t_x * (dz_dx * z_scale) + t_y * (dz_dy * z_scale);
    let grad = raw_grad - normal * raw_grad.dot(normal);
    let grad_mag = grad.length();
    if !grad_mag.is_finite() {
        return Some(TerrainSample {
            elevation: center,
            slope_deg: None,
            aspect_deg: None,
        });
    }

    let slope_deg = grad_mag.atan().to_degrees();
    let east_raw = DVec3::new(-normal.y, normal.x, 0.0);
    let east_len_sq = east_raw.length_squared();
    let aspect_deg = if grad_mag >= FLAT_GRADIENT_EPS && east_len_sq > 1e-12 {
        let e_east = east_raw / east_len_sq.sqrt();
        let e_north = normal.cross(e_east).normalize();
        let down_east = (-grad).dot(e_east);
        let down_north = (-grad).dot(e_north);
        let deg = down_east.atan2(down_north).to_degrees().rem_euclid(360.0);
        Some(if deg >= 360.0 { 0.0 } else { deg })
    } else {
        None
    };

    Some(TerrainSample {
        elevation: center,
        slope_deg: Some(slope_deg),
        aspect_deg,
    })
}

#[cfg(test)]
#[path = "relief_tests.rs"]
mod tests;
