//! Typed seam between authenticated transport and externally owned product law.

use crate::SealedPrincipal;

use super::outcome::*;

use super::{
    CompactRequestDto, InterruptRequestDto, MessageListQueryDto, MessageListView,
    ModelDefaultLocationQueryDto, ModelLocationQueryDto, PermissionCreateRequestDto,
    PermissionLocationQueryDto, PermissionReplyRequestDto, ProjectCurrentLocationQueryDto,
    PromptRequestDto, ProviderLocationQueryDto, SessionCreateRequestDto, SessionListQueryDto,
    WireId,
};

#[derive(Debug)]
pub enum ApplicationRequest {
    HostControl(super::HostControlRequest),
    Catalog(CatalogRequest),
    Workspace(WorkspaceRequest),
    Mcp(McpRequest),
    Form(FormRequest),
    Permission(PermissionRequest),
    Instruction(InstructionRequest),
    Session(SessionRequest),
    SessionConfig(SessionConfigRequest),
    SessionTurn(SessionTurnRequest),
    SessionEdit(SessionEditRequest),
}

#[derive(Debug)]
pub enum CatalogRequest {
    LocationGet(ProjectCurrentLocationQueryDto),
    ProjectList,
    ProjectCurrent(ProjectCurrentLocationQueryDto),
    ProviderList(ProviderLocationQueryDto),
    ModelList(ModelLocationQueryDto),
    ModelDefault(ModelDefaultLocationQueryDto),
    AgentList(super::AgentLocationQueryDto),
    CommandList(ProjectCurrentLocationQueryDto),
    CommandInspect(ProjectCurrentLocationQueryDto),
    SkillList(ProjectCurrentLocationQueryDto),
    ReferenceList(ProjectCurrentLocationQueryDto),
    FormRequestList(ProjectCurrentLocationQueryDto),
    QuestionRequestList(ProjectCurrentLocationQueryDto),
    ShellList(ProjectCurrentLocationQueryDto),
    UsageDays(super::UsageDaysQuery),
}

#[derive(Debug)]
pub enum WorkspaceRequest {
    IntegrationList(ProjectCurrentLocationQueryDto),
    PluginList(ProjectCurrentLocationQueryDto),
    Diff(ProjectCurrentLocationQueryDto),
    Worktree {
        query: ProjectCurrentLocationQueryDto,
        request: super::WorkspaceWorktreeRequestDto,
    },
    HookImport {
        query: ProjectCurrentLocationQueryDto,
        request: super::HookImportRequestDto,
    },
}

#[derive(Debug)]
pub enum McpRequest {
    Inspect(ProjectCurrentLocationQueryDto),
    List(ProjectCurrentLocationQueryDto),
    ConfigurationList(ProjectCurrentLocationQueryDto),
    Add {
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: super::McpAddRequestDto,
    },
    Replace {
        query: ProjectCurrentLocationQueryDto,
        request: super::McpReplaceRequestDto,
    },
    Configuration {
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: super::McpConfigurationRequestDto,
    },
    Approval {
        server: String,
        query: ProjectCurrentLocationQueryDto,
    },
    Reconnect {
        server: String,
        query: ProjectCurrentLocationQueryDto,
    },
    Auth {
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: super::McpAuthRequestDto,
    },
    Content {
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: super::McpContentRequestDto,
    },
    Resources(ProjectCurrentLocationQueryDto),
}

#[derive(Debug)]
pub enum FormRequest {
    GlobalGet {
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
    },
    GlobalState {
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
    },
    GlobalReply {
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
        request: super::FormReplyRequestDto,
    },
    GlobalCancel {
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
    },
    SessionList(WireId<grapt_types::SessionId>),
    SessionCreate {
        session_id: WireId<grapt_types::SessionId>,
        request: super::FormCreateRequestDto,
    },
    SessionGet {
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
    },
    SessionState {
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
    },
    SessionReply {
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
        request: super::FormReplyRequestDto,
    },
    SessionCancel {
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
    },
}

#[derive(Debug)]
pub enum PermissionRequest {
    SavedList(Option<WireId<grapt_types::ProjectId>>),
    SandboxGrantList(WireId<grapt_types::SessionId>),
    SandboxGrantRevoke {
        session: WireId<grapt_types::SessionId>,
        request: super::SandboxGrantDto,
    },
    List(PermissionLocationQueryDto),
    SessionCreate {
        session_id: WireId<grapt_types::SessionId>,
        request: PermissionCreateRequestDto,
    },
    SessionList(WireId<grapt_types::SessionId>),
    SessionGet {
        session_id: WireId<grapt_types::SessionId>,
        request_id: WireId<grapt_types::PermissionId>,
    },
    SessionReply {
        session_id: WireId<grapt_types::SessionId>,
        request_id: WireId<grapt_types::PermissionId>,
        request: PermissionReplyRequestDto,
    },
}

#[derive(Debug)]
pub enum InstructionRequest {
    EntryList(WireId<grapt_types::SessionId>),
    Inspect(WireId<grapt_types::SessionId>),
    Context(WireId<grapt_types::SessionId>),
    EntryPut {
        session_id: WireId<grapt_types::SessionId>,
        key: super::InstructionEntryKeyDto,
        request: super::InstructionEntryPutDto,
    },
    EntryRemove {
        session_id: WireId<grapt_types::SessionId>,
        key: super::InstructionEntryKeyDto,
    },
}

/// The optional fields of an active Session's row its reader asked for: a
/// legacy client refuses any it does not know.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ActiveFields {
    pub provider_waiting: bool,
    pub woken_by: bool,
}

#[derive(Debug)]
pub enum SessionRequest {
    List(SessionListQueryDto),
    Active(ActiveFields),
    Create {
        request: SessionCreateRequestDto,
        /// The launch mode the creating client stated, if it stated one.
        launch: Option<grapt_types::SessionLaunch>,
    },
    Get(WireId<grapt_types::SessionId>),
    Delete {
        session_id: WireId<grapt_types::SessionId>,
        if_unmodified: bool,
    },
    Fork {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionForkRequestDto,
    },
    SideQuestion {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SideQuestionRequestDto,
    },
    PendingList(WireId<grapt_types::SessionId>),
}

#[derive(Debug)]
pub enum SessionConfigRequest {
    Rename {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionRenameRequestDto,
    },
    AgentSelect {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionAgentSelectDto,
    },
    ModelSelect {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionModelSelectDto,
    },
    PresetSelect {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionPresetSelectDto,
    },
    PresetGet(WireId<grapt_types::SessionId>),
    SandboxWorktreeConfigGet(WireId<grapt_types::SessionId>),
    SandboxWorktreeConfigCreate {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SandboxWorktreeConfigRequestDto,
    },
    SubagentModelGet(WireId<grapt_types::SessionId>),
    SubagentModelClear(WireId<grapt_types::SessionId>),
    SubagentModelSet {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionModelSelectDto,
    },
    CapabilityPut {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionCapabilityPutDto,
    },
}

#[derive(Debug)]
pub enum SessionTurnRequest {
    Messages {
        session_id: WireId<grapt_types::SessionId>,
        query: MessageListQueryDto,
        view: MessageListView,
    },
    Message {
        session_id: WireId<grapt_types::SessionId>,
        message_id: WireId<grapt_types::MessageId>,
    },
    Snapshot {
        session_id: WireId<grapt_types::SessionId>,
    },
    Prompt {
        session_id: WireId<grapt_types::SessionId>,
        request: PromptRequestDto,
    },
    Interrupt {
        session_id: WireId<grapt_types::SessionId>,
        request: InterruptRequestDto,
    },
}

#[derive(Debug)]
pub enum SessionEditRequest {
    RewindPreview {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionRewindPreviewRequestDto,
    },
    Rewind {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionRewindRequestDto,
    },
    UndoPreview {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoPreviewRequestDto,
    },
    Undo {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoRequestDto,
    },
    RedoPreview {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoPreviewRequestDto,
    },
    Redo {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoRequestDto,
    },
    Shell {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionShellRequestDto,
    },
    Reconcile {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionReconcileRequestDto,
    },
    Compact {
        session_id: WireId<grapt_types::SessionId>,
        request: CompactRequestDto,
    },
}

/// Explicit native conversation and file recovery commands.
pub trait SessionEditApplicationPort {
    fn session_rewind_preview(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionRewindPreviewRequestDto,
    ) -> ApplicationFuture<super::SessionRewindPreviewResponseDto, SessionRewindApplicationError>;

    fn session_rewind(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionRewindRequestDto,
    ) -> ApplicationFuture<super::SessionRewindResponseDto, SessionRewindApplicationError>;

    fn session_undo_preview(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoPreviewRequestDto,
    ) -> ApplicationFuture<super::SessionUndoPreviewResponseDto, SessionUndoApplicationError>;

    fn session_undo(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoRequestDto,
    ) -> ApplicationFuture<super::SessionUndoResponseDto, SessionUndoApplicationError>;

    /// What re-applying the most recent file undo would write. Its shape is
    /// the undo preview's: the target restores the undone turn's files.
    fn session_redo_preview(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoPreviewRequestDto,
    ) -> ApplicationFuture<super::SessionUndoPreviewResponseDto, SessionUndoApplicationError>;

    /// Re-apply the reviewed redo target, refusing if any file changed since.
    fn session_redo(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoRequestDto,
    ) -> ApplicationFuture<super::SessionUndoResponseDto, SessionUndoApplicationError>;

    /// Run one user-typed shell command in the Session's working directory.
    /// Success is an empty acknowledgement; the run's output is reported as
    /// Session events.
    fn session_shell(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionShellRequestDto,
    ) -> ApplicationFuture<(), SessionShellApplicationError>;

    fn session_reconcile(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionReconcileRequestDto,
    ) -> ApplicationFuture<super::SessionReconcileResponseDto, SessionReconcileApplicationError>;
}

mod port;
pub use port::ApplicationPort;
