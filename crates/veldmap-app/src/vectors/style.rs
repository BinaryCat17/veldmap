//! Persistent per-feature vector styling (`VectorStyle`, rule-based
//! `Categorized`, continuous `Graduated` choropleth, and label configuration)
//! and `< 1 ms` CPU color-table evaluation feeding `VectorRenderer`'s slot-1
//! `Unorm8x4` vertex color buffer.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use veldmap_core::geo::{AttributeType, FeatureTable};
use veldmap_storage::wire::{deserialize_lossy_str_default, deserialize_lossy_tagged_default};

use crate::colormap::{ColormapId, distinct_class_srgb, sample_colormap_srgb};

/// Special virtual label column selecting the collision-free feature ID.
pub(crate) const LABEL_COL_FEATURE_ID: &str = "@id";

/// Special virtual label column selecting the feature's display name.
pub(crate) const LABEL_COL_FEATURE_NAME: &str = "@name";

/// Default fill alpha for uniform/styled polygon fills.
pub(crate) const DEFAULT_VECTOR_FILL_ALPHA: f32 = 0.35;

/// Default logical stroke width in points.
pub(crate) const DEFAULT_VECTOR_STROKE_WIDTH_PX: f32 = 1.5;

/// Default label font size in logical points.
pub(crate) const DEFAULT_VECTOR_LABEL_FONT_SIZE_PT: f32 = 11.5;

/// Default fallback sRGB color for null/unmatched styled features.
const DEFAULT_FALLBACK_RGB: [u8; 3] = [148, 160, 174];

const fn default_true() -> bool {
    true
}

const fn default_fallback_rgb() -> [u8; 3] {
    DEFAULT_FALLBACK_RGB
}

const fn default_fill_alpha() -> f32 {
    DEFAULT_VECTOR_FILL_ALPHA
}

const fn default_stroke_width() -> f32 {
    DEFAULT_VECTOR_STROKE_WIDTH_PX
}

const fn default_label_font_size() -> f32 {
    DEFAULT_VECTOR_LABEL_FONT_SIZE_PT
}

/// Presentation-safe summary of one attribute column in a vector layer's
/// [`FeatureTable`] schema (for style & label column pickers in `ui/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VectorColumnInfo {
    pub(crate) name: String,
    pub(crate) is_numeric: bool,
}

impl VectorColumnInfo {
    pub(crate) fn from_table(table: &FeatureTable) -> Vec<Self> {
        table
            .schema()
            .iter()
            .map(|c| Self {
                name: c.name.clone(),
                is_numeric: matches!(c.data_type, AttributeType::Int | AttributeType::Float),
            })
            .collect()
    }
}

/// Explicit value-to-color override rule for [`VectorFillMode::Categorized`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VectorCategoryRule {
    pub(crate) value: String,
    pub(crate) rgb: [u8; 3],
}

/// Per-feature polygon fill coloring mode.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum VectorFillMode {
    /// Uniform layer fill color (layer auto-palette or `fill_rgb` override).
    #[default]
    Uniform,
    /// Discrete attribute-value rule coloring (categorical / status / zoning).
    Categorized {
        column: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rules: Vec<VectorCategoryRule>,
        #[serde(default = "default_fallback_rgb")]
        fallback_rgb: [u8; 3],
        #[serde(default = "default_true")]
        auto_assign: bool,
    },
    /// Continuous numeric choropleth coloring via a scientific [`ColormapId`].
    Graduated {
        column: String,
        #[serde(default, deserialize_with = "deserialize_lossy_str_default")]
        colormap: ColormapId,
        #[serde(default)]
        invert_colormap: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_override: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_override: Option<f64>,
        #[serde(default = "default_fallback_rgb")]
        nodata_rgb: [u8; 3],
    },
}

/// Screen-space projected label configuration for a vector layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct VectorLabelStyle {
    /// Attribute column name (`None` = labels disabled; `@id` / `@name` or any
    /// schema column name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) column: Option<String>,
    /// Label font size in logical points (`9.0..=20.0`).
    #[serde(default = "default_label_font_size")]
    pub(crate) font_size_pt: f32,
    /// Optional maximum camera altitude (m) above which labels hide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_camera_height_m: Option<f64>,
}

impl Default for VectorLabelStyle {
    fn default() -> Self {
        Self {
            column: None,
            font_size_pt: DEFAULT_VECTOR_LABEL_FONT_SIZE_PT,
            max_camera_height_m: None,
        }
    }
}

impl VectorLabelStyle {
    pub(crate) fn is_default(&self) -> bool {
        self.column.is_none()
            && (self.font_size_pt - DEFAULT_VECTOR_LABEL_FONT_SIZE_PT).abs() <= f32::EPSILON
            && self.max_camera_height_m.is_none()
    }

    pub(crate) fn sanitize(&mut self) {
        self.column = self
            .column
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.font_size_pt = if self.font_size_pt.is_finite() {
            self.font_size_pt.clamp(9.0, 20.0)
        } else {
            DEFAULT_VECTOR_LABEL_FONT_SIZE_PT
        };
        self.max_camera_height_m = self
            .max_camera_height_m
            .filter(|h| h.is_finite() && *h > 0.0);
    }
}

/// Persistent vector layer style persisted additively on `v3`
/// `SavedVectorEntry`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct VectorStyle {
    #[serde(default, deserialize_with = "deserialize_lossy_tagged_default")]
    pub(crate) fill_mode: VectorFillMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fill_rgb: Option<[u8; 3]>,
    #[serde(default = "default_fill_alpha")]
    pub(crate) fill_alpha: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) line_rgb: Option<[u8; 3]>,
    #[serde(default = "default_stroke_width")]
    pub(crate) stroke_width_px: f32,
    #[serde(default, skip_serializing_if = "VectorLabelStyle::is_default")]
    pub(crate) label: VectorLabelStyle,
}

impl Default for VectorStyle {
    fn default() -> Self {
        Self {
            fill_mode: VectorFillMode::Uniform,
            fill_rgb: None,
            fill_alpha: DEFAULT_VECTOR_FILL_ALPHA,
            line_rgb: None,
            stroke_width_px: DEFAULT_VECTOR_STROKE_WIDTH_PX,
            label: VectorLabelStyle::default(),
        }
    }
}

impl VectorStyle {
    /// Return `true` when this style matches all defaults (used by
    /// `skip_serializing_if` to keep unstyled `v3` entries compact).
    pub(crate) fn is_default(&self) -> bool {
        self.fill_mode == VectorFillMode::Uniform
            && self.fill_rgb.is_none()
            && (self.fill_alpha - DEFAULT_VECTOR_FILL_ALPHA).abs() <= f32::EPSILON
            && self.line_rgb.is_none()
            && (self.stroke_width_px - DEFAULT_VECTOR_STROKE_WIDTH_PX).abs() <= f32::EPSILON
            && self.label.is_default()
    }

    /// Clamp numeric fields, trim column names, and normalize invalid bounds.
    pub(crate) fn sanitize(&mut self) {
        self.fill_alpha = if self.fill_alpha.is_finite() {
            self.fill_alpha.clamp(0.0, 1.0)
        } else {
            DEFAULT_VECTOR_FILL_ALPHA
        };
        self.stroke_width_px = if self.stroke_width_px.is_finite() {
            self.stroke_width_px.clamp(0.5, 8.0)
        } else {
            DEFAULT_VECTOR_STROKE_WIDTH_PX
        };
        self.label.sanitize();

        match &mut self.fill_mode {
            VectorFillMode::Uniform => {}
            VectorFillMode::Categorized { column, rules, .. } => {
                *column = column.trim().to_owned();
                if column.is_empty() {
                    self.fill_mode = VectorFillMode::Uniform;
                    return;
                }
                rules.retain(|r| !r.value.trim().is_empty());
            }
            VectorFillMode::Graduated {
                column,
                min_override,
                max_override,
                ..
            } => {
                *column = column.trim().to_owned();
                if column.is_empty() {
                    self.fill_mode = VectorFillMode::Uniform;
                    return;
                }
                *min_override = min_override.filter(|v| v.is_finite());
                *max_override = max_override.filter(|v| v.is_finite());
                if let (Some(lo), Some(hi)) = (*min_override, *max_override)
                    && lo > hi
                {
                    *min_override = Some(hi);
                    *max_override = Some(lo);
                }
            }
        }
    }
}

/// Evaluate per-feature sRGB RGBA `[r, g, b, a]` fill colors from `table` and
/// `style`. Returns `None` for [`VectorFillMode::Uniform`] (letting
/// `VectorRenderer` use the uniform layer `fill_color` and default white slot-1
/// vertex buffer).
pub(crate) fn evaluate_feature_fill_colors(
    table: &FeatureTable,
    style: &VectorStyle,
) -> Option<Vec<[u8; 4]>> {
    let alpha_u8 = (style.fill_alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let row_count = table.len();
    match &style.fill_mode {
        VectorFillMode::Uniform => None,
        VectorFillMode::Categorized {
            column,
            rules,
            fallback_rgb,
            auto_assign,
        } => {
            let mut explicit: HashMap<&str, [u8; 3]> = HashMap::with_capacity(rules.len());
            for rule in rules {
                explicit.insert(rule.value.as_str(), rule.rgb);
            }
            let Some(col) = table.column(column) else {
                return Some(vec![
                    [
                        fallback_rgb[0],
                        fallback_rgb[1],
                        fallback_rgb[2],
                        alpha_u8
                    ];
                    row_count
                ]);
            };
            let mut auto_palette: HashMap<String, [u8; 3]> = HashMap::new();
            let mut next_auto_idx = 1usize;
            let mut out = Vec::with_capacity(row_count);
            for row in 0..row_count {
                let val = col.get(row);
                if val.is_null() {
                    out.push([fallback_rgb[0], fallback_rgb[1], fallback_rgb[2], alpha_u8]);
                    continue;
                }
                let key = val.format_display();
                let rgb = if let Some(&rgb) = explicit.get(key.as_str()) {
                    rgb
                } else if *auto_assign {
                    *auto_palette.entry(key).or_insert_with(|| {
                        let c = distinct_class_srgb(next_auto_idx);
                        next_auto_idx = next_auto_idx.saturating_add(1);
                        [c[0], c[1], c[2]]
                    })
                } else {
                    *fallback_rgb
                };
                out.push([rgb[0], rgb[1], rgb[2], alpha_u8]);
            }
            Some(out)
        }
        VectorFillMode::Graduated {
            column,
            colormap,
            invert_colormap,
            min_override,
            max_override,
            nodata_rgb,
        } => {
            let Some(col) = table.column(column) else {
                return Some(vec![
                    [nodata_rgb[0], nodata_rgb[1], nodata_rgb[2], alpha_u8];
                    row_count
                ]);
            };
            let auto_range = col.numeric_min_max();
            let min_ov = min_override.filter(|v| v.is_finite());
            let max_ov = max_override.filter(|v| v.is_finite());
            let (lo, hi) = match (min_ov, max_ov, auto_range) {
                (Some(a), Some(b), _) => (a.min(b), a.max(b)),
                (Some(a), None, Some((_, b))) => (a, b.max(a)),
                (None, Some(b), Some((a, _))) => (a.min(b), b),
                (None, None, Some((a, b))) => (a, b),
                _ => {
                    return Some(vec![
                        [nodata_rgb[0], nodata_rgb[1], nodata_rgb[2], alpha_u8];
                        row_count
                    ]);
                }
            };
            let span = hi - lo;
            let mut out = Vec::with_capacity(row_count);
            for row in 0..row_count {
                let Some(v) = col.get(row).as_f64() else {
                    out.push([nodata_rgb[0], nodata_rgb[1], nodata_rgb[2], alpha_u8]);
                    continue;
                };
                let t = if span <= 1e-12 {
                    if v < lo {
                        0.0
                    } else if v > hi {
                        1.0
                    } else {
                        0.5
                    }
                } else if v <= lo {
                    0.0
                } else if v >= hi {
                    1.0
                } else if !span.is_finite() {
                    // Prevent `inf` denominator when extreme overrides span > f64::MAX.
                    let half_lo = lo * 0.5;
                    let half_span = (hi * 0.5) - half_lo;
                    ((v * 0.5 - half_lo) / half_span).clamp(0.0, 1.0) as f32
                } else {
                    ((v - lo) / span).clamp(0.0, 1.0) as f32
                };
                let srgb = sample_colormap_srgb(*colormap, t, *invert_colormap);
                out.push([srgb[0], srgb[1], srgb[2], alpha_u8]);
            }
            Some(out)
        }
    }
}
