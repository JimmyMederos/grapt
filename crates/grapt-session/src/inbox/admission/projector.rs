//! Projection of admitted, promoted, and compaction inbox events into
//! `session_pending` and `session_message`.

use grapt_store::{ProjectionId, Projector};
use grapt_types::{DeliveryMode, MessageId, SessionId};
use rusqlite::Transaction;
use serde_json::Value;

use crate::inbox::event::InboxEvent;

use super::{
    compaction, delivery_from_str, delivery_str, InboxError, InboxProjector, PromotedInputKind,
};

#[derive(Debug, thiserror::Error)]
enum InboxProjectionError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Event(#[from] crate::inbox::InboxEventError),
    #[error("{0}")]
    Compaction(#[from] InboxError),
    #[error("{input}: {field} does not fit storage")]
    StorageRange {
        input: MessageId,
        field: &'static str,
    },
    #[error("{input}: {kind} event has no input.data.text")]
    MissingText {
        input: MessageId,
        kind: &'static str,
    },
    #[error("{0}")]
    Metadata(#[from] serde_json::Error),
    #[error("{input}: synthetic metadata: {source}")]
    SyntheticMetadata {
        input: MessageId,
        #[source]
        source: serde_json::Error,
    },
    #[error("{input}: pending metadata is corrupt: {source}")]
    PendingMetadata {
        input: MessageId,
        #[source]
        source: serde_json::Error,
    },
    #[error("{input}: no pending row in session {session}: {source}")]
    PendingRow {
        input: MessageId,
        session: SessionId,
        #[source]
        source: rusqlite::Error,
    },
    #[error("{input}: pending {field} {value:?} outside the closed vocabulary")]
    PendingVocabulary {
        input: MessageId,
        field: &'static str,
        value: String,
    },
    #[error("{input}: a compaction is already pending in session {session}")]
    DuplicateCompaction {
        input: MessageId,
        session: SessionId,
    },
}

impl Projector for InboxProjector {
    fn projection(&self) -> ProjectionId {
        ProjectionId::new("inbox")
    }

    fn project(
        &mut self,
        tx: &Transaction<'_>,
        event: &grapt_store::DecodedEvent,
    ) -> Result<(), grapt_store::ProjectorError> {
        use crate::store::sqlite_error_context;
        use grapt_store::{sqlite_storage_failure, ProjectorError};

        project_event(tx, event).map_err(|error| match error {
            InboxProjectionError::Sqlite(source) if sqlite_storage_failure(&source) => {
                ProjectorError::Storage(source)
            }
            InboxProjectionError::PendingRow {
                input,
                session,
                source,
            } if sqlite_storage_failure(&source) => ProjectorError::Storage(sqlite_error_context(
                source,
                &format!("{input}: no pending row in session {session}"),
            )),
            InboxProjectionError::Compaction(InboxError::Sqlite(source))
                if sqlite_storage_failure(&source) =>
            {
                ProjectorError::Storage(sqlite_error_context(source, "sqlite"))
            }
            InboxProjectionError::Sqlite(_)
            | InboxProjectionError::PendingRow { .. }
            | InboxProjectionError::Compaction(_)
            | InboxProjectionError::Event(_)
            | InboxProjectionError::StorageRange { .. }
            | InboxProjectionError::MissingText { .. }
            | InboxProjectionError::Metadata(_)
            | InboxProjectionError::SyntheticMetadata { .. }
            | InboxProjectionError::PendingMetadata { .. }
            | InboxProjectionError::PendingVocabulary { .. }
            | InboxProjectionError::DuplicateCompaction { .. } => {
                ProjectorError::Fact(Box::new(error))
            }
        })
    }
}

fn project_event(
    tx: &Transaction<'_>,
    event: &grapt_store::DecodedEvent,
) -> Result<(), InboxProjectionError> {
    let decoded = InboxEvent::decode(event.kind.name(), event.kind.version().value(), &event.data)?;
    match decoded {
        Some(InboxEvent::Admitted {
            session,
            input,
            delivery,
        }) => {
            project_user(tx, event, &session, &input, delivery)?;
        }
        Some(InboxEvent::SyntheticAdmitted {
            session,
            input,
            delivery,
        }) => {
            project_synthetic(tx, event, &session, &input, delivery)?;
        }
        Some(InboxEvent::Promoted { session, input }) => {
            project_promoted(tx, event, &session, &input)?;
        }
        Some(InboxEvent::Withdrawn { session, input }) => {
            tx.execute(
                "DELETE FROM session_pending
                     WHERE id = ?1 AND session_id = ?2 AND input_type = 'user'",
                rusqlite::params![input.as_str(), session.as_str()],
            )?;
        }
        Some(InboxEvent::OperationDeliveryAdmitted {
            session,
            input,
            operation,
            subagent,
            claim,
            generation,
            settlement,
            artifact,
            projection,
        }) => {
            let projection_bytes = i64::try_from(projection.len()).map_err(|_| {
                InboxProjectionError::StorageRange {
                    input: input.clone(),
                    field: "projection length",
                }
            })?;
            let generation = i64::try_from(generation.value()).map_err(|_| {
                InboxProjectionError::StorageRange {
                    input: input.clone(),
                    field: "generation",
                }
            })?;
            let artifact_length = artifact
                .as_ref()
                .map(|value| {
                    i64::try_from(value.length()).map_err(|_| InboxProjectionError::StorageRange {
                        input: input.clone(),
                        field: "artifact length",
                    })
                })
                .transpose()?;
            tx.execute(
                "INSERT INTO session_operation_delivery_pending
                     (id, session_id, operation_id, subagent_operation_id, claim_id,
                      generation, settlement, artifact_id, artifact_length, artifact_digest,
                       projection, projection_bytes, admitted_seq)
                      VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                rusqlite::params![
                    input.as_str(),
                    session.as_str(),
                    operation.as_str(),
                    subagent.as_str(),
                    claim.as_str(),
                    generation,
                    settlement.as_str(),
                    artifact.as_ref().map(|value| value.id().as_str()),
                    artifact_length,
                    artifact.as_ref().map(|value| value.digest().as_str()),
                    projection,
                    projection_bytes,
                    i64::try_from(event.seq.value()).map_err(|_| {
                        InboxProjectionError::StorageRange {
                            input: input.clone(),
                            field: "sequence",
                        }
                    })?,
                ],
            )?;
        }
        Some(InboxEvent::LegacySyntheticAdmitted { .. } | InboxEvent::AgentMessageAdmitted(_)) => {}
        Some(InboxEvent::CompactionAdmitted { session, input }) => {
            project_compaction(tx, event.seq, &session, &input)?;
        }
        Some(InboxEvent::CompactionSettled { session }) => {
            tx.execute(
                "DELETE FROM session_pending
                     WHERE session_id = ?1 AND input_type = 'compaction'",
                [session.as_str()],
            )?;
        }
        None => {}
    }
    Ok(())
}

fn project_user(
    tx: &Transaction<'_>,
    event: &grapt_store::DecodedEvent,
    session: &SessionId,
    input: &MessageId,
    delivery: DeliveryMode,
) -> Result<(), InboxProjectionError> {
    // Text is required: an admitted input without text
    // is a contract violation, never an empty default.
    let text = event
        .data
        .pointer("/input/data/text")
        .and_then(Value::as_str)
        .ok_or_else(|| InboxProjectionError::MissingText {
            input: input.clone(),
            kind: "admitted",
        })?;
    tx.execute(
        "INSERT INTO session_pending
             (id, session_id, delivery, text, admitted_seq, input_type, metadata_json)
         VALUES (?1, ?2, ?3, ?4, ?5, 'user', ?6)",
        rusqlite::params![
            input.as_str(),
            session.as_str(),
            delivery_str(delivery),
            text,
            event.seq.value() as i64,
            event
                .data
                .pointer("/input/data/metadata")
                .map(serde_json::to_string)
                .transpose()?,
        ],
    )?;
    Ok(())
}

fn project_synthetic(
    tx: &Transaction<'_>,
    event: &grapt_store::DecodedEvent,
    session: &SessionId,
    input: &MessageId,
    delivery: DeliveryMode,
) -> Result<(), InboxProjectionError> {
    let text = event
        .data
        .pointer("/input/data/text")
        .and_then(Value::as_str)
        .ok_or_else(|| InboxProjectionError::MissingText {
            input: input.clone(),
            kind: "synthetic",
        })?;
    let description = event
        .data
        .pointer("/input/data/description")
        .and_then(Value::as_str);
    let metadata = event.data.pointer("/input/data/metadata");
    let metadata = metadata
        .map(serde_json::to_string)
        .transpose()
        .map_err(|source| InboxProjectionError::SyntheticMetadata {
            input: input.clone(),
            source,
        })?;
    tx.execute(
        "INSERT INTO session_pending
             (id, session_id, delivery, text, admitted_seq, input_type,
              description, metadata_json)
         VALUES (?1, ?2, ?3, ?4, ?5, 'synthetic', ?6, ?7)",
        rusqlite::params![
            input.as_str(),
            session.as_str(),
            delivery_str(delivery),
            text,
            event.seq.value() as i64,
            description,
            metadata,
        ],
    )?;
    Ok(())
}

fn project_promoted(
    tx: &Transaction<'_>,
    event: &grapt_store::DecodedEvent,
    session: &SessionId,
    input: &MessageId,
) -> Result<(), InboxProjectionError> {
    // The pending row must belong to this session: a
    // corrupt promoted event cannot move an input across
    // sessions.
    let (text, delivery, input_type, description, metadata): (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    ) = tx
        .query_row(
            "SELECT text, delivery, input_type, description, metadata_json
             FROM session_pending
             WHERE id = ?1 AND session_id = ?2",
            rusqlite::params![input.as_str(), session.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(|source| InboxProjectionError::PendingRow {
            input: input.clone(),
            session: session.clone(),
            source,
        })?;
    if delivery_from_str(&delivery).is_none() {
        return Err(InboxProjectionError::PendingVocabulary {
            input: input.clone(),
            field: "delivery",
            value: delivery,
        });
    }
    if PromotedInputKind::from_str(&input_type).is_none() {
        return Err(InboxProjectionError::PendingVocabulary {
            input: input.clone(),
            field: "input type",
            value: input_type,
        });
    }
    if let Some(raw) = &metadata {
        serde_json::from_str::<Value>(raw).map_err(|source| {
            InboxProjectionError::PendingMetadata {
                input: input.clone(),
                source,
            }
        })?;
    }
    tx.execute(
        "DELETE FROM session_pending WHERE id = ?1 AND session_id = ?2",
        rusqlite::params![input.as_str(), session.as_str()],
    )?;
    tx.execute(
        "INSERT INTO session_message
             (id, session_id, type, text, delivery, seq, description, metadata_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            input.as_str(),
            session.as_str(),
            input_type,
            text,
            delivery,
            event.seq.value() as i64,
            description,
            metadata,
        ],
    )?;
    Ok(())
}

fn project_compaction(
    tx: &Transaction<'_>,
    seq: grapt_types::EventSeq,
    session: &SessionId,
    input: &MessageId,
) -> Result<(), InboxProjectionError> {
    if compaction::pending_in(tx, session)?.is_some() {
        return Err(InboxProjectionError::DuplicateCompaction {
            input: input.clone(),
            session: session.clone(),
        });
    }
    tx.execute(
        "INSERT INTO session_pending
             (id, session_id, delivery, text, admitted_seq, input_type)
         VALUES (?1, ?2, 'queue', '', ?3, 'compaction')",
        rusqlite::params![
            input.as_str(),
            session.as_str(),
            i64::try_from(seq.value()).map_err(|_| InboxProjectionError::StorageRange {
                input: input.clone(),
                field: "sequence"
            })?,
        ],
    )?;
    Ok(())
}
