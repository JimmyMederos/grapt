//! Connection operators use the existing authenticated local API transport.
use super::{route, ApiClient, ApiClientError, ClientMode};
use crate::contract::{IntegrationOperation, Operation};
use crate::transport::WireRequest;
use grapt_api::wire::{
    CredentialIdDto, IntegrationAttemptIdDto, IntegrationIdDto, IntegrationKeyConnectRequestDto,
    IntegrationOAuthConnectRequestDto, IntegrationOAuthConnectResponseDto,
    IntegrationOAuthStatusResponseDto,
};

/// The service's own provider checks bound a connect: its model list and the
/// completion check on a loading local model, with room for the reads after.
const CONNECT_ALLOWANCE: std::time::Duration = grapt_api::wire::INTEGRATION_KEY_CONNECT_WAIT;

impl ApiClient {
    pub async fn authentication_status(
        &self,
    ) -> Result<grapt_api::wire::AuthenticationStatusResponseDto, ApiClientError> {
        let request = self.local_only(route::to(
            Operation::Integration(IntegrationOperation::AuthStatus),
            None,
        )?)?;
        self.send_wire(&request).await
    }

    // This local extension selects a connection without changing retained DTOs.
    fn connection_request<B: serde::Serialize>(
        &self,
        request: WireRequest,
        connection: Option<&str>,
        body: &B,
    ) -> Result<super::exchange::Exchange<'_>, ApiClientError> {
        let request = route::json(self.local_only(request)?, body)?;
        self.within_body_bound(&request)?;
        // A connect checks a completion on the provider before it answers,
        // and a server on this machine may load the model first: the
        // ordinary request allowance would cut that answer off.
        let mut request = self.exchange(&request).timeout(CONNECT_ALLOWANCE);
        if let Some(connection) = connection {
            request = request.header("x-grapt-connection-id", connection);
        }
        Ok(request)
    }
    async fn connection_no_content<B: serde::Serialize>(
        &self,
        request: WireRequest,
        connection: Option<&str>,
        body: &B,
        diagnostic_key: Option<&str>,
    ) -> Result<(), ApiClientError> {
        let response = self
            .connection_request(request, connection, body)?
            .limit(super::MAX_ERROR_BODY_BYTES)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            if status == http::StatusCode::BAD_REQUEST {
                let bytes = super::bounded_body(response, super::MAX_ERROR_BODY_BYTES)
                    .await
                    .map_err(|error| ApiClientError::StatusDetail {
                        status,
                        detail: format!("error response could not be read: {error}"),
                    })?;
                if let Ok(error) =
                    serde_json::from_slice::<grapt_api::wire::InvalidRequestErrorDto>(&bytes)
                {
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_AZURE_CREDENTIALS_KIND
                    }) {
                        return Err(ApiClientError::AzureCredentials);
                    }
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_KEY_REJECTED_KIND
                    }) {
                        return Err(ApiClientError::ProviderKeyRejected);
                    }
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_ENDPOINT_KIND
                    }) {
                        let message = error.message().get().as_str();
                        if !message.is_empty()
                            && message.len() <= 1024
                            && !message.chars().any(char::is_control)
                        {
                            return Err(ApiClientError::EndpointRefused(message.to_owned()));
                        }
                    }
                    if error
                        .kind()
                        .as_value()
                        .is_some_and(|kind| kind.as_str() == "integration_authorization")
                    {
                        return Err(ApiClientError::ProviderVerificationFailed);
                    }
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_GOOGLE_ADC_KIND
                    }) {
                        return Err(ApiClientError::GoogleAdcCredentials);
                    }
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_AWS_CREDENTIALS_KIND
                    }) {
                        return Err(ApiClientError::AwsCredentials);
                    }
                    if error.kind().as_value().is_some_and(|kind| {
                        kind.as_str() == grapt_api::wire::INTEGRATION_AWS_PROFILE_KIND
                    }) {
                        return Err(ApiClientError::AwsProfileConfiguration);
                    }
                    if let Some(key) = diagnostic_key.filter(|_| cfg!(feature = "loopback-testkit"))
                    {
                        let message = error.message().get().clone().into_string();
                        let detail = if key.is_empty() {
                            message
                        } else {
                            message.replace(key, "[redacted]")
                        };
                        let detail = if detail.is_empty()
                            || detail.len() > 1024
                            || detail.chars().any(char::is_control)
                        {
                            "local connection diagnostic is empty, exceeds 1024 bytes, or contains control characters".into()
                        } else {
                            detail
                        };
                        return Err(ApiClientError::StatusDetail { status, detail });
                    }
                }
                return Err(ApiClientError::Status(status));
            }
            return Err(ApiClientError::Status(response.status()));
        }
        if super::bounded_body(response, 1).await?.is_empty() {
            Ok(())
        } else {
            Err(ApiClientError::Decode)
        }
    }
    /// Keys and sign-in attempts never leave the attributed loopback service.
    fn local_only(&self, request: WireRequest) -> Result<WireRequest, ApiClientError> {
        if self.endpoint.mode == ClientMode::RemoteTls {
            return Err(ApiClientError::InvalidEndpoint);
        }
        Ok(request)
    }

    pub async fn integration_key(
        &self,
        provider: &IntegrationIdDto,
        connection: Option<&str>,
        body: &IntegrationKeyConnectRequestDto,
    ) -> Result<(), ApiClientError> {
        let request = route::integration(
            Operation::Integration(IntegrationOperation::KeyConnect),
            provider,
            None,
        )?;
        self.connection_no_content(request, connection, body, Some(body.key.as_str()))
            .await
    }

    pub async fn integration_environment(
        &self,
        provider: &IntegrationIdDto,
        connection: Option<&str>,
        body: &grapt_api::wire::IntegrationEnvironmentConnectRequestDto,
    ) -> Result<(), ApiClientError> {
        let request = route::integration(
            Operation::Integration(IntegrationOperation::EnvConnect),
            provider,
            None,
        )?;
        self.connection_no_content(request, connection, body, None)
            .await
    }

    pub async fn integration_oauth_challenge(
        &self,
        provider: &IntegrationIdDto,
        attempt: &IntegrationAttemptIdDto,
    ) -> Result<grapt_api::wire::IntegrationOAuthChallengeResponseDto, ApiClientError> {
        let request = self.local_only(route::integration(
            Operation::Integration(IntegrationOperation::OAuthChallenge),
            provider,
            Some(attempt),
        )?)?;
        self.send_wire(&request).await
    }

    pub async fn integration_oauth(
        &self,
        provider: &IntegrationIdDto,
        connection: Option<&str>,
        body: &IntegrationOAuthConnectRequestDto,
    ) -> Result<IntegrationOAuthConnectResponseDto, ApiClientError> {
        let request = route::integration(
            Operation::Integration(IntegrationOperation::OAuthConnect),
            provider,
            None,
        )?;
        let response = self
            .connection_request(request, connection, body)?
            .send()
            .await?;
        let response = super::json_response(response).await?;
        let bytes = super::bounded_body(response, super::MAX_RESPONSE_BODY_BYTES).await?;
        serde_json::from_slice(&bytes).map_err(|_| ApiClientError::Decode)
    }

    pub async fn integration_oauth_status(
        &self,
        provider: &IntegrationIdDto,
        attempt: &IntegrationAttemptIdDto,
    ) -> Result<IntegrationOAuthStatusResponseDto, ApiClientError> {
        let request = self.local_only(route::integration(
            Operation::Integration(IntegrationOperation::OAuthStatus),
            provider,
            Some(attempt),
        )?)?;
        self.send_wire(&request).await
    }

    pub async fn integration_oauth_cancel(
        &self,
        provider: &IntegrationIdDto,
        attempt: &IntegrationAttemptIdDto,
    ) -> Result<(), ApiClientError> {
        let request = self.local_only(route::integration(
            Operation::Integration(IntegrationOperation::OAuthCancel),
            provider,
            Some(attempt),
        )?)?;
        self.send_wire_empty(&request).await
    }

    pub async fn credential_remove(
        &self,
        credential: &CredentialIdDto,
    ) -> Result<(), ApiClientError> {
        let request = self.local_only(route::credential(
            Operation::Integration(IntegrationOperation::CredentialRemove),
            credential,
        )?)?;
        self.send_wire_empty(&request).await
    }
}
