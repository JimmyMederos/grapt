//! Validate against the exact schema of the route made available to the model.

pub(super) use grapt_tools::local::schema::validate;

pub(super) fn validate_published(
    published: &grapt_extensions::mcp::PublishedTools,
    name: &str,
    input: &[u8],
) -> Result<(), &'static str> {
    if let Some(definition) = published
        .definitions
        .iter()
        .find(|entry| entry.name == name)
    {
        validate(&definition.input_schema, input)
    } else if published.routes.contains_key(name) {
        Err("published tool definition is absent")
    } else {
        // Built-ins use their strict Rust argument decoders; unknown names
        // still reach the existing unknown-tool refusal.
        Ok(())
    }
}

#[cfg(test)]
mod published_input {
    use super::*;
    #[test]
    fn a_plugin_without_an_mcp_route_uses_the_original_composite_schema() {
        let mut published = grapt_extensions::mcp::PublishedTools::default();
        published.definitions.push(grapt_provider::ToolDefinition {
            input_format: grapt_provider::ToolInputFormat::Json,
            name: "plugin_lookup".into(), description: None,
            input_schema: r#"{"type":"object","properties":{"query":{"type":"string"},"id":{"type":"integer"}},"additionalProperties":false,"oneOf":[{"required":["query"]},{"required":["id"]}]}"#.into(),
        });
        assert!(published.routes.is_empty());
        assert!(validate_published(&published, "plugin_lookup", br#"{"query":"record"}"#).is_ok());
        assert!(validate_published(&published, "plugin_lookup", br#"{"id":7}"#).is_ok());
        for invalid in [
            br#"{}"#.as_slice(),
            br#"{"id":7,"query":"record"}"#,
            br#"{"query":7}"#,
        ] {
            assert!(validate_published(&published, "plugin_lookup", invalid).is_err());
        }
    }
}
