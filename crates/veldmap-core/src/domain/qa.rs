//! Data-driven [`QaMaskSchema`] for tri-state `R8Uint` QA / cloud masking.
//!
//! Generalizes Sentinel-2 `SCL` class-index masking to support both:
//! - [`QaMaskSchema::ClassIndexMask`] (e.g. ESA Sentinel-2 `SCL`, classes `0..32`)
//! - [`QaMaskSchema::BitfieldMask`] (e.g. Landsat C2 `QA_PIXEL` 16-bit flags,
//!   MODIS/Sentinel-3 QA bitfields)
//!
//! Both GPU (`band_math_mask.wgsl` writing tri-state `0u` clear / `1u`
//! swath-border nodata / `2u` in-footprint masked into `R8Uint`) and CPU
//! (`layers::eval`, `CursorProber`, analytics, export) evaluate the exact same
//! [`QaMaskSchema::is_value_masked`] predicate—including the critical
//! `GDAL_NODATA` safeguard so maskable nodata classes (`SCL` class `0` or
//! Landsat `QA_PIXEL` Fill bit `1`) are masked as `1u` (swath nodata) rather
//! than discarded into `0u` (clear/uncovered).

use serde::{Deserialize, Serialize};

/// Default Sentinel-2 L2A `SCL` cloud/shadow/nodata mask bitmask
/// (classes `0, 1, 3, 8, 9`; Thin Cirrus `10` is opt-in, and Snow/Ice `11` is
/// added by default for vegetation/water/burn scalar indices via
/// [`QaMaskSchema::default_masked_bits_for_recipe`]).
pub const DEFAULT_SENTINEL2_SCL_MASK_BITS: u32 =
    (1 << 0) | (1 << 1) | (1 << 3) | (1 << 8) | (1 << 9);

/// Sentinel-2 L2A `SCL` Snow / Ice class bit (`1 << 11`).
pub const SENTINEL2_SCL_SNOW_ICE_BIT: u32 = 1 << 11;

/// Default Landsat Collection 2 `QA_PIXEL` cloud/shadow/fill mask bitmask
/// (bits `0` Fill, `1` Dilated Cloud, `2` Cirrus, `3` Cloud, `4` Cloud Shadow).
pub const DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS: u32 =
    (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4);

/// Landsat Collection 2 `QA_PIXEL` Snow flag bit (`1 << 5`).
pub const LANDSAT_QA_PIXEL_SNOW_BIT: u32 = 1 << 5;

/// Default native-resolution QA mask dilation radius in QA pixels
/// (`1 px` = `20 m` on Sentinel-2 `SCL`, `30 m` on Landsat `QA_PIXEL`).
pub const DEFAULT_QA_DILATION_PX: u8 = 1;

/// Maximum supported native-resolution QA mask dilation radius in QA pixels
/// (`2 px` = `40 m` on Sentinel-2 `SCL`, matching the `2 px` QA tile gutter).
pub const MAX_QA_DILATION_PX: u8 = 2;

/// Clamp a QA mask dilation radius to the supported `0..=MAX_QA_DILATION_PX`
/// (`0..=2` QA pixels) range.
#[must_use]
pub const fn clamp_qa_dilation_px(px: u8) -> u8 {
    if px > MAX_QA_DILATION_PX {
        MAX_QA_DILATION_PX
    } else {
        px
    }
}

/// Maximum discrete class ID supported by [`QaMaskSchema::ClassIndexMask`]
/// (`0..32` packed into a `u32` bitmask).
pub const MAX_QA_CLASS_INDEX: u32 = 32;

/// Descriptor for one discrete class in [`QaMaskSchema::ClassIndexMask`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QaClassDef {
    /// Raw unsigned integer class value (`0..32`).
    pub value: u8,
    /// Human-readable class label (e.g. `"Cloud High Prob."`).
    pub label: String,
    /// Whether this class is surfaced in quick/primary QA toggle controls.
    #[serde(default)]
    pub quick_toggle: bool,
}

/// Descriptor for one flag bit in [`QaMaskSchema::BitfieldMask`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QaBitDef {
    /// Zero-based bit index (`0..32`).
    pub bit: u8,
    /// Human-readable flag label (e.g. `"Cloud Shadow"`).
    pub label: String,
    /// Whether this flag is surfaced in quick/primary QA toggle controls.
    #[serde(default)]
    pub quick_toggle: bool,
}

/// Data-driven QA / cloud masking schema evaluated directly against unsigned
/// integer QA tiles (`R8Uint` / `R16Uint`, with `R32Uint` reserved for v1.1).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QaMaskSchema {
    /// Mask pixel when `raw < 32 && (active_mask_bits & (1u32 << raw)) != 0`.
    ClassIndexMask {
        id: String,
        name: String,
        #[serde(default)]
        classes: Vec<QaClassDef>,
        default_masked_bits: u32,
    },
    /// Mask pixel when `(raw & active_mask_bits) != 0`.
    BitfieldMask {
        id: String,
        name: String,
        #[serde(default)]
        bits: Vec<QaBitDef>,
        default_masked_bits: u32,
    },
}

impl QaMaskSchema {
    /// Built-in ESA Sentinel-2 L2A `SCL` (`0..=11`) schema.
    #[must_use]
    pub fn sentinel2_scl() -> Self {
        let defs: [(u8, &str, bool); 12] = [
            (0, "No Data", true),
            (1, "Saturated / Defective", false),
            (2, "Dark Area / Cast Shadows", false),
            (3, "Cloud Shadows", true),
            (4, "Vegetation", false),
            (5, "Not Vegetated", false),
            (6, "Water", false),
            (7, "Unclassified", false),
            (8, "Cloud Medium Prob.", true),
            (9, "Cloud High Prob.", true),
            (10, "Thin Cirrus", true),
            (11, "Snow / Ice", true),
        ];
        Self::ClassIndexMask {
            id: "sentinel2_scl".to_owned(),
            name: "Sentinel-2 SCL".to_owned(),
            classes: defs
                .into_iter()
                .map(|(value, label, quick_toggle)| QaClassDef {
                    value,
                    label: label.to_owned(),
                    quick_toggle,
                })
                .collect(),
            default_masked_bits: DEFAULT_SENTINEL2_SCL_MASK_BITS,
        }
    }

    /// Built-in USGS Landsat Collection 2 `QA_PIXEL` (16-bit) schema.
    #[must_use]
    pub fn landsat_qa_pixel() -> Self {
        let defs: [(u8, &str, bool); 8] = [
            (0, "Fill", true),
            (1, "Dilated Cloud", true),
            (2, "Cirrus", true),
            (3, "Cloud", true),
            (4, "Cloud Shadow", true),
            (5, "Snow", true),
            (6, "Clear", false),
            (7, "Water", false),
        ];
        Self::BitfieldMask {
            id: "landsat_qa_pixel".to_owned(),
            name: "Landsat QA_PIXEL".to_owned(),
            bits: defs
                .into_iter()
                .map(|(bit, label, quick_toggle)| QaBitDef {
                    bit,
                    label: label.to_owned(),
                    quick_toggle,
                })
                .collect(),
            default_masked_bits: DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS,
        }
    }

    /// Resolve a built-in QA mask schema by its stable machine identifier
    /// (`"sentinel2_scl"` or `"landsat_qa_pixel"`).
    #[must_use]
    pub fn by_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "sentinel2_scl" => Some(Self::sentinel2_scl()),
            "landsat_qa_pixel" => Some(Self::landsat_qa_pixel()),
            _ => None,
        }
    }

    /// Stable machine identifier (e.g. `"sentinel2_scl"`, `"landsat_qa_pixel"`).
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::ClassIndexMask { id, .. } | Self::BitfieldMask { id, .. } => id,
        }
    }

    /// Compact badge label for buttons/chips (e.g. `"SCL"`, `"QA_PIXEL"`).
    #[must_use]
    pub fn short_name(&self) -> &str {
        match self.id() {
            "sentinel2_scl" => "SCL",
            "landsat_qa_pixel" => "QA_PIXEL",
            _ => self.name(),
        }
    }

    /// Human-readable schema name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::ClassIndexMask { name, .. } | Self::BitfieldMask { name, .. } => name,
        }
    }

    /// Default masked bitmask for this schema (visual / snow-preserving baseline).
    #[must_use]
    pub const fn default_masked_bits(&self) -> u32 {
        match self {
            Self::ClassIndexMask {
                default_masked_bits,
                ..
            }
            | Self::BitfieldMask {
                default_masked_bits,
                ..
            } => *default_masked_bits,
        }
    }

    /// Snow / Ice mask bit for this schema (`1 << 11` for `sentinel2_scl`,
    /// `1 << 5` for `landsat_qa_pixel`, `0` for schemas without a known snow bit).
    #[must_use]
    pub fn snow_mask_bit(&self) -> u32 {
        match self.id() {
            "sentinel2_scl" => SENTINEL2_SCL_SNOW_ICE_BIT,
            "landsat_qa_pixel" => LANDSAT_QA_PIXEL_SNOW_BIT,
            _ => 0,
        }
    }

    /// Swath-edge / Fill NoData bit that represents out-of-swath pixels rather
    /// than in-footprint scene contamination (`1 << 0` for `sentinel2_scl`
    /// `No Data` and `landsat_qa_pixel` `Fill`).
    ///
    /// Excluded from morphological dilation and from the scalar QA-masked matte
    /// so swath boundaries never bleed into valid land pixels.
    #[must_use]
    pub fn swath_nodata_mask_bit(&self) -> u32 {
        match self.id() {
            "sentinel2_scl" | "landsat_qa_pixel" => 1 << 0,
            _ => 0,
        }
    }

    /// Subset of `active_mask_bits` eligible for morphological cloud-edge
    /// dilation and in-footprint QA matte classification (strips swath-border
    /// NoData / Fill so swath boundaries stay crisp and un-eroded).
    #[must_use]
    pub fn dilatable_mask_bits(&self, active_mask_bits: u32) -> u32 {
        active_mask_bits & !self.swath_nodata_mask_bit()
    }

    /// Recipe-aware default masked bitmask for `recipe_id`:
    /// - True Color, `NDSI`, and RGB false-color visual composites keep Snow/Ice
    ///   **unmasked** (`779` on Sentinel-2 `SCL`) so winter snow stays visible.
    /// - Vegetation, water, and burn scalar indices (`ndvi`, `ndwi`, `ndre`,
    ///   `ndmi`, `evi`, `savi`, `msavi`, `nbr`, `dnbr`) mask Snow/Ice by default
    ///   (`779 | (1 << 11) = 2827` on Sentinel-2 `SCL`) so snow does not pollute
    ///   indices.
    #[must_use]
    pub fn default_masked_bits_for_recipe(&self, recipe_id: &str) -> u32 {
        let base = self.default_masked_bits();
        if super::registry::recipe_masks_snow_by_default(recipe_id) {
            base | self.snow_mask_bit()
        } else {
            base
        }
    }

    /// Encode schema kind for GPU `band_math_mask.wgsl` (`0 = ClassIndexMask`,
    /// `1 = BitfieldMask`).
    #[must_use]
    pub const fn gpu_mode(&self) -> u32 {
        match self {
            Self::ClassIndexMask { .. } => 0,
            Self::BitfieldMask { .. } => 1,
        }
    }

    /// Evaluate whether raw QA sample `raw` is masked under `active_mask_bits`.
    #[must_use]
    pub const fn is_value_masked(&self, raw: u32, active_mask_bits: u32) -> bool {
        match self {
            Self::ClassIndexMask { .. } => {
                raw < MAX_QA_CLASS_INDEX && (active_mask_bits & (1u32 << raw)) != 0
            }
            Self::BitfieldMask { .. } => (raw & active_mask_bits) != 0,
        }
    }

    /// Return whether a TIFF/STAC declared nodata value `nodata` is actively
    /// masked by this schema (e.g. `SCL` class `0` or Landsat `QA_PIXEL` Fill
    /// bit `1`).
    ///
    /// When `true`, `band_math_mask.wgsl` must **not** `discard` on `nodata`
    /// (which would leave the `0u`-cleared tri-state QA mask scratch unmasked),
    /// and CPU evaluation must recover `nodata` from `BandSample::Nodata` as
    /// masked.
    #[must_use]
    pub const fn covers_nodata(&self, nodata: u32, active_mask_bits: u32) -> bool {
        self.is_value_masked(nodata, active_mask_bits)
    }

    /// Format a human-readable description for a raw QA pixel value.
    #[must_use]
    pub fn describe_value(&self, raw: u32) -> Option<String> {
        match self {
            Self::ClassIndexMask { classes, .. } => classes
                .iter()
                .find(|c| u32::from(c.value) == raw)
                .map(|c| c.label.clone()),
            Self::BitfieldMask { bits, .. } => {
                let active: Vec<&str> = bits
                    .iter()
                    .filter(|b| b.bit < 32 && (raw & (1u32 << b.bit)) != 0)
                    .map(|b| b.label.as_str())
                    .collect();
                if active.is_empty() {
                    None
                } else {
                    Some(active.join(" + "))
                }
            }
        }
    }
}
