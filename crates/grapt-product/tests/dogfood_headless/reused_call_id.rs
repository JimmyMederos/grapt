//! A provider that issues a tool call id an earlier turn already used must
//! not leave the Session unable to plan another turn.
use super::*;

/// The function-call ids and their outputs' ids, in request order.
fn exchanges(body: &serde_json::Value) -> (Vec<String>, Vec<(String, String)>) {
    let items = body["input"].as_array().cloned().unwrap_or_default();
    let field = |item: &serde_json::Value, key: &str| item[key].as_str().unwrap_or("").to_owned();
    let calls = items
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| field(item, "call_id"))
        .collect();
    let outputs = items
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| (field(item, "call_id"), item["output"].to_string()))
        .collect();
    (calls, outputs)
}

#[test]
fn a_reused_provider_call_id_keeps_every_later_turn_plannable() {
    let _journey = process_journey_custody();
    let root = root("reused-call-id");
    prepare(&root, 200_000);
    for (name, text) in [("a.txt", "alpha contents"), ("b.txt", "beta contents")] {
        fs::write(root.join(name), text)
            .unwrap_or_else(|error| panic!("{name} write failed: {error}"));
    }
    let provider = ProviderFixture::start(vec![
        Script::ToolRead {
            call: "call_reused",
            path: "a.txt",
        },
        Script::Success,
        Script::ToolRead {
            call: "call_reused",
            path: "b.txt",
        },
        Script::Success,
        Script::Success,
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let preset = format!("/api/session/{session}/preset");
    assert_eq!(
        request(address, "POST", &preset, r#"{"preset":"bypass"}"#).0,
        204
    );
    for text in ["read a.txt", "read b.txt", "now answer"] {
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            &serde_json::json!({ "text": text }).to_string(),
        );
        permission_residuals::wait_session_idle(address, &session);
    }
    child.stop_after_witness(&root);
    drop(child);
    let bodies = locked(&provider.bodies).clone();
    process_fixture::cleanup(&root);
    assert_eq!(
        bodies.len(),
        5,
        "every turn, and each tool continuation, reaches the provider"
    );
    let last: serde_json::Value = serde_json::from_str(&bodies[4])
        .unwrap_or_else(|error| panic!("third turn's request is not JSON: {error}"));
    let (calls, outputs) = exchanges(&last);
    assert_eq!(calls.len(), 2, "both earlier calls are replayed: {calls:?}");
    assert_ne!(calls[0], calls[1], "the replayed calls share an identity");
    for (call, file) in calls.iter().zip(["alpha contents", "beta contents"]) {
        let paired: Vec<_> = outputs.iter().filter(|(id, _)| id == call).collect();
        assert_eq!(
            paired.len(),
            1,
            "call {call} has no single output: {outputs:?}"
        );
        assert!(
            paired.iter().any(|(_, output)| output.contains(file)),
            "call {call} is paired with another call's output: {outputs:?}"
        );
    }
}
