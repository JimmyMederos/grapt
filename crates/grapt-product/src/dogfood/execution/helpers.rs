use super::*;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum InputReadError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("promoted input text is unavailable: {0}")]
    Promoted(#[source] grapt_session::inbox::InboxError),
    #[error("last Step unreadable: {0}")]
    LastStep(#[source] rusqlite::Error),
    #[error("next Step identity was refused")]
    StepIdentity,
}

pub(super) async fn promoted_text(
    gateway: &InboxGateway,
    session: &SessionId,
    promotion: &Promotion,
) -> Result<String, InputReadError> {
    let session = session.clone();
    let input = promotion.input.message().clone();
    gateway
        .exclusive(move |inbox| inbox.promoted_input(&session, &input))
        .await?
        .map(|input| input.text)
        .map_err(InputReadError::Promoted)
}

pub(in crate::dogfood) async fn next_step(
    gateway: &InboxGateway,
    session: &SessionId,
) -> Result<StepNumber, InputReadError> {
    let session = session.clone();
    gateway
        .exclusive(move |inbox| next_step_on(inbox.store(), &session))
        .await?
}

fn next_step_on(
    store: &grapt_store::EventStore,
    session: &SessionId,
) -> Result<StepNumber, InputReadError> {
    let last: i64 = store.connection()
        .query_row(
            "SELECT COALESCE(MAX(CAST(json_extract(data, '$.step') AS INTEGER)), 0) \
             FROM event WHERE aggregate_id = ?1 \
               AND type IN ('session.step.ended.2', 'session.step.failed.2', 'session.step.ended.3', 'session.step.failed.3')",
            [session.as_str()],
            |row| row.get(0),
        )
        .map_err(InputReadError::LastStep)?;
    last.checked_add(1)
        .and_then(|value| u32::try_from(value).ok())
        .and_then(StepNumber::new)
        .ok_or(InputReadError::StepIdentity)
}

pub(super) fn dto_string(value: &str) -> Result<grapt_api::wire::DtoString, ExecutionRefusal> {
    grapt_api::wire::DtoString::try_new(value.to_owned())
        .map_err(|error| ExecutionRefusal::Run(error.to_owned()))
}

pub(super) fn finite(value: i64) -> Result<FiniteF64, ExecutionRefusal> {
    FiniteF64::try_new(value as f64).map_err(|error| ExecutionRefusal::Run(error.to_owned()))
}

pub(super) fn wire_event(event: &EventId) -> Result<WireId<EventId>, ExecutionRefusal> {
    WireId::parse(event.as_str().to_owned())
        .ok_or_else(|| ExecutionRefusal::Run("wire event identity was invalid".to_owned()))
}

pub(super) fn wire_session(session: &SessionId) -> Result<WireId<SessionId>, ExecutionRefusal> {
    WireId::parse(session.as_str().to_owned())
        .ok_or_else(|| ExecutionRefusal::Run("wire session identity was invalid".to_owned()))
}

pub(super) fn wire_message(message: &MessageId) -> Result<WireId<MessageId>, ExecutionRefusal> {
    WireId::parse(message.as_str().to_owned())
        .ok_or_else(|| ExecutionRefusal::Run("wire message identity was invalid".to_owned()))
}

pub(super) fn durable_ref(
    session: &SessionId,
    seq: u64,
) -> Result<DurableEventRef, ExecutionRefusal> {
    let aggregate = AggregateIdDto::try_new(session.as_str().to_owned())
        .map_err(|error| ExecutionRefusal::Run(error.to_owned()))?;
    Ok(DurableEventRef::new(aggregate, seq.into()))
}
