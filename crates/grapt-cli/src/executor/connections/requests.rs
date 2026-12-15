//! Provider request builders and credential source reading for connections.

use grapt_api::wire::*;
use grapt_schema::Optional;
use tokio::io::AsyncReadExt;

use super::{protocol, Failure};
use crate::command::login::KeyInput;
use crate::{ApiClient, CliLimits, ExitClass};

pub(super) fn vertex_request(
    vertex: Option<Box<crate::command::login::VertexCoordinates>>,
) -> Result<Optional<VertexProviderRequestDto>, Failure> {
    Ok(match vertex {
        Some(native) => Optional::present(VertexProviderRequestDto {
            auth: Optional::present(VertexAuthRequestDto::ApplicationDefault),
            project: DtoString::try_new(native.project).map_err(|_| protocol())?,
            location: DtoString::try_new(native.location).map_err(|_| protocol())?,
            model: DtoString::try_new(native.model).map_err(|_| protocol())?,
        }),
        None => Optional::absent(),
    })
}

pub(super) fn custom_request(
    setup: Option<Box<crate::command::login::EndpointCoordinates>>,
) -> Result<Optional<CustomProviderRequestDto>, Failure> {
    Ok(match setup {
        Some(setup) => Optional::present(CustomProviderRequestDto {
            endpoint: DtoString::try_new(setup.base_url).map_err(|_| protocol())?,
            model: setup
                .model
                .map(DtoString::try_new)
                .transpose()
                .map_err(|_| protocol())?
                .map_or_else(Optional::absent, Optional::present),
            context_window: setup
                .context_window
                .map_or_else(Optional::absent, Optional::present),
            protocol: setup
                .protocol
                .map_or_else(Optional::absent, Optional::present),
        }),
        None => Optional::absent(),
    })
}

pub(super) fn bedrock_request(
    bedrock: Option<Box<crate::command::login::BedrockCoordinates>>,
    aws_profile: Option<Option<String>>,
) -> Result<Optional<BedrockProviderRequestDto>, Failure> {
    Ok(match bedrock {
        Some(native) => Optional::present(BedrockProviderRequestDto {
            auth: match aws_profile {
                Some(profile) => Optional::present(BedrockAuthRequestDto::AwsChain {
                    profile: profile
                        .map(DtoString::try_new)
                        .transpose()
                        .map_err(|_| protocol())?
                        .map_or_else(Optional::absent, Optional::present),
                }),
                None => Optional::absent(),
            },
            region: DtoString::try_new(native.region).map_err(|_| protocol())?,
            model: DtoString::try_new(native.model).map_err(|_| protocol())?,
            endpoint: native
                .endpoint
                .map(DtoString::try_new)
                .transpose()
                .map_err(|_| protocol())?
                .map_or_else(Optional::absent, Optional::present),
        }),
        None => Optional::absent(),
    })
}

pub(super) fn azure_request(
    azure: Option<Box<crate::command::login::AzureCoordinates>>,
    azure_cli: bool,
) -> Result<Optional<AzureProviderRequestDto>, Failure> {
    Ok(match azure {
        Some(native) => Optional::present(AzureProviderRequestDto {
            auth: Optional::present(if azure_cli {
                AzureAuthRequestDto::AzureCli
            } else {
                AzureAuthRequestDto::ApiKey
            }),
            endpoint: DtoString::try_new(native.endpoint).map_err(|_| protocol())?,
            deployment: DtoString::try_new(native.deployment).map_err(|_| protocol())?,
            model: DtoString::try_new(native.model).map_err(|_| protocol())?,
        }),
        None => Optional::absent(),
    })
}

pub(super) fn cloudflare_request(
    cloudflare: Option<grapt_types::cloudflare::CloudflareGatewayScope>,
) -> Result<Optional<IntegrationCloudflareGatewayConnectDto>, Failure> {
    Ok(match cloudflare {
        Some(scope) => Optional::present(IntegrationCloudflareGatewayConnectDto {
            account: DtoString::try_new(scope.account().as_str()).map_err(|_| protocol())?,
            gateway: DtoString::try_new(scope.gateway().as_str()).map_err(|_| protocol())?,
            provider: DtoString::try_new(scope.provider().as_str()).map_err(|_| protocol())?,
        }),
        None => Optional::absent(),
    })
}

pub(super) async fn choose_key_source(
    client: &ApiClient,
    provider: grapt_connections::catalog::KeyProvider,
    key: KeyInput,
    has_setup: bool,
    limits: CliLimits,
) -> Result<KeyInput, Failure> {
    // An explicit key source wins. With none, the provider's own
    // standard variable is used when it is set, before any prompt,
    // but only by a service this command started: a service already
    // running did not inherit this shell's environment, so it asks.
    // An environment connect carries no endpoint or model setup, so
    // a login that supplies one enters its key instead.
    let key = match key {
        KeyInput::Terminal if client.owns_service() && !has_setup => {
            match crate::executor::connection_client::ambient_variable(provider)
                .map_err(|_| protocol())?
            {
                Some(name) => {
                    crate::executor::emit(
                    format!("Using {name} from the environment; pass --key-stdin to enter a different key."),
                    true,
                    limits,
                )
                .await
                .map_err(|error| (ExitClass::Output, error.to_string()))?;
                    KeyInput::Environment(name.to_owned())
                }
                None => KeyInput::Terminal,
            }
        }
        other => other,
    };
    Ok(key)
}

pub(super) async fn read_key(
    input: KeyInput,
    provider: grapt_connections::catalog::KeyProvider,
    setup: Option<&crate::command::login::EndpointCoordinates>,
) -> Result<String, Failure> {
    let permits_empty = provider.permits_empty_local_key()
        && setup.is_some_and(|setup| setup.base_url.starts_with("http://"));
    let key = match input {
        KeyInput::AwsChain { .. } | KeyInput::AzureCli | KeyInput::GoogleAdc => String::new(),
        KeyInput::Stdin => stdin_key(permits_empty).await?,
        // A local server on this machine usually takes no key;
        // --key-stdin still supplies one for a server that does.
        KeyInput::Terminal
            if permits_empty
                && grapt_connections::catalog::endpoint_provider(provider.id())
                    .is_some_and(|row| row.local.is_some()) =>
        {
            String::new()
        }
        KeyInput::Terminal => crate::client::terminal::read_api_key(permits_empty)
            .map_err(|reason| (ExitClass::Usage, reason.to_string()))?,
        KeyInput::Environment(_) => return Err(protocol()),
    };
    Ok(key)
}

async fn stdin_key(permits_empty: bool) -> Result<String, Failure> {
    let mut bytes = Vec::new();
    tokio::io::stdin()
        .take(515)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| (ExitClass::Usage, "API key stdin is unreadable".into()))?;
    if bytes.len() > 514 {
        return Err((
            ExitClass::Usage,
            "API key stdin exceeds its byte bound".into(),
        ));
    }
    while matches!(bytes.last(), Some(b'\n' | b'\r')) {
        bytes.pop();
    }
    if (!permits_empty && bytes.is_empty())
        || bytes.len() > 512
        || bytes.iter().any(|byte| byte.is_ascii_control())
    {
        return Err((
            ExitClass::Usage,
            "API key stdin must contain one nonempty line of at most 512 bytes".into(),
        ));
    }
    String::from_utf8(bytes).map_err(|_| (ExitClass::Usage, "API key stdin must be UTF-8".into()))
}
