//! Dependency-free analytical terrain relief domain types (`ReliefMode`,
//! `ReliefBlendMode`) and parameter clamping helpers shared across
//! `render`, `layers`, `ui`, and `storage`.

use serde::{Deserialize, Serialize};

/// Default sun azimuth in degrees clockwise from geodetic North (`315 deg` = NW).
pub(crate) const DEFAULT_SUN_AZIMUTH_DEG: f32 = 315.0;
/// Default sun altitude in degrees above the horizon (`45 deg`).
pub(crate) const DEFAULT_SUN_ALTITUDE_DEG: f32 = 45.0;
/// Default hillshade vertical exaggeration factor (`1.0x`).
pub(crate) const DEFAULT_Z_FACTOR: f32 = 1.0;
/// Default upper slope-stretch bound in degrees (`45 deg`).
pub(crate) const DEFAULT_SLOPE_MAX_DEG: f32 = 45.0;
/// Default lower elevation stretch bound in metres (`0 m`, sea level).
pub(crate) const DEFAULT_ELEV_MIN_M: f32 = 0.0;
/// Default upper elevation stretch bound in metres (`4,500 m`, alpine peaks).
pub(crate) const DEFAULT_ELEV_MAX_M: f32 = 4_500.0;

pub(crate) const MIN_Z_FACTOR: f32 = 0.05;
pub(crate) const MAX_Z_FACTOR: f32 = 20.0;
pub(crate) const MIN_SLOPE_MAX_DEG: f32 = 5.0;
pub(crate) const MAX_SLOPE_MAX_DEG: f32 = 90.0;
pub(crate) const MIN_ELEV_M: f32 = -500.0;
pub(crate) const MAX_ELEV_M: f32 = 9_000.0;

/// Analytical GPU terrain relief shading mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReliefMode {
    /// Directional Lambertian shaded relief driven by sun azimuth/altitude and Z-factor.
    #[default]
    Hillshade,
    /// Quantitative terrain slope angle in degrees (`0..slope_max_deg`) via a colormap LUT.
    Slope,
    /// Downslope compass aspect (`0..360 deg` clockwise from North; flat = neutral gray).
    Aspect,
    /// Hypsometric elevation tint in metres (`elev_min_m..elev_max_m`) via a colormap LUT.
    Elevation,
}

impl ReliefMode {
    pub(crate) const ALL: [Self; 4] = [Self::Hillshade, Self::Slope, Self::Aspect, Self::Elevation];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Hillshade => "Hillshade",
            Self::Slope => "Slope (°)",
            Self::Aspect => "Aspect (°)",
            Self::Elevation => "Elevation (m)",
        }
    }

    pub(crate) const fn short_label(self) -> &'static str {
        match self {
            Self::Hillshade => "Hillshade",
            Self::Slope => "Slope",
            Self::Aspect => "Aspect",
            Self::Elevation => "Elev",
        }
    }
}

/// Compositing blend mode for `Hillshade` terrain relief layers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReliefBlendMode {
    /// Standard linear-light alpha blending over underlying layers.
    #[default]
    Normal,
    /// Shadow-calibrated linear-light multiply blend (`dst * mix(1, shade, opacity)`)
    /// for draping DEM/DSM hillshades over orthophotos or satellite imagery.
    Multiply,
}

impl ReliefBlendMode {
    pub(crate) const ALL: [Self; 2] = [Self::Normal, Self::Multiply];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Multiply => "Multiply (drape)",
        }
    }
}

/// Clamp sun azimuth into `[0.0, 360.0]` degrees, falling back to
/// [`DEFAULT_SUN_AZIMUTH_DEG`] for non-finite inputs.
pub(crate) fn clamp_sun_azimuth_deg(deg: f32) -> f32 {
    if deg.is_finite() {
        deg.clamp(0.0, 360.0)
    } else {
        DEFAULT_SUN_AZIMUTH_DEG
    }
}

/// Clamp sun altitude into `[0.0, 90.0]` degrees, falling back to
/// [`DEFAULT_SUN_ALTITUDE_DEG`] for non-finite inputs.
pub(crate) fn clamp_sun_altitude_deg(deg: f32) -> f32 {
    if deg.is_finite() {
        deg.clamp(0.0, 90.0)
    } else {
        DEFAULT_SUN_ALTITUDE_DEG
    }
}

/// Clamp hillshade Z-factor into `[MIN_Z_FACTOR, MAX_Z_FACTOR]`, falling back
/// to [`DEFAULT_Z_FACTOR`] for non-finite inputs.
pub(crate) fn clamp_z_factor(z: f32) -> f32 {
    if z.is_finite() {
        z.clamp(MIN_Z_FACTOR, MAX_Z_FACTOR)
    } else {
        DEFAULT_Z_FACTOR
    }
}

/// Clamp slope visualization upper bound into `[MIN_SLOPE_MAX_DEG, MAX_SLOPE_MAX_DEG]`,
/// falling back to [`DEFAULT_SLOPE_MAX_DEG`] for non-finite inputs.
pub(crate) fn clamp_slope_max_deg(deg: f32) -> f32 {
    if deg.is_finite() {
        deg.clamp(MIN_SLOPE_MAX_DEG, MAX_SLOPE_MAX_DEG)
    } else {
        DEFAULT_SLOPE_MAX_DEG
    }
}

/// Clamp a hypsometric elevation `(min_m, max_m)` range into `[MIN_ELEV_M, MAX_ELEV_M]`
/// while guaranteeing `max_m >= min_m + 1.0`, falling back to
/// `(DEFAULT_ELEV_MIN_M, DEFAULT_ELEV_MAX_M)` for non-finite inputs.
pub(crate) fn clamp_elev_range_m(min_m: f32, max_m: f32) -> (f32, f32) {
    let mut lo = if min_m.is_finite() {
        min_m.clamp(MIN_ELEV_M, MAX_ELEV_M - 1.0)
    } else {
        DEFAULT_ELEV_MIN_M
    };
    let mut hi = if max_m.is_finite() {
        max_m.clamp(MIN_ELEV_M + 1.0, MAX_ELEV_M)
    } else {
        DEFAULT_ELEV_MAX_M
    };
    if hi < lo + 1.0 {
        if lo + 1.0 <= MAX_ELEV_M {
            hi = lo + 1.0;
        } else {
            lo = hi - 1.0;
        }
    }
    (lo, hi)
}
