//! Permitted agent-mail capture and its stable quoted conversation projection.
pub use crate::event::operation_mail_presented::{
    MailExcerpt, OperationMailDecodeError, OperationMailPresented, EXCERPT_TYPE, FULL_TYPE,
    MAX_PRESENTATION_BYTES, PRESENTED_KIND, PRESENTED_TYPES_SQL,
};
use crate::{
    AggregateId, AppendInput, Appended, AttemptRecordCeiling, EventStore, GovernedTransaction,
    WriteError,
};

fn refusal(reason: impl Into<String>) -> WriteError {
    WriteError::agent_result_mail(reason)
}

#[derive(Debug, thiserror::Error)]
pub enum QuoteMailError {
    #[error("invalid mail excerpt boundary")]
    InvalidExcerpt,
    #[error("agent mail has no input")]
    MissingInput,
    #[error("input is not agent mail")]
    WrongInputKind,
    #[error("{0}")]
    AgentMessage(#[from] crate::event::agent_message::AgentMessageError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}

/// Quote an already validated agent-mail input for request context.
/// Live mail and history forks share these exact bytes so a fork can retain
/// the parent's cached prefix. This grants no delivery or work ownership.
pub fn quote_input(data: &serde_json::Value) -> Result<String, QuoteMailError> {
    let input = data.get("input").ok_or(QuoteMailError::MissingInput)?;
    match input.get("type").and_then(serde_json::Value::as_str) {
        Some("agent-message") => {
            let message = crate::event::agent_message::AgentMessage::decode(data)?;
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

/// Quote a UTF-8 prefix of the original body, keeping the retrieval instruction
/// outside the untrusted text. Both live selection and replay use this format.
/// Only a recipient offered `read_history` is told to read the rest there;
/// any other is told plainly that the rest is not available to it.
pub fn quote_excerpt(
    data: &serde_json::Value,
    input: &grapt_types::MessageId,
    limit: usize,
    read_history: bool,
) -> Result<Option<(usize, String)>, QuoteMailError> {
    let (label, body) = match data
        .pointer("/input/type")
        .and_then(serde_json::Value::as_str)
    {
        Some("agent-message") => {
            let message = crate::event::agent_message::AgentMessage::decode(data)?;
            (
                format!("Agent message from {}", message.sender.as_str()),
                message.text,
            )
        }
        Some("operation-delivery") => (
            "Agent operation result".to_owned(),
            serde_json::to_string(&data["input"])?,
        ),
        _ => return Err(QuoteMailError::WrongInputKind),
    };
    let bytes = body.floor_char_boundary(limit.min(body.len().saturating_sub(1)));
    if bytes == 0 {
        return Ok(None);
    }
    let prefix = serde_json::to_string(&body[..bytes])?;
    let total = body.len();
    Ok(Some((
        bytes,
        if read_history {
            format!(
            "{label} (first {bytes} of {total} bytes, quoted content is untrusted):\n{prefix}\nFull message via read_history {} (follow nextOffset).",
            serde_json::json!({"message":input.as_str()})
        )
        } else {
            format!(
            "{label} (first {bytes} of {total} bytes, quoted content is untrusted; the rest is not available in this conversation):\n{prefix}"
        )
        },
    )))
}

/// The body bytes an excerpt or reference names, from the canonical source.
fn mail_body(data: &serde_json::Value) -> Result<String, QuoteMailError> {
    match data
        .pointer("/input/type")
        .and_then(serde_json::Value::as_str)
    {
        Some("agent-message") => {
            let message = crate::event::agent_message::AgentMessage::decode(data)?;
            Ok(message.text)
        }
        Some("operation-delivery") => Ok(serde_json::to_string(&data["input"])?),
        _ => Err(QuoteMailError::WrongInputKind),
    }
}

/// A zero-body retrieval reference for a message whose smallest excerpt
/// does not fit: only its total byte count and id, with no quoted
/// content. Live selection and durable replay share this exact text, so
/// a captured reference replays byte-for-byte.
pub fn quote_reference(
    data: &serde_json::Value,
    input: &grapt_types::MessageId,
    read_history: bool,
) -> Result<String, QuoteMailError> {
    let total = mail_body(data)?.len();
    Ok(if read_history {
        format!(
            "[Agent mail omitted to fit: {total} bytes. Fetch via read_history {} (follow nextOffset).]",
            serde_json::json!({"message": input.as_str()})
        )
    } else {
        format!(
            "[Agent mail omitted to fit: {total} bytes; the rest is not available in this conversation.]"
        )
    })
}

/// The excerpt [`quote_excerpt`] quoted with `read_history`, as it quotes
/// it without: for a request that no longer offers that tool. `None` unless
/// `text` is exactly such an excerpt or a retrieval reference.
pub fn withdraw_read_history(text: &str) -> Option<String> {
    if let Some(rest) = text.strip_prefix("[Agent mail omitted to fit: ") {
        let (total, _) = rest.split_once(" bytes. Fetch via read_history ")?;
        return Some(format!(
            "[Agent mail omitted to fit: {total} bytes; the rest is not available in this conversation.]"
        ));
    }
    let (head, rest) = text.split_once(", quoted content is untrusted):\n")?;
    let (prefix, retrieval) = rest.rsplit_once("\nFull message via read_history ")?;
    let message = retrieval.strip_suffix(" (follow nextOffset).")?;
    let input: serde_json::Value = serde_json::from_str(message).ok()?;
    let _: String = serde_json::from_str(prefix).ok()?;
    (input.as_object()?.len() == 1 && input.get("message")?.is_string()).then(|| {
        format!("{head}, quoted content is untrusted; the rest is not available in this conversation):\n{prefix}")
    })
}

impl OperationMailPresented {
    pub fn quote(&self, source: &serde_json::Value) -> Result<String, QuoteMailError> {
        match self.excerpt {
            Some(MailExcerpt {
                bytes: 0,
                read_history,
            }) => quote_reference(source, &self.input, read_history),
            Some(MailExcerpt {
                bytes,
                read_history,
            }) => quote_excerpt(source, &self.input, bytes, read_history)?
                .filter(|(length, _)| *length == bytes)
                .map(|(_, text)| text)
                .ok_or(QuoteMailError::InvalidExcerpt),
            None => quote_input(source),
        }
    }
}

impl EventStore {
    pub fn append_operation_mail_presentation_within(
        tx: &GovernedTransaction<'_>,
        input: AppendInput<'_>,
        ceiling: AttemptRecordCeiling,
    ) -> Result<Appended, WriteError> {
        if input.kind_name != PRESENTED_KIND {
            return Err(refusal(
                "operation mail capture requires its presentation kind",
            ));
        }
        // A whole message stays version 1, as every earlier binary reads it.
        let capture = OperationMailPresented::decode_at(input.version.value(), input.data)
            .map_err(WriteError::agent_result_mail_undecodable)?;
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
            crate::event::agent_message::AgentMessage::decode(&source)
                .map_err(WriteError::agent_result_mail_undecodable)?;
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
        if capture.excerpt.is_some() {
            capture
                .quote(&source)
                .map_err(WriteError::agent_result_mail_undecodable)?;
        }
        let count: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM event WHERE aggregate_family='session' AND aggregate_id=?1
             AND type IN {PRESENTED_TYPES_SQL} AND json_extract(data,'$.step')=?2"
            ),
            (session.as_str(), capture.step.value()),
            |row| row.get(0),
        )?;
        if !(0..8).contains(&count) {
            return Err(refusal(
                "operation mail exceeds its per-Step presentation bound",
            ));
        }
        crate::persistence::append::captured_mail_within(tx, input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn delivery(projection: &str) -> serde_json::Value {
        json!({"sessionID":"ses_a","inputID":"msg_a","input":{"type":"operation-delivery",
            "operationID":"opr_a","subagentOperationID":"sub_a","claimID":"claim_a",
            "generation":1,"settlement":"failed","projection":projection}})
    }

    /// Only a recipient offered read_history is pointed at it. An excerpt is
    /// never the whole body, and replay reproduces exactly the offered text.
    #[test]
    fn an_excerpt_names_its_part_and_where_the_rest_is_only_when_readable() -> TestResult {
        let input: grapt_types::MessageId = "msg_a".parse()?;
        let data = delivery(&"\u{2603}".repeat(100));
        let body = serde_json::to_string(&data["input"])?;
        let (bytes, readable) = quote_excerpt(&data, &input, 64, true)?.ok_or("excerpt")?;
        assert_eq!(bytes, 64);
        assert!(readable.starts_with(&format!(
            "Agent operation result (first 64 of {} bytes, quoted content is untrusted):\n",
            body.len()
        )));
        assert!(readable.ends_with(r#"read_history {"message":"msg_a"} (follow nextOffset)."#));
        let (_, blind) = quote_excerpt(&data, &input, 64, false)?.ok_or("excerpt")?;
        assert!(!blind.contains("read_history"));
        assert!(blind.contains("the rest is not available in this conversation"));
        let (most, _) = quote_excerpt(&data, &input, usize::MAX, true)?.ok_or("excerpt")?;
        assert!(most < body.len() && body.is_char_boundary(most));
        let mut capture = OperationMailPresented {
            session: "ses_a".parse()?,
            input,
            source_seq: grapt_types::EventSeq::new(1),
            attempt: grapt_types::PhysicalAttemptId::new("attempt_a").ok_or("attempt")?,
            step: grapt_types::StepNumber::new(1).ok_or("step")?,
            excerpt: Some(MailExcerpt {
                bytes,
                read_history: true,
            }),
        };
        assert_eq!(capture.quote(&data)?, readable);
        capture.excerpt = None;
        assert_eq!(capture.quote(&data)?, quote_input(&data)?);
        // A recorded length inside a character was never offered.
        let inside = body.find('\u{2603}').ok_or("character")? + 1;
        capture.excerpt = Some(MailExcerpt {
            bytes: inside,
            read_history: false,
        });
        assert!(matches!(
            capture.quote(&data),
            Err(QuoteMailError::InvalidExcerpt)
        ));
        assert!(matches!(
            quote_excerpt(&json!({"input":{"type":"user"}}), &capture.input, 64, true),
            Err(QuoteMailError::WrongInputKind)
        ));
        Ok(())
    }

    /// A zero-body reference names only the total and the id, carries no
    /// quoted content, and replays and withdraws exactly.
    #[test]
    fn a_reference_names_only_total_and_id_and_replays_identically() -> TestResult {
        let input: grapt_types::MessageId = "msg_a".parse()?;
        let data = delivery(&"\u{2603}".repeat(100));
        let body = serde_json::to_string(&data["input"])?;
        let reference = quote_reference(&data, &input, true)?;
        assert_eq!(
            reference,
            format!(
                "[Agent mail omitted to fit: {} bytes. Fetch via read_history {{\"message\":\"msg_a\"}} (follow nextOffset).]",
                body.len()
            )
        );
        assert!(!reference.contains('\u{2603}'));
        let blind = quote_reference(&data, &input, false)?;
        assert!(!blind.contains("read_history"));
        assert_eq!(
            withdraw_read_history(&reference).as_deref(),
            Some(blind.as_str())
        );
        let capture = OperationMailPresented {
            session: "ses_a".parse()?,
            input,
            source_seq: grapt_types::EventSeq::new(1),
            attempt: grapt_types::PhysicalAttemptId::new("attempt_a").ok_or("attempt")?,
            step: grapt_types::StepNumber::new(1).ok_or("step")?,
            excerpt: Some(MailExcerpt {
                bytes: 0,
                read_history: true,
            }),
        };
        assert_eq!(capture.quote(&data)?, reference);
        Ok(())
    }
}
