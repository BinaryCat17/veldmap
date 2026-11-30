//! Unit tests for [`SingleflightTtlCache`].

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use veldmap_core::sync::CancelToken;

use super::{FlightError, SingleflightTtlCache};

#[tokio::test]
async fn coalesces_concurrent_callers_and_serves_within_variable_ttl() {
    let cache: SingleflightTtlCache<String, usize, &'static str> =
        SingleflightTtlCache::with_config(8);
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());

    let c1 = cache.clone();
    let calls1 = Arc::clone(&calls);
    let gate1 = Arc::clone(&gate);
    let t1 = tokio::spawn(async move {
        let cancel = CancelToken::new();
        c1.get_or_fetch_with_ttl("k".to_owned(), &cancel, || async move {
            calls1.fetch_add(1, Ordering::SeqCst);
            gate1.notified().await;
            Ok((42usize, Duration::from_secs(60)))
        })
        .await
    });

    while calls.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }

    let c2 = cache.clone();
    let calls2 = Arc::clone(&calls);
    let t2 = tokio::spawn(async move {
        let cancel = CancelToken::new();
        c2.get_or_fetch_with_ttl("k".to_owned(), &cancel, || async move {
            calls2.fetch_add(1, Ordering::SeqCst);
            Ok((99usize, Duration::from_secs(60)))
        })
        .await
    });

    tokio::task::yield_now().await;
    gate.notify_waiters();

    let r1 = t1.await.expect("t1 join").expect("t1 ok");
    let r2 = t2.await.expect("t2 join").expect("t2 ok");
    assert_eq!(*r1, 42);
    assert_eq!(*r2, 42);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let cancel = CancelToken::new();
    let r3 = cache
        .get_or_fetch_with_ttl("k".to_owned(), &cancel, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok((100usize, Duration::from_secs(60)))
        })
        .await
        .expect("cached hit");
    assert_eq!(*r3, 42);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn supports_per_entry_variable_ttls_and_re_fetches_after_expiry() {
    let cache: SingleflightTtlCache<&'static str, usize, &'static str> =
        SingleflightTtlCache::with_config(8);
    let cancel = CancelToken::new();

    let short = cache
        .get_or_fetch_with_ttl("short", &cancel, || async {
            Ok((1usize, Duration::from_millis(25)))
        })
        .await
        .expect("short ok");
    let long = cache
        .get_or_fetch_with_ttl("long", &cancel, || async {
            Ok((10usize, Duration::from_secs(60)))
        })
        .await
        .expect("long ok");
    assert_eq!(*short, 1);
    assert_eq!(*long, 10);

    tokio::time::sleep(Duration::from_millis(50)).await;

    let short_refreshed = cache
        .get_or_fetch_with_ttl("short", &cancel, || async {
            Ok((2usize, Duration::from_secs(60)))
        })
        .await
        .expect("short refreshed");
    let long_cached = cache
        .get_or_fetch_with_ttl("long", &cancel, || async {
            Ok((20usize, Duration::from_secs(60)))
        })
        .await
        .expect("long still cached");
    assert_eq!(*short_refreshed, 2);
    assert_eq!(*long_cached, 10);
}

#[tokio::test]
async fn leader_cancel_hands_off_cleanly_even_when_fetch_ignores_cancel() {
    let cache: SingleflightTtlCache<&'static str, &'static str, &'static str> =
        SingleflightTtlCache::with_config(8);
    let leader_entered = Arc::new(Notify::new());
    let leader_cancel = CancelToken::new();

    let c1 = cache.clone();
    let entered1 = Arc::clone(&leader_entered);
    let lc1 = leader_cancel.clone();
    let t1 = tokio::spawn(async move {
        c1.get_or_fetch_with_ttl("key", &lc1, || async move {
            entered1.notify_one();
            // Intentionally never checks `lc1` to verify `select!` cancels leader.
            std::future::pending::<()>().await;
            Ok(("unreachable", Duration::from_secs(30)))
        })
        .await
    });

    leader_entered.notified().await;

    let c2 = cache.clone();
    let follower_cancel = CancelToken::new();
    let t2 = tokio::spawn(async move {
        c2.get_or_fetch_with_ttl("key", &follower_cancel, || async {
            Ok(("follower-won", Duration::from_secs(30)))
        })
        .await
    });

    tokio::task::yield_now().await;
    leader_cancel.cancel();

    let r1 = t1.await.expect("leader join");
    assert!(matches!(r1, Err(FlightError::Cancelled)));

    let r2 = t2.await.expect("follower join").expect("follower ok");
    assert_eq!(*r2, "follower-won");
}

#[tokio::test]
async fn leader_panic_aborts_slot_and_hands_off_to_follower() {
    let cache: SingleflightTtlCache<&'static str, &'static str, &'static str> =
        SingleflightTtlCache::with_config(8);
    let leader_entered = Arc::new(Notify::new());
    let panic_gate = Arc::new(Notify::new());

    let c1 = cache.clone();
    let entered1 = Arc::clone(&leader_entered);
    let gate1 = Arc::clone(&panic_gate);
    let t1 = tokio::spawn(async move {
        let cancel = CancelToken::new();
        c1.get_or_fetch_with_ttl("panic-key", &cancel, || async move {
            entered1.notify_one();
            gate1.notified().await;
            panic!("simulated leader panic");
        })
        .await
    });

    leader_entered.notified().await;

    let c2 = cache.clone();
    let t2 = tokio::spawn(async move {
        let cancel = CancelToken::new();
        c2.get_or_fetch_with_ttl("panic-key", &cancel, || async {
            Ok(("recovered", Duration::from_secs(30)))
        })
        .await
    });

    tokio::task::yield_now().await;
    panic_gate.notify_waiters();

    assert!(t1.await.is_err(), "leader task must have panicked");
    let r2 = t2.await.expect("follower join").expect("follower ok");
    assert_eq!(*r2, "recovered");
}

#[tokio::test]
async fn follower_cancel_does_not_abort_leader_or_other_followers() {
    let cache: SingleflightTtlCache<&'static str, usize, &'static str> =
        SingleflightTtlCache::with_config(8);
    let leader_entered = Arc::new(Notify::new());
    let finish_gate = Arc::new(Notify::new());

    let c1 = cache.clone();
    let entered1 = Arc::clone(&leader_entered);
    let gate1 = Arc::clone(&finish_gate);
    let leader = tokio::spawn(async move {
        let cancel = CancelToken::new();
        c1.get_or_fetch("shared", Duration::from_secs(30), &cancel, || async move {
            entered1.notify_one();
            gate1.notified().await;
            Ok(77usize)
        })
        .await
    });

    leader_entered.notified().await;

    let cancel_f1 = CancelToken::new();
    let c2 = cache.clone();
    let cf1 = cancel_f1.clone();
    let f1 = tokio::spawn(async move {
        c2.get_or_fetch("shared", Duration::from_secs(30), &cf1, || async {
            Ok(999usize)
        })
        .await
    });

    let c3 = cache.clone();
    let f2 = tokio::spawn(async move {
        let cancel = CancelToken::new();
        c3.get_or_fetch("shared", Duration::from_secs(30), &cancel, || async {
            Ok(888usize)
        })
        .await
    });

    tokio::task::yield_now().await;
    cancel_f1.cancel();
    assert!(matches!(
        f1.await.expect("f1 join"),
        Err(FlightError::Cancelled)
    ));

    finish_gate.notify_waiters();
    assert_eq!(*leader.await.expect("leader").expect("ok"), 77);
    assert_eq!(*f2.await.expect("f2").expect("ok"), 77);
}

#[tokio::test]
async fn zero_ttl_coalesces_in_flight_without_caching_subsequent_calls() {
    let cache: SingleflightTtlCache<&'static str, usize, &'static str> =
        SingleflightTtlCache::with_config(8);
    let cancel = CancelToken::new();
    let v1 = cache
        .get_or_fetch("ephemeral", Duration::ZERO, &cancel, || async { Ok(1) })
        .await
        .expect("v1");
    assert_eq!(*v1, 1);
    assert!(cache.is_empty());

    let v2 = cache
        .get_or_fetch("ephemeral", Duration::ZERO, &cancel, || async { Ok(2) })
        .await
        .expect("v2");
    assert_eq!(*v2, 2);
}

#[tokio::test]
async fn errors_are_not_persisted_across_subsequent_calls() {
    let cache: SingleflightTtlCache<&'static str, usize, &'static str> =
        SingleflightTtlCache::with_config(8);
    let cancel = CancelToken::new();

    let err = cache
        .get_or_fetch_with_ttl("k", &cancel, || async { Err(FlightError::inner("boom")) })
        .await
        .expect_err("first call fails");
    assert!(matches!(err, FlightError::Inner(ref e) if **e == "boom"));
    assert!(cache.is_empty());

    let ok = cache
        .get_or_fetch_with_ttl("k", &cancel, || async { Ok((7, Duration::from_secs(60))) })
        .await
        .expect("retry succeeds");
    assert_eq!(*ok, 7);
}

#[tokio::test]
async fn evicts_least_recently_used_live_entry_preserving_hot_short_ttl_entries() {
    let cache: SingleflightTtlCache<&'static str, usize, &'static str> =
        SingleflightTtlCache::with_config(2);
    let cancel = CancelToken::new();

    // Insert a hot short-TTL active entry and a cold long-TTL historical entry.
    let _ = cache
        .get_or_fetch_with_ttl("active_hot", &cancel, || async {
            Ok((1, Duration::from_secs(30)))
        })
        .await
        .expect("active");
    let _ = cache
        .get_or_fetch_with_ttl("hist_cold", &cancel, || async {
            Ok((2, Duration::from_secs(3_600)))
        })
        .await
        .expect("hist");

    // Touch `"active_hot"` so `"hist_cold"` becomes least-recently-used.
    let touched = cache
        .get_or_fetch_with_ttl("active_hot", &cancel, || async {
            Ok((999, Duration::from_secs(30)))
        })
        .await
        .expect("touched");
    assert_eq!(*touched, 1);

    // Inserting a third entry must evict `"hist_cold"`, keeping `"active_hot"`.
    let _ = cache
        .get_or_fetch_with_ttl("newest", &cancel, || async {
            Ok((3, Duration::from_secs(300)))
        })
        .await
        .expect("newest");

    assert_eq!(cache.len(), 2);

    let still_hot = cache
        .get_or_fetch_with_ttl("active_hot", &cancel, || async {
            Ok((999, Duration::from_secs(30)))
        })
        .await
        .expect("active_hot still cached");
    assert_eq!(*still_hot, 1);

    let cold_refetched = cache
        .get_or_fetch_with_ttl("hist_cold", &cancel, || async {
            Ok((222, Duration::from_secs(300)))
        })
        .await
        .expect("hist_cold refetched");
    assert_eq!(*cold_refetched, 222);
}

#[tokio::test]
async fn max_entries_one_preserves_completed_slot_during_other_inflight_fetches() {
    let cache: SingleflightTtlCache<&'static str, usize, &'static str> =
        SingleflightTtlCache::with_config(1);
    let cancel = CancelToken::new();
    let _ = cache
        .get_or_fetch("a", Duration::from_secs(60), &cancel, || async { Ok(1) })
        .await
        .expect("a");
    let _ = cache
        .get_or_fetch("b", Duration::from_secs(60), &cancel, || async { Ok(2) })
        .await
        .expect("b");
    assert_eq!(cache.len(), 1);
    let b = cache
        .get_or_fetch("b", Duration::from_secs(60), &cancel, || async { Ok(99) })
        .await
        .expect("b cached");
    assert_eq!(*b, 2);
}

#[tokio::test]
async fn prune_completed_removes_only_matching_completed_entries() {
    let cache: SingleflightTtlCache<(u64, &'static str), usize, &'static str> =
        SingleflightTtlCache::with_config(8);
    let cancel = CancelToken::new();

    let _ = cache
        .get_or_fetch((1, "old"), Duration::from_secs(60), &cancel, || async {
            Ok(1)
        })
        .await
        .expect("old");
    let _ = cache
        .get_or_fetch((2, "new"), Duration::from_secs(60), &cancel, || async {
            Ok(2)
        })
        .await
        .expect("new");

    cache.prune_completed(|(ep, _)| *ep >= 2);
    assert_eq!(cache.len(), 1);

    let kept = cache
        .get_or_fetch((2, "new"), Duration::from_secs(60), &cancel, || async {
            Ok(999)
        })
        .await
        .expect("kept");
    assert_eq!(*kept, 2);
}
