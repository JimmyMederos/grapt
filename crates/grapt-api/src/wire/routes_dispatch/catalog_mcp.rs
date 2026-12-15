//! Application dispatch for workspace, MCP, and catalog endpoints.

use axum::http::StatusCode;
use axum::response::Response;

use crate::wire::routes::Endpoint;
use crate::wire::{ApplicationPort, ApplicationRequest};
use crate::SealedPrincipal;

use super::errors::{catalog_error_response, project_list_error_response};
use super::{bad_request, empty_or, json_or};

pub(super) async fn execute_workspace(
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

pub(super) async fn execute_mcp(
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

pub(super) async fn execute_catalog(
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
