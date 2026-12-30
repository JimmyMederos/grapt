//! Forked-child history, first input and compaction over the public product.
use super::*;

// Keep the same semantic assertions over the actual Responses and Anthropic
// wire bodies, including the contextual User boundary on current-prefix routes.
fn fork_request_items(request: &serde_json::Value) -> Vec<serde_json::Value> {
    if let Some(items) = request["input"].as_array() {
        return items.clone();
    }
    let messages = request["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("provider messages absent: {request}"));
    let mut items = match &request["system"] {
        serde_json::Value::String(text) => {
            vec![serde_json::json!({"role":"system", "content":text})]
        }
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .map(|block| serde_json::json!({"role":"system", "content":block["text"]}))
            .collect::<Vec<_>>(),
        _ => panic!("provider System prefix absent: {request}"),
    };
    items.extend(messages.iter().flat_map(|message| {
        message["content"].as_array()
            .unwrap_or_else(|| panic!("provider message content absent: {message}"))
            .iter().map(move |block| match block["type"].as_str() {
                Some("text") => serde_json::json!({"role":message["role"], "content":block["text"]}),
                Some("tool_use") => serde_json::json!({"type":"function_call", "call_id":block["id"]}),
                Some("tool_result") => serde_json::json!({"type":"function_call_output", "call_id":block["tool_use_id"], "output":block["content"]}),
                _ => block.clone(),
            })
    }));
    items
}

const FIRST_PARENT: &str = "Use spawn_agent exactly once with task_name fork_first, fork_turns none, and message: first-child-task. Then wait for it to finish.";
const SECOND_TASK: &str = "second-child-task";
const SECOND_PARENT: &str = "Use spawn_agent exactly once with task_name fork_second, fork_turns all, and message: second-child-task. Then wait for it to finish. Do not repeat the first child.";
const WINDOW_TASK: &str = "second-child-task over three turns";
const WINDOW_PARENT: &str = "Use spawn_agent once with task_name fork_window and fork_turns 3.";

pub(super) fn case(seeds: usize, model: Option<&str>, change_instructions: bool) {
    let root = root(&format!(
        "second-child-history-{}-{seeds}",
        model.unwrap_or("responses")
    ));
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare_fork_root(&root, model, change_instructions);
    if model == Some("claude-haiku-5-5") && !change_instructions {
        assert!(prompt_cache::annotation_hooks(&root, false).is_ok());
    }
    let vertex = model.filter(|model| provider_for_model(model) == "google-vertex-anthropic");
    let (provider, mut product, mut address) = start_provider(&root, vertex);
    let _approver = approval::Attachment::open(address, "*");
    let parent = create(address);
    if let Some(model) = model {
        select_anthropic_model(address, &parent, model);
    }
    seed_parent(address, &parent, seeds);
    if change_instructions {
        fs::write(root.join("AGENTS.md"), "current-fork-rule")
            .unwrap_or_else(|error| panic!("updated parent instructions: {error}"));
    }
    let children: Vec<String> = ["call_first_child", "call_second_child"]
        .into_iter()
        .map(|call| spawn_child(&root, address, &provider, &parent, call))
        .collect();
    let child_history = json(
        address,
        "GET",
        &format!("/api/session/{}/message?order=asc&limit=200", children[1]),
        "",
    );
    let bodies = locked(&provider.bodies).clone();
    if !change_instructions {
        assert_fork_prefix(&bodies, &children[1], &parent);
        if model == Some("claude-haiku-5-5") {
            assert!(bodies
                .iter()
                .all(|body| body.matches("session-marker").count() == 1));
        }
    }
    if vertex.is_some() {
        assert!(bodies.iter().any(|body| body.contains("vertex-2023-10-16")));
    }
    let requests: Vec<Vec<serde_json::Value>> = bodies
        .iter()
        .map(|body| {
            let request: serde_json::Value = serde_json::from_str(body)
                .unwrap_or_else(|error| panic!("provider request: {error}"));
            fork_request_items(&request)
        })
        .collect();
    assert_child_projection(&requests, &bodies, model, &child_history);
    let initial_task = assert_durable_fork_inputs(address, &children[1]);
    let own_inputs = [
        SECOND_TASK,
        "second-child-task later input",
        "second-child-task after compaction",
        "second-child-task replacement after rewind",
    ];
    let last = if vertex.is_some() {
        1
    } else {
        own_inputs.len()
    };
    for (index, text) in own_inputs.iter().take(last).enumerate().skip(1) {
        if index == 2 {
            product.stop_after_witness(&root);
            drop(product);
            manual_compaction::admit_offline(&root, &children[1]);
            product = spawn_product(&root, &provider, None);
            address = await_ready(&root, &mut product);
        }
        if index == 3 {
            rewind_to_original_task(address, &children[1], &initial_task);
        }
        let id = format!("msg_child_followup_{index}");
        json(
            address,
            "POST",
            &format!("/api/session/{}/prompt", children[1]),
            &serde_json::json!({"id":id,"text":text,"delivery":"queue","resume":true}).to_string(),
        );
        permission_residuals::wait_session_idle(address, &children[1]);
        manual_compaction::assert_carried(&root, &id, "session.execution.succeeded.1");
        let projected = projected_followup(&provider, text);
        assert_own_inputs_unlabelled(&projected, &own_inputs[..=index]);
        if index == 3 {
            assert_rewound_projection(&projected, own_inputs[0]);
        }
        if index == 2 {
            assert_child_compacted(&root, &children[1]);
        }
    }
    product.stop_after_witness(&root);
}

/// An attended root, optionally serving `model` over Anthropic, with the
/// parent's original instructions.
fn provider_for_model(model: &str) -> &'static str {
    if model.contains('@') {
        "google-vertex-anthropic"
    } else {
        "anthropic"
    }
}

fn prepare_fork_root(root: &Path, model: Option<&str>, change_instructions: bool) {
    prepare(root, 200_000);
    attended(root);
    if model.is_none() {
        image_view::configure_responses(root, "openai-responses", true)
            .unwrap_or_else(|error| panic!("fork Responses route: {error}"));
    }
    if let Some(model) = model {
        context_quality::configure_anthropic(root, 200_000);
        for name in ["model-catalog.json", "anthropic-account-models.json"] {
            let path = root.join(name);
            let value = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("model fixture read: {error}"));
            fs::write(&path, value.replace("claude-live", model))
                .unwrap_or_else(|error| panic!("model fixture write: {error}"));
        }
    }
    if let Some(model) =
        model.filter(|model| provider_for_model(model) == "google-vertex-anthropic")
    {
        let path = root.join("model-catalog.json");
        let mut catalog: serde_json::Value = serde_json::from_slice(
            &fs::read(&path).unwrap_or_else(|error| panic!("catalog: {error}")),
        )
        .unwrap_or_else(|error| panic!("catalog: {error}"));
        let mut vertex = catalog["anthropic"].clone();
        vertex["id"] = serde_json::json!("google-vertex-anthropic");
        vertex["models"][model]["limit"]["context"] = serde_json::json!(200_000);
        catalog["google-vertex-anthropic"] = vertex;
        fs::write(path, catalog.to_string()).unwrap_or_else(|error| panic!("catalog: {error}"));
    }
    let rule = if change_instructions {
        "old-fork-rule"
    } else {
        "current-fork-rule"
    };
    fs::write(root.join("AGENTS.md"), rule)
        .unwrap_or_else(|error| panic!("parent instructions: {error}"));
}

fn start_provider(
    root: &Path,
    vertex: Option<&str>,
) -> (ProviderFixture, process_fixture::ManagedChild, SocketAddr) {
    let mut scripts = Vec::new();
    if vertex.is_some() {
        scripts.extend([
            Script::Refused { status: 200, body: r#"{"access_token":"fixture-vertex-access","token_type":"Bearer","expires_in":3600}"# },
            Script::Refused { status: 200, body: r#"{"stop_reason":"end_turn","content":[{"type":"text","text":"OK"}]}"# },
        ]);
    }
    scripts.extend((0..16).map(|_| Script::ForRequest(reply)));
    let provider = ProviderFixture::start(scripts);
    let mut product = spawn_product(root, &provider, vertex);
    let address = await_ready(root, &mut product);
    if let Some(model) = vertex {
        connect_vertex(address, model);
        locked(&provider.bodies).clear();
    }
    (provider, product, address)
}

/// A fork inherits its parent's history through `spawn_agent.fork_turns`, which
/// Claude's own `Agent` does not take.
fn spawn_product(
    root: &Path,
    provider: &ProviderFixture,
    vertex: Option<&str>,
) -> process_fixture::ManagedChild {
    if vertex.is_none() {
        return process_fixture::spawn_with(
            root,
            provider.address,
            &[process_fixture::CANONICAL_LENS],
        );
    }
    use grapt_login::profile_security::{isolate_test_keystore, TEST_KEYSTORE_VARIABLE};
    let key_store =
        isolate_test_keystore().unwrap_or_else(|error| panic!("fixture vault: {error}"));
    let token_endpoint = format!("http://{}/token", provider.address);
    process_fixture::spawn_with(
        root,
        provider.address,
        &[
            process_fixture::CANONICAL_LENS,
            (
                TEST_KEYSTORE_VARIABLE,
                key_store
                    .to_str()
                    .unwrap_or_else(|| panic!("fixture vault path")),
            ),
            ("GRAPT_VERTEX_TEST_TOKEN_ENDPOINT", &token_endpoint),
        ],
    )
}

fn connect_vertex(address: SocketAddr, model: &str) {
    let key = serde_json::json!({"type":"service_account",
        "private_key":include_str!("../../product_root/connections/vertex-test-only.pem"),
        "client_email":"fixture@fixture-project.iam.gserviceaccount.com",
        "token_uri":"https://oauth2.googleapis.com/token"});
    let payload = serde_json::json!({"key":key.to_string(),
        "vertex":{"project":"fixture-project","location":"global","model":model}});
    let (status, body) = request(
        address,
        "POST",
        "/api/integration/google-vertex-anthropic/connect/key",
        &payload.to_string(),
    );
    assert_eq!(
        status,
        204,
        "Vertex connection: {}",
        String::from_utf8_lossy(&body)
    );
}

/// The scripted provider: summaries, child completions, and one spawn per
/// parent prompt until its result returns.
fn reply(body: &str) -> Script {
    let request: serde_json::Value =
        serde_json::from_str(body).unwrap_or_else(|error| panic!("provider request: {error}"));
    let items = fork_request_items(&request);
    let success = |text: &'static str| {
        if request.get("messages").is_some() {
            context_quality::anthropic_text(text, serde_json::json!({"input_tokens":20}))
        } else {
            Script::SuccessText(text)
        }
    };
    if body.contains("Output exactly the Markdown structure shown inside <template>") {
        return success("## Objective\n- Finish the child task and its addressed followups.");
    }
    if items.iter().any(|item| {
        item["role"] == "user"
            && item["content"].as_str().is_some_and(|text| {
                text.starts_with("first-child-task") || text.starts_with("second-child-task")
            })
    }) {
        return success("child completed");
    }
    let prompts = items
        .iter()
        .filter(|item| {
            item["role"] == "user"
                && matches!(item["content"].as_str(), Some(FIRST_PARENT | SECOND_PARENT))
        })
        .count();
    let windowed = items.iter().any(|item| item["content"] == WINDOW_PARENT);
    let (call, task, fork) = match prompts {
        _ if windowed => ("call_window_child", WINDOW_TASK, "3"),
        1 => ("call_first_child", "first-child-task", "none"),
        2 => ("call_second_child", SECOND_TASK, "all"),
        _ => return success("parent seeded"),
    };
    if items
        .iter()
        .any(|item| item["type"] == "function_call_output" && item["call_id"] == call)
    {
        success("parent completed")
    } else {
        let arguments =
            serde_json::json!({"task_name":"inspect", "message":task, "fork_turns":fork});
        if request.get("messages").is_some() {
            Script::Raw(context_quality::anthropic_stream(
                &[
                    serde_json::json!({"type":"tool_use", "id":call, "name":"spawn_agent", "input":arguments}),
                ],
                "tool_use",
                serde_json::json!({"input_tokens":20}),
            ))
        } else {
            Script::ToolInput {
                call,
                tool: "spawn_agent",
                arguments,
            }
        }
    }
}

fn select_anthropic_model(address: SocketAddr, parent: &str, model: &str) {
    let (status, body) = request(
        address,
        "POST",
        &format!("/api/session/{parent}/model"),
        &serde_json::json!({"model":{"providerID":provider_for_model(model),"id":model}})
            .to_string(),
    );
    assert_eq!(
        status,
        204,
        "model selection: {}",
        String::from_utf8_lossy(&body)
    );
}

/// Grow the parent history by `seeds` completed prompts.
fn seed_parent(address: SocketAddr, parent: &str, seeds: usize) {
    for _ in 0..seeds {
        json(
            address,
            "POST",
            &format!("/api/session/{parent}/prompt"),
            &serde_json::json!({
                "text":"seed the parent history ".repeat(256),
                "delivery":"queue", "resume":true
            })
            .to_string(),
        );
        permission_residuals::wait_session_idle(address, parent);
    }
}

/// The parent spawns one child through `call`, approved once; returns the
/// child after its initial operation settles durably.
fn spawn_child(
    root: &Path,
    address: SocketAddr,
    provider: &ProviderFixture,
    parent: &str,
    call: &'static str,
) -> String {
    let path = format!("/api/session/{parent}/prompt");
    let text = match call {
        "call_first_child" => FIRST_PARENT,
        "call_window_child" => WINDOW_PARENT,
        _ => SECOND_PARENT,
    };
    let prompt = thread::spawn(move || {
        let (status, body) = request(
            address,
            "POST",
            &path,
            &serde_json::json!({"text":text}).to_string(),
        );
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    });
    let ask = permission_boundaries::pending(address, parent, call);
    permission_boundaries::reply(address, parent, &ask, "once");
    prompt
        .join()
        .unwrap_or_else(|_| panic!("parent spawn prompt failed"));
    permission_residuals::wait_session_idle(address, parent);
    let bodies = locked(&provider.bodies);
    let output = bodies
        .iter()
        .rev()
        .find_map(|body| {
            let request: serde_json::Value = serde_json::from_str(body)
                .unwrap_or_else(|error| panic!("provider request: {error}"));
            fork_request_items(&request).into_iter().find_map(|item| {
                (item["type"] == "function_call_output" && item["call_id"] == call)
                    .then(|| item["output"].clone())
            })
        })
        .unwrap_or_else(|| panic!("spawn result absent: {call}"));
    let result: serde_json::Value = serde_json::from_str(
        output
            .as_str()
            .unwrap_or_else(|| panic!("spawn result is not text: {output}")),
    )
    .unwrap_or_else(|error| panic!("spawn result JSON: {error}"));
    drop(bodies);
    let child = result["agent_id"]
        .as_str()
        .unwrap_or_else(|| panic!("child admission failed: {result}"));
    permission_residuals::wait_session_idle(address, child);
    // Followup input requires the initial operation's durable terminal too.
    followups::settled(root, child, 1);
    // The result may start a turn of its own; the next prompt must not join it.
    followups::reported(root, child);
    permission_residuals::wait_session_idle(address, parent);
    child.to_owned()
}

/// Compare the actual parent and child wire bodies at the fork boundary.
fn assert_fork_prefix(bodies: &[String], child: &str, parent: &str) {
    let find = |input: &str| {
        bodies
            .iter()
            .find_map(|body| {
                let request: serde_json::Value = serde_json::from_str(body)
                    .unwrap_or_else(|error| panic!("provider request: {error}"));
                fork_request_items(&request)
                    .iter()
                    .any(|item| item["role"] == "user" && item["content"] == input)
                    .then_some((body, request))
            })
            .unwrap_or_else(|| panic!("provider never received {input}"))
    };
    let (coding_wire, coding) = find(SECOND_PARENT);
    let (fork_wire, fork) = find(SECOND_TASK);
    assert_eq!(fork["prompt_cache_key"], coding["prompt_cache_key"]);
    let field = if coding["messages"].is_array() {
        "messages"
    } else {
        "input"
    };
    let prefix = coding[field]
        .as_array()
        .unwrap_or_else(|| panic!("parent {field}"));
    let items = fork[field]
        .as_array()
        .unwrap_or_else(|| panic!("child {field}"));
    let changed = prefix
        .iter()
        .zip(items)
        .position(|(parent, child)| parent != child);
    assert!(
        items.starts_with(prefix),
        "child changed inherited {field} at {changed:?}; parent {} items, child {}",
        prefix.len(),
        items.len()
    );
    let encoded = serde_json::to_string(prefix)
        .unwrap_or_else(|error| panic!("encode parent prefix: {error}"));
    let open_array = encoded
        .strip_suffix(']')
        .unwrap_or_else(|| panic!("parent prefix must be an array"));
    assert!(coding_wire.contains(&format!("\"{field}\":{encoded}")));
    assert!(
        fork_wire.contains(&format!("\"{field}\":{open_array},")),
        "child changed the serialized {field} prefix"
    );
    for name in ["system", "tools"] {
        assert_eq!(fork.get(name), coding.get(name), "shared {name}");
        if let Some(parent_field) = coding.get(name) {
            let field = format!(
                "\"{name}\":{}",
                serde_json::to_string(parent_field)
                    .unwrap_or_else(|error| panic!("encode parent {name}: {error}"))
            );
            assert!(coding_wire.contains(&field) && fork_wire.contains(&field));
        }
    }
    let text = serde_json::to_string(&items[prefix.len()..])
        .unwrap_or_else(|error| panic!("child suffix: {error}"));
    assert!(text.contains(&format!("Session ID: {child}")));
    assert!(text.contains(&format!("subagent of Session {parent}")));
}

/// The second child's first request carries its task once, the current
/// rules, the first spawn only, its parent message verbatim, and
/// the role boundary right after its own task.
fn assert_child_projection(
    requests: &[Vec<serde_json::Value>],
    bodies: &[String],
    model: Option<&str>,
    child_history: &serde_json::Value,
) {
    assert_eq!(
        requests
            .iter()
            .filter(|items| items
                .iter()
                .any(|item| item["role"] == "user" && item["content"] == SECOND_TASK))
            .count(),
        1,
        "the second task did not reach the provider exactly once: {child_history}"
    );
    let child = requests
        .iter()
        .find(|items| {
            items
                .iter()
                .any(|item| item["role"] == "user" && item["content"] == SECOND_TASK)
        })
        .unwrap_or_else(|| panic!("second child never reached the provider: {bodies:?}"));
    let items = child;
    assert_eq!(
        items
            .iter()
            .filter(|item| item["role"] == "user" && item["content"] == SECOND_TASK)
            .count(),
        1
    );
    let text = serde_json::to_string(child)
        .unwrap_or_else(|error| panic!("child request serialization: {error}"));
    assert!(text.contains("current-fork-rule"), "{text}");
    assert!(
        text.contains("call_first_child") && !text.contains("call_second_child"),
        "{text}"
    );
    let task_position = items
        .iter()
        .position(|item| item["role"] == "user" && item["content"] == SECOND_TASK)
        .unwrap_or_else(|| panic!("the child's own task is absent: {text}"));
    let parent_position = items
        .iter()
        .position(|item| item["role"] == "user" && item["content"] == SECOND_PARENT)
        .unwrap_or_else(|| panic!("the inherited parent prompt is missing: {text}"));
    assert!(
        parent_position < task_position,
        "parent context followed the child's task: {text}"
    );
    let role = match model {
        None => "developer",
        Some("claude-haiku-5-5") => "system",
        Some(_) => "user",
    };
    let boundary = items
        .iter()
        .position(|item| {
            item["role"] == role
                && item["content"].as_str().is_some_and(|text| {
                    text.contains("newly spawned subagent")
                        && text.contains("inherited parent history")
                        && text.contains(
                            "The preceding parent turn and its spawn request are already fulfilled",
                        )
                        && text.contains("Do not re-execute the parent turn or repeat its spawn")
                        && text.contains("Follow your separate child task")
                })
        })
        .unwrap_or_else(|| panic!("the child has no role boundary: {text}"));
    assert_eq!(
        boundary,
        task_position + 1,
        "the role boundary must follow the child's own task, after inherited history: {text}"
    );
}

/// Durable history keeps the parent message unlabelled and the child's task
/// once; returns that task's message id.
fn assert_durable_fork_inputs(address: SocketAddr, child: &str) -> serde_json::Value {
    let page = json(
        address,
        "GET",
        &format!("/api/session/{child}/message?order=asc&limit=200"),
        "",
    );
    let turns = page["data"]
        .as_array()
        .unwrap_or_else(|| panic!("child history: {page}"));
    assert_eq!(
        turns
            .iter()
            .filter(|row| row["type"] == "user" && row["text"] == SECOND_PARENT)
            .count(),
        1,
        "durable history lost the original parent prompt: {page}"
    );
    assert_eq!(
        turns
            .iter()
            .filter(|row| row["type"] == "user" && row["text"] == SECOND_TASK)
            .count(),
        1
    );
    turns
        .iter()
        .find(|row| row["type"] == "user" && row["text"] == SECOND_TASK)
        .unwrap_or_else(|| panic!("original child task absent: {page}"))["id"]
        .clone()
}

/// Rewind the child to before its original task.
fn rewind_to_original_task(address: SocketAddr, child: &str, initial_task: &serde_json::Value) {
    let preview = json(
        address,
        "POST",
        &format!("/api/session/{child}/rewind/preview"),
        r#"{"prompts":3}"#,
    );
    assert_eq!(
        preview["data"]["messageID"], *initial_task,
        "rewind did not select the original child task: {preview}"
    );
    json(
        address,
        "POST",
        &format!("/api/session/{child}/rewind"),
        &serde_json::json!({"messageID":initial_task,"tip":preview["data"]["tip"]}).to_string(),
    );
    let page = json(
        address,
        "GET",
        &format!("/api/session/{child}/message?order=asc&limit=200"),
        "",
    );
    assert!(
        !page["data"]
            .as_array()
            .unwrap_or_else(|| panic!("rewound history absent: {page}"))
            .iter()
            .any(|row| row["id"] == *initial_task),
        "rewind retained the original child task: {page}"
    );
}

/// The latest provider request that carries the followup `text`.
fn projected_followup(provider: &ProviderFixture, text: &str) -> Vec<serde_json::Value> {
    let bodies = locked(&provider.bodies).clone();
    bodies
        .iter()
        .rev()
        .find_map(|body| {
            let request: serde_json::Value = serde_json::from_str(body)
                .unwrap_or_else(|error| panic!("followup provider request: {error}"));
            let items = fork_request_items(&request);
            items
                .iter()
                .any(|item| item["role"] == "user" && item["content"] == text)
                .then_some(items)
        })
        .unwrap_or_else(|| panic!("child followup never reached its provider: {text}"))
}

/// The newest child input is always carried verbatim.
fn assert_own_inputs_unlabelled(projected: &[serde_json::Value], own_inputs: &[&str]) {
    assert!(
        !projected.iter().any(|item| {
            item["content"].as_str().is_some_and(|text| {
                own_inputs.iter().any(|own| {
                    text.contains(&format!("<parent_message>\n{own}\n</parent_message>"))
                })
            })
        }),
        "the child's own task became parent history after input/compaction"
    );
}

/// After rewind the parent boundary stays and the original task is gone.
fn assert_rewound_projection(projected: &[serde_json::Value], original_task: &str) {
    assert!(
        projected
            .iter()
            .any(|item| item["role"] == "user" && item["content"] == SECOND_PARENT),
        "rewind moved the parent-history boundary: {projected:?}"
    );
    assert!(
        !projected
            .iter()
            .any(|item| item["role"] == "user" && item["content"] == original_task),
        "the original child task resurrected after rewind: {projected:?}"
    );
}

/// The followup after restart ran over a completed child compaction.
fn assert_child_compacted(root: &Path, child: &str) {
    let db = rusqlite::Connection::open_with_flags(
        root.join("database.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap_or_else(|error| panic!("compaction evidence read: {error}"));
    let compacted: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE aggregate_id=?1 AND type='session.compaction.ended.2')",
        [child], |row| row.get(0))
        .unwrap_or_else(|error| panic!("child compaction evidence: {error}"));
    let failures: Vec<String> = db.prepare(
        "SELECT data FROM event WHERE aggregate_id=?1 AND type='session.compaction.failed.1' ORDER BY seq LIMIT 16",
    ).unwrap_or_else(|error| panic!("compaction failure query: {error}"))
        .query_map([child], |row| row.get(0))
        .unwrap_or_else(|error| panic!("compaction failure read: {error}"))
        .map(|row| row.unwrap_or_else(|error| panic!("compaction failure row: {error}")))
        .collect();
    assert!(
        compacted,
        "the post-compaction child projection was not exercised: {failures:?}"
    );
}

#[test]
fn vertex_anthropic_fork_reaches_the_wire_with_a_user_role_boundary() {
    let _journey = process_journey_custody();
    case(1, Some("claude-sonnet-4-5@20250929"), true);
}

#[test]
fn a_three_turn_fork_sends_its_child_only_the_last_three_turns() {
    let _journey = process_journey_custody();
    let root = root("three-turn-fork");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare_fork_root(&root, None, false);
    let (provider, mut product, address) = start_provider(&root, None);
    let _approver = approval::Attachment::open(address, "*");
    let parent = create(address);
    seed_parent(address, &parent, 6);
    for call in ["call_first_child", "call_window_child"] {
        spawn_child(&root, address, &provider, &parent, call);
    }
    let items = projected_followup(&provider, WINDOW_TASK);
    let users: Vec<&str> = items
        .iter()
        .filter(|item| item["role"] == "user")
        .filter_map(|item| item["content"].as_str()?.get(..23))
        .filter(|text| {
            ![
                "<",
                "Runtime context",
                "Agent operation result",
                "A helper agent you star",
            ]
            .iter()
            .any(|note| text.starts_with(note))
        })
        .collect();
    let kept = [FIRST_PARENT, WINDOW_PARENT, WINDOW_TASK].map(|text| &text[..23]);
    assert_eq!(users[0], "seed the parent history");
    assert_eq!(users[1..], kept, "the child holds one of six seed turns");
    let calls: Vec<_> = items
        .iter()
        .filter_map(|item| item["call_id"].as_str())
        .collect();
    assert_eq!(calls, ["call_first_child"; 2], "a call and its result");
    product.stop_after_witness(&root);
}
