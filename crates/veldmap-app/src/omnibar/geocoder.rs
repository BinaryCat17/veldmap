//! Asynchronous Enter-only online geocoder controller ([`GeocoderController`])
//! owned by `SceneState` (kept strictly outside presentation-only `ui/`).
//!
//! Shares `NetContext`'s HTTP transport, `NetworkGate`, `HostLimiters`, and
//! `CatalogCacheStore` (`catalog.sqlite3` via `SqliteCatalogCacheStore`) while
//! enforcing opt-in gating, Offline Mode hard-blocking, cancellation on new
//! submits or offline transitions, and persistent `1 req/s` pacing across
//! consecutive requests.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_net::{
    CatalogCacheStore, GeocodeConfig, GeocodeError, GeocodeResult, GeocoderClient, NetContext,
};

use crate::format;

use super::types::{OmnibarSuggestion, OmnibarTarget, OmnibarTier, OnlineGeocodeStatus};

struct GeocodeDoneMsg {
    seq: u64,
    query: String,
    outcome: Result<Vec<GeocodeResult>, GeocodeError>,
}

/// Stateful controller for Tier 5 Enter-only Nominatim `jsonv2` online lookup.
pub(crate) struct GeocoderController {
    net: Option<Arc<NetContext>>,
    cache_store: Option<Arc<dyn CatalogCacheStore>>,
    client: Option<GeocoderClient>,
    wakeup: Wakeup,
    shutdown: CancelToken,
    tx: Sender<GeocodeDoneMsg>,
    rx: Receiver<GeocodeDoneMsg>,
    next_seq: u64,
    active_seq: u64,
    active_cancel: Option<CancelToken>,
    last_query: Option<String>,
    last_attribution: Option<String>,
    results: Vec<OmnibarSuggestion>,
    status: OnlineGeocodeStatus,
    rev: u64,
}

impl GeocoderController {
    /// Construct a new [`GeocoderController`]. When `net` is `None` (startup
    /// Offline Mode), zero Tokio or HTTP resources are allocated until
    /// [`Self::attach_net`] is called.
    pub(crate) fn new(
        net: Option<Arc<NetContext>>,
        cache_store: Option<Arc<dyn CatalogCacheStore>>,
        wakeup: Wakeup,
        shutdown: CancelToken,
    ) -> Self {
        let client = net
            .as_ref()
            .map(|ctx| GeocoderClient::new(ctx, cache_store.clone()));
        let (tx, rx) = mpsc::channel();
        Self {
            net,
            cache_store,
            client,
            wakeup,
            shutdown,
            tx,
            rx,
            next_seq: 1,
            active_seq: 0,
            active_cancel: None,
            last_query: None,
            last_attribution: None,
            results: Vec::new(),
            status: OnlineGeocodeStatus::Idle,
            rev: 1,
        }
    }

    /// Attach a lazily constructed [`NetContext`] when transitioning from
    /// startup runtime Offline Mode to Online Mode.
    pub(crate) fn attach_net(&mut self, net: Arc<NetContext>) {
        self.client = Some(GeocoderClient::new(&net, self.cache_store.clone()));
        self.net = Some(net);
    }

    /// Cancel any in-flight online lookup (e.g. when entering Offline Mode,
    /// `Pause / Metered`, or application shutdown).
    pub(crate) fn cancel(&mut self) {
        if let Some(tok) = self.active_cancel.take() {
            tok.cancel();
        }
        self.active_seq = 0;
        if matches!(self.status, OnlineGeocodeStatus::Searching { .. }) {
            self.status = OnlineGeocodeStatus::Idle;
            self.rev = self.rev.wrapping_add(1);
        }
    }

    /// Clear Tier 5 online results, status, and cancel any in-flight request.
    pub(crate) fn clear(&mut self) {
        self.cancel();
        let had_query = self.last_query.take().is_some();
        let had_attr = self.last_attribution.take().is_some();
        if had_query
            || had_attr
            || !self.results.is_empty()
            || self.status != OnlineGeocodeStatus::Idle
        {
            self.results.clear();
            self.status = OnlineGeocodeStatus::Idle;
            self.rev = self.rev.wrapping_add(1);
        }
    }

    /// Submit a single explicit Enter-only online geocode query.
    ///
    /// Hard-blocked when `!config.enabled` or `offline == true` (issuing zero
    /// HTTP requests and never constructing a network task).
    pub(crate) fn submit(&mut self, query: &str, config: GeocodeConfig, offline: bool) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            self.clear();
            return false;
        }
        self.cancel();
        self.results.clear();
        self.last_query = Some(trimmed.to_owned());
        self.last_attribution = Some(geocoder_attribution_for_url(&config.base_url));

        if !config.enabled {
            self.status = OnlineGeocodeStatus::Error(
                "Online geocoder is disabled. Enable it in Settings -> STAC / Cloud.".to_owned(),
            );
            self.rev = self.rev.wrapping_add(1);
            return true;
        }

        if offline {
            self.status = OnlineGeocodeStatus::Error(
                "Online geocoding is blocked in Offline Mode.".to_owned(),
            );
            self.rev = self.rev.wrapping_add(1);
            return true;
        }

        let (Some(net), Some(client)) = (self.net.as_ref(), self.client.as_ref()) else {
            self.status = OnlineGeocodeStatus::Error(
                "Online geocoding is blocked in Offline Mode.".to_owned(),
            );
            self.rev = self.rev.wrapping_add(1);
            return true;
        };

        if net.is_offline() {
            self.status = OnlineGeocodeStatus::Error(
                "Online geocoding is blocked in Offline Mode.".to_owned(),
            );
            self.rev = self.rev.wrapping_add(1);
            return true;
        }

        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.active_seq = seq;
        let cancel = self.shutdown.child_token();
        self.active_cancel = Some(cancel.clone());
        self.status = OnlineGeocodeStatus::Searching {
            query: trimmed.to_owned(),
        };
        self.rev = self.rev.wrapping_add(1);

        let tx = self.tx.clone();
        let wakeup = Arc::clone(&self.wakeup);
        let query_owned = trimmed.to_owned();
        let query_for_msg = query_owned.clone();
        net.spawn_geocode(
            client.clone(),
            config,
            query_owned,
            cancel,
            move |outcome| {
                let _ = tx.send(GeocodeDoneMsg {
                    seq,
                    query: query_for_msg,
                    outcome,
                });
                (wakeup)();
            },
        );
        true
    }

    /// Poll completed background geocode responses on the UI thread, ignoring
    /// stale or superseded completions. Returns `true` when state changed.
    pub(crate) fn poll_results(&mut self) -> bool {
        let mut changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            if msg.seq != self.active_seq {
                continue;
            }
            self.active_seq = 0;
            self.active_cancel = None;
            changed = true;
            self.rev = self.rev.wrapping_add(1);

            match msg.outcome {
                Ok(items) => {
                    self.results = items.into_iter().map(result_to_suggestion).collect();
                    if self.results.is_empty() {
                        self.status = OnlineGeocodeStatus::NoResults { query: msg.query };
                    } else {
                        self.status = OnlineGeocodeStatus::Idle;
                    }
                }
                Err(GeocodeError::Cancelled) => {
                    self.results.clear();
                    self.status = OnlineGeocodeStatus::Idle;
                }
                Err(err) => {
                    self.results.clear();
                    self.status = OnlineGeocodeStatus::Error(err.to_string());
                }
            }
        }
        changed
    }

    /// Return Tier 5 online results strictly when they match the current
    /// trimmed Omnibar query (case-insensitively), preventing stale results
    /// from bleeding into a newly typed query.
    pub(crate) fn results_for_query(&self, query: &str) -> &[OmnibarSuggestion] {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return &[];
        }
        match self.last_query.as_deref() {
            Some(last) if last.eq_ignore_ascii_case(trimmed) => &self.results,
            _ => &[],
        }
    }

    /// Current observable status of the online geocoder for `query`.
    pub(crate) fn status_for_query(&self, query: &str) -> OnlineGeocodeStatus {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return OnlineGeocodeStatus::Idle;
        }
        match self.last_query.as_deref() {
            Some(last) if last.eq_ignore_ascii_case(trimmed) => self.status.clone(),
            _ => OnlineGeocodeStatus::Idle,
        }
    }

    /// Return the mandatory endpoint attribution notice for Tier 5 online
    /// results matching `query`, or `None` when no matching Tier 5 results are
    /// present.
    pub(crate) fn attribution_for_query(&self, query: &str) -> Option<&str> {
        let trimmed = query.trim();
        if trimmed.is_empty() || self.results.is_empty() {
            return None;
        }
        match self.last_query.as_deref() {
            Some(last) if last.eq_ignore_ascii_case(trimmed) => self.last_attribution.as_deref(),
            _ => None,
        }
    }

    /// Monotonic revision bumped whenever Tier 5 results or status change.
    #[cfg(test)]
    pub(crate) const fn rev(&self) -> u64 {
        self.rev
    }
}

/// Extract the lowercased bare hostname (stripping scheme, `userinfo@`,
/// `:port`, and path/query/fragment) from an HTTP(S) geocoder endpoint URL
/// without leaking credentials or query parameters.
fn extract_http_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let after_scheme = if trimmed
        .as_bytes()
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
    {
        &trimmed[8..]
    } else if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
    {
        &trimmed[7..]
    } else {
        return None;
    };
    let auth_end = after_scheme
        .find(['/', '\\', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let host_port = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };
    if host_port.is_empty() {
        return None;
    }
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']')?;
        &host_port[..=end + 1]
    } else {
        match host_port.find(':') {
            Some(colon) => &host_port[..colon],
            None => host_port,
        }
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Compute the attribution notice displayed beneath Tier 5 online geocoder
/// results for `base_url`.
pub(crate) fn geocoder_attribution_for_url(base_url: &str) -> String {
    match extract_http_host(base_url) {
        Some(host) if host == "nominatim.openstreetmap.org" => {
            "Results via Nominatim · © OpenStreetMap contributors (ODbL)".to_owned()
        }
        Some(host) => format!("Results via {host}"),
        None => "Results via online geocoder".to_owned(),
    }
}

fn result_to_suggestion(res: GeocodeResult) -> OmnibarSuggestion {
    let mut parts = res.display_name.split(',');
    let primary = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&res.display_name)
        .to_owned();
    let rest: String = parts.map(str::trim).collect::<Vec<_>>().join(", ");
    let coords = format::format_lat_lon(res.lat_deg, res.lon_deg);
    let kind_tag = res
        .place_type
        .as_deref()
        .or(res.category.as_deref())
        .unwrap_or("Place");
    let subtitle = if rest.is_empty() {
        format!("{kind_tag} · {coords}")
    } else {
        format!("{rest} · {coords}")
    };
    OmnibarSuggestion {
        tier: OmnibarTier::OnlineGeocode,
        title: primary.clone(),
        subtitle,
        target: OmnibarTarget::Coordinates {
            lat_deg: res.lat_deg,
            lon_deg: res.lon_deg,
            radius_deg: res.radius_deg,
            label: res.display_name,
        },
    }
}
