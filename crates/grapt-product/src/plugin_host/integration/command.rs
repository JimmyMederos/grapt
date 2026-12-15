//! Bounded command integration connection attempts owned by the product host.

use std::sync::Arc;

use grapt_plugin::{PluginGenerationId, PluginHostContext};
use serde_json::{json, Value};

use super::{
    attempt_id, coordinates, expiry, label, lock, mint, now, store_key_credential,
    CommandOperation, IntegrationError, MAX_ATTEMPTS, MAX_CREDENTIAL_BYTES,
};
use crate::application::ServerApplication;
use crate::plugin_host::ProductPluginHost;
use crate::plugin_runtime::IntegrationMethod;
use crate::plugins::authority::Authorized;

#[derive(Debug)]
pub(super) struct CommandAttempt {
    pub(super) generation: PluginGenerationId,
    requester: String,
    integration_id: String,
    created: i64,
    expires: i64,
    state: CommandState,
    pub(super) abort: Option<tokio::task::AbortHandle>,
}

#[derive(Debug)]
enum CommandState {
    Pending,
    Complete,
    Failed { error: IntegrationError },
    Expired,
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

impl ProductPluginHost {
    pub(in crate::plugin_host) fn integration_command(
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
        let wake = application
            .coordination
            .wake_slots
            .reserve(&scope.session)?;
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
