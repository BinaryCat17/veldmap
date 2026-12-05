//! Slim `24 pt` bottom GIS status bar displaying cursor geodetic coordinates &
//! compact MGRS, zoom-invariant native overlay pixel readouts, camera center,
//! altitude, heading, viewport GSD, native source pixel size (with plain-English
//! hover tooltips), compact clickable `© Credits` attribution popover, and ONE
//! unified `[Online / Metered / Offline ▴]` Network pill housing streaming
//! activity, session MB, Metered pause, and Offline mode.

use eframe::egui;
use veldmap_core::geo::Camera;

use crate::basemap::BasemapStatusSnapshot;
use crate::format::{self, format_bytes};
use crate::layers::{BandChannelSample, BandMathReadout, CursorReadout, CursorReadoutValue};
use crate::storage::settings::BasemapSelection;

use super::theme;
use super::widgets::{compact_button, section_header, small_mono};
use super::{BADGE_RECIPE_COLOR, ERROR_TEXT_COLOR, WARN_TEXT_COLOR};

const STATUS_MONO_PT: f32 = 10.5;
const NETWORK_POPOVER_WIDTH_PT: f32 = 248.0;
const CREDITS_POPOVER_WIDTH_PT: f32 = 320.0;
const BASEMAP_POPOVER_WIDTH_PT: f32 = 276.0;

/// User intent emitted by the bottom GIS status bar (unified Network pill and
/// collapsed-Layers basemap switcher).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusBarAction {
    SetOfflineMode(bool),
    SetAutoStreamPaused(bool),
    RetryLive,
    SelectBasemap(BasemapSelection),
    ConfigureCustomXyz,
}

/// Unified breakdown of all active remote/HTTP operations across VeldMap for
/// the bottom-right `Online (N) ▴` status-bar pill and its popover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NetworkActivityBreakdown {
    pub(crate) basemap: usize,
    pub(crate) catalog_mosaic: usize,
    pub(crate) dem_mosaic: usize,
    pub(crate) other_remote: usize,
}

impl NetworkActivityBreakdown {
    pub(crate) const fn total(self) -> usize {
        self.basemap
            .saturating_add(self.catalog_mosaic)
            .saturating_add(self.dem_mosaic)
            .saturating_add(self.other_remote)
    }
}

/// Read-only inputs rendered by the bottom GIS status bar.
#[derive(Clone, Copy)]
pub(crate) struct StatusBarInputs<'a> {
    pub(crate) cursor_geo: Option<(f64, f64)>,
    pub(crate) cursor_readout: Option<&'a CursorReadout>,
    pub(crate) topmost_source_px: Option<(f64, f64)>,
    pub(crate) camera: &'a Camera,
    pub(crate) viewport_height_px: f64,
    pub(crate) status_notice: Option<&'a str>,
    pub(crate) offline_mode: bool,
    pub(crate) offline_locked: bool,
    pub(crate) auto_stream_paused: bool,
    pub(crate) received_bytes: u64,
    pub(crate) network_activity: NetworkActivityBreakdown,
    pub(crate) layers_open: bool,
    pub(crate) active_basemap: BasemapSelection,
    pub(crate) custom_xyz_configured: bool,
    pub(crate) active_basemap_live: bool,
    pub(crate) basemap_status: &'a BasemapStatusSnapshot,
    pub(crate) basemap_attribution: Option<&'a str>,
    /// Loopback endpoint label (e.g. `"127.0.0.1:54321"`) when the opt-in
    /// dev-remote bridge is active; `None` in normal production runs.
    pub(crate) dev_remote_endpoint: Option<&'a str>,
    /// Live bounding rect of the contextual bottom-center Timeline pill, used
    /// so the `Online ▴` Network popover clears `timeline_rect.top() - 8 pt`.
    pub(crate) timeline_rect: Option<egui::Rect>,
}

fn format_unit_suffix(units: Option<&str>) -> String {
    units.map(|u| format!(" {u}")).unwrap_or_default()
}

pub(super) fn format_band_channel_sample(sample: BandChannelSample) -> String {
    match sample {
        BandChannelSample::Value(v) => format::format_scalar(v),
        BandChannelSample::Nodata => "nodata".to_owned(),
        BandChannelSample::Unavailable => "n/a".to_owned(),
    }
}

fn format_pixel_suffix(pixel: Option<(u32, u32)>) -> String {
    match pixel {
        Some((x, y)) => format!(" @ ({x},{y})"),
        None => String::new(),
    }
}

pub(crate) fn friendly_qa_reason(qa_label: Option<&str>, qa_value: Option<u32>) -> Option<String> {
    if let Some(raw_name) = qa_label.map(str::trim).filter(|s| !s.is_empty()) {
        let concise = match raw_name {
            "No Data" => "No data",
            "Cloud Shadows" => "Cloud shadow",
            "Cloud High Prob." | "Cloud Medium Prob." => "Cloud",
            "Thin Cirrus" => "Thin cirrus",
            "Saturated / Defective" => "Saturated",
            "Dark Area / Cast Shadows" => "Cast shadow",
            other => other,
        };
        return Some(concise.to_owned());
    }
    qa_value.map(|val| format!("QA {val}"))
}

fn format_band_math_readout(readout: &CursorReadout, bm: &BandMathReadout) -> (String, String) {
    let detailed_channels = bm
        .channels
        .iter()
        .map(|(lbl, sample)| format!("{lbl}: {}", format_band_channel_sample(*sample)))
        .collect::<Vec<_>>()
        .join(", ");
    let is_dilated_edge =
        bm.qa_masked && bm.qa_masked_by.is_some() && bm.qa_masked_by != bm.qa_value;
    let detailed_qa = match bm.qa_value {
        Some(val) => {
            let mut base = match &bm.qa_label {
                Some(name) => format!("\nQA {val}: {name}"),
                None => format!("\nQA {val}"),
            };
            if is_dilated_edge && let Some(trigger_val) = bm.qa_masked_by {
                let trigger_name = bm
                    .qa_masked_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("QA {trigger_val}"));
                base.push_str(&format!(" · masked by {trigger_name} edge"));
            }
            base
        }
        None => String::new(),
    };
    let hover_extra = format!(
        "{detailed_channels}{detailed_qa}{}",
        format_pixel_suffix(readout.pixel)
    );

    let reason = friendly_qa_reason(bm.qa_label.as_deref(), bm.qa_value);
    if bm.qa_masked {
        let masked_reason = if is_dilated_edge {
            friendly_qa_reason(bm.qa_masked_label.as_deref(), bm.qa_masked_by)
                .map(|trigger| format!("{trigger} edge"))
                .or(reason)
        } else {
            reason
        };
        let masked_str = match masked_reason {
            Some(r) => format!("Masked ({r})"),
            None => "Masked".to_owned(),
        };
        let main_str = if bm.is_scalar {
            match bm.computed {
                Some(v) => {
                    let unit = format_unit_suffix(readout.units.as_deref());
                    format!(
                        "{}: {}{unit} · {masked_str}",
                        bm.formula_label,
                        format::format_scalar(v)
                    )
                }
                None => format!("{}: {masked_str}", bm.formula_label),
            }
        } else {
            let all_missing = bm.channels.iter().all(|(_, s)| {
                matches!(
                    s,
                    BandChannelSample::Nodata | BandChannelSample::Unavailable
                )
            });
            if all_missing {
                format!("{}: {masked_str}", bm.formula_label)
            } else {
                let compact_vals = bm
                    .channels
                    .iter()
                    .map(|(_, sample)| format_band_channel_sample(*sample))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}: ({compact_vals}) · {masked_str}", bm.formula_label)
            }
        };
        return (main_str, hover_extra);
    }

    let short_qa = reason.map(|r| format!(" · {r}")).unwrap_or_default();
    let main_str = if bm.is_scalar {
        match bm.computed {
            Some(v) => {
                let unit = format_unit_suffix(readout.units.as_deref());
                format!(
                    "{}: {}{unit}{short_qa}",
                    bm.formula_label,
                    format::format_scalar(v)
                )
            }
            None => {
                // Suppress QA class suffix whenever the primary scalar readout
                // is unavailable or nodata (never emit "NDVI: n/a · Vegetation").
                let missing = if bm
                    .channels
                    .iter()
                    .any(|(_, s)| matches!(s, BandChannelSample::Unavailable))
                {
                    "—"
                } else {
                    "nodata"
                };
                format!("{}: {missing}", bm.formula_label)
            }
        }
    } else {
        let has_any_value = bm
            .channels
            .iter()
            .any(|(_, s)| matches!(s, BandChannelSample::Value(_)));
        let any_unavailable = bm
            .channels
            .iter()
            .any(|(_, s)| matches!(s, BandChannelSample::Unavailable));
        if !has_any_value && any_unavailable {
            format!("{}: —", bm.formula_label)
        } else if !has_any_value {
            format!("{}: nodata", bm.formula_label)
        } else {
            let compact_vals = bm
                .channels
                .iter()
                .map(|(_, sample)| format_band_channel_sample(*sample))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}: ({compact_vals}){short_qa}", bm.formula_label)
        }
    };
    (main_str, hover_extra)
}

/// Format one epoch's sample ([`crate::layers::DiffEpochSample`]) for a
/// temporal-diff readout.
pub(crate) fn format_diff_epoch_sample(s: crate::layers::DiffEpochSample) -> String {
    match s {
        crate::layers::DiffEpochSample::Value(x) => format::format_scalar(x),
        crate::layers::DiffEpochSample::Masked => "masked".to_owned(),
        crate::layers::DiffEpochSample::Nodata => "nodata".to_owned(),
        crate::layers::DiffEpochSample::Unavailable => "n/a".to_owned(),
    }
}

/// Format a zoom-invariant [`CursorReadout`] into `(status_text, tooltip_text)`
/// for the single-line GIS status bar (`show_remote_cache_hint = true`) or the
/// Click-to-Inspect popover (`show_remote_cache_hint = false`).
pub(crate) fn format_cursor_readout(
    readout: &CursorReadout,
    show_remote_cache_hint: bool,
) -> (String, String) {
    let mut hover_extra: Option<String> = None;
    let tip_px_suffix = format_pixel_suffix(readout.pixel);
    // Never display raw raster pixel coordinates `@ (col,row)` in the slim 24 pt
    // status bar (`show_remote_cache_hint == true`); keep them strictly in hover
    // tooltips and inside the detailed Click-to-Inspect `Point Readout` popover.
    let inline_px_suffix = if show_remote_cache_hint {
        String::new()
    } else {
        tip_px_suffix.clone()
    };
    let val_text = match &readout.value {
        CursorReadoutValue::Rgba([r, g, b, a]) => {
            if !tip_px_suffix.is_empty() && show_remote_cache_hint {
                hover_extra = Some(format!("Pixel{}", tip_px_suffix.trim_start_matches(" @")));
            }
            if *a == 255 {
                format!("RGB({r},{g},{b}){inline_px_suffix}")
            } else {
                format!("RGBA({r},{g},{b},{a}){inline_px_suffix}")
            }
        }
        CursorReadoutValue::Scalar { raw, physical } => {
            let unit = format_unit_suffix(readout.units.as_deref());
            let db_part = if readout.log10_db && *physical > 0.0 {
                format!(" ({:.2} dB)", 10.0 * physical.log10())
            } else {
                String::new()
            };
            let raw_part = if readout.has_affine_scaling {
                format!(" [raw {}]", format::format_scalar(*raw))
            } else {
                String::new()
            };
            if !tip_px_suffix.is_empty() && show_remote_cache_hint {
                hover_extra = Some(format!("Pixel{}", tip_px_suffix.trim_start_matches(" @")));
            }
            format!(
                "Val: {}{unit}{db_part}{raw_part}{inline_px_suffix}",
                format::format_scalar(*physical),
            )
        }
        CursorReadoutValue::Categorical {
            class_id,
            class_name,
        } => {
            if !tip_px_suffix.is_empty() && show_remote_cache_hint {
                hover_extra = Some(format!("Pixel{}", tip_px_suffix.trim_start_matches(" @")));
            }
            match class_name {
                Some(name) => format!("SCL {class_id}: {name}{inline_px_suffix}"),
                None => format!("Class {class_id}{inline_px_suffix}"),
            }
        }
        CursorReadoutValue::BandMath(bm) => {
            let (text, extra) = format_band_math_readout(readout, bm);
            hover_extra = Some(extra);
            text
        }
        CursorReadoutValue::TemporalDiff(td) => {
            hover_extra = Some(format!(
                "A ({}): {}\nB ({}): {}{tip_px_suffix}",
                td.label_a,
                format_diff_epoch_sample(td.sample_a),
                td.label_b,
                format_diff_epoch_sample(td.sample_b),
            ));
            let any_masked = matches!(td.sample_a, crate::layers::DiffEpochSample::Masked)
                || matches!(td.sample_b, crate::layers::DiffEpochSample::Masked);
            match td.delta {
                Some(d) => {
                    let sign = if d > 0.0 { "+" } else { "" };
                    let unit = format_unit_suffix(readout.units.as_deref());
                    format!(
                        "{}: {sign}{}{unit}",
                        td.formula_label,
                        format::format_scalar(d)
                    )
                }
                None if any_masked => format!("{}: Masked", td.formula_label),
                None if td.has_unavailable => format!("{}: —", td.formula_label),
                None => format!("{}: nodata", td.formula_label),
            }
        }
        CursorReadoutValue::Terrain {
            elevation,
            slope_deg,
            aspect_deg,
            vertical_label,
            ..
        } => {
            let vunit = format_unit_suffix(vertical_label.as_deref().or(readout.units.as_deref()));
            let elev_str = format!("{}{vunit}", format::format_scalar(*elevation));
            let slope_str = slope_deg
                .map(|s| format!(" · Slope {s:.1}°"))
                .unwrap_or_default();
            let aspect_str = match (slope_deg, aspect_deg) {
                (_, Some(a)) => {
                    let deg_rounded = (a.rem_euclid(360.0).round() as i32).rem_euclid(360);
                    format!(
                        " · Aspect {deg_rounded}° ({})",
                        veldmap_core::tile::aspect_compass_label(*a)
                    )
                }
                (Some(_), None) => " · Flat".to_owned(),
                (None, None) => String::new(),
            };
            hover_extra = Some(format!(
                "Elevation: {elev_str}{slope_str}{aspect_str}{tip_px_suffix}",
            ));
            format!("Elev: {elev_str}{slope_str}{aspect_str}")
        }
        CursorReadoutValue::Pending => {
            if show_remote_cache_hint {
                "…".to_owned()
            } else {
                format!("…{inline_px_suffix}")
            }
        }
        CursorReadoutValue::Nodata => {
            if !tip_px_suffix.is_empty() && show_remote_cache_hint {
                hover_extra = Some(format!("Pixel{}", tip_px_suffix.trim_start_matches(" @")));
            }
            format!("nodata{inline_px_suffix}")
        }
        CursorReadoutValue::Unavailable => {
            if !tip_px_suffix.is_empty() && show_remote_cache_hint {
                hover_extra = Some(format!("Pixel{}", tip_px_suffix.trim_start_matches(" @")));
            }
            if show_remote_cache_hint {
                "—".to_owned()
            } else {
                format!("n/a{inline_px_suffix}")
            }
        }
    };
    let remote_cache_hint = readout.is_remote
        && match &readout.value {
            CursorReadoutValue::Unavailable => true,
            CursorReadoutValue::BandMath(bm) => bm.has_unavailable,
            CursorReadoutValue::TemporalDiff(td) => td.has_unavailable,
            CursorReadoutValue::Terrain {
                has_unavailable, ..
            } => *has_unavailable,
            _ => false,
        };
    let mut tip = match hover_extra {
        Some(details) => format!(
            "Native base-resolution readout: {}\n{details}",
            readout.layer_name
        ),
        None => format!("Native base-resolution readout: {}", readout.layer_name),
    };
    if let Some(prov) = &readout.provenance {
        tip.push_str(&format!("\nScene: {}", prov.scene_id));
        let acq = prov.acquisition_utc.as_deref().unwrap_or(&prov.date_label);
        if !acq.is_empty() {
            tip.push_str(&format!("\nAcquired: {acq}"));
        }
        if let Some(mgrs) = &prov.mgrs_tile {
            tip.push_str(&format!(" · MGRS {mgrs}"));
        }
        if let Some(cc) = prov.cloud_cover {
            tip.push_str(&format!(" · Cloud {cc:.0}%"));
        }
    }
    if remote_cache_hint {
        if show_remote_cache_hint {
            tip.push_str(
                "\nRemote COG hover is cache-only: zoom in to load native-resolution tiles.",
            );
        } else {
            tip.push_str("\nRemote COG chunk read failed or timed out.");
        }
    }
    (val_text, tip)
}

fn status_mono(text: impl Into<String>, color: egui::Color32) -> egui::RichText {
    egui::RichText::new(text)
        .font(egui::FontId::monospace(STATUS_MONO_PT))
        .color(color)
}

fn render_readout_strip(ui: &mut egui::Ui, inputs: StatusBarInputs<'_>) {
    let StatusBarInputs {
        cursor_geo,
        cursor_readout,
        topmost_source_px,
        camera,
        viewport_height_px,
        ..
    } = inputs;

    let mono_font = egui::FontId::monospace(STATUS_MONO_PT);
    let measure = |text: &str| -> f32 {
        ui.painter()
            .layout_no_wrap(text.to_owned(), mono_font.clone(), theme::TEXT_PRIMARY)
            .size()
            .x
    };

    let (cursor_text, cursor_color) = match cursor_geo {
        Some((lat, lon)) => (
            format!(
                "Cursor: {} · {}",
                format::format_lat_lon(lat, lon),
                format::format_mgrs_compact(lat, lon)
            ),
            theme::TEXT_PRIMARY,
        ),
        None => ("Cursor: —".to_owned(), theme::TEXT_MUTED),
    };
    let readout_pair = cursor_readout
        .filter(|r| !matches!(r.value, CursorReadoutValue::Unavailable))
        .map(|r| format_cursor_readout(r, true));
    let (clat, clon) = camera.center();
    let center_text = format!("Center: {}", format::format_lat_lon(clat, clon));
    let alt_text = format!("Alt: {}", format::format_distance_m(camera.height_m()));
    let heading = camera.heading_deg();
    let hdg_text = (heading.abs() > 0.05).then(|| format!("Hdg: {heading:+.1}°"));
    let mpp = camera.metres_per_pixel(viewport_height_px);
    let gsd_text = format!("GSD: {}", format::format_resolution(mpp));
    let source_px = cursor_readout
        .and_then(|r| r.source_pixel_size_m)
        .or(topmost_source_px);
    let src_text =
        source_px.map(|(mx, my)| format!("Src: {}", format::format_source_pixel_size(mx, my)));

    let mut full_tip_parts = vec![center_text.clone(), alt_text.clone(), gsd_text.clone()];
    if let Some(ref h) = hdg_text {
        full_tip_parts.insert(2, h.clone());
    }
    if let Some(ref s) = src_text {
        full_tip_parts.push(s.clone());
    }
    let full_telemetry_tip = full_tip_parts.join(" · ");

    // Atomic priority shedding with a clean 12 pt gutter before the right zone
    // so NO telemetry token is ever clipped mid-word against `[REMOTE]` or `© Credits`.
    // Reserve a stable width floor for `Cursor:` + raster readout when deciding
    // whether secondary telemetry (`GSD:`, `Src:`, `Center:`) fits so `Center:`
    // never flickers in and out as cursor coordinates or raster values vary.
    let sep_w = ui.spacing().item_spacing.x * 3.0;
    const READOUT_STABLE_FLOOR_W: f32 = 180.0;
    let budget_w = (ui.available_width() - 12.0).max(0.0);
    let vp_w = ui.ctx().content_rect().width();

    let cursor_w = measure(&cursor_text);
    let cursor_stable_w = if cursor_geo.is_some() {
        cursor_w.max(measure(
            "Cursor: 88.88888° N, 188.88888° W · 37UEQ 8888 8888",
        ))
    } else {
        cursor_w
    };
    let mut used = cursor_w;
    let mut stable_used = cursor_stable_w;
    let show_readout = if let Some((ref val_text, _)) = readout_pair {
        let w = sep_w + measure(val_text);
        if used + w <= budget_w {
            used += w;
            stable_used += w.max(sep_w + READOUT_STABLE_FLOOR_W);
            true
        } else {
            false
        }
    } else {
        false
    };
    let show_alt = {
        let w = sep_w + measure(&alt_text);
        if used + w <= budget_w {
            used += w;
            stable_used += w;
            true
        } else {
            false
        }
    };
    let show_hdg = if let Some(ref h) = hdg_text {
        let w = sep_w + measure(h);
        if used + w <= budget_w {
            used += w;
            stable_used += w;
            true
        } else {
            false
        }
    } else {
        false
    };
    // Shed whole segments cleanly in reverse priority order:
    // Center: first below ~1220 pt (when cursor is active), then Src: below ~1080 pt,
    // then GSD: below ~940 pt — checking both actual and stabilized budgets so
    // moving the cursor across raster pixels never flickers `Center:` in/out.
    let show_gsd = {
        let w = sep_w + measure(&gsd_text);
        if vp_w >= 940.0 && used + w <= budget_w {
            used += w;
            stable_used += w;
            true
        } else {
            false
        }
    };
    let show_src = if let Some(ref s) = src_text {
        let w = sep_w + measure(s);
        if vp_w >= 1080.0 && used + w <= budget_w {
            used += w;
            stable_used += w;
            true
        } else {
            false
        }
    } else {
        false
    };
    let show_center = {
        let w = sep_w + measure(&center_text);
        (cursor_geo.is_none() || vp_w >= 1220.0)
            && used + w <= budget_w
            && stable_used + w <= budget_w
    };

    ui.horizontal(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        ui.label(status_mono(cursor_text, cursor_color))
            .on_hover_text(format!(
                "{full_telemetry_tip}\nRight-click globe or press Ctrl/Cmd+Shift+C to copy coordinates (DD / DMS / MGRS)"
            ));

        if show_readout
            && let Some((val_text, tip)) = readout_pair
        {
            ui.separator();
            ui.label(status_mono(val_text, theme::TEXT_PRIMARY))
                .on_hover_text(tip);
        }

        if show_center {
            ui.separator();
            ui.label(status_mono(center_text, theme::TEXT_MUTED))
                .on_hover_text(&full_telemetry_tip);
        }

        if show_alt {
            ui.separator();
            ui.label(status_mono(alt_text, theme::TEXT_MUTED))
                .on_hover_text(&full_telemetry_tip);
        }

        if show_hdg
            && let Some(h) = hdg_text
        {
            ui.separator();
            ui.label(status_mono(h, theme::TEXT_MUTED))
                .on_hover_text(&full_telemetry_tip);
        }

        if show_gsd {
            ui.separator();
            ui.label(status_mono(gsd_text, theme::TEXT_MUTED))
                .on_hover_text(format!(
                    "Ground Sample Distance — ground width represented by one screen pixel at the current zoom level\n{full_telemetry_tip}"
                ));
        }

        if show_src
            && let Some(s) = src_text
        {
            ui.separator();
            ui.label(status_mono(s, theme::TEXT_MUTED))
                .on_hover_text(format!(
                    "Native ground pixel size of the topmost visible raster layer\n{full_telemetry_tip}"
                ));
        }
    });
}

fn upward_bottom_right_anchor(
    content_rect: egui::Rect,
    btn_rect: egui::Rect,
    popup_width: f32,
    timeline_rect: Option<egui::Rect>,
) -> egui::Pos2 {
    let right_x = btn_rect.right().min(content_rect.right() - 8.0);
    let left_x = (right_x - popup_width).max(content_rect.left() + 8.0);
    let anchor_bottom_y = match timeline_rect {
        Some(tl) if tl.right() > left_x - 6.0 && tl.left() < right_x + 6.0 => {
            (tl.top() - 8.0).min(btn_rect.top() - 4.0)
        }
        _ => btn_rect.top() - 4.0,
    };
    egui::pos2(right_x, anchor_bottom_y)
}

fn show_collapsed_basemap_popover(
    ui: &mut egui::Ui,
    inputs: StatusBarInputs<'_>,
) -> Option<StatusBarAction> {
    if inputs.layers_open {
        return None;
    }
    let mut emitted = None;
    let trigger_label = format!("Base: {} ▾", inputs.active_basemap.status_bar_label());
    let btn_resp = ui
        .add(
            egui::Button::new(
                egui::RichText::new(trigger_label)
                    .small()
                    .color(theme::TEXT_PRIMARY),
            )
            .small()
            .frame_when_inactive(false),
        )
        .on_hover_text(format!(
            "Active basemap: {}\nClick to switch basemap",
            inputs.active_basemap.tooltip()
        ));
    let content_rect = ui.ctx().content_rect();
    let popup_w = BASEMAP_POPOVER_WIDTH_PT.min((content_rect.width() - 16.0).max(200.0));
    let anchor =
        upward_bottom_right_anchor(content_rect, btn_resp.rect, popup_w, inputs.timeline_rect);

    egui::Popup::from_toggle_button_response(&btn_resp)
        .id(egui::Id::unique("status_bar_basemap_popover"))
        .anchor(egui::PopupAnchor::Position(anchor))
        .align(egui::RectAlign::TOP_END)
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(10)),
        )
        .width(popup_w)
        .show(|ui| {
            section_header(ui, "MAP BASE");
            ui.separator();
            for option in BasemapSelection::ALL {
                let active = option == inputs.active_basemap;
                if ui
                    .selectable_label(active, option.label())
                    .on_hover_text(option.tooltip())
                    .clicked()
                    && !active
                {
                    emitted = Some(
                        if option == BasemapSelection::CustomXyz && !inputs.custom_xyz_configured {
                            StatusBarAction::ConfigureCustomXyz
                        } else {
                            StatusBarAction::SelectBasemap(option)
                        },
                    );
                    ui.close();
                }
            }
        });
    emitted
}

fn show_credits_popover(
    ui: &mut egui::Ui,
    attribution: Option<&str>,
    timeline_rect: Option<egui::Rect>,
) {
    let text = attribution
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("VeldMap WGS84 Globe · Bundled NASA Blue Marble Next Generation");
    let btn_resp = ui.add(
        egui::Button::new(
            egui::RichText::new("© Credits")
                .small()
                .color(theme::TEXT_MUTED),
        )
        .small()
        .frame_when_inactive(false),
    );
    let content_rect = ui.ctx().content_rect();
    let popup_w = CREDITS_POPOVER_WIDTH_PT.min((content_rect.width() - 16.0).max(200.0));
    let anchor = upward_bottom_right_anchor(content_rect, btn_resp.rect, popup_w, timeline_rect);

    egui::Popup::from_toggle_button_response(&btn_resp)
        .id(egui::Id::unique("status_bar_credits_popover"))
        .anchor(egui::PopupAnchor::Position(anchor))
        .align(egui::RectAlign::TOP_END)
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(10)),
        )
        .width(popup_w)
        .show(|ui| {
            section_header(ui, "DATA & IMAGERY CREDITS");
            ui.separator();
            ui.label(egui::RichText::new(text).small().color(theme::TEXT_PRIMARY));
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "Natural Earth 1:10m offline gazetteer (Public Domain) · Copernicus Sentinel-2 L2A & COP-DEM GLO-30 when streamed.",
                )
                .small()
                .color(theme::TEXT_MUTED),
            );
        });
}

fn show_unified_network_pill(
    ui: &mut egui::Ui,
    inputs: StatusBarInputs<'_>,
) -> Option<StatusBarAction> {
    let mut emitted = None;
    let net = &inputs.basemap_status.stream;
    let activity = inputs.network_activity;
    let active_transfers = activity.total();
    let effective_offline = inputs.offline_mode || inputs.basemap_status.offline_mode;
    let effective_paused = inputs.auto_stream_paused || inputs.basemap_status.streaming_paused;
    let live_has_error = inputs.active_basemap_live
        && (inputs.basemap_status.live_pipeline_error.is_some()
            || inputs.basemap_status.config_error.is_some());

    let (pill_label, pill_color) = if inputs.offline_locked {
        ("Offline (locked)".to_owned(), WARN_TEXT_COLOR)
    } else if effective_offline {
        ("Offline ▴".to_owned(), WARN_TEXT_COLOR)
    } else if effective_paused {
        ("Metered ▴".to_owned(), WARN_TEXT_COLOR)
    } else if live_has_error {
        ("Net error ▴".to_owned(), ERROR_TEXT_COLOR)
    } else if inputs.active_basemap_live && net.offline {
        ("Offline (fallback) ▴".to_owned(), WARN_TEXT_COLOR)
    } else if inputs.active_basemap_live && net.failed_count > 0 {
        ("Tile error ▴".to_owned(), WARN_TEXT_COLOR)
    } else if active_transfers > 0 {
        (format!("Online ({active_transfers}) ▴"), BADGE_RECIPE_COLOR)
    } else {
        ("Online ▴".to_owned(), theme::TEXT_PRIMARY)
    };

    if inputs.offline_locked {
        egui::Frame::NONE
            .fill(egui::Color32::from_rgba_unmultiplied_const(
                240, 185, 85, 42,
            ))
            .stroke(egui::Stroke::new(
                1.0,
                egui::Color32::from_rgba_unmultiplied_const(248, 200, 102, 180),
            ))
            .corner_radius(theme::RADIUS_CONTROL)
            .inner_margin(egui::Margin::symmetric(6, 1))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(pill_label)
                        .small()
                        .strong()
                        .color(egui::Color32::from_rgb(255, 228, 156)),
                );
            })
            .response
            .on_hover_text(
                "Launched in air-gap offline mode (--offline / VELDMAP_OFFLINE=1); networking is disabled.",
            );
        return None;
    }

    let btn_resp = ui.add(
        egui::Button::new(egui::RichText::new(pill_label).small().color(pill_color))
            .small()
            .frame_when_inactive(false),
    );
    let content_rect = ui.ctx().content_rect();
    let anchor = upward_bottom_right_anchor(
        content_rect,
        btn_resp.rect,
        NETWORK_POPOVER_WIDTH_PT,
        inputs.timeline_rect,
    );

    egui::Popup::from_toggle_button_response(&btn_resp)
        .id(egui::Id::unique("unified_network_popover"))
        .anchor(egui::PopupAnchor::Position(anchor))
        .align(egui::RectAlign::TOP_END)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .frame(
            egui::Frame::NONE
                .fill(theme::POPUP_MENU_BG)
                .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER_STRONG))
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(egui::Margin::same(10)),
        )
        .width(NETWORK_POPOVER_WIDTH_PT)
        .show(|ui| {
            ui.horizontal(|ui| {
                section_header(ui, "NETWORK & STREAMING");
                if active_transfers > 0 && !effective_offline {
                    ui.spinner();
                }
            });
            ui.separator();

            // Telemetry line: session traffic + unified active transfers.
            let rx_text = format!(
                "Session: {} · Active: {}",
                format_bytes(inputs.received_bytes),
                active_transfers
            );
            ui.label(status_mono(rx_text, theme::TEXT_MUTED));
            if active_transfers > 0 {
                let mut breakdown = Vec::with_capacity(4);
                if activity.basemap > 0 {
                    breakdown.push(format!("Basemap: {}", activity.basemap));
                }
                if activity.catalog_mosaic > 0 {
                    breakdown.push(format!("Sentinel-2: {}", activity.catalog_mosaic));
                }
                if activity.dem_mosaic > 0 {
                    breakdown.push(format!("DEM: {}", activity.dem_mosaic));
                }
                if activity.other_remote > 0 {
                    breakdown.push(format!("STAC/COG: {}", activity.other_remote));
                }
                if !breakdown.is_empty() {
                    ui.label(status_mono(breakdown.join(" · "), theme::TEXT_MUTED));
                }
            }

            // Live error / fallback notices + Retry button.
            if let Some(err) = inputs
                .basemap_status
                .live_pipeline_error
                .as_deref()
                .or(inputs.basemap_status.config_error.as_deref())
            {
                ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
            } else if net.offline || net.failed_count > 0 {
                let err_msg = net
                    .last_error
                    .as_deref()
                    .unwrap_or("Network unreachable; showing local cached tiles / fallback.");
                ui.colored_label(WARN_TEXT_COLOR, egui::RichText::new(err_msg).small());
                if compact_button(ui, "Retry Live Tiles").clicked() {
                    emitted = Some(StatusBarAction::RetryLive);
                    ui.close();
                }
            }

            ui.separator();

            // Metered Pause toggle (keep popover open so mode switch is visible immediately).
            let mut metered = inputs.auto_stream_paused;
            if ui
                .checkbox(&mut metered, "Metered (Pause background streaming)")
                .on_hover_text(
                    "Pause background live tile streaming while keeping local cached tiles and explicit STAC search, geocode, and Click-to-Inspect active",
                )
                .changed()
            {
                emitted = Some(StatusBarAction::SetAutoStreamPaused(metered));
            }

            // Offline Mode toggle (keep popover open so mode switch is visible immediately).
            let mut offline = inputs.offline_mode;
            if ui
                .checkbox(&mut offline, "Offline Mode (Cache only)")
                .on_hover_text(
                    "Block all outgoing HTTP fetches and use local cached tiles and bundled imagery only",
                )
                .changed()
            {
                emitted = Some(StatusBarAction::SetOfflineMode(offline));
            }
        });

    emitted
}

/// Render the slim `24 pt` bottom GIS status bar in a strictly single-line
/// layout (never wrapping or resizing the globe viewport), housing monospace
/// coordinates/GSD/Src readouts, clickable `© Credits` popover, and ONE unified
/// `[Online / Metered / Offline ▴]` Network pill.
pub(crate) fn show_status_bar(
    ui: &mut egui::Ui,
    inputs: StatusBarInputs<'_>,
) -> Option<StatusBarAction> {
    let mut action = None;
    let frame = egui::Frame::NONE
        .fill(theme::STATUS_BAR_BG)
        .stroke(egui::Stroke::new(1.0, theme::HAIRLINE_BORDER))
        .inner_margin(egui::Margin::symmetric(10, 2));
    egui::Panel::bottom("gis_status_bar")
        .frame(frame)
        .exact_size(24.0)
        .show(ui, |ui| {
            ui.set_clip_rect(ui.max_rect());
            let (_, right_action) = egui::Sides::new()
                .shrink_left()
                .height(ui.available_height())
                .show(
                    ui,
                    |ui| {
                        ui.shrink_clip_rect(ui.max_rect());
                        render_readout_strip(ui, inputs);
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let mut emitted = show_unified_network_pill(ui, inputs);

                        ui.separator();
                        show_credits_popover(ui, inputs.basemap_attribution, inputs.timeline_rect);

                        if !inputs.layers_open {
                            ui.separator();
                            if let Some(base_act) = show_collapsed_basemap_popover(ui, inputs) {
                                emitted = Some(base_act);
                            }
                        }

                        if let Some(endpoint) = inputs.dev_remote_endpoint {
                            ui.separator();
                            ui.label(small_mono("[REMOTE]").color(WARN_TEXT_COLOR))
                                .on_hover_text(format!(
                                    "Dev remote control active on {endpoint} (--dev-remote / VELDMAP_DEV_REMOTE=1)."
                                ));
                        }

                        if let Some(notice) = inputs.status_notice {
                            ui.separator();
                            let max_w = (ui.ctx().content_rect().width() * 0.22).clamp(120.0, 260.0);
                            ui.scope(|ui| {
                                ui.set_max_width(max_w);
                                ui.add(
                                    egui::Label::new(small_mono(notice).color(BADGE_RECIPE_COLOR))
                                        .truncate(),
                                )
                                .on_hover_text(notice);
                            });
                        }
                        emitted
                    },
                );
            action = right_action;
        });
    action
}

#[cfg(test)]
#[path = "status_bar_tests.rs"]
mod tests;
