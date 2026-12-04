//! Forward-compatible `serde` deserialization helpers and non-1:1 wire DTOs
//! ([`SceneClockWire`]) shared across persisted JSON schemas.
//!
//! Domain types with 1:1 wire shapes (`BandExpr`, `DiffSign`, `QaMaskSchema`,
//! `CustomTmParams`, `DatumPreset`, `LinearUnit`, `NodataOverride`) derive or
//! implement `serde` directly in `veldmap-core`.

use serde::{Deserialize, Deserializer, Serialize};
use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};

/// Deserialize an `Option<T>` lossily: if the field is present with an unknown
/// string or object variant from a newer additive `v1.x` VeldMap release, log
/// a warning and return `Ok(None)` instead of failing the whole JSON file.
/// Primitive type mismatches (numbers, booleans, arrays) return a serde error
/// so corrupt files trigger `.corrupt` backup recovery.
pub fn deserialize_lossy_opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: for<'a> Deserialize<'a>,
{
    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    match &value {
        serde_json::Value::String(_) | serde_json::Value::Object(_) => {
            match serde_json::from_value::<T>(value) {
                Ok(parsed) => Ok(Some(parsed)),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Ignoring unrecognized optional wire value; falling back to None"
                    );
                    Ok(None)
                }
            }
        }
        other => Err(serde::de::Error::custom(format!(
            "expected null, string, or object for optional wire value, found {other}"
        ))),
    }
}

/// Forward-compatible deserializer for string-encoded enums (e.g. settings):
/// unknown string variants written by newer `v1.x` versions warn and fall back
/// to `T::default()`, while non-string JSON (such as `123` or `{}`) errors so
/// corrupt files trigger `.corrupt` backup recovery.
pub fn deserialize_lossy_str_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: for<'a> Deserialize<'a> + Default,
{
    let raw = String::deserialize(deserializer)?;
    let de = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(&raw);
    Ok(T::deserialize(de).unwrap_or_else(|_| {
        tracing::warn!(
            variant = %raw,
            "Unknown string enum variant in persisted JSON; falling back to default"
        );
        T::default()
    }))
}

/// Forward-compatible deserializer for internally-tagged JSON object enum
/// fields (e.g. `TimelineCompareMode`, `SceneTemporalModeWire`,
/// `VectorFillMode`, `BandMathMode`): unknown future object tag variants
/// warn and fall back to `T::default()`, while non-object JSON (including bare
/// strings like `"bad"`, numbers, booleans, arrays) or malformed fields inside
/// recognized variants error as corrupt JSON.
pub fn deserialize_lossy_tagged_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: for<'a> Deserialize<'a> + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let Some(obj) = value.as_object() else {
        return Err(serde::de::Error::custom(format!(
            "expected JSON object for tagged enum, found {value}"
        )));
    };
    let tag_hint = obj
        .get("kind")
        .or_else(|| obj.get("mode"))
        .or_else(|| obj.get("source"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    match serde_json::from_value::<T>(value) {
        Ok(parsed) => Ok(parsed),
        Err(err) => {
            let msg = err.to_string();
            if tag_hint.is_some() && msg.starts_with("unknown variant ") {
                tracing::warn!(
                    variant = tag_hint.as_deref().unwrap_or(""),
                    error = %msg,
                    "Unknown tagged enum variant in persisted JSON; falling back to default"
                );
                Ok(T::default())
            } else {
                Err(serde::de::Error::custom(msg))
            }
        }
    }
}

/// Forward-compatible optional deserializer for internally-tagged JSON object
/// enum fields (e.g. `SceneClockWire::mode`): `null`/missing returns `Ok(None)`,
/// unknown future object tag variants warn and return `Ok(None)`, while
/// non-object JSON (primitives, bare strings, arrays) or malformed fields inside
/// recognized variants error as corrupt JSON.
pub fn deserialize_lossy_tagged_opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: for<'a> Deserialize<'a>,
{
    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let Some(obj) = value.as_object() else {
        return Err(serde::de::Error::custom(format!(
            "expected JSON object for tagged enum, found {value}"
        )));
    };
    let tag_hint = obj
        .get("kind")
        .or_else(|| obj.get("mode"))
        .or_else(|| obj.get("source"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    match serde_json::from_value::<T>(value) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(err) => {
            let msg = err.to_string();
            if tag_hint.is_some() && msg.starts_with("unknown variant ") {
                tracing::warn!(
                    variant = tag_hint.as_deref().unwrap_or(""),
                    error = %msg,
                    "Unknown optional tagged enum variant in persisted JSON; falling back to None"
                );
                Ok(None)
            } else {
                Err(serde::de::Error::custom(msg))
            }
        }
    }
}

/// Forward-compatible deserializer for arrays of internally-tagged JSON objects
/// (such as `WorkspaceSnapshot::open_layers`), returning positional `Option<T>`
/// slots (`None` for unrecognized future tagged object variants, with a
/// `tracing::warn!`) so callers holding positional cross-references (such as
/// `SavedSwipeState`) can deterministically remap surviving indices.
///
/// Structural corruption (non-array container, non-object elements, missing tag
/// field, or invalid field types inside a recognized variant) still returns a
/// serde error so corrupt files fail loudly / trigger `.corrupt` recovery.
pub fn deserialize_lossy_tagged_vec_slots<'de, D, T>(
    deserializer: D,
) -> Result<Vec<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: for<'a> Deserialize<'a>,
{
    let raw_items = Vec::<serde_json::Value>::deserialize(deserializer)?;
    let mut out = Vec::with_capacity(raw_items.len());
    for (idx, value) in raw_items.into_iter().enumerate() {
        let Some(obj) = value.as_object() else {
            return Err(serde::de::Error::custom(format!(
                "expected JSON object at array index {idx}, found {value}"
            )));
        };
        let tag_hint = obj
            .get("kind")
            .or_else(|| obj.get("mode"))
            .or_else(|| obj.get("source"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        match serde_json::from_value::<T>(value) {
            Ok(parsed) => out.push(Some(parsed)),
            Err(err) => {
                let msg = err.to_string();
                if tag_hint.is_some() && msg.starts_with("unknown variant ") {
                    tracing::warn!(
                        index = idx,
                        variant = tag_hint.as_deref().unwrap_or(""),
                        error = %msg,
                        "Skipping unrecognized future tagged entry in persisted JSON array"
                    );
                    out.push(None);
                } else {
                    return Err(serde::de::Error::custom(format!(
                        "invalid entry at array index {idx}: {msg}"
                    )));
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// SceneClock (intentionally non-1:1: omits ephemeral `auto_stream_paused`,
// writes both `active_unix_secs` and ISO `active_date` fallback, clamps mode)
// ---------------------------------------------------------------------------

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

/// Canonical wire DTO for [`SceneEpochComparison`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneEpochComparisonWire {
    pub epoch_a_unix_secs: i64,
    pub epoch_b_unix_secs: i64,
}

impl From<SceneEpochComparison> for SceneEpochComparisonWire {
    fn from(c: SceneEpochComparison) -> Self {
        Self {
            epoch_a_unix_secs: c.epoch_a_unix_secs,
            epoch_b_unix_secs: c.epoch_b_unix_secs,
        }
    }
}

impl From<SceneEpochComparisonWire> for SceneEpochComparison {
    fn from(w: SceneEpochComparisonWire) -> Self {
        Self::new(w.epoch_a_unix_secs, w.epoch_b_unix_secs)
    }
}

/// Canonical wire DTO for [`SceneClock`].
///
/// Ephemeral session controls such as `auto_stream_paused` (`Pause / Metered`)
/// are intentionally omitted from the wire representation so restarts and
/// project imports always resume live streaming unless `Offline Mode` is
/// enabled.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SceneClockWire {
    /// Active UTC timestamp in seconds (takes precedence when present).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_unix_secs: Option<i64>,
    /// Human-readable ISO date `YYYY-MM-DD` fallback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_date: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lossy_tagged_opt"
    )]
    pub mode: Option<SceneTemporalModeWire>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lossy_opt"
    )]
    pub comparison: Option<SceneEpochComparisonWire>,
}

impl From<&SceneClock> for SceneClockWire {
    fn from(clock: &SceneClock) -> Self {
        Self {
            active_unix_secs: Some(clock.active_unix_secs()),
            active_date: Some(clock.active_date_iso()),
            mode: Some(SceneTemporalModeWire::from(clock.mode())),
            comparison: clock.comparison().map(SceneEpochComparisonWire::from),
        }
    }
}

impl From<&SceneClockWire> for SceneClock {
    fn from(wire: &SceneClockWire) -> Self {
        let mut clock = SceneClock::recent_live();
        if let Some(ts) = wire.active_unix_secs {
            clock.set_active_unix_secs(ts);
        } else if let Some(date) = wire.active_date.as_deref().and_then(UtcDate::parse_iso) {
            clock.set_active_date(date);
        }
        if let Some(mode) = wire.mode {
            clock.set_mode(SceneTemporalMode::from(mode));
        }
        if let Some(comp) = wire.comparison {
            clock.pin_comparison(SceneEpochComparison::from(comp));
        }
        clock
    }
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;
