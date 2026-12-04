use std::time::Duration;

use veldmap_core::tile::{PlanetaryScheme, QuadTileId, TilePriority};

use crate::limiter::PermitDenied;

use super::failures::{MAX_FAILURE_ENTRIES, transient_backoff_delay};
use super::*;

fn wanted_map(keys: impl IntoIterator<Item = TileKey>) -> HashMap<TileKey, TilePriority> {
    keys.into_iter()
        .map(|k| (k, TilePriority::LEAF_DEFAULT))
        .collect()
}

fn active_state(spec: &Arc<LiveBasemapSpec>, has_disk_cache: bool) -> PipelineState {
    let mut st = PipelineState::new(has_disk_cache);
    st.specs.insert(spec.source_id(), Arc::clone(spec));
    st.counters.entry(spec.source_id()).or_default();
    st
}

#[test]
fn expired_backoffs_route_directly_to_http_or_disk_queues() {
    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let mut st = active_state(&spec, true);
    let now = Instant::now();
    let http_key = spec.wm_key(4, 1, 2);
    let disk_key = spec.wm_key(4, 2, 2);

    st.last_wanted.insert(http_key, TilePriority::LEAF_DEFAULT);
    st.last_wanted.insert(disk_key, TilePriority::LEAF_DEFAULT);

    st.failures.insert_backoff(
        http_key,
        BackoffEntry {
            until: now - Duration::from_secs(1),
            retry_disk: false,
        },
        now,
        &st.last_wanted,
    );
    st.failures.insert_backoff(
        disk_key,
        BackoffEntry {
            until: now - Duration::from_secs(1),
            retry_disk: true,
        },
        now,
        &st.last_wanted,
    );

    st.prune_expired_backoffs(now);
    assert!(st.pending.contains_http(&http_key));
    assert!(!st.pending.contains_disk(&http_key));
    assert!(st.pending.contains_disk(&disk_key));
    assert!(!st.pending.contains_http(&disk_key));
}

#[test]
fn retry_failed_preserves_204_empty_and_ignores_stale_generations() {
    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let mut st = active_state(&spec, true);
    let empty_key = spec.wm_key(4, 3, 2);
    let terminal_key = spec.wm_key(4, 4, 2);
    st.last_wanted
        .insert(terminal_key, TilePriority::LEAF_DEFAULT);

    let shutdown = CancelToken::new();
    let (empty_gen, _) = st.register_in_flight_for_test(empty_key, &shutdown);
    assert_eq!(
        st.mark_empty_204(empty_key, empty_gen.wrapping_add(99)),
        Transition::Stale
    );
    assert_eq!(
        st.mark_empty_204(empty_key, empty_gen),
        Transition::APPLIED_WAKEUP
    );
    st.last_wanted.insert(empty_key, TilePriority::LEAF_DEFAULT);

    let (term_gen, _) = st.register_in_flight_for_test(terminal_key, &shutdown);
    assert_eq!(
        st.mark_terminal_failure(
            terminal_key,
            term_gen.wrapping_add(99),
            Some("stale".to_owned())
        ),
        Transition::Stale
    );
    assert_eq!(
        st.mark_terminal_failure(terminal_key, term_gen, Some("bad".to_owned())),
        Transition::APPLIED_WAKEUP
    );

    st.retry_failed();
    assert_eq!(
        st.failures.failure_marker(&empty_key),
        Some(FailureMarker::Empty)
    );
    assert!(!st.failures.has_failure(&terminal_key));
    assert!(st.pending.contains_disk(&terminal_key));
}

#[test]
fn active_root_stays_pinned_across_reconcile_and_backoff_expiry() {
    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let mut st = active_state(&spec, true);
    let now = Instant::now();
    let root_key = spec.wm_key(0, 0, 0);

    let mut initial_wanted = HashMap::new();
    initial_wanted.insert(root_key, TilePriority::PINNED_ROOT);
    st.reconcile_wanted(&initial_wanted, &|_| false, now);
    assert!(st.pending.contains_disk(&root_key));

    let empty_wanted = HashMap::new();
    st.reconcile_wanted(&empty_wanted, &|_| false, now);
    assert!(
        st.pending.contains_disk(&root_key),
        "active root must remain pinned in pending.disk until ready"
    );

    let backoff_until = now + Duration::from_secs(5);
    st.failures.insert_backoff(
        root_key,
        BackoffEntry {
            until: backoff_until,
            retry_disk: true,
        },
        now,
        &st.last_wanted,
    );
    let cancel = CancelToken::new();
    let planned = st.plan_dispatch(4, &cancel, &cancel, false, now, |_| Ok(()));
    assert!(planned.disk_tasks.is_empty());
    assert!(planned.http_tasks.is_empty());
    assert_eq!(planned.earliest_wakeup, Some(backoff_until));

    st.pending.clear();
    st.reconcile_wanted(&empty_wanted, &|_| false, now + Duration::from_secs(6));
    assert!(
        st.pending.contains_disk(&root_key),
        "expired retry_disk backoff for pinned active root must re-queue"
    );
}

#[test]
fn failure_cap_eviction_never_drops_active_backoffs() {
    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let mut st = active_state(&spec, true);
    let now = Instant::now();
    let shutdown = CancelToken::new();

    let active_backoff = spec.wm_key(5, 0, 0);
    st.last_wanted
        .insert(active_backoff, TilePriority::LEAF_DEFAULT);
    let (bo_gen, _) = st.register_in_flight_for_test(active_backoff, &shutdown);
    assert_eq!(
        st.mark_transient_backoff(
            active_backoff,
            bo_gen,
            TransientBackoffParams {
                now,
                base_backoff: Duration::from_secs(2),
                max_backoff: Duration::from_secs(15),
                retry_after: Some(Duration::from_secs(10)),
                offline: false,
                error_msg: None,
            },
        )
        .0,
        Transition::APPLIED_WAKEUP
    );

    for i in 0..(MAX_FAILURE_ENTRIES as u32 + 16) {
        let k = spec.wm_key(12, i, 0);
        st.insert_failure(k, FailureMarker::Terminal);
    }
    assert!(st.failures.failure_len() <= MAX_FAILURE_ENTRIES);
    assert!(st.failures.has_backoff(&active_backoff));
}

#[test]
fn mark_empty_204_wakes_ui_and_clears_offline_status() {
    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let mut st = active_state(&spec, true);
    let key = spec.wm_key(3, 1, 2);
    let shutdown = CancelToken::new();

    st.counters.entry(spec.source_id()).or_default().offline = true;
    st.last_wanted.insert(key, TilePriority::LEAF_DEFAULT);
    let (gen_id, _) = st.register_in_flight_for_test(key, &shutdown);

    let stale = st.mark_empty_204(key, gen_id.wrapping_add(1));
    assert_eq!(stale, Transition::Stale);
    assert!(!stale.is_applied());
    assert!(!stale.should_wakeup());
    assert!(st.status_for_source(spec.source_id()).offline);
    assert_eq!(st.status().in_flight, 1);

    let applied = st.mark_empty_204(key, gen_id);
    assert_eq!(applied, Transition::Applied { wakeup: true });
    assert!(applied.is_applied());
    assert!(applied.should_wakeup());
    assert!(!st.status_for_source(spec.source_id()).offline);
    assert_eq!(st.status().in_flight, 0);
    assert_eq!(st.failures.failure_marker(&key), Some(FailureMarker::Empty));
}

#[test]
fn reconcile_wanted_routes_expired_backoffs_and_skips_ready_roots() {
    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let mut st = active_state(&spec, true);
    let now = Instant::now();

    let root_key = spec.wm_key(0, 0, 0);
    let http_retry_key = spec.wm_key(4, 1, 1);
    let disk_retry_key = spec.wm_key(4, 2, 1);

    st.failures.insert_backoff(
        root_key,
        BackoffEntry {
            until: now - Duration::from_secs(1),
            retry_disk: true,
        },
        now,
        &st.last_wanted,
    );
    st.failures.insert_backoff(
        http_retry_key,
        BackoffEntry {
            until: now - Duration::from_secs(1),
            retry_disk: false,
        },
        now,
        &st.last_wanted,
    );
    st.failures.insert_backoff(
        disk_retry_key,
        BackoffEntry {
            until: now - Duration::from_secs(1),
            retry_disk: true,
        },
        now,
        &st.last_wanted,
    );

    let wanted = wanted_map([http_retry_key, disk_retry_key]);
    st.reconcile_wanted(&wanted, &|k| *k == root_key, now);

    assert!(!st.pending.contains_disk(&root_key));
    assert!(!st.pending.contains_http(&root_key));
    assert!(st.pending.contains_http(&http_retry_key));
    assert!(!st.pending.contains_disk(&http_retry_key));
    assert!(st.pending.contains_disk(&disk_retry_key));
    assert!(!st.pending.contains_http(&disk_retry_key));
}

#[test]
fn reconcile_without_disk_cache_routes_eligible_keys_directly_to_http() {
    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let other_spec = LiveBasemapSpec::nasa_gibs_blue_marble();
    let mut st = active_state(&spec, false);

    let eligible_key = spec.wm_key(2, 0, 0);
    let suppressed_key = spec.wm_key(2, 1, 0);
    let wrong_source_key = other_spec.wm_key(2, 0, 0);

    st.insert_failure(suppressed_key, FailureMarker::Terminal);
    let wanted = wanted_map([eligible_key, suppressed_key, wrong_source_key]);
    let now = Instant::now();
    st.reconcile_wanted(&wanted, &|_| false, now);

    let cancel = CancelToken::new();
    let planned = st.plan_dispatch(4, &cancel, &cancel, false, now, |_| {
        Err::<(), _>(PermitDenied::Saturated)
    });
    assert!(planned.disk_tasks.is_empty());
    assert!(planned.http_tasks.is_empty());
    assert!(st.pending.is_disk_empty());
    assert!(st.pending.contains_http(&eligible_key));
    assert!(!st.pending.contains_http(&suppressed_key));
    assert!(!st.pending.contains_http(&wrong_source_key));
}

#[test]
fn plan_dispatch_carries_quad_id_and_defers_cooled_down_hosts() {
    let spec = LiveBasemapSpec::eox_sentinel2_cloudless();
    let now = Instant::now();
    let shutdown = CancelToken::new();

    let id0 = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 1,
        x: 0,
        y: 0,
    };
    let id1 = QuadTileId {
        scheme: PlanetaryScheme::WebMercator,
        level: 1,
        x: 1,
        y: 0,
    };
    let k0 = spec.tile_key(id0);
    let k1 = spec.tile_key(id1);

    // With disk cache enabled, disk tasks are planned with unpacked QuadTileId
    // and transition atomically to in_flight.
    let mut disk_st = PipelineState::new(true);
    disk_st.set_active_specs([spec.clone()]);
    disk_st.reconcile_wanted(&wanted_map([k0, k1]), &|_| false, now);
    let disk_batch = disk_st.plan_dispatch(1, &shutdown, &shutdown, true, now, |_| Ok(()));
    assert_eq!(disk_batch.disk_tasks.len(), 1);
    assert_eq!(disk_batch.disk_tasks[0].target.key, k0);
    assert_eq!(disk_batch.disk_tasks[0].target.id, id0);
    assert!(disk_batch.http_tasks.is_empty());
    assert_eq!(disk_st.status().in_flight, 1);

    // Without disk cache, tiles route straight to HTTP and respect host cooldown.
    let mut http_st = PipelineState::new(false);
    http_st.set_active_specs([spec.clone()]);
    http_st.reconcile_wanted(&wanted_map([k1]), &|_| false, now);
    // Offline mode suppresses HTTP dispatch while preserving pending HTTP queue.
    let offline_batch = http_st.plan_dispatch(4, &shutdown, &shutdown, true, now, |_| Ok(()));
    assert!(offline_batch.http_tasks.is_empty());
    assert!(http_st.pending.contains_http(&k1));

    let cooldown_until = now + Duration::from_secs(10);
    let blocked_host = spec.host_for(id1).to_owned();
    let deferred = http_st.plan_dispatch(4, &shutdown, &shutdown, false, now, |host| {
        if host == blocked_host {
            Err(PermitDenied::Cooldown(cooldown_until))
        } else {
            Ok(())
        }
    });
    assert!(deferred.disk_tasks.is_empty());
    assert!(deferred.http_tasks.is_empty());
    assert_eq!(deferred.earliest_wakeup, Some(cooldown_until));
    assert!(http_st.pending.contains_http(&k1));

    // After cooldown expires, HTTP task is planned with exact QuadTileId and in_flight entry.
    let http_batch =
        http_st.plan_dispatch(4, &shutdown, &shutdown, false, cooldown_until, |_| Ok(42u8));
    assert_eq!(http_batch.http_tasks.len(), 1);
    assert_eq!(http_batch.http_tasks[0].target.key, k1);
    assert_eq!(http_batch.http_tasks[0].target.id, id1);
    assert_eq!(http_batch.http_tasks[0].permit, 42u8);
    assert_eq!(http_st.status().in_flight, 1);
}

#[test]
fn multi_source_isolates_status_cross_spec_cooldowns_pin_root_and_incremental_updates() {
    use crate::basemap::CustomBasemapConfig;

    let base_spec = LiveBasemapSpec::nasa_gibs_blue_marble(); // pin_root = true
    let overlay_spec = LiveBasemapSpec::custom(CustomBasemapConfig {
        name: "Cadastral Overlay",
        url_template: "https://overlay.example.test/{z}/{x}/{y}.png",
        api_key: "",
        tms_flip_y: false,
        max_level: 18,
        attribution: "Cadastral",
    })
    .expect("valid overlay spec")
    .with_pin_root(false)
    .with_premultiplied_alpha(true);

    let now = Instant::now();
    let shutdown = CancelToken::new();
    let mut st = PipelineState::new(false);
    st.set_active_specs([base_spec.clone(), overlay_spec.clone()]);

    let base_root = base_spec.wm_key(0, 0, 0);
    let base_tile = base_spec.wm_key(2, 1, 1);
    let overlay_root = overlay_spec.wm_key(0, 0, 0);
    let mut overlay_tile = overlay_spec.wm_key(1, 0, 0);
    overlay_tile.decode_rev = 1;

    // 1. pin_root = false: overlay root is NOT pinned across reconcile_wanted,
    //    whereas base_spec's pin_root = true keeps base_root pinned.
    st.reconcile_wanted(&wanted_map([base_root, overlay_root]), &|_| false, now);
    assert!(st.pending.contains_http(&base_root));
    assert!(st.pending.contains_http(&overlay_root));
    st.reconcile_wanted(&HashMap::new(), &|_| false, now);
    assert!(
        st.pending.contains_http(&base_root),
        "Pass-1 pin_root=true must stay pinned"
    );
    assert!(
        !st.pending.contains_http(&overlay_root),
        "Pass-2 pin_root=false must not stay pinned when dropped from wanted"
    );

    // 2. Cross-spec total_hosts: overlay_tile (coarser z=1) hits a 429 cooldown
    //    on overlay.example.test, yet base_tile (finer z=2) on gibs.earthdata.nasa.gov
    //    MUST still dispatch in the exact same plan_dispatch batch!
    st.reconcile_wanted(&wanted_map([overlay_tile, base_tile]), &|_| false, now);
    let cooldown_until = now + Duration::from_secs(30);
    let batch = st.plan_dispatch(4, &shutdown, &shutdown, false, now, |host| {
        if host == "overlay.example.test" {
            Err(PermitDenied::Cooldown(cooldown_until))
        } else {
            Ok(host.to_owned())
        }
    });
    assert!(
        batch.http_tasks.iter().any(|t| t.target.key == base_tile),
        "healthy Pass-1 host must not be stalled by cooled-down Pass-2 overlay host"
    );
    assert!(
        st.pending.contains_http(&overlay_tile),
        "cooled-down overlay tile remains deferred in pending.http"
    );

    // 3. Per-source status isolation: failing overlay_tile offline must NEVER
    //    mark base_spec offline or increment base_spec.failed_count!
    let (ov_gen, _ov_tok) = st.register_in_flight_for_test(overlay_tile, &shutdown);
    assert_eq!(
        st.mark_transient_backoff(
            overlay_tile,
            ov_gen,
            TransientBackoffParams {
                now,
                base_backoff: Duration::from_secs(2),
                max_backoff: Duration::from_secs(15),
                retry_after: None,
                offline: true,
                error_msg: Some("overlay unreachable".to_owned()),
            },
        )
        .0,
        Transition::APPLIED_WAKEUP
    );
    let base_status = st.status_for_source(base_spec.source_id());
    let ov_status = st.status_for_source(overlay_spec.source_id());
    assert!(!base_status.offline);
    assert_eq!(base_status.failed_count, 0);
    assert_eq!(base_status.last_error, None);
    assert!(ov_status.offline);
    assert_eq!(ov_status.failed_count, 1);
    assert_eq!(ov_status.last_error.as_deref(), Some("overlay unreachable"));

    // 4. Incremental set_active_specs: removing overlay_spec keeps in-flight
    //    Pass-1 tiles untouched and cancels zero Pass-1 tokens.
    let (cancelled, hosts) = st
        .set_active_specs([base_spec.clone()])
        .expect("removing overlay must produce diff");
    assert!(
        cancelled.is_empty(),
        "Pass-1 in-flight tasks must not be cancelled"
    );
    assert!(hosts.contains(&"overlay.example.test".to_owned()));
    assert!(!hosts.contains(&"gibs.earthdata.nasa.gov".to_owned()));
    assert!(st.status_for_source(base_spec.source_id()).in_flight >= 1);
}

#[test]
fn reconcile_wanted_retains_in_flight_ancestors_mid_zoom_until_finer_carrier_ready() {
    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let mut st = active_state(&spec, false);
    let now = Instant::now();
    let shutdown = CancelToken::new();

    // Zooming rapidly from z=5 -> z=10 while z=5 is already in-flight and
    // another unrelated z=5 sibling is also in-flight.
    let anc_z5 = spec.wm_key(5, 16, 10);
    let unrelated_z5 = spec.wm_key(5, 0, 0);
    let mid_z6 = spec.wm_key(6, 16 << 1, 10 << 1);
    let leaf_z10 = spec.wm_key(10, 16 << 5, 10 << 5);
    let pass2_leaf_z10 = TileKey {
        decode_rev: 1,
        ..leaf_z10
    };

    let (_g1, tok_anc) = st.register_in_flight_for_test(anc_z5, &shutdown);
    let (_g2, tok_unrel) = st.register_in_flight_for_test(unrelated_z5, &shutdown);

    // Mid-zoom: wanted set has z=10 (NOT z=5!). In-flight ancestor `anc_z5`
    // MUST stay alive, while unrelated `unrelated_z5` IS cancelled.
    let wanted = HashMap::from([(leaf_z10, TilePriority::leaf(10))]);
    let cancelled = st
        .reconcile_wanted(&wanted, &|_| false, now)
        .expect("reconcile");
    assert_eq!(cancelled.len(), 1);
    for tok in cancelled {
        tok.cancel();
    }
    assert!(
        !tok_anc.is_cancelled() && st.in_flight.contains(&anc_z5),
        "in-flight ancestor of wanted leaf must not be cancelled mid-zoom"
    );
    assert!(
        tok_unrel.is_cancelled() && !st.in_flight.contains(&unrelated_z5),
        "unrelated in-flight tile must be cancelled promptly"
    );

    // Once a strictly finer ancestor (`mid_z6`) becomes ready in VRAM/uploads,
    // `anc_z5` is superseded and SHOULD be cancelled cleanly.
    let cancelled2 = st
        .reconcile_wanted(&wanted, &|k| *k == mid_z6, now)
        .expect("reconcile with finer carrier");
    assert_eq!(cancelled2.len(), 1);
    for tok in cancelled2 {
        tok.cancel();
    }
    assert!(
        tok_anc.is_cancelled() && !st.in_flight.contains(&anc_z5),
        "in-flight ancestor must cancel once a strictly finer ancestor is ready"
    );

    // Stream partition isolation: a Pass-2 (`decode_rev = 1`) wanted leaf must
    // NOT retain a Pass-1 (`decode_rev = 0`) in-flight ancestor.
    let (_g3, tok_pass1) = st.register_in_flight_for_test(anc_z5, &shutdown);
    let pass2_wanted = HashMap::from([(pass2_leaf_z10, TilePriority::leaf(10))]);
    let cancelled3 = st
        .reconcile_wanted(&pass2_wanted, &|_| false, now)
        .expect("reconcile cross-stream");
    assert_eq!(cancelled3.len(), 1);
    for tok in cancelled3 {
        tok.cancel();
    }
    assert!(tok_pass1.is_cancelled());
}

#[test]
fn plan_dispatch_dispatches_center_z10_leaf_ahead_of_peripheral_z8_leaf() {
    let spec = LiveBasemapSpec::eox_sentinel2_cloudless();
    let now = Instant::now();
    let shutdown = CancelToken::new();

    let mut st = PipelineState::new(false);
    st.set_active_specs([spec.clone()]);

    let center_z10 = spec.wm_key(10, 512, 512);
    let peripheral_z8 = spec.wm_key(8, 2, 2);
    let coarse_z4 = spec.wm_key(4, 8, 8);

    let r_center = TilePriority::dist_rank_from_dist_sq(10.0);
    let r_far = TilePriority::dist_rank_from_dist_sq(1.0e12);
    let wanted = HashMap::from([
        (peripheral_z8, TilePriority::leaf(r_far)),
        (center_z10, TilePriority::leaf(r_center)),
        (coarse_z4, TilePriority::coarse_ancestor(r_center)),
    ]);
    st.reconcile_wanted(&wanted, &|_| false, now);

    // Allow 1 permit per dispatch to observe exact dispatch ordering.
    let mut order = Vec::new();
    for _ in 0..3 {
        let mut issued = false;
        let batch = st.plan_dispatch(4, &shutdown, &shutdown, false, now, |_| {
            if !issued {
                issued = true;
                Ok(())
            } else {
                Err(PermitDenied::Saturated)
            }
        });
        assert_eq!(batch.http_tasks.len(), 1);
        order.push(batch.http_tasks[0].target.key);
    }
    assert_eq!(
        order,
        vec![coarse_z4, center_z10, peripheral_z8],
        "dispatch must send coarse ancestor first, then center z10 ahead of peripheral z8"
    );
}

#[test]
fn exponential_transient_retry_backoff_progresses_2s_5s_12s_capped_at_15s_and_resets() {
    let base = Duration::from_secs(2);
    let cap = Duration::from_secs(15);
    assert_eq!(
        transient_backoff_delay(base, cap, 0),
        Duration::from_secs(2)
    );
    assert_eq!(
        transient_backoff_delay(base, cap, 1),
        Duration::from_secs(5)
    );
    assert_eq!(
        transient_backoff_delay(base, cap, 2),
        Duration::from_secs(12)
    );
    assert_eq!(
        transient_backoff_delay(base, cap, 3),
        Duration::from_secs(15)
    );
    assert_eq!(
        transient_backoff_delay(base, cap, 9),
        Duration::from_secs(15)
    );
    // Extreme base durations must stay monotonic (>= base) without halving on overflow.
    assert_eq!(
        transient_backoff_delay(Duration::MAX, Duration::MAX, 1),
        Duration::MAX
    );

    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let mut st = active_state(&spec, false);
    let key = spec.wm_key(6, 12, 20);
    st.last_wanted.insert(key, TilePriority::LEAF_DEFAULT);
    let shutdown = CancelToken::new();
    let mut t = Instant::now();

    let expected_delays = [
        Duration::from_secs(2),
        Duration::from_secs(5),
        Duration::from_secs(12),
        Duration::from_secs(15),
        Duration::from_secs(15),
    ];
    for (idx, expected) in expected_delays.into_iter().enumerate() {
        let (gen_id, _) = st.register_in_flight_for_test(key, &shutdown);
        let (tr, scheduled) = st.mark_transient_backoff(
            key,
            gen_id,
            TransientBackoffParams {
                now: t,
                base_backoff: base,
                max_backoff: cap,
                retry_after: None,
                offline: false,
                error_msg: Some("HTTP 503".to_owned()),
            },
        );
        assert_eq!(tr, Transition::APPLIED_WAKEUP);
        let scheduled = scheduled.expect("backoff scheduled");
        assert_eq!(scheduled.attempt, idx as u8);
        let max_jittered = expected + expected / 4;
        assert!(
            scheduled.delay >= expected && scheduled.delay <= max_jittered,
            "jittered delay {:?} must lie within [{:?}, {:?}]",
            scheduled.delay,
            expected,
            max_jittered
        );
        assert_eq!(scheduled.until, t + scheduled.delay);

        // Expire backoff cleanly so the tile re-queues for the next attempt
        // while retaining its consecutive transient failure count.
        t = scheduled.until;
        st.prune_expired_backoffs(t);
        assert!(st.pending.contains_http(&key));
        let _ = st.pending.pop_http();
    }

    // Successful completion resets the transient failure counter back to 2s (+0..25% jitter).
    let (ok_gen, _) = st.register_in_flight_for_test(key, &shutdown);
    assert_eq!(
        st.mark_completed(key, ok_gen, false),
        Transition::APPLIED_SILENT
    );
    st.last_wanted.insert(key, TilePriority::LEAF_DEFAULT);
    let (next_gen, _) = st.register_in_flight_for_test(key, &shutdown);
    let (_, scheduled) = st.mark_transient_backoff(
        key,
        next_gen,
        TransientBackoffParams {
            now: t,
            base_backoff: base,
            max_backoff: cap,
            retry_after: None,
            offline: false,
            error_msg: None,
        },
    );
    let reset = scheduled.expect("reset backoff");
    assert_eq!(reset.attempt, 0);
    assert!(
        reset.delay >= Duration::from_secs(2) && reset.delay <= Duration::from_millis(2500),
        "completion must reset exponential backoff back to initial 2s + jitter, got {:?}",
        reset.delay
    );

    // 16 synchronized tile failures must spread deadlines deterministically
    // across [base, base * 1.25] instead of storming at a single instant.
    let mut distinct_delays = HashSet::new();
    for x in 0..16u32 {
        let k = spec.wm_key(8, x, 5);
        st.last_wanted.insert(k, TilePriority::LEAF_DEFAULT);
        let (g, _) = st.register_in_flight_for_test(k, &shutdown);
        let (_, sched) = st.mark_transient_backoff(
            k,
            g,
            TransientBackoffParams {
                now: t,
                base_backoff: base,
                max_backoff: cap,
                retry_after: None,
                offline: false,
                error_msg: None,
            },
        );
        let d = sched.expect("storm tile backoff").delay;
        assert!(d >= base && d <= base + base / 4);
        distinct_delays.insert(d);
    }
    assert!(
        distinct_delays.len() > 1,
        "deterministic jitter must spread synchronized 16-tile failures across distinct deadlines"
    );
}

#[test]
fn failure_tracker_backoffs_cap_prunes_expired_then_unwanted_entries() {
    let spec = Arc::new(LiveBasemapSpec::eox_sentinel2_cloudless());
    let mut st = active_state(&spec, false);
    let now = Instant::now();

    // Seed one active wanted backoff that must survive cap pruning.
    let wanted_key = spec.wm_key(6, 0, 0);
    st.last_wanted
        .insert(wanted_key, TilePriority::LEAF_DEFAULT);
    st.failures.insert_backoff(
        wanted_key,
        BackoffEntry {
            until: now + Duration::from_secs(30),
            retry_disk: false,
        },
        now,
        &st.last_wanted,
    );

    // Fill backoffs past MAX_FAILURE_ENTRIES with a mix of expired and unwanted entries.
    for i in 0..(MAX_FAILURE_ENTRIES as u32 + 32) {
        let k = spec.wm_key(12, i, 1);
        let until = if i % 2 == 0 {
            now - Duration::from_secs(1)
        } else {
            now + Duration::from_secs(15)
        };
        st.failures.insert_backoff(
            k,
            BackoffEntry {
                until,
                retry_disk: false,
            },
            now,
            &st.last_wanted,
        );
        assert!(st.failures.backoff_len() <= MAX_FAILURE_ENTRIES);
    }

    assert!(
        st.failures.has_backoff(&wanted_key),
        "active wanted backoff must survive cap pruning of expired/unwanted entries"
    );
}
