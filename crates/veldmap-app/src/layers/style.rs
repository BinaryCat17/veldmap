//! Per-layer analytical rendering style (`ScientificStyle`, `CategoricalStyle`,
//! `ReliefStyle`, `StretchPreset`, `LayerStyleSpec`, `ReliefStyleSpec`) and
//! band/track option descriptors.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, TileStreamSpec};
use veldmap_raster::{
    BandInfo, BandStats, DISPLAY_STREAM_SPEC, RasterDescription, RasterSource, SampleType,
    preferred_scientific_stream_spec, relief_stream_spec_for_band, stream_spec_for_band,
};

use crate::colormap::{CategoricalPaletteId, ColormapId};
use crate::render::ReliefTrackParams;
use crate::terrain::{
    DEFAULT_ELEV_MAX_M, DEFAULT_ELEV_MIN_M, DEFAULT_SLOPE_MAX_DEG, DEFAULT_SUN_ALTITUDE_DEG,
    DEFAULT_SUN_AZIMUTH_DEG, DEFAULT_Z_FACTOR, ReliefBlendMode, ReliefMode, clamp_elev_range_m,
    clamp_slope_max_deg, clamp_sun_altitude_deg, clamp_sun_azimuth_deg, clamp_z_factor,
};

use super::manager::{ReliefEdit, SingleRasterEdit};
use super::summary::ReliefSummary;

/// High-level track classification for a selectable raster stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TrackKind {
    Display,
    Scientific,
    Categorical,
    Relief,
}

impl TrackKind {
    pub(super) const fn from_format(format: PixelFormat) -> Self {
        match format {
            PixelFormat::Rgba8UnormSrgb => Self::Display,
            PixelFormat::R32Float => Self::Scientific,
            PixelFormat::R8Uint | PixelFormat::R16Uint => Self::Categorical,
        }
    }

    pub(super) const fn from_spec(spec: TileStreamSpec) -> Self {
        if spec.gutter > 0 && matches!(spec.format, PixelFormat::R32Float) {
            Self::Relief
        } else if spec.is_scientific_u16() {
            Self::Scientific
        } else {
            Self::from_format(spec.format)
        }
    }
}

/// Live contrast stretch mode for `R32Float` scientific layers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StretchPreset {
    #[default]
    Percentile2_98,
    MinMax,
    Log10Db,
    Custom,
}

impl StretchPreset {
    pub(crate) const ALL: [Self; 4] = [
        Self::Percentile2_98,
        Self::MinMax,
        Self::Log10Db,
        Self::Custom,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Percentile2_98 => "Linear 2–98%",
            Self::MinMax => "Linear Min–Max",
            Self::Log10Db => "dB (10·log₁₀)",
            Self::Custom => "Custom Linear",
        }
    }

    pub(crate) const fn is_log10_db(self) -> bool {
        matches!(self, Self::Log10Db)
    }
}

/// Async lifecycle state for a layer's sampled physical [`BandStats`].
#[derive(Clone, Debug, Default)]
enum BandStatsState {
    #[default]
    NotRequested,
    Loading {
        job_id: u64,
        cancel: CancelToken,
    },
    Ready(Arc<BandStats>),
    /// Stats job completed and confirmed no finite samples (or unsupported).
    Empty,
}

/// Live GPU stretch & colormap state for a scientific (`R32Float`) layer.
#[derive(Clone, Debug)]
pub(super) struct ScientificStyle {
    preset: StretchPreset,
    min: f64,
    max: f64,
    custom_range_applied: bool,
    colormap: ColormapId,
    invert_colormap: bool,
    last_scientific_band: Option<BandKey>,
    stats_state: BandStatsState,
}

impl Default for ScientificStyle {
    fn default() -> Self {
        Self {
            preset: StretchPreset::Percentile2_98,
            min: 0.0,
            max: 1.0,
            custom_range_applied: false,
            colormap: ColormapId::Viridis,
            invert_colormap: false,
            last_scientific_band: None,
            stats_state: BandStatsState::NotRequested,
        }
    }
}

/// Ensure `max` is strictly greater than `min` with a scale-appropriate floor.
pub(super) fn ensure_non_degenerate_max(min: f64, max: f64) -> f64 {
    if max > min {
        max
    } else {
        min + min.abs().max(1.0) * 1e-6
    }
}

/// Validate, non-degenerate-clamp, and compare a requested stretch `[min, max]`
/// against `(cur_min, cur_max)`. Returns `Some((lo, hi))` only when finite and
/// meaningfully different from the current bounds.
pub(super) fn normalize_stretch_range(
    cur_min: f64,
    cur_max: f64,
    min: f64,
    max: f64,
) -> Option<(f64, f64)> {
    if !min.is_finite() || !max.is_finite() {
        return None;
    }
    let lo = min;
    let hi = ensure_non_degenerate_max(min, max);
    let eps = lo.abs().max(hi.abs()).max(1e-30) * 1e-12;
    if (cur_min - lo).abs() <= eps && (cur_max - hi).abs() <= eps {
        return None;
    }
    Some((lo, hi))
}

impl ScientificStyle {
    pub(super) const fn preset(&self) -> StretchPreset {
        self.preset
    }

    pub(super) const fn min(&self) -> f64 {
        self.min
    }

    pub(super) const fn max(&self) -> f64 {
        self.max
    }

    pub(super) const fn colormap(&self) -> ColormapId {
        self.colormap
    }

    pub(super) const fn invert_colormap(&self) -> bool {
        self.invert_colormap
    }

    pub(super) fn stats(&self) -> Option<&Arc<BandStats>> {
        match &self.stats_state {
            BandStatsState::Ready(stats) => Some(stats),
            _ => None,
        }
    }

    pub(super) fn is_loading(&self) -> bool {
        matches!(self.stats_state, BandStatsState::Loading { .. })
    }

    pub(super) fn needs_stats(&self) -> bool {
        matches!(self.stats_state, BandStatsState::NotRequested)
    }

    pub(super) fn is_default_untouched(&self) -> bool {
        self.preset == StretchPreset::Percentile2_98
            && !self.custom_range_applied
            && self.colormap == ColormapId::Viridis
            && !self.invert_colormap
    }

    pub(super) fn cancel_loading(&mut self) {
        if let BandStatsState::Loading { cancel, .. } = &self.stats_state {
            cancel.cancel();
            self.stats_state = BandStatsState::NotRequested;
        }
    }

    /// Discard cached/in-flight band statistics so they recompute (e.g. after
    /// committing a decode-time user NoData override).
    pub(super) fn reset_stats(&mut self) {
        self.cancel_loading();
        self.stats_state = BandStatsState::NotRequested;
    }

    pub(super) fn begin_loading(&mut self, job_id: u64, cancel: CancelToken) {
        self.cancel_loading();
        self.stats_state = BandStatsState::Loading { job_id, cancel };
    }

    /// Apply newly computed [`BandStats`] to the stretch bounds unless the user
    /// already pinned a custom range, cancelling any superseded in-flight token.
    pub(super) fn apply_ready(&mut self, stats: Arc<BandStats>) {
        if let BandStatsState::Loading { cancel, .. } = &self.stats_state {
            cancel.cancel();
        }
        self.stats_state = BandStatsState::Ready(stats);
        if !self.custom_range_applied {
            self.recompute_bounds_from_stats();
        }
    }

    /// Mark stats empty only if `job_id` matches the currently active job.
    pub(super) fn apply_empty(&mut self, job_id: u64) -> bool {
        match &self.stats_state {
            BandStatsState::Loading { job_id: active, .. } if *active == job_id => {
                self.stats_state = BandStatsState::Empty;
                true
            }
            _ => false,
        }
    }

    /// Reset a cancelled loading job back to `NotRequested` without poisoning `Empty`.
    pub(super) fn apply_cancelled(&mut self, job_id: u64) -> bool {
        match &self.stats_state {
            BandStatsState::Loading { job_id: active, .. } if *active == job_id => {
                self.stats_state = BandStatsState::NotRequested;
                true
            }
            _ => false,
        }
    }

    /// Recompute `(min, max)` from cached `stats` for the current `preset`.
    fn recompute_bounds_from_stats(&mut self) {
        let Some(stats) = self.stats().cloned() else {
            return;
        };
        match self.preset {
            StretchPreset::Percentile2_98 => {
                self.min = stats.p2;
                self.max = stats.p98;
                self.custom_range_applied = false;
            }
            StretchPreset::MinMax => {
                self.min = stats.min;
                self.max = stats.max;
                self.custom_range_applied = false;
            }
            StretchPreset::Log10Db => {
                if let (Some(lo), Some(hi)) = (stats.db_p2, stats.db_p98) {
                    self.min = lo;
                    self.max = hi;
                } else {
                    self.min = -30.0;
                    self.max = 0.0;
                }
                self.custom_range_applied = false;
            }
            StretchPreset::Custom => {}
        }
    }

    pub(super) fn apply_saved(&mut self, saved: &LayerStyleSpec) {
        let Some(TrackStyleSpec::Scientific {
            stretch_preset,
            stretch_min,
            stretch_max,
            custom_stretch_range,
            colormap,
            invert_colormap,
        }) = &saved.track
        else {
            return;
        };
        if let Some(preset) = *stretch_preset {
            self.preset = preset;
        }
        if let (Some(lo), Some(hi)) = (*stretch_min, *stretch_max)
            && lo.is_finite()
            && hi.is_finite()
            && hi > lo
        {
            self.min = lo;
            self.max = hi;
            if *custom_stretch_range || *stretch_preset == Some(StretchPreset::Custom) {
                self.custom_range_applied = true;
            }
        }
        if let Some(cm) = *colormap {
            self.colormap = cm;
        }
        self.invert_colormap = *invert_colormap;
    }

    pub(super) fn on_stream_switched(&mut self, spec: TileStreamSpec) {
        if spec.is_scientific() {
            if self.last_scientific_band != Some(spec.band) {
                self.cancel_loading();
                self.stats_state = BandStatsState::NotRequested;
                self.custom_range_applied = false;
                if self.preset == StretchPreset::Custom {
                    self.preset = StretchPreset::Percentile2_98;
                }
                self.last_scientific_band = Some(spec.band);
            }
        } else {
            // Cancel any in-flight stats scan while away from Scientific,
            // preserving Ready stats/custom bounds if the user returns to the
            // same band.
            self.cancel_loading();
        }
    }

    pub(super) fn set_stretch_preset(&mut self, preset: StretchPreset) -> bool {
        if self.preset == preset && (preset == StretchPreset::Custom || !self.custom_range_applied)
        {
            return false;
        }
        self.preset = preset;
        if preset != StretchPreset::Custom {
            self.custom_range_applied = false;
            self.recompute_bounds_from_stats();
        }
        true
    }

    pub(super) fn set_stretch_range(&mut self, min: f64, max: f64) -> bool {
        let Some((lo, hi)) = normalize_stretch_range(self.min, self.max, min, max) else {
            return false;
        };
        self.min = lo;
        self.max = hi;
        self.custom_range_applied = true;
        if !self.preset.is_log10_db() {
            self.preset = StretchPreset::Custom;
        }
        true
    }

    pub(super) fn set_colormap(&mut self, colormap: ColormapId, invert: bool) -> bool {
        if self.colormap == colormap && self.invert_colormap == invert {
            return false;
        }
        self.colormap = colormap;
        self.invert_colormap = invert;
        true
    }
}

/// Live categorical (`R8Uint`/`R16Uint`) palette state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CategoricalStyle {
    pub(super) palette: CategoricalPaletteId,
}

fn default_categorical_palette(has_color_map: bool) -> CategoricalPaletteId {
    if has_color_map {
        CategoricalPaletteId::SourceColorMap
    } else {
        CategoricalPaletteId::DistinctClasses
    }
}

/// Live analytical terrain relief (`Hillshade`, `Slope`, `Aspect`, `Elevation`) style state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ReliefStyle {
    mode: ReliefMode,
    blend_mode: ReliefBlendMode,
    sun_azimuth_deg: f32,
    sun_altitude_deg: f32,
    z_factor: f32,
    slope_max_deg: f32,
    colormap: ColormapId,
    invert_colormap: bool,
    elev_min_m: f32,
    elev_max_m: f32,
    elev_colormap: ColormapId,
    elev_invert_colormap: bool,
}

impl Default for ReliefStyle {
    fn default() -> Self {
        Self {
            mode: ReliefMode::Hillshade,
            blend_mode: ReliefBlendMode::Normal,
            sun_azimuth_deg: DEFAULT_SUN_AZIMUTH_DEG,
            sun_altitude_deg: DEFAULT_SUN_ALTITUDE_DEG,
            z_factor: DEFAULT_Z_FACTOR,
            slope_max_deg: DEFAULT_SLOPE_MAX_DEG,
            colormap: ColormapId::Inferno,
            invert_colormap: false,
            elev_min_m: DEFAULT_ELEV_MIN_M,
            elev_max_m: DEFAULT_ELEV_MAX_M,
            elev_colormap: ColormapId::Terrain,
            elev_invert_colormap: false,
        }
    }
}

impl ReliefStyle {
    pub(super) const fn mode(&self) -> ReliefMode {
        self.mode
    }

    pub(super) const fn slope_max_deg(&self) -> f32 {
        self.slope_max_deg
    }

    pub(super) const fn blend_mode(&self) -> ReliefBlendMode {
        self.blend_mode
    }

    pub(super) const fn colormap(&self) -> ColormapId {
        self.colormap
    }

    pub(super) const fn invert_colormap(&self) -> bool {
        self.invert_colormap
    }

    pub(super) const fn elev_min_m(&self) -> f32 {
        self.elev_min_m
    }

    pub(super) const fn elev_max_m(&self) -> f32 {
        self.elev_max_m
    }

    pub(super) const fn elev_colormap(&self) -> ColormapId {
        self.elev_colormap
    }

    pub(super) const fn elev_invert_colormap(&self) -> bool {
        self.elev_invert_colormap
    }

    pub(super) const fn active_colormap(&self) -> ColormapId {
        match self.mode {
            ReliefMode::Elevation => self.elev_colormap,
            _ => self.colormap,
        }
    }

    pub(super) const fn active_invert_colormap(&self) -> bool {
        match self.mode {
            ReliefMode::Elevation => self.elev_invert_colormap,
            _ => self.invert_colormap,
        }
    }

    pub(super) fn is_default_untouched(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn apply_saved(&mut self, saved: &ReliefStyleSpec) {
        if let Some(mode) = saved.mode {
            self.mode = mode;
        }
        if let Some(blend) = saved.blend_mode {
            self.blend_mode = blend;
        }
        if let Some(az) = saved.sun_azimuth_deg {
            self.sun_azimuth_deg = clamp_sun_azimuth_deg(az);
        }
        if let Some(alt) = saved.sun_altitude_deg {
            self.sun_altitude_deg = clamp_sun_altitude_deg(alt);
        }
        if let Some(z) = saved.z_factor {
            self.z_factor = clamp_z_factor(z);
        }
        if let Some(slope_max) = saved.slope_max_deg {
            self.slope_max_deg = clamp_slope_max_deg(slope_max);
        }
        if let Some(cm) = saved.colormap {
            self.colormap = cm;
        }
        self.invert_colormap = saved.invert_colormap;
        if saved.elev_min_m.is_some() || saved.elev_max_m.is_some() {
            let (lo, hi) = clamp_elev_range_m(
                saved.elev_min_m.unwrap_or(self.elev_min_m),
                saved.elev_max_m.unwrap_or(self.elev_max_m),
            );
            self.elev_min_m = lo;
            self.elev_max_m = hi;
        }
        if let Some(cm) = saved.elev_colormap {
            self.elev_colormap = cm;
        }
        self.elev_invert_colormap = saved.elev_invert_colormap;
    }

    pub(super) fn apply_edit(&mut self, edit: ReliefEdit) -> bool {
        fn set_clamped(slot: &mut f32, value: f32) -> bool {
            if (*slot - value).abs() <= 1e-4 {
                false
            } else {
                *slot = value;
                true
            }
        }
        match edit {
            ReliefEdit::Mode(mode) => {
                if self.mode == mode {
                    false
                } else {
                    self.mode = mode;
                    true
                }
            }
            ReliefEdit::BlendMode(blend) => {
                if self.blend_mode == blend {
                    false
                } else {
                    self.blend_mode = blend;
                    true
                }
            }
            ReliefEdit::SunAzimuth(az) => {
                set_clamped(&mut self.sun_azimuth_deg, clamp_sun_azimuth_deg(az))
            }
            ReliefEdit::SunAltitude(alt) => {
                set_clamped(&mut self.sun_altitude_deg, clamp_sun_altitude_deg(alt))
            }
            ReliefEdit::ZFactor(z) => set_clamped(&mut self.z_factor, clamp_z_factor(z)),
            ReliefEdit::SlopeMaxDeg(deg) => {
                set_clamped(&mut self.slope_max_deg, clamp_slope_max_deg(deg))
            }
            ReliefEdit::Colormap { colormap, invert } => {
                if self.colormap == colormap && self.invert_colormap == invert {
                    false
                } else {
                    self.colormap = colormap;
                    self.invert_colormap = invert;
                    true
                }
            }
            ReliefEdit::ElevRangeM { min_m, max_m } => {
                let (lo, hi) = clamp_elev_range_m(min_m, max_m);
                let c0 = set_clamped(&mut self.elev_min_m, lo);
                let c1 = set_clamped(&mut self.elev_max_m, hi);
                c0 || c1
            }
            ReliefEdit::ElevColormap { colormap, invert } => {
                if self.elev_colormap == colormap && self.elev_invert_colormap == invert {
                    false
                } else {
                    self.elev_colormap = colormap;
                    self.elev_invert_colormap = invert;
                    true
                }
            }
        }
    }

    pub(super) fn to_track_params(self, scale: f32, offset: f32) -> ReliefTrackParams {
        ReliefTrackParams {
            scale,
            offset,
            mode: self.mode,
            blend_mode: self.blend_mode,
            sun_azimuth_deg: self.sun_azimuth_deg,
            sun_altitude_deg: self.sun_altitude_deg,
            z_factor: self.z_factor,
            slope_max_deg: self.slope_max_deg,
            elev_min_m: self.elev_min_m,
            elev_max_m: self.elev_max_m,
            colormap: self.active_colormap(),
            invert_colormap: self.active_invert_colormap(),
        }
    }

    pub(super) fn to_summary(
        self,
        scale: f64,
        offset: f64,
        vertical_label: Option<String>,
        gutter_fallback: bool,
    ) -> ReliefSummary {
        ReliefSummary {
            mode: self.mode,
            blend_mode: self.blend_mode,
            sun_azimuth_deg: self.sun_azimuth_deg,
            sun_altitude_deg: self.sun_altitude_deg,
            z_factor: self.z_factor,
            slope_max_deg: self.slope_max_deg,
            colormap: self.colormap,
            invert_colormap: self.invert_colormap,
            elev_min_m: self.elev_min_m,
            elev_max_m: self.elev_max_m,
            elev_colormap: self.elev_colormap,
            elev_invert_colormap: self.elev_invert_colormap,
            scale,
            offset,
            vertical_label,
            gutter_fallback,
        }
    }

    pub(super) fn to_spec_with_default_blend(
        self,
        default_blend: ReliefBlendMode,
    ) -> ReliefStyleSpec {
        let def = Self::default();
        ReliefStyleSpec {
            mode: (self.mode != def.mode).then_some(self.mode),
            blend_mode: (self.blend_mode != default_blend).then_some(self.blend_mode),
            sun_azimuth_deg: ((self.sun_azimuth_deg - def.sun_azimuth_deg).abs() > 1e-4)
                .then_some(self.sun_azimuth_deg),
            sun_altitude_deg: ((self.sun_altitude_deg - def.sun_altitude_deg).abs() > 1e-4)
                .then_some(self.sun_altitude_deg),
            z_factor: ((self.z_factor - def.z_factor).abs() > 1e-4).then_some(self.z_factor),
            slope_max_deg: ((self.slope_max_deg - def.slope_max_deg).abs() > 1e-4)
                .then_some(self.slope_max_deg),
            colormap: (self.colormap != def.colormap).then_some(self.colormap),
            invert_colormap: self.invert_colormap,
            elev_min_m: ((self.elev_min_m - def.elev_min_m).abs() > 1e-4)
                .then_some(self.elev_min_m),
            elev_max_m: ((self.elev_max_m - def.elev_max_m).abs() > 1e-4)
                .then_some(self.elev_max_m),
            elev_colormap: (self.elev_colormap != def.elev_colormap).then_some(self.elev_colormap),
            elev_invert_colormap: self.elev_invert_colormap,
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Sparse domain snapshot of terrain relief parameters for persistence/reload.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ReliefStyleSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mode: Option<ReliefMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) blend_mode: Option<ReliefBlendMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sun_azimuth_deg: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sun_altitude_deg: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) z_factor: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) slope_max_deg: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) colormap: Option<ColormapId>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) invert_colormap: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) elev_min_m: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) elev_max_m: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) elev_colormap: Option<ColormapId>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) elev_invert_colormap: bool,
}

impl ReliefStyleSpec {
    pub(crate) fn is_default(&self) -> bool {
        self.mode.is_none()
            && self.blend_mode.is_none()
            && self.sun_azimuth_deg.is_none()
            && self.sun_altitude_deg.is_none()
            && self.z_factor.is_none()
            && self.slope_max_deg.is_none()
            && self.colormap.is_none()
            && !self.invert_colormap
            && self.elev_min_m.is_none()
            && self.elev_max_m.is_none()
            && self.elev_colormap.is_none()
            && !self.elev_invert_colormap
    }

    pub(crate) fn sanitize(&mut self) {
        self.sun_azimuth_deg = self.sun_azimuth_deg.map(clamp_sun_azimuth_deg);
        self.sun_altitude_deg = self.sun_altitude_deg.map(clamp_sun_altitude_deg);
        self.z_factor = self.z_factor.map(clamp_z_factor);
        self.slope_max_deg = self.slope_max_deg.map(clamp_slope_max_deg);
        if self.elev_min_m.is_some() || self.elev_max_m.is_some() {
            let (lo, hi) = clamp_elev_range_m(
                self.elev_min_m.unwrap_or(DEFAULT_ELEV_MIN_M),
                self.elev_max_m.unwrap_or(DEFAULT_ELEV_MAX_M),
            );
            if self.elev_min_m.is_some() {
                self.elev_min_m = Some(lo);
            }
            if self.elev_max_m.is_some() {
                self.elev_max_m = Some(hi);
            }
        }
    }
}

/// Cohesive per-layer analytical style state: selectable band options, active
/// track classification (decoupled from `gutter = 0` oversized-chunk fallback),
/// optional embedded TIFF ColorMap, live scientific stretch/colormap/stats
/// state, categorical palette selection, and terrain relief parameters.
pub(super) struct LayerStyle {
    band_options: Vec<LayerBandOption>,
    active_track: TrackKind,
    custom_color_map: Option<Arc<[[u8; 4]]>>,
    scientific: ScientificStyle,
    categorical: CategoricalStyle,
    relief: ReliefStyle,
    nodata_override: NodataOverride,
}

impl LayerStyle {
    pub(super) fn new(
        source: &dyn RasterSource,
        requested_spec: TileStreamSpec,
        active_spec: TileStreamSpec,
        saved: Option<&LayerStyleSpec>,
    ) -> Self {
        let band_options = build_band_options(source.description());
        let custom_color_map = source.color_map();
        let active_track = if requested_spec.gutter > 0
            && active_spec.format == PixelFormat::R32Float
            && active_spec.band == requested_spec.band
        {
            TrackKind::Relief
        } else {
            TrackKind::from_spec(active_spec)
        };
        let mut scientific = ScientificStyle {
            last_scientific_band: active_spec.is_scientific().then_some(active_spec.band),
            ..ScientificStyle::default()
        };
        let mut categorical = CategoricalStyle {
            palette: default_categorical_palette(custom_color_map.is_some()),
        };
        let mut relief = ReliefStyle::default();
        let mut nodata_override = NodataOverride::Source;
        if let Some(saved) = saved {
            scientific.apply_saved(saved);
            match &saved.track {
                Some(TrackStyleSpec::Categorical { palette: Some(pal) })
                    if *pal != CategoricalPaletteId::SourceColorMap
                        || custom_color_map.is_some() =>
                {
                    categorical.palette = *pal;
                }
                Some(TrackStyleSpec::Relief(saved_relief)) => {
                    relief.apply_saved(saved_relief);
                }
                _ => {}
            }
            nodata_override = saved.nodata_override.sanitized();
        }
        Self {
            band_options,
            active_track,
            custom_color_map,
            scientific,
            categorical,
            relief,
            nodata_override,
        }
    }

    pub(super) const fn active_track(&self) -> TrackKind {
        self.active_track
    }

    pub(super) const fn is_relief(&self) -> bool {
        matches!(self.active_track, TrackKind::Relief)
    }

    pub(super) fn scientific(&self) -> &ScientificStyle {
        &self.scientific
    }

    pub(super) fn scientific_mut(&mut self) -> &mut ScientificStyle {
        &mut self.scientific
    }

    pub(super) fn relief(&self) -> &ReliefStyle {
        &self.relief
    }

    pub(super) fn categorical_palette(&self) -> CategoricalPaletteId {
        self.categorical.palette
    }

    pub(super) fn has_source_color_map(&self) -> bool {
        self.custom_color_map.is_some()
    }

    pub(super) fn custom_color_map(&self) -> Option<&Arc<[[u8; 4]]>> {
        self.custom_color_map.as_ref()
    }

    pub(super) fn band_options(&self) -> &[LayerBandOption] {
        &self.band_options
    }

    pub(super) fn set_nodata_override(&mut self, nodata: NodataOverride) -> bool {
        let sanitized = nodata.sanitized();
        if self.nodata_override == sanitized {
            return false;
        }
        self.nodata_override = sanitized;
        true
    }

    pub(super) fn on_stream_switched(&mut self, requested_spec: TileStreamSpec) -> bool {
        let next_track = TrackKind::from_spec(requested_spec);
        let track_changed = self.active_track != next_track;
        self.active_track = next_track;
        if next_track == TrackKind::Scientific {
            self.scientific.on_stream_switched(requested_spec);
        } else {
            self.scientific.cancel_loading();
        }
        track_changed
    }

    pub(super) fn apply_edit(&mut self, edit: SingleRasterEdit) -> bool {
        match edit {
            SingleRasterEdit::StretchPreset(preset) => self.set_stretch_preset(preset),
            SingleRasterEdit::StretchRange { min, max } => self.set_stretch_range(min, max),
            SingleRasterEdit::Colormap { colormap, invert } => self.set_colormap(colormap, invert),
            SingleRasterEdit::CategoricalPalette(palette) => self.set_categorical_palette(palette),
            SingleRasterEdit::SetNodataOverride(nodata) => self.set_nodata_override(nodata),
            SingleRasterEdit::Relief(relief_edit) => self.relief.apply_edit(relief_edit),
            SingleRasterEdit::LocalLensStyle(_) => false,
        }
    }

    pub(super) fn set_stretch_preset(&mut self, preset: StretchPreset) -> bool {
        self.scientific.set_stretch_preset(preset)
    }

    pub(super) fn set_stretch_range(&mut self, min: f64, max: f64) -> bool {
        self.scientific.set_stretch_range(min, max)
    }

    pub(super) fn set_colormap(&mut self, colormap: ColormapId, invert: bool) -> bool {
        self.scientific.set_colormap(colormap, invert)
    }

    pub(super) fn set_categorical_palette(&mut self, palette: CategoricalPaletteId) -> bool {
        if palette == CategoricalPaletteId::SourceColorMap && self.custom_color_map.is_none() {
            return false;
        }
        if self.categorical.palette == palette {
            return false;
        }
        self.categorical.palette = palette;
        true
    }

    pub(super) fn saved_style(
        &self,
        source: &dyn RasterSource,
        spec: TileStreamSpec,
    ) -> Option<LayerStyleSpec> {
        let default_cat = default_categorical_palette(self.custom_color_map.is_some());
        if spec == source.default_stream_spec()
            && self.active_track == TrackKind::Display
            && spec.format == PixelFormat::Rgba8UnormSrgb
            && self.scientific.is_default_untouched()
            && self.categorical.palette == default_cat
            && self.relief.is_default_untouched()
            && self.nodata_override.is_source_default()
        {
            return None;
        }
        let track_kind =
            if self.active_track == TrackKind::Relief && spec.format == PixelFormat::R32Float {
                TrackKind::Relief
            } else {
                TrackKind::from_spec(spec)
            };
        let (band_index, band_name) = match (spec.band, track_kind) {
            (_, TrackKind::Display) => (None, None),
            (
                BandKey::Index(i),
                TrackKind::Scientific | TrackKind::Categorical | TrackKind::Relief,
            ) => (Some(i), None),
            (
                BandKey::Named(_),
                TrackKind::Scientific | TrackKind::Categorical | TrackKind::Relief,
            ) => {
                let name = source
                    .description()
                    .band_info(spec.band)
                    .and_then(|info| info.name.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                (None, name)
            }
            _ => (None, None),
        };
        let track = match track_kind {
            TrackKind::Display => TrackStyleSpec::Display,
            TrackKind::Scientific => {
                let is_default_preset = self.scientific.preset == StretchPreset::Percentile2_98;
                let include_bounds = self.scientific.custom_range_applied
                    || self.scientific.preset == StretchPreset::Custom
                    || self.scientific.stats().is_some();
                TrackStyleSpec::Scientific {
                    stretch_preset: (!is_default_preset).then_some(self.scientific.preset),
                    stretch_min: include_bounds.then_some(self.scientific.min),
                    stretch_max: include_bounds.then_some(self.scientific.max),
                    custom_stretch_range: self.scientific.custom_range_applied,
                    colormap: (self.scientific.colormap != ColormapId::Viridis)
                        .then_some(self.scientific.colormap),
                    invert_colormap: self.scientific.invert_colormap,
                }
            }
            TrackKind::Categorical => TrackStyleSpec::Categorical {
                palette: (self.categorical.palette != default_cat)
                    .then_some(self.categorical.palette),
            },
            TrackKind::Relief => TrackStyleSpec::Relief(
                self.relief
                    .to_spec_with_default_blend(ReliefBlendMode::Normal),
            ),
        };
        Some(LayerStyleSpec {
            band_index,
            band_name,
            track: Some(track),
            nodata_override: self.nodata_override,
        })
    }
}

/// One selectable band/track entry in the Layer Card dropdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LayerBandOption {
    pub(crate) label: String,
    pub(crate) short_label: String,
    pub(crate) track: TrackKind,
    pub(crate) spec: TileStreamSpec,
}

/// Build the ordered list of selectable streams for `desc`.
pub(super) fn build_band_options(desc: &RasterDescription) -> Vec<LayerBandOption> {
    let mut opts = Vec::new();
    opts.push(LayerBandOption {
        label: "Display (RGB)".to_owned(),
        short_label: "Display".to_owned(),
        track: TrackKind::Display,
        spec: DISPLAY_STREAM_SPEC,
    });
    let data_bands: Vec<&BandInfo> = desc
        .bands
        .iter()
        .filter(|b| matches!(b.band_key, BandKey::Index(_) | BandKey::Named(_)))
        .collect();
    let band_count = data_bands.len();
    let has_vertical_meta = desc.vertical_datum.is_some() || desc.vertical_units.is_some();
    for info in data_bands {
        let base_label = format_band_label(info);
        let sci_spec =
            preferred_scientific_stream_spec(desc, info.band_key, NodataOverride::Source);
        opts.push(LayerBandOption {
            label: format!("{base_label} · Scientific"),
            short_label: base_label.clone(),
            track: TrackKind::Scientific,
            spec: sci_spec,
        });
        let allow_relief = info.pixel_format == PixelFormat::R32Float
            && (band_count <= 2
                || has_vertical_meta
                || matches!(
                    info.sample_type,
                    SampleType::F16 | SampleType::F32 | SampleType::F64
                ));
        if allow_relief {
            opts.push(LayerBandOption {
                label: format!("{base_label} · Terrain Relief (DEM)"),
                short_label: base_label.clone(),
                track: TrackKind::Relief,
                spec: relief_stream_spec_for_band(info.band_key),
            });
        }
        if let Some(cat_fmt) = info.sample_type.categorical_pixel_format() {
            let fmt_tag = match cat_fmt {
                PixelFormat::R8Uint => "u8",
                PixelFormat::R16Uint => "u16",
                _ => "uint",
            };
            opts.push(LayerBandOption {
                label: format!("{base_label} · Categorical ({fmt_tag})"),
                short_label: base_label,
                track: TrackKind::Categorical,
                spec: stream_spec_for_band(info.band_key, cat_fmt),
            });
        }
    }
    opts
}

pub(super) fn format_band_label(info: &BandInfo) -> String {
    match (&info.band_key, &info.name) {
        (BandKey::Named(_), Some(name)) if !name.is_empty() => name.clone(),
        (_, Some(name)) if !name.is_empty() => format!("Band {} ({name})", info.index + 1),
        _ => format!("Band {}", info.index + 1),
    }
}

fn is_nodata_source_default(value: &NodataOverride) -> bool {
    value.is_source_default()
}

/// Discriminated per-track rendering style on [`LayerStyleSpec`]: each track
/// persists only its own non-default fields with zero opposite-track clutter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum TrackStyleSpec {
    Display,
    Scientific {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stretch_preset: Option<StretchPreset>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stretch_min: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stretch_max: Option<f64>,
        #[serde(default, skip_serializing_if = "is_false")]
        custom_stretch_range: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        colormap: Option<ColormapId>,
        #[serde(default, skip_serializing_if = "is_false")]
        invert_colormap: bool,
    },
    Categorical {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        palette: Option<CategoricalPaletteId>,
    },
    Relief(ReliefStyleSpec),
}

impl TrackStyleSpec {
    pub(crate) const fn kind(&self) -> TrackKind {
        match self {
            Self::Display => TrackKind::Display,
            Self::Scientific { .. } => TrackKind::Scientific,
            Self::Categorical { .. } => TrackKind::Categorical,
            Self::Relief(_) => TrackKind::Relief,
        }
    }

    pub(crate) fn sanitize(&mut self) {
        match self {
            Self::Display | Self::Categorical { .. } => {}
            Self::Scientific {
                stretch_min,
                stretch_max,
                ..
            } => {
                *stretch_min = stretch_min.filter(|v| v.is_finite());
                *stretch_max = stretch_max.filter(|v| v.is_finite());
            }
            Self::Relief(relief) => relief.sanitize(),
        }
    }
}

/// Sparse persisted snapshot of a single-raster layer's analytical rendering
/// style, discriminated by active [`TrackStyleSpec`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct LayerStyleSpec {
    /// Selected band index (`None` = Display composite or named variable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) band_index: Option<u16>,
    /// Selected named variable (`BandKey::Named`) persisted as its raw variable
    /// name (never the FNV-1a hash) so session JSON stays human-readable and
    /// hash-independent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) band_name: Option<String>,
    /// Active track and its track-specific sparse style overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) track: Option<TrackStyleSpec>,
    /// Decode-time user NoData / black-collar override.
    #[serde(default, skip_serializing_if = "is_nodata_source_default")]
    pub(crate) nodata_override: NodataOverride,
}

impl LayerStyleSpec {
    /// Preset categorical style for ESA Sentinel-2 L2A Scene Classification
    /// Layer (`SCL`) assets (`Band 0`, `Categorical` track, `Sentinel2Scl`
    /// palette).
    pub(crate) fn sentinel2_scl() -> Self {
        Self {
            band_index: Some(0),
            track: Some(TrackStyleSpec::Categorical {
                palette: Some(CategoricalPaletteId::Sentinel2Scl),
            }),
            ..Self::default()
        }
    }

    pub(crate) fn sanitize(&mut self) {
        self.band_name = self
            .band_name
            .take()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(track) = &mut self.track {
            track.sanitize();
        }
        self.nodata_override = self.nodata_override.sanitized();
    }

    fn resolve_band(&self) -> BandKey {
        if let Some(name) = self
            .band_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            BandKey::named(name)
        } else {
            BandKey::Index(self.band_index.unwrap_or(0))
        }
    }

    /// Resolve a target [`TileStreamSpec`] against `desc`, if valid, with
    /// sanitized `nodata_override` applied once across all tracks.
    pub(crate) fn resolve_stream_spec(&self, desc: &RasterDescription) -> Option<TileStreamSpec> {
        let track = self.track.as_ref()?.kind();
        let nodata_override = self.nodata_override.sanitized();
        match track {
            TrackKind::Display => Some(DISPLAY_STREAM_SPEC.with_nodata_override(nodata_override)),
            TrackKind::Scientific => {
                let band = self.resolve_band();
                desc.band_info(band)?;
                Some(preferred_scientific_stream_spec(
                    desc,
                    band,
                    nodata_override,
                ))
            }
            TrackKind::Relief => {
                let band = self.resolve_band();
                desc.band_info(band)?;
                Some(relief_stream_spec_for_band(band).with_nodata_override(nodata_override))
            }
            TrackKind::Categorical => {
                let band = self.resolve_band();
                let info = desc.band_info(band)?;
                let fmt = info.sample_type.categorical_pixel_format()?;
                Some(stream_spec_for_band(band, fmt).with_nodata_override(nodata_override))
            }
        }
    }
}
