//! Typed application dispatch and error mapping for the authenticated route set.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::SealedPrincipal;

use super::super::application::{
    ApplicationPort, ApplicationRequest, CatalogApplicationError, FormCancelApplicationError,
    FormCreateApplicationError, FormLookupApplicationError, FormReplyApplicationError,
    PermissionApplicationError, SessionActiveApplicationError, SessionCompactApplicationError,
    SessionCreateApplicationError, SessionListApplicationError, SessionLookupApplicationError,
    SessionMessageApplicationError, SessionMessagesApplicationError, SessionPromptApplicationError,
    SessionReconcileApplicationError, SessionRewindApplicationError, SessionShellApplicationError,
    SessionUndoApplicationError,
};

use super::{json, unavailable_response, ApplicationUnavailable, Endpoint};

struct Dispatcher<'a> {
    application: &'a dyn ApplicationPort,
    principal: SealedPrincipal,
}

impl Dispatcher<'_> {
    async fn global_forms(self, r: ApplicationRequest) -> Response {
        execute_global_forms(self.application, self.principal, r).await
    }
    async fn session_forms(self, r: ApplicationRequest) -> Response {
        execute_session_forms(self.application, self.principal, r).await
    }
    async fn session_config(self, r: ApplicationRequest) -> Response {
        execute_session_config(self.application, self.principal, r).await
    }
    async fn instructions(self, r: ApplicationRequest) -> Response {
        execute_instructions(self.application, self.principal, r).await
    }
    async fn workspace(self, r: ApplicationRequest) -> Response {
        execute_workspace(self.application, self.principal, r).await
    }
    async fn mcp(self, r: ApplicationRequest) -> Response {
        execute_mcp(self.application, self.principal, r).await
    }
    async fn catalog(self, r: ApplicationRequest) -> Response {
        execute_catalog(self.application, self.principal, r).await
    }
    async fn lifecycle(self, r: ApplicationRequest) -> Response {
        execute_session_lifecycle(self.application, self.principal, r).await
    }
    async fn messages(self, r: ApplicationRequest) -> Response {
        execute_session_messages(self.application, self.principal, r).await
    }
    async fn history(self, r: ApplicationRequest) -> Response {
        execute_session_history(self.application, self.principal, r).await
    }
    async fn permissions(self, r: ApplicationRequest) -> Response {
        execute_permissions(self.application, self.principal, r).await
    }
}

pub(super) async fn execute_application(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    use ApplicationRequest as R;
    let d = Dispatcher {
        application,
        principal,
    };
    match request {
        R::HostControl(_)
        | R::GlobalFormGet { .. }
        | R::GlobalFormState { .. }
        | R::GlobalFormReply { .. }
        | R::GlobalFormCancel { .. } => d.global_forms(request).await,
        R::SessionFormList(_)
        | R::SessionFormCreate { .. }
        | R::SessionFormGet { .. }
        | R::SessionFormState { .. }
        | R::SessionFormReply { .. }
        | R::SessionFormCancel { .. } => d.session_forms(request).await,
        R::SessionRename { .. }
        | R::SessionAgentSelect { .. }
        | R::SessionPresetGet(_)
        | R::SessionPresetSelect { .. }
        | R::SessionModelSelect { .. }
        | R::SessionSandboxWorktreeConfigGet(_)
        | R::SessionSandboxWorktreeConfigCreate { .. } => d.session_config(request).await,
        R::SessionSubagentModelGet(_)
        | R::SessionSubagentModelSet { .. }
        | R::SessionSubagentModelClear(_)
        | R::SessionPendingList(_)
        | R::SessionCapabilityPut { .. }
        | R::InstructionEntryList(_)
        | R::InstructionInspect(_)
        | R::InstructionEntryPut { .. }
        | R::InstructionEntryRemove { .. } => d.instructions(request).await,
        R::IntegrationList(_)
        | R::PluginList(_)
        | R::WorkspaceDiff(_)
        | R::WorkspaceWorktree { .. }
        | R::HookImport { .. } => d.workspace(request).await,
        R::McpInspect(_)
        | R::McpList(_)
        | R::McpConfigurationList(_)
        | R::McpAdd { .. }
        | R::McpApproval { .. }
        | R::McpConfiguration { .. }
        | R::McpReconnect { .. }
        | R::McpAuth { .. }
        | R::McpContent { .. }
        | R::McpResources(_) => d.mcp(request).await,
        R::ShellList(_)
        | R::UsageDays(_)
        | R::QuestionRequestList(_)
        | R::FormRequestList(_)
        | R::ReferenceList(_)
        | R::CommandInspect(_)
        | R::CommandList(_)
        | R::SkillList(_)
        | R::LocationGet(_)
        | R::ProjectList
        | R::ProjectCurrent(_)
        | R::ProviderList(_)
        | R::ModelList(_)
        | R::ModelDefault(_)
        | R::AgentList(_) => d.catalog(request).await,
        R::SessionList(_)
        | R::SessionActive
        | R::SessionCreate { .. }
        | R::SessionGet(_)
        | R::SessionDelete(_)
        | R::SideQuestion { .. }
        | R::SessionFork { .. } => d.lifecycle(request).await,
        R::SessionMessages { .. }
        | R::SessionSnapshot { .. }
        | R::SessionMessage { .. }
        | R::SessionPrompt { .. }
        | R::SessionInterrupt { .. } => d.messages(request).await,
        R::SessionRewindPreview { .. }
        | R::SessionRewind { .. }
        | R::SessionReconcile { .. }
        | R::SessionUndoPreview { .. }
        | R::SessionUndo { .. }
        | R::SessionRedoPreview { .. }
        | R::SessionRedo { .. }
        | R::SessionShell { .. }
        | R::SessionCompact { .. } => d.history(request).await,
        R::SandboxGrantList(_)
        | R::SandboxGrantRevoke { .. }
        | R::PermissionSavedList(_)
        | R::PermissionList(_)
        | R::SessionPermissionCreate { .. }
        | R::SessionPermissionList(_)
        | R::SessionPermissionGet { .. }
        | R::SessionPermissionReply { .. } => d.permissions(request).await,
    }
}

fn json_or<T: serde::Serialize, E>(
    result: Result<T, E>,
    status: StatusCode,
    on_err: impl FnOnce(E) -> Response,
) -> Response {
    match result {
        Ok(value) => json(status, &value),
        Err(error) => on_err(error),
    }
}

fn empty_or<T, E>(
    result: Result<T, E>,
    status: StatusCode,
    on_err: impl FnOnce(E) -> Response,
) -> Response {
    match result {
        Ok(_) => status.into_response(),
        Err(error) => on_err(error),
    }
}

fn bad_request<E: serde::Serialize>(error: E) -> Response {
    json(StatusCode::BAD_REQUEST, &error)
}

async fn execute_global_forms(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::HostControl(request) => json_or(
            application.host_control(principal, request).await,
            StatusCode::OK,
            session_prompt_error_response,
        ),
        ApplicationRequest::GlobalFormGet { form_id, query } => json_or(
            application.global_form_get(principal, form_id, query).await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        ApplicationRequest::GlobalFormState { form_id, query } => json_or(
            application
                .global_form_state(principal, form_id, query)
                .await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        ApplicationRequest::GlobalFormReply {
            form_id,
            query,
            request,
        } => empty_or(
            application
                .global_form_reply(principal, form_id, query, request)
                .await,
            StatusCode::NO_CONTENT,
            form_reply_error_response,
        ),
        ApplicationRequest::GlobalFormCancel { form_id, query } => empty_or(
            application
                .global_form_cancel(principal, form_id, query)
                .await,
            StatusCode::NO_CONTENT,
            form_cancel_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_session_forms(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionFormList(session) => json_or(
            application.session_form_list(principal, session).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionFormCreate {
            session_id,
            request,
        } => json_or(
            application
                .session_form_create(principal, session_id, request)
                .await,
            StatusCode::OK,
            form_create_error_response,
        ),
        ApplicationRequest::SessionFormGet {
            session_id,
            form_id,
        } => json_or(
            application
                .session_form_get(principal, session_id, form_id)
                .await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        ApplicationRequest::SessionFormState {
            session_id,
            form_id,
        } => json_or(
            application
                .session_form_state(principal, session_id, form_id)
                .await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        ApplicationRequest::SessionFormReply {
            session_id,
            form_id,
            request,
        } => empty_or(
            application
                .session_form_reply(principal, session_id, form_id, request)
                .await,
            StatusCode::NO_CONTENT,
            form_reply_error_response,
        ),
        ApplicationRequest::SessionFormCancel {
            session_id,
            form_id,
        } => empty_or(
            application
                .session_form_cancel(principal, session_id, form_id)
                .await,
            StatusCode::NO_CONTENT,
            form_cancel_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_session_config(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionRename {
            session_id,
            request,
        } => empty_or(
            application
                .session_rename(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionAgentSelect {
            session_id,
            request,
        } => empty_or(
            application
                .session_agent_select(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionPresetGet(session) => json_or(
            application.session_preset_get(principal, session).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionPresetSelect {
            session_id,
            request,
        } => empty_or(
            application
                .session_preset_select(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionModelSelect {
            session_id,
            request,
        } => empty_or(
            application
                .session_model_select(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionSandboxWorktreeConfigGet(session) => json_or(
            application
                .session_sandbox_worktree_config_get(principal, session)
                .await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionSandboxWorktreeConfigCreate {
            session_id,
            request,
        } => json_or(
            application
                .session_sandbox_worktree_config_create(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_instructions(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionSubagentModelGet(session) => json_or(
            application
                .session_subagent_model_get(principal, session)
                .await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionSubagentModelSet {
            session_id,
            request,
        } => empty_or(
            application
                .session_subagent_model_set(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionSubagentModelClear(session) => empty_or(
            application
                .session_subagent_model_clear(principal, session)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionPendingList(session) => json_or(
            application.session_pending_list(principal, session).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionCapabilityPut {
            session_id,
            request,
        } => empty_or(
            application
                .session_capability_put(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::InstructionEntryList(session_id) => json_or(
            application
                .instruction_entry_list(principal, session_id)
                .await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::InstructionInspect(session_id) => json_or(
            application.instruction_inspect(principal, session_id).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::InstructionEntryPut {
            session_id,
            key,
            request,
        } => empty_or(
            application
                .instruction_entry_put(principal, session_id, key, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::InstructionEntryRemove { session_id, key } => empty_or(
            application
                .instruction_entry_remove(principal, session_id, key)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_workspace(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::IntegrationList(query) => json_or(
            application.integration_list(principal, query).await,
            Endpoint::IntegrationList.success_status(),
            bad_request,
        ),
        ApplicationRequest::PluginList(query) => json_or(
            application.plugin_list(principal, query).await,
            Endpoint::PluginList.success_status(),
            bad_request,
        ),
        ApplicationRequest::WorkspaceDiff(query) => json_or(
            application.workspace_diff(principal, query).await,
            Endpoint::WorkspaceDiff.success_status(),
            bad_request,
        ),
        ApplicationRequest::WorkspaceWorktree { query, request } => json_or(
            application
                .workspace_worktree(principal, query, request)
                .await,
            Endpoint::WorkspaceWorktree.success_status(),
            bad_request,
        ),
        ApplicationRequest::HookImport { query, request } => json_or(
            application.hook_import(principal, query, request).await,
            StatusCode::OK,
            bad_request,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_mcp(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::McpInspect(query) => json_or(
            application.mcp_inspect(principal, query).await,
            Endpoint::McpInspect.success_status(),
            bad_request,
        ),
        ApplicationRequest::McpList(query) => json_or(
            application.mcp_list(principal, query).await,
            Endpoint::McpList.success_status(),
            bad_request,
        ),
        ApplicationRequest::McpConfigurationList(query) => json_or(
            application.mcp_configuration_list(principal, query).await,
            Endpoint::McpConfigurationList.success_status(),
            bad_request,
        ),
        ApplicationRequest::McpAdd {
            server,
            query,
            request,
        } => empty_or(
            application.mcp_add(principal, server, query, request).await,
            StatusCode::NO_CONTENT,
            bad_request,
        ),
        ApplicationRequest::McpApproval { server, query } => json_or(
            application.mcp_approval(principal, server, query).await,
            StatusCode::OK,
            bad_request,
        ),
        ApplicationRequest::McpConfiguration {
            server,
            query,
            request,
        } => empty_or(
            application
                .mcp_configuration(principal, server, query, request)
                .await,
            StatusCode::NO_CONTENT,
            bad_request,
        ),
        ApplicationRequest::McpReconnect { server, query } => empty_or(
            application.mcp_reconnect(principal, server, query).await,
            StatusCode::NO_CONTENT,
            bad_request,
        ),
        ApplicationRequest::McpAuth {
            server,
            query,
            request,
        } => json_or(
            application
                .mcp_auth(principal, server, query, request)
                .await,
            Endpoint::McpAuth.success_status(),
            bad_request,
        ),
        ApplicationRequest::McpContent {
            server,
            query,
            request,
        } => json_or(
            application
                .mcp_content(principal, server, query, request)
                .await,
            Endpoint::McpContent.success_status(),
            bad_request,
        ),
        ApplicationRequest::McpResources(query) => json_or(
            application.mcp_resources(principal, query).await,
            Endpoint::McpResources.success_status(),
            bad_request,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_catalog(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::ShellList(query) => json_or(
            application.shell_list(principal, query).await,
            Endpoint::ShellList.success_status(),
            bad_request,
        ),
        ApplicationRequest::UsageDays(query) => json_or(
            application.usage_days(principal, query).await,
            Endpoint::UsageDays.success_status(),
            bad_request,
        ),
        ApplicationRequest::QuestionRequestList(query) => json_or(
            application.question_request_list(principal, query).await,
            Endpoint::QuestionRequestList.success_status(),
            bad_request,
        ),
        ApplicationRequest::FormRequestList(query) => json_or(
            application.form_request_list(principal, query).await,
            Endpoint::FormRequestList.success_status(),
            bad_request,
        ),
        ApplicationRequest::ReferenceList(query) => json_or(
            application.reference_list(principal, query).await,
            Endpoint::ReferenceList.success_status(),
            bad_request,
        ),
        ApplicationRequest::CommandInspect(query) => json_or(
            application.command_inspect(principal, query).await,
            Endpoint::CommandInspect.success_status(),
            bad_request,
        ),
        ApplicationRequest::CommandList(query) => json_or(
            application.command_list(principal, query).await,
            Endpoint::CommandList.success_status(),
            bad_request,
        ),
        ApplicationRequest::SkillList(query) => json_or(
            application.skill_list(principal, query).await,
            Endpoint::SkillList.success_status(),
            bad_request,
        ),
        ApplicationRequest::LocationGet(query) => json_or(
            application.location_get(principal, query).await,
            Endpoint::LocationGet.success_status(),
            bad_request,
        ),
        ApplicationRequest::ProjectList => json_or(
            application.project_list(principal).await,
            Endpoint::ProjectList.success_status(),
            project_list_error_response,
        ),
        ApplicationRequest::ProjectCurrent(query) => json_or(
            application.project_current(principal, query).await,
            Endpoint::ProjectCurrent.success_status(),
            bad_request,
        ),
        ApplicationRequest::ProviderList(query) => json_or(
            application.provider_list(principal, query).await,
            Endpoint::ProviderList.success_status(),
            catalog_error_response,
        ),
        ApplicationRequest::ModelList(query) => json_or(
            application.model_list(principal, query).await,
            Endpoint::ModelList.success_status(),
            catalog_error_response,
        ),
        ApplicationRequest::ModelDefault(query) => json_or(
            application.model_default(principal, query).await,
            Endpoint::ModelDefault.success_status(),
            catalog_error_response,
        ),
        ApplicationRequest::AgentList(query) => json_or(
            application.agent_list(principal, query).await,
            Endpoint::AgentList.success_status(),
            bad_request,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_session_lifecycle(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionList(query) => json_or(
            application.session_list(principal, query).await,
            Endpoint::SessionList.success_status(),
            session_list_error_response,
        ),
        ApplicationRequest::SessionActive => json_or(
            application.session_active(principal).await,
            Endpoint::SessionActive.success_status(),
            session_active_error_response,
        ),
        ApplicationRequest::SessionCreate { request, launch } => json_or(
            application.session_create(principal, request, launch).await,
            Endpoint::SessionCreate.success_status(),
            session_create_error_response,
        ),
        ApplicationRequest::SessionGet(session_id) => json_or(
            application.session_get(principal, session_id).await,
            Endpoint::SessionGet.success_status(),
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionDelete(session_id) => empty_or(
            application.session_delete(principal, session_id).await,
            Endpoint::SessionDelete.success_status(),
            session_lookup_error_response,
        ),
        ApplicationRequest::SideQuestion {
            session_id,
            request,
        } => json_or(
            application
                .side_question(principal, session_id, request)
                .await,
            Endpoint::SideQuestion.success_status(),
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionFork {
            session_id,
            request,
        } => json_or(
            application
                .session_fork(principal, session_id, request)
                .await,
            Endpoint::SessionFork.success_status(),
            session_lookup_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_session_messages(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionMessages {
            session_id,
            query,
            view,
        } => json_or(
            application
                .session_messages(principal, session_id, query, view)
                .await,
            Endpoint::SessionMessages.success_status(),
            session_messages_error_response,
        ),
        ApplicationRequest::SessionSnapshot { session_id } => json_or(
            application.session_snapshot(principal, session_id).await,
            Endpoint::SessionSnapshot.success_status(),
            session_messages_error_response,
        ),
        ApplicationRequest::SessionMessage {
            session_id,
            message_id,
        } => json_or(
            application
                .session_message(principal, session_id, message_id)
                .await,
            Endpoint::SessionMessage.success_status(),
            session_message_error_response,
        ),
        ApplicationRequest::SessionPrompt {
            session_id,
            request,
        } => json_or(
            application
                .session_prompt(principal, session_id, request)
                .await,
            Endpoint::SessionPrompt.success_status(),
            session_prompt_error_response,
        ),
        ApplicationRequest::SessionInterrupt {
            session_id,
            request,
        } => empty_or(
            application
                .session_interrupt(principal, session_id, request)
                .await,
            Endpoint::SessionInterrupt.success_status(),
            session_lookup_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_session_history(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionRewindPreview {
            session_id,
            request,
        } => json_or(
            application
                .session_rewind_preview(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_rewind_error_response,
        ),
        ApplicationRequest::SessionRewind {
            session_id,
            request,
        } => json_or(
            application
                .session_rewind(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_rewind_error_response,
        ),
        ApplicationRequest::SessionReconcile {
            session_id,
            request,
        } => json_or(
            application
                .session_reconcile(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_reconcile_error_response,
        ),
        ApplicationRequest::SessionUndoPreview {
            session_id,
            request,
        } => json_or(
            application
                .session_undo_preview(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        ApplicationRequest::SessionUndo {
            session_id,
            request,
        } => json_or(
            application
                .session_undo(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        ApplicationRequest::SessionRedoPreview {
            session_id,
            request,
        } => json_or(
            application
                .session_redo_preview(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        ApplicationRequest::SessionRedo {
            session_id,
            request,
        } => json_or(
            application
                .session_redo(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        ApplicationRequest::SessionShell {
            session_id,
            request,
        } => empty_or(
            application
                .session_shell(principal, session_id, request)
                .await,
            Endpoint::SessionShell.success_status(),
            session_shell_error_response,
        ),
        ApplicationRequest::SessionCompact {
            session_id,
            request,
        } => json_or(
            application
                .session_compact(principal, session_id, request)
                .await,
            Endpoint::SessionCompact.success_status(),
            session_compact_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

async fn execute_permissions(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SandboxGrantList(session) => json_or(
            application.sandbox_grant_list(principal, session).await,
            StatusCode::OK,
            permission_error_response,
        ),
        ApplicationRequest::SandboxGrantRevoke { session, request } => json_or(
            application
                .sandbox_grant_revoke(principal, session, request)
                .await,
            StatusCode::OK,
            permission_error_response,
        ),
        ApplicationRequest::PermissionSavedList(project) => json_or(
            application.permission_saved_list(principal, project).await,
            StatusCode::OK,
            permission_error_response,
        ),
        ApplicationRequest::PermissionList(query) => json_or(
            application.permission_list(principal, query).await,
            Endpoint::PermissionList.success_status(),
            permission_error_response,
        ),
        ApplicationRequest::SessionPermissionCreate {
            session_id,
            request,
        } => json_or(
            application
                .session_permission_create(principal, session_id, request)
                .await,
            Endpoint::SessionPermissionCreate.success_status(),
            permission_error_response,
        ),
        ApplicationRequest::SessionPermissionList(session_id) => json_or(
            application
                .session_permission_list(principal, session_id)
                .await,
            Endpoint::SessionPermissionList.success_status(),
            permission_error_response,
        ),
        ApplicationRequest::SessionPermissionGet {
            session_id,
            request_id,
        } => json_or(
            application
                .session_permission_get(principal, session_id, request_id)
                .await,
            Endpoint::SessionPermissionGet.success_status(),
            permission_error_response,
        ),
        ApplicationRequest::SessionPermissionReply {
            session_id,
            request_id,
            request,
        } => empty_or(
            application
                .session_permission_reply(principal, session_id, request_id, request)
                .await,
            Endpoint::SessionPermissionReply.success_status(),
            permission_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

fn session_message_error_response(error: SessionMessageApplicationError) -> Response {
    match error {
        SessionMessageApplicationError::Unavailable => history_read_unavailable(),
        SessionMessageApplicationError::InvalidRequest(error) => {
            json(StatusCode::BAD_REQUEST, &error)
        }
        SessionMessageApplicationError::SessionNotFound(error) => {
            json(StatusCode::NOT_FOUND, &error)
        }
        SessionMessageApplicationError::MessageNotFound(error) => {
            json(StatusCode::NOT_FOUND, &error)
        }
        SessionMessageApplicationError::Unknown(error) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &error)
        }
    }
}

pub(super) fn catalog_error_response(error: CatalogApplicationError) -> Response {
    match error {
        CatalogApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        CatalogApplicationError::Unavailable(value) => unavailable_response(Ok(value)),
    }
}

/// A listing refused for want of a free reader is retried shortly.
pub(super) fn project_list_error_response(error: CatalogApplicationError) -> Response {
    let retry = matches!(error, CatalogApplicationError::Unavailable(_));
    let mut response = catalog_error_response(error);
    if retry {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("1"),
        );
    }
    response
}

fn history_read_unavailable() -> Response {
    retryable_unavailable("history-read")
}

fn retryable_unavailable(service: &'static str) -> Response {
    let mut response = unavailable_response(ApplicationUnavailable::try_new(service));
    response.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("1"),
    );
    response
}

/// A reader that was busy is a transient wait, never a bad request.
///
/// This is the active-session twin of [`history_read_unavailable`]: the same 503
/// and the same `Retry-After`, because a caller that retries on one must retry on
/// the other. Only a genuinely unacceptable request stays a 400.
pub(super) fn session_active_error_response(error: SessionActiveApplicationError) -> Response {
    match error {
        SessionActiveApplicationError::Busy => history_read_unavailable(),
        SessionActiveApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
    }
}

/// A create the writer could not take is retried shortly, like a busy read.
pub(super) fn session_create_error_response(error: SessionCreateApplicationError) -> Response {
    match error {
        SessionCreateApplicationError::Unavailable => retryable_unavailable("session-create"),
        SessionCreateApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
    }
}

pub(super) fn session_list_error_response(error: SessionListApplicationError) -> Response {
    match error {
        SessionListApplicationError::Unavailable => history_read_unavailable(),
        SessionListApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        SessionListApplicationError::InvalidCursor(value) => json(StatusCode::BAD_REQUEST, &value),
    }
}

pub(super) fn session_lookup_error_response(error: SessionLookupApplicationError) -> Response {
    match error {
        SessionLookupApplicationError::Unavailable => history_read_unavailable(),
        SessionLookupApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionLookupApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
    }
}

pub(super) fn session_messages_error_response(error: SessionMessagesApplicationError) -> Response {
    match error {
        SessionMessagesApplicationError::Unavailable => history_read_unavailable(),
        SessionMessagesApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionMessagesApplicationError::InvalidCursor(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionMessagesApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionMessagesApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(super) fn session_prompt_error_response(error: SessionPromptApplicationError) -> Response {
    match error {
        SessionPromptApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionPromptApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionPromptApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
    }
}

pub(super) fn session_compact_error_response(error: SessionCompactApplicationError) -> Response {
    match error {
        SessionCompactApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionCompactApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionCompactApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
    }
}

pub(super) fn form_create_error_response(error: FormCreateApplicationError) -> Response {
    match error {
        FormCreateApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        FormCreateApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormCreateApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        FormCreateApplicationError::Unavailable => retryable_unavailable("form"),
        FormCreateApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(super) fn form_lookup_error_response(error: FormLookupApplicationError) -> Response {
    match error {
        FormLookupApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        FormLookupApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormLookupApplicationError::FormNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormLookupApplicationError::Unavailable => retryable_unavailable("form"),
    }
}

// The frozen form statuses distinguish a missing form (404), a form that has
// already settled (409), and an answer the client can correct (400).
pub(super) fn form_reply_error_response(error: FormReplyApplicationError) -> Response {
    match error {
        FormReplyApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        FormReplyApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormReplyApplicationError::FormNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormReplyApplicationError::FormAlreadySettled(value) => json(StatusCode::CONFLICT, &value),
        FormReplyApplicationError::FormInvalidAnswer(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        FormReplyApplicationError::Unavailable => retryable_unavailable("form"),
        FormReplyApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(super) fn form_cancel_error_response(error: FormCancelApplicationError) -> Response {
    match error {
        FormCancelApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        FormCancelApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormCancelApplicationError::FormNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormCancelApplicationError::FormAlreadySettled(value) => json(StatusCode::CONFLICT, &value),
        FormCancelApplicationError::Unavailable => retryable_unavailable("form"),
        FormCancelApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(super) fn permission_error_response(error: PermissionApplicationError) -> Response {
    match error {
        PermissionApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        PermissionApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        PermissionApplicationError::PermissionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        PermissionApplicationError::PermissionNotLive(value) => json(StatusCode::CONFLICT, &value),
        PermissionApplicationError::Unavailable(value) => unavailable_response(Ok(value)),
        PermissionApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

fn session_rewind_error_response(error: SessionRewindApplicationError) -> Response {
    match error {
        SessionRewindApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionRewindApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionRewindApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        SessionRewindApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

fn session_undo_error_response(error: SessionUndoApplicationError) -> Response {
    match error {
        SessionUndoApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        SessionUndoApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        SessionUndoApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        SessionUndoApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

/// The frozen operation declares 400 and 404. A Session busy with a turn
/// answers 409 and an unrecorded run 500, as the sibling session commands do.
pub(super) fn session_shell_error_response(error: SessionShellApplicationError) -> Response {
    match error {
        SessionShellApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionShellApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        SessionShellApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        SessionShellApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

fn session_reconcile_error_response(error: SessionReconcileApplicationError) -> Response {
    match error {
        SessionReconcileApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionReconcileApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionReconcileApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        SessionReconcileApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}
