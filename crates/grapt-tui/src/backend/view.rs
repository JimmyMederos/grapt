//! What one view carries to the UI, including every command result settled
//! since the view before it. Results accumulate in order and are never
//! overwritten while a view waits in the hand-off.
use super::{commands, first_prompt, followups, Agent, CommandId, Link, Preview};
use grapt_client::{wire::SessionWireId, PermissionAsk, Slice};

#[derive(Debug)]

pub struct Update {
    /// The Select command this view answers, when it answers one.
    pub selection: Option<CommandId>,
    pub previews: Vec<Preview>,
    pub queued: grapt_client::wire::QueuedInputPreview,
    pub slash: crate::slash::Catalog,
    pub forms: Vec<grapt_client::wire::FormRow>,
    pub form_location: Option<grapt_client::wire::FormLocation>,
    pub git_branch: Option<String>,
    pub stateengine: super::stateengine::StateEngineSnapshot,
    pub startup: crate::launch::Readiness,
    pub prompt_ready: bool,
    pub transcript: TranscriptUpdate,
    pub selected: Option<SessionWireId>,
    pub activity: ActivityUpdate,
    pub streamed_tokens: Option<usize>,
    pub connection: ConnectionUpdate,
    pub completion: Option<(grapt_client::wire::MessageWireId, grapt_client::Outcome)>,
    pub start: usize,
    pub rows: Vec<Slice>,
    pub agents: Vec<Agent>,
    /// Whether the last session-list read could list anything.
    pub catalog: grapt_client::CatalogReach,
    pub permission: Option<PermissionAsk>,
    pub policy: Option<String>,
    pub bypass_permissions: bool,
    pub mail_attention: Option<grapt_api::wire::MailAttentionInfo>,
    pub continuity_attention: Option<grapt_api::wire::ContinuityAttentionInfo>,
    pub status: String,
    pub repository_status: Option<String>,
    pub feedback: Option<grapt_client::projection::feedback::Feedback>,
    pub failed_execution: Option<grapt_client::wire::ExecutionWireId>,
    pub usage: grapt_client::view::status::Snapshot,
    pub title: String,
    pub mcp_summary: Vec<String>,
    pub mcp_detail: Vec<String>,
    pub patches: Vec<(usize, Slice)>,
    pub history_edges: (bool, bool),
    /// Every page move that ran, in order, each with the command that asked
    /// for it: a later move never hides the one a pending request waits on.
    pub navigation: Vec<(CommandId, grapt_client::client::HistoryMove, bool)>,
    /// Commands that could have moved the page, discarded by a quit: each
    /// settles its request without moving the view.
    pub navigation_dropped: Vec<CommandId>,
    pub model: Option<grapt_client::wire::ModelRow>,
    pub models: Option<Vec<grapt_client::wire::ModelRow>>,
    pub roster: Option<Vec<grapt_client::wire::AgentRow>>,
    /// Every permission ask the client holds, across helpers.
    pub asks: Vec<grapt_client::PermissionAsk>,
    /// A usage read that settled since the last view.
    pub usage_history:
        Option<Result<crate::usage::report::UsageHistory, crate::usage::report::UsageReadError>>,
    /// Every command result settled since the last view, in order.
    pub outcomes: Vec<Settled>,
}

#[derive(Debug)]
pub struct TranscriptUpdate {
    pub reset: bool,
    pub reconcile: bool,
    pub browsing: bool,
}

#[derive(Debug)]
pub struct ActivityUpdate {
    pub running: bool,
    /// Unknown activity must not turn into a completion notification.
    pub observed_running: Option<bool>,
    /// The selected Session's running execution, which a stop key aims at.
    pub execution: Option<grapt_client::wire::ExecutionWireId>,
    pub compacting: bool,
}

#[derive(Debug)]
pub struct ConnectionUpdate {
    pub connected: bool,
    pub link: Link,
    /// The client raised a live-event gap that its durable baseline has yet to heal.
    pub stream_gap: bool,
}

/// Why the protocol loop ended. The status line renders it; the typed cause
/// travels with it across the thread hand-off.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    /// Bridge initialization failed before any Session attachment could run.
    #[error("{0}")]
    Unattached(#[source] crate::bridge::OpenError),
    #[error("{0}")]
    Ended(#[source] super::DriverError),
}

impl Failure {
    /// Whether no Session attachment ever ran, so a local exit is safe.
    pub fn unattached(&self) -> bool {
        matches!(self, Self::Unattached(_))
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

/// The backend's side: results move here from the holders that produce them
/// as soon as each command is handled, so a later one cannot replace them.
/// Each holder carries the command that started its work, and keeps it
/// through intermediate states until the work settles.
#[derive(Default)]
pub(super) struct Ledger {
    settled: Vec<Settled>,
}

impl Ledger {
    /// Move every settled result out of its holder, with its own origin.
    pub(super) fn collect(
        &mut self,
        submissions: &mut first_prompt::Submissions,
        followups: &mut followups::Submissions,
        model_result: &mut Option<(CommandId, bool)>,
    ) {
        if let Some((id, custody)) = followups.result.take() {
            self.push(id, Outcome::Followup(custody));
        }
        if let Some((id, settlement)) = submissions.image_result.take() {
            self.push(id, Outcome::Image(settlement));
        }
        if let Some((id, (text, accepted, human))) = submissions.outcome.take() {
            self.push(id, Outcome::Submission(text, accepted, human));
        }
        if let Some((id, done)) = submissions.command.take() {
            self.push(id, Outcome::Command(Box::new(done)));
        }
        if let Some((id, accepted)) = model_result.take() {
            self.push(id, Outcome::Model(accepted));
        }
    }

    fn push(&mut self, id: CommandId, outcome: Outcome) {
        self.settled.push(Settled { id, outcome });
    }

    /// Settle a command whose result did not pass through a holder.
    pub(super) fn settle(&mut self, id: CommandId, outcome: Outcome) {
        self.push(id, outcome);
    }

    /// Completions waiting for the next view, which a later selection may
    /// still reshape before publication.
    pub(super) fn completions(&mut self) -> impl Iterator<Item = &mut commands::Completion> {
        self.settled
            .iter_mut()
            .filter_map(|settled| match &mut settled.outcome {
                Outcome::Command(done) => Some(&mut **done),
                _ => None,
            })
    }

    pub(super) fn take(&mut self) -> Vec<Settled> {
        std::mem::take(&mut self.settled)
    }
}
