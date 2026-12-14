use super::decode::decode_fork;
use super::history::{
    apply_history_event, check_cache, fold_history, fold_parent_history, load_fork,
    write_folded_state,
};
use super::InstructionError;
use grapt_store::{DecodedEvent, ProjectionId, Projector, ProjectorError};
use grapt_types::EventSeq;
use rusqlite::Transaction;
use serde_json::Value;

#[derive(Debug, Default)]
pub struct InstructionProjector;

impl Projector for InstructionProjector {
    fn projection(&self) -> ProjectionId {
        ProjectionId::new("instruction-state")
    }

    fn project(
        &mut self,
        tx: &Transaction<'_>,
        event: &DecodedEvent,
    ) -> Result<(), ProjectorError> {
        project_event(tx, event).map_err(|error| match error {
            InstructionError::Sqlite(error) => error.into(),
            error @ (InstructionError::EntryBound { .. }
            | InstructionError::Corruption { .. }
            | InstructionError::CacheJson { .. }
            | InstructionError::CacheHash { .. }
            | InstructionError::RequestBlobHash(_)
            | InstructionError::BlobUtf8 { .. }
            | InstructionError::CorruptIdentity { .. }
            | InstructionError::CompactionPayload(_)
            | InstructionError::RevertPayload(_)
            | InstructionError::InitialIncomplete { .. }
            | InstructionError::DuplicateObservation { .. }
            | InstructionError::DuplicateRequired { .. }
            | InstructionError::UnsupportedVersion { .. }
            | InstructionError::TimeRegression { .. }
            | InstructionError::Delta(_)
            | InstructionError::ForkBoundary(_)
            | InstructionError::ForkLineage(_)
            | InstructionError::Store(_)
            | InstructionError::Decode(_)) => ProjectorError::Fact(Box::new(error)),
        })
    }
}

fn project_event(tx: &Transaction<'_>, event: &DecodedEvent) -> Result<(), InstructionError> {
    match (event.kind.name(), event.kind.version().value()) {
        ("session.instructions.updated", 2)
        | ("session.compaction.ended", 1 | 2)
        | ("session.moved", 1)
        | ("session.revert.committed", 1) => {
            ensure_exact_instruction_event(event)?;
            let mut fold = fold_history(tx, &event.aggregate_id)?;
            check_cache(tx, &event.aggregate_id, &fold)?;
            // Replay, request projection and commit use the same aggregate
            // transition, including a child's restarted instruction epoch.
            apply_history_event(tx, &mut fold.history, event)?;
            write_folded_state(tx, &event.aggregate_id, fold.persistable())
        }
        ("session.forked", 2) => project_fork(tx, event),
        ("session.instructions.updated", version)
        | ("session.compaction.ended", version)
        | ("session.moved", version)
        | ("session.revert.committed", version)
        | ("session.forked", version) => Err(InstructionError::UnsupportedVersion {
            kind: event.kind.name().to_owned(),
            version,
        }),
        _ => Ok(()),
    }
}

/// This crate writes `session.instructions.updated`, so an append carries
/// exactly sessionID and delta; reads tolerate fields a later writer adds.
fn ensure_exact_instruction_event(event: &DecodedEvent) -> Result<(), InstructionError> {
    if event.kind.name() != "session.instructions.updated" {
        return Ok(());
    }
    match &event.data {
        Value::Object(object)
            if object.len() == 2
                && object.contains_key("sessionID")
                && object.contains_key("delta") =>
        {
            Ok(())
        }
        _ => Err(InstructionError::Corruption {
            reason: "instruction event must contain exactly sessionID and delta".into(),
        }),
    }
}

fn project_fork(tx: &Transaction<'_>, event: &DecodedEvent) -> Result<(), InstructionError> {
    let fork = decode_fork(event)?;
    if event.seq != EventSeq::FIRST {
        return Err(InstructionError::Corruption {
            reason: "session.forked must be the child's first aggregate event".into(),
        });
    }
    if load_fork(tx, &event.aggregate_id)?.is_some() {
        return Err(InstructionError::Corruption {
            reason: format!(
                "session {} already has a durable fork fact",
                event.aggregate_id
            ),
        });
    }
    if fold_history(tx, &event.aggregate_id)?.history.is_some() {
        return Err(InstructionError::Corruption {
            reason: format!(
                "session {} has instruction history before its fork fact",
                event.aggregate_id
            ),
        });
    }
    let inherited = fold_parent_history(tx, &fork)?;
    check_cache(tx, &event.aggregate_id, &inherited)?;
    write_folded_state(tx, &event.aggregate_id, inherited.persistable())
}
