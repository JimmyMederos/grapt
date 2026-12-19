//! The request body sizes each serving target of a Session refused and then
//! answered, kept so a later process trims toward what was learned instead of
//! starting over. Never shown in history: it is accounting, not a message.
use super::query::{matching_rows_at, record_data_notice};
use super::token_calibration::{CalibrationTarget, MAX_COUNT};
use crate::notice::NoticeError;
use crate::CommittedPosition;
use grapt_store::EventStore;
use grapt_types::{DeterministicAuthorities, SessionId};
use serde::{Deserialize, Serialize};
pub(super) const BODY_LIMIT: &str = "body-limit";
/// The most targets one Session's record carries.
pub const MAX_BODY_LIMITS: usize = 16;

/// What one target showed of its body limit: the smallest body it refused
/// for its size, the largest smaller body it answered since, and whether it
/// answered since it last refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyLimit {
    pub target: CalibrationTarget,
    pub refused: u64,
    pub accepted: Option<u64>,
    pub settled: bool,
}

impl BodyLimit {
    fn validate(&self) -> Result<(), NoticeError> {
        let accepted = self.accepted.unwrap_or(0);
        if self.refused == 0 || self.refused > MAX_COUNT || accepted >= self.refused {
            return Err(NoticeError::Invalid("body limit counts are invalid"));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Limit {
    #[serde(rename = "targetKey")]
    target: String,
    refused: u64,
    accepted: Option<u64>,
    settled: bool,
}

#[derive(Serialize, Deserialize)]
struct Data {
    #[serde(rename = "sessionID")]
    session: String,
    kind: String,
    limits: Vec<Limit>,
}

/// Record every body limit `session` holds now; none clears them.
pub fn record_body_limits(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    limits: &[BodyLimit],
) -> Result<CommittedPosition, NoticeError> {
    if limits.len() > MAX_BODY_LIMITS {
        return Err(NoticeError::Invalid("body limits exceed their bound"));
    }
    let limits = limits
        .iter()
        .map(|limit| {
            limit.validate()?;
            Ok(Limit {
                target: limit.target.as_str().into(),
                refused: limit.refused,
                accepted: limit.accepted,
                settled: limit.settled,
            })
        })
        .collect::<Result<_, NoticeError>>()?;
    let data = Data {
        session: session.as_str().into(),
        kind: BODY_LIMIT.into(),
        limits,
    };
    record_data_notice(store, authorities, session, &serde_json::to_value(data)?)
}

/// The Session's newest body limits; none where it recorded none.
pub fn latest_body_limits(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Vec<BodyLimit>, NoticeError> {
    let Some((_, data)) = matching_rows_at::<Data>(connection, session, BODY_LIMIT, None, 1, None)?
        .into_iter()
        .next()
    else {
        return Ok(Vec::new());
    };
    if data.session != session.as_str()
        || data.kind != BODY_LIMIT
        || data.limits.len() > MAX_BODY_LIMITS
    {
        return Err(NoticeError::Invalid(
            "body limit notice identity is invalid",
        ));
    }
    data.limits
        .into_iter()
        .map(|limit| {
            let limit = BodyLimit {
                target: CalibrationTarget::new(limit.target)
                    .ok_or(NoticeError::Invalid("body limit target is invalid"))?,
                refused: limit.refused,
                accepted: limit.accepted,
                settled: limit.settled,
            };
            limit.validate()?;
            Ok(limit)
        })
        .collect()
}
