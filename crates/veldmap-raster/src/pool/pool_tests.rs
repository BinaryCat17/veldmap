use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use image::{ImageBuffer, ImageFormat, Rgba};
use veldmap_core::tile::{BandKey, PixelFormat, PlanetaryScheme, QuadTileId, SourceId, StreamKey};

use crate::decode_map_tile_with_mipmaps;

use veldmap_core::tile::{TileKey, TilePriority};

use super::*;

fn make_png(color: [u8; 4]) -> Vec<u8> {
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_pixel(4, 4, Rgba(color));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .expect("encode png");
    out
}

fn tile_key(level: u8, x: u32, y: u32) -> DecodeJobKey {
    DecodeJobKey::Tile(TileKey::display_quad(
        SourceId::from_stable_key("decode-test"),
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level,
            x,
            y,
        },
    ))
}

fn default_queue() -> Arc<(Mutex<DecodeQueue>, Condvar)> {
    Arc::new((
        Mutex::new(DecodeQueue::new(
            DEFAULT_MAX_PENDING_DECODE_JOBS,
            DEFAULT_MAX_PENDING_DECODE_BYTES,
        )),
        Condvar::new(),
    ))
}

#[test]
fn queue_cap_evicts_finer_for_coarser_and_enforces_byte_budget() {
    let shared = default_queue();
    let handle = DecodePoolHandle {
        shared: Arc::clone(&shared),
    };
    let tok = CancelToken::new();

    // Fill queue with DEFAULT_MAX_PENDING_DECODE_JOBS at level 5.
    for x in 0..DEFAULT_MAX_PENDING_DECODE_JOBS as u32 {
        assert!(handle.submit(DecodeJob {
            key: tile_key(5, x, 0),
            priority: TilePriority::default(),
            queued_bytes: 0,
            cancel: tok.clone(),
            work: Box::new(|| {}),
        }));
    }
    // Duplicate key is rejected.
    assert!(!handle.submit(DecodeJob {
        key: tile_key(5, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));
    // Finer incoming job (level 6) must be rejected without evicting level 5.
    assert!(!handle.submit(DecodeJob {
        key: tile_key(6, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));
    assert_eq!(
        lock_unpoisoned(&shared.0).jobs().len(),
        DEFAULT_MAX_PENDING_DECODE_JOBS
    );
    assert!(
        lock_unpoisoned(&shared.0)
            .jobs()
            .iter()
            .all(|j| j.key.coarseness_rank() == 5)
    );

    // Coarser incoming job (level 0) evicts one level 5 job and is admitted.
    assert!(handle.submit(DecodeJob {
        key: tile_key(0, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));
    {
        let q = lock_unpoisoned(&shared.0);
        assert_eq!(q.jobs().len(), DEFAULT_MAX_PENDING_DECODE_JOBS);
        assert!(q.jobs().iter().any(|j| j.key == tile_key(0, 0, 0)));
    }

    // Equal-coarseness incoming job (level 0 with smaller source) must NOT evict peer level-0 jobs.
    let peer_shared = Arc::new((Mutex::new(DecodeQueue::new(2, 1024)), Condvar::new()));
    let peer_handle = DecodePoolHandle {
        shared: Arc::clone(&peer_shared),
    };
    assert!(peer_handle.submit(DecodeJob {
        key: tile_key(0, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));
    assert!(peer_handle.submit(DecodeJob {
        key: tile_key(0, 1, 0),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));
    let peer_key = DecodeJobKey::Tile(TileKey::display_quad(
        SourceId::new(1),
        QuadTileId {
            scheme: PlanetaryScheme::WebMercator,
            level: 0,
            x: 0,
            y: 0,
        },
    ));
    assert!(!peer_handle.submit(DecodeJob {
        key: peer_key,
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));

    // Encoded byte cap (`DEFAULT_MAX_PENDING_DECODE_BYTES`) prevents unbounded
    // payload accumulation even with fewer than `DEFAULT_MAX_PENDING_DECODE_JOBS` jobs.
    let byte_shared = default_queue();
    let byte_handle = DecodePoolHandle {
        shared: Arc::clone(&byte_shared),
    };
    let chunk = 16 * 1024 * 1024; // 16 MiB each -> 4 jobs fill 64 MiB
    for x in 0..4u32 {
        assert!(byte_handle.submit(DecodeJob {
            key: tile_key(4, x, 0),
            priority: TilePriority::default(),
            queued_bytes: chunk,
            cancel: tok.clone(),
            work: Box::new(|| {}),
        }));
    }
    assert_eq!(
        lock_unpoisoned(&byte_shared.0).queued_bytes(),
        DEFAULT_MAX_PENDING_DECODE_BYTES
    );
    // Finer 5th job exceeding 64 MiB is rejected.
    assert!(!byte_handle.submit(DecodeJob {
        key: tile_key(5, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 1024,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));
    // Coarser job evicts one 16 MiB finer job to fit within 64 MiB.
    assert!(byte_handle.submit(DecodeJob {
        key: tile_key(1, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: chunk,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));
    assert!(lock_unpoisoned(&byte_shared.0).queued_bytes() <= DEFAULT_MAX_PENDING_DECODE_BYTES);

    // Transactional rejection: when evicting ALL strictly-finer jobs still
    // cannot reclaim enough bytes against coarser jobs, the incoming job is
    // rejected AND existing finer jobs remain untouched.
    let tx_shared = default_queue();
    let tx_handle = DecodePoolHandle {
        shared: Arc::clone(&tx_shared),
    };
    let coarse_chunk = 13 * 1024 * 1024;
    for i in 0..4u32 {
        assert!(tx_handle.submit(DecodeJob {
            key: tile_key(0, i, 0),
            priority: TilePriority::default(),
            queued_bytes: coarse_chunk,
            cancel: tok.clone(),
            work: Box::new(|| {}),
        }));
    }
    let fine_key = tile_key(5, 0, 0);
    assert!(tx_handle.submit(DecodeJob {
        key: fine_key,
        priority: TilePriority::default(),
        queued_bytes: 4 * 1024 * 1024,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));
    // 4 * 13 MiB + 4 MiB = 56 MiB. Incoming 16 MiB z=2 needs 52 + 16 = 68 MiB > 64 MiB
    // even if `fine_key` were evicted -> must reject without dropping `fine_key`.
    assert!(!tx_handle.submit(DecodeJob {
        key: tile_key(2, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 16 * 1024 * 1024,
        cancel: tok,
        work: Box::new(|| {}),
    }));
    let tx_q = lock_unpoisoned(&tx_shared.0);
    assert_eq!(tx_q.jobs().len(), 5);
    assert!(
        tx_q.jobs().iter().any(|j| j.key == fine_key),
        "failed byte-cap admission must not evict finer queued jobs"
    );
}

#[test]
fn pass_job_keys_deduplicate_and_two_lane_threads_carry_distinct_names() {
    let shared = default_queue();
    let handle = DecodePoolHandle {
        shared: Arc::clone(&shared),
    };
    let tok = CancelToken::new();
    let pass_key = StreamKey {
        source: SourceId::new(42),
        band: BandKey::Display,
        format: PixelFormat::Rgba8UnormSrgb,
        gutter: 0,
    };
    assert!(handle.submit(DecodeJob {
        key: DecodeJobKey::Pass(pass_key),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));
    assert!(!handle.submit(DecodeJob {
        key: DecodeJobKey::Pass(pass_key),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: tok.clone(),
        work: Box::new(|| {}),
    }));

    let shutdown = CancelToken::new();
    let pool = TwoLaneDecodePool::spawn(
        TwoLaneDecodePoolConfig {
            fast: DecodePoolConfig {
                worker_count: 1,
                ..DecodePoolConfig::default()
            },
            bulk: DecodePoolConfig {
                worker_count: 1,
                ..DecodePoolConfig::default()
            },
        },
        shutdown.clone(),
    );
    let fast_handle = pool.fast_handle();
    let bulk_handle = pool.bulk_handle();
    let (fast_tx, fast_rx) = mpsc::channel();
    let (bulk_tx, bulk_rx) = mpsc::channel();
    assert!(fast_handle.submit(DecodeJob {
        key: tile_key(0, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: shutdown.child_token(),
        work: Box::new(move || {
            let name = thread::current().name().unwrap_or("").to_string();
            let _ = fast_tx.send(name);
        }),
    }));
    assert!(bulk_handle.submit(DecodeJob {
        key: DecodeJobKey::Pass(pass_key),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: shutdown.child_token(),
        work: Box::new(move || {
            let name = thread::current().name().unwrap_or("").to_string();
            let _ = bulk_tx.send(name);
        }),
    }));
    let fast_name = fast_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("fast thread name");
    let bulk_name = bulk_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("bulk thread name");
    assert!(
        fast_name.starts_with("veldmap-decode-fast-"),
        "fast_name={fast_name}"
    );
    assert!(
        bulk_name.starts_with("veldmap-decode-bulk-"),
        "bulk_name={bulk_name}"
    );
    pool.shutdown();
}

#[test]
fn decodes_valid_tiles_isolates_panics_and_drops_cancelled_outside_lock() {
    let (tx, rx) = mpsc::channel();
    let shutdown = CancelToken::new();
    let pool = DecodePool::spawn(
        DecodePoolConfig {
            worker_count: 1,
            ..DecodePoolConfig::default()
        },
        shutdown.clone(),
    );
    let handle = pool.handle();

    // Exercise real post-lock drop of a previously-queued cancelled job on an
    // unstarted queue: `prune_cancelled` moves the cancelled job into `to_drop`
    // while holding `DecodeQueue`'s mutex, then drops it AFTER releasing the
    // mutex. If Drop ran while holding the lock, re-entering `submit` would
    // deadlock immediately.
    let reentry_shared = default_queue();
    let reentry_handle = DecodePoolHandle {
        shared: Arc::clone(&reentry_shared),
    };
    let queued_cancel = CancelToken::new();
    let reenter_tok = CancelToken::new();
    let reenter_hits = Arc::new(AtomicUsize::new(0));
    struct ReenterOnDrop(DecodePoolHandle, CancelToken, Arc<AtomicUsize>);
    impl Drop for ReenterOnDrop {
        fn drop(&mut self) {
            self.2.fetch_add(1, Ordering::AcqRel);
            let _ = self.0.submit(DecodeJob {
                key: tile_key(9, 0, 0),
                priority: TilePriority::default(),
                queued_bytes: 0,
                cancel: self.1.clone(),
                work: Box::new(|| {}),
            });
        }
    }
    let guard_probe = ReenterOnDrop(
        reentry_handle.clone(),
        reenter_tok.clone(),
        Arc::clone(&reenter_hits),
    );
    assert!(reentry_handle.submit(DecodeJob {
        key: tile_key(8, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: queued_cancel.clone(),
        work: Box::new(move || {
            drop(guard_probe);
        }),
    }));
    // Cancel while queued, then trigger `prune_cancelled` via another `submit`.
    queued_cancel.cancel();
    assert!(reentry_handle.submit(DecodeJob {
        key: tile_key(7, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 0,
        cancel: reenter_tok,
        work: Box::new(|| {}),
    }));
    assert_eq!(reenter_hits.load(Ordering::Acquire), 1);

    // Panicking job is isolated without killing the worker thread.
    assert!(handle.submit(DecodeJob {
        key: tile_key(0, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 16,
        cancel: shutdown.child_token(),
        work: Box::new(|| panic!("simulated codec panic")),
    }));

    // Valid PNG decodes with full mip chain after the isolated panic.
    let png = make_png([10, 200, 30, 255]);
    let tx_ok = tx.clone();
    let key_ok = tile_key(1, 0, 0);
    assert!(handle.submit(DecodeJob {
        key: key_ok,
        priority: TilePriority::default(),
        queued_bytes: png.len(),
        cancel: shutdown.child_token(),
        work: Box::new(move || {
            let tile = decode_map_tile_with_mipmaps(&png).expect("valid png");
            let _ = tx_ok.send((key_ok, tile));
        }),
    }));

    // Corrupt bytes report Err without crashing the worker.
    let err_hits = Arc::new(AtomicUsize::new(0));
    let err_clone = Arc::clone(&err_hits);
    assert!(handle.submit(DecodeJob {
        key: tile_key(2, 0, 0),
        priority: TilePriority::default(),
        queued_bytes: 17,
        cancel: shutdown.child_token(),
        work: Box::new(move || {
            assert!(decode_map_tile_with_mipmaps(b"not a valid image").is_err());
            err_clone.fetch_add(1, Ordering::AcqRel);
        }),
    }));

    let (k, decoded) = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("receive decoded tile");
    assert_eq!(k, key_ok);
    assert_eq!(decoded.mip_level_count(), 3); // 4x4 -> 2x2 -> 1x1

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while err_hits.load(Ordering::Acquire) == 0 && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(err_hits.load(Ordering::Acquire), 1);

    pool.shutdown();
}

#[test]
fn probe_job_key_deduplicates_prioritizes_ahead_of_tiles_and_respects_root_rank() {
    let mut queue = DecodeQueue::new(2, 1024);
    let mut to_drop = Vec::new();
    let cancel = CancelToken::new();
    let probe_a = DecodeJobKey::Probe {
        source: SourceId::new(7),
        band: veldmap_core::tile::BandKey::Display,
        format: PixelFormat::Rgba8UnormSrgb,
        decode_rev: 2,
        x: 10,
        y: 20,
    };
    let probe_b = DecodeJobKey::Probe {
        source: SourceId::new(7),
        band: veldmap_core::tile::BandKey::Index(0),
        format: PixelFormat::R32Float,
        decode_rev: 2,
        x: 10,
        y: 20,
    };

    // Enqueue a fine tile (rank 4) and a root tile (rank 0).
    let root = tile_key(0, 0, 0);
    let fine = tile_key(4, 1, 1);
    queue
        .admit_job(
            DecodeJob {
                key: root,
                priority: TilePriority::default(),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        )
        .expect("admit root");
    queue
        .admit_job(
            DecodeJob {
                key: fine,
                priority: TilePriority::default(),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        )
        .expect("admit fine");
    assert!(to_drop.is_empty());

    // Probe (rank 0) evicts the fine tile, keeping the root tile.
    queue
        .admit_job(
            DecodeJob {
                key: probe_a,
                priority: TilePriority::default(),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        )
        .expect("probe should evict fine tile");
    assert_eq!(to_drop.len(), 1);
    assert_eq!(to_drop[0].key, fine);
    to_drop.clear();

    // Duplicate probe is rejected cleanly.
    assert!(matches!(
        queue.admit_job(
            DecodeJob {
                key: probe_a,
                priority: TilePriority::default(),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        ),
        Err(SubmitError::Duplicate(_))
    ));

    // A second probe cannot evict either the existing probe or the root tile (both rank 0).
    assert!(matches!(
        queue.admit_job(
            DecodeJob {
                key: probe_b,
                priority: TilePriority::default(),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        ),
        Err(SubmitError::Full(_))
    ));

    // Probe pops ahead of Tile in priority order.
    let (first, _) = queue.pop_coarsest_or_drain_cancelled();
    assert_eq!(first.expect("pop first").key, probe_a);
    let (second, _) = queue.pop_coarsest_or_drain_cancelled();
    assert_eq!(second.expect("pop second").key, root);

    // Priority order is strictly Open < Probe < BandStats < Tile < Pass.
    let mut tier_queue = DecodeQueue::new(5, 1024);
    let open_key = DecodeJobKey::Open(42);
    let stats_key = DecodeJobKey::BandStats {
        source: SourceId::new(7),
        band: veldmap_core::tile::BandKey::Index(0),
        layer_tag: 1,
    };
    let DecodeJobKey::Tile(root_tk) = root else {
        unreachable!("root is a Tile key");
    };
    let pass_key = DecodeJobKey::Pass(root_tk.stream_key());
    for key in [pass_key, root, stats_key, probe_a, open_key] {
        tier_queue
            .admit_job(
                DecodeJob {
                    key,
                    priority: TilePriority::default(),
                    queued_bytes: 16,
                    cancel: cancel.clone(),
                    work: Box::new(|| {}),
                },
                &mut to_drop,
            )
            .expect("admit tier job");
    }
    assert_eq!(
        tier_queue
            .pop_coarsest_or_drain_cancelled()
            .0
            .expect("0")
            .key,
        open_key
    );
    assert_eq!(
        tier_queue
            .pop_coarsest_or_drain_cancelled()
            .0
            .expect("1")
            .key,
        probe_a
    );
    assert_eq!(
        tier_queue
            .pop_coarsest_or_drain_cancelled()
            .0
            .expect("2")
            .key,
        stats_key
    );
    assert_eq!(
        tier_queue
            .pop_coarsest_or_drain_cancelled()
            .0
            .expect("3")
            .key,
        root
    );
    assert_eq!(
        tier_queue
            .pop_coarsest_or_drain_cancelled()
            .0
            .expect("4")
            .key,
        pass_key
    );
}

#[test]
fn decode_queue_orders_pinned_root_then_coarse_ancestors_then_center_first_leaves() {
    let mut queue = DecodeQueue::new(16, 4096);
    let mut to_drop = Vec::new();
    let cancel = CancelToken::new();

    let root = tile_key(0, 0, 0);
    let anc_center = tile_key(4, 8, 8);
    let anc_outer = tile_key(2, 0, 0);
    let center_z10 = tile_key(10, 512, 512);
    let center_z9 = tile_key(9, 256, 256);
    let peripheral_z8 = tile_key(8, 2, 2);

    let r_center = TilePriority::dist_rank_from_dist_sq(10.0);
    let r_mid = TilePriority::dist_rank_from_dist_sq(500.0);
    let r_far = TilePriority::dist_rank_from_dist_sq(1.0e12);

    for (key, priority) in [
        (peripheral_z8, TilePriority::leaf(r_far)),
        (center_z10, TilePriority::leaf(r_center)),
        (center_z9, TilePriority::leaf(r_mid)),
        (anc_outer, TilePriority::coarse_ancestor(r_far)),
        (anc_center, TilePriority::coarse_ancestor(r_center)),
        (root, TilePriority::PINNED_ROOT),
    ] {
        queue
            .admit_job(
                DecodeJob {
                    key,
                    priority,
                    queued_bytes: 16,
                    cancel: cancel.clone(),
                    work: Box::new(|| {}),
                },
                &mut to_drop,
            )
            .expect("admit prioritized job");
    }

    let mut popped = Vec::new();
    while let (Some(job), _) = queue.pop_coarsest_or_drain_cancelled() {
        popped.push(job.key);
    }
    assert_eq!(
        popped,
        vec![
            root,
            anc_center,
            anc_outer,
            center_z10,
            center_z9,
            peripheral_z8,
        ],
        "center z10/z9 leaf tiles must decode before peripheral z8 leaves, after root and coarse ancestors"
    );
}

#[test]
fn decode_queue_eviction_respects_tile_priority_without_inverting_or_churning() {
    let cancel = CancelToken::new();
    let r_center = TilePriority::dist_rank_from_dist_sq(10.0);
    let r_far = TilePriority::dist_rank_from_dist_sq(1.0e12);

    let peripheral_z8 = tile_key(8, 2, 2);
    let peripheral_z8_peer = tile_key(8, 1, 1);
    let center_z10 = tile_key(10, 512, 512);
    let center_z9_anc = tile_key(9, 256, 256);

    // 1. Center z=10 leaf MUST evict peripheral z=8 leaf when queue is full.
    let mut queue = DecodeQueue::new(1, 1024);
    let mut to_drop = Vec::new();
    queue
        .admit_job(
            DecodeJob {
                key: peripheral_z8,
                priority: TilePriority::leaf(r_far),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        )
        .expect("admit peripheral z8");
    // Equal-priority peer (same tier, dist_rank, coarseness) must NOT churn.
    assert!(matches!(
        queue.admit_job(
            DecodeJob {
                key: peripheral_z8_peer,
                priority: TilePriority::leaf(r_far),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        ),
        Err(SubmitError::Full(_))
    ));
    // Higher-priority center z=10 leaf evicts peripheral z=8 leaf!
    queue
        .admit_job(
            DecodeJob {
                key: center_z10,
                priority: TilePriority::leaf(r_center),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        )
        .expect("center z10 leaf must evict peripheral z8 leaf");
    assert_eq!(to_drop.len(), 1);
    assert_eq!(to_drop[0].key, peripheral_z8);
    to_drop.clear();

    // 2. Peripheral z=8 leaf MUST NOT evict center z=10 leaf (no priority inversion).
    assert!(matches!(
        queue.admit_job(
            DecodeJob {
                key: peripheral_z8,
                priority: TilePriority::leaf(r_far),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        ),
        Err(SubmitError::Full(_))
    ));
    assert!(to_drop.is_empty());
    assert_eq!(queue.jobs()[0].key, center_z10);

    // 3. Center z=9 coarse_ancestor evicts center z=10 leaf, and peripheral z=8
    //    leaf MUST NOT evict center z=9 coarse_ancestor.
    queue
        .admit_job(
            DecodeJob {
                key: center_z9_anc,
                priority: TilePriority::coarse_ancestor(r_center),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        )
        .expect("center z9 coarse_ancestor must evict center z10 leaf");
    assert_eq!(to_drop.len(), 1);
    assert_eq!(to_drop[0].key, center_z10);
    to_drop.clear();

    assert!(matches!(
        queue.admit_job(
            DecodeJob {
                key: peripheral_z8,
                priority: TilePriority::leaf(r_far),
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        ),
        Err(SubmitError::Full(_))
    ));
    assert!(to_drop.is_empty());
    assert_eq!(queue.jobs()[0].key, center_z9_anc);

    // 4. Pinned root tile (`is_pinned_root == true`) is never evicted even by
    //    control jobs or coarse ancestors.
    let mut pinned_q = DecodeQueue::new(1, 1024);
    let pinned_tile = tile_key(2, 0, 0);
    pinned_q
        .admit_job(
            DecodeJob {
                key: pinned_tile,
                priority: TilePriority::PINNED_ROOT,
                queued_bytes: 16,
                cancel: cancel.clone(),
                work: Box::new(|| {}),
            },
            &mut to_drop,
        )
        .expect("admit pinned");
    assert!(matches!(
        pinned_q.admit_job(
            DecodeJob {
                key: DecodeJobKey::Open(1),
                priority: TilePriority::default(),
                queued_bytes: 16,
                cancel,
                work: Box::new(|| {}),
            },
            &mut to_drop,
        ),
        Err(SubmitError::Full(_))
    ));
}
