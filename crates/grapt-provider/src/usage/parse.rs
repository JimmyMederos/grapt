//! Wire-field extraction, partition derivation, and merge validation for usage normalization.

use grapt_types::usage::{UsageDerivation, UsageField};
use grapt_types::TokenCount;
use serde_json::{Map, Value};

use super::{UsageNormalizationError, UsageNormalizationReason, UsageRoute, UsageWireField};

/// Validate optional Anthropic `cache_creation` 5m/1h counters against the
/// total `cache_creation_input_tokens`. Any inconsistency degrades cleanly to
/// `(ABSENT, ABSENT)` instead of discarding the turn's input/output totals.
pub(super) fn sanitize_cache_write_breakdown(
    total_write: &UsageField,
    write_5m: UsageField,
    write_1h: UsageField,
) -> (UsageField, UsageField) {
    if write_5m.is_absent() && write_1h.is_absent() {
        return (UsageField::ABSENT, UsageField::ABSENT);
    }
    let sum = match (write_5m.count(), write_1h.count()) {
        (Some(w5), Some(w1)) => match w5.checked_add(w1) {
            Ok(sum) => sum,
            Err(_) => return (UsageField::ABSENT, UsageField::ABSENT),
        },
        (Some(w), None) | (None, Some(w)) => w,
        (None, None) => return (UsageField::ABSENT, UsageField::ABSENT),
    };
    if let Some(total) = total_write.count() {
        if sum.value() > total.value() {
            return (UsageField::ABSENT, UsageField::ABSENT);
        }
        if write_5m.count().is_some() && write_1h.count().is_some() && sum.value() != total.value()
        {
            return (UsageField::ABSENT, UsageField::ABSENT);
        }
    }
    (write_5m, write_1h)
}

pub(super) fn optional_object<'a>(
    value: &'a Value,
    key: &str,
    route: UsageRoute,
    field: UsageWireField,
) -> Result<Option<&'a Map<String, Value>>, UsageNormalizationError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(object)) => Ok(Some(object)),
        Some(_) => Err(error(route, field, UsageNormalizationReason::WrongType)),
    }
}

pub(super) fn optional_object_from_map<'a>(
    value: &'a Map<String, Value>,
    key: &str,
    route: UsageRoute,
    field: UsageWireField,
) -> Result<Option<&'a Map<String, Value>>, UsageNormalizationError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(object)) => Ok(Some(object)),
        Some(_) => Err(error(route, field, UsageNormalizationReason::WrongType)),
    }
}

pub(super) fn optional_nested_reported(
    object: Option<&Map<String, Value>>,
    key: &str,
    route: UsageRoute,
    field: UsageWireField,
) -> Result<UsageField, UsageNormalizationError> {
    match object {
        Some(object) => optional_reported(object, key, route, field),
        None => Ok(UsageField::ABSENT),
    }
}

pub(super) fn optional_reported(
    object: &Map<String, Value>,
    key: &str,
    route: UsageRoute,
    field: UsageWireField,
) -> Result<UsageField, UsageNormalizationError> {
    let Some(value) = object.get(key) else {
        return Ok(UsageField::ABSENT);
    };
    if value.is_null() {
        return Ok(UsageField::ABSENT);
    }
    let raw = value
        .as_u64()
        .ok_or_else(|| error(route, field, UsageNormalizationReason::WrongType))?;
    let count = TokenCount::new(raw)
        .map_err(|source| error(route, field, UsageNormalizationReason::OutOfRange(source)))?;
    Ok(UsageField::reported(count))
}

pub(super) fn derive_fresh(
    input_total: &UsageField,
    cache_read: &UsageField,
    cache_write: &UsageField,
    route: UsageRoute,
) -> Result<UsageField, UsageNormalizationError> {
    let (Some(total), Some(read), Some(write)) =
        (input_total.count(), cache_read.count(), cache_write.count())
    else {
        return Ok(UsageField::ABSENT);
    };
    let used = read.checked_add(write).map_err(|source| {
        error(
            route,
            UsageWireField::InputFresh,
            UsageNormalizationReason::OutOfRange(source),
        )
    })?;
    let raw = total.value().checked_sub(used.value()).ok_or_else(|| {
        error(
            route,
            UsageWireField::InputFresh,
            UsageNormalizationReason::PartitionExceedsTotal,
        )
    })?;
    let fresh = TokenCount::new(raw).map_err(|source| {
        error(
            route,
            UsageWireField::InputFresh,
            UsageNormalizationReason::OutOfRange(source),
        )
    })?;
    Ok(UsageField::derived(
        fresh,
        UsageDerivation::FreshFromInclusiveInput,
    ))
}

pub(super) fn derive_inclusive(
    fresh: &UsageField,
    cache_read: &UsageField,
    cache_write: &UsageField,
    route: UsageRoute,
) -> Result<UsageField, UsageNormalizationError> {
    let (Some(fresh), Some(read), Some(write)) =
        (fresh.count(), cache_read.count(), cache_write.count())
    else {
        return Ok(UsageField::ABSENT);
    };
    let total = fresh
        .checked_add(read)
        .and_then(|value| value.checked_add(write))
        .map_err(|source| {
            error(
                route,
                UsageWireField::InputTotal,
                UsageNormalizationReason::OutOfRange(source),
            )
        })?;
    Ok(UsageField::derived(
        total,
        UsageDerivation::InclusiveInputFromPartition,
    ))
}

pub(super) fn validate_total(
    input: &UsageField,
    output: &UsageField,
    total: &UsageField,
    route: UsageRoute,
) -> Result<(), UsageNormalizationError> {
    let (Some(input), Some(output), Some(total)) = (input.count(), output.count(), total.count())
    else {
        return Ok(());
    };
    let expected = input.checked_add(output).map_err(|source| {
        error(
            route,
            UsageWireField::Total,
            UsageNormalizationReason::OutOfRange(source),
        )
    })?;
    if expected != total {
        return Err(error(
            route,
            UsageWireField::Total,
            UsageNormalizationReason::ReportedTotalMismatch,
        ));
    }
    Ok(())
}

pub(super) fn merge_field(
    earlier: &UsageField,
    later: &UsageField,
    route: UsageRoute,
    field: UsageWireField,
) -> Result<UsageField, UsageNormalizationError> {
    match (earlier.measurement(), later.measurement()) {
        (None, None) => Ok(UsageField::ABSENT),
        (Some(_), None) => Ok(earlier.clone()),
        (None, Some(_)) => Ok(later.clone()),
        (Some(first), Some(second))
            if first == second
                || (route == UsageRoute::AnthropicMessages && second.count() >= first.count()) =>
        {
            Ok(later.clone())
        }
        (Some(_), Some(_)) => Err(error(
            route,
            field,
            UsageNormalizationReason::ConflictingFrames,
        )),
    }
}

pub(super) fn error(
    route: UsageRoute,
    field: UsageWireField,
    reason: UsageNormalizationReason,
) -> UsageNormalizationError {
    UsageNormalizationError {
        route,
        field,
        reason,
    }
}
