//! A result reference captured for one permitted provider attempt.
use grapt_types::{EventSeq, MessageId, PhysicalAttemptId, SessionId, StepNumber};
use serde_json::{json, Value};

#[derive(Debug, thiserror::Error)]
pub enum OperationMailDecodeError {
    #[error("operation mail capture must be an object")]
    NotObject,
    #[error("operation mail capture has unknown or missing fields")]
    InvalidFields,
    #[error("invalid mail excerpt")]
    InvalidExcerpt,
    #[error("unknown operation mail presentation version")]
    UnknownVersion,
    #[error("mail capture has no source sequence")]
    MissingSequence,
    #[error("capture attempt")]
    InvalidAttempt,
    #[error("mail capture step is not positive")]
    InvalidStep,
    #[error("mail capture has no {key}")]
    MissingField { key: &'static str },
    #[error("mail capture {key} exceeds its identity bound")]
    IdentityLength { key: &'static str },
    #[error("capture session: {0}")]
    SessionIdentity(#[source] grapt_types::IdError),
    #[error("capture input: {0}")]
    InputIdentity(#[source] grapt_types::IdError),
}

pub const MAX_PRESENTATION_BYTES: usize = 12_288;

/// The kind name both presentation versions share.
pub const PRESENTED_KIND: &str = "session.subagent-mail.presented";
/// A whole message: exactly the five fields every earlier binary reads.
pub const FULL_TYPE: &str = "session.subagent-mail.presented.1";
/// An excerpt of a message too large for the request it was offered in.
pub const EXCERPT_TYPE: &str = "session.subagent-mail.presented.2";
/// Every presentation type, for SQL `type IN` filters.
pub const PRESENTED_TYPES_SQL: &str =
    "('session.subagent-mail.presented.1','session.subagent-mail.presented.2')";

/// The part of a message offered when the whole did not fit, and whether
/// the recipient was told it can read the rest through `read_history`.
/// `bytes == 0` is a zero-body presentation: no quoted content at all,
/// only a retrieval reference naming the message and its total size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailExcerpt {
    pub bytes: usize,
    pub read_history: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationMailPresented {
    pub session: SessionId,
    pub input: MessageId,
    pub source_seq: EventSeq,
    pub attempt: PhysicalAttemptId,
    pub step: StepNumber,
    /// None on a whole presentation (version 1); Some on version 2.
    pub excerpt: Option<MailExcerpt>,
}

impl OperationMailPresented {
    pub const MAX_EXCERPT_BYTES: usize = 1024;

    /// Version 1 for a whole message, which earlier binaries decode as they
    /// always have; version 2 only for an excerpt.
    pub const fn version(&self) -> u32 {
        if self.excerpt.is_some() {
            2
        } else {
            1
        }
    }

    pub fn encode(&self) -> Value {
        let mut value = json!({"sessionID":self.session.as_str(), "inputID":self.input.as_str(),
            "sourceSeq":self.source_seq.value(), "attemptID":self.attempt.as_str(), "step":self.step.value()});
        if let Some(excerpt) = self.excerpt {
            value["excerptBytes"] = json!(excerpt.bytes);
            value["readHistory"] = json!(excerpt.read_history);
        }
        value
    }

    /// Decode a capture stored as `version`; its fields must be exactly that
    /// version's.
    pub fn decode_at(version: u32, value: &Value) -> Result<Self, OperationMailDecodeError> {
        let capture = Self::decode(value)?;
        if capture.version() != version {
            return Err(OperationMailDecodeError::InvalidFields);
        }
        Ok(capture)
    }

    /// Decode a capture read with its stored `type` column.
    pub fn decode_type(kind: &str, value: &Value) -> Result<Self, OperationMailDecodeError> {
        match kind {
            FULL_TYPE => Self::decode_at(1, value),
            EXCERPT_TYPE => Self::decode_at(2, value),
            _ => Err(OperationMailDecodeError::UnknownVersion),
        }
    }

    /// Decode either version by its fields: five for a whole message, seven
    /// for an excerpt.
    pub fn decode(value: &Value) -> Result<Self, OperationMailDecodeError> {
        let object = value
            .as_object()
            .ok_or(OperationMailDecodeError::NotObject)?;
        let excerpt = match (object.get("excerptBytes"), object.get("readHistory")) {
            (None, None) => None,
            (Some(bytes), Some(read_history)) => Some(MailExcerpt {
                bytes: bytes
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| (0..=Self::MAX_EXCERPT_BYTES).contains(n))
                    .ok_or(OperationMailDecodeError::InvalidExcerpt)?,
                read_history: read_history
                    .as_bool()
                    .ok_or(OperationMailDecodeError::InvalidExcerpt)?,
            }),
            _ => return Err(OperationMailDecodeError::InvalidFields),
        };
        if object.len() != 5 + 2 * usize::from(excerpt.is_some()) {
            return Err(OperationMailDecodeError::InvalidFields);
        }
        let text = |key: &'static str| -> Result<&str, OperationMailDecodeError> {
            let text = value
                .get(key)
                .and_then(Value::as_str)
                .ok_or(OperationMailDecodeError::MissingField { key })?;
            if text.is_empty() || text.len() > 512 {
                return Err(OperationMailDecodeError::IdentityLength { key });
            }
            Ok(text)
        };
        Ok(Self {
            excerpt,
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
        let capture = OperationMailPresented::decode_type(FULL_TYPE, &raw)?;
        assert_eq!((capture.version(), capture.encode()), (1, raw.clone()));
        let mut excerpt = raw.clone();
        excerpt["excerptBytes"] = json!(OperationMailPresented::MAX_EXCERPT_BYTES);
        excerpt["readHistory"] = json!(true);
        let partial = OperationMailPresented::decode_type(EXCERPT_TYPE, &excerpt)?;
        assert_eq!((partial.version(), partial.encode()), (2, excerpt.clone()));
        assert_ne!(partial, capture);
        // Each version carries exactly its own fields: an earlier binary's
        // five-field check never meets an excerpt under version 1.
        assert!(OperationMailPresented::decode_type(FULL_TYPE, &excerpt).is_err());
        assert!(OperationMailPresented::decode_type(EXCERPT_TYPE, &raw).is_err());
        assert!(
            OperationMailPresented::decode_type("session.subagent-mail.presented.3", &raw).is_err()
        );
        for (key, bad) in [
            ("step", json!(0)),
            ("sourceSeq", json!(-1)),
            ("inputID", json!("ses_foreign")),
            ("attemptID", json!("x".repeat(513))),
            ("excerptBytes", json!(1025)),
            ("readHistory", json!("yes")),
            ("projection", json!("caller-authored output")),
        ] {
            for base in [&raw, &excerpt] {
                let mut malformed = base.clone();
                malformed[key] = bad.clone();
                assert!(OperationMailPresented::decode(&malformed).is_err(), "{key}");
            }
        }
        let mut half = raw.clone();
        half["excerptBytes"] = json!(8);
        assert!(OperationMailPresented::decode(&half).is_err());
        // A zero-body (reference) presentation round-trips as version 2.
        let mut reference = raw.clone();
        reference["excerptBytes"] = json!(0);
        reference["readHistory"] = json!(true);
        let decoded = OperationMailPresented::decode_type(EXCERPT_TYPE, &reference)?;
        assert_eq!(
            decoded.excerpt,
            Some(MailExcerpt {
                bytes: 0,
                read_history: true
            })
        );
        assert_eq!(decoded.encode(), reference);
        Ok(())
    }
}
