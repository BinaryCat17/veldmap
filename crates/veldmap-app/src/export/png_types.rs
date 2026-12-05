//! Presentation-only DTOs for quick viewport and printable framed-template
//! cartographic PNG export (shared between `ui/export_png.rs`,
//! `app/png_export.rs`, and `export/png.rs`).
//!
//! Strictly decoupled from `analytics`, `vectors`, `veldmap-raster`,
//! `veldmap-storage`, `veldmap-net`, `egui`, and OS I/O (enforced by CI's
//! `export_types_forbidden` rule).

use crate::colormap::ColorbarInfo;

/// Maximum KPI table data rows projected into a printable map export before
/// collapsing remaining entries into a `"+N more"` footer.
pub(crate) const MAX_EXPORT_KPI_ROWS: usize = 16;

/// Maximum discrete vector legend swatches projected into a printable map
/// export before collapsing remaining entries into a `"+N more"` note.
pub(crate) const MAX_EXPORT_LEGEND_SWATCHES: usize = 8;

/// Maximum projected vector labels composited onto an exported PNG map
/// (matching `vectors::labels::MAX_VISIBLE_LABELS`).
pub(crate) const MAX_EXPORT_VECTOR_LABELS: usize = 160;

/// Export layout mode selected in the Export Cartographic PNG dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExportMapLayout {
    /// Quick in-place viewport PNG export with translucent corner HUD cards
    /// composited directly over the captured globe framebuffer.
    #[default]
    ViewportOverlay,
    /// Printable framed map template blitting the captured viewport 1:1 into
    /// a dedicated map frame with non-overlapping title/provenance header,
    /// optional legend & KPI side panel, and scale-bar / CRS footer.
    PrintableTemplate,
}

/// Output resolution / DPI multiplier selected in the Export Cartographic PNG
/// dialog (`1× Screen` native framebuffer or `2× Print` high-DPI sheet).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExportScaleFactor {
    #[default]
    Screen1x,
    Print2x,
}

impl ExportScaleFactor {
    pub(crate) const fn multiplier(self) -> u32 {
        match self {
            Self::Screen1x => 1,
            Self::Print2x => 2,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Screen1x => "1× Screen",
            Self::Print2x => "2× Print",
        }
    }
}

/// User-configurable toggles for the Export Cartographic PNG dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CartographicExportOptions {
    pub(crate) layout: ExportMapLayout,
    pub(crate) scale_factor: ExportScaleFactor,
    pub(crate) include_scale_bar: bool,
    pub(crate) include_north_arrow: bool,
    pub(crate) include_colorbar: bool,
    pub(crate) include_kpi_table: bool,
    pub(crate) include_crs_badge: bool,
    pub(crate) include_caption: bool,
    pub(crate) caption_text: String,
}

impl Default for CartographicExportOptions {
    fn default() -> Self {
        Self {
            layout: ExportMapLayout::ViewportOverlay,
            scale_factor: ExportScaleFactor::Screen1x,
            include_scale_bar: true,
            include_north_arrow: true,
            include_colorbar: true,
            include_kpi_table: true,
            include_crs_badge: true,
            include_caption: true,
            caption_text: String::new(),
        }
    }
}

/// Column definition inside [`ExportKpiTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExportKpiColumn {
    pub(crate) label: String,
    /// Right-align cell text (used for numeric KPI columns).
    pub(crate) align_right: bool,
    /// Render data cells with bundled `dejavu::sans_mono::regular()` for
    /// tabular numeral alignment.
    pub(crate) monospace: bool,
}

/// Plain presentation DTO projecting an Agronomy Field Leaderboard, Forestry
/// Stand Table, or Cadastral Parcel Table into a printable map export without
/// coupling `export/` to `crate::analytics` or `crate::vectors`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExportKpiTable {
    pub(crate) title: String,
    pub(crate) subtitle: Option<String>,
    pub(crate) columns: Vec<ExportKpiColumn>,
    /// Bounded top data rows (`rows.len() <= total_rows`).
    pub(crate) rows: Vec<Vec<String>>,
    /// Full unfiltered row count prior to bounding (used for `"+N more"`).
    pub(crate) total_rows: usize,
}

impl ExportKpiTable {
    /// Number of omitted rows beyond the rendered `rendered_rows` count.
    pub(crate) const fn remaining_rows(&self, rendered_rows: usize) -> usize {
        self.total_rows.saturating_sub(rendered_rows)
    }
}

/// One discrete color swatch in [`ExportLegend`] (vector category rule,
/// choropleth class, or uniform parcel outline/fill swatch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExportLegendSwatch {
    pub(crate) label: String,
    pub(crate) rgb: [u8; 3],
    pub(crate) outline_only: bool,
}

/// Optional combined raster colorbar + vector category/choropleth legend
/// projected for cartographic PNG export.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExportLegend {
    pub(crate) colorbar: Option<ColorbarInfo>,
    pub(crate) vector_title: Option<String>,
    pub(crate) swatches: Vec<ExportLegendSwatch>,
    /// Number of additional vector categories omitted after capping.
    pub(crate) extra_swatches: usize,
}

impl ExportLegend {
    /// Return `true` when this legend carries either a raster colorbar or at
    /// least one vector swatch.
    pub(crate) fn is_empty(&self) -> bool {
        self.colorbar.is_none() && self.swatches.is_empty()
    }
}

/// Dual-CRS and datum/projection provenance badge rendered in printable map
/// templates (combining primary raster `LayerSummary::crs_label` and active
/// vector `VectorLayerSummary::source_crs_label`, plus datum/Web Mercator
/// warning flags).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExportCrsProvenance {
    pub(crate) map_crs_label: String,
    pub(crate) vector_crs_label: Option<String>,
    pub(crate) datum_warning: Option<String>,
    pub(crate) is_web_mercator: bool,
}

impl ExportCrsProvenance {
    /// Format a compact single-line CRS summary for the printable template
    /// footer badge.
    pub(crate) fn primary_line(&self) -> String {
        let map = self.map_crs_label.trim();
        let map_label = if map.is_empty() {
            "WGS84 (EPSG:4326)"
        } else {
            map
        };
        match self
            .vector_crs_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(map_label))
        {
            Some(vec_crs) => format!("CRS: {map_label} · Vectors: {vec_crs}"),
            None => format!("CRS: {map_label}"),
        }
    }

    /// Optional concise warning line when a datum-grid residual or EPSG:3857
    /// planar-area distortion flag is active.
    pub(crate) fn warning_line(&self) -> Option<String> {
        if self.is_web_mercator {
            Some("Note: EPSG:3857 planar areas distort with latitude (use geodesic)".to_owned())
        } else {
            self.datum_warning
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|w| format!("Datum note: {w}"))
        }
    }
}

/// Frozen non-viewport PNG export payload captured when the user clicks
/// `"Save PNG…"` so workspace/Site/date/Lens changes while the native Save
/// dialog is open never substitute different template options, KPI tables,
/// legend swatches, or provenance metadata.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingPngExport {
    pub(crate) options: CartographicExportOptions,
    pub(crate) legend: Option<ExportLegend>,
    pub(crate) kpi_table: Option<ExportKpiTable>,
    pub(crate) provenance: Option<String>,
    pub(crate) crs: ExportCrsProvenance,
}

/// Plain presentation DTO for one projected, de-collided vector feature label
/// composited onto the captured map viewport off the UI thread.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExportVectorLabel {
    pub(crate) text: String,
    /// Normalized viewport center position `[x / width, y / height]` in
    /// `[0.0..=1.0]`, mapped to captured physical pixels to avoid
    /// fractional-HiDPI drift.
    pub(crate) norm_pos: [f32; 2],
    /// Label font size in logical points.
    pub(crate) font_size_pt: f32,
    /// Layer accent RGB color used for the pill border.
    pub(crate) accent_rgb: [u8; 3],
}

/// Plain presentation DTO for an active split-screen Swipe curtain divider
/// and Left/Right side badges composited onto the captured map viewport off
/// the UI thread (omitting the interactive drag handle).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExportSwipeDivider {
    /// Normalized horizontal curtain position in `[0.0, 1.0]`.
    pub(crate) split_t: f32,
    pub(crate) left_label: String,
    pub(crate) right_label: String,
}

/// Immutable cartographic overlay & template specification captured at PNG
/// export trigger time and rendered on CPU off the UI thread.
#[derive(Clone, Debug)]
pub(crate) struct CartographicOverlaySpec {
    pub(crate) layout: ExportMapLayout,
    pub(crate) scale_factor: ExportScaleFactor,
    pub(crate) pixels_per_point: f32,
    pub(crate) m_per_pt: f64,
    pub(crate) heading_deg: f64,
    pub(crate) include_scale_bar: bool,
    pub(crate) include_north_arrow: bool,
    pub(crate) include_colorbar: bool,
    pub(crate) include_kpi_table: bool,
    pub(crate) include_crs_badge: bool,
    pub(crate) colorbar: Option<ColorbarInfo>,
    pub(crate) legend: Option<ExportLegend>,
    pub(crate) kpi_table: Option<ExportKpiTable>,
    pub(crate) caption: Option<String>,
    pub(crate) provenance: Option<String>,
    pub(crate) crs: ExportCrsProvenance,
    pub(crate) vector_labels: Vec<ExportVectorLabel>,
    pub(crate) swipe_divider: Option<ExportSwipeDivider>,
    /// Optional validated user fallback font bytes (`.ttf`/`.otf`/`.ttc`) for
    /// CJK / Indic glyphs missing from bundled DejaVu Sans / Mono.
    pub(crate) fallback_font: Option<std::sync::Arc<[u8]>>,
}

impl CartographicOverlaySpec {
    /// Assemble a capture-time overlay specification from a frozen
    /// [`PendingPngExport`] and live viewport geometry metrics.
    pub(crate) fn from_pending(
        pending: &PendingPngExport,
        pixels_per_point: f32,
        m_per_pt: f64,
        heading_deg: f64,
    ) -> Self {
        let opts = &pending.options;
        let caption = opts
            .include_caption
            .then(|| opts.caption_text.trim().to_owned())
            .filter(|s| !s.is_empty());
        let provenance = opts
            .include_caption
            .then(|| {
                pending
                    .provenance
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .flatten();
        let colorbar = pending.legend.as_ref().and_then(|l| l.colorbar.clone());
        let legend = pending.legend.clone().filter(|l| !l.is_empty());
        Self {
            layout: opts.layout,
            scale_factor: opts.scale_factor,
            pixels_per_point,
            m_per_pt,
            heading_deg,
            include_scale_bar: opts.include_scale_bar,
            include_north_arrow: opts.include_north_arrow,
            include_colorbar: opts.include_colorbar,
            include_kpi_table: opts.include_kpi_table,
            include_crs_badge: opts.include_crs_badge,
            colorbar,
            legend,
            kpi_table: pending.kpi_table.clone(),
            caption,
            provenance,
            crs: pending.crs.clone(),
            vector_labels: Vec::new(),
            swipe_divider: None,
            fallback_font: None,
        }
    }

    /// Assemble a capture-time quick-overlay specification from dialog toggles
    /// and live viewport metrics (convenience helper for tests & viewport-only
    /// callers).
    #[cfg(test)]
    pub(crate) fn from_options(
        opts: &CartographicExportOptions,
        pixels_per_point: f32,
        m_per_pt: f64,
        heading_deg: f64,
        colorbar: Option<ColorbarInfo>,
    ) -> Self {
        let pending = PendingPngExport {
            options: opts.clone(),
            legend: colorbar.map(|cb| ExportLegend {
                colorbar: Some(cb),
                vector_title: None,
                swatches: Vec::new(),
                extra_swatches: 0,
            }),
            kpi_table: None,
            provenance: None,
            crs: ExportCrsProvenance::default(),
        };
        Self::from_pending(&pending, pixels_per_point, m_per_pt, heading_deg)
    }
}

/// Integer pixel rectangle (`x, y, w, h`) placed inside a printable template
/// canvas (used for deterministic layout planning and non-overlap assertions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PixelCardRect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: i32,
    pub(crate) h: i32,
}

impl PixelCardRect {
    /// Return `true` when `self` and `other` have strictly overlapping interior
    /// area (`w > 0 && h > 0`). Adjacent edge-touching rectangles return `false`.
    #[cfg(test)]
    pub(crate) const fn intersects(self, other: Self) -> bool {
        if self.w <= 0 || self.h <= 0 || other.w <= 0 || other.h <= 0 {
            return false;
        }
        let ax1 = self.x.saturating_add(self.w);
        let ay1 = self.y.saturating_add(self.h);
        let bx1 = other.x.saturating_add(other.w);
        let by1 = other.y.saturating_add(other.h);
        self.x < bx1 && other.x < ax1 && self.y < by1 && other.y < ay1
    }

    /// Return `true` when this rectangle lies strictly inside `0..canvas_w` ×
    /// `0..canvas_h` with positive area.
    #[cfg(test)]
    pub(crate) const fn fits_in(self, canvas_w: u32, canvas_h: u32) -> bool {
        self.w > 0
            && self.h > 0
            && self.x >= 0
            && self.y >= 0
            && (self.x as i64) + (self.w as i64) <= canvas_w as i64
            && (self.y as i64) + (self.h as i64) <= canvas_h as i64
    }
}
