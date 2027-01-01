//! Application port trait reached by the authenticated HTTP routes.

use crate::SealedPrincipal;

use crate::wire::outcome::*;
use crate::wire::{
    ActiveFields, AgentListResponseDto, CompactRequestDto, CompactResponseDto, InterruptRequestDto,
    InvalidRequestErrorDto, LocationInfoDto, MessageListQueryDto, MessageListView,
    ModelDefaultLocationQueryDto, ModelDefaultResponseDto, ModelListResponseDto,
    ModelLocationQueryDto, NoContent, PermissionCreateRequestDto, PermissionCreateResponseDto,
    PermissionGlobalListResponseDto, PermissionListResponseDto, PermissionLocationQueryDto,
    PermissionReplyRequestDto, PermissionResponseDto, PluginListResponseDto, ProjectCurrentDto,
    ProjectCurrentLocationQueryDto, ProjectListResponseDto, PromptRequestDto, PromptResponseDto,
    ProviderListResponseDto, ProviderLocationQueryDto, SessionActiveResponseDto,
    SessionCreateRequestDto, SessionListQueryDto, SessionMessagesResponseDto, SessionResponseDto,
    SessionsResponseDto, WireId,
};

use super::SessionEditApplicationPort;

/// Every operation the HTTP routes reach. Each method takes the request's
/// [`SealedPrincipal`] even where it does not read it: only a verified request
/// can mint one, so holding it is the proof that the caller was
/// authenticated, and any code reaching these methods must carry that proof.
/// An unread principal is this capability token, not dead weight.
pub trait ApplicationPort:
    SessionEditApplicationPort
    + crate::wire::HostControlApplicationPort
    + crate::wire::SessionSnapshotApplicationPort
    + Send
    + Sync
    + 'static
{
    fn session_capability_put(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: crate::wire::SessionCapabilityPutDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;
    fn instruction_entry_list(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::InstructionEntryListDto, SessionLookupApplicationError>;
    fn instruction_inspect(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::InstructionInspectionDto, SessionLookupApplicationError>;
    fn session_context(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SessionContextInspectionDto, SessionLookupApplicationError>;
    fn instruction_entry_put(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        key: crate::wire::InstructionEntryKeyDto,
        request: crate::wire::InstructionEntryPutDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;
    fn instruction_entry_remove(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        key: crate::wire::InstructionEntryKeyDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;
    fn integration_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::IntegrationListResponseDto, InvalidRequestErrorDto>;

    fn plugin_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<PluginListResponseDto, InvalidRequestErrorDto>;

    fn workspace_diff(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::WorkspaceDiffResponseDto, InvalidRequestErrorDto>;

    fn workspace_worktree(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
        request: crate::wire::WorkspaceWorktreeRequestDto,
    ) -> ApplicationFuture<crate::wire::WorkspaceWorktreeResponseDto, InvalidRequestErrorDto>;

    fn hook_import(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
        request: crate::wire::HookImportRequestDto,
    ) -> ApplicationFuture<crate::wire::HookImportResponseDto, InvalidRequestErrorDto>;

    fn mcp_inspect(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpInspectionResponseDto, InvalidRequestErrorDto>;

    fn mcp_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpListResponseDto, InvalidRequestErrorDto>;

    /// Configuration-only projection of the MCP catalog: declared names,
    /// their document scope and disabled state. Never touches the live
    /// registry, so the route starts no peer.
    fn mcp_configuration_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpConfigurationListResponseDto, InvalidRequestErrorDto>;

    fn mcp_add(
        &self,
        principal: SealedPrincipal,
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: crate::wire::McpAddRequestDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;

    /// Make `request` exactly the servers one Session's clients registered.
    fn mcp_replace(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
        request: crate::wire::McpReplaceRequestDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;

    fn mcp_configuration(
        &self,
        principal: SealedPrincipal,
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: crate::wire::McpConfigurationRequestDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;

    fn mcp_approval(
        &self,
        principal: SealedPrincipal,
        server: String,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpApprovalPreviewDto, InvalidRequestErrorDto>;

    fn mcp_reconnect(
        &self,
        principal: SealedPrincipal,
        server: String,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;

    fn mcp_auth(
        &self,
        principal: SealedPrincipal,
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: crate::wire::McpAuthRequestDto,
    ) -> ApplicationFuture<crate::wire::McpAuthResponseDto, InvalidRequestErrorDto>;

    fn mcp_content(
        &self,
        principal: SealedPrincipal,
        server: String,
        query: ProjectCurrentLocationQueryDto,
        request: crate::wire::McpContentRequestDto,
    ) -> ApplicationFuture<crate::wire::McpContentResponseDto, InvalidRequestErrorDto>;

    fn mcp_resources(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::McpResourcesResponseDto, InvalidRequestErrorDto>;

    fn session_form_list(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SessionFormListResponseDto, SessionLookupApplicationError>;

    fn global_form_get(
        &self,
        principal: SealedPrincipal,
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::FormResponseDto, FormLookupApplicationError>;
    fn global_form_state(
        &self,
        principal: SealedPrincipal,
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::FormStateResponseDto, FormLookupApplicationError>;
    fn global_form_reply(
        &self,
        principal: SealedPrincipal,
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
        request: crate::wire::FormReplyRequestDto,
    ) -> ApplicationFuture<NoContent, FormReplyApplicationError>;
    fn global_form_cancel(
        &self,
        principal: SealedPrincipal,
        form_id: WireId<grapt_types::FormId>,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<NoContent, FormCancelApplicationError>;

    fn session_form_create(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: crate::wire::FormCreateRequestDto,
    ) -> ApplicationFuture<crate::wire::FormResponseDto, FormCreateApplicationError>;

    fn session_form_get(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
    ) -> ApplicationFuture<crate::wire::FormResponseDto, FormLookupApplicationError>;

    fn session_form_state(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
    ) -> ApplicationFuture<crate::wire::FormStateResponseDto, FormLookupApplicationError>;

    fn session_form_reply(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
        request: crate::wire::FormReplyRequestDto,
    ) -> ApplicationFuture<NoContent, FormReplyApplicationError>;

    fn session_form_cancel(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        form_id: WireId<grapt_types::FormId>,
    ) -> ApplicationFuture<NoContent, FormCancelApplicationError>;

    fn session_rename(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: crate::wire::SessionRenameRequestDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;

    fn session_agent_select(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: crate::wire::SessionAgentSelectDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;

    fn session_model_select(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: crate::wire::SessionModelSelectDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;

    /// Set the Session's permission preset (its trust level).
    fn session_preset_select(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: crate::wire::SessionPresetSelectDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;

    fn session_preset_get(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SessionPresetResponseDto, SessionLookupApplicationError>;

    fn session_sandbox_worktree_config_get(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<
        crate::wire::SandboxWorktreeConfigResponseDto,
        SessionLookupApplicationError,
    > {
        Box::pin(async { Err(sandbox_worktree_config_unsupported()) })
    }

    fn session_sandbox_worktree_config_create(
        &self,
        _principal: SealedPrincipal,
        _session_id: WireId<grapt_types::SessionId>,
        _request: crate::wire::SandboxWorktreeConfigRequestDto,
    ) -> ApplicationFuture<
        crate::wire::SandboxWorktreeConfigResponseDto,
        SessionLookupApplicationError,
    > {
        Box::pin(async { Err(sandbox_worktree_config_unsupported()) })
    }

    fn session_subagent_model_get(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<
        crate::wire::SessionSubagentModelResponseDto,
        SessionLookupApplicationError,
    >;

    fn session_subagent_model_set(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: crate::wire::SessionModelSelectDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;

    fn session_subagent_model_clear(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;

    fn session_pending_list(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SessionPendingListResponseDto, SessionLookupApplicationError>;

    fn sandbox_grant_list(
        &self,
        principal: SealedPrincipal,
        session: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<crate::wire::SandboxGrantListResponseDto, PermissionApplicationError>;

    fn sandbox_grant_revoke(
        &self,
        principal: SealedPrincipal,
        session: WireId<grapt_types::SessionId>,
        request: crate::wire::SandboxGrantDto,
    ) -> ApplicationFuture<crate::wire::SandboxGrantRevokeResponseDto, PermissionApplicationError>;

    fn permission_saved_list(
        &self,
        principal: SealedPrincipal,
        project: Option<WireId<grapt_types::ProjectId>>,
    ) -> ApplicationFuture<crate::wire::PermissionSavedListResponseDto, PermissionApplicationError>;

    fn shell_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::ShellListResponseDto, InvalidRequestErrorDto>;

    /// Usage this device recorded, by UTC day and model. A host without a
    /// durable Session store has none to read.
    fn usage_days(
        &self,
        _principal: SealedPrincipal,
        _query: crate::wire::UsageDaysQuery,
    ) -> ApplicationFuture<crate::wire::UsageDaysResponseDto, InvalidRequestErrorDto> {
        Box::pin(async { Err(usage_days_unsupported()) })
    }

    fn form_request_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::FormListResponseDto, InvalidRequestErrorDto>;

    fn question_request_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::QuestionListResponseDto, InvalidRequestErrorDto>;

    fn reference_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::ReferenceListResponseDto, InvalidRequestErrorDto>;

    fn command_inspect(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::CommandInspectionResponseDto, InvalidRequestErrorDto>;

    fn command_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::CommandListResponseDto, InvalidRequestErrorDto>;

    fn skill_list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<crate::wire::SkillListResponseDto, InvalidRequestErrorDto>;

    fn location_get(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<LocationInfoDto, InvalidRequestErrorDto>;

    fn project_list(
        &self,
        principal: SealedPrincipal,
    ) -> ApplicationFuture<ProjectListResponseDto, CatalogApplicationError>;

    fn project_current(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<ProjectCurrentDto, InvalidRequestErrorDto>;

    fn provider_list(
        &self,
        principal: SealedPrincipal,
        query: ProviderLocationQueryDto,
    ) -> ApplicationFuture<ProviderListResponseDto, CatalogApplicationError>;

    fn model_list(
        &self,
        principal: SealedPrincipal,
        query: ModelLocationQueryDto,
    ) -> ApplicationFuture<ModelListResponseDto, CatalogApplicationError>;

    fn model_default(
        &self,
        principal: SealedPrincipal,
        query: ModelDefaultLocationQueryDto,
    ) -> ApplicationFuture<ModelDefaultResponseDto, CatalogApplicationError>;

    fn agent_list(
        &self,
        principal: SealedPrincipal,
        query: crate::wire::AgentLocationQueryDto,
    ) -> ApplicationFuture<AgentListResponseDto, InvalidRequestErrorDto>;

    fn session_list(
        &self,
        principal: SealedPrincipal,
        query: SessionListQueryDto,
    ) -> ApplicationFuture<SessionsResponseDto, SessionListApplicationError>;

    fn session_active(
        &self,
        principal: SealedPrincipal,
        fields: ActiveFields,
    ) -> ApplicationFuture<SessionActiveResponseDto, SessionActiveApplicationError>;

    fn session_create(
        &self,
        principal: SealedPrincipal,
        request: SessionCreateRequestDto,
        launch: Option<grapt_types::SessionLaunch>,
    ) -> ApplicationFuture<SessionResponseDto, SessionCreateApplicationError>;

    fn session_get(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<SessionResponseDto, SessionLookupApplicationError>;

    fn session_delete(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        if_unmodified: bool,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;

    fn session_fork(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: crate::wire::SessionForkRequestDto,
    ) -> ApplicationFuture<SessionResponseDto, SessionLookupApplicationError>;

    fn side_question(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: crate::wire::SideQuestionRequestDto,
    ) -> ApplicationFuture<crate::wire::SideQuestionResponseDto, SessionLookupApplicationError>;

    fn session_messages(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        query: MessageListQueryDto,
        view: MessageListView,
    ) -> ApplicationFuture<SessionMessagesResponseDto, SessionMessagesApplicationError>;

    fn session_message(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        message_id: WireId<grapt_types::MessageId>,
    ) -> ApplicationFuture<crate::wire::SessionMessageResponseDto, SessionMessageApplicationError>;

    fn session_prompt(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: PromptRequestDto,
    ) -> ApplicationFuture<PromptResponseDto, SessionPromptApplicationError>;

    fn session_interrupt(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: InterruptRequestDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError>;

    /// Queue a durable compaction request. It runs in the next input's
    /// first Step; a second request answers with the pending one.
    fn session_compact(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: CompactRequestDto,
    ) -> ApplicationFuture<CompactResponseDto, SessionCompactApplicationError>;

    fn permission_list(
        &self,
        principal: SealedPrincipal,
        query: PermissionLocationQueryDto,
    ) -> ApplicationFuture<PermissionGlobalListResponseDto, PermissionApplicationError>;

    fn session_permission_create(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request: PermissionCreateRequestDto,
    ) -> ApplicationFuture<PermissionCreateResponseDto, PermissionApplicationError>;

    fn session_permission_list(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
    ) -> ApplicationFuture<PermissionListResponseDto, PermissionApplicationError>;

    fn session_permission_get(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request_id: WireId<grapt_types::PermissionId>,
    ) -> ApplicationFuture<PermissionResponseDto, PermissionApplicationError>;

    fn session_permission_reply(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<grapt_types::SessionId>,
        request_id: WireId<grapt_types::PermissionId>,
        request: PermissionReplyRequestDto,
    ) -> ApplicationFuture<NoContent, PermissionApplicationError>;
}
