//! Key setup interpretation, credential verification, and completion checks.

pub mod setup;
#[cfg(test)]
mod tests;

use crate::catalog::KeyProvider;
use crate::setup::{azure, bedrock, vertex, watsonx};
use crate::store::{Connections, Family};
use grapt_login::key::VerifiedKey;
use grapt_login::vault::VaultSecret;
use grapt_types::cloudflare::CloudflareGatewayScope;
use grapt_types::{ClockAuthority, ModelId, ProviderId};
use std::time::Duration;

/// How long a key a browser sign-in obtained waits for other connection changes.
pub const OBTAINED_KEY_PERMIT_WAIT: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum KeySetupError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Endpoint(String),
    #[error("provider authorization failed; check the key and retry Connect")]
    AuthorizationFailed,
    #[error("Google application-default credentials failed")]
    GoogleAdcFailed,
    #[error("Azure credentials failed")]
    AzureCredentials,
    #[error("AWS profile configuration failed")]
    AwsProfileConfiguration,
    #[error("AWS credentials failed")]
    AwsCredentials,
    #[error("the provider rejected this key")]
    KeyRejected,
    #[error("Cloudflare is unavailable; check connectivity and retry Connect")]
    CloudflareUnreachable,
    #[error("Cloudflare verification failed; check the account, gateway, token permissions and provider keys or credits, then retry Connect")]
    CloudflareAuthorizationFailed,
}

impl KeySetupError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

#[derive(Debug)]
pub struct CloudflareGatewayInput {
    pub account: String,
    pub gateway: String,
    pub provider: String,
}

impl std::fmt::Debug for EnteredKeyInput<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnteredKeyInput")
            .field("label", &self.label)
            .field("custom", &self.custom)
            .field("databricks", &self.databricks)
            .field("cloudflare", &self.cloudflare)
            .field("bedrock", &self.bedrock)
            .field("azure", &self.azure)
            .field("vertex", &self.vertex)
            .field("watsonx", &self.watsonx)
            .finish_non_exhaustive()
    }
}

pub struct EnteredKeyInput<'a> {
    pub key: String,
    pub label: Option<String>,
    pub custom: Option<setup::CustomSetupInput>,
    pub databricks: Option<setup::DatabricksSetupInput>,
    pub cloudflare: Option<CloudflareGatewayInput>,
    pub bedrock: Option<bedrock::BedrockSetupInput<'a>>,
    pub azure: Option<azure::AzureSetupInput<'a>>,
    pub vertex: Option<vertex::VertexSetupInput>,
    pub watsonx: Option<watsonx::WatsonxSetupInput>,
}

impl Drop for EnteredKeyInput<'_> {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.key.zeroize();
    }
}

#[derive(Debug)]
pub struct EnvironmentKeyInput {
    pub name: String,
    pub label: Option<String>,
}

#[derive(Debug)]
pub enum KeyInput<'a> {
    Entered(Box<EnteredKeyInput<'a>>),
    Environment(EnvironmentKeyInput),
}

impl std::fmt::Debug for SecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApiKey(_) => f.write_str("SecretInput::ApiKey(<redacted>)"),
            Self::VertexAdc => f.write_str("SecretInput::VertexAdc"),
            Self::Vertex(_) => f.write_str("SecretInput::Vertex(<redacted>)"),
            Self::Watsonx(_) => f.write_str("SecretInput::Watsonx(<redacted>)"),
        }
    }
}

pub enum SecretInput {
    ApiKey(VaultSecret),
    VertexAdc,
    Vertex(grapt_login::vertex::ServiceAccount),
    Watsonx(grapt_login::watsonx::ApiKey),
}

/// A key request interpreted for its provider: how the connection is named
/// and sourced, and the credential to verify.
#[derive(Debug)]
pub struct KeyInputs {
    pub label: Option<String>,
    pub environment: Option<String>,
    pub credential: Credential,
}

/// The secret and the provider-specific setup it was entered with.
#[derive(Debug)]
pub struct Credential {
    pub(crate) key: SecretInput,
    pub(crate) setup: Option<setup::ModelSetup>,
    pub(crate) cloudflare: Option<CloudflareGatewayScope>,
    pub(crate) bedrock: Option<bedrock::Prepared>,
    pub(crate) azure: Option<azure::Prepared>,
    pub(crate) vertex: Option<vertex::Setup>,
    pub(crate) watsonx: Option<watsonx::Setup>,
}

impl Credential {
    pub fn has_model_setup(&self) -> bool {
        self.setup.is_some()
    }

    pub fn model_name(&self) -> Option<&str> {
        self.setup.as_ref().and_then(|setup| setup.model.as_deref())
    }

    pub fn cloudflare(&self) -> Option<&CloudflareGatewayScope> {
        self.cloudflare.as_ref()
    }
}

impl KeyInputs {
    pub fn interpret(
        provider: KeyProvider,
        id: &str,
        request: KeyInput<'_>,
    ) -> Result<Self, KeySetupError> {
        let bedrock = match &request {
            KeyInput::Entered(request) => bedrock::prepare(
                provider,
                request
                    .bedrock
                    .as_ref()
                    .map(|b| bedrock::BedrockSetupInput {
                        region: b.region,
                        model: b.model,
                        endpoint: b.endpoint,
                        auth: match &b.auth {
                            Some(bedrock::BedrockAuthInput::Bearer) => {
                                Some(bedrock::BedrockAuthInput::Bearer)
                            }
                            Some(bedrock::BedrockAuthInput::AwsChain { profile }) => {
                                Some(bedrock::BedrockAuthInput::AwsChain { profile: *profile })
                            }
                            None => None,
                        },
                    }),
            )
            .map_err(|error| KeySetupError::invalid(error.to_string()))?,
            KeyInput::Environment(_) if provider.family() == Family::BedrockConverse => {
                return Err(KeySetupError::invalid(
                    "Bedrock requires the in-app Connect form",
                ))
            }
            KeyInput::Environment(_) => None,
        };
        let azure = match &request {
            KeyInput::Entered(request) => azure::prepare(
                provider,
                request.azure.as_ref().map(|a| azure::AzureSetupInput {
                    endpoint: a.endpoint,
                    deployment: a.deployment,
                    model: a.model,
                    azure_cli: a.azure_cli,
                }),
            )
            .map_err(|error| KeySetupError::invalid(error.to_string()))?,
            KeyInput::Environment(_) if provider.is_azure() => {
                return Err(KeySetupError::invalid(
                    "Azure requires the in-app Connect form",
                ));
            }
            KeyInput::Environment(_) => None,
        };
        match request {
            KeyInput::Entered(request) => Self::entered(provider, id, *request, bedrock, azure),
            KeyInput::Environment(request) => Self::environment(provider, request),
        }
    }

    pub fn from_obtained(secret: VaultSecret, label: String) -> Self {
        Self {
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
        }
    }

    fn entered(
        provider: KeyProvider,
        id: &str,
        mut request: EnteredKeyInput<'_>,
        bedrock: Option<bedrock::Prepared>,
        azure: Option<azure::Prepared>,
    ) -> Result<Self, KeySetupError> {
        let vertex = if provider.family().is_vertex() {
            Some(
                vertex::Setup::new(
                    provider,
                    request.vertex.take().ok_or_else(|| {
                        KeySetupError::invalid(
                            "enter the Vertex project, location and model in Connect",
                        )
                    })?,
                )
                .map_err(|error| KeySetupError::invalid(error.to_string()))?,
            )
        } else if request.vertex.is_some() {
            return Err(KeySetupError::invalid(
                "Vertex setup belongs to a Vertex connection",
            ));
        } else {
            None
        };
        let watsonx = if provider.family() == Family::WatsonxChat {
            Some(
                watsonx::Setup::new(
                    provider,
                    request.watsonx.take().ok_or_else(|| {
                        KeySetupError::invalid("enter the IBM region, project and model in Connect")
                    })?,
                )
                .map_err(|error| KeySetupError::invalid(error.to_string()))?,
            )
        } else if request.watsonx.is_some() {
            return Err(KeySetupError::invalid(
                "watsonx setup belongs to a watsonx connection",
            ));
        } else {
            None
        };
        let cloudflare = cloudflare_scope(id, request.cloudflare.take())?;
        let setup =
            setup::ModelSetup::entered(provider, request.custom.take(), request.databricks.take())?;
        let mut key = std::mem::take(&mut request.key);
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
            label: request.label.take(),
            environment: None,
            credential,
        })
    }

    fn environment(
        provider: KeyProvider,
        request: EnvironmentKeyInput,
    ) -> Result<Self, KeySetupError> {
        let name = request.name;
        if !provider
            .allows_environment(&name)
            .map_err(|error| KeySetupError::invalid(error.to_string()))?
        {
            return Err(KeySetupError::invalid(
                "this variable is not a supported credential source for the provider",
            ));
        }
        let value = std::env::var_os(&name)
            .and_then(|value| value.into_string().ok())
            .ok_or_else(|| {
                KeySetupError::invalid(
                    "credential variable is not available to the service; restart with it exported or use --key-stdin",
                )
            })?;
        Ok(Self {
            label: request.label,
            environment: Some(name),
            credential: Credential {
                key: SecretInput::ApiKey(
                    VaultSecret::api_key(value.into())
                        .map_err(|_| KeySetupError::AuthorizationFailed)?,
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
    /// When `fixture_override` is supplied under the loopback testkit, it
    /// overrides the resolved base (or Cloudflare origin).
    pub fn base(
        &self,
        provider: KeyProvider,
        stored: Option<&Connections>,
        known: Option<&ProviderId>,
        fixture_override: Option<&str>,
    ) -> Result<String, KeySetupError> {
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
        let base = if let Some(fixture) = fixture_override {
            #[cfg(feature = "loopback-testkit")]
            if let Some(scope) = &self.cloudflare {
                grapt_login::key::cloudflare::fixture_base(scope, fixture)
                    .map_err(|_| KeySetupError::invalid("invalid Cloudflare fixture origin"))?
            } else {
                fixture.to_owned()
            }
            #[cfg(not(feature = "loopback-testkit"))]
            {
                let _ = fixture;
                base
            }
        } else {
            base
        };
        Ok(base)
    }

    /// Whether the provider-specific verification already completes a model
    /// request, so no separate completion check follows.
    pub fn checks_completion(&self) -> bool {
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
    pub async fn verify(
        self,
        provider: KeyProvider,
        base: &str,
        id: &str,
        wire: Option<Family>,
        budget: Duration,
        clock: &(dyn ClockAuthority + Sync),
    ) -> Result<(VerifiedKey, KeyProvider), KeySetupError> {
        let vertex_protocol = if provider.family() == Family::VertexAnthropic {
            grapt_login::key::VertexProtocol::Anthropic
        } else {
            grapt_login::key::VertexProtocol::Gemini
        };
        let verified = match (self.vertex, self.watsonx, self.key) {
            (None, Some(setup), SecretInput::Watsonx(key)) => grapt_login::key::verify_watsonx(
                base,
                key,
                setup.project,
                &setup.model,
                setup.listing,
                clock,
            )
            .await
            .map_err(|error| match error {
                grapt_login::key::KeyError::Unreachable => KeySetupError::invalid(
                    "watsonx verification is unavailable; retry Connect shortly",
                ),
                _ => KeySetupError::invalid(
                    "watsonx authorization failed; check the IBM Cloud API key, project permissions, region and model, then retry Connect",
                ),
            })?,
            (Some(setup), None, SecretInput::VertexAdc) => {
                grapt_login::key::verify_vertex_adc(
                    base,
                    &setup.model,
                    vertex_protocol,
                    setup.listing,
                )
                .await
                .map_err(|_| KeySetupError::GoogleAdcFailed)?
            }
            (Some(setup), None, SecretInput::Vertex(key)) => grapt_login::key::verify_vertex(
                base,
                key,
                &setup.model,
                vertex_protocol,
                setup.listing,
                clock,
            )
            .await
            .map_err(|_| {
                KeySetupError::invalid(
                    "Vertex authorization failed; check the service-account key, project permissions, model location and system clock, then retry Connect",
                )
            })?,
            // The checked model's wire, which a discovered model may select,
            // is the wire the connection installs.
            (None, None, SecretInput::ApiKey(secret)) => match self.setup {
                Some(setup) => return setup.verify(provider, wire, base, secret, id, budget).await,
                None => {
                    let target = PlainKeyTarget {
                        cloudflare: self.cloudflare,
                        azure: self.azure,
                        bedrock: self.bedrock,
                    };
                    verify_plain_key(provider, base, secret, target, id, clock).await?
                }
            },
            _ => {
                return Err(KeySetupError::invalid(
                    "credential does not match this integration",
                ))
            }
        };
        Ok((verified, provider))
    }
}

fn cloudflare_scope(
    id: &str,
    entered: Option<CloudflareGatewayInput>,
) -> Result<Option<CloudflareGatewayScope>, KeySetupError> {
    fn parse_part<T>(value: String) -> Result<T, KeySetupError>
    where
        T: TryFrom<String>,
        T::Error: std::fmt::Display,
    {
        value
            .try_into()
            .map_err(|error: T::Error| KeySetupError::invalid(error.to_string()))
    }
    match (id == "cloudflare-ai-gateway", entered) {
        (true, Some(entered)) => Ok(Some(CloudflareGatewayScope::new(
            parse_part(entered.account)?,
            parse_part(entered.gateway)?,
            parse_part(entered.provider)?,
        ))),
        (true, None) => Err(KeySetupError::invalid(
            "enter the Cloudflare account ID, gateway ID and model provider",
        )),
        (false, Some(_)) => Err(KeySetupError::invalid(
            "gateway coordinates apply only to Cloudflare AI Gateway",
        )),
        (false, None) => Ok(None),
    }
}

fn cloudflare_key_error(id: &str, error: grapt_login::key::KeyError) -> KeySetupError {
    if id != "cloudflare-ai-gateway" {
        return KeySetupError::AuthorizationFailed;
    }
    match error {
        grapt_login::key::KeyError::Unreachable => KeySetupError::CloudflareUnreachable,
        _ => KeySetupError::CloudflareAuthorizationFailed,
    }
}

/// Map a low-level [`grapt_login::key::KeyError`] into a typed setup refusal.
pub fn verification_failed(id: &str, error: grapt_login::key::KeyError) -> KeySetupError {
    if matches!(error, grapt_login::key::KeyError::AzureCredentials) {
        return KeySetupError::AzureCredentials;
    }
    if matches!(error, grapt_login::key::KeyError::AwsProfileConfiguration) {
        return KeySetupError::AwsProfileConfiguration;
    }
    if matches!(error, grapt_login::key::KeyError::AwsCredentials) {
        return KeySetupError::AwsCredentials;
    }
    if matches!(error, grapt_login::key::KeyError::Refused) {
        return KeySetupError::KeyRejected;
    }
    cloudflare_key_error(id, error)
}

/// The secret an entered key stands for, given the provider setup: an
/// ambient credential source refuses a pasted key alongside it.
fn entered_secret(
    id: &str,
    key: String,
    vertex: Option<&vertex::Setup>,
    bedrock: Option<&bedrock::Prepared>,
    azure: Option<&azure::Prepared>,
    watsonx: bool,
) -> Result<SecretInput, KeySetupError> {
    Ok(if vertex.is_some_and(|setup| setup.application_default) {
        if !key.is_empty() {
            return Err(KeySetupError::invalid(
                "choose application-default credentials or a service-account key, not both",
            ));
        }
        SecretInput::VertexAdc
    } else if let Some(selection) = bedrock.and_then(|prepared| prepared.aws.as_ref()) {
        if !key.is_empty() {
            return Err(KeySetupError::invalid(
                "choose AWS credential chain or a Bedrock bearer token, not both",
            ));
        }
        SecretInput::ApiKey(
            VaultSecret::aws_chain(selection.clone())
                .map_err(|error| KeySetupError::invalid(error.to_string()))?,
        )
    } else if azure.is_some_and(|prepared| prepared.cli) {
        if !key.is_empty() {
            return Err(KeySetupError::invalid(
                "choose Azure CLI authorization or an API key, not both",
            ));
        }
        SecretInput::ApiKey(VaultSecret::azure_cli())
    } else if watsonx {
        SecretInput::Watsonx(
            grapt_login::watsonx::ApiKey::new(key)
                .map_err(|_| KeySetupError::AuthorizationFailed)?,
        )
    } else if vertex.is_some() {
        SecretInput::Vertex(
            grapt_login::vertex::ServiceAccount::new(key).map_err(|_| {
                KeySetupError::invalid("paste a valid Google service-account JSON key")
            })?,
        )
    } else {
        SecretInput::ApiKey(
            VaultSecret::api_key(key.into())
                .map_err(|_| cloudflare_key_error(id, grapt_login::key::KeyError::Invalid))?,
        )
    })
}

struct PlainKeyTarget {
    cloudflare: Option<CloudflareGatewayScope>,
    azure: Option<azure::Prepared>,
    bedrock: Option<bedrock::Prepared>,
}

/// Verify a key with no model setup: through its gateway, Azure deployment
/// or Bedrock model when configured, else against the provider directly.
async fn verify_plain_key(
    provider: KeyProvider,
    base: &str,
    secret: VaultSecret,
    target: PlainKeyTarget,
    id: &str,
    clock: &(dyn ClockAuthority + Sync),
) -> Result<VerifiedKey, KeySetupError> {
    if let Some(scope) = target.cloudflare {
        let listing = provider
            .cloudflare_listing()
            .map_err(|error| KeySetupError::invalid(error.to_string()))?;
        let model = ModelId::new(
            provider
                .default_model(&listing)
                .map_err(|error| KeySetupError::invalid(error.to_string()))?,
        )
        .ok_or_else(|| KeySetupError::invalid("invalid Cloudflare default model"))?;
        grapt_login::key::cloudflare::verify(base, secret, scope, model, listing).await
    } else if let Some(azure) = target.azure {
        grapt_login::key::azure::verify(base, secret, &azure.deployment, azure.listing).await
    } else if let Some(bedrock::Prepared { model, listing, .. }) = target.bedrock {
        grapt_login::key::bedrock::verify(base, &model, secret, listing, clock).await
    } else {
        grapt_login::key::verify(base, provider.placement(), secret).await
    }
    .map_err(|error| verification_failed(id, error))
}

/// Check that a verified key completes a request for the provider's default
/// model, on the protocol its family speaks.
pub async fn check_completion(
    provider: KeyProvider,
    base: &str,
    verified: VerifiedKey,
    id: &str,
) -> Result<VerifiedKey, KeySetupError> {
    let listing = provider
        .supported_listing(verified.listing())
        .map_err(|error| KeySetupError::invalid(error.to_string()))?;
    let model = provider
        .default_model(&listing)
        .map_err(|error| KeySetupError::invalid(error.to_string()))?;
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
            return Err(KeySetupError::invalid(
                "Bedrock requires its native model verification",
            ))
        }
        Family::VertexGemini | Family::VertexAnthropic | Family::WatsonxChat => {
            return Err(KeySetupError::invalid(
                "this provider requires its native model verification",
            ))
        }
        Family::ChatgptCodex => {
            return Err(KeySetupError::invalid("use the ChatGPT sign-in method"))
        }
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
pub fn reconnect_wire(
    target: Option<&str>,
    before: Option<&Connections>,
    provider: KeyProvider,
) -> Option<Family> {
    target.and_then(|target| {
        before?.connections.iter().find_map(|record| {
            (record.id.as_str() == target && record.catalog_provider.as_str() == provider.id())
                .then_some(record.family)
        })
    })
}
