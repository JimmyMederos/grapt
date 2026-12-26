//! Additive v1 facts for the provider operation; the successful context
//! boundary remains the separate atomic `session.compaction.ended.2` descriptor.

use grapt_types::{CompactionId, ModelId, PhysicalAttemptId, ProviderId, StepNumber};
use serde_json::{json, Value};

#[derive(Debug, thiserror::Error)]
pub enum CompactionCallError {
    #[error("compaction call is not an object")]
    StartNotObject,
    #[error("compaction call has unknown or missing fields")]
    StartFields,
    #[error("compaction id is absent")]
    MissingCompaction,
    #[error("compaction id is invalid")]
    InvalidCompaction,
    #[error("attempt is absent")]
    MissingAttempt,
    #[error("attempt is invalid")]
    InvalidAttempt,
    #[error("step is invalid")]
    InvalidStep,
    #[error("compaction call provider is invalid")]
    InvalidProvider,
    #[error("compaction call model is invalid")]
    InvalidModel,
    #[error("compaction call end is not an object")]
    EndNotObject,
    #[error("compaction call end has unknown or missing fields")]
    EndFields,
    #[error("call coordinates absent")]
    MissingCoordinates,
    #[error("compaction call outcome is invalid")]
    InvalidOutcome,
}

impl From<CompactionCallError> for String {
    fn from(error: CompactionCallError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallEnd {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallCoordinates {
    pub compaction: CompactionId,
    pub attempt: PhysicalAttemptId,
    pub step: StepNumber,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallTarget {
    pub provider: ProviderId,
    pub model: ModelId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallStarted {
    pub coordinates: CallCoordinates,
    pub target: Option<CallTarget>,
}

pub fn encode_started(coordinates: &CallCoordinates) -> Value {
    json!({"compaction":coordinates.compaction.as_str(),"attempt":coordinates.attempt.as_str(),"step":coordinates.step.value()})
}

pub fn encode_started_with_target(
    coordinates: &CallCoordinates,
    target: Option<&CallTarget>,
) -> Value {
    let mut base = encode_started(coordinates);
    if let (Some(target), Some(object)) = (target, base.as_object_mut()) {
        object.insert(
            "provider".to_owned(),
            Value::String(target.provider.as_str().to_owned()),
        );
        object.insert(
            "model".to_owned(),
            Value::String(target.model.as_str().to_owned()),
        );
    }
    base
}

pub fn decode_started(value: &Value) -> Result<CallCoordinates, CompactionCallError> {
    decode_started_with_target(value).map(|started| started.coordinates)
}

pub fn decode_started_with_target(value: &Value) -> Result<CallStarted, CompactionCallError> {
    let object = value
        .as_object()
        .ok_or(CompactionCallError::StartNotObject)?;
    let has_target = match object.len() {
        3 => false,
        5 => true,
        _ => return Err(CompactionCallError::StartFields),
    };
    let coordinates = CallCoordinates {
        compaction: CompactionId::new(
            object
                .get("compaction")
                .and_then(Value::as_str)
                .ok_or(CompactionCallError::MissingCompaction)?,
        )
        .ok_or(CompactionCallError::InvalidCompaction)?,
        attempt: PhysicalAttemptId::new(
            object
                .get("attempt")
                .and_then(Value::as_str)
                .ok_or(CompactionCallError::MissingAttempt)?,
        )
        .ok_or(CompactionCallError::InvalidAttempt)?,
        step: object
            .get("step")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .and_then(StepNumber::new)
            .ok_or(CompactionCallError::InvalidStep)?,
    };
    let target = if has_target {
        if !object.contains_key("provider") || !object.contains_key("model") {
            return Err(CompactionCallError::StartFields);
        }
        let provider = object
            .get("provider")
            .and_then(Value::as_str)
            .and_then(ProviderId::new)
            .ok_or(CompactionCallError::InvalidProvider)?;
        let model = object
            .get("model")
            .and_then(Value::as_str)
            .and_then(ModelId::new)
            .ok_or(CompactionCallError::InvalidModel)?;
        Some(CallTarget { provider, model })
    } else {
        None
    };
    Ok(CallStarted {
        coordinates,
        target,
    })
}

pub fn encode_ended(coordinates: &CallCoordinates, outcome: CallEnd) -> Value {
    json!({"call":encode_started(coordinates),"outcome":match outcome { CallEnd::Completed => "completed", CallEnd::Failed => "failed", CallEnd::Cancelled => "cancelled" }})
}

pub fn decode_ended(value: &Value) -> Result<(CallCoordinates, CallEnd), CompactionCallError> {
    let object = value.as_object().ok_or(CompactionCallError::EndNotObject)?;
    if object.len() != 2 {
        return Err(CompactionCallError::EndFields);
    }
    let coordinates = decode_started(
        object
            .get("call")
            .ok_or(CompactionCallError::MissingCoordinates)?,
    )?;
    let outcome = match object.get("outcome").and_then(Value::as_str) {
        Some("completed") => CallEnd::Completed,
        Some("failed") => CallEnd::Failed,
        Some("cancelled") => CallEnd::Cancelled,
        _ => return Err(CompactionCallError::InvalidOutcome),
    };
    Ok((coordinates, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scc_call_codec_refuses_unknown_null_and_invalid_coordinates(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let value = json!({"compaction":"scc-call","attempt":"scc-attempt","step":1});
        let coordinates = decode_started(&value)?;
        assert_eq!(encode_started(&coordinates), value);
        for field in ["compaction", "attempt", "step"] {
            let mut corrupt = value.clone();
            corrupt[field] = Value::Null;
            assert!(decode_started(&corrupt).is_err());
        }
        let mut corrupt = value.clone();
        corrupt["extra"] = json!(true);
        assert!(decode_started(&corrupt).is_err());
        corrupt = value;
        corrupt["step"] = json!(0);
        assert!(decode_started(&corrupt).is_err());
        for outcome in [CallEnd::Completed, CallEnd::Failed, CallEnd::Cancelled] {
            assert_eq!(
                decode_ended(&encode_ended(&coordinates, outcome))?,
                (coordinates.clone(), outcome)
            );
        }
        assert!(
            decode_ended(&json!({"call":encode_started(&coordinates),"outcome":"unknown"}))
                .is_err()
        );
        let target = CallTarget {
            provider: ProviderId::new("openai").ok_or("provider")?,
            model: ModelId::new("gpt-5").ok_or("model")?,
        };
        let with_target = encode_started_with_target(&coordinates, Some(&target));
        let decoded = decode_started_with_target(&with_target)?;
        assert_eq!(decoded.coordinates, coordinates);
        assert_eq!(decoded.target, Some(target));
        let mut missing_model = with_target.clone();
        if let Some(obj) = missing_model.as_object_mut() {
            obj.remove("model");
        }
        assert!(decode_started_with_target(&missing_model).is_err());
        Ok(())
    }
}
