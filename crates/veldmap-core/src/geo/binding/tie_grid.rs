//! Rectangular tie-point lattice (`Tie`, `TieGrid`) mapping normalized raster
//! fractions `(fx, fy)` onto WGS84 `(lat_deg, lon_deg)` with continuous
//! neighbor-chain longitude unwinding and forward/inverse interpolation.

use super::super::geodesy;

/// Tolerance for clustering tie-point raster fractions onto shared grid lines.
const SAME_LINE: f64 = 1e-6;

/// A node of a georeferenced tie-point lattice: normalized raster fractions in
/// `[0, 1]` paired with WGS84 geodetic coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tie {
    pub fx: f64,
    pub fy: f64,
    pub lat: f64,
    pub lon: f64,
}

/// Rectangular tie-point lattice mapping normalized raster fractions `(fx, fy)`
/// to WGS84 `(lat_deg, lon_deg)` with continuous neighbor-chain longitude
/// unwinding.
#[derive(Clone, Debug, PartialEq)]
pub struct TieGrid {
    xs: Vec<f64>,
    ys: Vec<f64>,
    nodes: Vec<(f64, f64)>,
    axial: bool,
    axial_lats: Vec<f64>,
    axial_lons: Vec<f64>,
    widest_row_m: f64,
    widest_col_m: f64,
}

fn line_index(axis: &[f64], at: f64) -> Option<usize> {
    let index = axis.partition_point(|line| *line < at - SAME_LINE);
    axis.get(index)
        .filter(|line| (**line - at).abs() <= SAME_LINE)
        .map(|_| index)
}

/// Sampled pixel-space geographic tie point produced by
/// [`TieGrid::sample_geographic_affine_pixels`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PixelGeoSample {
    pub px: f64,
    pub py: f64,
    pub lat: f64,
    pub lon: f64,
}

/// Handling of 1-pixel axes in [`TieGrid::sample_geographic_affine_pixels`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SingletonAxisPolicy {
    /// Snap tiny IEEE-754 overshoot within `1e-6°` of `±90°`/`±360°` without
    /// pre-validating or clamping 1-pixel axes.
    SnapBounds,
    /// Validate outer corners with widened 1-pixel tolerances and clamp 1-pixel
    /// axis coordinates to `±90°`/`±360°`.
    ValidateAndClamp,
}

fn corners_within_singleton_limits(
    pixel_affine: [f64; 6],
    width: u32,
    height: u32,
    bounds: ((f64, f64), (f64, f64)),
    eval: impl Fn(f64, f64) -> (f64, f64),
) -> bool {
    const EPS_DEG: f64 = 1e-6;
    let ((px0, px1), (py0, py1)) = bounds;
    let corners = [
        eval(px0, py0),
        eval(px1, py0),
        eval(px0, py1),
        eval(px1, py1),
    ];
    let lat_limit = if height > 1 {
        90.0 + EPS_DEG
    } else {
        90.0 + ((pixel_affine[3].abs() + pixel_affine[4].abs()) * 0.501).clamp(EPS_DEG, 2.0)
    };
    let lon_limit = if width > 1 {
        360.0 + EPS_DEG
    } else {
        360.0 + ((pixel_affine[0].abs() + pixel_affine[1].abs()) * 0.501).clamp(EPS_DEG, 2.0)
    };
    corners.iter().all(|(lat, lon)| {
        lat.is_finite() && lon.is_finite() && lat.abs() <= lat_limit && lon.abs() <= lon_limit
    })
}

impl TieGrid {
    /// Recover a normalized fraction-space geographic affine `[a0, a1, a2, a3, a4, a5]`
    /// (`lon = a0*fx + a1*fy + a2`, `lat = a3*fx + a4*fy + a5`) from any `>= 2 × 2`
    /// rectangular tie grid whose nodes all lie on a single non-degenerate
    /// affine plane within `1e-6` degrees.
    pub(super) fn recover_fraction_affine(&self) -> Option<[f64; 6]> {
        let cols = self.xs.len();
        let rows = self.ys.len();
        if cols < 2 || rows < 2 || self.nodes.len() != cols.checked_mul(rows)? {
            return None;
        }
        let fx0 = self.xs[0];
        let fx1 = self.xs[cols - 1];
        let fy0 = self.ys[0];
        let fy1 = self.ys[rows - 1];
        let dfx = fx1 - fx0;
        let dfy = fy1 - fy0;
        if dfx.abs() < 1e-12 || dfy.abs() < 1e-12 {
            return None;
        }
        let (lat00, lon00) = self.nodes[0];
        let (lat10, lon10) = self.nodes[cols - 1];
        let (lat01, lon01) = self.nodes[(rows - 1) * cols];

        let dlon_dfx = (lon10 - lon00) / dfx;
        let dlon_dfy = (lon01 - lon00) / dfy;
        let dlat_dfx = (lat10 - lat00) / dfx;
        let dlat_dfy = (lat01 - lat00) / dfy;
        let lon0 = lon00 - dlon_dfx * fx0 - dlon_dfy * fy0;
        let lat0 = lat00 - dlat_dfx * fx0 - dlat_dfy * fy0;

        // Verify every node in the lattice (including the far corner and any
        // interior subdivided nodes) matches the candidate affine within 1e-6 deg.
        for (r, &fy) in self.ys.iter().enumerate() {
            for (c, &fx) in self.xs.iter().enumerate() {
                let (lat, lon) = self.nodes[r * cols + c];
                let expected_lon = dlon_dfx * fx + dlon_dfy * fy + lon0;
                let expected_lat = dlat_dfx * fx + dlat_dfy * fy + lat0;
                if (lat - expected_lat).abs() > 1e-6 || (lon - expected_lon).abs() > 1e-6 {
                    return None;
                }
            }
        }

        let affine = [dlon_dfx, dlon_dfy, lon0, dlat_dfx, dlat_dfy, lat0];
        let det = affine[0] * affine[4] - affine[1] * affine[3];
        (affine.iter().all(|v| v.is_finite()) && det.is_finite() && det.abs() >= 1e-18)
            .then_some(affine)
    }

    /// Recover an exact pixel-space geographic affine `[a0, a1, a2, a3, a4, a5]`
    /// (`lon = a0*i + a1*j + a2`, `lat = a3*i + a4*j + a5`) from any `>= 2 × 2`
    /// rectangular tie grid whose nodes all lie on a single non-degenerate
    /// affine plane within `1e-6` degrees.
    ///
    /// This recovers exact affines for subdivided global / `> 170°`-wide
    /// geographic GeoTIFFs while still returning `None` for genuinely
    /// curvilinear tie-point lattices.
    pub fn recover_pixel_affine(&self, width: u32, height: u32) -> Option<[f64; 6]> {
        if width == 0 || height == 0 {
            return None;
        }
        let frac = self.recover_fraction_affine()?;
        let w = f64::from(width);
        let h = f64::from(height);
        let affine = [
            frac[0] / w,
            frac[1] / h,
            frac[2],
            frac[3] / w,
            frac[4] / h,
            frac[5],
        ];
        let det = affine[0] * affine[4] - affine[1] * affine[3];
        (affine.iter().all(|v| v.is_finite()) && det.is_finite() && det != 0.0).then_some(affine)
    }

    /// Assemble a rectangular tie-point grid from `ties`.
    ///
    /// Returns `None` if the points do not form a complete `>= 2 x 2` lattice,
    /// contain non-finite coordinates, or degenerate into a zero-width/height
    /// line on Earth.
    pub fn new(ties: &[Tie]) -> Option<Self> {
        if ties.len() < 4
            || ties.iter().any(|t| {
                !(t.fx.is_finite()
                    && t.fy.is_finite()
                    && t.lat.is_finite()
                    && t.lon.is_finite()
                    && (-90.0..=90.0).contains(&t.lat))
            })
        {
            return None;
        }
        let build_axis = |mut values: Vec<f64>| {
            values.sort_by(f64::total_cmp);
            values.dedup_by(|here, before| (*here - *before).abs() <= SAME_LINE);
            values
        };
        let xs = build_axis(ties.iter().map(|t| t.fx).collect());
        let ys = build_axis(ties.iter().map(|t| t.fy).collect());
        if xs.len() < 2 || ys.len() < 2 || xs.len().checked_mul(ys.len()) != Some(ties.len()) {
            return None;
        }

        let mut nodes = vec![None; ties.len()];
        for tie in ties {
            let col = line_index(&xs, tie.fx)?;
            let row = line_index(&ys, tie.fy)?;
            nodes[row * xs.len() + col] = Some((tie.lat, tie.lon));
        }
        let nodes: Vec<(f64, f64)> = nodes.into_iter().collect::<Option<_>>()?;
        let mut grid = Self {
            xs,
            ys,
            nodes,
            axial: false,
            axial_lats: Vec::new(),
            axial_lons: Vec::new(),
            widest_row_m: 0.0,
            widest_col_m: 0.0,
        };
        grid.unwind();
        grid.axial = grid.compute_axial();
        if grid.axial {
            let across = grid.xs.len();
            grid.axial_lats = (0..grid.ys.len())
                .map(|row| grid.nodes[row * across].0)
                .collect();
            grid.axial_lons = (0..across).map(|col| grid.nodes[col].1).collect();
        }
        grid.widest_row_m = grid.compute_widest_row();
        grid.widest_col_m = grid.compute_widest_column();
        (grid.widest_row_m.is_finite()
            && grid.widest_row_m > 0.0
            && grid.widest_col_m.is_finite()
            && grid.widest_col_m > 0.0)
            .then_some(grid)
    }

    /// Unwind longitudes along each row and align rows by majority full-turn
    /// vote so antimeridian and polar swaths remain continuous while global
    /// 2-column `-180 -> +180` grids keep their full 360-degree span.
    fn unwind(&mut self) {
        let across = self.xs.len();
        let whole_circle = across == 2;
        for row in 0..self.ys.len() {
            for col in 1..across {
                let previous = self.nodes[row * across + col - 1].1;
                let node = &mut self.nodes[row * across + col];
                if whole_circle && (node.1 - previous).abs() >= geodesy::FULL_CIRCLE_DEG {
                    continue;
                }
                node.1 = geodesy::unwind(previous, node.1);
            }
            if row > 0 {
                let mut votes: Vec<i32> = (0..across)
                    .map(|col| {
                        let above = self.nodes[(row - 1) * across + col].1;
                        let here = self.nodes[row * across + col].1;
                        ((geodesy::unwind(above, here) - here) / geodesy::TURN_DEG).round() as i32
                    })
                    .collect();
                votes.sort_unstable();
                let mut chosen = votes[0];
                let mut best = 0usize;
                let mut at = 0usize;
                while at < votes.len() {
                    let same = votes[at..].partition_point(|vote| *vote == votes[at]);
                    if same > best || (same == best && votes[at].abs() < chosen.abs()) {
                        chosen = votes[at];
                        best = same;
                    }
                    at += same;
                }
                let shift = f64::from(chosen) * geodesy::TURN_DEG;
                if shift != 0.0 {
                    for col in 0..across {
                        self.nodes[row * across + col].1 += shift;
                    }
                }
            }
        }
    }

    fn compute_axial(&self) -> bool {
        let across = self.xs.len();
        let rows = self.nodes.chunks_exact(across);
        rows.clone()
            .all(|row| row.iter().all(|node| node.0 == row[0].0))
            && (0..across).all(|col| rows.clone().all(|row| row[col].1 == self.nodes[col].1))
    }

    fn compute_widest_row(&self) -> f64 {
        let across = self.xs.len();
        let rows = self.ys.len();
        let width = (self.xs[across - 1] - self.xs[0]).max(f64::EPSILON);
        let mut widest = self
            .nodes
            .chunks_exact(across)
            .map(|row| {
                row.windows(2)
                    .map(|pair| unwound_span_m(pair[0], pair[1]))
                    .sum::<f64>()
                    / width
            })
            .fold(0.0, f64::max);

        // Also sample midpoints between consecutive tie rows so 2-row
        // pole-to-pole grids (`lat = ±90°`) measure their interior width
        // instead of degenerate `cos(±90°)` polar rows.
        for row in 1..rows {
            let prev = &self.nodes[(row - 1) * across..row * across];
            let curr = &self.nodes[row * across..(row + 1) * across];
            let mut mid_span = 0.0;
            for col in 0..across - 1 {
                let left = lerp_pair(prev[col], curr[col], 0.5);
                let right = lerp_pair(prev[col + 1], curr[col + 1], 0.5);
                mid_span += unwound_span_m(left, right);
            }
            widest = widest.max(mid_span / width);
        }

        widest
    }

    fn compute_widest_column(&self) -> f64 {
        let across = self.xs.len();
        let height = (self.ys[self.ys.len() - 1] - self.ys[0]).max(f64::EPSILON);
        (0..across)
            .map(|col| {
                (1..self.ys.len())
                    .map(|row| {
                        unwound_span_m(
                            self.nodes[(row - 1) * across + col],
                            self.nodes[row * across + col],
                        )
                    })
                    .sum::<f64>()
                    / height
            })
            .fold(0.0, f64::max)
    }

    /// Whether the grid carries nonlinear geometry beyond four corners.
    pub fn is_dense(&self) -> bool {
        self.xs.len() * self.ys.len() > 4
    }

    /// Whether every row shares a single latitude and every column shares a
    /// single longitude.
    pub(super) fn is_axial(&self) -> bool {
        self.axial
    }

    /// Widest normalized row and column ground spans in metres.
    pub(super) fn widest_spans_m(&self) -> (f64, f64) {
        (self.widest_row_m, self.widest_col_m)
    }

    /// Interpolate geodetic `(lat_deg, lon_deg)` for normalized raster fraction
    /// `(fx, fy)`.
    ///
    /// Output latitude is clamped to `[-90°, +90°]` so outer half-pixel
    /// extrapolation on pole-touching `PixelIsPoint` lattices cannot fold over
    /// the poles while leaving every interior sample untouched.
    pub fn geodetic(&self, fx: f64, fy: f64) -> (f64, f64) {
        let (col, tx) = axis_cell(&self.xs, fx);
        let (row, ty) = axis_cell(&self.ys, fy);
        let across = self.xs.len();
        let node = |r: usize, c: usize| self.nodes[r * across + c];
        let top = lerp_pair(node(row, col), node(row, col + 1), tx);
        let bottom = lerp_pair(node(row + 1, col), node(row + 1, col + 1), tx);
        let (lat, lon) = lerp_pair(top, bottom, ty);
        (lat.clamp(-90.0, 90.0), lon)
    }

    /// Invert geodetic `(lat_deg, lon_deg)` back into normalized raster
    /// fractions `(fx, fy)` inside `[0, 1]^2`, returning `None` if outside the
    /// raster extent.
    ///
    /// Outer lattice cells allow linear extrapolation out to `[0, 1]^2` so
    /// inset tie lattices (such as `PixelIsPoint` half-pixel-inset bindings)
    /// match [`Self::geodetic`] cleanly along outer raster edges.
    pub fn fraction_at(&self, lat_deg: f64, lon_deg: f64) -> Option<(f64, f64)> {
        if !(lat_deg.is_finite() && lon_deg.is_finite()) {
            return None;
        }
        if self.axial {
            let fy = invert_1d_piecewise(&self.ys, &self.axial_lats, lat_deg)?;
            let fx = invert_1d_lon_piecewise(&self.xs, &self.axial_lons, lon_deg)?;
            return ((0.0..=1.0).contains(&fx) && (0.0..=1.0).contains(&fy)).then_some((fx, fy));
        }

        let across = self.xs.len();
        let last_row = self.ys.len() - 2;
        let last_col = across - 2;

        for row in 0..=last_row {
            let (ty_min, ty_max) = axis_extrapolation_bounds(&self.ys, row);
            for col in 0..=last_col {
                let (tx_min, tx_max) = axis_extrapolation_bounds(&self.xs, col);
                let n00 = self.nodes[row * across + col];
                let n10 = self.nodes[row * across + col + 1];
                let n01 = self.nodes[(row + 1) * across + col];
                let n11 = self.nodes[(row + 1) * across + col + 1];

                let lon_mid = 0.25 * (n00.1 + n10.1 + n01.1 + n11.1);
                let base_lon = geodesy::unwind(lon_mid, lon_deg);
                for shift in [-geodesy::TURN_DEG, 0.0, geodesy::TURN_DEG] {
                    let lon_u = base_lon + shift;
                    if let Some((tx, ty)) = invert_bilinear_cell(
                        n00,
                        n10,
                        n01,
                        n11,
                        (lat_deg, lon_u),
                        (tx_min, tx_max),
                        (ty_min, ty_max),
                    ) {
                        let fx =
                            (self.xs[col] + (self.xs[col + 1] - self.xs[col]) * tx).clamp(0.0, 1.0);
                        let fy =
                            (self.ys[row] + (self.ys[row + 1] - self.ys[row]) * ty).clamp(0.0, 1.0);
                        return Some((fx, fy));
                    }
                }
            }
        }
        None
    }

    /// Validate a geographic pixel-space affine transform (`lon = a[0]*i + a[1]*j + a[2]`,
    /// `lat = a[3]*i + a[4]*j + a[5]`) at outer pixel centers (`0.5` inset when
    /// `dim > 1`, `0.0..dim` when `dim == 1`) against `±90°`/`±360°` singleton
    /// limits and `<= 720°` span bounds.
    pub(super) fn validate_geographic_pixel_affine(
        pixel_affine: [f64; 6],
        width: u32,
        height: u32,
    ) -> bool {
        if width == 0 || height == 0 || !pixel_affine.iter().all(|v| v.is_finite()) {
            return false;
        }
        let w = f64::from(width);
        let h = f64::from(height);
        let (px0, px1) = if width > 1 { (0.5, w - 0.5) } else { (0.0, w) };
        let (py0, py1) = if height > 1 { (0.5, h - 0.5) } else { (0.0, h) };
        Self::validate_geographic_affine_bounds(pixel_affine, width, height, (px0, px1), (py0, py1))
    }

    fn validate_geographic_affine_bounds(
        pixel_affine: [f64; 6],
        width: u32,
        height: u32,
        x_bounds: (f64, f64),
        y_bounds: (f64, f64),
    ) -> bool {
        let eval = |i: f64, j: f64| {
            let lon = pixel_affine[0] * i + pixel_affine[1] * j + pixel_affine[2];
            let lat = pixel_affine[3] * i + pixel_affine[4] * j + pixel_affine[5];
            (lat, lon)
        };
        if !corners_within_singleton_limits(pixel_affine, width, height, (x_bounds, y_bounds), eval)
        {
            return false;
        }
        let dlon_x = (pixel_affine[0] * (x_bounds.1 - x_bounds.0)).abs();
        let dlon_y = (pixel_affine[1] * (y_bounds.1 - y_bounds.0)).abs();
        dlon_x.is_finite() && dlon_y.is_finite() && dlon_x <= 720.0 && dlon_y <= 720.0
    }

    /// Sample a geographic pixel-space affine transform
    /// (`lon = a[0]*i + a[1]*j + a[2]`, `lat = a[3]*i + a[4]*j + a[5]`) into
    /// [`PixelGeoSample`] tie points, subdividing any axis whose longitude
    /// span exceeds `170°` so adjacent lattice samples stay `< 180°` apart and
    /// snapping tiny IEEE-754 rounding noise within `1e-6°` of `±90°`/`±360°`.
    ///
    /// When `inset_px > 0.0` on an axis with `> 1` pixel, sampling is inset to
    /// `[inset_px, dim - inset_px]` (e.g. `0.5` for `PixelIsPoint` / world
    /// files); otherwise exact outer bounds `[0.0, dim]` are sampled (e.g.
    /// `0.0` for `PixelIsArea`). `singleton_policy` controls corner validation
    /// and clamping on 1-pixel axes.
    pub fn sample_geographic_affine_pixels(
        pixel_affine: [f64; 6],
        width: u32,
        height: u32,
        inset_px: f64,
        singleton_policy: SingletonAxisPolicy,
    ) -> Option<Vec<PixelGeoSample>> {
        let clamp_singleton_axis = singleton_policy == SingletonAxisPolicy::ValidateAndClamp;
        let w = f64::from(width);
        let h = f64::from(height);
        let eval = |i: f64, j: f64| {
            let lon = pixel_affine[0] * i + pixel_affine[1] * j + pixel_affine[2];
            let lat = pixel_affine[3] * i + pixel_affine[4] * j + pixel_affine[5];
            (lat, lon)
        };
        let (px0, px1) = if inset_px > 0.0 && width > 1 {
            (inset_px, w - inset_px)
        } else {
            (0.0, w)
        };
        let (py0, py1) = if inset_px > 0.0 && height > 1 {
            (inset_px, h - inset_px)
        } else {
            (0.0, h)
        };

        if clamp_singleton_axis {
            if !Self::validate_geographic_affine_bounds(
                pixel_affine,
                width,
                height,
                (px0, px1),
                (py0, py1),
            ) {
                return None;
            }
        } else {
            let dlon_x = (pixel_affine[0] * (px1 - px0)).abs();
            let dlon_y = (pixel_affine[1] * (py1 - py0)).abs();
            if !dlon_x.is_finite() || !dlon_y.is_finite() || dlon_x > 720.0 || dlon_y > 720.0 {
                return None;
            }
        }

        let dlon_x = (pixel_affine[0] * (px1 - px0)).abs();
        let dlon_y = (pixel_affine[1] * (py1 - py0)).abs();

        let cols = if dlon_x > 170.0 {
            (dlon_x / 90.0).ceil().max(2.0) as usize
        } else {
            1
        };
        let rows = if dlon_y > 170.0 {
            (dlon_y / 90.0).ceil().max(2.0) as usize
        } else {
            1
        };
        let mut samples = Vec::with_capacity((cols + 1) * (rows + 1));
        for r in 0..=rows {
            let py = if r == rows {
                py1
            } else {
                py0 + (py1 - py0) * (r as f64 / rows as f64)
            };
            for c in 0..=cols {
                let px = if c == cols {
                    px1
                } else {
                    px0 + (px1 - px0) * (c as f64 / cols as f64)
                };
                let (raw_lat, raw_lon) = eval(px, py);
                let lat = if !clamp_singleton_axis || height > 1 {
                    snap_deg_bound(raw_lat, 90.0)
                } else {
                    raw_lat.clamp(-90.0, 90.0)
                };
                let lon = if !clamp_singleton_axis || width > 1 {
                    snap_deg_bound(raw_lon, 360.0)
                } else {
                    raw_lon.clamp(-360.0, 360.0)
                };
                samples.push(PixelGeoSample { px, py, lat, lon });
            }
        }
        Some(samples)
    }
}

fn axis_extrapolation_bounds(axis: &[f64], seg: usize) -> (f64, f64) {
    let a0 = axis[seg];
    let a1 = axis[seg + 1];
    let span = (a1 - a0).max(f64::EPSILON);
    let t_min = if seg == 0 && a0 > 0.0 {
        -a0 / span
    } else {
        0.0
    };
    let t_max = if seg + 2 == axis.len() && a1 < 1.0 {
        1.0 + (1.0 - a1) / span
    } else {
        1.0
    };
    (t_min, t_max)
}

fn invert_1d_piecewise(axis: &[f64], values: &[f64], target: f64) -> Option<f64> {
    let eps = 1e-9;
    for i in 0..values.len().saturating_sub(1) {
        let (v0, v1) = (values[i], values[i + 1]);
        let span = v1 - v0;
        if span.abs() <= 0.0 {
            continue;
        }
        let (t_min, t_max) = axis_extrapolation_bounds(axis, i);
        let t = (target - v0) / span;
        if t >= t_min - eps && t <= t_max + eps {
            let t_clamped = t.clamp(t_min, t_max);
            let frac = axis[i] + (axis[i + 1] - axis[i]) * t_clamped;
            if (-1e-7..=1.0 + 1e-7).contains(&frac) {
                return Some(frac.clamp(0.0, 1.0));
            }
        }
    }
    None
}

fn invert_1d_lon_piecewise(axis: &[f64], lons: &[f64], target_lon: f64) -> Option<f64> {
    let base = lons.first().copied().unwrap_or(0.0);
    let unwound = geodesy::unwind(base, target_lon);
    for shift in [-geodesy::TURN_DEG, 0.0, geodesy::TURN_DEG] {
        if let Some(fx) = invert_1d_piecewise(axis, lons, unwound + shift) {
            return Some(fx);
        }
    }
    None
}

fn invert_bilinear_cell(
    n00: (f64, f64),
    n10: (f64, f64),
    n01: (f64, f64),
    n11: (f64, f64),
    target: (f64, f64),
    tx_bounds: (f64, f64),
    ty_bounds: (f64, f64),
) -> Option<(f64, f64)> {
    // Quick AABB rejection widened for any outer-cell extrapolation.
    let min_lat = n00.0.min(n10.0).min(n01.0).min(n11.0);
    let max_lat = n00.0.max(n10.0).max(n01.0).max(n11.0);
    let min_lon = n00.1.min(n10.1).min(n01.1).min(n11.1);
    let max_lon = n00.1.max(n10.1).max(n01.1).max(n11.1);
    let extrap =
        (tx_bounds.0.abs().max(tx_bounds.1 - 1.0)).max(ty_bounds.0.abs().max(ty_bounds.1 - 1.0));
    let lat_pad = (max_lat - min_lat) * extrap + 1e-5;
    let lon_pad = (max_lon - min_lon) * extrap + 1e-5;
    if target.0 < min_lat - lat_pad
        || target.0 > max_lat + lat_pad
        || target.1 < min_lon - lon_pad
        || target.1 > max_lon + lon_pad
    {
        return None;
    }

    let mut tx = 0.5_f64;
    let mut ty = 0.5_f64;
    for _ in 0..12 {
        let top = lerp_pair(n00, n10, tx);
        let bot = lerp_pair(n01, n11, tx);
        let val = lerp_pair(top, bot, ty);
        let r0 = val.0 - target.0;
        let r1 = val.1 - target.1;
        if r0.hypot(r1) < 1e-11 {
            break;
        }
        let d_tx = (
            (1.0 - ty) * (n10.0 - n00.0) + ty * (n11.0 - n01.0),
            (1.0 - ty) * (n10.1 - n00.1) + ty * (n11.1 - n01.1),
        );
        let d_ty = (bot.0 - top.0, bot.1 - top.1);
        let det = d_tx.0 * d_ty.1 - d_tx.1 * d_ty.0;
        if !det.is_finite() || det.abs() < 1e-18 {
            return None;
        }
        let step_x = (r0 * d_ty.1 - r1 * d_ty.0) / det;
        let step_y = (d_tx.0 * r1 - d_tx.1 * r0) / det;
        tx -= step_x;
        ty -= step_y;
    }
    let eps = 1e-6;
    if tx >= tx_bounds.0 - eps
        && tx <= tx_bounds.1 + eps
        && ty >= ty_bounds.0 - eps
        && ty <= ty_bounds.1 + eps
    {
        let tx_c = tx.clamp(tx_bounds.0, tx_bounds.1);
        let ty_c = ty.clamp(ty_bounds.0, ty_bounds.1);
        let top = lerp_pair(n00, n10, tx_c);
        let bot = lerp_pair(n01, n11, tx_c);
        let val = lerp_pair(top, bot, ty_c);
        if (val.0 - target.0).hypot(val.1 - target.1) < 1e-5 {
            return Some((tx_c, ty_c));
        }
    }
    None
}

fn axis_cell(axis: &[f64], at: f64) -> (usize, f64) {
    let last = axis.len() - 2;
    let i = axis
        .partition_point(|edge| *edge <= at)
        .saturating_sub(1)
        .min(last);
    (i, (at - axis[i]) / (axis[i + 1] - axis[i]))
}

fn lerp_pair(a: (f64, f64), b: (f64, f64), t: f64) -> (f64, f64) {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

fn unwound_span_m(from: (f64, f64), to: (f64, f64)) -> f64 {
    let along = (to.1 - from.1) * ((from.0 + to.0) * 0.5).to_radians().cos();
    (to.0 - from.0).hypot(along).to_radians() * geodesy::SEMI_MAJOR_M
}

fn snap_deg_bound(v: f64, limit: f64) -> f64 {
    const EPS_DEG: f64 = 1e-6;
    if v > limit && v <= limit + EPS_DEG {
        limit
    } else if v < -limit && v >= -limit - EPS_DEG {
        -limit
    } else {
        v
    }
}
