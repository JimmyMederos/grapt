//! Project active answers in field order; hidden drafts never become conditions.
use crate::forms::{FormError, MAX_FIELDS};
use grapt_client::wire::{FormRow, FormValue};
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) fn project(
    row: &FormRow,
    values: &BTreeMap<String, FormValue>,
) -> Result<(Vec<usize>, BTreeMap<String, FormValue>), FormError> {
    if row.fields.len() > MAX_FIELDS {
        return Err(FormError::TooManyFields);
    }
    let mut visible = Vec::new();
    let mut active = BTreeMap::<String, FormValue>::new();
    for (index, field) in row.fields.iter().enumerate() {
        let mut shown = true;
        if let Some(conditions) = field.attributes.get("when") {
            let conditions = conditions
                .as_array()
                .filter(|conditions| conditions.len() <= MAX_FIELDS)
                .ok_or(FormError::UnsupportedConditions)?;
            for condition in conditions {
                let key = condition["key"]
                    .as_str()
                    .ok_or(FormError::UnsupportedConditionKey)?;
                if !row.fields[..index].iter().any(|earlier| earlier.key == key) {
                    return Err(FormError::ConditionNotEarlier);
                }
                let expected = condition
                    .get("value")
                    .ok_or(FormError::UnsupportedConditionValue)?;
                let operation = condition["op"]
                    .as_str()
                    .ok_or(FormError::UnsupportedConditionOperator)?;
                if !matches!(operation, "eq" | "neq")
                    || !(expected.is_string() || expected.is_boolean() || expected.is_number())
                    || condition.as_object().is_none_or(|object| object.len() != 3)
                {
                    return Err(FormError::UnsupportedCondition);
                }
                let matched = active.get(key).is_some_and(|value| {
                    let value = value.to_json();
                    let hit = match &value {
                        Value::Array(items) => items.contains(expected),
                        _ => value == *expected,
                    };
                    if operation == "eq" {
                        hit
                    } else {
                        !hit
                    }
                });
                shown &= matched;
            }
        }
        if shown {
            visible.push(index);
            if let Some(value) = values.get(&field.key) {
                active.insert(field.key.clone(), value.clone());
            }
        }
    }
    Ok((visible, active))
}
