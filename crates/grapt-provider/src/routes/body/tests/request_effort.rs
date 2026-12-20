use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn request(family: crate::ProtocolFamily, effort: Option<&str>) -> TestResult<ProviderRequest> {
    let variant = effort
        .map(|value| grapt_types::ModelVariantId::new(value).ok_or("effort"))
        .transpose()?;
    let model = model_variant("fixture", "reasoning-model", variant);
    Ok(match family {
        crate::ProtocolFamily::BedrockConverse => {
            return Err("native Bedrock effort is not supported".into())
        }
        crate::ProtocolFamily::GoogleGemini => ProviderRequest::GoogleGemini(gemini(model)),
        crate::ProtocolFamily::CohereChat => {
            return Err("Cohere does not advertise effort variants".into())
        }
        crate::ProtocolFamily::VertexGemini => ProviderRequest::VertexGemini(gemini(model)),
        crate::ProtocolFamily::OpenAiResponses => {
            ProviderRequest::OpenAiResponses(OpenAiResponsesRequest {
                model,
                input: Vec::new(),
                prompt_cache_key: None,
                max_output_tokens: None,
                tools: Vec::new(),
                web_search: None,
                tool_choice: None,
            })
        }
        crate::ProtocolFamily::ChatGptCodex => ProviderRequest::ChatGptCodex(ChatGptCodexRequest {
            model,
            input: Vec::new(),
            prompt_cache_key: None,
            tools: Vec::new(),
            web_search: None,
            tool_choice: None,
            reasoning: Default::default(),
            turn: Default::default(),
        }),
        crate::ProtocolFamily::AnthropicMessages => {
            ProviderRequest::AnthropicMessages(AnthropicMessagesRequest {
                web_search: None,
                uncached_system_suffix: None,
                effort: crate::EffortPolicy {
                    mode: crate::EffortMode::Request,
                    default: None,
                },
                instruction_mode: crate::AnthropicInstructionMode::CurrentPrefix,
                model,
                messages: Vec::new(),
                max_tokens: MaxOutputTokens::new(8192).ok_or("bound")?,
                thinking: Some(ThinkingConfig::Adaptive),
                prompt_cache: crate::AnthropicPromptCache::Off,
                tools: Vec::new(),
                tool_choice: None,
            })
        }
        crate::ProtocolFamily::VertexAnthropic => {
            ProviderRequest::VertexAnthropic(AnthropicMessagesRequest {
                web_search: None,
                uncached_system_suffix: None,
                effort: crate::EffortPolicy {
                    mode: crate::EffortMode::Request,
                    default: None,
                },
                instruction_mode: crate::AnthropicInstructionMode::CurrentPrefix,
                model,
                messages: Vec::new(),
                max_tokens: MaxOutputTokens::new(8192).ok_or("bound")?,
                thinking: Some(ThinkingConfig::Adaptive),
                prompt_cache: crate::AnthropicPromptCache::Off,
                tools: Vec::new(),
                tool_choice: None,
            })
        }
        crate::ProtocolFamily::OpenAiCompatible => {
            ProviderRequest::OpenAiCompatible(OpenAiCompatibleRequest {
                reasoning_replay: Default::default(),
                model,
                messages: Vec::new(),
                max_tokens: None,
                prompt_cache: crate::CompatiblePromptCache::Off,
                tools: Vec::new(),
                tool_choice: None,
                routing_session: None,
            })
        }
        crate::ProtocolFamily::WatsonxChat => {
            ProviderRequest::WatsonxChat(OpenAiCompatibleRequest {
                reasoning_replay: Default::default(),
                model,
                messages: Vec::new(),
                max_tokens: None,
                prompt_cache: crate::CompatiblePromptCache::Off,
                tools: Vec::new(),
                tool_choice: None,
                routing_session: None,
            })
        }
    })
}

fn gemini(model: grapt_types::ModelRef) -> crate::GoogleGeminiRequest {
    crate::GoogleGeminiRequest {
        model,
        messages: Vec::new(),
        max_tokens: None,
        tools: Vec::new(),
        tool_choice: None,
    }
}

#[test]
fn effort_uses_the_selected_familys_field_and_unsupported_values_refuse() -> TestResult {
    use crate::ProtocolFamily::*;
    for family in [
        OpenAiResponses,
        ChatGptCodex,
        AnthropicMessages,
        OpenAiCompatible,
        WatsonxChat,
        GoogleGemini,
        VertexGemini,
    ] {
        let request = request(family, Some("high"))?;
        crate::routes::request_validation::validate(&request)?;
        let body = match &request {
            ProviderRequest::GoogleGemini(r) | ProviderRequest::VertexGemini(r) => {
                crate::gemini::body(r)?
            }
            ProviderRequest::OpenAiResponses(r) => super::super::openai_responses_body(r)?,
            ProviderRequest::ChatGptCodex(r) => super::super::codex_body(r)?,
            ProviderRequest::AnthropicMessages(r) | ProviderRequest::VertexAnthropic(r) => {
                super::super::anthropic_body(r)?
            }
            ProviderRequest::OpenAiCompatible(r) => {
                super::super::compatible_body(r, crate::CompatibleProtocol::OpenAi)?
            }
            ProviderRequest::BedrockConverse(r) => crate::routes::bedrock::body(r)?,
            ProviderRequest::CohereChat(r) => crate::cohere::body(r)?,
            ProviderRequest::WatsonxChat(r) => crate::watsonx::body(
                r,
                &grapt_types::WatsonxProjectId::new("fixture-project").ok_or("fixture project")?,
            )?,
        };
        match family {
            BedrockConverse => return Err("native Bedrock effort is not supported".into()),
            GoogleGemini | VertexGemini => {
                assert_eq!(
                    body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                    "HIGH"
                );
                assert!(body.get("reasoning").is_none());
            }
            CohereChat => return Err("Cohere does not advertise effort variants".into()),
            OpenAiResponses | ChatGptCodex => {
                assert_eq!(body["reasoning"]["effort"], "high");
                assert!(body.get("output_config").is_none());
            }
            AnthropicMessages | VertexAnthropic => {
                assert_eq!(body["output_config"]["effort"], "high");
                assert_eq!(body["thinking"]["type"], "adaptive");
                assert!(body.get("reasoning").is_none());
            }
            OpenAiCompatible | WatsonxChat => {
                assert_eq!(body["reasoning_effort"], "high");
                assert!(body.get("thinking").is_none());
            }
        }
        assert!(crate::routes::request_validation::validate(&self::request(
            family,
            Some("unsupported")
        )?)
        .is_err());
        crate::routes::request_validation::validate(&self::request(family, None)?)?;
    }
    assert!(crate::routes::request_validation::validate(&request(
        AnthropicMessages,
        Some("minimal")
    )?)
    .is_err());
    Ok(())
}

#[test]
fn gemini_thinking_keeps_the_output_bound_and_refuses_unmapped_levels() -> TestResult {
    let variant = |value| grapt_types::ModelVariantId::new(value).ok_or("variant");
    let mut request = gemini(model_variant(
        "google",
        "gemini-4-neon",
        Some(variant("low")?),
    ));
    request.max_tokens = Some(MaxOutputTokens::new(4096).ok_or("bound")?);
    let body = crate::gemini::body(&request)?;
    assert_eq!(body["generationConfig"]["maxOutputTokens"], 4096);
    // A raised per-model ceiling (64K on a large window) serializes as-is;
    // the wire bound is no longer pinned to the admission reserve.
    request.max_tokens = Some(MaxOutputTokens::new(65_536).ok_or("bound")?);
    assert_eq!(
        crate::gemini::body(&request)?["generationConfig"]["maxOutputTokens"],
        65_536
    );
    request.max_tokens = Some(MaxOutputTokens::new(4096).ok_or("bound")?);
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "LOW"
    );
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["includeThoughts"],
        true
    );
    request.model = model_variant("google", "gemini-4-neon", Some(variant("xhigh")?));
    assert_eq!(
        crate::gemini::body(&request)?["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "XHIGH"
    );
    for (model, unmapped) in [
        ("gemini-4-neon", "max"),
        ("gemini-4-neon", "minimal"),
        ("gemini-4-carbon", "xhigh"),
        ("gemini-3.5-flash", "xhigh"),
    ] {
        request.model = model_variant("google", model, Some(variant(unmapped)?));
        assert!(crate::gemini::body(&request).is_err(), "{model} {unmapped}");
    }
    request.model = model_variant("google", "gemini-4-neon", None);
    assert!(crate::gemini::body(&request)?["generationConfig"]
        .get("thinkingConfig")
        .is_none());
    Ok(())
}
