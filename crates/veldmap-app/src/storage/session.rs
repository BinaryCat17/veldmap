//! Durable workstation session, recent-files, camera bookmarks, swipe layout,
//! [`veldmap_core::clock::SceneClock`] state, inline drawn AOI drafts, and
//! sanitized local/cloud/`BandMath`/`Timeline`/`DemMosaic`/`CatalogMosaic`
//! workspace persistence (`config_dir/session.json` via
//! `write_json_durable_private()`).

use std::collections::HashSet;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use veldmap_core::geo::{Camera, parse_geojson};
use veldmap_storage::wire::SceneClockWire;
use veldmap_storage::{
    StorageError, StoragePaths, read_json_or_default_with_backup, write_json_durable_private,
};

#[cfg(test)]
pub(crate) use crate::layers::SavedLocalRasterEntry;
pub(crate) use crate::layers::{
    SavedBandAssetSource, SavedLayerEntry, SavedRemoteAssetRef, SavedTimelineEpochSource,
};
use crate::layers::{default_one_f32, default_true, is_default_opacity, is_true};
use crate::vectors::VectorStyle;
use crate::{clamp_opacity, clamp_unit_ratio};

use super::settings::{BasemapSelection, CUSTOM_MAX_LEVEL_RANGE};

/// Current on-disk schema version for both `session.json` and portable
/// `.veldmap.json` project files.
pub(super) const WORKSPACE_SCHEMA_VERSION: u32 = 1;

/// Maximum number of recent files kept in `session.json`.
const MAX_RECENT_FILES: usize = 16;

/// Maximum number of camera bookmarks kept in `session.json`.
pub(crate) const MAX_BOOKMARKS: usize = 64;

/// Maximum number of features allowed in an inline persisted `DrawnAoi` draft.
pub(crate) const MAX_INLINE_DRAFT_FEATURES: usize = 256;

/// Maximum serialized RFC 7946 GeoJSON byte length allowed in an inline
/// persisted `DrawnAoi` draft (`256 KiB`).
pub(crate) const MAX_INLINE_DRAFT_GEOJSON_BYTES: usize = 256 * 1024;

fn default_half_f32() -> f32 {
    0.5
}

const fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_f64(value: &f64) -> bool {
    value.abs() <= 1e-6
}

/// Require `version == 1` on persisted `settings.json`, `session.json`, and
/// `.veldmap.json` files.
pub(super) fn deserialize_v1_version<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let v = u32::deserialize(deserializer)?;
    if v == WORKSPACE_SCHEMA_VERSION {
        Ok(v)
    } else {
        Err(serde::de::Error::custom(format!(
            "unsupported schema version v{v} (expected v{WORKSPACE_SCHEMA_VERSION})"
        )))
    }
}

/// Secret-free Pass-2 transparent XYZ tile overlay reference persisted inside
/// `session.json` and portable `.veldmap.json` project files.
///
/// Never persists private API keys: BYOK credentials live strictly in `0600`
/// `settings.json` (`AppSettings::xyz`) and are resolved at runtime with
/// origin/profile fencing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedXyzOverlayEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile_name: Option<String>,
    pub(crate) name: String,
    pub(crate) url_template: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) tms_flip_y: bool,
    pub(crate) max_level: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) attribution: String,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub(crate) visible: bool,
    #[serde(
        default = "default_one_f32",
        skip_serializing_if = "is_default_opacity"
    )]
    pub(crate) opacity: f32,
}

impl Default for SavedXyzOverlayEntry {
    fn default() -> Self {
        Self {
            profile_name: None,
            name: "XYZ Overlay".to_owned(),
            url_template: String::new(),
            tms_flip_y: false,
            max_level: 14,
            attribution: String::new(),
            visible: true,
            opacity: 1.0,
        }
    }
}

impl SavedXyzOverlayEntry {
    /// Validate and template-sanitize `url_template` (preserving `{key}` /
    /// `{api_key}` and benign query parameters while stripping `user:pass@`,
    /// `#fragment`, and literal query secrets), clamping bounds. Returns
    /// `false` if `url_template` is invalid and the entry should be dropped.
    pub(crate) fn sanitize(&mut self) -> bool {
        let Some(clean) =
            veldmap_net::sanitize_xyz_url_template_for_persistence(&self.url_template)
        else {
            return false;
        };
        self.url_template = clean;
        self.profile_name = self
            .profile_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() {
            self.name = self
                .profile_name
                .clone()
                .unwrap_or_else(|| "XYZ Overlay".to_owned());
        }
        self.attribution = self.attribution.trim().to_owned();
        self.max_level = self.max_level.clamp(
            *CUSTOM_MAX_LEVEL_RANGE.start(),
            *CUSTOM_MAX_LEVEL_RANGE.end(),
        );
        self.opacity = clamp_opacity(self.opacity);
        true
    }
}

/// Saved vector layer entry persisted inside [`WorkspaceSnapshot`]: either an
/// external filesystem-backed vector (GeoJSON, GeoPackage, or Shapefile) or a
/// bounded inline drawn AOI draft (`<= 256` features and `<= 256 KiB` GeoJSON).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub(crate) enum SavedVectorEntry {
    File {
        path: PathBuf,
        /// Optional sub-layer name reserved for multi-layer GeoPackage (`.gpkg`)
        /// addressing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer_name: Option<String>,
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        visible: bool,
        #[serde(
            default = "default_one_f32",
            skip_serializing_if = "is_default_opacity"
        )]
        opacity: f32,
        #[serde(default, skip_serializing_if = "is_false")]
        outline_only: bool,
        #[serde(default, skip_serializing_if = "VectorStyle::is_default")]
        style: VectorStyle,
    },
    InlineDraft {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        name: String,
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        visible: bool,
        #[serde(
            default = "default_one_f32",
            skip_serializing_if = "is_default_opacity"
        )]
        opacity: f32,
        #[serde(default, skip_serializing_if = "is_false")]
        outline_only: bool,
        #[serde(default, skip_serializing_if = "VectorStyle::is_default")]
        style: VectorStyle,
        geojson: String,
    },
}

impl SavedVectorEntry {
    #[cfg(test)]
    pub(crate) fn file(path: PathBuf) -> Self {
        Self::File {
            path,
            layer_name: None,
            visible: true,
            opacity: 1.0,
            outline_only: false,
            style: VectorStyle::default(),
        }
    }

    pub(crate) fn file_path(&self) -> Option<&Path> {
        match self {
            Self::File { path, .. } => Some(path.as_path()),
            Self::InlineDraft { .. } => None,
        }
    }

    pub(crate) fn sanitize(&mut self) -> bool {
        match self {
            Self::File {
                path,
                layer_name,
                opacity,
                style,
                ..
            } => {
                *layer_name = layer_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if path.as_os_str().is_empty() {
                    return false;
                }
                *opacity = clamp_opacity(*opacity);
                style.sanitize();
                true
            }
            Self::InlineDraft {
                id,
                name,
                opacity,
                style,
                geojson,
                ..
            } => {
                *id = id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                *name = name.trim().to_owned();
                if name.is_empty() {
                    *name = "Drawn AOI".to_owned();
                }
                if geojson.trim().is_empty() || geojson.len() > MAX_INLINE_DRAFT_GEOJSON_BYTES {
                    return false;
                }
                let Ok(collection) = parse_geojson(geojson) else {
                    return false;
                };
                if collection.features.is_empty()
                    || collection.features.len() > MAX_INLINE_DRAFT_FEATURES
                {
                    return false;
                }
                *opacity = clamp_opacity(*opacity);
                style.sanitize();
                true
            }
        }
    }
}

/// Persisted swipe target mode on [`SavedSwipeState`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SavedSwipeMode {
    #[default]
    BetweenLayers,
    IntraLayerEpochs,
}

impl SavedSwipeMode {
    const fn is_between_layers(&self) -> bool {
        matches!(self, Self::BetweenLayers)
    }
}

fn normalize_opt_layer_id(slot: &mut Option<String>) {
    *slot = slot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
}

/// Persisted split-screen swipe curtain configuration referencing raster layers
/// strictly by stable layer ID inside `open_layers` (supporting both two-layer
/// comparison and zero-extra-VRAM intra-layer `Epoch A <-> B` swipe).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedSwipeState {
    pub(crate) active: bool,
    #[serde(default = "default_half_f32")]
    pub(crate) split_t: f32,
    #[serde(default, skip_serializing_if = "SavedSwipeMode::is_between_layers")]
    pub(crate) mode: SavedSwipeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) left_layer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) right_layer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_layer_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) swapped: bool,
}

impl Default for SavedSwipeState {
    fn default() -> Self {
        Self {
            active: false,
            split_t: 0.5,
            mode: SavedSwipeMode::BetweenLayers,
            left_layer_id: None,
            right_layer_id: None,
            target_layer_id: None,
            swapped: false,
        }
    }
}

impl SavedSwipeState {
    pub(crate) fn between_layers(
        split_t: f32,
        left_layer_id: Option<String>,
        right_layer_id: Option<String>,
    ) -> Self {
        Self {
            active: true,
            split_t: clamp_unit_ratio(split_t),
            mode: SavedSwipeMode::BetweenLayers,
            left_layer_id,
            right_layer_id,
            target_layer_id: None,
            swapped: false,
        }
    }

    pub(crate) fn intra_layer_epochs(split_t: f32, target_layer_id: String, swapped: bool) -> Self {
        Self {
            active: true,
            split_t: clamp_unit_ratio(split_t),
            mode: SavedSwipeMode::IntraLayerEpochs,
            left_layer_id: None,
            right_layer_id: None,
            target_layer_id: Some(target_layer_id),
            swapped,
        }
    }

    /// Normalize split ratio and validate layer IDs against `open_layers`.
    /// Returns `false` if swipe is inactive or references a layer ID not
    /// present in `open_layers`.
    pub(super) fn normalize(&mut self, open_layers: &[SavedLayerEntry]) -> bool {
        self.split_t = clamp_unit_ratio(self.split_t);
        normalize_opt_layer_id(&mut self.left_layer_id);
        normalize_opt_layer_id(&mut self.right_layer_id);
        normalize_opt_layer_id(&mut self.target_layer_id);
        if !self.active || open_layers.is_empty() {
            return false;
        }
        let has_id = |target: &str| {
            open_layers
                .iter()
                .any(|entry| entry.id().map(str::trim) == Some(target))
        };
        match self.mode {
            SavedSwipeMode::BetweenLayers => {
                self.target_layer_id = None;
                self.swapped = false;
                if self.left_layer_id.as_deref().is_some_and(|id| !has_id(id)) {
                    return false;
                }
                if self.right_layer_id.as_deref().is_some_and(|id| !has_id(id)) {
                    return false;
                }
                self.left_layer_id.is_some() || self.right_layer_id.is_some()
            }
            SavedSwipeMode::IntraLayerEpochs => {
                self.left_layer_id = None;
                self.right_layer_id = None;
                self.target_layer_id.as_deref().is_some_and(has_id)
            }
        }
    }
}

/// Persisted camera pose (shared by `last_camera` and [`CameraBookmark`]).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedCameraPose {
    pub(crate) lat_deg: f64,
    pub(crate) lon_deg: f64,
    pub(crate) height_m: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub(crate) heading_deg: f64,
}

impl SavedCameraPose {
    pub(crate) fn from_camera(camera: &Camera) -> Self {
        let (lat_deg, lon_deg) = camera.center();
        Self {
            lat_deg,
            lon_deg,
            height_m: camera.height_m(),
            heading_deg: camera.heading_deg(),
        }
    }

    pub(crate) fn to_camera(self) -> Camera {
        let mut camera = Camera::at(self.lat_deg, self.lon_deg, self.height_m);
        if self.heading_deg.abs() > 1e-6 {
            camera.rotate_heading(self.heading_deg.to_radians());
        }
        camera
    }

    pub(super) fn is_valid(&self) -> bool {
        self.lat_deg.is_finite()
            && (-90.0..=90.0).contains(&self.lat_deg)
            && self.lon_deg.is_finite()
            && (-360.0..=360.0).contains(&self.lon_deg)
            && self.height_m.is_finite()
            && self.height_m > 0.0
            && self.heading_deg.is_finite()
    }
}

/// Named camera bookmark.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct CameraBookmark {
    pub(crate) name: String,
    #[serde(flatten)]
    pub(crate) pose: SavedCameraPose,
}

/// Ensure every layer in `open_layers` carries a unique deterministic stable ID
/// (preserving existing unique IDs and assigning `"layer-1"`, `"layer-2"`, ...
/// for any unset/colliding entries).
pub(crate) fn assign_stable_layer_ids(open_layers: &mut [SavedLayerEntry]) {
    let mut used: HashSet<String> = HashSet::with_capacity(open_layers.len());
    // Pass 1: preserve and normalize unique existing IDs, clearing empty or
    // duplicate IDs so Pass 2 never steals an explicit ID from a later entry.
    for entry in open_layers.iter_mut() {
        let existing = entry
            .id()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(id) = existing
            && used.insert(id.clone())
        {
            entry.set_id(Some(id));
        } else {
            entry.set_id(None);
        }
    }

    // Pass 2: allocate deterministic sequential IDs for any unassigned entries.
    let mut next_seq: usize = 1;
    for entry in open_layers.iter_mut() {
        if entry.id().is_some() {
            continue;
        }
        let id = loop {
            let candidate = format!("layer-{next_seq}");
            next_seq = next_seq.saturating_add(1);
            if used.insert(candidate.clone()) {
                break candidate;
            }
        };
        entry.set_id(Some(id));
    }
}

/// Unified workspace state shared identically by [`AppSession`] and portable
/// [`super::project::ProjectFile`] (`#[serde(flatten)]`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WorkspaceSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) basemap: Option<BasemapSelection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) open_layers: Vec<SavedLayerEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) open_vectors: Vec<SavedVectorEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) xyz_overlays: Vec<SavedXyzOverlayEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) bookmarks: Vec<CameraBookmark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_camera: Option<SavedCameraPose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) swipe: Option<SavedSwipeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scene_clock: Option<SceneClockWire>,
}

impl WorkspaceSnapshot {
    /// Normalize bounds, sanitize all remote URLs, drop invalid entries, and
    /// validate ID-based [`SavedSwipeState`] references.
    pub(crate) fn normalize(&mut self) {
        self.open_layers.retain_mut(SavedLayerEntry::sanitize);
        self.open_vectors.retain_mut(SavedVectorEntry::sanitize);
        self.xyz_overlays.retain_mut(SavedXyzOverlayEntry::sanitize);
        self.bookmarks
            .retain(|b| !b.name.trim().is_empty() && b.pose.is_valid());
        self.bookmarks.truncate(MAX_BOOKMARKS);
        if let Some(cam) = self.last_camera
            && !cam.is_valid()
        {
            self.last_camera = None;
        }
        if let Some(mut sw) = self.swipe.take()
            && sw.normalize(&self.open_layers)
        {
            self.swipe = Some(sw);
        }
    }
}

/// Durable workstation session persisted in `session.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct AppSession {
    #[serde(deserialize_with = "deserialize_v1_version")]
    pub(super) version: u32,
    #[serde(flatten)]
    pub(crate) workspace: WorkspaceSnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) recent_files: Vec<PathBuf>,
}

impl Default for AppSession {
    fn default() -> Self {
        Self {
            version: WORKSPACE_SCHEMA_VERSION,
            workspace: WorkspaceSnapshot::default(),
            recent_files: Vec::new(),
        }
    }
}

impl Deref for AppSession {
    type Target = WorkspaceSnapshot;

    fn deref(&self) -> &Self::Target {
        &self.workspace
    }
}

impl DerefMut for AppSession {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.workspace
    }
}

impl AppSession {
    /// Normalize bounds, sanitize all remote URLs, deduplicate recent files,
    /// and drop invalid entries.
    pub(super) fn normalize(&mut self) {
        self.version = WORKSPACE_SCHEMA_VERSION;
        self.workspace.normalize();
        let mut deduped = Vec::with_capacity(self.recent_files.len().min(MAX_RECENT_FILES));
        for p in self.recent_files.drain(..) {
            if !p.as_os_str().is_empty() && !deduped.contains(&p) {
                deduped.push(p);
                if deduped.len() >= MAX_RECENT_FILES {
                    break;
                }
            }
        }
        self.recent_files = deduped;
    }

    /// Push `path` to the front of `recent_files` (deduplicated, capped).
    pub(crate) fn record_recent_file(&mut self, path: &Path) {
        if path.as_os_str().is_empty() {
            return;
        }
        self.recent_files.retain(|p| p != path);
        self.recent_files.insert(0, path.to_path_buf());
        self.recent_files.truncate(MAX_RECENT_FILES);
    }

    /// Append a camera bookmark (bounded to `MAX_BOOKMARKS` during normalize).
    pub(crate) fn add_bookmark(&mut self, name: String, pose: SavedCameraPose) {
        self.workspace.bookmarks.push(CameraBookmark { name, pose });
    }

    /// Remove the bookmark at `index`, if in bounds.
    pub(crate) fn remove_bookmark(&mut self, index: usize) {
        if index < self.workspace.bookmarks.len() {
            self.workspace.bookmarks.remove(index);
        }
    }

    /// Rename the bookmark at `index`, ignoring empty whitespace-only names.
    pub(crate) fn rename_bookmark(&mut self, index: usize, name: String) {
        let trimmed = name.trim();
        if !trimmed.is_empty()
            && let Some(bm) = self.workspace.bookmarks.get_mut(index)
        {
            bm.name = trimmed.to_owned();
        }
    }

    /// Load `session.json` from `paths` (backing up corrupt files to `.corrupt`).
    pub(super) fn load_or_default(paths: &StoragePaths) -> Self {
        let mut loaded: Self = read_json_or_default_with_backup(&paths.session_path());
        loaded.normalize();
        loaded
    }

    /// Persist a normalized copy to `session.json` via durable private atomic write.
    pub(super) fn save(&self, paths: &StoragePaths) -> Result<(), StorageError> {
        let mut copy = self.clone();
        copy.normalize();
        write_json_durable_private(&paths.session_path(), &copy)
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
