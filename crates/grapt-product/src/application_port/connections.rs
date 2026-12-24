use grapt_api::wire::{
    ApplicationFuture, IntegrationListResponseDto, InvalidRequestErrorDto, McpAddRequestDto,
    McpApprovalPreviewDto, McpAuthRequestDto, McpAuthResponseDto, McpConfigurationListResponseDto,
    McpConfigurationRequestDto, McpContentRequestDto, McpContentResponseDto,
    McpInspectionResponseDto, McpListResponseDto, McpReplaceRequestDto, McpResourcesResponseDto,
    NoContent, ProjectCurrentLocationQueryDto,
};

use crate::application::ServerApplication;
use crate::connection_setup::route as connections_route;
use crate::mcp_auth_route;
use crate::{mcp_config, mcp_content};

pub(super) fn integration_list(
    application: &ServerApplication,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<IntegrationListResponseDto, InvalidRequestErrorDto> {
    connections_route::integrations(application, query)
}

pub(super) fn mcp_inspect(
    application: &ServerApplication,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<McpInspectionResponseDto, InvalidRequestErrorDto> {
    connections_route::inspect(application, query)
}

pub(super) fn mcp_list(
    application: &ServerApplication,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<McpListResponseDto, InvalidRequestErrorDto> {
    connections_route::response(
        application.clone(),
        query,
        connections_route::Kind::McpServers,
    )
}

pub(super) fn mcp_configuration_list(
    application: &ServerApplication,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<McpConfigurationListResponseDto, InvalidRequestErrorDto> {
    connections_route::configuration(application, query)
}

pub(super) fn mcp_add(
    application: &ServerApplication,
    server: String,
    query: ProjectCurrentLocationQueryDto,
    request: McpAddRequestDto,
) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
    connections_route::add_runtime(application.clone(), server, query, request)
}

pub(super) fn mcp_replace(
    application: &ServerApplication,
    query: ProjectCurrentLocationQueryDto,
    request: McpReplaceRequestDto,
) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
    connections_route::replace_runtime(application.clone(), query, request)
}

pub(super) fn mcp_approval(
    application: &ServerApplication,
    server: String,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<McpApprovalPreviewDto, InvalidRequestErrorDto> {
    mcp_config::preview(application.clone(), server, query)
}

pub(super) fn mcp_configuration(
    application: &ServerApplication,
    server: String,
    query: ProjectCurrentLocationQueryDto,
    request: McpConfigurationRequestDto,
) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
    mcp_config::request(application.clone(), server, query, request)
}

pub(super) fn mcp_reconnect(
    application: &ServerApplication,
    server: String,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
    connections_route::reconnect(application.clone(), server, query)
}

pub(super) fn mcp_auth(
    application: &ServerApplication,
    server: String,
    query: ProjectCurrentLocationQueryDto,
    request: McpAuthRequestDto,
) -> ApplicationFuture<McpAuthResponseDto, InvalidRequestErrorDto> {
    mcp_auth_route::respond(application.clone(), server, query, request)
}

pub(super) fn mcp_content(
    application: &ServerApplication,
    server: String,
    query: ProjectCurrentLocationQueryDto,
    request: McpContentRequestDto,
) -> ApplicationFuture<McpContentResponseDto, InvalidRequestErrorDto> {
    mcp_content::respond(application.clone(), server, query, request)
}

pub(super) fn mcp_resources(
    application: &ServerApplication,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<McpResourcesResponseDto, InvalidRequestErrorDto> {
    mcp_content::all_resources(application.clone(), query)
}
