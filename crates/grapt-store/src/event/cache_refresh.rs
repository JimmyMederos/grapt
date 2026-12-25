//! A call made only to read a Session's cached prompt again. It bills like
//! any other call and adds nothing to the conversation, so its facts are
//! apart from the message ones. A call without an end is one whose bill is
//! unknown: it is counted at the ceiling its start names.

use super::session_message::{self, UsageObservedFact};
use grapt_types::{AgentId, ModelId, MoneyUsd, PhysicalAttemptId, ProviderId};
use serde_json::{json, Map, Value};

pub const STARTED_KIND: &str = "session.cache.refresh.started";
pub const ENDED_KIND: &str = "session.cache.refresh.ended";

#[derive(Debug, thiserror::Error)]
pub enum CacheRefreshError {
    #[error("cache refresh fact is not an object of its known fields")]
    Fields,
    #[error("cache refresh {0} is absent or invalid")]
    Invalid(&'static str),
    #[error("{0}")]
    Usage(#[from] session_message::PayloadError),
    #[error("cache refresh usage names another attempt")]
    ForeignUsage,
}

/// Committed before the call's first byte leaves.
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshStarted {
    pub attempt: PhysicalAttemptId,
    pub agent: AgentId,
    pub provider: ProviderId,
    pub model: ModelId,
    /// The most the call can bill, at catalog rates, or `None` when the model
    /// has no catalog price.
    pub ceiling: Option<MoneyUsd>,
}

/// The call's bill is known: `usage`, or nothing when the provider refused it
/// before its model ran.
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshEnded {
    pub attempt: PhysicalAttemptId,
    pub usage: Option<UsageObservedFact>,
}

pub fn encode_started(started: &RefreshStarted) -> Value {
    json!({
        "attempt": started.attempt.as_str(),
        "agent": started.agent.as_str(),
        "provider": started.provider.as_str(),
        "model": started.model.as_str(),
        "ceilingUsd": started.ceiling.map(MoneyUsd::amount),
    })
}

pub fn decode_started(value: &Value) -> Result<RefreshStarted, CacheRefreshError> {
    let fields = fields(value, 5)?;
    let ceiling = match fields.get("ceilingUsd") {
        None => return Err(CacheRefreshError::Invalid("ceiling")),
        Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_f64()
                .and_then(|amount| MoneyUsd::new(amount).ok())
                .filter(|ceiling| *ceiling >= MoneyUsd::ZERO)
                .ok_or(CacheRefreshError::Invalid("ceiling"))?,
        ),
    };
    Ok(RefreshStarted {
        attempt: named(fields, "attempt", PhysicalAttemptId::new)?,
        agent: named(fields, "agent", AgentId::new)?,
        provider: named(fields, "provider", ProviderId::new)?,
        model: named(fields, "model", ModelId::new)?,
        ceiling,
    })
}

pub fn encode_ended(ended: &RefreshEnded) -> Value {
    json!({
        "attempt": ended.attempt.as_str(),
        "usage": ended.usage.as_ref().map(session_message::encode_observed),
    })
}

pub fn decode_ended(value: &Value) -> Result<RefreshEnded, CacheRefreshError> {
    let fields = fields(value, 2)?;
    let attempt = named(fields, "attempt", PhysicalAttemptId::new)?;
    let usage = match fields.get("usage") {
        None => return Err(CacheRefreshError::Invalid("usage")),
        Some(Value::Null) => None,
        Some(usage) => Some(session_message::decode_observed(usage)?),
    };
    if usage
        .as_ref()
        .is_some_and(|usage| *usage.attempt() != attempt)
    {
        return Err(CacheRefreshError::ForeignUsage);
    }
    Ok(RefreshEnded { attempt, usage })
}

fn fields(value: &Value, count: usize) -> Result<&Map<String, Value>, CacheRefreshError> {
    value
        .as_object()
        .filter(|fields| fields.len() == count)
        .ok_or(CacheRefreshError::Fields)
}

fn named<T>(
    fields: &Map<String, Value>,
    name: &'static str,
    parse: impl FnOnce(String) -> Option<T>,
) -> Result<T, CacheRefreshError> {
    fields
        .get(name)
        .and_then(Value::as_str)
        .and_then(|value| parse(value.to_owned()))
        .ok_or(CacheRefreshError::Invalid(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::{AttemptUsage, TokenCount, UsageField, UsageObservationPhase};

    #[test]
    fn refresh_facts_round_trip_and_refuse_any_other_shape(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let attempt = PhysicalAttemptId::new("pat_refresh").ok_or("attempt")?;
        let started = RefreshStarted {
            attempt: attempt.clone(),
            agent: AgentId::new("default").ok_or("agent")?,
            provider: ProviderId::new("anthropic").ok_or("provider")?,
            model: ModelId::new("claude").ok_or("model")?,
            ceiling: Some(MoneyUsd::new(0.25)?),
        };
        let value = encode_started(&started);
        assert_eq!(value["ceilingUsd"], json!(0.25));
        assert_eq!(decode_started(&value)?, started);
        let unpriced = RefreshStarted {
            ceiling: None,
            ..started.clone()
        };
        let unpriced_value = encode_started(&unpriced);
        assert!(unpriced_value["ceilingUsd"].is_null());
        assert_eq!(decode_started(&unpriced_value)?, unpriced);
        let mut missing_ceiling = value.clone();
        missing_ceiling
            .as_object_mut()
            .ok_or("object")?
            .remove("ceilingUsd");
        assert!(decode_started(&missing_ceiling).is_err());
        for (field, bad) in [
            ("attempt", json!("")),
            ("model", Value::Null),
            ("ceilingUsd", json!(-1)),
            ("ceilingUsd", json!("0.25")),
            ("extra", json!(1)),
        ] {
            let mut value = value.clone();
            value[field] = bad;
            assert!(decode_started(&value).is_err(), "{field}");
        }

        let count = UsageField::reported(TokenCount::new(7)?);
        let absent = || UsageField::ABSENT;
        let observed = |attempt| {
            let usage = AttemptUsage::observed(
                count.clone(),
                absent(),
                count.clone(),
                absent(),
                absent(),
                absent(),
                absent(),
                UsageObservationPhase::Terminal,
            );
            Some(UsageObservedFact::new(attempt, usage))
        };
        for usage in [None, observed(attempt.clone())] {
            let ended = RefreshEnded {
                attempt: attempt.clone(),
                usage,
            };
            assert_eq!(decode_ended(&encode_ended(&ended))?, ended);
        }
        let foreign = RefreshEnded {
            attempt,
            usage: observed(PhysicalAttemptId::new("pat_other").ok_or("attempt")?),
        };
        assert!(decode_ended(&encode_ended(&foreign)).is_err());
        assert!(decode_ended(&json!({"attempt":"pat_refresh"})).is_err());
        Ok(())
    }
}
