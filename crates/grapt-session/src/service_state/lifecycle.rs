//! Commit execution facts and their service state in one governed unit of work.
use super::ServiceStateError;
use super::{journal, Change as StatusChange, State};
use crate::execution::{self, Change, Failure, InterruptionReason, Observation, Outcome};
use grapt_store::{AggregateId, EventStore, FencedWriter, GovernedTransaction};
use grapt_types::{DeterministicAuthorities, ExecutionId, SessionId};

pub fn begin(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
) -> Result<Observation, ServiceStateError> {
    record(store, authorities, session, execution, Change::Start)
}

pub fn settle(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    outcome: Outcome,
) -> Result<Observation, ServiceStateError> {
    let change = match outcome {
        Outcome::Succeeded => Change::Succeeded,
        Outcome::Failed => Change::Failed(Failure::Generic),
        Outcome::Interrupted => Change::Interrupted(InterruptionReason::User),
    };
    record(store, authorities, session, execution, change)
}

fn record(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    change: Change,
) -> Result<Observation, ServiceStateError> {
    record_with(
        store,
        authorities,
        session,
        execution,
        change,
        |_, _| Ok(()),
    )
    .map(|(observation, ())| observation)
}

/// Commit an execution lifecycle fact and its service state together with a
/// caller-owned transactional hook in the same governed transaction, returning
/// the hook's result only after the transaction commits.
pub fn record_with<T, F>(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    change: Change,
    on_commit: F,
) -> Result<(Observation, T), ServiceStateError>
where
    F: FnOnce(
        &GovernedTransaction<'_>,
        FencedWriter,
    ) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
{
    let writer = store.fencing_token(&AggregateId::Session(session.clone()))?;
    let tx = store.governed_transaction()?;
    let observation = record_within(&tx, writer, authorities, session, execution, change)?;
    let extra = on_commit(&tx, writer).map_err(ServiceStateError::CommitHook)?;
    tx.commit()?.discard();
    Ok((observation, extra))
}

/// Start `execution` inside the caller's transaction, under the writer it
/// holds there. Nothing commits here; the caller's commit is the start.
pub fn begin_within(
    tx: &GovernedTransaction<'_>,
    writer: FencedWriter,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
) -> Result<Observation, ServiceStateError> {
    record_within(tx, writer, authorities, session, execution, Change::Start)
}

fn record_within(
    tx: &GovernedTransaction<'_>,
    writer: FencedWriter,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    change: Change,
) -> Result<Observation, ServiceStateError> {
    let state = match &change {
        Change::Start => State::observed(None, None),
        Change::Succeeded => State::observed(Some(&(Outcome::Succeeded, Failure::Generic)), None),
        Change::Failed(failure) => State::failed(failure),
        Change::Interrupted(reason) => State::observed(
            Some(&(Outcome::Interrupted, Failure::Generic)),
            Some(*reason),
        ),
    };
    let prior = execution::read(tx, session, execution)?;
    let observation = change.append_within(tx, writer, authorities, session, execution)?;
    if prior.last().map(|prior| &prior.position) != Some(&observation.position) {
        journal::record_within(
            tx,
            writer,
            authorities,
            session,
            execution,
            state,
            StatusChange::Finish,
        )?;
    }
    Ok(observation)
}
