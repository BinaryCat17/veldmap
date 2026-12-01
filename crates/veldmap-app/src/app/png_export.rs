//! Non-blocking offscreen cartographic PNG export coordinator and pure
//! template DTO assembly helpers for [`super::VeldmapApp`].
//!
//! Never calls blocking `device.poll(Wait)` on the UI thread: GPU readback uses
//! `map_async` + `Wakeup`, and cartographic overlay/template compositing + PNG
//! encoding (`veldmap_raster::encode_png_rgba8`) + durable atomic write execute
//! on a tracked background thread joined cleanly on completion or shutdown.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use veldmap_core::clock::{SceneClock, SceneTemporalMode};
use veldmap_core::expr::DiffSign;
use veldmap_core::sync::{Wakeup, lock_unpoisoned};

use crate::analytics::{
    AgronomyAlertConfig, AnalyticsResult, FieldAlertStatus, ForestrySortColumn,
    LeaderboardSortColumn, build_field_leaderboard, build_forestry_stand_table,
    sort_field_leaderboard, sort_forestry_stand_table,
};
use crate::clamp_unit_ratio;
use crate::colormap::ColorbarInfo;
use crate::export::{
    CartographicExportOptions, CartographicOverlaySpec, ExportCrsProvenance, ExportKpiColumn,
    ExportKpiTable, ExportLegend, ExportLegendSwatch, ExportSwipeDivider, ExportVectorLabel,
    MAX_EXPORT_KPI_ROWS, MAX_EXPORT_LEGEND_SWATCHES, MAX_EXPORT_VECTOR_LABELS, PendingPngExport,
    composite_cartographic_export,
};
use crate::format;
use crate::layers::{
    CatalogMosaicCompareMode, LayerId, LayerSummary, LayerSummaryKind, TimelineCompareMode,
};
use crate::storage::settings::BasemapSelection;
use crate::vectors::{
    ParcelTableSnapshot, ProjectedVectorLabel, VectorFillMode, VectorLayerSummary,
};

use super::swipe::AppSwipeTarget;
use super::viewport_bridge::PngReadbackBridge;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureBridgePoll {
    Waiting,
    Ready,
    Rearm,
    Dropped,
}

struct ActiveCapture {
    path: PathBuf,
    spec: CartographicOverlaySpec,
    bridge: Arc<Mutex<PngReadbackBridge>>,
    submitted_to_gpu: bool,
    rearm_attempts: u8,
}

/// Completed off-UI-thread PNG encode/write outcome.
pub(super) struct PngExportDone {
    pub(super) path: PathBuf,
    pub(super) result: Result<(), String>,
}

/// Coordinates non-blocking GPU readback staging and tracked off-UI-thread
/// cartographic overlay/template compositing + PNG encoding.
pub(super) struct PngExportController {
    modal_open: bool,
    options: CartographicExportOptions,
    /// Last auto-generated caption populated by `open_modal` / `reset_caption`
    /// so Site/date/Lens changes refresh untouched captions without clobbering
    /// user-edited titles.
    last_auto_caption: Option<String>,
    active_capture: Option<ActiveCapture>,
    encode_thread: Option<JoinHandle<()>>,
    encode_tx: Sender<PngExportDone>,
    encode_rx: Receiver<PngExportDone>,
    wakeup: Wakeup,
    last_notice: Option<String>,
}

impl PngExportController {
    pub(super) fn new(wakeup: Wakeup) -> Self {
        let (encode_tx, encode_rx) = mpsc::channel();
        Self {
            modal_open: false,
            options: CartographicExportOptions::default(),
            last_auto_caption: None,
            active_capture: None,
            encode_thread: None,
            encode_tx,
            encode_rx,
            wakeup,
            last_notice: None,
        }
    }

    /// Open the Export PNG modal, refreshing `options.caption_text` whenever it
    /// is empty or still equals the previously auto-populated caption (so
    /// Site/date/Lens changes never leave a stale auto-caption while custom
    /// user titles are preserved).
    pub(super) fn open_modal(&mut self, suggested_caption: String) {
        self.modal_open = true;
        self.last_notice = None;
        let current_trimmed = self.options.caption_text.trim();
        let matches_prev_auto = self
            .last_auto_caption
            .as_deref()
            .is_some_and(|prev| prev.trim() == current_trimmed);
        if (current_trimmed.is_empty() || matches_prev_auto) && !suggested_caption.is_empty() {
            self.options.caption_text = suggested_caption.clone();
            self.last_auto_caption = Some(suggested_caption);
        } else if current_trimmed.is_empty() {
            self.last_auto_caption = None;
        }
    }

    /// Explicitly reset `options.caption_text` back to `suggested_caption`.
    pub(super) fn reset_caption(&mut self, suggested_caption: String) {
        self.options.caption_text = suggested_caption.clone();
        self.last_auto_caption =
            (!suggested_caption.trim().is_empty()).then_some(suggested_caption);
    }

    pub(super) const fn options(&self) -> &CartographicExportOptions {
        &self.options
    }

    pub(super) fn modal_state_mut(&mut self) -> (&mut bool, &mut CartographicExportOptions) {
        (&mut self.modal_open, &mut self.options)
    }

    pub(super) fn last_notice(&self) -> Option<&str> {
        self.last_notice.as_deref()
    }

    /// Return `true` while either GPU readback or background CPU PNG encoding
    /// is in flight (disables concurrent export triggers and displays spinner).
    pub(super) fn is_busy(&self) -> bool {
        self.active_capture.is_some() || self.encode_thread.is_some()
    }

    /// Return `true` strictly while waiting on `wgpu` GPU readback / `map_async`
    /// completion so `schedule_next_repaint` polls `device.poll(Poll)` without
    /// spinning during CPU background encoding (which wakes via `Wakeup`).
    pub(super) fn needs_gpu_poll(&self) -> bool {
        self.active_capture.is_some()
    }

    /// Arm a clean-frame-safe GPU readback for the next paint callback.
    /// Returns `false` if a capture or background PNG encode is already in flight.
    pub(super) fn begin_capture(&mut self, path: PathBuf, spec: CartographicOverlaySpec) -> bool {
        if self.is_busy() {
            return false;
        }
        self.last_notice = Some("Capturing viewport…".to_owned());
        self.active_capture = Some(ActiveCapture {
            path,
            spec,
            bridge: PngReadbackBridge::new(Arc::clone(&self.wakeup)),
            submitted_to_gpu: false,
            rearm_attempts: 0,
        });
        true
    }

    /// Return `true` while an armed capture has not yet been submitted to the
    /// GPU paint callback, allowing `app/layout.rs` to project capture-frame
    /// labels and swipe state without allocating on ordinary interactive frames.
    pub(super) fn has_unsubmitted_capture(&self) -> bool {
        self.active_capture
            .as_ref()
            .is_some_and(|c| !c.submitted_to_gpu)
    }

    /// Refresh viewport-dependent cartographic metrics, projected vector labels,
    /// and active split-screen swipe divider right before arming the paint
    /// callback so every overlay matches the exact captured framebuffer even if
    /// the window resized or panned while the Save dialog was open (while
    /// keeping frozen [`PendingPngExport`] options/KPI/legend/provenance
    /// untouched).
    pub(super) fn refresh_capture_metrics(
        &mut self,
        pixels_per_point: f32,
        m_per_pt: f64,
        heading_deg: f64,
        mut vector_labels: Vec<ExportVectorLabel>,
        swipe_divider: Option<ExportSwipeDivider>,
    ) {
        if let Some(capture) = self.active_capture.as_mut()
            && !capture.submitted_to_gpu
        {
            vector_labels.truncate(MAX_EXPORT_VECTOR_LABELS);
            capture.spec.pixels_per_point = pixels_per_point;
            capture.spec.m_per_pt = m_per_pt;
            capture.spec.heading_deg = heading_deg;
            capture.spec.vector_labels = vector_labels;
            capture.spec.swipe_divider = swipe_divider;
        }
    }

    /// Abort an armed capture that has not yet been submitted to the GPU (for
    /// example when the viewport collapses/minimizes before the paint callback
    /// runs), preventing an indefinite repaint spin loop.
    pub(super) fn abort_unsubmitted_capture(&mut self, reason: &str) -> Option<String> {
        let should_abort = self
            .active_capture
            .as_ref()
            .is_some_and(|c| !c.submitted_to_gpu);
        if !should_abort {
            return None;
        }
        self.active_capture = None;
        let msg = format!("Export failed: {reason}");
        self.last_notice = Some(msg.clone());
        Some(msg)
    }

    /// Hand the shared [`PngReadbackBridge`] to `GlobePaintCallback` exactly
    /// once so `prepare()` records `copy_texture_to_buffer` and starts
    /// `map_async`.
    pub(super) fn take_bridge_for_callback(&mut self) -> Option<Arc<Mutex<PngReadbackBridge>>> {
        let capture = self.active_capture.as_mut()?;
        if capture.submitted_to_gpu {
            return None;
        }
        capture.submitted_to_gpu = true;
        Some(Arc::clone(&capture.bridge))
    }

    /// Advance non-blocking `map_async` completion (`PollType::Poll`) and drain
    /// finished background PNG writes.
    pub(super) fn poll(&mut self, device: &wgpu::Device) -> Option<PngExportDone> {
        if self
            .active_capture
            .as_ref()
            .is_some_and(|c| c.submitted_to_gpu)
        {
            let _ = device.poll(wgpu::PollType::Poll);
        }
        self.advance_capture_state()
    }

    fn classify_capture_bridge(&self) -> CaptureBridgePoll {
        let Some(capture) = &self.active_capture else {
            return CaptureBridgePoll::Waiting;
        };
        if !capture.submitted_to_gpu {
            return CaptureBridgePoll::Waiting;
        }
        let guard = lock_unpoisoned(&capture.bridge);
        if guard.capture_error.is_some() || guard.mapped.is_some() {
            CaptureBridgePoll::Ready
        } else if Arc::strong_count(&capture.bridge) == 1 && guard.readback.is_none() {
            if capture.rearm_attempts < 2 {
                CaptureBridgePoll::Rearm
            } else {
                CaptureBridgePoll::Dropped
            }
        } else {
            CaptureBridgePoll::Waiting
        }
    }

    fn finish_ready_capture(&mut self, capture: ActiveCapture) -> Option<PngExportDone> {
        let mut guard = lock_unpoisoned(&capture.bridge);
        if let Some(err) = guard.capture_error.take() {
            self.last_notice = Some(format!("Export failed: {err}"));
            return Some(PngExportDone {
                path: capture.path,
                result: Err(err),
            });
        }
        match guard.mapped.take() {
            Some(Ok(())) => {
                if let Some(readback) = guard.readback.take() {
                    let width = readback.width();
                    let height = readback.height();
                    drop(guard);
                    match readback.read_tight_rgba8() {
                        Ok(rgba) => {
                            self.spawn_background_encode(
                                capture.path,
                                width,
                                height,
                                rgba,
                                capture.spec,
                            );
                        }
                        Err(err) => {
                            self.last_notice = Some(format!("GPU readback failed: {err}"));
                            return Some(PngExportDone {
                                path: capture.path,
                                result: Err(err),
                            });
                        }
                    }
                }
                None
            }
            Some(Err(err)) => {
                self.last_notice = Some(format!("GPU readback failed: {err}"));
                Some(PngExportDone {
                    path: capture.path,
                    result: Err(err),
                })
            }
            None => None,
        }
    }

    fn poll_encode_done(&mut self) -> Option<PngExportDone> {
        let done = self.encode_rx.try_recv().ok()?;
        if let Some(handle) = self.encode_thread.take() {
            let _ = handle.join();
        }
        match &done.result {
            Ok(()) => {
                self.last_notice = Some(format!("Saved PNG to {}", done.path.display()));
            }
            Err(err) => {
                self.last_notice = Some(format!("PNG export failed: {err}"));
            }
        }
        Some(done)
    }

    fn advance_capture_state(&mut self) -> Option<PngExportDone> {
        match self.classify_capture_bridge() {
            CaptureBridgePoll::Waiting => {}
            CaptureBridgePoll::Rearm => {
                if let Some(capture) = self.active_capture.as_mut() {
                    capture.submitted_to_gpu = false;
                    capture.rearm_attempts = capture.rearm_attempts.saturating_add(1);
                }
            }
            CaptureBridgePoll::Dropped => {
                let capture = self.active_capture.take()?;
                let err =
                    "Viewport paint callback was skipped; cannot capture screenshot.".to_owned();
                self.last_notice = Some(format!("Export failed: {err}"));
                return Some(PngExportDone {
                    path: capture.path,
                    result: Err(err),
                });
            }
            CaptureBridgePoll::Ready => {
                let capture = self.active_capture.take()?;
                if let Some(done) = self.finish_ready_capture(capture) {
                    return Some(done);
                }
            }
        }
        self.poll_encode_done()
    }

    /// Join any in-flight background PNG encode/write thread deterministically
    /// on application exit so a large PNG save is never truncated mid-write.
    pub(super) fn join_background_encode(&mut self) {
        self.active_capture = None;
        if let Some(handle) = self.encode_thread.take() {
            let _ = handle.join();
        }
    }

    fn spawn_background_encode(
        &mut self,
        path: PathBuf,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        spec: CartographicOverlaySpec,
    ) {
        if let Some(prev) = self.encode_thread.take() {
            let _ = prev.join();
        }
        self.last_notice = Some("Encoding PNG…".to_owned());
        let tx = self.encode_tx.clone();
        let wakeup = Arc::clone(&self.wakeup);
        let thread_path = path.clone();
        let spawned = thread::Builder::new()
            .name("veldmap-png-export".to_owned())
            .spawn(move || {
                let result = composite_cartographic_export(width, height, pixels, &spec).and_then(
                    |(out_w, out_h, out_rgba)| {
                        let encoded = veldmap_raster::encode_png_rgba8(out_w, out_h, &out_rgba)
                            .map_err(|e| format!("PNG encoding failed: {e}"))?;
                        // Drop framed RGBA buffer promptly before flushing PNG bytes to disk.
                        drop(out_rgba);
                        veldmap_storage::write_atomic_durable(&thread_path, &encoded).map_err(|e| {
                            format!("failed to write '{}': {e}", thread_path.display())
                        })
                    },
                );
                let _ = tx.send(PngExportDone {
                    path: thread_path,
                    result,
                });
                (wakeup)();
            });
        match spawned {
            Ok(handle) => {
                self.encode_thread = Some(handle);
            }
            Err(err) => {
                let _ = self.encode_tx.send(PngExportDone {
                    path,
                    result: Err(format!("failed to spawn PNG export worker: {err}")),
                });
                (self.wakeup)();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pure Printable Template Provenance, Legend & KPI Table Assembly
// ---------------------------------------------------------------------------

fn temporal_mode_label(mode: SceneTemporalMode) -> String {
    match mode {
        SceneTemporalMode::SinglePass => "Single Pass".to_owned(),
        SceneTemporalMode::CloudFreeComposite { window_days } => {
            format!("Cloud-Free ({window_days}d)")
        }
    }
}

fn find_layer_name(layers: &[LayerSummary], id: LayerId) -> Option<&str> {
    layers.iter().find(|l| l.id == id).map(|l| l.name.as_str())
}

/// Build the default cartographic export caption and structured acquisition
/// provenance line from the active layer stack, [`SceneClock`], basemap
/// selection, and swipe state:
///
/// - Skips `is_terrain_drape()` layers when selecting the primary imagery layer.
/// - Gates `CatalogMosaicSummary::winning_center_date` strictly on
///   `visible && !too_coarse`.
/// - Surfaces `SinglePass` vs `CloudFreeComposite { window_days }`, `Timeline`
///   dates/diffs, and `Swipe` A↔B provenance.
/// - Emits `gibs_date` strictly when `active_basemap == BasemapSelection::NasaGibsViirs`.
pub(super) fn build_default_export_caption_and_provenance(
    layers: &[LayerSummary],
    clock: &SceneClock,
    active_basemap: BasemapSelection,
    gibs_date: &str,
    swipe: Option<AppSwipeTarget>,
) -> (String, Option<String>) {
    let primary = match swipe {
        Some(AppSwipeTarget::IntraLayerEpochs { layer_id, .. }) => layers
            .iter()
            .find(|l| l.id == layer_id && l.visible && !l.is_terrain_drape()),
        _ => None,
    }
    .or_else(|| {
        layers
            .iter()
            .rev()
            .find(|l| l.visible && !l.is_terrain_drape())
    });

    let Some(layer) = primary else {
        let trimmed_gibs = gibs_date.trim();
        if active_basemap == BasemapSelection::NasaGibsViirs && !trimmed_gibs.is_empty() {
            return (
                format!("VeldMap \u{00B7} NASA GIBS VIIRS \u{00B7} {trimmed_gibs}"),
                Some(format!(
                    "NASA GIBS VIIRS True Color \u{00B7} {trimmed_gibs} UTC"
                )),
            );
        }
        return (
            "VeldMap".to_owned(),
            Some(format!("Basemap: {}", active_basemap.label())),
        );
    };

    let mut caption = layer.name.clone();
    let mut provenance: Option<String>;

    match &layer.kind {
        LayerSummaryKind::CatalogMosaic(cm) => {
            let mode_lbl = temporal_mode_label(cm.temporal_mode);
            let intra_swipe = match swipe {
                Some(AppSwipeTarget::IntraLayerEpochs { layer_id, swapped })
                    if layer_id == layer.id =>
                {
                    Some(swapped)
                }
                _ => None,
            };
            let detail = if cm.has_clock_comparison
                && (cm.compare != CatalogMosaicCompareMode::Single || intra_swipe.is_some())
            {
                let a = cm.epoch_a_date.as_deref().unwrap_or("A");
                let b = cm.epoch_b_date.as_str();
                if let Some(swapped) = intra_swipe {
                    let pair = if swapped {
                        format!("{b} \u{2194} {a}")
                    } else {
                        format!("{a} \u{2194} {b}")
                    };
                    format!("{mode_lbl} \u{00B7} Swipe {pair}")
                } else if cm.compare == CatalogMosaicCompareMode::ScalarDiff {
                    let pair = match cm.band_math.diff_sign {
                        DiffSign::PostMinusPre => format!("{b} \u{2212} {a}"),
                        DiffSign::PreMinusPost => format!("{a} \u{2212} {b}"),
                    };
                    format!("{mode_lbl} \u{00B7} \u{0394} ({pair})")
                } else {
                    format!("{mode_lbl} \u{00B7} {a} \u{2194} {b}")
                }
            } else if layer.visible
                && !cm.too_coarse
                && let Some(winning) = cm.winning_center_date
            {
                format!("{mode_lbl} \u{00B7} {winning} UTC")
            } else {
                format!("{mode_lbl} \u{00B7} target {} UTC", clock.active_date_iso())
            };
            caption = format!("{} \u{00B7} {detail}", layer.name);
            provenance = Some(format!("{} \u{00B7} {detail}", cm.lens.label()));
        }
        LayerSummaryKind::Timeline(tl) => {
            let active_date = tl
                .epochs
                .get(tl.active_idx)
                .map(|e| e.date_label.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Current");
            let intra_swipe = match swipe {
                Some(AppSwipeTarget::IntraLayerEpochs { layer_id, swapped })
                    if layer_id == layer.id =>
                {
                    Some(swapped)
                }
                _ => None,
            };
            let detail = match tl.compare {
                TimelineCompareMode::ScalarDiff { ref_idx } => {
                    let a = tl
                        .epochs
                        .get(ref_idx)
                        .map(|e| e.date_label.as_str())
                        .unwrap_or("A");
                    let sign = tl
                        .band_math
                        .as_ref()
                        .map_or(DiffSign::PostMinusPre, |bm| bm.diff_sign);
                    let pair = match sign {
                        DiffSign::PostMinusPre => format!("{active_date} \u{2212} {a}"),
                        DiffSign::PreMinusPost => format!("{a} \u{2212} {active_date}"),
                    };
                    format!("\u{0394} ({pair})")
                }
                TimelineCompareMode::EpochSwipe { ref_idx } => {
                    let a = tl
                        .epochs
                        .get(ref_idx)
                        .map(|e| e.date_label.as_str())
                        .unwrap_or("A");
                    let pair = if intra_swipe == Some(true) {
                        format!("{active_date} \u{2194} {a}")
                    } else {
                        format!("{a} \u{2194} {active_date}")
                    };
                    format!("Swipe {pair}")
                }
                TimelineCompareMode::CrossFade { ref_idx, .. } => {
                    let a = tl
                        .epochs
                        .get(ref_idx)
                        .map(|e| e.date_label.as_str())
                        .unwrap_or("A");
                    format!("Cross-Fade {a} \u{2194} {active_date}")
                }
                TimelineCompareMode::Single => active_date.to_owned(),
            };
            caption = format!("{} \u{00B7} {detail}", layer.name);
            provenance = Some(format!("Timeline \u{00B7} {detail}"));
        }
        LayerSummaryKind::SingleRaster(single) => {
            if let Some(lens) = single.local_lens.active_recipe_label.as_deref() {
                caption = format!("{} \u{00B7} {lens}", layer.name);
                let kind = if layer.is_remote {
                    "Remote COG Multispectral Lens"
                } else {
                    "Local Multispectral Lens"
                };
                provenance = Some(format!("{kind}: {lens}"));
            } else {
                let kind = if layer.is_remote {
                    "Remote COG"
                } else {
                    "Local Raster"
                };
                provenance = Some(format!("{kind} \u{00B7} {}", layer.sample_info));
            }
        }
        LayerSummaryKind::BandMath(bm) => {
            caption = format!("{} \u{00B7} {}", layer.name, bm.recipe_label);
            provenance = Some(format!("Band Math \u{00B7} {}", bm.formula_display));
        }
        LayerSummaryKind::DemMosaic(_) => {
            provenance = Some(layer.sample_info.clone());
        }
    }

    if let Some(AppSwipeTarget::BetweenLayers {
        left_layer,
        right_layer,
    }) = swipe
    {
        let left_name = left_layer
            .and_then(|id| find_layer_name(layers, id))
            .unwrap_or("Basemap");
        let right_name = right_layer
            .and_then(|id| find_layer_name(layers, id))
            .unwrap_or("Basemap");
        let swipe_note = format!("Swipe: {left_name} \u{2194} {right_name}");
        provenance = Some(match provenance {
            Some(prev) => format!("{prev} \u{00B7} {swipe_note}"),
            None => swipe_note,
        });
    }

    (caption, provenance)
}

/// Inputs for projecting the active workspace table (Agronomy Leaderboard,
/// Forestry Stand Table, or Cadastral Parcel Table) into a plain
/// [`ExportKpiTable`] DTO.
pub(super) struct ExportKpiInputs<'a> {
    pub(super) domain_pack_id: &'a str,
    pub(super) analytics_result: Option<&'a AnalyticsResult>,
    pub(super) ref_epoch_pos: Option<usize>,
    pub(super) alert_config: AgronomyAlertConfig,
    pub(super) leaderboard_sort: (LeaderboardSortColumn, bool),
    pub(super) forestry_sort: (ForestrySortColumn, bool),
    pub(super) parcel_table: Option<&'a ParcelTableSnapshot>,
}

/// Project the active domain's KPI table into a bounded [`ExportKpiTable`]
/// (max [`MAX_EXPORT_KPI_ROWS`] rows with exact `total_rows` for `"+N more"`).
pub(super) fn build_export_kpi_table(inputs: ExportKpiInputs<'_>) -> Option<ExportKpiTable> {
    let want_cadastral = inputs.domain_pack_id == "cadastral"
        || (inputs.analytics_result.is_none() && inputs.parcel_table.is_some());

    if !want_cadastral
        && let Some(AnalyticsResult::Zonal(zonal)) = inputs.analytics_result
        && !zonal.polygons.is_empty()
    {
        if inputs.domain_pack_id == "forestry" {
            let mut rows = build_forestry_stand_table(zonal);
            sort_forestry_stand_table(&mut rows, inputs.forestry_sort.0, inputs.forestry_sort.1);
            let total_rows = rows.len();
            let projected = rows
                .into_iter()
                .take(MAX_EXPORT_KPI_ROWS)
                .map(|r| {
                    vec![
                        r.stand_name,
                        format!("{:.1}", r.area_ha),
                        r.primary_mean
                            .map_or_else(|| "\u{2014}".to_owned(), |v| format!("{v:+.2}")),
                        r.slope_mean_deg
                            .map_or_else(|| "\u{2014}".to_owned(), |v| format!("{v:.1}\u{00B0}")),
                        r.severity
                            .map_or_else(|| r.qa_masked.format_cell(), |s| s.label().to_owned()),
                    ]
                })
                .collect();
            return Some(ExportKpiTable {
                title: "Forestry Stand Table".to_owned(),
                subtitle: Some(format!(
                    "{} \u{00B7} {}",
                    zonal.layer_name, zonal.formula_or_band
                )),
                columns: vec![
                    ExportKpiColumn {
                        label: "Stand".to_owned(),
                        align_right: false,
                        monospace: false,
                    },
                    ExportKpiColumn {
                        label: "Area ha".to_owned(),
                        align_right: true,
                        monospace: true,
                    },
                    ExportKpiColumn {
                        label: zonal.formula_or_band.clone(),
                        align_right: true,
                        monospace: true,
                    },
                    ExportKpiColumn {
                        label: "Slope".to_owned(),
                        align_right: true,
                        monospace: true,
                    },
                    ExportKpiColumn {
                        label: "Status".to_owned(),
                        align_right: true,
                        monospace: false,
                    },
                ],
                rows: projected,
                total_rows,
            });
        }

        let mut rows = build_field_leaderboard(zonal, inputs.ref_epoch_pos, inputs.alert_config);
        sort_field_leaderboard(
            &mut rows,
            inputs.leaderboard_sort.0,
            inputs.leaderboard_sort.1,
        );
        let total_rows = rows.len();
        let projected = rows
            .into_iter()
            .take(MAX_EXPORT_KPI_ROWS)
            .map(|r| {
                let alert_cell = match &r.alert {
                    FieldAlertStatus::Normal => "OK".to_owned(),
                    FieldAlertStatus::Alert(msg) => msg.clone(),
                };
                vec![
                    r.field_name,
                    format!("{:.1}", r.area_ha),
                    r.mean
                        .map_or_else(|| "\u{2014}".to_owned(), |v| format!("{v:.2}")),
                    r.delta_vs_ref
                        .map_or_else(|| "\u{2014}".to_owned(), |v| format!("{v:+.2}")),
                    r.qa_masked.format_cell(),
                    alert_cell,
                ]
            })
            .collect();
        return Some(ExportKpiTable {
            title: "Agronomy Field Leaderboard".to_owned(),
            subtitle: Some(format!(
                "{} \u{00B7} {}",
                zonal.layer_name, zonal.formula_or_band
            )),
            columns: vec![
                ExportKpiColumn {
                    label: "Field".to_owned(),
                    align_right: false,
                    monospace: false,
                },
                ExportKpiColumn {
                    label: "Area ha".to_owned(),
                    align_right: true,
                    monospace: true,
                },
                ExportKpiColumn {
                    label: "Mean".to_owned(),
                    align_right: true,
                    monospace: true,
                },
                ExportKpiColumn {
                    label: "\u{0394} Ref".to_owned(),
                    align_right: true,
                    monospace: true,
                },
                ExportKpiColumn {
                    label: "QA%".to_owned(),
                    align_right: true,
                    monospace: true,
                },
                ExportKpiColumn {
                    label: "Alert".to_owned(),
                    align_right: true,
                    monospace: false,
                },
            ],
            rows: projected,
            total_rows,
        });
    }

    if let Some(parcels) = inputs.parcel_table
        && !parcels.rows.is_empty()
    {
        let has_planar = parcels.rows.iter().any(|r| r.planar_area_m2.is_some());
        let mut columns = vec![
            ExportKpiColumn {
                label: "Parcel".to_owned(),
                align_right: false,
                monospace: false,
            },
            ExportKpiColumn {
                label: "Geod. Area".to_owned(),
                align_right: true,
                monospace: true,
            },
        ];
        if has_planar {
            columns.push(ExportKpiColumn {
                label: "Planar".to_owned(),
                align_right: true,
                monospace: true,
            });
        }
        let rows = parcels
            .rows
            .iter()
            .take(MAX_EXPORT_KPI_ROWS)
            .map(|r| {
                let mut cells = vec![
                    r.display_title().to_owned(),
                    r.geodesic_area_m2
                        .map_or_else(|| "\u{2014}".to_owned(), format::format_area_m2),
                ];
                if has_planar {
                    cells.push(
                        r.planar_area_m2
                            .map_or_else(|| "\u{2014}".to_owned(), format::format_area_m2),
                    );
                }
                cells
            })
            .collect();
        return Some(ExportKpiTable {
            title: "Cadastral Parcel Table".to_owned(),
            subtitle: Some(parcels.layer_name.clone()),
            columns,
            rows,
            total_rows: parcels.total_feature_count,
        });
    }

    None
}

/// Build an optional combined [`ExportLegend`] pairing the topmost raster
/// colorbar with visible vector category/choropleth swatches.
pub(super) fn build_export_legend(
    colorbar: Option<ColorbarInfo>,
    vectors: &[VectorLayerSummary],
) -> Option<ExportLegend> {
    let mut swatches = Vec::new();
    let mut vector_title = None;
    let mut extra_swatches = 0usize;

    if let Some(primary_vec) = vectors.iter().rev().find(|v| v.visible) {
        match &primary_vec.style.fill_mode {
            VectorFillMode::Categorized { column, rules, .. } if !rules.is_empty() => {
                vector_title = Some(format!("{} ({column})", primary_vec.name));
                for rule in rules.iter().take(MAX_EXPORT_LEGEND_SWATCHES) {
                    swatches.push(ExportLegendSwatch {
                        label: rule.value.clone(),
                        rgb: rule.rgb,
                        outline_only: primary_vec.outline_only,
                    });
                }
                extra_swatches = rules.len().saturating_sub(MAX_EXPORT_LEGEND_SWATCHES);
            }
            VectorFillMode::Graduated { column, .. } => {
                vector_title = Some(format!("{} ({column})", primary_vec.name));
                swatches.push(ExportLegendSwatch {
                    label: format!("Graduated: {column}"),
                    rgb: primary_vec.style.fill_rgb.unwrap_or(primary_vec.color_rgb),
                    outline_only: primary_vec.outline_only,
                });
            }
            _ => {
                let visible_vecs: Vec<&VectorLayerSummary> =
                    vectors.iter().rev().filter(|v| v.visible).collect();
                for v in visible_vecs.iter().take(MAX_EXPORT_LEGEND_SWATCHES) {
                    swatches.push(ExportLegendSwatch {
                        label: v.name.clone(),
                        rgb: v.style.fill_rgb.unwrap_or(v.color_rgb),
                        outline_only: v.outline_only,
                    });
                }
                extra_swatches = visible_vecs
                    .len()
                    .saturating_sub(MAX_EXPORT_LEGEND_SWATCHES);
            }
        }
    }

    let legend = ExportLegend {
        colorbar,
        vector_title,
        swatches,
        extra_swatches,
    };
    (!legend.is_empty()).then_some(legend)
}

/// Build dual-CRS provenance metadata combining primary visible non-drape
/// raster `LayerSummary::crs_label` and topmost visible
/// `VectorLayerSummary::source_crs_label`, plus `datum_warning` and
/// `is_web_mercator` flags.
pub(super) fn build_export_crs_provenance(
    layers: &[LayerSummary],
    vectors: &[VectorLayerSummary],
) -> ExportCrsProvenance {
    let primary_raster = layers
        .iter()
        .rev()
        .find(|l| l.visible && !l.is_terrain_drape())
        .or_else(|| layers.iter().rev().find(|l| l.visible));
    let primary_vector = vectors.iter().rev().find(|v| v.visible);

    let map_crs_label = primary_raster
        .map(|l| l.crs_label.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("WGS84 (EPSG:4326)")
        .to_owned();
    let vector_crs_label = primary_vector.and_then(|v| v.source_crs_label.clone());
    let datum_warning = primary_raster
        .and_then(|l| l.datum_warning.clone())
        .or_else(|| primary_vector.and_then(|v| v.datum_warning.clone()));
    let is_web_mercator = primary_vector.is_some_and(|v| v.is_web_mercator);

    ExportCrsProvenance {
        map_crs_label,
        vector_crs_label,
        datum_warning,
        is_web_mercator,
    }
}

/// Convert screen-space [`ProjectedVectorLabel`]s into viewport-normalized
/// [`ExportVectorLabel`] DTOs bounded to [`MAX_EXPORT_VECTOR_LABELS`].
///
/// `viewport_rect` is `[left, top, width, height]` in logical points matching
/// the rectangle passed to `VectorManager::project_labels`.
pub(super) fn build_export_vector_labels(
    labels: &[ProjectedVectorLabel],
    viewport_rect: [f32; 4],
) -> Vec<ExportVectorLabel> {
    let [rect_left, rect_top, rect_w, rect_h] = viewport_rect;
    if labels.is_empty()
        || !rect_w.is_finite()
        || !rect_h.is_finite()
        || rect_w <= 0.0
        || rect_h <= 0.0
    {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(labels.len().min(MAX_EXPORT_VECTOR_LABELS));
    for label in labels {
        if out.len() >= MAX_EXPORT_VECTOR_LABELS {
            break;
        }
        let text = label.text.trim();
        if text.is_empty() || !label.screen_pos[0].is_finite() || !label.screen_pos[1].is_finite() {
            continue;
        }
        let norm_x = (label.screen_pos[0] - rect_left) / rect_w;
        let norm_y = (label.screen_pos[1] - rect_top) / rect_h;
        if !norm_x.is_finite() || !norm_y.is_finite() {
            continue;
        }
        out.push(ExportVectorLabel {
            text: text.to_owned(),
            norm_pos: [norm_x, norm_y],
            font_size_pt: if label.font_size_pt.is_finite() {
                label.font_size_pt.clamp(9.0, 20.0)
            } else {
                11.0
            },
            accent_rgb: label.accent_rgb,
        });
    }
    out
}

/// Build an [`ExportSwipeDivider`] DTO with normalized `split_t` clamped into
/// `[0.0, 1.0]` for off-thread cartographic compositing.
pub(super) fn build_export_swipe_divider(
    split_t: f32,
    left_label: String,
    right_label: String,
) -> ExportSwipeDivider {
    ExportSwipeDivider {
        split_t: clamp_unit_ratio(split_t),
        left_label: left_label.trim().to_owned(),
        right_label: right_label.trim().to_owned(),
    }
}

/// Freeze all non-viewport export options into a [`PendingPngExport`] snapshot
/// right before opening the asynchronous native Save dialog.
pub(super) fn freeze_pending_png_export(
    options: &CartographicExportOptions,
    legend: Option<ExportLegend>,
    kpi_table: Option<ExportKpiTable>,
    provenance: Option<String>,
    crs: ExportCrsProvenance,
) -> PendingPngExport {
    PendingPngExport {
        options: options.clone(),
        legend,
        kpi_table,
        provenance,
        crs,
    }
}

#[cfg(test)]
#[path = "png_export_tests.rs"]
mod tests;
