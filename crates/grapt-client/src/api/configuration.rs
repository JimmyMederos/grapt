//! Project configuration requests: MCP servers, hook imports and Claude
//! plugins, each through the ordinary authenticated API transport and the
//! product's own validation and writer.
use super::route;
use super::{bounded_body, json_response, ApiClient, ApiClientError};
use crate::contract::{CatalogOperation, McpOperation, Operation};
use grapt_api::wire::{
    ClaudePluginRequestDto, ClaudePluginResponseDto, HookImportRequestDto, HookImportResponseDto,
    McpAuthRequestDto, McpAuthResponseDto, McpAuthState, McpListResponseDto,
};
use std::time::Duration;

impl ApiClient {
    pub async fn mcp_configuration_list(
        &self,
        directory: Option<&str>,
    ) -> Result<grapt_api::wire::McpConfigurationListResponseDto, ApiClientError> {
        let request = route::located(
            route::to(Operation::Mcp(McpOperation::ConfigurationList), None)?,
            directory,
        );
        let response = self
            .exchange(&request)
            .limit(1024 * 1024)
            .timeout(Duration::from_secs(30))
            .send()
            .await?;
        let body = bounded_body(json_response(response).await?, 1024 * 1024).await?;
        serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)
    }

    pub async fn mcp_list(
        &self,
        directory: Option<&str>,
    ) -> Result<McpListResponseDto, ApiClientError> {
        let mut request = route::to(Operation::Mcp(McpOperation::List), None)?;
        if let Some(directory) = directory {
            request = request.with_query("location[directory]", directory);
        }
        let response = self
            .exchange(&request)
            .limit(1024 * 1024)
            .timeout(Duration::from_secs(30))
            .send()
            .await?;
        let body = bounded_body(json_response(response).await?, 1024 * 1024).await?;
        serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)
    }

    pub async fn mcp_configuration(
        &self,
        server: &str,
        directory: Option<&str>,
        request: &grapt_api::wire::McpConfigurationRequestDto,
    ) -> Result<(), ApiClientError> {
        let request = route::json(
            route::located(
                route::named(Operation::Mcp(McpOperation::Configuration), None, server)?,
                directory,
            ),
            request,
        )?;
        let response = self
            .exchange(&request)
            .limit(super::MAX_ERROR_BODY_BYTES)
            .timeout(Duration::from_secs(30))
            .send()
            .await?;
        let response = json_response(response).await?;
        if response.status() != http::StatusCode::NO_CONTENT {
            return Err(ApiClientError::Status(response.status()));
        }
        if bounded_body(response, 1).await?.is_empty() {
            Ok(())
        } else {
            Err(ApiClientError::Decode)
        }
    }

    pub async fn mcp_auth(
        &self,
        server: &str,
        directory: Option<&str>,
        request: &McpAuthRequestDto,
    ) -> Result<McpAuthResponseDto, ApiClientError> {
        let address = route::located(
            route::named(Operation::Mcp(McpOperation::Auth), None, server)?,
            directory,
        );
        let address = route::json(address, request)?;
        if address.body().map_or(0, <[u8]>::len) > 64 * 1024 {
            return Err(ApiClientError::Encode);
        }
        let response = self
            .exchange(&address)
            .limit(64 * 1024)
            .timeout(Duration::from_secs(80))
            .send()
            .await?;
        let body = bounded_body(json_response(response).await?, 64 * 1024).await?;
        let response: McpAuthResponseDto =
            serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)?;
        let valid = match request {
            McpAuthRequestDto::Login { .. } => {
                response.state == McpAuthState::AwaitingBrowser
                    && response.login_id.is_some()
                    && response.authorization_url.is_some()
            }
            McpAuthRequestDto::Status { login_id } => {
                response.login_id.as_ref() == Some(login_id)
                    && response.state != McpAuthState::SignedOut
            }
            McpAuthRequestDto::Logout {} => response.state == McpAuthState::SignedOut,
        };
        if valid {
            Ok(response)
        } else {
            Err(ApiClientError::Decode)
        }
    }
}

impl ApiClient {
    pub async fn import_hooks(
        &self,
        directory: &str,
        request: &HookImportRequestDto,
    ) -> Result<HookImportResponseDto, ApiClientError> {
        let request = route::json(
            route::located(
                route::to(Operation::Catalog(CatalogOperation::HookImport), None)?,
                Some(directory),
            ),
            request,
        )?;
        let response = self
            .exchange(&request)
            .limit(65_536)
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await?;
        let body = bounded_body(json_response(response).await?, 65_536).await?;
        serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)
    }
}

impl ApiClient {
    pub async fn claude_plugin(
        &self,
        directory: &str,
        request: &ClaudePluginRequestDto,
    ) -> Result<ClaudePluginResponseDto, ApiClientError> {
        let request = route::json(
            route::to(Operation::Catalog(CatalogOperation::ClaudePlugin), None)?
                .with_query("location[directory]", directory),
            request,
        )?;
        let response = self
            .exchange(&request)
            .limit(65_536)
            .timeout(grapt_api::wire::CLAUDE_PLUGIN_ALLOWANCE)
            .send()
            .await?;
        let body = bounded_body(json_response(response).await?, 65536).await?;
        serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)
    }
}
