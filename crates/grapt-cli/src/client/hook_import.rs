//! Hook imports use authenticated product validation and the established writer.
use super::{bounded_body, json_response, route, ApiClient, ApiClientError};
use grapt_api::u3a::{HookImportRequestDto, HookImportResponseDto};
use grapt_client_transport::contract::Operation;
impl ApiClient {
    pub(crate) async fn import_hooks(
        &self,
        directory: &str,
        request: &HookImportRequestDto,
    ) -> Result<HookImportResponseDto, ApiClientError> {
        let request = route::json(
            route::located(route::to(Operation::HookImport, None)?, Some(directory)),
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
