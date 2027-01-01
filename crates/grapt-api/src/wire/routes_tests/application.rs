//! Transport-only application fixture. Any dispatch is a witness failure.
use super::*;
use crate::wire::{ActiveFields, MessageListView, SessionActiveApplicationError};

#[derive(Debug)]
struct NeverApplication;

impl crate::wire::HostControlApplicationPort for NeverApplication {}
impl crate::wire::SessionSnapshotApplicationPort for NeverApplication {}

macro_rules! never {
    () => {
        panic!("authenticated application was called by a transport-only witness")
    };
}

impl ApplicationPort for NeverApplication {
    fn global_form_get(
        &self,
        _principal: SealedPrincipal,
        _form_id: WireId<grapt_types::FormId>,
        _query: crate::wire::ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::FormResponseDto, FormLookupApplicationError> {
        never!()
    }
    fn global_form_state(
        &self,
        _principal: SealedPrincipal,
        _form_id: WireId<grapt_types::FormId>,
        _query: crate::wire::ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::FormStateResponseDto, FormLookupApplicationError> {
        never!()
    }
    fn global_form_reply(
        &self,
        _principal: SealedPrincipal,
        _form_id: WireId<grapt_types::FormId>,
        _query: crate::wire::ProjectCurrentLocationQueryDto,
        _request: crate::wire::FormReplyRequestDto,
    ) -> ApplicationFuture<NoContent, FormReplyApplicationError> {
        never!()
    }
    fn global_form_cancel(
        &self,
        _principal: SealedPrincipal,
        _form_id: WireId<grapt_types::FormId>,
        _query: crate::wire::ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<NoContent, FormCancelApplicationError> {
        never!()
    }
    fn session_rename(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionRenameRequestDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }

    fn session_agent_select(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionAgentSelectDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }

    fn session_model_select(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionModelSelectDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }

    fn session_preset_get(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SessionPresetResponseDto, SessionLookupApplicationError>
    {
        never!()
    }

    fn session_preset_select(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionPresetSelectDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }
    fn session_subagent_model_get(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<
        crate::wire::SessionSubagentModelResponseDto,
        SessionLookupApplicationError,
    > {
        never!()
    }
    fn session_subagent_model_set(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionModelSelectDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }
    fn session_subagent_model_clear(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }
    fn session_capability_put(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionCapabilityPutDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }
    fn instruction_entry_list(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::InstructionEntryListDto, SessionLookupApplicationError>
    {
        never!()
    }
    fn instruction_entry_put(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _key: crate::wire::InstructionEntryKeyDto,
        _request: crate::wire::InstructionEntryPutDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }
    fn instruction_inspect(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::InstructionInspectionDto, SessionLookupApplicationError>
    {
        never!()
    }
    fn session_context(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SessionContextInspectionDto, SessionLookupApplicationError>
    {
        never!()
    }
    fn instruction_entry_remove(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _key: crate::wire::InstructionEntryKeyDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }
    fn integration_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::IntegrationListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn plugin_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::PluginListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn workspace_diff(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::WorkspaceDiffResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn workspace_worktree(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
        _request: crate::wire::WorkspaceWorktreeRequestDto,
    ) -> ApplicationFuture<crate::wire::WorkspaceWorktreeResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn hook_import(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
        _request: crate::wire::HookImportRequestDto,
    ) -> ApplicationFuture<crate::wire::HookImportResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn mcp_inspect(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpInspectionResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn mcp_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn mcp_configuration_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpConfigurationListResponseDto, InvalidRequestErrorDto>
    {
        never!()
    }

    fn mcp_add(
        &self,
        _principal: SealedPrincipal,
        _server: String,
        _query: ProjectCurrentLocationQueryDto,
        _request: crate::wire::McpAddRequestDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
        never!()
    }

    fn mcp_replace(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
        _request: crate::wire::McpReplaceRequestDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
        never!()
    }

    fn mcp_approval(
        &self,
        _principal: SealedPrincipal,
        _server: String,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpApprovalPreviewDto, InvalidRequestErrorDto> {
        never!()
    }

    fn mcp_configuration(
        &self,
        _principal: SealedPrincipal,
        _server: String,
        _query: ProjectCurrentLocationQueryDto,
        _request: crate::wire::McpConfigurationRequestDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
        never!()
    }

    fn mcp_reconnect(
        &self,
        _principal: SealedPrincipal,
        _server: String,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
        never!()
    }
    fn mcp_auth(
        &self,
        _principal: SealedPrincipal,
        _server: String,
        _query: ProjectCurrentLocationQueryDto,
        _request: crate::wire::McpAuthRequestDto,
    ) -> ApplicationFuture<crate::wire::McpAuthResponseDto, InvalidRequestErrorDto> {
        never!()
    }
    fn mcp_content(
        &self,
        _principal: SealedPrincipal,
        _server: String,
        _query: ProjectCurrentLocationQueryDto,
        _request: crate::wire::McpContentRequestDto,
    ) -> ApplicationFuture<crate::wire::McpContentResponseDto, InvalidRequestErrorDto> {
        never!()
    }
    fn mcp_resources(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpResourcesResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn session_form_list(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SessionFormListResponseDto, SessionLookupApplicationError>
    {
        never!()
    }

    fn session_form_create(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::FormCreateRequestDto,
    ) -> ApplicationFuture<crate::wire::FormResponseDto, FormCreateApplicationError> {
        never!()
    }

    fn session_form_get(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _form_id: WireId<grapt_types::FormId>,
    ) -> ApplicationFuture<crate::wire::FormResponseDto, FormLookupApplicationError> {
        never!()
    }

    fn session_form_state(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _form_id: WireId<grapt_types::FormId>,
    ) -> ApplicationFuture<crate::wire::FormStateResponseDto, FormLookupApplicationError> {
        never!()
    }

    fn session_form_reply(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _form_id: WireId<grapt_types::FormId>,
        _request: crate::wire::FormReplyRequestDto,
    ) -> ApplicationFuture<NoContent, FormReplyApplicationError> {
        never!()
    }

    fn session_form_cancel(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _form_id: WireId<grapt_types::FormId>,
    ) -> ApplicationFuture<NoContent, FormCancelApplicationError> {
        never!()
    }

    fn session_pending_list(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SessionPendingListResponseDto, SessionLookupApplicationError>
    {
        never!()
    }

    fn sandbox_grant_list(
        &self,
        _principal: SealedPrincipal,
        _session: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SandboxGrantListResponseDto, PermissionApplicationError>
    {
        never!()
    }

    fn sandbox_grant_revoke(
        &self,
        _principal: SealedPrincipal,
        _session: WireId<grapt_types::SessionId>,
        _request: crate::wire::SandboxGrantDto,
    ) -> ApplicationFuture<crate::wire::SandboxGrantRevokeResponseDto, PermissionApplicationError>
    {
        never!()
    }

    fn permission_saved_list(
        &self,
        _principal: SealedPrincipal,
        _project: Option<WireId<grapt_types::ProjectId>>,
    ) -> ApplicationFuture<crate::wire::PermissionSavedListResponseDto, PermissionApplicationError>
    {
        never!()
    }

    fn shell_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::ShellListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn form_request_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::FormListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn question_request_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::QuestionListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn reference_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::ReferenceListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn command_inspect(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::CommandInspectionResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn command_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::CommandListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn skill_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::SkillListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn location_get(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::LocationInfoDto, InvalidRequestErrorDto> {
        never!()
    }

    fn project_list(
        &self,
        _principal: SealedPrincipal,
    ) -> ApplicationFuture<ProjectListResponseDto, CatalogApplicationError> {
        never!()
    }

    fn project_current(
        &self,
        _principal: SealedPrincipal,
        _query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<ProjectCurrentDto, InvalidRequestErrorDto> {
        never!()
    }

    fn provider_list(
        &self,
        _principal: SealedPrincipal,
        _query: ProviderLocationQueryDto,
    ) -> ApplicationFuture<ProviderListResponseDto, CatalogApplicationError> {
        never!()
    }

    fn model_list(
        &self,
        _principal: SealedPrincipal,
        _query: ModelLocationQueryDto,
    ) -> ApplicationFuture<ModelListResponseDto, CatalogApplicationError> {
        never!()
    }

    fn model_default(
        &self,
        _principal: SealedPrincipal,
        _query: ModelDefaultLocationQueryDto,
    ) -> ApplicationFuture<ModelDefaultResponseDto, CatalogApplicationError> {
        never!()
    }

    fn agent_list(
        &self,
        _principal: SealedPrincipal,
        _query: AgentLocationQueryDto,
    ) -> ApplicationFuture<AgentListResponseDto, InvalidRequestErrorDto> {
        never!()
    }

    fn session_list(
        &self,
        _principal: SealedPrincipal,
        _query: SessionListQueryDto,
    ) -> ApplicationFuture<SessionsResponseDto, SessionListApplicationError> {
        never!()
    }

    fn session_active(
        &self,
        _principal: SealedPrincipal,
        _fields: ActiveFields,
    ) -> ApplicationFuture<SessionActiveResponseDto, SessionActiveApplicationError> {
        never!()
    }

    fn session_create(
        &self,
        _principal: SealedPrincipal,
        _request: SessionCreateRequestDto,
        _launch: Option<grapt_types::SessionLaunch>,
    ) -> ApplicationFuture<SessionResponseDto, crate::wire::SessionCreateApplicationError> {
        never!()
    }

    fn session_get(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<SessionResponseDto, SessionLookupApplicationError> {
        never!()
    }

    fn session_delete(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _if_unmodified: bool,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }

    fn side_question(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SideQuestionRequestDto,
    ) -> ApplicationFuture<crate::wire::SideQuestionResponseDto, SessionLookupApplicationError>
    {
        never!()
    }

    fn session_fork(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionForkRequestDto,
    ) -> ApplicationFuture<SessionResponseDto, SessionLookupApplicationError> {
        never!()
    }

    fn session_messages(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _query: MessageListQueryDto,
        _view: MessageListView,
    ) -> ApplicationFuture<SessionMessagesResponseDto, SessionMessagesApplicationError> {
        never!()
    }

    fn session_prompt(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: PromptRequestDto,
    ) -> ApplicationFuture<PromptResponseDto, SessionPromptApplicationError> {
        never!()
    }

    fn session_message(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _message_id: WireId<grapt_types::MessageId>,
    ) -> ApplicationFuture<
        crate::wire::SessionMessageResponseDto,
        crate::wire::SessionMessageApplicationError,
    > {
        never!()
    }

    fn session_interrupt(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: InterruptRequestDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        never!()
    }

    fn session_compact(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::CompactRequestDto,
    ) -> ApplicationFuture<
        crate::wire::CompactResponseDto,
        crate::wire::SessionCompactApplicationError,
    > {
        never!()
    }

    fn permission_list(
        &self,
        _principal: SealedPrincipal,
        _query: PermissionLocationQueryDto,
    ) -> ApplicationFuture<PermissionGlobalListResponseDto, PermissionApplicationError> {
        never!()
    }

    fn session_permission_create(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: PermissionCreateRequestDto,
    ) -> ApplicationFuture<PermissionCreateResponseDto, PermissionApplicationError> {
        never!()
    }

    fn session_permission_list(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<PermissionListResponseDto, PermissionApplicationError> {
        never!()
    }

    fn session_permission_get(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request_id: WireId<grapt_types::PermissionId>,
    ) -> ApplicationFuture<PermissionResponseDto, PermissionApplicationError> {
        never!()
    }

    fn session_permission_reply(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request_id: WireId<grapt_types::PermissionId>,
        _request: PermissionReplyRequestDto,
    ) -> ApplicationFuture<NoContent, PermissionApplicationError> {
        never!()
    }
}

pub(super) fn never_application() -> Arc<dyn ApplicationPort> {
    Arc::new(NeverApplication)
}

impl crate::wire::SessionEditApplicationPort for NeverApplication {
    fn session_rewind_preview(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionRewindPreviewRequestDto,
    ) -> ApplicationFuture<
        crate::wire::SessionRewindPreviewResponseDto,
        crate::wire::SessionRewindApplicationError,
    > {
        never!()
    }

    fn session_rewind(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionRewindRequestDto,
    ) -> ApplicationFuture<
        crate::wire::SessionRewindResponseDto,
        crate::wire::SessionRewindApplicationError,
    > {
        never!()
    }

    fn session_undo_preview(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionUndoPreviewRequestDto,
    ) -> ApplicationFuture<
        crate::wire::SessionUndoPreviewResponseDto,
        crate::wire::SessionUndoApplicationError,
    > {
        never!()
    }

    fn session_undo(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionUndoRequestDto,
    ) -> ApplicationFuture<
        crate::wire::SessionUndoResponseDto,
        crate::wire::SessionUndoApplicationError,
    > {
        never!()
    }

    fn session_redo_preview(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionUndoPreviewRequestDto,
    ) -> ApplicationFuture<
        crate::wire::SessionUndoPreviewResponseDto,
        crate::wire::SessionUndoApplicationError,
    > {
        never!()
    }

    fn session_redo(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionUndoRequestDto,
    ) -> ApplicationFuture<
        crate::wire::SessionUndoResponseDto,
        crate::wire::SessionUndoApplicationError,
    > {
        never!()
    }

    fn session_shell(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionShellRequestDto,
    ) -> ApplicationFuture<(), crate::wire::SessionShellApplicationError> {
        never!()
    }

    fn session_reconcile(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SessionReconcileRequestDto,
    ) -> ApplicationFuture<
        crate::wire::SessionReconcileResponseDto,
        crate::wire::SessionReconcileApplicationError,
    > {
        never!()
    }
}
