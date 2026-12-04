//! Dynamic viewport/scratch VRAM budget accounting for `GpuTileCache`.

use crate::gpu_tiles::GpuTileCache;
use crate::render::{ScratchDemand, estimate_viewport_target_vram_bytes};

/// Hard minimum `GpuTileCache` VRAM floor (`64 MiB`) enforced when subtracting
/// dynamic viewport `OffscreenTarget` + Band Math scratch VRAM from the total
/// GPU cache budget, ensuring 5K HiDPI viewports on 4–8 GiB hosts never starve
/// `GpuTileCache` to `0`.
const MIN_GPU_TILE_CACHE_FLOOR_BYTES: usize = 64 * 1024 * 1024;

/// Compute the effective `GpuTileCache` byte cap after accounting for dynamic
/// viewport `OffscreenTarget` + active Band Math scratch target VRAM, subject
/// to [`MIN_GPU_TILE_CACHE_FLOOR_BYTES`].
fn effective_gpu_tile_cache_cap(
    total_vram_budget_bytes: usize,
    reserved_target_vram_bytes: usize,
) -> usize {
    let floor = MIN_GPU_TILE_CACHE_FLOOR_BYTES.min(total_vram_budget_bytes);
    total_vram_budget_bytes
        .saturating_sub(reserved_target_vram_bytes)
        .max(floor)
}

/// Tracks total GPU VRAM budget, user overrides, and reserved offscreen +
/// scratch target VRAM so `GpuTileCache` adjusts cleanly on resize and layer
/// topology changes.
pub(super) struct VramBudgetState {
    default_gpu_tile_cache_bytes: usize,
    total_gpu_vram_budget_bytes: usize,
    reserved_target_vram_bytes: usize,
    last_viewport_px: (u32, u32),
}

impl VramBudgetState {
    pub(super) const fn new(
        default_gpu_tile_cache_bytes: usize,
        override_bytes: Option<usize>,
    ) -> Self {
        let total = match override_bytes {
            Some(v) => v,
            None => default_gpu_tile_cache_bytes,
        };
        Self {
            default_gpu_tile_cache_bytes,
            total_gpu_vram_budget_bytes: total,
            reserved_target_vram_bytes: 0,
            last_viewport_px: (0, 0),
        }
    }

    pub(super) const fn total_budget_bytes(&self) -> usize {
        self.total_gpu_vram_budget_bytes
    }

    pub(super) fn sync_override(
        &mut self,
        override_bytes: Option<usize>,
        gpu_tile_cache: &mut GpuTileCache,
    ) -> bool {
        self.total_gpu_vram_budget_bytes =
            override_bytes.unwrap_or(self.default_gpu_tile_cache_bytes);
        self.apply_cap(gpu_tile_cache)
    }

    pub(super) fn update_viewport(
        &mut self,
        width_px: u32,
        height_px: u32,
        demand: ScratchDemand,
        gpu_tile_cache: &mut GpuTileCache,
    ) -> bool {
        self.last_viewport_px = (width_px, height_px);
        self.sync_demand(demand, gpu_tile_cache)
    }

    pub(super) fn sync_demand(
        &mut self,
        demand: ScratchDemand,
        gpu_tile_cache: &mut GpuTileCache,
    ) -> bool {
        let (width_px, height_px) = self.last_viewport_px;
        let reserved = estimate_viewport_target_vram_bytes(width_px, height_px, demand);
        if self.reserved_target_vram_bytes == reserved {
            return false;
        }
        self.reserved_target_vram_bytes = reserved;
        self.apply_cap(gpu_tile_cache)
    }

    fn apply_cap(&self, gpu_tile_cache: &mut GpuTileCache) -> bool {
        let effective = effective_gpu_tile_cache_cap(
            self.total_gpu_vram_budget_bytes,
            self.reserved_target_vram_bytes,
        );
        if gpu_tile_cache.max_bytes() != effective {
            gpu_tile_cache.set_max_bytes(effective);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_vram_accounting_enforces_hard_minimum_tile_cache_floor_at_5k() {
        // 4K offscreen (8 B/px) + 4x R32Float + 1x R8Uint (17 B/px) = 25 B/px.
        let full_demand = ScratchDemand {
            float_bands: 4,
            needs_u8_mask: true,
            needs_epoch_a_qa_matte: false,
            rgba_targets: 0,
        };
        let vram_4k = estimate_viewport_target_vram_bytes(3840, 2160, full_demand);
        assert_eq!(vram_4k, 3840 * 2160 * 25);
        // Multi-scene Epoch A TemporalDiff with QA adds 1 B/px (`R8Unorm` matte) = 26 B/px.
        let multi_a_diff = ScratchDemand {
            needs_epoch_a_qa_matte: true,
            ..full_demand
        };
        assert_eq!(
            estimate_viewport_target_vram_bytes(3840, 2160, multi_a_diff),
            3840 * 2160 * 26
        );
        // BandMath RGB cross-fade: offscreen (8 B/px) + 3x R32Float (12) + 1x R8Uint (1) + 2x Rgba8 (8) = 29 B/px.
        let rgb_cf_demand = ScratchDemand {
            float_bands: 3,
            needs_u8_mask: true,
            needs_epoch_a_qa_matte: false,
            rgba_targets: 2,
        };
        assert_eq!(
            estimate_viewport_target_vram_bytes(3840, 2160, rgb_cf_demand),
            3840 * 2160 * 29
        );
        // DirectDisplay cross-fade: offscreen (8 B/px) + 2x Rgba8 (8 B/px) = 16 B/px.
        let disp_cf_demand = ScratchDemand {
            float_bands: 0,
            needs_u8_mask: false,
            needs_epoch_a_qa_matte: false,
            rgba_targets: 2,
        };
        assert_eq!(
            estimate_viewport_target_vram_bytes(3840, 2160, disp_cf_demand),
            3840 * 2160 * 16
        );
        // 5K viewport: ~351.6 MiB total offscreen + 4-band + mask scratch.
        let vram_5k = estimate_viewport_target_vram_bytes(5120, 2880, full_demand);
        assert_eq!(vram_5k, 5120 * 2880 * 25);
        assert_eq!(estimate_viewport_target_vram_bytes(0, 2160, full_demand), 0);

        // Even on a small 4-8 GiB host (128 MiB or 256 MiB total budget) at 5K,
        // the effective GpuTileCache cap NEVER starves to 0 and respects the 64 MiB floor.
        let low_host_budget = 128 * 1024 * 1024;
        assert_eq!(
            effective_gpu_tile_cache_cap(low_host_budget, vram_5k),
            MIN_GPU_TILE_CACHE_FLOOR_BYTES
        );
        // When total budget is below the floor itself, cap gracefully at total budget.
        assert_eq!(
            effective_gpu_tile_cache_cap(32 * 1024 * 1024, vram_5k),
            32 * 1024 * 1024
        );
        // On a 1 GiB budget at 4K, target VRAM is subtracted cleanly above the floor.
        let high_budget = 1024 * 1024 * 1024;
        assert_eq!(
            effective_gpu_tile_cache_cap(high_budget, vram_4k),
            high_budget - vram_4k
        );
    }
}
