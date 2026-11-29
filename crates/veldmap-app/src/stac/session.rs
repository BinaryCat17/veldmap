//! STAC async search & `links[rel="next"]` pagination orchestration
//! (`StacSession`) and Pass-2 footprint/highlight overlay caches.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use veldmap_core::geo::GeoJsonGeometry;
use veldmap_core::sync::{CancelToken, Wakeup};
use veldmap_net::{
    MAX_STAC_PAGINATED_ITEMS, NetContext, StacAuth, StacCatalogConfig, StacClient, StacItem,
    StacNextLink, StacSearchQuery, StacSearchResult,
};

use crate::render::{DrawVectorId, DrawVectorLayer};
use crate::storage::settings::StacSettings;

use super::aoi::{AoiState, VectorOverlayStyle, build_vector_layer};
use super::pagination::{PaginationState, SearchFlight};
use super::timeline::{StacTimelineGroupView, build_timeline_groups};
use super::types::{StacProfileView, StacSearchRequest};
use super::views::{
    build_item_view, builtin_sample_recipe_views, builtin_sample_scene_views, item_geometry,
};
use super::{StacItemView, StacViewSnapshot};

/// Default visual styles (sRGB RGB + linear alpha) for STAC overlays on globe.
const STAC_FOOTPRINT_STYLE: VectorOverlayStyle = VectorOverlayStyle {
    fill_color: [0.22, 0.62, 0.96, 0.08],
    line_color: [0.35, 0.78, 1.0, 0.85],
    stroke_width_px: 1.8,
    hatch_spacing_px: 0.0,
};
const STAC_HIGHLIGHT_STYLE: VectorOverlayStyle = VectorOverlayStyle {
    fill_color: [1.0, 0.72, 0.14, 0.24],
    line_color: [1.0, 0.86, 0.24, 0.98],
    stroke_width_px: 3.0,
    hatch_spacing_px: 10.0,
};

struct SearchDoneMsg {
    seq: u64,
    append: bool,
    uses_custom_auth: bool,
    catalog: Option<StacCatalogConfig>,
    query: Option<StacSearchQuery>,
    outcome: Result<StacSearchResult, String>,
}

/// Cohesive state for the currently loaded STAC search result set, keeping
/// items, catalog/auth provenance, pagination cursors, selection, and Pass-2
/// vector caches atomically synchronized on search replace or clear.
struct ActiveSearchResults {
    result: StacSearchResult,
    catalog: StacCatalogConfig,
    query: StacSearchQuery,
    uses_custom_auth: bool,
    pagination: PaginationState,
    item_views: Vec<StacItemView>,
    timeline_groups: Vec<StacTimelineGroupView>,
    selected_idx: Option<usize>,
    hovered_idx: Option<usize>,
    footprints_draw: Option<DrawVectorLayer>,
    highlight_draw: Option<DrawVectorLayer>,
}

impl ActiveSearchResults {
    fn rebuild_footprints(&mut self, rev: u64) {
        let geoms: Vec<GeoJsonGeometry> =
            self.result.items.iter().filter_map(item_geometry).collect();
        self.footprints_draw = build_vector_layer(
            DrawVectorId::StacFootprints,
            rev,
            geoms,
            STAC_FOOTPRINT_STYLE,
        );
    }

    fn rebuild_highlight(&mut self, rev: u64) {
        let active_idx = self.hovered_idx.or(self.selected_idx);
        let geom = active_idx
            .and_then(|idx| self.result.items.get(idx))
            .and_then(item_geometry);
        self.highlight_draw = geom.and_then(|g| {
            build_vector_layer(
                DrawVectorId::StacHighlight,
                rev,
                vec![g],
                STAC_HIGHLIGHT_STYLE,
            )
        });
    }
}

enum SearchTaskKind {
    Initial {
        catalog: StacCatalogConfig,
        query: StacSearchQuery,
    },
    NextPage {
        catalog: StacCatalogConfig,
        prev_query: StacSearchQuery,
        next_link: StacNextLink,
    },
}

/// Domain controller for STAC catalog search, bounded pagination, AOI
/// management, and globe scene footprint overlays.
pub(crate) struct StacSession {
    net: Option<Arc<NetContext>>,
    wakeup: Wakeup,
    shutdown: CancelToken,
    tx: Sender<SearchDoneMsg>,
    rx: Receiver<SearchDoneMsg>,
    flight: SearchFlight,
    aoi: AoiState,
    active: Option<ActiveSearchResults>,
    last_error: Option<String>,
    rev: u64,
}

impl StacSession {
    pub(crate) fn new(net: Option<Arc<NetContext>>, wakeup: Wakeup, shutdown: CancelToken) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            net,
            wakeup,
            shutdown,
            tx,
            rx,
            flight: SearchFlight::default(),
            aoi: AoiState::default(),
            active: None,
            last_error: None,
            rev: 1,
        }
    }

    /// Attach a lazily constructed [`NetContext`] when transitioning from
    /// startup runtime Offline Mode to Online Mode.
    pub(crate) fn attach_net(&mut self, net: Arc<NetContext>) {
        self.net = Some(net);
    }

    fn online_net(&self) -> Result<Arc<NetContext>, String> {
        let Some(net) = self.net.clone() else {
            return Err(
                "Offline Mode is enabled. Switch online to search STAC catalogs.".to_owned(),
            );
        };
        if net.is_offline() {
            return Err(
                "Offline Mode is enabled. Switch online to search STAC catalogs.".to_owned(),
            );
        }
        Ok(net)
    }

    fn bump_rev(&mut self) -> u64 {
        self.rev = self.rev.wrapping_add(1);
        self.rev
    }

    /// Monotonic revision incremented only when visual Pass-2 overlays change
    /// (AOI, preview, footprints, or highlight), never on UI-only error text.
    pub(crate) const fn rev(&self) -> u64 {
        self.rev
    }

    /// Borrow a read-only snapshot for the Cloud / STAC UI tab.
    pub(crate) fn view_snapshot(&self, stac_settings: &StacSettings) -> StacViewSnapshot<'_> {
        let (
            reached_page_cap,
            can_load_more,
            matched,
            selected_idx,
            hovered_idx,
            items,
            timeline_groups,
        ) = match &self.active {
            Some(active) => {
                let count = active.result.items.len();
                let reached_cap = count >= MAX_STAC_PAGINATED_ITEMS
                    && (active.pagination.next_link.is_some()
                        || active.pagination.truncated_at_cap);
                let can_more = active.pagination.next_link.is_some()
                    && !self.flight.searching
                    && count < MAX_STAC_PAGINATED_ITEMS;
                (
                    reached_cap,
                    can_more,
                    active.result.matched,
                    active.selected_idx,
                    active.hovered_idx,
                    active.item_views.as_slice(),
                    active.timeline_groups.as_slice(),
                )
            }
            None => (false, false, None, None, None, &[][..], &[][..]),
        };
        let custom_profiles = stac_settings
            .profiles
            .iter()
            .enumerate()
            .map(|(index, p)| StacProfileView {
                index,
                name: p.name.clone(),
                default_collection: p.collection.clone(),
                configured: p.is_configured(),
            })
            .collect();
        StacViewSnapshot {
            is_searching: self.flight.searching,
            is_loading_more: self.flight.loading_more,
            can_load_more,
            reached_page_cap,
            has_aoi: self.aoi.has_geometry(),
            aoi_bbox: self.aoi.bbox(),
            aoi_label: self.aoi.label(),
            last_error: self.last_error.as_deref(),
            matched,
            selected_idx,
            hovered_idx,
            items,
            timeline_groups,
            sample_scenes: builtin_sample_scene_views(),
            sample_recipes: builtin_sample_recipe_views(),
            custom_profiles,
        }
    }

    pub(super) fn uses_custom_auth(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.uses_custom_auth)
    }

    pub(super) fn search_auth_context(&self) -> (bool, Option<&str>, Option<&StacAuth>) {
        let uses_custom_auth = self.uses_custom_auth();
        let catalog_endpoint = self.active.as_ref().map(|a| a.catalog.endpoint.as_str());
        let result_auth = self
            .active
            .as_ref()
            .and_then(|a| a.uses_custom_auth.then_some(&a.catalog.auth));
        (uses_custom_auth, catalog_endpoint, result_auth)
    }

    pub(super) fn active_items_and_views(&self) -> (&[StacItem], &[StacItemView]) {
        self.active.as_ref().map_or((&[], &[]), |a| {
            (a.result.items.as_slice(), a.item_views.as_slice())
        })
    }

    /// Record a STAC/Cloud error as the single source of truth without bumping
    /// [`Self::rev`] so UI-only errors never rebuild `DrawSnapshot`.
    pub(crate) fn set_error(&mut self, msg: String) {
        self.last_error = Some(msg);
    }

    /// Clear the active STAC/Cloud error without bumping [`Self::rev`].
    pub(crate) fn clear_error(&mut self) {
        self.last_error = None;
    }

    pub(crate) fn export_aoi_geojson(&self) -> Option<String> {
        self.aoi.export_geojson()
    }

    pub(crate) fn export_aoi_wkt(&self) -> Option<String> {
        self.aoi.export_wkt()
    }

    pub(crate) fn set_aoi_bbox(&mut self, bbox: [f64; 4], label: String) -> bool {
        let rev = self.rev.wrapping_add(1);
        if !self.aoi.set_bbox(bbox, label, rev) {
            return false;
        }
        self.rev = rev;
        true
    }

    pub(crate) fn set_aoi_geometry(&mut self, geometry: GeoJsonGeometry, label: String) {
        let rev = self.bump_rev();
        self.aoi.set_geometry(geometry, label, rev);
    }

    /// Update the live drag preview rectangle without overwriting any existing
    /// committed AOI until the drag finishes.
    pub(crate) fn set_aoi_preview_bbox(&mut self, bbox: [f64; 4]) -> bool {
        let rev = self.rev.wrapping_add(1);
        if !self.aoi.set_preview_bbox(bbox, rev) {
            return false;
        }
        self.rev = rev;
        true
    }

    /// Clear any active AOI drag preview, restoring the committed AOI overlay.
    pub(crate) fn clear_aoi_preview(&mut self) -> bool {
        if !self.aoi.clear_preview() {
            return false;
        }
        self.bump_rev();
        true
    }

    pub(crate) fn clear_aoi(&mut self) -> bool {
        if !self.aoi.clear() {
            return false;
        }
        self.bump_rev();
        true
    }

    fn set_active_index(&mut self, idx: Option<usize>, is_hover: bool) -> bool {
        let Some(active) = &mut self.active else {
            return false;
        };
        let clamped = idx.filter(|&i| i < active.result.items.len());
        let slot = if is_hover {
            &mut active.hovered_idx
        } else {
            &mut active.selected_idx
        };
        if *slot == clamped {
            return false;
        }
        let prev_active = active.hovered_idx.or(active.selected_idx);
        if is_hover {
            active.hovered_idx = clamped;
        } else {
            active.selected_idx = clamped;
        }
        if active.hovered_idx.or(active.selected_idx) != prev_active {
            let rev = self.rev.wrapping_add(1);
            self.rev = rev;
            active.rebuild_highlight(rev);
        }
        true
    }

    pub(crate) fn set_selected(&mut self, idx: Option<usize>) -> bool {
        self.set_active_index(idx, false)
    }

    pub(crate) fn set_hovered(&mut self, idx: Option<usize>) -> bool {
        self.set_active_index(idx, true)
    }

    pub(crate) fn clear_results(&mut self) -> bool {
        let had_active = self.active.is_some();
        let had_error = self.last_error.is_some();
        if !had_active && !had_error {
            return false;
        }
        self.active = None;
        self.last_error = None;
        if had_active {
            self.bump_rev();
        }
        true
    }

    fn spawn_search_task(
        &mut self,
        net: Arc<NetContext>,
        uses_custom_auth: bool,
        task: SearchTaskKind,
    ) {
        let append = matches!(task, SearchTaskKind::NextPage { .. });
        let (seq, cancel) = self.flight.start(&self.shutdown, append);
        self.last_error = None;

        let tx = self.tx.clone();
        let wakeup = Arc::clone(&self.wakeup);
        let client = StacClient::new(Arc::clone(&net));
        let handle = net.handle().clone();
        handle.spawn(async move {
            let (raw_outcome, catalog_for_msg, query_for_msg) = match task {
                SearchTaskKind::Initial { catalog, query } => {
                    let res = client.search_async(&catalog, &query, &cancel).await;
                    (res, Some(catalog), Some(query))
                }
                SearchTaskKind::NextPage {
                    catalog,
                    prev_query,
                    next_link,
                } => {
                    let res = client
                        .search_next_async(&catalog, &prev_query, &next_link, &cancel)
                        .await;
                    (res, None, None)
                }
            };
            let outcome = match raw_outcome {
                Ok(res) => Ok(res),
                Err(err) if err.is_cancelled() => return,
                Err(err) => Err(err.to_string()),
            };
            if !cancel.is_cancelled() {
                let _ = tx.send(SearchDoneMsg {
                    seq,
                    append,
                    uses_custom_auth,
                    catalog: catalog_for_msg,
                    query: query_for_msg,
                    outcome,
                });
                (wakeup)();
            }
        });
    }

    /// Launch an asynchronous STAC `/search` query from `request` and the
    /// session's current AOI, cancelling any prior in-flight search immediately.
    pub(crate) fn begin_search(
        &mut self,
        request: &StacSearchRequest,
        stac_settings: &StacSettings,
    ) -> Result<(), String> {
        let net = self.online_net()?;
        let catalog = request
            .preset
            .to_catalog_config(&request.collection_override, stac_settings)?;
        let uses_custom_auth = request.preset.is_custom();
        let query = request.preset.build_search_query(&self.aoi, request);
        self.spawn_search_task(
            net,
            uses_custom_auth,
            SearchTaskKind::Initial { catalog, query },
        );
        Ok(())
    }

    /// Follow the current result's `links[rel="next"]` pagination link,
    /// appending up to [`MAX_STAC_PAGINATED_ITEMS`] cumulative items.
    pub(crate) fn begin_load_more(&mut self) -> Result<(), String> {
        if self.flight.searching {
            return Ok(());
        }
        if self.active_items_and_views().0.len() >= MAX_STAC_PAGINATED_ITEMS {
            return Ok(());
        }
        let net = self.online_net()?;
        let Some(active) = &mut self.active else {
            return Err("no active STAC search context to paginate".to_owned());
        };
        let Some(next_link) = active.pagination.try_take_next_link() else {
            return Ok(());
        };
        let catalog = active.catalog.clone();
        let prev_query = active.query.clone();
        let uses_custom_auth = active.uses_custom_auth;
        self.spawn_search_task(
            net,
            uses_custom_auth,
            SearchTaskKind::NextPage {
                catalog,
                prev_query,
                next_link,
            },
        );
        Ok(())
    }

    /// Cancel any in-flight STAC search and invalidate its sequence number so
    /// an already-queued response can never overwrite session state.
    pub(crate) fn cancel(&mut self) {
        self.flight.cancel();
        self.last_error = None;
    }

    /// Drain completed STAC search responses, rebuilding cached UI views and
    /// globe footprint meshes when results arrive. Returns `true` if scene
    /// overlays or UI state changed.
    pub(crate) fn poll_results(&mut self) -> bool {
        let mut changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            if msg.seq != self.flight.seq {
                continue;
            }
            self.flight.finish();
            changed = true;
            match msg.outcome {
                Ok(mut result) => {
                    self.last_error = None;
                    let next_link = result.next_link.take();
                    if msg.append {
                        let fp_rev = self.rev.wrapping_add(1);
                        let hi_rev = fp_rev.wrapping_add(1);
                        if let Some(active) = &mut self.active {
                            if let Some(m) = result.matched {
                                active.result.matched = Some(m);
                            }
                            for item in result.items {
                                if !active.result.items.iter().any(|e| e.id == item.id) {
                                    if active.result.items.len() >= MAX_STAC_PAGINATED_ITEMS {
                                        active.pagination.truncated_at_cap = true;
                                        break;
                                    }
                                    active.item_views.push(build_item_view(&item));
                                    active.result.items.push(item);
                                }
                            }
                            active.pagination.advance_page(next_link);
                            if active.selected_idx.is_none() && !active.result.items.is_empty() {
                                active.selected_idx = Some(0);
                            }
                            active.timeline_groups =
                                build_timeline_groups(&active.result.items, &active.item_views);
                            self.rev = hi_rev;
                            active.rebuild_footprints(fp_rev);
                            active.rebuild_highlight(hi_rev);
                        }
                    } else if let (Some(catalog), Some(query)) = (msg.catalog, msg.query) {
                        let truncated = result.items.len() > MAX_STAC_PAGINATED_ITEMS;
                        result.items.truncate(MAX_STAC_PAGINATED_ITEMS);
                        let selected_idx = (!result.items.is_empty()).then_some(0);
                        let item_views: Vec<StacItemView> =
                            result.items.iter().map(build_item_view).collect();
                        let timeline_groups = build_timeline_groups(&result.items, &item_views);
                        let fp_rev = self.bump_rev();
                        let hi_rev = self.bump_rev();
                        let mut active = ActiveSearchResults {
                            result,
                            catalog,
                            query,
                            uses_custom_auth: msg.uses_custom_auth,
                            pagination: PaginationState::first_page(next_link, truncated),
                            item_views,
                            timeline_groups,
                            selected_idx,
                            hovered_idx: None,
                            footprints_draw: None,
                            highlight_draw: None,
                        };
                        active.rebuild_footprints(fp_rev);
                        active.rebuild_highlight(hi_rev);
                        self.active = Some(active);
                    }
                }
                Err(err) => {
                    self.last_error = Some(err);
                }
            }
        }
        changed
    }

    /// Append cached STAC scene footprint, highlight, and AOI (or live drag
    /// preview) overlays into `out` in painter's order.
    pub(crate) fn push_draw_layers(&self, out: &mut Vec<DrawVectorLayer>) {
        if let Some(active) = &self.active {
            if let Some(fp) = &active.footprints_draw {
                out.push(fp.clone());
            }
            if let Some(hi) = &active.highlight_draw {
                out.push(hi.clone());
            }
        }
        if let Some(aoi) = self.aoi.draw_layer() {
            out.push(aoi.clone());
        }
    }
}

#[cfg(test)]
impl StacSession {
    pub(crate) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub(crate) const fn aoi_bbox(&self) -> Option<[f64; 4]> {
        self.aoi.bbox()
    }

    pub(super) fn matched(&self) -> Option<u64> {
        self.active.as_ref().and_then(|a| a.result.matched)
    }

    pub(super) fn seed_queued_search_for_test(
        &mut self,
        seq: u64,
        catalog_endpoint: &str,
        result: StacSearchResult,
    ) {
        self.flight.seq = seq;
        self.flight.searching = true;
        self.flight.loading_more = false;
        let _ = self.tx.send(SearchDoneMsg {
            seq,
            append: false,
            uses_custom_auth: false,
            catalog: Some(StacCatalogConfig {
                endpoint: catalog_endpoint.to_owned(),
                collection: String::new(),
                auth: StacAuth::None,
            }),
            query: Some(StacSearchQuery::default()),
            outcome: Ok(result),
        });
    }

    pub(super) fn set_result_auth_context_for_test(
        &mut self,
        uses_custom_auth: bool,
        catalog_endpoint: Option<&str>,
        auth: StacAuth,
    ) {
        match catalog_endpoint {
            Some(endpoint) => {
                self.active = Some(ActiveSearchResults {
                    result: StacSearchResult {
                        items: Vec::new(),
                        matched: None,
                        next_link: None,
                    },
                    catalog: StacCatalogConfig {
                        endpoint: endpoint.to_owned(),
                        collection: String::new(),
                        auth,
                    },
                    query: StacSearchQuery::default(),
                    uses_custom_auth,
                    pagination: PaginationState::default(),
                    item_views: Vec::new(),
                    timeline_groups: Vec::new(),
                    selected_idx: None,
                    hovered_idx: None,
                    footprints_draw: None,
                    highlight_draw: None,
                });
            }
            None => {
                self.active = None;
            }
        }
    }
}
