//! The public wire event announcing a committed compaction.
use super::*;

pub(super) fn public_ended(
    event: &EventId,
    created: i64,
    seq: u64,
    descriptor: &CompactionDescriptor,
    text: &str,
    recent: &grapt_api::wire::Utf16Text,
) -> Result<grapt_api::wire::DogfoodEvent, CompactionEventError> {
    use grapt_api::wire::{
        AggregateIdDto, CompactionEndedData, CompactionReason, DogfoodEvent, DurableEvent,
        DurableEventRef, FiniteF64, WireId,
    };
    let session = descriptor.source_session();
    let reason = match descriptor.trigger() {
        CompactionTrigger::UserRequested => CompactionReason::Manual,
        CompactionTrigger::ContextOverflow
        | CompactionTrigger::PolicyThreshold
        | CompactionTrigger::EmergencyHeadroom
        | CompactionTrigger::StructuralBound => CompactionReason::Auto,
    };
    Ok(DogfoodEvent::CompactionEnded(DurableEvent::new(
        WireId::parse(event.as_str().to_owned()).ok_or(CompactionEventError::InvalidEventId)?,
        FiniteF64::try_new(created as f64).map_err(CompactionEventError::NonFiniteTimestamp)?,
        DurableEventRef::new(
            AggregateIdDto::try_new(session.as_str())
                .map_err(CompactionEventError::AggregateIdRejected)?,
            seq.into(),
        ),
        CompactionEndedData::new(
            WireId::parse(session.as_str().to_owned())
                .ok_or(CompactionEventError::InvalidSessionId)?,
            reason,
            text.to_owned(),
            recent.to_owned(),
        ),
    )))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CompactionEventError {
    #[error("compaction event identity is invalid")]
    InvalidEventId,
    #[error("compaction session identity is invalid")]
    InvalidSessionId,
    #[error("{0}")]
    NonFiniteTimestamp(&'static str),
    #[error("{0}")]
    AggregateIdRejected(&'static str),
}
