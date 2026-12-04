//! MCP operator requests use the ordinary authenticated API transport.
use super::route;
use super::{bounded_body, json_response, ApiClient, ApiClientError};
use grapt_api::u3a::{McpAuthRequestDto, McpAuthResponseDto, McpAuthState, McpListResponseDto};
use grapt_client_transport::contract::Operation;
use std::time::Duration;

impl ApiClient {
    pub(crate) async fn mcp_configuration_list(
        &self,
        directory: Option<&str>,
    ) -> Result<grapt_api::u3a::McpConfigurationListResponseDto, ApiClientError> {
        let request = route::located(route::to(Operation::McpConfigurationList, None)?, directory);
        let response = self
            .wire_builder(&request)?
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(ApiClientError::Transport)?;
        let body = bounded_body(json_response(response).await?, 1024 * 1024).await?;
        serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)
    }

    pub(crate) async fn mcp_list(
        &self,
        directory: Option<&str>,
    ) -> Result<McpListResponseDto, ApiClientError> {
        let mut request = route::to(Operation::McpList, None)?;
        if let Some(directory) = directory {
            request = request.with_query("location[directory]", directory);
        }
        let response = self
            .wire_builder(&request)?
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(ApiClientError::Transport)?;
        let body = bounded_body(json_response(response).await?, 1024 * 1024).await?;
        serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)
    }

    pub(crate) async fn mcp_configuration(
        &self,
        server: &str,
        directory: Option<&str>,
        request: &grapt_api::u3a::McpConfigurationRequestDto,
    ) -> Result<(), ApiClientError> {
        let request = route::json(
            route::located(
                route::named(Operation::McpConfiguration, None, server)?,
                directory,
            ),
            request,
        )?;
        let response = self
            .wire_builder(&request)?
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(ApiClientError::Transport)?;
        let response = json_response(response).await?;
        if response.status() != reqwest::StatusCode::NO_CONTENT {
            return Err(ApiClientError::Status(response.status()));
        }
        if bounded_body(response, 1).await?.is_empty() {
            Ok(())
        } else {
            Err(ApiClientError::Decode)
        }
    }

    pub(crate) async fn mcp_auth(
        &self,
        server: &str,
        directory: Option<&str>,
        request: &McpAuthRequestDto,
    ) -> Result<McpAuthResponseDto, ApiClientError> {
        let address = route::located(route::named(Operation::McpAuth, None, server)?, directory);
        let address = route::json(address, request)?;
        if address.body().map_or(0, <[u8]>::len) > 64 * 1024 {
            return Err(ApiClientError::Encode);
        }
        let response = self
            .wire_builder(&address)?
            .timeout(Duration::from_secs(80))
            .send()
            .await
            .map_err(ApiClientError::Transport)?;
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

#[cfg(test)]
mod tests;
