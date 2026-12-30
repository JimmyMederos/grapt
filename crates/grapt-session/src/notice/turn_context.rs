//! Private request annotations. The existing notice envelope lets older
//! readers skip these rows without a migration or a new event version.
use super::{conversation_rows, query, NoticeError, MAX_NOTICE_DATA_BYTES};
use grapt_store::EventStore;
use grapt_types::{DeterministicAuthorities, EventSeq, SessionId};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(super) const KIND: &str = "turn-context";

/// Only the placement of external continuity survives. Its bytes must come
/// from an authorized resume on *this* request, including after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Continuity([u8; 32]);

impl Continuity {
    pub fn of(content: &str) -> Self {
        Self(Sha256::digest(content).into())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TurnDelta {
    pub notices: Vec<String>,
    pub session_start: Option<String>,
    pub prompt_submit: Option<String>,
    pub continuity: Option<Continuity>,
}

impl TurnDelta {
    pub fn is_empty(&self) -> bool {
        self.notices.is_empty()
            && self.session_start.is_none()
            && self.prompt_submit.is_none()
            && self.continuity.is_none()
    }
}

#[derive(Serialize, Deserialize)]
struct Data {
    kind: String,
    session: String,
    prompt: u64,
    delta: TurnDelta,
}

pub fn record(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    prompt: EventSeq,
    delta: TurnDelta,
) -> Result<(), NoticeError> {
    if !delta.is_empty() {
        let data = serde_json::to_value(Data {
            kind: KIND.to_owned(),
            session: session.to_string(),
            prompt: prompt.value(),
            delta,
        })?;
        query::record_data_notice(store, authorities, session, &data)?;
    }
    Ok(())
}

/// A rewrite starts a new instruction epoch even when the retained history
/// still contains the original input. A replay stops before the next input.
fn epoch_sql(visible: &str) -> String {
    format!(
        "aggregate_family = 'session' AND aggregate_id = ?1 AND {visible}
        AND seq < ?2 AND seq > COALESCE((
            SELECT MAX(seq) FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
            AND {visible} AND seq < ?2 AND (type LIKE 'session.compaction.ended.%'
                OR type LIKE 'session.moved.%' OR type LIKE 'session.revert.committed.%')
        ), -1) AND type = 'session.notice.recorded.1' AND json_extract(data, '$.kind') = ?3"
    )
}

/// Stream one bounded row at a time. The request owner stops the read at
/// its aggregate byte or item limit instead of dropping older annotations.
pub fn visit<E: From<NoticeError>>(
    connection: &Connection,
    session: &SessionId,
    ceiling: u64,
    mut accept: impl FnMut(EventSeq, TurnDelta) -> Result<(), E>,
) -> Result<(), E> {
    let filter = epoch_sql(&conversation_rows(connection, session)?);
    let mut query = connection
        .prepare(&format!(
            "SELECT seq, CASE WHEN length(CAST(data AS BLOB)) <= {MAX_NOTICE_DATA_BYTES}
         THEN data END FROM event WHERE {filter} ORDER BY seq"
        ))
        .map_err(NoticeError::from)?;
    let mut rows = query
        .query((
            session.as_str(),
            i64::try_from(ceiling).unwrap_or(i64::MAX),
            KIND,
        ))
        .map_err(NoticeError::from)?;
    while let Some(row) = rows.next().map_err(NoticeError::from)? {
        let seq = u64::try_from(row.get::<_, i64>(0).map_err(NoticeError::from)?)
            .map_err(NoticeError::from)?;
        let raw: String = row.get(1).map_err(NoticeError::from)?;
        let data: Data = serde_json::from_str(&raw).map_err(NoticeError::from)?;
        if data.session != session.as_str() || data.prompt >= seq || data.delta.is_empty() {
            return Err(NoticeError::Invalid("invalid turn context anchor").into());
        }
        accept(EventSeq::new(data.prompt), data.delta)?;
    }
    Ok(())
}

/// The next epoch cannot promise verbatim replay beyond this prompt.
pub fn first_prompt(
    connection: &Connection,
    session: &SessionId,
) -> Result<Option<u64>, NoticeError> {
    let filter = epoch_sql(&conversation_rows(connection, session)?);
    Ok(connection
        .query_row(
            &format!("SELECT MIN(json_extract(data, '$.prompt')) FROM event WHERE {filter}"),
            (session.as_str(), i64::MAX, KIND),
            |row| row.get::<_, Option<i64>>(0),
        )?
        .map(u64::try_from)
        .transpose()?)
}
