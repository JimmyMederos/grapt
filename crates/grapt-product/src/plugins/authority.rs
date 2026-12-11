//! The one dispatch chokepoint that turns a proven plugin host context into
//! product authority for a single host operation.
//!
//! The supervisor proves which process sent a request, which plugin that
//! process loaded, and whether the named call grant is live on that process.
//! This module decides what that proof permits: plugin-level reads need only
//! the transport identity; session, credential-writing, web-search, event, and
//! command operations need a live call grant whose scope names the Session.

use grapt_plugin::{ActiveGrant, HostOperation, PluginHostContext};
use serde_json::Value;

/// Product authority carried by a plugin call grant.
pub(crate) struct PluginCallScope {
    pub(crate) principal: grapt_api::SealedPrincipal,
    pub(crate) session: grapt_types::SessionId,
    pub(crate) agent: grapt_types::AgentId,
    /// The message whose tool call or hook opened this grant; product effects
    /// the plugin requests are attributed to it. Absent for context hooks.
    pub(crate) message: Option<grapt_types::MessageId>,
    pub(crate) operations: &'static [HostOperation],
}

/// The authenticated principal is left out: a log line must not carry it.
impl std::fmt::Debug for PluginCallScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginCallScope")
            .field("session", &self.session)
            .field("agent", &self.agent)
            .field("message", &self.message)
            .field("operations", &self.operations)
            .finish_non_exhaustive()
    }
}

/// Operations a Session-scoped plugin call may perform.
pub(crate) const SESSION_CALL_OPERATIONS: &[HostOperation] = &[
    HostOperation::EventSubscribe,
    HostOperation::IntegrationConnectKey,
    HostOperation::IntegrationOauthConnect,
    HostOperation::IntegrationOauthStatus,
    HostOperation::IntegrationOauthComplete,
    HostOperation::IntegrationOauthCancel,
    HostOperation::IntegrationCommandConnect,
    HostOperation::IntegrationCommandStatus,
    HostOperation::IntegrationCommandCancel,
    HostOperation::SessionCreate,
    HostOperation::SessionGet,
    HostOperation::SessionPrompt,
    HostOperation::SessionGenerate,
    HostOperation::SessionCommand,
    HostOperation::SessionSynthetic,
    HostOperation::SessionInterrupt,
    HostOperation::WebsearchSelectionPut,
    HostOperation::WebsearchQuery,
];

enum Class {
    /// Read-only product catalogs and the plugin's own credentials.
    Plugin,
    /// Needs a live grant; the Session comes from the grant.
    Call,
    /// Needs a live grant whose Session equals the payload `sessionID`.
    Session,
}

const fn class(operation: HostOperation) -> Class {
    match operation {
        HostOperation::NetworkFetch
        | HostOperation::AgentList
        | HostOperation::AgentGet
        | HostOperation::AgentReload
        | HostOperation::CatalogProviderList
        | HostOperation::CatalogProviderGet
        | HostOperation::CatalogModelList
        | HostOperation::CatalogModelDefault
        | HostOperation::CatalogReload
        | HostOperation::CommandList
        | HostOperation::CommandReload
        | HostOperation::IntegrationList
        | HostOperation::IntegrationGet
        | HostOperation::IntegrationReload
        | HostOperation::IntegrationConnectionActive
        | HostOperation::IntegrationConnectionResolve
        | HostOperation::PluginList
        | HostOperation::ReferenceList
        | HostOperation::ReferenceReload
        | HostOperation::SkillList
        | HostOperation::SkillReload
        | HostOperation::WebsearchProviders
        | HostOperation::WebsearchSelectionGet
        | HostOperation::WebsearchReload => Class::Plugin,
        HostOperation::EventSubscribe
        | HostOperation::IntegrationConnectKey
        | HostOperation::IntegrationOauthConnect
        | HostOperation::IntegrationOauthStatus
        | HostOperation::IntegrationOauthComplete
        | HostOperation::IntegrationOauthCancel
        | HostOperation::IntegrationCommandConnect
        | HostOperation::IntegrationCommandStatus
        | HostOperation::IntegrationCommandCancel
        | HostOperation::SessionCreate
        | HostOperation::WebsearchSelectionPut
        | HostOperation::WebsearchQuery => Class::Call,
        HostOperation::SessionGet
        | HostOperation::SessionPrompt
        | HostOperation::SessionGenerate
        | HostOperation::SessionCommand
        | HostOperation::SessionSynthetic
        | HostOperation::SessionInterrupt => Class::Session,
    }
}

/// Authority established for one host operation.
pub(crate) struct Authorized<'a> {
    /// The admitted declaration identity that owns durable plugin state.
    pub(crate) owner: &'a str,
    pub(crate) process: u64,
    pub(crate) call: Option<AuthorizedCall<'a>>,
}

pub(crate) struct AuthorizedCall<'a> {
    pub(crate) grant: &'a ActiveGrant,
    pub(crate) scope: &'a PluginCallScope,
}

impl<'a> Authorized<'a> {
    pub(crate) fn call(&self) -> Result<&AuthorizedCall<'a>, AuthorityError> {
        self.call.as_ref().ok_or(AuthorityError::CallRequired)
    }
}

pub(crate) fn authorize<'a>(
    context: &'a PluginHostContext,
    operation: HostOperation,
    payload: &Value,
) -> Result<Authorized<'a>, AuthorityError> {
    let plugin = context.plugin();
    let call = match class(operation) {
        Class::Plugin => None,
        Class::Call | Class::Session => {
            let grant = context.grant().ok_or_else(|| AuthorityError::CallContext {
                plugin: plugin.to_owned(),
                operation,
            })?;
            let scope = grant
                .scope()
                .downcast_ref::<PluginCallScope>()
                .ok_or(AuthorityError::ScopeUnknown)?;
            if !scope.operations.contains(&operation) {
                return Err(AuthorityError::OperationDenied {
                    plugin: plugin.to_owned(),
                    operation,
                });
            }
            if matches!(class(operation), Class::Session) {
                require_granted_session(payload, operation, &scope.session)?;
            }
            Some(AuthorizedCall { grant, scope })
        }
    };
    Ok(Authorized {
        owner: context.owner(),
        process: context.process(),
        call,
    })
}

/// A Session-bound operation may name only the Session its grant was issued for.
fn require_granted_session(
    payload: &Value,
    operation: HostOperation,
    granted: &grapt_types::SessionId,
) -> Result<(), AuthorityError> {
    if session_id(payload, operation)? != *granted {
        return Err(AuthorityError::OtherSession);
    }
    Ok(())
}

pub(crate) fn session_id(
    payload: &Value,
    operation: HostOperation,
) -> Result<grapt_types::SessionId, AuthorityError> {
    payload
        .get("sessionID")
        .and_then(Value::as_str)
        .ok_or(AuthorityError::SessionRequired(operation))?
        .parse::<grapt_types::SessionId>()
        .map_err(|source| AuthorityError::SessionInvalid { operation, source })
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AuthorityError {
    #[error("plugin {plugin} {operation:?} requires an active plugin call; Session authority is not available outside a call")]
    CallContext {
        plugin: String,
        operation: HostOperation,
    },
    #[error("plugin {plugin} call grant does not permit {operation:?}")]
    OperationDenied {
        plugin: String,
        operation: HostOperation,
    },
    #[error("{0:?} requires sessionID")]
    SessionRequired(HostOperation),
    #[error("{operation:?} sessionID is invalid")]
    SessionInvalid {
        operation: HostOperation,
        #[source]
        source: grapt_types::IdError,
    },
    #[error("plugin operation requires an active plugin call")]
    CallRequired,
    #[error("plugin call grant carries an unrecognized scope")]
    ScopeUnknown,
    #[error("plugin call authority belongs to another Session")]
    OtherSession,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_bound_operation_refuses_every_session_but_its_grant() {
        let granted = "ses_granted"
            .parse::<grapt_types::SessionId>()
            .unwrap_or_else(|_| panic!("literal session id was refused"));
        assert_eq!(
            require_granted_session(
                &serde_json::json!({"sessionID":"ses_granted"}),
                HostOperation::SessionInterrupt,
                &granted
            )
            .map_err(|error| error.to_string()),
            Ok(())
        );
        for operation in [
            HostOperation::SessionInterrupt,
            HostOperation::SessionPrompt,
            HostOperation::SessionGet,
        ] {
            assert_eq!(
                require_granted_session(
                    &serde_json::json!({"sessionID":"ses_foreign"}),
                    operation,
                    &granted
                )
                .map_err(|error| error.to_string()),
                Err("plugin call authority belongs to another Session".to_owned()),
                "{operation:?} reached a foreign Session"
            );
        }
        assert!(matches!(
            class(HostOperation::SessionInterrupt),
            Class::Session
        ));
    }
}
