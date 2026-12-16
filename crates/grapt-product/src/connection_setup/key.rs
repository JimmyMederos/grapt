//! Product-layer adapter for key-based connection verification and installation.
use super::*;
#[cfg(test)]
mod tests;

use grapt_connections::setup::azure::AzureSetupInput;
use grapt_connections::setup::bedrock::{BedrockAuthInput, BedrockSetupInput};
use grapt_connections::setup::key::setup::{CustomSetupInput, DatabricksSetupInput};
use grapt_connections::setup::key::{
    check_completion, reconnect_wire, CloudflareGatewayInput, EnteredKeyInput, EnvironmentKeyInput,
    KeyInput, KeyInputs, KeySetupError,
};
use grapt_connections::setup::vertex::VertexSetupInput;
use grapt_connections::setup::watsonx::WatsonxSetupInput;
use grapt_connections::store::Family;

pub(super) use grapt_connections::setup::key::OBTAINED_KEY_PERMIT_WAIT;

pub(super) enum KeyRequest {
    Entered(Box<IntegrationKeyConnectRequestDto>),
    Environment(IntegrationEnvironmentConnectRequestDto),
}

/// A checked key and everything its install needs, holding the connection
/// change permit so no other change interleaves between check and install.
pub(super) struct VerifiedConnection {
    provider: KeyProvider,
    base: String,
    label: String,
    before: Option<Connections>,
    source: install::KeySource,
    connection: grapt_types::ProviderId,
    permit: tokio::sync::OwnedSemaphorePermit,
}

fn wire_protocol(protocol: grapt_api::wire::CustomProtocolDto) -> Family {
    use grapt_api::wire::CustomProtocolDto;
    match protocol {
        CustomProtocolDto::Chat => Family::OpenaiCompatible,
        CustomProtocolDto::Responses => Family::OpenaiResponses,
        CustomProtocolDto::Anthropic => Family::AnthropicMessages,
    }
}

fn interpret_request(
    provider: KeyProvider,
    id: &str,
    request: KeyRequest,
) -> Result<KeyInputs, InvalidRequestErrorDto> {
    match request {
        KeyRequest::Entered(request) => {
            let request = *request;
            let bedrock_dto = request.bedrock.into_present();
            let azure_dto = request.azure.into_present();
            let bedrock = bedrock_dto.as_ref().map(|native| BedrockSetupInput {
                region: native.region.as_str(),
                model: native.model.as_str(),
                endpoint: native.endpoint.as_present().map(|s| s.as_str()),
                auth: match native.auth.as_present() {
                    Some(grapt_api::wire::BedrockAuthRequestDto::AwsChain { profile }) => {
                        Some(BedrockAuthInput::AwsChain {
                            profile: profile.as_present().map(|p| p.as_str()),
                        })
                    }
                    Some(grapt_api::wire::BedrockAuthRequestDto::Bearer) => {
                        Some(BedrockAuthInput::Bearer)
                    }
                    None => None,
                },
            });
            let azure = azure_dto.as_ref().map(|native| AzureSetupInput {
                endpoint: native.endpoint.as_str(),
                deployment: native.deployment.as_str(),
                model: native.model.as_str(),
                azure_cli: matches!(
                    native.auth.as_present(),
                    Some(grapt_api::wire::AzureAuthRequestDto::AzureCli)
                ),
            });
            let vertex = request.vertex.into_present().map(|v| VertexSetupInput {
                project: v.project.into_string(),
                location: v.location.into_string(),
                model: v.model.into_string(),
                application_default: matches!(
                    v.auth.as_present(),
                    Some(grapt_api::wire::VertexAuthRequestDto::ApplicationDefault)
                ),
            });
            let watsonx = request.watsonx.into_present().map(|w| WatsonxSetupInput {
                region: w.region.into_string(),
                project: w.project.into_string(),
                model: w.model.into_string(),
            });
            let cloudflare = request
                .cloudflare
                .into_present()
                .map(|c| CloudflareGatewayInput {
                    account: c.account.into_string(),
                    gateway: c.gateway.into_string(),
                    provider: c.provider.into_string(),
                });
            let custom = request.custom.into_present().map(|c| CustomSetupInput {
                endpoint: c.endpoint.into_string(),
                model: c.model.into_present().map(|m| m.into_string()),
                context_window: c.context_window.into_present(),
                protocol: c.protocol.into_present().map(wire_protocol),
            });
            let databricks = request
                .databricks
                .into_present()
                .map(|d| DatabricksSetupInput {
                    workspace: d.workspace.into_string(),
                    model: d.model.into_string(),
                    context_window: d.context_window,
                });
            KeyInputs::interpret(
                provider,
                id,
                KeyInput::Entered(Box::new(EnteredKeyInput {
                    key: request.key.into_string(),
                    label: request.label.into_present().map(|l| l.into_string()),
                    custom,
                    databricks,
                    cloudflare,
                    bedrock,
                    azure,
                    vertex,
                    watsonx,
                })),
            )
            .map_err(setup_error_dto)
        }
        KeyRequest::Environment(request) => KeyInputs::interpret(
            provider,
            id,
            KeyInput::Environment(EnvironmentKeyInput {
                name: request.name.into_string(),
                label: request.label.into_present().map(|l| l.into_string()),
            }),
        )
        .map_err(setup_error_dto),
    }
}

fn setup_error_dto(error: KeySetupError) -> InvalidRequestErrorDto {
    match error {
        KeySetupError::Invalid(message) => invalid(message),
        KeySetupError::Endpoint(message) => serde_json::from_value(serde_json::json!({
            "_tag": "InvalidRequestError",
            "kind": grapt_api::wire::INTEGRATION_ENDPOINT_KIND,
            "message": message,
        }))
        .unwrap_or_else(|_| invalid("the endpoint connection could not be completed")),
        KeySetupError::AuthorizationFailed => authorization_failed(),
        KeySetupError::GoogleAdcFailed => {
            crate::application::support::static_dto(serde_json::json!({
                "_tag": "InvalidRequestError",
                "kind": grapt_api::wire::INTEGRATION_GOOGLE_ADC_KIND,
                "message": grapt_api::wire::INTEGRATION_GOOGLE_ADC_MESSAGE,
            }))
        }
        KeySetupError::AzureCredentials => {
            crate::application::support::static_dto(serde_json::json!({
                "_tag": "InvalidRequestError",
                "kind": grapt_api::wire::INTEGRATION_AZURE_CREDENTIALS_KIND,
                "message": grapt_api::wire::INTEGRATION_AZURE_CREDENTIALS_MESSAGE,
            }))
        }
        KeySetupError::AwsProfileConfiguration => {
            crate::application::support::static_dto(serde_json::json!({
                "_tag": "InvalidRequestError",
                "kind": grapt_api::wire::INTEGRATION_AWS_PROFILE_KIND,
                "message": grapt_api::wire::INTEGRATION_AWS_PROFILE_MESSAGE,
            }))
        }
        KeySetupError::AwsCredentials => {
            crate::application::support::static_dto(serde_json::json!({
                "_tag": "InvalidRequestError",
                "kind": grapt_api::wire::INTEGRATION_AWS_CREDENTIALS_KIND,
                "message": grapt_api::wire::INTEGRATION_AWS_CREDENTIALS_MESSAGE,
            }))
        }
        KeySetupError::KeyRejected => crate::application::support::static_dto(serde_json::json!({
            "_tag": "InvalidRequestError",
            "kind": grapt_api::wire::INTEGRATION_KEY_REJECTED_KIND,
            "message": "the provider rejected this key",
        })),
        KeySetupError::CloudflareUnreachable => {
            invalid("Cloudflare is unavailable; check connectivity and retry Connect")
        }
        KeySetupError::CloudflareAuthorizationFailed => {
            crate::application::support::static_dto(serde_json::json!({
                "_tag": "InvalidRequestError",
                "kind": "integration_authorization",
                "message": "Cloudflare verification failed; check the account, gateway, token permissions and provider keys or credits, then retry Connect",
            }))
        }
    }
}

fn loopback_base_override() -> Result<Option<String>, InvalidRequestErrorDto> {
    #[cfg(feature = "loopback-provider-testkit")]
    if let Some(fixture) = std::env::var_os("GRAPT_LIVE_HEADLESS_LOOPBACK") {
        let fixture = fixture
            .into_string()
            .map_err(|_| invalid("invalid loopback fixture endpoint"))?;
        grapt_provider::LoopbackBase::parse(&fixture)
            .map_err(|_| invalid("invalid loopback fixture endpoint"))?;
        return Ok(Some(fixture));
    }
    Ok(None)
}

impl ConnectionSetup {
    pub(super) fn connect_key_owned(
        &self,
        id: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        request: KeyRequest,
        target: Option<DtoString>,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
        let owner = self.clone();
        Box::pin(async move {
            let provider = KeyProvider::from_id(id.as_str())
                .map_err(invalid)?
                .ok_or_else(|| invalid("this integration has no supported API key method"))?;
            let inputs = interpret_request(provider, id.as_str(), request)?;
            crate::locations::resolve_default(&owner.root.to_string_lossy(), &query)
                .await
                .map_err(invalid)?;
            let permit = Arc::clone(&owner.operations)
                .try_acquire_owned()
                .map_err(|_| invalid("connections are being changed; retry shortly"))?;
            let verified = owner
                .verify_inputs(provider, id.as_str(), inputs, target, permit)
                .await?;
            owner.install_verified(verified).await?;
            Ok(NoContent)
        })
    }

    /// Check a key a browser sign-in obtained exactly as an entered key is
    /// checked. Nothing is installed until [`Self::install_verified`]. The key
    /// already exists, so this waits a bounded time for other connection
    /// changes rather than refusing at once.
    pub(super) async fn verify_obtained_key(
        &self,
        id: &str,
        secret: VaultSecret,
        label: String,
        target: Option<DtoString>,
    ) -> Result<VerifiedConnection, InvalidRequestErrorDto> {
        let provider = KeyProvider::from_id(id)
            .map_err(invalid)?
            .ok_or_else(|| invalid("this integration has no supported API key method"))?;
        let inputs = KeyInputs::from_obtained(secret, label);
        let permit = tokio::time::timeout(
            OBTAINED_KEY_PERMIT_WAIT,
            Arc::clone(&self.operations).acquire_owned(),
        )
        .await
        .map_err(|_| invalid("other connection changes did not finish in time"))?
        .map_err(|_| invalid("connection owner stopped"))?;
        self.verify_inputs(provider, id, inputs, target, permit)
            .await
    }

    /// Verify interpreted key inputs, holding the connection change `permit`
    /// until the verified connection is installed or dropped.
    async fn verify_inputs(
        &self,
        mut provider: KeyProvider,
        id: &str,
        inputs: KeyInputs,
        target: Option<DtoString>,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<VerifiedConnection, InvalidRequestErrorDto> {
        let KeyInputs {
            label,
            environment,
            credential,
        } = inputs;
        if let Some(model) = credential.model_name() {
            provider = provider.for_model(model);
        }
        if let Some(scope) = credential.cloudflare() {
            provider = provider.with_cloudflare(scope).map_err(invalid)?;
        }
        let (before, permit) = self.checked_snapshot(permit).await?;
        // An endpoint's wire is known only once its model is checked, so
        // its connection identity is settled after the check, against the
        // wire the check chose.
        let known = if !credential.has_model_setup() {
            Some(
                grapt_connections::setup::connection_id(
                    before.as_ref(),
                    provider,
                    target.as_ref().map(DtoString::as_str),
                )
                .map_err(invalid)?,
            )
        } else {
            None
        };
        let fixture = loopback_base_override()?;
        let base = credential
            .base(
                provider,
                before.as_ref(),
                known.as_ref(),
                fixture.as_deref(),
            )
            .map_err(setup_error_dto)?;
        let label = label.unwrap_or_else(|| match credential.cloudflare() {
            Some(scope) => format!("{} ({})", provider.name(), scope.provider().as_str()),
            None => provider.name().into(),
        });
        let checked_completion = credential.checks_completion();
        let wire = reconnect_wire(
            target.as_ref().map(DtoString::as_str),
            before.as_ref(),
            provider,
        );
        let (verified, checked) = credential
            .verify(
                provider,
                &base,
                id,
                wire,
                grapt_api::wire::INTEGRATION_KEY_CONNECT_BUDGET,
                &grapt_store::SystemClock,
            )
            .await
            .map_err(setup_error_dto)?;
        provider = checked;
        let verified = if checked_completion {
            verified
        } else {
            check_completion(provider, &base, verified, id)
                .await
                .map_err(setup_error_dto)?
        };
        let connection = match known {
            Some(connection) => connection,
            None => grapt_connections::setup::connection_id(
                before.as_ref(),
                provider,
                target.as_ref().map(DtoString::as_str),
            )
            .map_err(invalid)?,
        };
        let source = match environment {
            Some(name) => install::KeySource::Environment { name, verified },
            None => install::KeySource::Vault(verified),
        };
        Ok(VerifiedConnection {
            provider,
            base,
            label,
            before,
            source,
            connection,
            permit,
        })
    }

    async fn checked_snapshot(
        &self,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<(Option<Connections>, tokio::sync::OwnedSemaphorePermit), InvalidRequestErrorDto>
    {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let before = Store::read_snapshot(&root)?;
            grapt_platform::profile_configuration::ConnectionChange::check_source(
                &root,
                before.as_ref(),
            )?;
            Ok::<_, std::io::Error>((before, permit))
        })
        .await
        .map_err(|_| invalid("connection configuration owner stopped"))?
        .map_err(invalid)
    }

    /// Install a verified connection under the permit its check took.
    pub(super) async fn install_verified(
        &self,
        verified: VerifiedConnection,
    ) -> Result<(), InvalidRequestErrorDto> {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            let VerifiedConnection {
                provider,
                base,
                label,
                before,
                source,
                connection,
                permit,
            } = verified;
            let _permit = permit;
            owner.install(super::install::KeyInstallRequest {
                provider,
                base: &base,
                label,
                before,
                source,
                connection,
            })
        })
        .await
        .map_err(|_| invalid("connection storage owner stopped"))?
        .map_err(invalid)
    }
}
