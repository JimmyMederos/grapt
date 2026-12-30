//! CODING-QUALITY-01 prompt caching: every request of one Session must extend
//! the one before it byte-for-byte, or a provider prefix cache cannot hit.
//! A scripted provider proves the bytes, never a real cache hit.
use super::*;

/// Set to a directory to keep the captured bodies for inspection.
const CAPTURE: &str = "GRAPT_PROMPT_CACHE_CAPTURE";

/// `later` repeats `earlier`: every field but `input` is equal, and the
/// earlier body's bytes up to the end of its last input item are a byte
/// prefix of the later body.
pub(super) fn assert_extends(earlier: &str, later: &str, label: &str) {
    let parse = |body: &str| -> serde_json::Value {
        serde_json::from_str(body)
            .unwrap_or_else(|error| panic!("{label}: body is not JSON: {error}"))
    };
    let (mut first, mut second) = (parse(earlier), parse(later));
    let field = if first.get("input").is_some() {
        "input"
    } else {
        "messages"
    };
    let items = |body: &mut serde_json::Value| -> Vec<serde_json::Value> {
        body.as_object_mut()
            .and_then(|object| object.remove(field))
            .and_then(|input| input.as_array().cloned())
            .unwrap_or_else(|| panic!("{label}: body has no input array"))
    };
    let (before, after) = (items(&mut first), items(&mut second));
    assert_eq!(first, second, "{label}: a field outside input changed");
    assert!(after.len() > before.len(), "{label}: no new items");
    for (index, item) in before.iter().enumerate() {
        assert_eq!(
            Some(item),
            after.get(index),
            "{label}: input item {index} changed between consecutive requests"
        );
    }
    let serialized = serde_json::to_string(&before)
        .unwrap_or_else(|error| panic!("{label}: input is not serializable: {error}"));
    let start = earlier
        .find(&format!("\"{field}\":{serialized}"))
        .unwrap_or_else(|| panic!("{label}: no exact serialized input array"));
    let close = start + field.len() + 3 + serialized.len() - 1;
    assert!(
        later.as_bytes().starts_with(&earlier.as_bytes()[..close]),
        "{label}: the later body does not start with the earlier body's bytes"
    );
}

/// Three user turns, the first two each reading a file through a tool.
#[test]
fn consecutive_requests_extend_the_previous_request_byte_for_byte() {
    let _journey = process_journey_custody();
    let root = root("prompt-cache-prefix");
    prepare(&root, 120_000);
    for name in ["a.txt", "b.txt"] {
        fs::write(root.join(name), format!("contents of {name}\n"))
            .unwrap_or_else(|error| panic!("read fixture write failed: {error}"));
    }
    let provider = ProviderFixture::start(vec![
        Script::ToolRead {
            call: "call_cache_a",
            path: "a.txt",
        },
        Script::SuccessText("read a"),
        Script::ToolRead {
            call: "call_cache_b",
            path: "b.txt",
        },
        Script::SuccessText("read b"),
        Script::SuccessText("answered"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let turns: [(&str, &str, Option<&str>); 3] = [
        ("msg_cache_one", "read a.txt", Some("call_cache_a")),
        ("msg_cache_two", "read b.txt", Some("call_cache_b")),
        ("msg_cache_three", "now answer", None),
    ];
    for (id, text, call) in turns {
        prompt(address, &session, id, text);
        if let Some(call) = call {
            compaction_continuity::approve(address, &session, call);
        }
        permission_residuals::wait_session_idle(address, &session);
    }
    child.stop_after_witness(&root);
    drop(child);
    let bodies = locked(&provider.bodies).clone();
    process_fixture::cleanup(&root);
    if let Some(directory) = std::env::var_os(CAPTURE) {
        let directory = Path::new(&directory);
        for (index, body) in bodies.iter().enumerate() {
            fs::write(directory.join(format!("request-{index}.json")), body)
                .unwrap_or_else(|error| panic!("capture write failed: {error}"));
        }
    }
    assert_eq!(bodies.len(), 5, "three turns make five provider requests");
    for index in 1..bodies.len() {
        assert_extends(
            &bodies[index - 1],
            &bodies[index],
            &format!("request {index} after request {}", index - 1),
        );
    }
}

/// A reasoning item, then a `read` call, as one Codex stream.
fn reasoning_then_read(call: &str, path: &str) -> Script {
    let arguments = serde_json::json!({ "path": path }).to_string();
    Script::Raw(format!(
        "data: {{\"type\":\"response.output_item.added\",\"item\":{{\"type\":\"reasoning\",\"id\":\"rs_cache\",\"summary\":[]}}}}\n\n\
         data: {{\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_cache\",\"delta\":\"plan\"}}\n\n\
         data: {{\"type\":\"response.reasoning_summary_text.done\",\"item_id\":\"rs_cache\"}}\n\n\
         data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"reasoning\",\"id\":\"rs_cache\",\"status\":\"completed\",\"summary\":[{{\"type\":\"summary_text\",\"text\":\"plan\"}}],\"encrypted_content\":\"CACHE_ENCRYPTED\"}}}}\n\n\
         data: {{\"type\":\"response.output_item.added\",\"item\":{{\"type\":\"function_call\",\"id\":\"item_{call}\",\"call_id\":\"{call}\",\"name\":\"read\"}}}}\n\n\
         data: {{\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"item_{call}\",\"delta\":{}}}\n\n\
         data: {{\"type\":\"response.function_call_arguments.done\",\"item_id\":\"item_{call}\"}}\n\n\
         data: {{\"type\":\"response.completed\",\"response\":{{\"usage\":{{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}}}}\n\n",
        serde_json::to_string(&arguments)
            .unwrap_or_else(|error| panic!("tool arguments encoding failed: {error}"))
    ))
}

/// The continuation after a tool call carries the model's reasoning item back
/// verbatim, in place before its call, so the request still extends the one
/// before it byte-for-byte.
#[test]
fn a_reasoning_item_is_carried_back_before_its_call_and_the_prefix_holds() {
    let _journey = process_journey_custody();
    let root = root("prompt-cache-reasoning");
    prepare(&root, 120_000);
    fs::write(root.join("a.txt"), "contents of a.txt\n")
        .unwrap_or_else(|error| panic!("read fixture write failed: {error}"));
    let provider = ProviderFixture::start(vec![
        reasoning_then_read("call_cache_reasoning", "a.txt"),
        Script::SuccessText("read a"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    prompt(address, &session, "msg_cache_reasoning", "read a.txt");
    compaction_continuity::approve(address, &session, "call_cache_reasoning");
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    drop(child);
    let bodies = locked(&provider.bodies).clone();
    process_fixture::cleanup(&root);
    assert_eq!(bodies.len(), 2, "a tool call and its continuation");
    let first: serde_json::Value = serde_json::from_str(&bodies[0])
        .unwrap_or_else(|error| panic!("first body is not JSON: {error}"));
    assert_eq!(
        first["include"],
        serde_json::json!(["reasoning.encrypted_content"])
    );
    let second: serde_json::Value = serde_json::from_str(&bodies[1])
        .unwrap_or_else(|error| panic!("second body is not JSON: {error}"));
    let input = second["input"]
        .as_array()
        .unwrap_or_else(|| panic!("continuation has no input: {second}"));
    let at = input
        .iter()
        .position(|item| item["type"] == "reasoning")
        .unwrap_or_else(|| panic!("the reasoning item was not carried back: {second}"));
    assert_eq!(
        input[at],
        serde_json::json!({
            "type": "reasoning",
            "id": "rs_cache",
            "summary": [{"type": "summary_text", "text": "plan"}],
            "encrypted_content": "CACHE_ENCRYPTED",
        })
    );
    assert_eq!(input[at + 1]["type"], "function_call", "{second}");
    assert_eq!(input[at + 1]["call_id"], "call_cache_reasoning");
    assert_eq!(input[at + 2]["type"], "function_call_output");
    assert_extends(
        &bodies[0],
        &bodies[1],
        "continuation after a reasoning tool call",
    );
}

/// A model its account catalog marks `use_responses_lite` keeps every turn's
/// reasoning in context (`reasoning.context: "all_turns"`); the same model
/// without the mark sends no reasoning context.
#[test]
fn a_responses_lite_model_asks_to_keep_reasoning_from_all_turns() {
    for lite in [true, false] {
        let _journey = process_journey_custody();
        let root = root(if lite {
            "prompt-cache-lite"
        } else {
            "prompt-cache-not-lite"
        });
        prepare(&root, 120_000);
        let mut row = serde_json::json!({"slug":"gpt-live", "visibility":"list",
            "context_window":128_000, "supported_reasoning_levels":[]});
        if lite {
            row["use_responses_lite"] = serde_json::json!(true);
            // Supporting summaries is not accepting the parameter: no summary.
            row["supports_reasoning_summaries"] = serde_json::json!(true);
            row["supports_reasoning_summary_parameter"] = serde_json::json!(false);
        }
        fs::write(
            root.join("account-models.json"),
            serde_json::json!({"models":[row]}).to_string(),
        )
        .unwrap_or_else(|error| panic!("account catalog write failed: {error}"));
        let provider = ProviderFixture::start(vec![Script::SuccessText("answered")]);
        let mut child = spawn(&root, provider.address);
        let address = await_ready(&root, &mut child);
        let session = create(address);
        prompt(address, &session, "msg_lite", "hello");
        permission_residuals::wait_session_idle(address, &session);
        child.stop_after_witness(&root);
        drop(child);
        let bodies = locked(&provider.bodies).clone();
        process_fixture::cleanup(&root);
        assert_eq!(bodies.len(), 1, "one prompt, one request");
        let body: serde_json::Value = serde_json::from_str(&bodies[0])
            .unwrap_or_else(|error| panic!("body is not JSON: {error}"));
        if lite {
            assert_eq!(
                body["reasoning"],
                serde_json::json!({"context":"all_turns"}),
                "a Responses Lite model keeps all turns' reasoning, and no summary \
                 where the route does not accept the parameter: {body}"
            );
        } else {
            assert!(body.get("reasoning").is_none(), "{body}");
        }
        assert!(body.get("parallel_tool_calls").is_none(), "{body}");
    }
}

/// Luna's shape on the Codex route (a reasoning-context capture): a
/// model whose catalog supports reasoning summaries is asked for one, and only
/// then answers a tool continuation with an encrypted reasoning item. That
/// item is carried back verbatim, before the answer it preceded, in the next
/// prompt's request.
#[test]
fn a_summary_model_carries_its_reasoning_into_the_next_request() {
    let _journey = process_journey_custody();
    let root = root("prompt-cache-summary");
    prepare(&root, 120_000);
    fs::write(
        root.join("account-models.json"),
        serde_json::json!({"models":[{"slug":"gpt-live", "visibility":"list",
            "context_window":128_000, "supported_reasoning_levels":[],
            "use_responses_lite": true, "supports_reasoning_summaries": true,
            "supports_reasoning_summary_parameter": true}]})
        .to_string(),
    )
    .unwrap_or_else(|error| panic!("account catalog write failed: {error}"));
    fs::write(root.join("a.txt"), "contents of a.txt\n")
        .unwrap_or_else(|error| panic!("read fixture write failed: {error}"));
    let answer = Script::Raw(
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_luna\",\"summary\":[],\"encrypted_content\":\"LUNA_ENCRYPTED\"}}\n\n\
         data: {\"type\":\"response.output_text.delta\",\"delta\":\"read a\"}\n\n\
         data: {\"type\":\"response.output_text.done\"}\n\n\
         data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
            .to_owned(),
    );
    let provider = ProviderFixture::start(vec![
        Script::ToolRead {
            call: "call_summary_a",
            path: "a.txt",
        },
        answer,
        Script::SuccessText("answered"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    for (id, text, call) in [
        ("msg_summary_one", "read a.txt", Some("call_summary_a")),
        ("msg_summary_two", "now answer", None),
    ] {
        prompt(address, &session, id, text);
        if let Some(call) = call {
            compaction_continuity::approve(address, &session, call);
        }
        permission_residuals::wait_session_idle(address, &session);
    }
    child.stop_after_witness(&root);
    drop(child);
    let bodies = locked(&provider.bodies).clone();
    process_fixture::cleanup(&root);
    assert_eq!(
        bodies.len(),
        3,
        "a tool call, its continuation, the next prompt"
    );
    for body in &bodies {
        let body: serde_json::Value =
            serde_json::from_str(body).unwrap_or_else(|error| panic!("body is not JSON: {error}"));
        assert_eq!(
            body["reasoning"],
            serde_json::json!({"context":"all_turns","summary":"auto"}),
            "constant within the Session: {body}"
        );
    }
    let next: serde_json::Value = serde_json::from_str(&bodies[2])
        .unwrap_or_else(|error| panic!("body is not JSON: {error}"));
    let input = next["input"]
        .as_array()
        .unwrap_or_else(|| panic!("next request has no input: {next}"));
    let at = input
        .iter()
        .position(|item| item["type"] == "reasoning")
        .unwrap_or_else(|| panic!("the reasoning item was not carried back: {next}"));
    assert_eq!(
        input[at],
        serde_json::json!({"type":"reasoning","id":"rs_luna","summary":[],"encrypted_content":"LUNA_ENCRYPTED"})
    );
    assert_eq!(input[at + 1]["role"], "assistant", "{next}");
    assert_extends(
        &bodies[1],
        &bodies[2],
        "next prompt after a summarized answer",
    );
}

/// Codex routing survives tool continuation and rotates between submitted turns.
/// The public Responses route ignores the same response headers.
#[test]
fn turn_state_is_carried_between_user_turns_in_one_session(
) -> Result<(), Box<dyn std::error::Error>> {
    turn_state("chatgpt-codex")?;
    turn_state("openai-responses")
}

fn turn_state(family: &str) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root(&format!("prompt-cache-turn-state-{family}"));
    prepare(&root, 120_000);
    configure_provider_route(&root, family)?;
    fs::write(root.join("a.txt"), "contents of a.txt\n")?;
    let arguments = serde_json::json!({"path": "a.txt"});
    let read = provider_fixture::responses::tool_calls(&[("call_turn_state", "read", arguments)]);
    let provider = ProviderFixture::start(vec![
        Script::RawWithHeaders {
            headers: vec![("x-codex-turn-state", "TS_PRODUCT_A".to_owned())],
            body: read,
        },
        Script::SuccessText("read a"),
        Script::RawWithHeaders {
            headers: vec![("x-codex-turn-state", "TS_PRODUCT_B".to_owned())],
            body: SUCCESS.to_owned(),
        },
        Script::SuccessText("used the rotated token"),
        Script::SuccessText("different session"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let other = create(address);
    for (id, text, call) in [
        ("msg_ts_one", "read a.txt", Some("call_turn_state")),
        ("msg_ts_two", "now answer", None),
        ("msg_ts_three", "give the final answer", None),
    ] {
        prompt(address, &session, id, text);
        if let Some(call) = call {
            compaction_continuity::approve(address, &session, call);
        }
        permission_residuals::wait_session_idle(address, &session);
    }
    json(
        address,
        "POST",
        &format!("/api/session/{other}/prompt"),
        r#"{"text":"another session","delivery":"queue","resume":true}"#,
    );
    permission_residuals::wait_session_idle(address, &other);
    child.stop_after_witness(&root);
    drop(child);
    let heads = locked(&provider.heads).clone();
    process_fixture::cleanup(&root);
    let tokens = heads
        .iter()
        .map(|head| {
            head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("x-codex-turn-state")
                    .then(|| value.trim())
            })
        })
        .collect::<Vec<_>>();
    let codex = family == "chatgpt-codex";
    for head in &heads {
        assert_eq!(
            head.lines()
                .filter_map(|line| line.split_once(':'))
                .any(|(name, _)| { name.eq_ignore_ascii_case("chatgpt-account-id") }),
            codex,
            "the fixture sent a request on the wrong route for {family}"
        );
    }
    let expected = if codex {
        [
            None,
            Some("TS_PRODUCT_A"),
            Some("TS_PRODUCT_A"),
            Some("TS_PRODUCT_B"),
            None,
        ]
    } else {
        [None; 5]
    };
    assert_eq!(tokens, expected, "routing headers for {family}");
    Ok(())
}

/// Two fresh Sessions, each in its own directory, send byte-identical tools
/// and instructions as one opening `developer` block. What names the Session
/// or its directory follows in a single `user` item, so a provider can reuse
/// everything before it across Sessions.
#[test]
fn fresh_sessions_in_different_directories_share_the_developer_block(
) -> Result<(), Box<dyn std::error::Error>> {
    for family in ["chatgpt-codex", "openai-responses"] {
        fresh_sessions_share_the_developer_block(family)?;
    }
    Ok(())
}

fn fresh_sessions_share_the_developer_block(
    family: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root(&format!("prompt-cache-cross-session-{family}"));
    prepare(&root, 120_000);
    configure_provider_route(&root, family)?;
    let home = skill_activation::install_skills(&root);
    // The user's own instructions, which the block must cover, are the same
    // file whatever the directory.
    let config = root.join("user-config");
    fs::create_dir_all(&config)?;
    fs::write(
        config.join("AGENTS.md"),
        "XSESSION-USER-RULES: keep tests green.\n",
    )?;
    let provider = ProviderFixture::start(vec![
        Script::SuccessText("first"),
        Script::SuccessText("second"),
    ]);
    let mut child = spawn_with(
        &root,
        provider.address,
        &[
            ("GRAPT_TEST_HOME", &home),
            ("GRAPT_CONFIG_DIR", config.to_str().ok_or("config path")?),
        ],
    );
    let address = await_ready(&root, &mut child);
    let mut opened = Vec::new();
    for name in ["one", "two"] {
        let directory = root.join(name);
        fs::create_dir(&directory)?;
        let session = create_in(address, &directory);
        prompt(address, &session, &format!("msg_cross_{name}"), "hello");
        permission_residuals::wait_session_idle(address, &session);
        opened.push((session, directory.display().to_string()));
    }
    child.stop_after_witness(&root);
    drop(child);
    let bodies = locked(&provider.bodies).clone();
    process_fixture::cleanup(&root);
    assert_eq!(bodies.len(), 2, "one request per Session");
    let mut shared = Vec::new();
    for (sent, (session, directory)) in bodies.iter().zip(&opened) {
        let body: serde_json::Value = serde_json::from_str(sent)?;
        let input = body["input"].as_array().ok_or("no input")?;
        let (block, rest) = input.split_at(
            (input.iter())
                .take_while(|item| item["role"] == "developer")
                .count(),
        );
        assert_eq!(rest[0]["role"], "user", "{body}");
        assert_eq!(
            rest[1],
            serde_json::json!({"role":"user","content":"hello"})
        );
        // Compared decoded: a Windows path is escaped in the serialized body.
        let says = |items: &[serde_json::Value], text: &str| {
            let mut contents = items.iter().filter_map(|item| item["content"].as_str());
            contents.any(|content| content.contains(text))
        };
        for own in [session, directory, "Working directory: ", "UTC date: "] {
            assert!(says(&rest[..1], own) && !says(block, own), "{own}: {body}");
        }
        for common in ["XSESSION-USER-RULES", "use the skill tool to discover it"] {
            assert!(says(block, common), "{common} must be shared: {body}");
        }
        assert!(!input.iter().any(|item| item["role"] == "system"), "{body}");
        let (tools, block) = (body["tools"].to_string(), serde_json::to_string(block)?);
        let opening = block.trim_end_matches(']');
        assert!(sent.contains(&tools) && sent.contains(opening), "{sent}");
        shared.push((tools, block));
    }
    assert_eq!(shared[0], shared[1]);
    Ok(())
}

#[test]
fn dynamic_annotations_survive_turns_steer_and_restart() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    for family in [
        "openai-responses",
        "openai-compatible",
        "anthropic",
        "chatgpt-codex",
    ] {
        annotation_journey(family)?;
    }
    Ok(())
}

fn annotation_journey(family: &str) -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json as value;
    const MODEL: &str = "claude-opus-5-5";
    const ROUTER: &str = "openai/gpt-6-luna";
    const CALL: &str = "call_anchored";
    let root = root(&format!("prompt-cache-annotations-{family}"));
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    configure_annotations(&root, family, MODEL, ROUTER)?;
    let text = || match family {
        "anthropic" => context_quality::anthropic_text("answered", value!({"input_tokens":20})),
        "openai-compatible" => Script::CompatibleSuccess,
        _ => Script::SuccessText("answered"),
    };
    let Script::Raw(body) = (match family {
        "anthropic" => context_quality::anthropic_read(CALL, "a.txt", value!({"input_tokens":20})),
        "openai-compatible" => compatible_cache::compatible_read(CALL, "a.txt"),
        _ => Script::Raw(provider_fixture::responses::tool_calls(&[(
            CALL,
            "read",
            value!({"path":"a.txt"}),
        )])),
    }) else {
        return Err("expected a raw tool stream".into());
    };
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let held = Script::HeldRaw {
        body,
        entered: entered.clone(),
        release: release.clone(),
    };
    // Provide enough removable assistant history for a productive manual compaction.
    let first = if family == "openai-responses" {
        Script::text_unmetered(&"earlier findings ".repeat(800))
    } else {
        text()
    };
    let provider = ProviderFixture::start(vec![first, held, text(), text()]);
    let mut child = process_fixture::spawn_controlled(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    if family == "anthropic" {
        context_quality::select_anthropic_model(address, &session, MODEL);
    } else if family == "openai-compatible" {
        compatible_cache::select_openrouter(address, &session, ROUTER);
    }
    prompt(address, &session, "msg_anchor_first", "initial question");
    permission_residuals::wait_session_idle(address, &session);
    prompt(address, &session, "msg_anchor_second", "read a.txt");
    entered.wait();
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_anchor_steer","text":"steer now","delivery":"steer","resume":true}"#,
    );
    release.wait();
    permission_residuals::wait_session_idle(address, &session);
    child.stop_cleanly(&root)?;
    let mut child = process_fixture::spawn_controlled(&root, provider.address);
    let address = await_ready(&root, &mut child);
    prompt(address, &session, "msg_anchor_restart", "after restart");
    permission_residuals::wait_session_idle(address, &session);
    assert_anchored_fingerprints(&root, &session)?;
    assert_anchored_bodies(&mut locked(&provider.bodies).clone(), family, CALL)?;
    if family == "openai-responses" {
        provider.append(vec![
            Script::SuccessText("## Objective\n- Keep the file notes. EPOCH_SUMMARY"),
            text(),
            text(),
        ]);
        json(
            address,
            "POST",
            &format!("/api/session/{session}/compact"),
            "{}",
        );
        for id in ["msg_anchor_compact", "msg_anchor_next"] {
            prompt(address, &session, id, id);
            permission_residuals::wait_session_idle(address, &session);
        }
        let bodies = locked(&provider.bodies);
        assert_eq!(bodies.len(), 7);
        assert!(bodies[5].contains("EPOCH_SUMMARY"));
        assert!(!bodies[5].contains("submit-marker-1"));
        assert_eq!(bodies[5].matches("submit-marker-").count(), 1);
        assert_eq!(bodies[6].matches("session-marker").count(), 1);
        assert_extends(&bodies[5], &bodies[6], family);
    }
    child.stop_cleanly(&root)?;
    if family == "openai-responses" {
        let (_, anchors) = notice_rows(&root, &session)?;
        assert_eq!(
            anchors, 6,
            "manual compaction preview must not anchor the prompt twice"
        );
    }
    Ok(())
}

fn configure_annotations(
    root: &Path,
    family: &str,
    model: &str,
    router: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if family == "anthropic" {
        anthropic_epochs::prepare_epoch_root(root, model)?;
    } else {
        prepare(root, 120_000);
        if family == "openai-compatible" {
            compatible_cache::configure_openrouter(root, router);
        } else {
            configure_provider_route(root, family)?;
        }
    }
    fs::write(root.join("a.txt"), "anchor data ".repeat(500))?;
    let broken = root.join(".agents/skills/broken");
    fs::create_dir_all(&broken)?;
    fs::write(broken.join("SKILL.md"), "---\ndescription: [broken\n---\n")?;
    annotation_hooks(root, true)
}

pub(super) fn annotation_hooks(
    root: &Path,
    submit: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::{json as value, Value};
    let profile = root.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&profile)?)?;
    let script = r#"import json, sys, pathlib
note = 'session-marker'
if json.load(sys.stdin)['hook_event_name'] == 'UserPromptSubmit':
    p = pathlib.Path(sys.argv[1])
    p.write_text((p.read_text() if p.exists() else '') + 'x')
    note = 'submit-marker-' + str(len(p.read_text()))
print(json.dumps({'hookSpecificOutput': {'additionalContext':note}}))"#;
    config["hook_commands"] = value!({"note":{"command":[lifecycle_hooks::python()?, "-I", "-c", script, root.join("count")]}});
    config["hooks"] = value!({"SessionStart":["note"]});
    if submit {
        config["hooks"]["UserPromptSubmit"] = value!(["note"]);
    }
    fs::write(profile, config.to_string())?;
    Ok(())
}

fn assert_anchored_bodies(
    bodies: &mut [String],
    family: &str,
    call: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(bodies.len(), 4, "{family}");
    for (index, body) in bodies.iter_mut().enumerate() {
        for marker in [
            "session-marker",
            "core/skill-guidance is temporarily unavailable",
            &format!("submit-marker-{}", index + 1),
        ] {
            assert_eq!(body.matches(marker).count(), 1, "{family} {index} {marker}");
        }
        if family == "anthropic" {
            // Breakpoints follow the growing tail. Compare every content byte.
            *body = context_quality::unmarked(serde_json::from_str(body)?).to_string();
        }
    }
    assert!(bodies[2].contains("steer now") && bodies[2].contains(call));
    for pair in bodies.windows(2) {
        assert_extends(&pair[0], &pair[1], family);
    }
    Ok(())
}

// Live diagnostics reset on restart. Compare the provider's durable input
// fingerprints across that boundary, including Anthropic's rolling markers.
pub(super) fn notice_rows(root: &Path, session: &str) -> rusqlite::Result<(i64, i64)> {
    let db = rusqlite::Connection::open_with_flags(
        root.join("database.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.query_row(
        "SELECT COUNT(*) FILTER (WHERE json_extract(data, '$.kind') = 'mcp-unavailable'),
                    COUNT(*) FILTER (WHERE json_extract(data, '$.kind') = 'turn-context')
             FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type = 'session.notice.recorded.1'",
        [session],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

fn assert_anchored_fingerprints(
    root: &Path,
    session: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use rusqlite::{Connection, OpenFlags};
    let db = Connection::open_with_flags(
        root.join("database.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut query = db.prepare("SELECT data FROM event WHERE aggregate_id=?1 AND type='session.request.cache.2' ORDER BY seq")?;
    let mut fingerprints = Vec::new();
    for raw in query.query_map([session], |row| row.get::<_, String>(0))? {
        let fact = grapt_store::event::request_cache::decode_v2(&serde_json::from_str(&raw?)?)?;
        fingerprints.push(fact.fact.fingerprint.ok_or("missing fingerprint")?);
    }
    assert_eq!(fingerprints.len(), 4);
    for pair in fingerprints.windows(2) {
        let delta = pair[1].compare(&pair[0]);
        assert!(
            delta.append_only && delta.changed_components.is_empty(),
            "{delta:?}"
        );
    }
    Ok(())
}
