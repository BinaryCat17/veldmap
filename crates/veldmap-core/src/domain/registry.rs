//! Built-in [`SensorProfile`], [`ProductRecipe`], and [`DomainPack`]
//! registries.
//!
//! Keeps all canonical sensor band aliases, QA schemas, spectral/terrain
//! recipes, and domain packs in pure `veldmap-core` so STAC discovery,
//! `DynamicSceneMosaic`, Band Math, and future Domain Workspaces share one
//! drift-free source of truth.

use std::sync::OnceLock;

use crate::expr::{BandExpr, DiffSign};

use super::qa::QaMaskSchema;

/// Canonical optical multispectral band role keys in UI display order.
pub const OPTICAL_BAND_ROLES: &[&str] = &[
    "red", "green", "blue", "nir", "rededge1", "swir16", "swir22",
];

/// Return the canonical human-readable display label for a sensor band role
/// key (e.g. `"nir"` → `"NIR"`, `"rededge1"` → `"Red Edge 1"`,
/// `"swir16"` → `"SWIR-1"`), falling back to `role` for unrecognized keys.
#[must_use]
pub fn band_role_display_name(role: &str) -> &str {
    match role {
        "red" => "Red",
        "green" => "Green",
        "blue" => "Blue",
        "nir" => "NIR",
        "rededge1" => "Red Edge 1",
        "rededge2" => "Red Edge 2",
        "swir16" => "SWIR-1",
        "swir22" => "SWIR-2",
        "vv" => "VV",
        "vh" => "VH",
        "dsm" => "DSM",
        "dem" => "DEM",
        other => other,
    }
}

/// Band role specification inside a [`SensorProfile`].
#[derive(Clone, Debug, PartialEq)]
pub struct BandSpec {
    /// Canonical role name (e.g. `"red"`, `"nir"`, `"rededge1"`, `"swir16"`, `"swir22"`, `"vv"`, `"vh"`, `"dem"`).
    pub role: String,
    /// Ordered STAC / asset key aliases matched case-insensitively.
    pub aliases: Vec<String>,
    /// Nominal ground sample distance in metres, if known.
    pub default_gsd_m: Option<f64>,
}

/// Output rendering mode for a [`ProductRecipe`].
#[derive(Clone, Debug, PartialEq)]
pub enum RecipeKind {
    /// Scalar expression mapped through a continuous colormap.
    Scalar {
        /// Bounded scalar [`BandExpr`] referencing `b0..b{required_roles.len()-1}`.
        expr: BandExpr,
        /// Sign convention for dual-epoch temporal differencing.
        diff_sign: DiffSign,
        /// Default linear stretch range `[min, max]`.
        default_range: (f32, f32),
        /// Default colormap name (e.g. `"rdylgn"`, `"brbg"`, `"viridis"`, `"coolwarm"`).
        default_colormap: String,
        /// Default temporal diff stretch range `[min, max]`.
        diff_range: (f32, f32),
        /// Default temporal diff colormap name.
        diff_colormap: String,
        /// Optional physical output unit override (e.g. `"m"`, `"dB"`).
        output_unit: Option<String>,
        /// Whether operands represent vertical elevations that must be normalized
        /// to metres before evaluation (e.g. `CHM = DSM - DEM`).
        requires_vertical_metres: bool,
    },
    /// 3-band linear RGB composite mapped to `[R=b0, G=b1, B=b2]`.
    Rgb {
        /// Default per-channel stretch range `[min, max]`.
        default_range: (f32, f32),
        /// Default RGB display gamma.
        default_gamma: f32,
    },
}

/// Data-driven analytical or visual product recipe.
#[derive(Clone, Debug, PartialEq)]
pub struct ProductRecipe {
    /// Stable machine identifier (e.g. `"ndvi"`, `"evi"`, `"nbr"`, `"chm"`).
    pub id: String,
    /// Full display label (e.g. `"NDVI (Vegetation)"`).
    pub label: String,
    /// Compact badge / tab label (e.g. `"NDVI"`).
    pub short_label: String,
    /// Brief scientific description.
    pub description: String,
    /// Ordered band roles bound to `b0`, `b1`, ... (1..=4 for scalar, 3 for RGB).
    pub required_roles: Vec<String>,
    /// Scalar expression or RGB composite specification.
    pub kind: RecipeKind,
    /// Whether this recipe should attach the sensor's QA mask when available.
    pub use_qa_mask: bool,
}

impl ProductRecipe {
    /// Return whether this recipe produces a single scalar value per pixel.
    #[must_use]
    pub const fn is_scalar(&self) -> bool {
        matches!(self.kind, RecipeKind::Scalar { .. })
    }

    /// Return the scalar [`BandExpr`] if this is a scalar recipe.
    #[must_use]
    pub fn expr(&self) -> Option<&BandExpr> {
        match &self.kind {
            RecipeKind::Scalar { expr, .. } => Some(expr),
            RecipeKind::Rgb { .. } => None,
        }
    }

    /// Return the [`DiffSign`] (defaults to [`DiffSign::PostMinusPre`] for RGB).
    #[must_use]
    pub const fn diff_sign(&self) -> DiffSign {
        match &self.kind {
            RecipeKind::Scalar { diff_sign, .. } => *diff_sign,
            RecipeKind::Rgb { .. } => DiffSign::PostMinusPre,
        }
    }

    /// Return the default scalar temporal difference range `(min, max)` if this
    /// is a scalar recipe.
    #[must_use]
    pub const fn diff_range(&self) -> Option<(f32, f32)> {
        match &self.kind {
            RecipeKind::Scalar { diff_range, .. } => Some(*diff_range),
            RecipeKind::Rgb { .. } => None,
        }
    }

    /// Return the default scalar temporal difference colormap name if this is a
    /// scalar recipe.
    #[must_use]
    pub fn diff_colormap(&self) -> Option<&str> {
        match &self.kind {
            RecipeKind::Scalar { diff_colormap, .. } => Some(diff_colormap.as_str()),
            RecipeKind::Rgb { .. } => None,
        }
    }

    /// Return whether this recipe requires vertical-unit normalization to metres.
    #[must_use]
    pub const fn requires_vertical_metres(&self) -> bool {
        match &self.kind {
            RecipeKind::Scalar {
                requires_vertical_metres,
                ..
            } => *requires_vertical_metres,
            RecipeKind::Rgb { .. } => false,
        }
    }

    /// Return `true` when this recipe combines two separate layers/sources
    /// (e.g., `CHM = Local DSM - Global COP-DEM`) and therefore cannot run as a
    /// single-sensor optical lens or single-file local multispectral lens.
    #[must_use]
    pub fn is_cross_layer(&self) -> bool {
        self.id.eq_ignore_ascii_case("chm") || self.requires_vertical_metres()
    }
}

/// Data-driven Earth-Observation sensor profile.
#[derive(Clone, Debug, PartialEq)]
pub struct SensorProfile {
    /// Stable sensor identifier (e.g. `"sentinel-2-l2a"`, `"landsat-c2-l2"`).
    pub id: String,
    /// Human-readable sensor name.
    pub name: String,
    /// Compact sensor badge label (e.g. `"S2 L2A"`, `"L8/9 C2"`).
    pub short_name: String,
    /// Default STAC collection ID, if applicable.
    pub collection_id: Option<String>,
    /// Default STAC API endpoint URL, if applicable.
    pub endpoint_url: Option<String>,
    /// Nominal primary resolution in metres.
    pub default_gsd_m: Option<f64>,
    /// Human-readable native CRS hint.
    pub crs_hint: Option<String>,
    /// Band role alias table.
    pub bands: Vec<BandSpec>,
    /// Ordered QA mask asset key aliases.
    pub qa_asset_aliases: Vec<String>,
    /// QA mask schema used when a QA asset is attached.
    pub qa_schema: Option<QaMaskSchema>,
    /// Optional pre-rendered visual RGB asset aliases (e.g. `["visual", "tci"]`).
    pub visual_asset_aliases: Vec<String>,
    /// Whether this sensor supports temporal & cloud-cover catalog filters.
    pub supports_temporal: bool,
    /// Whether this sensor's default STAC collection & COG assets are hosted on
    /// a zero-auth public bucket (false for Requester-Pays or authenticated
    /// catalogs such as AWS Landsat C2 L2 and Sentinel-1 RTC).
    pub zero_auth_public: bool,
}

impl SensorProfile {
    /// Look up the alias list for a canonical band role (case-insensitive).
    #[must_use]
    pub fn aliases_for_role(&self, role: &str) -> Option<&[String]> {
        self.bands
            .iter()
            .find(|b| b.role.eq_ignore_ascii_case(role))
            .map(|b| b.aliases.as_slice())
    }

    /// Return whether this profile defines every role required by `recipe`.
    #[must_use]
    pub fn supports_recipe(&self, recipe: &ProductRecipe) -> bool {
        recipe
            .required_roles
            .iter()
            .all(|role| self.aliases_for_role(role).is_some())
    }
}

/// Curated domain workspace configuration (`Explore`, `Agronomy`, `Forestry`, `Cadastral`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomainPack {
    /// Stable identifier (`"explore"`, `"agronomy"`, `"forestry"`, `"cadastral"`).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Concise domain summary.
    pub description: String,
    /// Default primary sensor profile ID.
    pub default_sensor_id: String,
    /// Ordered product recipe IDs surfaced for this domain.
    pub recipe_ids: Vec<String>,
    /// Default active recipe ID.
    pub default_recipe_id: String,
    /// Whether terrain hillshade drape is enabled by default for this domain.
    pub enable_terrain_drape: bool,
}

fn s(v: &str) -> String {
    v.to_owned()
}

fn sv(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_owned()).collect()
}

/// Built-in [`SensorProfile`] catalog (`Sentinel-2 L2A`, `Landsat C2 L2`,
/// `COP-DEM GLO-30`, `Sentinel-1 RTC`).
#[must_use]
pub fn builtin_sensor_profiles() -> Vec<SensorProfile> {
    vec![
        SensorProfile {
            id: s("sentinel-2-l2a"),
            name: s("Sentinel-2 L2A (Earth Search)"),
            short_name: s("S2 L2A"),
            collection_id: Some(s("sentinel-2-l2a")),
            endpoint_url: Some(s("https://earth-search.aws.element84.com/v1")),
            default_gsd_m: Some(10.0),
            crs_hint: Some(s("MGRS UTM (Live STAC)")),
            bands: vec![
                BandSpec {
                    role: s("blue"),
                    aliases: sv(&["blue", "B02", "b02"]),
                    default_gsd_m: Some(10.0),
                },
                BandSpec {
                    role: s("green"),
                    aliases: sv(&["green", "B03", "b03"]),
                    default_gsd_m: Some(10.0),
                },
                BandSpec {
                    role: s("red"),
                    aliases: sv(&["red", "B04", "b04"]),
                    default_gsd_m: Some(10.0),
                },
                BandSpec {
                    role: s("rededge1"),
                    aliases: sv(&["rededge1", "B05", "b05"]),
                    default_gsd_m: Some(20.0),
                },
                BandSpec {
                    role: s("nir"),
                    aliases: sv(&["nir", "B08", "b08", "nir08", "B8A", "b8a"]),
                    default_gsd_m: Some(10.0),
                },
                BandSpec {
                    role: s("swir16"),
                    aliases: sv(&["swir16", "B11", "b11"]),
                    default_gsd_m: Some(20.0),
                },
                BandSpec {
                    role: s("swir22"),
                    aliases: sv(&["swir22", "B12", "b12"]),
                    default_gsd_m: Some(20.0),
                },
            ],
            qa_asset_aliases: sv(&["scl", "SCL"]),
            qa_schema: Some(QaMaskSchema::sentinel2_scl()),
            visual_asset_aliases: sv(&["visual", "tci", "TCI"]),
            supports_temporal: true,
            zero_auth_public: true,
        },
        SensorProfile {
            id: s("landsat-c2-l2"),
            name: s("Landsat Collection 2 L2"),
            short_name: s("Landsat C2"),
            collection_id: Some(s("landsat-c2-l2")),
            endpoint_url: Some(s("https://earth-search.aws.element84.com/v1")),
            default_gsd_m: Some(30.0),
            crs_hint: Some(s("WRS-2 UTM (STAC)")),
            bands: vec![
                BandSpec {
                    role: s("blue"),
                    aliases: sv(&["blue", "SR_B2", "B02", "b02"]),
                    default_gsd_m: Some(30.0),
                },
                BandSpec {
                    role: s("green"),
                    aliases: sv(&["green", "SR_B3", "B03", "b03"]),
                    default_gsd_m: Some(30.0),
                },
                BandSpec {
                    role: s("red"),
                    aliases: sv(&["red", "SR_B4", "B04", "b04"]),
                    default_gsd_m: Some(30.0),
                },
                BandSpec {
                    role: s("nir"),
                    aliases: sv(&["nir08", "nir", "SR_B5", "B05"]),
                    default_gsd_m: Some(30.0),
                },
                BandSpec {
                    role: s("swir16"),
                    aliases: sv(&["swir16", "SR_B6", "B06"]),
                    default_gsd_m: Some(30.0),
                },
                BandSpec {
                    role: s("swir22"),
                    aliases: sv(&["swir22", "SR_B7", "B07"]),
                    default_gsd_m: Some(30.0),
                },
            ],
            qa_asset_aliases: sv(&["qa_pixel", "QA_PIXEL", "qa"]),
            qa_schema: Some(QaMaskSchema::landsat_qa_pixel()),
            visual_asset_aliases: sv(&["rendered_preview", "visual"]),
            supports_temporal: true,
            zero_auth_public: false,
        },
        SensorProfile {
            id: s("cop-dem-glo-30"),
            name: s("Copernicus DEM GLO-30"),
            short_name: s("COP-DEM 30m"),
            collection_id: Some(s("cop-dem-glo-30")),
            endpoint_url: Some(s("https://earth-search.aws.element84.com/v1")),
            default_gsd_m: Some(30.0),
            crs_hint: Some(s("EPSG:4326 (WGS84 / EGM2008)")),
            bands: vec![BandSpec {
                role: s("dem"),
                aliases: sv(&["data", "dem", "elevation"]),
                default_gsd_m: Some(30.0),
            }],
            qa_asset_aliases: Vec::new(),
            qa_schema: None,
            visual_asset_aliases: Vec::new(),
            supports_temporal: false,
            zero_auth_public: true,
        },
        SensorProfile {
            id: s("sentinel-1-rtc"),
            name: s("Sentinel-1 RTC (SAR)"),
            short_name: s("S1 RTC"),
            collection_id: Some(s("sentinel-1-grd")),
            endpoint_url: Some(s("https://earth-search.aws.element84.com/v1")),
            default_gsd_m: Some(10.0),
            crs_hint: Some(s("UTM (SAR RTC)")),
            bands: vec![
                BandSpec {
                    role: s("vv"),
                    aliases: sv(&["vv", "VV"]),
                    default_gsd_m: Some(10.0),
                },
                BandSpec {
                    role: s("vh"),
                    aliases: sv(&["vh", "VH"]),
                    default_gsd_m: Some(10.0),
                },
            ],
            qa_asset_aliases: Vec::new(),
            qa_schema: None,
            visual_asset_aliases: Vec::new(),
            supports_temporal: true,
            zero_auth_public: false,
        },
    ]
}

/// Built-in [`ProductRecipe`] catalog covering optical indices (`NDVI`, `NDWI`,
/// `NDRE`, `NDMI`, `EVI`, `SAVI`, `MSAVI`, `NBR`/`dNBR`, `NDSI`), RGB composites
/// (`TrueColor`, `FalseColorNir`, `Swir`), SAR (`VV/VH dB`), and Forestry `CHM`.
#[must_use]
pub fn builtin_product_recipes() -> Vec<ProductRecipe> {
    vec![
        ProductRecipe {
            id: s("true_color"),
            label: s("True Color (RGB)"),
            short_label: s("True Color"),
            description: s("Natural-color Red / Green / Blue surface reflectance composite"),
            required_roles: sv(&["red", "green", "blue"]),
            kind: RecipeKind::Rgb {
                default_range: (0.0, 0.3),
                default_gamma: 1.0,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("ndvi"),
            label: s("NDVI (Vegetation)"),
            short_label: s("NDVI"),
            description: s("Normalized Difference Vegetation Index: (NIR - Red) / (NIR + Red)"),
            required_roles: sv(&["nir", "red"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::normalized_diff(0, 1),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (-0.2, 0.9),
                default_colormap: s("rdylgn"),
                diff_range: (-0.5, 0.5),
                diff_colormap: s("coolwarm"),
                output_unit: None,
                requires_vertical_metres: false,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("ndwi"),
            label: s("NDWI (Water)"),
            short_label: s("NDWI"),
            description: s(
                "McFeeters Normalized Difference Water Index: (Green - NIR) / (Green + NIR)",
            ),
            required_roles: sv(&["green", "nir"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::normalized_diff(0, 1),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (-0.5, 0.8),
                default_colormap: s("brbg"),
                diff_range: (-0.5, 0.5),
                diff_colormap: s("coolwarm"),
                output_unit: None,
                requires_vertical_metres: false,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("ndre"),
            label: s("NDRE (Chlorophyll / Red Edge)"),
            short_label: s("NDRE"),
            description: s("Normalized Difference Red Edge: (NIR - RedEdge1) / (NIR + RedEdge1)"),
            required_roles: sv(&["nir", "rededge1"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::normalized_diff(0, 1),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (-0.1, 0.8),
                default_colormap: s("rdylgn"),
                diff_range: (-0.4, 0.4),
                diff_colormap: s("coolwarm"),
                output_unit: None,
                requires_vertical_metres: false,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("ndmi"),
            label: s("NDMI (Canopy Moisture)"),
            short_label: s("NDMI"),
            description: s("Normalized Difference Moisture Index: (NIR - SWIR16) / (NIR + SWIR16)"),
            required_roles: sv(&["nir", "swir16"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::normalized_diff(0, 1),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (-0.4, 0.7),
                default_colormap: s("brbg"),
                diff_range: (-0.5, 0.5),
                diff_colormap: s("coolwarm"),
                output_unit: None,
                requires_vertical_metres: false,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("evi"),
            label: s("EVI (Enhanced Vegetation)"),
            short_label: s("EVI"),
            description: s(
                "Enhanced Vegetation Index: 2.5 * (NIR - Red) / (NIR + 6*Red - 7.5*Blue + 1)",
            ),
            required_roles: sv(&["nir", "red", "blue"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::evi(),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (-0.1, 0.9),
                default_colormap: s("rdylgn"),
                diff_range: (-0.5, 0.5),
                diff_colormap: s("coolwarm"),
                output_unit: None,
                requires_vertical_metres: false,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("savi"),
            label: s("SAVI (Soil-Adjusted Veg.)"),
            short_label: s("SAVI"),
            description: s(
                "Soil-Adjusted Vegetation Index (L=0.5): 1.5 * (NIR - Red) / (NIR + Red + 0.5)",
            ),
            required_roles: sv(&["nir", "red"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::savi(),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (-0.2, 0.8),
                default_colormap: s("rdylgn"),
                diff_range: (-0.5, 0.5),
                diff_colormap: s("coolwarm"),
                output_unit: None,
                requires_vertical_metres: false,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("msavi"),
            label: s("MSAVI (Modified SAVI)"),
            short_label: s("MSAVI"),
            description: s("Modified Soil-Adjusted Vegetation Index (MSAVI2)"),
            required_roles: sv(&["nir", "red"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::msavi(),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (-0.2, 0.8),
                default_colormap: s("rdylgn"),
                diff_range: (-0.5, 0.5),
                diff_colormap: s("coolwarm"),
                output_unit: None,
                requires_vertical_metres: false,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("nbr"),
            label: s("NBR / dNBR (Burn Severity)"),
            short_label: s("NBR"),
            description: s(
                "Normalized Burn Ratio: (NIR - SWIR22) / (NIR + SWIR22); dNBR uses Pre - Post",
            ),
            required_roles: sv(&["nir", "swir22"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::normalized_diff(0, 1),
                diff_sign: DiffSign::PreMinusPost,
                default_range: (-0.5, 0.8),
                default_colormap: s("rdylgn"),
                diff_range: (-0.5, 0.8),
                diff_colormap: s("coolwarm"),
                output_unit: None,
                requires_vertical_metres: false,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("ndsi"),
            label: s("NDSI (Snow)"),
            short_label: s("NDSI"),
            description: s("Normalized Difference Snow Index: (Green - SWIR16) / (Green + SWIR16)"),
            required_roles: sv(&["green", "swir16"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::normalized_diff(0, 1),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (-0.5, 0.8),
                default_colormap: s("brbg"),
                diff_range: (-0.5, 0.5),
                diff_colormap: s("coolwarm"),
                output_unit: None,
                requires_vertical_metres: false,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("false_color_nir"),
            label: s("False Color (NIR)"),
            short_label: s("False Color"),
            description: s("Color-infrared NIR / Red / Green vegetation composite"),
            required_roles: sv(&["nir", "red", "green"]),
            kind: RecipeKind::Rgb {
                default_range: (0.0, 0.45),
                default_gamma: 1.0,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("swir"),
            label: s("SWIR Composite"),
            short_label: s("SWIR"),
            description: s("Short-wave infrared SWIR22 / NIR / Red geology & burn composite"),
            required_roles: sv(&["swir22", "nir", "red"]),
            kind: RecipeKind::Rgb {
                default_range: (0.0, 0.45),
                default_gamma: 1.0,
            },
            use_qa_mask: true,
        },
        ProductRecipe {
            id: s("sar_vv_vh_db"),
            label: s("SAR VV/VH Ratio (dB)"),
            short_label: s("VV/VH dB"),
            description: s("Cross-polarization SAR ratio: 10 * log10(VV / VH)"),
            required_roles: sv(&["vv", "vh"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::sar_ratio_db(),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (-2.0, 14.0),
                default_colormap: s("viridis"),
                diff_range: (-6.0, 6.0),
                diff_colormap: s("coolwarm"),
                output_unit: Some(s("dB")),
                requires_vertical_metres: false,
            },
            use_qa_mask: false,
        },
        ProductRecipe {
            id: s("chm"),
            label: s("CHM (Canopy Height = DSM - DEM)"),
            short_label: s("CHM"),
            description: s("Canopy Height Model normalized to metres: DSM - DEM"),
            required_roles: sv(&["dsm", "dem"]),
            kind: RecipeKind::Scalar {
                expr: BandExpr::chm(),
                diff_sign: DiffSign::PostMinusPre,
                default_range: (0.0, 35.0),
                default_colormap: s("viridis"),
                diff_range: (-10.0, 10.0),
                diff_colormap: s("coolwarm"),
                output_unit: Some(s("m")),
                requires_vertical_metres: true,
            },
            use_qa_mask: false,
        },
    ]
}

/// Built-in [`DomainPack`] registry (`Explore`, `Agronomy`, `Forestry`, `Cadastral`).
#[must_use]
pub fn builtin_domain_packs() -> Vec<DomainPack> {
    vec![
        DomainPack {
            id: s("explore"),
            name: s("Explore"),
            description: s("General planetary & multispectral EO exploration"),
            default_sensor_id: s("sentinel-2-l2a"),
            recipe_ids: sv(&[
                "true_color",
                "ndvi",
                "ndwi",
                "nbr",
                "ndsi",
                "false_color_nir",
                "swir",
            ]),
            default_recipe_id: s("true_color"),
            enable_terrain_drape: false,
        },
        DomainPack {
            id: s("agronomy"),
            name: s("Agronomy"),
            description: s("Crop vigor, chlorophyll, moisture & soil-adjusted indices"),
            default_sensor_id: s("sentinel-2-l2a"),
            recipe_ids: sv(&["ndvi", "ndre", "ndmi", "evi", "savi", "msavi", "true_color"]),
            default_recipe_id: s("ndvi"),
            enable_terrain_drape: false,
        },
        DomainPack {
            id: s("forestry"),
            name: s("Forestry"),
            description: s("Burn severity (dNBR = Pre - Post), canopy moisture & CHM"),
            default_sensor_id: s("sentinel-2-l2a"),
            recipe_ids: sv(&[
                "nbr",
                "ndvi",
                "ndmi",
                "chm",
                "false_color_nir",
                "true_color",
            ]),
            default_recipe_id: s("nbr"),
            enable_terrain_drape: true,
        },
        DomainPack {
            id: s("cadastral"),
            name: s("Cadastral"),
            description: s("High-resolution orthophoto, parcel inspection & terrain context"),
            default_sensor_id: s("sentinel-2-l2a"),
            recipe_ids: sv(&["true_color", "ndvi", "chm"]),
            default_recipe_id: s("true_color"),
            enable_terrain_drape: true,
        },
    ]
}

/// Cached read-only slice of built-in [`SensorProfile`]s (`OnceLock`, zero
/// per-call heap allocations).
#[must_use]
pub fn builtin_sensor_profiles_ref() -> &'static [SensorProfile] {
    static PROFILES: OnceLock<Vec<SensorProfile>> = OnceLock::new();
    PROFILES.get_or_init(builtin_sensor_profiles)
}

/// Cached read-only slice of built-in [`ProductRecipe`]s (`OnceLock`, zero
/// per-call heap allocations).
#[must_use]
pub fn builtin_product_recipes_ref() -> &'static [ProductRecipe] {
    static RECIPES: OnceLock<Vec<ProductRecipe>> = OnceLock::new();
    RECIPES.get_or_init(builtin_product_recipes)
}

/// Cached read-only slice of built-in [`DomainPack`]s (`OnceLock`, zero
/// per-call heap allocations).
#[must_use]
pub fn builtin_domain_packs_ref() -> &'static [DomainPack] {
    static PACKS: OnceLock<Vec<DomainPack>> = OnceLock::new();
    PACKS.get_or_init(builtin_domain_packs)
}

/// Cached read-only slice of distinct built-in [`QaMaskSchema`] presets
/// collected from [`builtin_sensor_profiles_ref`].
#[must_use]
pub fn builtin_qa_schemas_ref() -> &'static [QaMaskSchema] {
    static SCHEMAS: OnceLock<Vec<QaMaskSchema>> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let mut out: Vec<QaMaskSchema> = Vec::new();
        for p in builtin_sensor_profiles_ref() {
            if let Some(schema) = &p.qa_schema
                && !out.iter().any(|s| s.id() == schema.id())
            {
                out.push(schema.clone());
            }
        }
        out
    })
}

/// Look up a built-in [`SensorProfile`] by `id` (case-insensitive).
#[must_use]
pub fn find_sensor_profile(id: &str) -> Option<SensorProfile> {
    builtin_sensor_profiles_ref()
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(id))
        .cloned()
}

/// Look up a built-in [`SensorProfile`] by STAC collection ID (case-insensitive).
#[must_use]
pub fn find_sensor_profile_by_collection(collection: &str) -> Option<SensorProfile> {
    builtin_sensor_profiles_ref()
        .iter()
        .find(|p| {
            p.collection_id
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(collection))
        })
        .cloned()
}

/// Look up a built-in [`SensorProfile`] by STAC `platform` string (e.g.
/// `"sentinel-2b"`, `"landsat-9"`, `"sentinel-1a"`).
#[must_use]
pub fn find_sensor_profile_by_platform(platform: &str) -> Option<SensorProfile> {
    let lower = platform.to_ascii_lowercase();
    let id = if lower.contains("landsat") {
        "landsat-c2-l2"
    } else if lower.contains("sentinel-2") || lower.starts_with("s2") {
        "sentinel-2-l2a"
    } else if lower.contains("sentinel-1") || lower.starts_with("s1") {
        "sentinel-1-rtc"
    } else {
        return None;
    };
    find_sensor_profile(id)
}

/// Default built-in NDVI [`ProductRecipe`], guaranteed available without lookup fallibility.
#[must_use]
pub fn default_ndvi_recipe() -> ProductRecipe {
    ProductRecipe {
        id: s("ndvi"),
        label: s("NDVI (Vegetation)"),
        short_label: s("NDVI"),
        description: s("Normalized Difference Vegetation Index: (NIR - Red) / (NIR + Red)"),
        required_roles: sv(&["nir", "red"]),
        kind: RecipeKind::Scalar {
            expr: BandExpr::normalized_diff(0, 1),
            diff_sign: DiffSign::PostMinusPre,
            default_range: (-0.2, 0.9),
            default_colormap: s("rdylgn"),
            diff_range: (-0.5, 0.5),
            diff_colormap: s("coolwarm"),
            output_unit: None,
            requires_vertical_metres: false,
        },
        use_qa_mask: true,
    }
}

/// Look up a built-in [`ProductRecipe`] by `id` (case-insensitive).
#[must_use]
pub fn find_product_recipe(id: &str) -> Option<ProductRecipe> {
    builtin_product_recipes_ref()
        .iter()
        .find(|r| r.id.eq_ignore_ascii_case(id))
        .cloned()
}

/// Look up a built-in [`DomainPack`] by `id` (case-insensitive).
#[must_use]
pub fn find_domain_pack(id: &str) -> Option<DomainPack> {
    builtin_domain_packs_ref()
        .iter()
        .find(|d| d.id.eq_ignore_ascii_case(id))
        .cloned()
}
