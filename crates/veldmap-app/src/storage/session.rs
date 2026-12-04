//! Durable workstation session, recent-files, camera bookmarks, swipe layout,
//! [`veldmap_core::clock::SceneClock`] state, and sanitized local/cloud/`BandMath`/`Timeline`/
//! `DemMosaic`/`CatalogMosaic` workspace persistence
//! (`config_dir/session.json` via `write_json_durable_private()`).

use std::collections::HashSet;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use veldmap_core::geo::Camera;
use veldmap_storage::wire::{
    SceneClockWire, deserialize_lossy_opt, deserialize_lossy_str_default,
    deserialize_lossy_tagged_vec_slots,
};
use veldmap_storage::{
    StorageError, StoragePaths, VersionedJsonLoad, read_versioned_json_or_default_with_backup,
    write_json_durable_private,
};

#[cfg(test)]
pub(crate) use crate::layers::SavedLocalRasterEntry;
pub(crate) use crate::layers::{
    SavedBandAssetSource, SavedLayerEntry, SavedRemoteAssetRef, SavedTimelineEpochSource,
};
use crate::layers::{default_one_f32, default_true};
use crate::vectors::VectorStyle;
use crate::{clamp_opacity, clamp_unit_ratio};

use super::settings::{BasemapSelection, CUSTOM_MAX_LEVEL_RANGE};

/// Current on-disk schema version for both `session.json` and portable
/// `.veldmap.json` project files (`v1`: unified [`WorkspaceSnapshot`] with
/// `BandExpr`, `DiffSign`, `QaMaskSchema`, `DemMosaic` operands,
/// `CatalogMosaic`, and `SceneClock`).
pub(super) const WORKSPACE_SCHEMA_VERSION: u32 = 1;

/// Maximum number of recent files kept in `session.json`.
const MAX_RECENT_FILES: usize = 16;

/// Maximum number of camera bookmarks kept in `session.json`.
pub(crate) const MAX_BOOKMARKS: usize = 64;

fn default_half_f32() -> f32 {
    0.5
}

/// Strictly require `version == 1` so missing, `"version": 0`, or unsupported
/// future major versions fail cleanly while additive `v1.x` fields/variants
/// deserialize lossily.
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
    pub(crate) tms_flip_y: bool,
    pub(crate) max_level: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) attribution: String,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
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

/// Saved vector layer entry (GeoJSON, GeoPackage, or Shapefile) with
/// per-feature styling and label configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedVectorEntry {
    pub(crate) path: PathBuf,
    /// Optional sub-layer name reserved for multi-layer GeoPackage (`.gpkg`)
    /// addressing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) layer_name: Option<String>,
    #[serde(default = "default_true")]
    pub(crate) visible: bool,
    #[serde(default = "default_one_f32")]
    pub(crate) opacity: f32,
    #[serde(default)]
    pub(crate) outline_only: bool,
    #[serde(default, skip_serializing_if = "VectorStyle::is_default")]
    pub(crate) style: VectorStyle,
}

impl Default for SavedVectorEntry {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            layer_name: None,
            visible: true,
            opacity: 1.0,
            outline_only: false,
            style: VectorStyle::default(),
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

const fn is_false(value: &bool) -> bool {
    !*value
}

fn normalize_opt_layer_id(slot: &mut Option<String>) {
    *slot = slot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
}

/// Persisted split-screen swipe curtain configuration referencing raster layers
/// primarily by stable layer ID inside `open_layers`, with positional index
/// fallback for older `v1` snapshots that omit layer IDs (supporting both
/// two-layer comparison and zero-extra-VRAM intra-layer `Epoch A <-> B` swipe).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedSwipeState {
    pub(crate) active: bool,
    #[serde(default = "default_half_f32")]
    pub(crate) split_t: f32,
    #[serde(
        default,
        skip_serializing_if = "SavedSwipeMode::is_between_layers",
        deserialize_with = "deserialize_lossy_str_default"
    )]
    pub(crate) mode: SavedSwipeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) left_layer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) right_layer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_layer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) left_layer_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) right_layer_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_layer_index: Option<usize>,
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
            left_layer_index: None,
            right_layer_index: None,
            target_layer_index: None,
            swapped: false,
        }
    }
}

impl SavedSwipeState {
    #[cfg(test)]
    pub(crate) fn between_layers(
        split_t: f32,
        left_layer_index: Option<usize>,
        right_layer_index: Option<usize>,
    ) -> Self {
        Self::between_layers_with_ids(split_t, left_layer_index, right_layer_index, None, None)
    }

    pub(crate) fn between_layers_with_ids(
        split_t: f32,
        left_layer_index: Option<usize>,
        right_layer_index: Option<usize>,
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
            left_layer_index,
            right_layer_index,
            target_layer_index: None,
            swapped: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn intra_layer_epochs(
        split_t: f32,
        target_layer_index: usize,
        swapped: bool,
    ) -> Self {
        Self::intra_layer_epochs_with_id(split_t, target_layer_index, None, swapped)
    }

    pub(crate) fn intra_layer_epochs_with_id(
        split_t: f32,
        target_layer_index: usize,
        target_layer_id: Option<String>,
        swapped: bool,
    ) -> Self {
        Self {
            active: true,
            split_t: clamp_unit_ratio(split_t),
            mode: SavedSwipeMode::IntraLayerEpochs,
            left_layer_id: None,
            right_layer_id: None,
            target_layer_id,
            left_layer_index: None,
            right_layer_index: None,
            target_layer_index: Some(target_layer_index),
            swapped,
        }
    }

    pub(super) fn normalize(&mut self, layer_count: usize) -> bool {
        self.split_t = clamp_unit_ratio(self.split_t);
        normalize_opt_layer_id(&mut self.left_layer_id);
        normalize_opt_layer_id(&mut self.right_layer_id);
        normalize_opt_layer_id(&mut self.target_layer_id);
        match self.mode {
            SavedSwipeMode::BetweenLayers => {
                self.target_layer_id = None;
                self.target_layer_index = None;
                self.swapped = false;
                if self.left_layer_index.is_some_and(|i| i >= layer_count) {
                    self.left_layer_index = None;
                }
                if self.left_layer_index.is_none() {
                    self.left_layer_id = None;
                }
                if self.right_layer_index.is_some_and(|i| i >= layer_count) {
                    self.right_layer_index = None;
                }
                if self.right_layer_index.is_none() {
                    self.right_layer_id = None;
                }
                self.active && layer_count > 0
            }
            SavedSwipeMode::IntraLayerEpochs => {
                self.left_layer_id = None;
                self.right_layer_id = None;
                self.left_layer_index = None;
                self.right_layer_index = None;
                if self.target_layer_index.is_some_and(|i| i >= layer_count) {
                    self.target_layer_index = None;
                }
                if self.target_layer_index.is_none() {
                    self.target_layer_id = None;
                }
                self.active && self.target_layer_index.is_some()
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
    #[serde(default)]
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

/// Resolve one swipe slot against `open_layers` by stable layer ID FIRST
/// (immune to reordering, filtering, or missing sibling layers), falling back
/// to positional `index_map` ONLY when the saved fixture omits a stable ID.
/// Returns `false` if a referenced layer was skipped or dropped.
fn resolve_swipe_slot(
    slot_id: &mut Option<String>,
    slot_index: &mut Option<usize>,
    open_layers: &[SavedLayerEntry],
    index_map: &[Option<usize>],
) -> bool {
    normalize_opt_layer_id(slot_id);
    if let Some(id) = slot_id.as_deref() {
        let Some(new_idx) = open_layers
            .iter()
            .position(|entry| entry.id().map(str::trim) == Some(id))
        else {
            return false;
        };
        *slot_index = Some(new_idx);
        return true;
    }
    if let Some(old_idx) = *slot_index {
        match index_map.get(old_idx).copied().flatten() {
            Some(new_idx) => *slot_index = Some(new_idx),
            None => return false,
        }
    }
    true
}

/// Remap layer references inside [`SavedSwipeState`] against `open_layers` by
/// stable layer ID first, falling back to positional `index_map`
/// (`old_index -> Option<new_index>`) only when a legacy `v1` fixture omits
/// layer IDs. Clears `swipe` whenever a referenced layer was skipped (unknown
/// future `"kind"`) or dropped during sanitization.
fn remap_saved_swipe(
    swipe: &mut Option<SavedSwipeState>,
    open_layers: &[SavedLayerEntry],
    index_map: &[Option<usize>],
) {
    let Some(mut sw) = swipe.take() else {
        return;
    };
    match sw.mode {
        SavedSwipeMode::BetweenLayers => {
            if !resolve_swipe_slot(
                &mut sw.left_layer_id,
                &mut sw.left_layer_index,
                open_layers,
                index_map,
            ) {
                return;
            }
            if !resolve_swipe_slot(
                &mut sw.right_layer_id,
                &mut sw.right_layer_index,
                open_layers,
                index_map,
            ) {
                return;
            }
            *swipe = Some(sw);
        }
        SavedSwipeMode::IntraLayerEpochs => {
            normalize_opt_layer_id(&mut sw.target_layer_id);
            if sw.target_layer_id.is_none() && sw.target_layer_index.is_none() {
                return;
            }
            if resolve_swipe_slot(
                &mut sw.target_layer_id,
                &mut sw.target_layer_index,
                open_layers,
                index_map,
            ) {
                *swipe = Some(sw);
            }
        }
    }
}

/// Ensure every layer in `open_layers` carries a unique deterministic stable ID
/// (preserving existing unique IDs and assigning `"layer-1"`, `"layer-2"`, ...
/// for any unset/colliding entries) and synchronize `swipe`'s stable ID fields
/// (`left_layer_id`, `right_layer_id`, `target_layer_id`) from its resolved
/// positional indices.
pub(crate) fn assign_stable_layer_ids(
    open_layers: &mut [SavedLayerEntry],
    swipe: Option<&mut SavedSwipeState>,
) {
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

    if let Some(sw) = swipe {
        let id_at = |idx: Option<usize>| -> Option<String> {
            idx.and_then(|i| open_layers.get(i))
                .and_then(|entry| entry.id().map(str::to_owned))
        };
        match sw.mode {
            SavedSwipeMode::BetweenLayers => {
                sw.left_layer_id = id_at(sw.left_layer_index);
                sw.right_layer_id = id_at(sw.right_layer_index);
                sw.target_layer_id = None;
            }
            SavedSwipeMode::IntraLayerEpochs => {
                sw.left_layer_id = None;
                sw.right_layer_id = None;
                sw.target_layer_id = id_at(sw.target_layer_index);
            }
        }
    }
}

/// Wire helper for [`WorkspaceSnapshot`] that deserializes `open_layers` via
/// [`deserialize_lossy_tagged_vec_slots`] so unknown future layer `"kind"`
/// variants skip cleanly while surviving [`SavedSwipeState`] positional layer
/// indices are deterministically remapped (or cleared if their target skipped).
#[derive(Default, Deserialize)]
#[serde(default)]
struct WorkspaceSnapshotWire {
    #[serde(deserialize_with = "deserialize_lossy_opt")]
    basemap: Option<BasemapSelection>,
    #[serde(deserialize_with = "deserialize_lossy_tagged_vec_slots")]
    open_layers: Vec<Option<SavedLayerEntry>>,
    open_vectors: Vec<SavedVectorEntry>,
    xyz_overlays: Vec<SavedXyzOverlayEntry>,
    bookmarks: Vec<CameraBookmark>,
    last_camera: Option<SavedCameraPose>,
    swipe: Option<SavedSwipeState>,
    scene_clock: Option<SceneClockWire>,
}

/// Unified workspace state shared identically by [`AppSession`] and portable
/// [`super::project::ProjectFile`] (`#[serde(flatten)]`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct WorkspaceSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) basemap: Option<BasemapSelection>,
    pub(crate) open_layers: Vec<SavedLayerEntry>,
    pub(crate) open_vectors: Vec<SavedVectorEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) xyz_overlays: Vec<SavedXyzOverlayEntry>,
    pub(crate) bookmarks: Vec<CameraBookmark>,
    pub(crate) last_camera: Option<SavedCameraPose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) swipe: Option<SavedSwipeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scene_clock: Option<SceneClockWire>,
}

impl<'de> Deserialize<'de> for WorkspaceSnapshot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = WorkspaceSnapshotWire::deserialize(deserializer)?;
        let mut open_layers = Vec::with_capacity(wire.open_layers.len());
        let mut index_map = Vec::with_capacity(wire.open_layers.len());
        for slot in wire.open_layers {
            if let Some(entry) = slot {
                let new_idx = open_layers.len();
                open_layers.push(entry);
                index_map.push(Some(new_idx));
            } else {
                index_map.push(None);
            }
        }
        let mut swipe = wire.swipe;
        remap_saved_swipe(&mut swipe, &open_layers, &index_map);
        Ok(Self {
            basemap: wire.basemap,
            open_layers,
            open_vectors: wire.open_vectors,
            xyz_overlays: wire.xyz_overlays,
            bookmarks: wire.bookmarks,
            last_camera: wire.last_camera,
            swipe,
            scene_clock: wire.scene_clock,
        })
    }
}

impl WorkspaceSnapshot {
    /// Normalize bounds, sanitize all remote URLs, drop invalid entries, and
    /// remap (or clear) [`SavedSwipeState`] layer references.
    pub(crate) fn normalize(&mut self) {
        let mut kept_layers = Vec::with_capacity(self.open_layers.len());
        let mut index_map = Vec::with_capacity(self.open_layers.len());
        for mut entry in std::mem::take(&mut self.open_layers) {
            if entry.sanitize() {
                let new_idx = kept_layers.len();
                kept_layers.push(entry);
                index_map.push(Some(new_idx));
            } else {
                index_map.push(None);
            }
        }
        self.open_layers = kept_layers;
        remap_saved_swipe(&mut self.swipe, &self.open_layers, &index_map);
        self.open_vectors.retain_mut(|v| {
            v.layer_name = v
                .layer_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let keep = !v.path.as_os_str().is_empty();
            if keep {
                v.opacity = clamp_opacity(v.opacity);
                v.style.sanitize();
            }
            keep
        });
        self.xyz_overlays.retain_mut(SavedXyzOverlayEntry::sanitize);
        self.bookmarks
            .retain(|b| !b.name.trim().is_empty() && b.pose.is_valid());
        self.bookmarks.truncate(MAX_BOOKMARKS);
        if let Some(cam) = self.last_camera
            && !cam.is_valid()
        {
            self.last_camera = None;
        }
        let layer_count = self.open_layers.len();
        if let Some(mut sw) = self.swipe.take()
            && sw.normalize(layer_count)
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
    #[serde(default)]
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

    /// Load `session.json` from `paths`, backing up corrupt files to `.corrupt`
    /// while preserving files written by a newer schema version untouched.
    pub(super) fn load_or_default_checked(paths: &StoragePaths) -> VersionedJsonLoad<Self> {
        let mut loaded: VersionedJsonLoad<Self> = read_versioned_json_or_default_with_backup(
            &paths.session_path(),
            WORKSPACE_SCHEMA_VERSION,
        );
        loaded.value.normalize();
        loaded
    }

    /// Load `session.json` from `paths` (backing up corrupt files to `.corrupt`).
    #[cfg(test)]
    pub(super) fn load_or_default(paths: &StoragePaths) -> Self {
        Self::load_or_default_checked(paths).value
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
