//! What one view carries to the UI, including every command result settled
//! since the view before it. Results accumulate in order and are never
//! overwritten while a view waits in the hand-off.
use super::{
    activity::selected_activity, commands, rows::RowChanges, stateengine::StateEngineSnapshot,
    Agent, CommandId, Link, Preview,
};
use crate::bridge::Bridge;
use grapt_client::{
    client::{ConnectionStatus, HistoryMove},
    wire::{
        AgentRow, ExecutionWireId, FormLocation, FormRow, MessageWireId, ModelRow, SessionWireId,
    },
    Client, ExecutionState, PermissionAsk, SharedSlice,
};

/// One backend snapshot handed off to the terminal loop.
#[derive(Debug)]
pub struct Update {
    /// The Select command this view answers, when it answers one.
    pub selection: Option<CommandId>,
    pub selected: Option<SessionWireId>,
    pub title: String,
    pub queued: grapt_client::wire::QueuedInputPreview,
    pub previews: Vec<Preview>,
    pub startup: crate::launch::Readiness,
    pub prompt_ready: bool,
    pub status: String,
    pub connection: ConnectionUpdate,
    pub transcript: TranscriptUpdate,
    pub activity: ActivityUpdate,
    pub permissions: PermissionsUpdate,
    pub workspace: WorkspaceUpdate,
    pub catalog: CatalogUpdate,
    pub usage: UsageUpdate,
    /// Every command result settled since the last view, in order.
    pub outcomes: Vec<Settled>,
}

/// Transcript slice delta, row patches, and history navigation state.
#[derive(Debug)]
pub struct TranscriptUpdate {
    pub reset: bool,
    pub reconcile: bool,
    pub browsing: bool,
    /// The live conversation's newest reply, while an older page is shown.
    pub live_reply: Vec<SharedSlice>,
    pub start: usize,
    pub rows: Vec<SharedSlice>,
    pub patches: Vec<(usize, SharedSlice)>,
    pub history_edges: (bool, bool),
    /// Every page move that ran, in order, each with the command that asked
    /// for it: a later move never hides the one a pending request waits on.
    pub navigation: Vec<(CommandId, HistoryMove, bool)>,
    /// Commands that could have moved the page, discarded by a quit: each
    /// settles its request without moving the view.
    pub navigation_dropped: Vec<CommandId>,
}

impl TranscriptUpdate {
    pub(super) fn from_delta(
        client: &Client<Bridge>,
        reconcile: bool,
        delta: RowChanges,
        navigation: Vec<(CommandId, HistoryMove, bool)>,
        navigation_dropped: Vec<CommandId>,
    ) -> Self {
        Self {
            reset: delta.reset,
            reconcile,
            browsing: client.browsing_history(),
            live_reply: client
                .view()
                .filter(|_| client.browsing_history())
                .map(|view| crate::transcript::view::last_reply_rows(&view.slices).to_vec())
                .unwrap_or_default(),
            start: delta.start,
            rows: delta.rows,
            patches: delta.patches,
            history_edges: client.history_edges(),
            navigation,
            navigation_dropped,
        }
    }

    /// Take the window tuple expected by `Ui::transcript_update`.
    pub fn take_window(&mut self) -> (bool, usize, Vec<SharedSlice>, bool) {
        (
            self.reset,
            self.start,
            std::mem::take(&mut self.rows),
            self.reconcile,
        )
    }
}

/// Selected Session execution activity, streaming progress, feedback, and settlement.
#[derive(Debug)]
pub struct ActivityUpdate {
    pub running: bool,
    /// No turn runs, but a command the last one left running does.
    pub waits_for_command: bool,
    /// Unknown activity must not turn into a completion notification.
    pub observed_running: Option<bool>,
    /// The selected Session's running execution, which a stop key aims at.
    pub execution: Option<ExecutionWireId>,
    pub compacting: bool,
    pub streamed_tokens: Option<usize>,
    pub completion: Option<(MessageWireId, grapt_client::Outcome)>,
    pub failed_execution: Option<ExecutionWireId>,
    pub feedback: Option<grapt_client::projection::feedback::Feedback>,
}

impl ActivityUpdate {
    pub(super) fn from_client(client: &Client<Bridge>, running: bool) -> Self {
        let view = client.view();
        Self {
            running,
            waits_for_command: !running
                && client
                    .selected()
                    .is_some_and(|id| client.waits_for_command(id)),
            observed_running: selected_activity(client),
            execution: view.and_then(|view| match &view.execution {
                ExecutionState::Running { execution_id } => Some(execution_id.clone()),
                _ => None,
            }),
            compacting: client
                .selected()
                .and_then(|id| client.observed_activity(id))
                == Some(grapt_client::client::SessionActivity::Compacting),
            streamed_tokens: view
                .and_then(|view| view.streamed_text_bytes())
                .map(|bytes| bytes.div_ceil(4)),
            completion: view.and_then(|view| view.held_terminal.clone()),
            failed_execution: view.and_then(|view| match &view.execution {
                ExecutionState::Settled {
                    execution_id,
                    outcome: grapt_client::Outcome::Failed,
                } => execution_id.clone(),
                _ => None,
            }),
            feedback: view.and_then(|view| view.feedback.clone()),
        }
    }

    #[cfg(test)]
    pub fn turn_settled(&self) -> bool {
        self.completion.is_some() && self.observed_running == Some(false)
    }
}

/// Event stream and service link state.
#[derive(Debug)]
pub struct ConnectionUpdate {
    pub connected: bool,
    pub link: Link,
    /// The client raised a live-event gap that its durable baseline has yet to heal.
    pub stream_gap: bool,
}

impl ConnectionUpdate {
    pub(super) fn from_client(client: &mut Client<Bridge>) -> Self {
        let status = client.connection_status();
        let link = Link::of(status, &client.peer_mut().connection().state);
        Self {
            connected: status == ConnectionStatus::Live,
            link,
            stream_gap: client.gap_recovery_pending(),
        }
    }
}

/// Live permission ask, all held asks across helpers, and active policy.
#[derive(Debug)]
pub struct PermissionsUpdate {
    pub active: Option<PermissionAsk>,
    /// Every permission ask the client holds, across helpers.
    pub asks: Vec<PermissionAsk>,
    pub policy: Option<String>,
    pub bypass: bool,
}

impl PermissionsUpdate {
    pub(super) fn from_client(client: &Client<Bridge>) -> Self {
        let asks = client.permissions().to_vec();
        let active = asks.iter().find(|ask| ask.live).cloned();
        Self {
            active,
            asks,
            policy: client.preset_line(),
            bypass: client.bypass_permissions_on(),
        }
    }
}

/// Active workspace location, forms, git/repository status, stateengine, and attention badges.
#[derive(Debug)]
pub struct WorkspaceUpdate {
    pub form_location: Option<FormLocation>,
    pub forms: Vec<FormRow>,
    pub git_branch: Option<String>,
    pub repository_status: Option<String>,
    pub stateengine: StateEngineSnapshot,
    pub mail_attention: Option<grapt_api::wire::MailAttentionInfo>,
    pub continuity_attention: Option<grapt_api::wire::ContinuityAttentionInfo>,
}

impl WorkspaceUpdate {
    pub(super) fn from_client(
        client: &Client<Bridge>,
        git_branch: Option<String>,
        stateengine: StateEngineSnapshot,
        directory_notice: Option<&str>,
    ) -> Self {
        let view = client.view();
        Self {
            form_location: client.form_location(),
            forms: client
                .forms()
                .iter()
                .chain(client.location_forms())
                .cloned()
                .collect(),
            git_branch,
            repository_status: directory_notice
                .or_else(|| client.repository_status())
                .map(str::to_owned),
            stateengine,
            mail_attention: view.and_then(|view| view.mail_attention),
            continuity_attention: view.and_then(|view| view.continuity_attention),
        }
    }

    pub fn directory(&self) -> Option<&str> {
        self.form_location
            .as_ref()
            .map(|location| location.directory.as_str())
    }
}

/// Session roster, model/agent/slash catalogs, and MCP summary/detail lines.
#[derive(Debug)]
pub struct CatalogUpdate {
    pub agents: Vec<Agent>,
    /// Whether the last session-list read could list anything.
    pub reach: grapt_client::CatalogReach,
    pub slash: crate::slash::Catalog,
    pub model: Option<ModelRow>,
    pub models: Option<Vec<ModelRow>>,
    pub roster: Option<Vec<AgentRow>>,
    pub mcp_summary: Vec<String>,
    pub mcp_detail: Vec<String>,
}

impl CatalogUpdate {
    pub(super) fn from_client(
        client: &Client<Bridge>,
        agents: Vec<Agent>,
        models: Option<Vec<ModelRow>>,
        roster: Option<Vec<AgentRow>>,
    ) -> Self {
        Self {
            agents,
            reach: client.catalog_reach(),
            slash: crate::slash::Catalog::from_client(client),
            model: client.model().cloned(),
            models,
            roster,
            mcp_summary: grapt_client::view::mcp_summary_lines(client, 120),
            mcp_detail: grapt_client::view::mcp_detail_lines(client, 120),
        }
    }
}

/// Status-bar usage snapshot and settled F4 usage history read.
#[derive(Debug)]
pub struct UsageUpdate {
    pub snapshot: grapt_client::view::status::Snapshot,
    /// A usage read that settled since the last view.
    pub history:
        Option<Result<crate::usage_report::UsageHistory, crate::usage_report::UsageReadError>>,
}

impl UsageUpdate {
    pub(super) fn from_client(
        client: &Client<Bridge>,
        history: Option<
            Result<crate::usage_report::UsageHistory, crate::usage_report::UsageReadError>,
        >,
    ) -> Self {
        Self {
            snapshot: grapt_client::view::status::snapshot(client),
            history,
        }
    }
}

/// One command's result, with the command that started the work it settles.
/// Every result has one: there is no server-initiated outcome in this ledger.
#[derive(Debug)]
pub struct Settled {
    pub id: CommandId,
    pub outcome: Outcome,
}

/// How a prompt submission settled: accepted in a Session, or refused while
/// optionally naming the Session already created and bound for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmissionSettlement {
    Accepted(SessionWireId),
    Refused(Option<SessionWireId>),
}

impl SubmissionSettlement {
    pub fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted(_))
    }
}

/// A submission's text, how it settled, and whether a human typed it.
pub type Submitted = (String, SubmissionSettlement, bool);

#[derive(Debug)]
pub enum Outcome {
    Followup(crate::followups::Custody),
    Image(crate::images::Settlement),
    /// The parts of a [`Submitted`].
    Submission(String, SubmissionSettlement, bool),
    Command(Box<commands::Completion>),
    Model(bool),
    Form(crate::forms::Reply),
    Session(crate::sessions::Message),
}
