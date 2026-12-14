//! Catalog frontmatter values: a field of a YAML mapping, and the JSON value a
//! YAML document stands for. Native and installed catalogs read both.

use serde_json::{json, Value};
use yaml_rust2::Yaml;

/// The value of `key` when `value` is a mapping that holds it.
pub(crate) fn yaml_field<'a>(value: &'a Yaml, key: &str) -> Option<&'a Yaml> {
    value.as_hash()?.get(&Yaml::String(key.to_owned()))
}

/// The JSON form of a frontmatter value; aliases and unparsed values refuse.
pub(crate) fn yaml_json(value: &Yaml) -> Result<Value, String> {
    match value {
        Yaml::Null => Ok(Value::Null),
        Yaml::Boolean(value) => Ok(Value::Bool(*value)),
        Yaml::String(value) => Ok(Value::String(value.clone())),
        Yaml::Integer(value) => Ok(json!(value)),
        Yaml::Real(value) => serde_json::from_str(value)
            .map_err(|_| "catalog YAML number is not finite JSON".to_owned()),
        Yaml::Array(values) => values
            .iter()
            .map(yaml_json)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Yaml::Hash(entries) => entries
            .iter()
            .map(|(key, value)| {
                let key = key
                    .as_str()
                    .ok_or_else(|| "catalog YAML mapping key is not a string".to_owned())?;
                Ok((key.to_owned(), yaml_json(value)?))
            })
            .collect::<Result<serde_json::Map<_, _>, String>>()
            .map(Value::Object),
        Yaml::Alias(_) | Yaml::BadValue => {
            Err("catalog YAML contains an unsupported value".to_owned())
        }
    }
}
