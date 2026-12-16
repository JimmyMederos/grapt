//! Explicit endpoint coordinates share the existing bounded model check; an
//! endpoint named without a model offers every model it serves.

use super::{verification_failed, KeySetupError};
use crate::{catalog::KeyProvider, store::Family};
use grapt_login::vault::VaultSecret;
use std::time::Duration;

#[derive(Debug)]
pub struct CustomSetupInput {
    pub endpoint: String,
    pub model: Option<String>,
    pub context_window: Option<u32>,
    pub protocol: Option<Family>,
}

#[derive(Debug)]
pub struct DatabricksSetupInput {
    pub workspace: String,
    pub model: String,
    pub context_window: u32,
}

#[derive(Debug)]
pub struct ModelSetup {
    pub(crate) endpoint: String,
    pub(crate) model: Option<String>,
    /// Present only with a model: the user's own window for it.
    pub(crate) context_window: Option<u32>,
    pub(crate) permits_empty_key: bool,
    /// A custom endpoint's chosen wire; absent keeps Chat Completions, or the
    /// wire of the connection being reconnected.
    pub(crate) protocol: Option<Family>,
}

impl ModelSetup {
    pub fn entered(
        provider: KeyProvider,
        custom: Option<CustomSetupInput>,
        databricks: Option<DatabricksSetupInput>,
    ) -> Result<Option<Self>, KeySetupError> {
        let setup = match (provider.id(), custom, databricks) {
            (id, Some(custom), None)
                if id == "custom" || crate::catalog::endpoint_provider(id).is_some() =>
            {
                if custom.protocol.is_some() && id != "custom" {
                    return Err(KeySetupError::invalid(
                        "a protocol choice belongs to a custom endpoint; this provider's wire is fixed",
                    ));
                }
                Self {
                    permits_empty_key: provider.permits_empty_local_key()
                        && custom.endpoint.starts_with("http://"),
                    endpoint: grapt_login::vault::localhost_as_loopback(&custom.endpoint),
                    model: custom.model,
                    context_window: custom.context_window,
                    protocol: custom.protocol,
                }
            }
            ("databricks", None, Some(databricks)) => Self {
                endpoint: workspace_endpoint(&databricks.workspace)?,
                model: Some(databricks.model),
                context_window: Some(databricks.context_window),
                permits_empty_key: false,
                protocol: None,
            },
            (id, _, _) if id == "custom" || crate::catalog::endpoint_provider(id).is_some() => {
                return Err(KeySetupError::invalid("enter the API base URL"))
            }
            ("databricks", _, _) => {
                return Err(KeySetupError::invalid(
                    "enter the Databricks workspace URL, model and context window",
                ))
            }
            (_, None, None) => return Ok(None),
            _ => {
                return Err(KeySetupError::invalid(
                    "setup fields do not match the selected integration",
                ))
            }
        };
        if setup.context_window.is_some() && setup.model.is_none() {
            return Err(KeySetupError::invalid(
                "a context window belongs to a named model; enter the model ID too",
            ));
        }
        if setup.model.as_ref().is_some_and(|model| {
            model.is_empty() || model.len() > 256 || model.chars().any(char::is_control)
        }) || setup
            .context_window
            .is_some_and(|window| !(512..=16_777_216).contains(&window))
        {
            return Err(KeySetupError::invalid(
                "enter a model ID and a context window between 512 and 16777216 tokens",
            ));
        }
        grapt_login::vault::ApiDestination::parse(&setup.endpoint).map_err(|_| {
            KeySetupError::invalid(
                "use an HTTPS endpoint, or HTTP on this machine (localhost or 127.0.0.1)",
            )
        })?;
        Ok(Some(setup))
    }

    /// Check the key with one completed request, then publish what the
    /// endpoint serves. A named model with its window is that one model; any
    /// other connect offers every listed model, the checked one first. The
    /// key travels only to this base, and to nothing before its model list or
    /// completion answers. Returns the provider as the checked model's wire
    /// selects it. The whole check, every model tried included, ends within
    /// `budget`, so the client waiting on it hears the answer. `wire` is the
    /// family a named connection being reconnected already uses: a discovered
    /// model must run on it.
    pub async fn verify(
        self,
        provider: KeyProvider,
        wire: Option<Family>,
        base: &str,
        secret: VaultSecret,
        id: &str,
        budget: Duration,
    ) -> Result<(grapt_login::key::VerifiedKey, KeyProvider), KeySetupError> {
        tokio::time::timeout(budget, self.check(provider, wire, base, secret, id))
            .await
            .unwrap_or_else(|_| {
                Err(KeySetupError::Endpoint(format!(
                    "the server at {base} did not finish its model checks within {} seconds; \
                     load the model first, or connect one model by name",
                    budget.as_secs()
                )))
            })
    }

    async fn check(
        self,
        provider: KeyProvider,
        wire: Option<Family>,
        base: &str,
        secret: VaultSecret,
        id: &str,
    ) -> Result<(grapt_login::key::VerifiedKey, KeyProvider), KeySetupError> {
        let failed = |error| match error {
            grapt_login::key::KeyError::Unreachable => KeySetupError::Endpoint(format!(
                "could not reach {base}; start the server there or enter its API base URL"
            )),
            grapt_login::key::KeyError::Listing => KeySetupError::Endpoint(format!(
                "the server at {base} lists no models; load or pull one, then retry"
            )),
            error => verification_failed(id, error),
        };
        let provider = self.chosen_wire(provider, wire)?;
        if let (Some(model), Some(window)) = (&self.model, self.context_window) {
            let provider = provider.for_model(model);
            let listing = serde_json::to_vec(&serde_json::json!({"data":[{
                "id":model, "max_model_len":window,
            }]}))
            .map_err(|error| KeySetupError::invalid(error.to_string()))?;
            let verified = grapt_login::key::verify_model_listing(
                base,
                secret,
                model,
                listing,
                protocol(provider),
            )
            .await
            .map_err(failed)?;
            // Only a verified key reaches the optional catalogue read.
            let listing = grapt_login::key::enrich_listing(&verified, model).await;
            return Ok((verified.with_listing(listing), provider));
        }
        let verified = grapt_login::key::verify(base, provider.placement(), secret)
            .await
            .map_err(failed)?;
        // A named model is the one candidate. Otherwise the listing names the
        // candidates it says can call tools and return text, on the wire of
        // the connection being reconnected if there is one; a candidate that
        // cannot complete or states no window gives way to the next, so an
        // embedding model listed first does not stop the connect.
        let named = self.model.is_some();
        let candidates = match self.model {
            Some(model) => vec![model],
            None => grapt_login::key::candidate_models(verified.listing(), |row| {
                candidate(provider, wire, row)
            }),
        };
        let mut refusal = KeySetupError::Endpoint(format!(
            "the server at {base} lists no model that can call tools and return text; \
             load one that can, then retry"
        ));
        for model in candidates {
            let provider = provider.for_model(&model);
            let protocol = protocol(provider);
            if protocol == grapt_login::key::KeyProtocol::BearerMessages {
                grapt_login::vault::MessagesDestination::parse(base).map_err(|_| {
                    KeySetupError::invalid("use the provider's Messages API base URL")
                })?;
            }
            refusal = match verified.check_model(base, protocol, &model).await {
                Ok(()) => match grapt_login::key::served_listing(&verified, &model).await {
                    // Only a model the served listing says can run is kept.
                    Ok(listing)
                        if provider
                            .runs(&listing, &model)
                            .map_err(|error| KeySetupError::invalid(error.to_string()))? =>
                    {
                        return Ok((verified.with_listing(listing), provider))
                    }
                    Ok(_) => incapable(named.then_some(model.as_str())),
                    Err(error) => served_refusal(error, named.then_some(model.as_str())),
                },
                Err(grapt_login::key::KeyError::Completion) if !named => KeySetupError::Endpoint(
                    "no model the server lists completed a check request; connect one by name"
                        .to_owned(),
                ),
                Err(error) => return Err(failed(error)),
            };
            if named {
                break;
            }
        }
        Err(refusal)
    }

    /// The wire this check uses. A custom endpoint takes the chosen protocol,
    /// or keeps the wire of the connection being reconnected; a choice that
    /// differs from that stored wire is refused rather than silently swapped.
    fn chosen_wire(
        &self,
        provider: KeyProvider,
        stored: Option<Family>,
    ) -> Result<KeyProvider, KeySetupError> {
        if provider.id() != "custom" {
            return Ok(provider);
        }
        let family = match (self.protocol, stored) {
            (Some(chosen), Some(stored)) if chosen != stored => {
                return Err(KeySetupError::invalid(format!(
                    "this connection speaks the {} protocol; reconnect it without a protocol \
                     choice, or connect the {} endpoint under a new connection ID",
                    spelled_protocol(stored),
                    spelled_protocol(chosen)
                )))
            }
            (Some(family), _) | (None, Some(family)) => family,
            (None, None) => return Ok(provider),
        };
        provider
            .with_custom_wire(family)
            .map_err(|error| KeySetupError::invalid(error.to_string()))
    }
}

fn spelled_protocol(family: Family) -> &'static str {
    match family {
        Family::OpenaiResponses => "responses",
        Family::AnthropicMessages => "anthropic",
        _ => "chat",
    }
}

/// Whether a listed row may be tried: it says it can call tools and return
/// text, and it runs on `wire` when the connection already has one.
pub fn candidate(provider: KeyProvider, wire: Option<Family>, row: &serde_json::Value) -> bool {
    row["id"].as_str().is_some_and(|model| {
        let provider = provider.for_model(model);
        wire.is_none_or(|wire| provider.family() == wire) && provider.capable(row).unwrap_or(false)
    })
}

/// The completion check's wire for this provider and model.
fn protocol(provider: KeyProvider) -> grapt_login::key::KeyProtocol {
    if provider.family() == Family::OpenaiResponses {
        grapt_login::key::KeyProtocol::Responses
    } else if provider.family() == Family::AnthropicMessages
        && provider.placement() == grapt_login::key::KeyPlacement::Anthropic
    {
        grapt_login::key::KeyProtocol::Messages
    } else if provider.family() == Family::AnthropicMessages {
        grapt_login::key::KeyProtocol::BearerMessages
    } else if crate::catalog::endpoint_provider(provider.id())
        .is_some_and(|row| row.completion_tokens)
    {
        grapt_login::key::KeyProtocol::CompletionChat
    } else {
        grapt_login::key::KeyProtocol::Chat
    }
}

/// A model the server says cannot call tools or return text.
fn incapable(named: Option<&str>) -> KeySetupError {
    KeySetupError::Endpoint(format!(
        "the server says {} cannot call tools or return text; choose a model that can",
        spelled(named)
    ))
}

/// A model the user named, when it is short and plain enough to repeat, or
/// "the model" otherwise.
fn spelled(named: Option<&str>) -> String {
    named
        .filter(|model| {
            model.len() <= 128
                && model
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._:/@+-".contains(c))
        })
        .map_or_else(|| "the model".to_owned(), |model| format!("model {model}"))
}

/// Why a served listing cannot back a model. Only a model the user named is
/// spelled out: an identity the endpoint returned is its data, not ours, and
/// never reaches a refusal.
fn served_refusal(error: grapt_login::key::ServedError, named: Option<&str>) -> KeySetupError {
    use grapt_login::key::ServedError;
    let model = spelled(named);
    KeySetupError::Endpoint(match error {
        ServedError::Unreadable => "the server's model list is unreadable".to_owned(),
        ServedError::NotServed => {
            format!("the server does not list {model}; choose a model it serves")
        }
        ServedError::NoWindow if named.is_some() => format!(
            "the server reports no context window for {model}; enter the model's context window"
        ),
        ServedError::NoWindow => "the server reports no context window for the models it lists; load one, or connect it by name with its context window".to_owned(),
    })
}

fn workspace_endpoint(workspace: &str) -> Result<String, KeySetupError> {
    grapt_login::vault::ApiDestination::parse(workspace)
        .map_err(|_| KeySetupError::invalid("use an HTTPS Databricks workspace URL"))?;
    let mut endpoint = url::Url::parse(workspace)
        .map_err(|_| KeySetupError::invalid("use an HTTPS Databricks workspace URL"))?;
    if endpoint.path() != "/" {
        return Err(KeySetupError::invalid(
            "enter the Databricks workspace URL without an API path",
        ));
    }
    endpoint.set_path("/ai-gateway/mlflow/v1");
    Ok(endpoint.into())
}
