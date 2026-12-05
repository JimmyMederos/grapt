//! Gemini history sent and sized after the Session switches to another provider.
use super::*;

type Built<T> = Result<T, Box<dyn std::error::Error>>;

fn gemini_part(item: serde_json::Value) -> Built<CodexInputItem> {
    let part =
        serde_json::json!({"kind": "gemini-part-v1", "binding": vec![0u8; 32], "item": item});
    Ok(CodexInputItem::ProviderReplay(
        crate::replay::ProviderReplay::restore(
            grapt_types::ProviderId::new("google").ok_or("provider")?,
            grapt_types::ModelId::new("gemini-2.5-pro").ok_or("model")?,
            None,
            &part.to_string(),
        )?,
    ))
}

/// Gemini ends a turn with a signature-only part whose text is empty. After a
/// switch to Anthropic it must not become an empty text block, which the
/// Messages API refuses on every later turn.
#[test]
fn a_signature_only_gemini_part_sends_no_empty_text_to_anthropic() -> Built<()> {
    let mut request = ProviderRequest::AnthropicMessages(AnthropicMessagesRequest {
        model: model("anthropic", "claude-sonnet-4-5"),
        messages: vec![
            user("first").into(),
            CodexInputItem::AssistantResponseStart,
            gemini_part(serde_json::json!({"text": "Answer from Gemini"}))?,
            gemini_part(serde_json::json!({"text": "", "thoughtSignature": "signed"}))?,
            user("second").into(),
        ],
        max_tokens: bound(4096),
        thinking: None,
        uncached_system_suffix: None,
        effort: Default::default(),
        instruction_mode: Default::default(),
        prompt_cache: crate::AnthropicPromptCache::Off,
        tools: Vec::new(),
        web_search: None,
        tool_choice: None,
    });
    crate::replay_filter::drop_foreign_replays(&mut request);
    let ProviderRequest::AnthropicMessages(request) = request else {
        return Err("request family changed".into());
    };
    let wire = super::super::anthropic_body(&request)?;
    let texts: Vec<&str> = wire["messages"]
        .as_array()
        .ok_or("messages")?
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter_map(|block| block["text"].as_str())
        .collect();
    assert_eq!(texts, ["first", "Answer from Gemini", "second"], "{wire}");
    Ok(())
}

/// After a switch the next request still holds the earlier provider's
/// replays until send drops them. Sizing must count the request send carries
/// rather than refuse it, or compaction fails on every switched Session.
#[test]
fn a_switched_targets_replay_is_sized_as_send_drops_it() -> Built<()> {
    let plain = crate::transport::fixtures::responses_request();
    let mut switched = plain.clone();
    let ProviderRequest::OpenAiResponses(request) = &mut switched else {
        return Err("request family changed".into());
    };
    request.input.push(gemini_part(
        serde_json::json!({"text": "", "thoughtSignature": "signed"}),
    )?);
    let encoding = crate::RequestEncoding::default();
    assert_eq!(encoding.estimate(&switched)?, encoding.estimate(&plain)?);
    Ok(())
}
