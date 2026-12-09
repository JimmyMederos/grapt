//! Offline validation of tool input against JSON Schema.

pub(crate) fn validate(schema: &str, input: &[u8]) -> Result<(), &'static str> {
    let schema =
        grapt_schema::JsonSchema::compile(schema.as_bytes(), grapt_tools::codemode::ARGUMENT_BYTES)
            .map_err(|error| match error.reason() {
                "schema is unsupported or invalid" => "tool schema is unsupported or invalid",
                reason => reason,
            })?;
    schema
        .validate(input, grapt_tools::codemode::ARGUMENT_BYTES)
        .map(|_| ())
        .map_err(|error| match error.reason() {
            "JSON does not match the schema" => "arguments do not match the tool schema",
            reason => reason,
        })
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
}

#[cfg(test)]
mod anthropic_original {
    use super::*;
    use serde_json::Value;

    #[test]
    fn atlas_original_schema_still_rejects_ambiguous_and_missing_modes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let catalog: Value = serde_json::from_str(include_str!(
            "../../tests/support/stateengine-core-tools.json"
        ))?;
        let tools = catalog["tools"].as_array().ok_or("fixture tools")?;
        let atlas = tools
            .iter()
            .find(|tool| tool["name"] == "stateengine_atlas_query")
            .ok_or("Atlas tool")?;
        let original = atlas["inputSchema"].to_string();
        assert!(validate(&original, br#"{"project_id":"fixture","query":"decision"}"#).is_ok());
        assert!(validate(
            &original,
            br#"{"project_id":"fixture","queries":[{"id":"one","query":"decision"}]}"#
        )
        .is_ok());
        for invalid in [
            br#"{"project_id":"fixture"}"#.as_slice(),
            br#"{"project_id":"fixture","query":"decision","queries":[{"id":"one","query":"decision"}]}"#,
            br#"{"project_id":"fixture","query":"decision","unexpected":true}"#,
        ] { assert!(validate(&original, invalid).is_err()); }
        Ok(())
    }
}
