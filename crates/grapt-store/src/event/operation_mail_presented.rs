//! A result reference captured for one permitted provider attempt.
use grapt_types::{EventSeq, MessageId, PhysicalAttemptId, SessionId, StepNumber};
use serde_json::{json, Value};

#[derive(Debug, thiserror::Error)]
pub enum OperationMailDecodeError {
    #[error("operation mail capture must be an object")]
    NotObject,
    #[error("operation mail capture has unknown or missing fields")]
    InvalidFields,
    #[error("mail capture has no source sequence")]
    MissingSequence,
    #[error("capture attempt")]
    InvalidAttempt,
    #[error("mail capture step is not positive")]
    InvalidStep,
    #[error("mail capture has no {key}")]
    MissingField { key: &'static str },
    #[error("mail capture {key} exceeds its identity bound")]
    IdentityBound { key: &'static str },
    #[error("capture session: {0}")]
    SessionIdentity(#[source] grapt_types::IdError),
    #[error("capture input: {0}")]
    InputIdentity(#[source] grapt_types::IdError),
}

pub const MAX_PRESENTATION_BYTES: usize = 12_288;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationMailPresented {
    pub session: SessionId,
    pub input: MessageId,
    pub source_seq: EventSeq,
    pub attempt: PhysicalAttemptId,
    pub step: StepNumber,
}

impl OperationMailPresented {
    pub fn encode(&self) -> Value {
        json!({"sessionID":self.session.as_str(), "inputID":self.input.as_str(),
            "sourceSeq":self.source_seq.value(), "attemptID":self.attempt.as_str(), "step":self.step.value()})
    }

    pub fn decode(value: &Value) -> Result<Self, String> {
        Self::decode_typed(value).map_err(|error| error.to_string())
    }

    pub fn decode_typed(value: &Value) -> Result<Self, OperationMailDecodeError> {
        let object = value
            .as_object()
            .ok_or(OperationMailDecodeError::NotObject)?;
        if object.len() != 5 {
            return Err(OperationMailDecodeError::InvalidFields);
        }
        let text = |key: &'static str| -> Result<&str, OperationMailDecodeError> {
            let text = value
                .get(key)
                .and_then(Value::as_str)
                .ok_or(OperationMailDecodeError::MissingField { key })?;
            if text.is_empty() || text.len() > 512 {
                return Err(OperationMailDecodeError::IdentityBound { key });
            }
            Ok(text)
        };
        Ok(Self {
            session: text("sessionID")?
                .parse()
                .map_err(OperationMailDecodeError::SessionIdentity)?,
            input: text("inputID")?
                .parse()
                .map_err(OperationMailDecodeError::InputIdentity)?,
            source_seq: EventSeq::new(
                value
                    .get("sourceSeq")
                    .and_then(Value::as_u64)
                    .ok_or(OperationMailDecodeError::MissingSequence)?,
            ),
            attempt: PhysicalAttemptId::new(text("attemptID")?)
                .ok_or(OperationMailDecodeError::InvalidAttempt)?,
            step: value
                .get("step")
                .and_then(Value::as_u64)
                .and_then(|step| u32::try_from(step).ok())
                .and_then(StepNumber::new)
                .ok_or(OperationMailDecodeError::InvalidStep)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_round_trip_and_invalid_coordinates_refuse(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let raw = json!({"sessionID":"ses_parent", "inputID":"msg_result", "sourceSeq":7,
            "attemptID":"attempt_result", "step":1});
        let capture = OperationMailPresented::decode_typed(&raw)?;
        assert_eq!(capture.encode(), raw);
        for (key, bad) in [
            ("step", json!(0)),
            ("sourceSeq", json!(-1)),
            ("inputID", json!("ses_foreign")),
            ("attemptID", json!("x".repeat(513))),
        ] {
            let mut malformed = raw.clone();
            malformed[key] = bad;
            assert!(OperationMailPresented::decode_typed(&malformed).is_err());
        }
        let mut extra = raw;
        extra["projection"] = json!("caller-authored output");
        assert!(OperationMailPresented::decode_typed(&extra).is_err());
        Ok(())
    }
}
