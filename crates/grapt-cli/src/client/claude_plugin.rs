use super::{bounded_body, json_response, route, ApiClient, ApiClientError};
use grapt_api::u3a::{ClaudePluginRequestDto, ClaudePluginResponseDto};
use grapt_client_transport::contract::Operation;
impl ApiClient {
    pub async fn claude_plugin(
        &self,
        directory: &str,
        request: &ClaudePluginRequestDto,
    ) -> Result<ClaudePluginResponseDto, ApiClientError> {
        let request = route::json(
            route::to(Operation::ClaudePlugin, None)?.with_query("location[directory]", directory),
            request,
        )?;
        let response = self
            .exchange(&request)
            .limit(65_536)
            .timeout(grapt_api::u3a::CLAUDE_PLUGIN_ALLOWANCE)
            .send()
            .await?;
        let body = bounded_body(json_response(response).await?, 65536).await?;
        serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)
    }
}
