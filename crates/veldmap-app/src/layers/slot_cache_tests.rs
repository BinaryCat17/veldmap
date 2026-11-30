use std::collections::HashSet;

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, PixelFormat, SourceId, StreamKey};

use super::{AsyncSlotCache, SlotState};

#[test]
fn multi_key_pinning_preserves_epoch_a_and_b_during_lru_eviction() {
    let mut cache: AsyncSlotCache<usize, &'static str> = AsyncSlotCache::new(3, 4);
    let parent = CancelToken::new();
    let empty_pins = HashSet::new();

    // Open slots 0, 1, 2 in order (oldest = 0).
    for (seq, (k, label)) in [(1, (0, "e0")), (2, (1, "e1")), (3, (2, "e2"))] {
        assert!(cache.begin_load(k, seq, &parent).is_some());
        let evicted = cache
            .complete_ok(k, seq, label, &empty_pins)
            .expect("complete");
        assert!(evicted.is_empty());
    }
    assert_eq!(cache.ready_count(), 3);

    // Pin Epoch A = 0 and Epoch B = 1 while opening slot 3 -> oldest UNPINNED
    // slot (2) must be evicted instead of older pinned slots 0 or 1.
    let pins = HashSet::from([0usize, 1usize]);
    assert!(cache.begin_load(3, 4, &parent).is_some());
    let evicted = cache.complete_ok(3, 4, "e3", &pins).expect("complete 3");
    assert_eq!(evicted, vec![(2, "e2")]);
    assert_eq!(cache.get_ready(&0), Some(&"e0"));
    assert_eq!(cache.get_ready(&1), Some(&"e1"));
    assert_eq!(cache.get_ready(&3), Some(&"e3"));
    assert!(!cache.is_ready(&2));

    // Pin all 3 ready slots and open slot 4: pinned slots are never evicted,
    // so only unpinned slot 4 can be evicted if it wasn't pinned.
    let all_three_pins = HashSet::from([0, 1, 3]);
    assert!(cache.begin_load(4, 5, &parent).is_some());
    let evicted = cache
        .complete_ok(4, 5, "e4", &all_three_pins)
        .expect("complete 4");
    assert_eq!(evicted, vec![(4, "e4")]);
    assert_eq!(cache.ready_count(), 3);
}

#[test]
fn open_seq_fencing_and_defer_retry_reset_slot_without_sticky_failure() {
    let mut cache: AsyncSlotCache<usize, &'static str> = AsyncSlotCache::new(4, 2);
    let parent = CancelToken::new();
    let pins = HashSet::new();

    // Enforce max_in_flight = 2.
    let c1 = cache.begin_load(10, 1, &parent).expect("load 10");
    let c2 = cache.begin_load(20, 2, &parent).expect("load 20");
    assert!(cache.begin_load(30, 3, &parent).is_none());
    assert_eq!(cache.in_flight_count(), 2);

    // Stale open_seq is rejected by defer_retry, complete_err, and complete_ok.
    assert!(!cache.defer_retry(&10, 999));
    assert!(!cache.complete_err(&10, 999, "stale".to_owned()));
    assert_eq!(cache.complete_ok(10, 999, "stale", &pins), Err("stale"));
    assert!(cache.is_loading(&10));
    assert!(!c1.is_cancelled());

    // Matching defer_retry resets slot 10 back to Unloaded (not Failed),
    // cancels its token, and frees the in-flight slot for immediate retry.
    assert!(cache.defer_retry(&10, 1));
    assert!(c1.is_cancelled());
    assert!(cache.is_unloaded(&10));
    assert_eq!(cache.failed_count(), 0);
    assert_eq!(cache.in_flight_count(), 1);

    // Retrying slot 10 with a fresh open_seq succeeds.
    assert!(cache.begin_load(10, 4, &parent).is_some());
    assert!(cache.complete_ok(10, 4, "retry-ok", &pins).is_ok());
    assert_eq!(cache.get_ready(&10), Some(&"retry-ok"));

    // Real failure transitions slot 20 to Failed until explicitly cleared.
    assert!(cache.complete_err(&20, 2, "http 500".to_owned()));
    assert!(!c2.is_cancelled());
    assert!(matches!(cache.get(&20), Some(SlotState::Failed(msg)) if msg == "http 500"));
    assert_eq!(cache.first_failed_message(), Some("http 500"));
    assert!(cache.clear_failed_key(&20));
    assert!(cache.is_unloaded(&20));
}

#[test]
fn seen_source_ids_and_stream_keys_persist_across_lru_eviction() {
    let mut cache: AsyncSlotCache<usize, u32> = AsyncSlotCache::new(1, 2);
    let parent = CancelToken::new();
    let pins = HashSet::new();

    let s1 = SourceId::new(101);
    let s2 = SourceId::new(202);
    let k1 = StreamKey::new(s1, BandKey::Index(0), PixelFormat::R32Float, 0);
    let k2 = StreamKey::new(s2, BandKey::Index(0), PixelFormat::R32Float, 0);

    assert!(cache.begin_load(0, 1, &parent).is_some());
    cache.record_seen_source(s1);
    cache.record_seen_stream(k1);
    assert!(cache.complete_ok(0, 1, 10, &pins).is_ok());

    assert!(cache.begin_load(1, 2, &parent).is_some());
    cache.record_seen_source(s2);
    cache.record_seen_stream(k2);
    let evicted = cache.complete_ok(1, 2, 20, &pins).expect("complete 1");
    assert_eq!(evicted, vec![(0, 10)]);

    // Even after slot 0 is evicted, seen source/stream sets retain s1 and k1.
    assert!(cache.has_seen_source(s1));
    assert!(cache.has_seen_source(s2));
    assert!(!cache.has_seen_source(SourceId::new(999)));
    let seen_sources: HashSet<_> = cache.seen_source_ids().into_iter().collect();
    let seen_streams: HashSet<_> = cache.seen_stream_keys().into_iter().collect();
    assert_eq!(seen_sources, HashSet::from([s1, s2]));
    assert_eq!(seen_streams, HashSet::from([k1, k2]));
}
