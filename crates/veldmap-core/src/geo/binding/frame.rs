//! Validated georeference frame (`Frame`) mapping normalized raster fractions
//! `(fx, fy)` in `[0, 1]^2` onto the WGS84 ellipsoid via either an exact map
//! projection (`Projection` + affine) or a rectangular tie-point lattice
//! (`TieGrid` + optional horizontal datum shift).

use std::sync::Arc;

use super::super::crs::{
    CrsSpec, Datum, DatumWarning, Proj4Projection, Projection, System, WGS84_DATUM,
};
use super::super::footprint::FootprintBounds;
use super::super::geodesy;
#[cfg(any(test, feature = "test-support"))]
use super::tie_grid::Tie;
use super::tie_grid::TieGrid;

#[derive(Clone, Debug, PartialEq)]
enum GeographicShift {
    /// Static 7-parameter Helmert datum (identity when [`WGS84_DATUM`]).
    Datum(Datum),
    /// General `proj4rs` geographic CRS (e.g. from `.prj` WKT).
    Proj4(Arc<Proj4Projection>),
}

impl GeographicShift {
    fn to_wgs84(&self, lat: f64, lon: f64) -> (f64, f64) {
        match self {
            Self::Datum(datum) => datum.to_wgs84(lat, lon),
            Self::Proj4(proj) => proj.geographic_to_wgs84(lat, lon),
        }
    }

    fn shift_from_wgs84(&self, lat: f64, lon: f64) -> (f64, f64) {
        match self {
            Self::Datum(datum) => datum.shift_from_wgs84(lat, lon),
            Self::Proj4(proj) => proj.geographic_from_wgs84(lat, lon),
        }
    }

    fn same_crs(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Datum(a), Self::Datum(b)) => a.same_datum(b),
            (Self::Proj4(a), Self::Proj4(b)) => {
                Arc::ptr_eq(a, b) || a.proj_string() == b.proj_string()
            }
            _ => false,
        }
    }
}

/// CRS provenance retained on [`Frame`] for georeferenced GeoTIFF export.
///
/// Explicitly separates standard GeoTIFF-compatible EPSG codes (`<= u16::MAX`)
/// from user-defined Transverse Mercator systems (including regional
/// pseudo-EPSG codes `> u16::MAX` like MSK-61 `633610x`, which must emit
/// `ProjectedCSTypeGeoKey = 32767` + TM GeoKeys + `.prj` WKT rather than a
/// truncated `u16` code).
#[derive(Clone, Debug, PartialEq)]
pub enum ExportCrs {
    ProjectedEpsg {
        code: u16,
        label: String,
    },
    ProjectedTransverseMercator {
        system: System,
        label: String,
        wkt: String,
    },
    ProjectedUserDefined {
        label: String,
        wkt: Option<String>,
    },
    GeographicEpsg {
        code: u16,
        label: String,
    },
    GeographicCustom {
        datum: Option<Datum>,
        label: String,
        wkt: Option<String>,
    },
}

impl ExportCrs {
    /// Companion OGC WKT1/WKT2 string suitable for writing a `.prj` sidecar
    /// when a GeoTIFF cannot be represented solely by a standard EPSG code.
    pub fn companion_wkt(&self) -> Option<&str> {
        let raw = match self {
            Self::ProjectedEpsg { .. } | Self::GeographicEpsg { .. } => None,
            Self::ProjectedTransverseMercator { wkt, .. } => Some(wkt.as_str()),
            Self::ProjectedUserDefined { wkt, .. } | Self::GeographicCustom { wkt, .. } => {
                wkt.as_deref()
            }
        };
        raw.map(str::trim).filter(|s| !s.is_empty())
    }

    /// Return `true` when this CRS carries enough provenance (standard EPSG,
    /// explicit Transverse Mercator / datum GeoKeys, or companion WKT) to write
    /// a valid georeferenced GeoTIFF.
    pub fn is_geotiff_exportable(&self) -> bool {
        match self {
            Self::ProjectedEpsg { .. }
            | Self::ProjectedTransverseMercator { .. }
            | Self::GeographicEpsg { .. } => true,
            Self::ProjectedUserDefined { .. } => self.companion_wkt().is_some(),
            Self::GeographicCustom { datum, .. } => {
                datum.is_some() || self.companion_wkt().is_some()
            }
        }
    }

    /// Human-readable CRS label.
    pub fn label(&self) -> &str {
        match self {
            Self::ProjectedEpsg { label, .. }
            | Self::ProjectedTransverseMercator { label, .. }
            | Self::ProjectedUserDefined { label, .. }
            | Self::GeographicEpsg { label, .. }
            | Self::GeographicCustom { label, .. } => label.as_str(),
        }
    }
}

/// Georeferencing provenance extracted from a [`Frame`] for Float32 GeoTIFF
/// export.
#[derive(Clone, Debug, PartialEq)]
pub enum FrameExportGeoref {
    /// Pixel-space affine in top-left `PixelIsArea` convention:
    /// `x = a[0]*i + a[1]*j + a[2]`, `y = a[3]*i + a[4]*j + a[5]`.
    Affine {
        crs: ExportCrs,
        pixel_affine: [f64; 6],
    },
    /// Curvilinear / dense tie-point lattice (more than 2×2 corner ties) that
    /// cannot be represented as a single GeoTIFF affine transform without
    /// resampling.
    DenseTieGrid { label: String },
}

/// Shift a pixel-space affine `[a0, a1, a2, a3, a4, a5]` so pixel `(0, 0)` of
/// an exported sub-window corresponds to source pixel `(x0, y0)`.
pub fn shift_pixel_affine_origin(affine: [f64; 6], x0: u32, y0: u32) -> [f64; 6] {
    let dx = f64::from(x0);
    let dy = f64::from(y0);
    [
        affine[0],
        affine[1],
        affine[2] + affine[0] * dx + affine[1] * dy,
        affine[3],
        affine[4],
        affine[5] + affine[3] * dx + affine[4] * dy,
    ]
}

#[derive(Clone, Debug, PartialEq)]
enum FrameKind {
    /// Exact map-projection binding:
    /// `x = affine[0]*fx + affine[1]*fy + affine[2]`,
    /// `y = affine[3]*fx + affine[4]*fy + affine[5]`,
    /// evaluated through `system.to_geodetic(x, y)`.
    Projected {
        system: Projection,
        affine: [f64; 6],
    },
    /// Exact geographic affine binding:
    /// `lon_deg = affine[0]*fx + affine[1]*fy + affine[2]`,
    /// `lat_deg = affine[3]*fx + affine[4]*fy + affine[5]`,
    /// with `lat_deg` clamped to `[-90, 90]` and optional horizontal datum
    /// conversion to WGS84.
    GeographicAffine {
        affine: [f64; 6],
        shift: GeographicShift,
        epsg: Option<u16>,
        /// Exact top-left `PixelIsArea` geographic pixel affine when built via
        /// [`Frame::from_crs_pixel_affine`].
        pixel_affine: Option<[f64; 6]>,
        label: String,
    },
    /// Rectangular tie-point lattice (for nonlinear or curvilinear swaths)
    /// with optional horizontal datum conversion to WGS84.
    TieGrid {
        grid: TieGrid,
        shift: GeographicShift,
        epsg: Option<u16>,
        label: String,
    },
}

/// Validated georeference binding mapping normalized raster fractions
/// `(fx, fy)` in `[0, 1]^2` onto the WGS84 ellipsoid.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    kind: FrameKind,
    datum_warning: Option<DatumWarning>,
    /// Cached positive finite `(span_x_m, span_y_m)` computed once at
    /// construction so per-frame culling and LOD queries stay `O(1)`.
    cached_ground_spans_m: Option<(f64, f64)>,
    /// Cached [`Self::measurable`] result computed once at construction.
    cached_measurable: bool,
}

fn valid_pixel_affine(pixel_affine: [f64; 6], width: u32, height: u32) -> bool {
    width > 0 && height > 0 && pixel_affine.iter().all(|v| v.is_finite())
}

fn valid_geodetic_sample((lat, lon): (f64, f64)) -> bool {
    lat.is_finite() && lon.is_finite() && (-90.0..=90.0).contains(&lat)
}

fn crs_shift_meta(
    crs: Option<&CrsSpec>,
) -> (GeographicShift, Option<u16>, String, Option<DatumWarning>) {
    match crs {
        Some(CrsSpec::Geographic {
            datum,
            epsg,
            label,
            warning,
        }) => (
            GeographicShift::Datum(*datum),
            *epsg,
            label.clone(),
            warning.clone(),
        ),
        Some(CrsSpec::GeographicProj(proj)) => (
            GeographicShift::Proj4(Arc::clone(proj)),
            proj.epsg(),
            proj.label().to_string(),
            proj.datum_warning().cloned(),
        ),
        None | Some(CrsSpec::Projected(_)) => (
            GeographicShift::Datum(WGS84_DATUM),
            Some(4326),
            "EPSG:4326 (WGS 84)".to_string(),
            None,
        ),
    }
}

fn geographic_export_crs(shift: &GeographicShift, epsg: Option<u16>, label: &str) -> ExportCrs {
    let (datum, wkt) = match shift {
        GeographicShift::Datum(d) => (Some(*d), None),
        GeographicShift::Proj4(p) => (None, p.wkt().map(str::to_owned)),
    };
    match epsg {
        Some(code) => ExportCrs::GeographicEpsg {
            code,
            label: label.to_owned(),
        },
        None => ExportCrs::GeographicCustom {
            datum,
            label: label.to_owned(),
            wkt,
        },
    }
}

fn spans_deg_from_probes(probes: &[(f64, f64); 9]) -> (f64, f64) {
    let mut span_x = 0.0_f64;
    for row in 0..3 {
        let a = probes[row * 3];
        let b = probes[row * 3 + 1];
        let c = probes[row * 3 + 2];
        span_x = span_x.max(geodesy::separation(a, b) + geodesy::separation(b, c));
    }
    let mut span_y = 0.0_f64;
    for col in 0..3 {
        let a = probes[col];
        let b = probes[3 + col];
        let c = probes[6 + col];
        span_y = span_y.max(geodesy::separation(a, b) + geodesy::separation(b, c));
    }
    (span_x, span_y)
}

impl Frame {
    fn from_parts(kind: FrameKind, datum_warning: Option<DatumWarning>) -> Self {
        let mut frame = Self {
            kind,
            datum_warning,
            cached_ground_spans_m: None,
            cached_measurable: false,
        };
        let ((span_x, span_y), samples_finite) = frame.compute_ground_spans_and_validity();
        if span_x.is_finite() && span_x > 0.0 && span_y.is_finite() && span_y > 0.0 {
            frame.cached_ground_spans_m = Some((span_x, span_y));
        }
        let det_ok = match &frame.kind {
            FrameKind::Projected { affine, .. } | FrameKind::GeographicAffine { affine, .. } => {
                let det = affine[0] * affine[4] - affine[1] * affine[3];
                det.is_finite() && det.abs() != 0.0
            }
            FrameKind::TieGrid { .. } => true,
        };
        frame.cached_measurable = det_ok && samples_finite && frame.cached_ground_spans_m.is_some();
        frame
    }

    /// Construct a north-up projected frame from map-projection bounds
    /// `[x0, x1] x [y0, y1]`, returning `None` if non-finite or degenerate.
    #[cfg(test)]
    pub(crate) fn projected_bounds(
        system: impl Into<Projection>,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
    ) -> Option<Self> {
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
            return None;
        }
        let system = system.into();
        let datum_warning = system.datum_warning().cloned();
        let frame = Self::from_parts(
            FrameKind::Projected {
                system,
                affine: [x1 - x0, 0.0, x0, 0.0, -(y1 - y0), y1],
            },
            datum_warning,
        );
        frame.measurable().then_some(frame)
    }

    /// Construct a projected frame from a pixel-space affine transform
    /// `x = a[0]*i + a[1]*j + a[2]`, `y = a[3]*i + a[4]*j + a[5]` and raster
    /// dimensions `(width, height)`.
    ///
    /// Returns `None` if dimensions are zero, any coefficient is non-finite,
    /// or the resulting frame has no valid finite ground extent.
    pub fn from_pixel_affine(
        system: Projection,
        pixel_affine: [f64; 6],
        width: u32,
        height: u32,
    ) -> Option<Self> {
        if !valid_pixel_affine(pixel_affine, width, height) {
            return None;
        }
        let across = f64::from(width);
        let down = f64::from(height);
        let datum_warning = system.datum_warning().cloned();
        let frame = Self::from_parts(
            FrameKind::Projected {
                system,
                affine: [
                    pixel_affine[0] * across,
                    pixel_affine[1] * down,
                    pixel_affine[2],
                    pixel_affine[3] * across,
                    pixel_affine[4] * down,
                    pixel_affine[5],
                ],
            },
            datum_warning,
        );
        frame.measurable().then_some(frame)
    }

    /// Construct a frame from any [`CrsSpec`] (projected or geographic) and a
    /// pixel-space affine transform `x = a[0]*i + a[1]*j + a[2]`,
    /// `y = a[3]*i + a[4]*j + a[5]`.
    pub fn from_crs_pixel_affine(
        crs: &CrsSpec,
        pixel_affine: [f64; 6],
        width: u32,
        height: u32,
    ) -> Option<Self> {
        match crs {
            CrsSpec::Projected(proj) => {
                Self::from_pixel_affine(proj.clone(), pixel_affine, width, height)
            }
            CrsSpec::Geographic { .. } | CrsSpec::GeographicProj(_) => {
                if !valid_pixel_affine(pixel_affine, width, height)
                    || !TieGrid::validate_geographic_pixel_affine(pixel_affine, width, height)
                {
                    return None;
                }
                let (shift, epsg, label, datum_warning) = crs_shift_meta(Some(crs));
                let across = f64::from(width);
                let down = f64::from(height);
                let affine = [
                    pixel_affine[0] * across,
                    pixel_affine[1] * down,
                    pixel_affine[2],
                    pixel_affine[3] * across,
                    pixel_affine[4] * down,
                    pixel_affine[5],
                ];
                let frame = Self::from_parts(
                    FrameKind::GeographicAffine {
                        affine,
                        shift,
                        epsg,
                        pixel_affine: Some(pixel_affine),
                        label,
                    },
                    datum_warning,
                );
                frame.measurable().then_some(frame)
            }
        }
    }

    /// Wrap a validated [`TieGrid`] using the horizontal datum or geographic
    /// CRS described by `crs` (defaulting to WGS84 when `crs` is `None` or
    /// projected).
    ///
    /// Planar tie grids (`>= 2 × 2` lattices matching a single non-degenerate
    /// affine within `1e-6°`) are automatically promoted to
    /// `FrameKind::GeographicAffine` for `O(1)` evaluation and direct
    /// [`Self::pixel_affine_to`] composition.
    pub fn from_grid_with_crs(grid: TieGrid, crs: Option<&CrsSpec>) -> Self {
        let (shift, epsg, label, datum_warning) = crs_shift_meta(crs);
        if let Some(affine) = grid.recover_fraction_affine() {
            Self::from_parts(
                FrameKind::GeographicAffine {
                    affine,
                    shift,
                    epsg,
                    pixel_affine: None,
                    label,
                },
                datum_warning,
            )
        } else {
            Self::from_parts(
                FrameKind::TieGrid {
                    grid,
                    shift,
                    epsg,
                    label,
                },
                datum_warning,
            )
        }
    }

    /// Extract GeoTIFF-exportable CRS provenance and top-left `PixelIsArea`
    /// pixel-space affine for a raster of dimensions `(width, height)`.
    ///
    /// Dense curvilinear tie-point grids (`> 2 × 2` tie points) return
    /// [`FrameExportGeoref::DenseTieGrid`] explicitly rather than fabricating
    /// an inaccurate affine.
    pub fn export_georef(&self, width: u32, height: u32) -> FrameExportGeoref {
        match &self.kind {
            FrameKind::Projected { system, affine } => {
                let w = f64::from(width.max(1));
                let h = f64::from(height.max(1));
                let pixel_affine = [
                    affine[0] / w,
                    affine[1] / h,
                    affine[2],
                    affine[3] / w,
                    affine[4] / h,
                    affine[5],
                ];
                let label = system.label();
                let crs = if let Some(code) = system.standard_epsg() {
                    ExportCrs::ProjectedEpsg { code, label }
                } else {
                    match system {
                        Projection::Transverse { system: tm, name } => {
                            ExportCrs::ProjectedTransverseMercator {
                                system: *tm,
                                label,
                                wkt: tm.to_wkt1(name.as_deref()),
                            }
                        }
                        Projection::Proj4(proj) => ExportCrs::ProjectedUserDefined {
                            label,
                            wkt: proj.wkt().map(str::to_owned),
                        },
                        Projection::WebMercator => ExportCrs::ProjectedEpsg { code: 3857, label },
                    }
                };
                FrameExportGeoref::Affine { crs, pixel_affine }
            }
            FrameKind::GeographicAffine {
                affine,
                shift,
                epsg,
                pixel_affine,
                label,
            } => {
                let w = f64::from(width.max(1));
                let h = f64::from(height.max(1));
                let pixel_affine = (*pixel_affine).unwrap_or([
                    affine[0] / w,
                    affine[1] / h,
                    affine[2],
                    affine[3] / w,
                    affine[4] / h,
                    affine[5],
                ]);
                let crs = geographic_export_crs(shift, *epsg, label);
                FrameExportGeoref::Affine { crs, pixel_affine }
            }
            FrameKind::TieGrid {
                grid,
                shift,
                epsg,
                label,
            } => {
                let Some(pixel_affine) = grid.recover_pixel_affine(width, height) else {
                    return FrameExportGeoref::DenseTieGrid {
                        label: label.clone(),
                    };
                };
                let crs = geographic_export_crs(shift, *epsg, label);
                FrameExportGeoref::Affine { crs, pixel_affine }
            }
        }
    }

    /// Attach a diagnostic [`DatumWarning`] on this frame (leaving any existing
    /// warning intact when `warning` is `None`).
    pub fn with_datum_warning(mut self, warning: Option<DatumWarning>) -> Self {
        if warning.is_some() {
            self.datum_warning = warning;
        }
        self
    }

    /// Optional datum diagnostic warning for UI banners.
    pub fn datum_warning(&self) -> Option<&DatumWarning> {
        self.datum_warning.as_ref()
    }

    /// Concise human-readable CRS label for UI metadata inspectors.
    pub fn crs_label(&self) -> String {
        match &self.kind {
            FrameKind::Projected { system, .. } => system.label(),
            FrameKind::GeographicAffine { label, .. } | FrameKind::TieGrid { label, .. } => {
                label.clone()
            }
        }
    }

    /// Compose a direct fraction-to-fraction affine `[a0, a1, a2, a3, a4, a5]`
    /// mapping `(fx, fy)` in `self` directly into `(tfx, tfy)` in `target`
    /// when both frames share the same projected or geographic CRS and
    /// `target`'s affine is invertible.
    ///
    /// Returns `None` when either frame is a nonlinear `TieGrid`, their CRSs
    /// differ, cylindrical or geographic frames straddle or sit on different
    /// antimeridian wrap branches, or `target`'s affine is singular—signaling
    /// callers to fall back to `self.geodetic(fx, fy)` →
    /// `target.fraction_at(lat, lon)`.
    pub fn fraction_affine_to(&self, target: &Self) -> Option<[f64; 6]> {
        let (s, t) = match (&self.kind, &target.kind) {
            (
                FrameKind::Projected {
                    system: src_sys,
                    affine: s,
                },
                FrameKind::Projected {
                    system: dst_sys,
                    affine: t,
                },
            ) => {
                if !src_sys.same_crs(dst_sys) {
                    return None;
                }
                if let Some(period) = src_sys.x_wrap_period_m() {
                    let half = 0.5 * period;
                    let eps = 1e-3;
                    let x_range = |a: &[f64; 6]| -> (f64, f64, f64) {
                        let mut lo = f64::INFINITY;
                        let mut hi = f64::NEG_INFINITY;
                        for (fx, fy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                            let x = a[0] * fx + a[1] * fy + a[2];
                            lo = lo.min(x);
                            hi = hi.max(x);
                        }
                        let cx = a[0] * 0.5 + a[1] * 0.5 + a[2];
                        (lo, hi, cx)
                    };
                    let (s_lo, s_hi, s_cx) = x_range(s);
                    let (t_lo, t_hi, t_cx) = x_range(t);
                    if (s_cx - t_cx).abs() > half
                        || s_lo < -half - eps
                        || s_hi > half + eps
                        || t_lo < -half - eps
                        || t_hi > half + eps
                    {
                        return None;
                    }
                }
                (s, t)
            }
            (
                FrameKind::GeographicAffine {
                    affine: s,
                    shift: src_shift,
                    ..
                },
                FrameKind::GeographicAffine {
                    affine: t,
                    shift: dst_shift,
                    ..
                },
            ) => {
                if !src_shift.same_crs(dst_shift) {
                    return None;
                }
                let eps = 1e-6;
                let lon_range = |a: &[f64; 6]| -> (f64, f64, f64) {
                    let mut lo = f64::INFINITY;
                    let mut hi = f64::NEG_INFINITY;
                    for (fx, fy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                        let lon = a[0] * fx + a[1] * fy + a[2];
                        lo = lo.min(lon);
                        hi = hi.max(lon);
                    }
                    let cx = a[0] * 0.5 + a[1] * 0.5 + a[2];
                    (lo, hi, cx)
                };
                let (s_lo, s_hi, s_cx) = lon_range(s);
                let (t_lo, t_hi, t_cx) = lon_range(t);
                let in_pm180 = |lo: f64, hi: f64| lo >= -180.0 - eps && hi <= 180.0 + eps;
                let in_0_360 = |lo: f64, hi: f64| lo >= -eps && hi <= 360.0 + eps;
                let same_branch = (s_cx - t_cx).abs() <= 180.0
                    && ((in_pm180(s_lo, s_hi) && in_pm180(t_lo, t_hi))
                        || (in_0_360(s_lo, s_hi) && in_0_360(t_lo, t_hi)));
                if !same_branch {
                    return None;
                }
                (s, t)
            }
            _ => return None,
        };
        let det = t[0] * t[4] - t[1] * t[3];
        if !det.is_finite() || det.abs() < 1e-18 {
            return None;
        }
        let dx0 = s[2] - t[2];
        let dy0 = s[5] - t[5];
        let m = [
            (t[4] * s[0] - t[1] * s[3]) / det,
            (t[4] * s[1] - t[1] * s[4]) / det,
            (t[4] * dx0 - t[1] * dy0) / det,
            (t[0] * s[3] - t[3] * s[0]) / det,
            (t[0] * s[4] - t[3] * s[1]) / det,
            (t[0] * dy0 - t[3] * dx0) / det,
        ];
        m.iter().all(|v| v.is_finite()).then_some(m)
    }

    /// Compose a direct pixel-to-pixel affine `[a0, a1, a2, a3, a4, a5]`
    /// mapping source pixel coordinates `(sx, sy)` (e.g. pixel center
    /// `(px + 0.5, py + 0.5)`) on a `src_w × src_h` grid directly into target
    /// pixel coordinates `(tx, ty)` on a `dst_w × dst_h` grid when both frames
    /// share the same projected or geographic CRS.
    pub fn pixel_affine_to(
        &self,
        src_w: u32,
        src_h: u32,
        target: &Self,
        dst_w: u32,
        dst_h: u32,
    ) -> Option<[f64; 6]> {
        if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
            return None;
        }
        let f = self.fraction_affine_to(target)?;
        let sw = f64::from(src_w);
        let sh = f64::from(src_h);
        let dw = f64::from(dst_w);
        let dh = f64::from(dst_h);
        let m = [
            f[0] * dw / sw,
            f[1] * dw / sh,
            f[2] * dw,
            f[3] * dh / sw,
            f[4] * dh / sh,
            f[5] * dh,
        ];
        m.iter().all(|v| v.is_finite()).then_some(m)
    }

    /// Construct a 2x2 geographic tie-grid frame from `(UL, UR, LR, LL)`
    /// corners, preserving 360-degree global spans and matching forward/inverse
    /// bilinear interpolation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn quad(points: [(f64, f64); 4]) -> Option<Self> {
        let [ul, ur, lr, ll] = points;
        let ties = [
            Tie {
                fx: 0.0,
                fy: 0.0,
                lat: ul.0,
                lon: ul.1,
            },
            Tie {
                fx: 1.0,
                fy: 0.0,
                lat: ur.0,
                lon: ur.1,
            },
            Tie {
                fx: 0.0,
                fy: 1.0,
                lat: ll.0,
                lon: ll.1,
            },
            Tie {
                fx: 1.0,
                fy: 1.0,
                lat: lr.0,
                lon: lr.1,
            },
        ];
        TieGrid::new(&ties).map(|grid| Self::from_grid_with_crs(grid, None))
    }

    /// Evaluate WGS84 `(lat_deg, lon_deg)` at normalized raster fractions
    /// `(fx, fy)` (`0..1` left-to-right and top-to-bottom).
    pub fn geodetic(&self, fx: f64, fy: f64) -> (f64, f64) {
        match &self.kind {
            FrameKind::Projected { system, affine } => {
                let x = affine[0] * fx + affine[1] * fy + affine[2];
                let y = affine[3] * fx + affine[4] * fy + affine[5];
                system.to_geodetic(x, y)
            }
            FrameKind::GeographicAffine { affine, shift, .. } => {
                let lon = affine[0] * fx + affine[1] * fy + affine[2];
                let lat = (affine[3] * fx + affine[4] * fy + affine[5]).clamp(-90.0, 90.0);
                shift.to_wgs84(lat, lon)
            }
            FrameKind::TieGrid { grid, shift, .. } => {
                let (lat, lon) = grid.geodetic(fx, fy);
                shift.to_wgs84(lat, lon)
            }
        }
    }

    /// Invert WGS84 `(lat_deg, lon_deg)` into normalized raster fractions
    /// `(fx, fy) in [0, 1]^2` for zoom-invariant CPU cursor readouts.
    pub fn fraction_at(&self, lat_deg: f64, lon_deg: f64) -> Option<(f64, f64)> {
        if !(lat_deg.is_finite() && lon_deg.is_finite()) {
            return None;
        }
        match &self.kind {
            FrameKind::Projected { system, affine } => {
                let (x_base, y) = system.project_geodetic_strict(lat_deg, lon_deg)?;
                let det = affine[0] * affine[4] - affine[1] * affine[3];
                if !det.is_finite() || det.abs() < 1e-18 {
                    return None;
                }
                let try_xy = |x: f64| {
                    let dx = x - affine[2];
                    let dy = y - affine[5];
                    let fx = (dx * affine[4] - dy * affine[1]) / det;
                    let fy = (affine[0] * dy - affine[3] * dx) / det;
                    ((0.0..=1.0).contains(&fx) && (0.0..=1.0).contains(&fy)).then_some((fx, fy))
                };
                if let Some(hit) = try_xy(x_base) {
                    return Some(hit);
                }
                if let Some(period) = system.x_wrap_period_m() {
                    for shift in [-period, period] {
                        if let Some(hit) = try_xy(x_base + shift) {
                            return Some(hit);
                        }
                    }
                }
                None
            }
            FrameKind::GeographicAffine { affine, shift, .. } => {
                let (src_lat, src_lon) = shift.shift_from_wgs84(lat_deg, lon_deg);
                if !(src_lat.is_finite() && src_lon.is_finite()) {
                    return None;
                }
                let det = affine[0] * affine[4] - affine[1] * affine[3];
                if !det.is_finite() || det.abs() < 1e-18 {
                    return None;
                }
                let center_lon = 0.5 * affine[0] + 0.5 * affine[1] + affine[2];
                let base_lon = geodesy::unwind(center_lon, src_lon);
                let try_lon = |lon: f64| {
                    let dx = lon - affine[2];
                    let dy = src_lat - affine[5];
                    let fx = (dx * affine[4] - dy * affine[1]) / det;
                    let fy = (affine[0] * dy - affine[3] * dx) / det;
                    ((0.0..=1.0).contains(&fx) && (0.0..=1.0).contains(&fy)).then_some((fx, fy))
                };
                for shift_deg in [0.0, -geodesy::TURN_DEG, geodesy::TURN_DEG] {
                    if let Some(hit) = try_lon(base_lon + shift_deg) {
                        return Some(hit);
                    }
                }
                None
            }
            FrameKind::TieGrid { grid, shift, .. } => {
                let (src_lat, src_lon) = shift.shift_from_wgs84(lat_deg, lon_deg);
                if !(src_lat.is_finite() && src_lon.is_finite()) {
                    return None;
                }
                grid.fraction_at(src_lat, src_lon)
            }
        }
    }

    /// Invert WGS84 `(lat_deg, lon_deg)` into unclamped normalized raster
    /// fractions `(fx, fy)` (which may lie outside `[0, 1]^2` for AOI vertices
    /// extending beyond the raster boundary).
    ///
    /// For projected and geographic-affine frames, this uses the exact inverse
    /// transform (choosing the nearest antimeridian wrap branch). For
    /// curvilinear tie-grids, this extrapolates linearly from corner
    /// coordinates when outside `[0, 1]^2`.
    pub fn fraction_at_unclamped(&self, lat_deg: f64, lon_deg: f64) -> Option<(f64, f64)> {
        if !(lat_deg.is_finite() && lon_deg.is_finite()) {
            return None;
        }
        match &self.kind {
            FrameKind::Projected { system, affine } => {
                let (x_base, y) = system.project_geodetic_strict(lat_deg, lon_deg)?;
                let det = affine[0] * affine[4] - affine[1] * affine[3];
                if !det.is_finite() || det.abs() < 1e-18 {
                    return None;
                }
                let eval_xy = |x: f64| -> (f64, f64) {
                    let dx = x - affine[2];
                    let dy = y - affine[5];
                    let fx = (dx * affine[4] - dy * affine[1]) / det;
                    let fy = (affine[0] * dy - affine[3] * dx) / det;
                    (fx, fy)
                };
                let mut best = eval_xy(x_base);
                if let Some(period) = system.x_wrap_period_m() {
                    let mut best_dist = (best.0 - 0.5).hypot(best.1 - 0.5);
                    for k in [-2.0, -1.0, 1.0, 2.0] {
                        let cand = eval_xy(x_base + k * period);
                        let dist = (cand.0 - 0.5).hypot(cand.1 - 0.5);
                        if dist < best_dist {
                            best = cand;
                            best_dist = dist;
                        }
                    }
                }
                (best.0.is_finite() && best.1.is_finite()).then_some(best)
            }
            FrameKind::GeographicAffine { affine, shift, .. } => {
                let (src_lat, src_lon) = shift.shift_from_wgs84(lat_deg, lon_deg);
                if !(src_lat.is_finite() && src_lon.is_finite()) {
                    return None;
                }
                let det = affine[0] * affine[4] - affine[1] * affine[3];
                if !det.is_finite() || det.abs() < 1e-18 {
                    return None;
                }
                let center_lon = 0.5 * affine[0] + 0.5 * affine[1] + affine[2];
                let base_lon = geodesy::unwind(center_lon, src_lon);
                let eval_lon = |lon: f64| -> (f64, f64) {
                    let dx = lon - affine[2];
                    let dy = src_lat - affine[5];
                    let fx = (dx * affine[4] - dy * affine[1]) / det;
                    let fy = (affine[0] * dy - affine[3] * dx) / det;
                    (fx, fy)
                };
                let mut best = eval_lon(base_lon);
                let mut best_dist = (best.0 - 0.5).hypot(best.1 - 0.5);
                for k in [-1.0, 1.0] {
                    let cand = eval_lon(base_lon + k * geodesy::TURN_DEG);
                    let dist = (cand.0 - 0.5).hypot(cand.1 - 0.5);
                    if dist < best_dist {
                        best = cand;
                        best_dist = dist;
                    }
                }
                (best.0.is_finite() && best.1.is_finite()).then_some(best)
            }
            FrameKind::TieGrid { grid, shift, .. } => {
                let (src_lat, src_lon) = shift.shift_from_wgs84(lat_deg, lon_deg);
                if !(src_lat.is_finite() && src_lon.is_finite()) {
                    return None;
                }
                if let Some(in_bounds) = grid.fraction_at(src_lat, src_lon) {
                    return Some(in_bounds);
                }
                // Linear extrapolation from corner geodetic coordinates for
                // geographic/affine grids when an AOI vertex sits outside the
                // raster bounds.
                let (lat00, lon00) = grid.geodetic(0.0, 0.0);
                let (lat10, lon10) = grid.geodetic(1.0, 0.0);
                let (lat01, lon01) = grid.geodetic(0.0, 1.0);
                let a0 = lon10 - lon00;
                let a1 = lon01 - lon00;
                let a3 = lat10 - lat00;
                let a4 = lat01 - lat00;
                let det = a0 * a4 - a1 * a3;
                if !det.is_finite() || det.abs() < 1e-18 {
                    return None;
                }
                let center_lon = 0.5 * (lon00 + lon10) + 0.5 * a1;
                let unwound_lon = geodesy::unwind(center_lon, src_lon);
                let dx = unwound_lon - lon00;
                let dy = src_lat - lat00;
                let fx = (dx * a4 - dy * a1) / det;
                let fy = (a0 * dy - a3 * dx) / det;
                (fx.is_finite() && fy.is_finite()).then_some((fx, fy))
            }
        }
    }

    /// Ground pixel size `(m_per_px_x, m_per_px_y)` at native resolution for
    /// HUD display (distinct from viewport GSD) and pyramid level selection.
    pub fn pixel_size_m(&self, width: u32, height: u32) -> Option<(f64, f64)> {
        self.cached_ground_spans_m.map(|(span_x, span_y)| {
            (
                span_x / f64::from(width.max(1)),
                span_y / f64::from(height.max(1)),
            )
        })
    }

    /// Widest grid row/column ground spans in metres for [`TieGrid`] bindings.
    pub(crate) fn widest_grid_spans_m(&self) -> Option<(f64, f64)> {
        match &self.kind {
            FrameKind::TieGrid { grid, .. } => Some(grid.widest_spans_m()),
            FrameKind::Projected { .. } | FrameKind::GeographicAffine { .. } => None,
        }
    }

    fn probe_rect_3x3(&self, fx0: f64, fx1: f64, fy0: f64, fy1: f64) -> [(f64, f64); 9] {
        let xs = [fx0, (fx0 + fx1) * 0.5, fx1];
        let ys = [fy0, (fy0 + fy1) * 0.5, fy1];
        let mut probes = [(0.0_f64, 0.0_f64); 9];
        for row in 0..3 {
            for col in 0..3 {
                probes[row * 3 + col] = self.geodetic(xs[col], ys[row]);
            }
        }
        probes
    }

    /// Probe a `3 x 3` grid over normalized rectangle `[fx0, fx1] x [fy0, fy1]`
    /// in a single 9-point pass, returning the widest horizontal and vertical
    /// great-circle arc spans in degrees.
    pub(crate) fn probe_rect_spans_deg(
        &self,
        fx0: f64,
        fx1: f64,
        fy0: f64,
        fy1: f64,
    ) -> (f64, f64) {
        spans_deg_from_probes(&self.probe_rect_3x3(fx0, fx1, fy0, fy1))
    }

    fn probe_ground_spans_m_and_validity(&self) -> ((f64, f64), bool) {
        const PROBE_CORNER_CENTER_INDICES: [usize; 5] = [0, 2, 6, 8, 4];

        let probes = self.probe_rect_3x3(0.0, 1.0, 0.0, 1.0);
        let (deg_x, deg_y) = spans_deg_from_probes(&probes);
        let probed_x = deg_x.to_radians() * geodesy::SEMI_MAJOR_M;
        let probed_y = deg_y.to_radians() * geodesy::SEMI_MAJOR_M;
        let samples_finite = PROBE_CORNER_CENTER_INDICES
            .into_iter()
            .all(|i| valid_geodetic_sample(probes[i]));
        ((probed_x, probed_y), samples_finite)
    }

    fn corners_and_center_valid(&self, center: Option<(f64, f64)>) -> bool {
        const CORNERS: [(f64, f64); 4] = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)];
        let center_sample = center.unwrap_or_else(|| self.geodetic(0.5, 0.5));
        valid_geodetic_sample(center_sample)
            && CORNERS
                .into_iter()
                .all(|(fx, fy)| valid_geodetic_sample(self.geodetic(fx, fy)))
    }

    fn compute_ground_spans_and_validity(&self) -> ((f64, f64), bool) {
        match &self.kind {
            FrameKind::Projected { system, affine } => {
                let unit = system.unit_to_metres();
                let nominal = (
                    affine[0].hypot(affine[3]) * unit,
                    affine[1].hypot(affine[4]) * unit,
                );
                match system {
                    Projection::WebMercator => {
                        let center = self.geodetic(0.5, 0.5);
                        let scale = center.0.to_radians().cos().abs().max(1e-6);
                        (
                            (nominal.0 * scale, nominal.1 * scale),
                            self.corners_and_center_valid(Some(center)),
                        )
                    }
                    Projection::Transverse { .. } => (nominal, self.corners_and_center_valid(None)),
                    Projection::Proj4(_) => {
                        let ((probed_x, probed_y), samples_finite) =
                            self.probe_ground_spans_m_and_validity();
                        let spans = (
                            if probed_x > 0.0 { probed_x } else { nominal.0 },
                            if probed_y > 0.0 { probed_y } else { nominal.1 },
                        );
                        (spans, samples_finite)
                    }
                }
            }
            FrameKind::GeographicAffine { .. } => self.probe_ground_spans_m_and_validity(),
            FrameKind::TieGrid { grid, .. } => {
                let (widest_x, widest_y) = grid.widest_spans_m();
                let ((probed_x, probed_y), samples_finite) =
                    self.probe_ground_spans_m_and_validity();
                (
                    (probed_x.max(widest_x), probed_y.max(widest_y)),
                    samples_finite,
                )
            }
        }
    }

    /// Whether rows follow parallels and columns follow meridians (enabling
    /// `O(N)` separable trig evaluation during culling and warp-mesh builds).
    pub fn axial(&self) -> bool {
        match &self.kind {
            FrameKind::Projected { system, affine } => {
                system.is_cylindrical_axial() && affine[1] == 0.0 && affine[3] == 0.0
            }
            FrameKind::GeographicAffine { affine, shift, .. } => {
                matches!(shift, GeographicShift::Datum(d) if d.is_wgs84())
                    && affine[1] == 0.0
                    && affine[3] == 0.0
            }
            FrameKind::TieGrid { grid, shift, .. } => {
                matches!(shift, GeographicShift::Datum(d) if d.is_wgs84()) && grid.is_axial()
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_geographic_affine(&self) -> bool {
        matches!(self.kind, FrameKind::GeographicAffine { .. })
    }

    /// Analytical 1D derivative parameters
    /// `(dlon_dx_rad, dlat_dy_base_rad, scale_dlat_by_cos_lat)` for axial
    /// `GeographicAffine` and `WebMercator` frames (`None` for non-axial
    /// frames or axial `TieGrid`s).
    ///
    /// When `scale_dlat_by_cos_lat` is `true` (`WebMercator`), the latitude
    /// derivative at `lat_deg` is `dlat_dy_base_rad * lat_deg.to_radians().cos()`.
    pub(crate) fn axial_1d_deriv_params(
        &self,
        width: u32,
        height: u32,
    ) -> Option<(f64, f64, bool)> {
        if !self.axial() {
            return None;
        }
        let w = f64::from(width.max(1));
        let h = f64::from(height.max(1));
        match &self.kind {
            FrameKind::GeographicAffine { affine, .. } => Some((
                (affine[0] / w).to_radians(),
                (affine[4] / h).to_radians(),
                false,
            )),
            FrameKind::Projected {
                system: Projection::WebMercator,
                affine,
            } => Some((
                (affine[0] / w) / geodesy::SEMI_MAJOR_M,
                (affine[4] / h) / geodesy::SEMI_MAJOR_M,
                true,
            )),
            _ => None,
        }
    }

    /// Whether the binding has positive, finite ground extent on both axes and
    /// maps corners and center to finite geodetic coordinates.
    pub fn measurable(&self) -> bool {
        self.cached_measurable
    }

    /// Select the sharpest raster pyramid level whose finer pixel axis is no
    /// coarser than `viewport_mpp` metres per pixel, clamped to `0..=max_level`.
    pub fn sharpest_level(&self, width: u32, height: u32, viewport_mpp: f64, max_level: u8) -> u8 {
        let Some((mpp_x, mpp_y)) = self.pixel_size_m(width, height) else {
            return max_level;
        };
        let mpp_raster = mpp_x.min(mpp_y);
        if !viewport_mpp.is_finite() || viewport_mpp <= mpp_raster {
            return 0;
        }
        let raw = (viewport_mpp / mpp_raster).log2().floor();
        if !raw.is_finite() || raw <= 0.0 {
            0
        } else {
            (raw as u32).min(u32::from(max_level)) as u8
        }
    }

    /// Spherical bounding circle around the raster for "Zoom to extent" camera
    /// framing.
    ///
    /// Computes the spherical centroid over a symmetric `4 x 4` interior
    /// midpoint grid (avoiding double-weighting `±180°` edges on global
    /// rasters) and falls back to `geodetic(0.5, 0.5)` when full-globe vectors
    /// cancel.
    pub fn footprint_bounds(&self) -> Option<FootprintBounds> {
        const INTERIOR_GRID: usize = 4;
        const EDGE_STEPS: usize = 4;

        let mut interior = Vec::with_capacity(INTERIOR_GRID * INTERIOR_GRID);
        for iy in 0..INTERIOR_GRID {
            let fy = (iy as f64 + 0.5) / INTERIOR_GRID as f64;
            for ix in 0..INTERIOR_GRID {
                let fx = (ix as f64 + 0.5) / INTERIOR_GRID as f64;
                let (lat, lon) = self.geodetic(fx, fy);
                if lat.is_finite() && lon.is_finite() {
                    interior.push((lat, lon));
                }
            }
        }
        if interior.is_empty() {
            return None;
        }

        let (center_lat, center_lon) = geodesy::spherical_centroid(interior.iter().copied())
            .unwrap_or_else(|| {
                let (lat, lon) = self.geodetic(0.5, 0.5);
                if lat.is_finite() && lon.is_finite() {
                    (lat, lon)
                } else {
                    interior[0]
                }
            });

        let mut radius_deg = interior
            .iter()
            .map(|&p| geodesy::separation((center_lat, center_lon), p))
            .fold(0.0_f64, f64::max);

        let mut check_edge = |fx: f64, fy: f64| {
            let (lat, lon) = self.geodetic(fx, fy);
            if lat.is_finite() && lon.is_finite() {
                radius_deg =
                    radius_deg.max(geodesy::separation((center_lat, center_lon), (lat, lon)));
            }
        };
        for i in 0..=EDGE_STEPS {
            let t = i as f64 / EDGE_STEPS as f64;
            check_edge(t, 0.0);
            check_edge(1.0, t);
            check_edge(t, 1.0);
            check_edge(0.0, t);
        }

        Some(FootprintBounds {
            lat: center_lat,
            lon: geodesy::unwind(0.0, center_lon),
            radius_deg,
        })
    }
}
