//! Request decoding for host control, instructions, workspace, MCP, and catalog endpoints.

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;

use crate::wire::application::{
    ApplicationRequest, CatalogRequest, InstructionRequest, McpRequest, SessionConfigRequest,
    WorkspaceRequest,
};
use crate::wire::query::{self, QueryError};
use crate::wire::request_body::{body, mcp_replace_body};
use crate::wire::{self as wire};

use super::{
    mcp_server_name, message_id, no_query, query_error_response, session_only, CatalogEndpoint,
    HostControlEndpoint, HostInstructionEndpoint, InstructionEntryEndpoint, McpServerEndpoint,
    WorkspaceMcpEndpoint,
};

pub(super) async fn decode_host_and_instructions(
    endpoint: HostInstructionEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    match endpoint {
        HostInstructionEndpoint::HostInput => (|| {
            let session = session_only(&request)?;
            let input = message_id(request.uri().path())?;
            Ok(ApplicationRequest::HostControl(
                wire::HostControlRequest::Input { session, input },
            ))
        })()
        .map_err(query_error_response),
        HostInstructionEndpoint::SessionCapabilityPut => {
            let session_id = session_only(&request).map_err(query_error_response)?;
            let request = body::<wire::SessionCapabilityPutDto>(request).await?;
            Ok(ApplicationRequest::SessionConfig(
                SessionConfigRequest::CapabilityPut {
                    session_id,
                    request,
                },
            ))
        }
        HostInstructionEndpoint::InstructionEntryList => session_only(&request)
            .map(InstructionRequest::EntryList)
            .map(ApplicationRequest::Instruction)
            .map_err(query_error_response),
        HostInstructionEndpoint::InstructionInspect => session_only(&request)
            .map(InstructionRequest::Inspect)
            .map(ApplicationRequest::Instruction)
            .map_err(query_error_response),
        HostInstructionEndpoint::SessionContext => session_only(&request)
            .map(InstructionRequest::Context)
            .map(ApplicationRequest::Instruction)
            .map_err(query_error_response),
    }
}

pub(super) async fn decode_host_control(
    endpoint: HostControlEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session = session_only(&request).map_err(query_error_response)?;
    let control = match endpoint {
        HostControlEndpoint::NoticeBinding => wire::HostControlRequest::Binding { session },
        HostControlEndpoint::NativeMailResume => {
            let request = body::<wire::NativeMailResumeRequestDto>(request).await?;
            wire::HostControlRequest::Resume { session, request }
        }
        HostControlEndpoint::Notice => {
            let request = body::<wire::NativeNoticeRequestDto>(request).await?;
            wire::HostControlRequest::Notice { session, request }
        }
    };
    Ok(ApplicationRequest::HostControl(control))
}

pub(super) async fn decode_instruction_entry(
    endpoint: InstructionEntryEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let session_id = session_only(&request).map_err(query_error_response)?;
    let encoded = request
        .uri()
        .path()
        .trim_start_matches('/')
        .split('/')
        .nth(5)
        .ok_or_else(|| query_error_response(QueryError::InvalidValue { field: "key" }))?;
    let raw = query::percent_decode(encoded).map_err(query_error_response)?;
    let key = wire::InstructionEntryKeyDto::parse(raw)
        .ok_or_else(|| query_error_response(QueryError::InvalidValue { field: "key" }))?;
    let instruction = match endpoint {
        InstructionEntryEndpoint::InstructionEntryRemove => {
            InstructionRequest::EntryRemove { session_id, key }
        }
        InstructionEntryEndpoint::InstructionEntryPut => {
            let request = body::<wire::InstructionEntryPutDto>(request).await?;
            InstructionRequest::EntryPut {
                session_id,
                key,
                request,
            }
        }
    };
    Ok(ApplicationRequest::Instruction(instruction))
}

pub(super) async fn decode_workspace_and_mcp(
    endpoint: WorkspaceMcpEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    match endpoint {
        WorkspaceMcpEndpoint::IntegrationList => query::project_current(raw_query)
            .map(WorkspaceRequest::IntegrationList)
            .map(ApplicationRequest::Workspace)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::PluginList => query::project_current(raw_query)
            .map(WorkspaceRequest::PluginList)
            .map(ApplicationRequest::Workspace)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::WorkspaceDiff => query::project_current(raw_query)
            .map(WorkspaceRequest::Diff)
            .map(ApplicationRequest::Workspace)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::WorkspaceWorktree => match query::project_current(raw_query) {
            Ok(query) => body::<wire::WorkspaceWorktreeRequestDto>(request)
                .await
                .map(|request| {
                    ApplicationRequest::Workspace(WorkspaceRequest::Worktree { query, request })
                }),
            Err(error) => Err(query_error_response(error)),
        },
        WorkspaceMcpEndpoint::McpInspect => query::mcp_catalog(raw_query)
            .map(McpRequest::Inspect)
            .map(ApplicationRequest::Mcp)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::McpList => query::mcp_catalog(raw_query)
            .map(McpRequest::List)
            .map(ApplicationRequest::Mcp)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::McpReplace => match query::mcp_catalog(raw_query) {
            Ok(query) => mcp_replace_body(request)
                .await
                .map(|request| ApplicationRequest::Mcp(McpRequest::Replace { query, request })),
            Err(error) => Err(query_error_response(error)),
        },
        WorkspaceMcpEndpoint::McpConfigurationList => query::mcp_catalog(raw_query)
            .map(McpRequest::ConfigurationList)
            .map(ApplicationRequest::Mcp)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::McpResources => query::mcp_catalog(raw_query)
            .map(McpRequest::Resources)
            .map(ApplicationRequest::Mcp)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::HookImport => match query::mcp_catalog(raw_query) {
            Ok(query) => body::<wire::HookImportRequestDto>(request)
                .await
                .map(|request| {
                    ApplicationRequest::Workspace(WorkspaceRequest::HookImport { query, request })
                }),
            Err(error) => Err(query_error_response(error)),
        },
    }
}

pub(super) async fn decode_mcp_server_request(
    endpoint: McpServerEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    let (max_len, reject_control) = match endpoint {
        McpServerEndpoint::Add => (1_024, false),
        McpServerEndpoint::Approval
        | McpServerEndpoint::Configuration
        | McpServerEndpoint::Reconnect
        | McpServerEndpoint::Auth
        | McpServerEndpoint::Content => (256, true),
    };
    let server = mcp_server_name(request.uri().path(), max_len, reject_control)
        .map_err(query_error_response)?;
    let query = query::mcp_catalog(raw_query).map_err(query_error_response)?;
    let mcp = match endpoint {
        McpServerEndpoint::Add => McpRequest::Add {
            server,
            query,
            request: body::<wire::McpAddRequestDto>(request).await?,
        },
        McpServerEndpoint::Approval => McpRequest::Approval { server, query },
        McpServerEndpoint::Configuration => McpRequest::Configuration {
            server,
            query,
            request: body::<wire::McpConfigurationRequestDto>(request).await?,
        },
        McpServerEndpoint::Reconnect => McpRequest::Reconnect { server, query },
        McpServerEndpoint::Auth => McpRequest::Auth {
            server,
            query,
            request: body::<wire::McpAuthRequestDto>(request).await?,
        },
        McpServerEndpoint::Content => McpRequest::Content {
            server,
            query,
            request: body::<wire::McpContentRequestDto>(request).await?,
        },
    };
    Ok(ApplicationRequest::Mcp(mcp))
}

pub(super) fn decode_catalog(
    endpoint: CatalogEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, QueryError> {
    let raw_query = request.uri().query();
    let catalog = match endpoint {
        CatalogEndpoint::ShellList => {
            query::project_current(raw_query).map(CatalogRequest::ShellList)
        }
        CatalogEndpoint::UsageDays => query::usage_days(raw_query).map(CatalogRequest::UsageDays),
        CatalogEndpoint::QuestionRequestList => {
            query::project_current(raw_query).map(CatalogRequest::QuestionRequestList)
        }
        CatalogEndpoint::FormRequestList => {
            query::project_current(raw_query).map(CatalogRequest::FormRequestList)
        }
        CatalogEndpoint::ReferenceList => {
            query::project_current(raw_query).map(CatalogRequest::ReferenceList)
        }
        CatalogEndpoint::CommandInspect => {
            query::mcp_catalog(raw_query).map(CatalogRequest::CommandInspect)
        }
        CatalogEndpoint::CommandList => {
            query::project_current(raw_query).map(CatalogRequest::CommandList)
        }
        CatalogEndpoint::SkillList => {
            query::project_current(raw_query).map(CatalogRequest::SkillList)
        }
        CatalogEndpoint::LocationGet => {
            query::project_current(raw_query).map(CatalogRequest::LocationGet)
        }
        CatalogEndpoint::ProjectList => no_query(raw_query).map(|()| CatalogRequest::ProjectList),
        CatalogEndpoint::ProjectCurrent => {
            query::project_current(raw_query).map(CatalogRequest::ProjectCurrent)
        }
        CatalogEndpoint::ProviderList => {
            query::provider_list(raw_query).map(CatalogRequest::ProviderList)
        }
        CatalogEndpoint::ModelList => query::model_list(raw_query).map(CatalogRequest::ModelList),
        CatalogEndpoint::ModelDefault => {
            query::model_default(raw_query).map(CatalogRequest::ModelDefault)
        }
        CatalogEndpoint::AgentList => query::agent_list(raw_query).map(CatalogRequest::AgentList),
    }?;
    Ok(ApplicationRequest::Catalog(catalog))
}
