//! Canonical `serde` wire DTOs ([`SceneClockWire`]) shared across persisted
//! JSON schemas.
//!
//! Domain types with 1:1 wire shapes (`BandExpr`, `DiffSign`, `QaMaskSchema`,
//! `CustomTmParams`, `DatumPreset`, `LinearUnit`, `NodataOverride`) derive or
//! implement `serde` directly in `veldmap-core`.

use serde::{Deserialize, Serialize};
use veldmap_core::clock::{
    DEFAULT_COMPOSITE_WINDOW_DAYS, SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate,
};

/// Canonical wire DTO for [`SceneTemporalMode`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SceneTemporalModeWire {
    #[default]
    SinglePass,
    CloudFreeComposite {
        window_days: u16,
    },
}

impl From<SceneTemporalMode> for SceneTemporalModeWire {
    fn from(mode: SceneTemporalMode) -> Self {
        match mode {
            SceneTemporalMode::SinglePass => Self::SinglePass,
            SceneTemporalMode::CloudFreeComposite { window_days } => {
                Self::CloudFreeComposite { window_days }
            }
        }
    }
}

impl From<SceneTemporalModeWire> for SceneTemporalMode {
    fn from(wire: SceneTemporalModeWire) -> Self {
        match wire {
            SceneTemporalModeWire::SinglePass => Self::SinglePass,
            SceneTemporalModeWire::CloudFreeComposite { window_days } => {
                Self::cloud_free_composite(window_days)
            }
        }
    }
}

/// Canonical wire DTO for [`SceneEpochComparison`] serialized as clean ISO-8601
/// UTC calendar dates (`YYYY-MM-DD`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneCompareDatesWire {
    pub a: String,
    pub b: String,
}

impl From<SceneEpochComparison> for SceneCompareDatesWire {
    fn from(c: SceneEpochComparison) -> Self {
        Self {
            a: c.epoch_a_date().format_iso(),
            b: c.epoch_b_date().format_iso(),
        }
    }
}

impl SceneCompareDatesWire {
    /// Parse `(a, b)` ISO dates into a [`SceneEpochComparison`].
    #[must_use]
    pub fn to_comparison(&self) -> Option<SceneEpochComparison> {
        let a = UtcDate::parse_iso(&self.a)?;
        let b = UtcDate::parse_iso(&self.b)?;
        Some(SceneEpochComparison::from_dates(a, b))
    }
}

/// Canonical wire DTO for [`SceneClock`] using clean ISO-8601 UTC dates.
///
/// Ephemeral session controls such as `auto_stream_paused` (`Pause / Metered`)
/// are intentionally omitted from the wire representation so restarts and
/// project imports always resume live streaming unless `Offline Mode` is
/// enabled.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SceneClockWire {
    /// Active UTC calendar date (`YYYY-MM-DD`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub active_date: String,
    /// Temporal compositing mode (omitted when matching the default 14-day
    /// cloud-free composite).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SceneTemporalModeWire>,
    /// Optional dual-epoch comparison dates (`YYYY-MM-DD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare_dates: Option<SceneCompareDatesWire>,
}

impl From<&SceneClock> for SceneClockWire {
    fn from(clock: &SceneClock) -> Self {
        let is_default_mode = clock.mode()
            == SceneTemporalMode::CloudFreeComposite {
                window_days: DEFAULT_COMPOSITE_WINDOW_DAYS,
            };
        Self {
            active_date: clock.active_date_iso(),
            mode: (!is_default_mode).then(|| SceneTemporalModeWire::from(clock.mode())),
            compare_dates: clock.comparison().map(SceneCompareDatesWire::from),
        }
    }
}

impl From<&SceneClockWire> for SceneClock {
    fn from(wire: &SceneClockWire) -> Self {
        let mut clock = SceneClock::recent_live();
        if let Some(date) = UtcDate::parse_iso(&wire.active_date) {
            clock.set_active_date(date);
        }
        if let Some(mode) = wire.mode {
            clock.set_mode(SceneTemporalMode::from(mode));
        }
        if let Some(comp) = wire
            .compare_dates
            .as_ref()
            .and_then(SceneCompareDatesWire::to_comparison)
        {
            clock.pin_comparison(comp);
        }
        clock
    }
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;
