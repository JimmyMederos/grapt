//! Compatibility Step opening projected from its committed assistant fact.
//! Selection is captured by the executor, not invented by the event publisher.
use grapt_api::wire::{
    AggregateIdDto, DogfoodEvent, DurableEvent, DurableEventRef, FiniteF64, ModelRefDto,
    StepStartedData, WireId,
};
use grapt_session::inbox::Inbox;
use grapt_types::{AgentId, MessageId, SessionId, StepNumber};

#[derive(Debug, thiserror::Error)]
pub(crate) enum StepEventError {
    #[error("{0}")]
    Read(#[from] grapt_store::event_publication::PublicationReadError),
    #[error("assistant opening has invalid time or sequence")]
    InvalidTimeOrSequence,
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Payload(#[from] grapt_store::event::session_message::PayloadError),
    #[error("live Step selection disagrees with its durable opening")]
    SelectionMismatch,
    #[error("assistant opening names another Step")]
    StepMismatch,
    #[error("{0}")]
    WireBound(&'static str),
}

pub(crate) fn opening<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    step: StepNumber,
    agent: WireId<AgentId>,
    model: ModelRefDto,
) -> Result<(MessageId, DogfoodEvent), StepEventError> {
    let grapt_store::event_publication::AssistantOpening {
        id,
        created,
        seq,
        data,
        kind,
    } = grapt_store::event_publication::assistant_opening(inbox.store(), session, step)?;
    if created < 0 || seq < 0 {
        return Err(StepEventError::InvalidTimeOrSequence);
    }
    let value = serde_json::from_str(&data)?;
    let fact = if kind == "session.assistant-message.opened.2" {
        grapt_store::event::session_message::decode_opened_v2(&value)
    } else {
        grapt_store::event::session_message::decode_opened(&value)
    }?;
    if let Some(selection) = fact.selection() {
        let expected_variant = model
            .variant()
            .as_present()
            .map(|variant| variant.as_inner().as_str());
        if selection.agent().as_str() != agent.as_inner().as_str()
            || selection.provider().as_str() != model.provider_id().get().as_inner().as_str()
            || selection.model().as_str() != model.id().get().as_inner().as_str()
            || selection.variant().map(|variant| variant.as_str())
                != expected_variant.filter(|value| *value != "default")
        {
            return Err(StepEventError::SelectionMismatch);
        }
    }
    if fact.step() != step {
        return Err(StepEventError::StepMismatch);
    }
    let event = DogfoodEvent::StepStarted(DurableEvent::new(
        crate::application::decode(serde_json::json!(id))?,
        FiniteF64::try_new(created as f64).map_err(StepEventError::WireBound)?,
        DurableEventRef::new(
            AggregateIdDto::try_new(session.as_str()).map_err(StepEventError::WireBound)?,
            (seq as u64).into(),
        ),
        StepStartedData::new(
            crate::application::decode(serde_json::json!(session.as_str()))?,
            crate::application::decode(serde_json::json!(fact.message().as_str()))?,
            agent,
            model,
        ),
    ));
    Ok((fact.message().clone(), event))
}
