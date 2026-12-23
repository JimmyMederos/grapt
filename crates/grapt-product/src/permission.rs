//! Product-owned permission application seam over the shared durable store.

use std::sync::MutexGuard;
pub(crate) mod grants;

use grapt_api::wire::{
    ApplicationFuture, ApplicationUnavailable, NoContent, PermissionApplicationError,
    PermissionCreateRequestDto, PermissionCreateResponseDto, PermissionGlobalListResponseDto,
    PermissionListResponseDto, PermissionLocationQueryDto, PermissionReplyDto,
    PermissionReplyRequestDto, PermissionResponseDto, WireId,
};
use grapt_api::SealedPrincipal;
use grapt_permission::{
    DecisionIds, PermissionCreateEffect, PermissionHttpError, PermissionHttpLifecycle,
    PermissionHttpReply, PermissionHttpRequest, PermissionHttpSource, PermissionHttpState,
    PermissionOwner, PermissionReplyCommand,
};
use grapt_types::{
    AgentId, CasOutcome, ClockAuthority, DecisionNonce, IdAuthority, PermissionId, RequestId,
    SessionId,
};
use serde_json::{json, Value};

use crate::application::ServerApplication;
use crate::permission_view::{include_preview, permission_owner};
use crate::wire_dto::{decode, invalid, ready, static_dto, unknown};

pub(crate) fn saved(
    application: &ServerApplication,
    project: Option<grapt_types::ProjectId>,
) -> ApplicationFuture<grapt_api::wire::PermissionSavedListResponseDto, PermissionApplicationError>
{
    application.read_projection(
        move |read| saved_on(read.inbox().store(), project.as_ref()),
        read_refusal,
    )
}

fn saved_on(
    store: &grapt_store::EventStore,
    project: Option<&grapt_types::ProjectId>,
) -> Result<grapt_api::wire::PermissionSavedListResponseDto, PermissionApplicationError> {
    use base64::Engine as _;
    let rules = PermissionHttpState::saved_rules(store, project)
        .map_err(|error| map_permission_error(error, None))?;
    let data = rules.into_iter().map(|rule| {
        // Domain identity is the unique replayable (project, action, resource)
        // tuple. JSON array framing prevents concatenation collisions; the
        // public alias remains stable across store replay and service restart.
        let tuple = serde_json::to_vec(&(rule.project.as_str(), &rule.action, &rule.resource)).map_err(invalid_request)?;
        let digest = ring::digest::digest(&ring::digest::SHA256, &tuple);
        let id = format!("psv_{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.as_ref()));
        Ok(json!({"id":id, "projectID":rule.project.as_str(), "action":rule.action, "resource":rule.resource}))
    }).collect::<Result<Vec<_>, PermissionApplicationError>>()?;
    decode(json!({"data":data})).map_err(invalid_request)
}

pub(crate) fn list(
    application: &ServerApplication,
    principal: SealedPrincipal,
    query: PermissionLocationQueryDto,
) -> ApplicationFuture<PermissionGlobalListResponseDto, PermissionApplicationError> {
    let application = application.clone();
    Box::pin(async move {
        let location = crate::locations::resolve(&application.catalog_snapshot(), &query)
            .await
            .map_err(|error| PermissionApplicationError::InvalidRequest(invalid(error)))?;
        // The frozen global request list reads pending/suspended requests from
        // the store, irrespective of their session directory. Keep the Rust
        // authenticated owner filter; selected location is the response envelope.
        let response = list_for(&application, principal, None).await?;
        decode(json!({"location":location.wire(), "data":response.data().get(), "hasMore":response.has_more().get()}))
            .map_err(|error| PermissionApplicationError::InvalidRequest(invalid(error)))
    })
}

pub(crate) fn create(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session_id: WireId<SessionId>,
    request: PermissionCreateRequestDto,
) -> ApplicationFuture<PermissionCreateResponseDto, PermissionApplicationError> {
    let application = application.clone();
    Box::pin(async move {
        let session = session_id.into_inner();
        ensure_writer(&application, &session).await?;
        write(&application.inbox_gateway(), move |inbox| {
            create_now(&application, inbox, &principal, session, request)
        })
        .await
    })
}

/// A session restored after a restart holds no writer until something acts
/// on it. A permission write takes it the way every other session write
/// does, once the session is known to exist, instead of refusing until an
/// unrelated interrupt or prompt has taken it.
async fn ensure_writer(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<(), PermissionApplicationError> {
    let application = application.clone();
    let session = session.clone();
    tokio::task::spawn_blocking(move || {
        let known = session.clone();
        application
            .inbox_gateway()
            .exclusive_blocking(move |inbox| session_record(inbox.store(), &known).map(drop))
            .map_err(write_refusal)??;
        application
            .ensure_session_writer(&session)
            .map_err(|refusal| {
                if refusal.is_busy() {
                    unavailable()
                } else {
                    invalid_request(refusal)
                }
            })
    })
    .await
    .map_err(|error| {
        crate::diagnostics::report(format!("permission writer preflight task failed: {error}"));
        unavailable()
    })?
}

fn invalid_request(error: impl ToString) -> PermissionApplicationError {
    PermissionApplicationError::InvalidRequest(invalid(error))
}

/// Decide a permission request synchronously; the route answers at once.
fn create_now(
    application: &ServerApplication,
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    principal: &SealedPrincipal,
    session: SessionId,
    request: PermissionCreateRequestDto,
) -> Result<PermissionCreateResponseDto, PermissionApplicationError> {
    let record = session_record(inbox.store(), &session)?;

    let value = serde_json::to_value(request).map_err(invalid_request)?;
    let id = match value.get("id").and_then(Value::as_str) {
        Some(raw) => raw
            .parse()
            .map_err(|_| invalid_request("permission id is invalid"))?,
        None => application.mint_permission().map_err(invalid_request)?,
    };
    let action = value
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_request("permission action is absent"))?;
    let agent =
        permission_agent(value.get("agent"), record.agent.as_deref()).map_err(invalid_request)?;
    let policy = crate::agent_definitions::effective_policy(
        application.plugins.service_root(),
        &record,
        |id| {
            grapt_session::SessionStore::over(inbox.store())
                .ancestor(id)
                .map_err(crate::permission_preset::EffectivePolicyError::ancestor)
        },
    )
    .map_err(invalid_request)?;
    let resources = json_strings(value.get("resources")).map_err(invalid_request)?;
    let checks = resources
        .iter()
        .map(|resource| grapt_permission::PermissionConsequence {
            action: action.to_owned(),
            resource: resource.clone(),
        })
        .collect::<Vec<_>>();
    let layers = policy.layers(
        configured_agent_allows(&agent, action).then_some(action),
        &checks,
    );
    let save = value
        .get("save")
        .map(|value| json_strings(Some(value)))
        .transpose()
        .map_err(invalid_request)?;
    if save
        .as_ref()
        .is_some_and(|entries| entries.iter().any(|entry| !resources.contains(entry)))
    {
        return Err(invalid_request(
            "saved approval must name an exact requested resource",
        ));
    }
    // Only the Session's own tool runtime binds an ask to a tool call. A client
    // ask naming one would replay as a second or foreign ask for that call.
    if value.get("source").is_some() {
        return Err(invalid_request(
            "a tool permission source is recorded only by the Session's tool runtime; \
             create the ask without `source`",
        ));
    }
    let event = application.mint_event().map_err(invalid_request)?;
    let owner = permission_owner(principal);
    let created_ms = application.clock.now().as_millis();
    let result = {
        let mut permissions = application.lock_permissions();
        let result = permissions.create(
            inbox.store_mut(),
            &owner,
            &event,
            &id,
            &session,
            &agent,
            &layers,
            &application.catalog_snapshot().project,
            action,
            &resources,
            save.as_deref(),
            value.get("metadata"),
            None,
            created_ms,
        );
        if matches!(result, Ok(PermissionCreateEffect::Ask)) {
            crate::application::input_events::publish_id(inbox, &application.hub, &session, &event);
        }
        result
    };
    match result {
        Ok(effect) => {
            let effect = match effect {
                PermissionCreateEffect::Ask => "ask",
                PermissionCreateEffect::Allow => "allow",
                PermissionCreateEffect::Deny => "deny",
            };
            decode(json!({"data": {"id": id.as_str(), "effect": effect}})).map_err(invalid_request)
        }
        Err(error) => Err(map_permission_error(error, Some(&id))),
    }
}

pub(crate) fn session_list(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session_id: WireId<SessionId>,
) -> ApplicationFuture<PermissionListResponseDto, PermissionApplicationError> {
    list_for(application, principal, Some(session_id.into_inner()))
}

pub(crate) fn get(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session_id: WireId<SessionId>,
    request_id: WireId<PermissionId>,
) -> ApplicationFuture<PermissionResponseDto, PermissionApplicationError> {
    let session = session_id.into_inner();
    let id = request_id.into_inner();
    application.read_projection(
        move |read| {
            let inbox = read.inbox();
            session_record(inbox.store(), &session)?;
            let owner = permission_owner(&principal);
            let row = read
                .app()
                .lock_permissions()
                .get(inbox.store(), &owner, &session, &id)
                .map_err(|error| map_permission_error(error, Some(&id)))?;
            decode(json!({"data": permission_json(&row)})).map_err(invalid_request)
        },
        read_refusal,
    )
}

pub(crate) fn reply(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session_id: WireId<SessionId>,
    request_id: WireId<PermissionId>,
    request: PermissionReplyRequestDto,
) -> ApplicationFuture<NoContent, PermissionApplicationError> {
    let application = application.clone();
    Box::pin(async move {
        let session = session_id.into_inner();
        let id = request_id.into_inner();
        ensure_writer(&application, &session).await?;
        write(&application.inbox_gateway(), move |inbox| {
            reply_now(&application, inbox, &principal, &session, &id, &request)
        })
        .await
    })
}

fn reply_now(
    application: &ServerApplication,
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    principal: &SealedPrincipal,
    session: &SessionId,
    id: &PermissionId,
    request: &PermissionReplyRequestDto,
) -> Result<NoContent, PermissionApplicationError> {
    let record = session_record(inbox.store(), session)?;
    let reply = match request.reply().get() {
        PermissionReplyDto::Once => PermissionHttpReply::Once,
        PermissionReplyDto::Session => PermissionHttpReply::Session,
        PermissionReplyDto::Always => PermissionHttpReply::Always,
        PermissionReplyDto::Reject => PermissionHttpReply::Reject,
    };
    let owner = permission_owner(principal);
    let created_ms = application.clock.now().as_millis();
    // The retained client supplies the permission ID in the route and only
    // the choice in the body. Internal CAS identities belong to this adapter.
    let identities = match (
        request.request_id().as_present(),
        request.nonce().as_present(),
    ) {
        (None, None) => application.mint_decision_ids(),
        (Some(request), Some(nonce)) => application
            .mint_event()
            .map(|event| DecisionIds {
                event,
                request: request.as_inner().clone(),
                nonce: nonce.as_inner().clone(),
            })
            .map_err(PermissionMintError::from),
        _ => Err(PermissionMintError::PartialDecisionIdentifiers),
    };
    let decision = match identities {
        Ok(decision) => decision,
        Err(error) => return Err(invalid_request(error)),
    };
    let decision_event = decision.event.clone();
    let result = {
        let mut permissions = application.lock_permissions();
        application
            .hub
            .with_permission_approval(principal, session, id, |attached| {
                if attached == Some(false) {
                    if let Some(committed) = permissions.cancel_tool_because(
                        inbox.store_mut(),
                        &owner,
                        session,
                        id,
                        &decision_event,
                        created_ms,
                        grapt_permission::CancelReason::ApprovalUnavailable,
                    )? {
                        application.permissions.cancel_tool_permission(committed);
                        return Err(PermissionHttpError::ApprovalUnavailable);
                    }
                    // A durable decision that won before disconnect keeps its
                    // ordinary exact-retry semantics; cancellation cannot undo it.
                }
                permissions.reply_tools(
                    inbox.store_mut(),
                    &application.permissions.authority,
                    PermissionReplyCommand {
                        owner,
                        session,
                        id,
                        reply,
                        project: Some(&record.project),
                        created_ms,
                        decision,
                    },
                    request
                        .message()
                        .as_present()
                        .map(|message| message.as_str()),
                    || {
                        application
                            .mint_decision_ids()
                            .map_err(|error| PermissionHttpError::Identity(error.to_string()))
                    },
                )
            })
            .unwrap_or_else(|error| Err(PermissionHttpError::Replay(error.to_string())))
    };
    match result {
        Ok(effect) => match effect.outcome() {
            CasOutcome::Applied => {
                crate::application::input_events::publish_id(
                    inbox,
                    &application.hub,
                    session,
                    &decision_event,
                );
                Ok(NoContent)
            }
            CasOutcome::AlreadyTerminal => Err(permission_already_settled(id)),
            CasOutcome::NotLive => Err(permission_not_found(id)),
        },
        Err(error) => Err(map_permission_error(error, Some(id))),
    }
}

#[derive(Debug, thiserror::Error)]
enum PermissionMintError {
    #[error("permission identity was invalid")]
    PermissionId,
    #[error("{0}")]
    Event(#[from] crate::application::IdentityMintError),
    #[error("permission reply request identity was invalid")]
    RequestId,
    #[error("permission reply nonce was invalid")]
    Nonce,
    #[error("permission decision identifiers must both be present or both be absent")]
    PartialDecisionIdentifiers,
}

#[derive(Debug, thiserror::Error)]
enum PermissionFieldError {
    #[error("permission agent is invalid")]
    InvalidAgent,
    #[error("permission resources must be an array")]
    ResourcesNotArray,
    #[error("permission resource must be a string")]
    ResourceNotString,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PinnedRowsError {
    #[error("{0}")]
    List(#[from] PermissionHttpError),
    #[error("session {0} has more pending permissions than one snapshot carries")]
    TooManyPending(SessionId),
    #[error("{0}")]
    Decode(#[from] serde_json::Error),
}

impl ServerApplication {
    fn mint_permission(&self) -> Result<PermissionId, PermissionMintError> {
        format!("per_{}", self.ids.mint().as_str())
            .parse()
            .map_err(|_| PermissionMintError::PermissionId)
    }

    fn mint_decision_ids(&self) -> Result<DecisionIds, PermissionMintError> {
        let event = self.mint_event()?;
        let request = RequestId::new(format!("req_{}", self.ids.mint().as_str()))
            .ok_or(PermissionMintError::RequestId)?;
        let nonce = DecisionNonce::new(format!("nonce_{}", self.ids.mint().as_str()))
            .ok_or(PermissionMintError::Nonce)?;
        Ok(DecisionIds {
            event,
            request,
            nonce,
        })
    }

    fn lock_permissions(&self) -> MutexGuard<'_, PermissionHttpState> {
        match self.permissions.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

fn list_for(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session: Option<SessionId>,
) -> ApplicationFuture<PermissionListResponseDto, PermissionApplicationError> {
    if let Some(page) = committed_page(application, &permission_owner(&principal), session.as_ref())
    {
        return ready(page.and_then(page_response));
    }
    application.read_projection(
        move |read| {
            page_on(
                read.inbox().store(),
                &permission_owner(&principal),
                session.as_ref(),
            )
            .and_then(page_response)
        },
        read_refusal,
    )
}

fn page_response(
    page: grapt_permission::PermissionHttpPage,
) -> Result<PermissionListResponseDto, PermissionApplicationError> {
    decode(json!({
        "data": page.requests.iter().map(permission_json).collect::<Vec<_>>(),
        "hasMore": page.has_more,
    }))
    .map_err(invalid_request)
}

/// Why a permission read never ran: no reader inside the wait, which a caller
/// retries, or a store it cannot be read from.
fn read_refusal(detail: String) -> PermissionApplicationError {
    if detail == crate::read_refusal::ReadRefusal::Busy.detail() {
        PermissionApplicationError::Busy
    } else {
        unavailable()
    }
}

fn unavailable() -> PermissionApplicationError {
    match ApplicationUnavailable::try_new("permission") {
        Ok(value) => PermissionApplicationError::Unavailable(value),
        Err(_) => PermissionApplicationError::Unknown(unknown("Permission service unavailable.")),
    }
}

fn unconfirmed_write() -> PermissionApplicationError {
    PermissionApplicationError::Unknown(unknown(
        "The permission change may have been saved. Reload permissions before retrying.",
    ))
}

fn write_refusal(error: grapt_store::gateway::GatewayError) -> PermissionApplicationError {
    if error.nothing_committed() {
        unavailable()
    } else {
        crate::diagnostics::report(format!(
            "permission writer outcome could not be confirmed: {error}"
        ));
        unconfirmed_write()
    }
}

async fn write<T: Send + 'static>(
    gateway: &grapt_session::inbox::InboxGateway,
    work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> Result<T, PermissionApplicationError>
        + Send
        + 'static,
) -> Result<T, PermissionApplicationError> {
    let gateway = gateway.clone();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn_blocking(move || gateway.exclusive_blocking(work));
    tasks
        .join_next()
        .await
        .ok_or_else(unconfirmed_write)?
        .map_err(|error| {
            crate::diagnostics::report(format!("permission writer task failed: {error}"));
            unconfirmed_write()
        })?
        .map_err(write_refusal)?
}

fn session_record(
    store: &grapt_store::EventStore,
    session: &SessionId,
) -> Result<grapt_session::SessionRecord, PermissionApplicationError> {
    grapt_session::SessionStore::over(store)
        .record(session)
        .map_err(|error| match error {
            grapt_session::SessionStoreError::Unknown { .. } => session_not_found(session),
            error => invalid_request(error),
        })
}

/// One session's pending requests read from the store alone (the snapshot's
/// lease), never from the published generation and never under the writer's
/// permission lock, typed by the same decode the permission list route uses.
pub(crate) fn pinned_rows(
    store: &grapt_store::EventStore,
    principal: &SealedPrincipal,
    session: &SessionId,
) -> Result<PermissionListResponseDto, PinnedRowsError> {
    let owner = permission_owner(principal);
    let page = PermissionHttpState::list_from(store, &owner, Some(session))?;
    if page.has_more {
        return Err(PinnedRowsError::TooManyPending(session.clone()));
    }
    serde_json::from_value(json!({
        "data": page.requests.iter().map(permission_json).collect::<Vec<_>>(),
        "hasMore": false,
    }))
    .map_err(PinnedRowsError::Decode)
}

fn committed_page(
    application: &ServerApplication,
    owner: &PermissionOwner<'_>,
    session: Option<&SessionId>,
) -> Option<Result<grapt_permission::PermissionHttpPage, PermissionApplicationError>> {
    application
        .permissions
        .view
        .poll(owner, session)
        .map(|result| {
            result.map_err(|error| match error {
                crate::permission_view::PollError::MissingSession(session) => {
                    session_not_found(&session)
                }
                crate::permission_view::PollError::Permission(error) => {
                    map_permission_error(error, None)
                }
            })
        })
}

fn page_on(
    store: &grapt_store::EventStore,
    owner: &PermissionOwner<'_>,
    session: Option<&SessionId>,
) -> Result<grapt_permission::PermissionHttpPage, PermissionApplicationError> {
    if let Some(session) = session {
        session_record(store, session)?;
    }
    PermissionHttpState::list_from(store, owner, session)
        .map_err(|error| map_permission_error(error, None))
}

#[cfg(test)]
fn polling_page(
    application: &ServerApplication,
    owner: &PermissionOwner<'_>,
    session: Option<&SessionId>,
) -> Result<grapt_permission::PermissionHttpPage, PermissionApplicationError> {
    if let Some(page) = committed_page(application, owner, session) {
        return page;
    }
    let (subject, client) = (owner.subject.to_owned(), owner.client.clone());
    let session = session.cloned();
    application.read_blocking(
        move |read| {
            let owner = PermissionOwner {
                subject: &subject,
                client: &client,
            };
            page_on(read.inbox().store(), &owner, session.as_ref())
        },
        |_| unavailable(),
    )
}

#[cfg(test)]
#[path = "permission_poll_tests.rs"]
mod poll_tests;

#[cfg(test)]
#[path = "permission_restart_tests.rs"]
mod restart_tests;

fn permission_agent(
    requested: Option<&Value>,
    session_agent: Option<&str>,
) -> Result<AgentId, PermissionFieldError> {
    let raw = requested
        .and_then(Value::as_str)
        .or(session_agent)
        .unwrap_or("default");
    AgentId::new(raw.to_owned()).ok_or(PermissionFieldError::InvalidAgent)
}

/// Dogfood's immutable configured-policy witness: only the test-kit fixture
/// agent receives the configured `write` rule, which keeps requested/session
/// AgentId authority observable in tests. Shipped builds compose no fixture
/// agent; real user rules come from the shared permission-preset resolver.
fn configured_agent_allows(agent: &AgentId, action: &str) -> bool {
    crate::application::selection::FIXTURE_AGENT_IDS.contains(&agent.as_str()) && action == "write"
}

fn json_strings(value: Option<&Value>) -> Result<Vec<String>, PermissionFieldError> {
    let Some(values) = value.and_then(Value::as_array) else {
        return Err(PermissionFieldError::ResourcesNotArray);
    };
    values
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or(PermissionFieldError::ResourceNotString)
        })
        .collect()
}

pub(crate) fn permission_json(row: &PermissionHttpRequest) -> Value {
    let mut value = json!({
        "id": row.id.as_str(),
        "sessionID": row.session.as_str(),
        "action": row.action,
        "resources": row.resources,
    });
    if let Some(save) = &row.save {
        value["save"] = json!(save);
    }
    if let Some(metadata) = &row.metadata {
        value["metadata"] = metadata.clone();
    }
    if let Some(source) = &row.source {
        value["source"] = match source {
            PermissionHttpSource::Tool {
                message_id,
                call_id,
            } => {
                json!({"type": "tool", "messageID": message_id, "callID": call_id})
            }
        };
    }
    match row.lifecycle {
        PermissionHttpLifecycle::Pending => value["status"] = json!("pending"),
        PermissionHttpLifecycle::Suspended(reason) => {
            value["status"] = json!("suspended");
            value["suspendedReason"] = json!(match reason {
                grapt_types::PermissionSuspensionReason::Shutdown => "shutdown",
                grapt_types::PermissionSuspensionReason::ProcessLoss => "process-loss",
            });
        }
    }
    include_preview(&mut value);
    value
}

fn map_permission_error(
    error: PermissionHttpError,
    request: Option<&PermissionId>,
) -> PermissionApplicationError {
    match error {
        PermissionHttpError::ApprovalUnavailable => PermissionApplicationError::InvalidRequest(
            invalid("approval unavailable (headless): no matching approver is attached"),
        ),
        PermissionHttpError::NotFound(id)
        | PermissionHttpError::WrongPrincipal(id)
        | PermissionHttpError::WrongClient(id) => permission_not_found(&id),
        PermissionHttpError::NotLive { id, reason } => permission_not_live(&id, reason),
        error @ (PermissionHttpError::PendingBound { .. }
        | PermissionHttpError::RequestConflict(_)) => {
            PermissionApplicationError::InvalidRequest(invalid(error))
        }
        PermissionHttpError::Domain(grapt_permission::PermissionError::InvalidAction {
            action,
        }) => PermissionApplicationError::InvalidRequest(invalid(format!(
            "invalid permission action {action:?}"
        ))),
        other @ (PermissionHttpError::Domain(
            grapt_permission::PermissionError::Store(_)
            | grapt_permission::PermissionError::Sqlite(_)
            | grapt_permission::PermissionError::Corruption { .. }
            | grapt_permission::PermissionError::NotLiveWaiter { .. }
            | grapt_permission::PermissionError::Version,
        )
        | PermissionHttpError::Sqlite(_)
        | PermissionHttpError::Store(_)
        | PermissionHttpError::ApprovalBound { .. }
        | PermissionHttpError::ResourceBound { .. }
        | PermissionHttpError::Identity(_)
        | PermissionHttpError::ProjectRequired
        | PermissionHttpError::Corruption { .. }
        | PermissionHttpError::Replay(_)
        | PermissionHttpError::ReplayLog(_)
        | PermissionHttpError::Projection(_)
        | PermissionHttpError::ToolAuthority(_)
        | PermissionHttpError::Denied { .. }) => {
            match grapt_api::wire::ApplicationUnavailable::try_new("permission") {
                Ok(unavailable) => PermissionApplicationError::Unavailable(unavailable),
                Err(_) => match request {
                    Some(id) => permission_not_found(id),
                    None => PermissionApplicationError::InvalidRequest(invalid(other.to_string())),
                },
            }
        }
    }
}

fn permission_not_found(id: &PermissionId) -> PermissionApplicationError {
    PermissionApplicationError::PermissionNotFound(static_dto(json!({
        "_tag": "PermissionNotFoundError",
        "requestID": id.as_str(),
        "message": "Permission was not found",
    })))
}

fn permission_not_live(
    id: &PermissionId,
    reason: grapt_types::PermissionSuspensionReason,
) -> PermissionApplicationError {
    let reason = match reason {
        grapt_types::PermissionSuspensionReason::Shutdown => "shutdown",
        grapt_types::PermissionSuspensionReason::ProcessLoss => "process-loss",
    };
    PermissionApplicationError::PermissionNotLive(static_dto(json!({
        "_tag": "PermissionNotLiveError",
        "requestID": id.as_str(),
        "reason": reason,
        "message": format!("Permission request is suspended ({reason}): {id}"),
    })))
}

fn permission_already_settled(id: &PermissionId) -> PermissionApplicationError {
    // The frozen error union has one 409 member and its reason vocabulary is
    // suspension-only. Preserve that wire contract instead of inventing a new
    // terminal reason; the message carries the exact already-settled fact.
    PermissionApplicationError::PermissionNotLive(static_dto(json!({
        "_tag": "PermissionNotLiveError",
        "requestID": id.as_str(),
        "reason": "shutdown",
        "message": format!("Permission request already settled: {id}"),
    })))
}

fn session_not_found(session: &SessionId) -> PermissionApplicationError {
    PermissionApplicationError::SessionNotFound(static_dto(json!({
        "_tag": "SessionNotFoundError",
        "sessionID": session.as_str(),
        "message": format!("Session not found: {session}"),
    })))
}
