//! Typed refusals at the MCP boundary for the store's form projection.
use serde_json::Value;

// Each store diagnostic defines both the variant's dispatch and its display.
macro_rules! form_schema_errors {
    (
        $($variant:ident => $message:literal),+ ;
        $($keyword:ident => $prefix:literal),+ $(,)?
    ) => {
        #[derive(Debug, PartialEq, Eq, thiserror::Error)]
        pub enum FormSchemaError {
            $(
                #[error($message)]
                $variant,
            )+
            $(
                #[error("{prefix}{name}", prefix = $prefix)]
                $keyword { name: String },
            )+
            /// Diagnostic from validation of the projected store fields.
            #[error("{0}")]
            ProjectedFields(String),
        }

        impl FormSchemaError {
            fn from_projection(message: String) -> Self {
                $(
                    if let Some(name) = message.strip_prefix($prefix) {
                        return Self::$keyword { name: name.to_owned() };
                    }
                )+
                match message.as_str() {
                    $($message => Self::$variant,)+
                    _ => Self::ProjectedFields(message),
                }
            }
        }
    };
}

form_schema_errors! {
    UnsupportedMode => "this elicitation requires an unsupported mode",
    MissingSchema => "elicitation schema absent",
    SchemaType => "elicitation schema must be an object",
    SchemaObject => "elicitation schema",
    MissingProperties => "elicitation properties absent",
    FieldBound => "elicitation field bound exceeded",
    RequiredFields => "elicitation required fields",
    UnknownRequiredField => "unknown required field",
    RepeatedRequiredField => "repeated required field",
    FieldIdentity => "elicitation field identity",
    UnsupportedFieldType => "unsupported elicitation field type",
    PropertyObject => "elicitation property",
    ArrayItems => "elicitation array items",
    UnsupportedArrayItems => "unsupported elicitation array item semantics",
    SelectionType => "elicitation selection must contain strings",
    EnumType => "elicitation enum must contain strings",
    LabelsWithoutEnum => "elicitation labels without enum",
    EnumBound => "elicitation enum bound",
    EnumLabels => "elicitation enum labels",
    EnumValue => "elicitation enum value",
    EnumLabel => "elicitation enum label",
    SelectionSchema => "elicitation selection schema",
    SelectionBound => "elicitation selection bound",
    SelectionOptionSets => "elicitation selection must declare exactly one option set",
    SelectionOption => "elicitation selection option",
    UnsupportedSelectionOption => "unsupported elicitation selection option semantics",
    SelectionValue => "elicitation selection value",
    SelectionLabel => "elicitation selection label";
    UnsupportedSchemaKeyword => "unsupported elicitation schema keyword: ",
    UnsupportedFieldKeyword => "unsupported elicitation field keyword: ",
}

/// Project an MCP request schema into the store's form fields.
pub fn form_fields(params: &Value) -> Result<Value, FormSchemaError> {
    grapt_store::form::elicitation::fields(params).map_err(FormSchemaError::from_projection)
}
