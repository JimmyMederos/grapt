use super::*;
use serde_json::json;

/// A witness's own refusal, boxed so the harness reports the exact diagnostic.
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn fingerprint(body: &Value) -> TestResult<RequestFingerprint> {
    RequestFingerprint::of(body, &["route", "account-version"], body.to_string().len())
        .ok_or_else(|| "request fingerprint unavailable".to_owned().into())
}
fn request() -> Value {
    json!({"model":"test-model", "tools":[{"name":"read","parameters":{"type":"object"}}],
        "prompt_cache_key":"session", "instructions":"fixed", "reasoning":{"effort":"medium"},
        "input":[{"role":"user","content":"first"},{"role":"assistant","content":"second"}]})
}
#[test]
fn first_changed_component_and_input_index_are_from_the_wire() -> TestResult {
    let body = request();
    let prior = fingerprint(&body)?;
    for (key, value, expected) in [
        ("model", json!("new-model"), RequestDelta::TargetChanged),
        (
            "prompt_cache_key",
            json!("new-key"),
            RequestDelta::CacheKeyChanged,
        ),
        ("tools", json!([]), RequestDelta::ToolsChanged),
        (
            "instructions",
            json!("changed"),
            RequestDelta::InstructionsChanged,
        ),
        (
            "reasoning",
            json!({"effort":"high"}),
            RequestDelta::OptionsChanged,
        ),
        (
            "new_future_option",
            json!(true),
            RequestDelta::OptionsChanged,
        ),
    ] {
        let mut changed = body.clone();
        changed[key] = value;
        assert_eq!(fingerprint(&changed)?.compare(&prior), expected);
    }
    let mut changed = body.clone();
    changed["input"][1]["content"] = json!("revised");
    assert_eq!(
        fingerprint(&changed)?.compare(&prior),
        RequestDelta::InputChanged { index: 1 }
    );
    changed["input"] = json!([{"role":"user","content":"first"}]);
    assert_eq!(
        fingerprint(&changed)?.compare(&prior),
        RequestDelta::InputShortened { index: 1 }
    );
    assert_eq!(
        prior.compare(&fingerprint(&changed)?),
        RequestDelta::AppendOnly
    );
    assert_eq!(prior.compare(&prior), RequestDelta::Identical);
    let other = RequestFingerprint::of(
        &body,
        &["other-route", "account-version"],
        body.to_string().len(),
    )
    .ok_or("fingerprint")?;
    assert_eq!(other.compare(&prior), RequestDelta::TargetChanged);
    Ok(())
}
#[test]
fn comparison_window_never_certifies_an_unseen_prefix() -> TestResult {
    let mut body = request();
    body["input"] = Value::Array(
        (0..MAX_ITEMS + 2)
            .map(|index| json!({"content":index}))
            .collect(),
    );
    let prior = fingerprint(&body)?;
    let mut changed = body.clone();
    changed["input"][MAX_ITEMS + 1] = json!({"content":"unseen"});
    let tail_edit = RequestDelta::InputChanged { index: MAX_ITEMS };
    assert_eq!(fingerprint(&changed)?.compare(&prior), tail_edit);
    for (mut next, expected) in [
        (body.clone(), RequestDelta::AppendOnly),
        (changed, tail_edit),
    ] {
        next["input"]
            .as_array_mut()
            .ok_or("input")?
            .extend((0..50).map(|i| json!(i)));
        assert_eq!(
            fingerprint(&next)?.compare(&prior),
            RequestDelta::ComparisonBound
        );
        let observed = RequestFingerprint::at_boundary(
            &next,
            &["route", "account-version"],
            next.to_string().len(),
            Some(prior.count),
        )
        .ok_or("bounded")?;
        assert_eq!(observed.compare(&prior), expected);
        let durable = observed.durable().ok_or("durable")?;
        assert_eq!(durable.prefixes().len(), MAX_ITEMS);
        let comparison = durable.compare(&prior.durable().ok_or("prior")?);
        assert!(comparison.complete);
        assert_eq!(comparison.append_only, expected == RequestDelta::AppendOnly);
        assert_eq!(
            comparison.changed_components.contains(&"input"),
            expected == tail_edit
        );
    }
    assert_eq!(prior.compare(&prior), RequestDelta::Identical);
    body["input"]
        .as_array_mut()
        .ok_or("input")?
        .truncate(MAX_ITEMS);
    assert_eq!(
        prior.compare(&fingerprint(&body)?),
        RequestDelta::AppendOnly
    );
    assert_eq!(
        fingerprint(&body)?.compare(&prior),
        RequestDelta::InputShortened { index: MAX_ITEMS }
    );
    Ok(())
}
#[test]
fn body_bound_and_redacted_debug_do_not_change_a_request() -> TestResult {
    let body = request();
    let before = body.clone();
    let fingerprint = fingerprint(&body)?;
    assert_eq!(body, before);
    assert_eq!(format!("{fingerprint:?}"), "RequestFingerprint { .. }");
    assert!(RequestFingerprint::of(&body, &["route"], MAX_BYTES + 1).is_none());
    assert!(RequestFingerprint::of(&json!({"input":false}), &["route"], 4).is_none());
    assert!(hash(&json!("x".repeat(MAX_BYTES))).is_none());
    assert_eq!(fingerprint.body_bytes, body.to_string().len());
    Ok(())
}

#[test]
fn multi_image_payloads_above_text_cap_remain_fingerprinted() -> TestResult {
    let img = format!("data:image/png;base64,{}", "A".repeat(800_000));
    let mut body = request();
    body["input"] = Value::Array(
        (0..6)
            .map(|i| {
                json!({"role":"user","content":[
                    {"type":"input_text","text":format!("shot {i}")},
                    {"type":"input_image","image_url":img}
                ]})
            })
            .collect(),
    );
    assert!(body.to_string().len() > MAX_BYTES);
    let base = fingerprint(&body)?;
    let mut appended = body.clone();
    appended["input"]
        .as_array_mut()
        .ok_or("input")?
        .push(json!({"role":"assistant","content":"ok"}));
    assert_eq!(
        fingerprint(&appended)?.compare(&base),
        RequestDelta::AppendOnly
    );
    let mut edited = body;
    edited["input"][0]["content"][1]["image_url"] =
        json!(format!("data:image/png;base64,{}", "B".repeat(800_000)));
    assert_eq!(
        fingerprint(&edited)?.compare(&base),
        RequestDelta::InputChanged { index: 0 }
    );
    Ok(())
}
#[test]
fn anthropic_and_compatible_wire_shapes_participate() -> TestResult {
    for body in [
        json!({"model":"m","messages":[{"role":"user","content":[{"text":"a","type":"text"}]}],"system":[{"text":"system"}]}),
        json!({"model":"m","messages":[{"role":"system","content":"system"},{"role":"user","content":"a"}]}),
    ] {
        let prior = fingerprint(&body)?;
        let mut changed = body.clone();
        changed["messages"]
            .as_array_mut()
            .ok_or("messages")?
            .push(json!({"role":"assistant","content":"answer"}));
        assert_eq!(
            fingerprint(&changed)?.compare(&prior),
            RequestDelta::AppendOnly
        );
        changed["system"] = json!([{"text":"new system"}]);
        assert_eq!(
            fingerprint(&changed)?.compare(&prior),
            RequestDelta::InstructionsChanged
        );
    }
    Ok(())
}

#[test]
fn absent_fields_are_distinct_from_explicit_null() -> TestResult {
    let mut body = request();
    let object = body.as_object_mut().ok_or("object")?;
    object.remove("prompt_cache_key");
    object.remove("tools");
    object.remove("instructions");
    let prior = fingerprint(&body)?;
    assert_eq!(prior.tools_bytes, 0);
    assert_eq!(prior.instructions_bytes, 0);
    for (key, expected) in [
        ("prompt_cache_key", RequestDelta::CacheKeyChanged),
        ("tools", RequestDelta::ToolsChanged),
        ("instructions", RequestDelta::InstructionsChanged),
    ] {
        let mut changed = body.clone();
        changed[key] = Value::Null;
        assert_eq!(fingerprint(&changed)?.compare(&prior), expected);
    }
    Ok(())
}

#[test]
fn system_message_bytes_are_counted_without_misclassifying_a_tail_update() -> TestResult {
    let mut body = request();
    body.as_object_mut().ok_or("object")?.remove("instructions");
    body["input"] =
        json!([{"role":"system","content":"pinned instructions"},{"role":"user","content":"task"}]);
    let previous = fingerprint(&body)?;
    assert!(previous.instructions_bytes > 0);
    body["input"]
        .as_array_mut()
        .ok_or("input")?
        .push(json!({"role":"system","content":"new instructions at the tail"}));
    let current = fingerprint(&body)?;
    assert!(current.instructions_bytes > previous.instructions_bytes);
    assert_eq!(current.compare(&previous), RequestDelta::AppendOnly);
    let durable = current.durable().ok_or("current fingerprint")?;
    let prior = previous.durable().ok_or("prior fingerprint")?;
    let comparison = durable.compare(&prior);
    assert!(comparison.append_only && comparison.changed_components.is_empty());
    body["input"][0]["content"] = json!("rewritten instructions");
    assert_eq!(
        fingerprint(&body)?.compare(&previous),
        RequestDelta::InputChanged { index: 0 }
    );
    Ok(())
}

#[test]
fn cache_headers_change_routing_even_when_the_body_is_identical() -> TestResult {
    let body = request();
    let prior = fingerprint(&body)?
        .with_routing(Some("session-one"), None)
        .ok_or("routing")?;
    for (session, turn) in [
        (Some("session-two"), None),
        (Some("session-one"), Some("opaque-route")),
        (None, None),
    ] {
        let changed = fingerprint(&body)?
            .with_routing(session, turn)
            .ok_or("routing")?;
        assert_eq!(changed.compare(&prior), RequestDelta::RoutingChanged);
        assert!(!format!("{changed:?}").contains("opaque-route"));
    }
    let unchanged = fingerprint(&body)?
        .with_routing(Some("session-one"), None)
        .ok_or("routing")?;
    assert_eq!(unchanged.compare(&prior), RequestDelta::Identical);
    Ok(())
}

#[test]
fn durable_fingerprint_tracks_tools_system_instructions_and_exact_append_boundary() -> TestResult {
    let body = json!({"model":"m","tools":[{"name":"shell"}],
        "messages":[{"role":"developer","content":"secret instruction"},{"role":"user","content":"private input"}]});
    let original = fingerprint(&body)?.durable().ok_or("durable fingerprint")?;
    let mut changed = body.clone();
    changed["tools"] = json!([{"name":"read"}]);
    let tools = fingerprint(&changed)?
        .durable()
        .ok_or("tools fingerprint")?;
    assert_ne!(tools.components().tools, original.components().tools);
    assert_eq!(
        tools.components().instructions,
        original.components().instructions
    );
    changed = body.clone();
    changed["messages"][0]["content"] = json!("different private instruction");
    let instructions = fingerprint(&changed)?
        .durable()
        .ok_or("instruction fingerprint")?;
    assert_eq!(
        instructions.components().instructions,
        original.components().instructions
    );
    assert_ne!(instructions.components().input, original.components().input);
    assert_eq!(instructions.stable_items(&original), 0);
    assert_eq!(
        instructions.compare(&original).changed_components,
        vec!["input"]
    );
    changed = body;
    changed["messages"]
        .as_array_mut()
        .ok_or("messages")?
        .push(json!({"role":"assistant","content":"answer"}));
    let append = fingerprint(&changed)?
        .durable()
        .ok_or("append fingerprint")?;
    assert_eq!(append.stable_items(&original), 2);
    assert_eq!(
        append.components().instructions,
        original.components().instructions
    );
    assert_eq!(format!("{append:?}"), "RequestCacheFingerprint { .. }");
    Ok(())
}

#[test]
fn appending_a_system_only_input_preserves_its_existing_prefix() -> TestResult {
    let mut body = json!({"model":"m", "input":[{"role":"developer","content":"first"}]});
    let prior = fingerprint(&body)?;
    body["input"]
        .as_array_mut()
        .ok_or("input")?
        .push(json!({"role":"system","content":"second"}));
    let current = fingerprint(&body)?;
    assert_eq!(current.compare(&prior), RequestDelta::AppendOnly);
    let comparison = current
        .durable()
        .ok_or("current")?
        .compare(&prior.durable().ok_or("prior")?);
    assert!(comparison.append_only && comparison.changed_components.is_empty());
    Ok(())
}

#[test]
fn gemini_contents_and_system_instruction_fingerprint_deltas(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = serde_json::json!({
        "systemInstruction": {"parts": [{"text": "base"}]},
        "tools": [{"functionDeclarations": [{"name": "read"}]}],
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
    });
    let appended = serde_json::json!({
        "systemInstruction": {"parts": [{"text": "base"}]},
        "tools": [{"functionDeclarations": [{"name": "read"}]}],
        "contents": [
            {"role": "user", "parts": [{"text": "hi"}]},
            {"role": "model", "parts": [{"text": "hello"}]}
        ]
    });
    let changed_inst = serde_json::json!({
        "systemInstruction": {"parts": [{"text": "changed"}]},
        "tools": [{"functionDeclarations": [{"name": "read"}]}],
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
    });
    let fp_base = RequestFingerprint::of(&base, &["google", "gemini-3-pro"], 128)
        .ok_or("base gemini fingerprint")?;
    let fp_appended = RequestFingerprint::of(&appended, &["google", "gemini-3-pro"], 200)
        .ok_or("appended gemini fingerprint")?;
    let fp_inst = RequestFingerprint::of(&changed_inst, &["google", "gemini-3-pro"], 140)
        .ok_or("changed inst gemini fingerprint")?;
    assert!(fp_base.instructions_bytes > 0);
    assert!(fp_base.tools_bytes > 0);
    assert_eq!(fp_appended.compare(&fp_base), RequestDelta::AppendOnly);
    assert_eq!(fp_inst.compare(&fp_base), RequestDelta::InstructionsChanged);
    Ok(())
}

#[test]
fn gemini_request_fingerprint_detects_tool_changes_prefix_rewrites_and_model_switches(
) -> Result<(), &'static str> {
    let base = serde_json::json!({
        "systemInstruction": {"parts": [{"text": "system-v1"}]},
        "tools": [{"functionDeclarations": [{"name": "read", "description": "Read a file"}]}],
        "contents": [
            {"role": "user", "parts": [{"text": "turn-1"}]},
            {"role": "model", "parts": [{"text": "reply-1"}]},
            {"role": "user", "parts": [{"text": "turn-2"}]}
        ]
    });
    let tools_changed = serde_json::json!({
        "systemInstruction": base["systemInstruction"],
        "tools": [{"functionDeclarations": [{"name": "read_file", "description": "Read a file"}]}],
        "contents": base["contents"]
    });
    let prefix_rewritten = serde_json::json!({
        "systemInstruction": base["systemInstruction"],
        "tools": base["tools"],
        "contents": [
            {"role": "user", "parts": [{"text": "turn-1-edited"}]},
            {"role": "model", "parts": [{"text": "reply-1"}]},
            {"role": "user", "parts": [{"text": "turn-2"}]}
        ]
    });
    let identical = base.clone();

    let fp_base = RequestFingerprint::of(&base, &["google", "gemini-3-pro"], 512)
        .ok_or("base gemini fingerprint")?;
    let fp_same = RequestFingerprint::of(&identical, &["google", "gemini-3-pro"], 512)
        .ok_or("same gemini fingerprint")?;
    let fp_tools = RequestFingerprint::of(&tools_changed, &["google", "gemini-3-pro"], 520)
        .ok_or("tools changed gemini fingerprint")?;
    let fp_rewritten = RequestFingerprint::of(&prefix_rewritten, &["google", "gemini-3-pro"], 525)
        .ok_or("rewritten gemini fingerprint")?;
    let fp_other_model = RequestFingerprint::of(&base, &["google", "gemini-3-flash"], 512)
        .ok_or("other model gemini fingerprint")?;

    assert_eq!(fp_same.compare(&fp_base), RequestDelta::Identical);
    assert_eq!(fp_tools.compare(&fp_base), RequestDelta::ToolsChanged);
    assert_ne!(fp_rewritten.compare(&fp_base), RequestDelta::AppendOnly);
    assert_eq!(
        fp_other_model.compare(&fp_base),
        RequestDelta::TargetChanged
    );
    assert!(fp_base.durable().is_some());
    Ok(())
}

#[test]
fn non_gemini_instructions_hash_matches_pre_gemini_field_set_exactly() -> Result<(), &'static str> {
    let body = serde_json::json!({
        "model": "claude-opus-5-5",
        "system": [{"type": "text", "text": "base instructions"}],
        "tools": [{"name": "read"}],
        "messages": [{"role": "user", "content": "hi"}]
    });
    let object = body.as_object().ok_or("object")?;
    let expected = hash_fields(object, ["instructions", "system"])
        .ok_or("expected hash")?
        .0;
    let fp = RequestFingerprint::of(&body, &["anthropic", "claude-opus-5-5"], 256)
        .ok_or("fingerprint")?;
    assert_eq!(fp.instructions, expected);
    Ok(())
}

fn test_model(provider: &str, model: &str) -> TestResult<grapt_types::ModelRef> {
    use grapt_types as t;
    let pr = t::ProviderId::new(provider).ok_or("p")?;
    let mo = t::ModelId::new(model).ok_or("m")?;
    let rec = t::ModelCatalogRecord::new(
        pr.clone(),
        mo.clone(),
        t::BaseModelId::new(model).ok_or("b")?,
        t::ModelFamilyId::new(provider).ok_or("f")?,
        None,
    );
    let cat = t::ModelCatalog::load(t::ModelCatalogVersion::new("t").ok_or("v")?, vec![rec])
        .ok_or("cat")?;
    Ok(t::ModelRef::from_catalog(
        cat.entry(&pr, &mo, None).ok_or("e")?,
    ))
}

fn text_item(role: crate::MessageRole, content: &str) -> crate::CodexInputItem {
    crate::CodexInputItem::Message(crate::InputMessage {
        role,
        content: content.into(),
    })
}

fn multi_turn_fixture() -> TestResult<Vec<Vec<crate::CodexInputItem>>> {
    use crate::{CodexInputItem as Item, CodexToolText, MessageRole as R, ToolName};
    let mut seq = vec![text_item(R::System, "base"), text_item(R::User, "t1")];
    let mut turns = vec![seq.clone()];
    for (id, path) in [("c1", "a.rs"), ("c2", "b.rs")] {
        let call = grapt_types::ToolCallId::new(id).ok_or("call")?;
        seq.extend([
            Item::ToolCall {
                call: call.clone(),
                tool: ToolName::new("read_file").ok_or("tool")?,
                arguments: CodexToolText::try_new(format!(r#"{{"path":"{path}"}}"#))?,
            },
            Item::ToolOutput {
                call,
                output: CodexToolText::try_new(format!("contents of {path}"))?,
                is_error: false,
            },
        ]);
        turns.push(seq.clone());
    }
    seq.extend([text_item(R::Assistant, "done"), text_item(R::User, "t4")]);
    turns.push(seq);
    Ok(turns)
}

#[test]
fn multi_turn_anthropic_and_compatible_breakpoints_report_append_only() -> TestResult {
    use crate::{
        AnthropicInstructionMode, AnthropicMessagesRequest, AnthropicPromptCache,
        CompatiblePromptCache, CompatibleProtocol, CompatibleReasoningReplay, EffortPolicy,
        MaxOutputTokens, OpenAiCompatibleRequest, ToolDefinition, ToolInputFormat,
    };
    let tool = ToolDefinition {
        input_format: ToolInputFormat::Json,
        name: "read_file".into(),
        description: Some("Read".into()),
        input_schema: r#"{"type":"object"}"#.into(),
    };
    let (mut prev_a, mut prev_c, mut last_a, mut last_c) = (None, None, Value::Null, Value::Null);
    for messages in &multi_turn_fixture()? {
        let wa = crate::routes::body::anthropic_body(&AnthropicMessagesRequest {
            web_search: None,
            uncached_system_suffix: None,
            effort: EffortPolicy::default(),
            model: test_model("anthropic", "claude-opus-5-5")?,
            messages: messages.clone(),
            max_tokens: MaxOutputTokens::new(4096).ok_or("max")?,
            instruction_mode: AnthropicInstructionMode::Epochs,
            thinking: None,
            prompt_cache: AnthropicPromptCache::StablePrefix {
                conversation: grapt_types::PromptCacheTtl::FiveMinutes,
            },
            tools: vec![tool.clone()],
            tool_choice: None,
        })?;
        let fpa = fingerprint(&wa)?;
        if let Some(p) = &prev_a {
            assert_eq!(fpa.compare(p), RequestDelta::AppendOnly);
            assert!(
                fpa.durable()
                    .ok_or("d")?
                    .compare(&p.durable().ok_or("p")?)
                    .append_only
            );
        }
        (last_a, prev_a) = (wa, Some(fpa));
        let wc = crate::routes::body::compatible_body(
            &OpenAiCompatibleRequest {
                model: test_model("openrouter", "anthropic/claude-opus-5-5")?,
                messages: messages.clone(),
                max_tokens: MaxOutputTokens::new(4096),
                prompt_cache: CompatiblePromptCache::AnthropicBreakpoints,
                reasoning_replay: CompatibleReasoningReplay::None,
                routing_session: None,
                tools: vec![tool.clone()],
                tool_choice: None,
            },
            CompatibleProtocol::OpenAi,
        )?;
        let fpc = fingerprint(&wc)?;
        if let Some(p) = &prev_c {
            assert_eq!(fpc.compare(p), RequestDelta::AppendOnly);
        }
        (last_c, prev_c) = (wc, Some(fpc));
    }
    let (prev, prev_c) = (prev_a.ok_or("prev")?, prev_c.ok_or("prev_c")?);
    for (field, expected) in [
        ("system", RequestDelta::InstructionsChanged),
        ("tools", RequestDelta::ToolsChanged),
    ] {
        let mut copy = last_a.clone();
        copy[field][0]
            .as_object_mut()
            .ok_or(field)?
            .remove("cache_control");
        assert_eq!(fingerprint(&copy)?.compare(&prev), expected);
    }
    last_a["messages"][0]["content"][0]["text"] = json!("edited");
    assert_eq!(
        fingerprint(&last_a)?.compare(&prev),
        RequestDelta::InputChanged { index: 0 }
    );
    // Negative cases: compatible leading system cache_control, extra text keys, nested tool_result.
    last_c["messages"][0]["content"][0]
        .as_object_mut()
        .ok_or("compat sys")?
        .remove("cache_control");
    assert_eq!(
        fingerprint(&last_c)?.compare(&prev_c),
        RequestDelta::InputChanged { index: 0 }
    );
    let plain = json!({"model":"m","messages":[{"role":"user","content":"hi"}]});
    let cited = json!({"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"hi","citations":[]}]}]});
    assert_eq!(
        fingerprint(&cited)?.compare(&fingerprint(&plain)?),
        RequestDelta::InputChanged { index: 0 }
    );
    let tr1 = json!({"model":"m","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":[{"type":"text","text":"a"}]}]}]});
    let tr2 = json!({"model":"m","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":[{"type":"text","text":"b"}]}]}]});
    assert_eq!(
        fingerprint(&tr2)?.compare(&fingerprint(&tr1)?),
        RequestDelta::InputChanged { index: 0 }
    );
    Ok(())
}

#[test]
fn mid_session_system_updates_stay_append_only_on_gemini_gemma_and_bedrock() -> TestResult {
    use crate::{BedrockConverseRequest, GoogleGeminiRequest, MaxOutputTokens, MessageRole as R};
    let t1 = vec![
        text_item(R::System, "base"),
        text_item(R::User, "u1"),
        text_item(R::System, "standing notice"),
        text_item(R::User, "start hook"),
    ];
    let mut t2 = t1.clone();
    t2.extend([
        text_item(R::Assistant, "a1"),
        text_item(R::System, "AGENTS.md updated"),
        text_item(R::User, "u2"),
        text_item(R::User, "submit hook"),
    ]);
    fn roles_of(arr: &Value) -> Vec<&str> {
        arr.as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["role"].as_str())
            .collect()
    }
    for model_name in ["gemini-3-pro", "gemma-3-27b"] {
        let mk = |messages| -> TestResult<Value> {
            Ok(crate::gemini::body(&GoogleGeminiRequest {
                model: test_model("google", model_name)?,
                messages,
                max_tokens: None,
                tools: Vec::new(),
                tool_choice: None,
            })?)
        };
        let (b1, b2) = (mk(t1.clone())?, mk(t2.clone())?);
        assert_eq!(b1.get("systemInstruction"), b2.get("systemInstruction"));
        assert_eq!(
            fingerprint(&b2)?.compare(&fingerprint(&b1)?),
            RequestDelta::AppendOnly
        );
        assert_eq!(roles_of(&b2["contents"]), ["user", "model", "user"]);
        assert!(b2["contents"][2]["parts"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("AGENTS.md updated")));
    }
    let mk_br = |messages| -> TestResult<Value> {
        Ok(crate::routes::bedrock::body(&BedrockConverseRequest {
            model: test_model("amazon-bedrock", "anthropic.claude-sonnet-5-5")?,
            messages,
            max_tokens: MaxOutputTokens::new(1024).ok_or("max")?,
            tools: Vec::new(),
            tool_choice: None,
        })?)
    };
    let cohere = |messages| -> TestResult<_> {
        Ok(crate::cohere::body(&crate::CohereChatRequest {
            model: test_model("cohere", "command-a")?,
            messages,
            max_tokens: None,
            tools: Vec::new(),
            tool_choice: None,
        })?)
    };
    let prior = fingerprint(&cohere(t1.clone())?)?;
    assert_eq!(
        fingerprint(&cohere(t2.clone())?)?.compare(&prior),
        RequestDelta::AppendOnly
    );
    let (br1, br2) = (mk_br(t1)?, mk_br(t2)?);
    assert_eq!(br1["system"], br2["system"]);
    assert_eq!(
        fingerprint(&br2)?.compare(&fingerprint(&br1)?),
        RequestDelta::AppendOnly
    );
    assert_eq!(roles_of(&br2["messages"]), ["user", "assistant", "user"]);
    assert!(br2["messages"][2]["content"][0]["text"]
        .as_str()
        .is_some_and(|t| t.contains("AGENTS.md updated")));
    Ok(())
}
