//! Thread-safe HTTP Range [`ByteSource`] implementation with consumed-only
//! sequential readahead, pinned head caching, shared LRU pooling, and
//! multi-block singleflight.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use reqwest::header::{HeaderName, HeaderValue};
use veldmap_core::clock::current_unix_secs;
use veldmap_core::io::{ByteSource, IoError};
use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_core::tile::SourceFingerprint;

use crate::context::{NetContext, NetworkGate, OnlineGateError};
use crate::http::{link_cancel_token, parse_custom_headers};
use crate::limiter::HostLimiters;
use crate::redact::{EncodedSecret, sanitize_url_for_display};
use crate::url::{extract_host, url_has_presigned_query, url_has_userinfo};

use super::config::{HttpRangeConfig, RangeOpenError};
use super::header_cache::{CogHeaderCache, CogHeaderCacheEntry};
use super::pool::{BlockPoolKey, PrefetchBudget, RANGE_BLOCK_SIZE, RangeBlockPool};
use super::protocol::fingerprint_remote_source;
use super::singleflight::{
    BlockFlight, LeaderCleanupGuard, SharedRangeError, SingleflightTable, WaiterGuard,
};
use super::transport::{RangeFetchMode, RangeFetchRequest, RangeTransportError, fetch_range_http};

/// Maximum blocks coalesced into one HTTP Range GET (`64 * 64 KiB = 4 MiB`).
const MAX_COALESCED_SPAN_BLOCKS: u64 = 64;

impl From<OnlineGateError> for RangeOpenError {
    fn from(err: OnlineGateError) -> Self {
        match err {
            OnlineGateError::Cancelled => Self::Cancelled,
            OnlineGateError::Offline => Self::Offline,
        }
    }
}

#[derive(Default)]
struct ReadaheadTracker {
    last_consumed_block: Option<u64>,
    sequential_streak: u64,
}

impl ReadaheadTracker {
    fn extra_blocks(&mut self, first_block: u64, last_block: u64, max_ra: u64) -> u64 {
        if self
            .last_consumed_block
            .is_some_and(|prev| first_block == prev.saturating_add(1))
        {
            self.sequential_streak = self.sequential_streak.saturating_add(1);
        } else if self
            .last_consumed_block
            .is_some_and(|prev| first_block == prev && last_block == prev)
        {
            // Repeated sub-block read within the same 64 KiB block keeps the
            // current sequential streak intact without advancing it.
        } else {
            self.sequential_streak = 0;
        }
        self.last_consumed_block = Some(last_block);

        if max_ra == 0 || self.sequential_streak == 0 {
            0
        } else {
            (1u64 << (self.sequential_streak.min(4) - 1)).min(max_ra)
        }
    }
}

type ActivePinMap = HashMap<u64, (usize, Arc<[u8]>)>;

/// Immutable remote object identity and HTTP transport metadata for a single
/// [`HttpRangeSource`] instance.
struct RangeMeta {
    url: String,
    canonical_url: Arc<str>,
    host: String,
    len: u64,
    strong_etag: Option<Arc<str>>,
    instance_id: u64,
    fingerprint: SourceFingerprint,
    extra_headers: Vec<(HeaderName, HeaderValue)>,
    secrets: Vec<EncodedSecret>,
    max_readahead_blocks: u64,
    max_retries: usize,
}

/// Internal shared state for [`HttpRangeSource`].
///
/// Intentionally holds cloned inner `Arc`s / handles rather than
/// `Arc<NetContext>` so spawned Tokio singleflight tasks can never drop the
/// last `NetContext` (and its `tokio::runtime::Runtime`) on a Tokio worker.
pub(super) struct RangeInner {
    handle: tokio::runtime::Handle,
    shutdown: CancelToken,
    network_gate: Arc<NetworkGate>,
    client: reqwest::Client,
    host_limiters: Arc<HostLimiters>,
    range_pool: Arc<RangeBlockPool>,
    prefetch_budget: Arc<PrefetchBudget>,
    received_bytes: Arc<AtomicU64>,
    cog_header_cache: Option<Arc<dyn CogHeaderCache>>,
    meta: RangeMeta,
    pinned_head: Mutex<Option<Arc<[u8]>>>,
    pinned_head_len: AtomicU64,
    network_allowed: AtomicBool,
    singleflight: Arc<SingleflightTable>,
    active_pins: Mutex<ActivePinMap>,
    readahead: Mutex<ReadaheadTracker>,
    #[cfg(any(test, feature = "test-support"))]
    http_requests: AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    bytes_delivered: AtomicU64,
}

impl RangeInner {
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn handle(&self) -> &tokio::runtime::Handle {
        &self.handle
    }

    pub(super) fn shutdown(&self) -> &CancelToken {
        &self.shutdown
    }

    pub(super) fn prefetch_budget(&self) -> &Arc<PrefetchBudget> {
        &self.prefetch_budget
    }

    pub(super) const fn len(&self) -> u64 {
        self.meta.len
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn pinned_head_len(&self) -> u64 {
        self.pinned_head_len.load(Ordering::Acquire)
    }

    fn pinned_head_snapshot(&self) -> Option<Arc<[u8]>> {
        if self.pinned_head_len.load(Ordering::Acquire) == 0 {
            return None;
        }
        lock_unpoisoned(&self.pinned_head).as_ref().map(Arc::clone)
    }

    /// Migrate complete `64 KiB` head blocks (plus a shorter final block
    /// strictly when `start + len == file_len`, never partial non-EOF tails)
    /// into [`RangeBlockPool`] **before** clearing the head pin.
    ///
    /// Inserts in reverse block order so block `0` (TIFF header / root IFD)
    /// lands at the MRU end of the pool.
    pub(super) fn release_head_pin(&self) {
        if let Some(head) = self.pinned_head_snapshot() {
            let mut migratable: Vec<(u64, usize, usize)> = Vec::new();
            let mut block_idx = 0u64;
            loop {
                let start_u64 = block_idx.saturating_mul(RANGE_BLOCK_SIZE as u64);
                let Ok(start) = usize::try_from(start_u64) else {
                    break;
                };
                if start >= head.len() {
                    break;
                }
                let expected = self.expected_block_len(block_idx);
                let avail = head.len() - start;
                if expected == 0 || avail < expected {
                    // Never insert a partial non-EOF tail into `RangeBlockPool`.
                    break;
                }
                migratable.push((block_idx, start, expected));
                block_idx = block_idx.saturating_add(1);
            }
            for (blk, start, expected) in migratable.into_iter().rev() {
                let slice: Arc<[u8]> = Arc::from(&head[start..start + expected]);
                self.insert_into_pool(blk, &slice);
            }
            let mut guard = lock_unpoisoned(&self.pinned_head);
            *guard = None;
            self.pinned_head_len.store(0, Ordering::Release);
        }
        // Open-time IFD parsing completed cleanly; lift any `allow_network = false`
        // IFD cap so post-open explicit user actions (Click-to-Inspect, Analytics,
        // GeoTIFF Export) remain permitted under `Pause / Metered`.
        self.network_allowed.store(true, Ordering::Release);
    }

    fn pool_key(&self, block_idx: u64) -> BlockPoolKey {
        match &self.meta.strong_etag {
            Some(etag) => BlockPoolKey::Strong {
                canonical_url: Arc::clone(&self.meta.canonical_url),
                strong_etag: Arc::clone(etag),
                block_idx,
            },
            None => BlockPoolKey::Isolated {
                instance_id: self.meta.instance_id,
                block_idx,
            },
        }
    }

    fn total_blocks(&self) -> u64 {
        self.meta.len.div_ceil(RANGE_BLOCK_SIZE as u64)
    }

    pub(super) fn expected_block_len(&self, block_idx: u64) -> usize {
        let start = block_idx.saturating_mul(RANGE_BLOCK_SIZE as u64);
        if start >= self.meta.len {
            return 0;
        }
        (self.meta.len - start).min(RANGE_BLOCK_SIZE as u64) as usize
    }

    pub(super) fn lookup_cached_block(&self, block_idx: u64) -> Option<Arc<[u8]>> {
        let start = block_idx.saturating_mul(RANGE_BLOCK_SIZE as u64);
        let expected_len = self.expected_block_len(block_idx);
        if expected_len == 0 {
            return None;
        }
        if let Some(head) = self.pinned_head_snapshot()
            && start.saturating_add(expected_len as u64) <= head.len() as u64
        {
            let s = start as usize;
            return Some(Arc::from(&head[s..s + expected_len]));
        }
        if let Some((_, data)) = lock_unpoisoned(&self.active_pins).get(&block_idx) {
            return Some(Arc::clone(data));
        }
        self.range_pool.get(&self.pool_key(block_idx))
    }

    pub(super) fn pin_blocks(
        &self,
        needed_blocks: &[u64],
        resolved: &HashMap<u64, Arc<[u8]>>,
    ) -> Vec<u64> {
        let mut pinned_blocks = Vec::with_capacity(resolved.len());
        let mut pins = lock_unpoisoned(&self.active_pins);
        for &blk in needed_blocks {
            if let Some(data) = resolved.get(&blk) {
                pins.entry(blk)
                    .and_modify(|(rc, _)| *rc = rc.saturating_add(1))
                    .or_insert_with(|| (1, Arc::clone(data)));
                pinned_blocks.push(blk);
            }
        }
        pinned_blocks
    }

    pub(super) fn unpin_blocks(&self, blocks: &[u64]) {
        if blocks.is_empty() {
            return;
        }
        let mut pins = lock_unpoisoned(&self.active_pins);
        for &blk in blocks {
            if let Some((refcount, _)) = pins.get_mut(&blk) {
                *refcount = refcount.saturating_sub(1);
                if *refcount == 0 {
                    pins.remove(&blk);
                }
            }
        }
    }

    fn insert_into_pool(&self, block_idx: u64, data: &Arc<[u8]>) {
        self.range_pool
            .insert(self.pool_key(block_idx), Arc::clone(data));
    }

    async fn invalidate_cached_header_async(&self) {
        let Some(cache) = self.cog_header_cache.as_ref().map(Arc::clone) else {
            return;
        };
        let canonical = self.meta.canonical_url.to_string();
        if let Err(err) = tokio::task::spawn_blocking(move || cache.invalidate(&canonical)).await {
            tracing::debug!(error = %err, "COG header cache invalidation task failed");
        }
    }

    fn invalidate_cached_header_blocking(&self) {
        if let Some(cache) = self.cog_header_cache.as_ref()
            && let Err(err) = cache.invalidate(&self.meta.canonical_url)
        {
            tracing::debug!(error = %err, "COG header cache invalidation failed");
        }
    }

    async fn fetch_block_span_http(
        &self,
        start_block: u64,
        end_block: u64,
        cancel: &CancelToken,
        online_token: &CancelToken,
    ) -> Result<HashMap<u64, Arc<[u8]>>, SharedRangeError> {
        let byte_start = start_block.saturating_mul(RANGE_BLOCK_SIZE as u64);
        let byte_end_excl = end_block
            .saturating_add(1)
            .saturating_mul(RANGE_BLOCK_SIZE as u64)
            .min(self.meta.len);
        if byte_start >= byte_end_excl {
            return Ok(HashMap::new());
        }
        let byte_end_incl = byte_end_excl - 1;

        let req_cfg = RangeFetchRequest {
            client: &self.client,
            host_limiters: &self.host_limiters,
            url: &self.meta.url,
            host: &self.meta.host,
            extra_headers: &self.meta.extra_headers,
            secrets: &self.meta.secrets,
            max_retries: self.meta.max_retries,
            mode: RangeFetchMode::BlockSpan {
                byte_start,
                byte_end_incl,
                total_len: self.meta.len,
                strong_etag: self.meta.strong_etag.as_deref(),
            },
            received_bytes: &self.received_bytes,
            #[cfg(any(test, feature = "test-support"))]
            request_counter: &self.http_requests,
        };
        let resp = match fetch_range_http(&req_cfg, cancel).await {
            Ok(resp) => resp,
            Err(RangeTransportError::Cancelled)
                if self.network_gate.is_offline_abort(online_token, None) =>
            {
                return Err(SharedRangeError::Transport(RangeTransportError::Offline));
            }
            Err(err) => {
                if matches!(
                    err,
                    RangeTransportError::PreconditionFailed(_)
                        | RangeTransportError::HttpStatus { code: 404, .. }
                ) {
                    self.invalidate_cached_header_async().await;
                }
                return Err(SharedRangeError::Transport(err));
            }
        };
        let body = resp.body;

        #[cfg(any(test, feature = "test-support"))]
        self.bytes_delivered
            .fetch_add(body.len() as u64, Ordering::Relaxed);

        let mut blocks = HashMap::with_capacity((end_block - start_block + 1) as usize);
        let mut cursor = 0usize;
        for blk in start_block..=end_block {
            let blen = self.expected_block_len(blk);
            if blen == 0 || cursor + blen > body.len() {
                break;
            }
            let slice: Arc<[u8]> = Arc::from(&body[cursor..cursor + blen]);
            self.insert_into_pool(blk, &slice);
            blocks.insert(blk, slice);
            cursor += blen;
        }
        Ok(blocks)
    }

    pub(super) async fn fetch_blocks_singleflight(
        self: &Arc<Self>,
        missing_blocks: &[u64],
        max_gap_blocks: u64,
        caller_cancel: &CancelToken,
    ) -> Result<HashMap<u64, Arc<[u8]>>, IoError> {
        if missing_blocks.is_empty() {
            return Ok(HashMap::new());
        }
        if !self.network_allowed.load(Ordering::Acquire) {
            return Err(IoError::Offline);
        }
        let Some(online_token) = self.network_gate.snapshot_online_token() else {
            return Err(IoError::Offline);
        };
        let plan = self.singleflight.claim_spans(
            missing_blocks,
            max_gap_blocks,
            MAX_COALESCED_SPAN_BLOCKS,
            &online_token,
        );

        let mut flights_to_wait: Vec<(Arc<BlockFlight>, WaiterGuard)> = plan.joined;

        for span in plan.started {
            let start_block = span.blocks[0];
            let end_block = *span.blocks.last().unwrap_or(&start_block);
            let inner = Arc::clone(self);
            let flight = Arc::clone(&span.flight);
            let leader_guard: LeaderCleanupGuard = span.leader_guard;
            let span_online_token = online_token.clone();
            self.handle.spawn(async move {
                let outcome = inner
                    .fetch_block_span_http(
                        start_block,
                        end_block,
                        flight.cancel_token(),
                        &span_online_token,
                    )
                    .await
                    .map(Arc::new);
                leader_guard.finish(outcome);
            });
            flights_to_wait.push((span.flight, span.waiter));
        }

        let mut collected = HashMap::with_capacity(missing_blocks.len());
        for (flight, waiter) in flights_to_wait {
            let blocks = flight.wait(waiter, caller_cancel).await?;
            for &blk in missing_blocks {
                if let Some(data) = blocks.get(&blk) {
                    collected.insert(blk, Arc::clone(data));
                }
            }
        }
        Ok(collected)
    }
}

fn validate_cached_probe(
    canonical: &str,
    cached: &CogHeaderCacheEntry,
) -> Result<SourceFingerprint, RangeOpenError> {
    if cached.canonical_url != canonical {
        return Err(RangeOpenError::InvalidResponse(
            "cached COG header canonical URL mismatch".to_owned(),
        ));
    }
    if cached.strong_etag.is_empty() {
        return Err(RangeOpenError::InvalidResponse(
            "cached COG header missing strong ETag".to_owned(),
        ));
    }
    if cached.content_length == 0 || cached.head_probe_bytes.is_empty() {
        return Err(RangeOpenError::InvalidResponse(
            "cached COG header has empty payload or zero content length".to_owned(),
        ));
    }
    if (cached.head_probe_bytes.len() as u64) > cached.content_length {
        return Err(RangeOpenError::InvalidResponse(
            "cached COG head probe exceeds content length".to_owned(),
        ));
    }
    let expected_fp = SourceFingerprint::from_hex(&cached.fingerprint_hex).ok_or_else(|| {
        RangeOpenError::InvalidResponse("cached COG header has malformed fingerprint".to_owned())
    })?;
    let computed_fp = fingerprint_remote_source(
        canonical,
        cached.content_length,
        Some(&cached.strong_etag),
        &cached.head_probe_bytes,
    );
    if computed_fp != expected_fp {
        return Err(RangeOpenError::InvalidResponse(
            "cached COG header fingerprint verification failed".to_owned(),
        ));
    }
    Ok(computed_fp)
}

/// Zero-network, zero-Tokio [`ByteSource`] backed strictly by a validated
/// [`CogHeaderCacheEntry`] head probe (used in `--offline` air-gapped sessions
/// where [`NetContext`] is never constructed).
///
/// Serves bytes inside `0..head_probe_bytes.len()` directly from RAM and
/// returns [`IoError::Offline`] for any read extending past the cached head.
#[derive(Clone)]
pub struct CachedHeadByteSource {
    canonical_url: Arc<str>,
    content_length: u64,
    fingerprint: SourceFingerprint,
    head_probe_bytes: Arc<[u8]>,
}

impl fmt::Debug for CachedHeadByteSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedHeadByteSource")
            .field("canonical_url", &self.canonical_url)
            .field("content_length", &self.content_length)
            .field("head_probe_len", &self.head_probe_bytes.len())
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

impl CachedHeadByteSource {
    /// Validate `cached` against `url`'s canonical identity and construct a
    /// zero-network [`CachedHeadByteSource`] without touching `NetContext` or
    /// Tokio.
    pub fn from_cached_probe(
        url: &str,
        cached: CogHeaderCacheEntry,
    ) -> Result<Self, RangeOpenError> {
        let trimmed_url = url.trim();
        let canonical = crate::url::sanitize_url_for_persistence(trimmed_url)
            .ok_or_else(|| RangeOpenError::InvalidUrl(sanitize_url_for_display(trimmed_url)))?;
        let fingerprint = validate_cached_probe(&canonical, &cached)?;
        Ok(Self {
            canonical_url: Arc::from(canonical),
            content_length: cached.content_length,
            fingerprint,
            head_probe_bytes: Arc::from(cached.head_probe_bytes),
        })
    }

    /// Canonical sanitized URL identifying this cached remote object.
    pub fn canonical_url(&self) -> &str {
        &self.canonical_url
    }

    /// Deterministic [`SourceFingerprint`] matching the online `HttpRangeSource`.
    pub fn fingerprint(&self) -> SourceFingerprint {
        self.fingerprint
    }
}

impl ByteSource for CachedHeadByteSource {
    fn len(&self) -> u64 {
        self.content_length
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn read_at(&self, offset: u64, buf: &mut [u8], cancel: &CancelToken) -> Result<usize, IoError> {
        if cancel.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        if buf.is_empty() || offset >= self.content_length {
            return Ok(0);
        }
        let avail = (self.content_length - offset).min(buf.len() as u64) as usize;
        let end = offset.saturating_add(avail as u64);
        if end <= self.head_probe_bytes.len() as u64 {
            let start = offset as usize;
            buf[..avail].copy_from_slice(&self.head_probe_bytes[start..start + avail]);
            Ok(avail)
        } else {
            Err(IoError::Offline)
        }
    }
}

/// Thread-safe HTTP Range [`ByteSource`] backed by [`NetContext`].
#[derive(Clone)]
pub struct HttpRangeSource {
    inner: Arc<RangeInner>,
}

impl fmt::Debug for HttpRangeSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpRangeSource")
            .field("url", &sanitize_url_for_display(&self.inner.meta.url))
            .field("len", &self.inner.meta.len)
            .field("has_strong_etag", &self.inner.meta.strong_etag.is_some())
            .field("fingerprint", &self.inner.meta.fingerprint)
            .finish()
    }
}

impl HttpRangeSource {
    pub(super) fn inner(&self) -> &Arc<RangeInner> {
        &self.inner
    }

    /// Construct an [`HttpRangeSource`] locally from a previously persisted
    /// [`CogHeaderCacheEntry`] with **zero HTTP requests** (safe in Offline and
    /// Metered modes).
    ///
    /// Pre-seeds the initial `0..head_probe_bytes.len()` head buffer so
    /// `SinglePassIfdReader` parses all GeoTIFF IFDs strictly from RAM and
    /// immediately yields the exact deterministic [`SourceFingerprint`].
    pub fn open_from_cached_probe(
        net: Arc<NetContext>,
        url: &str,
        config: HttpRangeConfig,
        cached: CogHeaderCacheEntry,
        cancel: &CancelToken,
    ) -> Result<Self, RangeOpenError> {
        if cancel.is_cancelled() || net.shutdown_token().is_cancelled() {
            return Err(RangeOpenError::Cancelled);
        }
        let trimmed_url = url.trim();
        let canonical = crate::url::sanitize_url_for_persistence(trimmed_url)
            .ok_or_else(|| RangeOpenError::InvalidUrl(sanitize_url_for_display(trimmed_url)))?;
        let host = extract_host(trimmed_url);
        let parsed = parse_custom_headers(&config.extra_headers)
            .map_err(|(name, reason)| RangeOpenError::InvalidHeader { name, reason })?;
        let cacheable = parsed.headers.is_empty()
            && !url_has_presigned_query(trimmed_url)
            && !url_has_userinfo(trimmed_url);
        let header_cache = if cacheable {
            config
                .header_cache
                .clone()
                .or_else(|| net.cog_header_cache())
        } else {
            None
        };
        Self::build_from_cached_probe(
            &net,
            trimmed_url,
            &canonical,
            host,
            parsed.headers,
            parsed.secrets,
            &config,
            cached,
            header_cache,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal constructor forwarding already-validated URL/header parts without reparsing"
    )]
    fn build_from_cached_probe(
        net: &NetContext,
        trimmed_url: &str,
        canonical: &str,
        host: String,
        parsed_headers: Vec<(HeaderName, HeaderValue)>,
        secrets: Vec<EncodedSecret>,
        config: &HttpRangeConfig,
        cached: CogHeaderCacheEntry,
        cog_header_cache: Option<Arc<dyn CogHeaderCache>>,
    ) -> Result<Self, RangeOpenError> {
        let computed_fp = validate_cached_probe(canonical, &cached)?;

        let client = net.range_client_for(!parsed_headers.is_empty()).clone();
        let meta = RangeMeta {
            url: trimmed_url.to_owned(),
            canonical_url: Arc::from(canonical),
            host,
            len: cached.content_length,
            strong_etag: Some(Arc::from(cached.strong_etag)),
            instance_id: net.alloc_source_instance_id(),
            fingerprint: computed_fp,
            extra_headers: parsed_headers,
            secrets,
            max_readahead_blocks: config.max_readahead_blocks,
            max_retries: config.max_retries,
        };
        let head_len = cached.head_probe_bytes.len() as u64;
        let head_arc: Arc<[u8]> = Arc::from(cached.head_probe_bytes);
        let pinned_head = (head_len > 0).then_some(head_arc);

        let inner = Arc::new(RangeInner {
            handle: net.handle().clone(),
            shutdown: net.shutdown_token().clone(),
            network_gate: net.network_gate(),
            client,
            host_limiters: net.host_limiters(),
            range_pool: net.range_pool(),
            prefetch_budget: net.prefetch_budget(),
            received_bytes: net.received_bytes_counter(),
            cog_header_cache,
            meta,
            pinned_head: Mutex::new(pinned_head),
            pinned_head_len: AtomicU64::new(head_len),
            network_allowed: AtomicBool::new(config.allow_network),
            singleflight: Arc::new(SingleflightTable::new()),
            active_pins: Mutex::new(HashMap::new()),
            readahead: Mutex::new(ReadaheadTracker::default()),
            #[cfg(any(test, feature = "test-support"))]
            http_requests: AtomicU64::new(0),
            #[cfg(any(test, feature = "test-support"))]
            bytes_delivered: AtomicU64::new(0),
        });
        Ok(Self { inner })
    }

    /// Open a remote HTTP(S) Range object asynchronously.
    ///
    /// Checks any configured [`CogHeaderCache`] (`config.header_cache` or
    /// `net.cog_header_cache()`) **before** touching the network gate: on a
    /// validated cache hit, constructs `HttpRangeSource` locally with zero HTTP
    /// requests (even while Offline or Metered). On a cache miss, enforces
    /// `config.allow_network` + `NetworkGate`, performs a single adaptive
    /// `0..head_probe_bytes` GET (416-safe on 0-byte files), and persists
    /// strong-ETag head probes back into the cache.
    pub async fn open_async(
        net: Arc<NetContext>,
        url: &str,
        config: HttpRangeConfig,
        cancel: &CancelToken,
    ) -> Result<Self, RangeOpenError> {
        if cancel.is_cancelled() || net.shutdown_token().is_cancelled() {
            return Err(RangeOpenError::Cancelled);
        }
        let trimmed_url = url.trim();
        let canonical = crate::url::sanitize_url_for_persistence(trimmed_url)
            .ok_or_else(|| RangeOpenError::InvalidUrl(sanitize_url_for_display(trimmed_url)))?;
        let host = extract_host(trimmed_url);

        let parsed = parse_custom_headers(&config.extra_headers)
            .map_err(|(name, reason)| RangeOpenError::InvalidHeader { name, reason })?;
        let parsed_headers = parsed.headers;
        let secrets = parsed.secrets;

        // Exclude authenticated, presigned, and userinfo-bearing COGs from the
        // shared unauthenticated `cog_headers` cache (both lookup and write).
        let cacheable = parsed_headers.is_empty()
            && !url_has_presigned_query(trimmed_url)
            && !url_has_userinfo(trimmed_url);
        let header_cache = if cacheable {
            config
                .header_cache
                .clone()
                .or_else(|| net.cog_header_cache())
        } else {
            None
        };

        // 1. Zero-RTT cache fast path (runs BEFORE checking Online/Metered gate).
        if let Some(cache) = header_cache.as_ref() {
            let cache_clone = Arc::clone(cache);
            let key_clone = canonical.clone();
            let shutdown = net.shutdown_token();
            let lookup = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(RangeOpenError::Cancelled),
                _ = shutdown.cancelled() => return Err(RangeOpenError::Cancelled),
                res = tokio::task::spawn_blocking(move || cache_clone.get(&key_clone)) => res,
            };
            match lookup {
                Ok(Ok(Some(cached))) => {
                    match Self::build_from_cached_probe(
                        &net,
                        trimmed_url,
                        &canonical,
                        host.clone(),
                        parsed_headers.clone(),
                        secrets.clone(),
                        &config,
                        cached,
                        header_cache.clone(),
                    ) {
                        Ok(src) => return Ok(src),
                        Err(err) => {
                            tracing::debug!(
                                error = %err,
                                "Ignoring corrupt cached COG head probe; invalidating"
                            );
                            let inv_cache = Arc::clone(cache);
                            let inv_key = canonical.clone();
                            let _ =
                                tokio::task::spawn_blocking(move || inv_cache.invalidate(&inv_key))
                                    .await;
                        }
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "COG header cache read failed; falling back to HTTP");
                }
                Err(err) => {
                    tracing::debug!(error = %err, "COG header cache read task failed");
                }
            }
        }

        // 2. Cache miss -> require network permission & online gate.
        if !config.allow_network {
            return Err(RangeOpenError::Offline);
        }
        let online = net.enter_online(cancel).map_err(RangeOpenError::from)?;

        let client = net.range_client_for(!parsed_headers.is_empty()).clone();
        let host_limiters = net.host_limiters();
        let received_bytes = net.received_bytes_counter();
        #[cfg(any(test, feature = "test-support"))]
        let http_requests = AtomicU64::new(0);
        let req_cfg = RangeFetchRequest {
            client: &client,
            host_limiters: &host_limiters,
            url: trimmed_url,
            host: &host,
            extra_headers: &parsed_headers,
            secrets: &secrets,
            max_retries: config.max_retries,
            mode: RangeFetchMode::OpenProbe {
                probe_len: config.head_probe_bytes.max(1),
            },
            received_bytes: &received_bytes,
            #[cfg(any(test, feature = "test-support"))]
            request_counter: &http_requests,
        };
        let resp = match fetch_range_http(&req_cfg, online.cancel_token()).await {
            Ok(resp) => resp,
            Err(RangeTransportError::Cancelled) if online.is_offline_abort() => {
                return Err(RangeOpenError::Offline);
            }
            Err(err) => return Err(RangeOpenError::from(err)),
        };

        let fingerprint = fingerprint_remote_source(
            &canonical,
            resp.total_len,
            resp.strong_etag.as_deref(),
            &resp.body,
        );

        // 3. Persist validated non-empty strong-ETag head probe into `cog_headers`.
        if let (Some(cache), Some(strong_etag)) =
            (header_cache.as_ref(), resp.strong_etag.as_deref())
            && !cancel.is_cancelled()
            && resp.total_len > 0
            && !resp.body.is_empty()
        {
            let entry = CogHeaderCacheEntry {
                canonical_url: canonical.clone(),
                content_length: resp.total_len,
                strong_etag: strong_etag.to_owned(),
                fingerprint_hex: fingerprint.to_hex(),
                head_probe_bytes: resp.body.clone(),
                fetched_at_unix_secs: current_unix_secs(),
            };
            let cache_clone = Arc::clone(cache);
            let cancel_clone = cancel.clone();
            if let Ok(Err(err)) =
                tokio::task::spawn_blocking(move || cache_clone.put(&entry, &cancel_clone)).await
            {
                tracing::debug!(error = %err, "COG header cache write failed");
            }
        }

        let instance_id = net.alloc_source_instance_id();
        #[cfg(any(test, feature = "test-support"))]
        let delivered = resp.body.len() as u64;

        let meta = RangeMeta {
            url: trimmed_url.to_owned(),
            canonical_url: Arc::from(canonical),
            host,
            len: resp.total_len,
            strong_etag: resp.strong_etag.map(Arc::from),
            instance_id,
            fingerprint,
            extra_headers: parsed_headers,
            secrets,
            max_readahead_blocks: config.max_readahead_blocks,
            max_retries: config.max_retries,
        };

        let head_len = resp.body.len() as u64;
        let head_arc: Arc<[u8]> = Arc::from(resp.body);
        let pinned_head = if head_len > 0 { Some(head_arc) } else { None };

        let inner = Arc::new(RangeInner {
            handle: net.handle().clone(),
            shutdown: net.shutdown_token().clone(),
            network_gate: net.network_gate(),
            client,
            host_limiters,
            range_pool: net.range_pool(),
            prefetch_budget: net.prefetch_budget(),
            received_bytes,
            cog_header_cache: header_cache,
            meta,
            pinned_head: Mutex::new(pinned_head),
            pinned_head_len: AtomicU64::new(head_len),
            network_allowed: AtomicBool::new(config.allow_network),
            singleflight: Arc::new(SingleflightTable::new()),
            active_pins: Mutex::new(HashMap::new()),
            readahead: Mutex::new(ReadaheadTracker::default()),
            #[cfg(any(test, feature = "test-support"))]
            http_requests,
            #[cfg(any(test, feature = "test-support"))]
            bytes_delivered: AtomicU64::new(delivered),
        });

        Ok(Self { inner })
    }

    /// Blocking wrapper around [`Self::open_async`], asserting that it is never
    /// invoked from inside a Tokio worker thread.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open(
        net: Arc<NetContext>,
        url: &str,
        config: HttpRangeConfig,
        cancel: &CancelToken,
    ) -> Result<Self, RangeOpenError> {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "blocking HttpRangeSource::open called inside a Tokio runtime"
        );
        let handle = net.handle().clone();
        handle.block_on(Self::open_async(net, url, config, cancel))
    }

    /// Canonical URL with lowercased scheme/authority and credentials/query
    /// stripped.
    #[cfg(any(test, feature = "test-support"))]
    pub fn canonical_url(&self) -> &str {
        &self.inner.meta.canonical_url
    }

    /// Validated strong RFC 9110 `ETag`, if supplied by the server.
    #[cfg(any(test, feature = "test-support"))]
    pub fn strong_etag(&self) -> Option<&str> {
        self.inner.meta.strong_etag.as_deref()
    }

    /// Deterministic [`SourceFingerprint`] derived during open with zero extra
    /// HTTP round-trips.
    pub fn fingerprint(&self) -> SourceFingerprint {
        self.inner.meta.fingerprint
    }

    /// Maximum cumulative byte budget for pinned HTTP Range prefetches on the
    /// shared [`NetContext`] backing this source (`>= RANGE_BLOCK_SIZE`).
    pub fn prefetch_budget_cap_bytes(&self) -> usize {
        self.inner.prefetch_budget().cap_bytes()
    }

    /// Migrate complete `64 KiB` head blocks (and any exact EOF final block,
    /// never partial non-EOF tails) into the shared bounded `RangeBlockPool`
    /// and release the initial open-time head pin.
    ///
    /// Typically called once header/IFD parsing completes to bound per-source
    /// head memory; safe even if [`super::PrefetchPin`]s already cover head
    /// blocks because prefetching always pins requested head blocks in
    /// `active_pins`.
    pub fn release_head_pin(&self) {
        self.inner.release_head_pin();
    }

    /// Best-effort invalidate any cached `cog_headers` row for this source's
    /// canonical URL (invoked if downstream TIFF/COG IFD parsing detects a
    /// corrupt header).
    pub fn invalidate_cached_header(&self) {
        self.inner.invalidate_cached_header_blocking();
    }

    /// Currently pinned initial-head bytes held outside the shared LRU pool
    /// (`0` after [`Self::release_head_pin`]).
    #[cfg(any(test, feature = "test-support"))]
    pub fn pinned_head_bytes(&self) -> usize {
        self.inner.pinned_head_len() as usize
    }

    /// Total HTTP GET requests issued by this source (including open probe).
    #[cfg(any(test, feature = "test-support"))]
    pub fn http_requests(&self) -> u64 {
        self.inner.http_requests.load(Ordering::Relaxed)
    }

    /// Total HTTP response payload bytes delivered to this source.
    #[cfg(any(test, feature = "test-support"))]
    pub fn bytes_delivered(&self) -> u64 {
        self.inner.bytes_delivered.load(Ordering::Relaxed)
    }
}

fn copy_blocks_into_buf(
    offset: u64,
    avail: usize,
    first_block: u64,
    cached: &[Option<Arc<[u8]>>],
    buf: &mut [u8],
) -> Result<usize, IoError> {
    let mut dst_pos = 0usize;
    let mut cursor = offset;
    for (i, slot) in cached.iter().enumerate() {
        let blk = first_block + i as u64;
        let data = slot.as_ref().ok_or(IoError::UnexpectedEof {
            offset,
            requested: avail,
            read: dst_pos,
        })?;
        let blk_start = blk * RANGE_BLOCK_SIZE as u64;
        let in_blk_start = (cursor - blk_start) as usize;
        let take = (avail - dst_pos).min(data.len().saturating_sub(in_blk_start));
        if take == 0 {
            return Err(IoError::UnexpectedEof {
                offset,
                requested: avail,
                read: dst_pos,
            });
        }
        buf[dst_pos..dst_pos + take].copy_from_slice(&data[in_blk_start..in_blk_start + take]);
        dst_pos += take;
        cursor += take as u64;
    }
    Ok(dst_pos)
}

impl ByteSource for HttpRangeSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn read_at(&self, offset: u64, buf: &mut [u8], cancel: &CancelToken) -> Result<usize, IoError> {
        if cancel.is_cancelled() || self.inner.shutdown.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let total_len = self.inner.len();
        if buf.is_empty() || offset >= total_len {
            return Ok(0);
        }
        let avail = (total_len - offset).min(buf.len() as u64) as usize;
        let end = offset + avail as u64;

        // Fast path 1: completely inside pinned head window.
        if let Some(head) = self.inner.pinned_head_snapshot()
            && end <= head.len() as u64
        {
            let s = offset as usize;
            buf[..avail].copy_from_slice(&head[s..s + avail]);
            return Ok(avail);
        }

        let first_block = offset / RANGE_BLOCK_SIZE as u64;
        let last_block = (end - 1) / RANGE_BLOCK_SIZE as u64;
        let block_count = (last_block - first_block + 1) as usize;

        // Fast path 2: check pinned head, active pins, and shared LRU pool.
        let mut cached: Vec<Option<Arc<[u8]>>> = Vec::with_capacity(block_count);
        let mut missing = Vec::new();
        for blk in first_block..=last_block {
            if let Some(data) = self.inner.lookup_cached_block(blk) {
                cached.push(Some(data));
            } else {
                cached.push(None);
                missing.push(blk);
            }
        }

        if !missing.is_empty() {
            if !self.inner.network_allowed.load(Ordering::Acquire) {
                return Err(IoError::Offline);
            }
            // Never block a Tokio runtime worker thread.
            if tokio::runtime::Handle::try_current().is_ok() {
                return Err(IoError::InvalidInput(
                    "blocking HttpRangeSource::read_at called inside Tokio runtime".to_owned(),
                ));
            }

            let (linked_cancel, _cancel_guard) = link_cancel_token(&self.inner.shutdown, cancel);

            // Consumed-only sequential readahead: only extend past `last_block`
            // when sequential block progression is observed.
            let extra = lock_unpoisoned(&self.inner.readahead).extra_blocks(
                first_block,
                last_block,
                self.inner.meta.max_readahead_blocks,
            );
            if extra > 0 {
                let total_blocks = self.inner.total_blocks();
                let ra_end = last_block
                    .saturating_add(extra)
                    .min(total_blocks.saturating_sub(1));
                for blk in (last_block + 1)..=ra_end {
                    if self.inner.lookup_cached_block(blk).is_none() {
                        missing.push(blk);
                    }
                }
            }

            let fetched = self
                .inner
                .handle
                .block_on(
                    self.inner
                        .fetch_blocks_singleflight(&missing, 0, &linked_cancel),
                )?;
            for (i, slot) in cached.iter_mut().enumerate() {
                if slot.is_none() {
                    let blk = first_block + i as u64;
                    if let Some(data) = fetched.get(&blk) {
                        *slot = Some(Arc::clone(data));
                    } else if let Some(data) = self.inner.lookup_cached_block(blk) {
                        *slot = Some(data);
                    }
                }
            }
        } else {
            // Even on cache hit, advance or reset the sequential tracker so
            // readahead engages smoothly on sequential walks and resets on random jumps.
            let _ = lock_unpoisoned(&self.inner.readahead).extra_blocks(first_block, last_block, 0);
        }

        copy_blocks_into_buf(offset, avail, first_block, &cached, buf)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::NetConfig;
    use crate::range::header_cache::CogHeaderCacheError;
    use crate::test_support::{MockHttpServer, serve_byte_range};

    #[derive(Default)]
    struct CountingHeaderCache {
        entries: Mutex<HashMap<String, CogHeaderCacheEntry>>,
        gets: AtomicUsize,
        puts: AtomicUsize,
    }

    impl CountingHeaderCache {
        fn seed(&self, entry: CogHeaderCacheEntry) {
            lock_unpoisoned(&self.entries).insert(entry.canonical_url.clone(), entry);
        }

        fn gets(&self) -> usize {
            self.gets.load(Ordering::SeqCst)
        }

        fn puts(&self) -> usize {
            self.puts.load(Ordering::SeqCst)
        }
    }

    impl CogHeaderCache for CountingHeaderCache {
        fn get(
            &self,
            canonical_url: &str,
        ) -> Result<Option<CogHeaderCacheEntry>, CogHeaderCacheError> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            Ok(lock_unpoisoned(&self.entries).get(canonical_url).cloned())
        }

        fn put(
            &self,
            entry: &CogHeaderCacheEntry,
            cancel: &CancelToken,
        ) -> Result<(), CogHeaderCacheError> {
            if cancel.is_cancelled() {
                return Ok(());
            }
            self.puts.fetch_add(1, Ordering::SeqCst);
            lock_unpoisoned(&self.entries).insert(entry.canonical_url.clone(), entry.clone());
            Ok(())
        }

        fn invalidate(&self, canonical_url: &str) -> Result<(), CogHeaderCacheError> {
            lock_unpoisoned(&self.entries).remove(canonical_url);
            Ok(())
        }
    }

    #[test]
    fn readahead_tracker_ramps_sequentially_and_resets_on_random_cache_hits() {
        let mut tr = ReadaheadTracker::default();
        // Initial miss starts at 0.
        assert_eq!(tr.extra_blocks(10, 10, 4), 0);
        // Sequential misses ramp 1 -> 2 -> 4.
        assert_eq!(tr.extra_blocks(11, 11, 4), 1);
        assert_eq!(tr.extra_blocks(12, 12, 4), 2);
        // Intra-block repeat keeps streak alive.
        assert_eq!(tr.extra_blocks(12, 12, 0), 0);
        assert_eq!(tr.extra_blocks(13, 13, 4), 4);
        // Random jump on a cache hit (`max_ra == 0`) must reset streak.
        assert_eq!(tr.extra_blocks(50, 50, 0), 0);
        // Next sequential miss after the jump starts back at 1 (not 4).
        assert_eq!(tr.extra_blocks(51, 51, 4), 1);
    }

    #[test]
    fn cached_head_byte_source_serves_head_without_tokio_and_returns_offline_past_probe() {
        let total_len = 512 * 1024u64;
        let head: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let canonical = "https://sentinel-cogs.example/s2/B04.tif";
        let fp = fingerprint_remote_source(canonical, total_len, Some("\"etag-airgap\""), &head);
        let entry = CogHeaderCacheEntry {
            canonical_url: canonical.to_owned(),
            content_length: total_len,
            strong_etag: "\"etag-airgap\"".to_owned(),
            fingerprint_hex: fp.to_hex(),
            head_probe_bytes: head.clone(),
            fetched_at_unix_secs: 1_752_000_000,
        };

        let src = CachedHeadByteSource::from_cached_probe(canonical, entry.clone())
            .expect("cached head source");
        assert_eq!(src.len(), total_len);
        assert!(src.is_remote());
        assert_eq!(src.canonical_url(), canonical);
        assert_eq!(src.fingerprint(), fp);

        let cancel = CancelToken::new();
        let mut buf = vec![0u8; 4096];
        src.read_exact_at(1024, &mut buf, &cancel)
            .expect("head read");
        assert_eq!(buf, head[1024..5120]);

        // Any read crossing or past `head_probe_bytes.len()` returns `IoError::Offline`.
        let err = src
            .read_at(256 * 1024, &mut buf, &cancel)
            .expect_err("read past head must return Offline");
        assert!(matches!(err, IoError::Offline));
        let crossing = src
            .read_at(256 * 1024 - 16, &mut buf, &cancel)
            .expect_err("read straddling head end must return Offline");
        assert!(matches!(crossing, IoError::Offline));

        // Rejects empty probe / zero content length.
        let mut empty = entry;
        empty.head_probe_bytes.clear();
        assert!(matches!(
            CachedHeadByteSource::from_cached_probe(canonical, empty),
            Err(RangeOpenError::InvalidResponse(_))
        ));
    }

    #[test]
    fn allow_network_false_blocks_ifd_reads_past_cached_head_on_online_net_until_head_pin_released()
    {
        let payload: Arc<Vec<u8>> = Arc::new((0..(512 * 1024)).map(|i| (i % 239) as u8).collect());
        let http_hits = Arc::new(AtomicUsize::new(0));
        let payload_srv = Arc::clone(&payload);
        let hits_srv = Arc::clone(&http_hits);
        let server = MockHttpServer::start_sync(move |req, _stop| {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            Some(serve_byte_range(
                &payload_srv,
                req.header("range"),
                Some("\"metered-v1\""),
            ))
        });

        let url = server.url("/scene/B04.tif");
        let canonical = crate::url::sanitize_url_for_persistence(&url).expect("canonical");
        let head = payload[..256 * 1024].to_vec();
        let fp = fingerprint_remote_source(
            &canonical,
            payload.len() as u64,
            Some("\"metered-v1\""),
            &head,
        );
        let header_cache = Arc::new(CountingHeaderCache::default());
        header_cache.seed(CogHeaderCacheEntry {
            canonical_url: canonical,
            content_length: payload.len() as u64,
            strong_etag: "\"metered-v1\"".to_owned(),
            fingerprint_hex: fp.to_hex(),
            head_probe_bytes: head,
            fetched_at_unix_secs: 1_752_000_000,
        });

        // NetContext is ONLINE (simulating `Pause / Metered`), NOT offline!
        let net = Arc::new(NetContext::new(NetConfig::default()).expect("online net"));
        assert!(!net.is_offline());
        net.set_cog_header_cache(Some(Arc::clone(&header_cache) as Arc<dyn CogHeaderCache>));
        let cancel = CancelToken::new();

        let src = HttpRangeSource::open(
            Arc::clone(&net),
            &url,
            HttpRangeConfig {
                allow_network: false,
                max_readahead_blocks: 0,
                ..HttpRangeConfig::default()
            },
            &cancel,
        )
        .expect("cached probe open with allow_network=false");
        assert_eq!(http_hits.load(Ordering::SeqCst), 0);

        // Reads within the 256 KiB cached probe succeed with 0 HTTP.
        let mut head_buf = vec![0u8; 4096];
        src.read_exact_at(0, &mut head_buf, &cancel)
            .expect("head read succeeds");
        assert_eq!(head_buf, payload[..4096]);
        assert_eq!(http_hits.load(Ordering::SeqCst), 0);

        // Reading at offset >= 262_144 (256 KiB) during IFD parsing (before
        // `release_head_pin`) MUST return `IoError::Offline` with ZERO HTTP!
        let mut tail_buf = vec![0u8; 64];
        let err = src
            .read_at(262_144, &mut tail_buf, &cancel)
            .expect_err("read past 256 KiB probe must fail Offline while allow_network=false");
        assert!(
            matches!(err, IoError::Offline),
            "expected IoError::Offline, got {err:?}"
        );
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            0,
            "Pause / Metered IFD overflow must issue 0 HTTP requests"
        );
        assert_eq!(src.http_requests(), 0);

        // After `release_head_pin()` (open succeeded), explicit post-open reads
        // (Click-to-Inspect / Analytics / Export) are permitted on the online NetContext.
        src.release_head_pin();
        src.read_exact_at(262_144, &mut tail_buf, &cancel)
            .expect("post-open read succeeds after release_head_pin");
        assert_eq!(tail_buf, payload[262_144..262_144 + 64]);
        assert_eq!(http_hits.load(Ordering::SeqCst), 1);

        net.shutdown();
    }

    #[test]
    fn authenticated_presigned_and_userinfo_cogs_bypass_cog_header_cache_reads_and_writes() {
        let payload: Arc<Vec<u8>> = Arc::new(vec![0x5Au8; 32 * 1024]);
        let payload_srv = Arc::clone(&payload);
        let server = MockHttpServer::start_sync(move |req, _stop| {
            Some(serve_byte_range(
                &payload_srv,
                req.header("range"),
                Some("\"auth-v1\""),
            ))
        });

        let header_cache = Arc::new(CountingHeaderCache::default());
        let public_url = server.url("/private/asset.tif");
        let canonical = crate::url::sanitize_url_for_persistence(&public_url).expect("canonical");
        let fp = fingerprint_remote_source(
            &canonical,
            payload.len() as u64,
            Some("\"auth-v1\""),
            &payload,
        );
        // Pre-seed a valid entry under the same canonical URL so any erroneous
        // lookup would produce a cache hit AND increment `header_cache.gets()`.
        header_cache.seed(CogHeaderCacheEntry {
            canonical_url: canonical,
            content_length: payload.len() as u64,
            strong_etag: "\"auth-v1\"".to_owned(),
            fingerprint_hex: fp.to_hex(),
            head_probe_bytes: (*payload).clone(),
            fetched_at_unix_secs: 1_752_000_000,
        });

        let net = Arc::new(NetContext::new(NetConfig::default()).expect("net"));
        net.set_cog_header_cache(Some(Arc::clone(&header_cache) as Arc<dyn CogHeaderCache>));
        let cancel = CancelToken::new();

        // 1. Custom auth header -> 0 cache gets, 0 cache puts.
        let src_auth = HttpRangeSource::open(
            Arc::clone(&net),
            &public_url,
            HttpRangeConfig {
                extra_headers: vec![("Authorization".to_owned(), "Bearer secret".to_owned())],
                ..HttpRangeConfig::default()
            },
            &cancel,
        )
        .expect("open with custom auth header");
        assert_eq!(src_auth.http_requests(), 1);
        assert_eq!(header_cache.gets(), 0);
        assert_eq!(header_cache.puts(), 0);

        // 2. Presigned query param -> 0 cache gets, 0 cache puts.
        let presigned_url = format!("{public_url}?X-Amz-Signature=deadbeef");
        let src_presigned = HttpRangeSource::open(
            Arc::clone(&net),
            &presigned_url,
            HttpRangeConfig::default(),
            &cancel,
        )
        .expect("open presigned url");
        assert_eq!(src_presigned.http_requests(), 1);
        assert_eq!(header_cache.gets(), 0);
        assert_eq!(header_cache.puts(), 0);

        // 3. Inline URL userinfo -> 0 cache gets, 0 cache puts.
        let userinfo_url = format!("http://user:pass@{}/private/asset.tif", server.addr());
        let src_userinfo = HttpRangeSource::open(
            Arc::clone(&net),
            &userinfo_url,
            HttpRangeConfig::default(),
            &cancel,
        )
        .expect("open userinfo url");
        assert_eq!(src_userinfo.http_requests(), 1);
        assert_eq!(header_cache.gets(), 0);
        assert_eq!(header_cache.puts(), 0);

        // 4. Plain public unauthenticated URL DOES read from `CogHeaderCache` (0 HTTP).
        let src_public = HttpRangeSource::open(
            Arc::clone(&net),
            &public_url,
            HttpRangeConfig::default(),
            &cancel,
        )
        .expect("open public url hits cache");
        assert_eq!(src_public.http_requests(), 0);
        assert_eq!(header_cache.gets(), 1);

        net.shutdown();
    }
}
