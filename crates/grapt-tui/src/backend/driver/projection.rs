//! Frame pacing, row-diff tracking, and frontend update projection.
use super::Driver;
use crate::backend::{
    activity::selected_running,
    diff_labels, first_prompt,
    rows::{RowChanges, RowSync},
    view::{
        ActivityUpdate, CatalogUpdate, ConnectionUpdate, PermissionsUpdate, TranscriptUpdate,
        UsageUpdate, WorkspaceUpdate,
    },
    Agent, CommandId, Update,
};
use crate::bridge::Bridge;
use grapt_client::{
    wire::{SessionWireId, Spelled},
    Client,
};
use std::time::Duration;
use tokio::time::Instant;

/// Tracks published frame pacing, selection acknowledgement, reconciliation
/// generation, and incremental transcript row diffs.
pub(super) struct Projection {
    previous: Option<SessionWireId>,
    pub(super) selection: Option<CommandId>,
    row_sync: RowSync,
    reconciliations: (usize, u64),
    published: Instant,
    dirty: bool,
}

impl Projection {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            previous: None,
            selection: None,
            row_sync: RowSync::default(),
            reconciliations: (0, 0),
            published: now - crate::FRAME_INTERVAL,
            dirty: true,
        }
    }

    pub(super) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub(super) fn mark_if(&mut self, changed: bool) {
        self.dirty |= changed;
    }

    pub(super) fn due(&self, handoff_vacant: bool) -> bool {
        self.dirty && self.published.elapsed() >= crate::FRAME_INTERVAL && handoff_vacant
    }

    pub(super) fn paint_wait(&self, handoff_vacant: bool) -> Option<Duration> {
        (self.dirty && handoff_vacant)
            .then(|| crate::FRAME_INTERVAL.saturating_sub(self.published.elapsed()))
    }

    pub(super) fn prepare_frame(
        &mut self,
        client: &Client<Bridge>,
    ) -> (Option<SessionWireId>, bool, RowChanges) {
        let generation = (
            if client.browsing_history() {
                0
            } else {
                client.diagnostics().reconciliations
            },
            client.history_revision(),
        );
        let selected = client.selected().cloned();
        let reconcile = self.selection.is_none()
            && self.previous == selected
            && generation.1 == self.reconciliations.1
            && generation.0 != self.reconciliations.0;
        let reset = self.selection.is_some()
            || self.previous != selected
            || generation != self.reconciliations;
        let rows = client
            .display_view()
            .map(|view| view.slices.as_slice())
            .unwrap_or_default();
        let mut delta = self.row_sync.diff(rows, reset);
        diff_labels::relative(
            delta
                .rows
                .iter_mut()
                .chain(delta.patches.iter_mut().map(|(_, row)| row)),
            client.project(),
            client.form_location().as_ref(),
        );
        self.previous = selected.clone();
        self.reconciliations = generation;
        (selected, reconcile, delta)
    }

    pub(super) fn take_selection(&mut self) -> Option<CommandId> {
        self.selection.take()
    }

    pub(super) fn mark_published(&mut self, now: Instant) {
        self.published = now;
        self.dirty = false;
    }
}

impl Driver<'_> {
    pub(super) fn snapshot(
        &mut self,
        selected: Option<SessionWireId>,
        reconcile: bool,
        delta: RowChanges,
    ) -> Update {
        let agents = self.session_rows();
        let title = self.session_title(selected.as_ref());
        // A `!command` reads as running, so a stop key reaches its process.
        let running =
            selected_running(&self.client) || self.work.running_in(self.client.selected());
        let display_status = self.display_status();
        let connection = ConnectionUpdate::from_client(&mut self.client);
        crate::transcript::profile::update();
        let (navigation, navigation_dropped) = self.pages.take(self.dispatch.lane.paging());
        let readiness = self.launch.readiness();
        let transcript = TranscriptUpdate::from_delta(
            &self.client,
            reconcile,
            delta,
            navigation,
            navigation_dropped,
        );
        let activity = ActivityUpdate::from_client(&self.client, running);
        let permissions = PermissionsUpdate::from_client(&self.client);
        let workspace = WorkspaceUpdate::from_client(
            &self.client,
            self.workspace.branch(),
            self.workspace.stateengine_snapshot(),
            self.launch.directory_notice(),
        );
        let catalog = CatalogUpdate::from_client(
            &self.client,
            agents,
            self.catalog.take_models(),
            self.catalog.take_roster(),
        );
        let usage = UsageUpdate::from_client(&self.client, self.catalog.take_usage());
        Update {
            selection: self.projection.take_selection(),
            selected,
            title,
            queued: self
                .client
                .view()
                .map(|view| view.queued.clone())
                .unwrap_or_default(),
            previews: self.polls.take_previews(),
            startup: readiness,
            prompt_ready: first_prompt::ready(&self.client, readiness)
                && !self.work.submissions.preparing(),
            status: first_prompt::notice(&self.client, &display_status),
            connection,
            transcript,
            activity,
            permissions,
            workspace,
            catalog,
            usage,
            outcomes: self.ledger.take(),
        }
    }

    fn session_title(&self, selected: Option<&SessionWireId>) -> String {
        self.client
            .sessions()
            .iter()
            .find(|row| Some(&row.id) == selected)
            .map(|row| row.title.clone())
            .unwrap_or_else(|| {
                selected
                    .map(|id| id.spelled().to_owned())
                    .unwrap_or_else(|| "New session".into())
            })
    }

    fn display_status(&mut self) -> String {
        if let Some(reason) = self.client.peer_mut().refusal() {
            return if self.launch.awaiting_retry() {
                format!("Disconnected ({reason}). Ctrl+O retries startup.")
            } else {
                format!("Disconnected ({reason}). Draft kept.")
            };
        }
        if self.status == "Connected" {
            self.client
                .peer_mut()
                .read_health
                .message()
                .unwrap_or_else(|| self.status.clone())
        } else {
            self.status.clone()
        }
    }

    fn session_rows(&self) -> Vec<Agent> {
        self.client
            .sessions()
            .iter()
            .map(|row| {
                let display_name = row.detail.agent.as_deref().and_then(|id| {
                    self.client
                        .agents()
                        .iter()
                        .find(|agent| Spelled::spelled(&agent.id) == id)
                        .map(|agent| agent.name.clone())
                });
                let context = self.polls.family().context(&self.client, row);
                let current = Some(&row.id) == self.client.selected();
                let displayed_status = self.polls.family().status(&self.client, row);
                let mut row = row.clone();
                if let Some(name) = &display_name {
                    row.detail.agent = Some(name.clone());
                }
                Agent {
                    context,
                    current,
                    row,
                    status: displayed_status,
                    display_name,
                }
            })
            .collect()
    }
}
