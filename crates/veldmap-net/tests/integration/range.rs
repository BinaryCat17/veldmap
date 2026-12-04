//! Offline local mock HTTP Range integration harness verifying RFC 9110
//! `206` / `200` rejection / `416` 0-byte / strong vs. weak `ETag` & `If-Match` /
//! `412` non-retryability / `Content-Encoding: identity` enforcement / N-way
//! singleflight deduplication + refcounted follower cancellation / pinned
//! coalesced prefetch / Tokio-thread guard / request & delivered-byte ceilings.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tokio::sync::Notify;
use veldmap_core::io::{ByteSource, IoError};
use veldmap_core::sync::CancelToken;
use veldmap_net::{
    CogHeaderCache, HttpRangeConfig, HttpRangeSource, NetConfig, NetContext, RANGE_BLOCK_SIZE,
    RangeOpenError,
};

use veldmap_net::test_support::{MockHttpServer, write_http_response};

use crate::common::InMemoryCogHeaderCache;

#[derive(Clone, Debug)]
struct RecordedReq {
    if_match: Option<String>,
    accept_encoding: Option<String>,
}

struct MockRangeState {
    data: Mutex<Vec<u8>>,
    etag: Mutex<Option<String>>,
    force_200_on_range: AtomicBool,
    force_gzip_header: AtomicBool,
    enforce_if_match: AtomicBool,
    delay_gate: Mutex<Option<Arc<Notify>>>,
    requests: Mutex<Vec<RecordedReq>>,
    range_gets_started: AtomicUsize,
}

impl MockRangeState {
    fn new(data: Vec<u8>, etag: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(data),
            etag: Mutex::new(etag.map(str::to_owned)),
            force_200_on_range: AtomicBool::new(false),
            force_gzip_header: AtomicBool::new(false),
            enforce_if_match: AtomicBool::new(true),
            delay_gate: Mutex::new(None),
            requests: Mutex::new(Vec::new()),
            range_gets_started: AtomicUsize::new(0),
        })
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("lock").len()
    }

    fn recorded(&self) -> Vec<RecordedReq> {
        self.requests.lock().expect("lock").clone()
    }
}

struct MockRangeServer {
    url: String,
    _server: MockHttpServer,
}

impl MockRangeServer {
    fn start(state: Arc<MockRangeState>) -> Self {
        let server = MockHttpServer::start(move |req, mut stream, stop_conn| {
            let st_conn = Arc::clone(&state);
            async move {
                let range = req.header("range").map(str::to_owned);
                let if_match = req.header("if-match").map(str::to_owned);
                let accept_encoding = req.header("accept-encoding").map(str::to_owned);

                st_conn.requests.lock().expect("lock").push(RecordedReq {
                    if_match: if_match.clone(),
                    accept_encoding,
                });
                st_conn.range_gets_started.fetch_add(1, Ordering::SeqCst);

                let gate = st_conn.delay_gate.lock().expect("lock").clone();
                if let Some(notify) = gate {
                    tokio::select! {
                        _ = stop_conn.cancelled() => return,
                        _ = notify.notified() => {}
                    }
                }

                let data = st_conn.data.lock().expect("lock").clone();
                let etag = st_conn.etag.lock().expect("lock").clone();

                if st_conn.enforce_if_match.load(Ordering::SeqCst)
                    && let Some(ref req_etag) = if_match
                    && etag.as_deref() != Some(req_etag.as_str())
                {
                    write_http_response(&mut stream, 412, "Precondition Failed", "", &[]).await;
                    return;
                }

                if st_conn.force_200_on_range.load(Ordering::SeqCst) {
                    write_http_response(&mut stream, 200, "OK", "", &data).await;
                    return;
                }

                let Some(range_val) = range else {
                    write_http_response(&mut stream, 400, "Bad Request", "", &[]).await;
                    return;
                };

                let total = data.len() as u64;
                if total == 0 {
                    let mut hdr = String::from("Content-Range: bytes */0\r\n");
                    if let Some(ref e) = etag {
                        hdr.push_str(&format!("ETag: {e}\r\n"));
                    }
                    write_http_response(&mut stream, 416, "Range Not Satisfiable", &hdr, &[]).await;
                    return;
                }

                let (start, req_end) = range_val
                    .strip_prefix("bytes=")
                    .and_then(|s| s.split_once('-'))
                    .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?)))
                    .expect("valid Range header");
                if start >= total {
                    let hdr = format!("Content-Range: bytes */{total}\r\n");
                    write_http_response(&mut stream, 416, "Range Not Satisfiable", &hdr, &[]).await;
                    return;
                }
                let end = req_end.min(total - 1);
                let slice = &data[start as usize..=end as usize];
                let mut hdr = format!("Content-Range: bytes {start}-{end}/{total}\r\n");
                if let Some(ref e) = etag {
                    hdr.push_str(&format!("ETag: {e}\r\n"));
                }
                if st_conn.force_gzip_header.load(Ordering::SeqCst) {
                    hdr.push_str("Content-Encoding: gzip\r\n");
                } else {
                    hdr.push_str("Content-Encoding: identity\r\n");
                }
                write_http_response(&mut stream, 206, "Partial Content", &hdr, slice).await;
            }
        });

        let addr = server.addr();
        Self {
            url: format!("http://{addr}/scene/B04.tif?sig=secret_token"),
            _server: server,
        }
    }
}

fn pattern_bytes(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 8)) & 0xFF) as u8)
        .collect()
}

fn test_net(pool_bytes: usize) -> Arc<NetContext> {
    Arc::new(
        NetContext::new(NetConfig {
            range_block_pool_bytes: pool_bytes,
            remote_prefetch_bytes: 8 * 1024 * 1024,
            ..NetConfig::default()
        })
        .expect("net context"),
    )
}

#[test]
fn range_open_reads_head_in_one_rtt_enforces_identity_and_handles_zero_byte_416() {
    let payload = pattern_bytes(512 * 1024 + 123);
    let state = MockRangeState::new(payload.clone(), Some("\"etag-v1\""));
    let server = MockRangeServer::start(Arc::clone(&state));
    let net = test_net(4 * 1024 * 1024);
    let cancel = CancelToken::new();

    let src = HttpRangeSource::open(
        Arc::clone(&net),
        &server.url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect("open 206");
    assert_eq!(src.len(), payload.len() as u64);
    assert!(src.is_remote());
    assert_eq!(src.http_requests(), 1, "open must take exactly 1 RTT");
    assert_eq!(src.strong_etag(), Some("\"etag-v1\""));
    assert!(
        !src.canonical_url().contains("secret_token"),
        "canonical URL must strip query secrets"
    );

    // Reading inside the pinned 256 KiB head must perform 0 additional HTTP requests.
    let mut head_buf = vec![0u8; 4096];
    src.read_exact_at(1024, &mut head_buf, &cancel)
        .expect("head read");
    assert_eq!(head_buf, payload[1024..5120]);
    assert_eq!(src.http_requests(), 1);

    // Random read past head fetches only the needed block (no speculative readahead on jump)
    // and sends `Accept-Encoding: identity` + `If-Match: "etag-v1"`.
    let tail_off = (512 * 1024) as u64;
    let mut tail_buf = vec![0u8; 123];
    src.read_exact_at(tail_off, &mut tail_buf, &cancel)
        .expect("tail read");
    assert_eq!(tail_buf, payload[512 * 1024..]);
    assert_eq!(src.http_requests(), 2);
    assert!(
        src.bytes_delivered() <= (256 * 1024 + 123) as u64,
        "delivered bytes must stay tightly bounded: {}",
        src.bytes_delivered()
    );
    let reqs = state.recorded();
    assert_eq!(reqs[0].accept_encoding.as_deref(), Some("identity"));
    assert_eq!(reqs[1].accept_encoding.as_deref(), Some("identity"));
    assert_eq!(reqs[1].if_match.as_deref(), Some("\"etag-v1\""));

    // 416 with `Content-Range: bytes */0` opens cleanly as a 0-byte source.
    let empty_server = MockRangeServer::start(MockRangeState::new(Vec::new(), Some("\"empty\"")));
    let empty_src = HttpRangeSource::open(
        Arc::clone(&net),
        &empty_server.url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect("0-byte 416 open");
    assert_eq!(empty_src.len(), 0);
    assert!(empty_src.is_empty());
    let mut tmp = [0u8; 16];
    assert_eq!(empty_src.read_at(0, &mut tmp, &cancel).expect("eof"), 0);
}

#[test]
fn rejects_200_ok_non_identity_encoding_and_non_retryable_412() {
    let payload = pattern_bytes(384 * 1024);
    let cancel = CancelToken::new();
    let net = test_net(2 * 1024 * 1024);

    // 1. 200 OK rejected on open.
    let s200 = MockRangeState::new(payload.clone(), Some("\"v1\""));
    s200.force_200_on_range.store(true, Ordering::SeqCst);
    let srv200 = MockRangeServer::start(Arc::clone(&s200));
    let err = HttpRangeSource::open(
        Arc::clone(&net),
        &srv200.url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect_err("200 OK must be rejected");
    assert!(matches!(err, RangeOpenError::RangeNotSupported(_)));

    // 2. Non-identity Content-Encoding rejected on open.
    let sgzip = MockRangeState::new(payload.clone(), Some("\"v1\""));
    sgzip.force_gzip_header.store(true, Ordering::SeqCst);
    let srvgzip = MockRangeServer::start(Arc::clone(&sgzip));
    let err = HttpRangeSource::open(
        Arc::clone(&net),
        &srvgzip.url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect_err("gzip encoding must be rejected");
    assert!(matches!(err, RangeOpenError::InvalidResponse(_)));

    // 3. Strong ETag changes -> 412 Precondition Failed is non-retryable (1 request, 0 retries).
    let s412 = MockRangeState::new(payload, Some("\"v1\""));
    let srv412 = MockRangeServer::start(Arc::clone(&s412));
    let src = HttpRangeSource::open(
        Arc::clone(&net),
        &srv412.url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect("open v1");
    *s412.etag.lock().expect("lock") = Some("\"v2\"".to_owned());
    let mut buf = [0u8; 64];
    let err = src
        .read_exact_at(300 * 1024, &mut buf, &cancel)
        .expect_err("412 must fail");
    assert!(err.to_string().contains("412"));
    assert_eq!(
        s412.request_count(),
        2,
        "412 must never be retried (1 open + 1 failed range GET)"
    );
}

#[test]
fn weak_etag_omits_if_match_and_isolates_pool_entries_across_opens() {
    let mut data_v1 = pattern_bytes(384 * 1024);
    data_v1[300 * 1024] = 0x11;
    let state = MockRangeState::new(data_v1, Some("W/\"weak-1\""));
    let server = MockRangeServer::start(Arc::clone(&state));
    let net = test_net(4 * 1024 * 1024);
    let cancel = CancelToken::new();

    let src1 = HttpRangeSource::open(
        Arc::clone(&net),
        &server.url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect("open 1");
    assert_eq!(src1.strong_etag(), None);
    let mut b1 = [0u8; 1];
    src1.read_exact_at(300 * 1024, &mut b1, &cancel)
        .expect("read 1");
    assert_eq!(b1[0], 0x11);
    assert_eq!(
        state.recorded()[1].if_match,
        None,
        "weak ETag must NEVER be sent in If-Match"
    );

    // Mutate bytes behind the weak ETag and open a fresh instance on the same NetContext.
    state.data.lock().expect("lock")[300 * 1024] = 0x99;
    let src2 = HttpRangeSource::open(
        Arc::clone(&net),
        &server.url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect("open 2");
    let mut b2 = [0u8; 1];
    src2.read_exact_at(300 * 1024, &mut b2, &cancel)
        .expect("read 2");
    assert_eq!(
        b2[0], 0x99,
        "weak-ETag sources must have isolated pool entries"
    );
}

#[test]
fn singleflight_deduplicates_n_way_and_follower_cancel_preserves_other_waiters() {
    let payload = pattern_bytes(512 * 1024);
    let state = MockRangeState::new(payload.clone(), Some("\"sf-v1\""));
    let server = MockRangeServer::start(Arc::clone(&state));
    let net = test_net(4 * 1024 * 1024);
    let cancel = CancelToken::new();

    let src = HttpRangeSource::open(
        Arc::clone(&net),
        &server.url,
        HttpRangeConfig {
            max_readahead_blocks: 0,
            ..HttpRangeConfig::default()
        },
        &cancel,
    )
    .expect("open");
    assert_eq!(state.request_count(), 1);

    // Pause the next range GET so 8 concurrent threads pile onto the same block.
    let gate = Arc::new(Notify::new());
    *state.delay_gate.lock().expect("lock") = Some(Arc::clone(&gate));

    let cancel_a = CancelToken::new();
    let cancel_b = CancelToken::new();
    let offset = (320 * 1024) as u64; // block 5

    let mut handles = Vec::new();
    // Follower A will cancel mid-flight; Followers 1..8 stay alive.
    {
        let s = src.clone();
        let c = cancel_a.clone();
        handles.push(thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            s.read_exact_at(offset, &mut buf, &c).map(|()| buf)
        }));
    }
    for _ in 0..7 {
        let s = src.clone();
        let c = cancel_b.clone();
        handles.push(thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            s.read_exact_at(offset, &mut buf, &c).map(|()| buf)
        }));
    }

    // Wait until the single deduplicated HTTP GET has reached the server.
    while state.range_gets_started.load(Ordering::SeqCst) < 2 {
        thread::sleep(Duration::from_millis(5));
    }
    // Give remaining threads a moment to join singleflight, then cancel Follower A only.
    thread::sleep(Duration::from_millis(30));
    cancel_a.cancel();

    let res_a = handles.remove(0).join().expect("join A");
    assert!(
        matches!(res_a, Err(IoError::Cancelled)),
        "cancelled follower must unwind immediately"
    );

    // Release the mock server response: all 7 remaining followers must succeed from the 1 GET.
    gate.notify_waiters();
    for h in handles {
        let buf = h.join().expect("join follower").expect("follower ok");
        assert_eq!(buf, payload[offset as usize..offset as usize + 4096]);
    }
    assert_eq!(
        state.request_count(),
        2,
        "8-way concurrent read must produce 0 duplicate HTTP fetches (1 open + 1 block GET)"
    );
}

#[test]
fn pinned_coalesced_prefetch_survives_lru_thrashing_and_tokio_thread_guard_holds() {
    let payload = pattern_bytes(1024 * 1024);
    let state = MockRangeState::new(payload.clone(), Some("\"pin-v1\""));
    let server = MockRangeServer::start(Arc::clone(&state));
    // Tiny 2-block LRU pool so unpinned reads immediately evict earlier blocks.
    let net = test_net(2 * RANGE_BLOCK_SIZE);
    let cancel = CancelToken::new();

    let src = HttpRangeSource::open(
        Arc::clone(&net),
        &server.url,
        HttpRangeConfig {
            max_readahead_blocks: 0,
            ..HttpRangeConfig::default()
        },
        &cancel,
    )
    .expect("open");

    // Prefetch two nearby ranges separated by < 1 block gap -> coalesced into 1 HTTP GET!
    let pin = src
        .prefetch_ranges(
            &[((300 * 1024) as u64, 4096), ((370 * 1024) as u64, 4096)],
            &cancel,
        )
        .expect("prefetch");
    assert_eq!(
        state.request_count(),
        2,
        "nearby prefetch ranges must coalesce into 1 HTTP GET"
    );
    assert!(pin.block_count() >= 2);

    // Thrash the tiny 2-block LRU pool with unrelated distant reads.
    let mut thrash = [0u8; 64];
    src.read_exact_at(700 * 1024, &mut thrash, &cancel)
        .expect("thrash 1");
    src.read_exact_at(800 * 1024, &mut thrash, &cancel)
        .expect("thrash 2");
    src.read_exact_at(900 * 1024, &mut thrash, &cancel)
        .expect("thrash 3");
    let reqs_before_pinned_read = state.request_count();

    // Reading the pinned ranges must still hit RAM with 0 extra HTTP requests!
    let mut b1 = vec![0u8; 4096];
    let mut b2 = vec![0u8; 4096];
    src.read_exact_at(300 * 1024, &mut b1, &cancel)
        .expect("pinned read 1");
    src.read_exact_at(370 * 1024, &mut b2, &cancel)
        .expect("pinned read 2");
    assert_eq!(b1, payload[300 * 1024..300 * 1024 + 4096]);
    assert_eq!(b2, payload[370 * 1024..370 * 1024 + 4096]);
    assert_eq!(
        state.request_count(),
        reqs_before_pinned_read,
        "pinned blocks must not trigger HTTP GETs even after LRU thrashing"
    );
    drop(pin);

    // Calling blocking `read_at` for an uncached block inside Tokio must return InvalidInput.
    let src_rt = src.clone();
    let res = net.handle().block_on(async move {
        let mut out = [0u8; 16];
        src_rt.read_at(550 * 1024, &mut out, &CancelToken::new())
    });
    assert!(
        matches!(res, Err(IoError::InvalidInput(_))),
        "blocking read inside Tokio worker must be rejected by guard"
    );
}

#[test]
fn rejects_forbidden_custom_headers_cross_origin_auth_redirects_and_response_etag_mismatch() {
    let payload = pattern_bytes(256 * 1024);
    let state = MockRangeState::new(payload, Some("\"v1\""));
    let server = MockRangeServer::start(Arc::clone(&state));
    let net = test_net(4 * RANGE_BLOCK_SIZE);
    let cancel = CancelToken::new();

    // Forbidden protocol-owned headers must be rejected on open.
    for forbidden in ["Range", "Accept-Encoding", "If-Match", "Host"] {
        let err = HttpRangeSource::open(
            Arc::clone(&net),
            &server.url,
            HttpRangeConfig {
                extra_headers: vec![(forbidden.to_owned(), "evil".to_owned())],
                ..HttpRangeConfig::default()
            },
            &cancel,
        )
        .expect_err("forbidden header must fail");
        assert!(matches!(err, RangeOpenError::InvalidHeader { .. }));
    }

    // Response ETag mismatch on a 206 (proxy ignoring If-Match) must fail with InvalidInput/Precondition.
    state.enforce_if_match.store(false, Ordering::SeqCst);
    let src = HttpRangeSource::open(
        Arc::clone(&net),
        &server.url,
        HttpRangeConfig {
            head_probe_bytes: 16 * 1024,
            max_readahead_blocks: 0,
            ..HttpRangeConfig::default()
        },
        &cancel,
    )
    .expect("open v1");
    *state.etag.lock().expect("lock") = Some("\"v2\"".to_owned());
    let mut buf = [0u8; 64];
    let err = src
        .read_at(128 * 1024, &mut buf, &cancel)
        .expect_err("response ETag mismatch must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("412") && msg.contains("ETag mismatch"),
        "expected 412 ETag mismatch error, got: {msg}"
    );

    // Dropping the last NetContext inside a Tokio runtime must not panic.
    let net2 = Arc::new(NetContext::new(NetConfig::default()).expect("net2"));
    let handle2 = net2.handle().clone();
    let jh = handle2.spawn(async move {
        drop(net2);
    });
    let _ = handle2.block_on(jh);
}

#[test]
fn custom_auth_headers_refuse_cross_origin_redirect() {
    let server = MockHttpServer::start(|_req, mut stream, _stop| async move {
        write_http_response(
            &mut stream,
            302,
            "Found",
            "Location: http://127.0.0.1:9/evil.tif\r\n",
            &[],
        )
        .await;
    });
    let addr = server.addr();
    let net = test_net(2 * RANGE_BLOCK_SIZE);
    let cancel = CancelToken::new();
    let err = HttpRangeSource::open(
        Arc::clone(&net),
        &format!("http://{addr}/asset.tif"),
        HttpRangeConfig {
            max_retries: 0,
            extra_headers: vec![("x-api-key".to_owned(), "secret-token".to_owned())],
            ..HttpRangeConfig::default()
        },
        &cancel,
    )
    .expect_err("cross-origin redirect with custom header must be refused");
    let msg = err.to_string();
    assert!(!msg.contains("secret-token"), "secret leaked: {msg}");
    assert!(matches!(err, RangeOpenError::Network(_)));
}

#[test]
fn release_head_pin_migrates_complete_and_eof_blocks_never_partial_non_eof_tails() {
    let cancel = CancelToken::new();

    // Case 1: Large file (512 KiB) with non-block-aligned 100 KiB head probe.
    // Block 0 (64 KiB) is complete -> migrated to RangeBlockPool.
    // Block 1 has only 36 KiB of 64 KiB (not EOF!) -> MUST NOT be migrated.
    let large_payload = pattern_bytes(512 * 1024);
    let state1 = MockRangeState::new(large_payload.clone(), Some("\"head-rel-v1\""));
    let server1 = MockRangeServer::start(Arc::clone(&state1));
    let net1 = test_net(2 * RANGE_BLOCK_SIZE);
    let src1 = HttpRangeSource::open(
        Arc::clone(&net1),
        &server1.url,
        HttpRangeConfig {
            head_probe_bytes: 100 * 1024,
            max_readahead_blocks: 0,
            ..HttpRangeConfig::default()
        },
        &cancel,
    )
    .expect("open large");
    assert_eq!(src1.pinned_head_bytes(), 100 * 1024);
    assert_eq!(state1.request_count(), 1);

    src1.release_head_pin();
    assert_eq!(src1.pinned_head_bytes(), 0);
    // Idempotent second call.
    src1.release_head_pin();

    // Reading block 0 hits the migrated block in RangeBlockPool (0 extra HTTP GETs).
    let mut b0 = vec![0u8; 4096];
    src1.read_exact_at(0, &mut b0, &cancel).expect("read b0");
    assert_eq!(b0, large_payload[..4096]);
    assert_eq!(
        state1.request_count(),
        1,
        "migrated complete block 0 must hit RangeBlockPool without HTTP"
    );

    // Reading into block 1 (even within the original 100 KiB probe window) MUST
    // fetch the complete 64 KiB block 1 from the server (never returning truncated data).
    let mut b1 = vec![0u8; 4096];
    src1.read_exact_at((64 * 1024) as u64, &mut b1, &cancel)
        .expect("read b1");
    assert_eq!(b1, large_payload[64 * 1024..64 * 1024 + 4096]);
    assert_eq!(
        state1.request_count(),
        2,
        "partial non-EOF tail block 1 must not be migrated and must fetch full block"
    );

    // PrefetchPin on block 0 after head-pin release must actually pin block 0
    // so it survives RangeBlockPool LRU thrashing.
    let pin = src1
        .prefetch_ranges(&[(0, 4096)], &cancel)
        .expect("prefetch b0 after release");
    assert_eq!(pin.block_count(), 1);
    let mut thrash = [0u8; 64];
    src1.read_exact_at(256 * 1024, &mut thrash, &cancel)
        .expect("thrash 1");
    src1.read_exact_at(320 * 1024, &mut thrash, &cancel)
        .expect("thrash 2");
    src1.read_exact_at(384 * 1024, &mut thrash, &cancel)
        .expect("thrash 3");
    let reqs_before = state1.request_count();
    src1.read_exact_at(0, &mut b0, &cancel)
        .expect("pinned b0 read");
    assert_eq!(b0, large_payload[..4096]);
    assert_eq!(
        state1.request_count(),
        reqs_before,
        "block 0 pinned after release_head_pin must survive LRU eviction"
    );
    drop(pin);

    // Case 2: Smaller file (100 KiB total) where the 256 KiB head probe reaches exact EOF.
    // Both block 0 (64 KiB) and shorter final EOF block 1 (36 KiB) MUST be migrated.
    let small_payload = pattern_bytes(100 * 1024);
    let state2 = MockRangeState::new(small_payload.clone(), Some("\"head-eof-v1\""));
    let server2 = MockRangeServer::start(Arc::clone(&state2));
    let net2 = test_net(4 * RANGE_BLOCK_SIZE);
    let src2 = HttpRangeSource::open(
        Arc::clone(&net2),
        &server2.url,
        HttpRangeConfig {
            head_probe_bytes: 256 * 1024,
            max_readahead_blocks: 0,
            ..HttpRangeConfig::default()
        },
        &cancel,
    )
    .expect("open small");
    assert_eq!(src2.pinned_head_bytes(), 100 * 1024);
    assert_eq!(state2.request_count(), 1);

    src2.release_head_pin();
    assert_eq!(src2.pinned_head_bytes(), 0);

    let mut tail = vec![0u8; 4096];
    let tail_off = (96 * 1024) as u64;
    src2.read_exact_at(tail_off, &mut tail, &cancel)
        .expect("read eof tail");
    assert_eq!(
        tail,
        small_payload[tail_off as usize..tail_off as usize + 4096]
    );
    assert_eq!(
        state2.request_count(),
        1,
        "exact EOF final block must migrate into RangeBlockPool with 0 extra HTTP GETs"
    );

    // Case 3: Weak/missing ETag (BlockPoolKey::Isolated) + PrefetchPin acquired
    // BEFORE release_head_pin still pins block 0 safely across head release and
    // LRU thrashing, while keeping isolated opens separate in RangeBlockPool.
    let iso_payload = pattern_bytes(384 * 1024);
    let state3 = MockRangeState::new(iso_payload.clone(), Some("W/\"weak-etag\""));
    let server3 = MockRangeServer::start(Arc::clone(&state3));
    let net3 = test_net(2 * RANGE_BLOCK_SIZE);
    let src3 = HttpRangeSource::open(
        Arc::clone(&net3),
        &server3.url,
        HttpRangeConfig {
            head_probe_bytes: 128 * 1024,
            max_readahead_blocks: 0,
            ..HttpRangeConfig::default()
        },
        &cancel,
    )
    .expect("open weak-etag");
    let pre_pin = src3
        .prefetch_ranges(&[(0, 4096)], &cancel)
        .expect("prefetch block 0 before head release");
    assert_eq!(pre_pin.block_count(), 1);
    assert_eq!(
        state3.request_count(),
        1,
        "prefetching inside pinned head must reuse RAM with 0 HTTP GETs"
    );
    src3.release_head_pin();
    assert_eq!(src3.pinned_head_bytes(), 0);
    // Thrash the 2-block pool after releasing head pin; block 0 must stay pinned.
    let mut thrash3 = [0u8; 64];
    src3.read_exact_at(192 * 1024, &mut thrash3, &cancel)
        .expect("thrash3 a");
    src3.read_exact_at(256 * 1024, &mut thrash3, &cancel)
        .expect("thrash3 b");
    src3.read_exact_at(320 * 1024, &mut thrash3, &cancel)
        .expect("thrash3 c");
    let reqs_before_pinned = state3.request_count();
    let mut b0_iso = vec![0u8; 4096];
    src3.read_exact_at(0, &mut b0_iso, &cancel)
        .expect("pinned weak-etag b0");
    assert_eq!(b0_iso, iso_payload[..4096]);
    assert_eq!(
        state3.request_count(),
        reqs_before_pinned,
        "PrefetchPin acquired before release_head_pin must keep block 0 pinned"
    );
    drop(pre_pin);
}

#[test]
fn cog_header_cache_enables_zero_rtt_offline_open_and_invalidates_on_412() {
    let payload = pattern_bytes(384 * 1024);
    let state = MockRangeState::new(payload.clone(), Some("\"cog-v1\""));
    let server = MockRangeServer::start(Arc::clone(&state));
    let public_url = format!("http://{}/scene/B04.tif", server._server.addr());
    let header_cache = Arc::new(InMemoryCogHeaderCache::default());
    let net = test_net(2 * 1024 * 1024);
    net.set_cog_header_cache(Some(Arc::clone(&header_cache) as Arc<dyn CogHeaderCache>));
    let cancel = CancelToken::new();

    // 1. Cold open of a public unauthenticated URL issues 1 HTTP head probe and
    //    persists into CogHeaderCache.
    let cold = HttpRangeSource::open(
        Arc::clone(&net),
        &public_url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect("cold open");
    assert_eq!(state.request_count(), 1);
    let canonical = cold.canonical_url().to_owned();
    let fp_cold = cold.fingerprint();
    assert!(
        header_cache.contains(&canonical),
        "cold open with strong ETag must populate cog_headers cache"
    );

    // 0-byte 416 object MUST NOT be written to `cog_headers`.
    let empty_server = MockRangeServer::start(MockRangeState::new(Vec::new(), Some("\"empty\"")));
    let empty_url = format!("http://{}/scene/empty.tif", empty_server._server.addr());
    let empty_src = HttpRangeSource::open(
        Arc::clone(&net),
        &empty_url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect("open 0-byte 416");
    assert!(!header_cache.contains(empty_src.canonical_url()));

    // 2. Flip NetContext OFFLINE AND set allow_network=false: reopening the same
    //    COG MUST succeed in < 1 ms with ZERO HTTP requests, yield the exact
    //    same SourceFingerprint, and serve head bytes strictly from RAM!
    net.set_offline(true);
    let warm_offline = HttpRangeSource::open(
        Arc::clone(&net),
        &public_url,
        HttpRangeConfig {
            allow_network: false,
            ..HttpRangeConfig::default()
        },
        &cancel,
    )
    .expect("warm offline open from cog_headers cache");
    assert_eq!(
        state.request_count(),
        1,
        "warm cached open must issue 0 HTTP requests"
    );
    assert_eq!(warm_offline.http_requests(), 0);
    assert_eq!(warm_offline.len(), payload.len() as u64);
    assert_eq!(warm_offline.strong_etag(), Some("\"cog-v1\""));
    assert_eq!(warm_offline.fingerprint(), fp_cold);

    let mut head_buf = vec![0u8; 8192];
    warm_offline
        .read_exact_at(0, &mut head_buf, &cancel)
        .expect("read cached head probe offline");
    assert_eq!(head_buf, payload[..8192]);
    assert_eq!(state.request_count(), 1);

    // An uncached URL while offline or allow_network=false fails cleanly with Offline.
    let uncached_err = HttpRangeSource::open(
        Arc::clone(&net),
        &format!("http://{}/uncached.tif", server._server.addr()),
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect_err("uncached offline open must fail");
    assert!(matches!(uncached_err, RangeOpenError::Offline));
    assert_eq!(state.request_count(), 1);

    // 3. Complete open (`release_head_pin()`), return online, and rotate the
    //    server ETag to `"cog-v2"` so a subsequent block fetch past the 256 KiB
    //    head receives `412 Precondition Failed`: HttpRangeSource MUST
    //    automatically invalidate `cog_headers`!
    warm_offline.release_head_pin();
    net.set_offline(false);
    *state.etag.lock().expect("lock") = Some("\"cog-v2\"".to_owned());
    let mut tail_buf = [0u8; 64];
    let err = warm_offline
        .read_exact_at(300 * 1024, &mut tail_buf, &cancel)
        .expect_err("ETag change must trigger 412 Precondition Failed");
    assert!(
        err.to_string().contains("412"),
        "expected HTTP 412 error, got: {err}"
    );
    assert!(
        !header_cache.contains(&canonical),
        "412 Precondition Failed must automatically invalidate cog_headers entry"
    );
    assert!(header_cache.invalidations() >= 1);

    // 4. Subsequent open re-probes over HTTP and caches the new `"cog-v2"` ETag!
    let reopened = HttpRangeSource::open(
        Arc::clone(&net),
        &public_url,
        HttpRangeConfig::default(),
        &cancel,
    )
    .expect("reopen after 412 invalidation");
    assert_eq!(reopened.strong_etag(), Some("\"cog-v2\""));
    assert!(header_cache.contains(&canonical));
}
