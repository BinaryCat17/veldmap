//! Pure-Rust off-UI-thread CPU TrueType glyph rasterizer over bundled
//! `dejavu::sans::regular()` using `skrifa` (`MIT OR Apache-2.0`, already
//! present in `Cargo.lock` via `epaint`) with exact analytic anti-aliased
//! non-zero winding scanline coverage.

use std::sync::Arc;

use skrifa::charmap::Charmap;
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, GlyphId, MetadataProvider};

/// Measured pixel bounds and vertical metrics for a single-line text run.
#[derive(Clone, Copy, Debug)]
pub(super) struct TextMetrics {
    pub(super) width_px: i32,
    pub(super) ascent_px: f32,
    pub(super) line_height_px: i32,
}

/// CPU TrueType text rasterizer backed by bundled `dejavu::sans::regular()` or
/// `dejavu::sans_mono::regular()`, with optional user-supplied `.ttf`/`.otf`/
/// `.ttc` fallback bytes for CJK / Indic glyphs missing from DejaVu.
pub(super) struct DejaVuRasterizer {
    font: FontRef<'static>,
    fallback: Option<Arc<[u8]>>,
}

impl DejaVuRasterizer {
    /// Load bundled `dejavu::sans::regular()` with no user fallback font.
    #[cfg(test)]
    pub(super) fn new() -> Option<Self> {
        Self::with_fallback(None)
    }

    /// Load bundled `dejavu::sans::regular()` with an optional user fallback font.
    pub(super) fn with_fallback(fallback: Option<Arc<[u8]>>) -> Option<Self> {
        let font = FontRef::new(dejavu::sans::regular()).ok()?;
        Some(Self { font, fallback })
    }

    /// Load bundled `dejavu::sans_mono::regular()` for aligned KPI numerals.
    #[cfg(test)]
    pub(super) fn mono() -> Option<Self> {
        Self::mono_with_fallback(None)
    }

    /// Load bundled `dejavu::sans_mono::regular()` with an optional user fallback font.
    pub(super) fn mono_with_fallback(fallback: Option<Arc<[u8]>>) -> Option<Self> {
        let font = FontRef::new(dejavu::sans_mono::regular()).ok()?;
        Some(Self { font, fallback })
    }

    fn fallback_font(&self) -> Option<FontRef<'_>> {
        self.fallback
            .as_deref()
            .and_then(|bytes| FontRef::from_index(bytes, 0).ok())
    }

    #[inline]
    fn resolve_glyph_for_char(
        primary_charmap: &Charmap<'_>,
        fallback_charmap: Option<&Charmap<'_>>,
        ch: char,
    ) -> Option<(bool, GlyphId)> {
        if ch.is_control() {
            return None;
        }
        if let Some(gid) = primary_charmap.map(ch)
            && gid != GlyphId::NOTDEF
        {
            return Some((false, gid));
        }
        if let Some(fb_map) = fallback_charmap
            && let Some(gid) = fb_map.map(ch)
            && gid != GlyphId::NOTDEF
        {
            return Some((true, gid));
        }
        Some((false, GlyphId::NOTDEF))
    }

    /// Measure pixel width and vertical line metrics for `text` at `font_px`.
    pub(super) fn measure(&self, text: &str, font_px: f32) -> TextMetrics {
        let size = Size::new(font_px.max(4.0));
        let loc = LocationRef::default();
        let metrics = self.font.metrics(size, loc);
        let charmap = self.font.charmap();
        let glyph_metrics = self.font.glyph_metrics(size, loc);
        let fb_font = self.fallback_font();
        let fb_charmap = fb_font.as_ref().map(MetadataProvider::charmap);
        let fb_glyph_metrics = fb_font.as_ref().map(|f| f.glyph_metrics(size, loc));

        let mut width = 0.0_f32;
        for ch in text.chars() {
            if let Some((use_fb, gid)) =
                Self::resolve_glyph_for_char(&charmap, fb_charmap.as_ref(), ch)
            {
                let adv = if use_fb {
                    fb_glyph_metrics
                        .as_ref()
                        .and_then(|gm| gm.advance_width(gid))
                } else {
                    glyph_metrics.advance_width(gid)
                };
                if let Some(adv) = adv {
                    width += adv;
                }
            }
        }
        let ascent_px = metrics.ascent.max(font_px * 0.75);
        let descent_px = (-metrics.descent).max(font_px * 0.2);
        TextMetrics {
            width_px: width.ceil().max(0.0) as i32,
            ascent_px,
            line_height_px: (ascent_px + descent_px).ceil().max(1.0) as i32,
        }
    }

    /// Clip `text` so its rendered width fits strictly within `max_width_px`,
    /// appending `"…"` when truncated.
    pub(super) fn clip_to_width(&self, text: &str, font_px: f32, max_width_px: i32) -> String {
        if max_width_px <= 0 {
            return String::new();
        }
        if self.measure(text, font_px).width_px <= max_width_px {
            return text.to_owned();
        }
        let size = Size::new(font_px.max(4.0));
        let loc = LocationRef::default();
        let charmap = self.font.charmap();
        let glyph_metrics = self.font.glyph_metrics(size, loc);
        let fb_font = self.fallback_font();
        let fb_charmap = fb_font.as_ref().map(MetadataProvider::charmap);
        let fb_glyph_metrics = fb_font.as_ref().map(|f| f.glyph_metrics(size, loc));

        let ellipsis_w = Self::resolve_glyph_for_char(&charmap, fb_charmap.as_ref(), '…')
            .and_then(|(use_fb, gid)| {
                if use_fb {
                    fb_glyph_metrics
                        .as_ref()
                        .and_then(|gm| gm.advance_width(gid))
                } else {
                    glyph_metrics.advance_width(gid)
                }
            })
            .unwrap_or(font_px * 0.6);
        if ellipsis_w.ceil() as i32 > max_width_px {
            return String::new();
        }

        let mut out = String::new();
        let mut acc = 0.0_f32;
        for ch in text.chars() {
            let adv = Self::resolve_glyph_for_char(&charmap, fb_charmap.as_ref(), ch)
                .and_then(|(use_fb, gid)| {
                    if use_fb {
                        fb_glyph_metrics
                            .as_ref()
                            .and_then(|gm| gm.advance_width(gid))
                    } else {
                        glyph_metrics.advance_width(gid)
                    }
                })
                .unwrap_or(0.0);
            if (acc + adv + ellipsis_w).ceil() as i32 > max_width_px {
                break;
            }
            out.push(ch);
            acc += adv;
        }
        out.push('…');
        out
    }

    /// Return `true` when at least one character in `text` maps to a non-empty
    /// outline glyph in DejaVu or the optional user fallback font.
    pub(super) fn has_renderable_glyph(&self, text: &str, font_px: f32) -> bool {
        let size = Size::new(font_px.max(4.0));
        let loc = LocationRef::default();
        let charmap = self.font.charmap();
        let outlines = self.font.outline_glyphs();
        let fb_font = self.fallback_font();
        let fb_charmap = fb_font.as_ref().map(MetadataProvider::charmap);
        let fb_outlines = fb_font.as_ref().map(MetadataProvider::outline_glyphs);

        text.chars().any(|ch| {
            if ch.is_whitespace() {
                return false;
            }
            let check = |og: skrifa::OutlineGlyph<'_>| {
                let mut probe = NonEmptyPen::default();
                let _ = og.draw(DrawSettings::unhinted(size, loc), &mut probe);
                probe.has_segments
            };
            if charmap
                .map(ch)
                .filter(|&gid| gid != GlyphId::NOTDEF)
                .and_then(|gid| outlines.get(gid))
                .is_some_and(check)
            {
                return true;
            }
            fb_charmap
                .as_ref()
                .and_then(|cm| cm.map(ch))
                .filter(|&gid| gid != GlyphId::NOTDEF)
                .and_then(|gid| fb_outlines.as_ref().and_then(|ol| ol.get(gid)))
                .is_some_and(check)
        })
    }

    /// Rasterize `text` with top-left bounding box `(x0, y0)` at `font_px`
    /// using analytic anti-aliased scanline coverage, invoking `blend(x, y,
    /// coverage)` for each covered pixel.
    pub(super) fn draw_text(
        &self,
        x0: i32,
        y0: i32,
        text: &str,
        font_px: f32,
        mut blend: impl FnMut(i32, i32, f32),
    ) {
        let size = Size::new(font_px.max(4.0));
        let loc = LocationRef::default();
        let metrics = self.font.metrics(size, loc);
        let ascent = metrics.ascent.max(font_px * 0.75);
        let baseline_y = y0 as f32 + ascent;
        let charmap = self.font.charmap();
        let glyph_metrics = self.font.glyph_metrics(size, loc);
        let outlines = self.font.outline_glyphs();
        let fb_font = self.fallback_font();
        let fb_charmap = fb_font.as_ref().map(MetadataProvider::charmap);
        let fb_glyph_metrics = fb_font.as_ref().map(|f| f.glyph_metrics(size, loc));
        let fb_outlines = fb_font.as_ref().map(MetadataProvider::outline_glyphs);

        let mut cursor_x = x0 as f32;
        let mut pen = FlattenPen::new();

        for ch in text.chars() {
            let Some((use_fb, gid)) =
                Self::resolve_glyph_for_char(&charmap, fb_charmap.as_ref(), ch)
            else {
                continue;
            };
            let (adv, outline) = if use_fb {
                (
                    fb_glyph_metrics
                        .as_ref()
                        .and_then(|gm| gm.advance_width(gid))
                        .unwrap_or(0.0),
                    fb_outlines.as_ref().and_then(|ol| ol.get(gid)),
                )
            } else {
                (
                    glyph_metrics.advance_width(gid).unwrap_or(0.0),
                    outlines.get(gid),
                )
            };
            if let Some(outline) = outline {
                pen.reset(cursor_x, baseline_y);
                if outline
                    .draw(DrawSettings::unhinted(size, loc), &mut pen)
                    .is_ok()
                {
                    pen.close();
                    if !pen.edges.is_empty() {
                        rasterize_edges(&pen.edges, &mut blend);
                    }
                }
            }
            cursor_x += adv;
        }
    }
}

#[derive(Default)]
struct NonEmptyPen {
    has_segments: bool,
}

impl OutlinePen for NonEmptyPen {
    fn move_to(&mut self, _x: f32, _y: f32) {}
    fn line_to(&mut self, _x: f32, _y: f32) {
        self.has_segments = true;
    }
    fn quad_to(&mut self, _cx0: f32, _cy0: f32, _x: f32, _y: f32) {
        self.has_segments = true;
    }
    fn curve_to(&mut self, _cx0: f32, _cy0: f32, _cx1: f32, _cy1: f32, _x: f32, _y: f32) {
        self.has_segments = true;
    }
    fn close(&mut self) {}
}

#[derive(Clone, Copy)]
struct Edge {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

/// Flattens TrueType Y-up outline curves into Y-down screen-space line
/// segments suitable for analytic scanline rasterization.
struct FlattenPen {
    origin_x: f32,
    baseline_y: f32,
    cur: [f32; 2],
    contour_start: [f32; 2],
    has_contour: bool,
    edges: Vec<Edge>,
}

impl FlattenPen {
    fn new() -> Self {
        Self {
            origin_x: 0.0,
            baseline_y: 0.0,
            cur: [0.0, 0.0],
            contour_start: [0.0, 0.0],
            has_contour: false,
            edges: Vec::with_capacity(64),
        }
    }

    fn reset(&mut self, origin_x: f32, baseline_y: f32) {
        self.origin_x = origin_x;
        self.baseline_y = baseline_y;
        self.has_contour = false;
        self.edges.clear();
    }

    #[inline]
    fn to_screen(&self, x: f32, y: f32) -> [f32; 2] {
        [self.origin_x + x, self.baseline_y - y]
    }

    fn push_seg(&mut self, a: [f32; 2], b: [f32; 2]) {
        if (b[1] - a[1]).abs() > 1e-6 {
            self.edges.push(Edge {
                x0: a[0],
                y0: a[1],
                x1: b[0],
                y1: b[1],
            });
        }
    }
}

impl OutlinePen for FlattenPen {
    fn move_to(&mut self, x: f32, y: f32) {
        if self.has_contour {
            self.push_seg(self.cur, self.contour_start);
        }
        let p = self.to_screen(x, y);
        self.cur = p;
        self.contour_start = p;
        self.has_contour = true;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.to_screen(x, y);
        self.push_seg(self.cur, p);
        self.cur = p;
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        let p0 = self.cur;
        let p1 = self.to_screen(cx0, cy0);
        let p2 = self.to_screen(x, y);
        // Flatness bound (midpoint deviation <= 0.15 px).
        let dev_x = p0[0] - 2.0 * p1[0] + p2[0];
        let dev_y = p0[1] - 2.0 * p1[1] + p2[1];
        let dev = (dev_x * dev_x + dev_y * dev_y).sqrt() * 0.25;
        let steps = (dev / 0.15).sqrt().ceil().clamp(1.0, 32.0) as u32;
        let mut prev = p0;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let u = 1.0 - t;
            let next = [
                u * u * p0[0] + 2.0 * u * t * p1[0] + t * t * p2[0],
                u * u * p0[1] + 2.0 * u * t * p1[1] + t * t * p2[1],
            ];
            self.push_seg(prev, next);
            prev = next;
        }
        self.cur = p2;
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        let p0 = self.cur;
        let p1 = self.to_screen(cx0, cy0);
        let p2 = self.to_screen(cx1, cy1);
        let p3 = self.to_screen(x, y);
        let d1x = p0[0] - 2.0 * p1[0] + p2[0];
        let d1y = p0[1] - 2.0 * p1[1] + p2[1];
        let d2x = p1[0] - 2.0 * p2[0] + p3[0];
        let d2y = p1[1] - 2.0 * p2[1] + p3[1];
        let dev = (d1x * d1x + d1y * d1y).max(d2x * d2x + d2y * d2y).sqrt() * 0.75;
        let steps = (dev / 0.15).sqrt().ceil().clamp(1.0, 48.0) as u32;
        let mut prev = p0;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let u = 1.0 - t;
            let next = [
                u * u * u * p0[0]
                    + 3.0 * u * u * t * p1[0]
                    + 3.0 * u * t * t * p2[0]
                    + t * t * t * p3[0],
                u * u * u * p0[1]
                    + 3.0 * u * u * t * p1[1]
                    + 3.0 * u * t * t * p2[1]
                    + t * t * t * p3[1],
            ];
            self.push_seg(prev, next);
            prev = next;
        }
        self.cur = p3;
    }

    fn close(&mut self) {
        if self.has_contour {
            self.push_seg(self.cur, self.contour_start);
            self.cur = self.contour_start;
            self.has_contour = false;
        }
    }
}

/// Analytic non-zero-winding scanline coverage rasterizer over flattened edges.
fn rasterize_edges(edges: &[Edge], blend: &mut impl FnMut(i32, i32, f32)) {
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for e in edges {
        min_x = min_x.min(e.x0).min(e.x1);
        max_x = max_x.max(e.x0).max(e.x1);
        min_y = min_y.min(e.y0).min(e.y1);
        max_y = max_y.max(e.y0).max(e.y1);
    }
    if !min_x.is_finite() || !min_y.is_finite() {
        return;
    }
    let ix0 = min_x.floor() as i32;
    let ix1 = max_x.ceil() as i32;
    let iy0 = min_y.floor() as i32;
    let iy1 = max_y.ceil() as i32;
    let width = ix1.saturating_sub(ix0).max(0) as usize;
    let height = iy1.saturating_sub(iy0).max(0) as usize;
    if width == 0 || height == 0 || width > 2048 || height > 2048 {
        return;
    }

    // Prefix-sum delta buffer: `accum[row * stride + col]` accumulates
    // trapezoidal coverage deltas; horizontal prefix sum yields signed winding.
    let stride = width + 1;
    let mut accum = vec![0.0_f32; height * stride];

    for e in edges {
        let (x0, y0, x1, y1, dir) = if e.y1 > e.y0 {
            (e.x0, e.y0, e.x1, e.y1, 1.0_f32)
        } else {
            (e.x1, e.y1, e.x0, e.y0, -1.0_f32)
        };
        let dy_total = y1 - y0;
        if dy_total < 1e-6 {
            continue;
        }
        let inv_dy = 1.0 / dy_total;
        let dx_per_y = (x1 - x0) * inv_dy;

        let row_start = (y0.floor() as i32).max(iy0);
        let row_end = ((y1.ceil() as i32) - 1).min(iy1 - 1);

        for row in row_start..=row_end {
            let sy0 = y0.max(row as f32);
            let sy1 = y1.min((row + 1) as f32);
            let sdy = sy1 - sy0;
            if sdy <= 1e-6 {
                continue;
            }
            let sx0 = x0 + (sy0 - y0) * dx_per_y;
            let sx1 = x0 + (sy1 - y0) * dx_per_y;
            let row_off = (row - iy0) as usize * stride;
            accumulate_scanline_segment(
                &mut accum[row_off..row_off + stride],
                ix0,
                width,
                sx0,
                sx1,
                sdy * dir,
            );
        }
    }

    for r in 0..height {
        let row_off = r * stride;
        let py = iy0 + r as i32;
        let mut winding = 0.0_f32;
        for c in 0..width {
            winding += accum[row_off + c];
            let cov = winding.abs().clamp(0.0, 1.0);
            if cov > (0.5 / 255.0) {
                blend(ix0 + c as i32, py, cov);
            }
        }
    }
}

/// Split a single scanline segment `(sx0..sx1)` across integer pixel column
/// boundaries and accumulate exact trapezoidal signed coverage deltas.
fn accumulate_scanline_segment(
    row: &mut [f32],
    ix0: i32,
    width: usize,
    sx0: f32,
    sx1: f32,
    signed_dy: f32,
) {
    let (xa, xb) = if sx0 <= sx1 { (sx0, sx1) } else { (sx1, sx0) };
    let dx = xb - xa;
    let c0 = xa.floor() as i32;
    let c1 = xb.floor() as i32;

    if c0 == c1 || dx < 1e-6 {
        let avg_x = 0.5 * (xa + xb);
        add_cell_delta(row, ix0, width, c0, avg_x - c0 as f32, signed_dy);
        return;
    }

    let inv_dx = 1.0 / dx;
    let mut cur_x = xa;
    let mut col = c0;
    while col <= c1 {
        let next_x = ((col + 1) as f32).min(xb);
        let seg_dx = next_x - cur_x;
        if seg_dx > 1e-6 {
            let frac_dy = signed_dy * (seg_dx * inv_dx);
            let avg_x = 0.5 * (cur_x + next_x);
            add_cell_delta(row, ix0, width, col, avg_x - col as f32, frac_dy);
        }
        cur_x = next_x;
        col += 1;
    }
}

#[inline]
fn add_cell_delta(row: &mut [f32], ix0: i32, width: usize, col: i32, local_x: f32, signed_dy: f32) {
    let rel = col - ix0;
    if rel < 0 {
        row[0] += signed_dy;
    } else if (rel as usize) < width {
        let u = rel as usize;
        let clamped_x = local_x.clamp(0.0, 1.0);
        row[u] += signed_dy * (1.0 - clamped_x);
        row[u + 1] += signed_dy * clamped_x;
    }
}
