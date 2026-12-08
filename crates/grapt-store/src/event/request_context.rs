//! Request/attempt accounting joins the same committed context-window identity.
use grapt_types::{
    ContextEpoch, ContextWindowId, EventId, PhysicalAttemptId, RequestContextIdentity, StepNumber,
};
use serde_json::{json, Value};

#[derive(Debug, thiserror::Error)]
pub enum RequestContextDecodeError {
    #[error("request context is not an object")]
    NotObject,
    #[error("request context has unknown or missing fields")]
    InvalidFields,
    #[error("invalid window")]
    InvalidWindow,
    #[error("invalid epoch")]
    InvalidEpoch,
    #[error("invalid attempt")]
    InvalidAttempt,
    #[error("invalid Step")]
    InvalidStep,
    #[error("invalid request context {key}")]
    InvalidText { key: &'static str },
    #[error("invalid descriptor")]
    InvalidDescriptor(#[source] grapt_types::IdError),
}

impl From<RequestContextDecodeError> for String {
    fn from(error: RequestContextDecodeError) -> Self {
        error.to_string()
    }
}

pub fn encode(
    context: &RequestContextIdentity,
    attempt: &PhysicalAttemptId,
    step: StepNumber,
) -> Value {
    json!({"window":context.window.as_str(),"epoch":context.epoch.value(),"descriptor":context.descriptor.as_str(),"attempt":attempt.as_str(),"step":step.value()})
}

pub fn decode(
    value: &Value,
) -> Result<(RequestContextIdentity, PhysicalAttemptId, StepNumber), RequestContextDecodeError> {
    let object = value
        .as_object()
        .ok_or(RequestContextDecodeError::NotObject)?;
    if object.len() != 5 {
        return Err(RequestContextDecodeError::InvalidFields);
    }
    let string = |key: &'static str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty() && text.len() <= 256)
            .ok_or(RequestContextDecodeError::InvalidText { key })
    };
    Ok((
        RequestContextIdentity {
            window: ContextWindowId::new(string("window")?)
                .ok_or(RequestContextDecodeError::InvalidWindow)?,
            epoch: ContextEpoch::new(
                object
                    .get("epoch")
                    .and_then(Value::as_u64)
                    .ok_or(RequestContextDecodeError::InvalidEpoch)?,
            ),
            descriptor: string("descriptor")?
                .parse::<EventId>()
                .map_err(RequestContextDecodeError::InvalidDescriptor)?,
        },
        PhysicalAttemptId::new(string("attempt")?)
            .ok_or(RequestContextDecodeError::InvalidAttempt)?,
        object
            .get("step")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .and_then(StepNumber::new)
            .ok_or(RequestContextDecodeError::InvalidStep)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scc_request_context_codec_preserves_window_accounting_join(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let value = json!({"window":"window-scc","epoch":2,"descriptor":"evt_scc","attempt":"attempt-scc","step":3});
        let (context, attempt, step) = decode(&value)?;
        assert_eq!(encode(&context, &attempt, step), value);
        for key in ["window", "epoch", "descriptor", "attempt", "step"] {
            let mut invalid = value.clone();
            invalid[key] = Value::Null;
            assert!(decode(&invalid).is_err());
        }
        let mut invalid = value;
        invalid["extra"] = json!(true);
        assert!(decode(&invalid).is_err());
        Ok(())
    }
}
