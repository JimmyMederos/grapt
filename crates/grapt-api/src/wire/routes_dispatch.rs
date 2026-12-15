//! Typed application dispatch and error mapping for the authenticated route set.

#[path = "routes_dispatch/catalog_mcp.rs"]
mod catalog_mcp;
#[path = "routes_dispatch/errors.rs"]
mod errors;
#[path = "routes_dispatch/forms_config.rs"]
mod forms_config;
#[path = "routes_dispatch/session.rs"]
mod session;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::wire::response::json;
use crate::wire::{ApplicationPort, ApplicationRequest};
use crate::SealedPrincipal;

use catalog_mcp::{execute_catalog, execute_mcp, execute_workspace};
#[cfg(test)]
pub(super) use errors::{
    catalog_error_response, form_cancel_error_response, form_create_error_response,
    form_lookup_error_response, form_reply_error_response, permission_error_response,
    project_list_error_response, session_active_error_response, session_list_error_response,
    session_lookup_error_response, session_messages_error_response, session_prompt_error_response,
    session_shell_error_response,
};
use forms_config::{
    execute_global_forms, execute_instructions, execute_session_config, execute_session_forms,
};
use session::{
    execute_permissions, execute_session_history, execute_session_lifecycle,
    execute_session_messages,
};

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
