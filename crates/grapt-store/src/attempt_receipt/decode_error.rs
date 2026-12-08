use crate::event::{session_step_ended, session_step_failed, session_step_observed};

#[derive(Debug, thiserror::Error)]
pub enum AttemptReceiptDecodeError {
    #[error("record does not begin with the canonical attempt-receipt tag")]
    InvalidTag,
    #[error("{name} is truncated")]
    Truncated { name: String },
    #[error("{name} is not UTF-8: {source}")]
    Utf8 {
        name: &'static str,
        source: std::str::Utf8Error,
    },
    #[error("{name} is marked absent but carries the value {value}")]
    ValuedAbsentMarker { name: &'static str, value: i64 },
    #[error("{name} presence byte {value} is not 0 or 1")]
    InvalidPresence { name: &'static str, value: u8 },
    #[error("{count} trailing byte(s) after the record")]
    TrailingBytes { count: usize },
    #[error("record is {bytes} bytes, above the {ceiling}-byte ceiling")]
    RecordBound { bytes: usize, ceiling: u32 },
    #[error("attempt id is empty")]
    EmptyAttempt,
    #[error("attempt id exceeds the record ceiling: {0:?}")]
    AttemptBound(grapt_types::IdTooLong),
    #[error("session id is not a well-formed session identity")]
    InvalidSession(#[source] grapt_types::IdError),
    #[error("session id exceeds the record ceiling: {0:?}")]
    SessionBound(grapt_types::IdTooLong),
    #[error("step is zero, which is not a step")]
    ZeroStep,
    #[error("ordinal is zero, which is not an ordinal")]
    ZeroOrdinal,
    #[error("writer epoch is zero, which is not elected")]
    ZeroWriterEpoch,
    #[error("terminal event id is not a well-formed event identity")]
    InvalidTerminal(#[source] grapt_types::IdError),
}

#[derive(Debug, thiserror::Error)]
pub enum TerminalEvidenceError {
    #[error("{0}")]
    Refused(String),
    #[error("the terminal payload is not JSON: {0}")]
    Json(#[source] serde_json::Error),
    #[error("the terminal payload does not decode: {0}")]
    Payload(#[source] TerminalPayloadError),
    #[error("the process-loss terminal could not be constructed: {0}")]
    ProcessLoss(#[source] session_step_failed::FactError),
}

#[derive(Debug, thiserror::Error)]
pub enum TerminalPayloadError {
    #[error("{0}")]
    Failed(#[source] session_step_failed::PayloadError),
    #[error("{0}")]
    Ended(#[source] session_step_ended::PayloadError),
    #[error("{0}")]
    Observed(#[source] session_step_observed::PayloadError),
}
