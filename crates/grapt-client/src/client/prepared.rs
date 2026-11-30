//! Commands a host may run off its state loop, one step at a time. The
//! client builds each step's request from its state; the host sends it on
//! another connection and hands the answer to [`Client::accept`], which
//! applies it and returns the command's next step or what it settled.
//! Nothing a step would change is applied before its answer is accepted.
use super::{Client, ClientError, Connection, Operation, Page, SessionSearch, WireRequest};
use crate::wire::{PermissionWireId, SessionWireId};

/// One step of a command: send `request`, then hand its answer to
/// [`Client::accept`].
#[derive(Debug)]
pub struct PreparedCall {
    pub request: WireRequest,
    pub(super) operation: Operation,
    pub(super) step: Step,
}

impl PreparedCall {
    /// Whether the step changes anything at the service.
    pub fn writes(&self) -> bool {
        self.operation.method() != crate::contract::Method::Get
    }
}

/// What a step's answer is applied to.
#[derive(Debug)]
pub(super) enum Step {
    Reply(Reply),
    Open(Box<Open>),
    Browse(Browse),
    Agent(crate::wire::AgentWireId),
    Model(Box<crate::wire::ModelRow>),
    Search,
    Rename,
    Delete(SessionWireId),
    Sessions,
    Form(Form),
    Revoke(Revoke),
    Grants(SessionWireId),
    Permissions,
    /// The Session, and the form-hint stamp when the read was issued.
    SessionForms(SessionWireId, u64),
    Prompt(Box<super::held_input::Prompt>),
    Confirm(Box<super::held_input::Confirm>),
    /// A draft's Session creation.
    Create,
    /// The Session list after a draft's Session was created.
    Created(SessionWireId),
    /// The created Session's subagent model, read before it is entered.
    CreatedSubagents(SessionWireId),
    /// `/status`: the Session's model, then the provider account.
    StatusModel(SessionWireId),
    /// The account read, and the Session selected when `/status` began.
    StatusAccount(Option<SessionWireId>, crate::wire::ProviderWireId),
    /// The diff read, and the Session selected when `/diff` began.
    WorkspaceDiff(Option<SessionWireId>),
    Context(SessionWireId),
    Export(Box<super::session_export::Reading>),
}

/// A permission reply: the ask its acknowledgement settles.
#[derive(Debug)]
pub(super) struct Reply {
    pub(super) session: SessionWireId,
    pub(super) ask: PermissionWireId,
}

/// The request each step of a Session open sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenStep {
    Session,
    Project,
    Subagents,
}

impl OpenStep {
    pub(super) fn operation(self) -> Operation {
        match self {
            Self::Session => Operation::SessionGet,
            Self::Project => Operation::ProjectCurrent,
            Self::Subagents => Operation::SessionSubagentModelGet,
        }
    }
}

/// The Session read, validated: its saved choices, its row and the working
/// directory its catalog is bound to.
#[derive(Debug)]
pub(super) struct Opened {
    pub(super) saved: crate::wire::SessionAttachment,
    pub(super) row: Vec<u8>,
    pub(super) directory: String,
}

/// One step of a Session open.
#[derive(Debug)]
pub(super) struct Open {
    pub(super) step: OpenStep,
    pub(super) session: SessionWireId,
    pub(super) opened: Option<Opened>,
}

/// A page move waiting for its read.
#[derive(Debug)]
pub(super) struct Browse {
    pub(super) session: SessionWireId,
    pub(super) cursor: Option<String>,
    pub(super) descending: bool,
    pub(super) movement: super::history_move::HistoryMove,
}

/// Where a form lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormAt {
    Session(SessionWireId),
    Location(crate::wire::FormLocation),
}

/// What a form request asks.
#[derive(Debug, Clone, Copy)]
pub(super) enum FormKind {
    State,
    Get,
    List,
    Settle,
}

/// A form request waiting for its answer.
#[derive(Debug)]
pub(super) struct Form {
    pub(super) at: FormAt,
    pub(super) form: crate::wire::FormWireId,
    pub(super) kind: FormKind,
}

/// A revocation round waiting for its answer.
#[derive(Debug)]
pub(super) struct Revoke {
    pub(super) session: SessionWireId,
    pub(super) body: Vec<u8>,
    pub(super) round: u8,
}

/// A command's next step, or what it settled.
#[derive(Debug)]
pub enum Accepted {
    Next(PreparedCall),
    Done(Done),
}

/// What a settled command leaves.
#[derive(Debug)]
pub enum Done {
    /// It took effect.
    Applied,
    /// A page move, and whether the page changed.
    Browsed(bool),
    Found(SessionSearch),
    FormState(crate::wire::FormState),
    Form(crate::wire::FormRow),
    /// The service's last word on a revocation.
    Revoked(String),
    /// An exact retry took effect, and whether it may clear the composer
    /// that asked for it.
    Retried(bool),
    /// The selected Session's last-captured instructions.
    Context(Vec<String>),
    /// A Session's complete history, read for export.
    Exported(Box<super::session_export::SessionExport>),
}

/// How a step addresses the service.
pub(super) struct Route<'a> {
    pub operation: Operation,
    pub session: Option<&'a SessionWireId>,
    pub request: Option<&'a dyn crate::wire::Spelled>,
    pub body: Option<Vec<u8>>,
    pub location: Option<&'a str>,
    pub page: Option<Page<'a>>,
}

impl<'a> Route<'a> {
    pub fn new(operation: Operation, session: Option<&'a SessionWireId>) -> Self {
        Self {
            operation,
            session,
            request: None,
            body: None,
            location: None,
            page: None,
        }
    }
}

impl<C: Connection> Client<C> {
    /// Build one step from the client's state. Host-started I/O, like
    /// `ingest`: it never coexists with a pending resume.
    pub(super) fn prepare_call(
        &mut self,
        step: Step,
        route: Route<'_>,
    ) -> Result<PreparedCall, ClientError> {
        self.refused()?;
        let Route {
            operation,
            session,
            request,
            body,
            location,
            page,
        } = route;
        let request = self.wire(operation, session, request, body, location, page)?;
        self.abandon_resume();
        Ok(PreparedCall {
            request,
            operation,
            step,
        })
    }
}
