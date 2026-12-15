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
    IntegrationList(ProjectCurrentLocationQueryDto),
    PluginList(ProjectCurrentLocationQueryDto),
    WorkspaceDiff(ProjectCurrentLocationQueryDto),
    WorkspaceWorktree {
        query: ProjectCurrentLocationQueryDto,
        request: super::WorkspaceWorktreeRequestDto,
    },

    HookImport {
        query: ProjectCurrentLocationQueryDto,
        request: super::HookImportRequestDto,
    },
    McpInspect(ProjectCurrentLocationQueryDto),
    McpList(ProjectCurrentLocationQueryDto),
    McpConfigurationList(ProjectCurrentLocationQueryDto),
    McpAdd {
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: super::McpAddRequestDto,
    },
    McpConfiguration {
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: super::McpConfigurationRequestDto,
    },
    McpApproval {
        server: String,
        query: ProjectCurrentLocationQueryDto,
    },
    McpReconnect {
        server: String,
        query: ProjectCurrentLocationQueryDto,
    },
    McpAuth {
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: super::McpAuthRequestDto,
    },
    McpContent {
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: super::McpContentRequestDto,
    },
    McpResources(ProjectCurrentLocationQueryDto),
    FormRequestList(ProjectCurrentLocationQueryDto),
    QuestionRequestList(ProjectCurrentLocationQueryDto),
    ShellList(ProjectCurrentLocationQueryDto),
    UsageDays(super::UsageDaysQuery),
    PermissionSavedList(Option<WireId<grapt_types::ProjectId>>),
    SandboxGrantList(WireId<grapt_types::SessionId>),
    SandboxGrantRevoke {
        session: WireId<grapt_types::SessionId>,
        request: super::SandboxGrantDto,
    },
    SessionFormList(WireId<grapt_types::SessionId>),
    GlobalFormGet {
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
    },
    GlobalFormState {
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
    },
    GlobalFormReply {
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
        request: super::FormReplyRequestDto,
    },
    GlobalFormCancel {
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
    },
    SessionFormCreate {
        session_id: WireId<grapt_types::SessionId>,
        request: super::FormCreateRequestDto,
    },
    SessionFormGet {
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
    },
    SessionFormState {
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
    },
    SessionFormReply {
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
        request: super::FormReplyRequestDto,
    },
    SessionFormCancel {
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
    },
    SessionPendingList(WireId<grapt_types::SessionId>),
    SessionList(SessionListQueryDto),
    SessionActive,
    SessionCreate {
        request: SessionCreateRequestDto,
        /// The launch mode the creating client stated, if it stated one.
        launch: Option<grapt_types::SessionLaunch>,
    },
    SessionGet(WireId<grapt_types::SessionId>),
    SessionDelete(WireId<grapt_types::SessionId>),
    SessionFork {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionForkRequestDto,
    },
    SideQuestion {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SideQuestionRequestDto,
    },
    SessionRename {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionRenameRequestDto,
    },
    SessionAgentSelect {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionAgentSelectDto,
    },
    SessionModelSelect {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionModelSelectDto,
    },
    SessionPresetSelect {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionPresetSelectDto,
    },
    SessionPresetGet(WireId<grapt_types::SessionId>),
    SessionSandboxWorktreeConfigGet(WireId<grapt_types::SessionId>),
    SessionSandboxWorktreeConfigCreate {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SandboxWorktreeConfigRequestDto,
    },
    SessionSubagentModelGet(WireId<grapt_types::SessionId>),
    SessionSubagentModelClear(WireId<grapt_types::SessionId>),
    SessionSubagentModelSet {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionModelSelectDto,
    },
    SessionCapabilityPut {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionCapabilityPutDto,
    },
    InstructionEntryList(WireId<grapt_types::SessionId>),
    InstructionInspect(WireId<grapt_types::SessionId>),
    InstructionEntryPut {
        session_id: WireId<grapt_types::SessionId>,
        key: super::InstructionEntryKeyDto,
        request: super::InstructionEntryPutDto,
    },
    InstructionEntryRemove {
        session_id: WireId<grapt_types::SessionId>,
        key: super::InstructionEntryKeyDto,
    },
    SessionMessages {
        session_id: WireId<grapt_types::SessionId>,
        query: MessageListQueryDto,
        view: MessageListView,
    },
    SessionMessage {
        session_id: WireId<grapt_types::SessionId>,
        message_id: WireId<grapt_types::MessageId>,
    },
    SessionSnapshot {
        session_id: WireId<grapt_types::SessionId>,
    },
    SessionPrompt {
        session_id: WireId<grapt_types::SessionId>,
        request: PromptRequestDto,
    },
    SessionInterrupt {
        session_id: WireId<grapt_types::SessionId>,
        request: InterruptRequestDto,
    },
    SessionRewindPreview {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionRewindPreviewRequestDto,
    },
    SessionRewind {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionRewindRequestDto,
    },
    SessionUndoPreview {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoPreviewRequestDto,
    },
    SessionUndo {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoRequestDto,
    },
    SessionRedoPreview {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoPreviewRequestDto,
    },
    SessionRedo {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionUndoRequestDto,
    },
    SessionShell {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionShellRequestDto,
    },
    SessionReconcile {
        session_id: WireId<grapt_types::SessionId>,
        request: super::SessionReconcileRequestDto,
    },
    SessionCompact {
        session_id: WireId<grapt_types::SessionId>,
        request: CompactRequestDto,
    },
    PermissionList(PermissionLocationQueryDto),
    SessionPermissionCreate {
        session_id: WireId<grapt_types::SessionId>,
        request: PermissionCreateRequestDto,
    },
    SessionPermissionList(WireId<grapt_types::SessionId>),
    SessionPermissionGet {
        session_id: WireId<grapt_types::SessionId>,
        request_id: WireId<grapt_types::PermissionId>,
    },
    SessionPermissionReply {
        session_id: WireId<grapt_types::SessionId>,
        request_id: WireId<grapt_types::PermissionId>,
        request: PermissionReplyRequestDto,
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
