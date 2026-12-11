//! Durable coordinates shared by public history paging and compaction recovery.
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use grapt_api::wire::WireId;
use grapt_store::commit_projection::ProjectionConnection as Connection;
use grapt_types::{MessageId, SessionId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Order {
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Direction {
    Previous,
    Next,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cursor {
    pub(super) id: WireId<MessageId>,
    pub(super) order: Order,
    pub(super) direction: Direction,
}

/// Resume older history directly from a trusted compaction recovery anchor.
pub(crate) fn older_cursor(message: &MessageId) -> Result<String, RecoveryCursorError> {
    let id =
        WireId::parse(message.as_str().to_owned()).ok_or(RecoveryCursorError::InvalidIdentity)?;
    serde_json::to_vec(&Cursor {
        id,
        order: Order::Desc,
        direction: Direction::Next,
    })
    .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
    .map_err(RecoveryCursorError::EncodingFailed)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RecoveryCursorError {
    #[error("invalid recovery identity")]
    InvalidIdentity,
    #[error("{0}")]
    EncodingFailed(#[source] serde_json::Error),
}

pub(super) struct PublicRow {
    pub(super) seq: u64,
    pub(super) id: String,
    pub(super) source: IndexSource,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum IndexSource {
    Input,
    Assistant,
    Compaction,
    Failure,
    Notice,
    Shell,
}

pub(super) fn sources(
    connection: &Connection,
    session: &SessionId,
) -> Result<String, RecoveryPointError> {
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(connection, session)?.sql("seq");
    let notices = grapt_session::notice::public_notice_predicate("data");
    // The writer bounds every shell payload to exactly this.
    let shell_data = grapt_session::shell::MAX_DATA_BYTES;
    Ok(format!("WITH public AS (
        SELECT seq, CASE WHEN length(CAST(id AS BLOB))<=512 THEN id END AS id, 0 AS source
        FROM session_message WHERE session_id=?1 AND type IN ('user','synthetic') AND {visible}
        UNION ALL
        SELECT seq, CASE WHEN (type='session.assistant-message.opened' OR type GLOB 'session.assistant-message.opened.*') THEN
            CASE WHEN length(CAST(data AS BLOB))<=16384 AND json_valid(data) AND length(CAST(json_extract(data,'$.message') AS BLOB))<=512
                 THEN json_extract(data,'$.message') END
            WHEN type='session.shell.started.1' THEN
            CASE WHEN length(CAST(data AS BLOB))<={shell_data} AND json_valid(data) AND length(CAST(json_extract(data,'$.messageID') AS BLOB))<=512
                 THEN json_extract(data,'$.messageID') END
            ELSE CASE WHEN length(CAST(id AS BLOB))<=256 AND substr(id,1,4)='evt_'
                 THEN 'msg_'||substr(id,5) END END,
            CASE WHEN (type='session.assistant-message.opened' OR type GLOB 'session.assistant-message.opened.*') THEN 1
                 WHEN type='session.compaction.ended.2' THEN 2
                 WHEN type='session.execution.failed.1' THEN 3
                 WHEN type='session.shell.started.1' THEN 5 ELSE 4 END
        FROM event WHERE aggregate_family='session' AND aggregate_id=?1 AND {visible}
        AND ((type='session.assistant-message.opened' OR type GLOB 'session.assistant-message.opened.*') OR type='session.compaction.ended.2'
            OR type='session.execution.failed.1' OR type='session.shell.started.1'
            OR (type='session.notice.recorded.1' AND ({notices}))))"))
}

pub(super) fn selected(raw: (i64, Option<String>, i64)) -> Result<PublicRow, RecoveryPointError> {
    let (seq, id, source) = raw;
    let seq = u64::try_from(seq).map_err(RecoveryPointError::NegativeSequence)?;
    let source = match source {
        0 => IndexSource::Input,
        1 => IndexSource::Assistant,
        2 => IndexSource::Compaction,
        3 => IndexSource::Failure,
        4 => IndexSource::Notice,
        5 => IndexSource::Shell,
        _ => return Err(RecoveryPointError::InvalidPublicSource),
    };
    let Some(id) = id else {
        // An assistant opening whose own payload did not decode cannot name the
        // message it opened, so it has no public identity to select. It is not
        // silently lost: the page's span scan reports it as a named gap, and the
        // rows around it still render. Only a row that SHOULD have an identity
        // and has none is a contradiction.
        if matches!(source, IndexSource::Assistant) {
            return Err(RecoveryPointError::UnreadableAssistantOpening);
        }
        return Err(RecoveryPointError::MissingPublicIdentity(seq));
    };
    if WireId::<MessageId>::parse(id.clone()).is_none() {
        return Err(RecoveryPointError::InvalidPublicIdentity(seq));
    }
    Ok(PublicRow { seq, id, source })
}

pub(super) fn unique_sequence(
    connection: &Connection,
    sql: &str,
    session: &SessionId,
    sequence: u64,
) -> Result<(), RecoveryPointError> {
    let sequence = i64::try_from(sequence).map_err(RecoveryPointError::SequenceOutOfRange)?;
    let mut query = connection.prepare(&format!(
        "{sql} SELECT seq FROM public WHERE seq=?2 LIMIT 2"
    ))?;
    let count = query
        .query_map((session.as_str(), sequence), |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .len();
    if count > 1 {
        return Err(RecoveryPointError::DuplicatePosition);
    }
    Ok(())
}

/// A bounded identity probe into visible durable history, without reading payloads.
pub(crate) fn recovery_point<S: grapt_session::inbox::ExposedStore>(
    inbox: &grapt_session::inbox::Inbox<S>,
    session: &SessionId,
    before: grapt_types::EventSeq,
) -> Result<(Option<MessageId>, Option<u64>), RecoveryPointError> {
    let connection = inbox.store().connection();
    let sql = sources(connection, session)?;
    let stored = i64::try_from(before.value()).map_err(RecoveryPointError::SequenceOutOfRange)?;
    let mut query = connection.prepare(&format!(
        "{sql} SELECT seq,id,source FROM public WHERE seq<?2 ORDER BY seq DESC LIMIT 1"
    ))?;
    let row = query
        .query_map((session.as_str(), stored), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .pop()
        .map(selected)
        .transpose()?;
    let message = row
        .map(|row| {
            unique_sequence(connection, &sql, session, row.seq)?;
            row.id
                .parse::<MessageId>()
                .map_err(RecoveryPointError::InvalidRecoveryIdentity)
        })
        .transpose()?;
    let event = grapt_store::session_event_queries::bounds::visible_head_before(
        inbox.store(),
        session,
        before,
    )?
    .map(grapt_types::EventSeq::value);
    Ok((message, event))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RecoveryPointError {
    #[error("{0}")]
    VisibilityUnreadable(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    HeadUnreadable(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    SequenceOutOfRange(#[source] std::num::TryFromIntError),
    #[error("public history sequence is negative")]
    NegativeSequence(#[source] std::num::TryFromIntError),
    #[error("public history source is invalid")]
    InvalidPublicSource,
    #[error("public history opening is unreadable")]
    UnreadableAssistantOpening,
    #[error("public history row at {0} has no bounded identity")]
    MissingPublicIdentity(u64),
    #[error("public history row at {0} has an invalid identity")]
    InvalidPublicIdentity(u64),
    #[error("two public messages claim the same durable sequence")]
    DuplicatePosition,
    #[error("{0}")]
    InvalidRecoveryIdentity(#[source] grapt_types::IdError),
}
