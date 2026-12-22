//! Schema, description, and wire-name lowering helpers for differentiated ToolLenses.

use super::{
    EDIT_TOOL, GLOB_TOOL, GREP_TOOL, LIST_TOOL, READ_TOOL, SHELL_TOOL, SUBAGENT_TOOL,
    WEB_FETCH_TOOL, WRITE_TOOL,
};

/// Rewrite top-level `properties` keys and `required` entries in a flat JSON
/// Schema according to `(canonical_param, wire_param)` renames.
pub(super) fn lower_schema_property_names(schema: &str, renames: &[(&str, &str)]) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(schema) else {
        return schema.to_owned();
    };
    let Some(obj) = value.as_object_mut() else {
        return schema.to_owned();
    };
    if let Some(serde_json::Value::Object(props)) = obj.get_mut("properties") {
        for &(canonical, wire) in renames {
            if canonical != wire {
                if let Some(prop) = props.remove(canonical) {
                    props.insert(wire.to_owned(), prop);
                }
            }
        }
    }
    if let Some(serde_json::Value::Array(req)) = obj.get_mut("required") {
        for item in req.iter_mut() {
            if let Some(name) = item.as_str() {
                if let Some(&(_, wire)) = renames.iter().find(|&&(c, _)| c == name) {
                    *item = serde_json::Value::String(wire.to_owned());
                }
            }
        }
    }
    serde_json::to_string(&value).unwrap_or_else(|_| schema.to_owned())
}

/// Lower JSON Schema recursively for strict Gemini `parametersJsonSchema`
/// compatibility: strip meta-keywords (`$schema`, `$id`, `$comment`), lower
/// `const: x` to `enum: [x]` (with inferred scalar `type` if omitted), and
/// lower `oneOf` to `anyOf`.
pub(super) fn lower_gemini_schema(schema: &str) -> String {
    fn rewrite(value: &mut serde_json::Value, is_name_map: bool) {
        match value {
            serde_json::Value::Object(map) => {
                if !is_name_map {
                    map.remove("$schema");
                    map.remove("$id");
                    map.remove("$comment");
                    if !map.contains_key("anyOf") {
                        if let Some(one_of) = map.remove("oneOf") {
                            map.insert("anyOf".to_owned(), one_of);
                        }
                    }
                    if let Some(constant) = map.remove("const") {
                        if !map.contains_key("type") {
                            let inferred = match &constant {
                                serde_json::Value::String(_) => Some("string"),
                                serde_json::Value::Bool(_) => Some("boolean"),
                                serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => {
                                    Some("integer")
                                }
                                serde_json::Value::Number(_) => Some("number"),
                                _ => None,
                            };
                            if let Some(kind) = inferred {
                                map.insert(
                                    "type".to_owned(),
                                    serde_json::Value::String(kind.to_owned()),
                                );
                            }
                        }
                        map.insert("enum".to_owned(), serde_json::Value::Array(vec![constant]));
                    }
                }
                for (key, child) in map.iter_mut() {
                    if !is_name_map && matches!(key.as_str(), "enum" | "default") {
                        continue;
                    }
                    let child_map = !is_name_map
                        && matches!(key.as_str(), "properties" | "$defs" | "patternProperties");
                    rewrite(child, child_map);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    rewrite(item, false);
                }
            }
            _ => {}
        }
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(schema) else {
        return schema.to_owned();
    };
    rewrite(&mut value, false);
    serde_json::to_string(&value).unwrap_or_else(|_| schema.to_owned())
}

/// Inject optional nullable `subagent_type` onto `Agent`'s lowered schema so
/// primary-only agents can select a child role while keeping `canonical@1`'s
/// `subagent` schema byte-identical and preserving strict-mode nullability.
pub(super) fn inject_nullable_subagent_type(schema: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(schema) else {
        return schema.to_owned();
    };
    let Some(props) = value
        .as_object_mut()
        .and_then(|obj| obj.get_mut("properties"))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return schema.to_owned();
    };
    props.entry("subagent_type".to_owned()).or_insert_with(|| {
        serde_json::json!({
            "type": ["string", "null"],
            "minLength": 1,
            "description": "Role name from the agent definitions; null inherits a child-capable parent; primary agents must name a subagent."
        })
    });
    serde_json::to_string(&value).unwrap_or_else(|_| schema.to_owned())
}

/// Keep `muse@1` tool descriptions consistent with omitted patch tools.
pub(super) fn lower_muse_description(
    canonical: &str,
    has_edit: bool,
    has_patch: bool,
    description: &mut String,
) {
    if canonical == WRITE_TOOL {
        let replacement = match (has_edit, has_patch) {
            (true, true) => "Prefer edit/patch for small changes.",
            (true, false) => "Prefer edit for small changes.",
            (false, true) => "Prefer patch for small changes.",
            (false, false) => "",
        };
        *description = description
            .replace("Prefer edit/patch for small changes.", replacement)
            .trim_end()
            .to_owned();
    }
}

/// Keep `google@1` tool descriptions consistent with renamed wire tools and
/// parameters (`replace`, `old_string`, `new_string`) and omitted patch tools.
pub(super) fn lower_google_description(
    canonical: &str,
    has_edit: bool,
    has_patch: bool,
    description: &mut String,
) {
    match canonical {
        EDIT_TOOL => {
            *description = description
                .replace("old_text", "old_string")
                .replace("new_text", "new_string");
        }
        WRITE_TOOL => {
            let replacement = match (has_edit, has_patch) {
                (true, true) => "Prefer replace/patch for small changes.",
                (true, false) => "Prefer replace for small changes.",
                (false, true) => "Prefer patch for small changes.",
                (false, false) => "",
            };
            *description = description
                .replace("Prefer edit/patch for small changes.", replacement)
                .trim_end()
                .to_owned();
        }
        _ => {}
    }
}

/// Keep `anthropic@1` tool descriptions consistent with lowered wire parameter
/// names and omitted patch tools so schemas and descriptions never contradict.
pub(super) fn lower_anthropic_description(
    canonical: &str,
    posix: bool,
    has_edit: bool,
    has_patch: bool,
    description: &mut String,
) {
    match canonical {
        EDIT_TOOL => {
            *description = description
                .replace("old_text", "old_string")
                .replace("new_text", "new_string");
        }
        WRITE_TOOL => {
            let replacement = match (has_edit, has_patch) {
                (true, true) => "Prefer Edit/patch for small changes.",
                (true, false) => "Prefer Edit for small changes.",
                (false, true) => "Prefer patch for small changes.",
                (false, false) => "",
            };
            *description = description
                .replace("Prefer edit/patch for small changes.", replacement)
                .trim_end()
                .to_owned();
        }
        SHELL_TOOL if posix => {
            *description = description.replace("timeout_ms", "timeout");
        }
        SUBAGENT_TOOL => {
            *description = "Run a bounded child agent for a focused subtask and wait for its result. Pass prompt and optional subagent_type (e.g. worker, explorer, reviewer; primary-only agents must select a listed subagent_type).".to_owned();
        }
        _ => {}
    }
}

pub(super) fn anthropic_wire_spec(
    canonical: &str,
    posix: bool,
) -> (&str, &'static [(&'static str, &'static str)]) {
    match canonical {
        READ_TOOL => ("Read", &[("path", "file_path")]),
        EDIT_TOOL => (
            "Edit",
            &[
                ("path", "file_path"),
                ("old_text", "old_string"),
                ("new_text", "new_string"),
            ],
        ),
        WRITE_TOOL => ("Write", &[("path", "file_path")]),
        GLOB_TOOL => ("Glob", &[]),
        GREP_TOOL => ("Grep", &[]),
        WEB_FETCH_TOOL => ("WebFetch", &[]),
        SUBAGENT_TOOL => (
            "Agent",
            &[("task", "prompt"), ("agent_type", "subagent_type")],
        ),
        SHELL_TOOL if posix => ("Bash", &[("timeout_ms", "timeout")]),
        other => (other, &[]),
    }
}

pub(super) fn google_wire_spec(
    canonical: &str,
    posix: bool,
) -> (&str, &'static [(&'static str, &'static str)]) {
    match canonical {
        READ_TOOL => ("read_file", &[("path", "file_path")]),
        EDIT_TOOL => (
            "replace",
            &[
                ("path", "file_path"),
                ("old_text", "old_string"),
                ("new_text", "new_string"),
            ],
        ),
        WRITE_TOOL => ("write_file", &[("path", "file_path")]),
        GREP_TOOL => ("grep_search", &[]),
        LIST_TOOL => ("list_directory", &[]),
        SHELL_TOOL if posix => ("run_shell_command", &[]),
        other => (other, &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::lower_gemini_schema;

    #[test]
    fn lower_gemini_schema_preserves_literal_meta_property_names() {
        let out = lower_gemini_schema(
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","$id":"root","type":"object","properties":{"$id":{"type":"string"},"const":{"const":"x"}},"oneOf":[{"type":"object"}]}"#,
        );
        assert!(
            !out.contains(r#""$schema""#)
                && !out.contains(r#""root""#)
                && out.contains(r#""$id":{"type":"string"}"#)
                && out.contains(r#""const":{"enum":["x"],"type":"string"}"#)
                && out.contains(r#""anyOf""#)
                && !out.contains(r#""oneOf""#),
            "{out}"
        );
    }
}
