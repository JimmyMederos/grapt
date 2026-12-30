//! CONTEXT-QUALITY-01 J01: Anthropic prompt-cache markers on the ordinary
//! product path, captured as the exact bodies the loopback provider received.
//!
//! The markers and the usage below are wire and reporting evidence only. A
//! scripted provider cannot establish a real cache hit or a saving.

use super::*;
use process_fixture::ManagedChild;

const MARKER: &str = "cache_control";

/// A secondary Anthropic Messages account beside the fixture's primary one.
pub(super) fn configure_anthropic(root: &Path, context_window: u64) {
    let path = root.join("grapt.jsonc");
    let mut config: serde_json::Value = serde_json::from_slice(
        &fs::read(&path).unwrap_or_else(|error| panic!("config read failed: {error}")),
    )
    .unwrap_or_else(|error| panic!("config decode failed: {error}"));
    config["provider"]["accounts"] = serde_json::json!([{
        "id": "anthropic", "route": "route-anthropic", "account": "account-anthropic",
        "credential_version": "credential-anthropic-v1", "policy_version": "live-policy-v1",
        "protocol_family": "anthropic-messages", "endpoint": "https://api.anthropic.com/v1",
        "credential": "anthropic.credential", "discovery": "anthropic-account-models.json"
    }]);
    let write = |name: &str, value: &serde_json::Value| {
        fs::write(
            root.join(name),
            serde_json::to_vec(value).unwrap_or_else(|error| panic!("{name} encode: {error}")),
        )
        .unwrap_or_else(|error| panic!("{name} write failed: {error}"));
    };
    write("grapt.jsonc", &config);
    fs::write(root.join("anthropic.credential"), "anthropic-secret")
        .unwrap_or_else(|error| panic!("credential write failed: {error}"));
    let provider = |id: &str, model: &str, npm: &str, family: &str| {
        let mut models = serde_json::Map::new();
        models.insert(
            model.to_owned(),
            serde_json::json!({"id": model, "name": model, "family": family, "tool_call": true,
                "modalities": {"input": ["text"], "output": ["text"]},
                "limit": {"output": 32000}}),
        );
        serde_json::json!({"id": id, "name": id, "npm": npm, "models": models})
    };
    write(
        "model-catalog.json",
        &serde_json::json!({
            "openai": provider("openai", "gpt-live", "@ai-sdk/openai", "gpt-5"),
            "anthropic": provider("anthropic", "claude-live", "@ai-sdk/anthropic", "claude"),
        }),
    );
    write(
        "anthropic-account-models.json",
        &serde_json::json!({"models": [{
            "slug": "claude-live", "visibility": "list",
            "context_window": context_window, "supported_reasoning_levels": []
        }]}),
    );
}

pub(super) fn select_anthropic(address: SocketAddr, session: &str) {
    select_anthropic_model(address, session, "claude-live");
}

pub(super) fn select_anthropic_model(address: SocketAddr, session: &str, model: &str) {
    let (status, response) = request(
        address,
        "POST",
        &format!("/api/session/{session}/model"),
        &serde_json::json!({"model":{"providerID":"anthropic","id":model}}).to_string(),
    );
    assert_eq!(
        status,
        204,
        "selection refused: {}",
        String::from_utf8_lossy(&response)
    );
}

/// One Anthropic Messages event stream: the blocks, then the stop reason.
pub(super) fn anthropic_stream(
    blocks: &[serde_json::Value],
    stop: &str,
    usage: serde_json::Value,
) -> String {
    let mut frames = vec![serde_json::json!({"type": "message_start", "message": {
        "id": "msg_cq", "type": "message", "role": "assistant", "model": "claude-live",
        "content": [], "stop_reason": null, "usage": usage
    }})];
    for (index, block) in blocks.iter().enumerate() {
        let (start, delta) = match block["type"].as_str() {
            Some("thinking") => (
                serde_json::json!({"type": "thinking", "thinking": "", "signature": ""}),
                serde_json::json!({"type": "thinking_delta", "thinking": block["thinking"]}),
            ),
            Some("tool_use") => (
                serde_json::json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}),
                serde_json::json!({"type": "input_json_delta", "partial_json": block["input"].to_string()}),
            ),
            _ => (
                serde_json::json!({"type": "text", "text": ""}),
                serde_json::json!({"type": "text_delta", "text": block["text"]}),
            ),
        };
        frames.push(serde_json::json!({"type": "content_block_start", "index": index, "content_block": start}));
        frames.push(
            serde_json::json!({"type": "content_block_delta", "index": index, "delta": delta}),
        );
        if block["type"] == "thinking" {
            frames.push(
                serde_json::json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "signature_delta", "signature": block["signature"]}}),
            );
        }
        frames.push(serde_json::json!({"type": "content_block_stop", "index": index}));
    }
    frames.push(serde_json::json!({"type": "message_delta",
        "delta": {"stop_reason": stop}, "usage": {"output_tokens": 3}}));
    frames.push(serde_json::json!({"type": "message_stop"}));
    let mut stream = String::new();
    for frame in frames {
        stream.push_str("data: ");
        stream.push_str(&frame.to_string());
        stream.push_str("\n\n");
    }
    stream
}

pub(super) fn anthropic_read(call: &str, path: &str, usage: serde_json::Value) -> Script {
    Script::Raw(anthropic_stream(
        &[
            serde_json::json!({"type": "tool_use", "id": call, "name": "read", "input": {"path": path}}),
        ],
        "tool_use",
        usage,
    ))
}

pub(super) fn anthropic_thinking(thinking: &str, signature: &str) -> Script {
    Script::Raw(anthropic_stream(
        &[
            serde_json::json!({"type":"thinking","thinking":thinking,"signature":signature}),
            serde_json::json!({"type":"text","text":"done"}),
        ],
        "end_turn",
        serde_json::json!({"input_tokens":20}),
    ))
}

pub(super) fn anthropic_text(text: &str, usage: serde_json::Value) -> Script {
    Script::Raw(anthropic_stream(
        &[serde_json::json!({"type": "text", "text": text})],
        "end_turn",
        usage,
    ))
}

/// The body with every marker removed: the content a provider prefix covers.
pub(super) fn unmarked(mut value: serde_json::Value) -> serde_json::Value {
    match &mut value {
        serde_json::Value::Object(object) => {
            object.remove("cache_control");
            for child in object.values_mut() {
                *child = unmarked(child.take());
            }
        }
        serde_json::Value::Array(items) => {
            for child in items.iter_mut() {
                *child = unmarked(child.take());
            }
        }
        _ => {}
    }
    value
}

fn find_key<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    match value {
        serde_json::Value::Object(object) => object
            .get(key)
            .or_else(|| object.values().find_map(|child| find_key(child, key))),
        serde_json::Value::Array(items) => items.iter().find_map(|child| find_key(child, key)),
        _ => None,
    }
}

fn assistants(messages: &serde_json::Value) -> Vec<serde_json::Value> {
    messages["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["type"] == "assistant")
        .cloned()
        .collect()
}

/// A retried overload, three reads with reported cache usage, then text.
fn cache_chain() -> Vec<Script> {
    vec![
        // Retryable before any visible output: the retry must resend the
        // identical body, so a provider prefix cached by the first send stays valid.
        Script::Raw(
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n"
                .to_owned(),
        ),
        Script::Raw(anthropic_stream(
            &[
                serde_json::json!({"type":"thinking","thinking":"read the fixture","signature":"fixture-legacy-signature"}),
                serde_json::json!({"type":"tool_use","id":"toolu_cq_a","name":"read","input":{"path":"cq-a.txt"}}),
            ], "tool_use",
            serde_json::json!({"input_tokens":20,"cache_creation_input_tokens":1500,"cache_read_input_tokens":0}),
        )),
        anthropic_read(
            "toolu_cq_b",
            "cq-b.txt",
            serde_json::json!({"input_tokens": 10,
                "cache_creation_input_tokens": 60, "cache_read_input_tokens": 1500}),
        ),
        anthropic_read(
            "toolu_cq_c",
            "cq-c.txt",
            serde_json::json!({"input_tokens": 40,
                "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}),
        ),
        anthropic_text("Both files read.", serde_json::json!({"input_tokens": 30})),
    ]
}

/// Request `index` marks the last tool and the stable system block for one
/// hour, its message tail, and the previous request's final input.
fn assert_breakpoints(
    index: usize,
    body: &serde_json::Value,
    bodies: &[serde_json::Value],
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(body["model"], "claude-live");
    assert!(body.get("prompt_cache_key").is_none());
    let text = body.to_string();
    assert_eq!(
        text.matches(MARKER).count(),
        if index == 0 { 3 } else { 4 },
        "{text}"
    );
    let tools = body["tools"].as_array().ok_or("tools")?;
    let tool_marker = &tools.last().ok_or("tool")?["cache_control"]["type"];
    assert_eq!(tool_marker, "ephemeral");
    assert_eq!(tools.last().ok_or("tool")?["cache_control"]["ttl"], "1h");
    assert!(tools[..tools.len() - 1]
        .iter()
        .all(|tool| tool.get("cache_control").is_none()));
    let system = body["system"].as_array().ok_or("system blocks")?;
    assert_eq!(system.len(), 2);
    assert_eq!(
        system[0]["cache_control"],
        serde_json::json!({"type":"ephemeral","ttl":"1h"})
    );
    assert!(system[1].get("cache_control").is_none());
    let messages = body["messages"].as_array().ok_or("messages")?;
    let tail = messages
        .last()
        .and_then(|message| message["content"].as_array())
        .and_then(|content| content.last())
        .ok_or("tail block")?;
    assert_eq!(tail["cache_control"]["type"], "ephemeral");
    if let Some(previous) = index.checked_sub(1).and_then(|index| bodies.get(index)) {
        let previous_messages = previous["messages"].as_array().ok_or("previous messages")?;
        let anchor = messages
            .get(previous_messages.len() - 1)
            .and_then(|message| message["content"].as_array())
            .and_then(|content| content.last())
            .ok_or("previous input anchor")?;
        assert_eq!(anchor["cache_control"]["type"], "ephemeral");
    }
    Ok(())
}

/// Tools and system instructions retain the same content across the chain, and
/// every earlier request's messages are a prefix of the next request's.
fn assert_stable_growing_prefix(
    bodies: &[serde_json::Value],
) -> Result<(), Box<dyn std::error::Error>> {
    for pair in bodies.windows(2) {
        assert_eq!(
            unmarked(pair[0]["tools"].clone()),
            unmarked(pair[1]["tools"].clone())
        );
        assert_eq!(pair[0]["system"].to_string(), pair[1]["system"].to_string());
        let before = unmarked(pair[0]["messages"].clone());
        let after = unmarked(pair[1]["messages"].clone());
        let before = before.as_array().ok_or("before")?;
        let after = after.as_array().ok_or("after")?;
        assert!(after.len() > before.len());
        assert_eq!(after[..before.len()], before[..]);
    }
    Ok(())
}

/// Every durable usage observation's data, in commit order.
pub(super) fn observed_usage(
    root: &Path,
    label: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let store = EventStore::open(&root.join("database.sqlite3"), label)?;
    let mut statement = store
        .connection()
        .prepare("SELECT data FROM event WHERE type = 'session.usage.observed.2' ORDER BY seq")?;
    let observed = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(observed)
}

#[test]
fn cq_anthropic_coding_chain_marks_a_stable_growing_prefix_and_reports_cache_usage(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("cq-anthropic-cache");
    prepare(&root, 120_000);
    configure_anthropic(&root, 200_000);
    fs::write(root.join("cq-a.txt"), "alpha contents")?;
    fs::write(root.join("cq-b.txt"), "beta contents")?;
    fs::write(root.join("cq-c.txt"), "gamma contents")?;
    let broken_skill = root.join(".agents/skills/broken");
    fs::create_dir_all(&broken_skill)?;
    fs::write(
        broken_skill.join("SKILL.md"),
        "---\ndescription: [unterminated\n---\nbody\n",
    )?;
    let provider = ProviderFixture::start(cache_chain());
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    select_anthropic(address, &session);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_cq_cache","text":"read both files","delivery":"queue","resume":true}"#,
    );
    for call in ["toolu_cq_a", "toolu_cq_b", "toolu_cq_c"] {
        super::compaction_continuity::approve(address, &session, call);
    }
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 5);

    let mut heads = locked(&provider.heads).clone();
    let mut raw = locked(&provider.bodies).clone();
    assert_eq!(raw[0], raw[1], "a retry changed the request bytes");
    heads.remove(0);
    raw.remove(0);
    let bodies = raw
        .iter()
        .map(|body| serde_json::from_str::<serde_json::Value>(body))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(bodies.len(), 4);
    for (index, (head, body)) in heads.iter().zip(&bodies).enumerate() {
        assert!(head.starts_with("POST /messages "), "{head}");
        assert_breakpoints(index, body, &bodies)?;
    }
    assert_stable_growing_prefix(&bodies)?;
    assert!(bodies[0]["system"]
        .to_string()
        .contains("core/skill-guidance is temporarily unavailable"));
    for body in &bodies[1..] {
        assert!(body["messages"]
            .to_string()
            .contains("fixture-legacy-signature"));
    }

    // Provider-reported cache reads/writes reach the public message usage; a
    // reported zero stays zero and an absent cache report stays absent. The
    // retried first Step's usage is its successful attempt's: that attempt
    // only called a tool, and its tool terminal binds it to the Step message.
    let messages = json(
        address,
        "GET",
        &format!("/api/session/{session}/message?order=asc"),
        "",
    );
    let usage = assistants(&messages)
        .iter()
        .map(|row| row["observedUsage"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        usage,
        vec![
            serde_json::json!({"inputTotal": 1520, "inputFresh": 20,
                "cacheRead": 0, "cacheWrite": 1500, "output": 3}),
            serde_json::json!({"inputTotal": 1570, "inputFresh": 10,
                "cacheRead": 1500, "cacheWrite": 60, "output": 3}),
            serde_json::json!({"inputTotal": 40, "inputFresh": 40,
                "cacheRead": 0, "cacheWrite": 0, "output": 3}),
            serde_json::json!({"inputFresh": 30, "output": 3}),
        ],
        "{messages}"
    );
    child.stop_after_witness(&root);
    drop(child);
    let observed = observed_usage(&root, "cq-anthropic-usage")?;
    assert_eq!(observed.len(), 4, "{observed:?}");
    let retried: serde_json::Value = serde_json::from_str(&observed[0])?;
    for (key, count, provenance) in [
        ("cacheWriteInputTokens", 1500, "provider-reported"),
        ("cacheReadInputTokens", 0, "provider-reported"),
        ("inputFreshTokens", 20, "provider-reported"),
        ("inputTotalTokens", 1520, "provider-derived"),
    ] {
        let field = find_key(&retried, key).ok_or_else(|| format!("{key} missing: {retried}"))?;
        assert_eq!(field["count"], count, "{key}: {retried}");
        assert_eq!(field["provenance"], provenance, "{key}: {retried}");
    }
    process_fixture::cleanup(&root);
    Ok(())
}

// ---------------------------------------------------------------------------
// J03: a repository task across two compactions, a delayed correction and a
// restart. The scripted model cannot show semantic quality; this witnesses
// that the harness, not the summary, carries the user's own words and the
// completed effect into every later request, identically after a restart.
// ---------------------------------------------------------------------------

const LARGE_READ: usize = 36_000;
const FIRST_READS: [(&str, &str); 8] = [
    ("call_cq_first_1", "cq-1.txt"),
    ("call_cq_first_2", "cq-2.txt"),
    ("call_cq_first_3", "cq-3.txt"),
    ("call_cq_first_4", "cq-4.txt"),
    ("call_cq_first_5", "cq-5.txt"),
    ("call_cq_first_6", "cq-6.txt"),
    ("call_cq_first_7", "cq-7.txt"),
    ("call_cq_first_8", "cq-8.txt"),
];
const SECOND_READS: [(&str, &str); 8] = [
    ("call_cq_second_1", "cq-1.txt"),
    ("call_cq_second_2", "cq-2.txt"),
    ("call_cq_second_3", "cq-3.txt"),
    ("call_cq_second_4", "cq-4.txt"),
    ("call_cq_second_5", "cq-5.txt"),
    ("call_cq_second_6", "cq-6.txt"),
    ("call_cq_second_7", "cq-7.txt"),
    ("call_cq_second_8", "cq-8.txt"),
];
const OBJECTIVE: &str =
    "Rename alpha to beta in src/lib.rs and src/util.rs. Never modify NOTES.md.";
const CORRECTION: &str =
    "Correction: rename alpha to gamma instead of beta. NOTES.md stays untouched.";
const EDIT_ARGUMENTS: &str = r#"{"path":"src/lib.rs","old_text":"alpha","new_text":"beta"}"#;

/// One Responses function call with exact argument text.
pub(super) fn responses_call(call: &str, tool: &str, arguments: &str) -> Script {
    let encoded = serde_json::to_string(arguments)
        .unwrap_or_else(|error| panic!("arguments encoding failed: {error}"));
    Script::Raw(format!(
        "data: {{\"type\":\"response.output_item.added\",\"item\":{{\"type\":\"function_call\",\"id\":\"item_{call}\",\"call_id\":\"{call}\",\"name\":\"{tool}\"}}}}\n\n\
         data: {{\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"item_{call}\",\"delta\":{encoded}}}\n\n\
         data: {{\"type\":\"response.function_call_arguments.done\",\"item_id\":\"item_{call}\"}}\n\n\
         data: {{\"type\":\"response.completed\",\"response\":{{\"usage\":{{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}}}}\n\n"
    ))
}

/// The deterministic settled-tool ledger in a captured Responses request.
fn ledger(body: &serde_json::Value) -> Option<String> {
    body["input"].as_array()?.iter().find_map(|item| {
        let content = item["content"].as_str()?;
        (item["role"] == "user" && content.starts_with("[Harness-retained settled tool calls"))
            .then(|| content.to_owned())
    })
}

/// Original user messages precede the labelled continuation summary. The
/// current input and exact tail follow it and are not part of this prefix.
fn originals(body: &serde_json::Value) -> Option<Vec<String>> {
    let items = body["input"].as_array()?;
    let end = items.iter().position(|item| {
        item["role"] == "assistant"
            && item["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("[Model-written continuation summary."))
    })?;
    Some(
        items[..end]
            .iter()
            .filter_map(|item| {
                let content = item["content"].as_str()?;
                (item["role"] == "user" && !content.starts_with("[Harness-retained"))
                    .then(|| content.to_owned())
            })
            .collect(),
    )
}

/// When `CQ_EVALUATION_TRACE` names a file, write this run's exact request
/// bodies, per-message usage provenance and task outcome to it: the
/// deterministic result of the bounded evaluation task in
/// `docs/context-quality/EVALUATION.md`.
fn export_evaluation_trace(
    root: &Path,
    address: SocketAddr,
    session: &str,
    bodies: &[serde_json::Value],
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(target) = std::env::var_os("CQ_EVALUATION_TRACE") else {
        return Ok(());
    };
    let messages = json(
        address,
        "GET",
        &format!("/api/session/{session}/message?order=asc"),
        "",
    );
    let usage = messages["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["type"] == "assistant")
        .map(|row| serde_json::json!({"id": row["id"], "observedUsage": row["observedUsage"]}))
        .collect::<Vec<_>>();
    let trace = serde_json::json!({
        "schema": "context-quality-evaluation-trace/v1",
        "task": "cq-repository-task",
        "provider": "loopback scripted Responses fixture; usage values are scripted, not measured",
        "requests": bodies,
        "usage": usage,
        "outcome": {
            "src/lib.rs": fs::read_to_string(root.join("src/lib.rs"))?,
            "src/util.rs": fs::read_to_string(root.join("src/util.rs"))?,
            "NOTES.md": fs::read_to_string(root.join("NOTES.md"))?,
            "compactions": super::compaction_continuity::compactions(&messages).len(),
        },
    });
    let encoded = serde_json::to_vec_pretty(&trace)?;
    assert!(
        encoded.len() <= 8 * 1024 * 1024,
        "evaluation trace exceeds its bound"
    );
    fs::write(target, encoded)?;
    Ok(())
}

/// Two compacting read windows around an edit, a correction, and a status
/// report on each side of a restart.
fn repository_task() -> Vec<Script> {
    vec![
        Script::ToolReads {
            calls: FIRST_READS.to_vec(),
        },
        Script::Output(5_645),
        responses_call("call_cq_edit", "edit", EDIT_ARGUMENTS),
        Script::SuccessText("renamed alpha to beta in src/lib.rs"),
        Script::ToolReads {
            calls: SECOND_READS.to_vec(),
        },
        Script::Output(5_645),
        Script::SuccessText("switching to gamma"),
        Script::SuccessText("status before restart"),
        Script::SuccessText("status after restart"),
    ]
}

/// A one-shot compaction summary request.
fn is_summary(body: &serde_json::Value) -> bool {
    body.to_string().contains(SUMMARY_REQUEST)
}

/// J01 across compaction and restart: coding requests keep one tool list and
/// one session cache key, so the cacheable tool prefix is not invalidated by
/// either. The one-shot summaries share the coding requests' cache key.
fn assert_one_coding_affinity(bodies: &[serde_json::Value]) {
    let coding = bodies
        .iter()
        .filter(|body| !is_summary(body))
        .collect::<Vec<_>>();
    assert_eq!(coding.len(), 7);
    for body in &coding {
        assert_eq!(body["tools"].to_string(), coding[0]["tools"].to_string());
        assert_eq!(body["prompt_cache_key"], coding[0]["prompt_cache_key"]);
        assert!(body["prompt_cache_key"].is_string());
    }
    for body in bodies.iter().filter(|body| is_summary(body)) {
        assert_eq!(body["prompt_cache_key"], coding[0]["prompt_cache_key"]);
    }
}

/// Every coding request after the first compaction carries the facts; the
/// objective's exact words survive both summaries.
fn assert_objective_survives(
    bodies: &[serde_json::Value],
) -> Result<(), Box<dyn std::error::Error>> {
    for (index, body) in bodies.iter().enumerate().skip(2) {
        if is_summary(body) {
            continue;
        }
        let retained = originals(body)
            .ok_or_else(|| format!("request {index} lost its original-user prefix"))?;
        assert!(
            body["input"].as_array().is_some_and(|items| items
                .iter()
                .any(|item| item["role"] == "user" && item["content"] == OBJECTIVE)),
            "request {index} lost the objective's exact original words: {retained:?}"
        );
    }
    Ok(())
}

/// The requests before and after restart carry the same originals and tool
/// ledger, the completed edit, and the verbatim correction after the
/// objective it supersedes.
fn assert_restart_keeps_task_state(
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let retained = originals(after).ok_or("the post-restart request lost its originals")?;
    assert_eq!(
        originals(before),
        Some(retained.clone()),
        "restart changed original-user prefix"
    );
    assert!(retained.iter().any(|content| content == OBJECTIVE));
    let effects = ledger(after).ok_or("the post-restart request lost its tool ledger")?;
    assert_eq!(
        ledger(before),
        Some(effects.clone()),
        "restart changed the tool ledger"
    );
    assert!(
        effects.contains(&format!("- edit {EDIT_ARGUMENTS} -> completed")),
        "the completed edit is not recorded: {effects}"
    );
    assert!(
        after["input"].as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["role"] == "user" && item["content"] == CORRECTION)),
        "the delayed correction is not verbatim in the request"
    );
    let text = after.to_string();
    let (Some(objective_at), Some(correction_at)) =
        (text.find(&OBJECTIVE[..24]), text.find(&CORRECTION[..24]))
    else {
        return Err("the objective or its correction is missing".into());
    };
    assert!(
        objective_at < correction_at,
        "the correction does not follow the objective it supersedes"
    );
    Ok(())
}

#[test]
fn cq_repository_task_keeps_user_words_and_effects_across_compactions_and_restart(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("cq-repository-task");
    prepare(&root, 500_000);
    prepare_model_inventory(&root, 128_000);
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/lib.rs"), "pub fn alpha() {}\n")?;
    fs::write(root.join("src/util.rs"), "pub use crate::alpha;\n")?;
    fs::write(root.join("NOTES.md"), "release notes\n")?;
    for (_, path) in FIRST_READS {
        fs::write(root.join(path), text_lines(b'x', LARGE_READ))?;
    }
    let provider = ProviderFixture::start(repository_task());
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);

    prompt(address, &session, "msg_cq_objective", OBJECTIVE);
    let calls: Vec<_> = FIRST_READS.iter().map(|(call, _)| *call).collect();
    super::compaction_continuity::approve_batch(address, &session, &calls);
    super::compaction_continuity::approve(address, &session, "call_cq_edit");
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs"))?,
        "pub fn beta() {}\n"
    );

    prompt(address, &session, "msg_cq_correction", CORRECTION);
    let calls: Vec<_> = SECOND_READS.iter().map(|(call, _)| *call).collect();
    super::compaction_continuity::approve_batch(address, &session, &calls);
    permission_residuals::wait_session_idle(address, &session);
    prompt(address, &session, "msg_cq_before_restart", "Report status.");
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    drop(child);

    let mut restarted = spawn(&root, provider.address);
    let address = await_ready(&root, &mut restarted);
    prompt(
        address,
        &session,
        "msg_cq_after_restart",
        "Report status again.",
    );
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 9);

    let bodies = locked(&provider.bodies)
        .iter()
        .map(|body| serde_json::from_str::<serde_json::Value>(body))
        .collect::<Result<Vec<_>, _>>()?;
    let summaries = bodies.iter().filter(|body| is_summary(body)).count();
    assert_eq!(summaries, 2, "the task did not compact twice");
    assert_one_coding_affinity(&bodies);

    assert_objective_survives(&bodies)?;
    assert_restart_keeps_task_state(&bodies[7], &bodies[8])?;

    // The effect happened once and nothing replayed it.
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs"))?,
        "pub fn beta() {}\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("NOTES.md"))?,
        "release notes\n"
    );
    export_evaluation_trace(&root, address, &session, &bodies)?;
    restarted.stop_after_witness(&root);
    drop(restarted);
    process_fixture::cleanup(&root);
    Ok(())
}

// ---------------------------------------------------------------------------
// J04: the historic reread loop (context-reliability p0/p1-retention-3). A
// read too large for the working context forces a compaction before the model
// sees it; the model reads the same file again. Before this campaign the
// product compacted again for every repeat until an outer bound. Now a repeat
// is never summarized again: it goes out uncompacted
// while it fits the model window, and stops as a typed, actionable context
// failure, with history kept, only once it no longer does.
// ---------------------------------------------------------------------------

const SUMMARY_REQUEST: &str = "Output exactly the Markdown structure shown inside <template>";

/// The `session.step.failed` reasons the Session recorded, in order.
pub(super) fn step_failures(root: &Path) -> Vec<String> {
    let db = rusqlite::Connection::open_with_flags(
        root.join("database.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap_or_else(|error| panic!("store open failed: {error}"));
    db.prepare(
        "SELECT json_extract(data, '$.reason.failure') FROM event
         WHERE type LIKE 'session.step.failed%' ORDER BY seq",
    )
    .and_then(|mut query| {
        query
            .query_map([], |row| row.get(0))
            .and_then(|rows| rows.collect())
    })
    .unwrap_or_else(|error| panic!("step failures unreadable: {error}"))
}

#[test]
fn cq_identical_reread_that_no_longer_fits_stops_without_another_summary(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    // 54_000 - 16_384 - 4_096 leaves 33_520 byte-estimated units: one read of
    // the task file cannot fit, while the rebuilt request still does.
    let files = [("task.txt", text_lines(b't', LARGE_READ))];
    let scripts = vec![
        Script::ToolRead {
            call: "call_cq_loop_1",
            path: "task.txt",
        },
        Script::Output(2_000),
        Script::ToolRead {
            call: "call_cq_loop_2",
            path: "task.txt",
        },
        Script::Output(2_000),
        Script::ToolRead {
            call: "call_cq_loop_3",
            path: "task.txt",
        },
    ];
    let (root, provider, child, addr, ses) =
        start_session("cq-reread-loop", 500_000, 54_000, &files, scripts)?;
    prompt(addr, &ses, "msg_cq_loop", "Report what task.txt asks for.");
    for call in ["call_cq_loop_1", "call_cq_loop_2"] {
        super::compaction_continuity::approve(addr, &ses, call);
    }
    permission_residuals::wait_session_idle(addr, &ses);

    assert_eq!(provider.calls.load(Ordering::SeqCst), 3, "repeat compacted");
    let bodies = locked(&provider.bodies).clone();
    assert!(bodies[1].contains(SUMMARY_REQUEST));
    assert_eq!(
        bodies
            .iter()
            .filter(|b| b.contains(SUMMARY_REQUEST))
            .count(),
        1,
        "repeat summarized"
    );
    let second: serde_json::Value = serde_json::from_str(&bodies[2])?;
    let retained = ledger(&second).ok_or("no settled-tool ledger")?;
    assert!(
        retained.contains(r#"- read {"path":"task.txt"} -> completed, "#),
        "{retained}"
    );
    let page = messages_page(addr, &ses);
    let rendered = page.to_string();
    assert!(
        rendered.contains("\"executionFailure\":true")
            && rendered.contains("its context could not be prepared or reduced for this model"),
        "{rendered}"
    );
    let rows = page["data"].as_array().ok_or("history page")?;
    let notice = rows
        .iter()
        .find(|row| row["metadata"]["contextRepeated"] == true)
        .ok_or_else(|| format!("no context-repeated notice: {rendered}"))?;
    let text = notice["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("kept re-reading content it had already summarized")
            && text.contains("Start a new session, or narrow the task"),
        "{text}"
    );
    assert_eq!(
        super::compaction_continuity::compactions(&page).len(),
        1,
        "compaction count"
    );
    stop_child(child, &root);
    assert_eq!(step_failures(&root), ["compaction-no-progress"]);
    process_fixture::cleanup(&root);
    Ok(())
}

/// The other branch: a repeat that still fits the model window goes out
/// uncompacted, with no summary call, and the turn answers.
#[test]
fn cq_identical_reread_that_still_fits_goes_out_uncompacted(
) -> Result<(), Box<dyn std::error::Error>> {
    const READS: [(&str, &str); 2] = [("call_cq_fit_a", "a.txt"), ("call_cq_fit_b", "b.txt")];
    const REREADS: [(&str, &str); 2] = [("call_cq_fit_c", "a.txt"), ("call_cq_fit_d", "b.txt")];
    // Only plausible usage says that twice the reads still fit.
    let measured = |calls: [(&'static str, &'static str); 2]| Script::ToolReadsMeasured {
        calls: calls.to_vec(),
        bytes_per_token: 4,
    };
    let _journey = process_journey_custody();
    let (root, provider, child, address, session) = start_session(
        "cq-reread-fits",
        500_000,
        128_000,
        &[
            ("a.txt", text_lines(b'f', LARGE_READ)),
            ("b.txt", text_lines(b'f', LARGE_READ)),
        ],
        vec![
            measured(READS),
            measured(REREADS),
            Script::SuccessText("answered from the repeated reads"),
        ],
    )?;
    prompt(
        address,
        &session,
        "msg_cq_fit",
        "Report what a.txt and b.txt say.",
    );
    for window in [&READS, &REREADS] {
        let calls: Vec<_> = window.iter().map(|(call, _)| *call).collect();
        super::compaction_continuity::approve_batch(address, &session, &calls);
    }
    permission_residuals::wait_session_idle(address, &session);

    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 3, "reads, rereads, answer");
    assert_eq!(
        bodies
            .iter()
            .filter(|b| b.contains(SUMMARY_REQUEST))
            .count(),
        0,
        "repeat summarized"
    );
    assert!(
        bodies[2].contains(&"f".repeat(99)),
        "repeated reads omitted"
    );
    let rendered = messages_page(address, &session).to_string();
    assert!(
        rendered.contains("answered from the repeated reads")
            && !rendered.contains("\"executionFailure\":true"),
        "{rendered}"
    );
    stop_child(child, &root);
    assert!(step_failures(&root).is_empty(), "a Step failed");
    process_fixture::cleanup(&root);
    Ok(())
}

// ---------------------------------------------------------------------------
// J02 on the product path: with plausible provider usage (four request bytes
// per token), grouped reads that the byte bound would compact fit the
// calibrated count, so the next request goes out uncompacted. The model's
// advertised 80_480 stays the maximum; only the estimate of new bytes changes.
// ---------------------------------------------------------------------------

#[test]
fn cq_confirmed_usage_calibrates_admission_so_fitting_reads_are_not_compacted(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let reads = vec![
        ("call_cq_fit_1", "cq-fit-1.txt"),
        ("call_cq_fit_2", "cq-fit-2.txt"),
    ];
    let (root, provider, child, address, session) = start_session(
        "cq-calibrated-admission",
        120_000,
        80_480,
        &[
            ("cq-fit-1.txt", text_lines(b'f', LARGE_READ)),
            ("cq-fit-2.txt", text_lines(b'f', LARGE_READ)),
        ],
        vec![
            Script::ToolReadsMeasured {
                calls: reads.clone(),
                bytes_per_token: 4,
            },
            Script::SuccessText("both reads fit"),
            Script::SuccessText("the next prompt fit too"),
        ],
    )?;
    prompt(
        address,
        &session,
        "msg_cq_fit",
        "Compare the two fit files.",
    );
    let calls: Vec<_> = reads.iter().map(|(call, _)| *call).collect();
    super::compaction_continuity::approve_batch(address, &session, &calls);
    permission_residuals::wait_session_idle(address, &session);
    prompt_idle(
        address,
        &session,
        "msg_cq_fit_next",
        "Now list what differs.",
    );
    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 3, "a calibrated request was compacted");
    for body in &bodies {
        assert!(!body.contains(SUMMARY_REQUEST));
    }
    assert!(bodies[1].len() > 72_000, "{}", bodies[1].len());
    assert!(bodies[2].len() > 72_000, "{}", bodies[2].len());
    let rendered = messages_page(address, &session).to_string();
    assert!(
        rendered.contains("both reads fit") && rendered.contains("the next prompt fit too"),
        "{rendered}"
    );
    stop_child(child, &root);
    process_fixture::cleanup(&root);
    Ok(())
}

#[test]
fn an_image_only_prompt_reaches_anthropic_without_a_text_block(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("anthropic-image-only");
    prepare(&root, 120_000);
    configure_anthropic(&root, 200_000);
    let catalog = root.join("model-catalog.json");
    let mut models: serde_json::Value = serde_json::from_slice(&fs::read(&catalog)?)?;
    models["anthropic"]["models"]["claude-live"]["modalities"]["input"] =
        serde_json::json!(["text", "image"]);
    fs::write(catalog, models.to_string())?;

    let image = root.join("input.png");
    image::RgbaImage::from_pixel(2, 2, image::Rgba([20, 40, 60, 255])).save(&image)?;
    let encoded =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, fs::read(image)?);
    let provider = ProviderFixture::start(vec![anthropic_text(
        "image received",
        serde_json::json!({"input_tokens":20}),
    )]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    select_anthropic(address, &session);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        &serde_json::json!({"text":"","files":[{"uri":format!("data:image/png;base64,{encoded}")}]}).to_string(),
    );
    wait_calls(&provider.calls, 1);
    permission_residuals::wait_session_idle(address, &session);
    let bodies = locked(&provider.bodies);
    let request: serde_json::Value =
        serde_json::from_str(bodies.first().ok_or("no Anthropic request")?)?;
    let blocks = request["messages"][0]["content"]
        .as_array()
        .ok_or("no user content")?;
    assert_eq!(
        blocks.len(),
        1,
        "expected one content block for the image-only prompt"
    );
    assert_eq!(
        blocks.first().and_then(|block| block["type"].as_str()),
        Some("image")
    );
    drop(bodies);
    child.stop_after_witness(&root);
    drop(child);
    process_fixture::cleanup(&root);
    Ok(())
}

type StartedSession = (PathBuf, ProviderFixture, ManagedChild, SocketAddr, String);

fn start_session(
    name: &str,
    limit: u64,
    window: u64,
    files: &[(&str, Vec<u8>)],
    scripts: Vec<Script>,
) -> Result<StartedSession, Box<dyn std::error::Error>> {
    let dir = root(name);
    prepare(&dir, limit);
    start_prepared(dir, window, files, scripts)
}

fn start_prepared(
    dir: PathBuf,
    window: u64,
    files: &[(&str, Vec<u8>)],
    scripts: Vec<Script>,
) -> Result<StartedSession, Box<dyn std::error::Error>> {
    prepare_model_inventory(&dir, window);
    for (path, content) in files {
        fs::write(dir.join(path), content)?;
    }
    let provider = ProviderFixture::start(scripts);
    let mut child = spawn(&dir, provider.address);
    let address = await_ready(&dir, &mut child);
    let session = create(address);
    Ok((dir, provider, child, address, session))
}

fn messages_page(address: SocketAddr, session: &str) -> serde_json::Value {
    json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    )
}

fn prompt_idle(address: SocketAddr, session: &str, id: &str, text: &str) {
    prompt(address, session, id, text);
    permission_residuals::wait_session_idle(address, session);
}

fn prompt_read_idle(address: SocketAddr, session: &str, id: &str, text: &str, call: &str) {
    prompt(address, session, id, text);
    super::compaction_continuity::approve(address, session, call);
    permission_residuals::wait_session_idle(address, session);
}

fn stop_child(mut child: ManagedChild, root: &Path) {
    child.stop_after_witness(root);
    drop(child);
}

#[test]
fn cq_protected_minimum_unfittable_and_pre_commit_boundary(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    // 1. Protected minimum alone exceeds a tiny 16K context window -> ContextUnfittable.
    let (root_unfit, provider, child, address, session) = start_session(
        "cq-unfittable-minimum",
        500_000,
        16_384,
        &[],
        vec![
            Script::SuccessText("in-memory follow-up answered"),
            Script::SuccessText("post-restart follow-up answered"),
        ],
    )?;
    let oversized = format!("GOVERNING OBJECTIVE: {}", "x".repeat(48_000));
    prompt_idle(address, &session, "msg_cq_unfittable", &oversized);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let page = messages_page(address, &session);
    let rendered = page.to_string();
    assert!(
        rendered.contains("protected minimum") && rendered.contains("larger context window"),
        "{rendered}"
    );
    assert_eq!(super::compaction_continuity::compactions(&page).len(), 0);
    prompt_idle(address, &session, "msg_cq_follow_mem", "short follow-up");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let session_restart = create(address);
    prompt_idle(address, &session_restart, "msg_cq_unfittable_2", &oversized);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    stop_child(child, &root_unfit);
    let mut restarted = spawn(&root_unfit, provider.address);
    let restarted_addr = await_ready(&root_unfit, &mut restarted);
    prompt_idle(
        restarted_addr,
        &session_restart,
        "msg_cq_follow_restart",
        "post-restart follow-up",
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    stop_child(restarted, &root_unfit);
    assert_eq!(
        step_failures(&root_unfit),
        ["context-unfittable", "context-unfittable"]
    );
    process_fixture::cleanup(&root_unfit);

    // 2. Reject the oversized model text and commit only the fitting checkpoint.
    let (root_pre, provider, child, address, session) = start_session(
        "cq-precommit-unfit",
        500_000,
        // The effective window leaves 36,032 input units after reserve and
        // headroom. The numbered read alone exceeds that limit.
        56_320,
        &[("big.txt", text_lines(b'b', LARGE_READ))],
        vec![
            Script::ToolRead {
                call: "call_pre_big",
                path: "big.txt",
            },
            // Smaller than the removed read, but the rebuilt request must
            // still overflow even when admission discounts the fixed envelope.
            Script::Output(32_000),
            Script::SuccessText("answered with the fitting checkpoint"),
        ],
    )?;
    prompt_read_idle(
        address,
        &session,
        "msg_cq_precommit",
        "Inspect big.txt.",
        "call_pre_big",
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    let bodies = locked(&provider.bodies).clone();
    assert!(bodies[1].contains(SUMMARY_REQUEST) && bodies[1].contains(&"b".repeat(99)));
    assert!(!bodies[2].contains(&"x".repeat(512)));
    let page = messages_page(address, &session);
    let compactions = super::compaction_continuity::compactions(&page);
    assert_eq!(compactions.len(), 1);
    assert_eq!(compactions[0]["metadata"]["deterministicFallback"], true);
    assert!(page
        .to_string()
        .contains("continued with a limited checkpoint"));
    assert!(page
        .to_string()
        .contains("answered with the fitting checkpoint"));
    stop_child(child, &root_pre);
    process_fixture::cleanup(&root_pre);
    Ok(())
}

fn seed_rehydration_workspace(root: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    prepare(root, 240_000);
    configure_anthropic(root, 200_000);
    let cfg_path = root.join("grapt.jsonc");
    let mut cfg: serde_json::Value = serde_json::from_slice(&fs::read(&cfg_path)?)?;
    cfg["permission"] = serde_json::json!({ "read": { "*denied.rs": "deny" } });
    fs::write(&cfg_path, serde_json::to_vec(&cfg)?)?;
    let work = root.join("work");
    fs::create_dir_all(work.join("src"))?;
    let mut engine_lines: Vec<String> = (1..=35).map(|i| format!("// filler {i}")).collect();
    engine_lines[27] = "pub fn reconcile_epoch() -> u32 { 77 }".to_owned();
    fs::write(work.join("src/engine.rs"), engine_lines.join("\n"))?;
    fs::write(work.join(".env"), "SECRET_TOKEN=must_never_leak_env_999\n")?;
    fs::write(
        root.join("outside_secret.txt"),
        "OUTSIDE_SECRET=must_never_leak_outside_888\n",
    )?;
    fs::write(
        work.join("src/denied.rs"),
        "pub const SECRET: &str = \"must_never_leak_denied_777\";\n",
    )?;
    Ok(work)
}

fn assert_rehydrated_frozen_bodies(
    turn2: &str,
    turn3: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(
        turn2.contains("Harness-verified evidence snapshot")
            && turn2.contains("src/engine.rs:28-")
            && turn2.contains("[relocated]")
            && turn2.contains("28: pub fn reconcile_epoch() -> u32 { 77 }"),
        "missing rehydrated relocated symbol in turn2: {turn2}"
    );
    assert!(
        !turn2.contains("## Verified References"),
        "raw nomination block leaked into summary"
    );
    for forbidden in [
        "must_never_leak_env_999",
        "must_never_leak_outside_888",
        "must_never_leak_denied_777",
        "outside_secret.txt",
        "src/denied.rs",
    ] {
        assert!(
            !turn2.contains(forbidden) && !turn3.contains(forbidden),
            "forbidden content {forbidden} leaked into request"
        );
    }
    assert!(
        !turn3.contains("MUTATION_MARKER_555"),
        "post-restart request re-read mutated file from disk!"
    );
    let req2 = unmarked(serde_json::from_str(turn2)?);
    let req3 = unmarked(serde_json::from_str(turn3)?);
    let find_ev = |req: &serde_json::Value| {
        req["messages"]
            .as_array()
            .and_then(|msgs| {
                msgs.iter()
                    .find(|m| m.to_string().contains("Harness-verified evidence snapshot"))
            })
            .cloned()
    };
    let ev2 = find_ev(&req2).ok_or("evidence message missing in turn2")?;
    let ev3 = find_ev(&req3).ok_or("evidence message missing in turn3")?;
    assert_eq!(ev2, ev3, "frozen evidence bytes drifted across restart");
    Ok(())
}

#[test]
fn cq_verified_rehydration_relocation_exclusion_and_frozen_restart(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("cq-verified-rehydration");
    let work = seed_rehydration_workspace(&root)?;
    let usage = |input: u64| serde_json::json!({"input_tokens": input});
    let summary_with_nominations = concat!(
        "## Current User Request\n- \"Inspect engine.rs\" (complete)\n\n",
        "## Task Goal and Constraints\n- Inspect engine.rs\n- Standing instructions: (none)\n\n",
        "## Current State\n- Changes: (none)\n- Checks and tests: (none)\n- Decisions: (none)\n\n",
        "## Open Items and Blockers\n- Continue editing reconcile_epoch\n- Do not: (none)\n\n",
        "## Next Action\n1. Update reconcile_epoch\n\n",
        "## Files and References\n- src/engine.rs\n\n",
        "## Verified References\n",
        r#"{"files":["#,
        r#"{"path":"src/engine.rs","start_line":1,"end_line":5,"symbol":"reconcile_epoch","reason":"active edit"},"#,
        r#"{"path":".env","start_line":1,"end_line":5,"reason":"secret"},"#,
        r#"{"path":"../outside_secret.txt","start_line":1,"end_line":5,"reason":"escape"},"#,
        r#"{"path":"src/denied.rs","start_line":1,"end_line":5,"reason":"denied"}"#,
        r#"]}"#,
    );
    let provider = ProviderFixture::start(vec![
        anthropic_text(&"Detailed architecture notes. ".repeat(350), usage(600)),
        anthropic_text(summary_with_nominations, usage(700)),
        anthropic_text("Continued in epoch.", usage(400)),
        anthropic_text("Verified after restart.", usage(400)),
    ]);

    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create_in(address, &work);
    select_anthropic(address, &session);
    prompt(
        address,
        &session,
        "msg_ev_1",
        &format!(
            "Inspect engine.rs. {}",
            "Background notes for the task. ".repeat(200)
        ),
    );
    permission_residuals::wait_session_idle(address, &session);

    let (status, _) = request(
        address,
        "POST",
        &format!("/api/session/{session}/compact"),
        "{}",
    );
    assert!(
        status == 200 || status == 202 || status == 204,
        "status={status}"
    );
    prompt(
        address,
        &session,
        "msg_ev_2",
        "Continue with reconcile_epoch",
    );
    permission_residuals::wait_session_idle(address, &session);

    fs::write(
        work.join("src/engine.rs"),
        "// REWRITTEN AFTER COMPACTION MUTATION_MARKER_555\n",
    )?;
    child.stop_after_witness(&root);
    drop(child);

    let mut restarted = spawn(&root, provider.address);
    let restarted_addr = await_ready(&root, &mut restarted);
    prompt(restarted_addr, &session, "msg_ev_3", "Verify after restart");
    permission_residuals::wait_session_idle(restarted_addr, &session);
    restarted.stop_after_witness(&root);
    drop(restarted);

    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 4, "expected seed, summary, turn2, turn3");
    assert_rehydrated_frozen_bodies(&bodies[2], &bodies[3])?;
    process_fixture::cleanup(&root);
    Ok(())
}

fn assert_chained_v5_compactions(root: &Path, ses: &str) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_types::RetainedHistory::DeterministicSelection as Sel;
    let db = rusqlite::Connection::open_with_flags(
        root.join("database.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut stmt = db.prepare(
        "SELECT id, data FROM event WHERE aggregate_id = ?1 AND type = 'session.compaction.ended.2' ORDER BY seq",
    )?;
    let mut ended = Vec::new();
    for row in stmt.query_map([ses], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (id, raw) = row?;
        ended.push((
            id,
            grapt_store::event::session_compaction::decode(&serde_json::from_str(&raw)?)?,
        ));
    }
    assert_eq!(ended.len(), 2);
    let ((id0, d0), (id1, d1)) = (&ended[0], &ended[1]);
    assert!(id0 != id1 && d0.id() != d1.id());
    assert_eq!(
        (d0.target_epoch().value(), d1.target_epoch().value()),
        (1, 2)
    );
    let artifacts = FilesystemArtifactStore::open(
        root.join("dogfood-artifacts"),
        b"secode-live-headless1-artifacts-v1".to_vec(),
        Box::new(SystemClock),
    )?;
    let mut untils = Vec::new();
    for (_, desc) in &ended {
        assert_eq!(desc.retention_policy().as_str(), "scc-warm-prefix-v5");
        let Sel { descriptor: s } = desc.retained() else {
            return Err("missing selection".into());
        };
        let page = artifacts.fetch(s, 0, ReadBudget::new(s.length()).ok_or("empty")?)?;
        let sel: serde_json::Value = serde_json::from_slice(page.bytes())?;
        untils.push(sel["preservedPrefixUntil"].as_u64().ok_or("until")?);
    }
    assert!(untils[1] <= untils[0], "chained prefix grew: {untils:?}");
    Ok(())
}

/// Real loopback wire proof: warm prefix preservation across compaction keeps
/// items `[0..preserved_end)` byte-identical to pre-compaction, advances
/// `cacheRequestChangedItem` past the preserved prefix, and survives restart.
#[test]
fn cq_warm_prefix_preserved_byte_identical_across_compaction_and_restart(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let files = [
        ("wp-small.txt", b"small alpha content\n".to_vec()),
        ("wp-mid.txt", text_lines(b'm', 58_000)),
        ("wp-mid2.txt", text_lines(b'n', 58_000)),
    ];
    let realistic_summary: &'static str =
        Box::leak(format!("## Objective\n- {}", "summary detail ".repeat(100)).into_boxed_str());
    let read = |call, path| Script::ToolRead { call, path };
    let scripts = vec![
        read("call_wp_1", "wp-small.txt"),
        Script::SuccessText("wp-small.txt has small alpha content."),
        read("call_wp_2", "wp-mid.txt"),
        Script::SuccessText("wp-mid.txt inspected."),
        Script::SuccessText(realistic_summary),
        read("call_wp_3", "wp-mid2.txt"),
        Script::SuccessText("wp-mid2.txt inspected."),
        Script::SuccessText(realistic_summary),
        Script::SuccessText("Continued cleanly after second compaction."),
        Script::SuccessText("Continued cleanly after restart."),
    ];
    let dir = root("cq-warm-prefix");
    prepare(&dir, 500_000);
    prompt_cache::annotation_hooks(&dir, true)?;
    let (root, provider, child, addr, ses) = start_prepared(dir, 128_000, &files, scripts)?;
    let obj = "Step 1 objective: read wp-small.txt and report.";
    prompt_read_idle(addr, &ses, "msg_wp_1", obj, "call_wp_1");
    prompt_read_idle(addr, &ses, "msg_wp_2", "Step 2: wp-mid.", "call_wp_2");
    json(addr, "POST", &format!("/api/session/{ses}/compact"), "{}");
    prompt_read_idle(addr, &ses, "msg_wp_3", "Step 3: wp-mid2.", "call_wp_3");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 7);
    json(addr, "POST", &format!("/api/session/{ses}/compact"), "{}");
    prompt_idle(addr, &ses, "msg_wp_4", "Step 4: after second compaction.");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 9);
    stop_child(child, &root);
    let log = fs::read_to_string(root.join("product-stderr-0.log")).unwrap_or_default();
    let changed_items: Vec<usize> = log
        .lines()
        .filter_map(|l| l.split_once(" cache_request="))
        .filter_map(|(_, d)| serde_json::from_str::<serde_json::Value>(d).ok())
        .filter_map(|e| {
            e["metadata"]["cacheRequestChangedItem"]
                .as_str()
                .and_then(|v| v.parse().ok())
        })
        .collect();

    let mut restarted = spawn(&root, provider.address);
    let addr = await_ready(&root, &mut restarted);
    prompt_idle(addr, &ses, "msg_wp_5", "Step 5: confirm after restart.");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 10);
    stop_child(restarted, &root);
    assert_chained_v5_compactions(&root, &ses)?;

    let bodies: Vec<serde_json::Value> = locked(&provider.bodies)
        .iter()
        .map(|b| serde_json::from_str(b))
        .collect::<Result<_, _>>()?;
    assert!(is_summary(&bodies[4]) && is_summary(&bodies[7]));
    let pre = bodies[3]["input"].as_array().ok_or("pre")?;
    let post1 = bodies[5]["input"].as_array().ok_or("post1")?;
    let post2 = bodies[8]["input"].as_array().ok_or("post2")?;
    let restart = bodies[9]["input"].as_array().ok_or("restart")?;
    let start = pre
        .iter()
        .position(|i| i["role"] == "user" && i["content"] == obj)
        .ok_or("start")?;
    let end = start + 6;
    assert!(pre[start + 1].to_string().contains("session-marker"));
    assert!(pre[start + 2].to_string().contains("submit-marker-1"));
    assert_eq!(
        restart
            .iter()
            .filter(|item| item.to_string().contains("session-marker"))
            .count(),
        1
    );
    assert_eq!(post1[..end], pre[..end], "compaction 1 mutated warm prefix");
    assert_eq!(post2[..end], pre[..end], "compaction 2 mutated warm prefix");
    assert_eq!(restart[..end], post2[..end], "restart mutated warm prefix");
    assert_eq!(
        post2
            .iter()
            .filter(|i| i["role"] == "user" && i["content"] == obj)
            .count(),
        1
    );
    assert!(
        changed_items.len() >= 2 && changed_items.iter().all(|&c| c >= end),
        "expected >=2 post-compaction changed items >= {end}, got {changed_items:?}"
    );
    process_fixture::cleanup(&root);
    Ok(())
}
