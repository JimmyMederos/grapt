//! Commands a host may run off its state loop, one step at a time. The
//! client builds each step's request from its state; the host sends it on
//! another connection and hands the answer to [`Client::accept`], which
//! applies it and returns the command's next step or what it settled.
//! Nothing a step would change is applied before its answer is accepted.
use super::{
    CatalogOperation, Client, ClientError, Connection, Operation, Page, SessionOperation,
    SessionSearch, WireRequest,
};
use crate::wire::{PermissionWireId, SessionWireId};

/// The prompt a chooser showed for a rewind position. The rewind cuts
/// nothing unless the service selects that same prompt; `whole` is false
/// when the shown text was only the prompt's beginning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownPrompt {
    pub text: String,
    pub whole: bool,
}

/// Which way a file restore goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Direction {
    /// Back to the files before the last turn's edits.
    #[default]
    Undo,
    /// Forward again, to the files the last undo replaced.
    Redo,
}

/// One step of a command: send `request`, then hand its answer to
/// [`Client::accept`].
#[derive(Debug)]
pub struct PreparedCall {
    pub request: WireRequest,
    pub(super) operation: Operation,
    pub(super) step: Step,
}

impl PreparedCall {
    /// Whether the step changes anything at the service, whatever verb
    /// carries it: a preview, an MCP resource list or prompt is a read, and
    /// an MCP resource read or pin may keep a resource watch.
    pub fn writes(&self) -> bool {
        if let Step::McpContent(content) = &self.step {
            return content.retains;
        }
        !matches!(
            self.operation,
            Operation::Session(SessionOperation::RewindPreview)
                | Operation::Session(SessionOperation::UndoPreview)
                | Operation::Session(SessionOperation::RedoPreview)
        ) && self.operation.method() != crate::contract::Method::Get
    }

    /// What the command leaves when this step is never sent. An exact retry
    /// stands for an earlier attempt whose effect is unknown, so it leaves
    /// that attempt unconfirmed; any other step leaves nothing.
    pub fn unsent(&self) -> Option<ClientError> {
        match &self.step {
            Step::Rewind(cut) if cut.retried => Some(ClientError::RewindUnconfirmed),
            Step::Undo(restore) if restore.retried => Some(ClientError::UndoUnconfirmed),
            _ => None,
        }
    }

    /// The Session the command already made, when this step only enters it.
    pub fn made(&self) -> Option<&SessionWireId> {
        match &self.step {
            Step::Created(made) | Step::CreatedSubagents(made) => Some(&made.session),
            _ => None,
        }
    }
}

/// What a step's answer is applied to.
#[derive(Debug)]
pub(super) enum Step {
    Reply(Reply),
    Open(Box<Open>),
    Browse(Browse),
    /// A choice for the selected Session, and the selection it began in.
    Agent(crate::wire::AgentWireId, SelectionStamp),
    Model(Box<crate::wire::ModelRow>, SelectionStamp),
    Search,
    Rename,
    Delete(SessionWireId),
    Sessions,
    /// The project list read at startup.
    Projects,
    /// The launch directory a saved Session is checked against.
    SavedDirectory(String),
    Form(Form),
    Revoke(Revoke),
    /// The grant list, and the selection it was read in.
    Grants(SessionWireId, SelectionStamp),
    Permissions,
    /// The Session, and the form-hint stamp when the read was issued.
    SessionForms(SessionWireId, u64),
    Prompt(Box<super::held_input::Prompt>),
    Confirm(Box<super::held_input::Confirm>),
    /// A Session creation, for a draft or `/new`, and the selection it
    /// began in.
    Create(SelectionStamp),
    /// The Session list after a Session was made.
    Created(Made),
    /// The made Session's subagent model, read before it is entered.
    CreatedSubagents(Made),
    /// `/status`: the Session's model, then the provider account.
    StatusModel(SessionWireId),
    /// The account read, and the Session selected when `/status` began.
    StatusAccount(Option<SessionWireId>, crate::wire::ProviderWireId),
    /// The diff read, and the Session selected when `/diff` began.
    WorkspaceDiff(Option<SessionWireId>),
    /// The usage this device recorded, by day.
    UsageDays,
    Context(SessionWireId),
    Export(Box<super::session_export::Reading>),
    Compact,
    Reconcile,
    /// `/rewind`: the preview read in the Session and selection it began
    /// in, then the cut.
    RewindPreview(SessionWireId, SelectionStamp, Option<ShownPrompt>),
    Rewind(Box<Cut>),
    /// `/fork n`: the preview read in the parent, then the fork.
    ForkPreview(SessionWireId, SelectionStamp),
    Fork(Box<Branch>),
    /// `/undo`: the preview read in the Session and selection it began in,
    /// then the restore `/undo apply` sends.
    UndoPreview(SessionWireId, SelectionStamp, Direction),
    Undo(Box<Restore>),
    /// `/permissions`: the preset selection, or the readback of the
    /// effective policy.
    PresetSelect(PresetRead, crate::preset::Preset),
    PresetRead(PresetRead),
    /// `/sandbox worktree-config`: the preview read in the Session and
    /// selection it began in, or the creation it consents to.
    SandboxPreview(SessionWireId, SelectionStamp),
    SandboxCreate,
    McpContent(Box<Content>),
}

/// The selection a command began in. Every Session, worktree or project
/// selection starts a new one, even of the same Session again; a step bound
/// to an older stamp neither writes nor installs a Session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SelectionStamp(u64);

impl SelectionStamp {
    pub(super) fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// A Session the service made, and the selection its command began in:
/// once any selection follows, the made Session is not entered.
#[derive(Debug)]
pub(super) struct Made {
    pub(super) session: SessionWireId,
    pub(super) stamp: SelectionStamp,
}

/// A conversation cut: the previewed prompt and the exact body every
/// attempt sends.
#[derive(Debug)]
pub(super) struct Cut {
    pub(super) session: SessionWireId,
    pub(super) selection: crate::wire::RewindSelection,
    pub(super) body: Vec<u8>,
    /// The selection the rewind began in.
    pub(super) stamp: SelectionStamp,
    /// The one exact retry was already sent.
    pub(super) retried: bool,
}

/// A fork of `parent`, and the prompt it stages for editing.
#[derive(Debug)]
pub(super) struct Branch {
    pub(super) parent: SessionWireId,
    pub(super) prompt: Option<String>,
    pub(super) stamp: SelectionStamp,
}

/// A file undo of the reviewed preview: the exact body every attempt sends.
#[derive(Debug)]
pub(super) struct Restore {
    pub(super) session: SessionWireId,
    pub(super) body: Vec<u8>,
    pub(super) stamp: SelectionStamp,
    /// The one exact retry was already sent.
    pub(super) retried: bool,
    pub(super) direction: Direction,
}

/// A preset step: the Session, selection and preset read generation it was
/// built in. An answer for any other is not applied.
#[derive(Debug, Clone)]
pub(super) struct PresetRead {
    pub(super) session: SessionWireId,
    pub(super) stamp: SelectionStamp,
    pub(super) generation: u64,
}

/// An MCP content request: where it was sent, and what it asked for.
#[derive(Debug)]
pub(super) struct Content {
    pub(super) location: crate::wire::FormLocation,
    pub(super) session: Option<SessionWireId>,
    pub(super) kind: ContentKind,
    /// A resource read or pin, which may keep a watch on the resource.
    pub(super) retains: bool,
    pub(super) stamp: SelectionStamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContentKind {
    Resources,
    User,
    Subscription,
}

/// What an MCP content request returned.
#[derive(Debug)]
pub enum McpContent {
    /// A pin or unpin, and the service's notice.
    Subscription(String),
    /// A resource or prompt, to submit as the user's prompt.
    User(grapt_api::wire::McpUserContentDto),
    /// The server's resource catalog, as rows.
    Resources(Vec<String>),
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
            Self::Session => Operation::Session(SessionOperation::Get),
            Self::Project => Operation::Catalog(CatalogOperation::ProjectCurrent),
            Self::Subagents => Operation::Session(SessionOperation::SubagentModelGet),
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
    /// The selection the open began in: a later one is never replaced.
    pub(super) stamp: SelectionStamp,
    /// A launch attach, which applies the launch effort once installed.
    pub(super) launch: bool,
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
    /// The session-form hint stamp when the request was built.
    pub(super) hints: u64,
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
    /// A Session was made, but not entered, and why.
    Made(SessionWireId, String),
    /// A Session opened, but its optional subagent model was not read, and
    /// why.
    OpenedWithoutSubagents(String),
    /// An exact retry took effect, and whether it may clear the composer
    /// that asked for it.
    Retried(bool),
    /// The selected Session's last-captured instructions.
    Context(Vec<String>),
    /// A Session's complete history, read for export.
    Exported(Box<super::session_export::SessionExport>),
    /// How many lost tool runs were recorded as unknown.
    Reconciled(u64),
    /// The conversation was cut; the prompt it reopens for editing.
    Rewound(String),
    /// A fork was confirmed. Entering the child is the host's next step,
    /// bound to the selection the fork began in.
    Forked {
        session: SessionWireId,
        prompt: Option<String>,
        stamp: SelectionStamp,
    },
    /// What the service reported, for the user.
    Reported(String),
    /// The worktree-config file the sandbox reported.
    Sandbox(Box<crate::wire::SandboxWorktreeConfig>),
    /// What an MCP content request returned.
    Mcp(Box<McpContent>),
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

    /// The selection a command begins in; see [`SelectionStamp`].
    pub fn selection_stamp(&self) -> SelectionStamp {
        self.selection_stamp
    }

    /// Whether the selection `stamp` was taken in still holds.
    pub(super) fn unmoved(&self, stamp: SelectionStamp) -> bool {
        self.selection_stamp == stamp
    }

    /// A step's answer belongs to the selection its command began in:
    /// `refusal` once another selection followed.
    pub(super) fn still_selected(
        &self,
        stamp: SelectionStamp,
        refusal: &'static str,
    ) -> Result<(), ClientError> {
        if self.unmoved(stamp) {
            Ok(())
        } else {
            Err(ClientError::InvalidInput(refusal))
        }
    }
}
