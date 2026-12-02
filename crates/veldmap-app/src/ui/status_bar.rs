//! Bottom GIS status bar displaying cursor geodetic coordinates & compact
//! MGRS, zoom-invariant native overlay pixel readouts, camera center, altitude,
//! heading, viewport GSD, native source pixel size, and transient copy/export
//! notices in a strictly single-line fixed-height layout.

use eframe::egui;
use veldmap_core::geo::Camera;

use crate::format;
use crate::layers::{BandChannelSample, BandMathReadout, CursorReadout, CursorReadoutValue};

/// User intent emitted by the bottom GIS status bar (quiet `Offline Mode` pill).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusBarAction {
    SetOfflineMode(bool),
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
    /// Loopback endpoint label (e.g. `"127.0.0.1:54321"`) when the opt-in
    /// dev-remote bridge is active; `None` in normal production runs.
    pub(crate) dev_remote_endpoint: Option<&'a str>,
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

fn format_band_math_readout(readout: &CursorReadout, bm: &BandMathReadout) -> (String, String) {
    let detailed_channels = bm
        .channels
        .iter()
        .map(|(lbl, sample)| format!("{lbl}: {}", format_band_channel_sample(*sample)))
        .collect::<Vec<_>>()
        .join(", ");
    let detailed_qa = match bm.qa_value {
        Some(val) => match &bm.qa_label {
            Some(name) => format!("\nQA {val}: {name}"),
            None => format!("\nQA {val}"),
        },
        None => String::new(),
    };
    let hover_extra = format!(
        "{detailed_channels}{detailed_qa}{}",
        format_pixel_suffix(readout.pixel)
    );

    let masked_tag = if bm.qa_masked { " [masked]" } else { "" };
    let short_qa = bm
        .qa_value
        .map(|val| format!(" · QA {val}"))
        .unwrap_or_default();
    let main_str = if bm.is_scalar {
        match bm.computed {
            Some(v) => {
                let unit = format_unit_suffix(readout.units.as_deref());
                format!(
                    "{}: {}{unit}{masked_tag}",
                    bm.formula_label,
                    format::format_scalar(v)
                )
            }
            None => {
                let missing = if bm
                    .channels
                    .iter()
                    .any(|(_, s)| matches!(s, BandChannelSample::Unavailable))
                {
                    "n/a"
                } else {
                    "nodata"
                };
                format!("{}: {missing}{masked_tag}", bm.formula_label)
            }
        }
    } else {
        let compact_vals = bm
            .channels
            .iter()
            .map(|(_, sample)| format_band_channel_sample(*sample))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}: ({compact_vals}){masked_tag}", bm.formula_label)
    };
    (format!("{main_str}{short_qa}"), hover_extra)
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
    let px_suffix = format_pixel_suffix(readout.pixel);
    let val_text = match &readout.value {
        CursorReadoutValue::Rgba([r, g, b, a]) => {
            if *a == 255 {
                format!("RGB({r},{g},{b}){px_suffix}")
            } else {
                format!("RGBA({r},{g},{b},{a}){px_suffix}")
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
            format!(
                "Val: {}{unit}{db_part}{raw_part}{px_suffix}",
                format::format_scalar(*physical),
            )
        }
        CursorReadoutValue::Categorical {
            class_id,
            class_name,
        } => match class_name {
            Some(name) => format!("SCL {class_id}: {name}{px_suffix}"),
            None => format!("Class {class_id}{px_suffix}"),
        },
        CursorReadoutValue::BandMath(bm) => {
            let (text, extra) = format_band_math_readout(readout, bm);
            hover_extra = Some(extra);
            text
        }
        CursorReadoutValue::TemporalDiff(td) => {
            hover_extra = Some(format!(
                "A ({}): {}\nB ({}): {}{px_suffix}",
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
                None if any_masked => format!("{}: [masked]", td.formula_label),
                None if td.has_unavailable => format!("{}: n/a", td.formula_label),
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
                "Elevation: {elev_str}{slope_str}{aspect_str}{px_suffix}",
            ));
            format!("Elev: {elev_str}{slope_str}{aspect_str}")
        }
        CursorReadoutValue::Pending => format!("…{px_suffix}"),
        CursorReadoutValue::Nodata => format!("nodata{px_suffix}"),
        CursorReadoutValue::Unavailable => format!("n/a{px_suffix}"),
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

fn render_readout_strip(ui: &mut egui::Ui, inputs: StatusBarInputs<'_>) {
    let StatusBarInputs {
        cursor_geo,
        cursor_readout,
        topmost_source_px,
        camera,
        viewport_height_px,
        ..
    } = inputs;
    ui.horizontal(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        let cursor_text = match cursor_geo {
            Some((lat, lon)) => format!(
                "Cursor: {} · {}",
                format::format_lat_lon(lat, lon),
                format::format_mgrs_compact(lat, lon)
            ),
            None => "Cursor: Off globe".to_owned(),
        };
        ui.monospace(cursor_text).on_hover_text(
            "Right-click globe or press Ctrl/Cmd+Shift+C to copy coordinates (DD / DMS / MGRS)",
        );

        if let Some(readout) = cursor_readout {
            ui.separator();
            let (val_text, tip) = format_cursor_readout(readout, true);
            ui.monospace(val_text).on_hover_text(tip);
        }

        ui.separator();
        let (clat, clon) = camera.center();
        ui.monospace(format!("Center: {}", format::format_lat_lon(clat, clon)));
        ui.separator();

        ui.monospace(format!(
            "Alt: {}",
            format::format_distance_m(camera.height_m())
        ));

        let heading = camera.heading_deg();
        if heading.abs() > 0.05 {
            ui.separator();
            ui.monospace(format!("Hdg: {heading:+.1}°"));
        }

        ui.separator();
        let mpp = camera.metres_per_pixel(viewport_height_px);
        ui.monospace(format!("GSD: {}", format::format_resolution(mpp)));

        let source_px = cursor_readout
            .and_then(|r| r.source_pixel_size_m)
            .or(topmost_source_px);
        if let Some((mx, my)) = source_px {
            ui.separator();
            ui.monospace(format!("Src: {}", format::format_source_pixel_size(mx, my)));
        }
    });
}

/// Render the bottom GIS status bar in a strictly single-line layout (never
/// wrapping or resizing the globe viewport), right-pinning transient notices
/// and the single quiet `Offline Mode` pill so networking state stays visible
/// without duplicating controls in the top toolbar.
pub(crate) fn show_status_bar(
    ui: &mut egui::Ui,
    inputs: StatusBarInputs<'_>,
) -> Option<StatusBarAction> {
    let mut action = None;
    let frame = egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(8, 2));
    egui::Panel::bottom("gis_status_bar")
        .frame(frame)
        .exact_size(24.0)
        .show(ui, |ui| {
            // Strictly single-line clipped layout so hovering multi-band layers
            // or showing MGRS never wraps, resizes the globe viewport, or
            // reallocates GPU offscreen/scratch targets.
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
                        let mut emitted = None;
                        if inputs.offline_locked {
                            ui.add_enabled(
                                false,
                                egui::Button::selectable(
                                    true,
                                    egui::RichText::new("Offline (locked)")
                                        .small()
                                        .color(super::WARN_TEXT_COLOR),
                                )
                                .small(),
                            )
                            .on_disabled_hover_text(
                                "Launched in air-gap offline mode (--offline / VELDMAP_OFFLINE=1); networking is disabled.",
                            );
                        } else if inputs.offline_mode {
                            if ui
                                .add(
                                    egui::Button::selectable(
                                        true,
                                        egui::RichText::new("Offline")
                                            .small()
                                            .color(super::WARN_TEXT_COLOR),
                                    )
                                    .small(),
                                )
                                .on_hover_text(
                                    "Offline Mode active (blocks outgoing HTTP fetches while serving warm SQLite caches). Click to go Online.",
                                )
                                .clicked()
                            {
                                emitted = Some(StatusBarAction::SetOfflineMode(false));
                            }
                        } else if ui
                            .add(
                                egui::Button::selectable(
                                    false,
                                    egui::RichText::new("Online").small().weak(),
                                )
                                .small(),
                            )
                            .on_hover_text(
                                "Online — click to switch to Offline Mode (blocks outgoing HTTP fetches while serving warm SQLite caches)",
                            )
                            .clicked()
                        {
                            emitted = Some(StatusBarAction::SetOfflineMode(true));
                        }

                        if let Some(endpoint) = inputs.dev_remote_endpoint {
                            ui.label(
                                egui::RichText::new("[REMOTE]")
                                    .small()
                                    .monospace()
                                    .color(super::WARN_TEXT_COLOR),
                            )
                            .on_hover_text(format!(
                                "Dev remote control active on {endpoint} (--dev-remote / VELDMAP_DEV_REMOTE=1)."
                            ));
                        }

                        if let Some(notice) = inputs.status_notice {
                            ui.separator();
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(notice)
                                        .color(super::BADGE_RECIPE_COLOR)
                                        .monospace()
                                        .small(),
                                )
                                .truncate(),
                            )
                            .on_hover_text(notice);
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
