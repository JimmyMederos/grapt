//! Bounded reads and fenced, deduplicated session-state observations.
use super::reader::{read, Data};
use super::ServiceStateError;
use super::{Kind, Reason, Snapshot, State};
use crate::execution as observations;
use crate::{CommittedPosition, SessionStore};
use grapt_store::event::EventKind;
use grapt_store::{
    AggregateId, AppendInput, Appended, EventStore, FencedWriter, GovernedTransaction,
};
use grapt_types::{DeterministicAuthorities, EventId, ExecutionId, SessionId};

const MAX_DATA_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// A newly admitted owner, checked against the live registry by its caller.
    Start,
    /// A phase or wait belonging to the already recorded owner.
    Update,
    /// Details of the terminal the execution lifecycle has already committed.
    Finish,
    /// The recorded owner is gone, after startup or live cancellation cleanup.
    Recover,
    /// Why an owner already lost with its process stays stopped, replacing
    /// the generic recovery text; it never revives the owner.
    Restate,
}

impl Change {
    fn validate(self, state: &State) -> Result<(), ServiceStateError> {
        let valid_transition = match self {
            Self::Start => {
                state.active()
                    || (state.kind == Kind::Paused && state.reason == Some(Reason::Preparing))
            }
            Self::Update => state.active(),
            Self::Finish => matches!(
                state.kind,
                Kind::Running | Kind::Completed | Kind::Failed | Kind::Paused | Kind::Interrupted
            ),
            Self::Restate => lost(state),
            Self::Recover => {
                (state.kind == Kind::Disconnected && state.reason == Some(Reason::ProcessLoss))
                    || (state.kind == Kind::Interrupted
                        && matches!(
                            state.reason,
                            Some(
                                Reason::User
                                    | Reason::Shutdown
                                    | Reason::WindowClosed
                                    | Reason::TimeLimit
                            )
                        ))
            }
        };
        if !valid_transition {
            return Err(ServiceStateError::Conflict(
                "session status does not match its owner transition",
            ));
        }
        Ok(())
    }
}

/// A phase cannot revive a terminal or mutate a successor's state; an old
/// producer receives the current snapshot without appending anything.
pub fn record(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    state: State,
    change: Change,
) -> Result<Snapshot, ServiceStateError> {
    state.validate()?;
    let aggregate = AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate)?;
    let tx = store.governed_transaction()?;
    SessionStore::new(&tx).record(session)?;
    let snapshot = record_within(&tx, writer, authorities, session, execution, state, change)?;
    tx.commit()?.discard();
    Ok(snapshot)
}

/// A status that leaves its owner disconnected by a lost service process.
fn lost(state: &State) -> bool {
    state.kind == Kind::Disconnected && state.reason == Some(Reason::ProcessLoss)
}

pub(crate) fn record_within(
    tx: &GovernedTransaction<'_>,
    writer: FencedWriter,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    state: State,
    change: Change,
) -> Result<Snapshot, ServiceStateError> {
    state.validate()?;
    change.validate(&state)?;
    let prior = read(tx, session)?;
    let same_owner = prior.execution.as_ref() == Some(execution);
    if (matches!(change, Change::Update | Change::Recover)
        && (!same_owner || !prior.state.active()))
        || (change == Change::Restate && (!same_owner || !lost(&prior.state)))
        || (change == Change::Finish && !same_owner)
        || (same_owner && prior.state == state)
    {
        return Ok(prior);
    }
    if change == Change::Start
        && same_owner
        && !prior.state.active()
        && (prior.state.kind != Kind::Paused
            || prior.state.reason != Some(Reason::Preparing)
            || !observations::read(tx, session, execution)?.is_empty())
    {
        return Ok(prior);
    }
    let data = serde_json::to_value(Data {
        session: session.as_str().into(),
        execution: execution.as_str().into(),
        state: state.clone(),
    })?;
    if serde_json::to_vec(&data)?.len() > MAX_DATA_BYTES {
        return Err(ServiceStateError::Bound(
            "session status exceeds its encoded bound",
        ));
    }
    let event: EventId = format!("evt_{}", authorities.mint().as_str()).parse()?;
    let created_ms = authorities.now().as_millis();
    if created_ms < 0 {
        return Err(ServiceStateError::Invalid(
            "session status time is negative",
        ));
    }
    let kind = match change {
        Change::Start => EventKind::SessionStatusStartedV1,
        Change::Update | Change::Finish | Change::Recover | Change::Restate => {
            EventKind::SessionStatusChangedV1
        }
    };
    let appended = EventStore::append_within(
        tx,
        AppendInput {
            id: &event,
            aggregate: AggregateId::Session(session.clone()),
            writer,
            kind_name: kind.name(),
            version: kind.version(),
            created_ms,
            data: &data,
        },
        &mut [],
    )?;
    let Appended::Committed { seq } = appended else {
        return Err(ServiceStateError::Conflict(
            "session status event identity repeated",
        ));
    };
    Ok(Snapshot {
        position: CommittedPosition {
            event,
            seq,
            created_ms,
        },
        execution: Some(execution.clone()),
        state,
    })
}
