//! A connection publishes only models it can run on the wire it checked.
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn ids(listing: &[u8]) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let listing: Value = serde_json::from_slice(listing)?;
    Ok(listing["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect())
}

#[test]
fn a_mixed_endpoint_publishes_only_the_models_on_its_checked_wire() -> TestResult {
    let provider = KeyProvider::from_id("snowflake-cortex")?.ok_or("mixed endpoint")?;
    let listing = serde_json::to_vec(&serde_json::json!({"data":[
        {"id":"claude-test","max_model_len":200_000},
        {"id":"chat-test","max_model_len":128_000},
    ]}))?;
    let messages = provider.for_model("claude-test");
    let published = messages.supported_listing(&listing)?;
    assert_eq!(ids(&published)?, ["claude-test"]);
    assert!(!messages.runs(&published, "chat-test")?);
    let chat = provider.for_model("chat-test");
    assert_eq!(ids(&chat.supported_listing(&listing)?)?, ["chat-test"]);
    Ok(())
}

#[test]
fn a_row_without_tools_or_text_output_is_not_capable() -> TestResult {
    let provider = KeyProvider::from_id("ollama")?.ok_or("local preset")?;
    let row = |extra: Value| {
        let mut row = serde_json::json!({"id":"local-test"});
        if let (Some(row), Some(extra)) = (row.as_object_mut(), extra.as_object()) {
            row.extend(extra.clone());
        }
        row
    };
    assert!(provider.capable(&row(serde_json::json!({})))?);
    assert!(provider.capable(&row(serde_json::json!({"supported_parameters":["tools"]})))?);
    assert!(!provider.capable(&row(
        serde_json::json!({"supported_parameters":["temperature"]})
    ))?);
    assert!(!provider.capable(&row(serde_json::json!({"output_modalities":["embedding"]})))?);
    assert!(!provider.capable(&row(
        serde_json::json!({"architecture":{"output_modalities":["embedding"]}})
    ))?);
    // One reading wherever a row is judged: the row's own list wins over the
    // nested one, and an empty list states nothing.
    assert!(!provider.capable(&row(serde_json::json!({
        "output_modalities":["embedding"],"architecture":{"output_modalities":["text"]}
    })))?);
    assert!(!provider.capable(&row(serde_json::json!({
        "output_modalities":[],"architecture":{"output_modalities":["embedding"]}
    })))?);
    assert!(!provider.capable(&row(serde_json::json!({
        "output_modalities":["embedding"],"architecture":{"output_modalities":[]}
    })))?);
    assert!(!provider.capable(&row(serde_json::json!({
        "output_modalities":["text","text","text","text","text","text","text","text","text"],
        "architecture":{"output_modalities":["embedding"]}
    })))?);
    Ok(())
}

#[test]
fn an_endpoint_listing_drops_the_rows_that_say_they_cannot_run() -> TestResult {
    let provider = KeyProvider::from_id("ollama")?.ok_or("local preset")?;
    let listing = serde_json::to_vec(&serde_json::json!({"data":[
        {"id":"chat-test","max_model_len":65_536},
        {"id":"plain-test","max_model_len":65_536,"supported_parameters":["temperature"]},
        {"id":"embed-test","max_model_len":8_192,"architecture":{"output_modalities":["embedding"]}},
    ]}))?;
    assert_eq!(ids(&provider.supported_listing(&listing)?)?, ["chat-test"]);
    Ok(())
}

#[test]
fn only_a_credential_variable_is_read_from_the_environment() {
    for name in ["TEST_API_KEY", "TEST_APIKEY", "TEST_TOKEN", "TEST_PAT"] {
        assert!(credential_name(name), "{name}");
    }
    for name in [
        "TEST_ACCOUNT_ID",
        "TEST_BASE_URL",
        "TEST_RESOURCE_NAME",
        "TEST_HOST",
    ] {
        assert!(!credential_name(name), "{name}");
    }
}

#[test]
fn a_claude_model_newer_than_the_catalog_runs_on_its_listed_window() -> TestResult {
    let provider = KeyProvider::from_id("anthropic")?.ok_or("native provider")?;
    let listing = br#"{"data":[{"id":"claude-sonnet-99","max_input_tokens":1000000},{"id":"claude-sonnet-98"}]}"#;
    assert!(provider.runs(listing, "claude-sonnet-99")?);
    assert!(!provider.runs(listing, "claude-sonnet-98")?);
    Ok(())
}

#[test]
fn filtering_preserves_the_envelope_and_ordered_duplicates() -> TestResult {
    let provider = KeyProvider::from_id("custom")?.ok_or("custom")?;
    let listing = br#"{"next":"page","data":[{"id":"a","supported_parameters":[]},{"id":"b","extra":1},{"id":"a","max_model_len":42},{"id":"b","extra":2}]}"#;
    assert_eq!(provider.supported_listing(listing)?, br#"{"data":[{"extra":1,"id":"b"},{"id":"a","max_model_len":42},{"extra":2,"id":"b"}],"next":"page"}"#);
    assert!(provider.runs(listing, "a")?);
    assert_eq!(provider.default_model(listing)?, "a");
    Ok(())
}

#[test]
fn openai_preference_beats_first_runnable_but_never_skips_validation() -> TestResult {
    let provider = KeyProvider::from_id("openai")?.ok_or("openai")?;
    let listing = br#"{"data":[{"id":"other","max_model_len":42},{"id":"gpt-4o"},{"id":"gpt-4.1-mini"},{"id":"gpt-4.1"}]}"#;
    assert_eq!(provider.default_model(listing)?, "gpt-4.1-mini");
    let invalid = br#"{"data":[{"id":"gpt-4.1-nano"},{"id":""}]}"#;
    let refused =
        CatalogError::Refused("provider model list exceeds its row or identity bound".into());
    assert_eq!(provider.default_model(invalid), Err(refused.clone()));
    assert_eq!(provider.runs(invalid, "gpt-4.1-nano"), Err(refused.clone()));
    assert_eq!(provider.supported_listing(invalid), Err(refused));
    Ok(())
}
