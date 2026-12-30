//! A Session's latest provider-confirmed token calibration, kept so a later
//! process does not start from the conservative byte estimate. Never shown in
//! history: it is accounting, not a message.
use super::query::{matching_rows_at, record_data_notice};
use crate::notice::NoticeError;
use crate::CommittedPosition;
use grapt_store::EventStore;
use grapt_types::{DeterministicAuthorities, SessionId};
use serde::{Deserialize, Serialize};
pub(super) const TOKEN_CALIBRATION: &str = "token-calibration";
/// The largest count JSON readers carry exactly.
pub(super) const MAX_COUNT: u64 = 9_007_199_254_740_991;

/// An opaque digest naming the exact model target a calibration was measured
/// on: 64 lowercase hexadecimal characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalibrationTarget(String);

impl CalibrationTarget {
    pub fn new(digest: String) -> Option<Self> {
        (digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        .then_some(Self(digest))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Provider-confirmed input tokens per locally estimated unit, both non-zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenCalibration {
    pub target: CalibrationTarget,
    pub confirmed: u64,
    pub estimated: u64,
    /// The request the counts were measured on. Absent in a notice an
    /// earlier build wrote, which later builds still calibrate from.
    pub anchor: Option<CalibrationAnchor>,
}

/// Names the measured request without holding any of it, so a later process
/// can tell whether its own request repeats that one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationAnchor {
    /// A SHA-256 of the request's shape and input, as lowercase hexadecimal.
    prefix: String,
    /// How many input items the digest covers.
    pub items: u64,
    /// The opaque provider replay units beside `estimated`.
    pub opaque: u64,
}

impl CalibrationAnchor {
    pub fn new(prefix: [u8; 32], items: u64, opaque: u64) -> Self {
        let prefix = prefix.iter().map(|byte| format!("{byte:02x}")).collect();
        Self {
            prefix,
            items,
            opaque,
        }
    }

    /// The digest, or `None` when it is not the form [`Self::new`] writes.
    pub fn prefix(&self) -> Option<[u8; 32]> {
        CalibrationTarget::new(self.prefix.clone())?;
        let mut digest = [0u8; 32];
        for (byte, pair) in digest.iter_mut().zip(self.prefix.as_bytes().chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(digest)
    }
}

impl TokenCalibration {
    fn validate(&self) -> Result<(), NoticeError> {
        if [self.confirmed, self.estimated]
            .iter()
            .any(|count| *count == 0 || *count > MAX_COUNT)
        {
            return Err(NoticeError::Invalid("token calibration counts are invalid"));
        }
        if self.anchor.as_ref().is_some_and(|anchor| {
            anchor.prefix().is_none() || anchor.items > MAX_COUNT || anchor.opaque > MAX_COUNT
        }) {
            return Err(NoticeError::Invalid("token calibration anchor is invalid"));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Data {
    #[serde(rename = "sessionID")]
    session: String,
    kind: String,
    #[serde(rename = "targetKey")]
    target: String,
    confirmed: u64,
    estimated: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anchor: Option<CalibrationAnchor>,
}

pub fn record_token_calibration(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    calibration: &TokenCalibration,
) -> Result<CommittedPosition, NoticeError> {
    calibration.validate()?;
    let data = Data {
        session: session.as_str().into(),
        kind: TOKEN_CALIBRATION.into(),
        target: calibration.target.as_str().into(),
        confirmed: calibration.confirmed,
        estimated: calibration.estimated,
        anchor: calibration.anchor.clone(),
    };
    record_data_notice(store, authorities, session, &serde_json::to_value(data)?)
}

/// The Session's newest token calibration, or `None` when it has none.
pub fn latest_token_calibration(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Option<TokenCalibration>, NoticeError> {
    let Some((_, data)) =
        matching_rows_at::<Data>(connection, session, TOKEN_CALIBRATION, None, 1, None)?
            .into_iter()
            .next()
    else {
        return Ok(None);
    };
    if data.session != session.as_str() || data.kind != TOKEN_CALIBRATION {
        return Err(NoticeError::Invalid(
            "token calibration notice identity is invalid",
        ));
    }
    let calibration = TokenCalibration {
        target: CalibrationTarget::new(data.target)
            .ok_or(NoticeError::Invalid("token calibration target is invalid"))?,
        confirmed: data.confirmed,
        estimated: data.estimated,
        anchor: data.anchor,
    };
    calibration.validate()?;
    Ok(Some(calibration))
}
