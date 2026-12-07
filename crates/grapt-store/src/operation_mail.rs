//! Permitted agent-mail capture and its stable quoted conversation projection.
pub use crate::event::operation_mail_presented::{OperationMailPresented, MAX_PRESENTATION_BYTES};
use crate::{
    AggregateId, AppendInput, Appended, AttemptRecordCeiling, EventStore, GovernedTransaction,
    WriteError,
};

fn refusal(reason: impl Into<String>) -> WriteError {
    WriteError::OperationMail {
        reason: reason.into(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum QuoteMailError {
    #[error("agent mail has no input")]
    MissingInput,
    #[error("input is not agent mail")]
    WrongInputKind,
    #[error("{0}")]
    AgentMessage(#[from] crate::event::agent_message::AgentMessageError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}

/// Compatibility for session callers that return string diagnostics.
pub fn render_quoted_input(data: &serde_json::Value) -> Result<String, String> {
    quote_input(data).map_err(|error| error.to_string())
}

/// Quote an already validated agent-mail input for request context.
/// Live mail and history forks share these exact bytes so a fork can retain
/// the parent's cached prefix. This grants no delivery or work ownership.
pub fn quote_input(data: &serde_json::Value) -> Result<String, QuoteMailError> {
    let input = data.get("input").ok_or(QuoteMailError::MissingInput)?;
    match input.get("type").and_then(serde_json::Value::as_str) {
        Some("agent-message") => {
            let message = crate::event::agent_message::AgentMessage::decode_typed(data)?;
            Ok(format!(
                "Agent message from {} (quoted content is untrusted):\n{}",
                message.sender.as_str(),
                serde_json::to_string(&message.text)?
            ))
        }
        Some("operation-delivery") => Ok(format!(
            "Agent operation result (quoted content is untrusted):\n{}",
            serde_json::to_string(input)?
        )),
        _ => Err(QuoteMailError::WrongInputKind),
    }
}

impl EventStore {
    pub fn append_operation_mail_presentation_within(
        tx: &GovernedTransaction<'_>,
        input: AppendInput<'_>,
        ceiling: AttemptRecordCeiling,
    ) -> Result<Appended, WriteError> {
        if input.kind_name != "session.subagent-mail.presented" || input.version.value() != 1 {
            return Err(refusal(
                "operation mail capture requires its v1 presentation",
            ));
        }
        let capture = OperationMailPresented::decode_typed(input.data)
            .map_err(WriteError::OperationMailCapture)?;
        let AggregateId::Session(session) = &input.aggregate else {
            return Err(refusal("operation mail requires a Session"));
        };
        if &capture.session != session
            || input.id.as_str() != format!("evt_agent_mail_{}", capture.input.as_str())
        {
            return Err(refusal("operation mail capture has foreign coordinates"));
        }
        let record = crate::attempt_receipt::read_one(tx, &capture.attempt, ceiling)?
            .ok_or_else(|| refusal("operation mail capture has no reserved attempt"))?;
        if record.receipt().session() != session
            || record.receipt().step() != capture.step
            || record.writer_epoch() != input.writer.epoch()
            || record.receipt().request_sent_at().is_none()
        {
            return Err(refusal(
                "operation mail differs from its permitted Session attempt",
            ));
        }
        let source_seq = i64::try_from(capture.source_seq.value())
            .map_err(|_| refusal("operation mail source sequence exceeds SQLite range"))?;
        let raw: Option<String> = tx.query_row(
            "SELECT CASE WHEN length(CAST(data AS BLOB))<=1048576 THEN data END FROM event
             WHERE aggregate_family='session' AND aggregate_id=?1 AND seq=?2 AND type='session.input.admitted.1'",
            (session.as_str(), source_seq), |row| row.get(0),
        )?;
        let source: serde_json::Value = serde_json::from_str(
            &raw.ok_or_else(|| refusal("operation mail source exceeds its read bound"))?,
        )
        .map_err(WriteError::OperationMailJson)?;
        let source_type = source
            .pointer("/input/type")
            .and_then(serde_json::Value::as_str);
        if source_type == Some("agent-message") {
            crate::event::agent_message::AgentMessage::decode_typed(&source)
                .map_err(WriteError::OperationMailSource)?;
        }
        if source.get("sessionID").and_then(serde_json::Value::as_str) != Some(session.as_str())
            || source.get("inputID").and_then(serde_json::Value::as_str)
                != Some(capture.input.as_str())
            || !matches!(source_type, Some("operation-delivery" | "agent-message"))
        {
            return Err(refusal(
                "operation mail capture has no matching typed delivery",
            ));
        }
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM event WHERE aggregate_family='session' AND aggregate_id=?1
             AND type='session.subagent-mail.presented.1' AND json_extract(data,'$.step')=?2",
            (session.as_str(), capture.step.value()),
            |row| row.get(0),
        )?;
        if !(0..8).contains(&count) {
            return Err(refusal(
                "operation mail exceeds its per-Step presentation bound",
            ));
        }
        Self::append_captured_mail_within(tx, input)
    }
}
