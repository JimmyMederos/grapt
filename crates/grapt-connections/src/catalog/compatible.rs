//! Explicit compatible replay contracts, independent of endpoint addresses.
use grapt_types::ProviderId;
use serde_json::Value;

/// Whether earlier reasoning goes back as `reasoning_content` on assistant
/// messages. Local server presets render it into the chat template; a catalog
/// model declares it with `interleaved.field`. Arbitrary `custom` endpoints do
/// not opt in automatically. Only reasoning the same model returned is ever
/// replayed, so a model that streams none receives no extra field.
pub fn replays_reasoning_content(provider: &ProviderId, model: Option<&Value>) -> bool {
    let id = provider.as_str();
    id == "deepseek"
        || super::endpoint_provider(id).is_some_and(|row| row.local.is_some())
        || model.is_some_and(|record| {
            record["interleaved"]["field"].as_str() == Some("reasoning_content")
        })
}

/// A local model server preset or a custom endpoint: the user runs the server
/// and it bounds output by the context it has left.
pub fn self_hosted(provider: &ProviderId) -> bool {
    let id = provider.as_str();
    id == "custom" || super::endpoint_provider(id).is_some_and(|row| row.local.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn replays(provider: &str, model: Option<Value>) -> TestResult<bool> {
        Ok(replays_reasoning_content(
            &ProviderId::new(provider).ok_or("empty provider id")?,
            model.as_ref(),
        ))
    }

    #[test]
    fn local_servers_and_declared_models_replay_reasoning() -> TestResult {
        for provider in ["deepseek", "vllm", "lmstudio", "llamacpp", "ollama"] {
            assert!(replays(provider, None)?, "{provider}");
        }
        assert!(!replays("custom", None)?);
        let declared = json!({"interleaved":{"field":"reasoning_content"}});
        assert!(replays("togetherai", Some(declared))?);
        assert!(!replays("togetherai", Some(json!({"interleaved":true})))?);
        assert!(!replays(
            "openrouter",
            Some(json!({"interleaved":{"field":"reasoning_details"}}))
        )?);
        assert!(!replays("infomaniak", None)?);
        assert!(!replays("groq", Some(json!({})))?);
        Ok(())
    }
}
