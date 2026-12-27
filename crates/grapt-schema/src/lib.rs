//! Domain-neutral strict JSON decoding and the ratified wire-presence
//! vocabulary for Grapt schema owners.
//!
//! [`decode_json`] rejects oversized or over-nested input before invoking
//! serde, retains a bounded structured target path, and deliberately discards
//! serde's raw error text so rejected values do not enter logs.
//!
//! [`Required`], [`Optional`], [`Nullable`] and [`OptionalNullable`] are the
//! four ratified field categories. They hold presence privately and admit
//! domain values only through their own constructors. None implements
//! [`Default`], so the ratified prohibition on `serde(default)` is structural:
//! a container with an absent-capable field observes presence by walking its
//! wire map instead.
//!
//! This crate defines no product domain and performs no coercion, default-value
//! repair, JSONC parsing, configuration provenance, persistence, or I/O.

mod decode;
mod json_schema {
    //! Offline validation against bounded JSON Schemas.
    //! Static expansion and input work are bounded independently of regex limits.
    use serde_json::Value;

    const NODES: usize = 4096;
    const DEPTH: usize = 32;
    const WORK: usize = 1_048_576;
    const REGEX_BYTES: usize = 64 * 1024;
    const PATTERNS: usize = 16;

    /// Compile before admitting work, then validate a complete JSON document with
    /// the same offline reference, regex and input work bounds.
    #[derive(Debug)]
    pub struct JsonSchema {
        schema: Value,
        validator: jsonschema::Validator,
        schema_bytes: usize,
        expanded_nodes: usize,
    }

    #[derive(Debug)]
    pub struct SchemaError(&'static str);

    impl std::fmt::Display for SchemaError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.0)
        }
    }

    impl std::error::Error for SchemaError {}

    impl JsonSchema {
        pub fn compile(bytes: &[u8], maximum_bytes: usize) -> Result<Self, SchemaError> {
            let (schema, _) = decode_bounded(bytes, maximum_bytes).map_err(SchemaError)?;
            let draft = Draft::of(&schema).map_err(SchemaError)?;
            let mut expansion = Expansion {
                root: &schema,
                draft: Some(draft),
                nodes: 0,
                patterns: 0,
                refs: Vec::new(),
            };
            expansion.schema(&schema, 0).map_err(SchemaError)?;
            let expanded_nodes = expansion.nodes;
            let validator = offline_options()
                .with_draft(draft.validator())
                .build(&schema)
                .map_err(|_| SchemaError("schema is unsupported or invalid"))?;
            Ok(Self {
                schema,
                validator,
                schema_bytes: bytes.len(),
                expanded_nodes,
            })
        }

        pub fn document(&self) -> &Value {
            &self.schema
        }

        pub fn validate(&self, bytes: &[u8], maximum_bytes: usize) -> Result<Value, SchemaError> {
            if self.schema_bytes.saturating_mul(bytes.len()) > 16 * 1024 * 1024 {
                return Err(SchemaError("schema/input byte-work bound exceeded"));
            }
            let (input, input_nodes) = decode_bounded(bytes, maximum_bytes).map_err(SchemaError)?;
            check_validation_work(self.expanded_nodes, input_nodes).map_err(SchemaError)?;
            if self.validator.is_valid(&input) {
                Ok(input)
            } else {
                Err(SchemaError("JSON does not match the schema"))
            }
        }
    }

    /// Expanded-node and regex-pattern counts observed by a static schema walk.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SchemaMetrics {
        pub expanded_nodes: usize,
        pub patterns: usize,
    }

    /// Enforce the pairwise validation work bound between expanded schema nodes
    /// and decoded input nodes.
    pub fn check_validation_work(
        expanded_nodes: usize,
        input_nodes: usize,
    ) -> Result<(), &'static str> {
        // Covers pairwise comparisons (uniqueItems) as well as schema branches.
        if expanded_nodes
            .saturating_mul(input_nodes)
            .saturating_mul(input_nodes)
            > WORK
        {
            return Err("schema validation work bound exceeded");
        }
        Ok(())
    }

    /// Walk a parsed JSON Schema under the shared node, depth, `$ref`, keyword,
    /// and regex-pattern bounds without restricting keywords to a root dialect.
    pub fn inspect_schema_permissive(schema: &Value) -> Result<SchemaMetrics, &'static str> {
        let mut expansion = Expansion {
            root: schema,
            draft: None,
            nodes: 0,
            patterns: 0,
            refs: Vec::new(),
        };
        expansion.schema(schema, 0)?;
        Ok(SchemaMetrics {
            expanded_nodes: expansion.nodes,
            patterns: expansion.patterns,
        })
    }

    /// Compile a schema whose caller already enforces its own structure and work
    /// limits. Reference retrieval is offline and regex compilation is bounded.
    pub fn compile_offline(
        schema: &Value,
    ) -> Result<jsonschema::Validator, jsonschema::ValidationError<'static>> {
        offline_options().build(schema)
    }

    fn offline_options() -> jsonschema::ValidationOptions<'static> {
        jsonschema::options().offline().with_pattern_options(
            jsonschema::PatternOptions::regex()
                .size_limit(REGEX_BYTES)
                .dfa_size_limit(REGEX_BYTES),
        )
    }

    /// Decode a JSON document and count its AST nodes under the shared byte,
    /// nesting-depth, and node-count bounds.
    pub fn decode_bounded(
        bytes: &[u8],
        maximum_bytes: usize,
    ) -> Result<(Value, usize), &'static str> {
        if bytes.len() > maximum_bytes {
            return Err("schema/input byte bound exceeded");
        }
        let limits = crate::DecodeLimits::new(maximum_bytes, DEPTH)
            .map_err(|_| "schema decode limits invalid")?;
        let value = crate::decode_json(bytes, limits).map_err(|_| "schema/input JSON invalid")?;
        let nodes = count(&value, 0, &mut 0)?;
        Ok((value, nodes))
    }

    fn count(value: &Value, depth: usize, visited: &mut usize) -> Result<usize, &'static str> {
        if depth > DEPTH || *visited >= NODES {
            return Err("schema/input structure bound exceeded");
        }
        *visited += 1;
        match value {
            Value::Object(fields) => {
                for child in fields.values() {
                    count(child, depth + 1, visited)?;
                }
            }
            Value::Array(values) => {
                for child in values {
                    count(child, depth + 1, visited)?;
                }
            }
            _ => {}
        }
        Ok(*visited)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Draft {
        Four,
        Six,
        Seven,
        Nineteen,
        Twenty,
    }

    impl Draft {
        fn parse_uri(uri: &str) -> Option<Self> {
            match uri {
                "http://json-schema.org/draft-04/schema#" => Some(Self::Four),
                "http://json-schema.org/draft-06/schema#" => Some(Self::Six),
                "http://json-schema.org/draft-07/schema#" => Some(Self::Seven),
                "https://json-schema.org/draft/2019-09/schema" => Some(Self::Nineteen),
                "https://json-schema.org/draft/2020-12/schema" => Some(Self::Twenty),
                _ => None,
            }
        }

        fn of(schema: &Value) -> Result<Self, &'static str> {
            match schema.get("$schema") {
                None => Ok(Self::Twenty),
                Some(uri) => uri
                    .as_str()
                    .and_then(Self::parse_uri)
                    .ok_or("schema dialect unsupported"),
            }
        }

        fn validator(self) -> jsonschema::Draft {
            match self {
                Self::Four => jsonschema::Draft::Draft4,
                Self::Six => jsonschema::Draft::Draft6,
                Self::Seven => jsonschema::Draft::Draft7,
                Self::Nineteen => jsonschema::Draft::Draft201909,
                Self::Twenty => jsonschema::Draft::Draft202012,
            }
        }

        fn permits(self, key: &str, child: &Value) -> bool {
            match key {
                "const" | "contains" | "propertyNames" | "examples" => self >= Self::Six,
                "if" | "then" | "else" | "$comment" | "readOnly" | "writeOnly" => {
                    self >= Self::Seven
                }
                "$defs"
                | "dependentSchemas"
                | "dependentRequired"
                | "unevaluatedProperties"
                | "unevaluatedItems"
                | "minContains"
                | "maxContains"
                | "deprecated" => self >= Self::Nineteen,
                "prefixItems" => self == Self::Twenty,
                "additionalItems" => self < Self::Twenty,
                "items" if child.is_array() => self < Self::Twenty,
                _ => true,
            }
        }
    }

    struct Expansion<'a> {
        root: &'a Value,
        draft: Option<Draft>,
        nodes: usize,
        patterns: usize,
        refs: Vec<&'a str>,
    }

    impl<'a> Expansion<'a> {
        fn schema(&mut self, value: &'a Value, depth: usize) -> Result<(), &'static str> {
            if depth > DEPTH || self.nodes >= NODES {
                return Err("schema expansion bound exceeded");
            }
            self.nodes += 1;
            if value.is_boolean() {
                return Ok(());
            }
            let object = value
                .as_object()
                .ok_or("schema must be object or boolean")?;
            for (key, child) in object {
                if let Some(draft) = self.draft {
                    if !draft.permits(key, child) {
                        return Err("schema keyword is incompatible with its dialect");
                    }
                    if draft < Draft::Nineteen
                        && object.contains_key("$ref")
                        && !matches!(key.as_str(), "$schema" | "$ref" | "definitions")
                    {
                        return Err("this schema dialect ignores assertion siblings of $ref");
                    }
                }
                match key.as_str() {
                    "$schema" if self.draft.is_some() => {
                        if depth != 0 {
                            return Err("schema dialect may be declared only at the root");
                        }
                    }
                    "$schema" => {
                        let dialect = child.as_str().ok_or("schema dialect invalid")?;
                        if Draft::parse_uri(dialect).is_none() {
                            return Err("schema dialect unsupported");
                        }
                    }
                    "$ref" => {
                        let reference = child.as_str().ok_or("schema reference invalid")?;
                        let pointer = reference
                            .strip_prefix('#')
                            .ok_or("external schema reference refused")?;
                        if pointer.contains('%')
                            || (!pointer.is_empty() && !pointer.starts_with('/'))
                            || self.refs.contains(&reference)
                        {
                            return Err("cyclic or unsupported schema reference");
                        }
                        let target = self
                            .root
                            .pointer(pointer)
                            .ok_or("schema reference missing")?;
                        self.refs.push(reference);
                        self.schema(target, depth + 1)?;
                        self.refs.pop();
                    }
                    "$defs" | "definitions" | "properties" | "patternProperties"
                    | "dependentSchemas" => {
                        let children = child.as_object().ok_or("schema map invalid")?;
                        for nested in children.values() {
                            if key == "patternProperties" {
                                self.pattern()?;
                            }
                            self.schema(nested, depth + 1)?;
                        }
                    }
                    "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                        for nested in child.as_array().ok_or("schema array invalid")? {
                            self.schema(nested, depth + 1)?;
                        }
                    }
                    "items" if child.is_array() => {
                        for nested in child.as_array().ok_or("schema items invalid")? {
                            self.schema(nested, depth + 1)?;
                        }
                    }
                    "items"
                    | "additionalItems"
                    | "additionalProperties"
                    | "unevaluatedProperties"
                    | "unevaluatedItems"
                    | "contains"
                    | "propertyNames"
                    | "not"
                    | "if"
                    | "then"
                    | "else" => self.schema(child, depth + 1)?,
                    "pattern" => self.pattern()?,
                    // These assertions are implemented by jsonschema. Annotation
                    // values are data, not recursively interpreted schemas.
                    "type" | "enum" | "const" | "required" | "dependentRequired" | "minimum"
                    | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf"
                    | "minLength" | "maxLength" | "minItems" | "maxItems" | "uniqueItems"
                    | "minContains" | "maxContains" | "minProperties" | "maxProperties"
                    | "title" | "description" | "default" | "examples" | "$comment"
                    | "readOnly" | "writeOnly" | "deprecated" => {}
                    // No silent remote rebasing, dynamic recursion, format or
                    // content assertion omitted by validator configuration.
                    _ => return Err("unsupported schema keyword"),
                }
            }
            Ok(())
        }
        fn pattern(&mut self) -> Result<(), &'static str> {
            if self.patterns >= PATTERNS {
                return Err("schema pattern count exceeded");
            }
            self.patterns += 1;
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const BYTES: usize = 16 * 1024;

        #[test]
        fn rejects_keywords_ignored_by_the_declared_dialect(
        ) -> Result<(), Box<dyn std::error::Error>> {
            let legacy = br#"{"$schema":"http://json-schema.org/draft-07/schema#","prefixItems":[{"type":"integer"}]}"#;
            assert!(JsonSchema::compile(legacy, BYTES).is_err());
            let modern = JsonSchema::compile(br#"{"prefixItems":[{"type":"integer"}]}"#, BYTES)?;
            assert!(modern.validate(br#"[2]"#, BYTES).is_ok());
            assert!(modern.validate(br#"["bad"]"#, BYTES).is_err());
            Ok(())
        }

        #[test]
        fn refuses_external_cycles_and_excessive_depth() {
            let external = br#"{"$ref":"https://example.invalid/schema"}"#;
            let cyclic = br##"{"$ref":"#/$defs/loop","$defs":{"loop":{"$ref":"#/$defs/loop"}}}"##;
            assert!(JsonSchema::compile(external, BYTES).is_err());
            assert!(JsonSchema::compile(cyclic, BYTES).is_err());
            let deep = format!(
                "{}true{}",
                r#"{"not":"#.repeat(DEPTH + 1),
                "}".repeat(DEPTH + 1)
            );
            assert!(JsonSchema::compile(deep.as_bytes(), BYTES).is_err());
        }

        #[test]
        fn refuses_work_within_the_byte_and_node_limits() -> Result<(), Box<dyn std::error::Error>>
        {
            let schema = JsonSchema::compile(br#"{"type":"array","uniqueItems":true}"#, BYTES)?;
            let input = serde_json::to_vec(&vec![Value::Null; 1024])?;
            let failure = schema
                .validate(&input, BYTES)
                .err()
                .ok_or("work must be refused")?;
            assert_eq!(failure.to_string(), "schema validation work bound exceeded");
            Ok(())
        }
    }
}
mod presence;

pub use json_schema::{
    check_validation_work, compile_offline, decode_bounded, inspect_schema_permissive, JsonSchema,
    SchemaError, SchemaMetrics,
};

pub use decode::{
    decode_json, DecodeError, DecodeErrorKind, DecodeLimits, LimitError, NamedSegmentPolicy,
};
pub use presence::{
    deserialize_from_str, tri_state_ledger, Nullable, Optional, OptionalNullable, Required,
    TriStateEvidence,
};
