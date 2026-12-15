//! Request decoding for host control, instructions, workspace, MCP, and catalog endpoints.

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;

use crate::wire::application::ApplicationRequest;
use crate::wire::query::{self, QueryError};
use crate::wire::request_body::body;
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
            Ok(ApplicationRequest::SessionCapabilityPut {
                session_id,
                request,
            })
        }
        HostInstructionEndpoint::InstructionEntryList => session_only(&request)
            .map(ApplicationRequest::InstructionEntryList)
            .map_err(query_error_response),
        HostInstructionEndpoint::InstructionInspect => session_only(&request)
            .map(ApplicationRequest::InstructionInspect)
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
    match endpoint {
        InstructionEntryEndpoint::InstructionEntryRemove => {
            Ok(ApplicationRequest::InstructionEntryRemove { session_id, key })
        }
        InstructionEntryEndpoint::InstructionEntryPut => {
            let request = body::<wire::InstructionEntryPutDto>(request).await?;
            Ok(ApplicationRequest::InstructionEntryPut {
                session_id,
                key,
                request,
            })
        }
    }
}

pub(super) async fn decode_workspace_and_mcp(
    endpoint: WorkspaceMcpEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, Response> {
    let raw_query = request.uri().query();
    match endpoint {
        WorkspaceMcpEndpoint::IntegrationList => query::project_current(raw_query)
            .map(ApplicationRequest::IntegrationList)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::PluginList => query::project_current(raw_query)
            .map(ApplicationRequest::PluginList)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::WorkspaceDiff => query::project_current(raw_query)
            .map(ApplicationRequest::WorkspaceDiff)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::WorkspaceWorktree => match query::project_current(raw_query) {
            Ok(query) => body::<wire::WorkspaceWorktreeRequestDto>(request)
                .await
                .map(|request| ApplicationRequest::WorkspaceWorktree { query, request }),
            Err(error) => Err(query_error_response(error)),
        },
        WorkspaceMcpEndpoint::McpInspect => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpInspect)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::McpList => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpList)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::McpConfigurationList => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpConfigurationList)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::McpResources => query::mcp_catalog(raw_query)
            .map(ApplicationRequest::McpResources)
            .map_err(query_error_response),
        WorkspaceMcpEndpoint::HookImport => match query::mcp_catalog(raw_query) {
            Ok(query) => body::<wire::HookImportRequestDto>(request)
                .await
                .map(|request| ApplicationRequest::HookImport { query, request }),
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
    match endpoint {
        McpServerEndpoint::Add => Ok(ApplicationRequest::McpAdd {
            server,
            query,
            request: body::<wire::McpAddRequestDto>(request).await?,
        }),
        McpServerEndpoint::Approval => Ok(ApplicationRequest::McpApproval { server, query }),
        McpServerEndpoint::Configuration => Ok(ApplicationRequest::McpConfiguration {
            server,
            query,
            request: body::<wire::McpConfigurationRequestDto>(request).await?,
        }),
        McpServerEndpoint::Reconnect => Ok(ApplicationRequest::McpReconnect { server, query }),
        McpServerEndpoint::Auth => Ok(ApplicationRequest::McpAuth {
            server,
            query,
            request: body::<wire::McpAuthRequestDto>(request).await?,
        }),
        McpServerEndpoint::Content => Ok(ApplicationRequest::McpContent {
            server,
            query,
            request: body::<wire::McpContentRequestDto>(request).await?,
        }),
    }
}

pub(super) fn decode_catalog(
    endpoint: CatalogEndpoint,
    request: Request<Body>,
) -> Result<ApplicationRequest, QueryError> {
    let raw_query = request.uri().query();
    match endpoint {
        CatalogEndpoint::ShellList => {
            query::project_current(raw_query).map(ApplicationRequest::ShellList)
        }
        CatalogEndpoint::UsageDays => {
            query::usage_days(raw_query).map(ApplicationRequest::UsageDays)
        }
        CatalogEndpoint::QuestionRequestList => {
            query::project_current(raw_query).map(ApplicationRequest::QuestionRequestList)
        }
        CatalogEndpoint::FormRequestList => {
            query::project_current(raw_query).map(ApplicationRequest::FormRequestList)
        }
        CatalogEndpoint::ReferenceList => {
            query::project_current(raw_query).map(ApplicationRequest::ReferenceList)
        }
        CatalogEndpoint::CommandInspect => {
            query::mcp_catalog(raw_query).map(ApplicationRequest::CommandInspect)
        }
        CatalogEndpoint::CommandList => {
            query::project_current(raw_query).map(ApplicationRequest::CommandList)
        }
        CatalogEndpoint::SkillList => {
            query::project_current(raw_query).map(ApplicationRequest::SkillList)
        }
        CatalogEndpoint::LocationGet => {
            query::project_current(raw_query).map(ApplicationRequest::LocationGet)
        }
        CatalogEndpoint::ProjectList => {
            no_query(raw_query).map(|()| ApplicationRequest::ProjectList)
        }
        CatalogEndpoint::ProjectCurrent => {
            query::project_current(raw_query).map(ApplicationRequest::ProjectCurrent)
        }
        CatalogEndpoint::ProviderList => {
            query::provider_list(raw_query).map(ApplicationRequest::ProviderList)
        }
        CatalogEndpoint::ModelList => {
            query::model_list(raw_query).map(ApplicationRequest::ModelList)
        }
        CatalogEndpoint::ModelDefault => {
            query::model_default(raw_query).map(ApplicationRequest::ModelDefault)
        }
        CatalogEndpoint::AgentList => {
            query::agent_list(raw_query).map(ApplicationRequest::AgentList)
        }
    }
}
