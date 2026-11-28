//! Bounded STAC `links[rel="next"]` pagination state, cycle guard, and
//! in-flight search cancellation tracking for [`super::StacSession`].

use std::collections::HashSet;

use veldmap_core::sync::CancelToken;
use veldmap_net::{StacNextLink, StacNextMethod};

/// Hard bound on paginated STAC page fetches per search session so a server
/// emitting infinite distinct empty-page cursors cannot loop unboundedly.
pub(super) const MAX_STAC_PAGES: usize = 50;

/// In-flight STAC async search sequence, cancellation handle, and status flags.
#[derive(Default)]
pub(super) struct SearchFlight {
    pub(super) seq: u64,
    cancel: Option<CancelToken>,
    pub(super) searching: bool,
    pub(super) loading_more: bool,
}

impl SearchFlight {
    pub(super) fn start(
        &mut self,
        shutdown: &CancelToken,
        loading_more: bool,
    ) -> (u64, CancelToken) {
        if let Some(prev) = self.cancel.take() {
            prev.cancel();
        }
        self.seq = self.seq.saturating_add(1);
        let cancel = shutdown.child_token();
        self.cancel = Some(cancel.clone());
        self.searching = true;
        self.loading_more = loading_more;
        (self.seq, cancel)
    }

    pub(super) fn cancel(&mut self) {
        if let Some(tok) = self.cancel.take() {
            tok.cancel();
        }
        self.seq = self.seq.saturating_add(1);
        self.searching = false;
        self.loading_more = false;
    }

    pub(super) fn finish(&mut self) {
        self.searching = false;
        self.loading_more = false;
        self.cancel = None;
    }
}

/// Deduplication key for a STAC `links[rel="next"]` pagination cursor.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct NextCursorKey {
    href: String,
    is_post: bool,
    body: Option<String>,
    merge: bool,
}

impl NextCursorKey {
    fn from_link(link: &StacNextLink) -> Self {
        Self {
            href: link.href.clone(),
            is_post: matches!(link.method, StacNextMethod::Post),
            body: link.body.clone(),
            merge: link.merge,
        }
    }
}

/// Bounded `links[rel="next"]` pagination state and cycle guard.
#[derive(Default)]
pub(super) struct PaginationState {
    pub(super) next_link: Option<StacNextLink>,
    visited_cursors: HashSet<NextCursorKey>,
    pages_fetched: usize,
    pub(super) truncated_at_cap: bool,
}

impl PaginationState {
    pub(super) fn first_page(next_link: Option<StacNextLink>, truncated_at_cap: bool) -> Self {
        Self {
            next_link,
            visited_cursors: HashSet::new(),
            pages_fetched: 1,
            truncated_at_cap,
        }
    }

    pub(super) fn try_take_next_link(&mut self) -> Option<StacNextLink> {
        let next_link = self.next_link.clone()?;
        if self.pages_fetched >= MAX_STAC_PAGES {
            self.next_link = None;
            return None;
        }
        if !self
            .visited_cursors
            .insert(NextCursorKey::from_link(&next_link))
        {
            self.next_link = None;
            return None;
        }
        Some(next_link)
    }

    pub(super) fn advance_page(&mut self, next_link: Option<StacNextLink>) {
        self.pages_fetched = self.pages_fetched.saturating_add(1);
        self.next_link = next_link.filter(|link| {
            self.pages_fetched < MAX_STAC_PAGES
                && !self
                    .visited_cursors
                    .contains(&NextCursorKey::from_link(link))
        });
    }
}
