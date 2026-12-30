//! No completion custody means no tool admission, even for blank arguments.
use super::*;

fn eof(route: Route, partial: bool) -> Script {
    let mut frames = match route {
        Route::Responses => vec![value!({"type":"response.output_item.added",
            "item":{"type":"function_call","id":"item_boundary","call_id":"call_boundary","name":"update_plan"}})],
        Route::Compatible => vec![value!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"id":"call_boundary","function":{"name":"update_plan"}}]}}]})],
        Route::Anthropic => vec![
            value!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
            value!({"type":"content_block_start","index":0,"content_block":
                {"type":"tool_use","id":"call_boundary","name":"update_plan","input":{}}}),
        ],
    };
    if partial {
        frames.push(match route {
            Route::Responses => value!({"type":"response.function_call_arguments.delta","item_id":"item_boundary","delta":"{\"plan\":["}),
            Route::Compatible => value!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":"{\"plan\":["}}]}}]}),
            Route::Anthropic => value!({"type":"content_block_delta","index":0,
                "delta":{"type":"input_json_delta","partial_json":"{\"plan\":["}}),
        });
    }
    raw(frames)
}

fn no_admission(label: &str, route: Route, partial: bool) {
    // Repeating the same drop lets the ordinary retry owner reach its own cap.
    let outcome = run(label, route, vec![eof(route, partial); 5]);
    assert!(
        outcome.failed() && (1..=5).contains(&outcome.calls),
        "unfinished input must fail within five calls, got {}: {}",
        outcome.calls,
        outcome.history
    );
    outcome.assert_no_tools();
}

#[test]
fn tool_name_then_eof_never_admits_a_blank_call() {
    for (route, label) in ROUTES {
        no_admission(&format!("{label}-name-eof"), route, false);
    }
}

#[test]
fn partial_arguments_then_eof_never_admit_a_call() {
    for (route, label) in ROUTES {
        no_admission(&format!("{label}-arguments-eof"), route, true);
    }
}

fn split_announcement(label: &str, route: Route) {
    let frames = match route {
        Route::Compatible => vec![
            value!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_split"}]}}]}),
            value!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,
                "function":{"name":"update_plan","arguments":"{\"plan\":[]}"}}]}}]}),
        ],
        Route::Responses => vec![
            value!({"type":"response.output_item.added","item":{"type":"function_call","id":"item_split","call_id":"call_split"}}),
            value!({"type":"response.output_item.added","item":{"type":"function_call","id":"item_split","name":"update_plan"}}),
        ],
        Route::Anthropic => vec![
            value!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
            value!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_split","input":{}}}),
            value!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"update_plan","input":{}}}),
        ],
    };
    let outcome = run(label, route, vec![route.completed(frames); 5]);
    assert!(
        outcome.failed()
            || (outcome.completed()
                && outcome.tool_admission_facts > 0
                && outcome.tool_terminals > 0),
        "tool intent vanished before a legitimate stop: {}",
        outcome.history
    );
    if outcome.failed() {
        outcome.assert_no_tools();
    } else {
        let tool = outcome.history["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .find(|item| item["type"] == "tool" && item["id"] == "call_split")
            .unwrap_or_else(|| panic!("split call result missing: {}", outcome.history));
        assert_eq!(tool["name"], "update_plan");
        assert_eq!(tool["state"]["status"], "completed");
        assert_eq!(tool["state"]["input"], value!({"plan":[]}));
    }
}

#[test]
fn split_tool_identity_is_handled_or_explicitly_refused() {
    split_announcement("responses-split-tool", Route::Responses);
    split_announcement("anthropic-split-tool", Route::Anthropic);
}

#[test]
fn text_and_function_patch_calls_publish_identical_bytes() -> Result<(), Box<dyn std::error::Error>>
{
    let _journey = process_journey_custody();
    let patch = "*** Begin Patch\n*** Add File: nested/added.txt\n+same bytes\n*** End Patch";
    let json_call = raw(vec![
        value!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_patch","type":"function",
            "function":{"name":"apply_patch","arguments": value!({"input":patch}).to_string()}}]}}]}),
        value!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
    ]);
    let native = Script::Raw(apply_patch::custom_patch_stream(patch, false));
    for (route, kind, call) in [
        (Route::Compatible, "function", json_call),
        (Route::Responses, "custom", native),
    ] {
        let root = root(&format!("patch-{kind}"));
        let _cleanup = terminal_coordination::RootCleanup(root.clone());
        route.configure(&root);
        unattended(&root);
        let provider = ProviderFixture::start(vec![call, route.success()]);
        let mut child = spawn(&root, provider.address);
        let address = await_ready(&root, &mut child);
        let session = create(address);
        route.select(address, &session);
        prompt(address, &session, "msg_patch", "apply the change");
        permission_residuals::wait_session_idle(address, &session);
        assert_eq!(fs::read(root.join("nested/added.txt"))?, b"same bytes\n");
        let request: Value = serde_json::from_str(&locked(&provider.bodies)[0])?;
        let tools = request["tools"].as_array().ok_or("tools")?;
        let tool = tools
            .iter()
            .find(|t| t["name"] == "apply_patch" || t["function"]["name"] == "apply_patch")
            .ok_or("apply_patch")?;
        assert_eq!(tool["type"], kind);
        assert!(!tools
            .iter()
            .any(|t| t["name"] == "patch" || t["function"]["name"] == "patch"));
        child.stop_after_witness(&root);
    }
    Ok(())
}
