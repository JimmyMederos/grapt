use super::*;
use crate::plugins::authority::{authorize, Authorized};
use integration::{CommandOperation, CredentialOperation, OauthOperation};
use websearch::Operation as WebsearchOperation;

#[derive(Debug)]
pub(crate) struct ProductPluginHost {
    pub(crate) application: Weak<super::ServerApplication>,
    pub(crate) handle: tokio::runtime::Handle,
    subscriptions: Mutex<BTreeMap<u64, PluginEventSubscription>>,
    next_subscription: Mutex<u64>,
    pub(crate) integration: integration::IntegrationRuntime,
}

#[derive(Debug)]
struct PluginEventSubscription {
    generation: PluginGenerationId,
    process: u64,
    session: grapt_types::SessionId,
    stream: Arc<grapt_api::DogfoodEventSubscription>,
}

impl ProductPluginHost {
    pub(crate) fn new(
        application: Weak<super::ServerApplication>,
        handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            application,
            handle,
            subscriptions: Mutex::new(BTreeMap::new()),
            next_subscription: Mutex::new(1),
            integration: integration::IntegrationRuntime::default(),
        }
    }

    pub(crate) fn application(
        &self,
    ) -> Result<Arc<super::ServerApplication>, ApplicationUnavailable> {
        self.application.upgrade().ok_or(ApplicationUnavailable)
    }

    fn query() -> Result<grapt_api::wire::ProjectCurrentLocationQueryDto, HostError> {
        serde_json::from_value(json!({})).map_err(HostError::Json)
    }

    pub(crate) fn encode<T: serde::Serialize>(value: T) -> Result<Value, serde_json::Error> {
        serde_json::to_value(value)
    }

    pub(crate) fn located(application: &super::ServerApplication, data: Value) -> Value {
        json!({
            "location": {
                "directory": application.catalog_snapshot().directory,
                "project": application.catalog_snapshot().project.as_str(),
            },
            "data": data,
        })
    }

    fn session_get(
        application: &super::ServerApplication,
        authorized: &Authorized<'_>,
    ) -> Result<Value, HostError> {
        let record = application
            .control_record(&authorized.call()?.scope.session)
            .map_err(HostError::Lookup)?;
        Ok(Self::encode(
            application
                .session_response(&record)
                .map_err(HostError::InvalidRequest)?,
        )?)
    }

    /// Create a Session inside the calling Session's project, directory, and
    /// workspace. A guest may not choose another location or parent.
    fn session_create(
        &self,
        application: &super::ServerApplication,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, HostError> {
        let scope = authorized.call()?.scope;
        if payload.get("id").is_some_and(|value| !value.is_null()) {
            return Err(HostError::ClientSessionId);
        }
        let caller = application
            .control_record(&scope.session)
            .map_err(HostError::Lookup)?;
        if let Some(location) = payload.get("location").filter(|value| !value.is_null()) {
            let directory = location.get("directory").and_then(Value::as_str);
            let workspace = location.get("workspaceID").and_then(Value::as_str);
            if directory.is_some_and(|directory| directory != caller.placement.directory())
                || workspace != caller.workspace.as_ref().map(|id| id.as_str())
            {
                return Err(HostError::ForeignLocation);
            }
        }
        if let Some(parent) = payload.get("parentID").filter(|value| !value.is_null()) {
            if parent.as_str() != Some(scope.session.as_str()) {
                return Err(HostError::ForeignParent);
            }
        }
        let mut seed = super::SessionSeed::new(
            caller.project.clone(),
            caller.placement.directory().to_owned(),
            "New session",
        )?;
        if let Some(workspace) = caller.workspace.clone() {
            seed = seed.with_workspace(workspace)?;
        }
        if payload
            .get("parentID")
            .is_some_and(|value| !value.is_null())
        {
            seed = seed.with_parent(scope.session.clone());
        }
        if let Some(agent) = payload.get("agent").and_then(Value::as_str) {
            super::selection::validate_agent(
                application.plugins.service_root(),
                Path::new(caller.placement.directory()),
                agent,
                // This creates a parented primary Session, not a delegated run.
                false,
            )
            .map_err(HostError::Selection)?;
            seed = seed.with_agent(agent)?;
        }
        if let Some(model) = payload.get("model").filter(|value| !value.is_null()) {
            let model = super::selection::resolve_model(application, model)
                .map_err(HostError::Selection)?;
            seed = seed.with_model(model)?;
        }
        let clock = Arc::clone(&application.clock);
        let ids = Arc::clone(&application.ids);
        let created = application
            .control_gateway()
            .exclusive_blocking(move |inbox| {
                let authorities = super::DeterministicAuthorities::new(&*clock, &*ids);
                super::SessionPorts::new(inbox, &authorities).create(&seed)
            })??;
        let record = application
            .control_record(&created.session)
            .map_err(HostError::Lookup)?;
        self.handle
            .block_on(crate::sandbox_worktree_config::observe(
                application,
                &created.session,
                Path::new(record.placement.directory()),
            ));
        Ok(Self::encode(
            application
                .session_response(&record)
                .map_err(HostError::InvalidRequest)?,
        )?)
    }

    fn session_prompt(
        &self,
        application: &Arc<super::ServerApplication>,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, HostError> {
        let scope = authorized.call()?.scope;
        let mut request = payload.clone();
        request
            .as_object_mut()
            .ok_or(HostError::MalformedPrompt)?
            .remove("sessionID");
        let request = serde_json::from_value::<grapt_api::wire::PromptRequestDto>(request)?;
        let session = grapt_api::wire::WireId::parse(scope.session.as_str().to_owned())
            .ok_or(HostError::PromptWireSession)?;
        let response = self
            .handle
            .block_on(application.session_prompt(scope.principal.clone(), session, request))
            .map_err(HostError::Prompt)?;
        Ok(Self::encode(response)?)
    }

    fn session_synthetic(
        &self,
        application: &Arc<super::ServerApplication>,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, HostError> {
        let scope = authorized.call()?.scope;
        let text = payload
            .get("text")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 256 * 1_024)
            .ok_or(HostError::SyntheticText)?
            .to_owned();
        let description = payload
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let metadata = synthetic_metadata(payload)?;
        let delivery = match payload.get("delivery").and_then(Value::as_str) {
            Some("steer") | None => grapt_types::DeliveryMode::Steer,
            Some("queue") => grapt_types::DeliveryMode::Queue,
            Some(_) => return Err(HostError::SyntheticDelivery),
        };
        let resume = payload
            .get("resume")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let input = match payload.get("id").and_then(Value::as_str) {
            Some(raw) => raw
                .parse::<grapt_types::MessageId>()
                .map_err(HostError::SyntheticId)?,
            None => format!(
                "msg_{}",
                grapt_types::IdAuthority::mint(application.ids.as_ref()).as_str()
            )
            .parse()
            .map_err(HostError::MintedSyntheticId)?,
        };
        Ok(self.handle.block_on(application.submit_synthetic(
            scope.principal.clone(),
            crate::application::synthetic_input::Synthetic {
                session: scope.session.clone(),
                input,
                text,
                description,
                metadata,
                delivery,
                resume,
                admission: crate::application::synthetic_input::SyntheticAdmission::Ordinary,
            },
        ))?)
    }

    fn event_subscribe(
        &self,
        context: &PluginHostContext,
        application: &super::ServerApplication,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, HostError> {
        const MAX_PLUGIN_SUBSCRIPTIONS: usize = 64;
        let action = payload
            .get("action")
            .and_then(Value::as_str)
            .ok_or(HostError::SubscribeAction)?;
        let owned =
            |subscription: &PluginEventSubscription| owns(subscription, context, authorized);
        match action {
            "open" => {
                let session = authorized.call()?.scope.session.clone();
                let mut subscriptions = self
                    .subscriptions
                    .lock()
                    .map_err(|_| HostError::SubscriptionsPoisoned)?;
                if subscriptions.len() >= MAX_PLUGIN_SUBSCRIPTIONS {
                    return Err(HostError::SubscriptionBound);
                }
                let stream = Arc::new(application.hub.subscribe_host()?);
                let mut next = self
                    .next_subscription
                    .lock()
                    .map_err(|_| HostError::SubscriptionIdentityPoisoned)?;
                let id = *next;
                *next = next
                    .checked_add(1)
                    .ok_or(HostError::SubscriptionIdentityOverflow)?;
                subscriptions.insert(
                    id,
                    PluginEventSubscription {
                        generation: context.generation(),
                        process: authorized.process,
                        session,
                        stream,
                    },
                );
                Ok(json!({"subscription":id}))
            }
            "next" => {
                let id = payload
                    .get("subscription")
                    .and_then(Value::as_u64)
                    .ok_or(HostError::NextSubscription)?;
                let (stream, session) = {
                    let subscriptions = self
                        .subscriptions
                        .lock()
                        .map_err(|_| HostError::SubscriptionsPoisoned)?;
                    let subscription = subscriptions
                        .get(&id)
                        .filter(|subscription| owned(subscription))
                        .ok_or(HostError::ForeignSubscription)?;
                    (
                        Arc::clone(&subscription.stream),
                        subscription.session.clone(),
                    )
                };
                loop {
                    let Some(frame) = stream.next_frame()? else {
                        return Ok(json!({"done":true}));
                    };
                    let value = event_json(&frame)?;
                    if delivered_to(&value, &session) {
                        return Ok(json!({"done":false,"value":value}));
                    }
                }
            }
            "cancel" => {
                let id = payload
                    .get("subscription")
                    .and_then(Value::as_u64)
                    .ok_or(HostError::CancelSubscription)?;
                let mut subscriptions = self
                    .subscriptions
                    .lock()
                    .map_err(|_| HostError::SubscriptionsPoisoned)?;
                if !subscriptions.get(&id).is_some_and(owned) {
                    return Err(HostError::ForeignSubscription);
                }
                if let Some(subscription) = subscriptions.remove(&id) {
                    subscription.stream.cancel();
                }
                Ok(Value::Null)
            }
            _ => Err(HostError::UnsupportedAction),
        }
    }
}

/// A plugin subscription observes only events of its granted Session; events
/// without a Session are never delivered to plugins.
fn delivered_to(event: &Value, session: &grapt_types::SessionId) -> bool {
    event
        .get("data")
        .and_then(|data| data.get("sessionID"))
        .and_then(Value::as_str)
        == Some(session.as_str())
}

/// Synthetic metadata must be absent or an object so durable admission never
/// stores a shape the history API cannot return.
fn synthetic_metadata(payload: &Value) -> Result<Option<Value>, HostError> {
    match payload.get("metadata") {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::Object(_)) => Ok(Some(value.clone())),
        Some(_) => Err(HostError::SyntheticMetadata),
    }
}

fn event_json(frame: &[u8]) -> Result<Value, HostError> {
    let marker = b"\ndata: ";
    let start = frame
        .windows(marker.len())
        .position(|window| window == marker)
        .map(|index| index + marker.len())
        .ok_or(HostError::MalformedEventFrame)?;
    let end = frame
        .get(start..)
        .and_then(|data| data.windows(2).position(|window| window == b"\n\n"))
        .map(|index| start + index)
        .ok_or(HostError::UnterminatedEventFrame)?;
    serde_json::from_slice::<Value>(&frame[start..end]).map_err(HostError::EventJson)
}

/// The host's read-only inventory answers.
impl ProductPluginHost {
    fn agent_inventory(application: &super::ServerApplication) -> Result<Value, HostError> {
        crate::application::selection::agent_inventory(
            &application.catalog_snapshot(),
            application.plugins.service_root(),
            Path::new(&application.catalog_snapshot().directory),
        )
        .map_err(HostError::Selection)
    }

    fn agent_get(
        application: &super::ServerApplication,
        payload: &Value,
    ) -> Result<Value, HostError> {
        let id = payload
            .get("agentID")
            .and_then(Value::as_str)
            .ok_or(HostError::MissingAgentId)?;
        let agent = Self::agent_inventory(application)?
            .as_array()
            .and_then(|agents| agents.iter().find(|agent| agent["id"] == id))
            .cloned()
            .ok_or_else(|| HostError::AgentMissing(id.to_owned()))?;
        Ok(Self::located(application, agent))
    }

    fn provider_get(
        application: &super::ServerApplication,
        payload: &Value,
    ) -> Result<Value, HostError> {
        let id = payload
            .get("providerID")
            .and_then(Value::as_str)
            .ok_or(HostError::MissingProviderId)?;
        let provider = super::model_inventory::providers(&application.catalog_snapshot())
            .as_array()
            .and_then(|providers| providers.iter().find(|provider| provider["id"] == id))
            .cloned()
            .ok_or_else(|| HostError::ProviderMissing(id.to_owned()))?;
        Ok(Self::located(application, provider))
    }

    fn catalog_list(
        &self,
        application: &super::ServerApplication,
        kind: crate::catalogs::Kind,
    ) -> Result<Value, HostError> {
        self.handle
            .block_on(crate::catalogs::response::<Value>(
                Arc::clone(&application.catalog_snapshot()),
                Self::query()?,
                kind,
            ))
            .map_err(HostError::InvalidRequest)
    }

    fn integration_list(&self, application: &super::ServerApplication) -> Result<Value, HostError> {
        let query = Self::query()?;
        self.handle
            .block_on(crate::plugins::integration_catalog::response(
                &application.catalog_snapshot(),
                &query,
            ))
            .map_err(HostError::InvalidRequest)
    }

    fn integration_get(
        &self,
        application: &super::ServerApplication,
        payload: &Value,
    ) -> Result<Value, HostError> {
        let response = self.integration_list(application)?;
        let id = payload
            .get("integrationID")
            .and_then(Value::as_str)
            .ok_or(HostError::MissingIntegrationId)?;
        let integration = response["data"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["id"] == id))
            .cloned();
        Ok(Self::located(
            application,
            integration.unwrap_or(Value::Null),
        ))
    }

    fn plugin_list(application: &super::ServerApplication) -> Value {
        Self::located(
            application,
            Value::Array(
                application
                    .plugins
                    .active()
                    .into_iter()
                    .map(|plugin| {
                        json!({
                            "id":plugin.id,
                            "exportedID":plugin.id,
                            "declaredTarget":plugin.target,
                            "origin":plugin.origin,
                            "source":plugin.source,
                            "status":plugin.status,
                        })
                    })
                    .collect(),
            ),
        )
    }
}

impl ProductPluginHost {
    fn dispatch(
        &self,
        context: &PluginHostContext,
        operation: HostOperation,
        payload: Value,
    ) -> Result<Value, HostError> {
        let authorized = authorize(context, operation, &payload)?;
        let application = self.application()?;
        let credential = |operation| {
            self.integration_credentials(operation, &application, &authorized, &payload)
                .map_err(HostError::Integration)
        };
        let oauth = |operation| {
            self.integration_oauth(context, operation, &application, &authorized, &payload)
                .map_err(HostError::Integration)
        };
        let command = |operation| {
            self.integration_command(context, operation, &application, &authorized, &payload)
                .map_err(HostError::Integration)
        };
        let websearch = |operation| {
            self.websearch(operation, &application, &authorized, &payload)
                .map_err(HostError::Websearch)
        };
        let project = |project: fn(&crate::application::CatalogProjection) -> Value| {
            Ok(Self::located(
                &application,
                project(&application.catalog_snapshot()),
            ))
        };
        match operation {
            HostOperation::NetworkFetch => Err(HostError::NetworkBroker),
            HostOperation::AgentList => Ok(Self::located(
                &application,
                Self::agent_inventory(&application)?,
            )),
            HostOperation::AgentGet => Self::agent_get(&application, &payload),
            HostOperation::CatalogProviderList => project(super::model_inventory::providers),
            HostOperation::CatalogProviderGet => Self::provider_get(&application, &payload),
            HostOperation::CatalogModelList => project(super::model_inventory::models),
            HostOperation::CatalogModelDefault => project(super::model_inventory::default_model),
            HostOperation::CommandList => {
                self.catalog_list(&application, crate::catalogs::Kind::Commands)
            }
            HostOperation::SkillList => {
                self.catalog_list(&application, crate::catalogs::Kind::Skills)
            }
            HostOperation::ReferenceList => {
                self.catalog_list(&application, crate::catalogs::Kind::References)
            }
            HostOperation::IntegrationList => self.integration_list(&application),
            HostOperation::IntegrationGet => self.integration_get(&application, &payload),
            HostOperation::IntegrationConnectKey => credential(CredentialOperation::ConnectKey),
            HostOperation::IntegrationConnectionActive => credential(CredentialOperation::Active),
            HostOperation::IntegrationConnectionResolve => credential(CredentialOperation::Resolve),
            HostOperation::IntegrationOauthConnect => oauth(OauthOperation::Connect),
            HostOperation::IntegrationOauthStatus => oauth(OauthOperation::Status),
            HostOperation::IntegrationOauthComplete => oauth(OauthOperation::Complete),
            HostOperation::IntegrationOauthCancel => oauth(OauthOperation::Cancel),
            HostOperation::IntegrationCommandConnect => command(CommandOperation::Connect),
            HostOperation::IntegrationCommandStatus => command(CommandOperation::Status),
            HostOperation::IntegrationCommandCancel => command(CommandOperation::Cancel),
            HostOperation::EventSubscribe => {
                self.event_subscribe(context, &application, &authorized, &payload)
            }
            HostOperation::WebsearchProviders => websearch(WebsearchOperation::Providers),
            HostOperation::WebsearchSelectionGet => websearch(WebsearchOperation::GetSelection),
            HostOperation::WebsearchSelectionPut => websearch(WebsearchOperation::SetSelection),
            HostOperation::WebsearchQuery => websearch(WebsearchOperation::Query),
            HostOperation::WebsearchReload => websearch(WebsearchOperation::Reload),
            HostOperation::PluginList => Ok(Self::plugin_list(&application)),
            HostOperation::AgentReload
            | HostOperation::CatalogReload
            | HostOperation::CommandReload
            | HostOperation::IntegrationReload
            | HostOperation::ReferenceReload
            | HostOperation::SkillReload => Ok(Value::Null),
            HostOperation::SessionCreate => {
                self.session_create(&application, &authorized, &payload)
            }
            HostOperation::SessionGet => Self::session_get(&application, &authorized),
            HostOperation::SessionPrompt => {
                self.session_prompt(&application, &authorized, &payload)
            }
            HostOperation::SessionGenerate => {
                Ok(self.session_generate(context, &application, &authorized, &payload)?)
            }
            HostOperation::SessionCommand => {
                Ok(self.session_command(&application, &authorized, &payload)?)
            }
            HostOperation::SessionSynthetic => {
                self.session_synthetic(&application, &authorized, &payload)
            }
            HostOperation::SessionInterrupt => {
                let session = &authorized.call()?.scope.session;
                application
                    .executor
                    .interrupt(session, None)
                    .map_err(HostError::Interrupt)?;
                Ok(Value::Null)
            }
        }
    }
}

impl PluginHost for ProductPluginHost {
    fn call(
        &self,
        context: &PluginHostContext,
        operation: HostOperation,
        payload: Value,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.dispatch(context, operation, payload)?)
    }

    fn generation_closed(&self, generation: PluginGenerationId) {
        self.integration.generation_closed(generation);
        let Ok(mut subscriptions) = self.subscriptions.lock() else {
            return;
        };
        let stale = subscriptions
            .iter()
            .filter_map(|(id, subscription)| (subscription.generation == generation).then_some(*id))
            .collect::<Vec<_>>();
        for id in stale {
            if let Some(subscription) = subscriptions.remove(&id) {
                subscription.stream.cancel();
            }
        }
    }
}

/// A plugin process serves many sessions; a subscription belongs to the one
/// session whose call opened it, and every later use must come from a call in
/// that same session, process and generation.
fn owns(
    subscription: &PluginEventSubscription,
    context: &PluginHostContext,
    authorized: &Authorized<'_>,
) -> bool {
    subscription.generation == context.generation()
        && subscription.process == authorized.process
        && authorized
            .call()
            .is_ok_and(|call| call.scope.session == subscription.session)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum HostError {
    #[error("{0}")]
    Authority(#[from] crate::plugins::authority::AuthorityError),
    #[error("{0}")]
    SessionSeed(#[from] grapt_session::SessionCreateError),
    #[error("{0}")]
    Create(#[from] grapt_runtime::SessionPortError),
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Sse(#[from] grapt_api::SseError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("event owner returned invalid JSON: {0}")]
    EventJson(#[source] serde_json::Error),
    #[error("session.synthetic id is invalid")]
    SyntheticId(#[source] grapt_types::IdError),
    #[error("minted synthetic id is invalid")]
    MintedSyntheticId(#[source] grapt_types::IdError),
    #[error("{0}")]
    Synthetic(#[from] crate::application::synthetic_input::SyntheticSubmitError),
    #[error("{0:?}")]
    Lookup(grapt_api::wire::SessionLookupApplicationError),
    #[error("{0:?}")]
    InvalidRequest(grapt_api::wire::InvalidRequestErrorDto),
    #[error("{0:?}")]
    Prompt(grapt_api::wire::SessionPromptApplicationError),
    #[error("{0}")]
    Selection(String),
    #[error("{0}")]
    Interrupt(#[source] crate::session_status::ActiveExecutionError),
    #[error("Agent not found: {0}")]
    AgentMissing(String),
    #[error("Provider not found: {0}")]
    ProviderMissing(String),
    #[error("{0}")]
    Application(#[from] ApplicationUnavailable),
    #[error("{0}")]
    Command(#[from] super::command::CommandError),
    #[error("{0}")]
    Generate(#[from] super::generate::GenerateError),
    #[error("{0}")]
    Integration(#[from] super::integration::IntegrationError),
    #[error("{0}")]
    Websearch(#[from] super::websearch::WebsearchError),
    #[error("client-selected Session ids are not yet admitted")]
    ClientSessionId,
    #[error("plugin session.create is confined to the calling Session's location")]
    ForeignLocation,
    #[error("plugin session.create may only parent the calling Session")]
    ForeignParent,
    #[error("session.prompt payload is malformed")]
    MalformedPrompt,
    #[error("session.prompt sessionID cannot be represented on the wire")]
    PromptWireSession,
    #[error("session.synthetic requires bounded text")]
    SyntheticText,
    #[error("session.synthetic delivery is invalid")]
    SyntheticDelivery,
    #[error("event.subscribe requires an action")]
    SubscribeAction,
    #[error("plugin event subscriptions are poisoned")]
    SubscriptionsPoisoned,
    #[error("plugin event subscription bound is exhausted")]
    SubscriptionBound,
    #[error("plugin event subscription identity is poisoned")]
    SubscriptionIdentityPoisoned,
    #[error("plugin event subscription identity overflowed")]
    SubscriptionIdentityOverflow,
    #[error("event.subscribe next requires subscription")]
    NextSubscription,
    #[error("event.subscribe cancel requires subscription")]
    CancelSubscription,
    #[error("event.subscribe action is unsupported")]
    UnsupportedAction,
    #[error("session.synthetic metadata must be an object")]
    SyntheticMetadata,
    #[error("event owner returned a malformed SSE frame")]
    MalformedEventFrame,
    #[error("event owner returned an unterminated SSE frame")]
    UnterminatedEventFrame,
    #[error("agent.get requires agentID")]
    MissingAgentId,
    #[error("catalog.provider.get requires providerID")]
    MissingProviderId,
    #[error("integration.get requires integrationID")]
    MissingIntegrationId,
    #[error("plugin network requests are owned by the process sandbox broker")]
    NetworkBroker,
    #[error("plugin event subscription is absent or belongs to another plugin or Session")]
    ForeignSubscription,
}

#[derive(Debug, thiserror::Error)]
#[error("plugin host application is no longer active")]
pub(crate) struct ApplicationUnavailable;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_event_delivery_is_confined_to_the_granted_session() {
        let granted = "ses_granted"
            .parse::<grapt_types::SessionId>()
            .unwrap_or_else(|_| panic!("literal session id was refused"));
        assert!(delivered_to(
            &json!({"type":"session.text.delta","data":{"sessionID":"ses_granted"}}),
            &granted
        ));
        assert!(
            !delivered_to(
                &json!({"type":"session.text.delta","data":{"sessionID":"ses_other"}}),
                &granted
            ),
            "a plugin subscription observed another Session's event"
        );
        assert!(
            !delivered_to(&json!({"type":"server.connected","data":{}}), &granted),
            "a plugin subscription observed a Session-less event"
        );
    }

    #[test]
    fn synthetic_metadata_must_be_an_object_before_admission() {
        assert_eq!(
            synthetic_metadata(&json!({})).map_err(|error| error.to_string()),
            Ok(None)
        );
        assert_eq!(
            synthetic_metadata(&json!({"metadata":{"source":"plugin"}}))
                .map_err(|error| error.to_string()),
            Ok(Some(json!({"source":"plugin"})))
        );
        for invalid in [json!("text"), json!(7), json!([1])] {
            assert_eq!(
                synthetic_metadata(&json!({"metadata": invalid}))
                    .map_err(|error| error.to_string()),
                Err("session.synthetic metadata must be an object".to_owned()),
                "non-object synthetic metadata reached admission"
            );
        }
    }
}
