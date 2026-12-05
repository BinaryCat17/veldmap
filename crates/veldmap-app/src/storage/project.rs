//! Explicit user-saved `.veldmap.json` project files with sanitized remote
//! COG / `BandMath` / `Timeline` / `DemMosaic` / `CatalogMosaic` URLs (zero
//! credentials/presigned query tokens) and same-root relative local path
//! serialization with absolute fallback.

use std::ops::{Deref, DerefMut};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use veldmap_storage::{StorageError, write_json_durable};

use super::session::{
    SavedLayerEntry, SavedVectorEntry, WORKSPACE_SCHEMA_VERSION, WorkspaceSnapshot,
    deserialize_v1_version,
};

/// File suffix identifying portable VeldMap project files.
pub(crate) const PROJECT_FILE_SUFFIX: &str = ".veldmap.json";

/// Upper size bound for loading a user-selected `.veldmap.json` project file (16 MiB).
const MAX_PROJECT_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Return whether `path` is a `.veldmap.json` project file (checked before
/// `is_vector_path`, which matches generic `.json`).
pub(crate) fn is_project_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(PROJECT_FILE_SUFFIX))
}

/// Normalize a path lexically (collapsing `.` and resolving non-leading `..`)
/// without touching the filesystem so path relativization works deterministically
/// even for offline/unmounted paths.
fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(comp),
            },
            other => out.push(other),
        }
    }
    let mut result = PathBuf::new();
    for comp in out {
        result.push(comp.as_os_str());
    }
    result
}

fn components_equal(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        match (a, b) {
            (Component::Prefix(pa), Component::Prefix(pb)) => match (pa.kind(), pb.kind()) {
                (
                    Prefix::Disk(da) | Prefix::VerbatimDisk(da),
                    Prefix::Disk(db) | Prefix::VerbatimDisk(db),
                ) => da.eq_ignore_ascii_case(&db),
                (
                    Prefix::UNC(sa, sha) | Prefix::VerbatimUNC(sa, sha),
                    Prefix::UNC(sb, shb) | Prefix::VerbatimUNC(sb, shb),
                ) => {
                    sa.to_string_lossy().to_lowercase() == sb.to_string_lossy().to_lowercase()
                        && sha.to_string_lossy().to_lowercase()
                            == shb.to_string_lossy().to_lowercase()
                }
                _ => pa
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&pb.as_os_str().to_string_lossy()),
            },
            (Component::Normal(na), Component::Normal(nb)) => {
                na.to_string_lossy().to_lowercase() == nb.to_string_lossy().to_lowercase()
            }
            _ => a == b,
        }
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Express `target` relative to `base_dir` when both are absolute paths on the
/// exact same root/drive/UNC prefix, falling back to the cleaned absolute
/// `target` across different drives or when `base_dir` is relative.
fn make_path_relative_if_same_root(base_dir: &Path, target: &Path) -> PathBuf {
    if !base_dir.is_absolute() || !target.is_absolute() {
        return target.to_path_buf();
    }
    let base_clean = lexical_clean(base_dir);
    let target_clean = lexical_clean(target);
    let base_comps: Vec<Component<'_>> = base_clean.components().collect();
    let target_comps: Vec<Component<'_>> = target_clean.components().collect();

    // Verify identical root/prefix (e.g. same Windows drive letter or Unix `/`).
    let mut prefix_len = 0usize;
    while prefix_len < base_comps.len()
        && prefix_len < target_comps.len()
        && matches!(
            base_comps[prefix_len],
            Component::Prefix(_) | Component::RootDir
        )
    {
        if !components_equal(base_comps[prefix_len], target_comps[prefix_len]) {
            return target_clean;
        }
        prefix_len += 1;
    }
    if prefix_len == 0
        || target_comps
            .get(prefix_len)
            .is_some_and(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return target_clean;
    }

    let mut common = prefix_len;
    while common < base_comps.len()
        && common < target_comps.len()
        && components_equal(base_comps[common], target_comps[common])
    {
        common += 1;
    }

    let mut rel = PathBuf::new();
    for _ in common..base_comps.len() {
        rel.push("..");
    }
    for comp in &target_comps[common..] {
        rel.push(comp.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        rel
    }
}

/// Resolve a `stored` path from a `.veldmap.json` file against `base_dir`
/// (returning absolute paths cleaned as-is, and joining relative paths onto
/// `base_dir`).
fn resolve_project_path(base_dir: &Path, stored: &Path) -> PathBuf {
    if stored.as_os_str().is_empty() || stored.is_absolute() {
        return stored.to_path_buf();
    }
    lexical_clean(&base_dir.join(stored))
}

fn map_layer_paths(layers: &mut [SavedLayerEntry], mut f: impl FnMut(&Path) -> PathBuf) {
    for layer in layers {
        layer.visit_local_paths_mut(|path| {
            *path = f(path);
        });
    }
}

/// Portable `.veldmap.json` workspace project file (sanitized URLs, relative
/// local paths on the same drive/root, zero credentials or recent-file history).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProjectFile {
    #[serde(deserialize_with = "deserialize_v1_version")]
    pub(super) version: u32,
    #[serde(flatten)]
    pub(crate) workspace: WorkspaceSnapshot,
}

impl Default for ProjectFile {
    fn default() -> Self {
        Self {
            version: WORKSPACE_SCHEMA_VERSION,
            workspace: WorkspaceSnapshot::default(),
        }
    }
}

impl Deref for ProjectFile {
    type Target = WorkspaceSnapshot;

    fn deref(&self) -> &Self::Target {
        &self.workspace
    }
}

impl DerefMut for ProjectFile {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.workspace
    }
}

fn anchor_to_cwd(path: &Path, cwd: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(dir) = cwd {
        dir.join(path)
    } else {
        path.to_path_buf()
    }
}

impl ProjectFile {
    /// Wrap a [`WorkspaceSnapshot`] into a normalized `v1` portable
    /// `.veldmap.json` [`ProjectFile`] (never including `recent_files`).
    pub(crate) fn from_workspace(mut workspace: WorkspaceSnapshot) -> Self {
        workspace.normalize();
        Self {
            version: WORKSPACE_SCHEMA_VERSION,
            workspace,
        }
    }

    /// Normalize bounds, sanitize all remote URLs, and drop invalid entries.
    pub(crate) fn normalize(&mut self) {
        self.version = WORKSPACE_SCHEMA_VERSION;
        self.workspace.normalize();
    }

    /// Save a normalized, sanitized copy to `project_path`, relativizing local
    /// raster and vector paths against `project_path.parent()` (anchoring
    /// relative inputs against the current working directory first) when on the
    /// same root/drive.
    pub(crate) fn save_to(&self, project_path: &Path) -> Result<(), StorageError> {
        let mut copy = self.clone();
        copy.normalize();
        let cwd = std::env::current_dir().ok();
        let anchored = anchor_to_cwd(project_path, cwd.as_deref());
        if let Some(base_dir) = anchored.parent().filter(|p| p.is_absolute()) {
            map_layer_paths(&mut copy.open_layers, |p| {
                let abs = anchor_to_cwd(p, cwd.as_deref());
                make_path_relative_if_same_root(base_dir, &abs)
            });
            for v in &mut copy.open_vectors {
                if let SavedVectorEntry::File { path, .. } = v
                    && !path.as_os_str().is_empty()
                {
                    let abs = anchor_to_cwd(path, cwd.as_deref());
                    *path = make_path_relative_if_same_root(base_dir, &abs);
                }
            }
        }
        write_json_durable(project_path, &copy)
    }

    /// Load and normalize a `.veldmap.json` project file, resolving relative
    /// local paths against `project_path.parent()` (anchored to the current
    /// working directory when `project_path` itself is relative).
    pub(crate) fn load_from(project_path: &Path) -> Result<Self, StorageError> {
        let mut project: Self =
            veldmap_storage::read_json_limited(project_path, MAX_PROJECT_FILE_BYTES)?;
        let cwd = (!project_path.is_absolute())
            .then(|| std::env::current_dir().ok())
            .flatten();
        let anchored = anchor_to_cwd(project_path, cwd.as_deref());
        if let Some(base_dir) = anchored.parent().filter(|p| !p.as_os_str().is_empty()) {
            map_layer_paths(&mut project.open_layers, |p| {
                resolve_project_path(base_dir, p)
            });
            for v in &mut project.open_vectors {
                if let SavedVectorEntry::File { path, .. } = v {
                    *path = resolve_project_path(base_dir, path);
                }
            }
        }
        project.normalize();
        Ok(project)
    }
}

#[cfg(test)]
#[path = "project_tests.rs"]
mod tests;
