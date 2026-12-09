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
        let schema = decode(bytes, maximum_bytes).map_err(SchemaError)?;
        let mut expansion = Expansion {
            root: &schema,
            nodes: 0,
            patterns: 0,
            refs: Vec::new(),
        };
        expansion.schema(&schema, 0).map_err(SchemaError)?;
        let expanded_nodes = expansion.nodes;
        let validator = compile_offline(&schema)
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
        let input = decode(bytes, maximum_bytes).map_err(SchemaError)?;
        let input_nodes = count(&input, 0, &mut 0).map_err(SchemaError)?;
        // Covers pairwise comparisons (uniqueItems) as well as schema branches.
        if self
            .expanded_nodes
            .saturating_mul(input_nodes)
            .saturating_mul(input_nodes)
            > WORK
        {
            return Err(SchemaError("schema validation work bound exceeded"));
        }
        if self.validator.is_valid(&input) {
            Ok(input)
        } else {
            Err(SchemaError("JSON does not match the schema"))
        }
    }
}

/// Compile a schema whose caller already enforces its own structure and work
/// limits. Reference retrieval is offline and regex compilation is bounded.
pub fn compile_offline(
    schema: &Value,
) -> Result<jsonschema::Validator, jsonschema::ValidationError<'static>> {
    jsonschema::options()
        .offline()
        .with_pattern_options(
            jsonschema::PatternOptions::regex()
                .size_limit(REGEX_BYTES)
                .dfa_size_limit(REGEX_BYTES),
        )
        .build(schema)
}

fn decode(bytes: &[u8], maximum_bytes: usize) -> Result<Value, &'static str> {
    if bytes.len() > maximum_bytes {
        return Err("schema/input byte bound exceeded");
    }
    let limits = crate::DecodeLimits::new(maximum_bytes, DEPTH)
        .map_err(|_| "schema decode limits invalid")?;
    let value = crate::decode_json(bytes, limits).map_err(|_| "schema/input JSON invalid")?;
    count(&value, 0, &mut 0)?;
    Ok(value)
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

struct Expansion<'a> {
    root: &'a Value,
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
            match key.as_str() {
                "$schema" => {
                    let dialect = child.as_str().ok_or("schema dialect invalid")?;
                    if ![
                        "https://json-schema.org/draft/2020-12/schema",
                        "https://json-schema.org/draft/2019-09/schema",
                        "http://json-schema.org/draft-07/schema#",
                        "http://json-schema.org/draft-06/schema#",
                        "http://json-schema.org/draft-04/schema#",
                    ]
                    .contains(&dialect)
                    {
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
                | "minContains" | "maxContains" | "minProperties" | "maxProperties" | "title"
                | "description" | "default" | "examples" | "$comment" | "readOnly"
                | "writeOnly" | "deprecated" => {}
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
