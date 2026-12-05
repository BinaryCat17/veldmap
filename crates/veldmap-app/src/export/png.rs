//! Pure-Rust CPU cartographic PNG compositor supporting both:
//! - **Quick Viewport Overlay** (`ExportMapLayout::ViewportOverlay`): in-place
//!   projected vector labels, active split-screen swipe divider/badges, and
//!   translucent corner HUD badges (scale bar, rotated North arrow, colorbar,
//!   and caption pill), and
//! - **Printable Map Template** (`ExportMapLayout::PrintableTemplate`): framed
//!   canvas compositor that composites projected vector labels and the active
//!   split-screen swipe divider onto the exact `width × height` captured
//!   viewport buffer before blitting 1:1 into the map frame (preserving exact
//!   `m_per_pt` scale-bar geometry and hard-clipping map annotations to the
//!   map region), surrounded by a non-overlapping title/provenance header,
//!   optional legend (colorbar + vector swatches) & bounded KPI table
//!   (`+N more` footer using `dejavu::sans_mono::regular()`), scale bar, North
//!   arrow, and dual-CRS provenance footer, strictly enforcing
//!   [`veldmap_raster::MAX_PNG_ENCODE_SIDE`] (`16_384`) and
//!   [`veldmap_raster::MAX_PNG_ENCODE_BYTES`] (`256 MiB` / `64 MiPx`).

use veldmap_raster::{MAX_PNG_ENCODE_BYTES, MAX_PNG_ENCODE_SIDE};

use crate::colormap::{ColorbarInfo, sample_colormap_srgb};
use crate::format::{self, compute_scale_bar};
use crate::render::snap_split_x;

use super::font::DejaVuRasterizer;
use super::png_types::{
    CartographicExportOptions, CartographicOverlaySpec, ExportCrsProvenance, ExportKpiColumn,
    ExportKpiTable, ExportLegend, ExportLegendSwatch, ExportMapLayout, ExportScaleFactor,
    ExportSwipeDivider, ExportVectorLabel, MAX_EXPORT_VECTOR_LABELS, PixelCardRect,
};

const MIN_EXPORT_PPP: f32 = 0.75;
const MAX_EXPORT_PPP: f32 = 8.0;

/// Clamp `raw_ppp` into `[MIN_EXPORT_PPP, MAX_EXPORT_PPP]` while scaling
/// `m_per_pt` proportionally whenever clamping occurs so metric scale-bar pixel
/// lengths stay exact to ground metres across all HiDPI & `Print2x` factors.
fn resolve_effective_ppp_and_m_per_pt(raw_ppp: f32, m_per_pt: f64) -> (f32, f64) {
    if !raw_ppp.is_finite() || raw_ppp <= 0.0 {
        return (1.0, m_per_pt);
    }
    let clamped = raw_ppp.clamp(MIN_EXPORT_PPP, MAX_EXPORT_PPP);
    let adjusted_m_per_pt = if m_per_pt.is_finite() && m_per_pt > 0.0 {
        m_per_pt * (f64::from(clamped) / f64::from(raw_ppp))
    } else {
        m_per_pt
    };
    (clamped, adjusted_m_per_pt)
}

/// Validated final PNG canvas dimensions returned by
/// [`preflight_png_export_bounds`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PngExportBoundsPreview {
    pub(crate) out_width: u32,
    pub(crate) out_height: u32,
}

/// Pure pre-flight bounds check for Cartographic PNG export enforcing
/// `MAX_PNG_ENCODE_SIDE` (`16,384 px`) and `MAX_PNG_ENCODE_BYTES` (`256 MiB` /
/// `64 MiPx`) before launching the native Save dialog or GPU readback.
///
/// For [`ExportMapLayout::PrintableTemplate`], evaluates
/// [`plan_template_layout`] with the scaled viewport dimensions and scaled
/// `pixels_per_point` so margins, header, footer, and Legend / KPI sidebars
/// are accounted for in the final canvas limit check.
pub(crate) fn preflight_png_export_bounds(
    viewport_px: (u32, u32),
    pixels_per_point: f32,
    options: &CartographicExportOptions,
    has_legend: bool,
    has_kpi_table: bool,
    has_provenance: bool,
) -> Result<PngExportBoundsPreview, String> {
    let (w, h) = viewport_px;
    let scale = options.scale_factor.multiplier();
    let scaled_w = w
        .checked_mul(scale)
        .ok_or_else(|| format!("PNG export width overflow ({w} × {scale})"))?;
    let scaled_h = h
        .checked_mul(scale)
        .ok_or_else(|| format!("PNG export height overflow ({h} × {scale})"))?;
    let _ = validate_png_canvas_bounds(scaled_w, scaled_h)?;

    if options.layout == ExportMapLayout::ViewportOverlay {
        return Ok(PngExportBoundsPreview {
            out_width: scaled_w,
            out_height: scaled_h,
        });
    }

    let base_ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    let (eff_ppp, eff_m_per_pt) = resolve_effective_ppp_and_m_per_pt(base_ppp * scale as f32, 1.0);
    let legend = (has_legend && options.include_colorbar).then(|| ExportLegend {
        colorbar: None,
        vector_title: None,
        swatches: vec![ExportLegendSwatch {
            label: "Legend".to_owned(),
            rgb: [255, 255, 255],
            outline_only: false,
        }],
        extra_swatches: 0,
    });
    let kpi_table = (has_kpi_table && options.include_kpi_table).then(|| ExportKpiTable {
        title: "Summary".to_owned(),
        subtitle: None,
        columns: vec![ExportKpiColumn {
            label: "Col".to_owned(),
            align_right: false,
            monospace: false,
        }],
        rows: vec![vec!["1".to_owned()]],
        total_rows: 1,
    });
    let caption = options
        .include_caption
        .then(|| options.caption_text.trim().to_owned())
        .filter(|s| !s.is_empty());
    let provenance = (options.include_caption && has_provenance).then(|| "provenance".to_owned());
    let spec = CartographicOverlaySpec {
        layout: ExportMapLayout::PrintableTemplate,
        scale_factor: options.scale_factor,
        pixels_per_point: eff_ppp,
        m_per_pt: eff_m_per_pt,
        heading_deg: 0.0,
        include_scale_bar: options.include_scale_bar,
        include_north_arrow: options.include_north_arrow,
        include_colorbar: options.include_colorbar,
        include_kpi_table: options.include_kpi_table,
        include_crs_badge: options.include_crs_badge,
        colorbar: None,
        legend,
        kpi_table,
        caption,
        provenance,
        crs: ExportCrsProvenance::default(),
        vector_labels: Vec::new(),
        swipe_divider: None,
        fallback_font: None,
    };
    let plan = plan_template_layout(scaled_w, scaled_h, &spec)?;
    Ok(PngExportBoundsPreview {
        out_width: plan.out_width,
        out_height: plan.out_height,
    })
}

const BG_CARD: [u8; 4] = [11, 19, 32, 204];
const BORDER_SUBTLE: [u8; 4] = [168, 185, 155, 130];
const INK_PRIMARY: [u8; 4] = [245, 242, 232, 255];
const INK_SECONDARY: [u8; 4] = [184, 196, 208, 255];
const INK_WARN: [u8; 4] = [240, 185, 85, 255];
const NEEDLE_NORTH: [u8; 4] = [220, 78, 66, 255];
const NEEDLE_SOUTH: [u8; 4] = [210, 215, 220, 255];

const SHEET_BG: [u8; 4] = [14, 20, 30, 255];
const PANEL_BG: [u8; 4] = [20, 29, 43, 255];
const PANEL_HEADER_BG: [u8; 4] = [28, 40, 58, 255];
const ROW_ALT_BG: [u8; 4] = [24, 34, 49, 255];
const BORDER_FRAME: [u8; 4] = [94, 114, 138, 255];
const RULE_DIVIDER: [u8; 4] = [56, 72, 92, 255];

/// Validate canvas dimensions against both `veldmap-raster`'s side cap
/// (`16_384` px) and uncompressed RGBA8 byte cap (`256 MiB` / `64 MiPx`).
pub(super) fn validate_png_canvas_bounds(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err(format!("invalid PNG export dimensions {width}x{height}"));
    }
    if width > MAX_PNG_ENCODE_SIDE || height > MAX_PNG_ENCODE_SIDE {
        return Err(format!(
            "PNG export dimensions {width}x{height} exceed maximum side length {MAX_PNG_ENCODE_SIDE} px"
        ));
    }
    let bytes_u64 = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4);
    if bytes_u64 > MAX_PNG_ENCODE_BYTES {
        let mpx = (u64::from(width) * u64::from(height)) as f64 / 1_000_000.0;
        let max_mpx = (MAX_PNG_ENCODE_BYTES / 4) as f64 / 1_000_000.0;
        return Err(format!(
            "PNG export canvas {width}x{height} ({mpx:.1} MiPx) exceeds maximum {max_mpx:.0} MiPx (256 MiB RGBA8) limit"
        ));
    }
    usize::try_from(bytes_u64)
        .map_err(|_| format!("PNG export canvas {width}x{height} exceeds addressable memory limit"))
}

struct Canvas<'a> {
    width: i32,
    height: i32,
    rgba: &'a mut [u8],
}

impl<'a> Canvas<'a> {
    fn new(width: u32, height: u32, rgba: &'a mut [u8]) -> Option<Self> {
        let expected = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if rgba.len() < expected || width == 0 || height == 0 {
            return None;
        }
        Some(Self {
            width: i32::try_from(width).ok()?,
            height: i32::try_from(height).ok()?,
            rgba,
        })
    }

    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, src: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height || src[3] == 0 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        if src[3] == 255 {
            self.rgba[idx..idx + 4].copy_from_slice(&src);
            return;
        }
        let sa = u32::from(src[3]);
        let inv = 255 - sa;
        for (dst_byte, &src_byte) in self.rgba[idx..idx + 3].iter_mut().zip(src.iter()) {
            let dst = u32::from(*dst_byte);
            let out = (u32::from(src_byte) * sa + dst * inv + 127) / 255;
            *dst_byte = out as u8;
        }
        self.rgba[idx + 3] = 255;
    }

    fn fill_rect(&mut self, x0: i32, y0: i32, w: i32, h: i32, color: [u8; 4]) {
        if w <= 0 || h <= 0 {
            return;
        }
        let xs = x0.max(0);
        let ys = y0.max(0);
        let xe = x0.saturating_add(w).min(self.width);
        let ye = y0.saturating_add(h).min(self.height);
        for y in ys..ye {
            for x in xs..xe {
                self.blend_px(x, y, color);
            }
        }
    }

    fn stroke_rect(&mut self, x0: i32, y0: i32, w: i32, h: i32, t: i32, color: [u8; 4]) {
        let t = t.max(1);
        self.fill_rect(x0, y0, w, t, color);
        self.fill_rect(x0, y0 + h - t, w, t, color);
        self.fill_rect(x0, y0 + t, t, (h - 2 * t).max(0), color);
        self.fill_rect(x0 + w - t, y0 + t, t, (h - 2 * t).max(0), color);
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, color: [u8; 4]) {
        let x0 = (cx - radius).floor() as i32;
        let x1 = (cx + radius).ceil() as i32;
        let y0 = (cy - radius).floor() as i32;
        let y1 = (cy + radius).ceil() as i32;
        let r2 = radius * radius;
        for y in y0..=y1 {
            let dy = (y as f32 + 0.5) - cy;
            for x in x0..=x1 {
                let dx = (x as f32 + 0.5) - cx;
                if dx * dx + dy * dy <= r2 {
                    self.blend_px(x, y, color);
                }
            }
        }
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, radius: f32, thickness: f32, color: [u8; 4]) {
        let outer = radius;
        let inner = (radius - thickness.max(1.0)).max(0.0);
        let x0 = (cx - outer).floor() as i32;
        let x1 = (cx + outer).ceil() as i32;
        let y0 = (cy - outer).floor() as i32;
        let y1 = (cy + outer).ceil() as i32;
        let outer2 = outer * outer;
        let inner2 = inner * inner;
        for y in y0..=y1 {
            let dy = (y as f32 + 0.5) - cy;
            for x in x0..=x1 {
                let dx = (x as f32 + 0.5) - cx;
                let d2 = dx * dx + dy * dy;
                if d2 <= outer2 && d2 >= inner2 {
                    self.blend_px(x, y, color);
                }
            }
        }
    }

    fn fill_triangle(&mut self, a: [f32; 2], b: [f32; 2], c: [f32; 2], color: [u8; 4]) {
        let min_x = a[0].min(b[0]).min(c[0]).floor() as i32;
        let max_x = a[0].max(b[0]).max(c[0]).ceil() as i32;
        let min_y = a[1].min(b[1]).min(c[1]).floor() as i32;
        let max_y = a[1].max(b[1]).max(c[1]).ceil() as i32;
        let edge = |p0: [f32; 2], p1: [f32; 2], px: f32, py: f32| {
            (px - p0[0]) * (p1[1] - p0[1]) - (py - p0[1]) * (p1[0] - p0[0])
        };
        let area = edge(a, b, c[0], c[1]);
        if area.abs() < 1e-4 {
            return;
        }
        let sign = area.signum();
        for y in min_y.max(0)..=max_y.min(self.height - 1) {
            let py = y as f32 + 0.5;
            for x in min_x.max(0)..=max_x.min(self.width - 1) {
                let px = x as f32 + 0.5;
                if edge(a, b, px, py) * sign >= 0.0
                    && edge(b, c, px, py) * sign >= 0.0
                    && edge(c, a, px, py) * sign >= 0.0
                {
                    self.blend_px(x, y, color);
                }
            }
        }
    }

    fn draw_text(
        &mut self,
        font: &DejaVuRasterizer,
        x0: i32,
        y0: i32,
        text: &str,
        font_px: f32,
        color: [u8; 4],
    ) {
        let base_a = f32::from(color[3]);
        font.draw_text(x0, y0, text, font_px, |x, y, cov| {
            let alpha = (base_a * cov).round().clamp(0.0, 255.0) as u8;
            if alpha > 0 {
                self.blend_px(x, y, [color[0], color[1], color[2], alpha]);
            }
        });
    }

    /// Blit a tightly packed `src_w × src_h` RGBA8 viewport 1:1 into `(dst_x, dst_y)`
    /// without scaling so `m_per_pt` metric scale-bar geometry stays exact.
    fn blit_rgba_1to1(&mut self, dst_x: i32, dst_y: i32, src_w: u32, src_h: u32, src: &[u8]) {
        let dst_stride = (self.width as usize) * 4;
        let src_stride = (src_w as usize) * 4;
        for row in 0..src_h as usize {
            let dy = dst_y + row as i32;
            if dy < 0 || dy >= self.height {
                continue;
            }
            let src_off = row * src_stride;
            let dst_off = (dy as usize) * dst_stride + (dst_x as usize) * 4;
            if src_off + src_stride <= src.len() && dst_off + src_stride <= self.rgba.len() {
                self.rgba[dst_off..dst_off + src_stride]
                    .copy_from_slice(&src[src_off..src_off + src_stride]);
            }
        }
    }
}

struct OverlayMetrics {
    ppp: f32,
    width_pt: f32,
    height_pt: f32,
    font_px: f32,
    tick_font_px: f32,
    margin: i32,
    border_t: i32,
}

impl OverlayMetrics {
    fn from_canvas(width: u32, height: u32, pixels_per_point: f32) -> Self {
        let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
            pixels_per_point.clamp(MIN_EXPORT_PPP, MAX_EXPORT_PPP)
        } else {
            1.0
        };
        Self {
            ppp,
            width_pt: (width as f32) / ppp,
            height_pt: (height as f32) / ppp,
            font_px: (11.5 * ppp).clamp(8.0, 96.0),
            tick_font_px: (10.0 * ppp).clamp(7.5, 84.0),
            margin: (16.0 * ppp).round() as i32,
            border_t: (1.0 * ppp).round().max(1.0) as i32,
        }
    }
}

fn draw_caption_badge(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    spec: &CartographicOverlaySpec,
    m: &OverlayMetrics,
) -> i32 {
    let Some(caption) = spec
        .caption
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return m.margin;
    };
    if m.width_pt < 180.0 || m.height_pt < 90.0 {
        return m.margin;
    }
    let pad_x = (8.0 * m.ppp).round() as i32;
    let pad_y = (5.0 * m.ppp).round() as i32;
    let north_reserve = if spec.include_north_arrow {
        (56.0 * m.ppp).round() as i32 + m.margin
    } else {
        0
    };
    let max_badge_w = canvas.width - m.margin * 2 - north_reserve;
    let min_badge_w = (36.0 * m.ppp).round() as i32 + pad_x * 2;
    if max_badge_w < min_badge_w {
        return m.margin;
    }
    let clipped = font.clip_to_width(caption, m.font_px, max_badge_w - pad_x * 2);
    if !font.has_renderable_glyph(&clipped, m.font_px) {
        return m.margin;
    }
    let tm = font.measure(&clipped, m.font_px);
    let box_w = (tm.width_px + pad_x * 2).min(max_badge_w);
    let box_h = tm.line_height_px + pad_y * 2;
    canvas.fill_rect(m.margin, m.margin, box_w, box_h, BG_CARD);
    canvas.stroke_rect(m.margin, m.margin, box_w, box_h, m.border_t, BORDER_SUBTLE);
    canvas.draw_text(
        font,
        m.margin + pad_x,
        m.margin + pad_y,
        &clipped,
        m.font_px,
        INK_PRIMARY,
    );
    m.margin + box_h + (8.0 * m.ppp).round() as i32
}

fn draw_scale_bar(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    spec: &CartographicOverlaySpec,
    m: &OverlayMetrics,
    top_left_bottom: i32,
) -> Option<i32> {
    if !spec.include_scale_bar
        || !spec.m_per_pt.is_finite()
        || spec.m_per_pt <= 0.0
        || m.width_pt < 160.0
        || m.height_pt < 100.0
    {
        return None;
    }
    let (eff_ppp, eff_m_per_pt) =
        resolve_effective_ppp_and_m_per_pt(spec.pixels_per_point, spec.m_per_pt);
    let max_w_pt = (m.width_pt * 0.35).clamp(48.0, 160.0);
    if eff_m_per_pt * f64::from(max_w_pt) > 10_000_000.0 {
        return None;
    }
    let (label, bar_w_pt) = compute_scale_bar(eff_m_per_pt, max_w_pt);
    let bar_w_px = (bar_w_pt * eff_ppp).round().max(8.0) as i32;
    let tm = font.measure(&label, m.tick_font_px);
    let pad_x = (10.0 * m.ppp).round() as i32;
    let content_w = bar_w_px.max(tm.width_px);
    let box_w = (content_w + pad_x * 2).min(canvas.width - m.margin * 2);
    let box_h = (36.0 * m.ppp).round() as i32;
    let bx = m.margin;
    let by = canvas.height - m.margin - box_h;

    if by < top_left_bottom || box_w < bar_w_px + pad_x * 2 {
        return None;
    }
    draw_scale_bar_in_rect(
        canvas,
        font,
        PixelCardRect {
            x: bx,
            y: by,
            w: box_w,
            h: box_h,
        },
        &label,
        bar_w_px,
        m,
        CardPalette {
            bg: BG_CARD,
            border: BORDER_SUBTLE,
        },
    );
    Some(by)
}

#[derive(Clone, Copy)]
struct CardPalette {
    bg: [u8; 4],
    border: [u8; 4],
}

fn draw_scale_bar_in_rect(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    rect: PixelCardRect,
    label: &str,
    bar_w_px: i32,
    m: &OverlayMetrics,
    palette: CardPalette,
) {
    canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, palette.bg);
    canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, m.border_t, palette.border);

    let tick_t = (2.0 * m.ppp).round().max(1.0) as i32;
    let tick_h = (6.0 * m.ppp).round().max(3.0) as i32;
    let y_bar = rect.y + rect.h - (8.0 * m.ppp).round() as i32;
    let clamped_bar_w = bar_w_px.min((rect.w - (12.0 * m.ppp).round() as i32).max(8));
    let x0 = rect.x + (rect.w - clamped_bar_w) / 2;
    canvas.fill_rect(x0, y_bar, clamped_bar_w, tick_t, INK_PRIMARY);
    canvas.fill_rect(x0, y_bar - tick_h + tick_t, tick_t, tick_h, INK_PRIMARY);
    canvas.fill_rect(
        x0 + clamped_bar_w - tick_t,
        y_bar - tick_h + tick_t,
        tick_t,
        tick_h,
        INK_PRIMARY,
    );

    let tm = font.measure(label, m.tick_font_px);
    let tx = rect.x + (rect.w - tm.width_px) / 2;
    let ty = rect.y + (5.0 * m.ppp).round() as i32;
    canvas.draw_text(font, tx, ty, label, m.tick_font_px, INK_PRIMARY);
}

fn draw_colorbar(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    cb: &ColorbarInfo,
    m: &OverlayMetrics,
    top_left_bottom: i32,
    scale_bar_top: Option<i32>,
) {
    if m.width_pt < 240.0 || m.height_pt < 160.0 {
        return;
    }
    let desired_w = ((m.width_pt * 0.28).clamp(180.0, 260.0) * m.ppp).round() as i32;
    let box_w = desired_w.min(canvas.width - m.margin * 2);
    let box_h = (60.0 * m.ppp).round() as i32;
    let bx = m.margin;
    let bottom_y = scale_bar_top.map_or(canvas.height - m.margin, |top| {
        top - (8.0 * m.ppp).round() as i32
    });
    let by = bottom_y - box_h;
    if by < top_left_bottom || box_w < (80.0 * m.ppp).round() as i32 {
        return;
    }

    canvas.fill_rect(bx, by, box_w, box_h, BG_CARD);
    canvas.stroke_rect(bx, by, box_w, box_h, m.border_t, BORDER_SUBTLE);
    draw_colorbar_content(canvas, font, cb, bx, by, box_w, m);
}

fn draw_colorbar_content(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    cb: &ColorbarInfo,
    bx: i32,
    by: i32,
    box_w: i32,
    m: &OverlayMetrics,
) -> i32 {
    let pad_x = (8.0 * m.ppp).round() as i32;
    let title_full = cb.header_text();
    let title = font.clip_to_width(&title_full, m.font_px, box_w - pad_x * 2);
    canvas.draw_text(
        font,
        bx + pad_x,
        by + (5.0 * m.ppp).round() as i32,
        &title,
        m.font_px,
        INK_PRIMARY,
    );

    let bar_x = bx + pad_x;
    let bar_y = by + (24.0 * m.ppp).round() as i32;
    let bar_w = (box_w - pad_x * 2).max(16);
    let bar_h = (12.0 * m.ppp).round().max(4.0) as i32;
    for dx in 0..bar_w {
        let frac = (dx as f32) / ((bar_w - 1).max(1) as f32);
        let rgb = sample_colormap_srgb(cb.colormap, frac, cb.invert_colormap);
        canvas.fill_rect(bar_x + dx, bar_y, 1, bar_h, [rgb[0], rgb[1], rgb[2], 255]);
    }
    canvas.stroke_rect(bar_x, bar_y, bar_w, bar_h, m.border_t, BORDER_SUBTLE);

    let tick_units = (!cb.log10_db).then_some(cb.units.as_deref()).flatten();
    let min_s = format::format_colorbar_tick(cb.min, tick_units);
    let max_s = format::format_colorbar_tick(cb.max, tick_units);
    let tick_y = bar_y + bar_h + (4.0 * m.ppp).round() as i32;
    let min_tm = font.measure(&min_s, m.tick_font_px);
    let max_tm = font.measure(&max_s, m.tick_font_px);
    canvas.draw_text(font, bar_x, tick_y, &min_s, m.tick_font_px, INK_PRIMARY);
    if min_tm.width_px + max_tm.width_px + (6.0 * m.ppp).round() as i32 <= bar_w {
        canvas.draw_text(
            font,
            bar_x + bar_w - max_tm.width_px,
            tick_y,
            &max_s,
            m.tick_font_px,
            INK_PRIMARY,
        );
    }
    tick_y + min_tm.line_height_px + (6.0 * m.ppp).round() as i32
}

fn draw_north_arrow_at(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    center: [f32; 2],
    radius: f32,
    heading_deg: f64,
    m: &OverlayMetrics,
    palette: CardPalette,
) {
    let [cx, cy] = center;
    canvas.fill_circle(cx, cy, radius, palette.bg);
    canvas.stroke_circle(cx, cy, radius, (1.2 * m.ppp).max(1.0), palette.border);

    let heading = if heading_deg.is_finite() {
        heading_deg
    } else {
        0.0
    };
    let angle = -(heading as f32).to_radians();
    let (sin_a, cos_a) = angle.sin_cos();
    let rot = |dx: f32, dy: f32| -> [f32; 2] {
        [cx + dx * cos_a - dy * sin_a, cy + dx * sin_a + dy * cos_a]
    };

    let tip_n = rot(0.0, -radius * 0.48);
    let tip_s = rot(0.0, radius * 0.52);
    let left = rot(-4.5 * m.ppp, 0.0);
    let right = rot(4.5 * m.ppp, 0.0);
    canvas.fill_triangle(tip_n, right, left, NEEDLE_NORTH);
    canvas.fill_triangle(tip_s, left, right, NEEDLE_SOUTH);

    let n_pos = rot(0.0, -radius * 0.72);
    let tm = font.measure("N", m.tick_font_px);
    canvas.draw_text(
        font,
        n_pos[0].round() as i32 - tm.width_px / 2,
        n_pos[1].round() as i32 - (tm.ascent_px * 0.55).round() as i32,
        "N",
        m.tick_font_px,
        INK_PRIMARY,
    );
}

fn draw_north_arrow(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    heading_deg: f64,
    m: &OverlayMetrics,
) {
    if m.width_pt < 120.0 || m.height_pt < 120.0 {
        return;
    }
    let radius = 24.0 * m.ppp;
    let cx = (canvas.width as f32) - (m.margin as f32) - radius;
    let cy = (m.margin as f32) + radius;
    draw_north_arrow_at(
        canvas,
        font,
        [cx, cy],
        radius,
        heading_deg,
        m,
        CardPalette {
            bg: BG_CARD,
            border: BORDER_SUBTLE,
        },
    );
}

fn draw_vector_labels(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    labels: &[ExportVectorLabel],
    m: &OverlayMetrics,
) {
    if labels.is_empty() || canvas.width <= 0 || canvas.height <= 0 {
        return;
    }
    let pad_x = (5.0 * m.ppp).round().max(2.0) as i32;
    let pad_y = (2.5 * m.ppp).round().max(1.0) as i32;
    let map_w_f = canvas.width as f32;
    let map_h_f = canvas.height as f32;

    for label in labels.iter().take(MAX_EXPORT_VECTOR_LABELS) {
        let text = label.text.trim();
        if text.is_empty() {
            continue;
        }
        let [nx, ny] = label.norm_pos;
        if !nx.is_finite()
            || !ny.is_finite()
            || !(-0.5..=1.5).contains(&nx)
            || !(-0.5..=1.5).contains(&ny)
        {
            continue;
        }
        let pt = if label.font_size_pt.is_finite() {
            label.font_size_pt.clamp(9.0, 20.0)
        } else {
            11.0
        };
        let font_px = (pt * m.ppp).clamp(8.0, 128.0);
        let tm = font.measure(text, font_px);
        if tm.width_px <= 0 {
            continue;
        }
        let pill_w = tm.width_px + pad_x * 2;
        let pill_h = tm.line_height_px + pad_y * 2;
        let cx = (nx * map_w_f).round() as i32;
        let cy = (ny * map_h_f).round() as i32;
        let pill_x = cx - pill_w / 2;
        let pill_y = cy - pill_h / 2;
        if pill_x + pill_w <= 0
            || pill_x >= canvas.width
            || pill_y + pill_h <= 0
            || pill_y >= canvas.height
        {
            continue;
        }

        canvas.fill_rect(pill_x, pill_y, pill_w, pill_h, BG_CARD);
        let border = [
            label.accent_rgb[0],
            label.accent_rgb[1],
            label.accent_rgb[2],
            180,
        ];
        canvas.stroke_rect(pill_x, pill_y, pill_w, pill_h, m.border_t, border);
        canvas.draw_text(
            font,
            pill_x + pad_x,
            pill_y + pad_y,
            text,
            font_px,
            INK_PRIMARY,
        );
    }
}

fn draw_swipe_side_badge(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    text: &str,
    split_x: i32,
    badge_y: i32,
    align_left_of_divider: bool,
    m: &OverlayMetrics,
) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let pad_x = (6.0 * m.ppp).round().max(3.0) as i32;
    let pad_y = (3.0 * m.ppp).round().max(2.0) as i32;
    let gap = (10.0 * m.ppp).round() as i32;
    let edge_margin = (8.0 * m.ppp).round() as i32;
    let font_px = (11.0 * m.ppp).clamp(8.0, 88.0);

    let avail_w = if align_left_of_divider {
        (split_x - gap - edge_margin).max(0)
    } else {
        (canvas.width - split_x - gap - edge_margin).max(0)
    };
    let max_badge_w = avail_w.min((220.0 * m.ppp).round() as i32);
    let min_badge_w = (24.0 * m.ppp).round() as i32 + pad_x * 2;
    if max_badge_w < min_badge_w {
        return;
    }
    let clipped = font.clip_to_width(text, font_px, max_badge_w - pad_x * 2);
    if !font.has_renderable_glyph(&clipped, font_px) {
        return;
    }
    let tm = font.measure(&clipped, font_px);
    let pill_w = (tm.width_px + pad_x * 2).min(max_badge_w);
    let pill_h = tm.line_height_px + pad_y * 2;
    if pill_h + edge_margin * 2 > canvas.height {
        return;
    }
    let y = badge_y.clamp(edge_margin, canvas.height - edge_margin - pill_h);
    let x = if align_left_of_divider {
        split_x - gap - pill_w
    } else {
        split_x + gap
    };
    canvas.fill_rect(x, y, pill_w, pill_h, BG_CARD);
    canvas.stroke_rect(x, y, pill_w, pill_h, m.border_t, BORDER_SUBTLE);
    canvas.draw_text(font, x + pad_x, y + pad_y, &clipped, font_px, INK_PRIMARY);
}

fn draw_swipe_divider(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    divider: &ExportSwipeDivider,
    spec: &CartographicOverlaySpec,
    m: &OverlayMetrics,
) {
    let Ok(map_w) = u32::try_from(canvas.width) else {
        return;
    };
    if map_w == 0 || canvas.height <= 0 {
        return;
    }
    let split_x = snap_split_x(divider.split_t, map_w) as i32;

    // Crisp vertical divider line with subtle dark outer halo (intentionally
    // omitting the interactive circular drag handle on static exported maps).
    let core_w = (1.5 * m.ppp).round().max(2.0) as i32;
    let halo_pad = (1.0 * m.ppp).round().max(1.0) as i32;
    let halo_w = core_w + halo_pad * 2;
    let halo_x = split_x - halo_w / 2;
    let core_x = split_x - core_w / 2;
    canvas.fill_rect(halo_x, 0, halo_w, canvas.height, [0, 0, 0, 150]);
    canvas.fill_rect(core_x, 0, core_w, canvas.height, INK_PRIMARY);

    let has_top_hud = spec.layout == ExportMapLayout::ViewportOverlay
        && (spec.include_north_arrow
            || spec
                .caption
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()));
    let badge_y = if has_top_hud {
        (68.0 * m.ppp).round() as i32
    } else {
        (14.0 * m.ppp).round() as i32
    };
    draw_swipe_side_badge(canvas, font, &divider.left_label, split_x, badge_y, true, m);
    draw_swipe_side_badge(
        canvas,
        font,
        &divider.right_label,
        split_x,
        badge_y,
        false,
        m,
    );
}

/// Composite map-viewport annotations (projected vector label pills and active
/// split-screen swipe divider/badges) strictly inside the `width × height`
/// captured viewport buffer so `Canvas::blend_px` hard-clips every pixel to the
/// map frame before 1:1 template blitting and underneath corner HUD badges.
fn composite_map_viewport_annotations(
    canvas: &mut Canvas<'_>,
    font: &DejaVuRasterizer,
    spec: &CartographicOverlaySpec,
    m: &OverlayMetrics,
) {
    if !spec.vector_labels.is_empty() {
        draw_vector_labels(canvas, font, &spec.vector_labels, m);
    }
    if let Some(ref divider) = spec.swipe_divider {
        draw_swipe_divider(canvas, font, divider, spec, m);
    }
}

/// Composite optional cartographic overlays (projected vector labels, active
/// split-screen swipe divider, metric scale bar, rotated North arrow,
/// scientific colorbar, and acquisition date/caption pill) directly onto an
/// sRGB RGBA8 buffer off the UI thread (quick in-place viewport mode).
pub(crate) fn composite_cartographic_overlays(
    width: u32,
    height: u32,
    rgba: &mut [u8],
    spec: &CartographicOverlaySpec,
) {
    let Some(mut canvas) = Canvas::new(width, height, rgba) else {
        return;
    };
    let Some(font) = DejaVuRasterizer::with_fallback(spec.fallback_font.clone()) else {
        return;
    };
    let metrics = OverlayMetrics::from_canvas(width, height, spec.pixels_per_point);
    // Composite map-space annotations beneath corner HUD badges (matching live painter's order).
    composite_map_viewport_annotations(&mut canvas, &font, spec, &metrics);
    // Place the top-left caption first so bottom-left overlays never collide on short viewports.
    let top_left_bottom = draw_caption_badge(&mut canvas, &font, spec, &metrics);
    let scale_bar_top = draw_scale_bar(&mut canvas, &font, spec, &metrics, top_left_bottom);
    if spec.include_colorbar
        && let Some(cb) = &spec.colorbar
    {
        draw_colorbar(
            &mut canvas,
            &font,
            cb,
            &metrics,
            top_left_bottom,
            scale_bar_top,
        );
    }
    if spec.include_north_arrow {
        draw_north_arrow(&mut canvas, &font, spec.heading_deg, &metrics);
    }
}

// ---------------------------------------------------------------------------
// Printable Map Template Framed Canvas Compositor
// ---------------------------------------------------------------------------

/// Computed non-overlapping layout plan for [`ExportMapLayout::PrintableTemplate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TemplateLayoutPlan {
    pub(super) out_width: u32,
    pub(super) out_height: u32,
    pub(super) map_rect: PixelCardRect,
    pub(super) header_rect: Option<PixelCardRect>,
    pub(super) north_arrow_rect: Option<PixelCardRect>,
    pub(super) legend_rect: Option<PixelCardRect>,
    pub(super) kpi_table_rect: Option<PixelCardRect>,
    pub(super) scale_bar_rect: Option<PixelCardRect>,
    pub(super) crs_badge_rect: Option<PixelCardRect>,
    pub(super) scale_bar_label: Option<(String, i32)>,
}

impl TemplateLayoutPlan {
    /// Collect every placed card rectangle alongside `map_rect` (used by unit
    /// tests to assert zero pairwise overlaps and strict in-bounds placement).
    #[cfg(test)]
    pub(super) fn all_placed_rects(&self) -> Vec<(&'static str, PixelCardRect)> {
        let mut rects = vec![("map", self.map_rect)];
        if let Some(r) = self.header_rect {
            rects.push(("header", r));
        }
        if let Some(r) = self.north_arrow_rect {
            rects.push(("north_arrow", r));
        }
        if let Some(r) = self.legend_rect {
            rects.push(("legend", r));
        }
        if let Some(r) = self.kpi_table_rect {
            rects.push(("kpi_table", r));
        }
        if let Some(r) = self.scale_bar_rect {
            rects.push(("scale_bar", r));
        }
        if let Some(r) = self.crs_badge_rect {
            rects.push(("crs_badge", r));
        }
        rects
    }
}

fn effective_legend(spec: &CartographicOverlaySpec) -> Option<&ExportLegend> {
    if !spec.include_colorbar {
        return None;
    }
    spec.legend.as_ref().filter(|l| !l.is_empty())
}

fn effective_kpi_table(spec: &CartographicOverlaySpec) -> Option<&ExportKpiTable> {
    if !spec.include_kpi_table {
        return None;
    }
    spec.kpi_table
        .as_ref()
        .filter(|t| !t.columns.is_empty() && !t.rows.is_empty())
}

fn estimate_legend_height_px(legend: &ExportLegend, ppp: f32) -> i32 {
    let pad = (10.0 * ppp).round() as i32;
    let mut h = pad * 2 + (18.0 * ppp).round() as i32; // card title bar
    if legend.colorbar.is_some() {
        h += (60.0 * ppp).round() as i32;
    }
    if !legend.swatches.is_empty() {
        if legend.colorbar.is_some() {
            h += (8.0 * ppp).round() as i32;
        }
        if legend.vector_title.is_some() {
            h += (16.0 * ppp).round() as i32;
        }
        let row_h = (17.0 * ppp).round() as i32;
        h += (legend.swatches.len() as i32) * row_h;
        if legend.extra_swatches > 0 {
            h += (15.0 * ppp).round() as i32;
        }
    }
    h
}

/// Plan a deterministic, strictly non-overlapping framed template layout around
/// a `map_w × map_h` 1:1 captured viewport, enforcing `MAX_PNG_ENCODE_SIDE` and
/// `MAX_PNG_ENCODE_BYTES`.
pub(super) fn plan_template_layout(
    map_w: u32,
    map_h: u32,
    spec: &CartographicOverlaySpec,
) -> Result<TemplateLayoutPlan, String> {
    let _ = validate_png_canvas_bounds(map_w, map_h)?;
    let (ppp, eff_m_per_pt) =
        resolve_effective_ppp_and_m_per_pt(spec.pixels_per_point, spec.m_per_pt);
    let margin = (16.0 * ppp).round() as i32;
    let gap = (12.0 * ppp).round() as i32;

    let map_w_i32 = i32::try_from(map_w).map_err(|_| "viewport width overflow".to_owned())?;
    let map_h_i32 = i32::try_from(map_h).map_err(|_| "viewport height overflow".to_owned())?;

    let legend = effective_legend(spec);
    let kpi_table = effective_kpi_table(spec);
    let has_sidebar = legend.is_some() || kpi_table.is_some();
    let sidebar_w = if has_sidebar {
        let base_pt: f32 = if kpi_table.is_some() { 340.0 } else { 250.0 };
        (base_pt * ppp).round() as i32
    } else {
        0
    };

    let content_w = map_w_i32
        .checked_add(if has_sidebar { gap + sidebar_w } else { 0 })
        .ok_or_else(|| "template width overflow".to_owned())?;
    let out_w_i32 = content_w
        .checked_add(margin * 2)
        .ok_or_else(|| "template width overflow".to_owned())?;

    let has_caption = spec
        .caption
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_provenance = spec
        .provenance
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let north_size = (52.0 * ppp).round() as i32;
    let has_north = spec.include_north_arrow && content_w >= north_size;
    let has_header_band = has_caption || has_provenance || has_north;
    let header_h = if has_header_band {
        let text_h = if has_caption && has_provenance {
            (56.0 * ppp).round() as i32
        } else {
            (48.0 * ppp).round() as i32
        };
        let north_h = if has_north {
            (54.0 * ppp).round() as i32
        } else {
            0
        };
        text_h.max(north_h)
    } else {
        0
    };

    let map_w_pt = (map_w as f32) / ppp;
    let scale_bar_label = if spec.include_scale_bar
        && eff_m_per_pt.is_finite()
        && eff_m_per_pt > 0.0
        && map_w_pt >= 120.0
    {
        let max_w_pt = (map_w_pt * 0.35).clamp(48.0, 180.0);
        if eff_m_per_pt * f64::from(max_w_pt) <= 10_000_000.0 {
            let (label, bar_w_pt) = compute_scale_bar(eff_m_per_pt, max_w_pt);
            let bar_w_px = (bar_w_pt * ppp).round().max(8.0) as i32;
            Some((label, bar_w_px))
        } else {
            None
        }
    } else {
        None
    };

    let min_crs_badge_w = (80.0 * ppp).round() as i32;
    let has_footer_band =
        scale_bar_label.is_some() || (spec.include_crs_badge && content_w >= min_crs_badge_w);
    let has_crs_warning = spec.include_crs_badge && spec.crs.warning_line().is_some();
    let footer_h = if has_footer_band {
        if has_crs_warning {
            (50.0 * ppp).round() as i32
        } else {
            (40.0 * ppp).round() as i32
        }
    } else {
        0
    };

    let map_y = margin + if has_header_band { header_h + gap } else { 0 };
    let out_h_i32 = map_y
        .checked_add(map_h_i32)
        .and_then(|y| y.checked_add(if has_footer_band { gap + footer_h } else { 0 }))
        .and_then(|y| y.checked_add(margin))
        .ok_or_else(|| "template height overflow".to_owned())?;

    let out_width = u32::try_from(out_w_i32).map_err(|_| "invalid template width".to_owned())?;
    let out_height = u32::try_from(out_h_i32).map_err(|_| "invalid template height".to_owned())?;
    let _ = validate_png_canvas_bounds(out_width, out_height)?;

    let map_rect = PixelCardRect {
        x: margin,
        y: map_y,
        w: map_w_i32,
        h: map_h_i32,
    };

    let (header_rect, north_arrow_rect) = if has_header_band {
        if has_north {
            let n_rect = PixelCardRect {
                x: margin + content_w - north_size,
                y: margin + (header_h - north_size) / 2,
                w: north_size,
                h: north_size,
            };
            let h_w = (content_w - north_size - gap).max(0);
            let h_rect = ((has_caption || has_provenance) && h_w > (40.0 * ppp).round() as i32)
                .then_some(PixelCardRect {
                    x: margin,
                    y: margin,
                    w: h_w,
                    h: header_h,
                });
            (h_rect, Some(n_rect))
        } else {
            (
                Some(PixelCardRect {
                    x: margin,
                    y: margin,
                    w: content_w,
                    h: header_h,
                }),
                None,
            )
        }
    } else {
        (None, None)
    };

    let (legend_rect, kpi_table_rect) = if has_sidebar {
        let sx = map_rect.x + map_rect.w + gap;
        match (legend, kpi_table) {
            (Some(leg), Some(_)) => {
                let min_kpi_h = (96.0 * ppp).round() as i32;
                let max_leg_h = (map_h_i32 - gap - min_kpi_h).max((72.0 * ppp).round() as i32);
                let leg_h = estimate_legend_height_px(leg, ppp).min(max_leg_h);
                let l_rect = PixelCardRect {
                    x: sx,
                    y: map_y,
                    w: sidebar_w,
                    h: leg_h.min(map_h_i32),
                };
                let k_y = l_rect.y + l_rect.h + gap;
                let k_h = (map_y + map_h_i32 - k_y).max(0);
                let k_rect = (k_h >= (48.0 * ppp).round() as i32).then_some(PixelCardRect {
                    x: sx,
                    y: k_y,
                    w: sidebar_w,
                    h: k_h,
                });
                (Some(l_rect), k_rect)
            }
            (Some(leg), None) => {
                let leg_h = estimate_legend_height_px(leg, ppp).min(map_h_i32);
                (
                    Some(PixelCardRect {
                        x: sx,
                        y: map_y,
                        w: sidebar_w,
                        h: leg_h,
                    }),
                    None,
                )
            }
            (None, Some(_)) => (
                None,
                Some(PixelCardRect {
                    x: sx,
                    y: map_y,
                    w: sidebar_w,
                    h: map_h_i32,
                }),
            ),
            (None, None) => (None, None),
        }
    } else {
        (None, None)
    };

    let (scale_bar_rect, crs_badge_rect) = if has_footer_band {
        let fy = map_y + map_h_i32 + gap;
        let sb_rect = scale_bar_label.as_ref().map(|(_, bar_w_px)| {
            let pad_x = (12.0 * ppp).round() as i32;
            let desired_w = (bar_w_px + pad_x * 2)
                .max((96.0 * ppp).round() as i32)
                .min(content_w / 2);
            PixelCardRect {
                x: margin,
                y: fy,
                w: desired_w,
                h: footer_h,
            }
        });
        let crs_rect = if spec.include_crs_badge {
            let cx = sb_rect.map_or(margin, |sb| sb.x + sb.w + gap);
            let cw = margin + content_w - cx;
            (cw >= (80.0 * ppp).round() as i32).then_some(PixelCardRect {
                x: cx,
                y: fy,
                w: cw,
                h: footer_h,
            })
        } else {
            None
        };
        (sb_rect, crs_rect)
    } else {
        (None, None)
    };

    Ok(TemplateLayoutPlan {
        out_width,
        out_height,
        map_rect,
        header_rect,
        north_arrow_rect,
        legend_rect,
        kpi_table_rect,
        scale_bar_rect,
        crs_badge_rect,
        scale_bar_label,
    })
}

fn draw_template_header(
    canvas: &mut Canvas<'_>,
    sans: &DejaVuRasterizer,
    rect: PixelCardRect,
    spec: &CartographicOverlaySpec,
    m: &OverlayMetrics,
) {
    canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, PANEL_BG);
    canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, m.border_t, BORDER_FRAME);
    let pad_x = (10.0 * m.ppp).round() as i32;
    let pad_y = (7.0 * m.ppp).round() as i32;
    let max_w = (rect.w - pad_x * 2).max(16);
    let title_px = (14.0 * m.ppp).clamp(10.0, 112.0);
    let sub_px = (10.5 * m.ppp).clamp(8.0, 84.0);

    let mut cur_y = rect.y + pad_y;
    if let Some(caption) = spec
        .caption
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let clipped = sans.clip_to_width(caption, title_px, max_w);
        let tm = sans.measure(&clipped, title_px);
        canvas.draw_text(sans, rect.x + pad_x, cur_y, &clipped, title_px, INK_PRIMARY);
        cur_y += tm.line_height_px + (3.0 * m.ppp).round() as i32;
    }
    if let Some(prov) = spec
        .provenance
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let clipped = sans.clip_to_width(prov, sub_px, max_w);
        canvas.draw_text(sans, rect.x + pad_x, cur_y, &clipped, sub_px, INK_SECONDARY);
    }
}

fn draw_template_legend(
    canvas: &mut Canvas<'_>,
    sans: &DejaVuRasterizer,
    rect: PixelCardRect,
    legend: &ExportLegend,
    m: &OverlayMetrics,
) {
    canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, PANEL_BG);
    canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, m.border_t, BORDER_FRAME);
    let header_h = (22.0 * m.ppp).round() as i32;
    canvas.fill_rect(
        rect.x + m.border_t,
        rect.y + m.border_t,
        (rect.w - m.border_t * 2).max(0),
        header_h.min((rect.h - m.border_t * 2).max(0)),
        PANEL_HEADER_BG,
    );
    let pad_x = (8.0 * m.ppp).round() as i32;
    canvas.draw_text(
        sans,
        rect.x + pad_x,
        rect.y + (4.0 * m.ppp).round() as i32,
        "Legend",
        m.font_px,
        INK_PRIMARY,
    );

    let mut cur_y = rect.y + header_h + (4.0 * m.ppp).round() as i32;
    let bottom_limit = rect.y + rect.h - (6.0 * m.ppp).round() as i32;

    if let Some(cb) = &legend.colorbar
        && cur_y + (50.0 * m.ppp).round() as i32 <= bottom_limit
    {
        cur_y = draw_colorbar_content(canvas, sans, cb, rect.x, cur_y, rect.w, m);
    }

    if !legend.swatches.is_empty() && cur_y + (16.0 * m.ppp).round() as i32 <= bottom_limit {
        if legend.colorbar.is_some() {
            canvas.fill_rect(
                rect.x + pad_x,
                cur_y,
                (rect.w - pad_x * 2).max(0),
                m.border_t,
                RULE_DIVIDER,
            );
            cur_y += (6.0 * m.ppp).round() as i32;
        }
        if let Some(vtitle) = legend
            .vector_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let clipped = sans.clip_to_width(vtitle, m.tick_font_px, rect.w - pad_x * 2);
            let tm = sans.measure(&clipped, m.tick_font_px);
            canvas.draw_text(
                sans,
                rect.x + pad_x,
                cur_y,
                &clipped,
                m.tick_font_px,
                INK_SECONDARY,
            );
            cur_y += tm.line_height_px + (3.0 * m.ppp).round() as i32;
        }
        let swatch_sz = (10.0 * m.ppp).round().max(6.0) as i32;
        let row_h = (16.0 * m.ppp).round() as i32;
        let text_max_w = (rect.w - pad_x * 2 - swatch_sz - (6.0 * m.ppp).round() as i32).max(16);
        let mut drawn = 0usize;
        for sw in &legend.swatches {
            if cur_y + row_h > bottom_limit {
                break;
            }
            let sy = cur_y + (row_h - swatch_sz) / 2;
            let color = [sw.rgb[0], sw.rgb[1], sw.rgb[2], 255];
            if sw.outline_only {
                canvas.stroke_rect(
                    rect.x + pad_x,
                    sy,
                    swatch_sz,
                    swatch_sz,
                    (2.0 * m.ppp).round().max(1.0) as i32,
                    color,
                );
            } else {
                canvas.fill_rect(rect.x + pad_x, sy, swatch_sz, swatch_sz, color);
                canvas.stroke_rect(
                    rect.x + pad_x,
                    sy,
                    swatch_sz,
                    swatch_sz,
                    m.border_t,
                    BORDER_SUBTLE,
                );
            }
            let label = sans.clip_to_width(&sw.label, m.tick_font_px, text_max_w);
            canvas.draw_text(
                sans,
                rect.x + pad_x + swatch_sz + (6.0 * m.ppp).round() as i32,
                cur_y + (1.0 * m.ppp).round() as i32,
                &label,
                m.tick_font_px,
                INK_PRIMARY,
            );
            cur_y += row_h;
            drawn += 1;
        }
        let omitted = legend
            .extra_swatches
            .saturating_add(legend.swatches.len().saturating_sub(drawn));
        if omitted > 0 && cur_y + (12.0 * m.ppp).round() as i32 <= bottom_limit {
            let note = format!("+{omitted} more");
            canvas.draw_text(
                sans,
                rect.x + pad_x,
                cur_y,
                &note,
                m.tick_font_px,
                INK_SECONDARY,
            );
        }
    }
}

fn draw_template_kpi_table(
    canvas: &mut Canvas<'_>,
    sans: &DejaVuRasterizer,
    mono: &DejaVuRasterizer,
    rect: PixelCardRect,
    table: &ExportKpiTable,
    m: &OverlayMetrics,
) -> usize {
    canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, PANEL_BG);
    canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, m.border_t, BORDER_FRAME);
    let pad_x = (8.0 * m.ppp).round() as i32;
    let title_bar_h = if table.subtitle.is_some() {
        (36.0 * m.ppp).round() as i32
    } else {
        (22.0 * m.ppp).round() as i32
    };
    canvas.fill_rect(
        rect.x + m.border_t,
        rect.y + m.border_t,
        (rect.w - m.border_t * 2).max(0),
        title_bar_h.min((rect.h - m.border_t * 2).max(0)),
        PANEL_HEADER_BG,
    );
    let inner_w = (rect.w - pad_x * 2).max(16);
    let title_clipped = sans.clip_to_width(&table.title, m.font_px, inner_w);
    canvas.draw_text(
        sans,
        rect.x + pad_x,
        rect.y + (4.0 * m.ppp).round() as i32,
        &title_clipped,
        m.font_px,
        INK_PRIMARY,
    );
    if let Some(sub) = table
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sub_px = (9.5 * m.ppp).clamp(7.5, 72.0);
        let sub_clipped = sans.clip_to_width(sub, sub_px, inner_w);
        canvas.draw_text(
            sans,
            rect.x + pad_x,
            rect.y + (20.0 * m.ppp).round() as i32,
            &sub_clipped,
            sub_px,
            INK_SECONDARY,
        );
    }

    let col_count = table.columns.len();
    if col_count == 0 {
        return 0;
    }

    // Allocate column widths: first (name/ID) column gets wider share (34% when >= 3 cols).
    let col_gap = (6.0 * m.ppp).round() as i32;
    let total_gaps = col_gap * ((col_count as i32) - 1);
    let usable_w = (inner_w - total_gaps).max(col_count as i32 * 12);
    let mut col_widths = vec![0i32; col_count];
    if col_count == 1 {
        col_widths[0] = usable_w;
    } else if col_count == 2 {
        col_widths[0] = (usable_w * 58) / 100;
        col_widths[1] = usable_w - col_widths[0];
    } else {
        col_widths[0] = (usable_w * 34) / 100;
        let rem = usable_w - col_widths[0];
        let each = rem / ((col_count - 1) as i32);
        for w in &mut col_widths[1..] {
            *w = each;
        }
    }
    let mut col_xs = Vec::with_capacity(col_count);
    let mut cx = rect.x + pad_x;
    for &cw in &col_widths {
        col_xs.push(cx);
        cx += cw + col_gap;
    }

    let cell_px = (9.5 * m.ppp).clamp(7.5, 68.0);
    let row_h = (17.0 * m.ppp).round() as i32;
    let mut cur_y = rect.y + title_bar_h + (4.0 * m.ppp).round() as i32;
    let bottom_limit = rect.y + rect.h - (6.0 * m.ppp).round() as i32;
    if cur_y + row_h > bottom_limit {
        return 0;
    }

    // Column header row.
    for (idx, col) in table.columns.iter().enumerate() {
        let text = sans.clip_to_width(&col.label, cell_px, col_widths[idx]);
        let tm = sans.measure(&text, cell_px);
        let tx = if col.align_right {
            col_xs[idx] + (col_widths[idx] - tm.width_px).max(0)
        } else {
            col_xs[idx]
        };
        canvas.draw_text(
            sans,
            tx,
            cur_y + (2.0 * m.ppp).round() as i32,
            &text,
            cell_px,
            INK_SECONDARY,
        );
    }
    cur_y += row_h;
    canvas.fill_rect(
        rect.x + pad_x,
        cur_y - m.border_t,
        inner_w,
        m.border_t,
        RULE_DIVIDER,
    );

    let footer_h = (16.0 * m.ppp).round() as i32;
    let avail_h = (bottom_limit - cur_y).max(0);
    let max_rows_without_footer = (avail_h / row_h).max(0) as usize;
    let needs_footer =
        table.total_rows > max_rows_without_footer || table.total_rows > table.rows.len();
    let max_rows = if needs_footer {
        ((avail_h - footer_h).max(0) / row_h).max(0) as usize
    } else {
        max_rows_without_footer
    };
    let render_count = table.rows.len().min(max_rows);

    for (r_idx, row) in table.rows.iter().take(render_count).enumerate() {
        if r_idx % 2 == 1 {
            canvas.fill_rect(
                rect.x + m.border_t,
                cur_y,
                (rect.w - m.border_t * 2).max(0),
                row_h,
                ROW_ALT_BG,
            );
        }
        for (c_idx, col) in table.columns.iter().enumerate() {
            let raw = row.get(c_idx).map(String::as_str).unwrap_or("");
            let font = if col.monospace { mono } else { sans };
            let text = font.clip_to_width(raw, cell_px, col_widths[c_idx]);
            let tm = font.measure(&text, cell_px);
            let tx = if col.align_right {
                col_xs[c_idx] + (col_widths[c_idx] - tm.width_px).max(0)
            } else {
                col_xs[c_idx]
            };
            canvas.draw_text(
                font,
                tx,
                cur_y + (2.0 * m.ppp).round() as i32,
                &text,
                cell_px,
                INK_PRIMARY,
            );
        }
        cur_y += row_h;
    }

    let remaining = table.remaining_rows(render_count);
    if remaining > 0 && cur_y + (12.0 * m.ppp).round() as i32 <= bottom_limit {
        let footer = format!("+{remaining} more");
        canvas.draw_text(
            sans,
            rect.x + pad_x,
            cur_y + (2.0 * m.ppp).round() as i32,
            &footer,
            cell_px,
            INK_SECONDARY,
        );
    }

    render_count
}

fn draw_template_crs_badge(
    canvas: &mut Canvas<'_>,
    sans: &DejaVuRasterizer,
    rect: PixelCardRect,
    crs: &ExportCrsProvenance,
    m: &OverlayMetrics,
) {
    canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, PANEL_BG);
    canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, m.border_t, BORDER_FRAME);
    let pad_x = (10.0 * m.ppp).round() as i32;
    let max_w = (rect.w - pad_x * 2).max(16);
    let primary = crs.primary_line();
    let clipped = sans.clip_to_width(&primary, m.tick_font_px, max_w);
    let warning = crs.warning_line();

    let y0 = if warning.is_some() {
        rect.y + (6.0 * m.ppp).round() as i32
    } else {
        let tm = sans.measure(&clipped, m.tick_font_px);
        rect.y + (rect.h - tm.line_height_px) / 2
    };
    canvas.draw_text(
        sans,
        rect.x + pad_x,
        y0,
        &clipped,
        m.tick_font_px,
        INK_PRIMARY,
    );

    if let Some(warn) = warning {
        let warn_px = (9.0 * m.ppp).clamp(7.0, 68.0);
        let warn_clipped = sans.clip_to_width(&warn, warn_px, max_w);
        let tm = sans.measure(&clipped, m.tick_font_px);
        canvas.draw_text(
            sans,
            rect.x + pad_x,
            y0 + tm.line_height_px + (3.0 * m.ppp).round() as i32,
            &warn_clipped,
            warn_px,
            INK_WARN,
        );
    }
}

/// Bilinearly upscale an RGBA8 buffer by an exact integer factor `2` for
/// high-DPI `2× Print` cartographic exports so map imagery stays smooth while
/// vector labels, scale bar, colorbar, legend, and frame render at crisp 2×
/// print resolution.
fn upscale_rgba8_2x(width: u32, height: u32, src: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let dst_w = width
        .checked_mul(2)
        .ok_or_else(|| "2× export width overflow".to_owned())?;
    let dst_h = height
        .checked_mul(2)
        .ok_or_else(|| "2× export height overflow".to_owned())?;
    let dst_bytes = validate_png_canvas_bounds(dst_w, dst_h)?;
    let mut dst = vec![0u8; dst_bytes];
    let sw = width as usize;
    let sh = height as usize;
    let dw = dst_w as usize;
    let max_x = sw.saturating_sub(1);
    let max_y = sh.saturating_sub(1);

    for dy in 0..(dst_h as usize) {
        // Sample center mapping: src_y = (dy + 0.5) * 0.5 - 0.5 = (dy - 0.5) * 0.5.
        let sy_num = dy as isize * 2 - 1;
        let y0 = (sy_num.div_euclid(4)).clamp(0, max_y as isize) as usize;
        let y1 = (y0 + 1).min(max_y);
        let wy1 = if sy_num < 0 || y0 == y1 {
            0u32
        } else {
            (sy_num.rem_euclid(4)) as u32
        };
        let wy0 = 4 - wy1;
        let row0 = y0 * sw * 4;
        let row1 = y1 * sw * 4;
        let dst_row = dy * dw * 4;

        for dx in 0..dw {
            let sx_num = dx as isize * 2 - 1;
            let x0 = (sx_num.div_euclid(4)).clamp(0, max_x as isize) as usize;
            let x1 = (x0 + 1).min(max_x);
            let wx1 = if sx_num < 0 || x0 == x1 {
                0u32
            } else {
                (sx_num.rem_euclid(4)) as u32
            };
            let wx0 = 4 - wx1;

            let i00 = row0 + x0 * 4;
            let i10 = row0 + x1 * 4;
            let i01 = row1 + x0 * 4;
            let i11 = row1 + x1 * 4;
            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;
            let out_i = dst_row + dx * 4;
            for c in 0..4 {
                let sum = u32::from(src[i00 + c]) * w00
                    + u32::from(src[i10 + c]) * w10
                    + u32::from(src[i01 + c]) * w01
                    + u32::from(src[i11 + c]) * w11
                    + 8;
                dst[out_i + c] = (sum >> 4) as u8;
            }
        }
    }
    Ok((dst_w, dst_h, dst))
}

/// Composite a captured `width × height` sRGB RGBA8 viewport according to
/// `spec.layout` and `spec.scale_factor` off the UI thread, returning
/// `(out_width, out_height, rgba)`:
///
/// - [`ExportMapLayout::ViewportOverlay`] composites translucent corner badges
///   directly onto `pixels` in place (or onto the 2× print buffer when
///   `Print2x` is selected).
/// - [`ExportMapLayout::PrintableTemplate`] allocates a framed canvas obeying
///   `MAX_PNG_ENCODE_SIDE` (`16_384`) and `MAX_PNG_ENCODE_BYTES` (`256 MiB` /
///   `64 MiPx`), blits `pixels` 1:1 (preserving exact `m_per_pt` scale-bar
///   geometry), drops `pixels` immediately after blitting, and paints the
///   non-overlapping title/provenance header, North arrow, legend, bounded KPI
///   table (`dejavu::sans_mono::regular()`), scale bar, and CRS badge.
pub(crate) fn composite_cartographic_export(
    width: u32,
    height: u32,
    mut pixels: Vec<u8>,
    spec: &CartographicOverlaySpec,
) -> Result<(u32, u32, Vec<u8>), String> {
    let expected_src = validate_png_canvas_bounds(width, height)?;
    if pixels.len() != expected_src {
        return Err(format!(
            "captured RGBA8 buffer length {} does not match {width}x{height}x4 ({expected_src})",
            pixels.len()
        ));
    }

    let mut scaled_spec_owned;
    let (width, height, effective_spec) = if spec.scale_factor == ExportScaleFactor::Print2x {
        let (sw, sh, upscaled) = upscale_rgba8_2x(width, height, &pixels)?;
        pixels = upscaled;
        scaled_spec_owned = spec.clone();
        let base_ppp = if spec.pixels_per_point.is_finite() && spec.pixels_per_point > 0.0 {
            spec.pixels_per_point
        } else {
            1.0
        };
        let (eff_ppp, eff_m_per_pt) =
            resolve_effective_ppp_and_m_per_pt(base_ppp * 2.0, spec.m_per_pt);
        scaled_spec_owned.pixels_per_point = eff_ppp;
        scaled_spec_owned.m_per_pt = eff_m_per_pt;
        (sw, sh, &scaled_spec_owned)
    } else {
        (width, height, spec)
    };

    match effective_spec.layout {
        ExportMapLayout::ViewportOverlay => {
            composite_cartographic_overlays(width, height, &mut pixels, effective_spec);
            Ok((width, height, pixels))
        }
        ExportMapLayout::PrintableTemplate => {
            let plan = plan_template_layout(width, height, effective_spec)?;
            let out_bytes = validate_png_canvas_bounds(plan.out_width, plan.out_height)?;
            let sans = DejaVuRasterizer::with_fallback(effective_spec.fallback_font.clone());

            // Composite projected vector labels & active swipe divider onto the
            // exact `width × height` captured viewport buffer BEFORE 1:1 blitting
            // so `Canvas::blend_px` hard-clips every pixel to the map frame.
            if (!effective_spec.vector_labels.is_empty() || effective_spec.swipe_divider.is_some())
                && let Some(ref sans) = sans
                && let Some(mut vp_canvas) = Canvas::new(width, height, &mut pixels)
            {
                let vp_metrics =
                    OverlayMetrics::from_canvas(width, height, effective_spec.pixels_per_point);
                composite_map_viewport_annotations(
                    &mut vp_canvas,
                    sans,
                    effective_spec,
                    &vp_metrics,
                );
            }

            let mut out_rgba = vec![0u8; out_bytes];
            for px in out_rgba.as_chunks_mut::<4>().0 {
                px.copy_from_slice(&SHEET_BG);
            }

            {
                let mut canvas = Canvas::new(plan.out_width, plan.out_height, &mut out_rgba)
                    .ok_or_else(|| "failed to initialize printable template canvas".to_owned())?;
                canvas.blit_rgba_1to1(plan.map_rect.x, plan.map_rect.y, width, height, &pixels);
                // Release the raw captured viewport buffer immediately after 1:1 blit.
                drop(pixels);

                let m = OverlayMetrics::from_canvas(
                    plan.out_width,
                    plan.out_height,
                    effective_spec.pixels_per_point,
                );
                canvas.stroke_rect(
                    plan.map_rect.x - m.border_t,
                    plan.map_rect.y - m.border_t,
                    plan.map_rect.w + m.border_t * 2,
                    plan.map_rect.h + m.border_t * 2,
                    m.border_t,
                    BORDER_FRAME,
                );

                if let Some(sans) = sans {
                    let mono =
                        DejaVuRasterizer::mono_with_fallback(effective_spec.fallback_font.clone());
                    let mono_ref = mono.as_ref().unwrap_or(&sans);

                    if let Some(rect) = plan.header_rect {
                        draw_template_header(&mut canvas, &sans, rect, effective_spec, &m);
                    }
                    if let Some(rect) = plan.north_arrow_rect {
                        let radius = (rect.w.min(rect.h) as f32) * 0.46;
                        let cx = rect.x as f32 + (rect.w as f32) * 0.5;
                        let cy = rect.y as f32 + (rect.h as f32) * 0.5;
                        draw_north_arrow_at(
                            &mut canvas,
                            &sans,
                            [cx, cy],
                            radius,
                            effective_spec.heading_deg,
                            &m,
                            CardPalette {
                                bg: PANEL_BG,
                                border: BORDER_FRAME,
                            },
                        );
                    }
                    if let (Some(rect), Some(legend)) =
                        (plan.legend_rect, effective_legend(effective_spec))
                    {
                        draw_template_legend(&mut canvas, &sans, rect, legend, &m);
                    }
                    if let (Some(rect), Some(kpi)) =
                        (plan.kpi_table_rect, effective_kpi_table(effective_spec))
                    {
                        let _ =
                            draw_template_kpi_table(&mut canvas, &sans, mono_ref, rect, kpi, &m);
                    }
                    if let (Some(rect), Some((label, bar_w_px))) =
                        (plan.scale_bar_rect, plan.scale_bar_label.as_ref())
                    {
                        draw_scale_bar_in_rect(
                            &mut canvas,
                            &sans,
                            rect,
                            label,
                            *bar_w_px,
                            &m,
                            CardPalette {
                                bg: PANEL_BG,
                                border: BORDER_FRAME,
                            },
                        );
                    }
                    if let Some(rect) = plan.crs_badge_rect {
                        draw_template_crs_badge(&mut canvas, &sans, rect, &effective_spec.crs, &m);
                    }
                }
            }

            Ok((plan.out_width, plan.out_height, out_rgba))
        }
    }
}

#[cfg(test)]
#[path = "png_tests.rs"]
mod tests;
