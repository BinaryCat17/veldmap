//! Asynchronous STAC `/search` HTTP client sharing [`NetContext`].

use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue};
use serde_json::Value;
use veldmap_core::sync::CancelToken;

use crate::context::{NetContext, NetworkGate};
use crate::http::{BodyReadError, link_cancel_token, parse_custom_headers, read_body_capped};
use crate::limiter::{HostLimiters, record_rate_limit_cooldown};
use crate::redact::{EncodedSecret, redact_text_many, sanitize_url_for_display};
use crate::url::{
    extract_host, is_https_downgrade, is_valid_http_endpoint, same_http_origin,
    split_url_query_fragment,
};

use super::parse::{build_search_payload, parse_search_response, parse_single_item_response};
use super::types::{
    StacAuth, StacCatalogConfig, StacError, StacItem, StacNextLink, StacNextMethod,
    StacSearchQuery, StacSearchResult,
};

/// Hard response body size cap for STAC JSON search responses (`16 MiB`).
const MAX_STAC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum error body snippet bytes read on non-2xx STAC responses.
const MAX_STAC_ERROR_SNIPPET_BYTES: usize = 512;

struct PreparedStacRequest {
    url: String,
    host: String,
    uses_auth: bool,
    custom_headers: Vec<(HeaderName, HeaderValue)>,
    secrets: Vec<EncodedSecret>,
}

impl PreparedStacRequest {
    fn redact(&self, msg: &str) -> String {
        redact_text_many(msg, &self.secrets)
    }
}

/// Apply an RFC 7396 JSON Merge Patch (`patch` into `target`), removing keys
/// whose patch value is `Value::Null`.
fn apply_json_merge_patch(target: &mut Value, patch: Value) {
    if let Value::Object(patch_map) = patch {
        if !target.is_object() {
            *target = Value::Object(serde_json::Map::new());
        }
        if let Some(target_map) = target.as_object_mut() {
            for (k, v) in patch_map {
                if v.is_null() {
                    target_map.remove(&k);
                } else if let Some(existing) = target_map.get_mut(&k)
                    && existing.is_object()
                    && v.is_object()
                {
                    apply_json_merge_patch(existing, v);
                } else {
                    target_map.insert(k, v);
                }
            }
        }
    } else {
        *target = patch;
    }
}

fn prepare_request_auth(
    target_url: &str,
    auth: &StacAuth,
) -> Result<PreparedStacRequest, StacError> {
    let trimmed = target_url.trim();
    if !is_valid_http_endpoint(trimmed) {
        return Err(StacError::InvalidEndpoint(sanitize_url_for_display(
            trimmed,
        )));
    }
    let url = auth.apply_to_url(trimmed);
    let host = extract_host(&url);

    let raw_headers = auth.extra_headers();
    let parsed = parse_custom_headers(&raw_headers)
        .map_err(|(name, reason)| StacError::InvalidAuthHeader { name, reason })?;
    let custom_headers = parsed.headers;
    let mut secrets = parsed.secrets;
    if let Some(secret) = auth.redaction_secret()
        && !secrets.contains(&secret)
    {
        secrets.push(secret);
    }
    let uses_auth = auth.has_credentials();

    Ok(PreparedStacRequest {
        url,
        host,
        uses_auth,
        custom_headers,
        secrets,
    })
}

fn prepare_search_request(
    catalog: &StacCatalogConfig,
    query: &StacSearchQuery,
) -> Result<(PreparedStacRequest, Vec<u8>), StacError> {
    let endpoint = catalog.endpoint.trim();
    if !is_valid_http_endpoint(endpoint) {
        return Err(StacError::InvalidEndpoint(sanitize_url_for_display(
            endpoint,
        )));
    }
    let search_base = append_search_path(endpoint);
    let prepared = prepare_request_auth(&search_base, &catalog.auth)?;
    let body_json = build_search_payload(&catalog.collection, query);
    let body_bytes =
        serde_json::to_vec(&body_json).map_err(|e| StacError::InvalidJson(e.to_string()))?;
    Ok((prepared, body_bytes))
}

fn prepare_next_request(
    catalog: &StacCatalogConfig,
    prev_query: &StacSearchQuery,
    next_link: &StacNextLink,
) -> Result<(PreparedStacRequest, Method, Option<Vec<u8>>), StacError> {
    let endpoint = catalog.endpoint.trim();
    if !is_valid_http_endpoint(endpoint) {
        return Err(StacError::InvalidEndpoint(sanitize_url_for_display(
            endpoint,
        )));
    }
    let target = next_link.href.trim();
    if !is_valid_http_endpoint(target) {
        return Err(StacError::LinkRejected(format!(
            "invalid next-page URL '{}'",
            sanitize_url_for_display(target)
        )));
    }
    if is_https_downgrade(endpoint, target) {
        return Err(StacError::LinkRejected(
            "refusing HTTPS-to-HTTP downgrade on STAC next link".to_owned(),
        ));
    }
    if catalog.auth.has_credentials() && !same_http_origin(endpoint, target) {
        return Err(StacError::LinkRejected(
            "refusing to send STAC credentials to off-origin next link".to_owned(),
        ));
    }

    let prepared = prepare_request_auth(target, &catalog.auth)?;
    match next_link.method {
        StacNextMethod::Get => Ok((prepared, Method::GET, None)),
        StacNextMethod::Post => {
            let body_val = if next_link.merge {
                let mut base = build_search_payload(&catalog.collection, prev_query);
                if let Some(raw_body) = &next_link.body {
                    let patch: Value = serde_json::from_str(raw_body)
                        .map_err(|e| StacError::InvalidJson(prepared.redact(&e.to_string())))?;
                    if patch.is_object() {
                        apply_json_merge_patch(&mut base, patch);
                    }
                }
                base
            } else if let Some(raw_body) = &next_link.body {
                serde_json::from_str(raw_body)
                    .map_err(|e| StacError::InvalidJson(prepared.redact(&e.to_string())))?
            } else {
                Value::Object(serde_json::Map::new())
            };
            let bytes =
                serde_json::to_vec(&body_val).map_err(|e| StacError::InvalidJson(e.to_string()))?;
            Ok((prepared, Method::POST, Some(bytes)))
        }
    }
}

/// Asynchronous STAC API search & item client sharing [`NetContext`]'s
/// gzip-enabled HTTP clients and per-host concurrency/cooldown limiters.
///
/// Intentionally holds cloned inner `Arc`s / clients rather than
/// `Arc<NetContext>` so spawned Tokio tasks can never drop `NetContext` on a
/// Tokio worker thread.
#[derive(Clone)]
pub struct StacClient {
    api_client: reqwest::Client,
    api_auth_client: reqwest::Client,
    host_limiters: Arc<HostLimiters>,
    shutdown: CancelToken,
    network_gate: Arc<NetworkGate>,
}

impl StacClient {
    pub fn new(net: Arc<NetContext>) -> Self {
        Self {
            api_client: net.api_client().clone(),
            api_auth_client: net.api_auth_client().clone(),
            host_limiters: net.host_limiters(),
            shutdown: net.shutdown_token().clone(),
            network_gate: net.network_gate(),
        }
    }

    /// Execute an HTTP GET/POST and read the capped response body while owning
    /// the per-host semaphore permit strictly inside this function's lexical
    /// scope so the permit drops before JSON parsing begins. Returns
    /// `(body_bytes, final_post_redirect_url)`.
    async fn execute_stac_http(
        &self,
        prepared: &PreparedStacRequest,
        method: Method,
        body_bytes: Option<Vec<u8>>,
        cancel: &CancelToken,
    ) -> Result<(Vec<u8>, String), StacError> {
        let _permit = self
            .host_limiters
            .acquire_permit(&prepared.host, cancel)
            .await
            .map_err(|_| StacError::Cancelled)?;

        let client = if prepared.uses_auth {
            &self.api_auth_client
        } else {
            &self.api_client
        };
        let mut req = client
            .request(method, &prepared.url)
            .header(ACCEPT, "application/geo+json, application/json");
        if let Some(body) = body_bytes {
            req = req.header(CONTENT_TYPE, "application/json").body(body);
        }
        for (name, val) in &prepared.custom_headers {
            req = req.header(name, val);
        }

        let resp_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(StacError::Cancelled),
            res = req.send() => res,
        };
        let mut resp = match resp_res {
            Ok(resp) => resp,
            Err(err) => {
                return Err(StacError::Network(prepared.redact(&err.to_string())));
            }
        };

        let final_url = resp.url().as_str().to_owned();
        let status = resp.status();
        let code = status.as_u16();
        if matches!(code, 429 | 503) {
            record_rate_limit_cooldown(
                &self.host_limiters,
                &prepared.host,
                resp.headers(),
                Duration::from_secs(5),
            );
        }
        if !status.is_success() {
            let detail =
                read_error_detail(&mut resp, status, cancel, |msg| prepared.redact(msg)).await?;
            return Err(StacError::HttpStatus { code, detail });
        }

        match read_body_capped(&mut resp, MAX_STAC_RESPONSE_BYTES, 16 * 1024, cancel).await {
            Ok(bytes) => Ok((bytes, final_url)),
            Err(BodyReadError::Cancelled) => Err(StacError::Cancelled),
            Err(BodyReadError::TooLarge) => Err(StacError::ResponseTooLarge {
                limit: MAX_STAC_RESPONSE_BYTES,
            }),
            Err(BodyReadError::Network(err)) => {
                Err(StacError::Network(prepared.redact(&err.to_string())))
            }
        }
    }

    /// Link cancellation tokens, validate/prepare the request via `prepare`,
    /// execute the HTTP call, and decode the JSON body with secret redaction.
    async fn execute_stac_json(
        &self,
        cancel: &CancelToken,
        prepare: impl FnOnce() -> Result<(PreparedStacRequest, Method, Option<Vec<u8>>), StacError>,
    ) -> Result<(Value, String), StacError> {
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(StacError::Cancelled);
        }
        let Some(online_token) = self.network_gate.snapshot_online_token() else {
            return Err(StacError::Offline);
        };
        let (linked_cancel, _cancel_guard) = link_cancel_token(&online_token, cancel);
        if linked_cancel.is_cancelled() {
            return Err(
                if (online_token.is_cancelled() || self.network_gate.is_offline())
                    && !cancel.is_cancelled()
                    && !self.shutdown.is_cancelled()
                {
                    StacError::Offline
                } else {
                    StacError::Cancelled
                },
            );
        }

        let (prepared, method, body_bytes) = prepare()?;
        let (raw, final_url) = match self
            .execute_stac_http(&prepared, method, body_bytes, &linked_cancel)
            .await
        {
            Ok(pair) => pair,
            Err(StacError::Cancelled)
                if (online_token.is_cancelled() || self.network_gate.is_offline())
                    && !cancel.is_cancelled()
                    && !self.shutdown.is_cancelled() =>
            {
                return Err(StacError::Offline);
            }
            Err(err) => return Err(err),
        };

        let value: Value = serde_json::from_slice(&raw)
            .map_err(|e| StacError::InvalidJson(prepared.redact(&e.to_string())))?;
        Ok((value, final_url))
    }

    /// Execute a STAC `/search` query asynchronously against `catalog`.
    pub async fn search_async(
        &self,
        catalog: &StacCatalogConfig,
        query: &StacSearchQuery,
        cancel: &CancelToken,
    ) -> Result<StacSearchResult, StacError> {
        let (value, final_url) = self
            .execute_stac_json(cancel, || {
                let (prepared, body_bytes) = prepare_search_request(catalog, query)?;
                Ok((prepared, Method::POST, Some(body_bytes)))
            })
            .await?;
        parse_search_response(&value, &final_url)
    }

    /// Follow a STAC `links[rel="next"]` pagination link (supporting both
    /// `GET` cursor URLs and `POST` `body` + `merge: true`, with HTTPS
    /// no-downgrade and same-origin auth guards).
    pub async fn search_next_async(
        &self,
        catalog: &StacCatalogConfig,
        prev_query: &StacSearchQuery,
        next_link: &StacNextLink,
        cancel: &CancelToken,
    ) -> Result<StacSearchResult, StacError> {
        let (value, final_url) = self
            .execute_stac_json(cancel, || {
                prepare_next_request(catalog, prev_query, next_link)
            })
            .await?;
        parse_search_response(&value, &final_url)
    }

    /// Fetch a single STAC Item JSON document from `item_href` (used to
    /// refresh expired presigned COG asset URLs on HTTP 401/403 restore).
    ///
    /// Both `api_client` and `api_auth_client` block HTTPS downgrades; when
    /// `auth` carries credentials (header or SAS query), uses
    /// `NetContext::api_auth_client()` which also blocks cross-origin redirects.
    pub async fn fetch_item_async(
        &self,
        item_href: &str,
        auth: &StacAuth,
        cancel: &CancelToken,
    ) -> Result<StacItem, StacError> {
        let (value, _) = self
            .execute_stac_json(cancel, || {
                let prepared = prepare_request_auth(item_href, auth)?;
                Ok((prepared, Method::GET, None))
            })
            .await?;
        parse_single_item_response(&value)
    }
}

async fn read_error_detail(
    resp: &mut reqwest::Response,
    status: reqwest::StatusCode,
    cancel: &CancelToken,
    redact_msg: impl Fn(&str) -> String,
) -> Result<String, StacError> {
    let reason = status
        .canonical_reason()
        .unwrap_or("request failed")
        .to_owned();
    let snippet = match read_body_capped(
        resp,
        MAX_STAC_ERROR_SNIPPET_BYTES,
        MAX_STAC_ERROR_SNIPPET_BYTES,
        cancel,
    )
    .await
    {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(redact_msg(trimmed))
            }
        }
        Err(BodyReadError::Cancelled) => return Err(StacError::Cancelled),
        Err(_) => None,
    };
    Ok(match snippet {
        Some(s) => format!("{reason} ({s})"),
        None => reason,
    })
}

fn append_search_path(endpoint: &str) -> String {
    let (base, query, frag) = split_url_query_fragment(endpoint);
    let trimmed_base = base.trim_end_matches('/');
    let mut out = if trimmed_base.ends_with("/search") {
        trimmed_base.to_owned()
    } else {
        format!("{trimmed_base}/search")
    };
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
