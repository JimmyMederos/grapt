//! Catalog frontmatter values: a field of a YAML mapping, and the JSON value a
//! YAML document stands for. Native and installed catalogs read both.

use serde_json::{json, Value};
use yaml_rust2::Yaml;

/// The value of `key` when `value` is a mapping that holds it.
pub fn yaml_field<'a>(value: &'a Yaml, key: &str) -> Option<&'a Yaml> {
    value.as_hash()?.get(&Yaml::String(key.to_owned()))
}

/// Why a frontmatter value has no JSON form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum YamlValueError {
    #[error("catalog YAML number is not finite JSON")]
    NonFiniteNumber,
    #[error("catalog YAML mapping key is not a string")]
    NonStringKey,
    #[error("catalog YAML contains an unsupported value")]
    Unsupported,
}

/// The JSON form of a frontmatter value; aliases and unparsed values refuse.
pub fn yaml_json(value: &Yaml) -> Result<Value, YamlValueError> {
    match value {
        Yaml::Null => Ok(Value::Null),
        Yaml::Boolean(value) => Ok(Value::Bool(*value)),
        Yaml::String(value) => Ok(Value::String(value.clone())),
        Yaml::Integer(value) => Ok(json!(value)),
        Yaml::Real(value) => {
            serde_json::from_str(value).map_err(|_| YamlValueError::NonFiniteNumber)
        }
        Yaml::Array(values) => values
            .iter()
            .map(yaml_json)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Yaml::Hash(entries) => entries
            .iter()
            .map(|(key, value)| {
                let key = key.as_str().ok_or(YamlValueError::NonStringKey)?;
                Ok((key.to_owned(), yaml_json(value)?))
            })
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(Value::Object),
        Yaml::Alias(_) | Yaml::BadValue => Err(YamlValueError::Unsupported),
    }
}
