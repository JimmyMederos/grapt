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
use grapt_plugin::{CallAuthority, PluginGenerationId, PluginHostContext};
use grapt_types::{ClockAuthority as _, IdAuthority as _, Secret};
use serde_json::{json, Value};

use super::{IntegrationMethod, ProductPluginHost};
use crate::dogfood::ServerApplication;
use crate::plugins::authority::Authorized;

const MAX_ATTEMPTS: usize = 32;
const ATTEMPT_LIFETIME_MS: i64 = 10 * 60 * 1_000;
const MAX_PROVIDER_LIFETIME_MS: i64 = 60 * 60 * 1_000;
const MAX_INPUT_BYTES: usize = 64 * 1_024;
const MAX_ERROR_BYTES: usize = 4 * 1_024;
const MAX_CREDENTIAL_BYTES: usize = 16 * 1_024;

#[derive(Debug, Default)]
pub(crate) struct IntegrationRuntime {
    oauth: Mutex<BTreeMap<String, OauthAttempt>>,
    commands: Arc<Mutex<BTreeMap<String, CommandAttempt>>>,
}

#[derive(Debug)]
struct OauthAttempt {
    generation: PluginGenerationId,
    requester: String,
    method_owner: String,
    integration_id: String,
    method_id: String,
    label: String,
    created: i64,
    expires: i64,
    state: OauthState,
}

#[derive(Debug)]
enum OauthState {
    PendingCode { callback: u64 },
    Completing,
    Complete,
    Failed { message: Box<str> },
    Expired,
}

#[derive(Debug)]
struct CommandAttempt {
    generation: PluginGenerationId,
    requester: String,
    integration_id: String,
    created: i64,
    expires: i64,
    state: CommandState,
    abort: Option<tokio::task::AbortHandle>,
}

#[derive(Debug)]
enum CommandState {
    Pending,
    Complete,
    Failed { error: IntegrationError },
    Expired,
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

/// The plugin and authorize callback of a registered OAuth method.
fn oauth_method(
    application: &ServerApplication,
    integration_id: &str,
    method_id: &str,
) -> Result<(String, u64), IntegrationError> {
    application
        .plugins
        .integration_registry()?
        .methods
        .iter()
        .find_map(|method| match method {
            IntegrationMethod::Oauth {
                integration_id: held_integration,
                method_id: held_method,
                plugin_id,
                authorize,
            } if held_integration == integration_id && held_method == method_id => {
                Some((plugin_id.clone(), *authorize))
            }
            IntegrationMethod::Key { .. }
            | IntegrationMethod::Command { .. }
            | IntegrationMethod::Oauth { .. } => None,
        })
        .ok_or_else(|| IntegrationError::OauthMethodMissing {
            integration_id: integration_id.to_owned(),
            method_id: method_id.to_owned(),
        })
}

/// The argv of a registered command method.
fn command_method(
    application: &ServerApplication,
    integration_id: &str,
    method_id: &str,
) -> Result<Vec<String>, IntegrationError> {
    application
        .plugins
        .integration_registry()?
        .methods
        .iter()
        .find_map(|method| match method {
            IntegrationMethod::Command {
                integration_id: held_integration,
                method_id: held_method,
                command,
            } if held_integration == integration_id && held_method == method_id => {
                Some(command.clone())
            }
            IntegrationMethod::Key { .. }
            | IntegrationMethod::Oauth { .. }
            | IntegrationMethod::Command { .. } => None,
        })
        .ok_or_else(|| IntegrationError::CommandMethodMissing {
            integration_id: integration_id.to_owned(),
            method_id: method_id.to_owned(),
        })
}

/// The OAuth authorize inputs, refused above the input bound.
fn bounded_inputs(payload: &Value) -> Result<Value, IntegrationError> {
    let inputs = payload.get("inputs").cloned().unwrap_or_else(|| json!({}));
    if serde_json::to_vec(&inputs)
        .map_err(IntegrationError::InputJson)?
        .len()
        > MAX_INPUT_BYTES
    {
        return Err(IntegrationError::InputBound);
    }
    Ok(inputs)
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

fn owned_by<'a>(
    attempt: Option<&'a mut OauthAttempt>,
    context: &PluginHostContext,
    requester: &str,
    attempt_id: &str,
) -> Result<&'a mut OauthAttempt, IntegrationError> {
    attempt
        .filter(|attempt| {
            attempt.generation == context.generation() && attempt.requester == requester
        })
        .ok_or_else(|| IntegrationError::OauthAttemptMissing(attempt_id.to_owned()))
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

    pub(super) fn integration_oauth(
        &self,
        context: &PluginHostContext,
        operation: OauthOperation,
        application: &ServerApplication,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, IntegrationError> {
        match operation {
            OauthOperation::Connect => {
                self.oauth_connect(context, application, authorized, payload)
            }
            OauthOperation::Status => self.oauth_status(context, application, authorized, payload),
            OauthOperation::Complete => {
                self.oauth_complete(context, application, authorized, payload)
            }
            OauthOperation::Cancel => {
                let attempt_id = attempt_id(payload, "OAuth cancel")?;
                let mut attempts = lock(&self.integration.oauth);
                owned_by(
                    attempts.get_mut(attempt_id),
                    context,
                    authorized.owner,
                    attempt_id,
                )?;
                attempts.remove(attempt_id);
                Ok(Value::Null)
            }
        }
    }

    fn oauth_connect(
        &self,
        context: &PluginHostContext,
        application: &ServerApplication,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, IntegrationError> {
        let call = authorized.call()?;
        let (integration_id, method_id) = coordinates(payload)?;
        let (method_owner, authorize) = oauth_method(application, integration_id, method_id)?;
        let inputs = bounded_inputs(payload)?;
        if lock(&self.integration.oauth).len() >= MAX_ATTEMPTS {
            return Err(IntegrationError::OauthAttemptBound);
        }
        let attempt_id = mint(application, "oauth");
        let authorization = application
            .plugins
            .supervisor()?
            .invoke_callback(
                context.generation(),
                &method_owner,
                authorize,
                inputs,
                CallAuthority::Inherit {
                    parent: call.grant.clone(),
                    call: attempt_id.clone(),
                },
            )
            .map_err(IntegrationError::Callback)?;
        let created = now(application);
        let expires = expiry(
            created,
            authorization.get("expiresAt").and_then(Value::as_i64),
        )?;
        let mode = authorization
            .get("mode")
            .and_then(Value::as_str)
            .ok_or(IntegrationError::MissingOauthMode)?;
        let public = json!({
            "attemptID": attempt_id,
            "url": authorization.get("url").cloned().unwrap_or(Value::Null),
            "instructions": authorization.get("instructions").cloned().unwrap_or(Value::Null),
            "mode": mode,
            "time": {"created": created, "expires": expires},
        });
        let mut attempt = OauthAttempt {
            generation: context.generation(),
            requester: authorized.owner.to_owned(),
            method_owner,
            integration_id: integration_id.to_owned(),
            method_id: method_id.to_owned(),
            label: label(payload, integration_id)?,
            created,
            expires,
            state: OauthState::Completing,
        };
        match mode {
            "code" => {
                let callback = authorization
                    .get("credentialCallback")
                    .and_then(Value::as_u64)
                    .filter(|callback| *callback > 0)
                    .ok_or(IntegrationError::MissingCredentialCallback)?;
                attempt.state = OauthState::PendingCode { callback };
            }
            "auto" => {
                let credential = authorization
                    .get("credential")
                    .cloned()
                    .ok_or(IntegrationError::MissingAutoCredential)?;
                attempt.state = match self.persist_oauth(application, &attempt, credential) {
                    Ok(()) => OauthState::Complete,
                    Err(error) => OauthState::Failed {
                        message: bounded_error(error).into_boxed_str(),
                    },
                };
            }
            other => return Err(IntegrationError::UnsupportedOauthMode(other.to_owned())),
        }
        let mut attempts = lock(&self.integration.oauth);
        if attempts.len() >= MAX_ATTEMPTS {
            return Err(IntegrationError::OauthAttemptBound);
        }
        attempts.insert(attempt_id, attempt);
        Ok(public)
    }

    fn oauth_complete(
        &self,
        context: &PluginHostContext,
        application: &ServerApplication,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, IntegrationError> {
        let call = authorized.call()?;
        let attempt_id = attempt_id(payload, "OAuth completion")?.to_owned();
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .filter(|code| !code.is_empty() && code.len() <= 16 * 1_024)
            .ok_or_else(|| IntegrationError::CodeRequired(attempt_id.to_owned()))?
            .to_owned();
        let (owner, callback) = {
            let mut attempts = lock(&self.integration.oauth);
            let attempt = owned_by(
                attempts.get_mut(&attempt_id),
                context,
                authorized.owner,
                &attempt_id,
            )?;
            if now(application) >= attempt.expires {
                attempt.state = OauthState::Expired;
                return Err(IntegrationError::OauthExpired(attempt_id.to_owned()));
            }
            let OauthState::PendingCode { callback } = attempt.state else {
                return Err(IntegrationError::OauthNotPending(attempt_id.to_owned()));
            };
            attempt.state = OauthState::Completing;
            (attempt.method_owner.clone(), callback)
        };
        let credential = application
            .plugins
            .supervisor()?
            .invoke_callback(
                context.generation(),
                &owner,
                callback,
                json!(code),
                CallAuthority::Inherit {
                    parent: call.grant.clone(),
                    call: attempt_id.clone(),
                },
            )
            .map_err(IntegrationError::Callback);
        let mut attempts = lock(&self.integration.oauth);
        let attempt = attempts
            .get_mut(&attempt_id)
            .ok_or_else(|| IntegrationError::OauthDisappeared(attempt_id.to_owned()))?;
        let outcome =
            credential.and_then(|credential| self.persist_oauth(application, attempt, credential));
        match outcome {
            Ok(()) => {
                attempt.state = OauthState::Complete;
                Ok(Value::Null)
            }
            Err(error) => {
                let message = bounded_error(&error).into_boxed_str();
                attempt.state = OauthState::Failed {
                    message: message.clone(),
                };
                Err(IntegrationError::Completion {
                    message,
                    source: Box::new(error),
                })
            }
        }
    }

    fn persist_oauth(
        &self,
        application: &ServerApplication,
        attempt: &OauthAttempt,
        credential: Value,
    ) -> Result<(), IntegrationError> {
        let encoded = serde_json::to_vec(&credential).map_err(IntegrationError::CredentialJson)?;
        if encoded.len() > MAX_CREDENTIAL_BYTES {
            return Err(IntegrationError::CredentialBound);
        }
        let requester = attempt.requester.clone();
        let now_ms = now(application);
        let write = grapt_platform::IntegrationOAuthWrite {
            id: mint(application, "crd"),
            integration_id: attempt.integration_id.clone(),
            label: attempt.label.clone(),
            method_id: attempt.method_id.clone(),
            credential: Secret::new(credential),
        };
        application
            .inbox_gateway()
            .exclusive_blocking(move |inbox| {
                IntegrationCredentialAuthority::new()
                    .connect_oauth(
                        inbox.store_mut(),
                        IntegrationCredentialOwner {
                            plugin: &requester,
                            now_ms,
                        },
                        write,
                    )
                    .map(|_| ())
                    .map_err(IntegrationError::CredentialWrite)
            })
            .map_err(IntegrationError::Gateway)?
    }

    fn oauth_status(
        &self,
        context: &PluginHostContext,
        application: &ServerApplication,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, IntegrationError> {
        let attempt_id = attempt_id(payload, "OAuth status")?;
        let mut attempts = lock(&self.integration.oauth);
        let attempt = owned_by(
            attempts.get_mut(attempt_id),
            context,
            authorized.owner,
            attempt_id,
        )?;
        if now(application) >= attempt.expires
            && matches!(attempt.state, OauthState::PendingCode { .. })
        {
            attempt.state = OauthState::Expired;
        }
        let (status, message) = match &attempt.state {
            OauthState::PendingCode { .. } | OauthState::Completing => ("pending", None),
            OauthState::Complete => ("complete", None),
            OauthState::Failed { message } => ("failed", Some(message)),
            OauthState::Expired => ("expired", None),
        };
        let mut value = json!({
            "status": status,
            "time": {"created": attempt.created, "expires": attempt.expires},
        });
        if let Some(message) = message {
            value["message"] = json!(message);
        }
        Ok(value)
    }

    pub(super) fn integration_command(
        &self,
        context: &PluginHostContext,
        operation: CommandOperation,
        application: &ServerApplication,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, IntegrationError> {
        match operation {
            CommandOperation::Connect => {
                self.command_connect(context, application, authorized, payload)
            }
            CommandOperation::Status => {
                let attempt_id = attempt_id(payload, "command status")?;
                let mut attempts = lock(&self.integration.commands);
                let attempt = attempts
                    .get_mut(attempt_id)
                    .filter(|attempt| {
                        attempt.generation == context.generation()
                            && attempt.requester == authorized.owner
                    })
                    .ok_or_else(|| {
                        IntegrationError::CommandAttemptMissing(attempt_id.to_owned())
                    })?;
                if now(application) >= attempt.expires
                    && matches!(attempt.state, CommandState::Pending)
                {
                    if let Some(abort) = attempt.abort.take() {
                        abort.abort();
                    }
                    attempt.state = CommandState::Expired;
                }
                let (status, message) = match &attempt.state {
                    CommandState::Pending => ("pending", None),
                    CommandState::Complete => ("complete", None),
                    CommandState::Failed { error } => ("failed", Some(error.to_string())),
                    CommandState::Expired => ("expired", None),
                };
                let mut value = json!({
                    "status": status,
                    "integrationID": attempt.integration_id,
                    "time": {"created": attempt.created, "expires": attempt.expires},
                });
                if let Some(message) = message {
                    value["message"] = json!(message);
                }
                Ok(value)
            }
            CommandOperation::Cancel => {
                let attempt_id = attempt_id(payload, "command cancel")?;
                let mut attempts = lock(&self.integration.commands);
                let owned = attempts.get(attempt_id).is_some_and(|attempt| {
                    attempt.generation == context.generation()
                        && attempt.requester == authorized.owner
                });
                if !owned {
                    return Err(IntegrationError::CommandAttemptMissing(
                        attempt_id.to_owned(),
                    ));
                }
                if let Some(attempt) = attempts.remove(attempt_id) {
                    if let Some(abort) = attempt.abort {
                        abort.abort();
                    }
                }
                Ok(Value::Null)
            }
        }
    }

    fn command_connect(
        &self,
        context: &PluginHostContext,
        application: &ServerApplication,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, IntegrationError> {
        let scope = authorized.call()?.scope;
        let message = scope.message.clone().ok_or(IntegrationError::Attribution)?;
        let (integration_id, method_id) = coordinates(payload)?;
        let argv = command_method(application, integration_id, method_id)?;
        let created = now(application);
        let expires = expiry(created, None)?;
        let attempt_id = mint(application, "command");
        let wake = application.wake_slots.reserve(&scope.session)?;
        {
            let mut attempts = lock(&self.integration.commands);
            if attempts.len() >= MAX_ATTEMPTS {
                return Err(IntegrationError::CommandAttemptBound);
            }
            attempts.insert(
                attempt_id.clone(),
                CommandAttempt {
                    generation: context.generation(),
                    requester: authorized.owner.to_owned(),
                    integration_id: integration_id.to_owned(),
                    created,
                    expires,
                    state: CommandState::Pending,
                    abort: None,
                },
            );
        }
        let attempts = Arc::clone(&self.integration.commands);
        let weak = Arc::downgrade(&self.application()?);
        let id = attempt_id.clone();
        let integration = integration_id.to_owned();
        let owner = authorized.owner.to_owned();
        let attempt_label = label(payload, integration_id)?;
        let session = scope.session.clone();
        let agent = scope.agent.clone();
        let principal = scope.principal.clone();
        let task = self.handle.spawn(async move {
            let _completion = wake.completion();
            let outcome = wake
                .run_activity(async move {
                    let application = weak.upgrade().ok_or(IntegrationError::CommandApplication)?;
                    let credential = application
                        .executor
                        .plugin_integration_command(session, message, agent, principal, argv)
                        .await
                        .map_err(IntegrationError::CommandExecution)?;
                    let credential = credential.trim();
                    if credential.is_empty() || credential.len() > MAX_CREDENTIAL_BYTES {
                        return Err(IntegrationError::CommandCredential);
                    }
                    store_key_credential(
                        &application,
                        &owner,
                        integration,
                        attempt_label,
                        credential,
                    )
                })
                .await;
            let mut attempts = lock(&attempts);
            let Some(attempt) = attempts.get_mut(&id) else {
                return;
            };
            if !matches!(attempt.state, CommandState::Pending) {
                return;
            }
            attempt.abort = None;
            attempt.state = match outcome {
                Ok(()) => CommandState::Complete,
                Err(error) => CommandState::Failed { error },
            };
        });
        if let Some(attempt) = lock(&self.integration.commands).get_mut(&attempt_id) {
            if matches!(attempt.state, CommandState::Pending) {
                attempt.abort = Some(task.abort_handle());
            }
        }
        Ok(json!({"attemptID": attempt_id, "time": {"created": created, "expires": expires}}))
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
    Application(#[from] super::host::ApplicationUnavailable),
    #[error("{0}")]
    Runtime(#[from] super::PluginRuntimeError),
    #[error("{0}")]
    Wake(#[from] crate::dogfood::wake_custody::WakeError),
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
    CommandExecution(#[source] crate::dogfood::execution_port::ExecutionPortError),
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
