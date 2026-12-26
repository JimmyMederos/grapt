//! Structural JSON checks shared by the versioned session codecs.
//! The caller chooses when (and whether) to reject unknown fields.

use serde_json::{Map, Value};

pub(super) enum FieldError {
    NotAnObject(&'static str),
    Missing(&'static str, String),
    Null(&'static str, String),
    Invalid(&'static str, String, &'static str),
    Unknown(&'static str, String),
}

// Keep each codec's public error vocabulary and Display implementation independent.
macro_rules! field_errors {
    ($error:ty) => {
        impl From<$crate::event::fields::FieldError> for $error {
            fn from(error: $crate::event::fields::FieldError) -> Self {
                use $crate::event::fields::FieldError;
                match error {
                    FieldError::NotAnObject(at) => Self::NotAnObject { at },
                    FieldError::Missing(at, field) => Self::MissingField { at, field },
                    FieldError::Null(at, field) => Self::NullField { at, field },
                    FieldError::Invalid(at, field, expected) => Self::InvalidField {
                        at,
                        field,
                        expected,
                    },
                    FieldError::Unknown(at, field) => Self::UnknownField { at, field },
                }
            }
        }
    };
}
pub(super) use field_errors;

pub(super) fn object<'a>(
    value: &'a Value,
    at: &'static str,
) -> Result<&'a Map<String, Value>, FieldError> {
    value.as_object().ok_or(FieldError::NotAnObject(at))
}

pub(super) fn require<'a>(
    object: &'a Map<String, Value>,
    at: &'static str,
    field: &str,
) -> Result<&'a Value, FieldError> {
    match object.get(field) {
        None => Err(FieldError::Missing(at, field.to_owned())),
        Some(Value::Null) => Err(FieldError::Null(at, field.to_owned())),
        Some(value) => Ok(value),
    }
}

pub(super) fn required_str<'a>(
    object: &'a Map<String, Value>,
    at: &'static str,
    field: &str,
) -> Result<&'a str, FieldError> {
    require(object, at, field)?
        .as_str()
        .ok_or_else(|| FieldError::Invalid(at, field.to_owned(), "a string"))
}

pub(super) fn required_u64(
    object: &Map<String, Value>,
    at: &'static str,
    field: &str,
) -> Result<u64, FieldError> {
    require(object, at, field)?
        .as_u64()
        .ok_or_else(|| FieldError::Invalid(at, field.to_owned(), "a non-negative integer"))
}

pub(super) fn reject_unknown(
    object: &Map<String, Value>,
    at: &'static str,
    known: &[&str],
) -> Result<(), FieldError> {
    match object.keys().find(|key| !known.contains(&key.as_str())) {
        Some(field) => Err(FieldError::Unknown(at, field.clone())),
        None => Ok(()),
    }
}
