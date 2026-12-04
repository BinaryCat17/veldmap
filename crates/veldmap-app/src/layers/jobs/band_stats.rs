//! Background band-statistics sampling (`BandStatsTracker`) for scientific
//! (`R32Float`/`R16Uint`) raster layers with queue-rejection-safe RAII completion guards.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_core::tile::{BandKey, NodataOverride, SourceId};
use veldmap_net::NetContext;
use veldmap_raster::{BandStats, DecodeJob, DecodeJobKey, RasterError, RasterSource};

use super::super::LayerId;
use super::super::live_remote::LiveRemoteHandle;
use super::super::prefetch::RemotePin;
use super::super::runtime::OverlayRuntime;
use super::super::stack::{LayerStack, OverlayLayer};
use super::{LivePrefetchError, prefetch_live_remote_with_retry};

enum BandStatsOutcome {
    Ready(Arc<BandStats>),
    Empty,
    /// Job was cancelled (e.g. offline gate tripped or cancel token triggered).
    /// Resets `BandStatsState::Loading` back to `NotRequested` and marks the
    /// scene dirty so a rapid Online -> Offline -> Online toggle immediately
    /// reschedules without stalling until the next camera move.
    Cancelled,
    /// Remote pool queue was full or closed (`try_submit_guarded` already armed
    /// the submit backoff window on `Full`). Resets `Loading` back to
    /// `NotRequested` without immediately bumping `changed` so retry waits for
    /// the backoff deadline instead of spinning while saturated.
    DeferredFull,
}

struct BandStatsMsg {
    layer_id: LayerId,
    job_id: u64,
    source_id: SourceId,
    band: BandKey,
    decode_rev: u32,
    outcome: BandStatsOutcome,
}

fn compute_band_stats_outcome(
    rt: &OverlayRuntime,
    source: &dyn RasterSource,
    band: BandKey,
    nodata_override: NodataOverride,
    cancel: &CancelToken,
) -> BandStatsOutcome {
    if cancel.is_cancelled() {
        return BandStatsOutcome::Cancelled;
    }
    let ctx = rt.decode_context_with_nodata(cancel, nodata_override);
    match source.band_stats(band, &ctx) {
        Ok(Some(stats)) => BandStatsOutcome::Ready(Arc::new(stats)),
        Ok(None) => BandStatsOutcome::Empty,
        Err(RasterError::Cancelled) => BandStatsOutcome::Cancelled,
        Err(RasterError::Io(ref io_err)) if io_err.is_offline() => BandStatsOutcome::Cancelled,
        Err(_) if cancel.is_cancelled() => BandStatsOutcome::Cancelled,
        Err(_) => BandStatsOutcome::Empty,
    }
}

fn build_stats_decode_job(
    source: Arc<dyn RasterSource>,
    nodata_override: NodataOverride,
    rt: Arc<OverlayRuntime>,
    cancel: CancelToken,
    pin: Option<RemotePin>,
    guard: StatsCompletionGuard,
) -> DecodeJob {
    let source_id = guard.source_id;
    let band = guard.band;
    let layer_tag = guard.layer_id.raw();
    let job_cancel = cancel.clone();
    DecodeJob {
        key: DecodeJobKey::BandStats {
            source: source_id,
            band,
            layer_tag,
        },
        priority: veldmap_core::tile::TilePriority::default(),
        queued_bytes: 16 * 1024,
        cancel,
        work: Box::new(move || {
            let _pin = pin;
            guard.finish(compute_band_stats_outcome(
                &rt,
                source.as_ref(),
                band,
                nodata_override,
                &job_cancel,
            ));
        }),
    }
}

struct StatsCompletionGuard {
    tx: Sender<BandStatsMsg>,
    wakeup: Wakeup,
    disarmed: Arc<AtomicBool>,
    cancel: CancelToken,
    layer_id: LayerId,
    job_id: u64,
    source_id: SourceId,
    band: BandKey,
    decode_rev: u32,
    outcome: Option<BandStatsOutcome>,
}

impl StatsCompletionGuard {
    fn finish(mut self, outcome: BandStatsOutcome) {
        self.outcome = Some(outcome);
    }
}

impl Drop for StatsCompletionGuard {
    fn drop(&mut self) {
        if self.disarmed.load(Ordering::Acquire) {
            return;
        }
        // If `TwoLaneDecodePool` pruned or skipped this queued job because its
        // cancel token fired (e.g. Pause / Metered), report `Cancelled` so
        // `BandStatsState::Loading` resets to `NotRequested` instead of
        // permanently poisoning `BandStatsState::Empty` (reserved for panics).
        let outcome = self.outcome.take().unwrap_or_else(|| {
            if self.cancel.is_cancelled() {
                BandStatsOutcome::Cancelled
            } else {
                BandStatsOutcome::Empty
            }
        });
        let _ = self.tx.send(BandStatsMsg {
            layer_id: self.layer_id,
            job_id: self.job_id,
            source_id: self.source_id,
            band: self.band,
            decode_rev: self.decode_rev,
            outcome,
        });
        (self.wakeup)();
    }
}

struct StatsJobParams {
    id: LayerId,
    job_id: u64,
    source_id: SourceId,
    band: BandKey,
    decode_rev: u32,
    nodata_override: NodataOverride,
    source: Arc<dyn RasterSource>,
    cancel: CancelToken,
    rt: Arc<OverlayRuntime>,
    disarmed: Arc<AtomicBool>,
    guard: StatsCompletionGuard,
}

fn spawn_remote_band_stats(params: StatsJobParams, live: LiveRemoteHandle, net: Arc<NetContext>) {
    let StatsJobParams {
        id,
        job_id,
        source_id,
        band,
        decode_rev,
        nodata_override,
        source: _initial_source,
        cancel,
        rt,
        disarmed,
        guard,
    } = params;
    let handle = net.handle().clone();
    handle.spawn(async move {
        if cancel.is_cancelled() {
            guard.finish(BandStatsOutcome::Cancelled);
            return;
        }
        let (source, pin) = match prefetch_live_remote_with_retry(&live, &net, &rt, &cancel, |s| {
            s.plan_band_stats_prefetch(band, nodata_override)
        })
        .await
        {
            Ok(pair) => pair,
            Err(LivePrefetchError::Cancelled | LivePrefetchError::Offline) => {
                guard.finish(BandStatsOutcome::Cancelled);
                return;
            }
            Err(LivePrefetchError::Busy) => {
                guard.finish(BandStatsOutcome::DeferredFull);
                return;
            }
            Err(LivePrefetchError::Plan(err)) => {
                tracing::warn!(
                    source = ?source_id,
                    ?band,
                    error = %err,
                    "Remote raster band-stats prefetch planning failed"
                );
                guard.finish(BandStatsOutcome::Empty);
                return;
            }
            Err(LivePrefetchError::Io(err)) => {
                tracing::warn!(
                    source = ?source_id,
                    ?band,
                    error = %err,
                    "Remote raster band-stats prefetch failed"
                );
                guard.finish(BandStatsOutcome::Empty);
                return;
            }
            Err(LivePrefetchError::Refresh(msg)) => {
                tracing::warn!(
                    source = ?source_id,
                    ?band,
                    error = %msg,
                    "Remote raster band-stats STAC 401/403 refresh failed"
                );
                guard.finish(BandStatsOutcome::Empty);
                return;
            }
        };
        if cancel.is_cancelled() {
            guard.finish(BandStatsOutcome::Cancelled);
            return;
        }

        // Route remote band_stats strictly to `remote_pool` (never `fast_pool`).
        // On rejection, send `DeferredFull` rather than silently disarming so
        // `BandStatsState` returns to `NotRequested` and retries after the
        // submit backoff window without spinning while saturated.
        let reject_tx = guard.tx.clone();
        let reject_wakeup = Arc::clone(&guard.wakeup);
        let job =
            build_stats_decode_job(source, nodata_override, Arc::clone(&rt), cancel, pin, guard);
        let disarm_on_reject = Arc::clone(&disarmed);
        let _ = rt.try_submit_guarded_with_reason(&rt.remote_pool, job, true, move |is_full| {
            disarm_on_reject.store(true, Ordering::Release);
            let outcome = if is_full {
                BandStatsOutcome::DeferredFull
            } else {
                BandStatsOutcome::Cancelled
            };
            let _ = reject_tx.send(BandStatsMsg {
                layer_id: id,
                job_id,
                source_id,
                band,
                decode_rev,
                outcome,
            });
            (reject_wakeup)();
        });
    });
}

fn submit_direct_band_stats(params: StatsJobParams) -> bool {
    let StatsJobParams {
        source,
        nodata_override,
        cancel,
        rt,
        disarmed,
        guard,
        ..
    } = params;
    let is_remote = source.is_remote();
    let job = build_stats_decode_job(
        source,
        nodata_override,
        Arc::clone(&rt),
        cancel,
        None,
        guard,
    );
    // Preserve pool isolation (`docs/decisions.md` §5): a remote source
    // without an async prefetch handle still routes to `remote_pool`.
    let pool = rt.pool_for_source(is_remote);
    let disarm_on_reject = Arc::clone(&disarmed);
    rt.try_submit_guarded(pool, job, true, move || {
        disarm_on_reject.store(true, Ordering::Release);
    })
}

/// Manages background sampled physical [`BandStats`] jobs submitted on
/// `fast_pool` (local rasters) or `NetContext` prefetch + `remote_pool`
/// (remote COGs) and applies completions back onto matching layers.
pub(in crate::layers) struct BandStatsTracker {
    next_job_id: u64,
    tx: Sender<BandStatsMsg>,
    rx: Receiver<BandStatsMsg>,
}

impl BandStatsTracker {
    pub(in crate::layers) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            next_job_id: 1,
            tx,
            rx,
        }
    }

    /// Submit a background band-statistics scan for `layer` if its active
    /// scientific stream still needs statistics. Returns `true` if `layer`
    /// entered `Loading` (so `LayerSummary::stats_loading` changed).
    pub(in crate::layers) fn request_if_needed(
        &mut self,
        layer: &mut OverlayLayer,
        runtime: &Arc<OverlayRuntime>,
    ) -> bool {
        let Some(band) = layer.needs_band_stats() else {
            return false;
        };
        let Some(asset) = layer.stats_target_asset() else {
            return false;
        };
        let id = layer.id();
        let source = asset.source();
        if source.is_remote() && runtime.is_auto_streaming_halted() {
            return false;
        }
        let source_id = asset.source_id();
        let decode_rev = asset.meta().spec.decode_rev;
        let nodata_override = asset.nodata_override();
        let live_remote = asset.live_remote();

        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        let cancel = if source.is_remote() {
            runtime.auto_stream_cancel_token().child_token()
        } else {
            runtime.shutdown.child_token()
        };
        layer.begin_stats_job(job_id, cancel.clone());

        // Load-bearing against `try_submit_guarded` queue-full rejection: if
        // submission fails, `disarmed` is flipped BEFORE `job` drops so
        // `StatsCompletionGuard::drop` does not send a spurious `Empty`
        // completion that would poison `BandStatsState::Empty`.
        let disarmed = Arc::new(AtomicBool::new(false));
        let guard = StatsCompletionGuard {
            tx: self.tx.clone(),
            wakeup: Arc::clone(&runtime.wakeup),
            disarmed: Arc::clone(&disarmed),
            cancel: cancel.clone(),
            layer_id: id,
            job_id,
            source_id,
            band,
            decode_rev,
            outcome: None,
        };
        let params = StatsJobParams {
            id,
            job_id,
            source_id,
            band,
            decode_rev,
            nodata_override,
            source: Arc::clone(&source),
            cancel,
            rt: Arc::clone(runtime),
            disarmed,
            guard,
        };

        if source.is_remote()
            && let (Some(live), Some(net)) = (live_remote, runtime.net())
        {
            spawn_remote_band_stats(params, live, net);
            true
        } else if !submit_direct_band_stats(params) {
            layer.cancel_stats_job();
            false
        } else {
            true
        }
    }

    /// Drain all completed background band-statistics messages into `stack`,
    /// returning `(scene_changed, summary_changed)`.
    pub(in crate::layers) fn drain_into(&self, stack: &mut LayerStack) -> (bool, bool) {
        let mut scene_changed = false;
        let mut summary_changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg.outcome {
                BandStatsOutcome::Ready(stats) => {
                    for layer in stack.layers_mut() {
                        if layer.has_single_source_rev(msg.source_id, msg.decode_rev)
                            && layer.apply_band_stats_ready(
                                msg.source_id,
                                msg.band,
                                Arc::clone(&stats),
                            )
                        {
                            scene_changed = true;
                            summary_changed = true;
                        }
                    }
                }
                BandStatsOutcome::Empty => {
                    if let Some(layer) = stack.get_mut(msg.layer_id)
                        && layer.has_single_source_rev(msg.source_id, msg.decode_rev)
                        && layer.apply_band_stats_empty(msg.source_id, msg.band, msg.job_id)
                    {
                        scene_changed = true;
                        summary_changed = true;
                    }
                }
                BandStatsOutcome::Cancelled => {
                    if let Some(layer) = stack.get_mut(msg.layer_id)
                        && layer.has_single_source_rev(msg.source_id, msg.decode_rev)
                        && layer.apply_band_stats_cancelled(msg.source_id, msg.band, msg.job_id)
                    {
                        scene_changed = true;
                        summary_changed = true;
                    }
                }
                BandStatsOutcome::DeferredFull => {
                    if let Some(layer) = stack.get_mut(msg.layer_id)
                        && layer.has_single_source_rev(msg.source_id, msg.decode_rev)
                    {
                        summary_changed |=
                            layer.apply_band_stats_cancelled(msg.source_id, msg.band, msg.job_id);
                    }
                }
            }
        }
        (scene_changed, summary_changed)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use veldmap_core::budget::MemoryBudget;
    use veldmap_core::geo::{Frame, Projection};
    use veldmap_core::sync::CancelToken;
    use veldmap_core::tile::{BandKey, PixelFormat, SourceFingerprint, SourceId, TileStreamSpec};
    use veldmap_net::{NetConfig, NetContext};
    use veldmap_raster::{
        BandInfo, BandSample, BandStats, DecodeContext, DecodePool, DecodePoolConfig,
        HISTOGRAM_BINS, LevelPlan, PyramidMeta, RasterDescription, RasterError, RasterSource,
        SampleType, ServeMode, TileEmit, stream_spec_for_band,
    };

    use crate::gpu_tiles::PendingUploads;
    use crate::layers::LayerInitOptions;
    use crate::layers::runtime::OverlayRuntimeDeps;

    use super::*;

    struct StubRemoteScientificSource {
        fp: SourceFingerprint,
        src: SourceId,
        desc: RasterDescription,
    }

    impl StubRemoteScientificSource {
        fn new_arc() -> Arc<dyn RasterSource> {
            let fp = SourceFingerprint::from_digest([0xAB; 32]);
            let src = SourceId::from_stable_key("stub-remote-scientific-band-stats");
            let desc = RasterDescription {
                width: 256,
                height: 256,
                bands: vec![BandInfo {
                    band_key: BandKey::Index(0),
                    index: 0,
                    name: Some("Band 1".to_owned()),
                    units: None,
                    pixel_format: PixelFormat::R32Float,
                    sample_type: SampleType::F32,
                    scale: 1.0,
                    offset: 0.0,
                    has_embedded_scale_offset: false,
                    nodata: None,
                    channels: 1,
                    has_alpha: false,
                    has_sparse_chunks: false,
                }],
                ties: Vec::new(),
                placement: None,
                geographic_crs: None,
                vertical_datum: None,
                vertical_units: None,
                vertical_units_explicit: false,
                binding_trouble: None,
                levels: vec![LevelPlan {
                    serve: ServeMode::Pointwise,
                    estimated_peak_bytes: 1024,
                    fits: true,
                }],
            };
            Arc::new(Self { fp, src, desc })
        }
    }

    impl RasterSource for StubRemoteScientificSource {
        fn fingerprint(&self) -> SourceFingerprint {
            self.fp
        }

        fn source_id(&self) -> SourceId {
            self.src
        }

        fn description(&self) -> &RasterDescription {
            &self.desc
        }

        fn is_remote(&self) -> bool {
            true
        }

        fn default_stream_spec(&self) -> TileStreamSpec {
            stream_spec_for_band(BandKey::Index(0), PixelFormat::R32Float)
        }

        fn pyramid_meta(&self, spec: TileStreamSpec) -> Result<PyramidMeta, RasterError> {
            Ok(PyramidMeta {
                source: self.src,
                spec,
                levels: self.desc.levels.clone(),
            })
        }

        fn pass_peak_bytes(&self, _spec: TileStreamSpec) -> u64 {
            1024
        }

        fn produce_pass(
            &self,
            _spec: TileStreamSpec,
            _ctx: &DecodeContext<'_>,
            _emit: TileEmit<'_>,
        ) -> Result<(), RasterError> {
            Ok(())
        }

        fn sample_band(
            &self,
            _spec: TileStreamSpec,
            _px: u32,
            _py: u32,
            _ctx: &DecodeContext<'_>,
        ) -> Result<BandSample, RasterError> {
            Ok(BandSample::Unavailable)
        }

        fn band_stats(
            &self,
            _band: BandKey,
            _ctx: &DecodeContext<'_>,
        ) -> Result<Option<BandStats>, RasterError> {
            Ok(Some(BandStats {
                min: 10.0,
                max: 200.0,
                p2: 15.0,
                p98: 195.0,
                db_min: None,
                db_max: None,
                db_p2: None,
                db_p98: None,
                sample_count: 1024,
                histogram: [0; HISTOGRAM_BINS],
                db_histogram: [0; HISTOGRAM_BINS],
            }))
        }
    }

    fn test_scientific_layer(id: u64) -> (OverlayLayer, SourceId, u32) {
        let source = StubRemoteScientificSource::new_arc();
        let source_id = source.source_id();
        let proj = Projection::from_epsg(32637).expect("UTM 37N");
        let frame = Frame::from_pixel_affine(
            proj,
            [10.0, 0.0, 500_000.0, 0.0, -10.0, 5_200_000.0],
            256,
            256,
        )
        .expect("valid frame");
        let layer = OverlayLayer::from_source(
            LayerId::from_raw_for_test(id),
            PathBuf::from("/tmp/remote_sci.tif"),
            source,
            frame,
            LayerInitOptions {
                visible: true,
                opacity: 1.0,
                crs_override: None,
                style: None,
                local_lens: None,
            },
            id,
        );
        let decode_rev = layer
            .single_asset()
            .expect("single asset")
            .meta()
            .spec
            .decode_rev;
        (layer, source_id, decode_rev)
    }

    #[test]
    fn cancelled_outcome_signals_change_for_rapid_toggle_reschedule_without_offline_spin() {
        let (layer, source_id, decode_rev) = test_scientific_layer(1);
        let layer_id = layer.id();
        let mut stack = LayerStack::default();
        stack.push(layer);

        let mut tracker = BandStatsTracker::new();
        let band = BandKey::Index(0);

        // Simulate an in-flight remote job that was cancelled by a rapid
        // Online -> Offline -> Online toggle whose Cancelled outcome arrives
        // after `on_offline_mode_changed(false)` already ran.
        stack
            .get_mut(layer_id)
            .expect("layer")
            .begin_stats_job(1, CancelToken::new());
        assert!(
            stack
                .get(layer_id)
                .expect("layer")
                .needs_band_stats()
                .is_none()
        );

        tracker
            .tx
            .send(BandStatsMsg {
                layer_id,
                job_id: 1,
                source_id,
                band,
                decode_rev,
                outcome: BandStatsOutcome::Cancelled,
            })
            .expect("send cancelled");

        assert_eq!(
            tracker.drain_into(&mut stack),
            (true, true),
            "Cancelled outcome resetting active Loading job must signal changed=true for reschedule"
        );
        assert_eq!(
            stack.get(layer_id).expect("layer").needs_band_stats(),
            Some(band),
            "stats_state must reset to NotRequested"
        );

        // A stale/duplicate Cancelled message must NOT report changed=true.
        tracker
            .tx
            .send(BandStatsMsg {
                layer_id,
                job_id: 1,
                source_id,
                band,
                decode_rev,
                outcome: BandStatsOutcome::Cancelled,
            })
            .expect("send stale cancelled");
        assert_eq!(
            tracker.drain_into(&mut stack),
            (false, false),
            "stale Cancelled outcome must not mark scene dirty"
        );

        // DeferredFull resets Loading -> NotRequested without setting scene_changed=true
        // immediately so queue-full retries wait for the backoff window, while
        // summary_changed=true keeps cached LayerSummary::stats_loading accurate.
        stack
            .get_mut(layer_id)
            .expect("layer")
            .begin_stats_job(2, CancelToken::new());
        tracker
            .tx
            .send(BandStatsMsg {
                layer_id,
                job_id: 2,
                source_id,
                band,
                decode_rev,
                outcome: BandStatsOutcome::DeferredFull,
            })
            .expect("send deferred full");
        assert_eq!(
            tracker.drain_into(&mut stack),
            (false, true),
            "DeferredFull must wait for submit backoff instead of immediately marking scene dirty"
        );
        assert_eq!(
            stack.get(layer_id).expect("layer").needs_band_stats(),
            Some(band)
        );

        // Dropping a `StatsCompletionGuard` without calling `finish` when its
        // cancel token is cancelled (e.g. `TwoLaneDecodePool` pruning a queued
        // remote job on `Pause / Metered`) must emit `Cancelled` so `Loading`
        // resets to `NotRequested` instead of permanently poisoning `Empty`.
        let cancelled_tok = CancelToken::new();
        stack
            .get_mut(layer_id)
            .expect("layer")
            .begin_stats_job(3, cancelled_tok.clone());
        cancelled_tok.cancel();
        let cancelled_guard = StatsCompletionGuard {
            tx: tracker.tx.clone(),
            wakeup: Arc::new(|| {}),
            disarmed: Arc::new(AtomicBool::new(false)),
            cancel: cancelled_tok,
            layer_id,
            job_id: 3,
            source_id,
            band,
            decode_rev,
            outcome: None,
        };
        drop(cancelled_guard);
        assert_eq!(
            tracker.drain_into(&mut stack),
            (true, true),
            "cancelled guard drop must emit Cancelled and mark scene dirty"
        );
        assert_eq!(
            stack.get(layer_id).expect("layer").needs_band_stats(),
            Some(band),
            "cancelled guard drop must reset Loading -> NotRequested (never poison Empty)"
        );

        // Build runtime to verify:
        // (1) while offline, `request_if_needed` does not resubmit (zero spin loop),
        // (2) once online, `request_if_needed` submits and completes with Ready stats.
        let budget = MemoryBudget::default();
        let shutdown = CancelToken::new();
        let pool_cfg = DecodePoolConfig {
            worker_count: 1,
            max_pending_jobs: 8,
            max_pending_bytes: 1024 * 1024,
        };
        let fast_pool = DecodePool::spawn_named("test-stats-fast", pool_cfg, shutdown.clone());
        let bulk_pool = DecodePool::spawn_named("test-stats-bulk", pool_cfg, shutdown.clone());
        let remote_pool = DecodePool::spawn_named("test-stats-remote", pool_cfg, shutdown.clone());
        let mut pending = PendingUploads::with_max_queued_bytes(budget.queued_upload_bytes);
        let done_tx = pending.sender().expect("upload sender");
        let wakeup: Wakeup = Arc::new(|| {});

        let mut net_cfg = NetConfig::from_budget(&budget);
        net_cfg.start_offline = true;
        let net = Arc::new(NetContext::new(net_cfg).expect("net"));
        let runtime = Arc::new(OverlayRuntime::new(OverlayRuntimeDeps {
            budget,
            disk_cache: None,
            tile_writer: None,
            net: Some(Arc::clone(&net)), // started offline
            cog_header_cache: None,
            fast_pool: fast_pool.handle(),
            bulk_pool: bulk_pool.handle(),
            remote_pool: remote_pool.handle(),
            done_tx,
            wakeup,
            shutdown: shutdown.clone(),
        }));
        assert!(runtime.is_offline());

        // Offline: request_if_needed skips remote source cleanly (no job, no spin).
        assert!(!tracker.request_if_needed(stack.get_mut(layer_id).expect("layer"), &runtime));
        assert_eq!(
            stack.get(layer_id).expect("layer").needs_band_stats(),
            Some(band),
            "offline remote request must stay NotRequested without spawning a job"
        );
        assert_eq!(tracker.drain_into(&mut stack), (false, false));

        // Online: open NetworkGate, request_if_needed submits to remote_pool and succeeds.
        net.set_offline(false);
        assert!(!runtime.is_offline());

        assert!(tracker.request_if_needed(stack.get_mut(layer_id).expect("layer"), &runtime));
        assert!(
            stack
                .get(layer_id)
                .expect("layer")
                .needs_band_stats()
                .is_none(),
            "online request must transition to Loading"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while !tracker.drain_into(&mut stack).0 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for rescheduled band_stats Ready completion"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let stats = stack
            .get(layer_id)
            .expect("layer")
            .style()
            .scientific()
            .stats()
            .expect("band stats ready after reschedule");
        assert_eq!(stats.min, 10.0);
        assert_eq!(stats.max, 200.0);

        shutdown.cancel();
        pending.close();
        drop(runtime);
        remote_pool.shutdown();
        bulk_pool.shutdown();
        fast_pool.shutdown();
        let Ok(net) = Arc::try_unwrap(net) else {
            panic!("net should have no remaining references");
        };
        net.shutdown();
    }
}
