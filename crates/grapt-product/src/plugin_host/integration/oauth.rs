//! Bounded OAuth integration connection attempts owned by the product host.

use grapt_platform::{IntegrationCredentialAuthority, IntegrationCredentialOwner};
use grapt_plugin::{CallAuthority, PluginGenerationId, PluginHostContext};
use grapt_types::Secret;
use serde_json::{json, Value};

use super::{
    attempt_id, bounded_error, coordinates, expiry, label, lock, mint, now, IntegrationError,
    OauthOperation, MAX_ATTEMPTS, MAX_CREDENTIAL_BYTES, MAX_INPUT_BYTES,
};
use crate::application::ServerApplication;
use crate::plugin_host::ProductPluginHost;
use crate::plugin_runtime::IntegrationMethod;
use crate::plugins::authority::Authorized;

#[derive(Debug)]
pub(super) struct OauthAttempt {
    pub(super) generation: PluginGenerationId,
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

impl ProductPluginHost {
    pub(in crate::plugin_host) fn integration_oauth(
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
}
