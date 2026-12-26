//! The argument vocabulary every tool's input is decoded through: bounded
//! integers and non-empty strings that refuse out-of-range input at decode,
//! and `tool_arguments!`, which derives one strict decoder and its provider
//! schema from a single field list so the two cannot disagree.

use grapt_provider::ToolDefinition;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

/// The widest integer bound an advertised schema may carry: 2^53 - 1, the
/// largest integer an IEEE 754 double represents exactly. Serving backends
/// reject requests advertising wider bounds, so every published bound is
/// capped here while the runtime decoders keep accepting the full u64 range.
pub(crate) const JSON_SAFE_INTEGER_MAX: u64 = 9_007_199_254_740_991;

pub(super) trait ProviderFieldSchema {
    fn provider_schema() -> serde_json::Value;
}

impl ProviderFieldSchema for String {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "string"})
    }
}

impl ProviderFieldSchema for u64 {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "integer", "minimum": 0,
            "maximum": JSON_SAFE_INTEGER_MAX})
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BoundedU64<const MIN: u64, const MAX: u64>(pub(super) u64);

impl<const MIN: u64, const MAX: u64> BoundedU64<MIN, MAX> {
    pub(super) const fn get(self) -> u64 {
        self.0
    }
}

impl<'de, const MIN: u64, const MAX: u64> Deserialize<'de> for BoundedU64<MIN, MAX> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = u64::deserialize(deserializer)?;
        if value < MIN || value > MAX {
            return Err(D::Error::custom(format_args!(
                "integer must be between {MIN} and {MAX} inclusive"
            )));
        }
        Ok(Self(value))
    }
}

impl<const MIN: u64, const MAX: u64> ProviderFieldSchema for BoundedU64<MIN, MAX> {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "integer", "minimum": MIN.min(JSON_SAFE_INTEGER_MAX),
            "maximum": MAX.min(JSON_SAFE_INTEGER_MAX)})
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NonEmptyString(pub(super) String);

impl NonEmptyString {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    pub(super) fn into_inner(self) -> String {
        self.0
    }
}

impl<'de> Deserialize<'de> for NonEmptyString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        if value.is_empty() {
            return Err(D::Error::custom("string must not be empty"));
        }
        Ok(Self(value))
    }
}

impl ProviderFieldSchema for NonEmptyString {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "string", "minLength": 1})
    }
}

pub(super) trait ToolArguments {
    const TOOL_NAME: &'static str;

    fn provider_schema() -> String;
}

pub(super) fn deserialize_present_non_null<'de, D, T>(
    deserializer: D,
) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

pub(super) fn flat_nullable_schema(mut schema: serde_json::Value) -> serde_json::Value {
    if let Some(object) = schema.as_object_mut() {
        if let Some(kind) = object.get("type").and_then(serde_json::Value::as_str) {
            object.insert("type".to_owned(), serde_json::json!([kind, "null"]));
        }
    }
    schema
}

macro_rules! tool_arguments {
    (
        $visibility:vis struct $name:ident => $tool_name:ident {
            $(required $required_field:ident: $required_type:ty,)*
            $(optional $optional_field:ident: $optional_type:ty,)*
            $(nullable $nullable_field:ident: $nullable_type:ty,)*
            $(flat_nullable $flat_nullable_field:ident: $flat_nullable_type:ty,)*
        }
    ) => {
        #[derive(Debug, Deserialize, PartialEq, Eq)]
        #[serde(deny_unknown_fields)]
        $visibility struct $name {
            $($visibility $required_field: $required_type,)*
            $(
                #[serde(default, deserialize_with = "deserialize_present_non_null")]
                $visibility $optional_field: Option<$optional_type>,
            )*
            $(
                #[serde(default)]
                $visibility $nullable_field: Option<$nullable_type>,
            )*
            $(
                #[serde(default)]
                $visibility $flat_nullable_field: Option<$flat_nullable_type>,
            )*
        }

        impl ToolArguments for $name {
            const TOOL_NAME: &'static str = $tool_name;

            fn provider_schema() -> String {
                let mut properties = serde_json::Map::new();
                $(
                    properties.insert(
                        stringify!($required_field).to_owned(),
                        <$required_type as ProviderFieldSchema>::provider_schema(),
                    );
                )*
                $(
                    properties.insert(
                        stringify!($optional_field).to_owned(),
                        <$optional_type as ProviderFieldSchema>::provider_schema(),
                    );
                )*
                $(
                    properties.insert(
                        stringify!($nullable_field).to_owned(),
                        serde_json::json!({"anyOf": [
                            <$nullable_type as ProviderFieldSchema>::provider_schema(),
                            {"type": "null"}
                        ]}),
                    );
                )*
                $(
                    properties.insert(
                        stringify!($flat_nullable_field).to_owned(),
                        $crate::tools::arguments::flat_nullable_schema(
                            <$flat_nullable_type as ProviderFieldSchema>::provider_schema(),
                        ),
                    );
                )*
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": properties,
                    "required": [$(stringify!($required_field)),*],
                })
                .to_string()
            }
        }
    };
}

/// One tool's provider definition, projected from the same argument type its
/// input is decoded through.
pub(super) fn tool_definition<T: ToolArguments>(description: &str) -> ToolDefinition {
    ToolDefinition {
        input_format: grapt_provider::ToolInputFormat::Json,
        name: T::TOOL_NAME.to_owned(),
        description: Some(description.to_owned()),
        input_schema: T::provider_schema(),
    }
}
