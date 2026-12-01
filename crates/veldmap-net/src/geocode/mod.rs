//! Strictly opt-in, Enter-only online Nominatim (`format=jsonv2`) geocoder
//! with configurable base URL, explicit `User-Agent`, `1 req/s` minimum-interval
//! pacing layered alongside [`HostLimiters`], Offline Mode hard-blocking, and
//! persistent SQLite caching via [`CatalogCacheStore`] using namespaced
//! `"geocode:v1:<hash>"` keys (`<= 512 B`).

use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{ACCEPT, HeaderValue, USER_AGENT};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;
use veldmap_core::sync::CancelToken;

use crate::catalog::CatalogCacheStore;
use crate::context::{NetContext, NetworkGate, OnlineGateError};
use crate::http::{
    BodyReadError, HttpSendError, PermittedHttpRequest, default_user_agent, execute_permitted_http,
    read_body_capped,
};
use crate::limiter::HostLimiters;
use crate::redact::{redact_text, sanitize_url_for_display};
use crate::url::{extract_host, is_valid_http_endpoint, split_url_query_fragment};

/// Default Nominatim endpoint URL (configurable via [`GeocodeConfig::base_url`]).
pub const DEFAULT_NOMINATIM_BASE_URL: &str = "https://nominatim.openstreetmap.org";

/// Mandatory default minimum interval between outgoing online geocode HTTP
/// requests (`1 req/s`, respecting Nominatim usage policy).
pub const DEFAULT_GEOCODE_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Default persistent SQLite cache TTL for online geocode responses (`7 d`).
pub const DEFAULT_GEOCODE_CACHE_TTL_SECS: u64 = 7 * 24 * 3600;

/// Default maximum number of results requested from Nominatim.
pub const DEFAULT_GEOCODE_LIMIT: usize = 5;

/// Hard upper bound on Nominatim result limit per query.
pub const MAX_GEOCODE_LIMIT: usize = 10;

/// Cache key namespace prefix written into [`CatalogCacheStore`] (`catalog.sqlite3`).
pub const GEOCODE_CACHE_KEY_PREFIX: &str = "geocode:v1:";

/// Maximum UTF-8 query length accepted by [`GeocoderClient::search`].
const MAX_GEOCODE_QUERY_BYTES: usize = 256;

/// Hard response body size cap for Nominatim JSON responses (`1 MiB`).
const MAX_GEOCODE_RESPONSE_BYTES: usize = 1024 * 1024;

/// Default fallback cooldown when a geocoder returns `429`/`503` without `Retry-After`.
const GEOCODE_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(5);

const MIN_RESULT_RADIUS_DEG: f64 = 0.002;
const MAX_RESULT_RADIUS_DEG: f64 = 30.0;
const DEFAULT_RESULT_RADIUS_DEG: f64 = 0.05;

/// Configuration for the strictly opt-in Enter-only online Nominatim geocoder.
///
/// Custom `Debug` redacts any credentials or query parameters embedded in
/// `base_url`.
#[derive(Clone, PartialEq, Eq)]
pub struct GeocodeConfig {
    /// Disabled by default; online requests are rejected with
    /// [`GeocodeError::Disabled`] unless explicitly enabled by the user.
    pub enabled: bool,
    /// Base URL of a Nominatim-compatible `format=jsonv2` endpoint.
    pub base_url: String,
    /// Explicit HTTP `User-Agent` header (empty falls back to VeldMap's default
    /// compliant `User-Agent`).
    pub user_agent: String,
    /// Maximum result count per query (clamped to `1..=MAX_GEOCODE_LIMIT`).
    pub limit: usize,
    /// Minimum spacing between consecutive outgoing HTTP requests (`1 s` default).
    pub min_interval: Duration,
    /// Persistent [`CatalogCacheStore`] TTL in seconds (`7 d` default).
    pub cache_ttl_secs: u64,
}

impl fmt::Debug for GeocodeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeocodeConfig")
            .field("enabled", &self.enabled)
            .field("base_url", &sanitize_url_for_display(&self.base_url))
            .field("user_agent", &self.user_agent)
            .field("limit", &self.limit)
            .field("min_interval", &self.min_interval)
            .field("cache_ttl_secs", &self.cache_ttl_secs)
            .finish()
    }
}

impl Default for GeocodeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: DEFAULT_NOMINATIM_BASE_URL.to_owned(),
            user_agent: default_user_agent(),
            limit: DEFAULT_GEOCODE_LIMIT,
            min_interval: DEFAULT_GEOCODE_MIN_INTERVAL,
            cache_ttl_secs: DEFAULT_GEOCODE_CACHE_TTL_SECS,
        }
    }
}

/// Normalized geographic match parsed from a Nominatim `format=jsonv2` payload.
#[derive(Clone, Debug, PartialEq)]
pub struct GeocodeResult {
    pub display_name: String,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub radius_deg: f64,
    pub category: Option<String>,
    pub place_type: Option<String>,
    pub importance: Option<f64>,
}

/// Errors produced by [`GeocoderClient::search`].
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum GeocodeError {
    #[error("online geocoding is disabled (enable it in Settings -> STAC / Cloud)")]
    Disabled,
    #[error("online geocoding is blocked in Offline Mode")]
    Offline,
    #[error("online geocode search cancelled")]
    Cancelled,
    #[error("search query must not be empty")]
    EmptyQuery,
    #[error("invalid geocoder endpoint URL '{0}'")]
    InvalidEndpoint(String),
    #[error("invalid geocoder User-Agent header: {0}")]
    InvalidUserAgent(String),
    #[error("geocoder HTTP {status}: {detail}")]
    HttpStatus { status: u16, detail: String },
    #[error("geocoder network error: {0}")]
    Network(String),
    #[error("geocoder response exceeded size limit")]
    ResponseTooLarge,
    #[error("invalid geocoder JSON response: {0}")]
    InvalidJson(String),
}

impl From<OnlineGateError> for GeocodeError {
    fn from(err: OnlineGateError) -> Self {
        match err {
            OnlineGateError::Cancelled => Self::Cancelled,
            OnlineGateError::Offline => Self::Offline,
        }
    }
}

/// Proactive per-client minimum-interval pacer enforcing Nominatim's `1 req/s`
/// ceiling alongside [`HostLimiters`]'s concurrency & reactive `429`/`503`
/// cooldowns.
struct GeocodePacer {
    next_allowed: AsyncMutex<Option<Instant>>,
}

impl GeocodePacer {
    fn new() -> Self {
        Self {
            next_allowed: AsyncMutex::new(None),
        }
    }

    async fn wait_turn(
        &self,
        min_interval: Duration,
        cancel: &CancelToken,
    ) -> Result<(), GeocodeError> {
        let mut guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(GeocodeError::Cancelled),
            g = self.next_allowed.lock() => g,
        };
        if let Some(until) = *guard {
            let now = Instant::now();
            if until > now {
                let deadline = tokio::time::Instant::from_std(until);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(GeocodeError::Cancelled),
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            }
        }
        *guard = if min_interval.is_zero() {
            None
        } else {
            Some(Instant::now() + min_interval)
        };
        Ok(())
    }
}

/// Strictly opt-in, Enter-only Nominatim `format=jsonv2` geocoder sharing
/// [`NetContext`]'s HTTP client, `NetworkGate`, `HostLimiters`, and
/// received-bytes counter without retaining `Arc<NetContext>`.
#[derive(Clone)]
pub struct GeocoderClient {
    api_client: reqwest::Client,
    network_gate: Arc<NetworkGate>,
    host_limiters: Arc<HostLimiters>,
    received_bytes: Arc<AtomicU64>,
    cache_store: Option<Arc<dyn CatalogCacheStore>>,
    pacer: Arc<GeocodePacer>,
}

impl GeocoderClient {
    /// Construct a [`GeocoderClient`] sharing `net`'s HTTP transport and
    /// optional persistent [`CatalogCacheStore`] (`catalog.sqlite3`).
    pub fn new(net: &NetContext, cache_store: Option<Arc<dyn CatalogCacheStore>>) -> Self {
        Self {
            api_client: net.api_client().clone(),
            network_gate: net.network_gate(),
            host_limiters: net.host_limiters(),
            received_bytes: net.received_bytes_counter(),
            cache_store,
            pacer: Arc::new(GeocodePacer::new()),
        }
    }

    /// Execute a single Enter-only Nominatim `format=jsonv2` lookup for `query`.
    ///
    /// - Rejects immediately with [`GeocodeError::Disabled`] when
    ///   `!config.enabled`.
    /// - Hard-blocks immediately with [`GeocodeError::Offline`] when Offline
    ///   Mode is active.
    /// - Serves fresh hits from [`CatalogCacheStore`] (`"geocode:v1:<hash>"`)
    ///   with zero HTTP requests and zero pacer delay.
    /// - On cache miss, enforces `config.min_interval` (`1 req/s` default)
    ///   pacing plus `HostLimiters` permits/`429`/`503` backoff, validates
    ///   the response, and persists it into [`CatalogCacheStore`].
    pub async fn search(
        &self,
        config: &GeocodeConfig,
        query: &str,
        cancel: &CancelToken,
    ) -> Result<Vec<GeocodeResult>, GeocodeError> {
        if !config.enabled {
            return Err(GeocodeError::Disabled);
        }
        let trimmed_query = query.trim();
        if trimmed_query.is_empty() {
            return Err(GeocodeError::EmptyQuery);
        }
        let capped_query = truncate_utf8_prefix(trimmed_query, MAX_GEOCODE_QUERY_BYTES);

        let online_scope = self.network_gate.enter_online(cancel)?;
        let linked_cancel = online_scope.cancel_token();

        let base = config.base_url.trim();
        if !is_valid_http_endpoint(base) {
            return Err(GeocodeError::InvalidEndpoint(sanitize_url_for_display(
                base,
            )));
        }
        let ua_str = {
            let trimmed = config.user_agent.trim();
            if trimmed.is_empty() {
                default_user_agent()
            } else {
                trimmed.to_owned()
            }
        };
        let ua_header = validate_user_agent(&ua_str)?;

        let limit = config.limit.clamp(1, MAX_GEOCODE_LIMIT);
        let cache_key = geocode_cache_key(base, capped_query, limit);
        let now_unix_secs = current_unix_secs();

        if let Some(store) = &self.cache_store {
            let store_clone = Arc::clone(store);
            let key_clone = cache_key.clone();
            let get_res = tokio::select! {
                biased;
                _ = linked_cancel.cancelled() => {
                    return Err(if online_scope.is_offline_abort() {
                        GeocodeError::Offline
                    } else {
                        GeocodeError::Cancelled
                    });
                }
                res = tokio::task::spawn_blocking(move || store_clone.get(&key_clone, now_unix_secs)) => res,
            };
            match get_res {
                Ok(Ok(Some(entry))) => {
                    if let Ok(cached) = decode_cached_results(&entry.payload) {
                        return Ok(cached);
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        key = %cache_key,
                        error = %err,
                        "Geocode cache read failed; continuing with live Nominatim request"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        key = %cache_key,
                        error = %err,
                        "Geocode cache read task failed; continuing with live Nominatim request"
                    );
                }
            }
        }

        if let Err(err) = self
            .pacer
            .wait_turn(config.min_interval, linked_cancel)
            .await
        {
            return Err(if online_scope.is_offline_abort() {
                GeocodeError::Offline
            } else {
                err
            });
        }

        let request_url = build_nominatim_search_url(base, capped_query, limit);
        let host = extract_host(&request_url);
        let req = self
            .api_client
            .get(&request_url)
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, ua_header);

        let received = Arc::clone(&self.received_bytes);
        let http_out = execute_permitted_http(
            PermittedHttpRequest {
                host_limiters: &self.host_limiters,
                host: &host,
                request: req,
                extra_headers: &[],
                accept_identity: false,
                secrets: &[],
                rate_limit_default_backoff: GEOCODE_RATE_LIMIT_BACKOFF,
                #[cfg(any(test, feature = "test-support"))]
                request_counter: None,
            },
            linked_cancel,
            |mut resp| async move {
                let status = resp.status();
                let body = read_body_capped(
                    &mut resp,
                    MAX_GEOCODE_RESPONSE_BYTES,
                    8 * 1024,
                    linked_cancel,
                    Some(&received),
                )
                .await;
                (status, body)
            },
        )
        .await;

        let (status, body_res) = match http_out {
            Ok(pair) => pair,
            Err(HttpSendError::Cancelled) => {
                return Err(if online_scope.is_offline_abort() {
                    GeocodeError::Offline
                } else {
                    GeocodeError::Cancelled
                });
            }
            Err(HttpSendError::Network(msg)) => return Err(GeocodeError::Network(msg)),
        };

        let body = match body_res {
            Ok(bytes) => bytes,
            Err(BodyReadError::Cancelled) => {
                return Err(if online_scope.is_offline_abort() {
                    GeocodeError::Offline
                } else {
                    GeocodeError::Cancelled
                });
            }
            Err(BodyReadError::TooLarge) => return Err(GeocodeError::ResponseTooLarge),
            Err(BodyReadError::Network(err)) => {
                return Err(GeocodeError::Network(redact_text(&err.to_string(), None)));
            }
        };

        if !status.is_success() {
            let snippet = String::from_utf8_lossy(&body[..body.len().min(200)])
                .trim()
                .to_owned();
            let detail = if snippet.is_empty() {
                status
                    .canonical_reason()
                    .unwrap_or("request failed")
                    .to_owned()
            } else {
                snippet
            };
            return Err(GeocodeError::HttpStatus {
                status: status.as_u16(),
                detail,
            });
        }

        let results = parse_nominatim_jsonv2(&body)?;
        if let Some(store) = &self.cache_store
            && config.cache_ttl_secs > 0
            && !linked_cancel.is_cancelled()
            && let Ok(encoded) = encode_cached_results(&results)
        {
            let store_clone = Arc::clone(store);
            let key_clone = cache_key.clone();
            let cancel_clone = linked_cancel.clone();
            let ttl_secs = config.cache_ttl_secs;
            match tokio::task::spawn_blocking(move || {
                store_clone.put(&key_clone, &encoded, now_unix_secs, ttl_secs, &cancel_clone)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        key = %cache_key,
                        error = %err,
                        "Failed to persist online geocode result to catalog cache"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        key = %cache_key,
                        error = %err,
                        "Geocode catalog cache write task failed"
                    );
                }
            }
        }

        Ok(results)
    }
}

/// Derive a deterministic, bounded (`75 B <= 512 B`) ASCII cache key under
/// [`GEOCODE_CACHE_KEY_PREFIX`] for `(base_url, query, limit)`.
pub fn geocode_cache_key(base_url: &str, query: &str, limit: usize) -> String {
    let norm_base = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
    let norm_query = normalize_query_for_cache(query);
    let mut hasher = blake3::Hasher::new();
    hasher.update(norm_base.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(norm_query.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(&(limit as u64).to_le_bytes());
    let hex = hasher.finalize().to_hex();
    format!("{GEOCODE_CACHE_KEY_PREFIX}{hex}")
}

/// Validate a user-configured HTTP `User-Agent` header value (rejecting empty
/// or control-character strings).
pub fn is_valid_user_agent(ua: &str) -> bool {
    validate_user_agent(ua).is_ok()
}

fn validate_user_agent(ua: &str) -> Result<HeaderValue, GeocodeError> {
    let trimmed = ua.trim();
    if trimmed.is_empty() {
        return Err(GeocodeError::InvalidUserAgent(
            "User-Agent must not be empty".to_owned(),
        ));
    }
    if trimmed.len() > 256 {
        return Err(GeocodeError::InvalidUserAgent(
            "User-Agent exceeds 256 bytes".to_owned(),
        ));
    }
    HeaderValue::from_str(trimmed).map_err(|_| {
        GeocodeError::InvalidUserAgent("contains invalid header characters".to_owned())
    })
}

fn normalize_query_for_cache(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    let mut prev_space = true;
    for ch in query.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            prev_space = false;
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn build_nominatim_search_url(base_url: &str, query: &str, limit: usize) -> String {
    let (base, existing_query, _frag) = split_url_query_fragment(base_url.trim());
    let trimmed = base.trim_end_matches('/');
    let endpoint = if trimmed.ends_with("/search") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/search")
    };
    let encoded_q = percent_encode_query(query);
    match existing_query.map(|q| q.trim_end_matches('&')) {
        Some(existing) if !existing.is_empty() => {
            format!(
                "{endpoint}?{existing}&q={encoded_q}&format=jsonv2&limit={limit}&addressdetails=0"
            )
        }
        _ => format!("{endpoint}?q={encoded_q}&format=jsonv2&limit={limit}&addressdetails=0"),
    }
}

fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Parse a Nominatim `format=jsonv2` JSON response array into validated
/// [`GeocodeResult`] entries.
pub fn parse_nominatim_jsonv2(bytes: &[u8]) -> Result<Vec<GeocodeResult>, GeocodeError> {
    let root: Value =
        serde_json::from_slice(bytes).map_err(|e| GeocodeError::InvalidJson(e.to_string()))?;
    let Some(items) = root.as_array() else {
        return Err(GeocodeError::InvalidJson(
            "expected top-level JSON array from Nominatim jsonv2".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(items.len().min(MAX_GEOCODE_LIMIT));
    for item in items.iter().take(MAX_GEOCODE_LIMIT) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(lat_deg) = obj.get("lat").and_then(parse_json_f64) else {
            continue;
        };
        let Some(lon_deg) = obj.get("lon").and_then(parse_json_f64) else {
            continue;
        };
        if !lat_deg.is_finite()
            || !lon_deg.is_finite()
            || !(-90.0..=90.0).contains(&lat_deg)
            || !(-180.0..=180.0).contains(&lon_deg)
        {
            continue;
        }
        let Some(display_name) = obj
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };

        let radius_deg = obj
            .get("boundingbox")
            .and_then(parse_nominatim_bbox_radius_deg)
            .unwrap_or(DEFAULT_RESULT_RADIUS_DEG);
        let category = obj
            .get("category")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let place_type = obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let importance = obj
            .get("importance")
            .and_then(parse_json_f64)
            .filter(|v| v.is_finite());

        out.push(GeocodeResult {
            display_name,
            lat_deg,
            lon_deg,
            radius_deg,
            category,
            place_type,
            importance,
        });
    }
    Ok(out)
}

fn parse_json_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn parse_nominatim_bbox_radius_deg(value: &Value) -> Option<f64> {
    let arr = value.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    let south = parse_json_f64(&arr[0])?;
    let north = parse_json_f64(&arr[1])?;
    let west = parse_json_f64(&arr[2])?;
    let east = parse_json_f64(&arr[3])?;
    if !(south.is_finite() && north.is_finite() && west.is_finite() && east.is_finite()) {
        return None;
    }
    let dlat = (north - south).abs();
    let dlon = (east - west).abs();
    let dlon = if dlon > 180.0 { 360.0 - dlon } else { dlon };
    let half_span = 0.5 * dlat.max(dlon);
    if !half_span.is_finite() || half_span <= 0.0 {
        return None;
    }
    Some(half_span.clamp(MIN_RESULT_RADIUS_DEG, MAX_RESULT_RADIUS_DEG))
}

fn encode_cached_results(results: &[GeocodeResult]) -> Result<Vec<u8>, GeocodeError> {
    let items: Vec<Value> = results
        .iter()
        .map(|r| {
            json!({
                "display_name": r.display_name,
                "lat": r.lat_deg,
                "lon": r.lon_deg,
                "radius_deg": r.radius_deg,
                "category": r.category,
                "type": r.place_type,
                "importance": r.importance,
            })
        })
        .collect();
    serde_json::to_vec(&Value::Array(items)).map_err(|e| GeocodeError::InvalidJson(e.to_string()))
}

fn decode_cached_results(bytes: &[u8]) -> Result<Vec<GeocodeResult>, GeocodeError> {
    let root: Value =
        serde_json::from_slice(bytes).map_err(|e| GeocodeError::InvalidJson(e.to_string()))?;
    let Some(items) = root.as_array() else {
        return Err(GeocodeError::InvalidJson(
            "expected cached geocode array".to_owned(),
        ));
    };
    let mut out = Vec::with_capacity(items.len().min(MAX_GEOCODE_LIMIT));
    for item in items.iter().take(MAX_GEOCODE_LIMIT) {
        let Some(obj) = item.as_object() else {
            return Err(GeocodeError::InvalidJson(
                "invalid cached geocode entry".to_owned(),
            ));
        };
        let display_name = obj
            .get("display_name")
            .and_then(Value::as_str)
            .ok_or_else(|| GeocodeError::InvalidJson("missing display_name".to_owned()))?
            .to_owned();
        let lat_deg = obj
            .get("lat")
            .and_then(parse_json_f64)
            .filter(|v| v.is_finite() && (-90.0..=90.0).contains(v))
            .ok_or_else(|| GeocodeError::InvalidJson("invalid cached lat".to_owned()))?;
        let lon_deg = obj
            .get("lon")
            .and_then(parse_json_f64)
            .filter(|v| v.is_finite() && (-180.0..=180.0).contains(v))
            .ok_or_else(|| GeocodeError::InvalidJson("invalid cached lon".to_owned()))?;
        let radius_deg = obj
            .get("radius_deg")
            .and_then(parse_json_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(DEFAULT_RESULT_RADIUS_DEG)
            .clamp(MIN_RESULT_RADIUS_DEG, MAX_RESULT_RADIUS_DEG);
        let category = obj
            .get("category")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let place_type = obj.get("type").and_then(Value::as_str).map(str::to_owned);
        let importance = obj
            .get("importance")
            .and_then(parse_json_f64)
            .filter(|v| v.is_finite());
        out.push(GeocodeResult {
            display_name,
            lat_deg,
            lon_deg,
            radius_deg,
            category,
            place_type,
            importance,
        });
    }
    Ok(out)
}

fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_disabled_and_uses_one_req_per_sec() {
        let cfg = GeocodeConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.base_url, DEFAULT_NOMINATIM_BASE_URL);
        assert_eq!(cfg.min_interval, Duration::from_secs(1));
        assert!(!cfg.user_agent.trim().is_empty());
    }

    #[test]
    fn cache_key_is_namespaced_normalized_and_bounded() {
        let k1 = geocode_cache_key("https://nominatim.openstreetmap.org/", "  Rostov  Don ", 5);
        let k2 = geocode_cache_key("https://NOMINATIM.openstreetmap.org", "rostov don", 5);
        let k3 = geocode_cache_key("https://nominatim.openstreetmap.org", "rostov don", 3);
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert!(k1.starts_with(GEOCODE_CACHE_KEY_PREFIX));
        assert!(k1.len() <= 512);
        assert!(k1.is_ascii());
    }

    #[test]
    fn parses_nominatim_jsonv2_payload_and_boundingbox() {
        let body = br#"[
            {
                "place_id": 101,
                "lat": "64.1466",
                "lon": "-21.9426",
                "display_name": "Reykjavik, Capital Region, Iceland",
                "category": "boundary",
                "type": "administrative",
                "importance": 0.78,
                "boundingbox": ["64.05", "64.25", "-22.10", "-21.75"]
            },
            {
                "lat": "999.0",
                "lon": "0.0",
                "display_name": "Invalid"
            }
        ]"#;
        let parsed = parse_nominatim_jsonv2(body).expect("parse jsonv2");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].display_name, "Reykjavik, Capital Region, Iceland");
        assert!((parsed[0].lat_deg - 64.1466).abs() < 1e-6);
        assert!((parsed[0].lon_deg - (-21.9426)).abs() < 1e-6);
        assert!((parsed[0].radius_deg - 0.175).abs() < 1e-6);
        assert_eq!(parsed[0].category.as_deref(), Some("boundary"));
        assert_eq!(parsed[0].place_type.as_deref(), Some("administrative"));
    }

    #[test]
    fn builds_encoded_nominatim_search_url() {
        let url =
            build_nominatim_search_url("https://nominatim.example.org/", "S\u{00e3}o Paulo, BR", 5);
        assert!(url.starts_with("https://nominatim.example.org/search?q="));
        assert!(url.contains("%C3%A3"));
        assert!(url.ends_with("&format=jsonv2&limit=5&addressdetails=0"));

        // Existing query params are preserved before `&q=...` and `#fragment` is stripped.
        let with_query = build_nominatim_search_url(
            "https://nominatim.example.org/search?countrycodes=de#top",
            "Berlin",
            3,
        );
        assert_eq!(
            with_query,
            "https://nominatim.example.org/search?countrycodes=de&q=Berlin&format=jsonv2&limit=3&addressdetails=0"
        );

        let root_with_query =
            build_nominatim_search_url("https://nominatim.example.org/?key=tok#frag", "Oslo", 2);
        assert_eq!(
            root_with_query,
            "https://nominatim.example.org/search?key=tok&q=Oslo&format=jsonv2&limit=2&addressdetails=0"
        );
    }

    #[test]
    fn geocode_config_debug_redacts_url_credentials_and_query() {
        let cfg = GeocodeConfig {
            base_url: "https://user:topsecret@nominatim.example.org/search?api_key=xyz".to_owned(),
            ..GeocodeConfig::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("topsecret"));
        assert!(!dbg.contains("api_key=xyz"));
        assert!(dbg.contains("nominatim.example.org"));
    }
}
