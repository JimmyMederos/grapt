//! MCP form schemas projected into the existing form vocabulary.
use serde_json::{json, Value};

#[derive(Debug, thiserror::Error)]
pub enum ElicitationSchemaError {
    #[error("this elicitation requires an unsupported mode")]
    UnsupportedMode,
    #[error("elicitation schema absent")]
    MissingSchema,
    #[error("elicitation schema must be an object")]
    WrongSchemaType,
    #[error("elicitation schema")]
    InvalidSchema,
    #[error("elicitation properties absent")]
    MissingProperties,
    #[error("elicitation field bound exceeded")]
    FieldBound,
    #[error("elicitation required fields")]
    InvalidRequiredFields,
    #[error("unknown required field")]
    UnknownRequiredField,
    #[error("repeated required field")]
    RepeatedRequiredField,
    #[error("elicitation field identity")]
    InvalidFieldIdentity,
    #[error("unsupported elicitation field type")]
    UnsupportedFieldType,
    #[error("elicitation property")]
    InvalidProperty,
    #[error("elicitation array items")]
    InvalidArrayItems,
    #[error("unsupported elicitation array item semantics")]
    UnsupportedArrayItems,
    #[error("elicitation selection must contain strings")]
    NonStringSelection,
    #[error("elicitation enum must contain strings")]
    NonStringEnum,
    #[error("elicitation labels without enum")]
    LabelsWithoutEnum,
    #[error("elicitation enum bound")]
    EnumBound,
    #[error("elicitation enum labels")]
    InvalidEnumLabels,
    #[error("elicitation enum value")]
    InvalidEnumValue,
    #[error("elicitation enum label")]
    InvalidEnumLabel,
    #[error("elicitation selection schema")]
    InvalidSelectionSchema,
    #[error("elicitation selection bound")]
    SelectionBound,
    #[error("elicitation selection must declare exactly one option set")]
    InvalidOptionSet,
    #[error("elicitation selection option")]
    InvalidSelectionOption,
    #[error("unsupported elicitation selection option semantics")]
    UnsupportedSelectionOption,
    #[error("elicitation selection value")]
    InvalidSelectionValue,
    #[error("elicitation selection label")]
    InvalidSelectionLabel,
    #[error("unsupported elicitation schema keyword: {name}")]
    UnsupportedSchemaKeyword { name: String },
    #[error("unsupported elicitation field keyword: {name}")]
    UnsupportedFieldKeyword { name: String },
    #[error("{0}")]
    InvalidProjectedFields(String),
}

impl From<ElicitationSchemaError> for String {
    fn from(error: ElicitationSchemaError) -> Self {
        error.to_string()
    }
}

/// Accept bounded primitive fields, refusing unsupported schema semantics.
pub fn fields(params: &Value) -> Result<Value, ElicitationSchemaError> {
    if params.get("mode").is_some_and(|mode| mode != "form") {
        return Err(ElicitationSchemaError::UnsupportedMode);
    }
    let schema = params
        .get("requestedSchema")
        .ok_or(ElicitationSchemaError::MissingSchema)?;
    if schema["type"] != "object" {
        return Err(ElicitationSchemaError::WrongSchemaType);
    }
    for name in schema
        .as_object()
        .ok_or(ElicitationSchemaError::InvalidSchema)?
        .keys()
    {
        if !["type", "properties", "required", "title", "description"].contains(&name.as_str()) {
            return Err(ElicitationSchemaError::UnsupportedSchemaKeyword { name: name.clone() });
        }
    }
    let properties = schema["properties"]
        .as_object()
        .ok_or(ElicitationSchemaError::MissingProperties)?;
    if properties.len() > 64 {
        return Err(ElicitationSchemaError::FieldBound);
    }
    let required = match schema.get("required") {
        None => Vec::new(),
        Some(value) => {
            let rows = value
                .as_array()
                .filter(|rows| rows.len() <= 64)
                .ok_or(ElicitationSchemaError::InvalidRequiredFields)?;
            let mut keys = Vec::new();
            for row in rows {
                let key = row
                    .as_str()
                    .filter(|key| properties.contains_key(*key))
                    .ok_or(ElicitationSchemaError::UnknownRequiredField)?;
                if keys.contains(&key) {
                    return Err(ElicitationSchemaError::RepeatedRequiredField);
                }
                keys.push(key);
            }
            keys
        }
    };
    let mut fields = Vec::with_capacity(properties.len());
    for (key, property) in properties {
        fields.push(project_field(
            key,
            property,
            required.contains(&key.as_str()),
        )?);
    }
    let value = json!(fields);
    if !properties.is_empty() {
        if let Some(error) = crate::form::answer::validate_fields(&value) {
            return Err(ElicitationSchemaError::InvalidProjectedFields(error));
        }
    }
    Ok(value)
}

fn project_field(
    key: &str,
    property: &Value,
    required: bool,
) -> Result<Value, ElicitationSchemaError> {
    if key.is_empty() || key.len() > 256 {
        return Err(ElicitationSchemaError::InvalidFieldIdentity);
    }
    let kind = property["type"]
        .as_str()
        .filter(|kind| matches!(*kind, "string" | "boolean" | "number" | "integer" | "array"))
        .ok_or(ElicitationSchemaError::UnsupportedFieldType)?;
    let mut field = json!({"key":key,"type":kind});
    if required {
        field["required"] = json!(true);
    }
    for name in [
        "title",
        "description",
        "default",
        "minimum",
        "maximum",
        "minLength",
        "maxLength",
        "format",
        "minItems",
        "maxItems",
    ] {
        if let Some(value) = property.get(name) {
            field[name] = value.clone();
        }
    }
    // Unknown validation keywords cannot silently become weaker validation.
    for name in property
        .as_object()
        .ok_or(ElicitationSchemaError::InvalidProperty)?
        .keys()
    {
        if ![
            "type",
            "title",
            "description",
            "default",
            "minimum",
            "maximum",
            "minLength",
            "maxLength",
            "format",
            "enum",
            "enumNames",
            "oneOf",
            "items",
            "minItems",
            "maxItems",
        ]
        .contains(&name.as_str())
        {
            return Err(ElicitationSchemaError::UnsupportedFieldKeyword { name: name.clone() });
        }
    }
    if kind == "array" {
        let items = property["items"]
            .as_object()
            .ok_or(ElicitationSchemaError::InvalidArrayItems)?;
        if items.get("type").is_some_and(|kind| kind != "string")
            || items
                .keys()
                .any(|key| !["type", "enum", "anyOf"].contains(&key.as_str()))
        {
            return Err(ElicitationSchemaError::UnsupportedArrayItems);
        }
        field["type"] = json!("multiselect");
        field["options"] = selection_options(&property["items"], "anyOf")?;
        field["custom"] = json!(false);
        return Ok(field);
    }
    if property.get("oneOf").is_some() {
        if kind != "string" {
            return Err(ElicitationSchemaError::NonStringSelection);
        }
        field["options"] = selection_options(property, "oneOf")?;
        field["custom"] = json!(false);
    } else if let Some(options) = property.get("enum") {
        if kind != "string" {
            return Err(ElicitationSchemaError::NonStringEnum);
        }
        let mapped = named_enum_options(property, options)?;
        field["options"] = json!(mapped);
        field["custom"] = json!(false);
    } else if property.get("enumNames").is_some() {
        return Err(ElicitationSchemaError::LabelsWithoutEnum);
    }
    Ok(field)
}

fn named_enum_options(
    property: &Value,
    options: &Value,
) -> Result<Vec<Value>, ElicitationSchemaError> {
    let options = options
        .as_array()
        .filter(|options| !options.is_empty() && options.len() <= 128)
        .ok_or(ElicitationSchemaError::EnumBound)?;
    let names = property
        .get("enumNames")
        .map(|value| {
            value
                .as_array()
                .filter(|names| names.len() == options.len())
                .ok_or(ElicitationSchemaError::InvalidEnumLabels)
        })
        .transpose()?;
    let mut mapped = Vec::with_capacity(options.len());
    for (index, option) in options.iter().enumerate() {
        let option = option
            .as_str()
            .ok_or(ElicitationSchemaError::InvalidEnumValue)?;
        let label = match names {
            None => option,
            Some(names) => names[index]
                .as_str()
                .ok_or(ElicitationSchemaError::InvalidEnumLabel)?,
        };
        mapped.push(json!({"value":option,"label":label}));
    }
    Ok(mapped)
}

fn selection_options(schema: &Value, alternatives: &str) -> Result<Value, ElicitationSchemaError> {
    let schema = schema
        .as_object()
        .ok_or(ElicitationSchemaError::InvalidSelectionSchema)?;
    let rows = match (schema.get("enum"), schema.get(alternatives)) {
        (Some(rows), None) | (None, Some(rows)) => rows
            .as_array()
            .filter(|rows| !rows.is_empty() && rows.len() <= 128)
            .ok_or(ElicitationSchemaError::SelectionBound)?,
        _ => return Err(ElicitationSchemaError::InvalidOptionSet),
    };
    let alternatives_used = schema.contains_key(alternatives);
    let mut options = Vec::with_capacity(rows.len());
    for row in rows {
        let (value, label) = if alternatives_used {
            let object = row
                .as_object()
                .ok_or(ElicitationSchemaError::InvalidSelectionOption)?;
            if object
                .keys()
                .any(|key| !["const", "title"].contains(&key.as_str()))
            {
                return Err(ElicitationSchemaError::UnsupportedSelectionOption);
            }
            let value = row["const"]
                .as_str()
                .ok_or(ElicitationSchemaError::InvalidSelectionValue)?;
            let label = row["title"]
                .as_str()
                .ok_or(ElicitationSchemaError::InvalidSelectionLabel)?;
            (value, label)
        } else {
            let value = row
                .as_str()
                .ok_or(ElicitationSchemaError::InvalidSelectionValue)?;
            (value, value)
        };
        options.push(json!({"value":value,"label":label}));
    }
    Ok(json!(options))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unsupported_schema_keyword_keeps_its_exact_diagnostic(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let data = json!({"requestedSchema":{"type":"object","properties":{},"minProperties":1}});
        let error = fields(&data)
            .err()
            .ok_or("unsupported keyword was admitted")?;
        assert!(
            matches!(&error, ElicitationSchemaError::UnsupportedSchemaKeyword { name } if name == "minProperties")
        );
        assert_eq!(
            error.to_string(),
            "unsupported elicitation schema keyword: minProperties"
        );
        assert!(std::error::Error::source(&error).is_none());
        Ok(())
    }

    #[test]
    fn nested_validation_is_refused_instead_of_silently_discarded() {
        for property in [
            json!({"type":"array","items":{"type":"string","enum":["a"],"pattern":"b"}}),
            json!({"type":"array","items":{"type":"integer","enum":["a"]}}),
            json!({"type":"string","oneOf":[{"const":"a","title":"A","minLength":2}]}),
        ] {
            assert!(fields(
                &json!({"requestedSchema":{"type":"object","properties":{"choice":property}}})
            )
            .is_err());
        }
        assert!(fields(
            &json!({"requestedSchema":{"type":"object","properties":{},"minProperties":1}})
        )
        .is_err());
    }

    #[test]
    fn selection_and_numeric_constraints_reach_the_existing_answer_validator(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fields = fields(&json!({"requestedSchema":{"type":"object","properties":{
            "age":{"type":"integer","minimum":18},
            "choice":{"type":"string","oneOf":[{"const":"a","title":"A"}]},
            "many":{"type":"array","items":{"type":"string","enum":["a","b"]},"minItems":1,"maxItems":2}
        },"required":["age","choice","many"]}}))?;
        assert!(crate::form::answer::validate_answer(
            &fields,
            &json!({"age":18,"choice":"a","many":["a"]})
        )
        .is_none());
        for invalid in [
            json!({"age":17,"choice":"a","many":["a"]}),
            json!({"age":18,"choice":"b","many":["a"]}),
            json!({"age":18,"choice":"a","many":[]}),
        ] {
            assert!(crate::form::answer::validate_answer(&fields, &invalid).is_some());
        }
        Ok(())
    }
}
