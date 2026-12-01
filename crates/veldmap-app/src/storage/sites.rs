//! First-class saved [`SavedSite`] model, durable [`SavedSitesFile`]
//! (`config_dir/sites.json`), and curated zero-auth starter Site presets
//! (`Agronomy`, `Forestry`, `Cadastral & Terrain`) wrapping `v1`
//! [`WorkspaceSnapshot`] with tiny in-repo authored synthetic demo AOI
//! polygons (zero third-party vector asset licensing).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use veldmap_core::clock::{DEFAULT_SCENE_DATE, SceneClock, SceneTemporalMode, UtcDate};
use veldmap_core::geo::{
    AttributeType, AttributeValue, ColumnSchema, CrsSpec, FeatureTable, FeatureTableBuilder,
    GeoJsonGeometry, GeoPoint, Polygon, Ring,
};
use veldmap_storage::wire::SceneClockWire;
use veldmap_storage::{
    StorageError, StoragePaths, read_json_or_default_with_backup, write_json_durable_private,
};

use crate::layers::{CatalogMosaicLens, DemMosaicPreset};
use crate::vectors::{VectorCategoryRule, VectorFillMode, VectorLabelStyle, VectorStyle};

use super::layers::{SavedCatalogMosaicEntry, SavedDemMosaicEntry};
#[cfg(test)]
use super::project::ProjectFile;
use super::session::{
    SavedCameraPose, SavedLayerEntry, SavedVectorEntry, WorkspaceSnapshot, deserialize_v1_version,
};
use super::settings::BasemapSelection;

/// Current on-disk schema version for `config_dir/sites.json`.
pub(super) const SITES_SCHEMA_VERSION: u32 = 1;

/// Maximum number of user-pinned [`SavedSite`] entries retained in `sites.json`.
pub(crate) const MAX_SAVED_SITES: usize = 64;

/// Built-in synthetic demo AOI identifier for the Agronomy starter Site.
pub(crate) const BUILTIN_AOI_AGRONOMY: &str = "starter_agronomy_fields";
/// Built-in synthetic demo AOI identifier for the Forestry starter Site.
pub(crate) const BUILTIN_AOI_FORESTRY: &str = "starter_forestry_stands";
/// Built-in synthetic demo AOI identifier for the Cadastral & Terrain starter Site.
pub(crate) const BUILTIN_AOI_CADASTRAL: &str = "starter_cadastral_parcels";

/// Stable IDs of the 3 curated starter Site presets (surfaced in the Sidebar
/// Site switcher).
pub(crate) const STARTER_SITE_AGRONOMY_ID: &str = "starter_agronomy";
pub(crate) const STARTER_SITE_FORESTRY_ID: &str = "starter_forestry";
pub(crate) const STARTER_SITE_CADASTRAL_ID: &str = "starter_cadastral";

/// Return `true` if `id` names a known in-repo synthetic starter AOI preset.
pub(crate) fn is_known_builtin_aoi(id: &str) -> bool {
    matches!(
        id,
        BUILTIN_AOI_AGRONOMY | BUILTIN_AOI_FORESTRY | BUILTIN_AOI_CADASTRAL
    )
}

/// Durable user-authored saved Sites persisted in `config_dir/sites.json`,
/// isolated from volatile `session.json` so session churn or corruption never
/// affects saved Sites.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedSitesFile {
    #[serde(deserialize_with = "deserialize_v1_version")]
    pub(super) version: u32,
    #[serde(default)]
    pub(crate) sites: Vec<SavedSite>,
}

impl Default for SavedSitesFile {
    fn default() -> Self {
        Self {
            version: SITES_SCHEMA_VERSION,
            sites: Vec::new(),
        }
    }
}

impl SavedSitesFile {
    /// Normalize schema version, sanitize/deduplicate Sites by ID, drop invalid
    /// entries, and enforce [`MAX_SAVED_SITES`].
    pub(super) fn normalize(&mut self) {
        self.version = SITES_SCHEMA_VERSION;
        let mut normalized = Vec::with_capacity(self.sites.len().min(MAX_SAVED_SITES));
        for mut site in self.sites.drain(..) {
            if site.normalize()
                && !normalized
                    .iter()
                    .any(|existing: &SavedSite| existing.id == site.id)
            {
                normalized.push(site);
                if normalized.len() >= MAX_SAVED_SITES {
                    break;
                }
            }
        }
        self.sites = normalized;
    }

    /// Insert or update a saved Site by ID (moving it to the front, bounded to
    /// [`MAX_SAVED_SITES`]).
    pub(crate) fn upsert_site(&mut self, mut site: SavedSite) -> bool {
        if !site.normalize() {
            return false;
        }
        self.sites.retain(|existing| existing.id != site.id);
        self.sites.insert(0, site);
        self.sites.truncate(MAX_SAVED_SITES);
        true
    }

    /// Remove a saved Site by ID. Returns `true` if a Site was removed.
    pub(crate) fn remove_site(&mut self, id: &str) -> bool {
        let before = self.sites.len();
        self.sites.retain(|site| site.id != id);
        self.sites.len() != before
    }

    /// Load `sites.json` from `paths` (backing up corrupt files to
    /// `sites.json.corrupt`).
    pub(super) fn load_or_default(paths: &StoragePaths) -> Self {
        let mut file: Self = read_json_or_default_with_backup(&paths.sites_path());
        file.normalize();
        file
    }

    /// Persist a normalized copy to `sites.json` via durable private atomic write.
    pub(super) fn save(&self, paths: &StoragePaths) -> Result<(), StorageError> {
        let mut copy = self.clone();
        copy.normalize();
        write_json_durable_private(&paths.sites_path(), &copy)
    }
}

/// First-class saved Site wrapping a self-contained `v1` [`WorkspaceSnapshot`].
///
/// Stored outside [`WorkspaceSnapshot`] (in dedicated `sites.json` via
/// [`SavedSitesFile`]) so exporting a Site as `.veldmap.json` via
/// [`super::project::ProjectFile::from_workspace`] never recursively nests
/// other Sites.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedSite {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    pub(crate) workspace: WorkspaceSnapshot,
}

impl SavedSite {
    /// Create a normalized Site from an explicit identifier, display name, and
    /// [`WorkspaceSnapshot`].
    pub(crate) fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        mut workspace: WorkspaceSnapshot,
    ) -> Self {
        workspace.normalize();
        let mut site = Self {
            id: id.into(),
            name: name.into(),
            description: None,
            workspace,
        };
        let _ = site.normalize();
        site
    }

    /// Attach an optional short human-readable description.
    pub(crate) fn with_description(mut self, description: impl Into<String>) -> Self {
        let trimmed = description.into().trim().to_owned();
        self.description = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    /// Normalize names, identifiers, and the embedded [`WorkspaceSnapshot`].
    /// Returns `false` when the Site has no usable display name.
    pub(crate) fn normalize(&mut self) -> bool {
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() {
            return false;
        }
        self.id = self.id.trim().to_owned();
        if self.id.is_empty() {
            self.id = slugify_site_id(&self.name);
        }
        self.description = self
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.workspace.normalize();
        true
    }

    /// Export this Site as a portable `.veldmap.json` [`ProjectFile`] (reusing
    /// `ProjectFile` path relativization and URL sanitization without nesting
    /// `sites.json` entries).
    #[cfg(test)]
    pub(crate) fn to_project_file(&self) -> ProjectFile {
        ProjectFile::from_workspace(self.workspace.clone())
    }

    /// Construct a [`SavedSite`] from an imported portable [`ProjectFile`].
    #[cfg(test)]
    pub(crate) fn from_project_file(name: impl Into<String>, mut project: ProjectFile) -> Self {
        project.normalize();
        let name = name.into();
        let id = slugify_site_id(&name);
        Self::new(id, name, project.workspace)
    }

    /// Return `true` when this Site references any remote raster, live catalog,
    /// global DEM mosaic, Pass-2 XYZ overlay, or live basemap that requires
    /// either network access or warm local caches.
    pub(crate) fn has_remote_sources(&self) -> bool {
        let has_remote_layer = self
            .workspace
            .open_layers
            .iter()
            .any(SavedLayerEntry::has_remote_source);
        let has_live_basemap = self
            .workspace
            .basemap
            .is_some_and(BasemapSelection::is_live);
        has_remote_layer || !self.workspace.xyz_overlays.is_empty() || has_live_basemap
    }
}

/// Derive a stable ASCII slug identifier from a user-entered Site name.
pub(crate) fn slugify_site_id(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_sep = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !slug.is_empty() {
            slug.push('_');
            prev_sep = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        "site".to_owned()
    } else {
        slug
    }
}

/// Build the 3 curated, zero-auth starter Site presets (`Agronomy`, `Forestry`,
/// `Cadastral & Terrain`), each containing tiny in-repo authored synthetic demo
/// AOI polygons and zero third-party vector assets.
pub(crate) fn builtin_starter_sites() -> Vec<SavedSite> {
    vec![
        starter_agronomy_site(),
        starter_forestry_site(),
        starter_cadastral_site(),
    ]
}

/// Look up a curated starter Site preset by stable ID.
pub(crate) fn find_starter_site(id: &str) -> Option<SavedSite> {
    builtin_starter_sites()
        .into_iter()
        .find(|site| site.id.eq_ignore_ascii_case(id.trim()))
}

fn starter_agronomy_site() -> SavedSite {
    let mut clock =
        SceneClock::from_utc_date(UtcDate::new(2024, 7, 15).unwrap_or(DEFAULT_SCENE_DATE));
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut workspace = WorkspaceSnapshot {
        domain_pack_id: Some("agronomy".to_owned()),
        basemap: None,
        open_layers: vec![SavedLayerEntry::CatalogMosaic(Box::new(
            SavedCatalogMosaicEntry::for_lens(
                "Sentinel-2 L2A · Crop Vigor",
                CatalogMosaicLens::analytical("ndvi"),
                35.0,
            ),
        ))],
        open_vectors: vec![SavedVectorEntry {
            path: PathBuf::new(),
            builtin_aoi_id: Some(BUILTIN_AOI_AGRONOMY.to_owned()),
            layer_name: None,
            visible: true,
            opacity: 0.9,
            outline_only: true,
            style: VectorStyle {
                label: VectorLabelStyle {
                    column: Some("field_id".to_owned()),
                    ..VectorLabelStyle::default()
                },
                ..VectorStyle::default()
            },
        }],
        xyz_overlays: Vec::new(),
        bookmarks: Vec::new(),
        last_camera: Some(SavedCameraPose {
            lat_deg: 42.030,
            lon_deg: -93.620,
            height_m: 9_500.0,
            heading_deg: 0.0,
        }),
        swipe: None,
        scene_clock: Some(SceneClockWire::from(&clock)),
    };
    workspace.normalize();
    SavedSite::new(
        STARTER_SITE_AGRONOMY_ID,
        "Agronomy · Precision Crop Scouting",
        workspace,
    )
    .with_description(
        "Central Iowa demo fields over zero-auth Sentinel-2 L2A NDVI (single-pass analytics).",
    )
}

fn starter_forestry_site() -> SavedSite {
    let mut clock =
        SceneClock::from_utc_date(UtcDate::new(2024, 8, 20).unwrap_or(DEFAULT_SCENE_DATE));
    clock.set_mode(SceneTemporalMode::SinglePass);

    let mut workspace = WorkspaceSnapshot {
        domain_pack_id: Some("forestry".to_owned()),
        basemap: None,
        open_layers: vec![
            SavedLayerEntry::CatalogMosaic(Box::new(SavedCatalogMosaicEntry::for_lens(
                "Sentinel-2 L2A · Burn & Canopy (NBR)",
                CatalogMosaicLens::analytical("nbr"),
                35.0,
            ))),
            SavedLayerEntry::DemMosaic(SavedDemMosaicEntry::starter_terrain_drape(
                DemMosaicPreset::CopDemGlo30,
                0.45,
            )),
        ],
        open_vectors: vec![SavedVectorEntry {
            path: PathBuf::new(),
            builtin_aoi_id: Some(BUILTIN_AOI_FORESTRY.to_owned()),
            layer_name: None,
            visible: true,
            opacity: 0.9,
            outline_only: true,
            style: VectorStyle {
                label: VectorLabelStyle {
                    column: Some("stand_id".to_owned()),
                    ..VectorLabelStyle::default()
                },
                ..VectorStyle::default()
            },
        }],
        xyz_overlays: Vec::new(),
        bookmarks: Vec::new(),
        last_camera: Some(SavedCameraPose {
            lat_deg: 37.850,
            lon_deg: -119.850,
            height_m: 14_000.0,
            heading_deg: 0.0,
        }),
        swipe: None,
        scene_clock: Some(SceneClockWire::from(&clock)),
    };
    workspace.normalize();
    SavedSite::new(
        STARTER_SITE_FORESTRY_ID,
        "Forestry · Burn Severity & Terrain",
        workspace,
    )
    .with_description(
        "Sierra Nevada demo forest stands over Sentinel-2 NBR with COP-DEM GLO-30 Hillshade drape.",
    )
}

fn starter_cadastral_site() -> SavedSite {
    let mut clock =
        SceneClock::from_utc_date(UtcDate::new(2024, 8, 20).unwrap_or(DEFAULT_SCENE_DATE));
    clock.set_mode(SceneTemporalMode::SinglePass);

    let parcel_style = VectorStyle {
        fill_mode: VectorFillMode::Categorized {
            column: "zoning".to_owned(),
            rules: vec![
                VectorCategoryRule {
                    value: "Agricultural".to_owned(),
                    rgb: [96, 178, 92],
                },
                VectorCategoryRule {
                    value: "Forestry".to_owned(),
                    rgb: [52, 130, 88],
                },
                VectorCategoryRule {
                    value: "Residential".to_owned(),
                    rgb: [224, 152, 74],
                },
                VectorCategoryRule {
                    value: "Alpine".to_owned(),
                    rgb: [120, 162, 214],
                },
            ],
            fallback_rgb: [160, 168, 176],
            auto_assign: true,
        },
        label: VectorLabelStyle {
            column: Some("parcel_id".to_owned()),
            ..VectorLabelStyle::default()
        },
        ..VectorStyle::default()
    };

    let mut workspace = WorkspaceSnapshot {
        domain_pack_id: Some("cadastral".to_owned()),
        basemap: None,
        open_layers: vec![
            SavedLayerEntry::CatalogMosaic(Box::new(SavedCatalogMosaicEntry::for_lens(
                "Sentinel-2 L2A · True Color",
                CatalogMosaicLens::TrueColor,
                35.0,
            ))),
            SavedLayerEntry::DemMosaic(SavedDemMosaicEntry::starter_terrain_drape(
                DemMosaicPreset::CopDemGlo30,
                0.55,
            )),
        ],
        open_vectors: vec![SavedVectorEntry {
            path: PathBuf::new(),
            builtin_aoi_id: Some(BUILTIN_AOI_CADASTRAL.to_owned()),
            layer_name: None,
            visible: true,
            opacity: 0.85,
            outline_only: false,
            style: parcel_style,
        }],
        xyz_overlays: Vec::new(),
        bookmarks: Vec::new(),
        last_camera: Some(SavedCameraPose {
            lat_deg: 46.500,
            lon_deg: 9.840,
            height_m: 6_500.0,
            heading_deg: 0.0,
        }),
        swipe: None,
        scene_clock: Some(SceneClockWire::from(&clock)),
    };
    workspace.normalize();
    SavedSite::new(
        STARTER_SITE_CADASTRAL_ID,
        "Cadastral & Terrain · Alpine Parcels",
        workspace,
    )
    .with_description(
        "Engadin demo parcels with categorized zoning, labels, zero-auth Sentinel-2 L2A True Color, and COP-DEM GLO-30 terrain relief.",
    )
}

fn rect_polygon(min_lat: f64, min_lon: f64, max_lat: f64, max_lon: f64) -> GeoJsonGeometry {
    GeoJsonGeometry::Polygon(Polygon::new(Ring {
        points: vec![
            GeoPoint::new(min_lat, min_lon),
            GeoPoint::new(min_lat, max_lon),
            GeoPoint::new(max_lat, max_lon),
            GeoPoint::new(max_lat, min_lon),
            GeoPoint::new(min_lat, min_lon),
        ],
    }))
}

/// Construct the in-repo synthetic demo [`FeatureTable`] and display name for a
/// known [`SavedVectorEntry::builtin_aoi_id`].
pub(crate) fn build_builtin_aoi_table(id: &str) -> Option<(String, FeatureTable)> {
    match id {
        BUILTIN_AOI_AGRONOMY => {
            let mut builder = FeatureTableBuilder::new(
                CrsSpec::wgs84(),
                vec![
                    ColumnSchema {
                        name: "field_id".to_owned(),
                        data_type: AttributeType::Text,
                    },
                    ColumnSchema {
                        name: "crop".to_owned(),
                        data_type: AttributeType::Text,
                    },
                    ColumnSchema {
                        name: "block".to_owned(),
                        data_type: AttributeType::Text,
                    },
                ],
            )
            .ok()?;
            let rows = [
                ("F-101", "Corn", "North", 42.032, -93.635, 42.040, -93.621),
                (
                    "F-102", "Soybean", "North", 42.032, -93.619, 42.040, -93.605,
                ),
                ("F-103", "Corn", "South", 42.021, -93.635, 42.030, -93.621),
                (
                    "F-104", "Alfalfa", "South", 42.021, -93.619, 42.030, -93.605,
                ),
            ];
            for (fid, crop, block, s, w, n, e) in rows {
                let _ = builder.push_row(
                    Some(fid.to_owned()),
                    Some(format!("{fid} ({crop})")),
                    Some(rect_polygon(s, w, n, e)),
                    vec![
                        AttributeValue::Text(fid.to_owned()),
                        AttributeValue::Text(crop.to_owned()),
                        AttributeValue::Text(block.to_owned()),
                    ],
                );
            }
            Some(("Demo Agronomy Fields".to_owned(), builder.finish()))
        }
        BUILTIN_AOI_FORESTRY => {
            let mut builder = FeatureTableBuilder::new(
                CrsSpec::wgs84(),
                vec![
                    ColumnSchema {
                        name: "stand_id".to_owned(),
                        data_type: AttributeType::Text,
                    },
                    ColumnSchema {
                        name: "species".to_owned(),
                        data_type: AttributeType::Text,
                    },
                    ColumnSchema {
                        name: "compartment".to_owned(),
                        data_type: AttributeType::Text,
                    },
                ],
            )
            .ok()?;
            let rows = [
                (
                    "S-01",
                    "Ponderosa Pine",
                    "West Ridge",
                    37.852,
                    -119.870,
                    37.865,
                    -119.852,
                ),
                (
                    "S-02",
                    "Mixed Conifer",
                    "East Basin",
                    37.852,
                    -119.848,
                    37.865,
                    -119.830,
                ),
                (
                    "S-03",
                    "Red Fir",
                    "South Slope",
                    37.836,
                    -119.870,
                    37.849,
                    -119.852,
                ),
                (
                    "S-04",
                    "Jeffrey Pine",
                    "South Basin",
                    37.836,
                    -119.848,
                    37.849,
                    -119.830,
                ),
            ];
            for (sid, species, comp, s, w, n, e) in rows {
                let _ = builder.push_row(
                    Some(sid.to_owned()),
                    Some(format!("{sid} · {species}")),
                    Some(rect_polygon(s, w, n, e)),
                    vec![
                        AttributeValue::Text(sid.to_owned()),
                        AttributeValue::Text(species.to_owned()),
                        AttributeValue::Text(comp.to_owned()),
                    ],
                );
            }
            Some(("Demo Forest Stands".to_owned(), builder.finish()))
        }
        BUILTIN_AOI_CADASTRAL => {
            let crs = CrsSpec::from_epsg(32632).unwrap_or_else(|_| CrsSpec::wgs84());
            let mut builder = FeatureTableBuilder::new(
                crs,
                vec![
                    ColumnSchema {
                        name: "parcel_id".to_owned(),
                        data_type: AttributeType::Text,
                    },
                    ColumnSchema {
                        name: "zoning".to_owned(),
                        data_type: AttributeType::Text,
                    },
                    ColumnSchema {
                        name: "municipality".to_owned(),
                        data_type: AttributeType::Text,
                    },
                ],
            )
            .ok()?;
            let rows = [
                (
                    "P-201",
                    "Residential",
                    "Engadin Demo",
                    46.501,
                    9.832,
                    46.506,
                    9.840,
                ),
                (
                    "P-202",
                    "Agricultural",
                    "Engadin Demo",
                    46.501,
                    9.841,
                    46.506,
                    9.849,
                ),
                (
                    "P-203",
                    "Forestry",
                    "Engadin Demo",
                    46.495,
                    9.832,
                    46.500,
                    9.840,
                ),
                (
                    "P-204",
                    "Alpine",
                    "Engadin Demo",
                    46.495,
                    9.841,
                    46.500,
                    9.849,
                ),
                (
                    "P-205",
                    "Agricultural",
                    "Engadin Demo",
                    46.507,
                    9.836,
                    46.511,
                    9.845,
                ),
            ];
            for (pid, zoning, muni, s, w, n, e) in rows {
                let _ = builder.push_row(
                    Some(pid.to_owned()),
                    Some(format!("{pid} ({zoning})")),
                    Some(rect_polygon(s, w, n, e)),
                    vec![
                        AttributeValue::Text(pid.to_owned()),
                        AttributeValue::Text(zoning.to_owned()),
                        AttributeValue::Text(muni.to_owned()),
                    ],
                );
            }
            Some(("Demo Cadastral Parcels".to_owned(), builder.finish()))
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "sites_tests.rs"]
mod tests;
