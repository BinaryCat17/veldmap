//! Data-driven [`QaMaskSchema`] for boolean-`R8Uint` QA / cloud masking.
//!
//! Generalizes Sentinel-2 `SCL` class-index masking to support both:
//! - [`QaMaskSchema::ClassIndexMask`] (e.g. ESA Sentinel-2 `SCL`, classes `0..32`)
//! - [`QaMaskSchema::BitfieldMask`] (e.g. Landsat C2 `QA_PIXEL` 16-bit flags,
//!   MODIS/Sentinel-3 QA bitfields)
//!
//! Both GPU (`band_math_mask.wgsl` writing boolean `0u`/`1u` into `R8Uint`)
//! and CPU (`layers::eval`, `CursorProber`, analytics, export) evaluate the
//! exact same [`QaMaskSchema::is_value_masked`] predicate—including the critical
//! `GDAL_NODATA` safeguard so maskable nodata classes (`SCL` class `0` or
//! Landsat `QA_PIXEL` Fill bit `1`) are masked as `1u` rather than discarded
//! into `0u` (clear/uncovered).

/// Default Sentinel-2 L2A `SCL` cloud/shadow/nodata mask bitmask
/// (classes `0, 1, 3, 8, 9, 10`).
pub const DEFAULT_SENTINEL2_SCL_MASK_BITS: u32 =
    (1 << 0) | (1 << 1) | (1 << 3) | (1 << 8) | (1 << 9) | (1 << 10);

/// Default Landsat Collection 2 `QA_PIXEL` cloud/shadow/fill mask bitmask
/// (bits `0` Fill, `1` Dilated Cloud, `2` Cirrus, `3` Cloud, `4` Cloud Shadow).
pub const DEFAULT_LANDSAT_QA_PIXEL_MASK_BITS: u32 =
    (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4);

/// Maximum discrete class ID supported by [`QaMaskSchema::ClassIndexMask`]
/// (`0..32` packed into a `u32` bitmask).
pub const MAX_QA_CLASS_INDEX: u32 = 32;

/// Descriptor for one discrete class in [`QaMaskSchema::ClassIndexMask`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QaClassDef {
    /// Raw unsigned integer class value (`0..32`).
    pub value: u8,
    /// Human-readable class label (e.g. `"Cloud High Prob."`).
    pub label: String,
    /// Whether this class is surfaced in quick/primary QA toggle controls.
    pub quick_toggle: bool,
}

/// Descriptor for one flag bit in [`QaMaskSchema::BitfieldMask`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QaBitDef {
    /// Zero-based bit index (`0..32`).
    pub bit: u8,
    /// Human-readable flag label (e.g. `"Cloud Shadow"`).
    pub label: String,
    /// Whether this flag is surfaced in quick/primary QA toggle controls.
    pub quick_toggle: bool,
}

/// Data-driven QA / cloud masking schema evaluated directly against unsigned
/// integer QA tiles (`R8Uint` / `R16Uint`, with `R32Uint` reserved for v1.1).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum QaMaskSchema {
    /// Mask pixel when `raw < 32 && (active_mask_bits & (1u32 << raw)) != 0`.
    ClassIndexMask {
        id: String,
        name: String,
        classes: Vec<QaClassDef>,
        default_masked_bits: u32,
    },
    /// Mask pixel when `(raw & active_mask_bits) != 0`.
    BitfieldMask {
        id: String,
        name: String,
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

    /// Default masked bitmask for this schema.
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
    /// (which would leave the `0u`-cleared boolean scratch unmasked), and CPU
    /// evaluation must recover `nodata` from `BandSample::Nodata` as masked.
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

    /// Return whether a given `(bit_index, label, quick_toggle)` toggle list
    /// can be rendered generically by UI controls.
    #[must_use]
    pub fn toggle_entries(&self) -> Vec<(u8, &str, bool)> {
        match self {
            Self::ClassIndexMask { classes, .. } => classes
                .iter()
                .map(|c| (c.value, c.label.as_str(), c.quick_toggle))
                .collect(),
            Self::BitfieldMask { bits, .. } => bits
                .iter()
                .map(|b| (b.bit, b.label.as_str(), b.quick_toggle))
                .collect(),
        }
    }
}
