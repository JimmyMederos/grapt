//! MCP form schemas projected into the existing form vocabulary.
use serde_json::{json, Map, Value};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum FormSchemaError {
    #[error("this elicitation requires an unsupported mode")]
    UnsupportedMode,
    #[error("elicitation schema absent")]
    MissingSchema,
    #[error("elicitation schema must be an object")]
    SchemaType,
    #[error("elicitation properties absent")]
    MissingProperties,
    #[error("elicitation field bound exceeded")]
    FieldBound,
    #[error("elicitation required fields")]
    RequiredFields,
    #[error("unknown required field")]
    UnknownRequiredField,
    #[error("repeated required field")]
    RepeatedRequiredField,
    #[error("elicitation field identity")]
    FieldIdentity,
    #[error("unsupported elicitation field type")]
    UnsupportedFieldType,
    #[error("elicitation field keyword does not fit its field: {name}")]
    FieldValue { name: &'static str },
    #[error("elicitation array items")]
    ArrayItems,
    #[error("unsupported elicitation array item semantics")]
    UnsupportedArrayItems,
    #[error("elicitation selection must contain strings")]
    SelectionType,
    #[error("elicitation enum must contain strings")]
    EnumType,
    #[error("elicitation labels without enum")]
    LabelsWithoutEnum,
    #[error("elicitation enum bound")]
    EnumBound,
    #[error("elicitation enum labels")]
    EnumLabels,
    #[error("elicitation enum value")]
    EnumValue,
    #[error("elicitation enum label")]
    EnumLabel,
    #[error("elicitation selection bound")]
    SelectionBound,
    #[error("elicitation selection must declare exactly one option set")]
    SelectionOptionSets,
    #[error("elicitation selection option")]
    SelectionOption,
    #[error("unsupported elicitation selection option semantics")]
    UnsupportedSelectionOption,
    #[error("elicitation selection value")]
    SelectionValue,
    #[error("elicitation selection label")]
    SelectionLabel,
    #[error("unsupported elicitation schema keyword: {name}")]
    UnsupportedSchemaKeyword { name: String },
    #[error("unsupported elicitation field keyword: {name}")]
    UnsupportedFieldKeyword { name: String },
}

/// Accept bounded primitive fields, refusing unsupported schema semantics.
pub fn fields(params: &Value) -> Result<Value, FormSchemaError> {
    if params.get("mode").is_some_and(|mode| mode != "form") {
        return Err(FormSchemaError::UnsupportedMode);
    }
    let schema = params
        .get("requestedSchema")
        .ok_or(FormSchemaError::MissingSchema)?
        .as_object()
        .filter(|schema| schema.get("type").is_some_and(|kind| kind == "object"))
        .ok_or(FormSchemaError::SchemaType)?;
    for name in schema.keys() {
        if !["type", "properties", "required", "title", "description"].contains(&name.as_str()) {
            return Err(FormSchemaError::UnsupportedSchemaKeyword { name: name.clone() });
        }
    }
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or(FormSchemaError::MissingProperties)?;
    if properties.len() > 64 {
        return Err(FormSchemaError::FieldBound);
    }
    let required = match schema.get("required") {
        None => Vec::new(),
        Some(value) => {
            let rows = value
                .as_array()
                .filter(|rows| rows.len() <= 64)
                .ok_or(FormSchemaError::RequiredFields)?;
            let mut keys = Vec::new();
            for row in rows {
                let key = row
                    .as_str()
                    .filter(|key| properties.contains_key(*key))
                    .ok_or(FormSchemaError::UnknownRequiredField)?;
                if keys.contains(&key) {
                    return Err(FormSchemaError::RepeatedRequiredField);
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
    Ok(Value::Array(fields))
}

fn project_field(key: &str, property: &Value, required: bool) -> Result<Value, FormSchemaError> {
    if key.is_empty() || key.len() > 256 {
        return Err(FormSchemaError::FieldIdentity);
    }
    let property = property
        .as_object()
        .ok_or(FormSchemaError::UnsupportedFieldType)?;
    let kind = property
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| matches!(*kind, "string" | "boolean" | "number" | "integer" | "array"))
        .ok_or(FormSchemaError::UnsupportedFieldType)?;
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
            // A form with any other value could be stored but never read back.
            if !field_value_fits(name, kind, value) {
                return Err(FormSchemaError::FieldValue { name });
            }
            field[name] = value.clone();
        }
    }
    // Unknown validation keywords cannot silently become weaker validation.
    for name in property.keys() {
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
            return Err(FormSchemaError::UnsupportedFieldKeyword { name: name.clone() });
        }
    }
    if kind == "array" {
        let items = property
            .get("items")
            .and_then(Value::as_object)
            .ok_or(FormSchemaError::ArrayItems)?;
        if items.get("type").is_some_and(|kind| kind != "string")
            || items
                .keys()
                .any(|key| !["type", "enum", "anyOf"].contains(&key.as_str()))
        {
            return Err(FormSchemaError::UnsupportedArrayItems);
        }
        field["type"] = json!("multiselect");
        field["options"] = selection_options(items, "anyOf")?;
        field["custom"] = json!(false);
        return Ok(field);
    }
    if property.contains_key("oneOf") {
        if kind != "string" {
            return Err(FormSchemaError::SelectionType);
        }
        field["options"] = selection_options(property, "oneOf")?;
        field["custom"] = json!(false);
    } else if let Some(options) = property.get("enum") {
        if kind != "string" {
            return Err(FormSchemaError::EnumType);
        }
        let mapped = named_enum_options(property, options)?;
        field["options"] = json!(mapped);
        field["custom"] = json!(false);
    } else if property.contains_key("enumNames") {
        return Err(FormSchemaError::LabelsWithoutEnum);
    }
    Ok(field)
}

/// Whether a field of `kind` can hold `value` under the keyword `name`.
fn field_value_fits(name: &str, kind: &str, value: &Value) -> bool {
    match (name, kind) {
        ("title" | "description", _) | ("default", "string") => value.is_string(),
        ("minLength" | "maxLength", "string") | ("minItems" | "maxItems", "array") => {
            value.is_u64()
        }
        ("minimum" | "maximum" | "default", "number" | "integer") => value.is_number(),
        ("default", "boolean") => value.is_boolean(),
        ("default", "array") => value
            .as_array()
            .is_some_and(|rows| rows.iter().all(Value::is_string)),
        ("format", "string") => value
            .as_str()
            .is_some_and(|format| ["email", "uri", "date", "date-time"].contains(&format)),
        _ => false,
    }
}

fn named_enum_options(
    property: &Map<String, Value>,
    options: &Value,
) -> Result<Vec<Value>, FormSchemaError> {
    let options = options
        .as_array()
        .filter(|options| !options.is_empty() && options.len() <= 128)
        .ok_or(FormSchemaError::EnumBound)?;
    let names = property
        .get("enumNames")
        .map(|value| {
            value
                .as_array()
                .filter(|names| names.len() == options.len())
                .ok_or(FormSchemaError::EnumLabels)
        })
        .transpose()?;
    let mut mapped = Vec::with_capacity(options.len());
    for (index, option) in options.iter().enumerate() {
        let option = option.as_str().ok_or(FormSchemaError::EnumValue)?;
        let label = match names {
            None => option,
            Some(names) => names[index].as_str().ok_or(FormSchemaError::EnumLabel)?,
        };
        mapped.push(json!({"value":option,"label":label}));
    }
    Ok(mapped)
}

fn selection_options(
    schema: &Map<String, Value>,
    alternatives: &str,
) -> Result<Value, FormSchemaError> {
    let (rows, alternatives_used) = match (schema.get("enum"), schema.get(alternatives)) {
        (Some(rows), None) => (rows, false),
        (None, Some(rows)) => (rows, true),
        (None, None) | (Some(_), Some(_)) => return Err(FormSchemaError::SelectionOptionSets),
    };
    let rows = rows
        .as_array()
        .filter(|rows| !rows.is_empty() && rows.len() <= 128)
        .ok_or(FormSchemaError::SelectionBound)?;
    let mut options = Vec::with_capacity(rows.len());
    for row in rows {
        let (value, label) = if alternatives_used {
            let object = row.as_object().ok_or(FormSchemaError::SelectionOption)?;
            if object
                .keys()
                .any(|key| !["const", "title"].contains(&key.as_str()))
            {
                return Err(FormSchemaError::UnsupportedSelectionOption);
            }
            let value = row["const"]
                .as_str()
                .ok_or(FormSchemaError::SelectionValue)?;
            let label = row["title"]
                .as_str()
                .ok_or(FormSchemaError::SelectionLabel)?;
            (value, label)
        } else {
            let value = row.as_str().ok_or(FormSchemaError::SelectionValue)?;
            (value, value)
        };
        options.push(json!({"value":value,"label":label}));
    }
    Ok(json!(options))
}
