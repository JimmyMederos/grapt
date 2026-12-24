//! Advisory input and selection events project exact committed aggregate rows, never request
//! bytes or invented sequence anchors. A failed projection invalidates streams;
//! it cannot turn a successful durable admission into a retryable write failure.
use grapt_api::wire::{
    AggregateIdDto, DogfoodEvent, DurableEvent, DurableEventRef, FiniteF64, WireId,
};
use grapt_api::DogfoodEventHub;
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_types::SessionId;

#[cfg(test)]
mod tests;

pub(crate) fn publish_promoted<S: ExposedStore>(
    inbox: &Inbox<S>,
    hub: &DogfoodEventHub,
    session: &SessionId,
    input: &grapt_types::MessageId,
) {
    match inbox.promoted_cursor(session, input) {
        Ok(Some(seq)) => publish(inbox, hub, session, seq),
        Ok(None) | Err(_) => hub.invalidate_session_because(
            session,
            &format!("session {session}: promoted input cursor unavailable"),
        ),
    }
}

pub(crate) fn publish_id<S: ExposedStore>(
    inbox: &Inbox<S>,
    hub: &DogfoodEventHub,
    session: &SessionId,
    event: &grapt_types::EventId,
) {
    let seq = grapt_store::event_publication::input_sequence(inbox.store(), session, event);
    match seq {
        Ok(Some(seq)) => match u64::try_from(seq) {
            Ok(seq) => publish(inbox, hub, session, seq),
            Err(_) => hub.invalidate_session_because(
                session,
                &format!("session {session}: input event {event} has a negative sequence {seq}"),
            ),
        },
        // Configured/saved permission may grant without emitting a new ask.
        Ok(None) => {}
        Err(error) => hub.invalidate_session_because(
            session,
            &format!("session {session}: input event {event} sequence unreadable: {error}"),
        ),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InputAdmittedError {
    #[error("input admission is not an object")]
    NotObject,
    #[error("input admission has an unknown field")]
    UnknownField,
    #[error("input admission has no input")]
    MissingInput,
    #[error("{0}")]
    InboxDecode(#[from] grapt_session::inbox::InboxEventError),
    #[error("synthetic admission has no Rust authorization")]
    UnauthorizedSynthetic,
    #[error("synthetic input is not an object")]
    SyntheticNotObject,
    #[error("synthetic data is not an object")]
    SyntheticDataNotObject,
    #[error("session absent")]
    MissingSession,
    #[error("input identity absent")]
    MissingInputId,
    #[error("{0}")]
    Wire(#[from] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InputEventProjectError {
    #[error("{0}")]
    Read(#[from] grapt_store::event_publication::PublicationReadError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("committed input event has invalid identity or time")]
    InvalidIdentityOrTime,
    #[error("{0}")]
    WireBound(&'static str),
    #[error("permission ask has no replay coordinates")]
    MissingAskCoordinates,
    #[error("permission reply has no replay coordinates")]
    MissingReplyCoordinates,
    #[error("{0}")]
    PermissionDecode(#[from] grapt_permission::PermissionEventError),
    #[error("permission cancellation could not be decoded")]
    UndecodedPermissionCancel,
    #[error("{0}")]
    Admitted(#[from] InputAdmittedError),
    #[error("committed notification cursor names another event kind")]
    UnexpectedKind,
}

pub(crate) fn publish<S: ExposedStore>(
    inbox: &Inbox<S>,
    hub: &DogfoodEventHub,
    session: &SessionId,
    seq: u64,
) {
    let result = match project(inbox, session, seq) {
        Ok(event) => {
            let published = if asks_only_its_session(inbox, session, seq, &event) {
                hub.publish_to_session(&event, session)
            } else {
                hub.publish(&event)
            };
            published.map(|_| ()).map_err(|error| error.to_string())
        }
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = result {
        hub.invalidate_session_because(
            session,
            &format!(
                "session {session}: input event at sequence {seq} could not be published: {error}"
            ),
        );
    }
}

/// Whether `event` is about a form an MCP server of this Session's own asked
/// for: its message, address and answer are for that Session's windows alone. A
/// form that cannot be read back is treated as one.
fn asks_only_its_session<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    seq: u64,
    event: &DogfoodEvent,
) -> bool {
    if !matches!(
        event,
        DogfoodEvent::FormCreated(_)
            | DogfoodEvent::FormReplied(_)
            | DogfoodEvent::FormCancelled(_)
            | DogfoodEvent::FormSuspended(_)
    ) {
        return false;
    }
    let elicitation = || {
        let fact = grapt_store::event_publication::input_fact(inbox.store(), session, seq).ok()?;
        let data: serde_json::Value = serde_json::from_str(&fact.data).ok()?;
        let named = [&data["form"]["id"], &data["id"], &data["formID"]];
        let form = named.into_iter().find_map(serde_json::Value::as_str)?;
        let form = form.parse().ok()?;
        let row = grapt_store::form::catalog::form_by_id(inbox.store(), session, &form).ok()??;
        Some(grapt_extensions::mcp::elicitation::is_elicitation(
            &row.info,
        ))
    };
    elicitation().unwrap_or(true)
}

pub(crate) fn project<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    seq: u64,
) -> Result<DogfoodEvent, InputEventProjectError> {
    let grapt_store::event_publication::InputFact {
        id,
        kind,
        created,
        data,
    } = grapt_store::event_publication::input_fact(inbox.store(), session, seq)?;
    let value: serde_json::Value = serde_json::from_str(&data)?;
    if value.get("sessionID").and_then(serde_json::Value::as_str) != Some(session.as_str())
        || created < 0
    {
        return Err(InputEventProjectError::InvalidIdentityOrTime);
    }
    let id = crate::wire_dto::decode(serde_json::json!(id))?;
    let created = FiniteF64::try_new(created as f64).map_err(InputEventProjectError::WireBound)?;
    let aggregate =
        AggregateIdDto::try_new(session.as_str()).map_err(InputEventProjectError::WireBound)?;
    let envelope = Envelope {
        id,
        created,
        reference: match kind.as_str() {
            "permission.asked.2" | "permission.replied.2" => {
                DurableEventRef::version_two(aggregate, seq.into())
            }
            _ => DurableEventRef::new(aggregate, seq.into()),
        },
    };
    match kind.as_str() {
        "permission.asked.2" => Ok(DogfoodEvent::PermissionAsked(
            envelope.decode(permission_asked_data(&value)?)?,
        )),
        "permission.replied.2" => Ok(DogfoodEvent::PermissionReplied(
            envelope.decode(permission_replied_data(&value)?)?,
        )),
        "permission.cancelled.1" => {
            if !matches!(
                grapt_permission::PermissionEvent::decode("permission.cancelled", 1, &value)?,
                Some(grapt_permission::PermissionEvent::Cancelled { .. })
            ) {
                return Err(InputEventProjectError::UndecodedPermissionCancel);
            }
            Ok(DogfoodEvent::PermissionCancelled(envelope.decode(value)?))
        }
        "form.created.1" => Ok(DogfoodEvent::FormCreated(envelope.decode(value)?)),
        "form.replied.1" => Ok(DogfoodEvent::FormReplied(envelope.decode(value)?)),
        "form.cancelled.1" => Ok(DogfoodEvent::FormCancelled(envelope.decode(value)?)),
        "form.suspended.1" => Ok(DogfoodEvent::FormSuspended(envelope.decode(value)?)),
        "session.input.admitted.1" => Ok(DogfoodEvent::InputAdmitted(
            envelope.carrying(admitted_data(value)?),
        )),
        "session.input.promoted.1" => Ok(DogfoodEvent::InputPromoted(envelope.decode(value)?)),
        "session.subagent-model.selected.1" => {
            Ok(DogfoodEvent::SubagentModelSelected(envelope.decode(value)?))
        }
        "session.model.selected.1" => Ok(DogfoodEvent::ModelSelected(envelope.decode(value)?)),
        "session.agent.selected.1" => Ok(DogfoodEvent::AgentSelected(envelope.decode(value)?)),
        "session.subagent-model.cleared.1" => {
            Ok(DogfoodEvent::SubagentModelCleared(envelope.decode(value)?))
        }
        _ => Err(InputEventProjectError::UnexpectedKind),
    }
}

/// The committed row's identity, time and cursor every projected event carries.
struct Envelope {
    id: WireId<grapt_types::EventId>,
    created: FiniteF64,
    reference: DurableEventRef,
}

impl Envelope {
    /// The event carrying `data` as already-typed payload.
    fn carrying<D>(self, data: D) -> DurableEvent<D> {
        DurableEvent::new(self.id, self.created, self.reference, data)
    }

    /// The event carrying `value` decoded into its wire payload.
    fn decode<D: serde::de::DeserializeOwned>(
        self,
        value: serde_json::Value,
    ) -> Result<DurableEvent<D>, serde_json::Error> {
        Ok(self.carrying(crate::wire_dto::decode(value)?))
    }
}

/// A committed permission ask as its public payload, with its replay
/// coordinates and preview.
fn permission_asked_data(
    value: &serde_json::Value,
) -> Result<serde_json::Value, InputEventProjectError> {
    let Some(grapt_permission::PermissionEvent::Asked {
        id: permission,
        session: owner,
        action,
        coordinates: Some(coordinates),
    }) = grapt_permission::PermissionEvent::decode("permission.asked", 2, value)?
    else {
        return Err(InputEventProjectError::MissingAskCoordinates);
    };
    let mut data = serde_json::json!({"id":permission.as_str(),"sessionID":owner.as_str(),"action":action,"resources":coordinates.resources});
    if let Some(save) = coordinates.save {
        data["save"] = serde_json::json!(save);
    }
    if let Some(metadata) = coordinates.metadata {
        data["metadata"] = metadata;
    }
    if let Some(source) = coordinates.source {
        data["source"] = source;
    }
    crate::permission_view::include_preview(&mut data);
    Ok(data)
}

/// A committed permission reply as its public payload.
fn permission_replied_data(
    value: &serde_json::Value,
) -> Result<serde_json::Value, InputEventProjectError> {
    let Some(grapt_permission::PermissionEvent::Replied {
        request,
        session: owner,
        reply,
        ..
    }) = grapt_permission::PermissionEvent::decode("permission.replied", 2, value)?
    else {
        return Err(InputEventProjectError::MissingReplyCoordinates);
    };
    let reply = match reply {
        grapt_types::PermissionReply::Once => "once",
        grapt_types::PermissionReply::Always => "always",
        grapt_types::PermissionReply::Session => "session",
        grapt_types::PermissionReply::Reject => "reject",
    };
    Ok(serde_json::json!({"sessionID":owner.as_str(),"requestID":request.as_str(),"reply":reply}))
}

pub(crate) fn admitted_data(
    value: serde_json::Value,
) -> Result<grapt_api::wire::InputAdmittedData, InputAdmittedError> {
    use grapt_api::wire::{InputAdmittedData, InputAdmittedMessageDto};
    use grapt_schema::Required;
    if value
        .as_object()
        .ok_or(InputAdmittedError::NotObject)?
        .keys()
        .any(|name| !matches!(name.as_str(), "sessionID" | "inputID" | "input"))
    {
        return Err(InputAdmittedError::UnknownField);
    }
    let raw = value.get("input").ok_or(InputAdmittedError::MissingInput)?;
    let input = if raw.get("type").and_then(serde_json::Value::as_str) == Some("synthetic") {
        if !matches!(
            grapt_session::inbox::InboxEvent::decode("session.input.admitted", 1, &value)?,
            Some(grapt_session::inbox::InboxEvent::SyntheticAdmitted { .. })
        ) {
            return Err(InputAdmittedError::UnauthorizedSynthetic);
        }
        let mut public = raw.clone();
        let fields = public
            .as_object_mut()
            .ok_or(InputAdmittedError::SyntheticNotObject)?;
        // Internal admission markers do not belong in the public wire DTO.
        for name in [
            "rustAuthorized",
            "nativeMailWake",
            "nativeMailTarget",
            "forkMail",
        ] {
            fields.remove(name);
        }
        let data = fields
            .get_mut("data")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or(InputAdmittedError::SyntheticDataNotObject)?;
        for name in ["description", "metadata"] {
            if data.get(name).is_some_and(serde_json::Value::is_null) {
                data.remove(name);
            }
        }
        if let Some(metadata) = data.get_mut("metadata") {
            *metadata = public_metadata(std::mem::take(metadata));
        }
        InputAdmittedMessageDto::Synthetic(Box::new(crate::wire_dto::decode(public)?))
    } else {
        InputAdmittedMessageDto::User(Box::new(crate::wire_dto::decode(raw.clone())?))
    };
    Ok(InputAdmittedData::new(
        Required::new(crate::wire_dto::decode(
            value
                .get("sessionID")
                .cloned()
                .ok_or(InputAdmittedError::MissingSession)?,
        )?),
        Required::new(crate::wire_dto::decode(
            value
                .get("inputID")
                .cloned()
                .ok_or(InputAdmittedError::MissingInputId)?,
        )?),
        Required::new(input),
    ))
}

/// Public input views summarize oversized native provenance; durable input stays exact.
pub(crate) fn public_metadata(mut value: serde_json::Value) -> serde_json::Value {
    if value
        .get("native_mail_wake")
        .and_then(serde_json::Value::as_u64)
        != Some(1)
        || serde_json::from_value::<grapt_api::wire::OpenObject>(value.clone()).is_ok()
    {
        return value;
    }
    // A native wake may contain a full mailbox page of exact admission/digest
    // references. Its text already lists the source IDs; copying every reference
    // into open public metadata exceeds that DTO's aggregate key/scalar bounds.
    let Some(count) = value
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
    else {
        return value;
    };
    if let Some(object) = value.as_object_mut() {
        object.remove("messages");
        object.insert("messageCount".into(), serde_json::json!(count));
        object.insert("provenanceProjection".into(), serde_json::json!("summary"));
    }
    value
}
