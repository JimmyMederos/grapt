//! Application dispatch for workspace, MCP, and catalog endpoints.

use axum::http::StatusCode;
use axum::response::Response;

use crate::wire::routes::Endpoint;
use crate::wire::{ApplicationPort, CatalogRequest, McpRequest, WorkspaceRequest};
use crate::SealedPrincipal;

use super::errors::{catalog_error_response, project_list_error_response};
use super::{bad_request, empty_or, json_or};

pub(super) async fn execute_workspace(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: WorkspaceRequest,
) -> Response {
    match request {
        WorkspaceRequest::IntegrationList(query) => json_or(
            application.integration_list(principal, query).await,
            Endpoint::IntegrationList.success_status(),
            bad_request,
        ),
        WorkspaceRequest::PluginList(query) => json_or(
            application.plugin_list(principal, query).await,
            Endpoint::PluginList.success_status(),
            bad_request,
        ),
        WorkspaceRequest::Diff(query) => json_or(
            application.workspace_diff(principal, query).await,
            Endpoint::WorkspaceDiff.success_status(),
            bad_request,
        ),
        WorkspaceRequest::Worktree { query, request } => json_or(
            application
                .workspace_worktree(principal, query, request)
                .await,
            Endpoint::WorkspaceWorktree.success_status(),
            bad_request,
        ),
        WorkspaceRequest::HookImport { query, request } => json_or(
            application.hook_import(principal, query, request).await,
            StatusCode::OK,
            bad_request,
        ),
    }
}

pub(super) async fn execute_mcp(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: McpRequest,
) -> Response {
    match request {
        McpRequest::Inspect(query) => json_or(
            application.mcp_inspect(principal, query).await,
            Endpoint::McpInspect.success_status(),
            bad_request,
        ),
        McpRequest::List(query) => json_or(
            application.mcp_list(principal, query).await,
            Endpoint::McpList.success_status(),
            bad_request,
        ),
        McpRequest::ConfigurationList(query) => json_or(
            application.mcp_configuration_list(principal, query).await,
            Endpoint::McpConfigurationList.success_status(),
            bad_request,
        ),
        McpRequest::Add {
            server,
            query,
            request,
        } => empty_or(
            application.mcp_add(principal, server, query, request).await,
            StatusCode::NO_CONTENT,
            bad_request,
        ),
        McpRequest::Replace { query, request } => empty_or(
            application.mcp_replace(principal, query, request).await,
            StatusCode::NO_CONTENT,
            bad_request,
        ),
        McpRequest::Approval { server, query } => json_or(
            application.mcp_approval(principal, server, query).await,
            StatusCode::OK,
            bad_request,
        ),
        McpRequest::Configuration {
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
        McpRequest::Reconnect { server, query } => empty_or(
            application.mcp_reconnect(principal, server, query).await,
            StatusCode::NO_CONTENT,
            bad_request,
        ),
        McpRequest::Auth {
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
        McpRequest::Content {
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
        McpRequest::Resources(query) => json_or(
            application.mcp_resources(principal, query).await,
            Endpoint::McpResources.success_status(),
            bad_request,
        ),
    }
}

pub(super) async fn execute_catalog(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: CatalogRequest,
) -> Response {
    match request {
        CatalogRequest::ShellList(query) => json_or(
            application.shell_list(principal, query).await,
            Endpoint::ShellList.success_status(),
            bad_request,
        ),
        CatalogRequest::UsageDays(query) => json_or(
            application.usage_days(principal, query).await,
            Endpoint::UsageDays.success_status(),
            bad_request,
        ),
        CatalogRequest::QuestionRequestList(query) => json_or(
            application.question_request_list(principal, query).await,
            Endpoint::QuestionRequestList.success_status(),
            bad_request,
        ),
        CatalogRequest::FormRequestList(query) => json_or(
            application.form_request_list(principal, query).await,
            Endpoint::FormRequestList.success_status(),
            bad_request,
        ),
        CatalogRequest::ReferenceList(query) => json_or(
            application.reference_list(principal, query).await,
            Endpoint::ReferenceList.success_status(),
            bad_request,
        ),
        CatalogRequest::CommandInspect(query) => json_or(
            application.command_inspect(principal, query).await,
            Endpoint::CommandInspect.success_status(),
            bad_request,
        ),
        CatalogRequest::CommandList(query) => json_or(
            application.command_list(principal, query).await,
            Endpoint::CommandList.success_status(),
            bad_request,
        ),
        CatalogRequest::SkillList(query) => json_or(
            application.skill_list(principal, query).await,
            Endpoint::SkillList.success_status(),
            bad_request,
        ),
        CatalogRequest::LocationGet(query) => json_or(
            application.location_get(principal, query).await,
            Endpoint::LocationGet.success_status(),
            bad_request,
        ),
        CatalogRequest::ProjectList => json_or(
            application.project_list(principal).await,
            Endpoint::ProjectList.success_status(),
            project_list_error_response,
        ),
        CatalogRequest::ProjectCurrent(query) => json_or(
            application.project_current(principal, query).await,
            Endpoint::ProjectCurrent.success_status(),
            bad_request,
        ),
        CatalogRequest::ProviderList(query) => json_or(
            application.provider_list(principal, query).await,
            Endpoint::ProviderList.success_status(),
            catalog_error_response,
        ),
        CatalogRequest::ModelList(query) => json_or(
            application.model_list(principal, query).await,
            Endpoint::ModelList.success_status(),
            catalog_error_response,
        ),
        CatalogRequest::ModelDefault(query) => json_or(
            application.model_default(principal, query).await,
            Endpoint::ModelDefault.success_status(),
            catalog_error_response,
        ),
        CatalogRequest::AgentList(query) => json_or(
            application.agent_list(principal, query).await,
            Endpoint::AgentList.success_status(),
            bad_request,
        ),
    }
}
