//! Two-lane pointwise/pass decode scheduling, RAII flight guards, shared
//! remote-COG range coalescing/prefetching, and worker execution over
//! [`super::disk_cache`].

mod band_stats;
mod pass;
mod pointwise;

pub(super) use band_stats::BandStatsTracker;

use std::sync::Arc;

use veldmap_core::io::IoError;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::TileKey;
use veldmap_raster::{DEFAULT_COALESCE_GAP_BYTES, PrefetchPlan, ServeMode};

use crate::gpu_tiles::{GpuTileCache, PendingUploads};

use super::asset::RasterAsset;
use super::prefetch::{RemotePin, RemotePrefetcher};
use super::runtime::OverlayRuntime;

use self::pass::{PassJobSpec, submit_pass_job};
use self::pointwise::submit_pointwise_job;

/// Coalesce `plan` and asynchronously prefetch/pin all needed remote blocks or
/// objects on `prefetcher`, returning `Ok(None)` when `plan` is empty.
async fn prefetch_remote_plan(
    prefetcher: &RemotePrefetcher,
    plan: PrefetchPlan,
    cancel: &CancelToken,
) -> Result<Option<RemotePin>, IoError> {
    prefetcher
        .prefetch_async(plan, DEFAULT_COALESCE_GAP_BYTES, cancel)
        .await
}

pub(super) fn schedule_asset_rungs(
    asset: &RasterAsset,
    ladder_cells: &[(u8, Vec<(u32, u32)>)],
    runtime: &Arc<OverlayRuntime>,
    gpu_cache: &GpuTileCache,
    pending: &PendingUploads,
) {
    // Walk the ladder coarsest-first so coarse root coverage lands before fine
    // tiles queue up, while never letting a terminally failed tile on a coarse
    // rung block finer rungs.
    for (rung, rung_cells) in ladder_cells {
        let rung = *rung;
        let Some(plan) = asset.meta().level(rung) else {
            continue;
        };
        if !plan.fits || rung_cells.is_empty() {
            continue;
        }
        let candidates: Vec<TileKey> = rung_cells
            .iter()
            .map(|&(x, y)| asset.meta().tile_key(rung, x, y))
            .collect();

        match plan.serve {
            ServeMode::Pointwise => {
                let (admitted, rung_unfinished) = runtime.admit_pointwise_rung(
                    asset.meta(),
                    rung,
                    &candidates,
                    gpu_cache,
                    pending,
                );
                for tile in admitted {
                    if !submit_pointwise_job(
                        tile,
                        asset.source(),
                        asset.remote_prefetcher(),
                        asset.fingerprint_hex(),
                        asset.nodata_override(),
                        runtime,
                    ) {
                        break;
                    }
                }
                if rung_unfinished {
                    break;
                }
            }
            ServeMode::Pass { from } => {
                let (admitted_pass, pass_active) = runtime.admit_pass_rung(
                    asset.meta(),
                    rung,
                    from,
                    &candidates,
                    gpu_cache,
                    pending,
                );
                if let Some(admitted) = admitted_pass {
                    submit_pass_job(PassJobSpec {
                        admitted,
                        wanted_shared: asset.stream().wanted_shared(),
                        source: Arc::clone(asset.source()),
                        meta: asset.meta().clone(),
                        fingerprint_hex: asset.fingerprint_hex().to_owned(),
                        nodata_override: asset.nodata_override(),
                        runtime: Arc::clone(runtime),
                    });
                }
                if pass_active {
                    break;
                }
            }
        }
    }
}
