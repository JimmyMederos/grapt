//! Real Product serialization across adaptive, legacy and unknown Claude models.
use super::*;

#[test]
fn native_claude_coding_uses_the_selected_models_supported_thinking_mode(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let signature = "fixture-signature";
    let bound = grapt_provider::MAX_CODEX_TOOL_TEXT_BYTES;
    let bytes = (bound - 256) / 6 - signature.len();
    let thinking: String = ['"', '\n'].into_iter().cycle().take(bytes).collect();
    for (label, model, output, expected) in [
        (
            "adaptive",
            "claude-opus-5-5",
            64000,
            serde_json::json!({"type":"adaptive","display":"summarized"}),
        ),
        (
            "legacy",
            "claude-sonnet-4-5",
            16384,
            serde_json::json!({"type":"enabled","budget_tokens":2048}),
        ),
        ("unknown", "claude-unknown", 4096, serde_json::Value::Null),
        (
            "advertised",
            "new-native",
            128000,
            serde_json::json!({"type":"adaptive","display":"summarized"}),
        ),
        (
            "legacy-tight",
            "claude-sonnet-4-5",
            2048,
            serde_json::json!({"type":"enabled","budget_tokens":2047}),
        ),
    ] {
        let root = root(&format!("anthropic-thinking-{label}"));
        prepare(&root, 120_000);
        context_quality::configure_anthropic(&root, 1_000_000);
        for name in ["model-catalog.json", "anthropic-account-models.json"] {
            let path = root.join(name);
            let content = fs::read_to_string(&path)?;
            fs::write(path, content.replace("claude-live", model))?;
        }
        let path = root.join("model-catalog.json");
        let mut catalog: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        catalog["anthropic"]["models"][model]["limit"]["output"] = serde_json::json!(output);
        fs::write(path, serde_json::to_vec(&catalog)?)?;
        if label == "advertised" {
            let path = root.join("anthropic-account-models.json");
            let mut listing: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
            listing["models"][0]["capabilities"] = serde_json::json!({"thinking":{
                "supported":true,"types":{
                    "adaptive":{"supported":true},"enabled":{"supported":false}
                }
            }});
            fs::write(path, serde_json::to_vec(&listing)?)?;
        }
        let mut scripts = vec![context_quality::anthropic_text(
            "done",
            serde_json::json!({"input_tokens":20}),
        )];
        if label == "adaptive" {
            scripts.insert(0, context_quality::anthropic_thinking(&thinking, signature));
        }
        let expected_calls = scripts.len();
        let provider = ProviderFixture::start(scripts);
        let mut child = spawn(&root, provider.address);
        let address = await_ready(&root, &mut child);
        let session = create(address);
        context_quality::select_anthropic_model(address, &session, model);
        for turn in 0..expected_calls {
            json(
                address,
                "POST",
                &format!("/api/session/{session}/prompt"),
                &serde_json::json!({"id":format!("msg_thinking_{turn}"),"text":"explain the answer","delivery":"queue","resume":true}).to_string(),
            );
            permission_residuals::wait_session_idle(address, &session);
        }
        let bodies = locked(&provider.bodies).clone();
        assert_eq!(bodies.len(), expected_calls);
        let body: serde_json::Value = serde_json::from_str(&bodies[0])?;
        assert_eq!(body["model"], model);
        assert_eq!(body["max_tokens"], output);
        assert_eq!(body["thinking"], expected);
        assert_eq!(body["tool_choice"]["type"], "auto");
        assert!(!body["tools"].as_array().ok_or("tools")?.is_empty());
        if let Some(next) = bodies.get(1) {
            let body: serde_json::Value = serde_json::from_str(next)?;
            let messages = body["messages"].as_array().ok_or("continuation messages")?;
            assert!(
                messages
                    .iter()
                    .filter(|message| message["role"] == "assistant")
                    .flat_map(|message| message["content"].as_array().into_iter().flatten())
                    .any(|block| block["type"] == "thinking"
                        && block["thinking"] == thinking
                        && block["signature"] == signature),
                "max-sized signed thinking was not replayed"
            );
        }
        child.stop_after_witness(&root);
        drop(child);
        process_fixture::cleanup(&root);
    }
    Ok(())
}
