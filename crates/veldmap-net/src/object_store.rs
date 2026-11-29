//! HTTP(S) [`ObjectStore`] implementation ([`HttpObjectStore`]) sharing
//! [`NetContext`]'s Tokio runtime, per-host limiters, offline [`NetworkGate`],
//! header redaction, and refcounted RAM prefetch pins ([`ObjectPrefetchPin`]).

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{ACCEPT_ENCODING, HeaderName, HeaderValue, RANGE};
use veldmap_core::io::{
    ByteSource, IoError, ObjectStore, validate_object_key, validate_object_prefix,
};
use veldmap_core::sync::{CancelGuard, CancelToken, lock_unpoisoned};

use crate::context::{NetContext, NetworkGate};
use crate::http::{BodyReadError, link_cancel_token, parse_custom_headers, read_body_capped};
use crate::limiter::{HostLimiters, record_rate_limit_cooldown};
use crate::range::{
    HttpRangeConfig, HttpRangeSource, PrefetchBudget, PrefetchBudgetLease, RangeOpenError,
};
use crate::redact::{EncodedSecret, redact_text_many, sanitize_url_for_display};
use crate::url::{extract_host, is_valid_http_endpoint, split_url_query_fragment};

/// Default per-object response cap for async key prefetch (`16 MiB`).
const DEFAULT_MAX_PREFETCH_OBJECT_BYTES: usize = 16 * 1024 * 1024;

struct PinnedObjectEntry {
    rc: usize,
    data: Arc<[u8]>,
    #[expect(
        dead_code,
        reason = "RAII PrefetchBudget lease held while object stays pinned"
    )]
    lease: PrefetchBudgetLease,
}

type PinnedObjectMap = HashMap<String, PinnedObjectEntry>;

fn append_percent_encoded_segment(out: &mut String, segment: &str) {
    for &b in segment.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
}

struct ObjectStoreInner {
    net_handle: tokio::runtime::Handle,
    shutdown: CancelToken,
    network_gate: Arc<NetworkGate>,
    client: reqwest::Client,
    host_limiters: Arc<HostLimiters>,
    prefetch_budget: Arc<PrefetchBudget>,
    base_url: String,
    base_query: Option<String>,
    host: String,
    extra_headers: Vec<(HeaderName, HeaderValue)>,
    raw_extra_headers: Vec<(String, String)>,
    secrets: Vec<EncodedSecret>,
    pinned_objects: Mutex<PinnedObjectMap>,
}

impl ObjectStoreInner {
    fn resolve_key_url(&self, key: &str) -> Result<String, IoError> {
        let valid = validate_object_key(key)?;
        let mut url = String::with_capacity(self.base_url.len() + valid.len() + 16);
        url.push_str(&self.base_url);
        for segment in valid.split('/') {
            url.push('/');
            append_percent_encoded_segment(&mut url, segment);
        }
        if let Some(q) = &self.base_query {
            url.push('?');
            url.push_str(q);
        }
        Ok(url)
    }

    fn lookup_pinned(&self, key: &str) -> Option<Arc<[u8]>> {
        lock_unpoisoned(&self.pinned_objects)
            .get(key)
            .map(|entry| Arc::clone(&entry.data))
    }

    fn pin_new_objects(
        &self,
        newly_fetched: Vec<(String, Arc<[u8]>)>,
        mut batch_lease: PrefetchBudgetLease,
    ) -> Vec<String> {
        let mut pinned = lock_unpoisoned(&self.pinned_objects);
        let mut keys = Vec::with_capacity(newly_fetched.len());
        for (key, data) in newly_fetched {
            let len = data.len();
            match pinned.entry(key.clone()) {
                std::collections::hash_map::Entry::Occupied(mut occ) => {
                    occ.get_mut().rc = occ.get().rc.saturating_add(1);
                }
                std::collections::hash_map::Entry::Vacant(vac) => {
                    let lease = batch_lease.split(len);
                    vac.insert(PinnedObjectEntry { rc: 1, data, lease });
                }
            }
            keys.push(key);
        }
        keys
    }

    fn unpin_objects(&self, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let mut pinned = lock_unpoisoned(&self.pinned_objects);
        for key in keys {
            if let Some(entry) = pinned.get_mut(key) {
                entry.rc = entry.rc.saturating_sub(1);
                if entry.rc == 0 {
                    pinned.remove(key);
                }
            }
        }
    }

    fn check_online_or_cancel(
        &self,
        cancel: &CancelToken,
    ) -> Result<(CancelToken, CancelToken, CancelGuard), IoError> {
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let Some(online_token) = self.network_gate.snapshot_online_token() else {
            return Err(IoError::Offline);
        };
        let (linked, guard) = link_cancel_token(&online_token, cancel);
        if linked.is_cancelled() {
            return Err(self.map_cancel_or_offline(&online_token, cancel));
        }
        Ok((online_token, linked, guard))
    }

    fn map_cancel_or_offline(
        &self,
        online_token: &CancelToken,
        caller_cancel: &CancelToken,
    ) -> IoError {
        if (online_token.is_cancelled() || self.network_gate.is_offline())
            && !caller_cancel.is_cancelled()
            && !self.shutdown.is_cancelled()
        {
            IoError::Offline
        } else {
            IoError::Cancelled
        }
    }

    async fn fetch_object_http(
        &self,
        url: &str,
        range_header: Option<String>,
        max_bytes: usize,
        caller_cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>, IoError> {
        let (online_token, linked_cancel, _guard) = self.check_online_or_cancel(caller_cancel)?;

        let _permit = self
            .host_limiters
            .acquire_permit(&self.host, &linked_cancel)
            .await
            .map_err(|_| self.map_cancel_or_offline(&online_token, caller_cancel))?;

        let mut req = self.client.get(url).header(ACCEPT_ENCODING, "identity");
        if let Some(range) = range_header.as_deref() {
            req = req.header(RANGE, range);
        }
        for (name, val) in &self.extra_headers {
            req = req.header(name, val);
        }

        let resp_res = tokio::select! {
            biased;
            _ = linked_cancel.cancelled() => {
                return Err(self.map_cancel_or_offline(&online_token, caller_cancel));
            }
            res = req.send() => res,
        };
        let mut resp = resp_res.map_err(|err| {
            IoError::Io(io::Error::other(redact_text_many(
                &err.to_string(),
                &self.secrets,
            )))
        })?;

        let status = resp.status();
        let code = status.as_u16();
        if code == 404 {
            return Ok(None);
        }
        if code == 416 && range_header.is_some() {
            return Ok(Some(Vec::new()));
        }
        if matches!(code, 429 | 503) {
            record_rate_limit_cooldown(
                &self.host_limiters,
                &self.host,
                resp.headers(),
                Duration::from_secs(2),
            );
        }
        if !status.is_success() {
            return Err(IoError::HttpStatus {
                code,
                message: status
                    .canonical_reason()
                    .unwrap_or("request failed")
                    .to_owned(),
            });
        }
        if range_header.is_some() && code != 206 {
            return Err(IoError::InvalidInput(format!(
                "remote server ignored HTTP Range request (returned HTTP {code} instead of 206)"
            )));
        }
        if let Some(len) = resp.content_length()
            && len > max_bytes as u64
        {
            return Err(IoError::InvalidInput(format!(
                "remote object ({len} B) exceeds limit {max_bytes} B"
            )));
        }

        let initial_cap = resp
            .content_length()
            .map_or(16 * 1024, |n| (n as usize).min(max_bytes).min(256 * 1024));
        let body = match read_body_capped(&mut resp, max_bytes, initial_cap, &linked_cancel).await {
            Ok(bytes) => bytes,
            Err(BodyReadError::Cancelled) => {
                return Err(self.map_cancel_or_offline(&online_token, caller_cancel));
            }
            Err(BodyReadError::TooLarge) => {
                return Err(IoError::InvalidInput(format!(
                    "remote object exceeded limit {max_bytes} B"
                )));
            }
            Err(BodyReadError::Network(err)) => {
                return Err(IoError::Io(io::Error::other(redact_text_many(
                    &err.to_string(),
                    &self.secrets,
                ))));
            }
        };
        Ok(Some(body))
    }
}

/// RAII guard pinning prefetched remote object payloads in RAM for an
/// [`HttpObjectStore`] so subsequent synchronous [`ObjectStore::get`] /
/// [`ObjectStore::get_range`] calls hit RAM with zero HTTP requests.
pub struct ObjectPrefetchPin {
    inner: Arc<ObjectStoreInner>,
    keys: Vec<String>,
}

impl ObjectPrefetchPin {
    /// Number of object keys pinned by this guard.
    pub fn key_count(&self) -> usize {
        self.keys.len()
    }
}

impl Drop for ObjectPrefetchPin {
    fn drop(&mut self) {
        self.inner.unpin_objects(&self.keys);
    }
}

/// Thread-safe HTTP(S) [`ObjectStore`] rooted at a validated base URL and
/// sharing [`NetContext`].
///
/// Intentionally holds cloned inner `Arc`s / handles rather than
/// `Arc<NetContext>` (except for on-demand `open_byte_source`, which uses a
/// weak reference) so spawned Tokio tasks can never drop `NetContext` on a
/// Tokio worker thread.
#[derive(Clone)]
pub struct HttpObjectStore {
    inner: Arc<ObjectStoreInner>,
    net_weak: std::sync::Weak<NetContext>,
}

impl fmt::Debug for HttpObjectStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpObjectStore")
            .field("base_url", &sanitize_url_for_display(&self.inner.base_url))
            .finish()
    }
}

impl HttpObjectStore {
    /// Create a new [`HttpObjectStore`] rooted at HTTP(S) `base_url` with
    /// optional validated custom headers (redacted from `Debug` and errors).
    pub fn new(
        net: &Arc<NetContext>,
        base_url: &str,
        extra_headers: Vec<(String, String)>,
    ) -> Result<Self, RangeOpenError> {
        let trimmed = base_url.trim();
        if !is_valid_http_endpoint(trimmed) {
            return Err(RangeOpenError::InvalidUrl(sanitize_url_for_display(
                trimmed,
            )));
        }
        let (base_no_query, query, _frag) = split_url_query_fragment(trimmed);
        let base_clean = base_no_query.trim_end_matches('/').to_owned();
        let host = extract_host(trimmed);
        let parsed = parse_custom_headers(&extra_headers)
            .map_err(|(name, reason)| RangeOpenError::InvalidHeader { name, reason })?;
        let client = net.range_client_for(!parsed.headers.is_empty()).clone();
        let mut secrets = parsed.secrets;
        if let Some(q) = query
            && !q.is_empty()
        {
            secrets.push(EncodedSecret::new(q.to_owned()));
        }

        Ok(Self {
            inner: Arc::new(ObjectStoreInner {
                net_handle: net.handle().clone(),
                shutdown: net.shutdown_token().clone(),
                network_gate: net.network_gate(),
                client,
                host_limiters: net.host_limiters(),
                prefetch_budget: net.prefetch_budget(),
                base_url: base_clean,
                base_query: query.map(str::to_owned),
                host,
                extra_headers: parsed.headers,
                raw_extra_headers: extra_headers,
                secrets,
                pinned_objects: Mutex::new(HashMap::new()),
            }),
            net_weak: Arc::downgrade(net),
        })
    }

    /// Maximum cumulative byte budget for pinned prefetches on the backing
    /// [`NetContext`].
    pub fn prefetch_budget_cap_bytes(&self) -> usize {
        self.inner.prefetch_budget.cap_bytes()
    }

    /// Asynchronously fetch `key` up to `max_bytes` (hitting RAM pins first).
    pub async fn get_async(
        &self,
        key: &str,
        max_bytes: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>, IoError> {
        if cancel.is_cancelled() || self.inner.shutdown.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let valid = validate_object_key(key)?;
        if let Some(pinned) = self.inner.lookup_pinned(valid) {
            if pinned.len() > max_bytes {
                return Err(IoError::InvalidInput(format!(
                    "pinned object '{valid}' ({} B) exceeds limit {max_bytes} B",
                    pinned.len()
                )));
            }
            return Ok(Some(pinned.to_vec()));
        }
        let url = self.inner.resolve_key_url(valid)?;
        self.inner
            .fetch_object_http(&url, None, max_bytes, cancel)
            .await
    }

    /// Asynchronously fetch byte range `[offset, offset + len)` of `key`
    /// (hitting RAM pins first).
    pub async fn get_range_async(
        &self,
        key: &str,
        offset: u64,
        len: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>, IoError> {
        if cancel.is_cancelled() || self.inner.shutdown.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let valid = validate_object_key(key)?;
        if let Some(pinned) = self.inner.lookup_pinned(valid) {
            if len == 0 || offset >= pinned.len() as u64 {
                return Ok(Some(Vec::new()));
            }
            let start = offset as usize;
            let end = start.saturating_add(len).min(pinned.len());
            return Ok(Some(pinned[start..end].to_vec()));
        }
        if self.inner.network_gate.is_offline() {
            return Err(IoError::Offline);
        }
        if len == 0 {
            return Ok(Some(Vec::new()));
        }
        let url = self.inner.resolve_key_url(valid)?;
        let end_incl = offset
            .checked_add((len as u64).saturating_sub(1))
            .ok_or_else(|| IoError::InvalidInput("byte range overflow".to_owned()))?;
        let range_hdr = format!("bytes={offset}-{end_incl}");
        self.inner
            .fetch_object_http(&url, Some(range_hdr), len, cancel)
            .await
    }

    /// Asynchronously fetch and pin `keys` in RAM so subsequent synchronous
    /// [`ObjectStore::get`] / [`ObjectStore::get_range`] calls avoid HTTP I/O
    /// while the returned [`ObjectPrefetchPin`] is alive.
    ///
    /// Deduplicates duplicate keys in `keys` and accounts newly pinned bytes
    /// against [`NetContext`]'s shared `PrefetchBudget` via a single atomic
    /// reservation (preventing AB-BA deadlocks and unbounded RAM growth).
    pub async fn prefetch_keys_async(
        &self,
        keys: &[String],
        cancel: &CancelToken,
    ) -> Result<ObjectPrefetchPin, IoError> {
        // Hold already-pinned refcounts directly inside the returned pin guard
        // so early errors/cancellation automatically roll back refcounts.
        let mut pin = ObjectPrefetchPin {
            inner: Arc::clone(&self.inner),
            keys: Vec::with_capacity(keys.len()),
        };
        let mut seen: HashSet<&str> = HashSet::with_capacity(keys.len());
        let mut newly_fetched: Vec<(String, Arc<[u8]>)> = Vec::new();
        let cap_bytes = self.inner.prefetch_budget.cap_bytes();
        let mut accumulated_new_bytes = 0usize;

        for key in keys {
            let valid = validate_object_key(key)?;
            if !seen.insert(valid) {
                continue;
            }
            // Fast path: bump refcount atomically if already pinned in RAM.
            let already_pinned = {
                let mut map = lock_unpoisoned(&self.inner.pinned_objects);
                if let Some(entry) = map.get_mut(valid) {
                    entry.rc = entry.rc.saturating_add(1);
                    true
                } else {
                    false
                }
            };
            if already_pinned {
                pin.keys.push(valid.to_owned());
                continue;
            }
            let remaining = cap_bytes.saturating_sub(accumulated_new_bytes);
            if remaining == 0 {
                return Err(IoError::InvalidInput(format!(
                    "object prefetch batch exceeds PrefetchBudget cap ({cap_bytes} B)"
                )));
            }
            let max_bytes = DEFAULT_MAX_PREFETCH_OBJECT_BYTES.min(remaining);
            let url = self.inner.resolve_key_url(valid)?;
            if let Some(bytes) = self
                .inner
                .fetch_object_http(&url, None, max_bytes, cancel)
                .await?
            {
                accumulated_new_bytes = accumulated_new_bytes.saturating_add(bytes.len());
                newly_fetched.push((valid.to_owned(), Arc::from(bytes)));
            }
        }

        if !newly_fetched.is_empty() {
            let (online_token, linked_cancel, _guard) =
                self.inner.check_online_or_cancel(cancel)?;
            let batch_lease = self
                .inner
                .prefetch_budget
                .reserve(accumulated_new_bytes, &linked_cancel)
                .await
                .map_err(|err| {
                    if err.is_cancelled() {
                        self.inner.map_cancel_or_offline(&online_token, cancel)
                    } else {
                        err
                    }
                })?;
            let added = self.inner.pin_new_objects(newly_fetched, batch_lease);
            pin.keys.extend(added);
        }

        Ok(pin)
    }
}

impl ObjectStore for HttpObjectStore {
    fn is_remote(&self) -> bool {
        true
    }

    fn get(
        &self,
        key: &str,
        max_bytes: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>, IoError> {
        if cancel.is_cancelled() || self.inner.shutdown.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let valid = validate_object_key(key)?;
        if let Some(pinned) = self.inner.lookup_pinned(valid) {
            if pinned.len() > max_bytes {
                return Err(IoError::InvalidInput(format!(
                    "pinned object '{valid}' ({} B) exceeds limit {max_bytes} B",
                    pinned.len()
                )));
            }
            return Ok(Some(pinned.to_vec()));
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(IoError::InvalidInput(
                "blocking HttpObjectStore::get called inside Tokio runtime".to_owned(),
            ));
        }
        self.inner
            .net_handle
            .block_on(self.get_async(valid, max_bytes, cancel))
    }

    fn get_range(
        &self,
        key: &str,
        offset: u64,
        len: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<u8>>, IoError> {
        if cancel.is_cancelled() || self.inner.shutdown.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let valid = validate_object_key(key)?;
        if let Some(pinned) = self.inner.lookup_pinned(valid) {
            if len == 0 || offset >= pinned.len() as u64 {
                return Ok(Some(Vec::new()));
            }
            let start = offset as usize;
            let end = start.saturating_add(len).min(pinned.len());
            return Ok(Some(pinned[start..end].to_vec()));
        }
        if self.inner.network_gate.is_offline() {
            return Err(IoError::Offline);
        }
        if len == 0 {
            return Ok(Some(Vec::new()));
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(IoError::InvalidInput(
                "blocking HttpObjectStore::get_range called inside Tokio runtime".to_owned(),
            ));
        }
        self.inner
            .net_handle
            .block_on(self.get_range_async(valid, offset, len, cancel))
    }

    fn list_prefix(&self, prefix: &str, cancel: &CancelToken) -> Result<Vec<String>, IoError> {
        if cancel.is_cancelled() || self.inner.shutdown.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let _ = validate_object_prefix(prefix)?;
        Err(IoError::InvalidInput(
            "HTTP object store does not support prefix listing".to_owned(),
        ))
    }

    fn open_byte_source(
        &self,
        key: &str,
        cancel: &CancelToken,
    ) -> Result<Option<Arc<dyn ByteSource>>, IoError> {
        if cancel.is_cancelled() || self.inner.shutdown.is_cancelled() {
            return Err(IoError::Cancelled);
        }
        let url = self.inner.resolve_key_url(key)?;
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(IoError::InvalidInput(
                "blocking HttpObjectStore::open_byte_source called inside Tokio runtime".to_owned(),
            ));
        }
        let Some(net) = self.net_weak.upgrade() else {
            return Err(IoError::Cancelled);
        };
        let cfg = HttpRangeConfig {
            extra_headers: self.inner.raw_extra_headers.clone(),
            ..HttpRangeConfig::default()
        };
        match self
            .inner
            .net_handle
            .block_on(HttpRangeSource::open_async(net, &url, cfg, cancel))
        {
            Ok(src) => Ok(Some(Arc::new(src))),
            Err(RangeOpenError::HttpStatus { code: 404, .. }) => Ok(None),
            Err(RangeOpenError::Cancelled) => Err(IoError::Cancelled),
            Err(RangeOpenError::Offline) => Err(IoError::Offline),
            Err(RangeOpenError::HttpStatus { code, detail }) => Err(IoError::HttpStatus {
                code,
                message: detail,
            }),
            Err(err) => Err(IoError::Io(io::Error::other(err.to_string()))),
        }
    }
}
