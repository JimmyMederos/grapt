//! Session catalog, bounded LRU view cache, per-session observations, and paging window.

use super::{activity, observation, paged_history, CatalogReach, SessionSummary};
use crate::projection::SessionView;
use crate::wire::SessionWireId;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// How many installed views a client keeps. Each holds a whole bounded
/// transcript, so a long run that visits many sessions keeps only the most
/// recent; a session whose view was let go reconciles again when selected.
pub(super) const RETAINED_VIEWS: usize = 8;

/// Retained session summaries, bounded projection views, and per-session observations.
#[derive(Debug)]
pub(super) struct SessionStore {
    pub(super) views: BTreeMap<SessionWireId, SessionView>,
    view_order: VecDeque<SessionWireId>,
    pub(super) sessions: Vec<SessionSummary>,
    pub(super) catalog_reach: CatalogReach,
    pub(super) activity: BTreeMap<SessionWireId, activity::Observation>,
    pub(super) observations: BTreeMap<SessionWireId, observation::Presented>,
    /// Sessions waiting for a command they left running, as last told.
    pub(super) waiting: BTreeSet<SessionWireId>,
    pub(super) history_window: Option<paged_history::Window>,
}

impl Default for SessionStore {
    fn default() -> Self {
        Self {
            views: BTreeMap::new(),
            view_order: VecDeque::new(),
            sessions: Vec::new(),
            catalog_reach: CatalogReach::Read,
            activity: BTreeMap::new(),
            observations: BTreeMap::new(),
            waiting: BTreeSet::new(),
            history_window: None,
        }
    }
}

impl SessionStore {
    /// Record `installed` as the most recent view and evict the least recent
    /// beyond [`RETAINED_VIEWS`], never evicting `selected`. Returns evicted ids
    /// so the caller can forget their durable cursors.
    pub(super) fn retain_recent_views(
        &mut self,
        installed: &SessionWireId,
        selected: Option<&SessionWireId>,
    ) -> Vec<SessionWireId> {
        self.view_order.retain(|session| session != installed);
        self.view_order.push_back(installed.clone());
        let mut evicted = Vec::new();
        while self.view_order.len() > RETAINED_VIEWS {
            let Some(index) = self
                .view_order
                .iter()
                .position(|session| selected != Some(session))
            else {
                break;
            };
            if let Some(dropped) = self.view_order.remove(index) {
                self.views.remove(&dropped);
                evicted.push(dropped);
            }
        }
        evicted
    }

    /// Retire all cached rows, views, and observations for a deleted session.
    pub(super) fn forget(&mut self, session: &SessionWireId) {
        self.sessions.retain(|row| &row.id != session);
        self.views.remove(session);
        self.view_order.retain(|held| held != session);
        self.activity.remove(session);
        self.observations.remove(session);
        self.waiting.remove(session);
    }

    /// Move `summary` to the front of the session list and enforce `max_retained`.
    pub(super) fn upsert_front(&mut self, summary: SessionSummary, max_retained: usize) {
        self.sessions.retain(|row| row.id != summary.id);
        if max_retained == 0 {
            self.sessions.clear();
            return;
        }
        self.sessions.truncate(max_retained - 1);
        self.sessions.insert(0, summary);
    }

    #[cfg(test)]
    pub(super) fn view_order(&self) -> &VecDeque<SessionWireId> {
        &self.view_order
    }
}
