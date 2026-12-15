//! Bounded integration connection attempts owned by the product host.
//!
//! Every credential a plugin creates is owned by that plugin's transport
//! identity and is readable only by it. OAuth callbacks run in the process of
//! the plugin that registered the method, under the requesting call's grant.
//! A command method runs as a permission-governed product effect attributed to
//! the requesting plugin call; the guest learns only the attempt status.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use grapt_platform::{IntegrationCredentialAuthority, IntegrationCredentialOwner};
use grapt_plugin::PluginGenerationId;
use grapt_types::{ClockAuthority as _, IdAuthority as _, Secret};
use serde_json::{json, Value};

use super::{IntegrationMethod, ProductPluginHost};
use crate::application::ServerApplication;
use crate::plugins::authority::Authorized;

mod command;
mod oauth;

const MAX_ATTEMPTS: usize = 32;
const ATTEMPT_LIFETIME_MS: i64 = 10 * 60 * 1_000;
const MAX_PROVIDER_LIFETIME_MS: i64 = 60 * 60 * 1_000;
const MAX_INPUT_BYTES: usize = 64 * 1_024;
const MAX_ERROR_BYTES: usize = 4 * 1_024;
const MAX_CREDENTIAL_BYTES: usize = 16 * 1_024;

#[derive(Debug, Default)]
pub(crate) struct IntegrationRuntime {
    oauth: Mutex<BTreeMap<String, oauth::OauthAttempt>>,
    commands: Arc<Mutex<BTreeMap<String, command::CommandAttempt>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn bounded_error(error: impl std::fmt::Display) -> String {
    let mut value = error.to_string();
    if value.len() > MAX_ERROR_BYTES {
        let mut end = MAX_ERROR_BYTES;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
    }
    value
}

fn now(application: &ServerApplication) -> i64 {
    application.clock.now().as_millis()
}

fn expiry(created: i64, requested: Option<i64>) -> Result<i64, IntegrationError> {
    let default = created
        .checked_add(ATTEMPT_LIFETIME_MS)
        .ok_or(IntegrationError::ExpiryOverflow)?;
    let maximum = created
        .checked_add(MAX_PROVIDER_LIFETIME_MS)
        .ok_or(IntegrationError::ExpiryOverflow)?;
    Ok(requested
        .filter(|value| *value > created && *value <= maximum)
        .unwrap_or(default))
}

fn mint(application: &ServerApplication, prefix: &str) -> String {
    format!("{prefix}_{}", application.ids.mint().as_str())
}

fn coordinates(payload: &Value) -> Result<(&str, &str), IntegrationError> {
    let integration = payload
        .get("integrationID")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 256)
        .ok_or(IntegrationError::IntegrationId)?;
    let method = payload
        .get("methodID")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 256)
        .ok_or(IntegrationError::MethodId)?;
    Ok((integration, method))
}

fn label(payload: &Value, fallback: &str) -> Result<String, IntegrationError> {
    let label = payload
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or(fallback);
    if label.is_empty() || label.len() > 512 {
        return Err(IntegrationError::LabelBound);
    }
    Ok(label.to_owned())
}

fn attempt_id<'a>(
    payload: &'a Value,
    operation: &'static str,
) -> Result<&'a str, IntegrationError> {
    payload
        .get("attemptID")
        .and_then(Value::as_str)
        .ok_or_else(|| IntegrationError::AttemptRequired(operation))
}

/// Store a command's credential as a key owned by the requesting plugin.
fn store_key_credential(
    application: &ServerApplication,
    owner: &str,
    integration: String,
    label: String,
    credential: &str,
) -> Result<(), IntegrationError> {
    let owner = owner.to_owned();
    let credential = Secret::new(credential.to_owned());
    let now_ms = now(application);
    let id = mint(application, "crd");
    application
        .inbox_gateway()
        .exclusive_blocking(move |inbox| {
            IntegrationCredentialAuthority::new()
                .connect_key(
                    inbox.store_mut(),
                    IntegrationCredentialOwner {
                        plugin: &owner,
                        now_ms,
                    },
                    id,
                    integration,
                    label,
                    credential,
                )
                .map(|_| ())
                .map_err(IntegrationError::CredentialWrite)
        })
        .map_err(IntegrationError::Gateway)?
}

impl IntegrationRuntime {
    pub(crate) fn generation_closed(&self, generation: PluginGenerationId) {
        lock(&self.oauth).retain(|_, attempt| attempt.generation != generation);
        lock(&self.commands).retain(|_, attempt| {
            if attempt.generation != generation {
                return true;
            }
            if let Some(abort) = &attempt.abort {
                abort.abort();
            }
            false
        });
    }
}

impl ProductPluginHost {
    pub(super) fn integration_credentials(
        &self,
        operation: CredentialOperation,
        application: &ServerApplication,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, IntegrationError> {
        match operation {
            CredentialOperation::ConnectKey => {
                authorized.call()?;
                let integration_id = payload
                    .get("integrationID")
                    .and_then(Value::as_str)
                    .ok_or(IntegrationError::ConnectIntegrationId)?;
                let key = payload
                    .get("key")
                    .and_then(Value::as_str)
                    .ok_or(IntegrationError::KeyRequired)?;
                let registry = application.plugins.integration_registry()?;
                if !registry.methods.iter().any(|method| {
                    matches!(method, IntegrationMethod::Key { integration_id: held } if held == integration_id)
                }) {
                    return Err(IntegrationError::KeyUnavailable(integration_id.to_owned()));
                }
                store_key_credential(
                    application,
                    authorized.owner,
                    integration_id.to_owned(),
                    label(payload, integration_id)?,
                    key,
                )?;
                Ok(Value::Null)
            }
            CredentialOperation::Active => {
                let integration_id = payload
                    .get("id")
                    .or_else(|| payload.get("integrationID"))
                    .and_then(Value::as_str)
                    .ok_or(IntegrationError::ActiveIntegrationId)?;
                let integration_id = integration_id.to_owned();
                let owner = authorized.owner.to_owned();
                application
                    .inbox_gateway()
                    .exclusive_blocking(move |inbox| {
                        Ok(IntegrationCredentialAuthority::new()
                            .active(inbox.store(), &owner, &integration_id)
                            .map_err(IntegrationError::CredentialLookup)?
                            .map(|connection| {
                                json!({"type":"credential","id":connection.id(),"label":connection.label()})
                            })
                            .unwrap_or(Value::Null))
                    })
                    .map_err(IntegrationError::Gateway)?
            }
            CredentialOperation::Resolve => {
                let connection = payload
                    .get("connection")
                    .ok_or(IntegrationError::ConnectionRequired)?;
                if connection.get("type").and_then(Value::as_str) != Some("credential") {
                    return Ok(Value::Null);
                }
                let id = connection
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or(IntegrationError::CredentialId)?;
                let id = id.to_owned();
                let owner = authorized.owner.to_owned();
                application
                    .inbox_gateway()
                    .exclusive_blocking(move |inbox| {
                        Ok(IntegrationCredentialAuthority::new()
                            .resolve(inbox.store(), &owner, &id)
                            .map_err(IntegrationError::CredentialLookup)?
                            .map(|credential| credential.into_secret().into_inner())
                            .unwrap_or(Value::Null))
                    })
                    .map_err(IntegrationError::Gateway)?
            }
        }
    }
}

pub(super) enum CredentialOperation {
    ConnectKey,
    Active,
    Resolve,
}

pub(super) enum OauthOperation {
    Connect,
    Status,
    Complete,
    Cancel,
}

pub(super) enum CommandOperation {
    Connect,
    Status,
    Cancel,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum IntegrationError {
    #[error("{0}")]
    Authority(#[from] crate::plugins::authority::AuthorityError),
    #[error("{0}")]
    Application(#[from] super::ApplicationUnavailable),
    #[error("{0}")]
    Runtime(#[from] super::PluginRuntimeError),
    #[error("{0}")]
    Wake(#[from] grapt_engine::wake_custody::WakeError),
    #[error("{0}")]
    Callback(#[from] grapt_plugin::PluginError),
    #[error("OAuth inputs could not be encoded")]
    InputJson(#[source] serde_json::Error),
    #[error("OAuth credential could not be encoded")]
    CredentialJson(#[source] serde_json::Error),
    #[error("{0}")]
    CredentialLookup(#[source] grapt_platform::IntegrationCredentialRefusal),
    #[error("{}", bounded_error(.0))]
    Gateway(#[source] grapt_store::gateway::GatewayError),
    #[error("{}", bounded_error(.0))]
    CredentialWrite(#[source] grapt_platform::IntegrationCredentialRefusal),
    #[error("{message}")]
    Completion {
        message: Box<str>,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("{0}")]
    CommandExecution(#[source] crate::execution_port::ExecutionPortError),
    #[error("integration attempt expiry overflowed")]
    ExpiryOverflow,
    #[error("integration attempt requires a bounded integrationID")]
    IntegrationId,
    #[error("integration attempt requires a bounded methodID")]
    MethodId,
    #[error("integration label must contain 1..=512 UTF-8 bytes")]
    LabelBound,
    #[error("integration.connect.key requires integrationID")]
    ConnectIntegrationId,
    #[error("integration.connect.key requires key")]
    KeyRequired,
    #[error("integration.connection.active requires integration id")]
    ActiveIntegrationId,
    #[error("integration.connection.resolve requires connection")]
    ConnectionRequired,
    #[error("integration credential connection requires id")]
    CredentialId,
    #[error("OAuth authorization mode is absent")]
    MissingOauthMode,
    #[error("OAuth credential callback is absent")]
    MissingCredentialCallback,
    #[error("auto OAuth authorization omitted its credential")]
    MissingAutoCredential,
    #[error("integration.command.connect requires a plugin tool call to attribute its effect")]
    Attribution,
    #[error("integration command application is unavailable")]
    CommandApplication,
    #[error("integration command returned no bounded credential")]
    CommandCredential,
    #[error("{0} requires attemptID")]
    AttemptRequired(&'static str),
    #[error("OAuth attempt not found: {0}")]
    OauthAttemptMissing(String),
    #[error("key method is unavailable: {0}")]
    KeyUnavailable(String),
    #[error("unsupported OAuth authorization mode: {0}")]
    UnsupportedOauthMode(String),
    #[error("OAuth code required: {0}")]
    CodeRequired(String),
    #[error("OAuth attempt expired: {0}")]
    OauthExpired(String),
    #[error("OAuth attempt is not pending: {0}")]
    OauthNotPending(String),
    #[error("OAuth attempt disappeared during completion: {0}")]
    OauthDisappeared(String),
    #[error("command attempt not found: {0}")]
    CommandAttemptMissing(String),
    #[error("OAuth method not found: {integration_id}/{method_id}")]
    OauthMethodMissing {
        integration_id: String,
        method_id: String,
    },
    #[error("Command method not found: {integration_id}/{method_id}")]
    CommandMethodMissing {
        integration_id: String,
        method_id: String,
    },
    #[error("OAuth inputs exceed the {MAX_INPUT_BYTES}-byte bound")]
    InputBound,
    #[error("OAuth attempts exceed the {MAX_ATTEMPTS}-attempt bound")]
    OauthAttemptBound,
    #[error("OAuth credential exceeds the {MAX_CREDENTIAL_BYTES}-byte bound")]
    CredentialBound,
    #[error("command attempts exceed the {MAX_ATTEMPTS}-attempt bound")]
    CommandAttemptBound,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn oauth_completion_source_exposes_the_callback_error() {
        let callback =
            grapt_plugin::PluginError::Invocation(format!("x{}", "é".repeat(MAX_ERROR_BYTES)));
        let error = IntegrationError::from(callback);
        let message = bounded_error(&error).into_boxed_str();
        let completion = IntegrationError::Completion {
            message: message.clone(),
            source: Box::new(error),
        };
        assert_eq!(completion.to_string(), message.as_ref());
        assert_eq!(message.len(), MAX_ERROR_BYTES - 1);
        let callback = completion
            .source()
            .and_then(|source| source.downcast_ref::<IntegrationError>())
            .and_then(std::error::Error::source);
        assert!(matches!(
            callback.and_then(|source| source.downcast_ref::<grapt_plugin::PluginError>()),
            Some(grapt_plugin::PluginError::Invocation(detail)) if detail.len() == MAX_ERROR_BYTES * 2 + 1
        ));
    }
}
