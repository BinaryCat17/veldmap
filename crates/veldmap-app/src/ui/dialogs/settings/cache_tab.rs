//! Cache & GPU tab inside the unified Settings modal (tile & catalog cache
//! statistics, disk/VRAM budget sliders, off-UI-thread clear trigger, and
//! opt-in fallback font configuration).

use eframe::egui;

use crate::storage::settings::{
    DEFAULT_CUSTOM_GPU_CACHE_MAX_MB, DISK_CACHE_MAX_MB_RANGE, GPU_CACHE_MAX_MB_RANGE,
};
use crate::storage::{DiskCacheNotice, DiskCacheStatus};

use super::{ERROR_TEXT_COLOR, SettingsAction};

fn format_disk_cache_notice(notice: &DiskCacheNotice) -> String {
    match notice {
        DiskCacheNotice::Cleared => "Disk cache cleared.".to_owned(),
        DiskCacheNotice::ClearFailed(err) => format!("Clear failed: {err}"),
        DiskCacheNotice::WorkerUnavailable => "Disk cache worker unavailable.".to_owned(),
        DiskCacheNotice::WorkerDisconnected => {
            "Clear failed: maintenance worker disconnected.".to_owned()
        }
    }
}

pub(super) fn show_cache_tab(
    ui: &mut egui::Ui,
    disk_status: &DiskCacheStatus,
    disk_cache_max_mb: &mut u64,
    gpu_tile_cache_max_mb: &mut Option<u64>,
    fallback_font_path: &mut String,
    fallback_font_error: Option<&str>,
    actions: &mut Vec<SettingsAction>,
) {
    ui.heading("Tile Disk & GPU Cache");
    if disk_status.available {
        if let Some(stats) = disk_status.stats {
            let used_mb = (stats.payload_bytes as f64) / (1024.0 * 1024.0);
            let cap_mb = (stats.max_bytes as f64) / (1024.0 * 1024.0);
            ui.monospace(format!(
                "Tiles: {} tiles · {:.1} MiB / {:.0} MiB",
                stats.tile_count, used_mb, cap_mb
            ));
        } else if disk_status.catalog_stats.is_none() {
            ui.label(egui::RichText::new("Loading cache statistics…").weak());
        }
        if let Some(cstats) = disk_status.catalog_stats {
            let used_mb = (cstats.payload_bytes as f64) / (1024.0 * 1024.0);
            let cap_mb = (cstats.max_bytes as f64) / (1024.0 * 1024.0);
            ui.monospace(format!(
                "Catalog & Geocoder: {} pages · {:.1} MiB / {:.0} MiB",
                cstats.page_count, used_mb, cap_mb
            ));
        }
    } else {
        ui.label(egui::RichText::new("Disk cache unavailable in this session.").weak());
    }

    ui.horizontal(|ui| {
        ui.label("Disk cap (MiB):");
        ui.add(egui::Slider::new(disk_cache_max_mb, DISK_CACHE_MAX_MB_RANGE).logarithmic(true));
    });

    ui.horizontal(|ui| {
        let mut custom_vram = gpu_tile_cache_max_mb.is_some();
        if ui
            .checkbox(&mut custom_vram, "Custom GPU VRAM cap (MiB):")
            .changed()
        {
            *gpu_tile_cache_max_mb = if custom_vram {
                Some(DEFAULT_CUSTOM_GPU_CACHE_MAX_MB)
            } else {
                None
            };
        }
        if let Some(mb) = gpu_tile_cache_max_mb {
            ui.add(egui::Slider::new(mb, GPU_CACHE_MAX_MB_RANGE).logarithmic(true));
        } else {
            ui.weak("Auto (host RAM scaled)");
        }
    });

    ui.horizontal(|ui| {
        let clear_label = if disk_status.busy {
            "Clearing…"
        } else {
            "Clear Disk Cache"
        };
        if ui
            .add_enabled(
                disk_status.available && !disk_status.busy,
                egui::Button::new(clear_label),
            )
            .clicked()
        {
            actions.push(SettingsAction::ClearDiskCache);
        }
        if let Some(notice) = &disk_status.notice {
            ui.label(
                egui::RichText::new(format_disk_cache_notice(notice))
                    .weak()
                    .small(),
            );
        }
    });

    ui.separator();
    ui.heading("Typography / Fallback Font");
    ui.label(
        egui::RichText::new(
            "Optional local .ttf / .otf / .ttc font for CJK or Indic scripts (applied live to UI and PNG map exports; max 64 MiB).",
        )
        .small()
        .weak(),
    );
    ui.horizontal(|ui| {
        ui.label("Fallback font:");
        ui.add(
            egui::TextEdit::singleline(fallback_font_path)
                .desired_width(250.0)
                .hint_text("e.g. /usr/share/fonts/NotoSansCJK-Regular.ttc"),
        );
        if !fallback_font_path.trim().is_empty()
            && ui
                .small_button("Clear")
                .on_hover_text("Revert to bundled DejaVu Sans / Mono only")
                .clicked()
        {
            fallback_font_path.clear();
        }
    });
    if let Some(err) = fallback_font_error {
        ui.colored_label(ERROR_TEXT_COLOR, egui::RichText::new(err).small());
    }
}
