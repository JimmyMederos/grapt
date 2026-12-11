//! Both key inputs share verification, source approval and generation publication.
use super::*;
mod cloudflare;
mod setup;
#[cfg(test)]
mod tests;

use grapt_connections::store::Family;
use grapt_login::key::VerifiedKey;
use grapt_types::cloudflare::CloudflareGatewayScope;

/// How long a key a browser sign-in obtained waits for other connection changes.
pub(super) const OBTAINED_KEY_PERMIT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

pub(super) enum KeyRequest {
    Entered(Box<IntegrationKeyConnectRequestDto>),
    Environment(IntegrationEnvironmentConnectRequestDto),
}
enum SecretInput {
    ApiKey(VaultSecret),
    VertexAdc,
    Vertex(grapt_login::vertex::ServiceAccount),
    Watsonx(grapt_login::watsonx::ApiKey),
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

/// A key request interpreted for its provider: how the connection is named
/// and sourced, and the credential to verify.
struct KeyInputs {
    label: Option<String>,
    environment: Option<String>,
    credential: Credential,
}

/// The secret and the provider-specific setup it was entered with.
struct Credential {
    key: SecretInput,
    setup: Option<setup::ModelSetup>,
    cloudflare: Option<CloudflareGatewayScope>,
    bedrock: Option<super::bedrock::Prepared>,
    azure: Option<super::azure::Prepared>,
    vertex: Option<super::vertex::Setup>,
    watsonx: Option<super::watsonx::Setup>,
}

impl KeyInputs {
    fn interpret(
        provider: KeyProvider,
        id: &str,
        request: KeyRequest,
    ) -> Result<Self, InvalidRequestErrorDto> {
        let bedrock = match &request {
            KeyRequest::Entered(request) => {
                super::bedrock::prepare(provider, request.bedrock.as_present()).map_err(invalid)?
            }
            KeyRequest::Environment(_) if provider.family() == Family::BedrockConverse => {
                return Err(invalid("Bedrock requires the in-app Connect form"))
            }
            KeyRequest::Environment(_) => None,
        };
        let azure = match &request {
            KeyRequest::Entered(request) => {
                super::azure::prepare(provider, request.azure.as_present()).map_err(invalid)?
            }
            KeyRequest::Environment(_) if provider.is_azure() => {
                return Err(invalid("Azure requires the in-app Connect form"));
            }
            KeyRequest::Environment(_) => None,
        };
        match request {
            KeyRequest::Entered(request) => Self::entered(provider, id, *request, bedrock, azure),
            KeyRequest::Environment(request) => Self::environment(provider, request),
        }
    }

    fn entered(
        provider: KeyProvider,
        id: &str,
        request: IntegrationKeyConnectRequestDto,
        bedrock: Option<super::bedrock::Prepared>,
        azure: Option<super::azure::Prepared>,
    ) -> Result<Self, InvalidRequestErrorDto> {
        let vertex = if provider.family().is_vertex() {
            Some(
                super::vertex::Setup::new(
                    provider,
                    request.vertex.into_present().ok_or_else(|| {
                        invalid("enter the Vertex project, location and model in Connect")
                    })?,
                )
                .map_err(invalid)?,
            )
        } else if !request.vertex.is_absent() {
            return Err(invalid("Vertex setup belongs to a Vertex connection"));
        } else {
            None
        };
        let watsonx = if provider.family() == Family::WatsonxChat {
            Some(
                super::watsonx::Setup::new(
                    provider,
                    request.watsonx.into_present().ok_or_else(|| {
                        invalid("enter the IBM region, project and model in Connect")
                    })?,
                )
                .map_err(invalid)?,
            )
        } else if !request.watsonx.is_absent() {
            return Err(invalid("watsonx setup belongs to a watsonx connection"));
        } else {
            None
        };
        let cloudflare = cloudflare::scope(id, request.cloudflare.into_present())?;
        let setup = setup::ModelSetup::entered(
            provider,
            request.custom.into_present(),
            request.databricks.into_present(),
        )?;
        let mut key = request.key.into_string();
        if key.is_empty() && setup.as_ref().is_some_and(|setup| setup.permits_empty_key) {
            // The endpoint check above limits plaintext to literal loopback.
            // Local servers commonly ignore the required bearer field.
            key = "local".into();
        }
        let key = entered_secret(
            id,
            key,
            vertex.as_ref(),
            bedrock.as_ref(),
            azure.as_ref(),
            watsonx.is_some(),
        )?;
        let credential = Credential {
            key,
            setup,
            cloudflare,
            bedrock,
            azure,
            vertex,
            watsonx,
        };
        Ok(Self {
            label: request
                .label
                .into_present()
                .map(|label| label.into_string()),
            environment: None,
            credential,
        })
    }

    fn environment(
        provider: KeyProvider,
        request: IntegrationEnvironmentConnectRequestDto,
    ) -> Result<Self, InvalidRequestErrorDto> {
        let name = request.name.into_string();
        if !provider.allows_environment(&name).map_err(invalid)? {
            return Err(invalid(
                "this variable is not a supported credential source for the provider",
            ));
        }
        let value = std::env::var_os(&name).and_then(|value| value.into_string().ok())
            .ok_or_else(|| invalid("credential variable is not available to the service; restart with it exported or use --key-stdin"))?;
        Ok(Self {
            label: request
                .label
                .into_present()
                .map(|label| label.into_string()),
            environment: Some(name),
            credential: Credential {
                key: SecretInput::ApiKey(
                    VaultSecret::api_key(value.into()).map_err(|_| authorization_failed())?,
                ),
                setup: None,
                cloudflare: None,
                bedrock: None,
                azure: None,
                vertex: None,
                watsonx: None,
            },
        })
    }
}

impl Credential {
    /// The API base the key is checked against: the setup's own endpoint,
    /// else the connection's stored endpoint, else the provider default.
    fn base(
        &self,
        provider: KeyProvider,
        stored: Option<&Connections>,
        known: Option<&grapt_types::ProviderId>,
    ) -> Result<String, InvalidRequestErrorDto> {
        let base = self
            .cloudflare
            .as_ref()
            .map(|scope| scope.api_base())
            .or_else(|| {
                self.azure
                    .as_ref()
                    .map(|prepared| prepared.base.clone())
                    .or_else(|| self.setup.as_ref().map(|setup| setup.endpoint.clone()))
                    .or_else(|| self.bedrock.as_ref().map(|prepared| prepared.base.clone()))
            })
            .or_else(|| {
                stored
                    .and_then(|records| {
                        records
                            .connections
                            .iter()
                            .find(|record| Some(&record.id) == known)
                    })
                    .and_then(|record| record.endpoint.clone())
            })
            .unwrap_or_else(|| provider.api_base().into());
        let base = self
            .vertex
            .as_ref()
            .map_or(base, |setup| setup.base.clone());
        let base = self
            .watsonx
            .as_ref()
            .map_or(base, |setup| setup.base.clone());
        #[cfg(feature = "loopback-provider-testkit")]
        let base = if let Some(fixture) = std::env::var_os("GRAPT_LIVE_HEADLESS_LOOPBACK") {
            let fixture = fixture
                .into_string()
                .map_err(|_| invalid("invalid loopback fixture endpoint"))?;
            grapt_provider::LoopbackBase::parse(&fixture)
                .map_err(|_| invalid("invalid loopback fixture endpoint"))?;
            if let Some(scope) = &self.cloudflare {
                grapt_login::key::cloudflare::fixture_base(scope, &fixture)
                    .map_err(|_| invalid("invalid Cloudflare fixture origin"))?
            } else {
                fixture
            }
        } else {
            base
        };
        Ok(base)
    }

    /// Whether the provider-specific verification already completes a model
    /// request, so no separate completion check follows.
    fn checks_completion(&self) -> bool {
        self.setup.is_some()
            || self.azure.is_some()
            || self.bedrock.is_some()
            || self.cloudflare.is_some()
            || self.vertex.is_some()
            || self.watsonx.is_some()
    }

    /// Verify the credential against its provider. A model setup may select
    /// another wire; the returned provider is the one the connection installs.
    /// `wire` is the family a named connection being reconnected already uses.
    async fn verify(
        self,
        provider: KeyProvider,
        base: &str,
        id: &str,
        wire: Option<Family>,
    ) -> Result<(VerifiedKey, KeyProvider), InvalidRequestErrorDto> {
        let vertex_protocol = if provider.family() == Family::VertexAnthropic {
            grapt_login::key::VertexProtocol::Anthropic
        } else {
            grapt_login::key::VertexProtocol::Gemini
        };
        let verified = match (self.vertex, self.watsonx, self.key) {
            (None, Some(setup), SecretInput::Watsonx(key)) => grapt_login::key::verify_watsonx(base, key, setup.project, &setup.model, setup.listing, &grapt_store::SystemClock).await.map_err(|error| match error {
                grapt_login::key::KeyError::Unreachable => invalid("watsonx verification is unavailable; retry Connect shortly"),
                _ => invalid("watsonx authorization failed; check the IBM Cloud API key, project permissions, region and model, then retry Connect"),
            })?,
            (Some(setup), None, SecretInput::VertexAdc) => grapt_login::key::verify_vertex_adc(
                base, &setup.model, vertex_protocol, setup.listing,
            ).await.map_err(|_| crate::application::support::static_dto(serde_json::json!({
                "_tag":"InvalidRequestError", "kind":grapt_api::wire::INTEGRATION_GOOGLE_ADC_KIND,
                "message":grapt_api::wire::INTEGRATION_GOOGLE_ADC_MESSAGE,
            })))?,
            (Some(setup), None, SecretInput::Vertex(key)) => grapt_login::key::verify_vertex(
                base,
                key,
                &setup.model,
                vertex_protocol,
                setup.listing,
                &grapt_store::SystemClock,
            )
            .await
            .map_err(|_| invalid("Vertex authorization failed; check the service-account key, project permissions, model location and system clock, then retry Connect"))?,
            // The checked model's wire, which a discovered model may select,
            // is the wire the connection installs.
            (None, None, SecretInput::ApiKey(secret)) => match self.setup {
                Some(setup) => return setup.verify(provider, wire, base, secret, id).await,
                None => verify_plain_key(provider, base, secret, self.cloudflare, self.azure, self.bedrock, id).await?,
            },
            _ => return Err(invalid("credential does not match this integration")),
        };
        Ok((verified, provider))
    }
}

/// The secret an entered key stands for, given the provider setup: an
/// ambient credential source refuses a pasted key alongside it.
fn entered_secret(
    id: &str,
    key: String,
    vertex: Option<&super::vertex::Setup>,
    bedrock: Option<&super::bedrock::Prepared>,
    azure: Option<&super::azure::Prepared>,
    watsonx: bool,
) -> Result<SecretInput, InvalidRequestErrorDto> {
    Ok(if vertex.is_some_and(|setup| setup.application_default) {
        if !key.is_empty() {
            return Err(invalid(
                "choose application-default credentials or a service-account key, not both",
            ));
        }
        SecretInput::VertexAdc
    } else if let Some(selection) = bedrock.and_then(|prepared| prepared.aws.as_ref()) {
        if !key.is_empty() {
            return Err(invalid(
                "choose AWS credential chain or a Bedrock bearer token, not both",
            ));
        }
        SecretInput::ApiKey(VaultSecret::aws_chain(selection.clone()).map_err(invalid)?)
    } else if azure.is_some_and(|prepared| prepared.cli) {
        if !key.is_empty() {
            return Err(invalid(
                "choose Azure CLI authorization or an API key, not both",
            ));
        }
        SecretInput::ApiKey(VaultSecret::azure_cli())
    } else if watsonx {
        SecretInput::Watsonx(
            grapt_login::watsonx::ApiKey::new(key).map_err(|_| authorization_failed())?,
        )
    } else if vertex.is_some() {
        SecretInput::Vertex(
            grapt_login::vertex::ServiceAccount::new(key)
                .map_err(|_| invalid("paste a valid Google service-account JSON key"))?,
        )
    } else {
        SecretInput::ApiKey(
            VaultSecret::api_key(key.into())
                .map_err(|_| cloudflare::key_error(id, grapt_login::key::KeyError::Invalid))?,
        )
    })
}

/// Verify a key with no model setup: through its gateway, Azure deployment
/// or Bedrock model when configured, else against the provider directly.
async fn verify_plain_key(
    provider: KeyProvider,
    base: &str,
    secret: VaultSecret,
    cloudflare: Option<CloudflareGatewayScope>,
    azure: Option<super::azure::Prepared>,
    bedrock: Option<super::bedrock::Prepared>,
    id: &str,
) -> Result<VerifiedKey, InvalidRequestErrorDto> {
    if let Some(scope) = cloudflare {
        let listing = provider.cloudflare_listing().map_err(invalid)?;
        let model = grapt_types::ModelId::new(provider.default_model(&listing).map_err(invalid)?)
            .ok_or_else(|| invalid("invalid Cloudflare default model"))?;
        grapt_login::key::cloudflare::verify(base, secret, scope, model, listing).await
    } else if let Some(azure) = azure {
        grapt_login::key::azure::verify(base, secret, &azure.deployment, azure.listing).await
    } else if let Some(super::bedrock::Prepared { model, listing, .. }) = bedrock {
        grapt_login::key::bedrock::verify(base, &model, secret, listing, &grapt_store::SystemClock)
            .await
    } else {
        grapt_login::key::verify(base, provider.placement(), secret).await
    }
    .map_err(|error| verification_failed(id, error))
}

/// Check that a verified key completes a request for the provider's default
/// model, on the protocol its family speaks.
async fn check_completion(
    provider: KeyProvider,
    base: &str,
    verified: VerifiedKey,
    id: &str,
) -> Result<VerifiedKey, InvalidRequestErrorDto> {
    let listing = provider
        .supported_listing(verified.listing())
        .map_err(invalid)?;
    let model = provider.default_model(&listing).map_err(invalid)?;
    let protocol = match provider.family() {
        Family::GoogleGemini => {
            grapt_login::key::verify_completion(base, &verified, &model)
                .await
                .map_err(|error| verification_failed(id, error))?;
            None
        }
        Family::CohereChat => {
            grapt_login::key::verify_cohere_completion(base, &verified, &model)
                .await
                .map_err(|error| verification_failed(id, error))?;
            None
        }
        Family::OpenaiResponses => Some(grapt_login::key::KeyProtocol::Responses),
        Family::AnthropicMessages => Some(grapt_login::key::KeyProtocol::Messages),
        Family::OpenaiCompatible => Some(if provider.id() == "groq" {
            grapt_login::key::KeyProtocol::GroqChat
        } else {
            grapt_login::key::KeyProtocol::Chat
        }),
        Family::BedrockConverse => {
            return Err(invalid("Bedrock requires its native model verification"))
        }
        Family::VertexGemini | Family::VertexAnthropic | Family::WatsonxChat => {
            return Err(invalid(
                "this provider requires its native model verification",
            ))
        }
        Family::ChatgptCodex => return Err(invalid("use the ChatGPT sign-in method")),
    };
    if let Some(protocol) = protocol {
        verified
            .check_model(base, protocol, &model)
            .await
            .map_err(|error| verification_failed(id, error))?;
    }
    Ok(verified)
}

/// The family a named connection being reconnected already uses, so a
/// reconnect keeps its wire.
fn reconnect_wire(
    target: Option<&DtoString>,
    before: Option<&Connections>,
    provider: KeyProvider,
) -> Option<Family> {
    target.and_then(|target| {
        before?.connections.iter().find_map(|record| {
            (record.id.as_str() == target.as_str()
                && record.catalog_provider.as_str() == provider.id())
            .then_some(record.family)
        })
    })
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
            let inputs = KeyInputs::interpret(provider, id.as_str(), request)?;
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
        let inputs = KeyInputs {
            label: Some(label),
            environment: None,
            credential: Credential {
                key: SecretInput::ApiKey(secret),
                setup: None,
                cloudflare: None,
                bedrock: None,
                azure: None,
                vertex: None,
                watsonx: None,
            },
        };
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
        if let Some(model) = credential
            .setup
            .as_ref()
            .and_then(|setup| setup.model.as_ref())
        {
            provider = provider.for_model(model.as_str());
        }
        if let Some(scope) = &credential.cloudflare {
            provider = provider.with_cloudflare(scope).map_err(invalid)?;
        }
        let root = self.root.clone();
        let (before, permit) = tokio::task::spawn_blocking(move || {
            let before = Store::read_snapshot(&root)?;
            grapt_platform::profile_configuration::ConnectionChange::check_source(
                &root,
                before.as_ref(),
            )?;
            Ok::<_, std::io::Error>((before, permit))
        })
        .await
        .map_err(|_| invalid("connection configuration owner stopped"))?
        .map_err(invalid)?;
        // An endpoint's wire is known only once its model is checked, so
        // its connection identity is settled after the check, against the
        // wire the check chose.
        let known = if credential.setup.is_none() {
            Some(
                install::connection_id(
                    before.as_ref(),
                    provider,
                    target.as_ref().map(DtoString::as_str),
                )
                .map_err(invalid)?,
            )
        } else {
            None
        };
        let base = credential.base(provider, before.as_ref(), known.as_ref())?;
        let label = label.unwrap_or_else(|| match &credential.cloudflare {
            Some(scope) => format!("{} ({})", provider.name(), scope.provider().as_str()),
            None => provider.name().into(),
        });
        let checked_completion = credential.checks_completion();
        let wire = reconnect_wire(target.as_ref(), before.as_ref(), provider);
        let (verified, checked) = credential.verify(provider, &base, id, wire).await?;
        provider = checked;
        let verified = if checked_completion {
            verified
        } else {
            check_completion(provider, &base, verified, id).await?
        };
        let connection = match known {
            Some(connection) => connection,
            None => install::connection_id(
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

fn verification_failed(id: &str, error: grapt_login::key::KeyError) -> InvalidRequestErrorDto {
    if matches!(error, grapt_login::key::KeyError::AzureCredentials) {
        return crate::application::support::static_dto(serde_json::json!({
            "_tag":"InvalidRequestError", "kind":grapt_api::wire::INTEGRATION_AZURE_CREDENTIALS_KIND,
            "message":grapt_api::wire::INTEGRATION_AZURE_CREDENTIALS_MESSAGE,
        }));
    }
    if matches!(error, grapt_login::key::KeyError::AwsProfileConfiguration) {
        return crate::application::support::static_dto(serde_json::json!({
            "_tag":"InvalidRequestError", "kind":grapt_api::wire::INTEGRATION_AWS_PROFILE_KIND,
            "message":grapt_api::wire::INTEGRATION_AWS_PROFILE_MESSAGE,
        }));
    }
    if matches!(error, grapt_login::key::KeyError::AwsCredentials) {
        return crate::application::support::static_dto(serde_json::json!({
            "_tag":"InvalidRequestError", "kind":grapt_api::wire::INTEGRATION_AWS_CREDENTIALS_KIND,
            "message":grapt_api::wire::INTEGRATION_AWS_CREDENTIALS_MESSAGE,
        }));
    }
    if matches!(error, grapt_login::key::KeyError::Refused) {
        return crate::application::support::static_dto(serde_json::json!({
            "_tag":"InvalidRequestError",
            "kind":grapt_api::wire::INTEGRATION_KEY_REJECTED_KIND,
            "message":"the provider rejected this key",
        }));
    }
    cloudflare::key_error(id, error)
}
