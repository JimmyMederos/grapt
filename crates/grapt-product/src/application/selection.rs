use std::path::Path;

use grapt_api::wire::{NoContent, SessionLookupApplicationError};
use grapt_permission::{preset::Preset, session_mode::Selection};
use grapt_session::selection::{
    select_agent_committed, select_model_committed, select_preset_committed, SelectionError,
};
use grapt_session::{SessionListProjector, SessionStore, SessionStoreError};
use grapt_types::{DeterministicAuthorities, SessionId, SessionMode};
use serde_json::{json, Value};

use super::{
    input_events, model_inventory,
    wire_dto::{decode, invalid, not_found},
    CatalogProjection, ServerApplication,
};

pub(crate) use crate::agent_definitions::composed_agent_ids;
#[cfg(test)]
use grapt_extensions::agent_spec::testkit::PRODUCTION_AGENT_IDS;

/// Test-kit fixture agents. The permission witness agent exists only in test
/// builds; the shipped product never publishes or accepts it.
pub(crate) const FIXTURE_AGENT_IDS: &[&str] = crate::fixture_seam::TESTKIT_AGENT_IDS;

/// Why an agent catalog lookup or selection was refused.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentSelectionError {
    #[error("{0}")]
    CatalogRead(#[from] crate::agent_definitions::AgentCatalogError),
    #[error("{0}")]
    Selection(#[from] crate::agent_definitions::AgentSelectionRefusal),
    #[error("{0}")]
    Inventory(#[from] grapt_extensions::agent_spec::AgentSpecError),
}

impl From<AgentSelectionError> for String {
    fn from(error: AgentSelectionError) -> Self {
        error.to_string()
    }
}

/// Why a requested model selection did not resolve to a composed target.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ModelSelectionError {
    #[error("selected model has no matching composed target authority")]
    UncomposedTarget,
    #[error("{}", format_effort_refusal(effort, model, offered))]
    UnknownReasoningEffort {
        effort: String,
        model: String,
        offered: Vec<String>,
    },
}

impl From<ModelSelectionError> for String {
    fn from(error: ModelSelectionError) -> Self {
        error.to_string()
    }
}

fn format_effort_refusal(effort: &str, model: &str, offered: &[String]) -> String {
    let recovery = if offered.is_empty() {
        "select it without a reasoning effort".to_owned()
    } else {
        format!(
            "choose one of {} or select it without a reasoning effort",
            offered.join(", ")
        )
    };
    format!("unknown reasoning effort '{effort}' for {model}; {recovery}")
}

pub(crate) fn validate_agent(
    service: &Path,
    directory: &Path,
    agent: &str,
    child: bool,
) -> Result<(), AgentSelectionError> {
    if !composed_agent_ids().any(|id| id == agent) {
        crate::agent_definitions::Catalog::read(service, directory)
            .map_err(AgentSelectionError::CatalogRead)?
            .selected_for(agent, child)
            .map_err(AgentSelectionError::Selection)?;
    }
    Ok(())
}

/// When `session`'s history began: the creation of its oldest history-fork
/// ancestor, whose conversation it carries, or its own creation when it
/// forks none. `None` when that is unreadable.
pub(crate) fn history_began(store: &grapt_store::EventStore, session: &SessionId) -> Option<i64> {
    let sessions = SessionStore::over(store);
    let origin = sessions.history_fork_origin(session).ok()?;
    sessions
        .record(&origin)
        .ok()
        .map(|record| record.created_ms)
}

pub(crate) fn resolve_model(
    application: &ServerApplication,
    model: &Value,
) -> Result<Value, ModelSelectionError> {
    let catalog = application.catalog_snapshot();
    resolve_model_in(&catalog, model)
}

pub(crate) fn resolve_model_in(
    catalog: &crate::providers::catalog::CatalogProjection,
    model: &Value,
) -> Result<Value, ModelSelectionError> {
    model_inventory::resolve(catalog, model).ok_or_else(|| {
        let mut base = model.clone();
        let effort = base
            .as_object_mut()
            .and_then(|object| object.remove("variant"));
        match (effort, model_inventory::resolve(catalog, &base)) {
            (Some(effort), Some(resolved)) => effort_refusal(catalog, &resolved, &effort),
            _ => ModelSelectionError::UncomposedTarget,
        }
    })
}

/// Names the refused effort and the ones this model offers, so the caller
/// can pick a sendable level (or none, for the provider default) instead.
fn effort_refusal(
    catalog: &CatalogProjection,
    resolved: &Value,
    effort: &Value,
) -> ModelSelectionError {
    let offered: Vec<String> = catalog
        .inventory
        .iter()
        .flat_map(|inventory| inventory.available())
        .filter(|row| {
            Some(row.provider().as_str()) == resolved["providerID"].as_str()
                && Some(row.id().as_str()) == resolved["id"].as_str()
        })
        .flat_map(|row| row.variants())
        .map(|variant| variant.as_str().to_owned())
        .collect();
    let model = resolved["id"]
        .as_str()
        .unwrap_or("the selected model")
        .to_owned();
    let effort = shown_effort(effort);
    ModelSelectionError::UnknownReasoningEffort {
        effort,
        model,
        offered,
    }
}

/// The refused effort as the refusal echoes it: a bounded prefix, because the
/// request body may carry any JSON value here, up to its own size limit.
fn shown_effort(effort: &Value) -> String {
    const SHOWN_CHARS: usize = 64;
    let effort = effort
        .as_str()
        .map_or_else(|| effort.to_string(), str::to_owned);
    let mut shown: String = effort.chars().take(SHOWN_CHARS).collect();
    if shown.len() < effort.len() {
        shown.push('…');
    }
    shown
}

/// How long a selection that names no composed model waits for an announced
/// provider refresh, such as discovery after start, to publish. Clients allow
/// more than this for the answer.
const REFRESH_SETTLE: std::time::Duration = grapt_api::wire::SESSION_MODEL_REFRESH_WAIT;

/// Wait for an announced provider refresh when `model` names no composed
/// model yet, so the caller's own resolution reads the generation it published.
pub(crate) async fn await_composed(application: &ServerApplication, model: &Value) {
    if resolve_model(application, model).is_err() {
        application.providers.settled(REFRESH_SETTLE).await;
    }
}

/// [`resolve_model`] after [`await_composed`].
pub(crate) async fn resolve_model_settled(
    application: &ServerApplication,
    model: &Value,
) -> Result<Value, ModelSelectionError> {
    await_composed(application, model).await;
    resolve_model(application, model)
}

fn failure(error: SelectionError, session: &SessionId) -> SessionLookupApplicationError {
    match error {
        SelectionError::Read(SessionStoreError::Unknown { .. }) => {
            SessionLookupApplicationError::SessionNotFound(not_found(session))
        }
        other => SessionLookupApplicationError::InvalidRequest(invalid(other)),
    }
}

fn gateway_refusal(error: grapt_store::gateway::GatewayError) -> SessionLookupApplicationError {
    if error.nothing_committed() {
        crate::read_refusal::log_unavailable("session selection", &error);
        SessionLookupApplicationError::Unavailable
    } else {
        SessionLookupApplicationError::InvalidRequest(invalid(error))
    }
}

fn commit_selection(
    application: &ServerApplication,
    session: SessionId,
    commit: impl FnOnce(
            &mut grapt_store::EventStore,
            &DeterministicAuthorities<'_>,
            &SessionId,
        ) -> Result<Option<u64>, SelectionError>
        + Send
        + 'static,
) -> Result<NoContent, SessionLookupApplicationError> {
    let app = application.clone();
    application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*app.clock, &*app.ids);
            if let Some(seq) = commit(inbox.store_mut(), &authorities, &session)
                .map_err(|error| failure(error, &session))?
            {
                input_events::publish(inbox, &app.hub, &session, seq);
            }
            Ok(NoContent)
        })
        .map_err(gateway_refusal)?
}

pub(crate) fn subagent_get(
    application: &ServerApplication,
    session: SessionId,
) -> grapt_api::wire::ApplicationFuture<
    grapt_api::wire::SessionSubagentModelResponseDto,
    SessionLookupApplicationError,
> {
    application.read_projection(
        move |read| {
            let model = grapt_session::selection::subagent_model(
                read.inbox().store().connection(),
                &session,
            )
            .map_err(|error| failure(SelectionError::Read(error), &session))?;
            decode(json!({"data":model}))
                .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))
        },
        |_| SessionLookupApplicationError::Unavailable,
    )
}

pub(crate) async fn subagent_set(
    application: &ServerApplication,
    session: SessionId,
    request: Option<grapt_api::wire::SessionModelSelectDto>,
) -> Result<NoContent, SessionLookupApplicationError> {
    let model = request
        .map(|request| serde_json::to_value(request.model().get()))
        .transpose()
        .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
    let model = match model.as_ref() {
        Some(model) => Some(
            resolve_model_settled(application, model)
                .await
                .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?,
        ),
        None => None,
    };
    super::read_projection::off_worker(
        application,
        move |application| {
            commit_selection(application, session, move |store, authorities, session| {
                grapt_session::selection::select_subagent_model(
                    store,
                    authorities,
                    session,
                    model.as_ref(),
                )
            })
        },
        |detail| SessionLookupApplicationError::InvalidRequest(invalid(detail)),
    )
    .await
}

pub(crate) fn agent(
    application: &ServerApplication,
    session: SessionId,
    request: grapt_api::wire::SessionAgentSelectDto,
) -> Result<NoContent, SessionLookupApplicationError> {
    let agent = request.agent().get().as_inner().clone();
    let record = super::context::stored_record(application, &session)?;
    let target = session.clone();
    let child = application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            grapt_session::subagent::service::child_context_on(inbox.store(), &target)
        })
        .map_err(gateway_refusal)?
        .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?
        .is_some();
    validate_agent(
        application.plugins.service_root(),
        Path::new(record.placement.directory()),
        agent.as_str(),
        child,
    )
    .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
    commit_selection(application, session, move |store, authorities, session| {
        select_agent_committed(
            store,
            authorities,
            session,
            &agent,
            &mut [&mut SessionListProjector],
        )
    })
}

/// Read selection and effective trust from the same resolver used at execution
/// admission. Use the same snapshot for the Session and its ancestors.
pub(crate) fn preset_get(
    application: &ServerApplication,
    session: SessionId,
) -> grapt_api::wire::ApplicationFuture<
    grapt_api::wire::SessionPresetResponseDto,
    SessionLookupApplicationError,
> {
    application.read_projection(
        move |read| {
            let selected = super::context::projected_record(read, &session)?;
            let policy = crate::agent_definitions::effective_policy(
                read.app().plugins.service_root(),
                &selected,
                |id| {
                    SessionStore::over(read.inbox().store())
                        .ancestor(id)
                        .map_err(crate::permission_preset::EffectivePolicyError::ancestor)
                },
            )
            .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
            let selection = Selection::read(selected.preset.as_deref());
            decode(json!({"data":{"selected":selection.preset,"effective":policy.preset.name()}}))
                .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))
        },
        |_| SessionLookupApplicationError::Unavailable,
    )
}

/// Set the Session's permission preset. A mistyped name says which exist,
/// rather than leaving the user believing a trust level is in force. The
/// selection has no live event: clients read it from the Session.
pub(crate) fn preset(
    application: &ServerApplication,
    session: SessionId,
    request: grapt_api::wire::SessionPresetSelectDto,
) -> Result<NoContent, SessionLookupApplicationError> {
    let name = request.preset().get().as_str();
    let (preset, mode) = (Preset::parse(name), SessionMode::parse(name));
    if preset.is_none() && mode.is_none() {
        let available: Vec<&str> = Preset::ALL.iter().map(|preset| preset.name()).collect();
        return Err(SessionLookupApplicationError::InvalidRequest(invalid(
            format!(
                "Unknown permission preset: {name}. Available: {}",
                available.join(", ")
            ),
        )));
    }
    let _idle = mode
        .map(|_| application.coordination.wake_slots.reserve_idle(&session))
        .transpose()
        .map_err(mode_change_refusal)?;
    commit_selection(application, session, move |store, authorities, session| {
        let record = SessionStore::over(store).record(session)?;
        let mut selection = Selection::read(record.preset.as_deref());
        if let Some(mode) = mode {
            selection.mode = mode;
        }
        if let Some(preset) = preset {
            selection.preset = Some(preset.name());
        }
        let encoded = selection.encode();
        select_preset_committed(
            store,
            authorities,
            session,
            encoded.as_deref(),
            &mut [&mut SessionListProjector],
        )
        .map(|_| None)
    })
}

fn mode_change_refusal(
    error: grapt_engine::wake_custody::IdleReservationError,
) -> SessionLookupApplicationError {
    use super::wire_dto::static_dto;
    use grapt_api::wire::{SESSION_MODE_BUSY_KIND, SESSION_MODE_CAPACITY_KIND};
    use grapt_engine::wake_custody::IdleReservationError;
    use tokio::sync::TryAcquireError;

    let (kind, message) = match error {
        IdleReservationError::ServiceCapacity => (
            SESSION_MODE_CAPACITY_KIND,
            "The service is at Session capacity. Retry the mode change shortly.",
        ),
        IdleReservationError::Stopping
        | IdleReservationError::AdmittedWork
        | IdleReservationError::Permits(TryAcquireError::NoPermits) => (
            SESSION_MODE_BUSY_KIND,
            "Wait for the Session to finish its current work before changing mode.",
        ),
        IdleReservationError::Permits(TryAcquireError::Closed) => {
            return SessionLookupApplicationError::InvalidRequest(invalid(
                "Session mode custody is unavailable. Retry the mode change shortly.",
            ));
        }
    };
    SessionLookupApplicationError::InvalidRequest(static_dto(json!({
        "_tag": "InvalidRequestError",
        "kind": kind,
        "field": "mode",
        "message": message,
    })))
}

pub(crate) fn model(
    application: &ServerApplication,
    session: SessionId,
    request: grapt_api::wire::SessionModelSelectDto,
) -> Result<NoContent, SessionLookupApplicationError> {
    let model = serde_json::to_value(request.model().get())
        .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
    let model = resolve_model(application, &model).map_err(|error| {
        grapt_extensions::server_log::warn(format_args!(
            "session model selection refused: {error}"
        ));
        SessionLookupApplicationError::InvalidRequest(invalid(error))
    })?;
    commit_selection(application, session, move |store, authorities, session| {
        select_model_committed(
            store,
            authorities,
            session,
            &model,
            &mut [&mut SessionListProjector],
        )
    })
}

/// The product's agent inventory, shared by the HTTP route and plugin hosts so
/// there is exactly one list to maintain. Internal identities stay hidden;
/// explicit selections can still resolve them.
pub(crate) fn agent_inventory(
    catalog: &CatalogProjection,
    service: &Path,
    directory: &Path,
) -> Result<Value, AgentSelectionError> {
    let mut agents = vec![json!({
        "id": "agt_live_headless1",
        "name": "Live Headless",
        "model": {"providerID": catalog.provider, "id": catalog.model},
        "request": {"settings": {}, "headers": {}, "body": {}},
        "mode": "primary",
        "hidden": true,
        "permissions": [],
    })];
    agents.extend(fixture_agents(catalog));
    let inventory = crate::agent_definitions::Catalog::read(service, directory)
        .map_err(AgentSelectionError::CatalogRead)?
        .inventory()
        .map_err(AgentSelectionError::Inventory)?;
    agents.extend(inventory);
    // Custom definitions may sort before the general-purpose agent.
    agents.sort_by_key(|agent| agent["id"] != "default");
    Ok(Value::Array(agents))
}

#[cfg(feature = "loopback-provider-testkit")]
fn fixture_agents(catalog: &CatalogProjection) -> Vec<Value> {
    vec![json!({
        "id": "agt_dogfood_allow",
        "name": "Dogfood Allow Witness",
        "model": {"providerID": catalog.provider, "id": catalog.model},
        "request": {"settings": {}, "headers": {}, "body": {}},
        "mode": "subagent",
        "hidden": false,
        "permissions": [{"action": "write", "resource": "*", "effect": "allow"}],
    })]
}

#[cfg(not(feature = "loopback-provider-testkit"))]
fn fixture_agents(_catalog: &CatalogProjection) -> Vec<Value> {
    Vec::new()
}

#[cfg(test)]
mod agent_inventory_tests {
    use super::{composed_agent_ids, PRODUCTION_AGENT_IDS};

    #[test]
    fn shipped_inventory_omits_the_permission_witness_and_the_test_kit_injects_it() {
        assert!(!PRODUCTION_AGENT_IDS.contains(&"agt_dogfood_allow"));
        let composed = composed_agent_ids().collect::<Vec<_>>();
        assert!(composed.contains(&"agt_live_headless1"));
        assert_eq!(
            composed.contains(&"agt_dogfood_allow"),
            cfg!(feature = "loopback-provider-testkit"),
            "the witness agent must be present exactly in test-kit builds"
        );
    }
}

#[cfg(test)]
#[test]
fn mode_refusal_distinguishes_service_capacity_from_session_activity(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_engine::wake_custody::{IdleReservationError, WakeSlots, MAX_ACTIVE_EXECUTIONS};

    let slots = WakeSlots::default();
    let mut reservations = Vec::new();
    for index in 0..2 * MAX_ACTIVE_EXECUTIONS {
        let session = format!("ses_mode_capacity_{index}").parse()?;
        reservations.push(slots.reserve_idle(&session)?);
    }
    let idle = "ses_mode_capacity_idle".parse()?;
    let Err(error @ IdleReservationError::ServiceCapacity) = slots.reserve_idle(&idle) else {
        return Err("the idle session should hit service capacity".into());
    };
    let SessionLookupApplicationError::InvalidRequest(body) = mode_change_refusal(error) else {
        return Err("mode refusal should use the invalid request envelope".into());
    };
    assert_eq!(
        body.kind().as_value().map(|kind| kind.as_str()),
        Some("session-mode-capacity")
    );
    drop(reservations);
    let _admitted = slots.reserve(&idle)?;
    let Err(error @ IdleReservationError::AdmittedWork) = slots.reserve_idle(&idle) else {
        return Err("the session should now have admitted work".into());
    };
    let SessionLookupApplicationError::InvalidRequest(body) = mode_change_refusal(error) else {
        return Err("mode refusal should use the invalid request envelope".into());
    };
    assert_eq!(
        body.kind().as_value().map(|kind| kind.as_str()),
        Some("session-mode-busy")
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn a_refused_effort_is_echoed_as_a_bounded_prefix() {
    let huge = serde_json::json!({"effort": "x".repeat(100_000)});
    let shown = shown_effort(&huge);
    assert_eq!(shown.chars().count(), 65);
    assert!(shown.ends_with('…'));
    assert_eq!(shown_effort(&serde_json::json!("high")), "high");
}
