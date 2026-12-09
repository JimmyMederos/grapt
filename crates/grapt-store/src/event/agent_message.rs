//! Non-user agent mail carried by the existing inbox admission envelope.

use grapt_types::{MessageId, SessionId, ToolCallId};
use serde_json::{json, Value};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum AgentMessageError {
    #[error("agent message has no input")]
    MissingInput,
    #[error("agent message has no data")]
    MissingData,
    #[error("agent message has invalid fields or authorization marker")]
    InvalidEnvelope,
    #[error("agent message call is empty")]
    EmptyCall,
    #[error("agent message must contain text and fit within 64 KiB")]
    TextBound,
    #[error("agent message has no {field}")]
    MissingField { field: &'static str },
    #[error("agent message {field} exceeds 512 bytes")]
    IdentityBound { field: &'static str },
    #[error("agent message session: {0}")]
    SessionIdentity(#[source] grapt_types::IdError),
    #[error("agent message input: {0}")]
    InputIdentity(#[source] grapt_types::IdError),
    #[error("agent message sender: {0}")]
    SenderIdentity(#[source] grapt_types::IdError),
}

pub const MAX_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_SOURCE_BYTES: usize = MAX_TEXT_BYTES * 6 + 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMessage {
    pub session: SessionId,
    pub input: MessageId,
    pub sender: SessionId,
    pub call: ToolCallId,
    pub text: String,
}

impl AgentMessage {
    pub fn encode(&self) -> Value {
        json!({"sessionID":self.session.as_str(), "inputID":self.input.as_str(),
            "input":{"type":"agent-message", "rustAuthorized":true,
                "data":{"senderSessionID":self.sender.as_str(),
                    "callID":self.call.as_str(), "text":self.text}}})
    }

    pub fn decode(data: &Value) -> Result<Self, AgentMessageError> {
        let closed = |value: &Value, fields: &[&str]| {
            value.as_object().is_some_and(|object| {
                object.len() == fields.len()
                    && object.keys().all(|key| fields.contains(&key.as_str()))
            })
        };
        let input = data.get("input").ok_or(AgentMessageError::MissingInput)?;
        let body = input.get("data").ok_or(AgentMessageError::MissingData)?;
        if !closed(data, &["sessionID", "inputID", "input"])
            || !closed(input, &["type", "rustAuthorized", "data"])
            || !closed(body, &["senderSessionID", "callID", "text"])
            || input.get("type").and_then(Value::as_str) != Some("agent-message")
            || input.get("rustAuthorized").and_then(Value::as_bool) != Some(true)
        {
            return Err(AgentMessageError::InvalidEnvelope);
        }
        let text = |value: &Value, field: &'static str| {
            value
                .get(field)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or(AgentMessageError::MissingField { field })
        };
        let identity = |value: &Value, field: &'static str| {
            let raw = text(value, field)?;
            if raw.len() > 512 {
                return Err(AgentMessageError::IdentityBound { field });
            }
            Ok(raw)
        };
        let message = Self {
            session: identity(data, "sessionID")?
                .parse()
                .map_err(AgentMessageError::SessionIdentity)?,
            input: identity(data, "inputID")?
                .parse()
                .map_err(AgentMessageError::InputIdentity)?,
            sender: identity(body, "senderSessionID")?
                .parse()
                .map_err(AgentMessageError::SenderIdentity)?,
            call: ToolCallId::new(identity(body, "callID")?).ok_or(AgentMessageError::EmptyCall)?,
            text: text(body, "text")?,
        };
        if message.text.trim().is_empty() || message.text.len() > MAX_TEXT_BYTES {
            return Err(AgentMessageError::TextBound);
        }
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_mail_has_a_closed_non_user_envelope() -> Result<(), Box<dyn std::error::Error>> {
        let data = json!({"sessionID":"ses_target", "inputID":"msg_mail",
            "input":{"type":"agent-message", "rustAuthorized":true,
                "data":{"senderSessionID":"ses_sender", "callID":"call_mail", "text":"quoted mail"}}});
        assert_eq!(AgentMessage::decode(&data)?.encode(), data);
        let mut bad_identity = data.clone();
        bad_identity["sessionID"] = json!("msg_foreign");
        let error = AgentMessage::decode(&bad_identity)
            .err()
            .ok_or("accepted foreign identity")?;
        assert!(std::error::Error::source(&error)
            .is_some_and(|cause| cause.is::<grapt_types::IdError>()));
        for field in ["senderSessionID", "callID", "text"] {
            let mut bad = data.clone();
            bad["input"]["data"][field] = Value::Null;
            assert!(AgentMessage::decode(&bad).is_err());
        }
        let mut unsigned = data.clone();
        unsigned["input"]["rustAuthorized"] = json!(false);
        assert!(AgentMessage::decode(&unsigned).is_err());
        let mut unknown = data.clone();
        unknown["input"]["data"]["role"] = json!("user");
        assert!(AgentMessage::decode(&unknown).is_err());
        for text in [" ".to_owned(), "x".repeat(MAX_TEXT_BYTES + 1)] {
            let mut bad = data.clone();
            bad["input"]["data"]["text"] = json!(text);
            assert!(AgentMessage::decode(&bad).is_err());
        }
        Ok(())
    }
}
