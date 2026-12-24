//! Project committed execution facts through the existing event vocabulary.
use grapt_api::wire::{
    AggregateIdDto, DogfoodEvent, DurableEvent, DurableEventRef, ExecutionInterruptedData,
    ExecutionSucceededData, FiniteF64, InterruptReason, WireId,
};
use grapt_session::execution::{Observation, Outcome};

#[derive(Debug, thiserror::Error)]
pub(crate) enum LifecycleProjectionError {
    #[error("execution event identity is invalid")]
    EventId,
    #[error("execution session identity is invalid")]
    SessionId,
    #[error("execution wire identity is invalid")]
    ExecutionId,
    #[error("failed execution has no public failure")]
    MissingFailure,
    #[error("{0}")]
    Timestamp(&'static str),
    #[error("{0}")]
    AggregateId(&'static str),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}

pub(crate) fn project(observation: Observation) -> Result<DogfoodEvent, LifecycleProjectionError> {
    let id = WireId::parse(observation.position.event.as_str().to_owned())
        .ok_or(LifecycleProjectionError::EventId)?;
    let created = FiniteF64::try_new(observation.position.created_ms as f64)
        .map_err(LifecycleProjectionError::Timestamp)?;
    let aggregate = AggregateIdDto::try_new(observation.session.as_str().to_owned())
        .map_err(LifecycleProjectionError::AggregateId)?;
    let durable = DurableEventRef::new(aggregate, observation.position.seq.into());
    let session = WireId::parse(observation.session.as_str().to_owned())
        .ok_or(LifecycleProjectionError::SessionId)?;
    let execution = Some(
        WireId::parse(observation.execution.as_str().to_owned())
            .ok_or(LifecycleProjectionError::ExecutionId)?,
    );
    Ok(match observation.outcome {
        None => DogfoodEvent::ExecutionStarted(DurableEvent::new(
            id,
            created,
            durable,
            ExecutionSucceededData::new(session, execution),
        )),
        Some(Outcome::Succeeded) => DogfoodEvent::ExecutionSucceeded(DurableEvent::new(
            id,
            created,
            durable,
            ExecutionSucceededData::new(session, execution),
        )),
        Some(Outcome::Failed) => {
            let failure = observation
                .failure
                .as_ref()
                .ok_or(LifecycleProjectionError::MissingFailure)?;
            let error = serde_json::from_value(
                serde_json::json!({"type": failure.name, "message": failure.message}),
            )?;
            DogfoodEvent::ExecutionFailed(DurableEvent::new(
                id,
                created,
                durable,
                grapt_api::wire::ExecutionFailedData::new(session, execution, error),
            ))
        }
        Some(Outcome::Interrupted) => DogfoodEvent::ExecutionInterrupted(DurableEvent::new(
            id,
            created,
            durable,
            ExecutionInterruptedData::new(
                session,
                execution,
                match observation.interruption {
                    Some(grapt_session::execution::InterruptionReason::Shutdown) => {
                        InterruptReason::Shutdown
                    }
                    Some(grapt_session::execution::InterruptionReason::ServeWindowExpired) => {
                        InterruptReason::ServeWindowExpired
                    }
                    Some(grapt_session::execution::InterruptionReason::Superseded) => {
                        InterruptReason::Superseded
                    }
                    Some(grapt_session::execution::InterruptionReason::TimeLimit) => {
                        InterruptReason::TimeLimit
                    }
                    Some(grapt_session::execution::InterruptionReason::User) | None => {
                        InterruptReason::User
                    }
                },
            ),
        )),
    })
}
