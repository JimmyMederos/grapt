//! Project client state and settled commands into one frontend update.
use super::Driver;
use crate::backend::{
    activity::{selected_activity, selected_running},
    first_prompt,
    rows::RowChanges,
    setup,
    view::{ActivityUpdate, ConnectionUpdate, TranscriptUpdate},
    Agent, Link, Update,
};
use grapt_client::{
    client::ConnectionStatus,
    wire::{SessionWireId, Spelled},
};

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
            selected_running(&self.client) || self.shells.running_in(self.client.selected());
        let streamed_tokens = self
            .client
            .view()
            .and_then(|view| view.streamed_text_bytes())
            .map(|bytes| bytes.div_ceil(4));
        let permission = self
            .client
            .permissions()
            .iter()
            .find(|ask| ask.live)
            .cloned();
        let display_status = self.display_status();
        let connection = self.connection_update();
        crate::transcript::profile::update();
        let (navigation, navigation_dropped) = self.pages.take(self.lane.paging());
        Update {
            selection: self.selection.take(),
            previews: self.family.take_previews(),
            queued: self
                .client
                .view()
                .map(|view| view.queued.clone())
                .unwrap_or_default(),
            slash: crate::slash::Catalog::from_client(&self.client),
            forms: self
                .client
                .forms()
                .iter()
                .chain(self.client.location_forms())
                .cloned()
                .collect(),
            form_location: self.client.form_location(),
            git_branch: self.git_branch.current(),
            stateengine: self.stateengine.current(),
            startup: self.startup,
            prompt_ready: first_prompt::ready(&self.client, self.startup)
                && !self.submissions.preparing(),
            transcript: TranscriptUpdate {
                reset: delta.reset,
                reconcile,
                browsing: self.client.browsing_history(),
            },
            selected,
            streamed_tokens,
            connection,
            activity: self.activity_update(running),
            completion: self
                .client
                .view()
                .and_then(|view| view.held_terminal.clone()),
            start: delta.start,
            rows: delta.rows,
            agents,
            catalog: self.client.catalog_reach(),
            permission,
            policy: self.client.preset_line(),
            bypass_permissions: self.client.bypass_permissions_on(),
            mail_attention: self.client.view().and_then(|view| view.mail_attention),
            continuity_attention: self
                .client
                .view()
                .and_then(|view| view.continuity_attention),
            status: first_prompt::notice(&self.client, &display_status),
            repository_status: self
                .directory
                .as_ref()
                .and_then(setup::Directory::notice)
                .or_else(|| self.client.repository_status())
                .map(str::to_owned),
            feedback: self.client.view().and_then(|view| view.feedback.clone()),
            failed_execution: self.client.view().and_then(|view| match &view.execution {
                grapt_client::ExecutionState::Settled {
                    execution_id,
                    outcome: grapt_client::Outcome::Failed,
                } => execution_id.clone(),
                _ => None,
            }),
            usage: grapt_client::view::status::snapshot(&self.client),
            title,
            mcp_summary: grapt_client::view::mcp_summary_lines(&self.client, 120),
            mcp_detail: grapt_client::view::mcp_detail_lines(&self.client, 120),
            patches: delta.patches,
            history_edges: self.client.history_edges(),
            navigation,
            navigation_dropped,
            model: self.client.model().cloned(),
            models: self.models.take(),
            roster: self.roster.take(),
            asks: self.client.permissions().to_vec(),
            usage_history: self.usage.take(),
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

    fn connection_update(&mut self) -> ConnectionUpdate {
        let link = Link::of(
            self.client.connection_status(),
            &self.client.peer_mut().connection().state,
        );
        ConnectionUpdate {
            connected: self.client.connection_status() == ConnectionStatus::Live,
            link,
            stream_gap: self.client.gap_recovery_pending(),
        }
    }

    fn activity_update(&self, running: bool) -> ActivityUpdate {
        ActivityUpdate {
            running,
            observed_running: selected_activity(&self.client),
            execution: self.client.view().and_then(|view| match &view.execution {
                grapt_client::ExecutionState::Running { execution_id } => {
                    Some(execution_id.clone())
                }
                _ => None,
            }),
            compacting: self
                .client
                .selected()
                .and_then(|id| self.client.observed_activity(id))
                == Some(grapt_client::client::SessionActivity::Compacting),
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
                        .find(|agent| grapt_client::wire::Spelled::spelled(&agent.id) == id)
                        .map(|agent| agent.name.clone())
                });
                let context = self.family.context(&self.client, row);
                let current = Some(&row.id) == self.client.selected();
                let displayed_status = self.family.status(&self.client, row);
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
