//! Non-blocking native OS file picker and save dialog wrapper (`rfd` with
//! `xdg-portal` + `wayland`, zero `gtk3` build dependencies; dynamically loads
//! `libdbus-1` at runtime with `zenity` fallback on Linux), preserving
//! text-path and drag-and-drop fallbacks on minimal Linux window managers.
//!
//! Uses `rfd::AsyncFileDialog` constructed on the UI thread with
//! `.set_parent(frame)` (starting a non-blocking sheet on macOS and a lazy
//! future on Windows/Linux) and drives the resulting `Send + 'static` future
//! off-thread via `pollster::block_on`, so modal pickers never freeze `eframe`
//! on any OS.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use veldmap_core::geo::FeatureTable;
use veldmap_core::sync::{CancelToken, Wakeup};

use crate::export::{GeoTiffCompressionChoice, GeoTiffExportBounds, PendingPngExport};
use crate::layers::{LayerId, ScannedTimelineFile, scan_dated_raster_folder};
use crate::storage::project::ProjectFile;
use crate::vectors::{VectorFormatKind, VectorLayerId, write_table_to_path};

/// Frozen Float32 GeoTIFF export parameters captured when the user clicks
/// `"Save GeoTIFF…"` so background workspace changes or camera panning while
/// the native Save dialog is open never silently substitute another layer or
/// viewport extent.
#[derive(Clone, Copy, Debug)]
pub(super) struct PendingGeoTiffExport {
    pub(super) layer_id: LayerId,
    pub(super) bounds: GeoTiffExportBounds,
    pub(super) compression: GeoTiffCompressionChoice,
    pub(super) viewport_bbox: Option<[f64; 4]>,
}

/// Completed result from a background native file dialog or background project
/// load.
#[derive(Clone, Debug)]
pub(super) enum FileDialogEvent {
    OpenFiles(Vec<PathBuf>),
    TimelineFolderScanned {
        dir: PathBuf,
        result: Result<Vec<ScannedTimelineFile>, String>,
    },
    GeoJsonSaved {
        path: PathBuf,
        result: Result<(), String>,
    },
    CsvSaved {
        path: PathBuf,
        result: Result<(), String>,
    },
    ProjectSaved {
        path: PathBuf,
        has_unsaved_vectors: bool,
        result: Result<(), String>,
    },
    ProjectLoaded {
        seq: u64,
        path: PathBuf,
        result: Result<Box<ProjectFile>, String>,
    },
    PngExportPathPicked {
        path: PathBuf,
        request: Box<PendingPngExport>,
    },
    GeoTiffExportPathPicked {
        path: PathBuf,
        request: PendingGeoTiffExport,
    },
    VectorLayerSaved {
        layer_id: VectorLayerId,
        path: PathBuf,
        format: VectorFormatKind,
        saved_table: Arc<FeatureTable>,
        result: Result<(), String>,
    },
    VectorLayerSaveCancelled,
    FallbackFontPicked(PathBuf),
}

/// Normalize a user-picked save path to end with `.veldmap.json` without
/// producing `.json.veldmap.json` or `.veldmap.veldmap.json` when the OS save
/// dialog auto-appends `.json` from the filter.
fn normalize_project_save_path(path: PathBuf) -> PathBuf {
    if crate::storage::project::is_project_path(&path) {
        return path;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        let mut os = path.into_os_string();
        os.push(crate::storage::project::PROJECT_FILE_SUFFIX);
        return PathBuf::from(os);
    };
    let lower = name.to_ascii_lowercase();
    let base_name = if lower.ends_with(".json") {
        &name[..name.len() - ".json".len()]
    } else {
        name
    };
    let final_name = if base_name.to_ascii_lowercase().ends_with(".veldmap") {
        format!("{base_name}.json")
    } else {
        format!(
            "{base_name}{}",
            crate::storage::project::PROJECT_FILE_SUFFIX
        )
    };
    path.with_file_name(final_name)
}

/// Append `.png` to a user-picked PNG save path unless it already ends with
/// `.png`, preserving dotted stems such as `sentinel2.2026.11.27`.
fn normalize_png_save_path(path: PathBuf) -> PathBuf {
    normalize_extension_save_path(path, "png")
}

fn normalize_csv_save_path(path: PathBuf) -> PathBuf {
    normalize_extension_save_path(path, "csv")
}

fn normalize_geotiff_save_path(path: PathBuf) -> PathBuf {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tif") || e.eq_ignore_ascii_case("tiff"))
    {
        return path;
    }
    normalize_extension_save_path(path, "tif")
}

fn normalize_extension_save_path(path: PathBuf, ext: &str) -> PathBuf {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
    {
        return path;
    }
    let mut os = path.into_os_string();
    os.push(".");
    os.push(ext);
    PathBuf::from(os)
}

/// Native file dialog operation kind used to tailor error notices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DialogKind {
    Open,
    Save,
}

/// Error returned when a native file dialog cannot be spawned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DialogSpawnError {
    Busy,
    SpawnFailed,
}

impl DialogSpawnError {
    pub(super) const fn notice(self, kind: DialogKind) -> &'static str {
        match (self, kind) {
            (Self::Busy, _) => "Another file dialog is already open.",
            (Self::SpawnFailed, DialogKind::Open) => {
                "Unable to open native file dialog on this system."
            }
            (Self::SpawnFailed, DialogKind::Save) => {
                "Unable to open native save dialog on this system."
            }
        }
    }
}

struct BusyResetGuard {
    busy: Arc<AtomicBool>,
    wakeup: Wakeup,
}

impl Drop for BusyResetGuard {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
        (self.wakeup)();
    }
}

fn load_project_event(seq: u64, path: PathBuf) -> FileDialogEvent {
    let result = ProjectFile::load_from(&path)
        .map(Box::new)
        .map_err(|e| format!("failed to load '{}': {e}", path.display()));
    FileDialogEvent::ProjectLoaded { seq, path, result }
}

/// Manages off-UI-thread native `rfd` open/save dialogs so modal OS pickers
/// never freeze the `eframe` render loop.
pub(super) struct DialogHost {
    tx: Sender<FileDialogEvent>,
    rx: Receiver<FileDialogEvent>,
    busy: Arc<AtomicBool>,
    project_load_seq: Arc<AtomicU64>,
    shutdown: CancelToken,
    wakeup: Wakeup,
}

impl DialogHost {
    pub(super) fn new(wakeup: Wakeup) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            busy: Arc::new(AtomicBool::new(false)),
            project_load_seq: Arc::new(AtomicU64::new(0)),
            shutdown: CancelToken::new(),
            wakeup,
        }
    }

    /// Cancel any in-flight background folder scan on application shutdown.
    pub(super) fn begin_shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Return the latest dispatched project-load sequence number so older slow
    /// background loads never overwrite a newer selection.
    pub(super) fn latest_project_load_seq(&self) -> u64 {
        self.project_load_seq.load(Ordering::Acquire)
    }

    /// Advance the project-load sequence counter so any in-flight background
    /// `.veldmap.json` load (including a slow CLI startup load) is ignored on
    /// completion.
    pub(super) fn cancel_pending_project_loads(&self) {
        self.project_load_seq.fetch_add(1, Ordering::AcqRel);
    }

    /// Load a `.veldmap.json` project file off the UI thread (used for
    /// drag-and-drop, Recent Files, Open Path prompt, and CLI startup args
    /// without blocking on or racing with native OS dialog state).
    pub(super) fn spawn_load_project_path(&self, path: PathBuf) -> Result<u64, String> {
        let seq = self.project_load_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&self.wakeup);
        thread::Builder::new()
            .name("veldmap-load-project".to_owned())
            .spawn(move || {
                let _ = tx.send(load_project_event(seq, path));
                (wakeup)();
            })
            .map_err(|_| "failed to spawn background project loader".to_owned())?;
        Ok(seq)
    }

    fn spawn_dialog_future<F>(&self, thread_name: &str, fut: F) -> Result<(), DialogSpawnError>
    where
        F: Future<Output = Option<FileDialogEvent>> + Send + 'static,
    {
        let tx = self.tx.clone();
        let busy = Arc::clone(&self.busy);
        let wakeup = Arc::clone(&self.wakeup);
        let spawned = thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || {
                let _guard = BusyResetGuard { busy, wakeup };
                if let Some(ev) = pollster::block_on(fut) {
                    let _ = tx.send(ev);
                }
            });
        if spawned.is_err() {
            self.busy.store(false, Ordering::Release);
            return Err(DialogSpawnError::SpawnFailed);
        }
        Ok(())
    }

    fn try_acquire_busy(&self) -> bool {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Acquire the single-dialog busy gate BEFORE invoking `build_fut` on the
    /// UI thread (macOS AppKit opens a sheet immediately inside `.pick_file*()`
    /// / `.save_file()`), then drive the resulting future off-thread.
    fn run_exclusive_dialog<F>(
        &self,
        thread_name: &str,
        build_fut: impl FnOnce() -> F,
    ) -> Result<(), DialogSpawnError>
    where
        F: Future<Output = Option<FileDialogEvent>> + Send + 'static,
    {
        if !self.try_acquire_busy() {
            return Err(DialogSpawnError::Busy);
        }
        let fut = build_fut();
        self.spawn_dialog_future(thread_name, fut)
    }

    /// Spawn a non-blocking native multi-file open dialog for GeoTIFF, PNG,
    /// JPEG, GeoJSON, GeoPackage, Shapefile, and `.veldmap.json` project files,
    /// parented to `frame`.
    pub(super) fn spawn_open_files(&self, frame: &eframe::Frame) -> Result<(), DialogSpawnError> {
        self.run_exclusive_dialog("veldmap-file-dialog", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title("Open Files or VeldMap Project")
                .add_filter(
                    "Geospatial Rasters, Vectors & Projects",
                    &[
                        "tif", "tiff", "png", "jpg", "jpeg", "geojson", "json", "gpkg", "shp",
                    ],
                )
                .add_filter("VeldMap Project (*.veldmap.json)", &["json"])
                .add_filter("GeoTIFF / COG", &["tif", "tiff"])
                .add_filter("Images (with world file)", &["png", "jpg", "jpeg"])
                .add_filter(
                    "Vectors (GeoJSON / GeoPackage / Shapefile)",
                    &["geojson", "json", "gpkg", "shp"],
                )
                .pick_files();
            async move {
                let handles = fut.await?;
                let paths: Vec<PathBuf> = handles.into_iter().map(PathBuf::from).collect();
                (!paths.is_empty()).then_some(FileDialogEvent::OpenFiles(paths))
            }
        })
    }

    /// Spawn a non-blocking native file picker for an optional local fallback
    /// font (`.ttf`, `.otf`, `.ttc`), parented to `frame`.
    pub(super) fn spawn_pick_fallback_font(
        &self,
        frame: &eframe::Frame,
    ) -> Result<(), DialogSpawnError> {
        self.run_exclusive_dialog("veldmap-font-dialog", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title("Choose Fallback Font")
                .add_filter("Font Files (.ttf, .otf, .ttc)", &["ttf", "otf", "ttc"])
                .pick_file();
            async move {
                let handle = fut.await?;
                Some(FileDialogEvent::FallbackFontPicked(PathBuf::from(handle)))
            }
        })
    }

    /// Spawn a non-blocking native folder picker for building a local dated
    /// multi-temporal `Timeline` layer, running the directory + TIFF DateTime
    /// scan off the UI thread.
    pub(super) fn spawn_open_folder_timeline(
        &self,
        frame: &eframe::Frame,
    ) -> Result<(), DialogSpawnError> {
        let cancel = self.shutdown.child_token();
        self.run_exclusive_dialog("veldmap-folder-timeline", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title("Open Dated Raster Folder as Timeline")
                .pick_folder();
            async move {
                let handle = fut.await?;
                let dir = PathBuf::from(handle);
                let result = scan_dated_raster_folder(&dir, &cancel);
                Some(FileDialogEvent::TimelineFolderScanned { dir, result })
            }
        })
    }

    /// Spawn a non-blocking native save dialog for RFC 7946 GeoJSON export,
    /// capturing `geojson_payload` at click time and writing the file off the
    /// UI thread once the user selects a destination.
    pub(super) fn spawn_save_geojson(
        &self,
        default_name: &str,
        geojson_payload: String,
        frame: &eframe::Frame,
    ) -> Result<(), DialogSpawnError> {
        self.run_exclusive_dialog("veldmap-save-dialog", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title("Export Measurement as RFC 7946 GeoJSON")
                .set_file_name(default_name)
                .add_filter("GeoJSON", &["geojson", "json"])
                .save_file();
            async move {
                let handle = fut.await?;
                let path = PathBuf::from(handle);
                let result =
                    veldmap_storage::write_atomic_durable(&path, geojson_payload.as_bytes())
                        .map_err(|e| format!("failed to write '{}': {e}", path.display()));
                Some(FileDialogEvent::GeoJsonSaved { path, result })
            }
        })
    }

    /// Spawn a non-blocking native save dialog for RFC 4180 CSV analytics
    /// export, capturing `csv_payload` at click time and writing durably off
    /// the UI thread.
    pub(super) fn spawn_save_csv(
        &self,
        default_name: &str,
        csv_payload: String,
        frame: &eframe::Frame,
    ) -> Result<(), DialogSpawnError> {
        self.run_exclusive_dialog("veldmap-save-csv", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title("Export Analytics as RFC 4180 CSV")
                .set_file_name(default_name)
                .add_filter("CSV (*.csv)", &["csv"])
                .save_file();
            async move {
                let handle = fut.await?;
                let path = normalize_csv_save_path(PathBuf::from(handle));
                let result = veldmap_storage::write_atomic_durable(&path, csv_payload.as_bytes())
                    .map_err(|e| format!("failed to write '{}': {e}", path.display()));
                Some(FileDialogEvent::CsvSaved { path, result })
            }
        })
    }

    /// Spawn a non-blocking native save dialog for a `.veldmap.json` project
    /// file, writing the sanitized/relativized project off the UI thread.
    pub(super) fn spawn_save_project(
        &self,
        default_name: &str,
        project: ProjectFile,
        has_unsaved_vectors: bool,
        frame: &eframe::Frame,
    ) -> Result<(), DialogSpawnError> {
        self.run_exclusive_dialog("veldmap-save-project", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title("Save VeldMap Project")
                .set_file_name(default_name)
                .add_filter("VeldMap Project (*.veldmap.json)", &["json"])
                .save_file();
            async move {
                let handle = fut.await?;
                let path = normalize_project_save_path(PathBuf::from(handle));
                let result = project
                    .save_to(&path)
                    .map_err(|e| format!("failed to save '{}': {e}", path.display()));
                Some(FileDialogEvent::ProjectSaved {
                    path,
                    has_unsaved_vectors,
                    result,
                })
            }
        })
    }

    /// Spawn a non-blocking native open dialog for a `.veldmap.json` project
    /// file, reading and resolving relative paths off the UI thread.
    pub(super) fn spawn_open_project(&self, frame: &eframe::Frame) -> Result<(), DialogSpawnError> {
        let seq_counter = Arc::clone(&self.project_load_seq);
        self.run_exclusive_dialog("veldmap-open-project", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title("Open VeldMap Project")
                .add_filter("VeldMap Project (*.veldmap.json)", &["json"])
                .pick_file();
            async move {
                let handle = fut.await?;
                let path = PathBuf::from(handle);
                let seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                Some(load_project_event(seq, path))
            }
        })
    }

    /// Spawn a non-blocking native save dialog selecting a destination `.png`
    /// path for cartographic PNG export, carrying the frozen non-viewport
    /// `request` (`PendingPngExport`).
    pub(super) fn spawn_pick_png_export_path(
        &self,
        default_name: &str,
        request: PendingPngExport,
        frame: &eframe::Frame,
    ) -> Result<(), DialogSpawnError> {
        let request = Box::new(request);
        self.run_exclusive_dialog("veldmap-export-png-dialog", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title("Export Globe Viewport as PNG")
                .set_file_name(default_name)
                .add_filter("PNG Image", &["png"])
                .save_file();
            async move {
                let handle = fut.await?;
                let path = normalize_png_save_path(PathBuf::from(handle));
                Some(FileDialogEvent::PngExportPathPicked { path, request })
            }
        })
    }

    /// Spawn a non-blocking native save dialog selecting a destination `.tif`
    /// path for Float32 GeoTIFF export, carrying the frozen export `request`.
    pub(super) fn spawn_pick_geotiff_export_path(
        &self,
        default_name: &str,
        request: PendingGeoTiffExport,
        frame: &eframe::Frame,
    ) -> Result<(), DialogSpawnError> {
        self.run_exclusive_dialog("veldmap-export-geotiff-dialog", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title("Export Float32 GeoTIFF")
                .set_file_name(default_name)
                .add_filter("GeoTIFF (*.tif, *.tiff)", &["tif", "tiff"])
                .save_file();
            async move {
                let handle = fut.await?;
                let path = normalize_geotiff_save_path(PathBuf::from(handle));
                Some(FileDialogEvent::GeoTiffExportPathPicked { path, request })
            }
        })
    }

    /// Spawn a non-blocking native save dialog for an authored vector layer
    /// (`.gpkg` or `.geojson`), writing the [`FeatureTable`] atomically off the
    /// UI thread (enforcing `.gpkg` `sqlite_master` overwrite safety and OGC
    /// WKT1 Req 11).
    pub(super) fn spawn_save_vector_layer(
        &self,
        layer_id: VectorLayerId,
        default_name: &str,
        format: VectorFormatKind,
        table: Arc<FeatureTable>,
        frame: &eframe::Frame,
    ) -> Result<(), DialogSpawnError> {
        let (title, filter_label, exts, default_ext) = match format {
            VectorFormatKind::GeoPackage => (
                "Save Vector Layer as OGC GeoPackage (.gpkg)",
                "GeoPackage (*.gpkg)",
                &["gpkg"][..],
                "gpkg",
            ),
            _ => (
                "Save Vector Layer as RFC 7946 GeoJSON (.geojson)",
                "GeoJSON (*.geojson, *.json)",
                &["geojson", "json"][..],
                "geojson",
            ),
        };
        let target_format = match format {
            VectorFormatKind::GeoPackage => VectorFormatKind::GeoPackage,
            _ => VectorFormatKind::GeoJson,
        };
        self.run_exclusive_dialog("veldmap-save-vector", || {
            let fut = rfd::AsyncFileDialog::new()
                .set_parent(frame)
                .set_title(title)
                .set_file_name(default_name)
                .add_filter(filter_label, exts)
                .save_file();
            async move {
                let Some(handle) = fut.await else {
                    return Some(FileDialogEvent::VectorLayerSaveCancelled);
                };
                let raw_path = PathBuf::from(handle);
                let path = if target_format == VectorFormatKind::GeoPackage {
                    normalize_extension_save_path(raw_path, default_ext)
                } else if raw_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| {
                        e.eq_ignore_ascii_case("geojson") || e.eq_ignore_ascii_case("json")
                    })
                {
                    raw_path
                } else {
                    normalize_extension_save_path(raw_path, default_ext)
                };
                let result = write_table_to_path(&path, target_format, &table);
                Some(FileDialogEvent::VectorLayerSaved {
                    layer_id,
                    path,
                    format: target_format,
                    saved_table: table,
                    result,
                })
            }
        })
    }

    /// Drain any completed file dialog events without blocking.
    pub(super) fn poll(&self) -> Vec<FileDialogEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_path_normalization_avoids_double_extensions_and_preserves_dotted_stems() {
        assert_eq!(
            normalize_project_save_path(PathBuf::from("study.json")),
            PathBuf::from("study.veldmap.json")
        );
        assert_eq!(
            normalize_project_save_path(PathBuf::from("study.veldmap")),
            PathBuf::from("study.veldmap.json")
        );
        assert_eq!(
            normalize_project_save_path(PathBuf::from("study.veldmap.json")),
            PathBuf::from("study.veldmap.json")
        );
        assert_eq!(
            normalize_project_save_path(PathBuf::from("dir/site.2026.11")),
            PathBuf::from("dir/site.2026.11.veldmap.json")
        );

        assert_eq!(
            normalize_png_save_path(PathBuf::from("sentinel2.2026.11.27")),
            PathBuf::from("sentinel2.2026.11.27.png")
        );
        assert_eq!(
            normalize_png_save_path(PathBuf::from("figure.PNG")),
            PathBuf::from("figure.PNG")
        );
    }
}
