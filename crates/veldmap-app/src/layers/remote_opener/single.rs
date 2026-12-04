//! Single-asset remote COG / local band open helpers, STAC `401`/`403`
//! asset-URL refresh with origin-fenced header validation, and RAII callback
//! completion guards.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use veldmap_core::geo::Frame;
use veldmap_core::sync::{CancelToken, lock_unpoisoned};
use veldmap_net::{
    NetContext, RangeOpenError, StacClient, StacItemFlightCache, is_valid_http_endpoint,
    same_http_origin, sanitize_url_for_display, sanitize_url_for_persistence,
    url_has_presigned_query,
};
use veldmap_raster::{DecodeJob, DecodeJobKey, DecodePoolHandle, ExternalBandMeta, RasterSource};

use super::super::asset::{RemoteAssetMeta, StacCogAuthMode};
use super::super::opener::{open_local_raster, open_remote_cog_source};
use super::super::prefetch::RemotePrefetcher;
use super::super::runtime::OverlayRuntime;
use super::super::{CrsOverride, RemoteCogSourceSpec, StacItemRefreshPolicy};

/// Typed error returned by asynchronous single-asset and band-set opens,
/// keeping retryable queue-full `Busy` and `Offline` rejections distinct from
/// sticky terminal errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::layers) enum OpenSlotError {
    /// Worker pool (`veldmap-remote-io` or `fast_pool`) rejected the job on
    /// queue saturation (`SubmitError::Full`); caller should defer and retry
    /// after `OverlayRuntime`'s submit backoff window.
    Busy,
    /// Aborted because Offline Mode is active.
    Offline,
    /// Server returned HTTP `404 Not Found` (e.g. absent/open-ocean geocell).
    NotFound(String),
    /// Terminal or non-backoff failure message.
    Failed(String),
}

impl OpenSlotError {
    pub(super) fn with_prefix(self, prefix: &str) -> Self {
        match self {
            Self::Busy => Self::Busy,
            Self::Offline => Self::Offline,
            Self::NotFound(msg) => Self::NotFound(format!("{prefix}: {msg}")),
            Self::Failed(msg) => Self::Failed(format!("{prefix}: {msg}")),
        }
    }

    pub(in crate::layers) fn into_message(self) -> String {
        match self {
            Self::Busy => "remote I/O pool is busy; retry shortly".to_owned(),
            Self::Offline => "Offline Mode is enabled".to_owned(),
            Self::NotFound(msg) | Self::Failed(msg) => msg,
        }
    }
}

type OpenCallback<T> = Box<dyn FnOnce(Result<T, OpenSlotError>) + Send>;

/// RAII drop guard guaranteeing every spawned remote COG or local band-math /
/// timeline asset open settles its callback even if the async task panics or
/// the target decode pool evicts the `DecodeJob`, preventing multi-asset
/// `BandSetCollector` hangs.
pub(super) struct OpenCallbackGuard<T> {
    done: Arc<Mutex<Option<OpenCallback<T>>>>,
    cancel: CancelToken,
    interrupted_msg: &'static str,
}

impl<T: Send + 'static> OpenCallbackGuard<T> {
    pub(super) fn new<F>(on_done: F, cancel: &CancelToken, interrupted_msg: &'static str) -> Self
    where
        F: FnOnce(Result<T, OpenSlotError>) + Send + 'static,
    {
        Self {
            done: Arc::new(Mutex::new(Some(Box::new(on_done)))),
            cancel: cancel.clone(),
            interrupted_msg,
        }
    }

    pub(super) fn resolve(self, res: Result<T, OpenSlotError>) {
        let cb = lock_unpoisoned(&self.done).take();
        if !self.cancel.is_cancelled()
            && let Some(cb) = cb
        {
            cb(res);
        }
    }

    pub(super) fn submit_job<W>(
        self,
        rt: &OverlayRuntime,
        pool: &DecodePoolHandle,
        open_id: u64,
        closed_msg: &'static str,
        work: W,
    ) where
        W: FnOnce() -> Result<T, OpenSlotError> + Send + 'static,
    {
        let done = Arc::clone(&self.done);
        let cancel = self.cancel.clone();
        let reject_cancel = self.cancel.clone();
        let job = DecodeJob {
            key: DecodeJobKey::Open(open_id),
            priority: veldmap_core::tile::TilePriority::default(),
            queued_bytes: 64 * 1024,
            cancel,
            work: Box::new(move || {
                self.resolve(work());
            }),
        };
        let _ = rt.try_submit_guarded_with_reason(pool, job, true, move |is_full| {
            let cb = lock_unpoisoned(&done).take();
            if !reject_cancel.is_cancelled()
                && let Some(cb) = cb
            {
                let err = if is_full {
                    OpenSlotError::Busy
                } else {
                    OpenSlotError::Failed(closed_msg.to_owned())
                };
                cb(Err(err));
            }
        });
    }
}

impl<T> Drop for OpenCallbackGuard<T> {
    fn drop(&mut self) {
        let cb = lock_unpoisoned(&self.done).take();
        if !self.cancel.is_cancelled()
            && let Some(cb) = cb
        {
            cb(Err(OpenSlotError::Failed(self.interrupted_msg.to_owned())));
        }
    }
}

pub(in crate::layers) struct RemoteAssetMetaInput {
    pub(in crate::layers) url: String,
    pub(in crate::layers) auth_mode: StacCogAuthMode,
    pub(in crate::layers) external_bands: Vec<ExternalBandMeta>,
    pub(in crate::layers) stac_item_href: Option<String>,
    pub(in crate::layers) asset_key: Option<String>,
    pub(in crate::layers) refresh_policy: Option<StacItemRefreshPolicy>,
}

/// Trim, validate, and sanitize a remote COG URL once, returning
/// `(trimmed_url, RemoteAssetMeta)`.
pub(in crate::layers) fn build_remote_asset_meta(
    input: RemoteAssetMetaInput,
    error_prefix: Option<&str>,
) -> Result<(String, RemoteAssetMeta), String> {
    let trimmed = input.url.trim().to_owned();
    if trimmed.is_empty() {
        return Err(match error_prefix {
            Some(prefix) => format!("{prefix} remote COG URL cannot be empty"),
            None => "remote COG URL cannot be empty".to_owned(),
        });
    }
    let display_url = sanitize_url_for_display(&trimmed);
    let canonical_url =
        sanitize_url_for_persistence(&trimmed).ok_or_else(|| match error_prefix {
            Some(prefix) => format!("{prefix} has an invalid remote COG URL '{display_url}'"),
            None => format!("invalid remote COG URL '{display_url}'"),
        })?;
    let meta = RemoteAssetMeta {
        canonical_url,
        display_url,
        auth_mode: input.auth_mode,
        external_bands: input.external_bands,
        stac_item_href: input
            .stac_item_href
            .as_deref()
            .and_then(sanitize_url_for_persistence),
        asset_key: input.asset_key,
        refresh_policy: input.refresh_policy,
    };
    Ok((trimmed, meta))
}

/// Validate a refreshed STAC asset `href` against the persisted canonical URL
/// and `policy` before retrying `RemotePrefetcher::open_http_range_async`.
///
/// Enforces:
/// - valid `http(s)://` URL,
/// - zero HTTPS-to-HTTP downgrade,
/// - exact sanitized canonical URL match against `expected_canonical_url`
///   (anti-hijack guard),
/// - zero `Bearer`/`ApiKey` headers on presigned-query or off-origin storage URLs.
pub(in crate::layers) fn validate_refreshed_asset_href(
    expected_canonical_url: &str,
    refreshed_href: &str,
    policy: &StacItemRefreshPolicy,
) -> Result<(String, Vec<(String, String)>), String> {
    let trimmed = refreshed_href.trim();
    if !is_valid_http_endpoint(trimmed) {
        return Err("refreshed STAC asset href is not a valid http(s) URL".to_owned());
    }
    if veldmap_net::is_https_downgrade(expected_canonical_url, trimmed) {
        return Err("refusing HTTPS-to-HTTP downgrade on refreshed STAC asset href".to_owned());
    }
    let Some(refreshed_canonical) = sanitize_url_for_persistence(trimmed) else {
        return Err("refreshed STAC asset href failed canonical URL sanitization".to_owned());
    };
    if refreshed_canonical != expected_canonical_url {
        return Err(
            "refreshed STAC asset href does not match persisted canonical asset URL".to_owned(),
        );
    }
    let headers = if url_has_presigned_query(trimmed) {
        Vec::new()
    } else if let Some(origin) = &policy.asset_auth_origin
        && same_http_origin(origin, trimmed)
    {
        policy.asset_headers.clone()
    } else {
        Vec::new()
    };
    Ok((trimmed.to_owned(), headers))
}

/// Typed failure returned by single-asset remote COG opening and STAC `401`/`403` refresh.
#[derive(Debug)]
pub(in crate::layers) enum RemoteOpenError {
    Range(RangeOpenError),
    Refresh(String),
}

impl RemoteOpenError {
    pub(in crate::layers) fn is_cancelled(&self) -> bool {
        matches!(self, Self::Range(err) if err.is_cancelled())
    }
}

impl std::fmt::Display for RemoteOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Range(err) => err.fmt(f),
            Self::Refresh(msg) => f.write_str(msg),
        }
    }
}

impl From<RangeOpenError> for RemoteOpenError {
    fn from(err: RangeOpenError) -> Self {
        Self::Range(err)
    }
}

pub(in crate::layers) struct RemoteRefreshContext {
    pub(in crate::layers) epoch: u64,
    pub(in crate::layers) stac_item_href: String,
    pub(in crate::layers) asset_key: String,
    pub(in crate::layers) expected_canonical_url: String,
    pub(in crate::layers) policy: StacItemRefreshPolicy,
    pub(in crate::layers) flight_cache: StacItemFlightCache,
}

impl RemoteRefreshContext {
    pub(in crate::layers) fn from_meta(
        epoch: u64,
        meta: &RemoteAssetMeta,
        flight_cache: &StacItemFlightCache,
    ) -> Option<Self> {
        let policy = meta.refresh_policy.clone()?;
        let stac_item_href = meta.stac_item_href.clone()?;
        let asset_key = meta.asset_key.clone()?;
        Some(Self {
            epoch,
            stac_item_href,
            asset_key,
            expected_canonical_url: meta.canonical_url.clone(),
            policy,
            flight_cache: flight_cache.clone(),
        })
    }

    pub(in crate::layers) fn from_source_spec(
        epoch: u64,
        remote: &RemoteCogSourceSpec,
        flight_cache: &StacItemFlightCache,
    ) -> Result<Self, String> {
        let Some(policy) = remote.refresh_policy.as_ref() else {
            return Err("remote asset has no STAC refresh policy".to_owned());
        };
        let Some(stac_item_href) = remote
            .stac_item_href
            .as_deref()
            .and_then(sanitize_url_for_persistence)
        else {
            return Err("remote asset missing stac_item_href".to_owned());
        };
        let Some(asset_key) = remote.asset_key.as_deref() else {
            return Err("remote asset missing asset_key".to_owned());
        };
        let Some(expected_canonical_url) = sanitize_url_for_persistence(&remote.url) else {
            return Err("remote asset URL cannot be canonicalized".to_owned());
        };
        Ok(Self {
            epoch,
            stac_item_href,
            asset_key: asset_key.to_owned(),
            expected_canonical_url,
            policy: policy.clone(),
            flight_cache: flight_cache.clone(),
        })
    }
}

pub(super) struct RemoteAssetOpenSpec {
    pub(super) net: Option<Arc<NetContext>>,
    pub(super) rt: Arc<OverlayRuntime>,
    pub(super) open_id: u64,
    pub(super) url: String,
    pub(super) extra_headers: Vec<(String, String)>,
    pub(super) external_bands: Vec<ExternalBandMeta>,
    pub(super) refresh: Option<RemoteRefreshContext>,
    pub(super) allow_network: bool,
    pub(super) cancel: CancelToken,
}

/// Perform a single origin-fenced STAC item refresh and open a fresh
/// [`RemotePrefetcher`] for the refreshed asset href.
pub(in crate::layers) async fn fetch_refreshed_prefetcher(
    net: &Arc<NetContext>,
    ref_ctx: &RemoteRefreshContext,
    cancel: &CancelToken,
) -> Result<RemotePrefetcher, RemoteOpenError> {
    if cancel.is_cancelled() {
        return Err(RemoteOpenError::Range(RangeOpenError::Cancelled));
    }
    let client = StacClient::new(Arc::clone(net));
    let item = match ref_ctx
        .flight_cache
        .fetch_item_coalesced_async(
            &client,
            ref_ctx.epoch,
            &ref_ctx.stac_item_href,
            &ref_ctx.policy.item_auth,
            cancel,
        )
        .await
    {
        Ok(item) => item,
        Err(refresh_err) => {
            if matches!(*refresh_err, veldmap_net::StacError::Offline) {
                return Err(RemoteOpenError::Range(RangeOpenError::Offline));
            }
            if refresh_err.is_cancelled() || cancel.is_cancelled() {
                return Err(RemoteOpenError::Range(RangeOpenError::Cancelled));
            }
            return Err(RemoteOpenError::Refresh(format!(
                "STAC item refresh failed: {refresh_err}"
            )));
        }
    };

    let Some(asset) = item.assets.iter().find(|a| a.key == ref_ctx.asset_key) else {
        return Err(RemoteOpenError::Refresh(format!(
            "STAC item refresh missing asset '{}'",
            ref_ctx.asset_key
        )));
    };

    let (refreshed_url, refreshed_headers) = match validate_refreshed_asset_href(
        &ref_ctx.expected_canonical_url,
        &asset.href,
        &ref_ctx.policy,
    ) {
        Ok(pair) => pair,
        Err(reason) => {
            return Err(RemoteOpenError::Refresh(format!(
                "STAC item refresh rejected: {reason}"
            )));
        }
    };

    RemotePrefetcher::open_http_range_async(net, &refreshed_url, refreshed_headers, cancel)
        .await
        .map_err(RemoteOpenError::from)
}

pub(in crate::layers) async fn open_prefetcher_with_optional_refresh(
    net: &Arc<NetContext>,
    url: &str,
    extra_headers: Vec<(String, String)>,
    refresh: Option<RemoteRefreshContext>,
    cancel: &CancelToken,
) -> Result<RemotePrefetcher, RemoteOpenError> {
    open_prefetcher_with_policy_and_optional_refresh(net, url, extra_headers, true, refresh, cancel)
        .await
}

pub(super) async fn open_prefetcher_with_policy_and_optional_refresh(
    net: &Arc<NetContext>,
    url: &str,
    extra_headers: Vec<(String, String)>,
    allow_network: bool,
    refresh: Option<RemoteRefreshContext>,
    cancel: &CancelToken,
) -> Result<RemotePrefetcher, RemoteOpenError> {
    let first_err = match RemotePrefetcher::open_http_range_with_policy_async(
        net,
        url,
        extra_headers,
        allow_network,
        cancel,
    )
    .await
    {
        Ok(src) => return Ok(src),
        Err(err) if err.is_cancelled() => return Err(RemoteOpenError::Range(err)),
        Err(err) => err,
    };

    if !allow_network {
        return Err(RemoteOpenError::Range(first_err));
    }

    let is_auth_expired = matches!(
        first_err,
        RangeOpenError::HttpStatus {
            code: 401 | 403,
            ..
        }
    );
    let Some(ref_ctx) = refresh.filter(|_| is_auth_expired) else {
        return Err(RemoteOpenError::Range(first_err));
    };

    fetch_refreshed_prefetcher(net, &ref_ctx, cancel)
        .await
        .map_err(|err| match err {
            RemoteOpenError::Range(open_err) => RemoteOpenError::Range(open_err),
            RemoteOpenError::Refresh(msg) => {
                RemoteOpenError::Refresh(format!("{first_err} ({msg})"))
            }
        })
}

/// Spawn one remote COG HTTP Range probe + non-Tokio `remote_pool` IFD parse
/// (or a purely local zero-Tokio `cog_headers` cache open on `remote_pool` when
/// `net` is `None` in `--offline` air-gap mode), invoking `on_done` exactly
/// once (unless `cancel` is already triggered).
pub(super) fn spawn_remote_asset_open<F>(spec: RemoteAssetOpenSpec, on_done: F)
where
    F: FnOnce(Result<(RemotePrefetcher, Arc<dyn RasterSource>, Frame), OpenSlotError>)
        + Send
        + 'static,
{
    let RemoteAssetOpenSpec {
        net,
        rt,
        open_id,
        url,
        extra_headers,
        external_bands,
        refresh,
        allow_network,
        cancel,
    } = spec;
    let guard = OpenCallbackGuard::new(on_done, &cancel, "remote COG open interrupted or evicted");
    let Some(net) = net else {
        // Air-gapped (`--offline`, `net == None`) cache-only COG open on the
        // plain OS `remote_pool` thread pool (zero Tokio, zero sockets).
        let job_rt = Arc::clone(&rt);
        let job_cancel = cancel.clone();
        guard.submit_job(
            &rt,
            &rt.remote_pool,
            open_id,
            "remote I/O pool is shutting down",
            move || {
                let Some(header_cache) = job_rt.cog_header_cache() else {
                    return Err(OpenSlotError::Offline);
                };
                let prefetcher = match RemotePrefetcher::open_cached_head(
                    &url,
                    &extra_headers,
                    &header_cache,
                    &job_cancel,
                ) {
                    Ok(src) => src,
                    Err(RangeOpenError::Offline | RangeOpenError::Cancelled) => {
                        return Err(OpenSlotError::Offline);
                    }
                    Err(err) => return Err(OpenSlotError::Failed(err.to_string())),
                };
                open_remote_cog_source(&prefetcher, &external_bands, &job_rt.budget, &job_cancel)
                    .map(|(source, frame)| (prefetcher, source, frame))
                    .map_err(|e| {
                        if e.is_offline {
                            OpenSlotError::Offline
                        } else {
                            OpenSlotError::Failed(e.message)
                        }
                    })
            },
        );
        return;
    };
    let handle = net.handle().clone();
    handle.spawn(async move {
        let prefetcher = match open_prefetcher_with_policy_and_optional_refresh(
            &net,
            &url,
            extra_headers,
            allow_network,
            refresh,
            &cancel,
        )
        .await
        {
            Ok(src) => src,
            Err(err) if err.is_cancelled() => return,
            Err(RemoteOpenError::Range(RangeOpenError::Offline)) => {
                guard.resolve(Err(OpenSlotError::Offline));
                return;
            }
            Err(err @ RemoteOpenError::Range(RangeOpenError::HttpStatus { code: 404, .. })) => {
                guard.resolve(Err(OpenSlotError::NotFound(err.to_string())));
                return;
            }
            Err(err) => {
                guard.resolve(Err(OpenSlotError::Failed(err.to_string())));
                return;
            }
        };
        if cancel.is_cancelled() {
            return;
        }

        let job_rt = Arc::clone(&rt);
        let job_cancel = cancel.clone();
        guard.submit_job(
            &rt,
            &rt.remote_pool,
            open_id,
            "remote I/O pool is shutting down",
            move || {
                open_remote_cog_source(&prefetcher, &external_bands, &job_rt.budget, &job_cancel)
                    .map(|(source, frame)| (prefetcher, source, frame))
                    .map_err(|e| {
                        if e.is_offline {
                            OpenSlotError::Offline
                        } else {
                            OpenSlotError::Failed(e.message)
                        }
                    })
            },
        );
    });
}

/// Spawn one local band-math / timeline asset open onto `fast_pool`
/// (`rt.pool_for_source(false)`) so slow remote HTTP IFD reads on
/// `veldmap-remote-io` can never stall purely local SSD opens.
pub(super) fn spawn_local_band_open<F>(
    rt: Arc<OverlayRuntime>,
    open_id: u64,
    path: PathBuf,
    crs_override: Option<CrsOverride>,
    cancel: CancelToken,
    on_done: F,
) where
    F: FnOnce(Result<(Arc<dyn RasterSource>, Frame), OpenSlotError>) + Send + 'static,
{
    let guard = OpenCallbackGuard::new(
        on_done,
        &cancel,
        "local band asset open interrupted or evicted",
    );
    let job_rt = Arc::clone(&rt);
    let job_cancel = cancel.clone();
    guard.submit_job(
        &rt,
        rt.pool_for_source(false),
        open_id,
        "fast decode pool is shutting down",
        move || {
            open_local_raster(
                &path,
                &job_rt.fingerprint_cache,
                &job_rt.budget,
                false,
                crs_override.as_ref(),
                &job_cancel,
            )
            .map_err(|e| OpenSlotError::Failed(e.message))
        },
    );
}

#[cfg(test)]
mod tests {
    use veldmap_net::StacAuth;

    use super::*;

    #[test]
    fn validate_refreshed_asset_href_enforces_canonical_match_no_downgrade_and_header_fencing() {
        let policy = StacItemRefreshPolicy {
            item_auth: StacAuth::Bearer("tok".to_owned()),
            asset_auth_origin: Some("https://stac.corp.example/v1".to_owned()),
            asset_headers: vec![("Authorization".to_owned(), "Bearer tok".to_owned())],
        };

        // 1. Matching canonical URL with fresh presigned query strips Bearer headers!
        let (u, h) = validate_refreshed_asset_href(
            "https://stac.corp.example/assets/b04.tif",
            "https://stac.corp.example/assets/b04.tif?X-Amz-Signature=fresh123",
            &policy,
        )
        .expect("valid presigned refresh");
        assert!(u.contains("fresh123"));
        assert!(
            h.is_empty(),
            "must never attach Bearer header to presigned refreshed URL"
        );

        // 2. Matching canonical URL without presigned query on same origin retains headers.
        let (_, h_same) = validate_refreshed_asset_href(
            "https://stac.corp.example/assets/b04.tif",
            "https://stac.corp.example/assets/b04.tif",
            &policy,
        )
        .expect("valid same-origin refresh");
        assert_eq!(h_same.len(), 1);

        // 3. Matching canonical URL on off-origin storage strips headers.
        let (_, h_off) = validate_refreshed_asset_href(
            "https://s3.other.example/assets/b04.tif",
            "https://s3.other.example/assets/b04.tif",
            &policy,
        )
        .expect("valid off-origin refresh");
        assert!(h_off.is_empty());

        // 4. Hijacked host or path is rejected.
        assert!(
            validate_refreshed_asset_href(
                "https://stac.corp.example/assets/b04.tif",
                "https://attacker.example/assets/b04.tif?sig=evil",
                &policy,
            )
            .is_err()
        );
        assert!(
            validate_refreshed_asset_href(
                "https://stac.corp.example/assets/b04.tif",
                "https://stac.corp.example/assets/other.tif?sig=ok",
                &policy,
            )
            .is_err()
        );

        // 5. HTTPS-to-HTTP downgrade is rejected.
        assert!(
            validate_refreshed_asset_href(
                "https://stac.corp.example/assets/b04.tif",
                "http://stac.corp.example/assets/b04.tif?sig=ok",
                &policy,
            )
            .is_err()
        );
    }
}
