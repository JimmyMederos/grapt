//! Offline validation of tool input against JSON Schema.
//! Static expansion and input work are bounded independently of regex limits.
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock, RwLock,
};

const NODES: usize = 4096;
const DEPTH: usize = 32;
const WORK: usize = 1_048_576;
const PATTERNS: usize = 16;
const CACHE_MAX_ENTRIES: usize = 256;
const CACHE_MAX_WEIGHT_BYTES: usize = 2 * 1024 * 1024;
const PATTERN_WEIGHT_BYTES: usize = 64 * 1024;

struct CompiledSchema {
    expanded_nodes: usize,
    validator: Box<dyn Fn(&Value) -> bool + Send + Sync>,
}

struct CacheEntry {
    compiled: Arc<CompiledSchema>,
    weight_bytes: usize,
    touched: AtomicBool,
}

struct SchemaCache {
    entries: HashMap<Arc<str>, CacheEntry>,
    order: VecDeque<Arc<str>>,
    total_weight_bytes: usize,
    max_entries: usize,
    max_weight_bytes: usize,
}

impl SchemaCache {
    fn new(max_entries: usize, max_weight_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_weight_bytes: 0,
            max_entries,
            max_weight_bytes,
        }
    }

    fn entry_weight(schema_len: usize, patterns: usize) -> usize {
        schema_len.saturating_add(patterns.saturating_mul(PATTERN_WEIGHT_BYTES))
    }

    fn get(&self, schema: &str) -> Option<Arc<CompiledSchema>> {
        let entry = self.entries.get(schema)?;
        entry.touched.store(true, Ordering::Relaxed);
        Some(Arc::clone(&entry.compiled))
    }

    fn insert(&mut self, schema: &str, patterns: usize, compiled: Arc<CompiledSchema>) {
        let weight_bytes = Self::entry_weight(schema.len(), patterns);
        if self.max_entries == 0 || weight_bytes > self.max_weight_bytes {
            return;
        }
        if let Some(existing) = self.entries.get(schema) {
            existing.touched.store(true, Ordering::Relaxed);
            return;
        }
        while self.entries.len() >= self.max_entries
            || self.total_weight_bytes.saturating_add(weight_bytes) > self.max_weight_bytes
        {
            if !self.evict_one() {
                break;
            }
        }
        let key: Arc<str> = Arc::from(schema);
        self.total_weight_bytes = self.total_weight_bytes.saturating_add(weight_bytes);
        self.order.push_back(Arc::clone(&key));
        self.entries.insert(
            key,
            CacheEntry {
                compiled,
                weight_bytes,
                touched: AtomicBool::new(false),
            },
        );
    }

    fn evict_one(&mut self) -> bool {
        let attempts = self.order.len().saturating_mul(2);
        for _ in 0..attempts {
            let Some(candidate) = self.order.pop_front() else {
                return false;
            };
            let keep = self
                .entries
                .get(&candidate)
                .is_some_and(|entry| entry.touched.swap(false, Ordering::Relaxed));
            if keep {
                self.order.push_back(candidate);
                continue;
            }
            if let Some(removed) = self.entries.remove(&candidate) {
                self.total_weight_bytes =
                    self.total_weight_bytes.saturating_sub(removed.weight_bytes);
                return true;
            }
        }
        false
    }
}

fn schema_cache() -> &'static RwLock<SchemaCache> {
    static CACHE: OnceLock<RwLock<SchemaCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(SchemaCache::new(CACHE_MAX_ENTRIES, CACHE_MAX_WEIGHT_BYTES)))
}

pub fn validate(schema: &str, input: &[u8]) -> Result<(), &'static str> {
    validate_with_cache(schema_cache(), schema, input)
}

fn validate_with_cache(
    cache: &RwLock<SchemaCache>,
    schema: &str,
    input: &[u8],
) -> Result<(), &'static str> {
    if schema.len().saturating_mul(input.len()) > 16 * 1024 * 1024 {
        return Err("schema/input byte-work bound exceeded");
    }
    if let Some(compiled) = cache.read().ok().and_then(|guard| guard.get(schema)) {
        let (input, input_nodes) = decode(input)?;
        return evaluate(&compiled, &input, input_nodes);
    }
    let (schema_value, _) = decode(schema.as_bytes())?;
    let (input, input_nodes) = decode(input)?;
    let mut expansion = Expansion {
        root: &schema_value,
        nodes: 0,
        patterns: 0,
        refs: Vec::new(),
    };
    expansion.schema(&schema_value, 0)?;
    check_work(expansion.nodes, input_nodes)?;
    let validator = grapt_schema::compile_offline(&schema_value)
        .map_err(|_| "tool schema is unsupported or invalid")?;
    let compiled = Arc::new(CompiledSchema {
        expanded_nodes: expansion.nodes,
        validator: Box::new(move |value| validator.is_valid(value)),
    });
    if let Ok(mut guard) = cache.write() {
        guard.insert(schema, expansion.patterns, Arc::clone(&compiled));
    }
    if (compiled.validator)(&input) {
        Ok(())
    } else {
        Err("arguments do not match the tool schema")
    }
}

fn check_work(expanded_nodes: usize, input_nodes: usize) -> Result<(), &'static str> {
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

fn evaluate(
    compiled: &CompiledSchema,
    input: &Value,
    input_nodes: usize,
) -> Result<(), &'static str> {
    check_work(compiled.expanded_nodes, input_nodes)?;
    if (compiled.validator)(input) {
        Ok(())
    } else {
        Err("arguments do not match the tool schema")
    }
}

fn decode(bytes: &[u8]) -> Result<(Value, usize), &'static str> {
    if bytes.len() > crate::codemode::ARGUMENT_BYTES {
        return Err("schema/input byte bound exceeded");
    }
    let limits = grapt_schema::DecodeLimits::new(crate::codemode::ARGUMENT_BYTES, DEPTH)
        .map_err(|_| "schema decode limits invalid")?;
    let value =
        grapt_schema::decode_json(bytes, limits).map_err(|_| "schema/input JSON invalid")?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn acyclic_local_reference_validates_before_dispatch() {
        let schema = json!({"type":"object","required":["count"],"additionalProperties":false,
            "$defs":{"count":{"type":"integer","minimum":1}},"properties":{"count":{"$ref":"#/$defs/count"}}}).to_string();
        assert_eq!(validate(&schema, br#"{"count":2}"#), Ok(()));
        for input in [br#"{"count":"2"}"#.as_slice(), br#"{}"#, br#"{"count":0}"#] {
            assert!(validate(&schema, input).is_err());
        }
    }

    #[test]
    fn cyclic_external_dynamic_and_backtracking_patterns_refuse() {
        for schema in [
            json!({"$ref":"#"}),
            json!({"$ref":"file:///secret"}),
            json!({"$dynamicRef":"#x"}),
            json!({"pattern":r"(?<=x)y"}),
        ] {
            assert!(validate(&schema.to_string(), br#""xy""#).is_err());
        }
        let schema =
            json!({"allOf":vec![json!({"type":"array","uniqueItems":true});128]}).to_string();
        assert!(validate(&schema, json!(vec![0; 128]).to_string().as_bytes()).is_err());
    }

    #[test]
    fn adversarial_schema_expansion_regex_and_pairwise_work_are_bounded() {
        let mut definitions = serde_json::Map::new();
        definitions.insert("s0".into(), json!(true));
        for level in 1..=4 {
            let reference = json!({"$ref":format!("#/$defs/s{}", level - 1)});
            definitions.insert(format!("s{level}"), json!({"allOf":vec![reference;16]}));
        }
        let expansion = json!({"$defs":definitions,"$ref":"#/$defs/s4"});
        assert_eq!(
            validate(&expansion.to_string(), b"null"),
            Err("schema expansion bound exceeded")
        );
        let patterns = json!({"allOf":vec![json!({"pattern":"a"});17]});
        assert_eq!(
            validate(&patterns.to_string(), br#""a""#),
            Err("schema pattern count exceeded")
        );
        assert_eq!(
            validate(r#"{"pattern":"(a|b){100000}"}"#, br#""a""#),
            Err("tool schema is unsupported or invalid")
        );
        let near_match = serde_json::Value::String(format!("{}!", "a".repeat(4096)));
        assert_eq!(
            validate(
                r#"{"pattern":"^(a+)+$"}"#,
                near_match.to_string().as_bytes()
            ),
            Err("arguments do not match the tool schema")
        );
        let schema = r#"{"type":"array","uniqueItems":true}"#;
        let values: Vec<_> = (0..64).collect();
        assert_eq!(
            validate(schema, json!(values).to_string().as_bytes()),
            Ok(())
        );
        let mut duplicate = values;
        duplicate.push(0);
        assert_eq!(
            validate(schema, json!(duplicate).to_string().as_bytes()),
            Err("arguments do not match the tool schema")
        );
        assert_eq!(
            validate(schema, json!(vec![0; 2048]).to_string().as_bytes()),
            Err("schema validation work bound exceeded")
        );
    }

    #[test]
    fn cache_hits_preserve_validation_bounds_and_reject_mismatches() {
        let cache = RwLock::new(SchemaCache::new(4, 1024));
        let min_one = r#"{"type":"integer","minimum":1}"#;
        let min_two = r#"{"type":"integer","minimum":2}"#;
        assert_eq!(validate_with_cache(&cache, min_one, b"1"), Ok(()));
        let first = cache.read().ok().and_then(|g| g.get(min_one));
        assert!(first.is_some());
        assert_eq!(
            validate_with_cache(&cache, min_one, b"0"),
            Err("arguments do not match the tool schema")
        );
        assert_eq!(
            validate_with_cache(&cache, min_one, b"not-json"),
            Err("schema/input JSON invalid")
        );
        assert_eq!(validate_with_cache(&cache, min_two, b"2"), Ok(()));
        assert_eq!(
            validate_with_cache(&cache, min_two, b"1"),
            Err("arguments do not match the tool schema")
        );
        let second = cache.read().ok().and_then(|g| g.get(min_one));
        assert!(
            matches!((first, second), (Some(a), Some(b)) if Arc::ptr_eq(&a, &b)),
            "repeated validation should reuse the cached compiled schema"
        );
        let array_schema = r#"{"type":"array","uniqueItems":true}"#;
        assert_eq!(validate_with_cache(&cache, array_schema, b"[1,2]"), Ok(()));
        assert_eq!(
            validate_with_cache(
                &cache,
                array_schema,
                json!(vec![0; 2048]).to_string().as_bytes()
            ),
            Err("schema validation work bound exceeded")
        );
        // Invalid schemas must never enter the cache.
        let cyclic = r##"{"$ref":"#"}"##;
        assert_eq!(
            validate_with_cache(&cache, cyclic, b"null"),
            Err("cyclic or unsupported schema reference")
        );
        assert!(cache.read().ok().is_some_and(|g| g.get(cyclic).is_none()));
    }

    #[test]
    fn cache_eviction_respects_entry_and_key_byte_bounds() {
        let cache = RwLock::new(SchemaCache::new(3, 128));
        for n in 0..8 {
            let schema = format!(r#"{{"type":"integer","minimum":{n}}}"#);
            let valid = format!("{n}");
            assert_eq!(
                validate_with_cache(&cache, &schema, valid.as_bytes()),
                Ok(())
            );
            let guard = cache.read().ok();
            assert!(guard.as_ref().is_some_and(|g| g.entries.len() <= 3));
            assert!(guard.as_ref().is_some_and(|g| g.total_weight_bytes <= 128));
            assert!(guard.as_ref().is_some_and(|g| {
                g.total_weight_bytes == g.entries.values().map(|e| e.weight_bytes).sum::<usize>()
            }));
        }
        // Oversized schema beyond weight cap still validates without wiping cached entries.
        let big = format!(r#"{{"type":"object","description":"{}"}}"#, "x".repeat(160));
        let before = cache.read().ok().map(|g| g.entries.len());
        assert_eq!(validate_with_cache(&cache, &big, b"{}"), Ok(()));
        let after = cache.read().ok().map(|g| g.entries.len());
        assert_eq!(before, after);
    }

    #[test]
    fn cache_weights_compiled_regex_patterns() {
        // Budget fits at most two 1-pattern schemas (2 * 64 KiB + small keys < 140 KiB).
        let budget = 2 * PATTERN_WEIGHT_BYTES + 4096;
        let cache = RwLock::new(SchemaCache::new(16, budget));
        for n in 0..4 {
            let schema = format!(r#"{{"type":"string","pattern":"^a{n}$"}}"#);
            let input = format!(r#""a{n}""#);
            assert_eq!(
                validate_with_cache(&cache, &schema, input.as_bytes()),
                Ok(())
            );
            let guard = cache.read().ok();
            assert!(guard.as_ref().is_some_and(|g| g.entries.len() <= 2));
            assert!(guard
                .as_ref()
                .is_some_and(|g| g.total_weight_bytes <= budget));
        }
        // A schema with 3 patterns exceeds the budget and validates without evicting resident entries.
        let heavy = r#"{"allOf":[{"pattern":"^a"},{"pattern":"^ab"},{"pattern":"^abc"}]}"#;
        let before = cache.read().ok().map(|g| g.entries.len());
        assert_eq!(validate_with_cache(&cache, heavy, br#""abc""#), Ok(()));
        let after = cache.read().ok().map(|g| g.entries.len());
        assert_eq!(before, after);
    }
}
