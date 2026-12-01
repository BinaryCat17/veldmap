//! Canonical `serde` wire DTOs for `serde`-free [`veldmap_core`] domain types.
//!
//! Defined once in `veldmap-storage` and re-exported to `veldmap-app` so
//! `veldmap-core` stays permanently free of `serde` derives, `veldmap-app`
//! stays free of `serde_json`, and wire schemas are never duplicated across
//! crates.

use serde::{Deserialize, Deserializer, Serialize};
use veldmap_core::clock::{SceneClock, SceneEpochComparison, SceneTemporalMode, UtcDate};
use veldmap_core::domain::{QaBitDef, QaClassDef, QaMaskSchema};
use veldmap_core::expr::{BandExpr, BandExprError, DiffSign};
use veldmap_core::geo::{CustomTmParams, DatumPreset, LinearUnit};
use veldmap_core::tile::NodataOverride;

/// Deserialize an `Option<T>` lossily: if the field is present with an unknown
/// string or object variant from a newer VeldMap version, log a warning and
/// return `Ok(None)` instead of failing the whole JSON file. Primitive type
/// mismatches (numbers, booleans, arrays) return a serde error so corrupt files
/// trigger `.corrupt` backup recovery.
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
/// unknown string variants written by newer versions warn and fall back to
/// `T::default()`, while non-string JSON (such as `123` or `{}`) errors so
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
/// `VectorFillMode`, `SavedBandMathMode`): unknown future object tag variants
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
// BandExpr & DiffSign
// ---------------------------------------------------------------------------

/// Canonical string-encoded wire representation of [`BandExpr`]
/// (e.g. `"(b0 - b1) / (b0 + b1)"`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BandExprWire(pub String);

impl BandExprWire {
    /// Construct from a compiled/valid [`BandExpr`].
    #[must_use]
    pub fn from_expr(expr: &BandExpr) -> Self {
        Self(expr.format_expr())
    }

    /// Parse and validate into a bounded [`BandExpr`].
    pub fn to_expr(&self) -> Result<BandExpr, BandExprError> {
        BandExpr::parse(&self.0)
    }
}

/// Canonical wire DTO for [`DiffSign`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSignWire {
    #[default]
    PostMinusPre,
    PreMinusPost,
}

impl From<DiffSign> for DiffSignWire {
    fn from(sign: DiffSign) -> Self {
        match sign {
            DiffSign::PostMinusPre => Self::PostMinusPre,
            DiffSign::PreMinusPost => Self::PreMinusPost,
        }
    }
}

impl From<DiffSignWire> for DiffSign {
    fn from(wire: DiffSignWire) -> Self {
        match wire {
            DiffSignWire::PostMinusPre => Self::PostMinusPre,
            DiffSignWire::PreMinusPost => Self::PreMinusPost,
        }
    }
}

// ---------------------------------------------------------------------------
// QaMaskSchema
// ---------------------------------------------------------------------------

/// Canonical wire DTO for [`QaClassDef`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaClassDefWire {
    pub value: u8,
    pub label: String,
    #[serde(default)]
    pub quick_toggle: bool,
}

impl From<&QaClassDef> for QaClassDefWire {
    fn from(c: &QaClassDef) -> Self {
        Self {
            value: c.value,
            label: c.label.clone(),
            quick_toggle: c.quick_toggle,
        }
    }
}

impl From<&QaClassDefWire> for QaClassDef {
    fn from(c: &QaClassDefWire) -> Self {
        Self {
            value: c.value,
            label: c.label.clone(),
            quick_toggle: c.quick_toggle,
        }
    }
}

/// Canonical wire DTO for [`QaBitDef`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaBitDefWire {
    pub bit: u8,
    pub label: String,
    #[serde(default)]
    pub quick_toggle: bool,
}

impl From<&QaBitDef> for QaBitDefWire {
    fn from(b: &QaBitDef) -> Self {
        Self {
            bit: b.bit,
            label: b.label.clone(),
            quick_toggle: b.quick_toggle,
        }
    }
}

impl From<&QaBitDefWire> for QaBitDef {
    fn from(b: &QaBitDefWire) -> Self {
        Self {
            bit: b.bit,
            label: b.label.clone(),
            quick_toggle: b.quick_toggle,
        }
    }
}

/// Canonical wire DTO for [`QaMaskSchema`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QaMaskSchemaWire {
    ClassIndexMask {
        id: String,
        name: String,
        #[serde(default)]
        classes: Vec<QaClassDefWire>,
        default_masked_bits: u32,
    },
    BitfieldMask {
        id: String,
        name: String,
        #[serde(default)]
        bits: Vec<QaBitDefWire>,
        default_masked_bits: u32,
    },
}

impl From<&QaMaskSchema> for QaMaskSchemaWire {
    fn from(schema: &QaMaskSchema) -> Self {
        match schema {
            QaMaskSchema::ClassIndexMask {
                id,
                name,
                classes,
                default_masked_bits,
            } => Self::ClassIndexMask {
                id: id.clone(),
                name: name.clone(),
                classes: classes.iter().map(QaClassDefWire::from).collect(),
                default_masked_bits: *default_masked_bits,
            },
            QaMaskSchema::BitfieldMask {
                id,
                name,
                bits,
                default_masked_bits,
            } => Self::BitfieldMask {
                id: id.clone(),
                name: name.clone(),
                bits: bits.iter().map(QaBitDefWire::from).collect(),
                default_masked_bits: *default_masked_bits,
            },
        }
    }
}

impl From<&QaMaskSchemaWire> for QaMaskSchema {
    fn from(wire: &QaMaskSchemaWire) -> Self {
        match wire {
            QaMaskSchemaWire::ClassIndexMask {
                id,
                name,
                classes,
                default_masked_bits,
            } => Self::ClassIndexMask {
                id: id.clone(),
                name: name.clone(),
                classes: classes.iter().map(QaClassDef::from).collect(),
                default_masked_bits: *default_masked_bits,
            },
            QaMaskSchemaWire::BitfieldMask {
                id,
                name,
                bits,
                default_masked_bits,
            } => Self::BitfieldMask {
                id: id.clone(),
                name: name.clone(),
                bits: bits.iter().map(QaBitDef::from).collect(),
                default_masked_bits: *default_masked_bits,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// SceneClock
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
    #[serde(deserialize_with = "deserialize_lossy_tagged_default")]
    pub mode: SceneTemporalModeWire,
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
            mode: SceneTemporalModeWire::from(clock.mode()),
            comparison: clock.comparison().map(SceneEpochComparisonWire::from),
        }
    }
}

impl From<&SceneClockWire> for SceneClock {
    fn from(wire: &SceneClockWire) -> Self {
        let mut clock = SceneClock::default();
        if let Some(ts) = wire.active_unix_secs {
            clock.set_active_unix_secs(ts);
        } else if let Some(date) = wire.active_date.as_deref().and_then(UtcDate::parse_iso) {
            clock.set_active_date(date);
        }
        clock.set_mode(SceneTemporalMode::from(wire.mode));
        if let Some(comp) = wire.comparison {
            clock.pin_comparison(SceneEpochComparison::from(comp));
        }
        clock
    }
}

// ---------------------------------------------------------------------------
// Core Geo & Tile wire DTOs
// ---------------------------------------------------------------------------

/// Canonical wire DTO for [`LinearUnit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinearUnitWire {
    Metre,
    InternationalFoot,
    UsSurveyFoot,
}

impl From<LinearUnit> for LinearUnitWire {
    fn from(u: LinearUnit) -> Self {
        match u {
            LinearUnit::Metre => Self::Metre,
            LinearUnit::InternationalFoot => Self::InternationalFoot,
            LinearUnit::UsSurveyFoot => Self::UsSurveyFoot,
        }
    }
}

impl From<LinearUnitWire> for LinearUnit {
    fn from(w: LinearUnitWire) -> Self {
        match w {
            LinearUnitWire::Metre => Self::Metre,
            LinearUnitWire::InternationalFoot => Self::InternationalFoot,
            LinearUnitWire::UsSurveyFoot => Self::UsSurveyFoot,
        }
    }
}

/// Canonical wire DTO for [`DatumPreset`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatumPresetWire {
    #[default]
    Wgs84,
    Pulkovo1942,
}

impl From<DatumPreset> for DatumPresetWire {
    fn from(d: DatumPreset) -> Self {
        match d {
            DatumPreset::Wgs84 => Self::Wgs84,
            DatumPreset::Pulkovo1942 => Self::Pulkovo1942,
        }
    }
}

impl From<DatumPresetWire> for DatumPreset {
    fn from(w: DatumPresetWire) -> Self {
        match w {
            DatumPresetWire::Wgs84 => Self::Wgs84,
            DatumPresetWire::Pulkovo1942 => Self::Pulkovo1942,
        }
    }
}

/// Canonical wire DTO for [`CustomTmParams`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomTmParamsWire {
    pub name: String,
    #[serde(default)]
    pub datum: DatumPresetWire,
    pub central_meridian_deg: f64,
    pub origin_lat_deg: f64,
    pub scale: f64,
    pub false_easting_m: f64,
    pub false_northing_m: f64,
    pub unit: LinearUnitWire,
}

impl From<&CustomTmParams> for CustomTmParamsWire {
    fn from(params: &CustomTmParams) -> Self {
        Self {
            name: params.name.clone(),
            datum: DatumPresetWire::from(params.datum),
            central_meridian_deg: params.central_meridian_deg,
            origin_lat_deg: params.origin_lat_deg,
            scale: params.scale,
            false_easting_m: params.false_easting_m,
            false_northing_m: params.false_northing_m,
            unit: LinearUnitWire::from(params.unit),
        }
    }
}

impl From<&CustomTmParamsWire> for CustomTmParams {
    fn from(saved: &CustomTmParamsWire) -> Self {
        Self {
            name: saved.name.clone(),
            datum: DatumPreset::from(saved.datum),
            central_meridian_deg: saved.central_meridian_deg,
            origin_lat_deg: saved.origin_lat_deg,
            scale: saved.scale,
            false_easting_m: saved.false_easting_m,
            false_northing_m: saved.false_northing_m,
            unit: LinearUnit::from(saved.unit),
        }
    }
}

/// Canonical forward-compatible wire DTO for [`NodataOverride`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum NodataOverrideWire {
    #[default]
    Source,
    Value {
        value: f64,
    },
    Disabled,
}

impl NodataOverrideWire {
    #[must_use]
    pub const fn is_source(self) -> bool {
        matches!(self, Self::Source)
    }

    #[must_use]
    pub fn from_domain(value: NodataOverride) -> Self {
        match value {
            NodataOverride::Source => Self::Source,
            NodataOverride::Value(v) if v.is_finite() => Self::Value { value: v },
            NodataOverride::Value(_) => Self::Source,
            NodataOverride::Disabled => Self::Disabled,
        }
    }

    #[must_use]
    pub fn to_domain(self) -> NodataOverride {
        match self {
            Self::Source => NodataOverride::Source,
            Self::Value { value } if value.is_finite() => NodataOverride::Value(value),
            Self::Value { .. } => NodataOverride::Source,
            Self::Disabled => NodataOverride::Disabled,
        }
    }
}

impl<'de> Deserialize<'de> for NodataOverrideWire {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            mode: Option<String>,
            value: Option<f64>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(match raw.mode.as_deref() {
            Some("value") => match raw.value {
                Some(v) if v.is_finite() => Self::Value { value: v },
                _ => Self::Source,
            },
            Some("disabled") => Self::Disabled,
            _ => Self::Source,
        })
    }
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;
