//! `Performance & Cache` tab inside the unified 4-tab Settings modal:
//! - GPU VRAM tile cache budget
//! - SQLite disk cache statistics (`tiles.sqlite3` + `catalog.sqlite3`) and cap
//! - Clear Disk Cache with inline confirmation.

use eframe::egui;

use crate::storage::settings::{
    DEFAULT_CUSTOM_GPU_CACHE_MAX_MB, DISK_CACHE_MAX_MB_RANGE, GPU_CACHE_MAX_MB_RANGE,
};
use crate::storage::{DiskCacheNotice, DiskCacheStatus};
use crate::ui::{WARN_TEXT_COLOR, theme};

use super::SettingsAction;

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
    confirm_clear_cache: &mut bool,
    actions: &mut Vec<SettingsAction>,
) {
    ui.heading("GPU Tile Cache (VRAM)");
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

    ui.add_space(6.0);
    ui.separator();

    ui.heading("Local Disk Cache (SQLite)");
    if disk_status.available {
        if let Some(stats) = disk_status.stats {
            let used_mb = (stats.payload_bytes as f64) / (1024.0 * 1024.0);
            let cap_mb = (stats.max_bytes as f64) / (1024.0 * 1024.0);
            ui.monospace(format!(
                "tiles.sqlite3: {} tiles · {:.1} MiB / {:.0} MiB",
                stats.tile_count, used_mb, cap_mb
            ));
        } else if disk_status.catalog_stats.is_none() {
            ui.label(egui::RichText::new("Loading cache statistics…").color(theme::TEXT_MUTED));
        }
        if let Some(cstats) = disk_status.catalog_stats {
            let used_mb = (cstats.payload_bytes as f64) / (1024.0 * 1024.0);
            let cap_mb = (cstats.max_bytes as f64) / (1024.0 * 1024.0);
            ui.monospace(format!(
                "catalog.sqlite3: {} pages · {} items · {} headers · {:.1} MiB / {:.0} MiB",
                cstats.page_count, cstats.stac_item_count, cstats.cog_header_count, used_mb, cap_mb
            ));
        }
    } else {
        ui.label(
            egui::RichText::new("Disk cache unavailable in this session.").color(theme::TEXT_MUTED),
        );
    }

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Disk cap (MiB):");
        ui.add(egui::Slider::new(disk_cache_max_mb, DISK_CACHE_MAX_MB_RANGE).logarithmic(true));
    });

    ui.add_space(6.0);
    if *confirm_clear_cache && disk_status.available && !disk_status.busy {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                WARN_TEXT_COLOR,
                egui::RichText::new("Clear all cached tiles and catalog metadata?").small(),
            );
            if ui.button("Confirm Clear").clicked() {
                *confirm_clear_cache = false;
                actions.push(SettingsAction::ClearDiskCache);
            }
            if ui.button("Keep Cache").clicked() {
                *confirm_clear_cache = false;
            }
        });
    } else {
        ui.horizontal(|ui| {
            let clear_label = if disk_status.busy {
                "Clearing…"
            } else {
                "Clear Disk Cache…"
            };
            if ui
                .add_enabled(
                    disk_status.available && !disk_status.busy,
                    egui::Button::new(clear_label),
                )
                .clicked()
            {
                *confirm_clear_cache = true;
            }
            if let Some(notice) = &disk_status.notice {
                ui.label(
                    egui::RichText::new(format_disk_cache_notice(notice))
                        .color(theme::TEXT_MUTED)
                        .small(),
                );
            }
        });
    }
}
