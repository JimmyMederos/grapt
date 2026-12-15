//! Advisory Session notices: not-run-yet, context-repeated, compaction-failed,
//! and config-ignored records and decoders.

use grapt_store::{AggregateId, EventStore};
use grapt_types::{DeterministicAuthorities, ExecutionId, MessageId, SessionId};
use serde::{Deserialize, Serialize};

use crate::{CommittedPosition, SessionStore};

use super::query::{
    append_in, bounded, kind_rows_at, matching_rows, record_data_notice, valid_text,
};
use super::{NoticeError, COMPACTION_FAILED, CONFIG_IGNORED, CONTEXT_REPEATED, NOT_RUN_YET};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotRunYet {
    pub position: CommittedPosition,
    pub execution: ExecutionId,
    /// The admitted prompt that stays queued: a client that never sees it
    /// in history (it is promoted only when it runs) finds its notice by it.
    pub message: MessageId,
    /// Product-authored, cut to [`MAX_NOTICE_TEXT_BYTES`].
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct NotRunYetData {
    #[serde(rename = "sessionID")]
    session: String,
    #[serde(rename = "executionID")]
    execution: String,
    #[serde(rename = "messageID")]
    message: String,
    kind: String,
    reason: String,
}

/// Record that `execution`'s turn was blocked before it began, and why.
/// Every block is recorded: each prompt that waits is told so.
pub fn record_not_run_yet(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    message: &MessageId,
    reason: &str,
) -> Result<NotRunYet, NoticeError> {
    let reason = bounded(reason);
    if reason.is_empty() {
        return Err(NoticeError::Invalid(
            "a not-run-yet notice names its reason",
        ));
    }
    let aggregate = AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate)?;
    let tx = store.governed_transaction()?;
    SessionStore::new(&tx).record(session)?;
    let data = serde_json::to_value(NotRunYetData {
        session: session.as_str().to_owned(),
        execution: execution.as_str().to_owned(),
        message: message.as_str().to_owned(),
        kind: NOT_RUN_YET.to_owned(),
        reason: reason.clone(),
    })?;
    let position = append_in(&tx, aggregate, writer, authorities, &data)?;
    tx.commit()?.discard();
    Ok(NotRunYet {
        position,
        execution: execution.clone(),
        message: message.clone(),
        reason,
    })
}

pub(super) fn not_run_yet_notices_at(
    connection: &rusqlite::Connection,
    session: &SessionId,
    at: Option<u64>,
) -> Result<Vec<NotRunYet>, NoticeError> {
    kind_rows_at::<NotRunYetData>(connection, session, NOT_RUN_YET, at)?
        .into_iter()
        .map(|(position, data)| {
            if data.session != session.as_str() || !valid_text(&data.reason) {
                return Err(NoticeError::Invalid(
                    "not-run-yet notice identity or payload is invalid",
                ));
            }
            Ok(NotRunYet {
                position,
                execution: ExecutionId::new(data.execution)
                    .ok_or(NoticeError::Invalid("invalid notice execution id"))?,
                message: data
                    .message
                    .parse()
                    .map_err(|_| NoticeError::Invalid("invalid not-run-yet message id"))?,
                reason: data.reason,
            })
        })
        .collect()
}

/// An execution that stopped because every call since the Session's last
/// compaction repeated what it summarized and the context was full: the
/// user is told why, and what to do next. The execution's own failure keeps
/// the standard context-limit class, which every build reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextRepeated {
    pub position: CommittedPosition,
    pub execution: ExecutionId,
}

#[derive(Debug, Serialize, Deserialize)]
struct ExecutionNoticeData {
    #[serde(rename = "sessionID")]
    session: String,
    #[serde(rename = "executionID")]
    execution: String,
    kind: String,
}

/// Record that `execution` stopped on a repeating, full context.
pub fn record_context_repeated(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
) -> Result<ContextRepeated, NoticeError> {
    let position =
        record_execution_notice(store, authorities, session, execution, CONTEXT_REPEATED)?;
    Ok(ContextRepeated {
        position,
        execution: execution.clone(),
    })
}

pub(super) fn context_repeated_notices_at(
    connection: &rusqlite::Connection,
    session: &SessionId,
    at: Option<u64>,
) -> Result<Vec<ContextRepeated>, NoticeError> {
    Ok(
        execution_notices(connection, session, CONTEXT_REPEATED, at)?
            .into_iter()
            .map(|(position, execution)| ContextRepeated {
                position,
                execution,
            })
            .collect(),
    )
}

/// An execution that stopped because the model's summary of the
/// conversation was unusable twice, so nothing freed its context: the user
/// is told that the history is intact and what to do next. The
/// execution's own failure keeps the standard
/// context-limit class every build reads; the notice is advisory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionFailed {
    pub position: CommittedPosition,
    pub execution: ExecutionId,
}

/// Record that `execution` stopped on an unusable summary.
pub fn record_compaction_failed(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
) -> Result<CompactionFailed, NoticeError> {
    let position =
        record_execution_notice(store, authorities, session, execution, COMPACTION_FAILED)?;
    Ok(CompactionFailed {
        position,
        execution: execution.clone(),
    })
}

pub(super) fn compaction_failed_notices_at(
    connection: &rusqlite::Connection,
    session: &SessionId,
    at: Option<u64>,
) -> Result<Vec<CompactionFailed>, NoticeError> {
    Ok(
        execution_notices(connection, session, COMPACTION_FAILED, at)?
            .into_iter()
            .map(|(position, execution)| CompactionFailed {
                position,
                execution,
            })
            .collect(),
    )
}

/// Append one notice of `kind` that names only its execution.
fn record_execution_notice(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    kind: &str,
) -> Result<CommittedPosition, NoticeError> {
    let data = serde_json::to_value(ExecutionNoticeData {
        session: session.as_str().to_owned(),
        execution: execution.as_str().to_owned(),
        kind: kind.to_owned(),
    })?;
    record_data_notice(store, authorities, session, &data)
}

/// The Session's newest notices of `kind` that name only their execution,
/// validated.
fn execution_notices(
    connection: &rusqlite::Connection,
    session: &SessionId,
    kind: &str,
    at: Option<u64>,
) -> Result<Vec<(CommittedPosition, ExecutionId)>, NoticeError> {
    kind_rows_at::<ExecutionNoticeData>(connection, session, kind, at)?
        .into_iter()
        .map(|(position, data)| {
            if data.session != session.as_str() {
                return Err(NoticeError::InvalidIdentity {
                    kind: kind.to_owned(),
                });
            }
            let execution = ExecutionId::new(data.execution)
                .ok_or(NoticeError::Invalid("invalid notice execution id"))?;
            Ok((position, execution))
        })
        .collect()
}

/// A config key the Session's configuration sets that Grapt accepts, so the
/// configuration loads, but does not apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIgnored {
    pub position: CommittedPosition,
    pub execution: ExecutionId,
    /// The dotted key, as the configuration spells it.
    pub key: String,
    /// What Grapt does instead, product-authored.
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct ConfigIgnoredData {
    #[serde(rename = "sessionID")]
    session: String,
    #[serde(rename = "executionID")]
    execution: String,
    kind: String,
    key: String,
    reason: String,
}

/// Record that the Session's configuration sets `key`, which Grapt accepts but
/// does not apply, unless the Session was already told. `None` when it was:
/// a key is named once per Session, however many turns or restarts follow.
pub fn record_config_ignored(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    execution: &ExecutionId,
    key: &str,
    reason: &str,
) -> Result<Option<ConfigIgnored>, NoticeError> {
    let (key, reason) = (bounded(key), bounded(reason));
    if key.is_empty() || reason.is_empty() {
        return Err(NoticeError::Invalid(
            "a config-ignored notice names its key and reason",
        ));
    }
    let aggregate = AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate)?;
    let tx = store.governed_transaction()?;
    SessionStore::new(&tx).record(session)?;
    // The prior notice for this key is read whole and validated as every
    // reader validates it: a corrupt row refuses rather than passing as
    // "already told" and silencing the notice.
    let named = matching_rows::<ConfigIgnoredData>(&tx, session, CONFIG_IGNORED, Some(&key), 1)?
        .into_iter()
        .map(|(position, data)| config_ignored(session, position, data))
        .next()
        .transpose()?;
    if named.is_some() {
        return Ok(None);
    }
    let data = serde_json::to_value(ConfigIgnoredData {
        session: session.as_str().to_owned(),
        execution: execution.as_str().to_owned(),
        kind: CONFIG_IGNORED.to_owned(),
        key: key.clone(),
        reason: reason.clone(),
    })?;
    let position = append_in(&tx, aggregate, writer, authorities, &data)?;
    tx.commit()?.discard();
    Ok(Some(ConfigIgnored {
        position,
        execution: execution.clone(),
        key,
        reason,
    }))
}

pub(super) fn config_ignored_notices_at(
    connection: &rusqlite::Connection,
    session: &SessionId,
    at: Option<u64>,
) -> Result<Vec<ConfigIgnored>, NoticeError> {
    kind_rows_at::<ConfigIgnoredData>(connection, session, CONFIG_IGNORED, at)?
        .into_iter()
        .map(|(position, data)| config_ignored(session, position, data))
        .collect()
}

/// One stored config-ignored notice, validated.
fn config_ignored(
    session: &SessionId,
    position: CommittedPosition,
    data: ConfigIgnoredData,
) -> Result<ConfigIgnored, NoticeError> {
    if data.session != session.as_str() || !valid_text(&data.key) || !valid_text(&data.reason) {
        return Err(NoticeError::Invalid(
            "config-ignored notice identity or payload is invalid",
        ));
    }
    Ok(ConfigIgnored {
        position,
        execution: ExecutionId::new(data.execution)
            .ok_or(NoticeError::Invalid("invalid notice execution id"))?,
        key: data.key,
        reason: data.reason,
    })
}
